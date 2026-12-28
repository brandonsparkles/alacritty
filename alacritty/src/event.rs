//! Process window events.

use crate::ConfigMonitor;
use glutin::config::GetGlConfig;
use std::borrow::Cow;
use std::cmp::min;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt::Debug;
#[cfg(not(windows))]
use std::os::unix::io::RawFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::{Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};
use std::{env, f32, mem};

use ahash::RandomState;
use crossfont::Size as FontSize;
use glutin::config::Config as GlutinConfig;
use glutin::display::GetGlDisplay;
use log::{debug, error, info, warn};
use winit::application::ApplicationHandler;
use winit::event::{
    ElementState, Event as WinitEvent, Ime, Modifiers, MouseButton, StartCause,
    Touch as TouchEvent, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop, EventLoopProxy};
use winit::raw_window_handle::HasDisplayHandle;
use winit::window::WindowId;

use alacritty_terminal::event::{Event as TerminalEvent, EventListener, Notify};
use alacritty_terminal::event_loop::Notifier;
use alacritty_terminal::grid::{BidirectionalIterator, Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::search::{Match, RegexSearch};
use alacritty_terminal::term::{self, ClipboardType, Term, TermMode};
use alacritty_terminal::vte::ansi::NamedColor;

#[cfg(unix)]
use crate::cli::{IpcConfig, ParsedOptions};
use crate::cli::{Options as CliOptions, WindowOptions};
use crate::clipboard::Clipboard;
use crate::config::ui_config::{HintAction, HintInternalAction};
use crate::config::{self, UiConfig};
#[cfg(not(windows))]
use crate::daemon::foreground_process_path;
use crate::daemon::spawn_daemon;
use crate::display::color::Rgb;
use crate::display::hint::HintMatch;
use crate::display::window::{ImeInhibitor, Window};
use crate::display::{Display, Preedit, SizeInfo};
use crate::input::{self, ActionContext as _, FONT_SIZE_STEP};
use crate::logging::{LOG_TARGET_CONFIG, LOG_TARGET_WINIT};
use crate::message_bar::{Message, MessageBuffer};
#[cfg(unix)]
use crate::polling::ipc::{self, SocketReply};
use crate::scheduler::{Scheduler, TimerId, Topic};
use crate::window_context::WindowContext;

/// Duration after the last user input until an unlimited search is performed.
pub const TYPING_SEARCH_DELAY: Duration = Duration::from_millis(500);

/// Maximum number of lines for the blocking search while still typing the search regex.
const MAX_SEARCH_WHILE_TYPING: Option<usize> = Some(1000);

/// Maximum number of search terms stored in the history.
const MAX_SEARCH_HISTORY_SIZE: usize = 255;

/// Touch zoom speed.
const TOUCH_ZOOM_FACTOR: f32 = 0.01;

/// Cooldown between invocations of the bell command.
const BELL_CMD_COOLDOWN: Duration = Duration::from_millis(100);

/// The event processor.
///
/// Stores some state from received events and dispatches actions when they are
/// triggered.
pub struct Processor {
    pub config_monitor: Option<ConfigMonitor>,

    clipboard: Clipboard,
    scheduler: Scheduler,
    initial_window_options: Option<WindowOptions>,
    initial_window_error: Option<Box<dyn Error>>,
    windows: HashMap<WindowId, WindowContext, RandomState>,
    proxy: EventLoopProxy<Event>,
    gl_config: Option<GlutinConfig>,
    #[cfg(unix)]
    global_ipc_options: ParsedOptions,
    cli_options: CliOptions,
    config: Rc<UiConfig>,
    /// Held by the one instance that restores and saves the session (macOS).
    /// `None` for one-off CLI launches and while another instance holds it.
    #[cfg(target_os = "macos")]
    session_owner: Option<crate::session::SessionOwner>,
    /// Window currently hosting the periodic session-save timer (macOS).
    #[cfg(target_os = "macos")]
    session_save_host: Option<WindowId>,
    /// Number of restored windows still waiting to be replayed. While this
    /// is non-zero, session writes are suppressed so a partial restore cannot
    /// overwrite the complete saved session.
    #[cfg(target_os = "macos")]
    session_restore_pending: usize,
    /// First window of a multi-window session restore. Later restored
    /// windows are attached to its tab group explicitly, since AppKit's
    /// automatic tabbing does nothing while the app is inactive.
    #[cfg(target_os = "macos")]
    restore_tab_anchor: Option<WindowId>,
    /// When `save_session` first skipped for the current stretch of
    /// `session_restore_pending > 0`; cleared by the next save that goes
    /// through. Drives the one-shot "saves suppressed" warning
    /// (spk-e2cc50347b54). `Cell` because `save_session` takes `&self`.
    #[cfg(target_os = "macos")]
    session_save_skip_since: std::cell::Cell<Option<Instant>>,
    /// The suppressed-save warning was already logged for this stretch.
    #[cfg(target_os = "macos")]
    session_save_skip_warned: std::cell::Cell<bool>,
    /// Daily usage budget — enforces the 3-hour cap and 02:00–08:00 sleep
    /// window. Ticked once per second while any window is focused; persisted
    /// to `~/Library/Application Support/org.alacritty/usage.json`. Shared
    /// with the localhost HTTP daemon thread, which serves `/usage` from it
    /// and grants courtesy/weekly extensions on it directly.
    #[cfg(target_os = "macos")]
    budget: Arc<Mutex<crate::budget::Budget>>,
    /// Live copy of `[budget]` config shared with the HTTP daemon so its
    /// wire payload tracks TOML live-reloads. Written by the ConfigReload
    /// handler; read per request by the daemon. Display-only for the
    /// daemon — in-process enforcement always reads `self.config.budget`.
    #[cfg(target_os = "macos")]
    budget_config_shared: Arc<RwLock<crate::config::budget::BudgetConfig>>,
    /// When the budget state last hit disk. Ticks that change no persisted
    /// field skip the write; a ~60s heartbeat keeps `updated_at` fresh on
    /// disk while idle. Counting ticks always write (loss bound ≤1s).
    #[cfg(target_os = "macos")]
    budget_last_save: Option<Instant>,
    /// Background worker that owns the expensive part of session saves
    /// (proc-tree walks, fd tables, log scans, JSON write) so the 3s tick
    /// costs the event loop only a cheap per-window seed collection.
    #[cfg(target_os = "macos")]
    session_save_worker: crate::session::SaveWorker,
    /// Window currently hosting the 1-second budget ticker (macOS). Mirrors
    /// the session_save_host pattern so the timer survives window closes.
    #[cfg(target_os = "macos")]
    budget_tick_host: Option<WindowId>,
    /// App-level focus state machine for hide-when-inactive. Computed each
    /// budget tick from the per-window focus flags.
    #[cfg(target_os = "macos")]
    app_focus_state: AppFocusState,
}

/// Application-level focus state used by the budget ticker's hide-after-grace
/// logic. macOS only.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy)]
enum AppFocusState {
    /// At least one window has keyboard focus.
    Active,
    /// No window focused, but the app's windows are still visible. The
    /// `Instant` is when the app fell out of active state — used to compute
    /// the grace window before hiding.
    InGrace(std::time::Instant),
    /// `NSApp.hide()` has been called; alacritty's windows are not on
    /// screen. We stay in this state until a window regains focus
    /// (i.e. the user Cmd-Tabs back).
    Hidden,
}

/// Pure state-transition helper for the BudgetTick focus state machine.
///
/// Returns `(next_state, hit_grace_expiry)`. `hit_grace_expiry` is `true`
/// when this transition just moved to `Hidden` because the grace window
/// elapsed — the caller must invoke `hide_app()` when this is set.
///
/// This function is `#[cfg(target_os = "macos")]` (same as its callers) but
/// deliberately free of any I/O or side-effects so it can be unit-tested.
#[cfg(target_os = "macos")]
fn next_focus_state(
    current: AppFocusState,
    any_focused: bool,
    now: std::time::Instant,
    hide_when_inactive: bool,
    grace_seconds: u64,
) -> (AppFocusState, bool) {
    match current {
        AppFocusState::Active if !any_focused => (AppFocusState::InGrace(now), false),
        AppFocusState::InGrace(_) if any_focused => (AppFocusState::Active, false),
        AppFocusState::InGrace(since) => {
            let elapsed = now.duration_since(since).as_secs();
            if hide_when_inactive && elapsed >= grace_seconds {
                (AppFocusState::Hidden, true)
            } else {
                (AppFocusState::InGrace(since), false)
            }
        },
        AppFocusState::Hidden if any_focused => (AppFocusState::Active, false),
        same => (same, false),
    }
}

/// The part of pasted or committed text that belongs in a tab title.
///
/// An unbracketed escape sequence comes from a `chars` key binding and is
/// terminal input, so none of it is title text.
#[cfg(target_os = "macos")]
fn rename_paste_text(text: &str, bracketed: bool) -> String {
    if !bracketed && text.starts_with('\x1b') {
        return String::new();
    }
    text.chars().filter(|c| !c.is_control()).collect()
}

/// How long `save_session` may stay suppressed by a pending restore before the
/// suppression is logged (spk-e2cc50347b54). A real restore replay finishes in
/// seconds, so a skip that outlives this bound means the pending counter is
/// stuck. macOS only.
#[cfg(target_os = "macos")]
const SESSION_SAVE_SKIP_WARN_AFTER: Duration = Duration::from_secs(30);

/// Pure decision for the one-shot suppressed-save warning: true once the saves
/// have been skipped since `since` for at least `SESSION_SAVE_SKIP_WARN_AFTER`
/// and the warning for this stretch has not been logged yet.
#[cfg(target_os = "macos")]
fn session_skip_warning_due(since: Instant, now: Instant, already_warned: bool) -> bool {
    !already_warned && now.saturating_duration_since(since) >= SESSION_SAVE_SKIP_WARN_AFTER
}

impl Processor {
    /// Create a new event processor.
    pub fn new(
        config: UiConfig,
        cli_options: CliOptions,
        event_loop: &EventLoop<Event>,
        #[cfg(target_os = "macos")] budget: Arc<Mutex<crate::budget::Budget>>,
        #[cfg(target_os = "macos")] budget_config_shared: Arc<
            RwLock<crate::config::budget::BudgetConfig>,
        >,
    ) -> Processor {
        let proxy = event_loop.create_proxy();
        let scheduler = Scheduler::new(proxy.clone());
        let initial_window_options = Some(cli_options.window_options.clone());

        // A one-off command neither restores nor overwrites the saved session.
        #[cfg(target_os = "macos")]
        let session_owner =
            if !cli_options.daemon && Self::cli_overrides_restore(&cli_options.window_options) {
                None
            } else {
                crate::session::Session::claim()
            };

        // Disable all device events, since we don't care about them.
        event_loop.listen_device_events(DeviceEvents::Never);

        // SAFETY: Since this takes a pointer to the winit event loop, it MUST be dropped first,
        // which is done in `loop_exiting`.
        let clipboard = unsafe { Clipboard::new(event_loop.display_handle().unwrap().as_raw()) };

        // Create a config monitor.
        //
        // The monitor watches the config file for changes and reloads it. Pending
        // config changes are processed in the main loop.
        let mut config_monitor = None;
        if config.live_config_reload() {
            config_monitor =
                ConfigMonitor::new(config.config_paths.clone(), event_loop.create_proxy());
        }

        // Register the event-loop proxy with the lockout overlay so its
        // lockout overlay buttons can dispatch budget events back into the loop.
        #[cfg(target_os = "macos")]
        crate::display::lockout_overlay::register_event_proxy(proxy.clone());

        Processor {
            initial_window_options,
            initial_window_error: None,
            cli_options,
            proxy,
            scheduler,
            gl_config: None,
            config: Rc::new(config),
            clipboard,
            windows: Default::default(),
            #[cfg(unix)]
            global_ipc_options: Default::default(),
            config_monitor,
            #[cfg(target_os = "macos")]
            session_owner,
            #[cfg(target_os = "macos")]
            session_save_host: None,
            #[cfg(target_os = "macos")]
            session_restore_pending: 0,
            #[cfg(target_os = "macos")]
            restore_tab_anchor: None,
            #[cfg(target_os = "macos")]
            session_save_skip_since: std::cell::Cell::new(None),
            #[cfg(target_os = "macos")]
            session_save_skip_warned: std::cell::Cell::new(false),
            #[cfg(target_os = "macos")]
            budget,
            #[cfg(target_os = "macos")]
            budget_config_shared,
            #[cfg(target_os = "macos")]
            budget_last_save: None,
            #[cfg(target_os = "macos")]
            session_save_worker: crate::session::SaveWorker::spawn(),
            #[cfg(target_os = "macos")]
            budget_tick_host: None,
            #[cfg(target_os = "macos")]
            app_focus_state: AppFocusState::Active,
        }
    }

    /// Create initial window and load GL platform.
    ///
    /// This will initialize the OpenGL Api and pick a config that
    /// will be used for the rest of the windows.
    pub fn create_initial_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_options: WindowOptions,
    ) -> Result<(), Box<dyn Error>> {
        // A daemon's first window arrives over IPC, after it claimed the session.
        // If it asks for a command, cwd or title, restoring would override that
        // and saving would replace the unrestored tabs, so give the session up.
        #[cfg(target_os = "macos")]
        if Self::cli_overrides_restore(&window_options) && self.session_owner.take().is_some() {
            info!("First window overrides session restore; keeping the saved session untouched");
        }

        // macOS: if a session was saved on the previous run, restore it. Only
        // the session owner does: a command/cwd/title on the CLI should win over
        // restoration, and a second instance must not duplicate the first.
        #[cfg(target_os = "macos")]
        let restore = self
            .session_owner
            .as_ref()
            .and_then(|_| crate::session::Session::load(&self.config.ai_resume));

        #[cfg(target_os = "macos")]
        let restore_tabbing_id = restore
            .as_ref()
            .filter(|session| session.windows.len() > 1)
            .map(|_| fresh_restore_tabbing_id());

        #[cfg(target_os = "macos")]
        let (first_options, rest, restored_initial) = match restore {
            Some(session) if !session.windows.is_empty() => {
                let mut iter = session.windows.into_iter();
                let first = iter.next().unwrap();
                let mut first_options = window_options.clone();
                apply_session_overrides(&mut first_options, &first, restore_tabbing_id.as_deref());
                (first_options, iter.collect::<Vec<_>>(), true)
            },
            _ => (window_options, Vec::new(), false),
        };
        // Session restore is macOS-only (`mod session` is gated in main.rs), so
        // other platforms pass the CLI window options straight through.
        #[cfg(not(target_os = "macos"))]
        let first_options = window_options;

        #[cfg(target_os = "macos")]
        {
            let restored_resume_count = first_options.restored_resume_command.is_some() as usize
                + rest.iter().filter(|entry| entry.resume_command.is_some()).count();
            self.session_restore_pending = rest.len() + restored_resume_count;
        }

        #[cfg(target_os = "macos")]
        let first_resume_command = first_options.restored_resume_command.clone();

        let window_context = WindowContext::initial(
            event_loop,
            self.proxy.clone(),
            self.config.clone(),
            first_options,
        )?;

        self.gl_config = Some(window_context.display.gl_context().config());
        #[cfg(target_os = "macos")]
        {
            if restore_tabbing_id.is_some() {
                self.restore_tab_anchor = Some(window_context.id());
            }
            Self::start_tab_activity_polling(&mut self.scheduler, window_context.id());
            self.start_session_save_polling(window_context.id());
            self.start_budget_tick_polling(window_context.id());
            if let Some(cmd) = first_resume_command {
                Self::schedule_resume_command(&mut self.scheduler, window_context.id(), cmd);
            }
        }
        self.windows.insert(window_context.id(), window_context);

        // Dispatch a CreateWindow event for each remaining restored entry.
        // We can't call create_window directly here because the GL config
        // requires the initial window to have finished initializing first;
        // routing through the event loop handles that ordering.
        #[cfg(target_os = "macos")]
        for entry in rest {
            let mut opts = WindowOptions::default();
            apply_session_overrides(&mut opts, &entry, restore_tabbing_id.as_deref());
            let _ = self.proxy.send_event(Event::new(EventType::CreateWindow(opts), None));
        }

        #[cfg(target_os = "macos")]
        if !restored_initial {
            self.save_session();
        }

        Ok(())
    }

    /// Delete the saved session before it is restored. Only the session owner
    /// may: a second or one-off instance would delete the owner's file.
    #[cfg(target_os = "macos")]
    pub fn discard_saved_session(&self) {
        if self.session_owner.is_some() {
            crate::session::Session::clear();
        }
    }

    /// Returns true when the CLI invocation supplied options that should
    /// suppress session restoration (e.g. `alacritty -e cmd` or
    /// `--working-directory /foo`). We don't want a deliberate one-off
    /// command to be overridden by yesterday's restored windows.
    #[cfg(target_os = "macos")]
    fn cli_overrides_restore(opts: &WindowOptions) -> bool {
        opts.terminal_options.working_directory.is_some()
            || opts.terminal_options.command().is_some()
            || opts.window_identity.title.is_some()
    }

    /// Persist a snapshot of every open window to the macOS saved-state
    /// directory. Called whenever the window set or window state changes.
    ///
    /// Only the cheap per-window seed (pid, title, geometry) is collected
    /// here; the proc-tree walks, fd-table reads, log scans, and the JSON
    /// write happen on the session-save worker thread so the winit event
    /// loop never blocks on them.
    #[cfg(target_os = "macos")]
    fn save_session(&self) {
        if self.session_owner.is_none() {
            return;
        }
        if self.session_restore_pending > 0 {
            // spk-e2cc50347b54: a counter that never reaches zero silently
            // froze session.json for the app lifetime (spk-71339950e02a), so
            // a suppression that outlives the restore replay is logged once.
            let now = Instant::now();
            let since = self.session_save_skip_since.get().unwrap_or(now);
            self.session_save_skip_since.set(Some(since));
            if session_skip_warning_due(since, now, self.session_save_skip_warned.get()) {
                self.session_save_skip_warned.set(true);
                warn!(
                    "session saves suppressed for {}s: {} restore step(s) still pending, \
                     session.json is not being updated",
                    now.saturating_duration_since(since).as_secs(),
                    self.session_restore_pending,
                );
            }
            return;
        }
        self.session_save_skip_since.set(None);
        self.session_save_skip_warned.set(false);
        let mut contexts: Vec<_> = self.windows.values().collect();
        contexts.sort_by_cached_key(|wc| wc.display.window.session_tab_order());
        let windows = contexts.into_iter().map(|wc| wc.session_seed()).collect();
        self.session_save_worker.request(crate::session::SaveRequest {
            windows,
            ai_resume: self.config.ai_resume.clone(),
        });
    }

    /// Mark one restore replay unit complete.
    ///
    /// `session_restore_pending` intentionally tracks both deferred window
    /// creation and deferred resume-command injection. Without this, the
    /// final restored window could save a shell-only snapshot before
    /// `codex resume ...` is injected, overwriting the good persisted chat
    /// commands with blank tabs.
    #[cfg(target_os = "macos")]
    fn finish_restore_step(&mut self) {
        self.session_restore_pending = self.session_restore_pending.saturating_sub(1);
    }

    /// Schedule the periodic session-save tick. Hosted on a specific window
    /// since `TimerId` requires a `WindowId`; if that window closes we
    /// re-host on another remaining window from the close handler.
    #[cfg(target_os = "macos")]
    fn start_session_save_polling(&mut self, window_id: WindowId) {
        let timer_id = TimerId::new(Topic::SessionSave, window_id);
        if self.scheduler.scheduled(timer_id) {
            return;
        }
        let event = Event::new(EventType::SessionSaveTick, window_id);
        self.scheduler.schedule(event, std::time::Duration::from_secs(3), true, timer_id);
        self.session_save_host = Some(window_id);
    }

    /// Schedule the recurring tab-activity tick for a window (macOS).
    #[cfg(target_os = "macos")]
    fn start_tab_activity_polling(scheduler: &mut Scheduler, window_id: WindowId) {
        let timer_id = TimerId::new(Topic::TabActivity, window_id);
        if scheduler.scheduled(timer_id) {
            return;
        }
        let event = Event::new(EventType::TabActivityTick, window_id);
        scheduler.schedule(event, std::time::Duration::from_millis(500), true, timer_id);
    }

    /// Schedule the 1-second budget tick, hosted on the given window.
    /// Mirrors `start_session_save_polling`: if the host window closes,
    /// the close handler re-hosts onto another window so the timer
    /// survives single-window-close.
    #[cfg(target_os = "macos")]
    fn start_budget_tick_polling(&mut self, window_id: WindowId) {
        let timer_id = TimerId::new(Topic::BudgetTick, window_id);
        if self.scheduler.scheduled(timer_id) {
            return;
        }
        let event = Event::new(EventType::BudgetTick, window_id);
        self.scheduler.schedule(event, std::time::Duration::from_secs(1), true, timer_id);
        self.budget_tick_host = Some(window_id);
    }

    /// True when any current window has keyboard focus. Used by
    /// `BudgetTick` to decide whether to advance the counter.
    #[cfg(target_os = "macos")]
    fn any_window_focused(&self) -> bool {
        self.windows.values().any(|wc| wc.is_focused())
    }

    /// Usage-tracking half of `BudgetTick`: drives the focus state machine,
    /// hides the app when the background grace expires, advances the
    /// counter while active or in grace, and persists the state. Runs
    /// whenever `BudgetConfig::tracking_active`, independent of lockout.
    #[cfg(target_os = "macos")]
    fn budget_track_tick(&mut self, cfg: &crate::config::budget::BudgetConfig) {
        // The daemon shares this state (Arc<Mutex>), so its courtesy/extension
        // grants are already visible here. The re-read below is for the usage
        // and grants of other instances.
        let mut budget = self.budget.lock().unwrap_or_else(PoisonError::into_inner);

        let any_focused = self.any_window_focused();
        let now = std::time::Instant::now();
        // State machine — Active ↔ InGrace ↔ Hidden.
        let (next_state, hit_grace_expiry) = next_focus_state(
            self.app_focus_state,
            any_focused,
            now,
            cfg.hide_when_inactive,
            cfg.background_grace_seconds,
        );
        self.app_focus_state = next_state;

        if hit_grace_expiry {
            hide_app();
        }

        // Tick the counter while we're visible AND useful —
        // i.e. Active or InGrace. Hidden state does NOT count
        // (alacritty is not in front of the user).
        let before = budget.clone();
        let own_active = budget.active_seconds;
        budget.sync_from_disk(cfg);
        // Another instance counting this second already covers our grace, so
        // switching between instances does not bill the same second twice.
        let counted_elsewhere = budget.active_seconds > own_active;
        let counts = match self.app_focus_state {
            AppFocusState::Active => true,
            AppFocusState::InGrace(_) => !counted_elsewhere,
            AppFocusState::Hidden => false,
        };
        if counts {
            budget.tick(cfg, 1);
        } else {
            budget.refresh_day_boundary(cfg);
        }
        // The state is re-validated every second even when no
        // counter moved; stamp it so the daemon's /usage
        // payload keeps a fresh updated_at.
        budget.touch();
        // Persist every tick that changed a counted field —
        // the crash loss bound while time is being counted
        // stays ≤1s. Idle ticks (Hidden, nothing accrued)
        // skip the write except a ~60s updated_at heartbeat.
        let changed = !budget.same_persistent_state(&before);
        let heartbeat_due =
            self.budget_last_save.is_none_or(|at| at.elapsed() >= Duration::from_secs(60));
        if changed || heartbeat_due {
            budget.save();
            self.budget_last_save = Some(Instant::now());
        }
    }

    /// Schedule a one-shot delayed dispatch of a resume command into a
    /// restored window's PTY. The 500 ms delay gives the shell time to print
    /// its first prompt before we synthesise input — without it, the command
    /// would land in the shell's pre-prompt input buffer and may be ignored
    /// or mis-rendered.
    #[cfg(target_os = "macos")]
    fn schedule_resume_command(scheduler: &mut Scheduler, window_id: WindowId, command: String) {
        let timer_id = TimerId::new(Topic::ResumeCommand, window_id);
        if scheduler.scheduled(timer_id) {
            return;
        }
        let event = Event::new(EventType::ResumeCommand(command), window_id);
        // 2 s gives time for heavy zshrc setups to finish loading before the
        // synthesized command lands in the PTY. Anything <1 s tends to race
        // shell startup; the command ends up half-eaten by rc evaluation.
        scheduler.schedule(event, std::time::Duration::from_millis(2000), false, timer_id);
    }

    /// Create a new terminal window.
    pub fn create_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        options: WindowOptions,
    ) -> Result<(), Box<dyn Error>> {
        let gl_config = self.gl_config.as_ref().unwrap();

        // Override config with CLI/IPC options.
        let mut config_overrides = options.config_overrides();
        #[cfg(unix)]
        config_overrides.extend_from_slice(&self.global_ipc_options);
        let mut config = self.config.clone();
        config = config_overrides.override_config_rc(config);

        #[cfg(target_os = "macos")]
        let resume_command = options.restored_resume_command.clone();
        #[cfg(target_os = "macos")]
        let restored_from_session = options.restored_from_session;

        let window_context = match WindowContext::additional(
            gl_config,
            event_loop,
            self.proxy.clone(),
            config,
            options,
            config_overrides,
        ) {
            Ok(window_context) => window_context,
            Err(err) => {
                // A restored window that never opens still owes its window
                // step, plus its resume step if one was counted.
                #[cfg(target_os = "macos")]
                if restored_from_session {
                    self.finish_restore_step();
                    if resume_command.is_some() {
                        self.finish_restore_step();
                    }
                }
                return Err(err);
            },
        };

        #[cfg(target_os = "macos")]
        {
            Self::start_tab_activity_polling(&mut self.scheduler, window_context.id());
            // Ensure session-save timer exists somewhere (host may have
            // closed since last create).
            if self.session_save_host.is_none() {
                self.start_session_save_polling(window_context.id());
            }
            if self.budget_tick_host.is_none() {
                self.start_budget_tick_polling(window_context.id());
            }
            if let Some(cmd) = resume_command {
                Self::schedule_resume_command(&mut self.scheduler, window_context.id(), cmd);
            }
        }
        #[cfg(target_os = "macos")]
        if restored_from_session {
            if let Some(anchor) = self.restore_tab_anchor.and_then(|id| self.windows.get(&id)) {
                anchor.display.window.add_tabbed_window(&window_context.display.window);
            }
        }
        self.windows.insert(window_context.id(), window_context);
        #[cfg(target_os = "macos")]
        {
            if restored_from_session {
                self.finish_restore_step();
            } else {
                self.save_session();
            }
        }
        Ok(())
    }

    /// Run the event loop.
    ///
    /// The result is exit code generate from the loop.
    pub fn run(&mut self, event_loop: EventLoop<Event>) -> Result<(), Box<dyn Error>> {
        let result = event_loop.run_app(self);
        match self.initial_window_error.take() {
            Some(initial_window_error) => Err(initial_window_error),
            _ => result.map_err(Into::into),
        }
    }

    /// Check if an event is irrelevant and can be skipped.
    fn skip_window_event(event: &WindowEvent) -> bool {
        matches!(
            event,
            WindowEvent::KeyboardInput { is_synthetic: true, .. }
                | WindowEvent::ActivationTokenDone { .. }
                | WindowEvent::DoubleTapGesture { .. }
                | WindowEvent::TouchpadPressure { .. }
                | WindowEvent::RotationGesture { .. }
                | WindowEvent::CursorEntered { .. }
                | WindowEvent::PinchGesture { .. }
                | WindowEvent::AxisMotion { .. }
                | WindowEvent::PanGesture { .. }
                | WindowEvent::HoveredFileCancelled
                | WindowEvent::Destroyed
                | WindowEvent::ThemeChanged(_)
                | WindowEvent::HoveredFile(_)
                | WindowEvent::Moved(_)
        )
    }
}

