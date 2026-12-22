# Known Limitations

Spaceman is an experimental public preview rather than a broadly qualified release:

- Release downloads currently target Apple silicon (`arm64`) only; Intel (`x86_64`) and universal
  packaging, clean-machine install/upgrade/recovery/uninstall matrices across macOS 14+, and a
  product demo remain unverified.
- Spaceman relies on private `_AXUIElementGetWindow` and SkyLight symbols and cannot ship on the Mac
  App Store.
- Window management depends on each app's Accessibility implementation: only normal-level, movable,
  on-screen windows and dialogs can be workspace-owned (always-on-top overlays, sheets, popovers,
  transient buttonless panels, and immovable windows remain global), and native-tab replacement
  defers ambiguous transitions rather than guessing.
- Multi-window apps whose windows lack titles (or reopen with identical titles and frames) fall back
  to creation-order matching during placement recall and may swap positions.
- Rules support ordered `float`, `pin`, `tile`, `route`, and `ignore` actions with ASCII
  case-insensitive `bundle_id`, exact `title`, and case-insensitive `title_contains` matching,
  plus workspace `monitor` and `launch` settings; regex title matching and orthogonal app-space
  schemas are intentionally omitted.
- Rule, workspace, shortcut, gap, and `[settings]` edits reload live, while newly referenced named
  workspace letters (`A`–`Z`) register built-in global shortcuts on the next app start, and
  `spaceman ctl restart` exits after restoring windows without relaunching on its own.
- **macOS Spaces:** Spaceman assumes one macOS Space per display. Windows on other Spaces are
  adopted when shown, and returning to a Space where every saved tiled window is still present
  restores its saved tile order, splits, weights, Fullscreen Layout, and focus before placing any
  newly arrived windows (falling back to normal tiling if a saved window closed, moved away, or
  stopped tiling, while floats and pins on inactive Spaces keep floating). A tile dragged in
  Mission Control onto another desktop is left out of the saved layout, so the remaining tiles keep
  their order when you return (when fewer than half of a desktop's tiles moved away and no new
  window appeared beside the rest). Layout and queued
  shortcuts/commands briefly hold (~0.7 s after Space slides or cross-Space app activations, and
  during plus ~1.5 s after 3- or 4-finger horizontal trackpad swipes) so two Spaces' windows are
  never tiled together; `Control+arrow` holds only once macOS reports the Space change. Accessibility
  cannot move parked windows on an inactive Space until that Space is shown: tiled switches roll
  back, floating switches proceed while retrying once per second, and pause/quit keeps recovery
  entries until reachable.
- **Scrolling layout and macOS Spaces:** `layout = "scrolling"` keeps the order and widths of a
  workspace's columns only while its display stays on one macOS Space. Returning from another Space
  lines the columns up afresh when some of them were out of view.
- **Mission Control:** Parked windows sit just past a display's bottom corner. While Mission
  Control, App Exposé, or Show Desktop is open (and for ~0.35 s as it closes), Spaceman holds
  background layout, hover focus, drag gestures, and focused-window tile commands so overview
  thumbnails are not resized, re-parked, or re-homed. With Mission Control's **Group windows by
  application** off (the macOS default), parked windows can still shrink thumbnails in the overview;
  enable it in System Settings › Desktop & Dock › Mission Control, or run:
  `defaults write com.apple.dock expose-group-apps -bool true && killall Dock`.
- `secondary` selects the first non-main display reported by macOS; prefer display UUIDs when
  ordering or duplicate monitor names could shift.
- Global shortcuts pause on plain `Option` while any app holds macOS Secure Input (macOS sometimes
  attributes background holds to `loginwindow` or the frontmost app; locking and unlocking the
  screen clears stuck holds). Modifiers containing `ctrl` or `cmd` continue working
  ([Configuration › Shortcuts](configuration.md#shortcuts)).
- Settings covers `General`, `Layout`, `Rules` (every-window rules, `title_contains` filters, and
  built-in float overrides), `Workspaces`, `Shortcuts`, `Activity`, and `Labs`. Exact `title` rules,
  `ignore` rules, `tile` rules for non-default-floating apps, `settings.workspace_order`,
  `settings.trackpad_swipe_suppress_scroll`, and `[shortcuts] option_click_keep_visible` are edited
  in `config.toml`.

Use the isolated harnesses in [Development](development.md) when changing tiling, workspace,
display, or recovery behavior.