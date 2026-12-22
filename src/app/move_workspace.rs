use super::*;

struct MoveRollback<'a> {
    moved_ws: WorkspaceId,
    moved_relocated: bool,
    moved_floating_originals: &'a [(crate::PhysicalWindowId, crate::Rect)],
    parked_displaced: Vec<crate::PhysicalWindowId>,
    revealed_source: &'a [crate::PhysicalWindowId],
    source_incoming_originals: &'a HashMap<crate::PhysicalWindowId, ParkRecord>,
    source_output: crate::Rect,
    outputs: &'a macos::DisplayOutputs,
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    pub(super) fn move_workspace_to_display(
        &mut self,
        target: DisplayTarget,
        outputs: macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<CycleStatus, WorkerError> {
        if let Some(result) =
            self.move_per_display_workspace(target.clone(), outputs.clone(), cancelled)
        {
            return result;
        }
        if outputs.displays().len() <= 1 {
            return Err("Only one display is connected".into());
        }
        let visible = self.visible_workspaces(&outputs);
        let reported_focused = self.backend.focused_window();
        let (mut source_resolved, focused_window) =
            self.focused_visible_workspace(&visible, &outputs)?;
        // `move-workspace` still moves a float's own workspace when it is shown, even
        // after the float was dragged to another display without joining it (#561, #652).
        if let Some(window) = focused_window.as_ref()
            && let Some(home) = self.workspaces.floating_workspace_of(window)
            && let Some(home_resolved) = visible.iter().find(|entry| entry.workspace == home)
        {
            source_resolved = home_resolved.clone();
        }
        let moved_ws = source_resolved.workspace;
        let source_display_id = source_resolved.display_id;
        let source_output = source_resolved.output;
        let old_selector = self.ensure_managed_workspace(moved_ws)?;
        // The moved workspace is the focused one, and it keeps focus on the
        // target display. Record it before assignments change so Option+Tab's
        // history names the workspace focused before it, never the workspace
        // this move displaces on the target display.
        self.record_focused_workspace(moved_ws);

        let ordered = outputs.ordered();
        let source_index = ordered
            .iter()
            .position(|display| display.id == source_display_id)
            .ok_or("Focused display is unavailable")?;
        let source_display_name = ordered[source_index].name.clone();
        let target_display = match &target {
            DisplayTarget::Next => ordered[(source_index + 1) % ordered.len()],
            DisplayTarget::Prev => ordered[(source_index + ordered.len() - 1) % ordered.len()],
            DisplayTarget::Selector(selector) => outputs
                .resolve_exact(selector)
                .ok_or_else(|| format!("Display {:?} is not connected", selector.as_str()))?,
        };
        if target_display.id == source_display_id {
            return Ok(self.status(0, &outputs));
        }
        let target_selector = outputs.selector_for(target_display);
        if !self.scope.manages_selector(&target_selector) {
            return Err(format!(
                "Display {} is outside the managed display scope",
                target_display.name
            )
            .into());
        }
        let target_display_id = target_display.id.clone();
        let target_display_name = target_display.name.clone();
        let target_output = target_display.frame;

        let displaced = visible
            .iter()
            .find(|resolved| resolved.display_id == target_display_id)
            .map(|resolved| resolved.workspace);
        let source_replacement =
            self.pick_source_replacement(moved_ws, &old_selector, &source_display_id, &outputs);

        let frontmost_before = self.backend.frontmost_application();
        let moved_windows_before = self.workspaces.windows(moved_ws);
        if let Some(focused) = focused_window
            .as_ref()
            .filter(|focused| moved_windows_before.contains(focused))
        {
            self.workspaces.remember_focus(moved_ws, focused);
        }

        let move_started = self.backend.now();
        let mut source_incoming = source_replacement
            .map(|workspace| self.switched_windows(workspace, source_output))
            .unwrap_or_default();
        let source_incoming_originals: HashMap<_, _> = source_incoming
            .iter()
            .filter_map(|window| {
                self.parked
                    .record(window)
                    .cloned()
                    .map(|record| (window.clone(), record))
            })
            .collect();
        let mut displaced_outgoing = displaced
            .map(|workspace| self.switched_windows(workspace, target_output))
            .unwrap_or_default();
        self.order_back_to_front(&mut displaced_outgoing, |window| window.window_id);
        let moved_floating: Vec<_> = self
            .workspaces
            .floating_entries()
            .filter(|(_, owner)| *owner == moved_ws)
            .map(|(window, _)| window.clone())
            .collect();
        log_event!(
            "move-workspace: workspace {} ({} -> {}, source replacement {:?}, displaced {:?})",
            moved_ws,
            source_display_name,
            target_display_name,
            source_replacement,
            displaced
        );

        // Capture displaced child dialogs before Phase 1 reveals/relocates windows so a
        // rollback preserves `source_incoming`'s `parked_app_dialogs` and `moved_ws` dialogs
        // are never attributed to `displaced_outgoing`.
        let departing_displaced = self.capture_departing_app_dialogs(
            &displaced_outgoing,
            target_output,
            displaced,
            &outputs,
        );

        // Phase 1: reveal and lay out the source display's replacement workspace
        // beneath moved_ws before moving anything off the source display.
        let mut restored_source = Vec::new();
        let mut gone_source = Vec::new();
        for window in &source_incoming {
            if cancelled.load(Ordering::Acquire) {
                self.rollback_move_workspace(MoveRollback {
                    moved_ws,
                    moved_relocated: false,
                    moved_floating_originals: &[],
                    parked_displaced: Vec::new(),
                    revealed_source: &restored_source,
                    source_incoming_originals: &source_incoming_originals,
                    source_output,
                    outputs: &outputs,
                });
                return Err(WorkerError::Cancelled);
            }
            if !self.parked.contains_key(window) {
                continue;
            }
            match self.restore_incoming_window(window, &outputs) {
                macos::ApplyOutcome::Applied => {
                    restored_source.push(window.clone());
                }
                macos::ApplyOutcome::Gone => {
                    if let Some(replacement) = source_replacement {
                        self.forget_window(replacement, window);
                    }
                    gone_source.push(window.clone());
                }
                outcome => {
                    restored_source.push(window.clone());
                    log_event!(
                        "move-workspace rollback: could not restore {:?} ({:?})",
                        window,
                        outcome
                    );
                    self.rollback_move_workspace(MoveRollback {
                        moved_ws,
                        moved_relocated: false,
                        moved_floating_originals: &[],
                        parked_displaced: Vec::new(),
                        revealed_source: &restored_source,
                        source_incoming_originals: &source_incoming_originals,
                        source_output,
                        outputs: &outputs,
                    });
                    if outcome == macos::ApplyOutcome::Unavailable {
                        self.rescue_blocking_modals(
                            std::slice::from_ref(window),
                            None,
                            &[],
                            None,
                            source_output,
                            &outputs,
                        );
                    }
                    return Err(format!(
                        "Workspace {moved_ws} stayed on {source_display_name} because the replacement workspace could not restore all of its windows"
                    ).into());
                }
            }
        }
        if !gone_source.is_empty() {
            source_incoming.retain(|window| !gone_source.contains(window));
        }
        if !self.wait_for_reveal(&source_incoming, &outputs, cancelled) {
            let pending: Vec<_> = restored_source
                .iter()
                .filter(|w| self.parked.contains_key(w))
                .cloned()
                .collect();
            self.rollback_move_workspace(MoveRollback {
                moved_ws,
                moved_relocated: false,
                moved_floating_originals: &[],
                parked_displaced: Vec::new(),
                revealed_source: &restored_source,
                source_incoming_originals: &source_incoming_originals,
                source_output,
                outputs: &outputs,
            });
            if cancelled.load(Ordering::Acquire) {
                return Err(WorkerError::Cancelled);
            }
            self.rescue_blocking_modals(&pending, None, &[], None, source_output, &outputs);
            return Err(format!(
                "Workspace {moved_ws} stayed on {source_display_name} because replacement windows did not finish restoring"
            ).into());
        }

        // A window minimized or hidden while the replacement was away stays
        // set aside, as on an explicit switch (#496, #682).
        if let Some(replacement) = source_replacement {
            let set_aside = self.release_set_aside(replacement, &mut source_incoming);
            restored_source.retain(|w| !set_aside.contains(w) && source_incoming.contains(w));
        }

        let mut failed = 0;
        if let Some(replacement) = source_replacement {
            let source_layout = self.layout_workspace(replacement, source_output, cancelled);
            if cancelled.load(Ordering::Acquire) || source_layout.blocked {
                self.rollback_move_workspace(MoveRollback {
                    moved_ws,
                    moved_relocated: false,
                    moved_floating_originals: &[],
                    parked_displaced: Vec::new(),
                    revealed_source: &source_incoming,
                    source_incoming_originals: &source_incoming_originals,
                    source_output,
                    outputs: &outputs,
                });
                if cancelled.load(Ordering::Acquire) {
                    return Err(WorkerError::Cancelled);
                }
                self.rescue_blocking_modals(
                    &source_layout.unavailable,
                    Some(&restored_source),
                    &[],
                    None,
                    source_output,
                    &outputs,
                );
                return Err(format!(
                    "Workspace {moved_ws} stayed on {source_display_name} because replacement windows could not be laid out"
                ).into());
            }
            failed += source_layout.failed;
            let surviving = self.workspaces.windows(replacement);
            restored_source.retain(|w| surviving.contains(w));
        }

        // Phase 2: lay out moved_ws on the target display (beneath any
        // displaced workspace) and relocate its on-screen floating windows.
        let moved_layout = self.layout_workspace(moved_ws, target_output, cancelled);
        if cancelled.load(Ordering::Acquire) || moved_layout.blocked {
            self.rollback_move_workspace(MoveRollback {
                moved_ws,
                moved_relocated: true,
                moved_floating_originals: &[],
                parked_displaced: Vec::new(),
                revealed_source: &source_incoming,
                source_incoming_originals: &source_incoming_originals,
                source_output,
                outputs: &outputs,
            });
            if cancelled.load(Ordering::Acquire) {
                return Err(WorkerError::Cancelled);
            }
            return Err(format!(
                "Workspace {moved_ws} stayed on {source_display_name} because its windows could not be laid out on {target_display_name}"
            ).into());
        }
        failed += moved_layout.failed;

        let display_frames: Vec<_> = outputs.frames().collect();
        let mut moved_floating_originals = Vec::new();
        for window in &moved_floating {
            if self.parked.contains_key(window) {
                continue;
            }
            if cancelled.load(Ordering::Acquire) {
                self.rollback_move_workspace(MoveRollback {
                    moved_ws,
                    moved_relocated: true,
                    moved_floating_originals: &moved_floating_originals,
                    parked_displaced: Vec::new(),
                    revealed_source: &source_incoming,
                    source_incoming_originals: &source_incoming_originals,
                    source_output,
                    outputs: &outputs,
                });
                return Err(WorkerError::Cancelled);
            }
            let frame = match self.backend.frame(window) {
                Ok(frame) => self.backend.window_server_frame(window).unwrap_or(frame),
                Err(macos::WindowAccessError::Gone) => {
                    self.forget_window(moved_ws, window);
                    continue;
                }
                Err(macos::WindowAccessError::Unavailable) => {
                    self.rollback_move_workspace(MoveRollback {
                        moved_ws,
                        moved_relocated: true,
                        moved_floating_originals: &moved_floating_originals,
                        parked_displaced: Vec::new(),
                        revealed_source: &source_incoming,
                        source_incoming_originals: &source_incoming_originals,
                        source_output,
                        outputs: &outputs,
                    });
                    return Err(format!(
                        "Workspace {moved_ws} stayed on {source_display_name} because a floating window could not be moved"
                    ).into());
                }
            };
            // A float taller than a display it was carried to has its center
            // off every display; it is on the display it covers most (#403).
            if Self::display_for_frame(frame, &display_frames) != Some(source_output) {
                continue;
            }
            let target_frame = translate_frame_to_output(frame, source_output, target_output);
            moved_floating_originals.push((window.clone(), frame));
            match self.backend.set_position(window, target_frame) {
                macos::ApplyOutcome::Applied => {}
                macos::ApplyOutcome::Gone => {
                    moved_floating_originals.pop();
                    self.forget_window(moved_ws, window);
                }
                _ => {
                    self.rollback_move_workspace(MoveRollback {
                        moved_ws,
                        moved_relocated: true,
                        moved_floating_originals: &moved_floating_originals,
                        parked_displaced: Vec::new(),
                        revealed_source: &source_incoming,
                        source_incoming_originals: &source_incoming_originals,
                        source_output,
                        outputs: &outputs,
                    });
                    return Err(format!(
                        "Workspace {moved_ws} stayed on {source_display_name} because a floating window could not be moved"
                    ).into());
                }
            }
        }

        // Phase 3: park the displaced workspace's windows on the target display.
        let mut parked_displaced = Vec::new();
        for window in &displaced_outgoing {
            if cancelled.load(Ordering::Acquire) {
                self.rollback_move_workspace(MoveRollback {
                    moved_ws,
                    moved_relocated: true,
                    moved_floating_originals: &moved_floating_originals,
                    parked_displaced,
                    revealed_source: &source_incoming,
                    source_incoming_originals: &source_incoming_originals,
                    source_output,
                    outputs: &outputs,
                });
                return Err(WorkerError::Cancelled);
            }
            match self.park_window_without_dialog_capture(window, target_output, &outputs) {
                macos::ApplyOutcome::Applied => parked_displaced.push(window.clone()),
                macos::ApplyOutcome::Gone => {
                    if let Some(displaced_ws) = displaced {
                        self.forget_window(displaced_ws, window);
                    }
                }
                outcome => {
                    log_event!(
                        "move-workspace rollback: could not park {:?} ({:?})",
                        window,
                        outcome
                    );
                    self.rollback_move_workspace(MoveRollback {
                        moved_ws,
                        moved_relocated: true,
                        moved_floating_originals: &moved_floating_originals,
                        parked_displaced,
                        revealed_source: &source_incoming,
                        source_incoming_originals: &source_incoming_originals,
                        source_output,
                        outputs: &outputs,
                    });
                    return Err(format!(
                        "Workspace {moved_ws} stayed on {source_display_name} because a window could not be parked"
                    ).into());
                }
            }
        }

        // Phase 4: persist the assignment in config.toml before committing
        // in-memory state so a config save failure rolls back cleanly.
        if let Err(error) = self
            .backend
            .persist_workspace_monitor(moved_ws, &target_selector)
        {
            log_event!(
                "move-workspace rollback: could not persist config for workspace {}: {}",
                moved_ws,
                error
            );
            self.rollback_move_workspace(MoveRollback {
                moved_ws,
                moved_relocated: true,
                moved_floating_originals: &moved_floating_originals,
                parked_displaced,
                revealed_source: &source_incoming,
                source_incoming_originals: &source_incoming_originals,
                source_output,
                outputs: &outputs,
            });
            return Err(format!(
                "Workspace {moved_ws} stayed on {source_display_name} because config could not be saved: {error}"
            ).into());
        }

        self.config
            .set_workspace_monitor(moved_ws, target_selector.clone());
        self.workspaces
            .move_to_display(moved_ws, target_selector.clone(), source_replacement);
        // The target lane's own active workspace may not be the one shown: a
        // UUID selector and `secondary` can name the same display.
        if let Some(shown) =
            displaced.filter(|shown| self.workspaces.assignment(*shown) != &target_selector)
        {
            self.workspaces.set_previous(target_selector.clone(), shown);
        }
        self.workspaces
            .bring_forward(&target_display_id, target_selector);
        if let Some(replacement) = source_replacement {
            self.workspaces.show_on(&source_display_id, replacement);
            if self.workspaces.deck(replacement).is_monocle()
                && let Some(front) = self.workspaces.preferred_focus(replacement)
                && !self.backend.confirms_set_aside(&front)
            {
                self.backend.raise_window(&front);
            }
        } else {
            self.workspaces.forget_display_front(&source_display_id);
        }

        // Translate any floating window still waiting on a pending recovery frame
        // from the old display onto the new display so restore lands there (#286, #304).
        let mut restored_moved_floating = Vec::new();
        for window in &moved_floating {
            let Some(&recovery) = self.parked.get(window) else {
                continue;
            };
            let current = self
                .parked
                .summon_destination(window)
                .map(|summon| self.restore_target(summon))
                .unwrap_or(recovery);
            if Self::display_for_frame(current, &display_frames) == Some(source_output) {
                let relocated = translate_frame_to_output(current, source_output, target_output);
                let _: bool = self.record_recovery(window, relocated);
                self.parked.move_summon(window, relocated);
            }
            let outcome = self.restore_incoming_window(window, &outputs);
            if !self.backend.confirms_set_aside(window)
                && (matches!(outcome, macos::ApplyOutcome::Applied)
                    || (matches!(outcome, macos::ApplyOutcome::Unavailable)
                        && !self.inaccessible_since.contains_key(window)))
            {
                restored_moved_floating.push(window.clone());
            }
            if !matches!(
                outcome,
                macos::ApplyOutcome::Applied | macos::ApplyOutcome::Gone
            ) {
                failed += 1;
            }
        }
        self.record_parked_app_dialogs(departing_displaced, &parked_displaced);
        failed += self.reconcile_moved_workspace_modals(
            &restored_source,
            &restored_moved_floating,
            &parked_displaced,
            moved_ws,
            source_output,
            target_output,
            &outputs,
        );

        let moved_windows = self.shown_focus_candidates(moved_ws);
        let outcome = self.focus_workspace_entry(
            moved_ws,
            &moved_windows,
            reported_focused,
            frontmost_before,
            false,
            &outputs,
        );
        self.follow_pointer_for_workspace(
            super::commands::CommandOrigin::Explicit,
            moved_ws,
            target_output,
            outcome,
            &outputs,
        );
        self.persist_workspace_state_if_changed()?;
        log_event!(
            "move-workspace complete: workspace {} -> {} in {}ms",
            moved_ws,
            target_display_name,
            self.backend
                .now()
                .saturating_duration_since(move_started)
                .as_millis()
        );
        let mut status = self.status(failed, &outputs);
        status.hud = Some(self.hud_for(moved_ws, UiHudKind::Workspace, displaced, &outputs));
        Ok(status)
    }

    pub(super) fn focused_visible_workspace(
        &mut self,
        visible: &[ResolvedWorkspace],
        outputs: &macos::DisplayOutputs,
    ) -> Result<(ResolvedWorkspace, Option<crate::PhysicalWindowId>), String> {
        let focused = self.current_focus();
        self.visible_workspace_of_focus(focused, visible, outputs)
    }

    /// [`focused_visible_workspace`](Self::focused_visible_workspace) for a focus already
    /// read, settling nothing: the Desk Switcher's snapshot asks it after every command.
    pub(super) fn visible_workspace_of_focus(
        &mut self,
        focused: Option<crate::PhysicalWindowId>,
        visible: &[ResolvedWorkspace],
        outputs: &macos::DisplayOutputs,
    ) -> Result<(ResolvedWorkspace, Option<crate::PhysicalWindowId>), String> {
        // A float keeps its workspace when dragged to another display (always for a pin,
        // and for any float while Dragged Floats Follow Their Display is off), so the focused
        // display is the one it is on (#652). A shown Scratchpad window is not a float here:
        // it stays with the workspace it was summoned onto, so a toggle still hides it.
        if let Some(window) = focused.as_ref()
            && !self.parked.contains_key(window)
            && matches!(
                self.workspaces.residency(window),
                Some(crate::workspace::Residency::Floating { .. })
            )
            && let Some(resolved) = self.visible_workspace_under(window, visible)
        {
            return Ok((resolved, Some(window.clone())));
        }
        if let Some(window) = focused.as_ref()
            && let Some(resolved) = self.shown_workspace_for(window, visible, outputs)
        {
            return Ok((resolved, Some(window.clone())));
        }
        // No visible window has focus, as on an empty workspace: the one
        // switched to last is the focused one, wherever it shows.
        let last_focused = self.focus.history().current;
        visible
            .iter()
            .find(|entry| Some(entry.workspace) == last_focused)
            .or_else(|| {
                visible
                    .iter()
                    .find(|entry| entry.display_id == outputs.main().id)
            })
            .or_else(|| visible.first())
            .cloned()
            .map(|resolved| (resolved, focused))
            .ok_or_else(|| "No active workspace is available".into())
    }

    /// The visible workspace whose display holds `window`'s live frame center, counting a
    /// center in that display's menu bar or Dock strip as on it (#606).
    pub(super) fn visible_workspace_under(
        &mut self,
        window: &crate::PhysicalWindowId,
        visible: &[ResolvedWorkspace],
    ) -> Option<ResolvedWorkspace> {
        let frame = self
            .backend
            .window_server_frame(window)
            .or_else(|| self.backend.frame(window).ok())?;
        visible
            .iter()
            .find(|resolved| resolved.output.contains_center(frame))
            .or_else(|| {
                visible
                    .iter()
                    .find(|resolved| resolved.screen.contains_center(frame))
            })
            .cloned()
    }

    fn pick_source_replacement(
        &self,
        moved_ws: WorkspaceId,
        old_selector: &DisplaySelector,
        source_display_id: &str,
        outputs: &macos::DisplayOutputs,
    ) -> Option<WorkspaceId> {
        let eligible = |candidate: WorkspaceId| {
            candidate != moved_ws
                && self.workspaces.is_enabled(candidate)
                && self
                    .scope
                    .manages_selector(self.workspaces.assignment(candidate))
                && outputs.resolve(self.workspaces.assignment(candidate)).id == source_display_id
        };
        if let Some(previous) = self.workspaces.previous_for(old_selector)
            && eligible(previous)
        {
            return Some(previous);
        }
        let per_display_extra =
            self.workspaces.is_per_display() && source_display_id != outputs.main().id;
        let active_allowed = |ws: WorkspaceId| !per_display_extra || ws.letter().is_none();
        if per_display_extra {
            let preferred_source = DisplaySelector::Preferred(source_display_id.to_owned());
            if &preferred_source != old_selector
                && let Some(active) = self.workspaces.active_for(&preferred_source)
                && eligible(active)
                && active_allowed(active)
            {
                return Some(active);
            }
        }
        if let Some(source_display) = outputs
            .displays()
            .iter()
            .find(|display| display.id == source_display_id)
        {
            let source_selector = outputs.selector_for(source_display);
            if &source_selector != old_selector
                && let Some(active) = self.workspaces.active_for(&source_selector)
                && eligible(active)
                && active_allowed(active)
            {
                return Some(active);
            }
        }
        let pick_on_old = |allow_named: bool| {
            WorkspaceId::all_slots()
                .filter(|&candidate| {
                    eligible(candidate)
                        && (allow_named || candidate.letter().is_none())
                        && self.workspaces.assignment(candidate) == old_selector
                })
                .min_by_key(|&candidate| (candidate.canonical(), candidate))
        };
        let on_old = if per_display_extra {
            pick_on_old(false)
        } else {
            pick_on_old(true)
        };
        if on_old.is_some() {
            return on_old;
        }
        if let Some(active) = self
            .workspaces
            .active_lanes()
            .filter(|(selector, ws)| {
                *selector != old_selector
                    && eligible(*ws)
                    && active_allowed(*ws)
                    && outputs
                        .resolve_exact(selector)
                        .is_some_and(|display| display.id == source_display_id)
            })
            .map(|(_, ws)| ws)
            .min_by_key(|ws| (ws.canonical(), *ws))
        {
            return Some(active);
        }
        let pick_any = |allow_named: bool, exact_only: bool| {
            WorkspaceId::all_slots()
                .filter(|&candidate| {
                    eligible(candidate)
                        && (allow_named || candidate.letter().is_none())
                        && (!exact_only
                            || outputs
                                .resolve_exact(self.workspaces.assignment(candidate))
                                .is_some())
                })
                .min_by_key(|&candidate| (candidate.canonical(), candidate))
        };
        if per_display_extra {
            pick_any(false, true)
                .or_else(|| pick_any(false, false))
                .or_else(|| pick_on_old(true))
                .or_else(|| pick_any(true, true))
                .or_else(|| pick_any(true, false))
        } else {
            pick_any(true, true).or_else(|| pick_any(true, false))
        }
    }

    fn rollback_move_workspace(&mut self, state: MoveRollback<'_>) {
        self.guard_reported_focus();
        for window in state.parked_displaced {
            self.restore_window(&window);
        }
        if state.moved_relocated {
            let no_cancel = AtomicBool::new(false);
            let _ = self.layout_workspace(state.moved_ws, state.source_output, &no_cancel);
            for (window, original) in state.moved_floating_originals {
                let _: macos::ApplyOutcome = self.backend.set_position(window, *original);
            }
        }
        for window in state.revealed_source {
            if let Some(original) = state.source_incoming_originals.get(window)
                && !self.reinstate_parked(window.clone(), original)
            {
                log_event!("rollback reinstate_parked failed for {:?}", window);
            }
            let outcome =
                self.park_window_without_dialog_capture(window, state.source_output, state.outputs);
            if !matches!(
                outcome,
                macos::ApplyOutcome::Applied | macos::ApplyOutcome::Gone
            ) {
                let _: macos::ApplyOutcome =
                    self.park_from_recovery(window, state.source_output, state.outputs);
            }
            self.parked.park_issued(window, self.backend.now());
        }
    }
}

pub(super) fn translate_frame_to_output(
    frame: crate::Rect,
    source_output: crate::Rect,
    target_output: crate::Rect,
) -> crate::Rect {
    let offset_x = frame.x - source_output.x;
    let offset_y = frame.y - source_output.y;
    let max_x = target_output.x + (target_output.width - frame.width).max(0);
    let max_y = target_output.y + (target_output.height - frame.height).max(0);
    crate::Rect {
        x: (target_output.x + offset_x).clamp(target_output.x, max_x),
        y: (target_output.y + offset_y).clamp(target_output.y, max_y),
        ..frame
    }
}