impl ApplicationHandler<Event> for Processor {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if cause != StartCause::Init || self.cli_options.daemon {
            return;
        }

        if let Some(window_options) = self.initial_window_options.take() {
            if let Err(err) = self.create_initial_window(event_loop, window_options) {
                self.initial_window_error = Some(err);
                event_loop.exit();
                return;
            }
        }

        info!("Initialisation complete");
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.config.debug.print_events {
            info!(target: LOG_TARGET_WINIT, "{event:?}");
        }

        // Ignore all events we do not care about.
        if Self::skip_window_event(&event) {
            return;
        }

        let window_context = match self.windows.get_mut(&window_id) {
            Some(window_context) => window_context,
            None => return,
        };

        let is_redraw = matches!(event, WindowEvent::RedrawRequested);

        window_context.handle_event(
            #[cfg(target_os = "macos")]
            _event_loop,
            &self.proxy,
            &mut self.clipboard,
            &mut self.scheduler,
            WinitEvent::WindowEvent { window_id, event },
        );

        if is_redraw {
            window_context.draw(&mut self.scheduler);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Event) {
        if self.config.debug.print_events {
            info!(target: LOG_TARGET_WINIT, "{event:?}");
        }

        // Handle events which don't mandate the WindowId.
        match (event.payload, event.window_id.as_ref()) {
            // Process IPC config update.
            #[cfg(unix)]
            (EventType::IpcConfig(ipc_config), window_id) => {
                // Try and parse options as toml.
                let mut options = ParsedOptions::from_options(&ipc_config.options);

                // Override IPC config for each window with matching ID.
                for (_, window_context) in self
                    .windows
                    .iter_mut()
                    .filter(|(id, _)| window_id.is_none() || window_id == Some(*id))
                {
                    if ipc_config.reset {
                        window_context.reset_window_config(self.config.clone());
                    } else {
                        window_context.add_window_config(self.config.clone(), &options);
                    }
                }

                // Persist global options for future windows.
                if window_id.is_none() {
                    if ipc_config.reset {
                        self.global_ipc_options.clear();
                    } else {
                        self.global_ipc_options.append(&mut options);
                    }
                }
            },
            // Process IPC config requests.
            #[cfg(unix)]
            (EventType::IpcGetConfig(stream), window_id) => {
                // Get the config for the requested window ID.
                let config = match self.windows.iter().find(|(id, _)| window_id == Some(*id)) {
                    Some((_, window_context)) => window_context.config(),
                    None => &self.global_ipc_options.override_config_rc(self.config.clone()),
                };

                // Convert config to JSON format.
                let config_json = match serde_json::to_string(&config) {
                    Ok(config_json) => config_json,
                    Err(err) => {
                        error!("Failed config serialization: {err}");
                        return;
                    },
                };

                // Send JSON config to the socket.
                if let Ok(mut stream) = stream.try_clone() {
                    ipc::send_reply(&mut stream, SocketReply::GetConfig(config_json));
                }
            },
            (EventType::ConfigReload(path), _) => {
                // Clear config logs from message bar for all terminals.
                for window_context in self.windows.values_mut() {
                    if !window_context.message_buffer.is_empty() {
                        window_context.message_buffer.remove_target(LOG_TARGET_CONFIG);
                        window_context.display.pending_update.dirty = true;
                    }
                }

                // Load config and update each terminal.
                if let Ok(config) = config::reload(&path, &mut self.cli_options) {
                    self.config = Rc::new(config);

                    // Publish the reloaded [budget] policy to the HTTP
                    // daemon so its wire payload (cap, courtesy sizes,
                    // blocked math) tracks the live config.
                    #[cfg(target_os = "macos")]
                    {
                        *self
                            .budget_config_shared
                            .write()
                            .unwrap_or_else(PoisonError::into_inner) = self.config.budget.clone();
                    }

                    // Restart config monitor if imports changed.
                    if let Some(monitor) = self.config_monitor.take() {
                        let paths = &self.config.config_paths;
                        self.config_monitor = if monitor.needs_restart(paths) {
                            monitor.shutdown();
                            ConfigMonitor::new(paths.clone(), self.proxy.clone())
                        } else {
                            Some(monitor)
                        };
                    }

                    for window_context in self.windows.values_mut() {
                        window_context.update_config(self.config.clone());
                    }
                }
            },
            // Periodic session snapshot (macOS only).
            #[cfg(target_os = "macos")]
            (EventType::SessionSaveTick, _) => {
                self.save_session();
            },
            // Grant the once-per-day courtesy extension on the
            // budget. Dispatched from the input layer via the
            // Cmd+Shift+Ctrl+E keybinding; we route it through the event
            // loop because the input handler doesn't have access to the
            // Processor's Budget directly.
            #[cfg(target_os = "macos")]
            (EventType::GrantCourtesy, _) => {
                let mut budget = self.budget.lock().unwrap_or_else(PoisonError::into_inner);
                let granted = budget.grant_courtesy(&self.config.budget);
                if granted {
                    budget.save();
                }
                // The daemon's POST /courtesy performs the grant on the
                // shared state itself and dispatches this event purely to
                // refresh the UI — so also push when a courtesy is already
                // in effect, not only when this call granted it.
                if granted || budget.courtesy_active(&self.config.budget) {
                    // Immediately push the unlocked state to every window
                    // so the lock indicator + overlay clear without
                    // waiting for the next tick.
                    let reason = budget.block_status(&self.config.budget);
                    let unlock = budget.seconds_until_unlock(&self.config.budget);
                    let still_blocked = reason.is_some();
                    let weekly_extension_available = budget
                        .weekly_extension_available(&self.config.budget)
                        && matches!(reason, Some(crate::budget::BlockReason::BudgetExhausted));
                    let weekly_extension_remaining_seconds =
                        budget.weekly_extension_remaining_seconds(&self.config.budget);
                    let weekly_extension_visible =
                        matches!(reason, Some(crate::budget::BlockReason::BudgetExhausted));
                    for wc in self.windows.values_mut() {
                        wc.display.budget_blocked = still_blocked;
                        wc.display.budget_unlock_seconds = unlock;
                        wc.display.apply_tab_title();
                        if still_blocked {
                            // Sleep window still active — re-render overlay
                            // with courtesy_available=false (it's spent).
                            wc.display.window.show_lockout_overlay(
                                unlock,
                                false,
                                self.config.budget.courtesy_seconds,
                                weekly_extension_visible,
                                weekly_extension_available,
                                weekly_extension_remaining_seconds,
                            );
                        } else {
                            wc.display.window.hide_lockout_overlay();
                        }
                    }
                }
            },
            // Grant one weekly one-hour extension. Dispatched from the
            // lockout overlay button or Cmd+Shift+Ctrl+W.
            #[cfg(target_os = "macos")]
            (EventType::GrantWeeklyExtension, _) => {
                let mut budget = self.budget.lock().unwrap_or_else(PoisonError::into_inner);
                let granted = budget.grant_weekly_extension(&self.config.budget).is_ok();
                if granted {
                    budget.save();
                }
                // As with GrantCourtesy: the daemon grants on the shared
                // state and dispatches this event for the UI push only.
                if granted || budget.weekly_extension_active(&self.config.budget) {
                    let reason = budget.block_status(&self.config.budget);
                    let unlock = budget.seconds_until_unlock(&self.config.budget);
                    let still_blocked = reason.is_some();
                    let courtesy_available = self.config.budget.allow_courtesy
                        && self.config.budget.courtesy_seconds > 0
                        && !budget.courtesy_used
                        && matches!(reason, Some(crate::budget::BlockReason::BudgetExhausted));
                    let weekly_extension_available = budget
                        .weekly_extension_available(&self.config.budget)
                        && matches!(reason, Some(crate::budget::BlockReason::BudgetExhausted));
                    let weekly_extension_remaining_seconds =
                        budget.weekly_extension_remaining_seconds(&self.config.budget);
                    let weekly_extension_visible =
                        matches!(reason, Some(crate::budget::BlockReason::BudgetExhausted));
                    for wc in self.windows.values_mut() {
                        wc.display.budget_blocked = still_blocked;
                        wc.display.budget_unlock_seconds = unlock;
                        wc.display.apply_tab_title();
                        if still_blocked {
                            wc.display.window.show_lockout_overlay(
                                unlock,
                                courtesy_available,
                                self.config.budget.courtesy_seconds,
                                weekly_extension_visible,
                                weekly_extension_available,
                                weekly_extension_remaining_seconds,
                            );
                        } else {
                            wc.display.window.hide_lockout_overlay();
                        }
                    }
                }
            },
            // 1-second budget tick (macOS only). Drives the focus state
            // machine, advances the counter while active or in grace, and
            // triggers NSApp.hide() when the background grace expires.
            #[cfg(target_os = "macos")]
            // Focus-budget block is user-locked; keep its branch order untouched.
            #[allow(clippy::if_not_else)]
            (EventType::BudgetTick, _) => {
                let cfg = self.config.budget.clone();
                // Tracking (focus state, hide-after-grace, counter) runs
                // independently of enforcement; `enabled` implies it.
                if cfg.tracking_active() {
                    self.budget_track_tick(&cfg);
                } else {
                    // Restart the state machine fresh if tracking resumes,
                    // so a stale InGrace instant can't hide the app at once.
                    self.app_focus_state = AppFocusState::Active;
                }
                if !cfg.enabled {
                    // Enforcement off: clear any active lockout state.
                    for wc in self.windows.values_mut() {
                        let was_blocked = wc.display.budget_blocked;
                        wc.display.budget_blocked = false;
                        wc.display.budget_unlock_seconds = 0;
                        if was_blocked {
                            wc.display.apply_tab_title();
                            wc.display.window.hide_lockout_overlay();
                        }
                    }
                } else {
                    // The daemon shares this state (Arc<Mutex>), so its
                    // courtesy/extension grants are already visible here —
                    // no per-tick disk re-read is needed.
                    let budget = self.budget.lock().unwrap_or_else(PoisonError::into_inner);

                    // Push current block state to every window so the
                    // input handler can filter keystrokes + the tab-title
                    // composer can show the 🔒 countdown.
                    let reason = budget.block_status(&cfg);
                    let unlock = budget.seconds_until_unlock(&cfg);
                    let blocked = reason.is_some();
                    let courtesy_available = cfg.allow_courtesy
                        && cfg.courtesy_seconds > 0
                        && !budget.courtesy_used
                        && matches!(reason, Some(crate::budget::BlockReason::BudgetExhausted));
                    let weekly_extension_available = budget.weekly_extension_available(&cfg)
                        && matches!(reason, Some(crate::budget::BlockReason::BudgetExhausted));
                    let weekly_extension_remaining_seconds =
                        budget.weekly_extension_remaining_seconds(&cfg);
                    let weekly_extension_visible =
                        matches!(reason, Some(crate::budget::BlockReason::BudgetExhausted));
                    for wc in self.windows.values_mut() {
                        let was_blocked = wc.display.budget_blocked;
                        wc.display.budget_blocked = blocked;
                        wc.display.budget_unlock_seconds = unlock;
                        // Re-apply tab title each second so the countdown
                        // updates while locked, AND on the transition out
                        // of lock (so 🔒 prefix clears immediately).
                        if blocked || was_blocked {
                            wc.display.apply_tab_title();
                        }
                        // Drive the NSView lockout overlay — install or
                        // refresh while blocked, remove when block lifts.
                        if blocked {
                            wc.display.window.show_lockout_overlay(
                                unlock,
                                courtesy_available,
                                cfg.courtesy_seconds,
                                weekly_extension_visible,
                                weekly_extension_available,
                                weekly_extension_remaining_seconds,
                            );
                        } else if was_blocked {
                            wc.display.window.hide_lockout_overlay();
                        }
                    }
                }
            },
            // Delayed dispatch of a resume command into a restored window
            // (macOS only). Synthesises the saved shell command as PTY input
            // so the shell sees it exactly as if the user had typed it.
            #[cfg(target_os = "macos")]
            (EventType::ResumeCommand(cmd), Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    let mut bytes = cmd.clone().into_bytes();
                    bytes.push(b'\n');
                    window_context.send_pty_bytes(bytes);
                }
                self.finish_restore_step();
            },
            // Create a new terminal window.
            (EventType::CreateWindow(options), _) => {
                // XXX Ensure that no context is current when creating a new window,
                // otherwise it may lock the backing buffer of the
                // surface of current context when asking
                // e.g. EGL on Wayland to create a new context.
                for window_context in self.windows.values_mut() {
                    window_context.display.make_not_current();
                }

                if self.gl_config.is_none() {
                    // Handle initial window creation in daemon mode.
                    if let Err(err) = self.create_initial_window(event_loop, options) {
                        self.initial_window_error = Some(err);
                        event_loop.exit();
                    }
                } else if let Err(err) = self.create_window(event_loop, options) {
                    error!("Could not open window: {err:?}");
                }
            },
            // Shutdown all windows.
            #[cfg(unix)]
            (EventType::Shutdown, _) => event_loop.exit(),
            // Process events affecting all windows.
            (payload, None) => {
                let event = WinitEvent::UserEvent(Event::new(payload, None));
                for window_context in self.windows.values_mut() {
                    window_context.handle_event(
                        #[cfg(target_os = "macos")]
                        event_loop,
                        &self.proxy,
                        &mut self.clipboard,
                        &mut self.scheduler,
                        event.clone(),
                    );
                }
            },
            (EventType::Terminal(TerminalEvent::Wakeup), Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.dirty = true;
                    if window_context.display.window.has_frame {
                        window_context.display.window.request_redraw();
                    }
                }
            },
            (EventType::Terminal(TerminalEvent::Exit), Some(window_id)) => {
                // Remove the closed terminal.
                let window_context = match self.windows.entry(*window_id) {
                    // Don't exit when terminal exits if user asked to hold the window.
                    Entry::Occupied(window_context)
                        if !window_context.get().display.window.hold =>
                    {
                        window_context.remove()
                    },
                    _ => return,
                };

                // A restored window closed inside the resume delay drops its
                // ResumeCommand timer below; complete that restore step here
                // or saves stay disabled for the rest of the app's lifetime.
                #[cfg(target_os = "macos")]
                if self
                    .scheduler
                    .scheduled(TimerId::new(Topic::ResumeCommand, window_context.id()))
                {
                    self.finish_restore_step();
                }

                // Unschedule pending events.
                self.scheduler.unschedule_window(window_context.id());

                // Drop any lockout overlay registry entry for the closed
                // window. Without this the entry leaks, and if AppKit
                // recycles the NSWindow address for a new window,
                // install_or_update would take the update-in-place branch
                // for a dead view hierarchy (no overlay, input still
                // filtered). The removed context still owns its winit
                // window here, so the handle resolves the same key.
                #[cfg(target_os = "macos")]
                window_context.display.window.hide_lockout_overlay();

                // If the closed window was hosting the session-save timer,
                // re-host on any remaining window so saves continue.
                #[cfg(target_os = "macos")]
                if self.session_save_host == Some(window_context.id()) {
                    self.session_save_host = None;
                    if let Some(&next_host) = self.windows.keys().next() {
                        self.start_session_save_polling(next_host);
                    }
                }

                // Same dance for the budget ticker — must survive single-
                // window-close so the cap keeps counting.
                #[cfg(target_os = "macos")]
                if self.budget_tick_host == Some(window_context.id()) {
                    self.budget_tick_host = None;
                    if let Some(&next_host) = self.windows.keys().next() {
                        self.start_budget_tick_polling(next_host);
                    }
                }

                // Shutdown if no more terminals are open.
                if self.windows.is_empty() && !self.cli_options.daemon {
                    // User explicitly closed every window — clear the saved
                    // session so a fresh launch doesn't restore stale state.
                    // Multi-window close-cascade from Cmd+Q lands here too;
                    // we intentionally preserve the previous (still-populated)
                    // snapshot in that case because the most recent save
                    // happened just before the cascade began.
                    #[cfg(target_os = "macos")]
                    {
                        // Differentiate "user closed all manually" from
                        // "Cmd+Q cascade": with Cmd+Q the close events arrive
                        // back-to-back without a periodic save in between,
                        // so the snapshot still has multiple windows. We
                        // can't easily tell here, so leave the snapshot.
                    }
                    // Write ref tests of last window to disk.
                    if self.config.debug.ref_test {
                        window_context.write_ref_test_results();
                    }

                    event_loop.exit();
                }
            },
            // NOTE: This event bypasses batching to minimize input latency.
            (EventType::Frame, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.display.window.has_frame = true;
                    if window_context.dirty {
                        window_context.display.window.request_redraw();
                    }
                }
            },
            (payload, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.handle_event(
                        #[cfg(target_os = "macos")]
                        event_loop,
                        &self.proxy,
                        &mut self.clipboard,
                        &mut self.scheduler,
                        WinitEvent::UserEvent(Event::new(payload, *window_id)),
                    );
                }
            },
        };
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.config.debug.print_events {
            info!(target: LOG_TARGET_WINIT, "About to wait");
        }

        // Dispatch event to all windows.
        for window_context in self.windows.values_mut() {
            window_context.handle_event(
                #[cfg(target_os = "macos")]
                event_loop,
                &self.proxy,
                &mut self.clipboard,
                &mut self.scheduler,
                WinitEvent::AboutToWait,
            );
        }

        // Update the scheduler after event processing to ensure
        // the event loop deadline is as accurate as possible.
        let control_flow = match self.scheduler.update() {
            Some(instant) => ControlFlow::WaitUntil(instant),
            None => ControlFlow::Wait,
        };
        event_loop.set_control_flow(control_flow);
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if self.config.debug.print_events {
            info!("Exiting the event loop");
        }

        match self.gl_config.take().map(|config| config.display()) {
            #[cfg(not(target_os = "macos"))]
            Some(glutin::display::Display::Egl(display)) => {
                // Ensure that all the windows are dropped, so the destructors for
                // Renderer and contexts ran.
                self.windows.clear();

                // SAFETY: the display is being destroyed after destroying all the
                // windows, thus no attempt to access the EGL state will be made.
                unsafe {
                    display.terminate();
                }
            },
            _ => (),
        }

        // SAFETY: The clipboard must be dropped before the event loop, so use the nop clipboard
        // as a safe placeholder.
        self.clipboard = Clipboard::new_nop();
    }
}

