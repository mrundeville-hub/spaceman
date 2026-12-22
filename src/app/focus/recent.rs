//! `focus recent`: switch between the two most recently focused windows on the
//! focused workspace. The history is the Desk Switcher's cross-workspace MRU
//! (`WindowMru`), filtered to the workspace so this action never leaves it.

use super::super::commands::CommandOrigin;
use super::super::*;

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// Focus the most recently focused window on the focused workspace other
    /// than the focused one, so pressing it again comes back. A workspace with
    /// no other live window (or no focused window) does nothing.
    pub(in crate::app) fn focus_recent(
        &mut self,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        let (focused, workspace) = match self.focused_cycle_workspace(&outputs, cancelled) {
            Ok(pair) => pair,
            Err(WorkerError::Cancelled) => return Err(WorkerError::Cancelled),
            Err(WorkerError::Message(_)) => return Ok(self.status(0, &outputs)),
        };
        let candidates = self.recent_candidates_on_workspace(&focused, workspace, &outputs);
        if candidates.is_empty() {
            return Ok(self.status(0, &outputs));
        }
        let mru_before = self.focus.mru().clone();
        let mut last_error = None;
        for target in candidates {
            // Record the window we are leaving even if the user clicked it right
            // before the next observation cycle, so a second press bounces back.
            self.note_mru_focus(&focused);
            match self.focus_tile(
                Some(focused.clone()),
                &target,
                &outputs,
                CommandOrigin::Explicit,
            ) {
                Ok(()) => return Ok(self.status(0, &outputs)),
                Err(error) => {
                    // If the focus write itself succeeded and a follow-up step (such as
                    // fullscreen state persistence) failed, do not move focus a second time.
                    if self
                        .focus
                        .in_flight(self.backend.now())
                        .is_some_and(|request| request.target == target)
                    {
                        return Err(error.into());
                    }
                    *self.focus.mru_mut() = mru_before.clone();
                    last_error = Some(error);
                }
            }
        }
        Err(last_error
            .unwrap_or_else(|| "Target window could not be focused".into())
            .into())
    }

    /// Live windows shown on `workspace` other than `focused`, ordered most
    /// recently focused first. Includes pinned windows currently standing on
    /// `workspace` (excluding parked, set-aside, or unreadable-frame pins) and
    /// excludes home-owned pins whose live frame moved onto another visible
    /// display or cannot be read.
    fn recent_candidates_on_workspace(
        &mut self,
        focused: &crate::PhysicalWindowId,
        workspace: WorkspaceId,
        outputs: &macos::DisplayOutputs,
    ) -> Vec<crate::PhysicalWindowId> {
        let visible = self.visible_workspaces(outputs);
        let onscreen = self.backend.onscreen_window_frames();
        let home_windows = self.workspaces.windows(workspace);
        let mut live = Vec::with_capacity(home_windows.len());
        for window in home_windows {
            if self.parked.contains_key(&window) && !self.is_shown_column(&window) {
                continue;
            }
            let visible_or_active = onscreen
                .as_ref()
                .is_none_or(|frames| frames.contains_key(&window.window_id))
                || !self.backend.confirms_set_aside(&window);
            if !visible_or_active {
                continue;
            }
            if self.workspaces.is_pinned(&window)
                && self
                    .visible_workspace_under(&window, &visible)
                    .is_none_or(|shown| shown.workspace != workspace)
            {
                continue;
            }
            live.push(window);
        }

        // A pin shows on every workspace of its display without changing its
        // home, so add unparked, non-set-aside pins standing on this workspace
        // using the same window-server snapshot fetched above.
        let foreign_pins: Vec<_> = self
            .focus
            .mru()
            .entries()
            .filter(|entry| {
                !live.contains(&entry.window)
                    && self.workspaces.is_pinned(&entry.window)
                    && !self.parked.contains_key(&entry.window)
            })
            .map(|entry| entry.window.clone())
            .collect();
        for window in foreign_pins {
            let visible_or_active = onscreen
                .as_ref()
                .is_none_or(|frames| frames.contains_key(&window.window_id))
                || !self.backend.confirms_set_aside(&window);
            if visible_or_active
                && self
                    .visible_workspace_under(&window, &visible)
                    .is_some_and(|shown| shown.workspace == workspace)
            {
                live.push(window);
            }
        }

        self.focus
            .mru()
            .entries()
            .filter(|entry| &entry.window != focused && live.contains(&entry.window))
            .map(|entry| entry.window.clone())
            .collect()
    }
}
