//! Publishing Settings UI state and background login/config probe updates.

use super::*;

impl MainThreadAgent {
    pub(super) fn set_drag_outline(&mut self, outline: Option<UiDragOutline>) {
        if self.last_drag_outline != outline {
            self.last_drag_outline = outline.clone();
            self.bridge.publish_drag_outline(outline);
            self.sync_focus_cues();
        }
    }

    pub(super) fn set_ghost_displays(&mut self, displays: Vec<UiGhostDisplay>) {
        self.latest_ghost_displays = displays;
        self.sync_ghost_displays();
    }

    pub(super) fn clear_ghost_displays(&mut self) {
        self.latest_ghost_displays.clear();
        self.sync_ghost_displays();
    }

    pub(super) fn sync_ghost_displays(&mut self) {
        let suppressed = !self.automatic
            || !self.accessibility
            || self.exit_intent.is_some()
            || self.command_tab_open();
        let effective = if suppressed {
            Vec::new()
        } else {
            self.latest_ghost_displays.clone()
        };
        if self.last_ghost_displays != effective {
            self.last_ghost_displays.clone_from(&effective);
            self.bridge.publish_ghost_displays(effective);
        }
    }

    pub(super) fn clear_focus_cues(&mut self) {
        self.latest_focus_cues = UiFocusCues::default();
        self.sync_focus_cues();
    }

    pub(super) fn sync_focus_cues(&mut self) {
        let suppressed = !self.automatic
            || self.exit_intent.is_some()
            || self.input.overlay_hold().is_shown()
            || self.command_tab_open();
        let effective = if suppressed {
            UiFocusCues::default()
        } else {
            let gesture_busy = self.gesture_tracker.is_dragging()
                || self.worker_gesture_in_flight
                || self.last_drag_outline.is_some()
                || self.pending_inputs.has_gesture();
            UiFocusCues {
                border: (self.focus_border && !gesture_busy)
                    .then(|| self.latest_focus_cues.border.clone())
                    .flatten(),
                dimmed_displays: if self.dim_inactive_displays {
                    self.latest_focus_cues.dimmed_displays.clone()
                } else {
                    Vec::new()
                },
            }
        };
        if self.published_focus_cues != effective {
            self.published_focus_cues = effective.clone();
            self.bridge.publish_focus_cues(effective);
        }
    }

    fn apply_settings(&mut self, settings: RuntimeSettingsSnapshot) {
        self.hud = settings.hud;
        status_item::set_hud(settings.hud);
        self.apply_shortcuts(settings.shortcuts);
        self.trackpad_swipe = settings.trackpad_swipe;
        self.swipe_fingers = settings.swipe_fingers;
        self.set_swipe_threshold(settings.swipe_threshold);
        self.trackpad_swipe_suppress_scroll = settings.trackpad_swipe_suppress_scroll;
        if settings.labs.swipe_scrub && !self.swipe_scrub {
            self.events.invalidate();
        }
        self.swipe_scrub = settings.labs.swipe_scrub;
        self.strip_swipes = settings.strip_swipes;
        self.title_rules = settings.title_rules;
        let focus_cues_changed = self.focus_border != settings.labs.focus_border
            || self.dim_inactive_displays != settings.labs.dim_inactive_displays;
        self.focus_border = settings.labs.focus_border;
        self.dim_inactive_displays = settings.labs.dim_inactive_displays;
        if focus_cues_changed {
            if self.focus_border || self.dim_inactive_displays {
                self.events.invalidate();
            }
            self.sync_focus_cues();
        }
        self.sync_swipe_monitor();
        status_item::set_visible(settings.menu_bar_icon != crate::config::MenuBarIcon::Off);
        self.focus_follows_mouse = settings.labs.focus_follows_mouse;
        self.hover.interrupt();
        self.input.set_overlay_lab(settings.labs.window_overlay);
        self.set_command_tab_lab(settings.labs.command_tab);
        if !self.command_tab_lab_enabled() && !self.swipe_scrub {
            self.bridge.clear_switcher();
        }
        self.set_pause_on_builtin_display(settings.pause_on_builtin_display);
    }