/// Override a [`WindowOptions`] with values from a persisted session entry.
#[cfg(target_os = "macos")]
fn apply_session_overrides(
    opts: &mut WindowOptions,
    entry: &crate::session::WindowState,
    tabbing_id: Option<&str>,
) {
    opts.restored_from_session = true;
    if let Some(tabbing_id) = tabbing_id {
        opts.window_tabbing_id = Some(tabbing_id.to_string());
    }
    if entry.working_directory.is_dir() {
        opts.terminal_options.working_directory = Some(entry.working_directory.clone());
    }
    // Do not replay persisted AppKit tabbing identifiers. They are runtime
    // tokens, not durable session state, and can abort during macOS restore.
    if let Some(title) = entry.tab_title.as_ref().filter(|t| !t.is_empty()) {
        opts.restored_tab_title = Some(title.clone());
    }
    if let Some(size) = entry.size {
        opts.restored_size = Some(size);
    }
    if let Some(position) = entry.position {
        opts.restored_position = Some(position);
    }
    opts.restored_resume_command = entry.resume_command.clone();
}

#[cfg(target_os = "macos")]
fn fresh_restore_tabbing_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("alacritty-restore-{}-{nanos}", std::process::id())
}

/// Alacritty events.
#[derive(Debug, Clone)]
pub struct Event {
    /// Limit event to a specific window.
    window_id: Option<WindowId>,

