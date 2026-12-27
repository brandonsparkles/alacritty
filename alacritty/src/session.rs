//! macOS-only window-session persistence.
//!
//! Writes a JSON snapshot of all open windows to
//! `~/Library/Application Support/org.alacritty/session.json` on every
//! meaningful change.
//!
//! Note: this used to live inside
//! `~/Library/Saved Application State/org.alacritty.savedState/` to get
//! macOS's "Reopen Without Restoring" opt-out for free. That coupling
//! turned out to be a footgun — macOS wipes that directory after a
//! crash-loop, so an unrelated SIGABRT could erase a perfectly good session.
//! We now persist outside of macOS-managed state and implement the opt-out
//! ourselves: holding Shift at launch (see [`should_clear_session_on_launch`] in
//! `main.rs`) clears the saved session before [`Session::load`] runs. Only the
//! instance holding the `session.lock` flock clears, restores or saves it;
//! `Processor::discard_saved_session` checks `session_owner` before clearing.
//!
//! On launch, if the file exists *and* no command/working-directory was
//! supplied on the CLI, [`Session::load`] returns the recorded state which
//! the event loop consumes to recreate the windows.

#![cfg(target_os = "macos")]

use std::cell::OnceCell;
use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::time::{Duration, Instant};
use std::{fs, io};

use log::{Level, info, log, warn};
use serde::{Deserialize, Serialize};

use crate::cli_resume::{normalize_saved_resume_command, normalized_codex_resume_target};
use crate::config::ai_resume::AiResumeConfig;

/// Tracked state for a single window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    /// Working directory of the shell. Used as `--working-directory` when the
    /// window is re-spawned.
    pub working_directory: PathBuf,
    /// User-set tab title (set via the inline rename prompt).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_title: Option<String>,
    /// Legacy macOS tab grouping id.
    ///
    /// Older custom builds persisted this value, but AppKit's tabbing
    /// identifiers are not stable across launches. Keep the field only for
    /// backwards-compatible parsing of existing session files.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tabbing_id: String,
    /// Window size in physical pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<(u32, u32)>,
    /// Window position in screen coordinates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<(i32, i32)>,
    /// Optional shell command to auto-execute after the restored shell
    /// reaches its first prompt. Set when the tab was running an
    /// allowlisted AI CLI (claude/codex/…) and a session identifier was
    /// recoverable. The command typically embeds the session id so the
    /// CLI resumes the prior conversation rather than starting fresh.
    /// See `cli_resume.rs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_command: Option<String>,
}

/// Exclusive claim on the saved session, released when the process exits.
///
/// Only the holder restores or saves, so a second instance cannot replace the
/// saved tabs with its own.
pub struct SessionOwner(#[allow(dead_code)] File);

/// Persisted snapshot of all open windows at the time of save.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Session {
    /// Schema version. Bumped if the layout changes incompatibly.
    #[serde(default = "default_version")]
    pub version: u32,
    pub windows: Vec<WindowState>,
}

fn default_version() -> u32 {
    1
}

const CURRENT_VERSION: u32 = 1;

/// True while the current run of consecutive save failures has already been
/// logged at `warn`. Only the save worker thread writes snapshots, so this
/// behaves as that thread's streak state; it is a static because
/// [`Session::save`] has no caller-owned state to hang it on.
static SAVE_FAILURE_WARNED: AtomicBool = AtomicBool::new(false);

/// Log level for a save failure: `Warn` for the first failure of a streak,
/// `Debug` while the streak continues. A persistent failure (disk full,
/// permissions) retries on every 3s tick, and `warn!` also lands in the
/// message bar, so repeating it would flood both. [`Session::save_to`] ends
/// the streak on its next success.
fn save_failure_level(warned: &AtomicBool) -> Level {
    if warned.swap(true, Ordering::Relaxed) { Level::Debug } else { Level::Warn }
}

