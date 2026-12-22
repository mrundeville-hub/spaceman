//! A trackpad swipe over a strip: the columns follow the fingers, then coast on until one is
//! flush with an edge of the display, as in niri. Reduce motion leaves both alone, as it does
//! scrolling anywhere else.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::{GLIDE_FRAME, StripLayout, WorkspaceRuntime};
use crate::{
    PhysicalWindowId, SlotId, WorkspaceId,
    app::{commands::CommandOrigin, macos, *},
    motion::{MotionHistory, project_end},
};

/// How many widths of the display the strip goes for one of the trackpad.
const SWIPE_GAIN: f64 = 2.5;
/// The part of a step past which a swipe with nothing to scroll goes on to the next workspace:
/// `settings.trackpad_swipe_threshold`.
const STEP: f64 = 0.5;

/// One swipe as the fingers have it now: the main thread writes it, the worker follows it.
#[derive(Clone, Debug, Default)]
pub(crate) struct StripSwipe(Arc<Fingertips>);

#[derive(Debug, Default)]
struct Fingertips {
    /// Steps gone since they touched down, positive toward later columns (an `f32`'s bits).
    progress: AtomicU32,
    lifted: AtomicBool,
}

impl PartialEq for StripSwipe {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for StripSwipe {}

impl StripSwipe {
    pub(in crate::app) fn follow(&self, progress: f32) {
        self.0.progress.store(progress.to_bits(), Ordering::Release);
    }

    pub(in crate::app) fn lift(&self) {
        self.0.lifted.store(true, Ordering::Release);
    }

    /// Steps gone, and whether that is final.
    fn read(&self) -> (f64, bool) {
        let lifted = self.0.lifted.load(Ordering::Acquire);
        let progress = f32::from_bits(self.0.progress.load(Ordering::Acquire));
        (f64::from(progress), lifted)
    }
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// Follows `swipe` over the display at `point` until the fingers lift or newer input waits:
    /// its strip scrolls with them and the column it stops on takes focus. Pushed past an end it
    /// started from, or with nothing to scroll, it is a plain [`Self::swipe`].
    pub(in crate::app) fn scroll_strip(
        &mut self,
        swipe: &StripSwipe,
        point: (i32, i32),
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        if let Some(workspace) = self.shown_under(point, &outputs)
            && self.workspaces.deck(workspace).is_strip()
        {
            let output = output_for(&self.workspaces, workspace, &outputs);
            let strip = self.strip_layout(workspace, &self.layout_settings(output));
            if strip.slack() > 0
                && let Some(windows) = self.hold_columns(workspace, output, &strip, &outputs)
            {
                match self.drag(workspace, output, &strip, &windows, swipe) {
                    Some(column) => {
                        let origin = self.current_focus();
                        if origin.as_ref() != Some(&column)
                            && let Err(error) =
                                self.focus_tile(origin, &column, &outputs, CommandOrigin::Passive)
                        {
                            log_event!("strip: {error}");
                            // The window left behind must not pull the strip back to it.
                            self.guard_reported_focus();
                        }
                        self.persist_workspace_state_if_changed()?;
                        return Ok(self.status(0, &outputs));
                    }
                    None => {
                        self.layout_workspace(workspace, output, &AtomicBool::new(false));
                    }
                }
            }
        }
        let progress = loop {
            let (progress, lifted) = swipe.read();
            if progress.abs() >= STEP {
                break progress;
            }
            if lifted || self.backend.input_waiting() {
                return Ok(self.status(0, &outputs));
            }
            self.backend.pause(GLIDE_FRAME);
        };
        let direction = if progress > 0.0 {
            Swipe::Left
        } else {
            Swipe::Right
        };
        let fingers = self.config.swipe_fingers();
        self.swipe(direction, fingers, point, outputs, cancelled)
    }

    /// Readies every column of `strip` to move, the recovery frames of those on screen durable
    /// first. `None` when they cannot.
    fn hold_columns(
        &mut self,
        workspace: WorkspaceId,
        output: crate::Rect,
        strip: &StripLayout,
        outputs: &macos::DisplayOutputs,
    ) -> Option<HashMap<SlotId, PhysicalWindowId>> {
        if self.backend.mouse_down() {
            return None;
        }
        let model = self.workspaces.engine(workspace).model();
        let windows: HashMap<_, _> = strip
            .slots()
            .filter_map(|slot| Some((slot, model.slot(slot)?.bound_window()?.clone())))
            .collect();
        let mut plans = Vec::new();
        for window in windows.values() {
            if !self.parked.contains_key(window) {
                plans.extend(
                    self.plan_park(window, output, parking::Relocate::Keep, outputs, None)
                        .ok()?,
                );
            }
        }
        self.record_recoveries(&plans).ok()?;
        Some(windows)
    }

    /// Slides `strip` with the fingers, then on to where it stops. Returns the column to focus
    /// there, or `None` when the swipe pushed past the end it started from.
    fn drag(
        &mut self,
        workspace: WorkspaceId,
        output: crate::Rect,
        strip: &StripLayout,
        windows: &HashMap<SlotId, PhysicalWindowId>,
        swipe: &StripSwipe,
    ) -> Option<PhysicalWindowId> {
        let start = f64::from(strip.camera);
        let step = 2.0
            * self.config.trackpad_swipe_threshold().fraction()
            * SWIPE_GAIN
            * f64::from(strip.width());
        let mut history = MotionHistory::new();
        let mut camera = strip.camera;
        let progress = loop {
            let (progress, lifted) = swipe.read();
            history.push(progress * step - history.position(), self.backend.now());
            let next = strip.stretched(start + progress * step);
            if next != camera {
                let positions: Vec<_> = strip
                    .passing((camera, next), next)
                    .filter_map(|(slot, position)| Some((windows.get(&slot)?.clone(), position)))
                    .collect();
                if let Some(glider) = self.backend.glider() {
                    glider.move_to(&positions);
                }
                camera = next;
            }
            if lifted || self.backend.input_waiting() {
                break progress;
            }
            self.backend.pause(GLIDE_FRAME);
        };
        self.strip_cameras.insert(workspace, camera);
        let end = f64::from(strip.slack());
        let released = start + progress * step;
        let past = released < 0.0 || released > end;
        if past
            && progress.abs() >= STEP
            && (start <= 0.0 && progress < 0.0 || start >= end && progress > 0.0)
        {
            return None;
        }
        let velocity = if past { 0.0 } else { history.velocity() };
        let focused = self.workspaces.last_focused_tile(workspace);
        let (rest, column) = strip.rest_near(project_end(released, velocity), focused);
        log_event!(
            "strip: workspace {workspace} swiped from {} to {} of {end}",
            strip.camera,
            rest.camera
        );
        self.glide(workspace, output, &rest, velocity);
        self.strip_cameras.insert(workspace, rest.camera);
        let column = windows.get(&column)?.clone();
        self.workspaces.remember_focus(workspace, &column);
        self.layout_workspace(workspace, output, &AtomicBool::new(false));
        Some(column)
    }
}