    /// Event payload.
    payload: EventType,
}

impl Event {
    pub fn new<I: Into<Option<WindowId>>>(payload: EventType, window_id: I) -> Self {
        Self { window_id: window_id.into(), payload }
    }
}

impl From<Event> for WinitEvent<Event> {
    fn from(event: Event) -> Self {
        WinitEvent::UserEvent(event)
    }
}

/// Alacritty events.
#[derive(Debug, Clone)]
pub enum EventType {
    Terminal(TerminalEvent),
    ConfigReload(PathBuf),
    Message(Message),
    Scroll(Scroll),
    CreateWindow(WindowOptions),
    #[cfg(unix)]
    IpcConfig(IpcConfig),
    #[cfg(unix)]
    IpcGetConfig(Arc<UnixStream>),
    BlinkCursor,
    BlinkCursorTimeout,
    SearchNext,
    #[cfg(unix)]
    Shutdown,
    Frame,
    /// Periodic poll of PTY foreground process to update tab activity (macOS).
    #[cfg(target_os = "macos")]
    TabActivityTick,
    /// Periodic session snapshot for window restoration (macOS).
    #[cfg(target_os = "macos")]
    SessionSaveTick,
    /// Delayed shell command to dispatch into a restored window's PTY once
    /// its shell is ready. Carries the literal command string (no trailing
    /// newline — the handler appends one).
    #[cfg(target_os = "macos")]
    ResumeCommand(String),
    /// Recurring 1-second tick for the daily-usage budget. Increments
    /// active-time when any Alacritty window is focused; checks the block
    /// status and triggers the lockout overlay when the cap is hit or the
    /// 02:00–08:00 sleep window opens.
    #[cfg(target_os = "macos")]
    BudgetTick,
    /// User-initiated request to spend the daily courtesy
    /// extension. Dispatched from `Action::GrantCourtesy` (default
    /// keybinding Cmd+Shift+Ctrl+E).
    #[cfg(target_os = "macos")]
    GrantCourtesy,
    /// User-initiated request to spend one weekly one-hour extension.
    /// Dispatched from `Action::GrantWeeklyExtension` (default keybinding
    /// Cmd+Shift+Ctrl+W).
    #[cfg(target_os = "macos")]
    GrantWeeklyExtension,
}

impl From<TerminalEvent> for EventType {
    fn from(event: TerminalEvent) -> Self {
        Self::Terminal(event)
    }
}

/// Regex search state.
pub struct SearchState {
    /// Search direction.
    pub direction: Direction,

    /// Current position in the search history.
    pub history_index: Option<usize>,

    /// Change in display offset since the beginning of the search.
    display_offset_delta: i32,

    /// Search origin in viewport coordinates relative to original display offset.
    origin: Point,

    /// Focused match during active search.
    focused_match: Option<Match>,

    /// Search regex and history.
    ///
    /// During an active search, the first element is the user's current input.
    ///
    /// While going through history, the [`SearchState::history_index`] will point to the element
    /// in history which is currently being previewed.
    history: VecDeque<String>,

    /// Compiled search automatons.
    dfas: Option<RegexSearch>,
}

impl SearchState {
    /// Search regex text if a search is active.
    pub fn regex(&self) -> Option<&String> {
        self.history_index.and_then(|index| self.history.get(index))
    }

    /// Direction of the search from the search origin.
    pub fn direction(&self) -> Direction {
        self.direction
    }

    /// Focused match during vi-less search.
    pub fn focused_match(&self) -> Option<&Match> {
        self.focused_match.as_ref()
    }

    /// Clear the focused match.
    pub fn clear_focused_match(&mut self) {
        self.focused_match = None;
    }

    /// Active search dfas.
    pub fn dfas(&mut self) -> Option<&mut RegexSearch> {
        self.dfas.as_mut()
    }

    /// Search regex text if a search is active.
    fn regex_mut(&mut self) -> Option<&mut String> {
        self.history_index.and_then(move |index| self.history.get_mut(index))
    }
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            direction: Direction::Right,
            display_offset_delta: Default::default(),
            focused_match: Default::default(),
            history_index: Default::default(),
            history: Default::default(),
            origin: Default::default(),
            dfas: Default::default(),
        }
    }
}

/// Tab rename prompt state.
///
/// Used on macOS only — when active, keystrokes update the NSWindowTab title
/// directly, providing inline visual feedback without a separate rendered overlay.
#[derive(Debug, Default)]
pub struct RenameTabState {
    /// Whether a rename prompt is currently active.
    pub active: bool,
    /// Current input buffer being typed.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub input: String,
    /// Effective tab title prior to entering rename mode, restored on cancel.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub previous_title: Option<String>,
}

impl RenameTabState {
    #[allow(dead_code)]
    pub fn active(&self) -> bool {
        self.active
    }
}

/// Vi inline search state.
pub struct InlineSearchState {
    /// Whether inline search is currently waiting for search character input.
    pub char_pending: bool,
    pub character: Option<char>,

    direction: Direction,
    stop_short: bool,
}

impl Default for InlineSearchState {
    fn default() -> Self {
        Self {
            direction: Direction::Right,
            char_pending: Default::default(),
            stop_short: Default::default(),
            character: Default::default(),
        }
    }
}

pub struct ActionContext<'a, N, T> {
    pub notifier: &'a mut N,
    pub terminal: &'a mut Term<T>,
    pub clipboard: &'a mut Clipboard,
    pub mouse: &'a mut Mouse,
    pub touch: &'a mut TouchPurpose,
    pub modifiers: &'a mut Modifiers,
    pub display: &'a mut Display,
    pub message_buffer: &'a mut MessageBuffer,
    pub config: &'a UiConfig,
    pub cursor_blink_timed_out: &'a mut bool,
    pub prev_bell_cmd: &'a mut Option<Instant>,
    #[cfg(target_os = "macos")]
    pub event_loop: &'a ActiveEventLoop,
    pub event_proxy: &'a EventLoopProxy<Event>,
    pub scheduler: &'a mut Scheduler,
    pub search_state: &'a mut SearchState,
    pub inline_search_state: &'a mut InlineSearchState,
    pub rename_tab_state: &'a mut RenameTabState,
    pub dirty: &'a mut bool,
    pub occluded: &'a mut bool,
    pub preserve_title: bool,
    #[cfg(not(windows))]
    pub master_fd: RawFd,
    #[cfg(not(windows))]
    pub shell_pid: u32,
}