impl Session {
    /// Path to the persisted session directory.
    ///
    /// Lives under `~/Library/Application Support/org.alacritty/` so the
    /// session survives macOS's saved-state wipes (e.g. after a crash loop).
    /// Opt-out for restoration is provided by the Shift-at-launch check in
    /// `main.rs`, not by macOS managing this directory.
    pub fn path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        let mut path = PathBuf::from(home);
        path.push("Library");
        path.push("Application Support");
        path.push("org.alacritty");
        Some(path)
    }

    /// Full path to the JSON file inside the saved-state directory.
    pub fn file() -> Option<PathBuf> {
        Self::path().map(|mut p| {
            p.push("session.json");
            p
        })
    }

    /// Claim the saved session for this process. `None` while another instance
    /// holds it, or when the lock file cannot be opened.
    pub fn claim() -> Option<SessionOwner> {
        Self::claim_in(&Self::path()?)
    }

    fn claim_in(dir: &Path) -> Option<SessionOwner> {
        let lock = || -> io::Result<File> {
            fs::create_dir_all(dir)?;
            let file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join("session.lock"))?;
            // SAFETY: the descriptor stays open for the duration of the call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(file)
        };
        match lock() {
            Ok(file) => Some(SessionOwner(file)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                info!("Another instance owns the saved session; this one will not save it");
                None
            },
            Err(err) => {
                warn!("Could not lock the saved session, not restoring or saving it: {err}");
                None
            },
        }
    }

    /// Load the persisted session, if any. Returns `None` if no session file
    /// exists or it cannot be parsed — never an error, since failure to
    /// restore should silently fall back to "fresh window".
    ///
    /// A missing file is the normal first-launch case and stays silent. Any
    /// other fallback (unreadable file, unsupported version, parse failure) is
    /// logged, because the next save tick overwrites the saved session with
    /// the fresh single-window snapshot.
    pub fn load(ai_resume: &AiResumeConfig) -> Option<Session> {
        let mut session = Self::load_from(&Self::file()?)?;
        session.prepare_resume_commands(ai_resume);
        Some(session)
    }

    fn prepare_resume_commands(&mut self, ai_resume: &AiResumeConfig) {
        let mut codex_targets: HashMap<_, Vec<_>> = HashMap::new();
        for (index, window) in self.windows.iter_mut().enumerate() {
            window.resume_command = window
                .resume_command
                .as_deref()
                .and_then(|command| normalize_saved_resume_command(command, ai_resume));
            if let Some(target) =
                window.resume_command.as_deref().and_then(normalized_codex_resume_target)
            {
                codex_targets.entry(target).or_default().push(index);
            }
        }

        // Old snapshots can assign one Codex chat to two different tabs.
        // Neither label establishes which tab should resume it.
        let mut skipped = 0;
        for indices in codex_targets.values().filter(|indices| indices.len() > 1) {
            skipped += indices.len();
            for &index in indices {
                self.windows[index].resume_command = None;
            }
        }
        if skipped > 0 {
            warn!("Skipped duplicate Codex chat auto-resume in {skipped} tabs");
        }
    }

    fn load_from(file: &Path) -> Option<Session> {
        let raw = match fs::read_to_string(file) {
            Ok(raw) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
            Err(err) => {
                warn!("Failed to read session file at {}: {err}", file.display());
                return None;
            },
        };
        match serde_json::from_str::<Session>(&raw) {
            Ok(session) if session.version == CURRENT_VERSION && !session.windows.is_empty() => {
                Some(session)
            },
            Ok(session) if session.version != CURRENT_VERSION => {
                warn!(
                    "Ignoring session file at {} with version {} (expected {CURRENT_VERSION})",
                    file.display(),
                    session.version,
                );
                None
            },
            Ok(_) => None,
            Err(err) => {
                warn!("Failed to parse session file at {}: {err}", file.display());
                None
            },
        }
    }

    /// Persist this session atomically. Best-effort — logs but does not panic
    /// on filesystem failure.
    ///
    /// Empty-window snapshots are NOT written: if the user closes every
    /// window and the periodic tick fires before they quit (or while
    /// alacritty idles with no windows), we don't want to overwrite the
    /// last good state with `windows: []` — that would make the next
    /// launch restore nothing. The Shift-at-launch opt-out clears
    /// explicitly when the user really wants a fresh start.
    pub fn save(&self) -> bool {
        let Some(dir) = Self::path() else { return false };
        self.save_to(&dir)
    }

    /// Return true only after a nonempty snapshot reaches its final path.
    fn save_to(&self, dir: &Path) -> bool {
        self.save_to_with(dir, &SAVE_FAILURE_WARNED)
    }

    /// [`Self::save_to`] with the failure-streak flag supplied by the caller.
    fn save_to_with(&self, dir: &Path, failure_warned: &AtomicBool) -> bool {
        if self.windows.is_empty() {
            return false;
        }
        let file = dir.join("session.json");

        if let Err(err) = fs::create_dir_all(dir) {
            log!(
                save_failure_level(failure_warned),
                "Could not create saved-state dir {}: {err}",
                dir.display()
            );
            return false;
        }

        let mut to_persist = self.clone();
        to_persist.version = CURRENT_VERSION;

        let json = match serde_json::to_string_pretty(&to_persist) {
            Ok(j) => j,
            Err(err) => {
                log!(save_failure_level(failure_warned), "Could not serialize session: {err}");
                return false;
            },
        };

        // Atomic write: temp file + rename so partial writes never corrupt
        // a previously-good session.
        let tmp = file.with_extension("json.tmp");
        if let Err(err) = fs::write(&tmp, json) {
            log!(save_failure_level(failure_warned), "Could not write {}: {err}", tmp.display());
            return false;
        }
        if let Err(err) = fs::rename(&tmp, &file) {
            log!(
                save_failure_level(failure_warned),
                "Could not rename {} -> {}: {err}",
                tmp.display(),
                file.display()
            );
            let _ = fs::remove_file(&tmp);
            return false;
        }
        failure_warned.store(false, Ordering::Relaxed);
        true
    }

    /// Remove the saved state. Called at launch when the user holds Shift
    /// (the manual replacement for macOS's "Reopen Without Restoring"
    /// gesture, now that we no longer live in the macOS-managed dir).
    pub fn clear() {
        if let Some(file) = Self::file() {
            let _ = fs::remove_file(file);
        }
    }
}

