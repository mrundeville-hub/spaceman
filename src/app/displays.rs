//! Display changes. Parked positions are chosen against the connected displays;
//! when a display is added or removed they may land on screen, and recovery
//! frames recorded on a removed display would restore off every screen.

use super::*;

/// The displays the runtime last saw. Which hidden windows still need a re-park
/// since they changed is the park table's to say.
#[derive(Default)]
pub(super) struct DisplayWatch {
    known: Option<macos::DisplayOutputs>,
    /// The displays before the last change, which pending windows were parked against.
    previous: Option<macos::DisplayOutputs>,
    /// The frames of the displays the last change took away. A window left off every
    /// remaining display but still on one of these was stranded by the unplug, not
    /// hidden there by its app, so it still needs a recovery frame and a park write
    /// (#589).
    lost: Vec<crate::Rect>,
}

impl DisplayWatch {
    /// The displays the runtime last saw.
    pub(super) const fn known_outputs(&self) -> Option<&macos::DisplayOutputs> {
        self.known.as_ref()
    }

    /// The displays the last change took away. A window still on one of them, and on
    /// no remaining display, was stranded by that change.
    pub(super) fn lost_displays(&self) -> &[crate::Rect] {
        &self.lost
    }
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// How tiles fill `output`: its frame with the configured gaps, padding, width cap and layout.
    pub(super) fn layout_settings(&self, output: crate::Rect) -> Settings {
        let builtin = self
            .displays
            .known
            .as_ref()
            .is_some_and(|known| known.is_builtin(output));
        Settings::for_output(output)
            .spaced(self.config.spacing().on_display(output, builtin))
            .with_layout(self.config.layout())
    }

    /// The last known display canvas for `workspace`, or an empty rect before
    /// any display outputs have been observed.
    pub(super) fn known_workspace_canvas(&self, workspace: WorkspaceId) -> crate::Rect {
        self.displays
            .known
            .as_ref()
            .map(|outputs| {
                self.layout_settings(output_for(&self.workspaces, workspace, outputs))
                    .canvas()
            })
            .unwrap_or_default()
    }

    /// Move a tiled window to `target` using the last known source canvas and `target_output`.
    pub(super) fn move_tiled_to(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: WorkspaceId,
        target_output: crate::Rect,
    ) -> Option<WorkspaceId> {
        let source = self.workspaces.workspace_of(window)?;
        let source_canvas = self.known_workspace_canvas(source);
        let target_canvas = self.layout_settings(target_output).canvas();
        self.workspaces.move_window_with(
            window,
            target,
            self.config.layout(),
            source_canvas,
            target_canvas,
        )
    }

    /// Record the current displays. When they differ from the last ones, every
    /// parked window is due a re-park against them.
    pub(super) fn note_outputs(&mut self, outputs: &macos::DisplayOutputs) {
        let first_seen = self.displays.known.is_none();
        let changed = self
            .displays
            .known
            .as_ref()
            .is_some_and(|known| !known.frames().eq(outputs.frames()));
        if changed {
            // Keep what went away: a window still sitting there, on no remaining
            // display, was stranded by the change rather than hidden by its app.
            self.displays.lost = self
                .displays
                .known
                .as_ref()
                .map(|known| {
                    known
                        .displays()
                        .iter()
                        .filter(|gone| !outputs.displays().iter().any(|now| now.id == gone.id))
                        .map(|gone| gone.frame)
                        .collect()
                })
                .unwrap_or_default();
            log_event!("displays changed: re-parking hidden windows");
            // An empty workspace chosen on another display stood for focus on
            // that arrangement only; after a display change the reported focus
            // decides again.
            self.focus.set_empty_choice(None);
            // A window still due a re-park never reached its corner for the last
            // displays, so they are no baseline: every window is written again.
            self.displays.previous = if self.parked.displays_changed() {
                None
            } else {
                self.displays.known.clone()
            };
            // macOS moves windows off a removed display, and Spaceman parks and
            // restores them: a frame read back against a target applied before
            // the change says nothing about what the app accepts, so it must
            // not freeze the tile as refused.
            self.frame_state
                .iter_mut()
                .for_each(super::frame_state::WorkspaceFrameState::clear_applied);
            // A learned minimum was measured against the display that is gone.
            // Its canvas may have been wider, so keeping the minimum could pin a
            // window above every tile it can now have; the next layout learns the
            // sizes the app refuses on the displays that remain.
            self.minimum_sizes.clear();
            self.space_transition
                .departed_layouts
                .note_displays_changed(outputs);
            if let Some(before) = self.displays.known.clone() {
                self.carry_floats_with_workspaces(&before, outputs);
            }
        }
        self.displays.known = Some(outputs.clone());
        if first_seen || changed || self.config.per_display_workspaces() {
            self.sync_display_pools(outputs);
        }
    }

