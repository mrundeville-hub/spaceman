use super::*;

impl MainThreadAgent {
    /// Starts automatic tiling once the worker, Accessibility, and hotkeys are available.
    ///
    /// `manual` distinguishes an explicit user resume from internal starts (Accessibility
    /// granted, setup tour finished, failed-update recovery, or auto-resume). An internal start
    /// respects `pause_on_builtin_display` immediately instead of briefly tiling on an undocked
    /// laptop or suppressing auto-pause for the session.
    ///
    /// Hotkeys may already be registered while a first-run setup tour holds
    /// tiling, so an installed set is kept rather than registered twice.
    pub(super) fn start_automatic(&mut self, manual: bool) {
        if self.worker.is_gone() {
            self.awaiting_accessibility = false;
            let _ = self.setup.take_pending_manual_start();
            self.ui_dirty = true;
            status_item::set_status("Paused · worker unavailable");
            return;
        }
        let trusted = macos::accessibility_trusted();
        self.accessibility = trusted;
        if !trusted {
            self.setup.note_pending_manual_start(manual);
            self.awaiting_accessibility = true;
            self.last_error = Some(permission_guide::required_error());
            self.ui_dirty = true;
            status_item::set_status(&permission_guide::paused_status());
            return;
        }
        let manual = self.setup.consume_manual_start(manual);
        self.awaiting_accessibility = false;
        let topology = self
            .pause_on_builtin_display
            .then(macos::display_topology)
            .flatten();
        if self
            .builtin_display
            .on_start(manual, self.pause_on_builtin_display, topology)
            == builtin_display::StartDecision::AutoPause
        {
            self.release_hotkeys();
            self.setup.clear_arrangement();
            if !is_retained_update_error(self.last_error.as_deref())
                && !is_shortcuts_not_applied_error(self.last_error.as_deref())
            {
                self.last_error = None;
            }
            self.ui_dirty = true;
            status_item::set_automatic(false);
            status_item::set_status(self.paused_status());
            log_event!("auto-paused tiling: built-in display only");
            self.bridge
                .publish_toast(UiHudToast::paused(builtin_display::TOAST_PAUSED));
            return;
        }
        if let Err(error) = self.input.start() {
            self.last_error = Some(error.clone());
            self.ui_dirty = true;
            self.worker.request_restore(RestoreKind::Restore);
            status_item::set_status(&error);
            return;
        }
        self.automatic = true;
        self.listen_for_input();
        self.sync_option_click_guard();
        self.cancelled.store(false, Ordering::Release);
        self.events.invalidate();
        self.ui_dirty = true;
        status_item::set_automatic(true);
        let status = automatic_started_status(&mut self.last_error, self.scope.automatic_status());
        status_item::set_status(status);
        self.queue_arrangement();
    }

    fn resume_ending_pause_retries(&mut self) {
        let saved_retry = controls::end_pause_retries(
            &mut self.worker,
            &mut self.next_restore_retry,
            self.exit_intent.is_some(),
        );
        // An explicit start also ends a first-run tour's hold.
        self.startup_tiling.setup_finished();
        crate::config::clear_paused_after_skip();
        self.start_automatic(true);
        if let Some(previous) = saved_retry
            && !self.automatic
        {
            controls::rearm_pause_retries(&mut self.worker, &mut self.next_restore_retry, previous);
        }
    }