impl<'a, N: Notify + 'a, T: EventListener> input::ActionContext<T> for ActionContext<'a, N, T> {
    #[inline]
    fn write_to_pty<B: Into<Cow<'static, [u8]>>>(&self, val: B) {
        self.notifier.notify(val);
    }

    /// Request a redraw.
    #[inline]
    fn mark_dirty(&mut self) {
        *self.dirty = true;
    }

    #[inline]
    fn size_info(&self) -> SizeInfo {
        self.display.size_info
    }

    fn scroll(&mut self, scroll: Scroll) {
        let old_offset = self.terminal.grid().display_offset() as i32;

        let old_vi_cursor = self.terminal.vi_mode_cursor;
        self.terminal.scroll_display(scroll);

        let lines_changed = old_offset - self.terminal.grid().display_offset() as i32;

        // Keep track of manual display offset changes during search.
        if self.search_active() {
            self.search_state.display_offset_delta += lines_changed;
        }

        let vi_mode = self.terminal.mode().contains(TermMode::VI);

        // Update selection.
        if vi_mode && self.terminal.selection.as_ref().is_some_and(|s| !s.is_empty()) {
            self.update_selection(self.terminal.vi_mode_cursor.point, Side::Right);
        } else if !self.mouse.scrollbar_dragging
            && (self.mouse.left_button_state == ElementState::Pressed
                || self.mouse.right_button_state == ElementState::Pressed)
        {
            let display_offset = self.terminal.grid().display_offset();
            let point = self.mouse.point(&self.size_info(), display_offset);
            self.update_selection(point, self.mouse.cell_side);
        }

        // Scrolling inside Vi mode moves the cursor, so start typing.
        if vi_mode {
            self.on_typing_start();
        }

        // Update dirty if actually scrolled or moved Vi cursor in Vi mode.
        *self.dirty |=
            lines_changed != 0 || (vi_mode && old_vi_cursor != self.terminal.vi_mode_cursor);
    }

    // Copy text selection.
    fn copy_selection(&mut self, ty: ClipboardType) {
        let text = match self.terminal.selection_to_string().filter(|s| !s.is_empty()) {
            Some(text) => text,
            None => return,
        };

        if ty == ClipboardType::Selection && self.config.selection.save_to_clipboard {
            self.clipboard.store(ClipboardType::Clipboard, text.clone());
        }
        self.clipboard.store(ty, text);
    }

    fn selection_is_empty(&self) -> bool {
        self.terminal.selection.as_ref().is_none_or(Selection::is_empty)
    }

    fn clear_selection(&mut self) {
        // Clear the selection on the terminal.
        let selection = self.terminal.selection.take();
        // Mark the terminal as dirty when selection wasn't empty.
        *self.dirty |= selection.is_some_and(|s| !s.is_empty());
    }

    fn update_selection(&mut self, mut point: Point, side: Side) {
        let mut selection = match self.terminal.selection.take() {
            Some(selection) => selection,
            None => return,
        };

        // Treat motion over message bar like motion over the last line.
        point.line = min(point.line, self.terminal.bottommost_line());

        // Update selection.
        selection.update(point, side);

        // Move vi cursor and expand selection.
        if self.terminal.mode().contains(TermMode::VI) && !self.search_active() {
            self.terminal.vi_mode_cursor.point = point;
            selection.include_all();
        }

        self.terminal.selection = Some(selection);
        *self.dirty = true;
    }

    fn start_selection(&mut self, ty: SelectionType, point: Point, side: Side) {
        self.terminal.selection = Some(Selection::new(ty, point, side));
        *self.dirty = true;

        self.copy_selection(ClipboardType::Selection);
    }

    fn toggle_selection(&mut self, ty: SelectionType, point: Point, side: Side) {
        match &mut self.terminal.selection {
            Some(selection) if selection.ty == ty && !selection.is_empty() => {
                self.clear_selection();
            },
            Some(selection) if !selection.is_empty() => {
                selection.ty = ty;
                *self.dirty = true;

                self.copy_selection(ClipboardType::Selection);
            },
            _ => self.start_selection(ty, point, side),
        }
    }

    #[inline]
    fn mouse_mode(&self) -> bool {
        self.terminal.mode().intersects(TermMode::MOUSE_MODE)
            && !self.terminal.mode().contains(TermMode::VI)
    }

    #[inline]
    fn mouse_mut(&mut self) -> &mut Mouse {
        self.mouse
    }

    #[inline]
    fn mouse(&self) -> &Mouse {
        self.mouse
    }

    #[inline]
    fn touch_purpose(&mut self) -> &mut TouchPurpose {
        self.touch
    }

    #[inline]
    fn modifiers(&mut self) -> &mut Modifiers {
        self.modifiers
    }

    #[inline]
    fn window(&mut self) -> &mut Window {
        &mut self.display.window
    }

    #[inline]
    fn display(&mut self) -> &mut Display {
        self.display
    }

    #[inline]
    fn terminal(&self) -> &Term<T> {
        self.terminal
    }

    #[inline]
    fn terminal_mut(&mut self) -> &mut Term<T> {
        self.terminal
    }

    fn spawn_new_instance(&mut self) {
        let mut env_args = env::args();
        let alacritty = env_args.next().unwrap();

        let mut args: Vec<String> = Vec::new();

        // Reuse the arguments passed to Alacritty for the new instance.
        #[allow(clippy::while_let_on_iterator)]
        while let Some(arg) = env_args.next() {
            // New instances shouldn't inherit command.
            if arg == "-e" || arg == "--command" {
                break;
            }

            // On unix, the working directory of the foreground shell is used by `start_daemon`.
            #[cfg(not(windows))]
            if arg == "--working-directory" {
                let _ = env_args.next();
                continue;
            }

            args.push(arg);
        }

        self.spawn_daemon(&alacritty, &args);
    }

    #[cfg(not(windows))]
    fn create_new_window(&mut self, #[cfg(target_os = "macos")] tabbing_id: Option<String>) {
        let mut options = WindowOptions::default();
        options.terminal_options.working_directory =
            foreground_process_path(self.master_fd, self.shell_pid).ok();

        #[cfg(target_os = "macos")]
        {
            options.window_tabbing_id = tabbing_id;
        }

        let _ = self.event_proxy.send_event(Event::new(EventType::CreateWindow(options), None));
    }

    #[cfg(windows)]
    fn create_new_window(&mut self) {
        let _ = self
            .event_proxy
            .send_event(Event::new(EventType::CreateWindow(WindowOptions::default()), None));
    }

    fn spawn_daemon<I, S>(&self, program: &str, args: I)
    where
        I: IntoIterator<Item = S> + Debug + Copy,
        S: AsRef<OsStr>,
    {
        #[cfg(not(windows))]
        let result = spawn_daemon(program, args, self.master_fd, self.shell_pid);
        #[cfg(windows)]
        let result = spawn_daemon(program, args);

        match result {
            Ok(_) => debug!("Launched {program} with args {args:?}"),
            Err(err) => warn!("Unable to launch {program} with args {args:?}: {err}"),
        }
    }

    fn change_font_size(&mut self, delta: f32) {
        // Round to pick integral px steps, since fonts look better on them.
        let new_size = self.display.font_size.as_px().round() + delta;
        self.display.font_size = FontSize::from_px(new_size);
        let font = self.config.font.clone().with_size(self.display.font_size);
        self.display.pending_update.set_font(font);
    }

    fn reset_font_size(&mut self) {
        let scale_factor = self.display.window.scale_factor as f32;
        self.display.font_size = self.config.font.size().scale(scale_factor);
        self.display
            .pending_update
            .set_font(self.config.font.clone().with_size(self.display.font_size));
    }

    #[inline]
    fn pop_message(&mut self) {
        if !self.message_buffer.is_empty() {
            self.display.pending_update.dirty = true;
            self.message_buffer.pop();
        }
    }

    #[inline]
    fn start_search(&mut self, direction: Direction) {
        // Only create new history entry if the previous regex wasn't empty.
        if self.search_state.history.front().is_none_or(|regex| !regex.is_empty()) {
            self.search_state.history.push_front(String::new());
            self.search_state.history.truncate(MAX_SEARCH_HISTORY_SIZE);
        }

        self.search_state.history_index = Some(0);
        self.search_state.direction = direction;
        self.search_state.focused_match = None;

        // Store original search position as origin and reset location.
        if self.terminal.mode().contains(TermMode::VI) {
            self.search_state.origin = self.terminal.vi_mode_cursor.point;
            self.search_state.display_offset_delta = 0;

            // Adjust origin for content moving upward on search start.
            if self.terminal.grid().cursor.point.line + 1 == self.terminal.screen_lines() {
                self.search_state.origin.line -= 1;
            }
        } else {
            let viewport_top = Line(-(self.terminal.grid().display_offset() as i32)) - 1;
            let viewport_bottom = viewport_top + self.terminal.bottommost_line();
            let last_column = self.terminal.last_column();
            self.search_state.origin = match direction {
                Direction::Right => Point::new(viewport_top, Column(0)),
                Direction::Left => Point::new(viewport_bottom, last_column),
            };
        }

        // Remove vi mode IME inhibitor, so the user can input the target character.
        self.window().set_ime_inhibitor(ImeInhibitor::VI, false);

        self.display.damage_tracker.frame().mark_fully_damaged();
        self.display.pending_update.dirty = true;
    }

    #[inline]
    fn start_seeded_search(&mut self, direction: Direction, text: String) {
        let origin = self.terminal.vi_mode_cursor.point;

        // Start new search.
        self.clear_selection();
        self.start_search(direction);

        // Enter initial selection text.
        for c in text.chars() {
            if let '$' | '('..='+' | '?' | '['..='^' | '{'..='}' = c {
                self.search_input('\\');
            }
            self.search_input(c);
        }

        // Leave search mode.
        self.confirm_search();

        if !self.terminal.mode().contains(TermMode::VI) {
            return;
        }

        // Find the target vi cursor point by going to the next match to the right of the origin,
        // then jump to the next search match in the target direction.
        let target = self.search_next(origin, Direction::Right, Side::Right).and_then(|rm| {
            let regex_match = match direction {
                Direction::Right => {
                    let origin = rm.end().add(self.terminal, Boundary::None, 1);
                    self.search_next(origin, Direction::Right, Side::Left)?
                },
                Direction::Left => {
                    let origin = rm.start().sub(self.terminal, Boundary::None, 1);
                    self.search_next(origin, Direction::Left, Side::Left)?
                },
            };
            Some(*regex_match.start())
        });

        // Move the vi cursor to the target position.
        if let Some(target) = target {
            self.terminal_mut().vi_goto_point(target);
            self.mark_dirty();
        }
    }

    #[inline]
    fn confirm_search(&mut self) {
        // Just cancel search when not in vi mode.
        if !self.terminal.mode().contains(TermMode::VI) {
            self.cancel_search();
            return;
        }

        // Force unlimited search if the previous one was interrupted.
        let timer_id = TimerId::new(Topic::DelayedSearch, self.display.window.id());
        if self.scheduler.scheduled(timer_id) {
            self.goto_match(None);
        }

        self.exit_search();
    }

    #[inline]
    fn cancel_search(&mut self) {
        if self.terminal.mode().contains(TermMode::VI) {
            // Recover pre-search state in vi mode.
            self.search_reset_state();
        } else if let Some(focused_match) = &self.search_state.focused_match {
            // Create a selection for the focused match.
            let start = *focused_match.start();
            let end = *focused_match.end();
            self.start_selection(SelectionType::Simple, start, Side::Left);
            self.update_selection(end, Side::Right);
            self.copy_selection(ClipboardType::Selection);
        }

        self.search_state.dfas = None;

        self.exit_search();
    }

    #[inline]
    fn search_input(&mut self, c: char) {
        match self.search_state.history_index {
            Some(0) => (),
            // When currently in history, replace active regex with history on change.
            Some(index) => {
                self.search_state.history[0] = self.search_state.history[index].clone();
                self.search_state.history_index = Some(0);
            },
            None => return,
        }
        let regex = &mut self.search_state.history[0];

        match c {
            // Handle backspace/ctrl+h.
            '\x08' | '\x7f' => {
                let _ = regex.pop();
            },
            // Add ascii and unicode text.
            ' '..='~' | '\u{a0}'..='\u{10ffff}' => regex.push(c),
            // Ignore non-printable characters.
            _ => return,
        }

        if !self.terminal.mode().contains(TermMode::VI) {
            // Clear selection so we do not obstruct any matches.
            self.terminal.selection = None;
        }

        self.update_search();
    }

    #[inline]
    fn search_pop_word(&mut self) {
        if let Some(regex) = self.search_state.regex_mut() {
            *regex = regex.trim_end().to_owned();
            regex.truncate(regex.rfind(' ').map_or(0, |i| i + 1));
            self.update_search();
        }
    }

    /// Go to the previous regex in the search history.
    #[inline]
    fn search_history_previous(&mut self) {
        let index = match &mut self.search_state.history_index {
            None => return,
            Some(index) if *index + 1 >= self.search_state.history.len() => return,
            Some(index) => index,
        };

        *index += 1;
        self.update_search();
    }

    /// Go to the previous regex in the search history.
    #[inline]
    fn search_history_next(&mut self) {
        let index = match &mut self.search_state.history_index {
            Some(0) | None => return,
            Some(index) => index,
        };

        *index -= 1;
        self.update_search();
    }

    #[inline]
    fn advance_search_origin(&mut self, direction: Direction) {
        // Use focused match as new search origin if available.
        if let Some(focused_match) = &self.search_state.focused_match {
            let new_origin = match direction {
                Direction::Right => focused_match.end().add(self.terminal, Boundary::None, 1),
                Direction::Left => focused_match.start().sub(self.terminal, Boundary::None, 1),
            };

            self.terminal.scroll_to_point(new_origin);

            self.search_state.display_offset_delta = 0;
            self.search_state.origin = new_origin;
        }

        // Search for the next match using the supplied direction.
        let search_direction = mem::replace(&mut self.search_state.direction, direction);
        self.goto_match(None);
        self.search_state.direction = search_direction;

        // If we found a match, we set the search origin right in front of it to make sure that
        // after modifications to the regex the search is started without moving the focused match
        // around.
        let focused_match = match &self.search_state.focused_match {
            Some(focused_match) => focused_match,
            None => return,
        };

        // Set new origin to the left/right of the match, depending on search direction.
        let new_origin = match self.search_state.direction {
            Direction::Right => *focused_match.start(),
            Direction::Left => *focused_match.end(),
        };

        // Store the search origin with display offset by checking how far we need to scroll to it.
        let old_display_offset = self.terminal.grid().display_offset() as i32;
        self.terminal.scroll_to_point(new_origin);
        let new_display_offset = self.terminal.grid().display_offset() as i32;
        self.search_state.display_offset_delta = new_display_offset - old_display_offset;

        // Store origin and scroll back to the match.
        self.terminal.scroll_display(Scroll::Delta(-self.search_state.display_offset_delta));
        self.search_state.origin = new_origin;
    }

    /// Find the next search match.
    fn search_next(&mut self, origin: Point, direction: Direction, side: Side) -> Option<Match> {
        self.search_state
            .dfas
            .as_mut()
            .and_then(|dfas| self.terminal.search_next(dfas, origin, direction, side, None))
    }

    #[inline]
    fn search_direction(&self) -> Direction {
        self.search_state.direction
    }

    #[inline]
    fn search_active(&self) -> bool {
        self.search_state.history_index.is_some()
    }

    // ---- Tab rename (macOS native tabs) ----

    #[inline]
    fn rename_tab_active(&self) -> bool {
        self.rename_tab_state.active
    }

    #[cfg(target_os = "macos")]
    fn start_rename_tab(&mut self) {
        if self.rename_tab_state.active {
            return;
        }
        // Remember the user-set title so cancel can restore it. We do NOT touch
        // the activity prefix; rename only affects the user-set portion.
        self.rename_tab_state.previous_title = self.display.tab_user_title.clone();
        self.rename_tab_state.input.clear();
        self.rename_tab_state.active = true;
        self.display.tab_user_title = Some("✏ ".to_string());
        self.display.apply_tab_title();
    }

    #[cfg(not(target_os = "macos"))]
    fn start_rename_tab(&mut self) {}

    #[cfg(target_os = "macos")]
    fn cancel_rename_tab(&mut self) {
        if !self.rename_tab_state.active {
            return;
        }
        self.display.tab_user_title = self.rename_tab_state.previous_title.take();
        self.rename_tab_state.input.clear();
        self.rename_tab_state.active = false;
        self.display.apply_tab_title();
    }

    #[cfg(not(target_os = "macos"))]
    fn cancel_rename_tab(&mut self) {}

    #[cfg(target_os = "macos")]
    fn confirm_rename_tab(&mut self) {
        if !self.rename_tab_state.active {
            return;
        }
        let new_title = std::mem::take(&mut self.rename_tab_state.input);
        self.display.tab_user_title = if new_title.is_empty() { None } else { Some(new_title) };
        self.rename_tab_state.previous_title = None;
        self.rename_tab_state.active = false;
        self.display.apply_tab_title();
        // Persist the new title to the session snapshot promptly.
        let _ = self.event_proxy.send_event(Event::new(EventType::SessionSaveTick, None));
    }

    #[cfg(not(target_os = "macos"))]
    fn confirm_rename_tab(&mut self) {}

    #[cfg(target_os = "macos")]
    fn rename_tab_input(&mut self, c: char) {
        if !self.rename_tab_state.active {
            return;
        }
        // Reject control characters (Enter/Backspace/etc. go through bindings).
        if c.is_control() {
            return;
        }
        self.rename_tab_state.input.push(c);
        self.refresh_rename_tab_preview();
    }

    #[cfg(not(target_os = "macos"))]
    fn rename_tab_input(&mut self, _c: char) {}

    #[cfg(target_os = "macos")]
    fn rename_tab_pop_char(&mut self) {
        if !self.rename_tab_state.active {
            return;
        }
        self.rename_tab_state.input.pop();
        self.refresh_rename_tab_preview();
    }

    #[cfg(not(target_os = "macos"))]
    fn rename_tab_pop_char(&mut self) {}

    #[cfg(target_os = "macos")]
    fn rename_tab_pop_word(&mut self) {
        if !self.rename_tab_state.active {
            return;
        }
        let buf = &mut self.rename_tab_state.input;
        // Trim trailing whitespace, then trailing word chars.
        while buf.chars().last().is_some_and(|c| c.is_whitespace()) {
            buf.pop();
        }
        while buf.chars().last().is_some_and(|c| !c.is_whitespace()) {
            buf.pop();
        }
        self.refresh_rename_tab_preview();
    }

    #[cfg(not(target_os = "macos"))]
    fn rename_tab_pop_word(&mut self) {}

    #[cfg(target_os = "macos")]
    fn rename_tab_clear(&mut self) {
        if !self.rename_tab_state.active {
            return;
        }
        self.rename_tab_state.input.clear();
        self.refresh_rename_tab_preview();
    }

    #[cfg(not(target_os = "macos"))]
    fn rename_tab_clear(&mut self) {}

    #[cfg(target_os = "macos")]
    fn reset_tab_title(&mut self) {
        // Drop any active rename first.
        if self.rename_tab_state.active {
            self.rename_tab_state.previous_title = None;
            self.rename_tab_state.input.clear();
            self.rename_tab_state.active = false;
        }
        self.display.tab_user_title = None;
        self.display.apply_tab_title();
    }

    #[cfg(not(target_os = "macos"))]
    fn reset_tab_title(&mut self) {}

    #[cfg(target_os = "macos")]
    fn is_budget_blocked(&self) -> bool {
        self.display.budget_blocked
    }

    #[cfg(target_os = "macos")]
    fn dispatch_grant_courtesy(&mut self) {
        let _ = self.event_proxy.send_event(Event::new(EventType::GrantCourtesy, None));
    }

    #[cfg(target_os = "macos")]
    fn dispatch_grant_weekly_extension(&mut self) {
        let _ = self.event_proxy.send_event(Event::new(EventType::GrantWeeklyExtension, None));
    }

    #[cfg(target_os = "macos")]
    fn confirm_close_if_busy(&mut self) -> bool {
        // Only prompt if a foreground subprocess (other than the shell) is running.
        let fpgid = unsafe { libc::tcgetpgrp(self.master_fd) };
        if fpgid <= 0 || fpgid == crate::macos::proc::shell_pid(self.shell_pid as i32) {
            return true;
        }
        let detail = "A process is still running in this terminal. Closing will \
            terminate it.";
        self.display.window.confirm_close("Close this terminal?", detail)
    }

    /// Handle keyboard typing start.
    ///
    /// This will temporarily disable some features like terminal cursor blinking or the mouse
    /// cursor.
    ///
    /// All features are re-enabled again automatically.
    #[inline]
    fn on_typing_start(&mut self) {
        // Disable cursor blinking.
        let timer_id = TimerId::new(Topic::BlinkCursor, self.display.window.id());
        if self.scheduler.unschedule(timer_id).is_some() {
            self.schedule_blinking();

            // Mark the cursor as visible and queue redraw if the cursor was hidden.
            if mem::take(&mut self.display.cursor_hidden) {
                *self.dirty = true;
            }
        } else if *self.cursor_blink_timed_out {
            self.update_cursor_blinking();
        }

        // Hide mouse cursor.
        if self.config.mouse.hide_when_typing && self.display.window.mouse_visible() {
            self.display.window.set_mouse_visible(false);

            // Request hint highlights update, since the mouse may have been hovering a hint.
            self.mouse.hint_highlight_dirty = true
        }
    }

    /// Process a new character for keyboard hints.
    fn hint_input(&mut self, c: char) {
        if let Some(hint) = self.display.hint_state.keyboard_input(self.terminal, c) {
            self.mouse.block_hint_launcher = false;
            self.trigger_hint(&hint);
        }
        *self.dirty = true;
    }

    /// Trigger a hint action.
    fn trigger_hint(&mut self, hint: &HintMatch) {
        if self.mouse.block_hint_launcher {
            return;
        }

        let hint_bounds = hint.bounds();
        let text = match hint.text(self.terminal) {
            Some(text) => text,
            None => return,
        };

        match &hint.action() {
            // Launch an external program.
            HintAction::Command(command) => {
                let mut args = command.args().to_vec();
                args.push(text.into());
                self.spawn_daemon(command.program(), &args);
            },
            // Copy the text to the clipboard.
            HintAction::Action(HintInternalAction::Copy) => {
                self.clipboard.store(ClipboardType::Clipboard, text);
            },
            // Write the text to the PTY/search.
            HintAction::Action(HintInternalAction::Paste) => self.paste(&text, true),
            // Select the text.
            HintAction::Action(HintInternalAction::Select) => {
                self.start_selection(SelectionType::Simple, *hint_bounds.start(), Side::Left);
                self.update_selection(*hint_bounds.end(), Side::Right);
                self.copy_selection(ClipboardType::Selection);
            },
            // Move the vi mode cursor.
            HintAction::Action(HintInternalAction::MoveViModeCursor) => {
                // Enter vi mode if we're not in it already.
                if !self.terminal.mode().contains(TermMode::VI) {
                    self.terminal.toggle_vi_mode();
                }

                self.terminal.vi_goto_point(*hint_bounds.start());
                self.mark_dirty();
            },
        }
    }

    /// Expand the selection to the current mouse cursor position.
    #[inline]
    fn expand_selection(&mut self) {
        let control = self.modifiers().state().control_key();
        let selection_type = match self.mouse().click_state {
            ClickState::None => return,
            _ if control => SelectionType::Block,
            ClickState::Click => SelectionType::Simple,
            ClickState::DoubleClick => SelectionType::Semantic,
            ClickState::TripleClick => SelectionType::Lines,
        };

        // Load mouse point, treating message bar and padding as the closest cell.
        let display_offset = self.terminal().grid().display_offset();
        let point = self.mouse().point(&self.size_info(), display_offset);

        let cell_side = self.mouse().cell_side;

        let selection = match &mut self.terminal_mut().selection {
            Some(selection) => selection,
            None => return,
        };

        selection.ty = selection_type;
        self.update_selection(point, cell_side);

        // Move vi mode cursor to mouse click position.
        if self.terminal().mode().contains(TermMode::VI) && !self.search_active() {
            self.terminal_mut().vi_mode_cursor.point = point;
        }
    }

    /// Get the semantic word at the specified point.
    fn semantic_word(&self, point: Point) -> String {
        let terminal = self.terminal();
        let grid = terminal.grid();

        // Find the next semantic word boundary to the right.
        let mut end = terminal.semantic_search_right(point);

        // Get point at which skipping over semantic characters has led us back to the
        // original character.
        let start_cell = &grid[point];
        let search_end = if start_cell.flags.intersects(Flags::LEADING_WIDE_CHAR_SPACER) {
            point.add(terminal, Boundary::None, 2)
        } else if start_cell.flags.intersects(Flags::WIDE_CHAR) {
            point.add(terminal, Boundary::None, 1)
        } else {
            point
        };

        // Keep moving until we're not on top of a semantic escape character.
        let semantic_chars = terminal.semantic_escape_chars();
        loop {
            let cell = &grid[end];

            // Get cell's character, taking wide characters into account.
            let c = if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                grid[end.sub(terminal, Boundary::None, 1)].c
            } else {
                cell.c
            };

            if !semantic_chars.contains(c) {
                break;
            }

            end = terminal.semantic_search_right(end.add(terminal, Boundary::None, 1));

            // Stop if the entire grid is only semantic escape characters.
            if end == search_end {
                return String::new();
            }
        }

        // Find the beginning of the semantic word.
        let start = terminal.semantic_search_left(end);

        terminal.bounds_to_string(start, end)
    }

    /// Handle beginning of terminal text input.
    fn on_terminal_input_start(&mut self) {
        self.on_typing_start();
        self.clear_selection();

        if self.terminal().grid().display_offset() != 0 {
            self.scroll(Scroll::Bottom);
        }
    }

    /// Paste a text into the terminal.
    fn paste(&mut self, text: &str, bracketed: bool) {
        // Budget lockout: IME commits (dead keys, emoji viewer, dictation), dropped files and
        // every other paste caller reach the PTY here, so gate once at this choke point.
        #[cfg(target_os = "macos")]
        if self.is_budget_blocked() {
            return;
        }

        if self.search_active() {
            for c in text.chars() {
                self.search_input(c);
            }
        } else if self.inline_search_state.char_pending {
            self.inline_search_input(text);
        } else if self.rename_tab_active() {
            // Nothing may reach the PTY while the rename prompt is open.
            #[cfg(target_os = "macos")]
            {
                // One refresh for the whole text, a paste can be large.
                self.rename_tab_state.input.push_str(&rename_paste_text(text, bracketed));
                self.refresh_rename_tab_preview();
            }
        } else if bracketed && self.terminal().mode().contains(TermMode::BRACKETED_PASTE) {
            self.on_terminal_input_start();

            self.write_to_pty(&b"\x1b[200~"[..]);

            // Write filtered escape sequences.
            //
            // We remove `\x1b` to ensure it's impossible for the pasted text to write the bracketed
            // paste end escape `\x1b[201~` and `\x03` since some shells incorrectly terminate
            // bracketed paste when they receive it.
            let filtered = text.replace(['\x1b', '\x03'], "");
            self.write_to_pty(filtered.into_bytes());

            self.write_to_pty(&b"\x1b[201~"[..]);
        } else {
            self.on_terminal_input_start();

            let payload = if bracketed {
                // In non-bracketed (ie: normal) mode, terminal applications cannot distinguish
                // pasted data from keystrokes.
                //
                // In theory, we should construct the keystrokes needed to produce the data we are
                // pasting... since that's neither practical nor sensible (and probably an
                // impossible task to solve in a general way), we'll just replace line breaks
                // (windows and unix style) with a single carriage return (\r, which is what the
                // Enter key produces).
                text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
            } else {
                // When we explicitly disable bracketed paste don't manipulate with the input,
                // so we pass user input as is.
                text.to_owned().into_bytes()
            };

            self.write_to_pty(payload);
        }
    }

    /// Toggle the vi mode status.
    #[inline]
    fn toggle_vi_mode(&mut self) {
        let was_in_vi_mode = self.terminal.mode().contains(TermMode::VI);
        if was_in_vi_mode {
            // If we had search running when leaving Vi mode we should mark terminal fully damaged
            // to cleanup highlighted results.
            if self.search_state.dfas.take().is_some() {
                self.display.damage_tracker.frame().mark_fully_damaged();
            }
        } else {
            self.clear_selection();
        }

        if self.search_active() {
            self.cancel_search();
        }

        // We don't want IME in Vi mode.
        self.window().set_ime_inhibitor(ImeInhibitor::VI, !was_in_vi_mode);

        self.terminal.toggle_vi_mode();

        *self.dirty = true;
    }

    /// Get vi inline search state.
    fn inline_search_state(&mut self) -> &mut InlineSearchState {
        self.inline_search_state
    }

    /// Start vi mode inline search.
    fn start_inline_search(&mut self, direction: Direction, stop_short: bool) {
        self.inline_search_state.stop_short = stop_short;
        self.inline_search_state.direction = direction;
        self.inline_search_state.char_pending = true;
        self.inline_search_state.character = None;
    }

    /// Jump to the next matching character in the line.
    fn inline_search_next(&mut self) {
        let direction = self.inline_search_state.direction;
        self.inline_search(direction);
    }

    /// Jump to the next matching character in the line.
    fn inline_search_previous(&mut self) {
        let direction = self.inline_search_state.direction.opposite();
        self.inline_search(direction);
    }

    /// Process input during inline search.
    fn inline_search_input(&mut self, text: &str) {
        // Ignore input with empty text, like modifier keys.
        let c = match text.chars().next() {
            Some(c) => c,
            None => return,
        };

        self.inline_search_state.char_pending = false;
        self.inline_search_state.character = Some(c);
        self.window().set_ime_inhibitor(ImeInhibitor::VI, true);

        // Immediately move to the captured character.
        self.inline_search_next();
    }

    fn message(&self) -> Option<&Message> {
        self.message_buffer.message()
    }

    fn config(&self) -> &UiConfig {
        self.config
    }

    #[cfg(target_os = "macos")]
    fn event_loop(&self) -> &ActiveEventLoop {
        self.event_loop
    }

    fn clipboard_mut(&mut self) -> &mut Clipboard {
        self.clipboard
    }

    fn scheduler_mut(&mut self) -> &mut Scheduler {
        self.scheduler
    }
}