    /// A display change can move a visible workspace to another display (its
    /// own display reconnected, or unplugged). Its tiles follow the layout;
    /// its floats still on the display it left go with it, keeping their size
    /// and place on the display, as when the workspace is moved by hand (#405).
    fn carry_floats_with_workspaces(
        &mut self,
        before: &macos::DisplayOutputs,
        after: &macos::DisplayOutputs,
    ) {
        let shown_before = self.visible_workspaces(before);
        let old_frames: Vec<_> = before.frames().collect();
        for resolved in self.visible_workspaces(after) {
            let Some(from) = shown_before
                .iter()
                .find(|old| old.workspace == resolved.workspace)
                .map(|old| old.output)
                .filter(|from| *from != resolved.output)
            else {
                continue;
            };
            let floats: Vec<_> = self
                .workspaces
                .floating_entries()
                .filter(|(window, owner)| {
                    *owner == resolved.workspace
                        && !self.workspaces.is_pinned(window)
                        && !self.parked.contains_key(window)
                })
                .map(|(window, _)| window.clone())
                .collect();
            for window in floats {
                let Some(frame) = self
                    .backend
                    .window_server_frame(&window)
                    .or_else(|| self.backend.frame(&window).ok())
                else {
                    continue;
                };
                if Self::display_for_frame(frame, &old_frames) != Some(from) {
                    continue;
                }
                let target =
                    super::move_workspace::translate_frame_to_output(frame, from, resolved.output);
                let outcome = self.backend.set_position(&window, target);
                log_event!(
                    "displays changed: carry floating {window:?} with workspace {} to {target:?} ({outcome:?})",
                    resolved.workspace
                );
            }
        }
    }

    /// A config reload can assign a workspace to another display. Tiles are
    /// laid out on the new display when it shows; its floats on the display it
    /// left move with it, same size and place on the display. A parked float
    /// restores to its recovery frame, so that frame moves (#543). A float
    /// still on screen, its workspace shown when the assignment changed, would
    /// otherwise be parked from where it stands and come back on the old
    /// display (#665): it parks now with a recovery frame on the new display,
    /// or moves there if the workspace shows there already.
    /// `homes_before` holds each workspace's display, in `WorkspaceId::all`
    /// order, before the reload.
    pub(super) fn carry_floats_to_new_homes(
        &mut self,
        homes_before: &[crate::Rect],
        outputs: &macos::DisplayOutputs,
    ) {
        let displays: Vec<_> = outputs.frames().collect();
        let visible: HashSet<_> = self
            .visible_workspaces(outputs)
            .into_iter()
            .map(|resolved| resolved.workspace)
            .collect();
        for (workspace, &from) in WorkspaceId::all_slots().zip(homes_before) {
            let to = output_for(&self.workspaces, workspace, outputs);
            if to == from {
                continue;
            }
            let floats: Vec<_> = self
                .workspaces
                .floating_entries()
                .filter(|(window, owner)| *owner == workspace && !self.stays_on_screen(window))
                .map(|(window, _)| window.clone())
                .collect();
            for window in floats {
                if let Some(&recovery) = self.parked.get(&window) {
                    if Self::display_for_frame(recovery, &displays) != Some(from) {
                        continue;
                    }
                    let relocated =
                        super::move_workspace::translate_frame_to_output(recovery, from, to);
                    let recorded = self.record_recovery(&window, relocated);
                    log_event!(
                        "config reload: workspace {workspace} moved displays; parked floating {window:?} restores at {relocated:?} (recorded {recorded})"
                    );
                    continue;
                }
                let Some(frame) = self
                    .backend
                    .window_server_frame(&window)
                    .or_else(|| self.backend.frame(&window).ok())
                else {
                    continue;
                };
                if Self::display_for_frame(frame, &displays) != Some(from) {
                    continue;
                }
                let outcome = if visible.contains(&workspace) {
                    let target = super::move_workspace::translate_frame_to_output(frame, from, to);
                    self.backend.set_position(&window, target)
                } else {
                    self.park_window_across(&window, from, to, outputs)
                };
                log_event!(
                    "config reload: workspace {workspace} moved displays; carry floating {window:?} ({outcome:?})"
                );
            }
        }
    }

