//! #894: Rescue unmanaged off-screen modal dialogs (e.g. IntelliJ's layer-3 `JDialog` "Confirm
//! Exit" or AppKit's layer-8 `NSAlert` / `runModalForWindow:`) spawned centered over a parked
//! parent window during macOS Shut Down, app quit, workspace switch, or Scratchpad summon.

mod departing;
mod transitions;

/// How `rescue_offscreen_app_windows_inner` respects departure guards and `parked_app_dialogs`.
enum DepartureFilter<'a> {
    /// Skip both `DepartureGuard` windows and any `parked_app_dialogs` entry.
    Strict,
    /// Rollback blocking-modal rescue: bypass `DepartureGuard`, and skip `parked_app_dialogs`
    /// entries whose parent is not in `eligible_parents` (unless matching `explicit_modal`).
    BlockingRollback {
        eligible_parents: &'a HashSet<crate::PhysicalWindowId>,
        explicit_modal: Option<&'a crate::PhysicalWindowId>,
    },
    /// Unconditional rescue (pause/quit `restore_all`).
    None,
}

use super::*;

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// How long after a parked window restores its app remains eligible for off-screen modal
    /// dialog rescue (covering brief post-restore modal creation and multi-pass `restore_all`).
    pub(in crate::app) const RECENT_RESTORE_WINDOW: Duration = Duration::from_secs(5);

    pub(in crate::app) fn note_restored_app(&mut self, app: AppInstanceId, display: crate::Rect) {
        let now = self.backend.now();
        self.recently_restored_apps.insert(app, (display, now));
    }

    pub(in crate::app) fn prune_recently_restored_apps(&mut self) {
        let now = self.backend.now();
        self.recently_restored_apps
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < Self::RECENT_RESTORE_WINDOW);
        self.prune_parked_app_dialogs(None);
    }

    /// Whether `app` has any live workspace-owned or Scratchpad-owned window (excluding unowned
    /// orphans recovering from `parked-windows.json` prior to workspace adoption).
    fn has_any_live_managed_window(
        &mut self,
        app: &AppInstanceId,
        server_frames: &mut super::super::switching::CachedServerFrames,
    ) -> bool {
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        for ws in WorkspaceId::all_slots() {
            for w in self
                .workspaces
                .windows(ws)
                .into_iter()
                .filter(|w| &w.app == app)
            {
                if seen.insert(w.window_id) {
                    candidates.push(w);
                }
            }
        }
        for entry in self.workspaces.scratchpad().entries() {
            if &entry.window.app == app && seen.insert(entry.window.window_id) {
                candidates.push(entry.window.clone());
            }
        }
        candidates
            .into_iter()
            .any(|w| self.window_is_alive(&w, server_frames))
    }

    pub(in crate::app) fn is_visible_unhidden_window_cached(
        &mut self,
        window: &crate::PhysicalWindowId,
        server_snapshot: Option<&HashMap<u32, crate::Rect>>,
        server_frames: &mut super::super::switching::CachedServerFrames,
    ) -> bool {
        let unparked_or_restoring = !self.parked.contains_key(window)
            || (self.parked.is_restoring(window) && !self.inaccessible_since.contains_key(window));
        if !unparked_or_restoring || self.backend.confirms_set_aside(window) {
            return false;
        }
        match server_snapshot {
            Some(frames) => frames.contains_key(&window.window_id),
            None => self.window_is_alive(window, server_frames),
        }
    }

    /// Whether `window` is currently visible, live, and unhidden: unparked or actively `Restoring`
    /// (and not cross-Space `inaccessible_since`), not minimized/hidden (`confirms_set_aside`), and
    /// still live in WindowServer (falling back to AX only when the window-server snapshot is
    /// unavailable).
    pub(in crate::app) fn is_visible_unhidden_window(
        &mut self,
        window: &crate::PhysicalWindowId,
    ) -> bool {
        let mut server_frames = None;
        self.is_visible_unhidden_window_cached(window, None, &mut server_frames)
    }

    /// Resolves the cycle's off-screen unmanaged modal (if any) and target focus workspace.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn resolve_cycle_focus_target(
        &mut self,
        suppressed: bool,
        focused: Option<&crate::PhysicalWindowId>,
        frontmost: Option<&AppInstanceId>,
        focused_is_frontmost: bool,
        visible: &[ResolvedWorkspace],
        server_snapshot: Option<&HashMap<u32, crate::Rect>>,
        already_rescued: &mut HashSet<u32>,
        failed: &mut usize,
        outputs: &macos::DisplayOutputs,
    ) -> (
        Option<(crate::PhysicalWindowId, crate::Rect)>,
        Option<WorkspaceId>,
    ) {
        let offscreen_unmanaged_focus = if !suppressed || self.focus.allows_modal_rescue_retry() {
            self.detect_offscreen_focused_modal(
                focused,
                focused_is_frontmost,
                already_rescued,
                failed,
                outputs,
            )
        } else {
            None
        };
        // A pinned window shows on every workspace, so focusing it never switches.
        let focus_workspace = if let Some((window, modal_frame)) = &offscreen_unmanaged_focus {
            self.workspace_for_offscreen_modal(
                window,
                *modal_frame,
                visible,
                server_snapshot,
                outputs,
            )
        } else if focused_is_frontmost {
            focused
                .filter(|focused| !self.stays_on_screen(focused))
                .and_then(|focused| self.workspaces.workspace_of_any(focused))
        } else if focused.is_none() && self.backend.frontmost_focus_is_desktop() {
            // Selecting a desktop item activates Finder without any of its
            // windows: stay put rather than follow a parked Finder window (#991).
            None
        } else {
            // Only windows the window server still lists count: an app whose
            // windows all just closed has nothing on a hidden workspace to
            // follow (#516). No snapshot proves nothing closed.
            frontmost.and_then(|app| {
                self.workspaces.workspace_for_live_app(app, |window| {
                    !self.stays_on_screen(window)
                        && server_snapshot
                            .is_none_or(|frames| frames.contains_key(&window.window_id))
                })
            })
        };
        (offscreen_unmanaged_focus, focus_workspace)
    }

    /// Actual display frame of a pinned float (accounting for cross-display drags, #561), using
    /// `server_snapshot` or the shared `CachedServerFrames` (falling back to AX `frame()` only
    /// when the WindowServer snapshot itself is unavailable), and then recovery / home display.
    pub(in crate::app) fn pinned_window_display_cached(
        &mut self,
        window: &crate::PhysicalWindowId,
        home_ws: WorkspaceId,
        server_snapshot: Option<&HashMap<u32, crate::Rect>>,
        server_frames: &mut super::super::switching::CachedServerFrames,
        outputs: &macos::DisplayOutputs,
    ) -> crate::Rect {
        let displays: Vec<_> = outputs.frames().collect();
        let frame = match server_snapshot {
            Some(frames) => frames.get(&window.window_id).copied(),
            None => match server_frames
                .get_or_insert_with(|| self.backend.window_server_frames())
                .as_ref()
            {
                Some(frames) => frames.get(&window.window_id).copied(),
                None => self.backend.frame(window).ok(),
            },
        };
        frame
            .and_then(|frame| Self::display_for_frame(frame, &displays))
            .or_else(|| {
                self.parked
                    .get(window)
                    .copied()
                    .and_then(|frame| Self::display_for_frame(frame, &displays))
            })
            .unwrap_or_else(|| output_for(&self.workspaces, home_ws, outputs))
    }

    /// Resolves the target workspace for a focused off-screen modal dialog.
    /// 1. If `modal` is attributed to a genuinely hidden parked parent in `parked_app_dialogs`,
    ///    prefers that parent's enabled, managed workspace so focusing a parked window's child
    ///    dialog returns to its own workspace instead of yanking it onto a visible sibling's.
    /// 2. Otherwise, if `modal.app` already restored onto a currently-visible workspace in
    ///    `recently_restored_apps` (including `Restoring` Scratchpad summons and pinned floats on
    ///    that display), stays on that visible workspace instead of ping-ponging.
    /// 3. Falls back to `nearest_parked_workspace_for_modal`.
    pub(in crate::app) fn workspace_for_offscreen_modal(
        &mut self,
        modal: &crate::PhysicalWindowId,
        modal_frame: crate::Rect,
        visible: &[ResolvedWorkspace],
        server_snapshot: Option<&HashMap<u32, crate::Rect>>,
        outputs: &macos::DisplayOutputs,
    ) -> Option<WorkspaceId> {
        self.prune_parked_app_dialogs(Some(outputs));
        if let Some(parent) = self.parked_app_dialogs.get(&modal.window_id)
            && !self.stays_on_screen(parent)
            && server_snapshot.is_none_or(|frames| frames.contains_key(&parent.window_id))
        {
            return self.workspaces.workspace_of_any(parent).filter(|&ws| {
                self.workspaces.is_enabled(ws)
                    && self.scope.manages_selector(self.workspaces.assignment(ws))
            });
        }
        let app = &modal.app;
        if let Some(&(display, _)) = self.recently_restored_apps.get(app) {
            let connected = Self::connected_display_for(display, outputs);
            let matching_visible: Vec<(WorkspaceId, Vec<crate::PhysicalWindowId>)> = visible
                .iter()
                .filter(|resolved| resolved.output == connected)
                .map(|resolved| {
                    let mut ws_windows: Vec<_> = self
                        .workspaces
                        .windows(resolved.workspace)
                        .into_iter()
                        .filter(|w| &w.app == app && !self.stays_on_screen(w))
                        .collect();
                    ws_windows.extend(
                        self.workspaces
                            .scratchpad()
                            .entries()
                            .iter()
                            .filter(|entry| {
                                &entry.window.app == app
                                    && entry.shown_on == Some(resolved.workspace)
                            })
                            .map(|entry| entry.window.clone()),
                    );
                    (resolved.workspace, ws_windows)
                })
                .collect();
            let mut server_frames = None;
            for (ws, ws_windows) in &matching_visible {
                if ws_windows.iter().any(|w| {
                    self.is_visible_unhidden_window_cached(w, server_snapshot, &mut server_frames)
                }) {
                    return Some(*ws);
                }
            }
            if let Some(&(active_ws, _)) = matching_visible.first() {
                for ws in WorkspaceId::all_slots() {
                    let pinned: Vec<_> = self
                        .workspaces
                        .windows(ws)
                        .into_iter()
                        .filter(|w| &w.app == app && self.stays_on_screen(w))
                        .collect();
                    for w in pinned {
                        if self.is_visible_unhidden_window_cached(
                            &w,
                            server_snapshot,
                            &mut server_frames,
                        ) && self.pinned_window_display_cached(
                            &w,
                            ws,
                            server_snapshot,
                            &mut server_frames,
                            outputs,
                        ) == connected
                        {
                            return Some(active_ws);
                        }
                    }
                }
            }
        }
        self.nearest_parked_workspace_for_modal(app, modal_frame, server_snapshot)
    }

    /// Maps a cached display `Rect` onto a currently connected display in `outputs`, preventing
    /// a disconnected or resized display from stranding a rescued modal off-screen.
    pub(in crate::app) fn connected_display_for(
        display: crate::Rect,
        outputs: &macos::DisplayOutputs,
    ) -> crate::Rect {
        if outputs.frames().any(|frame| frame == display) {
            return display;
        }
        let displays: Vec<_> = outputs.frames().collect();
        crate::geometry::display_for_frame(display, &displays, 1)
            .unwrap_or_else(|| outputs.main().frame)
    }

    /// Clamps every `recently_restored_apps` entry onto a connected display and prunes entries
    /// whose live managed windows now reside exclusively on hidden workspaces (while preserving
    /// unowned apps just recovered from `parked-windows.json` or apps whose last managed window
    /// closed before reconciliation retired it).
    pub(in crate::app) fn reconcile_recently_restored_for_outputs(
        &mut self,
        outputs: &macos::DisplayOutputs,
    ) {
        let apps: Vec<_> = self.recently_restored_apps.keys().cloned().collect();
        let mut server_frames = None;
        for app in apps {
            if let Some(entry) = self.recently_restored_apps.get_mut(&app) {
                entry.0 = Self::connected_display_for(entry.0, outputs);
            }
            self.clear_recently_restored_if_hidden_cached(&app, outputs, &mut server_frames);
        }
    }

    /// Removes `app` from `recently_restored_apps` once none of its live managed windows remain
    /// unparked (and non-minimized) on a visible workspace (or pinned / shown in the Scratchpad
    /// on a visible workspace). If `app` still has a visible unparked window on another display,
    /// retargets its stored display so subsequent modal rescues land on that display.
    pub(in crate::app) fn clear_recently_restored_if_hidden(
        &mut self,
        app: &AppInstanceId,
        outputs: &macos::DisplayOutputs,
    ) {
        let mut server_frames = None;
        self.clear_recently_restored_if_hidden_cached(app, outputs, &mut server_frames);
    }

    fn clear_recently_restored_if_hidden_cached(
        &mut self,
        app: &AppInstanceId,
        outputs: &macos::DisplayOutputs,
        server_frames: &mut super::super::switching::CachedServerFrames,
    ) {
        let Some(&(stored_display, _)) = self.recently_restored_apps.get(app) else {
            return;
        };
        let visible = self.visible_workspaces(outputs);
        let mut visible_displays: Vec<crate::Rect> = Vec::new();
        for resolved in &visible {
            let ws_windows: Vec<_> = self
                .workspaces
                .windows(resolved.workspace)
                .into_iter()
                .filter(|w| &w.app == app && !self.stays_on_screen(w))
                .chain(
                    self.workspaces
                        .scratchpad()
                        .entries()
                        .iter()
                        .filter(|entry| {
                            &entry.window.app == app && entry.shown_on == Some(resolved.workspace)
                        })
                        .map(|entry| entry.window.clone()),
                )
                .collect();
            if ws_windows
                .into_iter()
                .any(|w| self.is_visible_unhidden_window_cached(&w, None, server_frames))
            {
                visible_displays.push(resolved.output);
            }
        }
        // Unparked/restoring pinned floats stay visible on their actual display (#561).
        for ws in WorkspaceId::all_slots() {
            let pinned: Vec<_> = self
                .workspaces
                .windows(ws)
                .into_iter()
                .filter(|w| &w.app == app && self.stays_on_screen(w))
                .collect();
            for w in pinned {
                if self.is_visible_unhidden_window_cached(&w, None, server_frames) {
                    visible_displays.push(self.pinned_window_display_cached(
                        &w,
                        ws,
                        None,
                        server_frames,
                        outputs,
                    ));
                }
            }
        }
        if visible_displays.is_empty() {
            if self.has_any_live_managed_window(app, server_frames) {
                self.recently_restored_apps.remove(app);
            }
        } else if !visible_displays.contains(&stored_display)
            && let Some(entry) = self.recently_restored_apps.get_mut(app)
        {
            entry.0 = visible_displays[0];
        }
    }

    /// Whether `frame` is a genuine off-screen unmanaged window (not tiny chrome, not in a menu
    /// bar or Dock strip, not partially visible on screen, and not already at `center_on`).
    pub(in crate::app) fn is_offscreen_modal_geometry(
        frame: crate::Rect,
        screens: &[crate::Rect],
        display: crate::Rect,
    ) -> bool {
        if frame.width < crate::layout_tree::MIN_TILE_EXTENT
            || frame.height < crate::layout_tree::MIN_TILE_EXTENT
            || screens.iter().any(|s| s.contains_center(frame))
            || crate::geometry::shows_wider_than(frame, screens, 2)
        {
            return false;
        }
        let target = crate::geometry::center_on(frame, display);
        target.x != frame.x || target.y != frame.y
    }

    /// Detects and validates a frontmost focused unmanaged window sitting completely off every
    /// connected screen for an app with a parked or recently-restored window.
    ///
    /// Runs `stale_window_ignored` and `is_rescuable_offscreen_window` up front so minimized,
    /// hidden, `ignore`-ruled, non-movable, or non-dialog floating overlays never bypass
    /// focus-follow guards or trigger a workspace switch.
    pub(in crate::app) fn detect_offscreen_focused_modal(
        &mut self,
        focused: Option<&crate::PhysicalWindowId>,
        focused_is_frontmost: bool,
        already_rescued: &mut HashSet<u32>,
        failed: &mut usize,
        outputs: &macos::DisplayOutputs,
    ) -> Option<(crate::PhysicalWindowId, crate::Rect)> {
        if !focused_is_frontmost {
            return None;
        }
        let window = focused?;
        if already_rescued.contains(&window.window_id)
            || self.workspaces.is_pinned(window)
            || self.parked.contains_key(window)
            || self.workspaces.scratchpad().contains(window)
            || self.workspaces.workspace_of_any(window).is_some()
        {
            return None;
        }
        if !self.parked.keys().any(|parked| parked.app == window.app)
            && !self.recently_restored_apps.contains_key(&window.app)
        {
            return None;
        }
        let (frame, _layer) = self.backend.modal_window_frame(window)?;
        let screens = outputs.screens();
        if frame.width < crate::layout_tree::MIN_TILE_EXTENT
            || frame.height < crate::layout_tree::MIN_TILE_EXTENT
            || screens.iter().any(|s| s.contains_center(frame))
            || crate::geometry::shows_wider_than(frame, &screens, 2)
        {
            if self.focus.guarded_window() == Some(window) {
                self.focus.clear_modal_rescue_pending();
            }
            return None;
        }
        let rescuable = match self.backend.is_rescuable_offscreen_window(window) {
            Ok(true) if self.config.has_ignore_rules() => self
                .stale_window_ignored(window, frame)
                .map(|ignored| !ignored),
            Ok(rescuable) => Some(rescuable),
            Err(_) => None,
        };
        match rescuable {
            Some(true) => {}
            Some(false) => {
                if self.focus.guarded_window() == Some(window) {
                    self.focus.clear_modal_rescue_pending();
                }
                return None;
            }
            None => {
                already_rescued.insert(window.window_id);
                *failed += 1;
                if let Some(&(display, _)) = self.recently_restored_apps.get(&window.app) {
                    self.note_restored_app(window.app.clone(), display);
                }
                if self.focus.guarded_window() == Some(window)
                    && self.focus.allows_modal_rescue_retry()
                {
                    self.focus.mark_modal_rescue_pending();
                }
                return None;
            }
        }
        Some((window.clone(), frame))
    }

    /// Chooses the enabled, managed workspace of the live parked window of `app` nearest
    /// `modal_frame`, falling back to single-workspace live-app lookup when the parent is no
    /// longer parked. Closed parked windows absent from `server_snapshot` are never eligible
    /// (#516), and equal distances tie-break deterministically.
    pub(in crate::app) fn nearest_parked_workspace_for_modal(
        &self,
        app: &AppInstanceId,
        modal_frame: crate::Rect,
        server_snapshot: Option<&HashMap<u32, crate::Rect>>,
    ) -> Option<WorkspaceId> {
        self.parked
            .keys()
            .filter(|parked| &parked.app == app && !self.stays_on_screen(parked))
            .filter_map(|parked| {
                let ws = self.workspaces.workspace_of_any(parked)?;
                if !self.workspaces.is_enabled(ws)
                    || !self.scope.manages_selector(self.workspaces.assignment(ws))
                {
                    return None;
                }
                let parked_frame = match server_snapshot {
                    Some(frames) => frames.get(&parked.window_id).copied()?,
                    None => self.parked.get(parked).copied()?,
                };
                let dist = departing::squared_center_dist(parked_frame, modal_frame);
                Some((dist, ws.canonical(), ws, parked.window_id))
            })
            .min()
            .map(|(_, _, ws, _)| ws)
            .or_else(|| {
                self.workspaces
                    .workspace_for_live_app(app, |live| {
                        !self.stays_on_screen(live)
                            && server_snapshot
                                .as_ref()
                                .is_none_or(|frames| frames.contains_key(&live.window_id))
                    })
                    .filter(|ws| {
                        self.workspaces.is_enabled(*ws)
                            && self.scope.manages_selector(self.workspaces.assignment(*ws))
                    })
            })
    }

    /// Settles pending `fullscreen_restore` entries on `focus_workspace` and any visible
    /// workspace sharing `target_display` so Monocle focus restoration does not steal focus from
    /// or raise a parent tile over a just-rescued focused modal.
    fn settle_fullscreen_for_rescued_modal(
        &mut self,
        focus_workspace: Option<WorkspaceId>,
        target_display: crate::Rect,
        visible: &[ResolvedWorkspace],
    ) {
        if let Some(ws) = focus_workspace {
            self.focus.settle_fullscreen(ws);
        }
        for resolved in visible {
            if resolved.output == target_display {
                self.focus.settle_fullscreen(resolved.workspace);
            }
        }
    }

    /// Rescues a single already-validated off-screen focused modal onto `target_display`, adding
    /// its window ID to `already_rescued` and settling visible Monocle `fullscreen_restore` on
    /// confirmed rescue so the parent tile does not steal focus back in the same cycle.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn rescue_focused_modal(
        &mut self,
        window: &crate::PhysicalWindowId,
        frame: crate::Rect,
        target_display: crate::Rect,
        focus_workspace: Option<WorkspaceId>,
        visible: &[ResolvedWorkspace],
        outputs: &macos::DisplayOutputs,
        already_rescued: &mut HashSet<u32>,
    ) -> usize {
        let screens = outputs.screens();
        if !Self::is_offscreen_modal_geometry(frame, &screens, target_display) {
            if screens.iter().any(|s| s.contains_center(frame)) {
                self.settle_fullscreen_for_rescued_modal(focus_workspace, target_display, visible);
            }
            return 0;
        }
        let target = crate::geometry::center_on(frame, target_display);
        let outcome = self.backend.set_position(window, target);
        log_event!(
            "rescue off-screen dialog {:?} from {:?} to {:?} ({:?})",
            window,
            frame,
            target,
            outcome
        );
        // Record the attempt regardless of outcome so `restore_visible` does not wait out
        // a second AX timeout or double-count `failed` for the same window in the same cycle.
        already_rescued.insert(window.window_id);
        match outcome {
            macos::ApplyOutcome::Applied | macos::ApplyOutcome::Constrained => {
                self.focus.clear_modal_rescue_pending();
                self.settle_fullscreen_for_rescued_modal(focus_workspace, target_display, visible);
                0
            }
            macos::ApplyOutcome::Gone => {
                self.focus.clear_modal_rescue_pending();
                0
            }
            macos::ApplyOutcome::Unavailable | macos::ApplyOutcome::Deferred => {
                if self.recently_restored_apps.contains_key(&window.app) {
                    self.note_restored_app(window.app.clone(), target_display);
                }
                if self.focus.guarded_window() == Some(window)
                    && self.focus.allows_modal_rescue_retry()
                {
                    self.focus.mark_modal_rescue_pending();
                }
                1
            }
        }
    }

    /// Rescues unmanaged off-screen modal dialogs (layers 0, 3, and 8 — covering normal dialogs,
    /// JetBrains `JDialog` floating modals, and AppKit `NSModalPanelWindowLevel` sheets/alerts)
    /// belonging to `apps` onto each app's display.
    ///
    /// Returns the number of rescues that transiently failed (`Unavailable`, `Deferred`, or an
    /// unresolved title rule) so `restore_all` and `run_cycle` retry instead of giving up while a
    /// modal remains stranded off-screen.
    pub(in crate::app) fn rescue_offscreen_app_windows(
        &mut self,
        apps: &HashMap<AppInstanceId, crate::Rect>,
        outputs: &macos::DisplayOutputs,
        already_rescued: &mut HashSet<u32>,
    ) -> usize {
        self.rescue_offscreen_app_windows_inner(
            apps,
            outputs,
            already_rescued,
            None,
            None,
            DepartureFilter::Strict,
        )
    }

    pub(in crate::app) fn rescue_offscreen_app_windows_unconditional(
        &mut self,
        apps: &HashMap<AppInstanceId, crate::Rect>,
        outputs: &macos::DisplayOutputs,
        already_rescued: &mut HashSet<u32>,
    ) -> usize {
        self.rescue_offscreen_app_windows_inner(
            apps,
            outputs,
            already_rescued,
            None,
            None,
            DepartureFilter::None,
        )
    }

    fn rescue_offscreen_app_windows_inner(
        &mut self,
        apps: &HashMap<AppInstanceId, crate::Rect>,
        outputs: &macos::DisplayOutputs,
        already_rescued: &mut HashSet<u32>,
        mut confirmed: Option<&mut HashSet<u32>>,
        mut failed_ids: Option<&mut HashSet<u32>>,
        filter: DepartureFilter<'_>,
    ) -> usize {
        if apps.is_empty() {
            return 0;
        }
        let pids = apps.keys().map(|app| app.pid).collect();
        let Some(candidates_raw) = self.backend.modal_window_candidates(&pids) else {
            return 0;
        };
        let now = self.backend.now();
        self.prune_parked_app_dialogs(Some(outputs));
        let screens = outputs.screens();
        let parked_ids: HashSet<u32> = self.parked.keys().map(|w| w.window_id).collect();
        let mut candidates: Vec<macos::ModalWindowCandidate> = candidates_raw
            .into_iter()
            .filter(|candidate| {
                let id = candidate.window.window_id;
                !parked_ids.contains(&id)
                    && !already_rescued.contains(&id)
                    && match filter {
                        DepartureFilter::Strict => {
                            !self.focus.guards_departing_window(now, &candidate.window)
                                && !self.parked_app_dialogs.contains_key(&id)
                        }
                        DepartureFilter::BlockingRollback {
                            eligible_parents,
                            explicit_modal,
                        } => self.parked_app_dialogs.get(&id).is_none_or(|parent| {
                            eligible_parents.contains(parent)
                                || explicit_modal == Some(&candidate.window)
                        }),
                        DepartureFilter::None => true,
                    }
                    && apps.contains_key(&candidate.window.app)
                    && candidate.frame.width >= crate::layout_tree::MIN_TILE_EXTENT
                    && candidate.frame.height >= crate::layout_tree::MIN_TILE_EXTENT
                    && !screens.iter().any(|s| s.contains_center(candidate.frame))
                    && !crate::geometry::shows_wider_than(candidate.frame, &screens, 2)
            })
            .collect();
        if candidates.is_empty() {
            return 0;
        }
        candidates.sort_by_key(|candidate| candidate.window.window_id);
        let mut unanswering_apps: HashSet<AppInstanceId> = HashSet::new();
        let mut failed = 0usize;
        let mut mark_failed = |id: u32| {
            if let Some(ids) = failed_ids.as_deref_mut() {
                ids.insert(id);
            }
        };
        for candidate in candidates {
            let window = candidate.window;
            let frame = candidate.frame;
            if unanswering_apps.contains(&window.app) {
                already_rescued.insert(window.window_id);
                mark_failed(window.window_id);
                continue;
            }
            let Some(&display) = apps.get(&window.app) else {
                continue;
            };
            let display = Self::connected_display_for(display, outputs);
            if !Self::is_offscreen_modal_geometry(frame, &screens, display) {
                continue;
            }
            if self.workspaces.workspace_of_any(&window).is_some()
                || self.workspaces.scratchpad().contains(&window)
            {
                continue;
            }
            // Validate live rescuability BEFORE `stale_window_ignored` so ordered-out /
            // inactive-tab `OptionAll` windows are rejected cleanly instead of tripping
            // unresolved title probes into permanent retry failures.
            match self.backend.is_rescuable_offscreen_window(&window) {
                Ok(false) => continue,
                Err(_) => {
                    unanswering_apps.insert(window.app.clone());
                    already_rescued.insert(window.window_id);
                    mark_failed(window.window_id);
                    self.note_restored_app(window.app.clone(), display);
                    failed += 1;
                    continue;
                }
                Ok(true) => {}
            }
            if self.config.has_ignore_rules() {
                match self.stale_window_ignored(&window, frame) {
                    Some(true) => continue,
                    Some(false) => {}
                    None => {
                        unanswering_apps.insert(window.app.clone());
                        already_rescued.insert(window.window_id);
                        mark_failed(window.window_id);
                        self.note_restored_app(window.app.clone(), display);
                        failed += 1;
                        continue;
                    }
                }
            }
            let target = crate::geometry::center_on(frame, display);
            let outcome = self.backend.set_position(&window, target);
            already_rescued.insert(window.window_id);
            log_event!(
                "rescue off-screen dialog {:?} (layer {}) from {:?} to {:?} ({:?})",
                window,
                candidate.layer,
                frame,
                target,
                outcome
            );
            match outcome {
                macos::ApplyOutcome::Applied | macos::ApplyOutcome::Constrained => {
                    if let Some(confirmed) = confirmed.as_deref_mut() {
                        confirmed.insert(window.window_id);
                    }
                }
                macos::ApplyOutcome::Gone => {}
                macos::ApplyOutcome::Unavailable | macos::ApplyOutcome::Deferred => {
                    mark_failed(window.window_id);
                    self.note_restored_app(window.app.clone(), display);
                    failed += 1;
                }
            }
        }
        failed
    }
}