    pub(super) fn drain_actions(&mut self) {
        while let Ok(action) = self.actions.try_recv() {
            if self.exit_intent.is_some() {
                match action {
                    // A logout or shutdown during any in-flight exit supersedes it: keep AppKit's
                    // termination gate pending and switch to the bounded `Terminate` path instead
                    // of calling `cancel_pending()` and aborting the user's logout or reboot.
                    Action::Terminate => {
                        if upgrade_exit_to_terminate(
                            Instant::now(),
                            &mut self.exit_intent,
                            &mut self.pending_restart,
                            &mut self.pending_quit,
                            &mut self.resume_after_update,
                        ) {
                            status_item::set_status("Terminating · restoring windows...");
                        }
                    }
                    Action::Hotkey(id) => self.input.refuse_hotkey(id, "Spaceman is quitting"),
                    _ => {}
                }
                continue;
            }
            match action {
                Action::Ui(UiAction::ToggleAutomatic) if self.automatic => {
                    self.awaiting_accessibility = false;
                    self.builtin_display.on_manual_pause();
                    self.stop_automatic_and_restore(RestoreKind::Restore);
                    status_item::set_status(if self.worker.is_busy() {
                        "Paused"
                    } else {
                        "Paused · worker unavailable"
                    });
                }
                Action::Ui(UiAction::ToggleAutomatic)
                    if self.worker.is_restoring_or_pending()
                        && (self.startup_tiling.paused_after_skip()
                            || !self.worker.is_pause_retry_due()) =>
                {
                    status_item::set_status("Restoring windows...");
                }
                Action::Ui(UiAction::ToggleAutomatic)
                    if self.startup_tiling.paused_after_skip() =>
                {
                    self.resume_via_arrange_preview();
                }
                Action::Ui(UiAction::ToggleAutomatic) => {
                    self.resume_ending_pause_retries();
                }
                Action::ResumeAutomatic
                    if self.worker.is_restoring_or_pending()
                        && !self.worker.is_pause_retry_due() =>
                {
                    status_item::set_status("Restoring windows...");
                }
                Action::ResumeAutomatic if !self.automatic => {
                    self.resume_ending_pause_retries();
                }
                Action::ResumeAutomatic => {}
                Action::Ui(UiAction::FinishSetup) => {
                    let manual = self.startup_tiling.paused_after_skip();
                    self.startup_tiling.setup_finished();
                    crate::config::clear_paused_after_skip();
                    if !self.automatic {
                        if self.worker.is_restoring_or_pending() {
                            // The normal gate starts tiling once restoration ends; leave any
                            // staged arrangement intact when finishing `Try it` mid-restore.
                            self.setup.note_pending_manual_start(manual);
                            self.awaiting_accessibility = true;
                        } else {
                            self.start_automatic(manual);
                        }
                    }
                    self.ui_dirty = true;
                }
                Action::Ui(UiAction::SkipSetup) => self.skip_setup(),
                Action::Ui(UiAction::PlanSetup) => self.want_inventory(),
                Action::Ui(UiAction::Arrange(arrangement)) => self.arrange(arrangement),
                Action::Ui(UiAction::UndoArrangement) => self.undo_arrangement(),
                Action::Ui(UiAction::OpenSettings) => {
                    if let Err(error) = (self.callbacks.open_settings)() {
                        status_item::set_status(&format!("Could not open Settings: {error}"));
                    }
                }
                Action::OpenTarget(target) => {
                    if let Some(note) = &target.diagnostic {
                        log_event!("deep link: {note}");
                    }
                    if let Err(error) = (self.callbacks.open_target)(target) {
                        status_item::set_status(&format!("Could not open Settings: {error}"));
                    }
                }
                Action::OpenSetup => {
                    if let Err(error) = (self.callbacks.open_setup)() {
                        status_item::set_status(&format!("Could not open Setup: {error}"));
                    }
                }
                Action::Ui(UiAction::OpenAccessibility) => {
                    if permission_guide::prompt_accessibility_trust() {
                        permission_guide::close();
                        self.accessibility_requested = false;
                        self.ui_dirty = true;
                    } else {
                        self.accessibility_requested = true;
                        self.last_accessibility_poll = Instant::now();
                        permission_guide::show();
                    }
                }
                Action::ToggleHud => {
                    let next = !self.hud;
                    match (self.callbacks.save_hud)(next) {
                        Ok(()) => {
                            // Leave `config_stamp` for the probe: the save keeps any hand edit
                            // already on disk, and the probe's reading of it applies the rest
                            // (shortcuts, Labs) along with this value.
                            self.hud = next;
                            status_item::set_hud(next);
                            self.publish_ui(true);
                        }
                        Err(error) => {
                            status_item::set_status(&format!(
                                "Could not change Workspace HUD: {error}"
                            ));
                        }
                    }
                }
                Action::Ui(UiAction::SetHud(enabled)) => {
                    // As for `ToggleHud`, the probe's next reading applies the whole saved file.
                    self.hud = enabled;
                    status_item::set_hud(enabled);
                    self.ui_dirty = true;
                }
                Action::Ui(UiAction::SetSwipeMode(mode)) => {
                    // As for `ToggleHud`, the probe's next reading applies the whole saved file.
                    self.trackpad_swipe = mode.is_some();
                    if let Some(fingers) = mode {
                        self.swipe_fingers = fingers;
                    }
                    self.sync_swipe_monitor();
                    self.ui_dirty = true;
                }
                Action::Ui(UiAction::SetSwipeThreshold(threshold)) => {
                    // As for `ToggleHud`, the probe's next reading applies the whole saved file.
                    self.set_swipe_threshold(threshold);
                    self.ui_dirty = true;
                }
                Action::Ui(UiAction::SetPauseOnBuiltinDisplay(enabled)) => {
                    // As for `ToggleHud`, the probe's next reading applies the whole saved file.
                    self.set_pause_on_builtin_display(enabled);
                    self.ui_dirty = true;
                }
                Action::Ui(UiAction::SetFocusLab(feature, enabled)) => {
                    match feature {
                        crate::config::LabFeature::FocusBorder => self.focus_border = enabled,
                        crate::config::LabFeature::DimInactiveDisplays => {
                            self.dim_inactive_displays = enabled;
                        }
                        _ => {}
                    }
                    if enabled {
                        self.events.invalidate();
                    }
                    self.sync_focus_cues();
                    self.ui_dirty = true;
                }
                Action::Ui(UiAction::CheckForUpdates) => {
                    self.clear_update_failed_error();
                    self.updater.check_now();
                    self.ui_dirty = true;
                }
                Action::Ui(UiAction::InstallUpdate) if !self.updater.ready() => {
                    status_item::set_status("No update is ready to install");
                }
                Action::Ui(UiAction::ConfirmUpdateSwitch) => {
                    self.clear_update_failed_error();
                    self.updater.confirm_switch();
                    self.ui_dirty = true;
                }
                Action::Ui(UiAction::DownloadUpdate) => match self.updater.open_download() {
                    Ok(()) => self.clear_update_failed_error(),
                    Err(error) => {
                        status_item::set_status(&format!("Could not open the update: {error}"));
                    }
                },
                Action::Ui(UiAction::ToggleLaunchAtLogin) => {
                    if !self.probe.toggle_login() {
                        self.apply_launch_at_login(Err("settings probe unavailable".into()));
                    }
                }
                Action::Ui(UiAction::SetLaunchAtLogin(enabled)) => {
                    if !self.probe.set_login(enabled) {
                        self.apply_launch_at_login(Err("settings probe unavailable".into()));
                    }
                }
                Action::Restart
                | Action::Ui(UiAction::Quit | UiAction::InstallUpdate)
                | Action::Terminate => {
                    let intent = match action {
                        Action::Restart => ExitIntent::Restart,
                        Action::Ui(UiAction::InstallUpdate) => ExitIntent::Update,
                        Action::Terminate => ExitIntent::Terminate,
                        _ => ExitIntent::Quit,
                    };
                    permission_guide::close();
                    let was_automatic = self.automatic;
                    self.resume_after_update = intent == ExitIntent::Update && was_automatic;
                    let now = Instant::now();
                    // Restart and update cancel at their deadline; quit and terminate exit.
                    self.pending_restart =
                        matches!(intent, ExitIntent::Restart | ExitIntent::Update)
                            .then(|| restart::PendingRestart::new(now, was_automatic));
                    self.pending_quit = matches!(intent, ExitIntent::Quit | ExitIntent::Terminate)
                        .then(|| exit::PendingQuit::new(now));
                    self.exit_intent = Some(intent);
                    self.stop_automatic_and_restore(RestoreKind::Restore);
                    if self.worker.is_busy() {
                        status_item::set_status(match intent {
                            ExitIntent::Quit => "Restoring windows...",
                            ExitIntent::Restart => "Restarting · restoring windows...",
                            ExitIntent::Update => "Update ready · restoring windows...",
                            ExitIntent::Terminate => "Terminating · restoring windows...",
                        });
                    } else {
                        self.cancel_unavailable_exit();
                    }
                }
                Action::Hotkey(id) => {
                    self.cancel_active_scrub();
                    self.hotkey_delivered(id);
                }
                Action::Key(event) => self.key_event(event),
                Action::CommandTab { backward } => self.command_tab_pressed(backward),
                Action::SwipeScrub(event, point) => self.handle_swipe_scrub(event, point),
                Action::SwitcherTap(event) => self.switcher_tap(event),
                Action::Ui(UiAction::SwitcherHover(selection)) => self.switcher_hover(selection),
                Action::Ui(UiAction::SwitcherCommit(selection)) => self.switcher_commit(selection),
                Action::Ui(UiAction::SwitcherCancel) => self.cancel_switcher(),
                Action::Ui(UiAction::SwitcherDrop(drop)) => self.switcher_drop(drop),
                Action::Ui(
                    UiAction::SwitchWorkspace(_)
                    | UiAction::Retile
                    | UiAction::MarkWrong
                    | UiAction::WindowOverlay(_),
                ) => {
                    debug_assert!(false, "worker UiActions convert to Action::Worker via From");
                }
                Action::Worker(action) => {
                    if self.automatic
                        && crate::app::input::admits_action(&action, self.swipe_fingers, || {
                            (
                                macos::mouse_down(),
                                self.mouse_was_down,
                                self.gesture_tracker.is_active(),
                            )
                        })
                    {
                        self.queue_worker_input(QueuedInput::Action(action));
                    }
                }
            }
        }
        if self.exit_intent.is_none()
            && self.pending_automatic_start
            && !self.automatic
            && !self.worker.is_restoring_or_pending()
        {
            self.pending_automatic_start = false;
            self.start_automatic(false);
        }
    }