    /// Note the displays, then re-park each hidden window still due one. Runs
    /// before focus follow and heal, which would otherwise take a window the
    /// new display uncovered for one the user brought back. A write that fails
    /// (the app is briefly inaccessible) stays due and is retried next time.
    pub(super) fn follow_displays(&mut self, outputs: &macos::DisplayOutputs) {
        self.note_outputs(outputs);
        if self.backend.displays_asleep() || self.backend.screen_locked() {
            return;
        }
        let due: Vec<_> = self.parked.awaiting_display().cloned().collect();
        if due.is_empty() {
            return;
        }
        let visible: HashSet<_> = self
            .visible_workspaces(outputs)
            .into_iter()
            .map(|resolved| resolved.workspace)
            .collect();
        let displays: Vec<_> = outputs.frames().collect();
        let screens = outputs.screens();
        let previous = self
            .displays
            .previous
            .as_ref()
            .map(|previous| (previous.frames().collect::<Vec<_>>(), previous.screens()));
        // One window-server snapshot serves every due parked window in this
        // display change instead of copying the window list per window.
        let server_frames = self.backend.window_server_frames();
        for window in due {
            // Hidden scratchpad windows intentionally have no workspace owner, but still need to
            // stay parked off-screen when a newly connected display covers their parking edge.
            let output = match self.workspaces.residency(&window) {
                _ if self.stays_on_screen(&window) => None,
                Some(crate::workspace::Residency::Scratchpad { shown_on: None, .. }) => {
                    Some(outputs.main().frame)
                }
                _ => self
                    .workspaces
                    .workspace_of_any(&window)
                    .filter(|owner| !visible.contains(owner))
                    .map(|owner| output_for(&self.workspaces, owner, outputs)),
            };
            // A write that fails stays due and is retried next time.
            if output.is_none_or(|output| {
                self.repark_for_displays(
                    &window,
                    output,
                    &displays,
                    &screens,
                    previous.as_ref(),
                    server_frames.as_ref(),
                )
            }) {
                self.parked.display_settled(&window);
            }
        }
    }

    /// Whether `window` is parked for `displays` now.
    fn repark_for_displays(
        &mut self,
        window: &crate::PhysicalWindowId,
        output: crate::Rect,
        displays: &[crate::Rect],
        screens: &[crate::Rect],
        previous: Option<&(Vec<crate::Rect>, Vec<crate::Rect>)>,
        server_frames: Option<&HashMap<u32, crate::Rect>>,
    ) -> bool {
        let current = match server_frames {
            Some(frames) => frames.get(&window.window_id).copied(),
            None => self.backend.window_server_frame(window),
        };
        let Some(current) = current else {
            return false;
        };
        let target = crate::geometry::parked_frame_clear_of(output, displays, screens, current);
        // macOS may hold a parked window above its corner, so its position alone
        // cannot tell whether the corner moved (a display that grew at the bottom
        // would show more of it). Leave it only where the corner did not move.
        let corner_unchanged = previous.is_some_and(|(frames, screens)| {
            frames.contains(&output)
                && crate::geometry::parked_frame_clear_of(output, frames, screens, current)
                    == target
        });
        if corner_unchanged
            && crate::geometry::parked_at(current, target, 0)
            && !crate::geometry::shows_on(current, screens)
        {
            return true;
        }
        let outcome = self.backend.set_parked_position(window, target);
        log_event!("displays changed: re-park {window:?} at {target:?} ({outcome:?})");
        if outcome != macos::ApplyOutcome::Applied {
            return false;
        }
        self.parked.park_applied(window, self.backend.now());
        self.omitted_windows.remove(window);
        true
    }

