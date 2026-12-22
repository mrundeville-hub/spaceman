//! #894 departing child-dialog attribution when windows of multi-window (or later multi-window)
//! apps park off-screen.

use super::*;

/// Pre-park snapshot of an on-screen unmanaged dialog that may move off-screen with a parking
/// parent window.
pub(in crate::app) struct DepartingDialog {
    pub(super) dialog_id: u32,
    pub(super) app: AppInstanceId,
    pub(super) frame: crate::Rect,
    /// Squared center distance to the closest non-parking visible unhidden sibling of `app` on the
    /// same display right before parking, if any.
    pub(super) min_staying_dist: Option<i64>,
}

pub(super) fn squared_center_dist(a: crate::Rect, b: crate::Rect) -> i64 {
    let dx = i64::from(a.x) + i64::from(a.width) / 2 - (i64::from(b.x) + i64::from(b.width) / 2);
    let dy = i64::from(a.y) + i64::from(a.height) / 2 - (i64::from(b.y) + i64::from(b.height) / 2);
    dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// Retains a `parked_app_dialogs` entry only while its parent is genuinely parked in a hidden
    /// state (not actively `Restoring` on this Space, hidden if Scratchpad, not pinned, and owned
    /// by a non-visible workspace) — and, once past `PARK_SETTLE_GRACE`, drops any dialog that is
    /// still centered on a connected screen (it stayed with a visible sibling).
    pub(in crate::app) fn prune_parked_app_dialogs(
        &mut self,
        outputs: Option<&macos::DisplayOutputs>,
    ) {
        if self.parked_app_dialogs.is_empty() {
            return;
        }
        let now = self.backend.now();
        let visible_workspaces: Option<HashSet<WorkspaceId>> = outputs.map(|outputs| {
            self.visible_workspaces(outputs)
                .into_iter()
                .map(|resolved| resolved.workspace)
                .collect()
        });
        let parked = &self.parked;
        let inaccessible = &self.inaccessible_since;
        let workspaces = &self.workspaces;
        self.parked_app_dialogs.retain(|_, parent| {
            if !parked.contains_key(parent) {
                return false;
            }
            if parked.is_restoring(parent) && !inaccessible.contains_key(parent) {
                return false;
            }
            if let Some(entry) = workspaces.scratchpad().entry(parent) {
                return entry.shown_on.is_none_or(|ws| {
                    visible_workspaces
                        .as_ref()
                        .is_none_or(|visible| !visible.contains(&ws))
                });
            }
            if workspaces.is_pinned(parent) || parked.is_exempt(parent) {
                return false;
            }
            let Some(ws) = workspaces.workspace_of_any(parent) else {
                return false;
            };
            visible_workspaces
                .as_ref()
                .is_none_or(|visible| !visible.contains(&ws))
        });
        if let Some(outputs) = outputs {
            let settled_ids: Vec<(u32, AppInstanceId)> = self
                .parked_app_dialogs
                .iter()
                .filter(|(_, parent)| !self.parked.settling(parent, now))
                .map(|(&id, parent)| (id, parent.app.clone()))
                .collect();
            for (dialog_id, app) in settled_ids {
                let probe = crate::PhysicalWindowId {
                    app,
                    window_id: dialog_id,
                };
                if self.display_containing_modal(&probe, outputs).is_some() {
                    self.parked_app_dialogs.remove(&dialog_id);
                }
            }
        }
    }

    /// Captures unmanaged dialogs currently centered on the screen containing `display` that
    /// belong to any app in `parking`, along with the distance to the nearest non-parking visible
    /// unhidden sibling on `display`.
    pub(in crate::app) fn capture_departing_app_dialogs(
        &mut self,
        parking: &[crate::PhysicalWindowId],
        display: crate::Rect,
        departing_workspace: Option<WorkspaceId>,
        outputs: &macos::DisplayOutputs,
    ) -> Vec<DepartingDialog> {
        self.prune_parked_app_dialogs(Some(outputs));
        let actual_parking: Vec<crate::PhysicalWindowId> = parking
            .iter()
            .filter(|w| !self.stays_on_screen(w))
            .cloned()
            .collect();
        if actual_parking.is_empty() {
            return Vec::new();
        }
        let pids = actual_parking.iter().map(|w| w.app.pid).collect();
        let Some(candidates) = self.backend.modal_window_candidates(&pids) else {
            return Vec::new();
        };
        let screen = outputs
            .screens()
            .into_iter()
            .find(|s| s.contains_center(display))
            .unwrap_or(display);
        let visible = self.visible_workspaces(outputs);
        let mut server_frames = None;
        let mut departing = Vec::new();
        for candidate in candidates {
            let dialog = &candidate.window;
            if (!screen.contains_center(candidate.frame)
                && !display.contains_center(candidate.frame))
                || self.parked.contains_key(dialog)
                || self.workspaces.is_pinned(dialog)
                || self.workspaces.scratchpad().contains(dialog)
                || self.workspaces.workspace_of_any(dialog).is_some()
            {
                continue;
            }
            if !actual_parking.iter().any(|w| w.app == dialog.app) {
                continue;
            }
            let min_staying_dist = self.nearest_staying_sibling_dist(
                &dialog.app,
                candidate.frame,
                &actual_parking,
                display,
                departing_workspace,
                &visible,
                &mut server_frames,
                outputs,
            );
            departing.push(DepartingDialog {
                dialog_id: dialog.window_id,
                app: dialog.app.clone(),
                frame: candidate.frame,
                min_staying_dist,
            });
        }
        departing
    }

    #[allow(clippy::too_many_arguments)]
    fn nearest_staying_sibling_dist(
        &mut self,
        app: &AppInstanceId,
        dialog_frame: crate::Rect,
        parking: &[crate::PhysicalWindowId],
        display: crate::Rect,
        departing_workspace: Option<WorkspaceId>,
        visible: &[ResolvedWorkspace],
        server_frames: &mut super::super::super::switching::CachedServerFrames,
        outputs: &macos::DisplayOutputs,
    ) -> Option<i64> {
        let mut siblings = Vec::new();
        for resolved in visible {
            if resolved.output != display {
                continue;
            }
            siblings.extend(
                self.workspaces
                    .windows(resolved.workspace)
                    .into_iter()
                    .filter(|w| &w.app == app && !parking.contains(w) && !self.stays_on_screen(w)),
            );
            if departing_workspace != Some(resolved.workspace) {
                siblings.extend(
                    self.workspaces
                        .scratchpad()
                        .entries()
                        .iter()
                        .filter(|entry| {
                            entry.shown_on == Some(resolved.workspace)
                                && &entry.window.app == app
                                && !parking.contains(&entry.window)
                        })
                        .map(|entry| entry.window.clone()),
                );
            }
        }
        let mut min_dist: Option<i64> = None;
        let mut live_siblings = Vec::new();
        for w in siblings {
            if self.is_visible_unhidden_window_cached(&w, None, server_frames) {
                live_siblings.push(w);
            }
        }
        for ws in WorkspaceId::all_slots() {
            let pinned: Vec<_> = self
                .workspaces
                .windows(ws)
                .into_iter()
                .filter(|w| &w.app == app && !parking.contains(w) && self.stays_on_screen(w))
                .collect();
            for w in pinned {
                if self.is_visible_unhidden_window_cached(&w, None, server_frames)
                    && self.pinned_window_display_cached(&w, ws, None, server_frames, outputs)
                        == display
                {
                    live_siblings.push(w);
                }
            }
        }
        for w in live_siblings {
            let frame = match server_frames
                .get_or_insert_with(|| self.backend.window_server_frames())
                .as_ref()
            {
                Some(frames) => frames.get(&w.window_id).copied(),
                None => self.backend.frame(&w).ok(),
            };
            let Some(frame) = frame else {
                continue;
            };
            let dist = squared_center_dist(frame, dialog_frame);
            min_dist = Some(min_dist.map_or(dist, |cur| cur.min(dist)));
        }
        min_dist
    }

    /// Attributes captured departing child dialogs to the actually-parked window of the same app
    /// whose pre-park frame center is nearest each dialog's pre-park center, without stealing from
    /// a strictly closer non-parking visible sibling or a strictly closer already-parked parent.
    pub(in crate::app) fn record_parked_app_dialogs(
        &mut self,
        departing: Vec<DepartingDialog>,
        parked_done: &[crate::PhysicalWindowId],
    ) {
        let now = self.backend.now();
        for item in departing {
            let best = parked_done
                .iter()
                .filter(|w| w.app == item.app && self.parked.contains_key(w))
                .map(|w| {
                    let dist = self
                        .parked
                        .settling_from(w, now)
                        .or_else(|| self.parked.get(w).copied())
                        .map_or(i64::MAX, |frame| squared_center_dist(frame, item.frame));
                    (dist, w.window_id, w)
                })
                .min_by_key(|&(dist, wid, _)| (dist, wid));
            let Some((best_dist, _, parent)) = best else {
                continue;
            };
            if item
                .min_staying_dist
                .is_some_and(|stay_dist| stay_dist < best_dist)
            {
                continue;
            }
            if let Some(existing) = self.parked_app_dialogs.get(&item.dialog_id)
                && existing != parent
                && self.parked.contains_key(existing)
                && self.parked.settling(existing, now)
            {
                let existing_dist = self
                    .parked
                    .settling_from(existing, now)
                    .or_else(|| self.parked.get(existing).copied())
                    .map_or(i64::MAX, |frame| squared_center_dist(frame, item.frame));
                if existing_dist < best_dist {
                    continue;
                }
            }
            self.parked_app_dialogs
                .insert(item.dialog_id, parent.clone());
        }
    }

    /// Returns the usable display frame containing `window`'s live CG center (or `None` if
    /// `window` is off every connected screen).
    pub(in crate::app) fn display_containing_modal(
        &mut self,
        window: &crate::PhysicalWindowId,
        outputs: &macos::DisplayOutputs,
    ) -> Option<crate::Rect> {
        let (frame, _) = self.backend.modal_window_frame(window)?;
        outputs
            .displays()
            .iter()
            .zip(outputs.screens())
            .find(|(out, screen)| screen.contains_center(frame) || out.frame.contains_center(frame))
            .map(|(out, _)| out.frame)
    }

    /// Whether `app` has any unparked/restoring, non-set-aside window (other than `exclude`)
    /// currently visible on `display` (active workspace, shown Scratchpad, or pinned float).
    pub(in crate::app) fn has_visible_unhidden_window_of_app_on_display(
        &mut self,
        app: &AppInstanceId,
        exclude: Option<&crate::PhysicalWindowId>,
        display: crate::Rect,
        outputs: &macos::DisplayOutputs,
    ) -> bool {
        let mut server_frames = None;
        self.has_visible_unhidden_window_of_app_on_display_cached(
            app,
            exclude,
            display,
            &mut server_frames,
            outputs,
        )
    }

    pub(in crate::app) fn has_visible_unhidden_window_of_app_on_display_cached(
        &mut self,
        app: &AppInstanceId,
        exclude: Option<&crate::PhysicalWindowId>,
        display: crate::Rect,
        server_frames: &mut super::super::super::switching::CachedServerFrames,
        outputs: &macos::DisplayOutputs,
    ) -> bool {
        let visible = self.visible_workspaces(outputs);
        let mut candidates = Vec::new();
        for resolved in &visible {
            if resolved.output != display {
                continue;
            }
            candidates.extend(
                self.workspaces
                    .windows(resolved.workspace)
                    .into_iter()
                    .filter(|w| &w.app == app && exclude != Some(w) && !self.stays_on_screen(w)),
            );
            candidates.extend(
                self.workspaces
                    .scratchpad()
                    .entries()
                    .iter()
                    .filter(|entry| {
                        entry.shown_on == Some(resolved.workspace)
                            && &entry.window.app == app
                            && exclude != Some(&entry.window)
                    })
                    .map(|entry| entry.window.clone()),
            );
        }
        if candidates
            .into_iter()
            .any(|w| self.is_visible_unhidden_window_cached(&w, None, server_frames))
        {
            return true;
        }
        for ws in WorkspaceId::all_slots() {
            let pinned: Vec<_> = self
                .workspaces
                .windows(ws)
                .into_iter()
                .filter(|w| &w.app == app && exclude != Some(w) && self.stays_on_screen(w))
                .collect();
            for w in pinned {
                if self.is_visible_unhidden_window_cached(&w, None, server_frames)
                    && self.pinned_window_display_cached(&w, ws, None, server_frames, outputs)
                        == display
                {
                    return true;
                }
            }
        }
        false
    }
}
