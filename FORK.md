# Alacritty Fork — macOS Features and Sixel Graphics

This branch (`feature/named-tabs-and-swipe`) is a fork of [upstream
Alacritty v0.17.0](https://github.com/alacritty/alacritty) with macOS-specific
quality-of-life additions, layered on top of the existing native NSWindow
tab support, plus Sixel graphics from ayosec's Alacritty fork.

The tab, session, and budget features are gated on `target_os = "macos"`.
Sixel parsing and rendering are cross-platform.

## Added features

| Feature | Trigger / behavior |
|---|---|
| **Two-finger swipe between tabs** | Horizontal trackpad pan accumulating ≥ 50 px (within 25° of horizontal) fires `SelectNextTab` / `SelectPreviousTab`. Swipe right → previous, swipe left → next (Apple swipe-between-pages convention). |
| **Inline tab rename** | `Cmd+Shift+R` opens a live prompt — keystrokes update the NSWindowTab title in place. `Enter` commits, `Esc` cancels, `Ctrl+W` deletes a word, `Ctrl+U` clears, `Backspace` deletes a character. |
| **Reset tab title** | `Cmd+Shift+Opt+R` clears any user override, reverting to the auto-derived window title. |
| **Activity indicator** | On macOS, the square spinner follows the root OSC 7501 `working` state. Programs without status reporting use the PTY process-tree fallback. |
| **Needs-attention indicator** | Root `blocked` shows `?` until answered (question, permission or auth). Root `done` shows 🔵 and `error` shows `!` on unfocused tabs until viewed. Root `idle` clears the prefix. Child reports never change the tab. Ordinary BEL still marks unfocused tabs that have no root status. |
| **Close confirmation** | `Cmd+W`, `Cmd+Q`, and red-button close raise a native `NSAlert` ("Close" / "Cancel") when a foreground subprocess is running. "Close" is the default (gets the Return key); "Cancel" gets Escape. |
| **Double-Escape clears input line** | Pressing Escape twice within 400 ms emits `Ctrl-A` + `Ctrl-K` (`\x01\x0b`) to the PTY after the normal Escape, clearing the current readline / TUI prompt input. Also exposed as bindable `Action::ClearInputLine`. Set `keyboard.double_escape_clear = false` to turn it off (default `true`); see [Double-Escape and Vim](#double-escape-and-vim). |
| **Session restoration** | Windows reopen on next launch with their cwd, tab group, tab title, size, and screen position preserved. Restored windows share a fresh launch-local tabbing ID so they reopen as tabs in one window without replaying stale AppKit IDs. Persisted to `~/Library/Application Support/org.alacritty/session.json`. Hold Shift at launch to opt out. Only one instance restores and saves (it holds `session.lock`); a second instance, or one started with `-e`, `--working-directory` or `--title`, does neither. |
| **Per-tab AI session resume** | Alacritty saves each tab's title with its own resume command. Claude uses its per-PID session marker, Copilot uses the process log, and Codex uses the current session ID from its terminal title. Codex sessions keep their launch `--profile` (`mimo`/`stepfun`/`openrouter` replay through the `xmo`/`xfu`/`xor` zshrc wrappers). A Codex launched from a `cdx` account store (`CODEX_HOME` under `~/.codex-accounts/<label>`) saves that `CODEX_HOME` as a prefix and replays through it; the stock `~/.codex` needs none, and no other environment variable is saved. For older Codex or Codexpilot launches without an ID in the title, a unique process-owned rollout or explicit launch ID is used. Saved commands are normalized on load against current TOML flags, `copilot` restore defaults to `--mouse=on` unless you already configured a mouse flag, `codexpilot` sessions replay as `codexpilot resume <id>` instead of plain `codex`, and `codex resume --last` is not persisted or replayed for restored tabs because it collapses multiple tabs into one conversation. Claude sessions keep their provider route: a session whose `--settings` carries a known wrapper endpoint is replayed **through that zshrc wrapper** (`cglm`/`cqwn`/`cmo`/`cfu`/`crt`/`cor`/`coc`) so the wrapper re-derives its own auth tokens and model maps — nothing sensitive ever enters `session.json`. `crt` sessions pin the originating `~/.claude-accounts/<label>` store via `--account` (the stock `~/.claude` store pins `default`); non-`crt` stores bind through a `CLAUDE_CONFIG_DIR` prefix, and session markers are searched in both `~/.claude/sessions/<pid>.json` and `~/.claude-accounts/*/sessions/<pid>.json`. Unknown http(s) endpoints fall back to a URL-only `--settings` rebuild (never silently moved onto paid subscription credits), and non-HTTP endpoints are not resumed at all. opencode (launched through the `ooc` shell wrapper) resolves from argv `--session <id>` when present, else from the newest unclaimed top-level `session_v2` row in `~/.local/share/opencode/opencode.db` (read via `sqlite3 -readonly -json`, so a `|` in a directory path cannot corrupt the parse) ranked by open (`time_suspended IS NULL`) then directory match then `time_updated` (opencode 2.0.26 stopped logging `session.id=`, and bare TUI argv carries no id, so the first restore is a best-effort claim — once replayed as `ooc --session <id>` the mapping becomes exact). Only named subcommands (`run`, `serve`, `session`, …) disqualify a process: `opencode <dir>` is still a TUI at a workspace path and resumes normally. `ooc --continue`-style commands are never persisted for the same multi-tab-collapse reason as `codex resume --last`. When two or more open tabs lose their AI CLI within 15 s (a lockdown app, `killall`, or a crashed daemon), each keeps its last resume command until it starts a new session or closes, so a later relaunch still resumes the chats; a single exit still clears the tab. Antigravity (`agy`) reads the open `~/.gemini/antigravity-cli/presence/<uuid>.lock` file descriptor from the process (falling back to argv `--resume`/`--conversation`/`-r <id>`, never `--continue`/`-c`), skips `--bg-updater`, `-p`/`--print`/`--prompt`, `--hub`, and non-TUI subcommands, and replays as `agy <flags> --resume <id>`. |
| **Cmd+A select all** | Selects the entire terminal contents (scrollback + visible area). Standard macOS shortcut, missing from upstream. |
| **Cmd-drag local selection** | In terminal mouse-reporting apps (Claude/Codex/Copilot chats, TUIs, etc.), holding `Cmd` while dragging now forces local text selection on macOS, matching the existing `Shift` bypass but with a native-feeling modifier. Use `Cmd+C` to copy; selection alone does not copy unless `selection.save_to_clipboard = true` in your config. |
| **Budget enforcement** | Daily focused-time cap + 02:00–08:00 Chicago sleep window. When exhausted, a fullscreen opaque NSView overlay covers the terminal, keystrokes are filtered, and the tab title shows `🔒 Xh Ym` countdown until the next 08:00 Central reset. One TOML-configured courtesy extension per day is enabled by default. See [Budget enforcement](#budget-enforcement) below. |
| **Window-title activity prefix** | The square spinner / `🔵` / `🔒` prefixes are written to BOTH the NSWindowTab label AND the NSWindow title bar, so they're visible whether or not the user has 2+ tabs grouped (the native tab strip only renders with multi-tab groups). |
| **Inline Sixel images** | Merged from [ayosec/alacritty graphics](https://github.com/ayosec/alacritty/tree/graphics) at `3d658d2e`. Parses Sixel in the terminal core and renders images in the OpenGL grid. Kitty graphics protocol is not included. |

## Agent tab status

Claude Code 2.1.327 probes with `OSC 7501 ; ? BEL`. The terminal echoes the query with the same terminator. Claude then reports its parent without an `id` and background tasks with an `id`. Codex 0.170.0 writes root reports directly on the displayed thread’s PTY, terminated by ST. Its pending async question becomes `blocked` when work pauses. Questions in ordinary final prose use the completion signal. A root `clear` releases the tab for the next program. [Protocol](https://www.superlogical.com/rex/docs/build/program-status) · [Claude terminal integration](https://code.claude.com/docs/en/terminal-config#see-session-status-in-your-terminal) · [Codex status producer](https://github.com/openai/codex/blob/rust-v0.170.0/codex-rs/tui/src/terminal_program_status.rs)

When another app is frontmost, a completed local agent can select its native tab without activating Alacritty. While typing in Alacritty, the current tab stays selected. The native path requires a freshly launched Alacritty process.

## Inline Sixel images

The graphics merge keeps the macOS tab, session, and budget code on this branch.
It uses `vte-graphics` for DCS parsing. Verify the decoder and renderer build
with `cargo test -p alacritty_terminal sixel` and
`cargo build --release -p alacritty`; verify the budget path with
`cargo test -p alacritty budget`. A real Sixel payload can be shown with
`cat alacritty_terminal/tests/sixel/testimage_libsixel.sixel` in a newly
launched build.

Sixel memory limits (large images can vanish from scrollback when they hit
one): a single image is capped at 4096x4096 px (larger ones are dropped);
each cell keeps at most 20 graphics (oldest dropped first); the CPU-side
pending queue holds at most 256 MiB of RGBA pixels between frames (a graphic
that would exceed it is ignored with a `log::warn!`); and the GPU holds at
most 1000 textures / 256 MiB of RGBA pixels, evicting the oldest textures
first. The constants are `MAX_GRAPHIC_DIMENSIONS`, `MAX_GRAPHICS_PER_CELL` and
`MAX_PENDING_GRAPHICS_BYTES` in `alacritty_terminal/src/graphics/mod.rs`, and
`MAX_TEXTURES_COUNT` and `MAX_TEXTURES_BYTES` in
`alacritty/src/renderer/graphics/mod.rs`; none is configurable yet.

Codex `/pets` chooses its image protocol from terminal identity. It sees
`ALACRITTY_SOCKET` before `TERM`, so the Sixel renderer alone does not make
pets appear. The `codex()` function in the tracked
`project-control-plane/home-zsh/zshrc` scopes `TERM=alacritty-sixel` and
removes `ALACRITTY_SOCKET` only for interactive Codex, after the matching
terminfo entry exists. Normal shells keep `TERM=xterm-256color`, avoiding an
unknown terminal name on SSH hosts. Install the local entry with:

```bash
tic -x -e alacritty-sixel -o "$HOME/.terminfo" extra/alacritty.info
```

Relaunch Alacritty after replacing the app binary; an already-running process
still uses its old renderer.

## Keybindings reference

All added bindings live in `alacritty/src/config/bindings.rs` under the
macOS `platform_key_bindings()` function and can be overridden in your
`alacritty.toml` like any upstream binding:

| Key | Action |
|---|---|
| `Cmd+Shift+R` | `PromptRenameTab` |
| `Cmd+Shift+Opt+R` | `ResetTabTitle` |
| `Enter` (in rename mode) | `TabRename::Confirm` |
| `Esc` (in rename mode) | `TabRename::Cancel` |
| `Ctrl+W` (in rename mode) | `TabRename::DeleteWord` |
| `Ctrl+U` (in rename mode) | `TabRename::Clear` |
| `Backspace` (in rename mode) | `TabRename::DeleteChar` |
| `Ctrl+C` (in rename mode) | `TabRename::Cancel` |
| `Cmd+A` | `SelectAll` (terminal contents — scrollback + visible) |
| `Cmd+drag` | Local text selection even when the app has enabled terminal mouse mode |
| `Cmd+Shift+Ctrl+E` | `GrantCourtesy` (spend the once-per-day courtesy budget extension) |

To rebind, e.g., the inline rename to `Cmd+R` instead:

```toml
[[keyboard.bindings]]
key = "R"
mods = "Command"
action = "PromptRenameTab"
```

To bind `ClearInputLine` to `Cmd+Backspace` (so you don't have to double-tap Escape):

```toml
[[keyboard.bindings]]
key = "Back"
mods = "Command"
action = "ClearInputLine"
```

## Double-Escape and Vim

The double-Escape clear-line fires on any second `Escape` within 400 ms of the
first, whatever application is in the foreground. Alacritty cannot see the
mode of a hosted application: `TermMode::VI` is Alacritty's own selection
mode, not Vim's normal/insert mode. In Vim normal mode a fast Esc-Esc therefore
sends `Ctrl-A` (increment number under cursor) and `Ctrl-K` (digraph prefix) after the mode keys.

If you hit this, opt out in `alacritty.toml`; the default (`true`) is
unchanged behavior:

```toml
[keyboard]
double_escape_clear = false
```

With the key off, `ClearInputLine` stays available as a binding (see the
`Cmd+Backspace` example above). A foreground-process heuristic (disable only
while `vim`/`nvim` is the PTY foreground) may be layered on top later.

## Configuration interactions

- `window.dynamic_title = false` is respected: the static window title is
  used as the base for the activity prefix (so you see `◰ Alacritty`
  instead of `⠿ <shell-derived-title>`). Cmd+Shift+R rename overrides
  still work and compose with the prefix.
- `window.decorations = "None"` disables all native tab features (upstream
  behavior — tabs require a titlebar). Cmd+W/Q confirmation still works.
- `mouse.bindings` for `WheelUp` / `WheelDown` (new in upstream 0.17.0)
  can be used alongside the gesture detection if you want per-tick
  wheel-to-tab in addition to the gesture.

## AI Resume Flags

Resume command flags are configured in `alacritty.toml`, not hardcoded in
the restore logic:

```toml
[ai_resume.claude]
flags = ["--permission-mode", "auto"]

[ai_resume.codex]
flags = ["--dangerously-bypass-approvals-and-sandbox"]

[ai_resume.copilot]
flags = ["--yolo"]

[ai_resume.opencode]
flags = ["--yolo"]

[ai_resume.antigravity]
flags = ["--dangerously-skip-permissions"]
```

The Rust code owns session detection and command shape (`claude --resume`,
`codex resume`, `copilot --resume=`, `ooc --session`, `agy --resume`); this section owns local permission
policy. Saved session commands are normalized through the current config
before replay, so changing TOML applies to old saved sessions on the next
launch. Copilot restores automatically add `--mouse=on` unless your
configured flags already include `--mouse`, `--mouse=...`, or `--no-mouse`.

### Codex session ownership

Configure Codex's terminal title in `~/.codex/config.toml` so the ID follows
the currently displayed conversation, including after `/resume`, `/fork` and
`/new`. The file setting also works with the managed daemon.

```toml
[tui]
terminal_title = ["activity", "thread-name", "project-name", "app-name", "session-id"]
```

Alacritty hides the trailing Codex app name and ID. It checks open rollout
files for the ID, including rollouts held by the managed daemon of the stock
login or of any cdx account. A fresh chat
without a rollout restores as a shell. Custom layouts can change the visible
fields while keeping the Codex app name and session ID as the last two items.

Alacritty saves native tab order and each tab's last confirmed custom title.
Older snapshots can contain incorrect pairs from the shared daemon heuristic.
If multiple tabs point to one Codex chat, Alacritty opens those tabs as shells.
Run `codex resume` in each affected tab and pick its intended chat to restore
the correct mapping.

## Troubleshooting

**Features stopped working after a Homebrew upgrade.** `brew upgrade
alacritty` overwrites `/Applications/Alacritty.app/Contents/MacOS/alacritty`.
Run your `/update` slash command to rebuild and reinstall the fork
automatically (it tracks `.fork-sha` in the bundle and rebuilds whenever
that marker doesn't match `git HEAD`). Manual fallback:

```bash
cd ~/Projects/alacritty
cargo build --release -p alacritty
tic -x -e alacritty-sixel -o "$HOME/.terminfo" extra/alacritty.info
cp target/release/alacritty /Applications/Alacritty.app/Contents/MacOS/alacritty.new
mv -f /Applications/Alacritty.app/Contents/MacOS/alacritty.new /Applications/Alacritty.app/Contents/MacOS/alacritty
SIGNING_IDENTITY="${SPARKLES_LOCAL_CODESIGN_IDENTITY:-Brandon Lind Code 2}"
echo "$(git rev-parse HEAD)" > /Applications/Alacritty.app/Contents/MacOS/.fork-sha
codesign --force --deep --sign "$SIGNING_IDENTITY" /Applications/Alacritty.app
codesign --verify --deep --strict /Applications/Alacritty.app
```

**Activity indicator never appears.** Check that `proc_listpids` sees the
child — `pgrep -P $(pgrep -fl 'login -fp brandonlind' | head -1 | awk '{print $1}')`
should list at least the subprocess you ran. If it does, but the indicator
is still missing, the 500 ms polling tick may have been unscheduled — relaunch
to retrigger.

**Codex tabs disappear from saved sessions after an npm update.** The update can
unlink the executable of a still-running Codex process. macOS then returns no
`proc_pidpath`, even though the process still holds its conversation rollout open.
The resolver falls back to the executable path saved by `KERN_PROCARGS2`, then uses
the same per-process rollout/explicit-session lookup. It never falls back to the
newest conversation across tabs. Regression checks:
`cargo test -p alacritty executable_removal -- --test-threads=1`.

**Session doesn't restore.** Verify the saved-state file exists:

```bash
ls -la "$HOME/Library/Application Support/org.alacritty/"
```

If `session.json` is missing there, the periodic save hasn't fired yet (give it
~5 seconds after launch). If it's present but old, the snapshot writer
may have been blocked by I/O — turn on event logging in the config:

```toml
[debug]
print_events = true
log_level = "Trace"
```

then watch the log for `TabActivityTick` / `SessionSaveTick` user events
to confirm the timers are firing.

**Drag-out doesn't work.** It's intentionally disabled — see the table
above. Click-in-existing-selection now falls back to clearing and
starting a new selection.

**Cmd+Q closes without prompting.** Confirmation only fires when the
shell has a foreground subprocess. At an idle shell prompt, Cmd+Q quits
immediately by design.

## Budget enforcement

A commitment-device subsystem that caps how long alacritty can be used
each day. Designed for users who want to break passive-attention habits
around terminal-based AI tools.

### What it does

| Component | Trigger | Effect |
|---|---|---|
| 1-second tick | Background timer | Increments `active_seconds` while any alacritty window is focused. |
| Hide-when-inactive | After `background_grace_seconds` (default 300 s) of no focus | Calls `NSApp.hide()`. Counter stops while hidden. Counter resumes on next focus. |
| Cap exhaustion | `active_seconds >= cap_seconds` (default 10 800 = 3 h) | Block engages: input filtered, lockout overlay rendered. |
| Sleep window | Wall-clock time between `sleep_start_hour` (default 02:00) and `sleep_end_hour` (default 08:00) Chicago | Block engages regardless of remaining cap. |
| Courtesy extension | User clicks the overlay button or presses `Cmd+Shift+Ctrl+E` | One-shot per day: adds `courtesy_seconds` to the budget window, lifts the budget-exhausted block. Enabled by default; can be disabled with `allow_courtesy = false`. |
| Weekly extension | User redeems from the overlay after the daily cap is spent | Adds `weekly_extension_seconds` (default 3600 = 1 h) of budget, drawn from a `weekly_extension_allowance_seconds` pool (default 21600 = 6 h/week). Enabled by default; disable with `allow_weekly_extensions = false`. Unavailable during the sleep window and while an extension is already active. |
| Day boundary | Wall-clock crosses `sleep_end_hour` Chicago **forward** | `active_seconds = 0`, `courtesy_used = false`. New day. A day key that moves *backwards* (system clock set back) is refused: counters and the stored key are kept. |
| Week boundary | ISO week key advances **forward** | Weekly extension allowance and `weekly_active_seconds` reset. Backwards moves are refused, same as the day boundary. |
| Damaged state file | `usage.json` exists but does not parse | Fails closed with a `warn!`: legible counters are kept verbatim, anything unreadable is treated as already spent. Only a genuinely **absent** file starts at zero. |

**Effective default ceiling: 3 h/day + a 15-min courtesy + up to 6 h/week of
weekly extensions.** All three are on by default; set `allow_courtesy = false`
and `allow_weekly_extensions = false` to get a hard 3 h/day.

The overlay is a fullscreen opaque `NSView` over the GL surface — terminal
content is invisible behind it. A one-shot courtesy button appears while
the budget-exhausted block is active and the courtesy is still available;
it does not appear during the 02:00–08:00 sleep window or after it has
already been used that day. Keystrokes are filtered at the input layer
(the overlay also absorbs them via first-responder, so it's
belt-and-suspenders). Quitting + relaunching alacritty does not reset the
block — usage state persists to disk.

### Config (`[budget]` in `alacritty.toml`)

```toml
[budget]
enabled = true                  # enforcement: cap, sleep window, lockout overlay
track_usage = true              # tracking: counter + hide_when_inactive, even with enabled = false
cap_seconds = 10800             # 3 h
sleep_start_hour = 2            # 02:00 Chicago
sleep_end_hour = 8              # 08:00 Chicago; daily reset
timezone = "America/Chicago"    # any IANA name; falls back to Chicago on parse error
hide_when_inactive = true
background_grace_seconds = 300  # 5 min grace before hide
allow_courtesy = true            # one courtesy per day
courtesy_seconds = 900           # 15 min courtesy duration
allow_weekly_extensions = true   # weekly extension pool, ON by default
weekly_extension_seconds = 3600  # 1 h per redemption
weekly_extension_allowance_seconds = 21600  # 6 h of extension per ISO week
```

All fields have sensible defaults; the section is optional. Tracking and
enforcement are separate: `enabled = false` disables the lockout (no cap,
no sleep window, no overlay) while `track_usage = true` keeps counting
focused time, hiding after the grace period, and serving `/usage`. With
`enabled = true` tracking always runs regardless of `track_usage`.

### Persistent state — `~/Library/Application Support/org.alacritty/usage.json`

```json
{
  "date_chicago": "2026-05-22",
  "active_seconds": 4127,
  "courtesy_used": false,
  "courtesy_expires_at": null,
  "updated_at": 1779485231
}
```

Written via atomic temp-file-rename on every 1-second tick that changes a
counter (so the crash loss bound stays ≤1s whenever time is being
counted), plus a ~60s `updated_at` heartbeat while idle/hidden. The live
state itself is in-memory, shared between the event loop and the daemon
thread; the file exists for persistence across relaunches. Each budget tick also merges the file as other instances saved it (`sync_from_disk`): for the same day, counters take the larger value and a spent courtesy stays spent. Day rollover
happens automatically when `date_chicago` no longer matches "today" (per
the configured timezone + sleep_end_hour offset).

### HTTP daemon — `127.0.0.1:38121`

Spawned at startup when `[budget] enabled = true`. Single background
thread, std::net::TcpListener, hand-rolled HTTP/1.1, no external deps.
Serves the in-memory budget state shared with the event loop (no disk
read per request); `POST /courtesy` grants on that shared state and
dispatches `GrantCourtesy` through the event-loop proxy so the overlay
clears immediately. Config values in the payload track TOML live-reloads.

**`GET /usage`** → 200 OK, JSON:
```json
{
  "date_chicago": "2026-05-22",
  "active_seconds": 4127,
  "cap_seconds": 10800,
  "courtesy_used": false,
  "courtesy_expires_at": null,
  "updated_at": 1779485231,
  "blocked": false,
  "reason": null,                       // "sleep_window" | "budget_exhausted" | null
  "seconds_until_unlock": 0,
  "timezone": "America/Chicago"
}
```

**`POST /courtesy`** → only meaningful when `allow_courtesy = true`
- `200 OK` + updated JSON on success
- `409 Conflict` `{"error":"already_used"}` if already spent today
- `403 Forbidden` `{"error":"courtesy_disabled"}` when not explicitly enabled
- `403 Forbidden` `{"error":"sleep_window"}` during the sleep window (extension is meaningless then — block lifts at `sleep_end_hour` regardless)
- `403 Forbidden` `{"error":"missing_grant_header"}` when the `X-Alacritty-Budget: 1` header is absent

**`POST /weekly-extension`** → only meaningful when
`allow_weekly_extensions = true`
- `200 OK` + updated JSON on success
- `403 Forbidden` `{"error":"weekly_extension_disabled"}` / `{"error":"sleep_window"}`
- `409 Conflict` `{"error":"weekly_extension_active"}` / `{"error":"weekly_extension_spent"}`

**`OPTIONS *`** → 204 (CORS preflight).

#### Origin allowlist (the daemon is a mutating endpoint on loopback)

CORS headers are emitted **only** for an allowlisted `Origin`, and the
matched origin is echoed verbatim — never `*`. Allowlisted = exactly
`https://aisparkles.com` and `https://www.aisparkles.com`, matched
byte-for-byte (`ALLOWED_ORIGINS` in `budget_daemon.rs`). **No loopback
origin is allowlisted** — a blanket loopback arm would make every dev
server the user has open (`http://localhost:3000`, a Vite port, …) a
fully trusted caller that can spend the courtesy and the weekly
extension. The Tauri shell does not need one: its WebView navigates to
`https://www.aisparkles.com`, and its native side calls the daemon with
`ureq`, which sends no `Origin`. Adding an origin means adding the exact
`scheme://host:port` string to that constant — never a wildcard, suffix
match, or host class.
`Access-Control-Allow-Private-Network: true` rides along with those
headers only, so Chromium's
private-network preflight can never be satisfied by an arbitrary public
page.

Both `POST` routes additionally require the non-simple request header
`X-Alacritty-Budget: 1`. A browser cannot send it without a successful
preflight, and the preflight is unanswered for non-allowlisted origins —
so a website open in another app while the terminal is locked cannot
spend the courtesy or the weekly-extension allowance. CLI callers add the
header explicitly:

```sh
curl -X POST -H 'X-Alacritty-Budget: 1' http://127.0.0.1:38121/courtesy
```

A request with no `Origin` at all (curl, native Tauri side) gets no CORS
headers, which it does not need, but still must carry the grant header on
the POST routes.

### Consumers

- Pomodoro BudgetCard (`brandonai` site, `resources/js/pomodoro/components/BudgetCard.tsx`) — polls `/usage` every 5 s, renders countdown + progress bar + courtesy button.
- Sparkles Pomodoro Tauri app (`~/Projects/sparkles-pomodoro-app/`) — menu-bar tray icon polls `/usage` (5 s while a pomodoro timer runs, once per minute idle), surfaces "⌛ 2h 14m" or "🔒 Xh Ym".

If alacritty isn't running, both consumers gracefully degrade to a
"Companion offline" state.

### Code locations

```
alacritty/src/budget.rs                 — runtime Budget state + day boundaries + courtesy
alacritty/src/config/budget.rs          — BudgetConfig deserialised from [budget]
alacritty/src/budget_daemon.rs          — HTTP daemon (single thread, std::net only)
alacritty/src/display/lockout_overlay.rs — NSView + NSTextField + NSButton overlay
alacritty/src/event.rs                  — BudgetTick handler, AppFocusState state machine
                                          (next_focus_state pure helper for testability)
alacritty/src/config/bindings.rs        — Action::GrantCourtesy binding
alacritty/src/input/mod.rs              — keystroke filter when block is in effect
```

Test coverage: `cargo test --release --bin alacritty` runs 125 tests
including 12 for the daemon (routing, CORS, JSON shape), 11 for the focus
state machine, and 5 for the budget model itself.

## Updating

### Pulling upstream into the fork

```bash
cd ~/Projects/alacritty
git fetch origin
git checkout feature/named-tabs-and-swipe
git rebase origin/master   # or merge — your preference
# resolve conflicts if any
cargo build --release -p alacritty
# /update or the manual install commands above
```

### After upstream releases a new version

The `/update` skill handles the rebuild + reinstall automatically. After
pulling upstream, you may need to re-verify that the fork's binding tables
still resolve (`platform_key_bindings()` may grow new entries upstream).

## Files added/touched

```
alacritty/src/session.rs                  (NEW)  — session persistence
alacritty/src/cli_resume.rs               (NEW)  — per-tab AI-CLI session resume resolver
alacritty/src/budget.rs                   (NEW)  — daily-usage budget state + day boundaries
alacritty/src/config/budget.rs            (NEW)  — [budget] config struct
alacritty/src/budget_daemon.rs            (NEW)  — localhost HTTP daemon (127.0.0.1:38121)
alacritty/src/display/lockout_overlay.rs  (NEW)  — fullscreen NSView lockout
alacritty/src/display/window.rs           — AppKit FFI (tab title, NSAlert, lockout install/hide)
alacritty/src/display/mod.rs              — TabActivity, apply_tab_title → both tab + window title
alacritty/src/event.rs                    — RenameTabState, BudgetTick, AppFocusState, next_focus_state
alacritty/src/input/mod.rs                — tab_swipe_step, ClearInputLine, budget keystroke filter
alacritty/src/input/keyboard.rs           — double-Esc detection (gated by keyboard.double_escape_clear), rename input routing
alacritty/src/config/ui_config.rs          — [keyboard] double_escape_clear opt-out (default true)
alacritty/src/config/bindings.rs          — RENAME_TAB BindingMode, SelectAll, GrantCourtesy
alacritty/src/macos/proc.rs               — list_children(), list_descendants(), pid_path, start_tvsec
alacritty/src/window_context.rs           — session_snapshot, restored_size/position application
alacritty/src/scheduler.rs                — Topic::TabActivity, SessionSave, BudgetTick, ResumeCommand
alacritty/src/cli.rs                      — restored_* fields on WindowOptions
alacritty/src/main.rs                     — spawns the budget daemon when [budget] enabled
alacritty/Cargo.toml                      — objc2-app-kit features (NSColor, NSFont, NSTextField,
                                            NSText), chrono, chrono-tz
```

## Maintainership

This fork is unrelated to upstream maintainership. Issues with these
additions: file under the user's own fork; do **not** open them against
[alacritty/alacritty](https://github.com/alacritty/alacritty). For
upstream-only behavior, restore `/Applications/Alacritty.app/Contents/MacOS/alacritty.orig`
in place of the patched binary.

## Dependency checks when rebasing

Check the owning target before removing a crate. A macOS build skips both the
Windows PTY and much of the Linux window setup.

- In `alacritty/build.rs`, `gl_generator` writes OpenGL bindings and
  `embed-resource` compiles Windows resources. Neither needs an import in main.
- In `alacritty/src`, `cli.rs` uses `clap` for parsing and `clap_complete` for
  shell completions. Config discovery uses `dirs` and `xdg`, while `home`
  resolves user paths for imports and CLI session recovery. Keep `serde_yaml`
  for legacy inputs, `toml_edit` for migration and `notify` for live reload.
- Session persistence in `session.rs` uses `serde` and `serde_json`. Session and
  CLI recovery tests use `tempfile` for isolated fixtures. In `budget.rs`,
  `chrono` handles time calculations and `chrono-tz` supplies Chicago time.
- Window events use `winit`, GL contexts use `glutin` and window icon decoding
  uses `png` to normalize the embedded 16-bit X11 icon to 64 × 64 RGBA8.
  The glyph cache uses `crossfont` for rasterization and `ahash` for lookups.
  Keep Crossfont 0.8 while Winit 0.30 uses sctk-adwaita 0.10. Crossfont 0.9
  requires a different Fontconfig binding and Cargo cannot link both.
  Clipboard access goes through `copypasta`. On X11, keep
  `x11-clipboard` pinned until a release includes both the selection ownership
  fix (`19ab216`) and the interrupted poll retry (`c94830b`). The latter keeps
  clipboard service running after suspend on FreeBSD. macOS integration
  calls Objective-C via `objc2`, with `objc2-app-kit` for native UI and
  `objc2-foundation` for system types including locale data.
- In `alacritty_terminal/src`, `term/cell.rs` bounds zero-width characters
  with `arrayvec`. Graphics cells use `smallvec` for inline storage. Search
  uses `regex-automata`, cell sizing uses `unicode-width`, terminal modes
  use `bitflags` and clipboard escape sequences use `base64`.
- Terminal synchronization uses `parking_lot` and event readiness uses
  `polling`. Unix TTY setup uses `rustix-openpty` for PTY allocation, `libc`
  for system calls and `signal-hook` for signal handling. Windows TTY code
  uses `windows-sys` for native APIs, `miow` for pipes and `piper` to bridge
  blocking I/O.
- In `alacritty_config_derive/src`, `syn` parses derive inputs, `proc-macro2`
  represents token streams and `quote` generates the replacement code.
