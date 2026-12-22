//! Moving windows many times a second while a strip scrolls, for the worker's `glide`.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::super::macos;

/// Input arrived while the worker was busy: a glide in flight ends at once so it is not kept
/// waiting. Lowered when the worker takes its next command.
pub(in crate::app) static INPUT_WAITING: AtomicBool = AtomicBool::new(false);

/// How long the layout pass after a glide waits for its last writes to land.
const LAST_WRITES: Duration = Duration::from_millis(100);

pub(in crate::app) trait Glider {
    /// Sends windows to these corners without waiting for their apps; a corner an app has not
    /// taken by the next call is skipped.
    fn move_to(&mut self, positions: &[(crate::PhysicalWindowId, macos::Point)]);
    /// The motion is over: waits briefly for its last writes.
    fn finish(&mut self);
}

/// The system's Reduce motion setting.
pub(in crate::app) fn reduces_motion() -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

impl Glider for macos::InteractivePresenter {
    fn move_to(&mut self, positions: &[(crate::PhysicalWindowId, macos::Point)]) {
        let windows: Vec<_> = positions.iter().map(|(window, _)| window.clone()).collect();
        self.begin_session(&windows);
        self.submit_positions(positions);
    }

    fn finish(&mut self) {
        self.wait_idle(LAST_WRITES);
        self.end_session();
    }
}
