mod bands;
mod cross_display;

use super::super::input::PointerBounds;
use super::super::*;
use super::gesture::{GestureOverlay, OverlayKind, ShownDrop, TargetSnapshot};
#[cfg(test)]
pub(in crate::app) use bands::{DISPLAY_EDGE_DROP_BAND, display_edge_bands, display_row_bands};
use bands::{display_edge_or_row_drop, drop_direction};
pub(in crate::app) use cross_display::{CrossDisplayDrop, apply_cross_display_drop};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) enum DropTarget {
    /// Dock into a full-height half-width column on the display's left or right
    /// edge, or a full-width half-height row on a portrait display's top or bottom.
    DisplayEdge(Direction),
    /// Swap with or nest beside another tile on the same workspace.
    LocalTile {
        target: crate::PhysicalWindowId,
        direction: Option<Direction>,
    },
    /// Move to another display's active workspace.
    OtherWorkspace {
        workspace: WorkspaceId,
        drop: CrossDisplayDrop,
    },
    /// The drag started in Fullscreen Layout; toggling Split mid-drag must not
    /// turn its release into an accidental drop.
    IgnoredFullscreen,
    /// Return to the pre-drag layout without editing it.
    None,
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    #[cfg(test)]
    pub(in crate::app) fn drop_window(
        &mut self,
        window: crate::PhysicalWindowId,
        point: (i32, i32),
        preview: bool,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        self.drop_window_tracked(window, point, None, None, preview, outputs, cancelled)
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn drop_window_tracked(
        &mut self,
        window: crate::PhysicalWindowId,
        point: (i32, i32),
        bounds: Option<PointerBounds>,
        pressed_at: Option<Instant>,
        preview: bool,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        let Some(source) = self.workspaces.workspace_of(&window) else {
            let _ = self.take_and_restore_superseded_gesture(None, preview, &outputs, cancelled);
            if !preview
                && let Some(moved) =
                    self.drop_floating_window(window.clone(), outputs.clone(), cancelled)
            {
                return moved;
            }
            return self.cycle(outputs, cancelled);
        };
        if !self.is_visible(source, &outputs)
            || !self
                .scope
                .manages_selector(self.workspaces.assignment(source))
            || self.parked.contains_key(&window)
        {
            let failed =
                self.take_and_restore_superseded_gesture(None, preview, &outputs, cancelled);
            return Ok(self.status(failed, &outputs));
        }
        let source_output = output_for(&self.workspaces, source, &outputs);
        let gesture_started_fullscreen = matches!(
            self.gesture.as_ref(),
            Some(GestureOverlay {
                window: dragged,
                workspace,
                kind: OverlayKind::Drag {
                    started_in_fullscreen: true,
                    ..
                },
            }) if *dragged == window && *workspace == source
        );
        // Fullscreen Layout left after the button went down, possibly before
        // the worker saw any preview of this drag (#619).
        let left_fullscreen_after_press = pressed_at
            .zip(self.fullscreen_left_at.get(&source))
            .is_some_and(|(pressed, left)| pressed <= *left);
        let source_has_split = self.workspaces.deck(source).is_split();
        let started_in_fullscreen =
            !source_has_split || gesture_started_fullscreen || left_fullscreen_after_press;
        let crosses_displays = !source_has_split
            && self
                .shown_at(point, &outputs)
                .is_some_and(|target| target != source);
        if (!source_has_split && !crosses_displays) || (source_has_split && started_in_fullscreen) {
            // Same-display Fullscreen Layout and strips preview no drop, and leaving
            // Fullscreen mid-drag never commits an accidental drop (#392, #619).
            let (merged_bounds, mut failed) = self
                .take_fullscreen_drag_state(&window, source, bounds, preview, &outputs, cancelled);
            if preview {
                self.gesture = Some(GestureOverlay {
                    window,
                    workspace: source,
                    kind: OverlayKind::Drag {
                        layout: self.workspaces.engine(source).layout().clone(),
                        pointer_bounds: merged_bounds,
                        shown: Some((point, DropTarget::IgnoredFullscreen)),
                        target_snapshot: None,
                        previewed_target: None,
                        drop_outline: None,
                        started_in_fullscreen: true,
                    },
                });
                return Ok(self.status(failed, &outputs));
            }
            self.forget_readback(source, &window);
            if self.workspaces.deck(source).is_strip()
                && let Some(column) = self.navigation_tiles(&outputs).iter().find(|tile| {
                    tile.workspace == source
                        && tile.window != window
                        && tile.frame.contains(point.0, point.1)
                })
            {
                // Dropped on another column, it changes places with it.
                self.workspaces
                    .engine_mut(source)
                    .swap_windows(&window, &column.window);
            }
            // A tile let go a point or two from its frame is still inside the
            // write tolerance, so restore it exactly (#613).
            self.exact_spacing_workspaces.insert(source);
            let layout = self.layout_workspace(source, source_output, cancelled);
            failed += layout.failed;
            return Ok(self.status(failed, &outputs));
        }
        self.forget_readback(source, &window);
        if let Some(left) = self.moved_mid_drag(&window, source, point, bounds) {
            return self.settle_moved_mid_drag(&window, left, source, preview, &outputs, cancelled);
        }

        let (
            pre_drag_layout,
            effective_bounds,
            shown,
            target_snapshot,
            prev_target,
            mut restored_failed,
        ) = self.drag_overlay(&window, source, bounds, preview, &outputs, cancelled);
        let source_settings = self.layout_settings(source_output);
        // Released where the last preview was shown, with the pointer nowhere
        // new since, the drop is what that preview showed, even if settings
        // changed in between (#390). A destination workspace that stopped
        // being shown on the display under the pointer while the button was
        // held no longer stands, whether it was hidden (#550), moved to
        // another display (#605), or changed deck/layout/tile bindings.
        let shown = shown.filter(|(at, target)| {
            *at == point
                && match target {
                    DropTarget::OtherWorkspace { workspace, drop } => {
                        self.shown_at(point, &outputs) == Some(*workspace)
                            && target_snapshot.as_ref().is_some_and(
                                |(snap_ws, snap_deck, snap_layout)| {
                                    *snap_ws == *workspace
                                        && *snap_deck == self.workspaces.deck(*workspace)
                                        && snap_layout
                                            == self.workspaces.engine(*workspace).layout()
                                },
                            )
                            && match drop {
                                CrossDisplayDrop::Tile { target, .. } => self
                                    .workspaces
                                    .engine(*workspace)
                                    .slot_for_window(target)
                                    .is_some(),
                                CrossDisplayDrop::DisplayEdge(_) | CrossDisplayDrop::Default => {
                                    true
                                }
                            }
                    }
                    DropTarget::IgnoredFullscreen => false,
                    _ => source_has_split,
                }
        });
        let target = match shown {
            Some((_, target)) => target,
            None => self.resolve_drop_target(
                &window,
                source,
                point,
                source_output,
                source_settings.usable(),
                effective_bounds,
                &outputs,
            ),
        };
        let next_other_workspace = match &target {
            DropTarget::OtherWorkspace { workspace, .. } => Some(*workspace),
            _ => None,
        };
        if let Some(prev) = prev_target.filter(|&prev| prev != source) {
            let switched_away = next_other_workspace != Some(prev)
                || (preview && !self.workspaces.deck(prev).is_split());
            if switched_away {
                restored_failed +=
                    self.restore_previewed_workspace(prev, &window, preview, &outputs, cancelled);
            }
        }

        match target {
            DropTarget::OtherWorkspace {
                workspace: target_ws,
                drop,
            } => {
                if preview {
                    let target_snapshot = Some((
                        target_ws,
                        self.workspaces.deck(target_ws),
                        self.workspaces.engine(target_ws).layout().clone(),
                    ));
                    let (preview_failed, previewed_target, drop_outline) = self
                        .preview_cross_display_drop(
                            &window,
                            source,
                            &source_settings,
                            target_ws,
                            &drop,
                            &outputs,
                            cancelled,
                        );
                    self.gesture = Some(GestureOverlay {
                        window,
                        workspace: source,
                        kind: OverlayKind::Drag {
                            layout: pre_drag_layout,
                            pointer_bounds: effective_bounds,
                            shown: Some((
                                point,
                                DropTarget::OtherWorkspace {
                                    workspace: target_ws,
                                    drop,
                                },
                            )),
                            target_snapshot,
                            previewed_target,
                            drop_outline,
                            started_in_fullscreen,
                        },
                    });
                    return Ok(self.status(restored_failed + preview_failed, &outputs));
                }
                let mut status =
                    self.move_window_with_drop(window, target_ws, Some(drop), outputs, cancelled)?;
                status.failed += restored_failed;
                Ok(status)
            }
            DropTarget::DisplayEdge(direction) => {
                let mut candidate = pre_drag_layout.clone();
                let changed = self
                    .workspaces
                    .engine(source)
                    .slot_for_window(&window)
                    .is_some_and(|slot| candidate.create_implicit_split(slot, direction));
                self.finish_local_drop(
                    source,
                    &window,
                    pre_drag_layout,
                    effective_bounds,
                    (point, DropTarget::DisplayEdge(direction)),
                    started_in_fullscreen,
                    changed.then_some(candidate),
                    preview,
                    restored_failed,
                    source_output,
                    &source_settings,
                    &outputs,
                    cancelled,
                )
            }
            DropTarget::LocalTile {
                target: tile_target,
                direction,
            } => {
                let mut candidate = pre_drag_layout.clone();
                let engine = self.workspaces.engine(source);
                let changed = match (
                    engine.slot_for_window(&window),
                    engine.slot_for_window(&tile_target),
                ) {
                    (Some(moved), Some(target_slot)) => match direction {
                        Some(direction) => candidate.move_relative(moved, target_slot, direction),
                        None => candidate.swap(moved, target_slot),
                    },
                    _ => false,
                };
                self.finish_local_drop(
                    source,
                    &window,
                    pre_drag_layout,
                    effective_bounds,
                    (
                        point,
                        DropTarget::LocalTile {
                            target: tile_target,
                            direction,
                        },
                    ),
                    started_in_fullscreen,
                    changed.then_some(candidate),
                    preview,
                    restored_failed,
                    source_output,
                    &source_settings,
                    &outputs,
                    cancelled,
                )
            }
            DropTarget::None | DropTarget::IgnoredFullscreen => self.finish_local_drop(
                source,
                &window,
                pre_drag_layout,
                effective_bounds,
                (point, DropTarget::None),
                started_in_fullscreen,
                None,
                preview,
                restored_failed,
                source_output,
                &source_settings,
                &outputs,
                cancelled,
            ),
        }
    }

    fn take_fullscreen_drag_state(
        &mut self,
        window: &crate::PhysicalWindowId,
        source: WorkspaceId,
        bounds: Option<PointerBounds>,
        preview: bool,
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> (Option<PointerBounds>, usize) {
        match self.gesture.take() {
            Some(GestureOverlay {
                window: dragged,
                workspace,
                kind:
                    OverlayKind::Drag {
                        mut pointer_bounds,
                        previewed_target,
                        ..
                    },
            }) if dragged == *window && workspace == source => {
                if let Some(bounds) = bounds {
                    match &mut pointer_bounds {
                        Some(existing) => existing.merge(bounds),
                        None => pointer_bounds = Some(bounds),
                    }
                }
                let failed = previewed_target
                    .filter(|&prev| prev != source)
                    .map_or(0, |prev| {
                        self.restore_previewed_workspace(prev, window, preview, outputs, cancelled)
                    });
                (pointer_bounds, failed)
            }
            Some(other) => (
                bounds,
                self.restore_superseded_overlay(
                    other,
                    (!preview).then_some(source),
                    preview,
                    outputs,
                    cancelled,
                ),
            ),
            None => (bounds, 0),
        }
    }

    /// The workspace the dragged window was previewed on, when a command moved
    /// it to `source` while the button was held and the pointer has gone
    /// nowhere new since that preview. Its old target belongs to the workspace
    /// it left, so it must not be classified afresh into a move back (#528).
    fn moved_mid_drag(
        &self,
        window: &crate::PhysicalWindowId,
        source: WorkspaceId,
        point: (i32, i32),
        bounds: Option<PointerBounds>,
    ) -> Option<WorkspaceId> {
        let GestureOverlay {
            window: dragged,
            workspace,
            kind:
                OverlayKind::Drag {
                    pointer_bounds,
                    shown: Some((at, _)),
                    ..
                },
        } = self.gesture.as_ref()?
        else {
            return None;
        };
        let mut merged = *pointer_bounds;
        if let Some(bounds) = bounds {
            match &mut merged {
                Some(existing) => existing.merge(bounds),
                None => merged = Some(bounds),
            }
        }
        (dragged == window && *workspace != source && *at == point && merged == *pointer_bounds)
            .then_some(*workspace)
    }

    /// Keep the command's move: a preview waits, and the release lays out the
    /// workspace the window left and the one it joined.
    fn settle_moved_mid_drag(
        &mut self,
        window: &crate::PhysicalWindowId,
        left: WorkspaceId,
        source: WorkspaceId,
        preview: bool,
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        if preview {
            let mut failed = 0;
            let stale_target = match &mut self.gesture {
                Some(GestureOverlay {
                    kind:
                        OverlayKind::Drag {
                            previewed_target,
                            drop_outline,
                            ..
                        },
                    ..
                }) => {
                    *drop_outline = None;
                    previewed_target
                        .take()
                        .filter(|&prev| prev != left && prev != source)
                }
                _ => None,
            };
            if let Some(prev) = stale_target {
                failed += self.restore_previewed_workspace(prev, window, true, outputs, cancelled);
            }
            return Ok(self.status(failed, outputs));
        }
        let prev_target = match self.gesture.take() {
            Some(GestureOverlay {
                kind: OverlayKind::Drag {
                    previewed_target, ..
                },
                ..
            }) => previewed_target.filter(|&prev| prev != left && prev != source),
            _ => None,
        };
        let mut failed = 0;
        if let Some(prev) = prev_target {
            failed += self.restore_previewed_workspace(prev, window, false, outputs, cancelled);
        }
        if self.is_visible(left, outputs) {
            let output = output_for(&self.workspaces, left, outputs);
            failed += self.layout_workspace(left, output, cancelled).failed;
        }
        let output = output_for(&self.workspaces, source, outputs);
        failed += self.layout_workspace(source, output, cancelled).failed;
        self.persist_workspace_state_if_changed()?;
        Ok(self.status(failed, outputs))
    }

    /// The drag's layout at its start, the pointer's extent so far, the target
    /// its last preview showed, and any destination workspace whose siblings
    /// were previewed. A drag of another window starts over, and so does one
    /// whose workspace layout an earlier command already edited (#524).
    #[allow(clippy::type_complexity)]
    fn drag_overlay(
        &mut self,
        window: &crate::PhysicalWindowId,
        source: WorkspaceId,
        bounds: Option<PointerBounds>,
        preview: bool,
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> (
        crate::layout_tree::LayoutTree,
        Option<PointerBounds>,
        Option<ShownDrop>,
        Option<TargetSnapshot>,
        Option<WorkspaceId>,
        usize,
    ) {
        match self.gesture.take() {
            Some(GestureOverlay {
                window: dragged,
                workspace,
                kind:
                    OverlayKind::Drag {
                        layout,
                        mut pointer_bounds,
                        shown,
                        target_snapshot,
                        previewed_target,
                        ..
                    },
            }) if dragged == *window && workspace == source => {
                let shown_with = pointer_bounds;
                if let Some(bounds) = bounds {
                    match &mut pointer_bounds {
                        Some(existing) => existing.merge(bounds),
                        None => pointer_bounds = Some(bounds),
                    }
                }
                // A pointer that has been somewhere new since that preview (out of
                // an edge band and back while the worker was busy) may have armed a
                // different target, so the shown one no longer stands (#495).
                let shown = shown.filter(|_| pointer_bounds == shown_with);
                let current = self.workspaces.engine(source).layout();
                if *current != layout {
                    return (
                        current.clone(),
                        pointer_bounds,
                        None,
                        None,
                        previewed_target,
                        0,
                    );
                }
                (
                    layout,
                    pointer_bounds,
                    shown,
                    target_snapshot,
                    previewed_target,
                    0,
                )
            }
            Some(other) => {
                let failed = self.restore_superseded_overlay(
                    other,
                    Some(source),
                    preview,
                    outputs,
                    cancelled,
                );
                (
                    self.workspaces.engine(source).layout().clone(),
                    bounds,
                    None,
                    None,
                    None,
                    failed,
                )
            }
            None => (
                self.workspaces.engine(source).layout().clone(),
                bounds,
                None,
                None,
                None,
                0,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_drop_target(
        &self,
        window: &crate::PhysicalWindowId,
        source: WorkspaceId,
        point: (i32, i32),
        source_output: crate::Rect,
        usable: crate::Rect,
        bounds: Option<PointerBounds>,
        outputs: &macos::DisplayOutputs,
    ) -> DropTarget {
        let source_has_split = self.workspaces.deck(source).is_split();
        if source_has_split
            && let Some(direction) =
                display_edge_or_row_drop(point, source_output, usable, bounds, outputs)
        {
            return DropTarget::DisplayEdge(direction);
        }
        let tiles = self.navigation_tiles(outputs);
        if source_has_split
            && let Some(tile) = tiles.iter().find(|tile| {
                tile.workspace == source
                    && tile.window != *window
                    && tile.frame.contains(point.0, point.1)
            })
        {
            return DropTarget::LocalTile {
                direction: drop_direction(point, tile.frame),
                target: tile.window.clone(),
            };
        }
        let other = self
            .shown_at(point, outputs)
            .filter(|&ws| ws != source)
            .or_else(|| {
                tiles
                    .iter()
                    .find(|tile| {
                        tile.workspace != source
                            && tile.window != *window
                            && self
                                .scope
                                .manages_selector(self.workspaces.assignment(tile.workspace))
                            && tile.frame.contains(point.0, point.1)
                    })
                    .map(|tile| tile.workspace)
            });
        if let Some(target) = other {
            let drop =
                self.resolve_cross_display_drop(window, target, point, bounds, &tiles, outputs);
            return DropTarget::OtherWorkspace {
                workspace: target,
                drop,
            };
        }
        DropTarget::None
    }

    /// The managed workspace shown on the display under `point`, if any.
    pub(in crate::app) fn shown_at(
        &self,
        point: (i32, i32),
        outputs: &macos::DisplayOutputs,
    ) -> Option<WorkspaceId> {
        let display = outputs.display_at(point)?;
        self.visible_workspaces(outputs)
            .into_iter()
            .find(|resolved| {
                resolved.display_id == display.id && self.scope.manages_selector(&resolved.selector)
            })
            .map(|resolved| resolved.workspace)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_local_drop(
        &mut self,
        source: WorkspaceId,
        window: &crate::PhysicalWindowId,
        pre_drag_layout: crate::layout_tree::LayoutTree,
        effective_bounds: Option<PointerBounds>,
        shown: ShownDrop,
        started_in_fullscreen: bool,
        candidate: Option<crate::layout_tree::LayoutTree>,
        preview: bool,
        restored_failed: usize,
        source_output: crate::Rect,
        source_settings: &Settings,
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        if preview {
            let (failed, drop_outline) = match candidate {
                Some(candidate) => {
                    let placements = self.workspaces.engine(source).placements_for_tree(
                        &candidate,
                        source_settings,
                        &self.minimum_sizes,
                    );
                    let outline = self
                        .visible_workspaces(outputs)
                        .into_iter()
                        .find(|resolved| resolved.workspace == source)
                        .zip(
                            placements
                                .iter()
                                .find(|placement| placement.window.as_ref() == Some(window))
                                .map(|placement| placement.frame),
                        )
                        .map(|(resolved, frame)| UiDragOutline {
                            display_id: resolved.display_id,
                            screen: resolved.screen,
                            frame,
                        });
                    let failed = self.apply_gesture_preview(
                        placements,
                        source,
                        source_settings,
                        window,
                        cancelled,
                    );
                    (failed, outline)
                }
                None => (
                    self.preview_saved_layout(source, source_settings, window, cancelled),
                    None,
                ),
            };
            self.gesture = Some(GestureOverlay {
                window: window.clone(),
                workspace: source,
                kind: OverlayKind::Drag {
                    layout: pre_drag_layout,
                    pointer_bounds: effective_bounds,
                    shown: Some(shown),
                    target_snapshot: None,
                    previewed_target: None,
                    drop_outline,
                    started_in_fullscreen,
                },
            });
            return Ok(self.status(restored_failed + failed, outputs));
        }
        if let Some(candidate) = candidate {
            self.workspaces
                .engine_mut(source)
                .commit_layout_tree(candidate);
            self.space_transition
                .departed_layouts
                .forget_active_return(source);
        }
        self.note_tab_selected_mid_drag(source, window);
        let layout = self.layout_workspace(source, source_output, cancelled);
        self.persist_workspace_state_if_changed()?;
        Ok(self.status(restored_failed + layout.failed, outputs))
    }

    /// A native tab selected while the button was held: the incoming tab is
    /// where the drag left the group, and no cycle ran to see the outgoing one
    /// there. Remember that frame as the dragged tile's last observed one, so
    /// the next cycle hands the incoming tab the tile and its committed size
    /// instead of a new equal split (#750).
    fn note_tab_selected_mid_drag(
        &mut self,
        workspace: WorkspaceId,
        dragged: &crate::PhysicalWindowId,
    ) {
        let Some(incoming) = self.backend.focused_window().filter(|focused| {
            focused.app == dragged.app
                && focused != dragged
                && self.workspaces.workspace_of_any(focused).is_none()
        }) else {
            return;
        };
        let Some(frame) = self.backend.window_server_frame(&incoming) else {
            return;
        };
        let engine = self.workspaces.engine_mut(workspace);
        if let Some(slot) = engine.slot_for_window(dragged) {
            engine.record_observed_frame(slot, frame);
        }
    }

    /// Show the siblings where the saved layout puts them, a minimum-size fit
    /// and any resize of it included (#388).
    pub(in crate::app) fn preview_saved_layout(
        &mut self,
        workspace: WorkspaceId,
        settings: &Settings,
        dragged: &crate::PhysicalWindowId,
        cancelled: &AtomicBool,
    ) -> usize {
        let placements = self.workspaces.engine(workspace).placements(settings);
        self.apply_gesture_preview(placements, workspace, settings, dragged, cancelled)
    }
}
