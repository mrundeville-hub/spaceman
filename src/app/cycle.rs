mod affinity;
mod deck;
mod float_liveness;
mod float_tab;
mod fullscreen_return;
mod hidden_tab;
mod moved_tab;
mod omission;
mod readback;
mod relist;
mod routing;
mod space_return;
mod tab_handoff;
pub(super) use deck::SetAsideTiles;
pub(super) use moved_tab::DepartedTile;
#[cfg(test)]
pub(super) use moved_tab::MOVED_TAB_SETTLE;
pub(super) use omission::Omission;
#[cfg(test)]
pub(super) use readback::ASYNC_BOUNCE_SETTLE;
pub(super) use readback::{APPLY_ATTEMPT_LIMIT, AppliedFrame, record_apply_attempt};
pub(super) use relist::SettledOmission;
pub(super) use space_return::DepartedSpaces;
#[cfg(test)]
pub(super) use tab_handoff::TAB_HANDOFF_SETTLE;

use affinity::{FrozenAffinityPolicy, FrozenWindowAffinity};

use super::*;
use crate::journal::PlacementSource;

/// How long a bound window may be missing from its app's Accessibility snapshot
/// while the window server still shows it on screen before the omission is
/// believed. Electron apps rebuild their accessibility tree under load (Slack
/// starting a huddle) and briefly report a partial window list; one such
/// snapshot must not retire a slot.
pub(super) const OMISSION_SETTLE: Duration = Duration::from_secs(2);