    pub(super) fn maybe_publish_ui(&mut self) {
        let mut config_changed = false;
        let mut probe_received = false;
        while let Ok(probe) = self.probe.results.try_recv() {
            probe_received = true;
            if let Some(status) = probe.launch_at_login {
                if probe.login_change_requested {
                    self.apply_launch_at_login(status);
                } else {
                    apply_login_probe(
                        &mut self.launch_at_login,
                        status,
                        status_item::set_launch_at_login,
                    );
                }
            }
            if probe.config_stamp != self.config_stamp {
                config_changed = true;
                self.config_stamp = probe.config_stamp;
                if let Some(settings) = probe.config {
                    self.apply_settings(settings);
                }
            }
        }
        let periodic = self.last_ui_refresh.elapsed() >= APPLICATION_REFRESH_INTERVAL;
        let accessibility_poll = !self.accessibility
            && (self.accessibility_requested || permission_guide::active())
            && self.last_accessibility_poll.elapsed() >= ACCESSIBILITY_POLL_INTERVAL;
        if !self.ui_dirty && !probe_received && !periodic && !accessibility_poll {
            self.poll_return_from_settings();
            return;
        }
        if periodic {
            self.last_ui_refresh = Instant::now();
            // Approval happens in System Settings; watch for it closely until then.
            if self.launch_at_login == UiLaunchAtLogin::NeedsApproval {
                self.probe.refresh_login();
            }
        }

        if accessibility_poll {
            self.last_accessibility_poll = Instant::now();
        }
        self.ui_dirty = false;
        let was_trusted = self.accessibility;
        let trusted = macos::accessibility_trusted();
        self.accessibility = trusted;
        if trusted != was_trusted {
            self.sync_ghost_displays();
        }
        status_item::set_accessibility(trusted);
        if trusted && !was_trusted {
            clear_accessibility_required_error(&mut self.last_error);
            let guide_was_active = permission_guide::active();
            permission_guide::close();
            if self.accessibility_requested || guide_was_active {
                self.accessibility_requested = false;
                self.return_from_settings.note_granted(Instant::now());
            }
        }
        if self.awaiting_accessibility
            && trusted
            && !self.automatic
            && !self.worker.is_restoring_or_pending()
            && self.exit_intent.is_none()
        {
            match self.startup_tiling.accessibility_granted() {
                TilingStart::Now => {
                    self.awaiting_accessibility = false;
                    let manual = self.setup.take_pending_manual_start();
                    self.start_automatic(manual);
                }
                TilingStart::AfterSetup => {
                    status_item::set_status("Setup in progress · tiling starts when you finish");
                }
                TilingStart::PausedAfterSkip => {
                    self.awaiting_accessibility = false;
                    let _ = self.setup.take_pending_manual_start();
                    status_item::set_status(self.paused_status());
                }
            }
        }
        self.publish_ui(config_changed);
        self.poll_return_from_settings();
    }

    fn poll_return_from_settings(&mut self) {
        if !self.return_from_settings.is_pending() {
            return;
        }
        let focus = permission_guide::settings_focus();
        if self.return_from_settings.poll(Instant::now(), focus) {
            log_event!("accessibility granted in System Settings; bringing Spaceman forward");
            if let Err(error) = (self.callbacks.open_settings)() {
                status_item::set_status(&format!("Could not open Settings: {error}"));
            }
        }
    }

    pub(super) fn publish_ui(&self, config_changed: bool) {
        self.bridge.publish(self.snapshot(), config_changed);
    }

    pub(super) fn snapshot(&self) -> UiAgentSnapshot {
        UiAgentSnapshot {
            accessibility: self.accessibility,
            automatic: self.automatic,
            hud: self.hud,
            launch_at_login: self.launch_at_login.clone(),
            update: self.updater.status(),
            active_workspaces: self.active_workspaces.clone(),
            last_error: self.last_error.clone(),
            secure_input: self.input.secure_input(),
            running_shortcuts: self
                .previous_shortcuts_run()
                .then(|| self.input.shortcuts().clone()),
            shortcut_workspaces: Some(
                self.input
                    .workspaces()
                    .iter()
                    .copied()
                    .filter(|workspace| workspace.letter().is_some())
                    .collect(),
            ),
            undo_ack: self.setup.undo_ack(),
        }
    }
}

/// Applies a fresh background login-item status probe to both the published
/// Settings snapshot and the menu bar item (when the status read succeeded).
fn apply_login_probe(
    launch_at_login: &mut UiLaunchAtLogin,
    status: Result<login_item::Status, String>,
    update_menu: impl FnOnce(login_item::Status),
) {
    if let Ok(login_status) = status {
        update_menu(login_status);
    }
    *launch_at_login = UiLaunchAtLogin::from_result(status);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_probe_updates_both_snapshot_and_menu_item() {
        let mut ui = UiLaunchAtLogin::Off;
        let mut menu = None;
        apply_login_probe(&mut ui, Ok(login_item::Status::Enabled), |s| menu = Some(s));
        assert_eq!(ui, UiLaunchAtLogin::On);
        assert_eq!(menu, Some(login_item::Status::Enabled));

        menu = None;
        apply_login_probe(&mut ui, Ok(login_item::Status::RequiresApproval), |s| {
            menu = Some(s)
        });
        assert_eq!(ui, UiLaunchAtLogin::NeedsApproval);
        assert_eq!(menu, Some(login_item::Status::RequiresApproval));

        menu = None;
        apply_login_probe(&mut ui, Ok(login_item::Status::Disabled), |s| {
            menu = Some(s)
        });
        assert_eq!(ui, UiLaunchAtLogin::Off);
        assert_eq!(menu, Some(login_item::Status::Disabled));

        menu = None;
        apply_login_probe(&mut ui, Err("unknown".into()), |s| menu = Some(s));
        assert_eq!(ui, UiLaunchAtLogin::Failed("unknown".into()));
        assert_eq!(menu, None);
    }
}
