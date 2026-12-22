# Recovery And Uninstall

Spaceman parks inactive-workspace windows just past an exposed display corner (leaving at most a
1-pixel slice on screen and avoiding neighboring displays). Before moving any window off-screen, it
atomically records its original frame in:

```text
~/Library/Application Support/Spaceman/parked-windows.json
```

**Keep `parked-windows.json` until pause or quit restoration is confirmed.** Deleting it early
discards the coordinates needed to bring off-screen windows back.

## Normal Recovery

1. Pause automatic tiling: `spaceman ctl pause`.
2. Check `spaceman ctl status` until `"mode"` is `"paused"` (not `"restoring"`) and `"busy"` is `false`.
3. Quit if desired: `spaceman ctl quit`, then wait for `pgrep -x spaceman-agent` to exit.
4. Confirm that formerly hidden windows are visible on screen before touching state files.

`pause` retries failed restorations until they succeed or tiling resumes. `quit` (and macOS logout,
restart, or shutdown) retries for up to 15 seconds and then exits, keeping any unrestored entries in
`parked-windows.json` for the next launch (exiting immediately if the worker thread is gone), so a
completed quit alone does not prove every window returned; run `pause` first when confirmation
matters. `spaceman ctl restart` and in-app `Install & restart` cancel after 45 seconds and keep
running rather than swapping the app bundle with windows still parked. Never kill `spaceman-agent`
while the menu reports `Restoring windows` unless it is genuinely stuck.

Unplugged target displays fall back to `main`, and arrival is confirmed by window-server position so
size-clamping apps still finish restoring. Parked windows that Accessibility cannot currently reach
(such as on an inactive macOS Space or during display sleep) retain their recovery entries and retry
until the window server drops the window or its app quits (sleep/lid-close and the lock screen also
preserve workspace slots until a display has been awake and unlocked for 30 seconds of continuous
checks, so a brief wake on the lock screen never counts toward it). A floating window like that, or
one whose app is too slow to answer, does not roll back a switch to or from its workspace.

## After A Crash

Reopen the installed app without deleting state:

```sh
open "/Applications/Spaceman.app"
```

When `workspace-state.json` is absent or invalid, startup restores every entry in
`parked-windows.json` first. When `workspace-state.json` is valid, startup resumes that model,
recovers any orphaned `parked-windows.json` entries before automatic reconciliation starts, and
restores workspace windows as they become visible (or all of them immediately if Accessibility or
hotkeys are unavailable). Run `spaceman ctl pause` afterward if you want every window restored on
screen with tiling off.

If `parked-windows.json` is partially damaged but still a JSON array, startup restores all readable
entries and quarantines unreadable ones to mode-`0600` `parked-windows.corrupt.json`
(`.corrupt.2.json`, and so on) with an `agent.log` note. A non-array file halts startup untouched. If
Spaceman will not stay open, back up the directory before inspecting anything:

```sh
cp -R "$HOME/Library/Application Support/Spaceman" \
  "$HOME/Desktop/Spaceman-recovery-state"
```

Never hand-edit window IDs or frames in `parked-windows.json`; stale entries for closed windows are
harmless compared with losing a live window's recovery frame.

## Diagnosing Odd Arrangements

When windows land on the wrong workspace, stay visible across a switch, or disappear, run:

```sh
spaceman ctl wrong     # mark journal.jsonl and snapshot current frames immediately
spaceman doctor        # summarize the full journal
spaceman doctor 24     # summarize the last 24 hours
```

`journal.jsonl` (rotated at 4 MiB to `journal.jsonl.1`) records startup and 30-minute full snapshots,
`ctl wrong` markers, arrangement diffs, starts/exits, recalled placements, Secure Input holds, and
model/screen disagreements lasting at least 3 seconds (see [Controls › CLI](controls.md#cli) for
anomaly kinds). With `[labs] activity = true`, Settings › Activity surfaces 24-hour journal health,
recent arrangement events, process vitals, `Show in Finder`, and `Save snapshot`; `agent.log` (and
`agent.log.prev`) records runtime decisions and errors. Review logs or snapshots before sharing:
they contain bundle IDs and frames, never window titles.

## Safe Uninstall

1. Disable `Launch at login` in Spaceman Settings.
2. Run `spaceman ctl pause` and wait for `spaceman ctl status` to show `"mode":"paused"` and
   `"busy":false`.
3. Run `spaceman ctl quit` and wait for `spaceman-agent` to exit.
4. Visually confirm that all parked windows are back on screen.
5. Re-enable any other window manager only after Spaceman has exited.
6. Remove the app and CLI (`brew uninstall --cask anomalyco/tap/spaceman` (or `anomaly-spaceman`), or remove `/Applications/Spaceman.app`
   and `~/.local/bin/spaceman`).
7. Only after restoration is confirmed, remove state and configuration if desired:

```sh
rm -rf "$HOME/Library/Application Support/Spaceman"
```

Optionally remove Spaceman from System Settings › Privacy & Security › Accessibility (`System & App
Protection Override` on macOS 27.3+). Spaceman installs no background daemon, kernel extension,
system extension, or network service.