impl<'a, N: Notify + 'a, T: EventListener> ActionContext<'a, N, T> {
    /// Push the current rename-prompt input into the live tab title.
    #[cfg(target_os = "macos")]
    fn refresh_rename_tab_preview(&mut self) {
        self.display.tab_user_title = Some(format!("✏ {}", self.rename_tab_state.input));
        self.display.apply_tab_title();
    }

    fn update_search(&mut self) {
        let regex = match self.search_state.regex() {
            Some(regex) => regex,
            None => return,
        };

        // Hide cursor while typing into the search bar.
        if self.config.mouse.hide_when_typing {
            self.display.window.set_mouse_visible(false);
        }

        if regex.is_empty() {
            // Stop search if there's nothing to search for.
            self.search_reset_state();
            self.search_state.dfas = None;
        } else {
            // Create search dfas for the new regex string.
            self.search_state.dfas = RegexSearch::new(regex).ok();

            // Update search highlighting.
            self.goto_match(MAX_SEARCH_WHILE_TYPING);
        }

        *self.dirty = true;
    }

    /// Reset terminal to the state before search was started.
    fn search_reset_state(&mut self) {
        // Unschedule pending timers.
        let timer_id = TimerId::new(Topic::DelayedSearch, self.display.window.id());
        self.scheduler.unschedule(timer_id);

        // Clear focused match.
        self.search_state.focused_match = None;

        // The viewport reset logic is only needed for vi mode, since without it our origin is
        // always at the current display offset instead of at the vi cursor position which we need
        // to recover to.
        if !self.terminal.mode().contains(TermMode::VI) {
            return;
        }

        // Reset display offset and cursor position.
        self.terminal.vi_mode_cursor.point = self.search_state.origin;
        self.terminal.scroll_display(Scroll::Delta(self.search_state.display_offset_delta));
        self.search_state.display_offset_delta = 0;

        *self.dirty = true;
    }

    /// Jump to the first regex match from the search origin.
    fn goto_match(&mut self, mut limit: Option<usize>) {
        let dfas = match &mut self.search_state.dfas {
            Some(dfas) => dfas,
            None => return,
        };

        // Limit search only when enough lines are available to run into the limit.
        limit = limit.filter(|&limit| limit <= self.terminal.total_lines());

        // Jump to the next match.
        let direction = self.search_state.direction;
        let clamped_origin = self.search_state.origin.grid_clamp(self.terminal, Boundary::Grid);
        match self.terminal.search_next(dfas, clamped_origin, direction, Side::Left, limit) {
            Some(regex_match) => {
                let old_offset = self.terminal.grid().display_offset() as i32;

                if self.terminal.mode().contains(TermMode::VI) {
                    // Move vi cursor to the start of the match.
                    self.terminal.vi_goto_point(*regex_match.start());
                } else {
                    // Select the match when vi mode is not active.
                    self.terminal.scroll_to_point(*regex_match.start());
                }

                // Update the focused match.
                self.search_state.focused_match = Some(regex_match);

                // Store number of lines the viewport had to be moved.
                let display_offset = self.terminal.grid().display_offset();
                self.search_state.display_offset_delta += old_offset - display_offset as i32;

                // Since we found a result, we require no delayed re-search.
                let timer_id = TimerId::new(Topic::DelayedSearch, self.display.window.id());
                self.scheduler.unschedule(timer_id);
            },
            // Reset viewport only when we know there is no match, to prevent unnecessary jumping.
            None if limit.is_none() => self.search_reset_state(),
            None => {
                // Schedule delayed search if we ran into our search limit.
                let timer_id = TimerId::new(Topic::DelayedSearch, self.display.window.id());
                if !self.scheduler.scheduled(timer_id) {
                    let event = Event::new(EventType::SearchNext, self.display.window.id());
                    self.scheduler.schedule(event, TYPING_SEARCH_DELAY, false, timer_id);
                }

                // Clear focused match.
                self.search_state.focused_match = None;
            },
        }

        *self.dirty = true;
    }

    /// Cleanup the search state.
    fn exit_search(&mut self) {
        let vi_mode = self.terminal.mode().contains(TermMode::VI);
        self.window().set_ime_inhibitor(ImeInhibitor::VI, vi_mode);

        self.display.damage_tracker.frame().mark_fully_damaged();
        self.display.pending_update.dirty = true;
        self.search_state.history_index = None;

        // Clear focused match.
        self.search_state.focused_match = None;
    }

    /// Update the cursor blinking state.
    fn update_cursor_blinking(&mut self) {
        // Get config cursor style.
        let mut cursor_style = self.config.cursor.style;
        let vi_mode = self.terminal.mode().contains(TermMode::VI);
        if vi_mode {
            cursor_style = self.config.cursor.vi_mode_style.unwrap_or(cursor_style);
        }

        // Check terminal cursor style.
        let terminal_blinking = self.terminal.cursor_style().blinking;
        let mut blinking = cursor_style.blinking_override().unwrap_or(terminal_blinking);
        blinking &= (vi_mode || self.terminal().mode().contains(TermMode::SHOW_CURSOR))
            && self.display().ime.preedit().is_none();

        // Update cursor blinking state.
        let window_id = self.display.window.id();
        self.scheduler.unschedule(TimerId::new(Topic::BlinkCursor, window_id));
        self.scheduler.unschedule(TimerId::new(Topic::BlinkTimeout, window_id));

        // Reset blinking timeout.
        *self.cursor_blink_timed_out = false;

        if blinking && self.terminal.is_focused {
            self.schedule_blinking();
            self.schedule_blinking_timeout();
        } else {
            self.display.cursor_hidden = false;
            *self.dirty = true;
        }
    }

    fn schedule_blinking(&mut self) {
        let window_id = self.display.window.id();
        let timer_id = TimerId::new(Topic::BlinkCursor, window_id);
        let event = Event::new(EventType::BlinkCursor, window_id);
        let blinking_interval = Duration::from_millis(self.config.cursor.blink_interval());
        self.scheduler.schedule(event, blinking_interval, true, timer_id);
    }

    fn schedule_blinking_timeout(&mut self) {
        let blinking_timeout = self.config.cursor.blink_timeout();
        if blinking_timeout == Duration::ZERO {
            return;
        }

        let window_id = self.display.window.id();
        let event = Event::new(EventType::BlinkCursorTimeout, window_id);
        let timer_id = TimerId::new(Topic::BlinkTimeout, window_id);

        self.scheduler.schedule(event, blinking_timeout, false, timer_id);
    }

    /// Perform vi mode inline search in the specified direction.
    fn inline_search(&mut self, direction: Direction) {
        let c = match self.inline_search_state.character {
            Some(c) => c,
            None => return,
        };
        let mut buf = [0; 4];
        let search_character = c.encode_utf8(&mut buf);

        // Find next match in this line.
        let vi_point = self.terminal.vi_mode_cursor.point;
        let point = match direction {
            Direction::Right => self.terminal.inline_search_right(vi_point, search_character),
            Direction::Left => self.terminal.inline_search_left(vi_point, search_character),
        };

        // Jump to point if there's a match.
        if let Ok(mut point) = point {
            if self.inline_search_state.stop_short {
                let grid = self.terminal.grid();
                point = match direction {
                    Direction::Right => {
                        grid.iter_from(point).prev().map_or(point, |cell| cell.point)
                    },
                    Direction::Left => {
                        grid.iter_from(point).next().map_or(point, |cell| cell.point)
                    },
                };
            }

            self.terminal.vi_goto_point(point);
            self.mark_dirty();
        }
    }
}