// ---------- background save worker ----------

/// Cheap per-window facts collected on the winit event-loop thread. The
/// expensive half of a snapshot (shell cwd, proc-tree walk, fd tables,
/// copilot log scan, JSON write) is derived from this seed on the worker.
#[derive(Debug)]
pub struct WindowSeed {
    /// PID of the window's shell (PTY child).
    pub shell_pid: i32,
    /// User-set tab title override, if any.
    pub tab_title: Option<String>,
    /// Session identifier reported in the Codex TUI title, possibly shortened.
    pub codex_session_id: Option<String>,
    /// Window size in physical pixels.
    pub size: Option<(u32, u32)>,
    /// Window position in screen coordinates.
    pub position: Option<(i32, i32)>,
}

/// One save tick's worth of work handed to the worker thread.
pub struct SaveRequest {
    pub windows: Vec<WindowSeed>,
    pub ai_resume: AiResumeConfig,
}

/// Background thread that turns [`SaveRequest`]s into `session.json`
/// writes, keeping proc/file scanning off the event-loop thread.
///
/// Resume commands are resolved for every request: a shell PID can stay
/// unchanged while its AI CLI starts, exits, or switches conversations.
/// The usual freshness is the 3s tick cadence plus worker processing time.
pub struct SaveWorker {
    tx: SyncSender<SaveRequest>,
}

impl SaveWorker {
    pub fn spawn() -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<SaveRequest>(1);
        let _ = std::thread::Builder::new().name("alacritty-session-save".to_string()).spawn(
            move || {
                // Last snapshot that hit disk; identical snapshots skip
                // the serialize + write entirely.
                let mut last_saved: Option<Session> = None;
                let mut guard = MassExitGuard::default();
                while let Ok(request) = rx.recv() {
                    process_save(request, &mut last_saved, &mut guard);
                }
            },
        );
        Self { tx }
    }

    /// Queue one save tick. If the worker is still busy with the previous
    /// request the tick is dropped — the next 3s tick retries. A busy
    /// worker can therefore delay persistence beyond the usual cadence.
    pub fn request(&self, request: SaveRequest) {
        match self.tx.try_send(request) {
            Ok(()) | Err(TrySendError::Full(_)) => (),
            Err(TrySendError::Disconnected(_)) => {
                warn!("Session save worker is gone; snapshot dropped");
            },
        }
    }
}

