use super::*;

/// What a request for the workspace that is already up on its display does.
///
/// A repeat press of the active workspace's shortcut (`Option+2` while on
/// Space 2) walks the focus through that workspace's live shown windows (tiles,
/// then floats, matching `Option+backtick`), so floats buried under Fullscreen
/// Layout remain reachable. A menu-bar or HUD click on the same workspace is a
/// re-selection, not a repeat: it leaves focus where it is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::app) enum RepeatSwitch {
    CycleFocus,
    KeepFocus,
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// The windows of a workspace already on screen that selecting it may
    /// focus. Still-parked windows and windows the user minimized (⌘M) or
    /// whose app they hid (⌘H) are left out: focusing them would target an
    /// off-screen window or bring back a set-aside one (#633). A strip's columns
    /// out of view count: focusing one scrolls to it. Only windows
    /// the window server does not show are asked, so an ordinary selection
    /// makes no extra Accessibility reads.
    pub(in crate::app) fn shown_focus_candidates(
        &mut self,
        workspace: WorkspaceId,
    ) -> Vec<crate::PhysicalWindowId> {
        let mut windows = self.workspaces.windows(workspace);
        windows.retain(|window| !self.parked.contains_key(window) || self.is_shown_column(window));
        let Some(onscreen) = self.backend.onscreen_window_frames() else {
            return windows;
        };
        windows.retain(|window| {
            onscreen.contains_key(&window.window_id) || !self.backend.confirms_set_aside(window)
        });
        windows
    }

    /// Step focus to the next live shown window of an already-focused workspace
    /// (tiles in stable order, then floats, excluding parked and minimized or
    /// hidden windows — the same ring `Option+backtick` walks), wrapping at the
    /// end. A workspace with one live window (or none) has nowhere to go, and a
    /// failed focus falls back to the plain re-focus, so this reports whether
    /// it moved focus at all.
    pub(super) fn cycle_focus_on_repeat(
        &mut self,
        workspace: WorkspaceId,
        focused: &crate::PhysicalWindowId,
        outputs: &macos::DisplayOutputs,
        origin: CommandOrigin,
    ) -> Result<bool, String> {
        let windows = self.shown_focus_candidates(workspace);
        let target = match windows.iter().position(|window| window == focused) {
            Some(_) if windows.len() < 2 => return Ok(false),
            Some(index) => windows[(index + 1) % windows.len()].clone(),
            // Focus is outside the live ring (for example a freshly shown or
            // excluded window): enter at the remembered window, or the first one.
            None => match self
                .workspaces
                .preferred_focus(workspace)
                .filter(|window| windows.contains(window))
                .or_else(|| windows.first().cloned())
            {
                Some(target) if target != *focused => target,
                _ => return Ok(false),
            },
        };
        if let Err(error) = self.focus_tile(Some(focused.clone()), &target, outputs, origin) {
            log_event!("repeat switch focus failed: workspace {workspace}: {error}");
            return Ok(false);
        }
        self.workspaces.remember_focus(workspace, &target);
        self.record_focused_workspace(workspace);
        self.focus.settle_fullscreen(workspace);
        self.persist_workspace_state_if_changed()?;
        log_event!(
            "repeat switch cycled: workspace {workspace} window {:?}",
            target
        );
        Ok(true)
    }
}
