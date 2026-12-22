//! Cross-display tile drag classification, live destination preview, and placement.

use super::super::super::input::PointerBounds;
use super::super::super::*;
use super::bands::{display_edge_or_row_drop, drop_direction};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) enum CrossDisplayDrop {
    /// Dock into a full-height half-width column on the destination display's
    /// left or right edge, or a full-width half-height row on a portrait display.
    DisplayEdge(Direction),
    /// Split beside a visible tile on the destination display.
    Tile {
        target: crate::PhysicalWindowId,
        direction: Direction,
    },
    /// Default workspace insertion (empty workspace or gap).
    Default,
}

pub(in crate::app) fn apply_cross_display_drop(
    engine: &mut crate::Engine,
    window: &crate::PhysicalWindowId,
    drop: &CrossDisplayDrop,
) {
    match drop {
        CrossDisplayDrop::DisplayEdge(direction) => {
            let _: bool = engine.dock_window_at_edge(window, *direction);
        }
        CrossDisplayDrop::Tile { target, direction } => {
            let _: bool = engine.move_window_relative(window, target, *direction);
        }
        CrossDisplayDrop::Default => {}
    }
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    pub(super) fn resolve_cross_display_drop(
        &self,
        window: &crate::PhysicalWindowId,
        target: WorkspaceId,
        point: (i32, i32),
        bounds: Option<PointerBounds>,
        tiles: &[NavigationTile],
        outputs: &macos::DisplayOutputs,
    ) -> CrossDisplayDrop {
        if !self.workspaces.deck(target).is_split()
            || self.workspaces.engine(target).bound_windows().is_empty()
        {
            return CrossDisplayDrop::Default;
        }
        let target_output = output_for(&self.workspaces, target, outputs);
        let target_usable = self.layout_settings(target_output).usable();
        if let Some(direction) =
            display_edge_or_row_drop(point, target_output, target_usable, bounds, outputs)
        {
            return CrossDisplayDrop::DisplayEdge(direction);
        }
        if let Some(tile) = tiles.iter().find(|tile| {
            tile.workspace == target
                && tile.window != *window
                && tile.frame.contains(point.0, point.1)
        }) {
            let direction = drop_direction(point, tile.frame).unwrap_or_else(|| {
                if self.config.layout() == crate::config::LayoutMode::Columns
                    || tile.frame.width >= tile.frame.height
                {
                    Direction::Right
                } else {
                    Direction::Down
                }
            });
            return CrossDisplayDrop::Tile {
                target: tile.window.clone(),
                direction,
            };
        }
        CrossDisplayDrop::Default
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn preview_cross_display_drop(
        &mut self,
        window: &crate::PhysicalWindowId,
        source: WorkspaceId,
        source_settings: &Settings,
        target: WorkspaceId,
        drop: &CrossDisplayDrop,
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> (usize, Option<WorkspaceId>, Option<UiDragOutline>) {
        let mut failed = 0;
        if self.workspaces.deck(source).is_split() {
            let mut source_engine = self.workspaces.engine(source).clone();
            let _ = source_engine.take_slot_with(
                window,
                self.config.layout(),
                source_settings.canvas(),
            );
            source_engine.fit_minimums(source_settings, &self.minimum_sizes);
            let source_placements = source_engine.placements(source_settings);
            failed += self.apply_gesture_preview(
                source_placements,
                source,
                source_settings,
                window,
                cancelled,
            );
        }
        let Some(target_resolved) = self
            .visible_workspaces(outputs)
            .into_iter()
            .find(|resolved| resolved.workspace == target)
        else {
            return (failed, None, None);
        };
        let target_settings = self.layout_settings(target_resolved.output);
        if !self.workspaces.deck(target).is_split() {
            let outline = UiDragOutline {
                display_id: target_resolved.display_id,
                screen: target_resolved.screen,
                frame: target_settings.single(),
            };
            return (failed, None, Some(outline));
        }
        let mode = self.config.layout();
        let anchor = match mode {
            crate::config::LayoutMode::Dwindle | crate::config::LayoutMode::Scrolling => {
                self.workspaces.last_focused_tile(target)
            }
            crate::config::LayoutMode::Columns => None,
        };
        let mut target_engine = self.workspaces.engine(target).clone();
        let slot_id = crate::SlotId(target_engine.model().next_slot_id);
        target_engine.insert_slot_with(
            crate::Slot::bound(slot_id, window.clone()),
            mode,
            target_settings.canvas(),
            anchor,
        );
        apply_cross_display_drop(&mut target_engine, window, drop);
        target_engine.fit_minimums(&target_settings, &self.minimum_sizes);
        let placements = target_engine.placements(&target_settings);
        let frame = placements
            .iter()
            .find(|placement| placement.window.as_ref() == Some(window))
            .map_or_else(|| target_settings.single(), |placement| placement.frame);
        let outline = UiDragOutline {
            display_id: target_resolved.display_id,
            screen: target_resolved.screen,
            frame,
        };
        failed +=
            self.apply_gesture_preview(placements, target, &target_settings, window, cancelled);
        (failed, Some(target), Some(outline))
    }
}