    pub(super) fn apply_launch_at_login(&mut self, result: Result<login_item::Status, String>) {
        self.launch_at_login = UiLaunchAtLogin::from_result(result.clone());
        self.ui_dirty = true;
        match result {
            Ok(status) => {
                status_item::set_launch_at_login(status);
                if status == login_item::Status::RequiresApproval {
                    status_item::set_status("Launch at Login requires approval in System Settings");
                }
            }
            Err(error) => {
                status_item::set_status(&format!("Could not change Launch at Login: {error}"));
            }
        }
    }
}

/// Upgrades an in-flight exit (`Quit`, `Restart`, or `Update`) to
/// `ExitIntent::Terminate` so a macOS logout or shutdown stays pending instead
/// of being cancelled.
///
/// - `Quit` preserves its existing `pending_quit` deadline.
/// - `Restart` and `Update` drop `pending_restart` / `resume_after_update` and
///   arm a bounded `pending_quit` deadline; once parked windows restore, the
///   `Terminate` path still runs `install_update_on_quit()` (without relaunching
///   into logout) and replies `true` to AppKit.
/// - An existing `Terminate` stays unchanged without cancelling the pending gate.
fn upgrade_exit_to_terminate(
    now: Instant,
    exit_intent: &mut Option<ExitIntent>,
    pending_restart: &mut Option<restart::PendingRestart>,
    pending_quit: &mut Option<exit::PendingQuit>,
    resume_after_update: &mut bool,
) -> bool {
    if !matches!(
        *exit_intent,
        Some(ExitIntent::Quit | ExitIntent::Restart | ExitIntent::Update)
    ) {
        return false;
    }
    *exit_intent = Some(ExitIntent::Terminate);
    *pending_restart = None;
    *resume_after_update = false;
    pending_quit.get_or_insert_with(|| exit::PendingQuit::new(now));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminate_during_restart_or_update_upgrades_without_cancelling_logout() {
        let start = Instant::now();
        let later = start + Duration::from_secs(5);
        for intent in [ExitIntent::Restart, ExitIntent::Update] {
            let mut exit_intent = Some(intent);
            let mut pending_restart = Some(restart::PendingRestart::new(start, true));
            let mut pending_quit = None;
            let mut resume_after_update = intent == ExitIntent::Update;

            assert!(upgrade_exit_to_terminate(
                later,
                &mut exit_intent,
                &mut pending_restart,
                &mut pending_quit,
                &mut resume_after_update,
            ));
            assert_eq!(exit_intent, Some(ExitIntent::Terminate));
            assert_eq!(pending_restart, None);
            assert!(!resume_after_update);
            assert!(pending_quit.is_some());

            // The old restart deadline can no longer cancel the logout.
            let (mut worker, _rx) = exit::retrying_worker();
            let mut next_retry = Some(later + Duration::from_secs(1));
            let mut pending_auto = false;
            assert_eq!(
                restart::expire_pending_restart(
                    start + restart::RESTART_RESTORE_DEADLINE,
                    &mut pending_restart,
                    &mut exit_intent,
                    &mut next_retry,
                    &mut worker,
                    &mut pending_auto,
                ),
                None
            );
            assert_eq!(exit_intent, Some(ExitIntent::Terminate));
            assert!(!pending_auto);

            // The new quit deadline bounds the logout restore cleanly.
            assert_eq!(
                exit::expire_pending_quit(
                    later + exit::QUIT_RESTORE_DEADLINE - Duration::from_millis(1),
                    &mut pending_quit,
                    exit_intent,
                    &worker,
                ),
                None
            );
            assert_eq!(
                exit::expire_pending_quit(
                    later + exit::QUIT_RESTORE_DEADLINE,
                    &mut pending_quit,
                    exit_intent,
                    &worker,
                ),
                Some(exit::QuitExpiry::GaveUp)
            );
        }
    }

    #[test]
    fn terminate_during_quit_preserves_existing_deadline_and_duplicate_terminate_is_noop() {
        let start = Instant::now();
        let later = start + Duration::from_secs(5);
        let original = exit::PendingQuit::new(start);
        let mut exit_intent = Some(ExitIntent::Quit);
        let mut pending_restart = None;
        let mut pending_quit = Some(original);
        let mut resume_after_update = false;

        assert!(upgrade_exit_to_terminate(
            later,
            &mut exit_intent,
            &mut pending_restart,
            &mut pending_quit,
            &mut resume_after_update,
        ));
        assert_eq!(exit_intent, Some(ExitIntent::Terminate));
        assert_eq!(pending_quit, Some(original));

        // A second Terminate keeps the pending termination and deadline intact.
        assert!(!upgrade_exit_to_terminate(
            later + Duration::from_secs(2),
            &mut exit_intent,
            &mut pending_restart,
            &mut pending_quit,
            &mut resume_after_update,
        ));
        assert_eq!(exit_intent, Some(ExitIntent::Terminate));
        assert_eq!(pending_quit, Some(original));
    }
}
