//! The scrolling layout on the worker (`layout = "scrolling"`): which columns the display shows,
//! scrolling to the focused one, and the keys that act on columns.
//!
//! A column out of view is parked exactly like a hidden workspace's window: its frame is recorded
//! durably first, and pausing or quitting restores it. A layout pass brings a column back into
//! view and retires that record. The camera is where the last layout pass left it, in memory only.

mod drag;
mod glide;

pub(crate) use drag::StripSwipe;
pub(super) use glide::{Glider, INPUT_WAITING, reduces_motion};

use super::*;
use crate::{
    motion::{CameraSpring, ScrollingDisplayBounds, SpringParams},
    strip::{Column, StripLayout, StripView},
};

/// Time between a glide's position writes.
const GLIDE_FRAME: Duration = Duration::from_millis(8);
/// How hard a glide pulls: it covers a column's width in about a fifth of a second.
const GLIDE_STIFFNESS: f64 = 1600.0;
/// Ends a glide within a point of its target; the layout pass writes the rest.
const GLIDE_SCALE: f64 = 0.25;

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// Where `workspace`'s columns are with its focused one in view.
    pub(super) fn strip_layout(&self, workspace: WorkspaceId, settings: &Settings) -> StripLayout {
        let engine = self.workspaces.engine(workspace);
        let columns: Vec<_> = engine
            .layout()
            .slots()
            .into_iter()
            .filter_map(|slot| {
                let window = engine.model().slot(slot)?.bound_window()?;
                Some(Column {
                    slot,
                    percent: engine.column_width(slot),
                    minimum: self.minimum_sizes.get(window).map_or(0, |size| size.0),
                })
            })
            .collect();
        let others = self
            .displays
            .known_outputs()
            .into_iter()
            .flat_map(macos::DisplayOutputs::frames);
        let view = StripView {
            usable: settings.usable(),
            single: settings.single(),
            gap: settings.spacing.inner,
            bounds: ScrollingDisplayBounds::new(settings.output, others),
        };
        StripLayout::new(
            view,
            &columns,
            self.workspaces.last_focused_tile(workspace),
            self.strip_cameras.get(&workspace).copied().unwrap_or(0),
        )
    }

    /// The columns of `workspace` scrolled out of view on `output`; none outside a strip.
    pub(super) fn hidden_columns(
        &self,
        workspace: WorkspaceId,
        output: crate::Rect,
    ) -> Vec<crate::PhysicalWindowId> {
        if !self.workspaces.deck(workspace).is_strip() {
            return Vec::new();
        }
        let model = self.workspaces.engine(workspace).model();
        self.strip_layout(workspace, &self.layout_settings(output))
            .hidden()
            .filter_map(|slot| model.slot(slot)?.bound_window().cloned())
            .collect()
    }

    /// `workspace`'s windows a switch moves: all but the columns that stay parked, scrolled out
    /// of view, whether the workspace shows or not.
    pub(super) fn switched_windows(
        &self,
        workspace: WorkspaceId,
        output: crate::Rect,
    ) -> Vec<crate::PhysicalWindowId> {
        let hidden = self.hidden_columns(workspace, output);
        let mut windows = self.workspaces.windows(workspace);
        windows.retain(|window| !(hidden.contains(window) && self.parked.contains_key(window)));
        windows
    }

    /// Whether `window` is a column of a strip on screen, whose place only the strip decides.
    pub(super) fn is_shown_column(&self, window: &crate::PhysicalWindowId) -> bool {
        self.workspaces
            .workspace_of(window)
            .filter(|workspace| self.workspaces.deck(*workspace).is_strip())
            .is_some_and(|workspace| {
                self.displays
                    .known_outputs()
                    .is_some_and(|outputs| self.is_visible(workspace, outputs))
            })
    }

    /// Parks the columns a layout pass of `workspace` left out of view. Returns how many could
    /// not be. While a mouse button is held nothing moves; the next cycle parks them.
    pub(super) fn park_hidden_columns(
        &mut self,
        workspace: WorkspaceId,
        output: crate::Rect,
    ) -> usize {
        let mut hidden = self.hidden_columns(workspace, output);
        hidden.retain(|window| !self.parked.contains_key(window));
        if hidden.is_empty() || self.backend.mouse_down() {
            return 0;
        }
        let Some(outputs) = self.displays.known_outputs().cloned() else {
            return 0;
        };
        self.order_back_to_front(&mut hidden, |window| window.window_id);
        let mut failed = 0;
        for window in hidden {
            // The app stays on this workspace, so its dialogs stay where they are.
            match self.park_window_without_dialog_capture(&window, output, &outputs) {
                macos::ApplyOutcome::Applied => {}
                macos::ApplyOutcome::Gone
                    if self.retire_confirmed_gone_window(workspace, &window) => {}
                _ => failed += 1,
            }
        }
        failed
    }

    /// Scrolls the strip on screen that holds `window` until it is in view, making it the
    /// focused column. Does nothing for any other window.
    pub(super) fn scroll_to(&mut self, window: &crate::PhysicalWindowId) {
        let Some(workspace) = self
            .workspaces
            .workspace_of(window)
            .filter(|_| self.is_shown_column(window))
        else {
            return;
        };
        let Some(output) = self
            .displays
            .known_outputs()
            .map(|outputs| output_for(&self.workspaces, workspace, outputs))
        else {
            return;
        };
        self.workspaces.remember_focus(workspace, window);
        let target = self.strip_layout(workspace, &self.layout_settings(output));
        if self.strip_cameras.get(&workspace) != Some(&target.camera) {
            if !self.backend.reduces_motion() {
                self.glide(workspace, output, &target, 0.0);
            }
            self.layout_workspace(workspace, output, &AtomicBool::new(false));
        }
    }

    /// Slides `workspace`'s columns from where the camera is, moving at `velocity` points a
    /// second, to where `target` rests, parking the ones that leave. The layout pass that follows writes the exact frames, so a glide
    /// that cannot run, or is cut short by newer input, only looks different.
    // ponytail: a column that was never on screen slides in at the size it had and is sized at
    // the end; size it before the glide if that shows.
    fn glide(
        &mut self,
        workspace: WorkspaceId,
        output: crate::Rect,
        target: &StripLayout,
        velocity: f64,
    ) {
        let (Some(from), Some(outputs)) = (
            self.strip_cameras.get(&workspace).copied(),
            self.displays.known_outputs().cloned(),
        ) else {
            return;
        };
        if from == target.camera || self.backend.mouse_down() || self.backend.glider().is_none() {
            return;
        }
        let model = self.workspaces.engine(workspace).model();
        let windows: HashMap<_, _> = target
            .passing((from, target.camera), from)
            .filter_map(|(slot, _)| Some((slot, model.slot(slot)?.bound_window()?.clone())))
            .collect();
        // Recovery frames are durable before anything nears the edge.
        let mut parks = Vec::new();
        for window in target.hidden().filter_map(|slot| windows.get(&slot)) {
            match self.plan_park(window, output, parking::Relocate::Keep, &outputs, None) {
                Ok(Some(plan)) => parks.push(plan),
                Ok(None) => {}
                Err(_) => return,
            }
        }
        if self.record_recoveries(&parks).is_err() {
            return;
        }
        let spring = CameraSpring::with_state(
            SpringParams {
                stiffness: GLIDE_STIFFNESS,
                ..SpringParams::default()
            },
            f64::from(from),
            velocity,
            f64::from(target.camera),
            self.backend.now(),
        );
        while let now = self.backend.now()
            && !spring.is_settled(now, GLIDE_SCALE)
            && !self.backend.input_waiting()
            && let Some(glider) = self.backend.glider()
        {
            let camera = spring.position(now).round() as i32;
            let positions: Vec<_> = target
                .passing((from, target.camera), camera)
                .filter_map(|(slot, position)| Some((windows.get(&slot)?.clone(), position)))
                .collect();
            glider.move_to(&positions);
            self.backend.pause(GLIDE_FRAME);
        }
        if let Some(glider) = self.backend.glider() {
            glider.finish();
        }
        for plan in parks {
            // One that will not park is put back, and the next cycle tries again.
            let _: macos::ApplyOutcome = self.write_park(plan);
        }
    }

    /// The column beside `window` toward `direction`; none past either end of the strip.
    pub(super) fn neighbor_column(
        &self,
        workspace: WorkspaceId,
        window: &crate::PhysicalWindowId,
        direction: Direction,
    ) -> Option<crate::PhysicalWindowId> {
        let columns = self.workspaces.engine(workspace).bound_windows();
        let index = columns.iter().position(|column| column == window)?;
        let next = match direction {
            Direction::Left => index.checked_sub(1)?,
            Direction::Right => index + 1,
            Direction::Up | Direction::Down => return None,
        };
        columns.get(next).cloned()
    }

    /// Where a trackpad swipe on `workspace`'s strip goes: one column on. `None` past either
    /// end, where the swipe goes on to the next workspace.
    pub(super) fn swiped_column(
        &self,
        workspace: WorkspaceId,
        swipe: Swipe,
    ) -> Option<crate::PhysicalWindowId> {
        if !self.workspaces.deck(workspace).is_strip() {
            return None;
        }
        let focused = self.workspaces.preferred_focus(workspace)?;
        let direction = match swipe {
            Swipe::Left => Direction::Right,
            Swipe::Right => Direction::Left,
        };
        self.neighbor_column(workspace, &focused, direction)
    }

    /// Runs `edit`, a change of column widths (`resize`, `balance`), when the focused window is
    /// a column of a strip on screen; `None` when it is not. A lone column has no width of its
    /// own to change: it follows the lone-window settings.
    pub(super) fn edit_columns(
        &mut self,
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
        edit: impl FnOnce(&mut crate::Engine, crate::SlotId, &Settings),
    ) -> Option<Result<CycleStatus, WorkerError>> {
        let window = self
            .current_focus()
            .filter(|window| self.is_shown_column(window))?;
        let workspace = self.workspaces.workspace_of(&window)?;
        let settings = self.layout_settings(output_for(&self.workspaces, workspace, outputs));
        let engine = self.workspaces.engine_mut(workspace);
        let slot = engine.slot_for_window(&window)?;
        if engine.bound_windows().len() > 1 {
            edit(engine, slot, &settings);
        }
        self.workspaces.remember_focus(workspace, &window);
        Some(self.relayout_persist(workspace, outputs, cancelled))
    }

    /// Before `window` leaves its workspace: when it is a strip's focused column, the one
    /// beside it is next, so the strip and focus stay where they are.
    pub(super) fn pass_column_focus(&mut self, window: &crate::PhysicalWindowId) {
        let Some(workspace) = self.workspaces.workspace_of(window) else {
            return;
        };
        if self.workspaces.deck(workspace).is_strip()
            && self.workspaces.preferred_focus(workspace).as_ref() == Some(window)
            && let Some(next) = self
                .neighbor_column(workspace, window, Direction::Right)
                .or_else(|| self.neighbor_column(workspace, window, Direction::Left))
        {
            self.workspaces.remember_focus(workspace, &next);
        }
    }

    /// Reports the columns of the strip on `workspace` that an Accessibility snapshot leaves out
    /// because their center is off every display: parked, or cut by the display's edge. Only
    /// windows the window server shows on this desktop count, so closing or minimizing one, or
    /// leaving for another desktop, still releases its slot.
    pub(super) fn observe_hidden_columns(
        &self,
        workspace: WorkspaceId,
        observation: &mut crate::NativeObservation,
        onscreen_frames: Option<&HashMap<u32, crate::Rect>>,
    ) {
        let Some(frames) = onscreen_frames.filter(|_| self.workspaces.deck(workspace).is_strip())
        else {
            return;
        };
        let screens = self
            .displays
            .known_outputs()
            .map(macos::DisplayOutputs::screens)
            .unwrap_or_default();
        for window in self.workspaces.engine(workspace).bound_windows() {
            let Some(&frame) = frames.get(&window.window_id) else {
                continue;
            };
            if screens.iter().any(|screen| screen.contains_center(frame)) {
                continue;
            }
            for application in &mut observation.applications {
                if let crate::AppObservation::Complete { app, windows, .. } = application
                    && app.id == window.app
                    && !windows.iter().any(|observed| observed.id == window)
                {
                    windows.push(crate::ObservedWindow {
                        id: window.clone(),
                        frame,
                        resizable: true,
                        title: None,
                        document: None,
                    });
                }
            }
        }
    }
}