fn process_save(request: SaveRequest, last_saved: &mut Option<Session>, guard: &mut MassExitGuard) {
    // Every window resolves afresh. OpenCode ranks its fallback candidates
    // across the whole snapshot, so resolve in request order first, then let
    // the guard see the whole tick before anything is written.
    crate::cli_resume::begin_save_tick();
    let codex_daemon_paths = OnceCell::new();
    let mut resolved: HashMap<i32, (PathBuf, Option<String>)> = HashMap::new();
    for seed in &request.windows {
        let Ok(working_directory) = crate::macos::proc::cwd(seed.shell_pid) else { continue };
        let resume_command = crate::cli_resume::resume_command_for(
            seed.shell_pid,
            &working_directory,
            seed.codex_session_id.as_deref(),
            &request.ai_resume,
            &codex_daemon_paths,
        );
        resolved.insert(seed.shell_pid, (working_directory, resume_command));
    }
    guard.apply(&mut resolved, Instant::now());
    let session = snapshot(&request, |seed, _| resolved.get(&seed.shell_pid).cloned());
    persist_snapshot(session, last_saved, Session::save);
}

/// Window in which AI CLIs vanishing from several tabs count as one external
/// kill rather than the user closing chats one by one.
const MASS_EXIT_WINDOW: Duration = Duration::from_secs(15);

/// Tabs that must lose their AI CLI inside [`MASS_EXIT_WINDOW`] before the
/// losses are treated as an external kill.
const MASS_EXIT_MIN_TABS: usize = 2;

/// Keeps resume commands for tabs whose AI CLI was killed from outside.
///
/// A tab's resume command normally follows the live process tree: when the
/// CLI exits, the next tick saves the bare shell. That is right for a chat the
/// user closed, but a lockdown app, `killall` or a crashed daemon ends every
/// chat at once and leaves the tabs as shells. Without this guard the next
/// tick overwrites the saved chats and a relaunch reopens empty tabs
/// (2026-12-08: a proctoring browser's `killall` ended 15 chats 13 minutes
/// before Alacritty quit, and all 15 resume commands were lost).
///
/// When at least [`MASS_EXIT_MIN_TABS`] still-open tabs lose their CLI within
/// [`MASS_EXIT_WINDOW`], each keeps its last resume command until that tab
/// starts a new AI session or closes. A single exit stays a deliberate close.
#[derive(Debug, Default)]
struct MassExitGuard {
    /// Resume command each shell had on the previous tick (live detection only).
    previous: HashMap<i32, String>,
    /// Recent losses not yet promoted: shell pid, lost command, time lost.
    recent: Vec<(i32, String, Instant)>,
    /// Shells whose lost command is kept until a new session or tab close.
    held: HashMap<i32, String>,
}