    /// Recover visible, non-parked owned windows whose on-screen window-server
    /// center sits outside every connected display (for example, macOS leaving
    /// a visible window with a bottom-right sliver after disconnecting a larger
    /// external display). Runs before `snapshot` so the window is observed back
    /// on its display instead of omitted and retired.
    pub(super) fn recover_stranded_visible(
        &mut self,
        outputs: &macos::DisplayOutputs,
        visible: &[ResolvedWorkspace],
        server_frames: &HashMap<u32, crate::Rect>,
        cancelled: &AtomicBool,
        failed: &mut usize,
    ) {
        if cancelled.load(Ordering::Acquire) || self.backend.mouse_down() {
            return;
        }
        // A window is stranded only off every physical display: one released
        // over a Dock or menu-bar strip is still on its display (#393).
        let displays = outputs.screens();
        let has_candidate = visible.iter().any(|resolved| {
            self.scope.manages_selector(&resolved.selector)
                && self
                    .workspaces
                    .windows(resolved.workspace)
                    .into_iter()
                    .any(|window| {
                        !self.parked.contains_key(&window)
                            && server_frames.get(&window.window_id).is_some_and(|frame| {
                                !displays
                                    .iter()
                                    .any(|display| display.contains_center(*frame))
                            })
                    })
        });
        if !has_candidate {
            return;
        }
        let Some(onscreen_frames) = self.backend.onscreen_window_frames() else {
            return;
        };
        for resolved in visible {
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            if !self.scope.manages_selector(&resolved.selector) {
                continue;
            }
            let workspace = resolved.workspace;
            let output = resolved.output;
            let settings = self.layout_settings(output);
            let engine = self.workspaces.engine_mut(workspace);
            engine.fit_minimums(&settings, &self.minimum_sizes);
            let mut placements = engine.placements(&settings);
            self.project_deck(workspace, &mut placements, &settings);
            let mut recover_tiles = Vec::new();
            for placement in placements {
                let Some(window) = placement.window.as_ref() else {
                    continue;
                };
                let Some(frame) =
                    self.stranded_visible_frame(window, &displays, &onscreen_frames, server_frames)
                else {
                    continue;
                };
                if frame.approximately_equals(placement.frame, settings.frame_tolerance) {
                    // A strip's column cut by the edge of its display.
                    continue;
                }
                if self.window_frame_is_transient(window, frame, &displays) {
                    continue;
                }
                log_event!(
                    "recover stranded tiled {:?} on workspace {} from {:?} to {:?}",
                    window,
                    workspace,
                    frame,
                    placement.frame
                );
                recover_tiles.push(placement);
            }
            if !recover_tiles.is_empty() {
                let results = self
                    .backend
                    .apply_managed(&recover_tiles, &settings, cancelled);
                self.record_results(workspace, &results);
                let initially_failed = failed_results(&results);
                *failed += self
                    .refit_minimum_sizes(workspace, output, results, cancelled)
                    .map_or(initially_failed, |status| status.failed);
            }
            let floating: Vec<_> = self
                .workspaces
                .floating_entries()
                .filter(|(_, owner)| *owner == workspace)
                .map(|(window, _)| window.clone())
                .collect();
            for window in floating {
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                let Some(frame) = self.stranded_visible_frame(
                    &window,
                    &displays,
                    &onscreen_frames,
                    server_frames,
                ) else {
                    continue;
                };
                if self.window_frame_is_transient(&window, frame, &displays) {
                    log_event!(
                        "keep floating {:?} on workspace {}: window-server frame {:?} is transient",
                        window,
                        workspace,
                        frame
                    );
                    continue;
                }
                let target = crate::geometry::onto_displays(frame, &[], output);
                let outcome = self.backend.set_position(&window, target);
                log_event!(
                    "recover stranded floating {:?} on workspace {} from {:?} to {:?} ({:?})",
                    window,
                    workspace,
                    frame,
                    target,
                    outcome
                );
                if !matches!(
                    outcome,
                    macos::ApplyOutcome::Applied | macos::ApplyOutcome::Gone
                ) {
                    *failed += 1;
                }
            }
        }
    }

    /// The stranded off-display frame of `window`, if it is a live visible
    /// window whose center sits outside every connected display.
    ///
    /// A window in `onscreen_frames` is already proven on screen (such as a
    /// bottom-right sliver). One omitted from `onscreen_frames` because 0 px
    /// overlap any connected display after an unplug is recovered only when
    /// `server_frames` places it off every display (`!shows_on`), Accessibility
    /// still reaches it, and it is neither minimized nor hidden — leaving
    /// ordered-out windows on other Spaces or minimized alone.
    fn stranded_visible_frame(
        &mut self,
        window: &crate::PhysicalWindowId,
        displays: &[crate::Rect],
        onscreen_frames: &HashMap<u32, crate::Rect>,
        server_frames: &HashMap<u32, crate::Rect>,
    ) -> Option<crate::Rect> {
        if self.parked.contains_key(window) {
            return None;
        }
        if let Some(&frame) = onscreen_frames.get(&window.window_id) {
            return (!displays
                .iter()
                .any(|display| display.contains_center(frame)))
            .then_some(frame);
        }
        let &frame = server_frames.get(&window.window_id)?;
        if displays
            .iter()
            .any(|display| display.contains_center(frame))
            || crate::geometry::shows_on(frame, displays)
        {
            return None;
        }
        (self.backend.frame(window).is_ok() && !self.backend.confirms_set_aside(window))
            .then_some(frame)
    }

