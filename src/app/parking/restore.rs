use super::super::*;
use super::{ParkRecord, RESTORE_CONFIRM_TOLERANCE};

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// Confirms that an Accessibility `Gone` result means `window` actually
    /// closed, and if so retires its parked recovery entry and workspace binding.
    pub(in crate::app) fn retire_confirmed_gone_window(
        &mut self,
        workspace: WorkspaceId,
        window: &crate::PhysicalWindowId,
    ) -> bool {
        self.retire_confirmed_gone_window_with(workspace, window, None)
    }

    pub(in crate::app) fn retire_confirmed_gone_window_with(
        &mut self,
        workspace: WorkspaceId,
        window: &crate::PhysicalWindowId,
        server_frames: Option<&HashMap<u32, crate::Rect>>,
    ) -> bool {
        if !self.confirm_gone_with(window, server_frames) {
            return false;
        }
        log_event!(
            "forget {:?} (workspace {}): window closed",
            window,
            workspace
        );
        let record = self.commit_unparked(window);
        self.persist_removals_or_rollback(record.map(|record| (window.clone(), record)));
        if self.parked.contains_key(window) {
            return false;
        }
        self.forget_window(workspace, window);
        true
    }

    pub(in crate::app) fn restore_visible(
        &mut self,
        visible: &[ResolvedWorkspace],
        outputs: &macos::DisplayOutputs,
        already_rescued: &mut HashSet<u32>,
        cancelled: &AtomicBool,
        failed: &mut usize,
    ) {
        let mut rescue_apps: HashMap<AppInstanceId, crate::Rect> = self
            .recently_restored_apps
            .iter()
            .map(|(app, (display, _))| {
                (app.clone(), Self::connected_display_for(*display, outputs))
            })
            .collect();
        let mut newly_restored_apps: HashMap<AppInstanceId, crate::Rect> = HashMap::new();
        if !self.parked.is_empty() {
            // A window pinned while it was parked (a pin rule reloaded) shows wherever it lives.
            let windows: Vec<_> = visible
                .iter()
                .flat_map(|resolved| self.workspaces.windows(resolved.workspace))
                // The strip's layout decides which of its columns show, and where.
                .filter(|window| !self.is_shown_column(window))
                .chain(
                    self.parked
                        .keys()
                        .filter(|window| self.workspaces.is_pinned(window))
                        .cloned(),
                )
                .collect();
            let displays: Vec<_> = outputs.frames().collect();
            let mut to_confirm: Vec<(crate::PhysicalWindowId, crate::Rect)> = Vec::new();
            let mut retired: Vec<(crate::PhysicalWindowId, ParkRecord)> = Vec::new();
            for window in windows {
                if cancelled.load(Ordering::Acquire) {
                    break;
                }
                if !self.parked.contains_key(&window) {
                    continue;
                }
                let now = self.backend.now();
                let retry_throttled = self.parked.last_write(&window).is_some_and(|attempted_at| {
                    now.saturating_duration_since(attempted_at) < RESTORE_RETRY_INTERVAL
                });
                if let Some(target) = self.parked.summon_destination(&window) {
                    let summon_display = crate::geometry::display_for_frame(target, &displays, 1)
                        .unwrap_or_else(|| outputs.main().frame);
                    let outcome = self.finish_scratchpad_summon(&window, target, retry_throttled);
                    let confirmed_or_attempted =
                        !retry_throttled || !self.parked.contains_key(&window);
                    if confirmed_or_attempted
                        && !self.inaccessible_since.contains_key(&window)
                        && !self.backend.confirms_set_aside(&window)
                        && matches!(
                            outcome,
                            macos::ApplyOutcome::Applied | macos::ApplyOutcome::Unavailable
                        )
                    {
                        rescue_apps
                            .entry(window.app.clone())
                            .or_insert(summon_display);
                        newly_restored_apps
                            .entry(window.app.clone())
                            .or_insert(summon_display);
                        self.note_restored_app(window.app.clone(), summon_display);
                    }
                    if !matches!(
                        outcome,
                        macos::ApplyOutcome::Applied | macos::ApplyOutcome::Gone
                    ) {
                        *failed += 1;
                    }
                    continue;
                }
                let Some(target) = self.incoming_recovery_target(&window, outputs) else {
                    continue;
                };
                let target_display = crate::geometry::display_for_frame(target, &displays, 1)
                    .unwrap_or_else(|| outputs.main().frame);
                // Throttle retries of restores awaiting window-server confirmation
                // so a slow app is not written to and logged about every cycle.
                if retry_throttled {
                    continue;
                }
                let record = self.parked.record(&window).cloned();
                let outcome = self.write_recovery_frame(&window, target);
                match outcome {
                    macos::ApplyOutcome::Applied => to_confirm.push((window.clone(), target)),
                    macos::ApplyOutcome::Gone if !self.parked.contains_key(&window) => {
                        retired.extend(record.map(|record| (window.clone(), record)));
                    }
                    _ => {}
                }
                if !self.backend.confirms_set_aside(&window)
                    && (matches!(outcome, macos::ApplyOutcome::Applied)
                        || (matches!(outcome, macos::ApplyOutcome::Unavailable)
                            && !self.inaccessible_since.contains_key(&window)))
                {
                    rescue_apps
                        .entry(window.app.clone())
                        .or_insert(target_display);
                    newly_restored_apps
                        .entry(window.app.clone())
                        .or_insert(target_display);
                    self.note_restored_app(window.app.clone(), target_display);
                }
                if !matches!(
                    outcome,
                    macos::ApplyOutcome::Applied | macos::ApplyOutcome::Gone
                ) {
                    *failed += 1;
                }
            }
            if !to_confirm.is_empty() {
                let windows: Vec<_> = to_confirm
                    .iter()
                    .map(|(window, _)| window.clone())
                    .collect();
                let server_frames = self.backend.window_server_frames_of(&windows);
                for (window, target) in to_confirm {
                    let actual = match server_frames.as_ref() {
                        Some(frames) => frames.get(&window.window_id).copied(),
                        None => self.backend.window_server_frame(&window),
                    };
                    if let Some(entry) = self.confirm_restored_window(&window, target, actual, true)
                    {
                        retired.push(entry);
                    }
                }
            }
            self.persist_removals_or_rollback(retired);
        }
        if !cancelled.load(Ordering::Acquire) && !rescue_apps.is_empty() {
            if !newly_restored_apps.is_empty() {
                self.prune_parked_app_dialogs(Some(outputs));
                self.clear_departure_guard_for_returning_apps(&newly_restored_apps);
            }
            *failed += self.rescue_offscreen_app_windows(&rescue_apps, outputs, already_rescued);
        }
    }

    pub(in crate::app) fn restore_all(&mut self) -> usize {
        self.prune_recently_restored_apps();
        let parked: Vec<_> = self.parked.keys().cloned().collect();
        let known_outputs = self.displays.known_outputs().cloned();
        let mut restored_apps: HashMap<AppInstanceId, crate::Rect> = self
            .recently_restored_apps
            .iter()
            .map(|(app, (display, _))| {
                let display = known_outputs.as_ref().map_or(*display, |outputs| {
                    Self::connected_display_for(*display, outputs)
                });
                (app.clone(), display)
            })
            .collect();
        let mut candidate_displays: HashMap<crate::PhysicalWindowId, crate::Rect> = HashMap::new();
        if let Some(outputs) = &known_outputs {
            let displays: Vec<_> = outputs.frames().collect();
            for window in &parked {
                if let Some(target) = self.recovery_target(window) {
                    let display = crate::geometry::display_for_frame(target, &displays, 1)
                        .unwrap_or_else(|| outputs.main().frame);
                    candidate_displays.insert(window.clone(), display);
                }
            }
        }
        let (mut failed, eligible) = self.restore_windows_reporting(&parked, false);
        for window in &eligible {
            if let Some(&display) = candidate_displays.get(window) {
                restored_apps.entry(window.app.clone()).or_insert(display);
                self.note_restored_app(window.app.clone(), display);
            }
        }
        if let Some(outputs) = known_outputs
            && !restored_apps.is_empty()
        {
            let mut rescued = HashSet::new();
            let modal_failed = self.rescue_offscreen_app_windows_unconditional(
                &restored_apps,
                &outputs,
                &mut rescued,
            );
            if modal_failed > 0 {
                log_event!(
                    "restore_all: {modal_failed} off-screen app window(s) remain unrestored"
                );
            }
            failed += modal_failed;
        }
        failed
    }

    /// Restores parked windows not owned by any workspace or the Scratchpad.
    /// Windows on another macOS Space (tracked in `inaccessible_since`) are
    /// throttled and reported as failed writes rather than wedging every
    /// display, while reachable orphans still block adoption until recovered.
    pub(in crate::app) fn recover_unowned_parked(
        &mut self,
        already_rescued: &mut HashSet<u32>,
    ) -> Result<usize, String> {
        let now = self.backend.now();
        let unowned: Vec<_> = self
            .parked
            .keys()
            .filter(|window| {
                self.workspaces.workspace_of_any(window).is_none()
                    && !self.workspaces.scratchpad().contains(window)
            })
            .cloned()
            .collect();
        let space_changed_at = self.backend.active_space_changed_at();
        let space_gesture_at = self.backend.space_gesture_at();
        let due_unowned: Vec<_> = unowned
            .iter()
            .filter(|window| {
                !self.inaccessible_since.contains_key(*window)
                    || !self.parked.last_write(window).is_some_and(|attempted_at| {
                        let space_moved = space_changed_at.is_some_and(|at| at >= attempted_at)
                            || space_gesture_at.is_some_and(|at| at >= attempted_at);
                        !space_moved
                            && now.saturating_duration_since(attempted_at)
                                < super::RESTORE_RETRY_INTERVAL
                    })
            })
            .cloned()
            .collect();
        let mut rescue_failed = 0usize;
        if !due_unowned.is_empty() {
            let known_outputs = self.displays.known_outputs().cloned();
            let mut candidate_displays: HashMap<crate::PhysicalWindowId, crate::Rect> =
                HashMap::new();
            if let Some(outputs) = &known_outputs {
                let displays: Vec<_> = outputs.frames().collect();
                for window in &due_unowned {
                    let display = self
                        .recovery_target(window)
                        .and_then(|target| crate::geometry::display_for_frame(target, &displays, 1))
                        .unwrap_or_else(|| outputs.main().frame);
                    candidate_displays.insert(window.clone(), display);
                }
            }
            let (_, eligible) = self.restore_windows_reporting(&due_unowned, true);
            if let Some(outputs) = known_outputs {
                let mut rescue_apps = HashMap::new();
                for window in &eligible {
                    if let Some(&display) = candidate_displays.get(window) {
                        self.note_restored_app(window.app.clone(), display);
                        rescue_apps.entry(window.app.clone()).or_insert(display);
                    }
                }
                if !rescue_apps.is_empty() {
                    rescue_failed +=
                        self.rescue_offscreen_app_windows(&rescue_apps, &outputs, already_rescued);
                }
            }
        }
        let mut reachable_pending = 0usize;
        let mut inaccessible_pending = 0usize;
        for window in &unowned {
            if self.parked.contains_key(window) {
                if self.inaccessible_since.contains_key(window) {
                    inaccessible_pending += 1;
                } else {
                    reachable_pending += 1;
                }
            }
        }
        if reachable_pending > 0 {
            return Err(format!(
                "Recovery pending for {reachable_pending} unowned parked window(s)"
            ));
        }
        Ok(inaccessible_pending + rescue_failed)
    }

    fn observed_unowned_parked(
        &self,
        observation: &crate::NativeObservation,
    ) -> Vec<crate::PhysicalWindowId> {
        observation
            .applications
            .iter()
            .flat_map(|app| match app {
                crate::AppObservation::Complete { windows, .. } => windows.as_slice(),
                crate::AppObservation::Unavailable { .. }
                | crate::AppObservation::Terminated { .. } => &[],
            })
            .map(|window| &window.id)
            .filter(|window| {
                self.parked.contains_key(window)
                    && self.workspaces.workspace_of_any(window).is_none()
                    && !self.workspaces.scratchpad().contains(window)
            })
            .cloned()
            .collect()
    }

    pub(in crate::app) fn has_observed_unowned_parked(
        &self,
        observation: &crate::NativeObservation,
    ) -> bool {
        !self.observed_unowned_parked(observation).is_empty()
    }

    /// If `observation` contains any unowned parked window (for example a window
    /// previously marked cross-Space that became reachable before the retry
    /// interval elapsed, or clamped onto the arriving Space), clear its
    /// cross-Space marker and recover it immediately before adoption runs.
    /// Returns `Ok(true)` when recovery retired every observed orphan so the
    /// caller can take a fresh observation with their restored frames, or
    /// `Err("Recovery pending...")` if any observed orphan remains parked
    /// (even if `set_restore_frame` transiently reported `Gone`).
    pub(in crate::app) fn recover_observed_unowned_parked(
        &mut self,
        observation: &crate::NativeObservation,
        already_rescued: &mut HashSet<u32>,
        failed: &mut usize,
    ) -> Result<bool, String> {
        let observed_orphans = self.observed_unowned_parked(observation);
        if observed_orphans.is_empty() {
            return Ok(false);
        }
        let known_outputs = self.displays.known_outputs().cloned();
        let mut candidate_displays: HashMap<crate::PhysicalWindowId, crate::Rect> = HashMap::new();
        if let Some(outputs) = &known_outputs {
            let displays: Vec<_> = outputs.frames().collect();
            for window in &observed_orphans {
                let display = self
                    .recovery_target(window)
                    .and_then(|target| crate::geometry::display_for_frame(target, &displays, 1))
                    .unwrap_or_else(|| outputs.main().frame);
                candidate_displays.insert(window.clone(), display);
            }
        }
        for window in &observed_orphans {
            self.inaccessible_since.remove(window);
        }
        let (_, eligible_windows) = self.restore_windows_reporting(&observed_orphans, true);
        if let Some(outputs) = known_outputs
            && !candidate_displays.is_empty()
        {
            let mut eligible = HashMap::new();
            for window in &eligible_windows {
                if let Some(&display) = candidate_displays.get(window) {
                    self.note_restored_app(window.app.clone(), display);
                    eligible.entry(window.app.clone()).or_insert(display);
                }
            }
            if !eligible.is_empty() {
                *failed += self.rescue_offscreen_app_windows(&eligible, &outputs, already_rescued);
            }
        }
        let still_parked = observed_orphans
            .iter()
            .filter(|window| self.parked.contains_key(window))
            .count();
        if still_parked > 0 {
            return Err(format!(
                "Recovery pending for {still_parked} observed unowned parked window(s)"
            ));
        }
        Ok(true)
    }

    pub(in crate::app) fn restore_windows(
        &mut self,
        windows: Vec<crate::PhysicalWindowId>,
    ) -> usize {
        self.restore_windows_reporting(&windows, false).0
    }

    /// Restores `windows` in one persist batch and returns `(still_parked_count, eligible_for_modal_rescue)`
    /// where `eligible_for_modal_rescue` includes only windows that returned `Applied` or reachable
    /// `Unavailable` (excluding `Gone`, `Deferred`, cross-Space `inaccessible_since`, and — when
    /// `skip_set_aside` is true — minimized/hidden `confirms_set_aside` windows).
    pub(in crate::app) fn restore_windows_reporting(
        &mut self,
        windows: &[crate::PhysicalWindowId],
        skip_set_aside: bool,
    ) -> (usize, Vec<crate::PhysicalWindowId>) {
        let mut restored = Vec::new();
        let mut eligible = Vec::new();
        for window in windows {
            let Some(record) = self.parked.record(window).cloned() else {
                continue;
            };
            let outcome = self.restore_window_uncommitted(window);
            if (!skip_set_aside || !self.backend.confirms_set_aside(window))
                && (matches!(outcome, macos::ApplyOutcome::Applied)
                    || (matches!(outcome, macos::ApplyOutcome::Unavailable)
                        && !self.inaccessible_since.contains_key(window)))
            {
                eligible.push(window.clone());
            }
            if !self.parked.contains_key(window) {
                restored.push((window.clone(), record));
            }
        }
        self.persist_removals_or_rollback(restored);
        // Persistence failure rolls recovery entries back into this map. The
        // caller may only exit when both native restoration and durable state
        // removal have completed.
        let still_parked = windows
            .iter()
            .filter(|window| self.parked.contains_key(window))
            .count();
        (still_parked, eligible)
    }

    #[cfg(test)]
    pub(in crate::app) fn mark_parked(
        &mut self,
        window: crate::PhysicalWindowId,
        frame: crate::Rect,
    ) -> bool {
        if self.parked.contains_key(&window) {
            return true;
        }
        self.record_recovery(&window, frame)
    }

    /// Durably reinstate a snapshotted recovery record with its original
    /// display and a fresh parked phase when `window` is no longer parked;
    /// memory rolls back when persistence fails.
    pub(in crate::app) fn reinstate_parked(
        &mut self,
        window: crate::PhysicalWindowId,
        record: &ParkRecord,
    ) -> bool {
        if self.parked.contains_key(&window) {
            return true;
        }
        self.parked.put(window.clone(), record.clone().resting());
        if let Err(error) = self.persist_parked() {
            let _ = self.parked.remove(&window);
            log_event!("failed to persist parked window: {error}");
            return false;
        }
        true
    }

    /// Durably record `frame` as the window's recovery frame, replacing any
    /// earlier one; memory rolls back when persistence fails.
    pub(in crate::app) fn record_recovery(
        &mut self,
        window: &crate::PhysicalWindowId,
        frame: crate::Rect,
    ) -> bool {
        if self.parked.get(window) == Some(&frame) {
            return true;
        }
        let display = self.recovery_display(frame);
        let previous = self.parked.insert(window.clone(), frame, display);
        if let Err(error) = self.persist_parked() {
            match previous {
                Some(previous) => self.parked.put(window.clone(), previous),
                None => drop(self.parked.remove(window)),
            }
            log_event!("failed to persist parked window: {error}");
            return false;
        }
        true
    }

    pub(in crate::app) fn restore_window(
        &mut self,
        window: &crate::PhysicalWindowId,
    ) -> macos::ApplyOutcome {
        let Some(target) = self.recovery_target(window) else {
            return macos::ApplyOutcome::Applied;
        };
        self.restore_window_to(window, target)
    }

    /// Restores a parked window entering a live workspace using
    /// [`Self::incoming_recovery_target`] so floats follow their workspace onto
    /// a replacement or narrow display without mutating `self.parked` first.
    pub(in crate::app) fn restore_incoming_window(
        &mut self,
        window: &crate::PhysicalWindowId,
        outputs: &macos::DisplayOutputs,
    ) -> macos::ApplyOutcome {
        let Some(target) = self.incoming_recovery_target(window, outputs) else {
            return macos::ApplyOutcome::Applied;
        };
        self.restore_window_to(window, target)
    }

    pub(super) fn restore_window_to(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> macos::ApplyOutcome {
        let record = self.parked.record(window).cloned();
        let outcome = self.restore_window_to_uncommitted(window, target);
        if !self.parked.contains_key(window) {
            self.persist_removals_or_rollback(record.map(|record| (window.clone(), record)));
        }
        outcome
    }

    pub(super) fn restore_window_uncommitted(
        &mut self,
        window: &crate::PhysicalWindowId,
    ) -> macos::ApplyOutcome {
        let Some(target) = self.recovery_target(window) else {
            return macos::ApplyOutcome::Applied;
        };
        self.restore_window_to_uncommitted(window, target)
    }

    fn restore_window_to_uncommitted(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> macos::ApplyOutcome {
        let outcome = self.write_recovery_frame(window, target);
        if let macos::ApplyOutcome::Applied = outcome {
            // Accessibility read-back is optimistic for apps that apply
            // moves asynchronously. Keep the recovery frame until the
            // window server confirms arrival; cycles retry until it does.
            // A window the window server cannot see is not confirmed.
            let actual = self.backend.window_server_frame(window);
            let _ = self.confirm_restored_window(window, target, actual, true);
        }
        outcome
    }

    /// Confirms that `window`'s window-server frame `actual` has arrived at its
    /// recovery `target` and retires its park record in memory.
    pub(in crate::app) fn confirm_restored_window(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
        actual: Option<crate::Rect>,
        log_pending: bool,
    ) -> Option<(crate::PhysicalWindowId, ParkRecord)> {
        if actual.is_some_and(|actual| {
            actual.position_approximately_equals(target, RESTORE_CONFIRM_TOLERANCE)
        }) {
            return self
                .commit_unparked(window)
                .map(|record| (window.clone(), record));
        }
        if log_pending {
            log_event!(
                "restore pending: {:?} not yet at {:?} per the window server",
                window,
                target
            );
        }
        None
    }

    /// Retires the park records of `windows` whose window-server frame matches their
    /// recovery target, reading from `frames` when provided or falling back to per-window
    /// queries. Returns retired records for a single persistence transaction.
    pub(in crate::app) fn confirm_restored_from_frames(
        &mut self,
        windows: &[crate::PhysicalWindowId],
        frames: Option<&HashMap<u32, crate::Rect>>,
        outputs: &macos::DisplayOutputs,
        log_pending: bool,
    ) -> Vec<(crate::PhysicalWindowId, ParkRecord)> {
        let mut confirmed = Vec::new();
        for window in windows {
            let Some(target) = self.incoming_recovery_target(window, outputs) else {
                continue;
            };
            let actual = match frames {
                Some(frames) => frames.get(&window.window_id).copied(),
                None => self.backend.window_server_frame(window),
            };
            if let Some(entry) = self.confirm_restored_window(window, target, actual, log_pending) {
                confirmed.push(entry);
            }
        }
        confirmed
    }

    /// Apply a restore write to `target` (already resolved onto the connected
    /// displays) and update transient parking state. Confirmation and durable
    /// removal remain the caller's responsibility so bulk paths can share one
    /// window-server snapshot and one persistence transaction.
    pub(in crate::app) fn write_restore_position(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> macos::ApplyOutcome {
        let outcome = self.backend.set_position(window, target);
        self.settle_restore_write(window, target, outcome).0
    }

    /// [`Self::write_restore_position`] for a recovery frame: the window also
    /// gets back the size it had when parked, should its app have changed it
    /// meanwhile (#554).
    pub(in crate::app) fn write_recovery_frame(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> macos::ApplyOutcome {
        self.write_recovery_frame_noting_refuted(window, target).0
    }

    /// [`Self::write_recovery_frame`], also saying whether this write's
    /// Accessibility "gone" was refuted by the window server (it still lists
    /// the window and its app runs), which turns the outcome `Unavailable`.
    /// A switch skips such a float instead of rolling back (#844); a tile still
    /// has to be laid out, so its switch rolls back as before. An app that is
    /// merely not answering is never refuted.
    pub(in crate::app) fn write_recovery_frame_noting_refuted(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> (macos::ApplyOutcome, bool) {
        let outcome = self.backend.set_restore_frame(window, target);
        self.settle_restore_write(window, target, outcome)
    }

    fn settle_restore_write(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
        mut outcome: macos::ApplyOutcome,
    ) -> (macos::ApplyOutcome, bool) {
        log_event!("restore: {:?} to {:?} ({:?})", window, target, outcome);
        if outcome != macos::ApplyOutcome::Gone {
            self.inaccessible_since.remove(window);
        }
        // Accessibility reports a window it cannot resolve as gone; only the
        // window server or the process exiting may retire its recovery frame.
        let refuted = outcome == macos::ApplyOutcome::Gone && !self.confirm_gone(window);
        if refuted {
            outcome = macos::ApplyOutcome::Unavailable;
        }
        match outcome {
            macos::ApplyOutcome::Applied => {
                // Also throttles the next retry and heal consideration.
                self.parked.restore_written(window, self.backend.now());
            }
            macos::ApplyOutcome::Gone => drop(self.commit_unparked(window)),
            // Record the attempt so the cycles' retries of a window the window
            // server still lists honour the retry throttle instead of writing
            // to it every cycle (#844).
            _ if refuted => self.parked.restore_written(window, self.backend.now()),
            // A float a switch went ahead without because its app does not
            // answer (#1023) is still restoring: each retry waits out the
            // Accessibility timeout, so keep the retry interval for it too.
            macos::ApplyOutcome::Unavailable
                if self.parked.is_restoring(window)
                    && self.workspaces.floating_workspace_of(window).is_some() =>
            {
                self.parked.restore_written(window, self.backend.now());
            }
            _ => {}
        }
        (outcome, refuted)
    }

    /// A layout placed these windows on screen. Any still recorded as parked (a
    /// config reload made their workspace visible) are no longer hidden; retire
    /// their recovery frames, or a later park or restore would reuse them.
    pub(in crate::app) fn retire_laid_out(&mut self, results: &[macos::ApplyResult]) {
        let mut retired = Vec::new();
        for result in results {
            if matches!(
                result.outcome,
                macos::ApplyOutcome::Applied | macos::ApplyOutcome::Constrained
            ) && let Some(record) = self.commit_unparked(&result.window)
            {
                retired.push((result.window.clone(), record));
            }
        }
        self.persist_removals_or_rollback(retired);
    }

    /// The window is confirmed no longer parked; retire all parking state and
    /// return its record, which stays in memory until its removal persists.
    pub(in crate::app) fn commit_unparked(
        &mut self,
        window: &crate::PhysicalWindowId,
    ) -> Option<ParkRecord> {
        self.inaccessible_since.remove(window);
        self.parked.remove(window)
    }

    /// Durably write the recovery frames, in the `parked-windows.json` format.
    pub(in crate::app) fn persist_parked(&mut self) -> Result<(), String> {
        self.backend.persist_parked(&self.parked.recovery_frames())
    }

    /// Persist the removal of `restored`, or put their records back as plain
    /// recovery data when that fails.
    pub(in crate::app) fn persist_removals_or_rollback(
        &mut self,
        restored: impl IntoIterator<Item = (crate::PhysicalWindowId, ParkRecord)>,
    ) {
        let restored: Vec<_> = restored.into_iter().collect();
        if restored.is_empty() {
            return;
        }
        if let Err(error) = self.persist_parked() {
            for (window, record) in restored {
                self.parked.put(window, record.resting());
            }
            log_event!("failed to persist restored windows: {error}");
        }
    }
}
