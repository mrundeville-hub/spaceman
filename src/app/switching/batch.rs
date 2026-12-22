//! A switch's parks and restores as batches (#628): one window-server read
//! and one `parked-windows.json` write for each side of the switch, instead
//! of one of each per window.
//!
//! The recovery invariants hold for the whole batch: every outgoing window's
//! recovery frame is durable before the first one moves off screen, and an
//! incoming window's record is retired only once the window server shows it
//! back and its removal is durable.

use super::super::parking::{ParkPlan, ParkRecord, Relocate};
use super::*;

/// Why a batch stopped before its last window.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) enum BatchStop {
    Cancelled,
    /// This window's park or restore could not be written.
    Window(crate::PhysicalWindowId, macos::ApplyOutcome),
}

/// What a batch did. `done` are the windows a rollback must undo, `gone` the
/// ones that closed meanwhile, `unreachable` the parked windows a restore
/// skipped because Accessibility cannot reach them while the window server
/// still lists them (#844). Only floats get past the switch's layout that
/// way; a tile among them still blocks it.
#[derive(Debug, Default)]
pub(in crate::app) struct Batch {
    pub(in crate::app) done: Vec<crate::PhysicalWindowId>,
    pub(in crate::app) gone: Vec<crate::PhysicalWindowId>,
    pub(in crate::app) unreachable: Vec<crate::PhysicalWindowId>,
    pub(in crate::app) stopped: Option<BatchStop>,
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// Write every parked incoming window's recovery frame, then confirm them
    /// all against one window-server read and retire the confirmed records in
    /// one persist. Unconfirmed windows keep their records for the reveal wait.
    /// `done` lists every window whose restore was attempted, except those in
    /// `gone` or `unreachable`: a parked window Accessibility reports gone while the
    /// window server still lists it keeps its recovery frame (#328) and is not
    /// a reason to stop (#844). A float then no longer blocks its workspace and
    /// restores once it is reachable; a tile still fails the switch's layout.
    pub(in crate::app) fn restore_incoming(
        &mut self,
        incoming: &[crate::PhysicalWindowId],
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Batch {
        let mut batch = Batch::default();
        let mut removed = Vec::new();
        for window in incoming {
            if cancelled.load(Ordering::Acquire) {
                batch.stopped = Some(BatchStop::Cancelled);
                break;
            }
            let Some(record) = self.parked.record(window).cloned() else {
                continue;
            };
            let (outcome, refuted) = match self.incoming_recovery_target(window, outputs) {
                Some(target) => self.write_recovery_frame_noting_refuted(window, target),
                None => (macos::ApplyOutcome::Applied, false),
            };
            if !self.parked.contains_key(window) {
                removed.push((window.clone(), record));
            }
            if refuted && self.parked.contains_key(window) {
                log_event!(
                    "switch: skipping {:?}; Accessibility cannot reach it, recovery kept",
                    window
                );
                batch.unreachable.push(window.clone());
                continue;
            }
            match outcome {
                macos::ApplyOutcome::Applied => batch.done.push(window.clone()),
                macos::ApplyOutcome::Gone => batch.gone.push(window.clone()),
                outcome => {
                    batch.done.push(window.clone());
                    batch.stopped = Some(BatchStop::Window(window.clone(), outcome));
                    break;
                }
            }
        }
        if batch.stopped.is_none() {
            removed.extend(self.confirm_restored(&batch.done, outputs));
        }
        self.persist_removals_or_rollback(removed);
        batch
    }

    /// Retire the records of `windows` the window server shows at their
    /// recovery frames, from one snapshot; returns them for one persist.
    fn confirm_restored(
        &mut self,
        windows: &[crate::PhysicalWindowId],
        outputs: &macos::DisplayOutputs,
    ) -> Vec<(crate::PhysicalWindowId, ParkRecord)> {
        let pending: Vec<_> = windows
            .iter()
            .filter(|window| self.parked.contains_key(window))
            .cloned()
            .collect();
        if pending.is_empty() {
            return Vec::new();
        }
        let frames = self.backend.window_server_frames_of(&pending);
        self.confirm_restored_from_frames(&pending, frames.as_ref(), outputs, true)
    }

    /// Park `outgoing` (back to front) for a switch: read every window, make
    /// all their recovery frames durable in one persist, and only then move
    /// them off screen. `done` lists the windows parked (or already off
    /// screen); a stop leaves no record behind for a window it did not move.
    pub(in crate::app) fn park_outgoing(
        &mut self,
        outgoing: &[crate::PhysicalWindowId],
        output: crate::Rect,
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Batch {
        let mut batch = Batch::default();
        let server_frames = self.backend.window_server_frames_of(outgoing);
        let mut plans = Vec::new();
        for window in outgoing {
            if cancelled.load(Ordering::Acquire) {
                batch.stopped = Some(BatchStop::Cancelled);
                return batch;
            }
            match self.plan_park(
                window,
                output,
                Relocate::Keep,
                outputs,
                server_frames.as_ref(),
            ) {
                Ok(Some(plan)) => plans.push(plan),
                Ok(None) => batch.done.push(window.clone()),
                Err(macos::ApplyOutcome::Gone) => batch.gone.push(window.clone()),
                Err(outcome) => {
                    batch.stopped = Some(BatchStop::Window(window.clone(), outcome));
                    return batch;
                }
            }
        }
        if let Err(window) = self.record_recoveries(&plans) {
            batch.stopped = Some(BatchStop::Window(window, macos::ApplyOutcome::Unavailable));
            return batch;
        }
        let mut plans = plans.into_iter();
        while let Some(plan) = plans.next() {
            if cancelled.load(Ordering::Acquire) {
                batch.stopped = Some(BatchStop::Cancelled);
                self.discard_unmoved(std::iter::once(plan).chain(plans));
                return batch;
            }
            let window = plan.window.clone();
            match self.write_park(plan) {
                macos::ApplyOutcome::Applied => batch.done.push(window),
                macos::ApplyOutcome::Gone => batch.gone.push(window),
                outcome => {
                    batch.stopped = Some(BatchStop::Window(window, outcome));
                    self.discard_unmoved(plans);
                    return batch;
                }
            }
        }
        batch
    }

    /// Record every plan's recovery frame and persist them in one write. On
    /// failure memory rolls back and the first window is named.
    pub(in crate::app) fn record_recoveries(
        &mut self,
        plans: &[ParkPlan],
    ) -> Result<(), crate::PhysicalWindowId> {
        let mut previous = Vec::new();
        for plan in plans {
            if self.parked.get(&plan.window) == Some(&plan.recovery) {
                continue;
            }
            let display = self.recovery_display(plan.recovery);
            let record = self
                .parked
                .insert(plan.window.clone(), plan.recovery, display);
            previous.push((plan.window.clone(), record));
        }
        if previous.is_empty() {
            return Ok(());
        }
        if let Err(error) = self.persist_parked() {
            for (window, record) in previous {
                match record {
                    Some(record) => self.parked.put(window, record),
                    None => drop(self.parked.remove(&window)),
                }
            }
            log_event!("failed to persist parked windows: {error}");
            return Err(plans[0].window.clone());
        }
        Ok(())
    }

    /// Drop the records a stopped batch made for windows it never moved, in
    /// one persist; they are still on screen.
    fn discard_unmoved(&mut self, plans: impl IntoIterator<Item = ParkPlan>) {
        let unmoved: Vec<_> = plans
            .into_iter()
            .filter(|plan| !plan.was_parked)
            .filter_map(|plan| {
                self.parked
                    .remove(&plan.window)
                    .map(|record| (plan.window, record))
            })
            .collect();
        self.persist_removals_or_rollback(unmoved);
    }

    /// Undo a partially applied switch: bring the outgoing windows back and
    /// hide any incoming windows that were already revealed.
    pub(super) fn rollback_switch(
        &mut self,
        parked_outgoing: Vec<crate::PhysicalWindowId>,
        revealed: &[crate::PhysicalWindowId],
        incoming_originals: &HashMap<crate::PhysicalWindowId, ParkRecord>,
        output: crate::Rect,
        outputs: &macos::DisplayOutputs,
    ) {
        self.guard_reported_focus();
        let _: usize = self.restore_windows(parked_outgoing);
        for window in revealed {
            if let Some(original) = incoming_originals.get(window)
                && !self.reinstate_parked(window.clone(), original)
            {
                log_event!("rollback reinstate_parked failed for {:?}", window);
            }
            // A pending restore may land after rollback. Supersede that write
            // even when its recovery entry has not yet been retired.
            let outcome = self.park_window_without_dialog_capture(window, output, outputs);
            if !matches!(outcome, macos::ApplyOutcome::Applied) {
                log_event!("rollback park: {:?} ({:?})", window, outcome);
            }
            if !matches!(
                outcome,
                macos::ApplyOutcome::Applied | macos::ApplyOutcome::Gone
            ) {
                // An app that is not answering cannot be read, so the park
                // above was never sent, while the restore written on the
                // window's cached handle still lands once the app answers.
                // Send a park on that handle from the recovery frame; it
                // lands right behind the restore (#722).
                let _: macos::ApplyOutcome = self.park_from_recovery(window, output, outputs);
            }
            // Spaceman revealed this window itself and issued its park. Even
            // when that write could not land (mid Space slide), seeing it on
            // screen right after is not the app or the user summoning it, so it
            // settles like any park and heal leaves it alone (#329).
            self.parked.park_issued(window, self.backend.now());
        }
    }
}