/// Identified purpose of the touch input.
#[derive(Default, Debug)]
pub enum TouchPurpose {
    #[default]
    None,
    Select(TouchEvent),
    Scroll(TouchEvent),
    Zoom(TouchZoom),
    ZoomPendingSlot(TouchEvent),
    Tap(TouchEvent),
    Invalid(HashSet<u64, RandomState>),
}

/// Touch zooming state.
#[derive(Debug)]
pub struct TouchZoom {
    slots: (TouchEvent, TouchEvent),
    fractions: f32,
}

impl TouchZoom {
    pub fn new(slots: (TouchEvent, TouchEvent)) -> Self {
        Self { slots, fractions: Default::default() }
    }

    /// Get slot distance change since last update.
    pub fn font_delta(&mut self, slot: TouchEvent) -> f32 {
        let old_distance = self.distance();

        // Update touch slots.
        if slot.id == self.slots.0.id {
            self.slots.0 = slot;
        } else {
            self.slots.1 = slot;
        }

        // Calculate font change in `FONT_SIZE_STEP` increments.
        let delta = (self.distance() - old_distance) * TOUCH_ZOOM_FACTOR + self.fractions;
        let font_delta = (delta.abs() / FONT_SIZE_STEP).floor() * FONT_SIZE_STEP * delta.signum();
        self.fractions = delta - font_delta;

        font_delta
    }

    /// Get active touch slots.
    pub fn slots(&self) -> (TouchEvent, TouchEvent) {
        self.slots
    }

    /// Calculate distance between slots.
    fn distance(&self) -> f32 {
        let delta_x = self.slots.0.location.x - self.slots.1.location.x;
        let delta_y = self.slots.0.location.y - self.slots.1.location.y;
        delta_x.hypot(delta_y) as f32
    }
}

/// State of the mouse.
#[derive(Debug)]
pub struct Mouse {
    pub left_button_state: ElementState,
    pub middle_button_state: ElementState,
    pub right_button_state: ElementState,
    pub last_click_timestamp: Instant,
    pub last_click_button: MouseButton,
    pub click_state: ClickState,
    pub accumulated_scroll: AccumulatedScroll,
    pub cell_side: Side,
    pub block_hint_launcher: bool,
    pub hint_highlight_dirty: bool,
    pub inside_text_area: bool,
    pub scrollbar_dragging: bool,
    pub x: usize,
    pub y: usize,
    /// Accumulated horizontal pixels for the current two-finger pan gesture (macOS tab swipe).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub tab_swipe_accum_x: f64,
    /// Accumulated absolute vertical pixels for the current two-finger pan gesture.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub tab_swipe_accum_y_abs: f64,
    /// Whether a tab-switch has already fired during the current pan gesture.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub tab_swipe_fired: bool,

    /// Timestamp of the last Escape key press, used to detect a double-tap and
    /// emit a "clear line" sequence to the PTY (a la Claude Code).
    pub last_escape_press: Option<Instant>,
}

impl Default for Mouse {
    fn default() -> Mouse {
        Mouse {
            last_click_timestamp: Instant::now(),
            last_click_button: MouseButton::Left,
            left_button_state: ElementState::Released,
            middle_button_state: ElementState::Released,
            right_button_state: ElementState::Released,
            click_state: ClickState::None,
            cell_side: Side::Left,
            hint_highlight_dirty: Default::default(),
            block_hint_launcher: Default::default(),
            inside_text_area: Default::default(),
            scrollbar_dragging: Default::default(),
            accumulated_scroll: Default::default(),
            x: Default::default(),
            y: Default::default(),
            tab_swipe_accum_x: 0.0,
            tab_swipe_accum_y_abs: 0.0,
            tab_swipe_fired: false,
            last_escape_press: None,
        }
    }
}

