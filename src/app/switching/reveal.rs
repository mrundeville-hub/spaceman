//! Waiting for a switch's incoming windows to arrive: confirmation-only
//! polling against the window server, with restore writes re-issued for
//! windows that lag, and floats that never arrive let through (#1023).

use super::*;

const REVEAL_SETTLE_LIMIT: Duration = Duration::from_millis(300);
/// Poll interval while waiting for incoming windows to arrive. Each poll
/// asks the window server for those windows, which it is busy moving;
/// polling every few frames keeps the wait short without competing with the
/// moves (#628).
const REVEAL_POLL_INTERVAL: Duration = Duration::from_millis(8);
/// How long a pending reveal waits before the restore write is re-issued.
const REVEAL_REWRITE_INTERVAL: Duration = Duration::from_millis(100);

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// After [`Self::wait_for_reveal`] gave up: when every window still
    /// arriving is a float, move them from `incoming` to `late` and let the
    /// switch go ahead (#1023). They keep their recovery frames and restore
    /// once their apps answer. Any tile still arriving fails the switch.
    pub(super) fn let_late_floats_arrive(
        &mut self,
        incoming: &mut Vec<crate::PhysicalWindowId>,
        late: &mut Vec<crate::PhysicalWindowId>,
        cancelled: &AtomicBool,
    ) -> bool {
        if cancelled.load(Ordering::Acquire) {
            return false;
        }
        let pending: Vec<_> = incoming
            .iter()
            .filter(|window| self.parked.contains_key(window))
            .cloned()
            .collect();
        if pending
            .iter()
            .any(|window| self.workspaces.floating_workspace_of(window).is_none())
        {
            return false;
        }
        for window in &pending {
            log_event!(
                "switch: going ahead without {:?}; its restore has not arrived, recovery kept",
                window
            );
        }
        incoming.retain(|window| !pending.contains(window));
        late.extend(pending);
        true
    }

    /// Bounded wait until every incoming window's restore is confirmed by the
    /// window server (pending restores keep their recovery frames). Slow
    /// applications apply moves asynchronously; hiding the outgoing workspace
    /// before they arrive would flash the bare desktop. Polling is
    /// confirmation-only and starts immediately, so apps that move
    /// synchronously finish without a sleep; the restore write is re-issued
    /// only for windows that still have not arrived after
    /// [`REVEAL_REWRITE_INTERVAL`].
    pub(in crate::app) fn wait_for_reveal(
        &mut self,
        incoming: &[crate::PhysicalWindowId],
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> bool {
        let started = self.backend.now();
        let mut last_rewrite = started;
        loop {
            let pending: Vec<_> = incoming
                .iter()
                .filter(|window| self.parked.contains_key(window))
                .cloned()
                .collect();
            if pending.is_empty() {
                return !cancelled.load(Ordering::Acquire);
            }
            if self.backend.now().saturating_duration_since(started) >= REVEAL_SETTLE_LIMIT
                || cancelled.load(Ordering::Acquire)
            {
                log_event!(
                    "reveal interrupted: {} window(s) still arriving; keeping outgoing workspace",
                    pending.len()
                );
                return false;
            }
            let Some(frames) = self.backend.window_server_frames_of(&pending) else {
                self.backend.pause(REVEAL_POLL_INTERVAL);
                continue;
            };
            let mut removed =
                self.confirm_restored_from_frames(&pending, Some(&frames), outputs, false);
            let now = self.backend.now();
            if now.saturating_duration_since(last_rewrite) >= REVEAL_REWRITE_INTERVAL {
                last_rewrite = now;
                for window in &pending {
                    let (Some(record), Some(target)) = (
                        self.parked.record(window).cloned(),
                        self.incoming_recovery_target(window, outputs),
                    ) else {
                        continue;
                    };
                    if matches!(
                        self.write_recovery_frame(window, target),
                        macos::ApplyOutcome::Gone
                    ) {
                        removed.push((window.clone(), record));
                    }
                }
            }
            self.persist_removals_or_rollback(removed);
            if incoming
                .iter()
                .any(|window| self.parked.contains_key(window))
            {
                self.backend.pause(REVEAL_POLL_INTERVAL);
            }
        }
    }
}