    /// Whether an off-display window-server `frame` of a visible window is a
    /// passing animation rather than a stranded window: while macOS restores a
    /// minimized window or animates Show Desktop / Exposé, WindowServer briefly
    /// reports a scaled or edge-pushed frame while Accessibility still reports
    /// the window's own frame. A window is stranded only when Accessibility
    /// agrees on its size and also places it off every display (#710).
    fn window_frame_is_transient(
        &mut self,
        window: &crate::PhysicalWindowId,
        frame: crate::Rect,
        displays: &[crate::Rect],
    ) -> bool {
        let Ok(own) = self.backend.frame(window) else {
            return false;
        };
        own.width.abs_diff(frame.width) > 2
            || own.height.abs_diff(frame.height) > 2
            || displays.iter().any(|display| display.contains_center(own))
    }

    /// Where a recovery frame is restored: itself while it shows on a connected
    /// display, otherwise moved onto the main display (its own is gone).
    pub(super) fn restore_target(&self, frame: crate::Rect) -> crate::Rect {
        let Some(outputs) = &self.displays.known else {
            return frame;
        };
        let displays: Vec<_> = outputs.frames().collect();
        crate::geometry::onto_displays(frame, &displays, outputs.main().frame)
    }

    /// Whether `record`'s recorded display is no longer connected. A record
    /// loaded from disk (`original_display == None`, e.g. after an app or
    /// updater restart) counts as gone when no connected display contains its
    /// center.
    fn original_display_gone(
        record: &super::parking::ParkRecord,
        outputs: &macos::DisplayOutputs,
    ) -> bool {
        match record.original_display.as_deref() {
            Some(id) => outputs.displays().iter().all(|display| display.id != id),
            None => outputs
                .frames()
                .all(|display| !display.contains_center(record.original)),
        }
    }

    fn recovery_target_with(
        &self,
        window: &crate::PhysicalWindowId,
        outputs: Option<&macos::DisplayOutputs>,
        fallback: impl FnOnce(&macos::DisplayOutputs) -> crate::Rect,
    ) -> Option<crate::Rect> {
        let record = self.parked.record(window)?;
        let Some(outputs) = outputs else {
            return Some(record.original);
        };
        let fallback = fallback(outputs);
        Some(if Self::original_display_gone(record, outputs) {
            crate::geometry::onto_displays(record.original, &[], fallback)
        } else {
            let displays: Vec<_> = outputs.frames().collect();
            crate::geometry::onto_displays(record.original, &displays, fallback)
        })
    }

    /// Where a parked window is restored. When the display its recovery frame
    /// was recorded on is unplugged it goes to the main display, even if
    /// another display now covers the old position (#406).
    pub(super) fn recovery_target(&self, window: &crate::PhysicalWindowId) -> Option<crate::Rect> {
        self.recovery_target_with(window, self.displays.known.as_ref(), |outputs| {
            outputs.main().frame
        })
    }

    /// Pure recovery target for a parked window entering a live workspace.
    ///
    /// When a parked float's recorded display is unplugged (or absent after
    /// restart and off every connected display), or when an oversized float's
    /// center lies outside every connected display, clamps onto its owning
    /// workspace's current display (`output_for`) without mutating `self.parked`
    /// or breaking #628 batching. Pause/quit (`restore_all`), unowned, and
    /// scratchpad recovery keep [`Self::recovery_target`] (#406).
    pub(super) fn incoming_recovery_target(
        &self,
        window: &crate::PhysicalWindowId,
        outputs: &macos::DisplayOutputs,
    ) -> Option<crate::Rect> {
        self.recovery_target_with(window, Some(outputs), |outputs| {
            self.workspaces.floating_workspace_of(window).map_or_else(
                || outputs.main().frame,
                |owner| output_for(&self.workspaces, owner, outputs),
            )
        })
    }

    /// The connected display a recovery frame is recorded on.
    pub(super) fn recovery_display(&self, frame: crate::Rect) -> Option<String> {
        let outputs = self.displays.known.as_ref()?;
        let displays: Vec<_> = outputs.frames().collect();
        let display = Self::display_for_frame(frame, &displays)?;
        outputs
            .displays()
            .iter()
            .find(|output| output.frame == display)
            .map(|output| output.id.clone())
    }
}
