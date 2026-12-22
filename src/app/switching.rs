use super::*;

const REVEAL_SETTLE_LIMIT: Duration = Duration::from_millis(300);
/// Poll interval while waiting for incoming windows to arrive. Each poll
/// reads the on-screen window list from the window server, which is busy
/// moving those same windows; polling every few frames keeps the wait short
/// without competing with the moves (#628).
const REVEAL_POLL_INTERVAL: Duration = Duration::from_millis(8);
/// How long a pending reveal waits before the restore write is re-issued.
const REVEAL_REWRITE_INTERVAL: Duration = Duration::from_millis(100);

use super::commands::{CommandOrigin, WorkspaceFocusOutcome};

mod batch;
mod ghost;
mod launch;
pub(in crate::app) use launch::CachedServerFrames;
mod moves;
mod repeat;
mod steps;
mod target;

use batch::BatchStop;
pub(in crate::app) use launch::PendingLaunch;
#[cfg(test)]
pub(in crate::app) use launch::{LAUNCH_DEBOUNCE, LAUNCH_ROUTE_TIMEOUT};
pub(super) use repeat::RepeatSwitch;

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// A switch called directly, as unit tests do.
    #[cfg(test)]
    pub(super) fn switch(
        &mut self,
        workspace: WorkspaceId,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        self.switch_impl(
            workspace,
            outputs,
            cancelled,
            RepeatSwitch::KeepFocus,
            CommandOrigin::Direct,
            None,
        )
    }

    pub(super) fn switch_with(
        &mut self,
        workspace: WorkspaceId,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
        repeat: RepeatSwitch,
        origin: CommandOrigin,
    ) -> Result<CycleStatus, WorkerError> {
        self.switch_impl(workspace, outputs, cancelled, repeat, origin, None)
    }

    pub(super) fn switch_impl(
        &mut self,
        workspace: WorkspaceId,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
        repeat: RepeatSwitch,
        origin: CommandOrigin,
        offscreen_modal: Option<crate::PhysicalWindowId>,
    ) -> Result<CycleStatus, WorkerError> {
        let selector = self.ensure_managed_workspace(workspace)?;
        let output = output_for(&self.workspaces, workspace, &outputs);
        let display_id = outputs.resolve(&selector).id.clone();
        let previous = self
            .visible_workspaces(&outputs)
            .into_iter()
            .find(|resolved| resolved.display_id == display_id)
            .map_or(workspace, |resolved| resolved.workspace);
        // Focus leaving for another display's workspace: the one it leaves
        // stays on screen. `previous` is hidden by this switch and keeps its
        // own departure memory below.
        let reported = self.backend.focused_window();
        let departing_focus = self.effective_focus(reported.clone());
        self.remember_departing_visible_focus(departing_focus, workspace, previous, &outputs);
        if previous == workspace {
            // A repeat press steps from the window the previous press focused,
            // which Accessibility may not report yet. Every other request
            // trusts the reported focus exactly as before.
            let focused = if repeat == RepeatSwitch::CycleFocus {
                if self.holds_empty_choice(reported.as_ref()) {
                    None
                } else {
                    self.resolve_focus(reported)
                }
            } else {
                reported
            };
            // A repeat press of the shortcut for the workspace already up and
            // focused walks its tiles. With focus somewhere else (another
            // display's workspace, an unmanaged window) the press keeps its old
            // job of bringing focus back to this workspace, and only the press
            // after that cycles.
            if repeat == RepeatSwitch::CycleFocus
                && let Some(focused) = focused
                    .as_ref()
                    .filter(|focused| self.workspaces.workspace_of_any(focused) == Some(workspace))
                && self.cycle_focus_on_repeat(workspace, focused, &outputs, origin)?
            {
                let mut status = self.status(0, &outputs);
                status.hud = Some(self.hud_for(workspace, UiHudKind::Workspace, None, &outputs));
                return Ok(status);
            }
            let windows = self.shown_focus_candidates(workspace);
            if self.workspaces.deck(workspace).is_monocle()
                && let Some(focused) = focused
                    .as_ref()
                    .filter(|focused| self.workspaces.workspace_of(focused) == Some(workspace))
            {
                self.workspaces.remember_focus(workspace, focused);
                self.focus.note_shown_focus(focused.clone(), workspace);
                self.record_focused_workspace(workspace);
                self.focus.settle_fullscreen(workspace);
                let frame = self.focus_window_frame(focused, workspace, output);
                self.follow_pointer_to(origin, &display_id, output, frame, &outputs);
                self.persist_workspace_state_if_changed()?;
                let mut status = self.status(0, &outputs);
                status.hud = Some(self.hud_for(workspace, UiHudKind::Workspace, None, &outputs));
                return Ok(status);
            }
            let frontmost = self.backend.frontmost_application();
            // A tile of this workspace that already has focus keeps it; only
            // focus elsewhere moves to the remembered tile.
            let outcome =
                self.focus_workspace_entry(workspace, &windows, focused, frontmost, true, &outputs);
            self.follow_pointer_for_workspace(origin, workspace, output, outcome, &outputs);
            // Selecting a workspace that is already up still moves focus there
            // when it lives on another display, so it belongs in the history.
            self.record_focused_workspace(workspace);
            self.persist_workspace_state_if_changed()?;
            let mut status = self.status(0, &outputs);
            status.hud = Some(self.hud_for(workspace, UiHudKind::Workspace, None, &outputs));
            return Ok(status);
        }
        // The focus before the switch. A keyboard switch trusts an in-flight
        // focus command over a stale Accessibility report; a selection (menu,
        // HUD, swipe, back-and-forth) remembers the tile focus is reported on.
        // Keep the raw report separately so focus_workspace_entry still guards
        // the stale window AX reports.
        let reported_focused_before = reported;
        let focused_before = if repeat == RepeatSwitch::CycleFocus {
            self.resolve_focus(reported_focused_before.clone())
        } else {
            reported_focused_before.clone()
        };
        let switch_started = self.backend.now();
        if self.workspaces.deck(workspace).is_strip()
            && let Some(focused) = &focused_before
        {
            self.workspaces.remember_focus(workspace, focused);
        }
        let mut outgoing = self.switched_windows(previous, output);
        self.order_back_to_front(&mut outgoing, |window| window.window_id);
        let mut incoming = self.switched_windows(workspace, output);
        log_event!(
            "switch: workspace {} -> {} (outgoing {}, incoming {})",
            previous,
            workspace,
            outgoing.len(),
            incoming.len()
        );
        let frontmost_before = self.backend.frontmost_application();
        if let Some(focused) = focused_before
            .as_ref()
            .filter(|focused| outgoing.contains(focused))
        {
            self.workspaces.remember_focus(previous, focused);
        }
        // Reveal incoming windows first: position writes do not raise, so they
        // arrive and get laid out beneath the outgoing windows. Hiding the
        // outgoing workspace afterwards exposes a fully formed workspace and
        // the bare desktop never shows. Failures before parking leave the
        // screen untouched.
        let incoming_originals: HashMap<_, _> = incoming
            .iter()
            .filter_map(|window| {
                self.parked
                    .record(window)
                    .cloned()
                    .map(|record| (window.clone(), record))
            })
            .collect();
        // Capture departing child dialogs before revealing incoming windows so a failed
        // switch rollback keeps incoming `parked_app_dialogs` intact and newly revealed
        // incoming dialogs are never attributed to outgoing siblings.
        let departing_dialogs =
            self.capture_departing_app_dialogs(&outgoing, output, Some(previous), &outputs);
        // One window-server read and one persist for every restore (#628).
        let reveal = self.restore_incoming(&incoming, &outputs, cancelled);
        for window in &reveal.gone {
            self.forget_window(workspace, window);
        }
        let restored = reveal.done;
        incoming
            .retain(|window| !reveal.unreachable.contains(window) && !reveal.gone.contains(window));
        match reveal.stopped {
            None => {}
            Some(BatchStop::Cancelled) => {
                log_event!("switch cancelled while revealing incoming windows");
                self.rollback_switch(Vec::new(), &restored, &incoming_originals, output, &outputs);
                return Err(WorkerError::Cancelled);
            }
            Some(BatchStop::Window(window, outcome)) => {
                log_event!("switch rollback: could not restore {window:?} ({outcome:?})");
                self.rollback_switch(Vec::new(), &restored, &incoming_originals, output, &outputs);
                let blockers = (outcome == macos::ApplyOutcome::Unavailable).then_some(window);
                self.rescue_blocking_modals(
                    blockers.as_slice(),
                    None,
                    &[],
                    offscreen_modal.as_ref(),
                    output,
                    &outputs,
                );
                return Err(
                    format!("Workspace {workspace} could not restore all of its windows").into(),
                );
            }
        }
        if !self.wait_for_reveal(&incoming, &outputs, cancelled) {
            let pending: Vec<_> = incoming
                .iter()
                .filter(|w| self.parked.contains_key(w))
                .cloned()
                .collect();
            self.rollback_switch(Vec::new(), &restored, &incoming_originals, output, &outputs);
            if cancelled.load(Ordering::Acquire) {
                return Err(WorkerError::Cancelled);
            }
            self.rescue_blocking_modals(
                &pending,
                None,
                &reveal.gone,
                offscreen_modal.as_ref(),
                output,
                &outputs,
            );
            return Err(format!(
                "Workspace {workspace} stayed inactive because its windows did not finish restoring"
            )
            .into());
        }
        let set_aside_floats = self.release_set_aside(workspace, &mut incoming);
        let layout = self.layout_workspace(workspace, output, cancelled);
        if cancelled.load(Ordering::Acquire) {
            log_event!("switch cancelled while laying out incoming windows");
            self.rollback_switch(Vec::new(), &incoming, &incoming_originals, output, &outputs);
            return Err(WorkerError::Cancelled);
        }
        if layout.blocked {
            log_event!("switch rollback: workspace {workspace} layout blocked");
            let exclude: Vec<_> = reveal
                .gone
                .iter()
                .chain(&set_aside_floats)
                .cloned()
                .collect();
            self.rollback_switch(Vec::new(), &incoming, &incoming_originals, output, &outputs);
            self.rescue_blocking_modals(
                &layout.unavailable,
                Some(&incoming),
                &exclude,
                offscreen_modal.as_ref(),
                output,
                &outputs,
            );
            return Err(format!(
                "Workspace {workspace} stayed inactive because its windows could not be laid out"
            )
            .into());
        }
        // Every outgoing recovery frame is durable, in one persist, before
        // the first window moves off screen (#628).
        let parks = self.park_outgoing(&outgoing, output, &outputs, cancelled);
        for window in &parks.gone {
            self.forget_window(previous, window);
        }
        match parks.stopped {
            None => {}
            Some(BatchStop::Cancelled) => {
                log_event!("switch cancelled while parking outgoing windows");
                self.rollback_switch(parks.done, &incoming, &incoming_originals, output, &outputs);
                return Err(WorkerError::Cancelled);
            }
            Some(BatchStop::Window(window, outcome)) => {
                log_event!("switch rollback: could not park {window:?} ({outcome:?})");
                self.rollback_switch(parks.done, &incoming, &incoming_originals, output, &outputs);
                self.rescue_blocking_modals(
                    &[],
                    None,
                    &[],
                    offscreen_modal.as_ref(),
                    output,
                    &outputs,
                );
                return Err(format!(
                    "Workspace {previous} stayed active because a window could not be parked"
                )
                .into());
            }
        }
        let focus_already_in_workspace = reported_focused_before
            .as_ref()
            .is_some_and(|window| self.workspaces.workspace_of_any(window) == Some(workspace))
            || frontmost_before
                .as_ref()
                .is_some_and(|app| self.workspaces.workspace_for_app(app) == Some(workspace));
        self.workspaces
            .switch_on(&display_id, workspace, Some(previous));
        self.record_focused_workspace(workspace);
        // Re-read incoming windows after reveal/layout so a tile retired as Gone
        // during restore is never chosen over a surviving tile (#308).
        let mut live_incoming = self.workspaces.windows(workspace);
        live_incoming.retain(|w| !set_aside_floats.contains(w) && !reveal.unreachable.contains(w));
        self.record_parked_app_dialogs(departing_dialogs, &parks.done);
        let (rescued_dialogs, rescue_failed) = self.rescue_switch_modals(
            &parks.done,
            &restored,
            &live_incoming,
            offscreen_modal.as_ref(),
            output,
            &outputs,
        );
        let outcome = self.focus_after_switch_modals(
            workspace,
            &live_incoming,
            &restored,
            &parks.done,
            offscreen_modal,
            &rescued_dialogs,
            reported_focused_before,
            frontmost_before,
            &outputs,
        );
        if origin == CommandOrigin::Explicit
            || (origin == CommandOrigin::Direct && !focus_already_in_workspace)
        {
            self.follow_pointer_for_workspace(origin, workspace, output, outcome, &outputs);
        }
        self.persist_workspace_state_if_changed()?;
        log_event!(
            "switch complete: workspace {} in {}ms",
            workspace,
            self.backend
                .now()
                .saturating_duration_since(switch_started)
                .as_millis()
        );
        let mut status = self.status(layout.failed + rescue_failed, &outputs);
        status.hud = Some(self.hud_for(workspace, UiHudKind::Workspace, Some(previous), &outputs));
        Ok(status)
    }

    /// Focus the workspace's entry window and suppress focus follow for the
    /// focus left behind. That focus stays put when the workspace is empty,
    /// and macOS activates the entry window asynchronously, so for a few
    /// cycles Accessibility can still report the old window or app; following
    /// it would snap the display straight back. Suppression keeps the earlier
    /// stale focus when Accessibility reports none, so switching on through
    /// empty workspaces keeps it too.
    ///
    /// With `keep_reported`, a window of the workspace that already has focus
    /// is the entry window: a hidden workspace revealed because one of its
    /// windows took focus (a notification click, the Dock, Cmd+Tab) must not
    /// hand focus to its remembered tile instead.
    pub(super) fn focus_workspace_entry(
        &mut self,
        workspace: WorkspaceId,
        windows: &[crate::PhysicalWindowId],
        focused: Option<crate::PhysicalWindowId>,
        frontmost: Option<crate::AppInstanceId>,
        keep_reported: bool,
        outputs: &macos::DisplayOutputs,
    ) -> WorkspaceFocusOutcome {
        let reported_window = focused.as_ref().filter(|window| windows.contains(window));
        let reported_inside = reported_window.is_some();
        let workspace_focus = reported_window
            .filter(|_| keep_reported)
            .cloned()
            .or_else(|| {
                self.workspaces
                    .preferred_float_focus(workspace)
                    .filter(|window| windows.contains(window))
            })
            .or_else(|| {
                self.workspaces
                    .preferred_focus(workspace)
                    .filter(|window| windows.contains(window))
            })
            .or_else(|| windows.first().cloned());
        let guard = self.focus.guard().cloned().unwrap_or_default();
        let stale_window = focused.or(guard.window);
        let stale_app = frontmost.or(guard.app);
        let outcome = if let Some(window) = workspace_focus {
            let focused = if reported_inside {
                // Focus is already here; nothing lags behind a request.
                let accepted = self.backend.focus_window(&window);
                self.focus.end_request();
                if accepted {
                    self.note_mru_focus(&window);
                }
                accepted
            } else {
                self.request_focus(&window, [stale_window.clone()])
            };
            if focused {
                self.note_requested_shown_focus(&window, workspace, outputs);
                self.focus.settle_fullscreen(workspace);
                WorkspaceFocusOutcome::Focused(window)
            } else {
                // Keys may still be in the app focus left; the pending restore
                // stays so the next cycle tries again.
                log_event!(
                    "switch focus failed: workspace {} window {:?}",
                    workspace,
                    window
                );
                WorkspaceFocusOutcome::Failed
            }
        } else {
            self.focus.end_request();
            self.focus.clear_live_shown_focus();
            WorkspaceFocusOutcome::Empty
        };
        // Focus already inside the workspace (focus follow switched to it) is
        // where the display is going, not focus left behind. Only the focus
        // Accessibility reports now proves that: an earlier suppressed window
        // that lives here must not drop the guard on the frontmost app.
        if reported_inside {
            self.clear_suppressed_focus();
        } else {
            self.guard_departure(
                stale_window.filter(|window| !windows.contains(window)),
                stale_app,
            );
        }
        outcome
    }

    /// Incoming windows the user minimized (⌘M) or hid (⌘H) while their
    /// workspace was away. Laying them out or focusing one as the entry
    /// window would bring a minimized window back out of the Dock (#496).
    /// Their recovery frames are already restored, so a tile is released and
    /// rejoins as a new tile when it comes back, like a set-aside tile on a
    /// visible workspace; a float keeps its place but is not focused. Only
    /// windows the window server does not show on screen are asked, so an
    /// ordinary switch makes no extra Accessibility reads. Returns the
    /// set-aside floats. Move Workspace runs it on the workspace it reveals
    /// on the source display, too (#682).
    pub(super) fn release_set_aside(
        &mut self,
        workspace: WorkspaceId,
        incoming: &mut Vec<crate::PhysicalWindowId>,
    ) -> Vec<crate::PhysicalWindowId> {
        let Some(onscreen) = self.backend.onscreen_window_frames() else {
            return Vec::new();
        };
        let candidates: Vec<_> = incoming
            .iter()
            .filter(|window| !onscreen.contains_key(&window.window_id))
            .filter(|window| !self.parked.contains_key(window))
            .cloned()
            .collect();
        let fullscreen = self.workspaces.deck(workspace).is_monocle();
        let mut released = Vec::new();
        let mut floats = Vec::new();
        for window in candidates {
            if !self.backend.confirms_set_aside(&window) {
                continue;
            }
            self.note_set_aside_app(&window.app);
            if self.workspaces.workspace_of(&window) != Some(workspace) {
                floats.push(window);
                continue;
            }
            log_event!(
                "releasing {:?}, minimized or hidden while workspace {} was away",
                window,
                workspace
            );
            self.forget_window(workspace, &window);
            self.released_set_aside_tiles.insert(window.clone());
            incoming.retain(|other| other != &window);
            released.push(window);
        }
        if fullscreen && !released.is_empty() {
            self.note_set_aside_tiles(workspace, released);
        }
        floats
    }

    /// Bounded wait until every incoming window's restore is confirmed by the
    /// window server (pending restores keep their recovery frames). Slow
    /// applications apply moves asynchronously; hiding the outgoing workspace
    /// before they arrive would flash the bare desktop. Polling is
    /// confirmation-only and starts immediately, so apps that move
    /// synchronously finish without a sleep; the restore write is re-issued
    /// only for windows that still have not arrived after
    /// [`REVEAL_REWRITE_INTERVAL`].
    pub(super) fn wait_for_reveal(
        &mut self,
        incoming: &[crate::PhysicalWindowId],
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> bool {
        let started = self.backend.now();
        let mut last_rewrite = started;
        loop {
            let pending: Vec<_> = incoming
                .iter()
                .filter(|window| self.parked.contains_key(window))
                .cloned()
                .collect();
            if pending.is_empty() {
                return !cancelled.load(Ordering::Acquire);
            }
            if self.backend.now().saturating_duration_since(started) >= REVEAL_SETTLE_LIMIT
                || cancelled.load(Ordering::Acquire)
            {
                log_event!(
                    "reveal interrupted: {} window(s) still arriving; keeping outgoing workspace",
                    pending.len()
                );
                return false;
            }
            let Some(frames) = self.reveal_frames(&pending) else {
                self.backend.pause(REVEAL_POLL_INTERVAL);
                continue;
            };
            let mut removed =
                self.confirm_restored_from_frames(&pending, Some(&frames), outputs, false);
            let now = self.backend.now();
            if now.saturating_duration_since(last_rewrite) >= REVEAL_REWRITE_INTERVAL {
                last_rewrite = now;
                for window in &pending {
                    let (Some(record), Some(target)) = (
                        self.parked.record(window).cloned(),
                        self.incoming_recovery_target(window, outputs),
                    ) else {
                        continue;
                    };
                    if matches!(
                        self.write_recovery_frame(window, target),
                        macos::ApplyOutcome::Gone
                    ) {
                        removed.push((window.clone(), record));
                    }
                }
            }
            self.persist_removals_or_rollback(removed);
            if incoming
                .iter()
                .any(|window| self.parked.contains_key(window))
            {
                self.backend.pause(REVEAL_POLL_INTERVAL);
            }
        }
    }

    /// Window-server frames to confirm pending reveals against. A revealed
    /// window is on screen, so the on-screen list (about 5x cheaper than the
    /// full one) settles every window it contains; the full list is read only
    /// when a pending window is missing from it (another Space, ordered out),
    /// so such windows confirm exactly as before.
    fn reveal_frames(
        &mut self,
        pending: &[crate::PhysicalWindowId],
    ) -> Option<HashMap<u32, crate::Rect>> {
        if let Some(frames) = self.backend.onscreen_window_frames()
            && pending
                .iter()
                .all(|window| frames.contains_key(&window.window_id))
        {
            return Some(frames);
        }
        self.backend.window_server_frames()
    }

    /// Park the window furthest back first. Hiding the front window first
    /// uncovers the windows stacked beneath it (every Fullscreen Layout tile
    /// shares one frame) until they are parked too, which reads as a flash.
    pub(super) fn order_back_to_front<T>(
        &mut self,
        items: &mut [T],
        window_id: impl Fn(&T) -> u32,
    ) {
        if items.len() < 2 {
            return;
        }
        let Some(order) = self.backend.onscreen_window_order() else {
            return;
        };
        // Off-screen windows uncover nothing; they sort first.
        sort_back_to_front(items, &order, window_id);
    }

    /// Global back-and-forth: move focus to the workspace focused before this
    /// one, wherever it lives. A workspace already on screen is focused in
    /// place, so the display the focus came from keeps showing its workspace
    /// (pressing it again bounces straight back). Only a hidden target switches
    /// its own display to it.
    pub(super) fn workspace_back_and_forth(
        &mut self,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        // Accessibility can still report the window a switch or a cross-display
        // focus just left behind: the effective focus is the one requested,
        // and history names the workspace that took focus (#399).
        let focused = self.current_focus();
        let visible = self.visible_workspaces(&outputs);
        let reported = focused
            .as_ref()
            .filter(|window| self.focus.guarded_window() != Some(*window))
            .and_then(|window| self.shown_workspace_for(window, &visible, &outputs))
            .map(|resolved| resolved.workspace);
        if let Some(reported) = reported {
            // A click on another display is a genuine focus change even before
            // the next observation cycle records it.
            self.record_focused_workspace(reported);
        }
        let history = self.focus.history();
        let current = reported.or(history.current);
        let target = history
            .previous
            .filter(|target| Some(*target) != current && self.workspaces.is_enabled(*target))
            .ok_or("No previous workspace")?;
        if self.is_visible(target, &outputs) {
            self.remember_departing_visible_focus(focused, target, target, &outputs);
            return self.focus_visible_workspace(target, current, &outputs);
        }
        self.switch_with(
            target,
            outputs,
            cancelled,
            RepeatSwitch::KeepFocus,
            CommandOrigin::Explicit,
        )
    }

    /// The visible workspace `window` is seen on, as Option-Tab, back-and-forth
    /// and departing focus count it. Parked windows are off screen (`None`).
    /// Unpinned managed windows (floats included) resolve to their owning
    /// workspace when visible. Pinned floats show on every workspace of the
    /// display they sit on (and can be dragged across displays without changing
    /// home, #526/#556/#561), so pinned and unmanaged windows resolve by their
    /// live frame center first, falling back for pinned windows without a
    /// readable frame to their home display's shown workspace. The focused
    /// display for Scratchpad Toggle and Workspace Steps resolves every focused
    /// float by its frame first (`focused_visible_workspace`, #652).
    pub(super) fn shown_workspace_for(
        &mut self,
        window: &crate::PhysicalWindowId,
        visible: &[ResolvedWorkspace],
        outputs: &macos::DisplayOutputs,
    ) -> Option<ResolvedWorkspace> {
        if self.parked.contains_key(window) {
            return None;
        }
        let owner = self.workspaces.workspace_of_any(window);
        let pinned = owner.is_some() && self.workspaces.is_pinned(window);
        if let Some(workspace) = owner
            && !pinned
        {
            return visible
                .iter()
                .find(|resolved| resolved.workspace == workspace)
                .cloned();
        }
        if let Some(resolved) = self.visible_workspace_under(window, visible) {
            return Some(resolved);
        }
        if pinned && let Some(home) = owner {
            let display_id = outputs
                .resolve(self.workspaces.assignment(home))
                .id
                .as_str();
            return visible
                .iter()
                .find(|resolved| resolved.display_id == display_id)
                .cloned();
        }
        None
    }

    /// Focus moving to `target` leaves the focused window's workspace. When
    /// that workspace stays on screen (the target is on another display) it
    /// is never parked, so no switch departure remembers its focus. Remember
    /// its focused window (tile or float) here so coming back refocuses it
    /// (#527). `hidden` is the workspace the move hides, if any (`target`
    /// when it hides none); its switch departure remembers it instead. The
    /// window a departure guard holds back is stale focus Spaceman already
    /// left, not the user's. Directional focus into another display's
    /// workspace leaves the same way (#639).
    pub(in crate::app) fn remember_departing_visible_focus(
        &mut self,
        focused: Option<crate::PhysicalWindowId>,
        target: WorkspaceId,
        hidden: WorkspaceId,
        outputs: &macos::DisplayOutputs,
    ) {
        let Some(window) = focused.filter(|window| self.focus.guarded_window() != Some(window))
        else {
            return;
        };
        let visible = self.visible_workspaces(outputs);
        if let Some(departing) = self
            .shown_workspace_for(&window, &visible, outputs)
            .map(|resolved| resolved.workspace)
            && departing != target
            && departing != hidden
        {
            self.workspaces.remember_shown_focus(departing, &window);
        }
    }

    /// Focus a workspace that is already on screen instead of switching any
    /// display. An empty one has nothing to focus, so it only shows its HUD and
    /// leaves the history pointing where it was.
    fn focus_visible_workspace(
        &mut self,
        workspace: WorkspaceId,
        from: Option<WorkspaceId>,
        outputs: &macos::DisplayOutputs,
    ) -> Result<CycleStatus, WorkerError> {
        let mut windows = self.shown_focus_candidates(workspace);
        // A pin focus left here (its home hidden or elsewhere) is refocused
        // while it still shows on this workspace's display (#676).
        let visible = self.visible_workspaces(outputs);
        if let Some(pin) = self.workspaces.preferred_float_focus(workspace)
            && !windows.contains(&pin)
            && self
                .shown_workspace_for(&pin, &visible, outputs)
                .is_some_and(|resolved| resolved.workspace == workspace)
            && !self.backend.confirms_set_aside(&pin)
        {
            windows.push(pin);
        }
        let output = output_for(&self.workspaces, workspace, outputs);
        if !windows.is_empty() {
            let focused = self.backend.focused_window();
            let frontmost = self.backend.frontmost_application();
            let outcome =
                self.focus_workspace_entry(workspace, &windows, focused, frontmost, false, outputs);
            self.follow_pointer_for_workspace(
                CommandOrigin::Explicit,
                workspace,
                output,
                outcome,
                outputs,
            );
            self.record_focused_workspace(workspace);
            log_event!(
                "back-and-forth: focused visible workspace {} without switching",
                workspace
            );
        } else {
            let target_display_id = outputs
                .resolve(self.workspaces.assignment(workspace))
                .id
                .as_str();
            self.follow_pointer_to(
                CommandOrigin::Explicit,
                target_display_id,
                output,
                None,
                outputs,
            );
        }
        self.persist_workspace_state_if_changed()?;
        let mut status = self.status(0, outputs);
        status.hud = Some(self.hud_for(workspace, UiHudKind::Workspace, from, outputs));
        Ok(status)
    }

    /// The workspace on the display at `point`.
    pub(super) fn shown_under(
        &self,
        point: (i32, i32),
        outputs: &macos::DisplayOutputs,
    ) -> Option<WorkspaceId> {
        let display_id = &outputs.display_for_point(point).id;
        self.visible_workspaces(outputs)
            .into_iter()
            .find(|resolved| resolved.display_id == *display_id)
            .map(|resolved| resolved.workspace)
    }

    /// Left goes to the next workspace in the display's menu section, right to
    /// the previous one. Nothing happens past either end, while
    /// `settings.trackpad_swipe` is off, or for a finger count other than
    /// [`crate::config::Config::swipe_fingers`] (that one stays with macOS).
    pub(super) fn swipe(
        &mut self,
        swipe: Swipe,
        fingers: Fingers,
        point: (i32, i32),
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        if !self.config.trackpad_swipe() || fingers != self.config.swipe_fingers() {
            return Ok(self.status(0, &outputs));
        }
        let current = self.shown_under(point, &outputs);
        if let Some(column) = current.and_then(|shown| self.swiped_column(shown, swipe)) {
            let origin = self.current_focus();
            self.focus_tile(origin, &column, &outputs, CommandOrigin::Passive)?;
            return Ok(self.status(0, &outputs));
        }
        let display_id = &outputs.display_for_point(point).id;
        let listed = self.listed_workspaces(display_id, current, &outputs);
        let target = listed
            .iter()
            .position(|workspace| Some(*workspace) == current)
            .and_then(|index| match swipe {
                Swipe::Left => listed.get(index + 1),
                Swipe::Right => index.checked_sub(1).and_then(|index| listed.get(index)),
            });
        match target {
            Some(&target) => self.switch_with(
                target,
                outputs,
                cancelled,
                RepeatSwitch::KeepFocus,
                CommandOrigin::Passive,
            ),
            None => Ok(self.status(0, &outputs)),
        }
    }
}