impl Mouse {
    /// Convert mouse pixel coordinates to viewport point.
    ///
    /// If the coordinates are outside of the terminal grid, like positions inside the padding, the
    /// coordinates will be clamped to the closest grid coordinates.
    #[inline]
    pub fn point(&self, size: &SizeInfo, display_offset: usize) -> Point {
        let col = self.x.saturating_sub(size.padding_x() as usize) / (size.cell_width() as usize);
        let col = min(Column(col), size.last_column());

        let line = self.y.saturating_sub(size.padding_y() as usize) / (size.cell_height() as usize);
        let line = min(line, size.bottommost_line().0 as usize);

        term::viewport_to_point(display_offset, Point::new(line, col))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum ClickState {
    None,
    Click,
    DoubleClick,
    TripleClick,
}

/// The amount of scroll accumulated from the pointer events.
#[derive(Default, Debug)]
pub struct AccumulatedScroll {
    /// Scroll we should perform along `x` axis.
    pub x: f64,

    /// Scroll we should perform along `y` axis.
    pub y: f64,
}

#[cfg(target_os = "macos")]
fn is_idle_shell_process(name: &str) -> bool {
    matches!(
        name,
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ash"
            | "ksh"
            | "mksh"
            | "yash"
            | "csh"
            | "tcsh"
            | "nu"
            | "elvish"
            | "xonsh"
            | "pwsh"
    )
}

/// Foreground process group of the PTY, when it can be read.
#[cfg(target_os = "macos")]
fn foreground_group(master_fd: RawFd) -> Option<libc::pid_t> {
    Some(unsafe { libc::tcgetpgrp(master_fd) }).filter(|group| *group > 0)
}

/// Whether the job which reported a program status is known to have exited.
///
/// The shell's own group proves nothing, since wrapped agents can share it, and only `ESRCH` means
/// the group is gone. Everything else keeps the status while the shell has descendants.
#[cfg(target_os = "macos")]
fn reporter_exited(group: libc::pid_t, shell_group: libc::pid_t) -> bool {
    shell_group > 0
        && group != shell_group
        && unsafe { libc::kill(-group, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

impl input::Processor<EventProxy, ActionContext<'_, Notifier, EventProxy>> {
    /// Poll shell descendants and reflect activity in the native macOS tab title.
    ///
    /// State transitions:
    ///   - idle shell with no descendants            -> `Idle`
    ///   - direct command root or any descendant     -> `Working` (square spinner)
    ///
    /// Bell-triggered `NeedsAttention` (set by `TerminalEvent::Bell`) is sticky
    /// until focus gain. A root OSC 7501 report supersedes the process heuristic
    /// until the job that sent it exits.
    ///
    /// We use descendants of the shell, not the TTY's foreground process group.
    /// Some TUIs (codex/claude/copilot) run through wrappers or share their
    /// parent shell's pgid, so the pgid/direct-child heuristics can give false
    /// negatives.
    #[cfg(target_os = "macos")]
    fn poll_tab_activity(&mut self) {
        use crate::display::TabActivity;

        /// Poll stride while occluded: 8 × 500ms ticks ≈ one proc-tree
        /// walk every 4s instead of 2Hz.
        const OCCLUDED_TAB_POLL_STRIDE: u32 = 8;

        if !self.ctx.display.tab_program_managed && self.ctx.display.tab_activity.is_unread() {
            return;
        }

        // While the window is occluded (budget grace `NSApp.hide()`,
        // minimize, full cover) neither the tab strip nor the title bar is
        // on screen, so the spinner has no audience — drop the proc-tree
        // poll to ~4s. The first tick after visibility returns resets the
        // stride and polls immediately, restoring normal 500ms cadence.
        if *self.ctx.occluded {
            let ticks = self.ctx.display.tab_poll_ticks_occluded;
            self.ctx.display.tab_poll_ticks_occluded = ticks.wrapping_add(1);
            if ticks % OCCLUDED_TAB_POLL_STRIDE != 0 {
                return;
            }
        } else {
            self.ctx.display.tab_poll_ticks_occluded = 0;
        }

        let shell_pid = crate::macos::proc::shell_pid(self.ctx.shell_pid as i32);
        let children = crate::macos::proc::list_descendants(shell_pid, 4);
        let root_is_command = crate::macos::proc::pid_path(shell_pid)
            .and_then(|path| path.file_name().map(|name| name.to_owned()))
            .and_then(|name| name.to_str().map(str::to_owned))
            .is_some_and(|name| !is_idle_shell_process(&name));
        let running = root_is_command || !children.is_empty();
        let reporter_gone = self.ctx.display.tab_program_group.is_some_and(|group| {
            reporter_exited(group, unsafe { libc::getpgid(shell_pid) })
        });
        let next = if self.ctx.display.tab_program_managed && running && !reporter_gone {
            self.ctx.display.tab_activity
        } else if self.ctx.display.tab_program_managed {
            // A crashed TUI may never send clear. Release ownership once its job is gone or
            // its shell is alone.
            self.ctx.terminal.release_program_status();
            return;
        } else if running {
            TabActivity::Working
        } else {
            TabActivity::Idle
        };
        let animate = next == TabActivity::Working;

        if animate {
            self.ctx.display.tab_activity_frame =
                self.ctx.display.tab_activity_frame.wrapping_add(1);
        } else {
            self.ctx.display.tab_activity_frame = 0;
        }

        if next != self.ctx.display.tab_activity || animate {
            self.ctx.display.tab_activity = next;
            self.ctx.display.apply_tab_title();
        }
    }

    /// Handle events from winit.
    pub fn handle_event(&mut self, event: WinitEvent<Event>) {
        match event {
            WinitEvent::UserEvent(Event { payload, .. }) => match payload {
                EventType::SearchNext => self.ctx.goto_match(None),
                EventType::Scroll(scroll) => self.ctx.scroll(scroll),
                EventType::BlinkCursor => {
                    // Only change state when timeout isn't reached, since we could get
                    // BlinkCursor and BlinkCursorTimeout events at the same time.
                    if !*self.ctx.cursor_blink_timed_out {
                        self.ctx.display.cursor_hidden ^= true;
                        *self.ctx.dirty = true;
                    }
                },
                #[cfg(target_os = "macos")]
                EventType::TabActivityTick => self.poll_tab_activity(),
                EventType::BlinkCursorTimeout => {
                    // Disable blinking after timeout reached.
                    let timer_id = TimerId::new(Topic::BlinkCursor, self.ctx.display.window.id());
                    self.ctx.scheduler.unschedule(timer_id);
                    *self.ctx.cursor_blink_timed_out = true;
                    self.ctx.display.cursor_hidden = false;
                    *self.ctx.dirty = true;
                },
                // Add message only if it's not already queued.
                EventType::Message(message) if !self.ctx.message_buffer.is_queued(&message) => {
                    self.ctx.message_buffer.push(message);
                    self.ctx.display.pending_update.dirty = true;
                },
                EventType::Terminal(event) => match event {
                    TerminalEvent::Title(title) => {
                        if !self.ctx.preserve_title && self.ctx.config.window.dynamic_title {
                            // On macOS, route the title through apply_tab_title
                            // so the activity / lockout prefix composes onto
                            // both the NSWindow title bar AND the NSWindowTab
                            // label. On other platforms, just set the title.
                            #[cfg(target_os = "macos")]
                            {
                                let (label, _) = crate::cli_resume::codex_title_parts(&title);
                                self.ctx.display.shell_title = label.to_owned();
                                self.ctx.display.apply_tab_title();
                            }
                            #[cfg(not(target_os = "macos"))]
                            self.ctx.window().set_title(title);
                        }
                    },
                    TerminalEvent::ResetTitle => {
                        let window_config = &self.ctx.config.window;
                        if !self.ctx.preserve_title && window_config.dynamic_title {
                            let reset_to = window_config.identity.title.clone();
                            #[cfg(target_os = "macos")]
                            {
                                self.ctx.display.shell_title = reset_to.clone();
                                self.ctx.display.apply_tab_title();
                            }
                            #[cfg(not(target_os = "macos"))]
                            self.ctx.display.window.set_title(reset_to);
                        }
                    },
                    #[cfg(target_os = "macos")]
                    TerminalEvent::ProgramStatus(status) => {
                        use crate::display::TabActivity;

                        let focused = self.ctx.terminal.is_focused;
                        let next = status
                            .map_or(TabActivity::Idle, |s| TabActivity::from_program(s, focused));
                        self.ctx.display.tab_program_managed = status.is_some();
                        self.ctx.display.tab_program_group =
                            status.and_then(|_| foreground_group(self.ctx.master_fd));
                        self.ctx.display.tab_activity = next;
                        self.ctx.display.apply_tab_title();
                        // A queued completion may already have been superseded by resumed work.
                        if next == TabActivity::NeedsAttention
                            && status == self.ctx.terminal.program_status()
                            && !self.ctx.display.budget_blocked
                        {
                            let pid = self.ctx.shell_pid as i32;
                            if crate::cli_resume::has_interactive_agent(pid) {
                                self.ctx.display.window.select_background_tab();
                            }
                        }
                    },
                    #[cfg(target_os = "macos")]
                    TerminalEvent::ProgramStatusRepeated => {
                        self.ctx.display.tab_program_group = foreground_group(self.ctx.master_fd);
                    },
                    #[cfg(target_os = "macos")]
                    TerminalEvent::ProgramStatusReleased => {
                        use crate::display::TabActivity;

                        self.ctx.display.tab_program_managed = false;
                        self.ctx.display.tab_program_group = None;
                        if !self.ctx.display.tab_activity.is_unread() {
                            self.ctx.display.tab_activity = TabActivity::Idle;
                            self.ctx.display.apply_tab_title();
                        }
                    },
                    TerminalEvent::Bell => {
                        // Set window urgency hint when window is not focused.
                        let focused = self.ctx.terminal.is_focused;
                        #[cfg(target_os = "macos")]
                        let use_bell_attention = !self.ctx.display.tab_program_managed;
                        #[cfg(not(target_os = "macos"))]
                        let use_bell_attention = true;
                        if use_bell_attention
                            && !focused
                            && self.ctx.terminal.mode().contains(TermMode::URGENCY_HINTS)
                        {
                            self.ctx.window().set_urgent(true);
                        }

                        // macOS tab activity: ringing bell on an unfocused tab
                        // raises the blue "needs attention" indicator.
                        // Sticky until focus gain (see `poll_tab_activity`).
                        #[cfg(target_os = "macos")]
                        if use_bell_attention
                            && !focused
                            && self.ctx.display.tab_activity != crate::display::TabActivity::NeedsAttention
                        {
                            self.ctx.display.tab_activity = crate::display::TabActivity::NeedsAttention;
                            self.ctx.display.apply_tab_title();
                        }

                        // Ring visual bell.
                        self.ctx.display.visual_bell.ring();

                        // Execute bell command.
                        if let Some(bell_command) = &self.ctx.config.bell.command {
                            if self
                                .ctx
                                .prev_bell_cmd
                                .is_none_or(|i| i.elapsed() >= BELL_CMD_COOLDOWN)
                            {
                                self.ctx.spawn_daemon(bell_command.program(), bell_command.args());

                                *self.ctx.prev_bell_cmd = Some(Instant::now());
                            }
                        }
                    },
                    TerminalEvent::ClipboardStore(clipboard_type, content) => {
                        if self.ctx.terminal.is_focused {
                            self.ctx.clipboard.store(clipboard_type, content);
                        }
                    },
                    TerminalEvent::ClipboardLoad(clipboard_type, format) => {
                        if self.ctx.terminal.is_focused {
                            let text = format(self.ctx.clipboard.load(clipboard_type).as_str());
                            self.ctx.write_to_pty(text.into_bytes());
                        }
                    },
                    TerminalEvent::ColorRequest(index, format) => {
                        let color = match self.ctx.terminal().colors()[index] {
                            Some(color) => Rgb(color),
                            // Ignore cursor color requests unless it was changed.
                            None if index == NamedColor::Cursor as usize => return,
                            None => self.ctx.display.colors[index],
                        };
                        self.ctx.write_to_pty(format(color.0).into_bytes());
                    },
                    TerminalEvent::TextAreaSizeRequest(format) => {
                        let text = format(self.ctx.size_info().into());
                        self.ctx.write_to_pty(text.into_bytes());
                    },
                    TerminalEvent::PtyWrite(text) => self.ctx.write_to_pty(text.into_bytes()),
                    TerminalEvent::MouseCursorDirty => self.reset_mouse_cursor(),
                    TerminalEvent::CursorBlinkingChange => self.ctx.update_cursor_blinking(),
                    TerminalEvent::Exit | TerminalEvent::ChildExit(_) | TerminalEvent::Wakeup => (),
                },
                #[cfg(unix)]
                EventType::IpcConfig(_) | EventType::IpcGetConfig(..) | EventType::Shutdown => (),
                EventType::Message(_)
                | EventType::ConfigReload(_)
                | EventType::CreateWindow(_)
                | EventType::Frame => (),
                // Handled at the outer Processor level; per-window handler ignores.
                #[cfg(target_os = "macos")]
                EventType::SessionSaveTick
                | EventType::ResumeCommand(_)
                | EventType::BudgetTick
                | EventType::GrantCourtesy
                | EventType::GrantWeeklyExtension => (),
            },
            WinitEvent::WindowEvent { event, .. } => {
                match event {
                    WindowEvent::CloseRequested => {
                        // Prompt before closing if a subprocess is running.
                        #[cfg(target_os = "macos")]
                        if !self.ctx.confirm_close_if_busy() {
                            return;
                        }
                        // User asked to close the window, so no need to hold it.
                        self.ctx.window().hold = false;
                        self.ctx.terminal.exit();
                    },
                    WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                        let old_scale_factor =
                            mem::replace(&mut self.ctx.window().scale_factor, scale_factor);

                        let display_update_pending = &mut self.ctx.display.pending_update;

                        // Rescale font size for the new factor.
                        let font_scale = scale_factor as f32 / old_scale_factor as f32;
                        self.ctx.display.font_size = self.ctx.display.font_size.scale(font_scale);

                        let font = self.ctx.config.font.clone();
                        display_update_pending.set_font(font.with_size(self.ctx.display.font_size));
                    },
                    WindowEvent::Resized(size) => {
                        // Ignore resize events to zero in any dimension, to avoid issues with Winit
                        // and the ConPTY. A 0x0 resize will also occur when the window is minimized
                        // on Windows.
                        if size.width == 0 || size.height == 0 {
                            return;
                        }

                        self.ctx.display.pending_update.set_dimensions(size);
                    },
                    WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                        self.key_input(event);
                    },
                    WindowEvent::ModifiersChanged(modifiers) => self.modifiers_input(modifiers),
                    WindowEvent::MouseInput { state, button, .. } => {
                        self.ctx.window().set_mouse_visible(true);
                        self.mouse_input(state, button);
                    },
                    WindowEvent::CursorMoved { position, .. } => {
                        self.ctx.window().set_mouse_visible(true);
                        self.mouse_moved(position);
                    },
                    WindowEvent::MouseWheel { delta, phase, .. } => {
                        self.ctx.window().set_mouse_visible(true);
                        self.mouse_wheel_input(delta, phase);
                    },
                    WindowEvent::Touch(touch) => self.touch(touch),
                    WindowEvent::Focused(is_focused) => {
                        self.ctx.terminal.is_focused = is_focused;

                        // When the unfocused hollow is used we must redraw on focus change.
                        if self.ctx.config.cursor.unfocused_hollow {
                            *self.ctx.dirty = true;
                        }

                        // Reset the urgency hint when gaining focus.
                        if is_focused {
                            self.ctx.window().set_urgent(false);
                            // Clear "needs attention" on tab focus (macOS).
                            #[cfg(target_os = "macos")]
                            {
                                if self.ctx.display.tab_activity.is_unread() {
                                    self.ctx.display.tab_activity =
                                        crate::display::TabActivity::Idle;
                                    self.ctx.display.apply_tab_title();
                                }
                            }
                        }
                        // Focus changes are a good moment to refresh the
                        // session snapshot (captures cwd of the just-active
                        // window before user moves on).
                        #[cfg(target_os = "macos")]
                        {
                            let _ = self
                                .ctx
                                .event_proxy
                                .send_event(Event::new(EventType::SessionSaveTick, None));
                        }

                        self.ctx.update_cursor_blinking();
                        self.on_focus_change(is_focused);

                        // Ensure IME is disabled while unfocused.
                        self.ctx.window().set_ime_inhibitor(ImeInhibitor::FOCUS, !is_focused);
                    },
                    WindowEvent::Occluded(occluded) => {
                        *self.ctx.occluded = occluded;
                    },
                    WindowEvent::DroppedFile(path) => {
                        let path: String = path.to_string_lossy().into();
                        self.ctx.paste(&(path + " "), true);
                    },
                    WindowEvent::CursorLeft { .. } => {
                        self.ctx.mouse.inside_text_area = false;

                        if self.ctx.display().highlighted_hint.is_some() {
                            *self.ctx.dirty = true;
                        }
                    },
                    WindowEvent::Ime(ime) => match ime {
                        Ime::Commit(text) => {
                            *self.ctx.dirty = true;
                            // Don't use bracketed paste for single char input.
                            self.ctx.paste(&text, text.chars().count() > 1);
                            self.ctx.update_cursor_blinking();
                        },
                        Ime::Preedit(text, cursor_offset) => {
                            let preedit =
                                (!text.is_empty()).then(|| Preedit::new(text, cursor_offset));

                            if self.ctx.display.ime.preedit() != preedit.as_ref() {
                                self.ctx.display.ime.set_preedit(preedit);
                                self.ctx.update_cursor_blinking();
                                *self.ctx.dirty = true;
                            }
                        },
                        Ime::Enabled => {
                            self.ctx.display.ime.set_enabled(true);
                            *self.ctx.dirty = true;
                        },
                        Ime::Disabled => {
                            self.ctx.display.ime.set_enabled(false);
                            *self.ctx.dirty = true;
                        },
                    },
                    WindowEvent::KeyboardInput { is_synthetic: true, .. }
                    | WindowEvent::ActivationTokenDone { .. }
                    | WindowEvent::DoubleTapGesture { .. }
                    | WindowEvent::TouchpadPressure { .. }
                    | WindowEvent::RotationGesture { .. }
                    | WindowEvent::CursorEntered { .. }
                    | WindowEvent::PinchGesture { .. }
                    | WindowEvent::AxisMotion { .. }
                    | WindowEvent::PanGesture { .. }
                    | WindowEvent::HoveredFileCancelled
                    | WindowEvent::Destroyed
                    | WindowEvent::ThemeChanged(_)
                    | WindowEvent::HoveredFile(_)
                    | WindowEvent::RedrawRequested
                    | WindowEvent::Moved(_) => (),
                }
            },
            WinitEvent::Suspended
            | WinitEvent::NewEvents { .. }
            | WinitEvent::DeviceEvent { .. }
            | WinitEvent::LoopExiting
            | WinitEvent::Resumed
            | WinitEvent::MemoryWarning
            | WinitEvent::AboutToWait => (),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EventProxy {
    proxy: EventLoopProxy<Event>,
    window_id: WindowId,
}

impl EventProxy {
    pub fn new(proxy: EventLoopProxy<Event>, window_id: WindowId) -> Self {
        Self { proxy, window_id }
    }

    /// Send an event to the event loop.
    pub fn send_event(&self, event: EventType) {
        let _ = self.proxy.send_event(Event::new(event, self.window_id));
    }
}

impl EventListener for EventProxy {
    fn send_event(&self, event: TerminalEvent) {
        let _ = self.proxy.send_event(Event::new(event.into(), self.window_id));
    }
}

/// Hide the entire alacritty application (Cmd-H equivalent). All windows
/// disappear from the screen; in-PTY processes keep running. Cmd-Tab back
/// or click the Dock icon to unhide.
#[cfg(target_os = "macos")]
fn hide_app() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    app.hide(None);
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        AppFocusState, next_focus_state, rename_paste_text, reporter_exited,
        session_skip_warning_due,
    };

    #[test]
    fn only_a_vanished_job_outside_the_shell_group_counts_as_an_exited_reporter() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        let shell_group = unsafe { libc::getpgrp() };
        let mut job = Command::new("/bin/sleep").arg("30").process_group(0).spawn().unwrap();
        let group = job.id() as libc::pid_t;
        assert!(!reporter_exited(group, shell_group));

        job.kill().unwrap();
        job.wait().unwrap();
        assert!(reporter_exited(group, shell_group));
        // A wrapped agent shares the shell's group, and an unreadable shell group proves nothing.
        assert!(!reporter_exited(group, group));
        assert!(!reporter_exited(group, -1));
    }

    #[test]
    fn rename_takes_pasted_text_without_control_input() {
        assert_eq!(rename_paste_text("build\r\nlogs\t", true), "buildlogs");
        assert_eq!(rename_paste_text("é", false), "é");
        assert_eq!(rename_paste_text("\x1bb", false), "");
        assert_eq!(rename_paste_text("\x1b[31mred", true), "[31mred");
    }

    // Helper: an Instant some seconds in the past.
    fn past(secs: u64) -> Instant {
        Instant::now() - Duration::from_secs(secs)
    }

    // ── Suppressed session-save warning (spk-e2cc50347b54) ────────────────

    #[test]
    fn session_skip_warning_waits_for_the_bound() {
        assert!(!session_skip_warning_due(past(5), Instant::now(), false));
        assert!(!session_skip_warning_due(past(29), Instant::now(), false));
    }

    #[test]
    fn session_skip_warning_fires_once_after_the_bound() {
        assert!(session_skip_warning_due(past(31), Instant::now(), false));
        assert!(!session_skip_warning_due(past(31), Instant::now(), true));
    }

    // ── Active state transitions ──────────────────────────────────────────

    #[test]
    fn active_stays_active_when_focused() {
        let (next, expiry) =
            next_focus_state(AppFocusState::Active, true, Instant::now(), true, 30);
        assert!(matches!(next, AppFocusState::Active));
        assert!(!expiry);
    }

    #[test]
    fn active_to_ingrace_when_unfocused() {
        let now = Instant::now();
        let (next, expiry) = next_focus_state(AppFocusState::Active, false, now, true, 30);
        assert!(matches!(next, AppFocusState::InGrace(_)));
        assert!(!expiry);
    }

    // ── InGrace state transitions ─────────────────────────────────────────

    #[test]
    fn ingrace_to_active_on_focus_regain() {
        let since = past(5);
        let (next, expiry) =
            next_focus_state(AppFocusState::InGrace(since), true, Instant::now(), true, 30);
        assert!(matches!(next, AppFocusState::Active));
        assert!(!expiry);
    }

    #[test]
    fn ingrace_stays_ingrace_before_grace_elapsed() {
        let since = past(10);
        let (next, expiry) =
            next_focus_state(AppFocusState::InGrace(since), false, Instant::now(), true, 30);
        // 10 s elapsed < 30 s grace — should stay InGrace.
        assert!(matches!(next, AppFocusState::InGrace(_)));
        assert!(!expiry);
    }

    #[test]
    fn ingrace_to_hidden_when_grace_elapsed_and_hide_enabled() {
        let since = past(31);
        let (next, expiry) =
            next_focus_state(AppFocusState::InGrace(since), false, Instant::now(), true, 30);
        assert!(matches!(next, AppFocusState::Hidden));
        assert!(expiry, "expected hit_grace_expiry=true");
    }

    #[test]
    fn ingrace_stays_ingrace_when_grace_elapsed_but_hide_disabled() {
        let since = past(60);
        let (next, expiry) =
            next_focus_state(AppFocusState::InGrace(since), false, Instant::now(), false, 30);
        // hide_when_inactive=false — grace must NOT fire even though elapsed > grace_seconds.
        assert!(matches!(next, AppFocusState::InGrace(_)));
        assert!(!expiry);
    }

    #[test]
    fn ingrace_immediate_hide_when_grace_is_zero() {
        // grace_seconds = 0: any elapsed time >= 0 fires immediately.
        let since = past(1);
        let (next, expiry) =
            next_focus_state(AppFocusState::InGrace(since), false, Instant::now(), true, 0);
        assert!(matches!(next, AppFocusState::Hidden));
        assert!(expiry);
    }

    // ── Hidden state transitions ──────────────────────────────────────────

    #[test]
    fn hidden_to_active_on_focus_regain() {
        let (next, expiry) =
            next_focus_state(AppFocusState::Hidden, true, Instant::now(), true, 30);
        assert!(matches!(next, AppFocusState::Active));
        assert!(!expiry);
    }

    #[test]
    fn hidden_stays_hidden_when_unfocused() {
        let (next, expiry) =
            next_focus_state(AppFocusState::Hidden, false, Instant::now(), true, 30);
        assert!(matches!(next, AppFocusState::Hidden));
        assert!(!expiry);
    }

    #[test]
    fn hidden_stays_hidden_when_unfocused_hide_disabled() {
        // hide_when_inactive flag doesn't affect Hidden→Active; only focus matters.
        let (next, expiry) =
            next_focus_state(AppFocusState::Hidden, false, Instant::now(), false, 30);
        assert!(matches!(next, AppFocusState::Hidden));
        assert!(!expiry);
    }

    // ── Boundary: exactly at grace_seconds ───────────────────────────────

    #[test]
    fn ingrace_fires_at_exact_grace_boundary() {
        // elapsed == grace_seconds is >= so should fire.
        let grace = 30u64;
        let since = past(grace);
        let (next, expiry) =
            next_focus_state(AppFocusState::InGrace(since), false, Instant::now(), true, grace);
        assert!(matches!(next, AppFocusState::Hidden));
        assert!(expiry);
    }

    #[test]
    fn ingrace_does_not_fire_one_second_before_grace() {
        let grace = 30u64;
        let since = past(grace - 1);
        let (next, expiry) =
            next_focus_state(AppFocusState::InGrace(since), false, Instant::now(), true, grace);
        assert!(matches!(next, AppFocusState::InGrace(_)));
        assert!(!expiry);
    }
}