impl MassExitGuard {
    /// Fill `resolved` (shell pid to cwd and live resume command) with held
    /// commands, after recording this tick's losses. Shells absent from
    /// `resolved` are closed tabs and drop out of every map.
    fn apply(&mut self, resolved: &mut HashMap<i32, (PathBuf, Option<String>)>, now: Instant) {
        self.recent.retain(|(pid, _, at)| {
            resolved.contains_key(pid) && now.saturating_duration_since(*at) <= MASS_EXIT_WINDOW
        });
        self.held.retain(|pid, _| resolved.contains_key(pid));

        for (pid, (_, live)) in resolved.iter() {
            match (self.previous.get(pid), live) {
                (Some(lost), None) => self.recent.push((*pid, lost.clone(), now)),
                (_, Some(_)) => {
                    // A live session supersedes anything held or pending.
                    self.held.remove(pid);
                    self.recent.retain(|(recent_pid, ..)| recent_pid != pid);
                },
                (None, None) => (),
            }
        }

        if self.recent.len() >= MASS_EXIT_MIN_TABS {
            warn!(
                "AI sessions ended in {} tabs within {}s; keeping their resume commands",
                self.recent.len(),
                MASS_EXIT_WINDOW.as_secs(),
            );
            for (pid, command, _) in self.recent.drain(..) {
                self.held.insert(pid, command);
            }
        }

        self.previous = resolved
            .iter()
            .filter_map(|(pid, (_, live))| live.clone().map(|command| (*pid, command)))
            .collect();

        for (pid, (_, command)) in resolved.iter_mut() {
            if command.is_none() {
                *command = self.held.get(pid).cloned();
            }
        }
    }
}

fn persist_snapshot(
    session: Session,
    last_saved: &mut Option<Session>,
    persist: impl FnOnce(&Session) -> bool,
) {
    if session.windows.is_empty() || last_saved.as_ref() == Some(&session) {
        return;
    }
    // A failed write must remain eligible for retry on the next tick.
    if persist(&session) {
        *last_saved = Some(session);
    }
}