struct ReconcileDisplayContext<'a> {
    observation: &'a crate::NativeObservation,
    affinity_policy: &'a FrozenAffinityPolicy,
    pre_focus: Option<&'a crate::PhysicalWindowId>,
    server_frames: Option<&'a HashMap<u32, crate::Rect>>,
    onscreen_frames: Option<&'a HashMap<u32, crate::Rect>>,
    window_owners: &'a mut omission::WindowOwnersCache,
    cancelled: &'a AtomicBool,
    failed: &'a mut usize,
    close_recheck: &'a mut Option<Instant>,
    fullscreen_hud: &'a mut Option<WorkspaceId>,
    applied_any: &'a mut bool,
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// One background cycle; see `cycle`, which times it for Space slides.
    pub(super) fn run_cycle(
        &mut self,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        let mut failed = 0;
        if cancelled.load(Ordering::Acquire) {
            return Err(WorkerError::Cancelled);
        }
        self.focus.note_pointer(self.backend.pointer_location());
        if let Some(until) = self.active_space_hold(&outputs) {
            return Ok(self.defer_for_space_transition(until, &outputs));
        }
        if !self.backend.mouse_down() {
            self.abandon_gesture(Some(&outputs), cancelled);
        }
        self.prune_recently_restored_apps();
        self.prune_parked_app_dialogs(Some(&outputs));
        self.follow_displays(&outputs);
        self.settle_empty_choice(&outputs);
        self.reconcile_recently_restored_for_outputs(&outputs);
        let mut already_rescued = HashSet::new();
        // Parking is durable before workspace ownership. A crash between those
        // writes must not strand an unowned window behind an otherwise valid state.
        // Hidden scratchpad windows are unowned on purpose until summoned.
        failed += self.recover_unowned_parked(&mut already_rescued)?;
        let visible = self.visible_workspaces(&outputs);
        let frontmost = self.backend.frontmost_application();
        let focused = self.backend.focused_window();
        let focused_is_frontmost = focused.as_ref().is_some_and(|focused| {
            frontmost
                .as_ref()
                .is_none_or(|frontmost| &focused.app == frontmost)
        });
        // One window-server snapshot serves every authoritative-frame check in
        // this cycle; per-window queries would each copy the full window list.
        let server_snapshot = self.backend.window_server_frames();
        // A guard lasts until Accessibility reports a different focus, and a
        // report a focus request in flight explains is no focus change at all:
        // it must neither switch a display nor rewrite history (#399).
        self.retry_follow_after_space_change();
        if focused_is_frontmost && let Some(reported) = focused.as_ref() {
            self.reclaim_from_sibling(reported, &visible);
        }
        let mut suppressed = self.focus.holds_back(
            self.backend.now(),
            focused.as_ref(),
            frontmost.as_ref(),
            focused_is_frontmost,
        );
        let (offscreen_unmanaged_focus, focus_workspace) = self.resolve_cycle_focus_target(
            suppressed,
            focused.as_ref(),
            frontmost.as_ref(),
            focused_is_frontmost,
            &visible,
            server_snapshot.as_ref(),
            &mut already_rescued,
            &mut failed,
            &outputs,
        );
        if !suppressed
            && offscreen_unmanaged_focus.is_none()
            && let Some(workspace) = focus_workspace
            && !visible
                .iter()
                .any(|resolved| resolved.workspace == workspace)
            && self.guard_set_aside_sibling_focus(
                focused.as_ref(),
                frontmost.as_ref(),
                workspace,
                &visible,
                &outputs,
                server_snapshot.as_ref(),
            )
        {
            suppressed = true;
        }
        if !suppressed {
            self.clear_suppressed_focus();
            // Only an accepted report reorders the Desk Switcher's history.
            if focused.is_some() {
                self.focus.note_focus_at(self.backend.now());
            }
            if focused_is_frontmost && let Some(reported) = focused.as_ref() {
                self.note_mru_focus(reported);
            }
            self.note_shown_focus(
                focused.as_ref().filter(|_| focused_is_frontmost),
                frontmost.as_ref(),
                focus_workspace,
                &visible,
                server_snapshot.as_ref(),
            );
            if let Some(workspace) = focus_workspace {
                if !visible
                    .iter()
                    .any(|resolved| resolved.workspace == workspace)
                {
                    let input = self
                        .backend
                        .recent_input()
                        .map_or_else(|| "input unknown".into(), |input| input.to_string());
                    log_event!(
                        "focus follow: {:?} (frontmost {:?}) -> workspace {} ({})",
                        focused,
                        frontmost,
                        workspace,
                        input
                    );
                    let follow_started = self.backend.now();
                    // A follow answers focus the user already moved: the pointer stays.
                    let followed = if let Some((dialog, _)) = offscreen_unmanaged_focus.clone() {
                        self.switch_for_offscreen_modal(
                            workspace,
                            outputs.clone(),
                            cancelled,
                            dialog,
                        )
                    } else {
                        self.switch_with(
                            workspace,
                            outputs.clone(),
                            cancelled,
                            super::switching::RepeatSwitch::KeepFocus,
                            super::commands::CommandOrigin::Passive,
                        )
                    };
                    // An activation (or a finished drag) cancels background
                    // cycles, often the very one this follow answers (a
                    // notification click). A cancelled follow lets the next cycle
                    // follow again; a switch that fails for any other reason keeps
                    // focus suppressed so it can't loop, unless a macOS Space
                    // slide explains the failure.
                    if matches!(&followed, Err(WorkerError::Cancelled)) {
                        self.clear_suppressed_focus();
                    } else if followed.is_err() {
                        self.focus.follow_failed(follow_started);
                        if self.retry_follow_after_space_change() {
                            let until = self
                                .space_transition_until()
                                .unwrap_or_else(|| self.backend.now() + SPACE_TRANSITION_SETTLE);
                            return Ok(self.defer_for_space_transition(until, &outputs));
                        }
                    }
                    return followed;
                }
                // Focus moved to a workspace already on screen, such as a click
                // on another display. Option+Tab goes back from here.
                self.record_focused_workspace(workspace);
            }
        }
        if !suppressed
            && focused_is_frontmost
            && let Some(focused) = self.effective_focus(focused.clone())
        {
            self.scroll_to(&focused);
        }
        if focused.is_none() {
            self.settle_empty_desktop_click(&visible, &outputs);
        }
        for resolved in &visible {
            self.workspaces
                .seed_display_front(&resolved.display_id, &resolved.selector);
        }
        let empty_server_frames = HashMap::new();
        let server_frames = server_snapshot.as_ref().unwrap_or(&empty_server_frames);
        // Recovery records this cycle did not create: a hidden tab group's outgoing tab may
        // only hand over its tile when it was on screen going in (#753).
        let parked_before: HashSet<_> = self.parked.keys().cloned().collect();
        self.pin_parked_windows_by_rule();
        if cancelled.load(Ordering::Acquire) {
            return Err(WorkerError::Cancelled);
        }
        if let Some((window, frame)) = &offscreen_unmanaged_focus
            && (!suppressed || self.focus.allows_modal_rescue_retry())
        {
            let target_display = focus_workspace
                .map(|ws| output_for(&self.workspaces, ws, &outputs))
                .or_else(|| {
                    self.recently_restored_apps
                        .get(&window.app)
                        .map(|(display, _)| Self::connected_display_for(*display, &outputs))
                })
                .unwrap_or_else(|| outputs.main().frame);
            failed += self.rescue_focused_modal(
                window,
                *frame,
                target_display,
                focus_workspace,
                &visible,
                &outputs,
                &mut already_rescued,
            );
        }
        self.restore_visible(
            &visible,
            &outputs,
            &mut already_rescued,
            cancelled,
            &mut failed,
        );
        if cancelled.load(Ordering::Acquire) {
            return Err(WorkerError::Cancelled);
        }
        self.recover_stale_parked_windows(
            &outputs,
            server_frames,
            &parked_before,
            &already_rescued,
        );
        let mut fullscreen_hud =
            self.park_inactive(&outputs, &visible, server_frames, cancelled, &mut failed);
        self.recover_stranded_visible(&outputs, &visible, server_frames, cancelled, &mut failed);
        if cancelled.load(Ordering::Acquire) {
            return Err(WorkerError::Cancelled);
        }
        let mut observation = self
            .backend
            .snapshot_unless_cancelled(0, &outputs, cancelled)
            .map_err(|error| format!("Observation error: {error}"))?
            .ok_or(WorkerError::Cancelled)?;
        if self.recover_observed_unowned_parked(&observation, &mut already_rescued, &mut failed)? {
            observation = self
                .backend
                .snapshot_unless_cancelled(0, &outputs, cancelled)
                .map_err(|error| format!("Observation error: {error}"))?
                .ok_or(WorkerError::Cancelled)?;
            if self.has_observed_unowned_parked(&observation) {
                return Err("Recovery pending for observed unowned parked window(s)".into());
            }
        }
        self.note_listed_focus(&observation);
        let mut window_owners = omission::WindowOwnersCache::new();
        let mut affinity_policy = self.freeze_window_affinities(
            &observation,
            &visible,
            &outputs,
            server_snapshot.as_ref(),
            &parked_before,
            &mut window_owners,
        )?;
        self.route_before_reconcile(
            &mut affinity_policy,
            &observation,
            &visible,
            &outputs,
            &mut failed,
        );
        if let Some(workspace) = affinity_policy.fullscreen_hud {
            fullscreen_hud = Some(workspace);
        }
        // Taken after the Accessibility snapshot so a window listed here was
        // on screen no earlier than the snapshot that may have omitted it.
        let onscreen_snapshot = self.backend.onscreen_window_frames();
        let mut close_recheck = affinity_policy.handoff_recheck;
        let mut applied_any = false;
        let pre_focus = focused_is_frontmost
            .then(|| self.effective_focus(focused.clone()))
            .flatten();
        for resolved in &visible {
            if !self.scope.manages_selector(&resolved.selector) {
                continue;
            }
            self.reconcile_display(
                resolved,
                ReconcileDisplayContext {
                    observation: &observation,
                    affinity_policy: &affinity_policy,
                    pre_focus: pre_focus.as_ref(),
                    server_frames: server_snapshot.as_ref(),
                    onscreen_frames: onscreen_snapshot.as_ref(),
                    window_owners: &mut window_owners,
                    cancelled,
                    failed: &mut failed,
                    close_recheck: &mut close_recheck,
                    fullscreen_hud: &mut fullscreen_hud,
                    applied_any: &mut applied_any,
                },
            )?;
        }
        let mut attempted_focus_restore = HashSet::new();
        for resolved in &visible {
            if !self.focus.restores_fullscreen(resolved.workspace) {
                continue;
            }
            attempted_focus_restore.insert(resolved.workspace);
            let Some(window) = self.workspaces.preferred_focus(resolved.workspace) else {
                self.focus.settle_fullscreen(resolved.workspace);
                continue;
            };
            if self.backend.confirms_set_aside(&window) {
                self.focus.settle_fullscreen(resolved.workspace);
                continue;
            }
            let restored = if focus_workspace == Some(resolved.workspace) {
                self.backend.focus_window(&window)
            } else {
                self.backend.raise_window(&window)
            };
            self.focus.settle_fullscreen(resolved.workspace);
            if !restored {
                failed += 1;
            }
        }
        // New tiles split the effectively focused tile: a report that lags a
        // focus command must not move the split back to the tile it left (#411).
        let remembered_focus = self.resolve_focus(focused.clone());
        if focused_is_frontmost
            && let Some(focused) = remembered_focus.as_ref()
            && let Some(workspace) = self.workspaces.workspace_of(focused)
        {
            self.workspaces
                .engine_mut(workspace)
                .remember_insertion_focus(focused);
        }
        if focused_is_frontmost
            && let Some(focused) = remembered_focus.as_ref()
            && let Some(workspace) = self.workspaces.workspace_of(focused)
            && self.workspaces.deck(workspace).is_monocle()
            && !attempted_focus_restore.contains(&workspace)
            && visible
                .iter()
                .any(|resolved| resolved.workspace == workspace)
        {
            self.workspaces.remember_focus(workspace, focused);
        }
        self.record_window_memory(server_frames, &observation);
        self.prune_float_frames();
        self.settle_pending_launches(&affinity_policy.launch_candidates);
        // Creation can wake the worker before CG orders the window on screen.
        // Only a recent create/activation on the main thread enables retries.
        let missing_frontmost_window = frontmost.clone().filter(|app| {
            let windows = &affinity_policy.windows;
            match focused.as_ref().filter(|window| &window.app == app) {
                Some(window) => !windows.contains_key(window),
                None => !windows.keys().any(|window| &window.app == app),
            }
        });
        self.record_settled_window_server(
            frontmost,
            focused,
            server_snapshot.as_ref(),
            onscreen_snapshot.as_ref(),
            &observation,
        );
        self.cycle_cues_cache = Some(CycleCuesCache {
            onscreen_frames: (!applied_any).then_some(onscreen_snapshot).flatten(),
            mission_control_clear: true,
        });
        self.journal.observation = Some(observation);
        drop(self.persist_workspace_state_if_changed());
        let mut status = self.status_for_visible(failed, &visible, &outputs);
        if let Some(workspace) = fullscreen_hud.filter(|&ws| self.is_stacked_fullscreen(ws)) {
            status.hud = Some(self.hud_for(
                workspace,
                UiHudKind::Fullscreen { enabled: true },
                None,
                &outputs,
            ));
        }
        status.close_recheck = [status.close_recheck, close_recheck]
            .into_iter()
            .flatten()
            .min();
        status.missing_frontmost_window = missing_frontmost_window.map(Box::new);
        self.settle_tab_detach(status, &outputs, cancelled)
    }

    /// Bookkeeping shared by every path that moves a window between workspaces.
    pub(super) fn clear_relocation_evidence(
        &mut self,
        source: WorkspaceId,
        target: WorkspaceId,
        window: &crate::PhysicalWindowId,
    ) {
        self.frame_state[source.index()].remove_window(window);
        self.frame_state[target.index()].remove_window(window);
    }

    fn reconcile_display(
        &mut self,
        resolved: &ResolvedWorkspace,
        context: ReconcileDisplayContext<'_>,
    ) -> Result<(), String> {
        let ReconcileDisplayContext {
            observation,
            affinity_policy,
            pre_focus,
            server_frames,
            onscreen_frames,
            window_owners,
            cancelled,
            failed,
            close_recheck,
            fullscreen_hud,
            applied_any,
        } = context;
        let workspace = resolved.workspace;
        let output = resolved.output;
        // A new window centered over this display's Dock or menu-bar strip is
        // on this display, though outside its tiling area (#394).
        let screen = resolved.screen;
        let ticket = {
            let engine = self.workspaces.engine_mut(workspace);
            engine.invalidate();
            engine.begin_cycle()
        };
        let mut scoped_observation = self.scope_observation_for_display(
            observation,
            ticket.cycle,
            workspace,
            screen,
            affinity_policy,
        );
        self.observe_hidden_columns(workspace, &mut scoped_observation, onscreen_frames);
        let mut settings = self.layout_settings(output);
        self.guard_omitted_windows_with_cache(
            workspace,
            &mut scoped_observation,
            server_frames,
            onscreen_frames,
            close_recheck,
            window_owners,
        );
        let observed_frames = live::observed_frames(&scoped_observation);
        let apps_with_window_server_evidence = self.apps_with_window_server_evidence(
            workspace,
            &scoped_observation,
            &observed_frames,
            server_frames,
            onscreen_frames,
            close_recheck,
            window_owners,
        );
        live::add_absent_applications_with(
            &mut scoped_observation,
            &mut self.known_apps[workspace.index()],
            |app| self.backend.is_process_running(app),
            |app| server_frames.is_none() || apps_with_window_server_evidence.contains(app),
        );
        let non_tab_windows: HashSet<_> = affinity_policy
            .windows
            .iter()
            .filter(|(_, affinity)| {
                matches!(
                    affinity,
                    FrozenWindowAffinity::ExplicitRoute(_) | FrozenWindowAffinity::DetachedTab(_)
                )
            })
            .map(|(window, _)| window.clone())
            .collect();
        let fullscreen_before = self.fullscreen_tiles_before(workspace);
        let fullscreen_positions = self.native_fullscreen_positions(workspace, &scoped_observation);
        let departing_space = self.capture_departing_space(
            resolved,
            &scoped_observation,
            &settings,
            server_frames,
            onscreen_frames,
        );
        let (restored_decisions, added_decisions, restored_space) = if let Some(restored) = self
            .try_restore_departed_space(
                resolved,
                space_return::SpaceReturnContext {
                    ticket,
                    departing: departing_space.is_some(),
                    scoped_observation: &scoped_observation,
                    settings: &settings,
                    non_tab_windows: &non_tab_windows,
                    pre_focus,
                    server_frames,
                    onscreen_frames,
                },
            )? {
            if restored.spacing_changed {
                settings.frame_tolerance = 0;
            }
            (restored.restored_decisions, restored.added_decisions, true)
        } else {
            let reconciliation = self.accept_scoped_observation(
                workspace,
                ticket,
                &scoped_observation,
                &settings,
                non_tab_windows,
            )?;
            (Vec::new(), reconciliation.decisions, false)
        };
        self.commit_departing_space(departing_space);
        self.settle_native_fullscreen_positions(workspace, fullscreen_positions, server_frames);
        self.log_binding_decisions(workspace, &restored_decisions, affinity_policy);
        self.log_binding_decisions(workspace, &added_decisions, affinity_policy);
        let floated_deferred = self.float_inserted_deferred(
            workspace,
            &added_decisions,
            &affinity_policy.deferred_default_floats,
            server_frames,
        );
        for decision in &added_decisions {
            let Decision::WindowInserted { window, .. } = decision else {
                continue;
            };
            if floated_deferred.contains(window) {
                continue;
            }
            let affinity = affinity_policy.windows.get(window).copied();
            let source = match affinity {
                Some(FrozenWindowAffinity::ExplicitRoute(_)) => PlacementSource::Rule,
                Some(FrozenWindowAffinity::Inferred(_)) => PlacementSource::Recall,
                Some(
                    FrozenWindowAffinity::CurrentDisplay
                    | FrozenWindowAffinity::FocusedEmptyDisplay(_),
                )
                | None => PlacementSource::Active,
                Some(_) => continue,
            };
            if let Some(owner) = self.workspaces.workspace_of(window) {
                self.note_placement(window, source, owner);
            }
            if matches!(affinity, Some(FrozenWindowAffinity::FocusedEmptyDisplay(_))) {
                self.focus.set_empty_choice(None);
                self.record_focused_workspace(workspace);
                let reported = self.backend.focused_window();
                if reported.as_ref() != Some(window) {
                    let _: bool = self.request_focus(window, [reported]);
                }
            }
        }
        let inserted: Vec<_> = added_decisions
            .iter()
            .filter_map(|decision| match decision {
                Decision::WindowInserted { window, .. } if !floated_deferred.contains(window) => {
                    Some(window)
                }
                _ => None,
            })
            .collect();
        if !restored_space {
            self.settle_fullscreen_set_aside(workspace, &fullscreen_before, &inserted);
        }
        if !inserted.is_empty() && self.workspaces.deck(workspace).is_monocle() {
            *fullscreen_hud = Some(workspace);
        }
        // Scroll to a new column now: focus is on its way there if not there already.
        if self.workspaces.deck(workspace).is_strip()
            && let Some(column) = inserted
                .iter()
                .copied()
                .find(|window| pre_focus == Some(*window))
                .or_else(|| inserted.last().copied())
            && pre_focus.is_none_or(|focused| focused.app == column.app)
        {
            self.workspaces.remember_focus(workspace, column);
        }
        let bound: HashSet<_> = self
            .workspaces
            .engine(workspace)
            .bound_windows()
            .into_iter()
            .collect();
        self.workspaces.prune_intents(workspace);
        self.clear_fullscreen_restore_if_inactive(workspace);
        self.released_set_aside_tiles
            .retain(|window| !bound.contains(window));
        self.frame_state[workspace.index()].retain_windows(&bound);
        let workspaces = &self.workspaces;
        self.minimum_sizes
            .retain(|window, _| workspaces.workspace_of(window).is_some());
        self.claim_and_sync_ghost_stage(workspace, settings.canvas());
        let engine = self.workspaces.engine_mut(workspace);
        engine.fit_minimums(&settings, &self.minimum_sizes);
        let mut placements = engine.placements(&settings);
        for placement in &placements {
            engine.record_placement_target(placement.slot, placement.frame);
        }
        self.project_deck(workspace, &mut placements, &settings);
        let now = self.backend.now();
        if !scoped_observation.mouse_down {
            for placement in &placements {
                let Some(window) = placement.window.as_ref() else {
                    continue;
                };
                let Some(&observed) = observed_frames.get(window) else {
                    continue;
                };
                let target = placement.frame;
                let state = &mut self.frame_state[workspace.index()];
                if observed.approximately_equals(target, settings.frame_tolerance) {
                    let settling = state
                        .applied
                        .get(window)
                        .is_some_and(|applied| applied.is_settling(target, now));
                    if !settling {
                        state.remove_window(window);
                    }
                    continue;
                }
                if state
                    .constrained
                    .get(window)
                    .is_some_and(|(constrained_target, _)| *constrained_target != target)
                {
                    state.constrained.remove(window);
                }
                if state
                    .apply_attempts
                    .get(window)
                    .is_some_and(|(attempted_target, _)| *attempted_target != target)
                {
                    state.apply_attempts.remove(window);
                }
                // A window that kept its size but left this display was moved
                // there, not refused its frame: the next write brings it back (#392).
                let moved_away = observed.width.abs_diff(target.width)
                    <= settings.frame_tolerance.unsigned_abs()
                    && observed.height.abs_diff(target.height)
                        <= settings.frame_tolerance.unsigned_abs()
                    && !screen.contains_center(observed);
                // A late clamp (an Electron aspect ratio) only resizes the window
                // where it was put; a frame whose top-left corner moved too is
                // the app placing the window itself, not refusing its tile, so it
                // is written again, within the usual attempt limit (#723).
                let clamped_in_place =
                    observed.position_approximately_equals(target, settings.frame_tolerance);
                if state
                    .applied
                    .remove(window)
                    .is_some_and(|applied| applied.target == target)
                    && !moved_away
                {
                    if clamped_in_place {
                        state.constrained.insert(window.clone(), (target, observed));
                    }
                    record_apply_attempt(&mut state.apply_attempts, workspace, window, target);
                }
                if state
                    .apply_attempts
                    .get(window)
                    .is_some_and(|(attempted_target, count)| {
                        *attempted_target == target && *count >= APPLY_ATTEMPT_LIMIT
                    })
                {
                    state
                        .constrained
                        .entry(window.clone())
                        .or_insert((target, observed));
                }
            }
        }
        placements.retain(|placement| {
            live::needs_application(placement, &observed_frames, settings.frame_tolerance)
        });
        placements.retain(|placement| {
            let Some(window) = placement.window.as_ref() else {
                return false;
            };
            let state = &self.frame_state[workspace.index()];
            if state
                .apply_attempts
                .get(window)
                .is_some_and(|(target, count)| {
                    *target == placement.frame && *count >= APPLY_ATTEMPT_LIMIT
                })
            {
                return false;
            }
            !state
                .constrained
                .get(window)
                .zip(observed_frames.get(window))
                .is_some_and(|((target, accepted), observed)| {
                    *target == placement.frame
                        && observed.approximately_equals(*accepted, settings.frame_tolerance)
                })
        });
        if !placements.is_empty() {
            *applied_any = true;
            let results = self
                .backend
                .apply_observed(&placements, &settings, cancelled);
            self.record_results(workspace, &results);
            // A tile still parked (its workspace revealed by a config reload, its
            // restore not yet confirmed) is on screen now: retire its recovery
            // frame, or a restore retry writes it back over the tile (#701).
            self.retire_laid_out(&results);
            let initially_failed = failed_results(&results);
            *failed += self
                .refit_minimum_sizes(workspace, output, results, cancelled)
                .map_or(initially_failed, |status| status.failed);
        }
        *failed += self.park_hidden_columns(workspace, output);
        Ok(())
    }

    /// Slot-identity changes are the events that explain "my window moved"; the
    /// steady-state decisions (unavailable, deferred) would only add noise.
    fn log_binding_decisions(
        &self,
        workspace: WorkspaceId,
        decisions: &[Decision],
        affinity_policy: &FrozenAffinityPolicy,
    ) {
        for decision in decisions {
            match decision {
                Decision::WindowInserted { slot, window } => {
                    let bundle = self.bundle_id(&window.app).unwrap_or("unknown");
                    let affinity = affinity_policy.windows.get(window);
                    log_event!(
                        "workspace {workspace}: bound {window:?} ({bundle}, {affinity:?}) to slot {slot:?}"
                    );
                }
                Decision::WindowRemoved { slot, window } => {
                    let bundle = self.bundle_id(&window.app).unwrap_or("unknown");
                    log_event!(
                        "workspace {workspace}: retired slot {slot:?} ({window:?} / {bundle} absent)"
                    );
                }
                Decision::NativeTabReplaced {
                    slot,
                    previous,
                    current,
                } => {
                    log_event!("workspace {workspace}: slot {slot:?} {previous:?} -> {current:?}");
                }
                Decision::ApplicationTerminated { app } => {
                    log_event!("workspace {workspace}: {app:?} terminated");
                }
                Decision::NativeTabAmbiguous { .. }
                | Decision::ObservationUnavailable { .. }
                | Decision::MouseDownDeferred => {}
            }
        }
    }
}
