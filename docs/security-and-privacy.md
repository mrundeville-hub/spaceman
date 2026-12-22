# Security And Privacy

## Accessibility Scope

Spaceman uses macOS Accessibility permission to enumerate eligible windows, read their role, state,
title, `AXDocument` path, position, and size, inspect focus, and focus, move, or resize them,
alongside Core Graphics window lists, display topology, input-source tables, and pointer state.

While tiling runs, the following session event taps are active (and removed while paused):

- **Trackpad swipe taps:** watch 3- and 4-finger horizontal swipes through a listen-only tap on
  gesture and pointer events (so Touch Bar touches pass untouched), plus a separate active tap on
  `ScrollWheel` alone that suppresses matching app scroll / momentum events unless
  `trackpad_swipe_suppress_scroll = false` or `trackpad_swipe = false`.
- **Option key tap (listen-only):** reads only virtual key codes and modifier flags when `Option` is
  pressed (never typed characters, nothing stored) to detect undelivered shortcuts and check
  `IsSecureEventInputEnabled()` / IORegistry console-user PID so Spaceman can name an app holding
  Secure Input (Spaceman never enables Secure Input itself). The setup tour's `Try it` step uses the
  same tap while open and holds global hotkeys while focused so practice presses move only its
  miniature desktop.

With `[labs] command_tab = true`, the Option tap also observes `Command` release, and an active
`kCGHIDEventTap` turns on strictly while the `⌘Tab` Desk Switcher is visible (never during ordinary
typing), reading virtual key codes and modifiers to swallow only the switcher's own `⌘` chords and
sending `NSRunningApplication` quit/hide on `Q` / `⇧H`.

Spaceman restricts tiling writes to eligible normal-level, non-minimized, non-fullscreen windows
with settable positions (parking movable non-resizable windows without resizing them), and rescues
(and keeps focus on) off-screen modal dialogs on layers 0, 3 (`NSFloatingWindowLevel`), and 8
(`NSModalPanelWindowLevel`) when their app's workspace restores or receives focus. Its sole action
inside another app's UI is `spaceman ctl move-tab`, which inspects trailing menu-bar item
identifiers and titles in memory to press `Move Tab to New Window`. Disabling System Integrity
Protection is never required.

## Data Handling

Spaceman collects no telemetry or analytics. Source builds make no network requests of their own;
in a copy installed by `scripts/update`, `Check for Updates...` runs that script, which fetches `dev`
with `git` and lets `cargo` download dependencies pinned in `Cargo.lock`.
`SPACEMAN_DISABLE_UPDATES=1` disables update checks per launch. Release builds poll
`https://anoma.ly/release/spaceman/desktop/<channel>.json` over HTTPS (system TLS roots, no
redirects, sending only `User-Agent: spaceman/<channel>/<version>`, `If-None-Match`, and `Range`)
and download archives solely from `https://anoma.ly/release/spaceman/files/`. Downloaded archives
are capped at 256 MiB, verified by SHA-256 against the manifest, and checked with
`codesign --verify --deep --strict` against `app/update-requirement.txt` (`anomaly.spaceman`, team
`5NZ4Q7NXJ4`, notarized) before `Info.plist` is read; updates install only on `Install & restart` or
quit after parked windows restore (see [Releasing](releasing.md)).

`Launch at Login` uses macOS `SMAppService` with no helper daemon or LaunchAgent. Setup Tour's
suggested arrangement runs locally from bundle IDs, `LSApplicationCategoryType`, window sizes, and
display widths without reading window titles, and touches `com.apple.WindowManager` preferences
(`GloballyEnabled`, `EnableTilingByEdgeDrag`) only when you click `Turn off`.

Window titles and `AXDocument` paths are read in memory for rule matching and multi-window relaunch
recall. They are stored only in mode-`0600` `window-memory.json` (only for apps remembering two or
more windows) and are excluded from `workspace-state.json`, `parked-windows.json`, `journal.jsonl`,
`agent.log`, `spaceman ctl debug`, `spaceman doctor`, `spaceman hud`, snapshots, fixtures, the
Workspace HUD, Window Overlay, and the `⌘Tab` switcher.

Local files live under mode-`0700` `~/Library/Application Support/Spaceman/` (JSON state files use
atomic replacement; review before sharing):

- `config.toml`: user configuration
- `workspace-state.json`: active/previous workspaces, display-UUID lanes, logical slots, focus
  intent, Fullscreen Layout, floating/pinned ownership, split trees, and scrolling column widths
  (no titles)
- `parked-windows.json`: physical process/window IDs and original recovery frames (no titles)
- `window-memory.json` (`0600`): per-bundle remembered workspace, float state, frame, split
  neighbors/weights, and (for multi-window apps only) local title and `AXDocument` path
- `agent.log` and `agent.log.prev` (`0600`, rotated past 5 MB; stderr on terminal launches):
  timestamped runtime events, PIDs/window IDs, frames, input-age metadata, and once-per-incarnation
  title-free `AXRole`/`AXSubrole`/`AXError` observation diagnostics, never titles or keys
- `journal.jsonl` and `journal.jsonl.1` (`0600`, rotated past 4 MiB): arrangement snapshots, diffs,
  debounced anomalies, and Secure Input holds (`>= 1.5 s` or blocking `Option`) for `spaceman doctor`
- `onboarding-step`, `onboarding-complete`, and `paused-after-skip` (`0600`): setup-tour progress
  and deferred-start pause marker (written on early tour dismissal or `Undo & restore`)
- `updates/`: staged update downloads, local rollout bucket, and `installed.json`
- `command-tab.json` (`0600`): agent and watchdog PIDs while the `⌘Tab` Lab holds Dock `⌘Tab` off
- `control.sock` and `control.lock` (`0600`): local Unix control socket and single-agent lock

## Native Interfaces

Alongside public Accessibility, AppKit, Carbon, Core Foundation, and Core Graphics APIs, Spaceman
dynamically resolves:

- `_AXUIElementGetWindow` to map `AXUIElement` handles to Core Graphics window IDs.
- HIServices' `GetProcessForPID` and SkyLight's `_SLPSSetFrontProcessWithOptions` /
  `SLPSPostEventRecordTo` to focus a single window without raising sibling windows on other
  displays, falling back to `AXFrontmost` and AppKit activation if unavailable.
- SkyLight's `CGSSetSymbolicHotKeyEnabled` / `CGSIsSymbolicHotKeyEnabled` when `[labs] command_tab =
  true` to disable Dock `⌘Tab`/`⌘⇧Tab` (symbolic hotkeys `1` and `2`) strictly after arming a child
  `spaceman-agent --symbolic-hotkey-watchdog` process over an anonymous pipe. If the agent exits,
  crashes, or receives `kill -9`, pipe EOF causes the watchdog to re-enable Dock `⌘Tab` within
  milliseconds (leaving it off if another app had already disabled it before Spaceman); pause,
  shortcut recording, setup-tour practice, startup recovery of `command-tab.json`, and
  `spaceman ctl restore-command-tab` also restore it.

These private symbols prevent Mac App Store distribution and carry macOS upgrade compatibility risk,
but none require disabling SIP. See [SECURITY.md](../SECURITY.md) for vulnerability reporting.