fn snapshot(
    request: &SaveRequest,
    mut resolve: impl FnMut(&WindowSeed, &AiResumeConfig) -> Option<(PathBuf, Option<String>)>,
) -> Session {
    let mut windows = Vec::with_capacity(request.windows.len());
    for seed in &request.windows {
        // A window whose shell is gone is skipped, matching the previous
        // synchronous snapshot behavior.
        let Some((working_directory, resume_command)) = resolve(seed, &request.ai_resume)
        else {
            continue;
        };
        windows.push(WindowState {
            working_directory,
            tab_title: seed.tab_title.clone(),
            tabbing_id: String::new(),
            size: seed.size,
            position: seed.position,
            resume_command,
        });
    }

    Session { version: CURRENT_VERSION, windows }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_session_has_one_owner_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Session::claim_in(dir.path()).expect("first claim");
        assert!(Session::claim_in(dir.path()).is_none(), "second claim while held");

        drop(owner);
        // A child forked by a parallel test holds the descriptor until it execs.
        let reclaimed = (0..50).any(|_| {
            Session::claim_in(dir.path()).is_some() || {
                std::thread::sleep(Duration::from_millis(20));
                false
            }
        });
        assert!(reclaimed, "claim is released with its holder");
    }

    /// One guard tick: `tabs` are (shell pid, live resume command); returns the
    /// command each open tab would save.
    fn guard_tick(
        guard: &mut MassExitGuard,
        now: Instant,
        tabs: &[(i32, Option<&str>)],
    ) -> Vec<(i32, Option<String>)> {
        let mut resolved: HashMap<_, _> = tabs
            .iter()
            .map(|(pid, live)| (*pid, (PathBuf::from("/fixture"), live.map(str::to_owned))))
            .collect();
        guard.apply(&mut resolved, now);
        let mut saved: Vec<_> =
            resolved.into_iter().map(|(pid, (_, command))| (pid, command)).collect();
        saved.sort();
        saved
    }

    fn held(pid: i32, command: &str) -> (i32, Option<String>) {
        (pid, Some(command.to_owned()))
    }

    #[test]
    fn mass_exit_keeps_resume_commands_until_a_new_session_or_close() {
        let mut guard = MassExitGuard::default();
        let t0 = Instant::now();
        let live = [(1, Some("claude --resume a")), (2, Some("codex resume b")), (3, None)];
        guard_tick(&mut guard, t0, &live);

        // Both chats killed in the same tick: both commands survive.
        let shells = [(1, None), (2, None), (3, None)];
        let killed = guard_tick(&mut guard, t0 + Duration::from_secs(3), &shells);
        assert_eq!(killed, [held(1, "claude --resume a"), held(2, "codex resume b"), (3, None)]);

        // Still held long after the kill.
        let later = guard_tick(&mut guard, t0 + Duration::from_secs(900), &shells);
        assert_eq!(later, killed);

        // A new session in tab 1 replaces the held command; tab 2 closes.
        let next = guard_tick(&mut guard, t0 + Duration::from_secs(903), &[
            (1, Some("claude --resume new")),
            (3, None),
        ]);
        assert_eq!(next, [held(1, "claude --resume new"), (3, None)]);

        // Tab 2's pid coming back (reuse) must not resurrect its old chat.
        let reused = guard_tick(&mut guard, t0 + Duration::from_secs(906), &[
            (1, Some("claude --resume new")),
            (2, None),
        ]);
        assert_eq!(reused, [held(1, "claude --resume new"), (2, None)]);
    }

    #[test]
    fn mass_exit_spread_over_two_ticks_still_counts() {
        let mut guard = MassExitGuard::default();
        let t0 = Instant::now();
        guard_tick(&mut guard, t0, &[
            (1, Some("claude --resume a")),
            (2, Some("claude --resume b")),
        ]);
        // Tab 1 dies first: alone it looks deliberate, so it is not held yet.
        let first = guard_tick(&mut guard, t0 + Duration::from_secs(3), &[
            (1, None),
            (2, Some("claude --resume b")),
        ]);
        assert_eq!(first, [(1, None), held(2, "claude --resume b")]);
        // Tab 2 dies on the next tick: both are now held.
        let second = guard_tick(&mut guard, t0 + Duration::from_secs(6), &[(1, None), (2, None)]);
        assert_eq!(second, [held(1, "claude --resume a"), held(2, "claude --resume b")]);
    }

    #[test]
    fn single_or_spaced_exits_clear_the_resume_command() {
        let mut guard = MassExitGuard::default();
        let t0 = Instant::now();
        guard_tick(&mut guard, t0, &[
            (1, Some("claude --resume a")),
            (2, Some("claude --resume b")),
        ]);
        let one = guard_tick(&mut guard, t0 + Duration::from_secs(3), &[
            (1, None),
            (2, Some("claude --resume b")),
        ]);
        assert_eq!(one, [(1, None), held(2, "claude --resume b")]);
        // Second exit lands outside the window: two deliberate closes.
        let two = guard_tick(&mut guard, t0 + Duration::from_secs(60), &[(1, None), (2, None)]);
        assert_eq!(two, [(1, None), (2, None)]);
    }

    #[test]
    fn snapshot_refreshes_resume_under_unchanged_shell_pid_every_request() {
        let request = SaveRequest {
            windows: vec![WindowSeed {
                shell_pid: 42,
                tab_title: Some("work".into()),
                codex_session_id: Some("tab-session".into()),
                size: Some((800, 600)),
                position: Some((10, 20)),
            }],
            ai_resume: AiResumeConfig::default(),
        };
        // No sleeping: consecutive save requests must observe start,
        // conversation switch, and exit immediately, including cached None.
        for command in [None, Some("claude --resume first"), Some("codex resume second"), None] {
            let session = snapshot(&request, |seed, _| {
                assert_eq!(seed.shell_pid, 42);
                assert_eq!(seed.codex_session_id.as_deref(), Some("tab-session"));
                Some((PathBuf::from("/fixture"), command.map(str::to_owned)))
            });
            let window = &session.windows[0];
            assert_eq!(window.resume_command.as_deref(), command);
            assert_eq!(window.tab_title.as_deref(), Some("work"));
            assert_eq!(window.size, Some((800, 600)));
            assert_eq!(window.position, Some((10, 20)));
        }
        assert!(snapshot(&request, |_, _| None).windows.is_empty());
    }

    fn fixture_session() -> Session {
        Session {
            version: CURRENT_VERSION,
            windows: vec![WindowState {
                working_directory: PathBuf::from("/fixture"),
                tab_title: None,
                tabbing_id: String::new(),
                size: None,
                position: None,
                resume_command: None,
            }],
        }
    }

    #[test]
    fn restore_skips_ambiguous_codex_chats_but_keeps_the_tabs() {
        let mut session = fixture_session();
        let tab = session.windows.pop().unwrap();
        for (title, command) in [
            ("Motif", "codex resume 01234567-89ab-cdef-0123-456789abcdef"),
            (
                "Alac",
                "/opt/homebrew/bin/codex --old-flag resume 01234567-89ab-cdef-0123-456789abcdef",
            ),
            ("Price", "codex resume unique"),
            ("Pilot", "codexpilot resume 0123456789ABCDEF0123456789ABCDEF"),
            ("URN", "codex resume urn:uuid:01234567-89ab-cdef-0123-456789abcdef"),
            ("Audio", "claude --resume 01234567-89ab-cdef-0123-456789abcdef"),
            ("Last", "codex resume --last"),
        ] {
            session.windows.push(WindowState {
                tab_title: Some(title.into()),
                resume_command: Some(command.into()),
                ..tab.clone()
            });
        }

        session.prepare_resume_commands(&AiResumeConfig::default());

        let restored: Vec<_> = session
            .windows
            .iter()
            .map(|tab| (tab.tab_title.as_deref().unwrap(), tab.resume_command.as_deref()))
            .collect();
        assert_eq!(restored, [
            ("Motif", None),
            ("Alac", None),
            ("Price", Some("codex resume unique")),
            ("Pilot", None),
            ("URN", None),
            ("Audio", Some("claude --resume 01234567-89ab-cdef-0123-456789abcdef")),
            ("Last", None),
        ]);
    }

    /// Records captured by [`CaptureLogger`]: level and message.
    static CAPTURED: std::sync::Mutex<Vec<(Level, String)>> = std::sync::Mutex::new(Vec::new());

    struct CaptureLogger;

    impl log::Log for CaptureLogger {
        fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            let mut captured = CAPTURED.lock().unwrap_or_else(|err| err.into_inner());
            captured.push((record.level(), record.args().to_string()));
        }

        fn flush(&self) {}
    }

    /// Route `log` records into [`CAPTURED`]. Tests share the process-wide logger and run in
    /// parallel, so each assertion filters on a marker unique to its own temp dir.
    fn install_capture_logger() {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            let _ = log::set_logger(&CaptureLogger);
            log::set_max_level(log::LevelFilter::Debug);
        });
    }

    fn captured_containing(marker: &str) -> Vec<(Level, String)> {
        let captured = CAPTURED.lock().unwrap_or_else(|err| err.into_inner());
        captured.iter().filter(|(_, message)| message.contains(marker)).cloned().collect()
    }

    #[test]
    fn load_missing_file_is_silent() {
        install_capture_logger();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.json");
        assert!(Session::load_from(&file).is_none());
        assert!(captured_containing(&dir.path().to_string_lossy()).is_empty());
    }

    #[test]
    fn load_unreadable_file_warns() {
        install_capture_logger();
        let dir = tempfile::tempdir().unwrap();
        // A directory in place of the file fails with a non-NotFound read error, as a
        // permission or I/O error would.
        let file = dir.path().join("session.json");
        fs::create_dir(&file).unwrap();
        assert!(Session::load_from(&file).is_none());
        let records = captured_containing(&dir.path().to_string_lossy());
        assert!(
            records
                .iter()
                .any(|(level, msg)| *level == Level::Warn
                    && msg.contains("Failed to read session file")),
            "unreadable session file was not warned about: {records:?}"
        );
    }

    #[test]
    fn load_unsupported_version_warns() {
        install_capture_logger();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.json");
        let mut future = fixture_session();
        future.version = CURRENT_VERSION + 1;
        fs::write(&file, serde_json::to_string(&future).unwrap()).unwrap();
        assert!(Session::load_from(&file).is_none());
        let records = captured_containing(&dir.path().to_string_lossy());
        let expected = format!("version {}", CURRENT_VERSION + 1);
        assert!(
            records.iter().any(|(level, msg)| *level == Level::Warn && msg.contains(&expected)),
            "version mismatch was not warned about: {records:?}"
        );
    }

    #[test]
    fn load_current_version_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        assert!(fixture_session().save_to_with(dir.path(), &AtomicBool::new(false)));
        assert_eq!(Session::load_from(&dir.path().join("session.json")), Some(fixture_session()));
    }

    #[test]
    fn save_failure_warns_once_per_streak_and_resets_on_success() {
        install_capture_logger();
        let warned = AtomicBool::new(false);
        assert_eq!(save_failure_level(&warned), Level::Warn);
        assert_eq!(save_failure_level(&warned), Level::Debug);
        assert_eq!(save_failure_level(&warned), Level::Debug);

        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("saved");
        fs::write(&blocked, "blocked").unwrap();
        let session = fixture_session();

        // Streak already warned: the failure is still recorded, but at debug.
        assert!(!session.save_to_with(&blocked, &warned));
        let marker = blocked.to_string_lossy().into_owned();
        let records = captured_containing(&marker);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].0, Level::Debug);
        assert!(warned.load(Ordering::Relaxed));

        // A success ends the streak, so the next failure warns again.
        let good = dir.path().join("good");
        assert!(session.save_to_with(&good, &warned));
        assert!(!warned.load(Ordering::Relaxed));
        assert!(!session.save_to_with(&blocked, &warned));
        let records = captured_containing(&marker);
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(records[1].0, Level::Warn);
        assert!(records[1].1.contains("Could not create saved-state dir"));
    }

    #[test]
    fn failed_persistence_retries_identical_snapshot_after_recovery() {
        for failure in ["mkdir", "write", "rename"] {
            let dir = tempfile::tempdir().unwrap();
            let destination = dir.path().join("saved");
            match failure {
                "mkdir" => fs::write(&destination, "blocked").unwrap(),
                "write" => fs::create_dir_all(destination.join("session.json.tmp")).unwrap(),
                _ => fs::create_dir_all(destination.join("session.json")).unwrap(),
            }
            let session = fixture_session();
            let mut last_saved = None;
            persist_snapshot(session.clone(), &mut last_saved, |s| s.save_to(&destination));
            assert!(last_saved.is_none(), "{failure} must not mark snapshot saved");
            match failure {
                "mkdir" => fs::remove_file(&destination).unwrap(),
                "write" => fs::remove_dir(destination.join("session.json.tmp")).unwrap(),
                _ => fs::remove_dir(destination.join("session.json")).unwrap(),
            }
            persist_snapshot(session.clone(), &mut last_saved, |s| s.save_to(&destination));
            assert_eq!(last_saved.as_ref(), Some(&session));
            let persisted: Session =
                serde_json::from_slice(&fs::read(destination.join("session.json")).unwrap())
                    .unwrap();
            assert_eq!(persisted, session);
            persist_snapshot(session, &mut last_saved, |_| panic!("unchanged success must skip"));
        }
    }

    #[test]
    fn failure_and_empty_snapshot_preserve_last_successful_state() {
        let dir = tempfile::tempdir().unwrap();
        let old = fixture_session();
        assert!(old.save_to(dir.path()));
        let original = fs::read(dir.path().join("session.json")).unwrap();
        let mut last_saved = Some(old.clone());
        let mut changed = old.clone();
        changed.windows[0].tab_title = Some("changed".into());
        fs::create_dir(dir.path().join("session.json.tmp")).unwrap();
        persist_snapshot(changed.clone(), &mut last_saved, |s| s.save_to(dir.path()));
        assert_eq!(last_saved.as_ref(), Some(&old));
        assert_eq!(fs::read(dir.path().join("session.json")).unwrap(), original);
        let empty = Session::default();
        assert!(!empty.save_to(dir.path()));
        persist_snapshot(empty, &mut last_saved, |_| panic!("empty must skip"));
        assert_eq!(last_saved.as_ref(), Some(&old));
        assert_eq!(fs::read(dir.path().join("session.json")).unwrap(), original);
        fs::remove_dir(dir.path().join("session.json.tmp")).unwrap();
        persist_snapshot(changed.clone(), &mut last_saved, |s| s.save_to(dir.path()));
        assert_eq!(last_saved.as_ref(), Some(&changed));
    }
}
