use super::*;

mod inaccessible;
mod modal_rescue;
mod restore;
mod salvage;
mod table;
mod write;
pub(super) use salvage::load_parked_file;
pub(super) use table::{ParkRecord, ParkTable};
pub(super) use write::{ParkPlan, Relocate};

/// Accessibility lookups fail transiently, notably right after Spaceman or an
/// application launches. A window the window server still lists keeps its
/// slot for this long before an Accessibility "gone" is believed.
pub(super) const INACCESSIBLE_GRACE: Duration = Duration::from_secs(30);
/// A restore is confirmed when the window server reports the window near its
/// target. Loose on purpose: apps may clamp the exact position, while a
/// still-parked window sits a full display dimension away.
pub(super) const RESTORE_CONFIRM_TOLERANCE: i32 = 64;
/// Minimum shrink along both axes (beyond fractional HiDPI rounding) that marks
/// a WindowServer frame as a scaled Mission Control / Exposé thumbnail while
/// Accessibility keeps the window parked off-screen.
const EXPOSE_THUMBNAIL_MIN_SHRINK: i32 = 4;
/// After this many undone re-parks in a row the window's reappearance is
/// honored (re-homed) instead of fought; repeated honors exempt it from parking.
pub(super) const REPARK_ATTEMPT_LIMIT: u8 = 3;

/// Shared per-cycle context for parking decisions.
struct ParkContext<'a> {
    displays: &'a [crate::Rect],
    screens: &'a [crate::Rect],
    frontmost: &'a Option<AppInstanceId>,
    focused: &'a Option<crate::PhysicalWindowId>,
    bulk_reappeared_apps: &'a HashSet<AppInstanceId>,
    server_frames: &'a HashMap<u32, crate::Rect>,
    visible: &'a [ResolvedWorkspace],
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    pub(super) fn note_set_aside_app(&mut self, app: &AppInstanceId) {
        let now = self.backend.now();
        self.parked.note_set_aside_app(app, now);
    }

    pub(super) fn app_recently_set_aside(&mut self, app: &AppInstanceId) -> bool {
        let now = self.backend.now();
        self.parked.app_recently_set_aside(app, now)
    }

    /// Apps that have more than one parked window back on screen simultaneously
    /// (e.g. a `⌘H` bulk unhide clamping hidden-workspace siblings on screen, #787).
    fn bulk_reappeared_apps(
        &self,
        displays: &[crate::Rect],
        server_frames: &HashMap<u32, crate::Rect>,
    ) -> HashSet<AppInstanceId> {
        let mut counts = HashMap::<&AppInstanceId, usize>::new();
        for window in self.parked.keys() {
            if self.parked.awaits_display(window) || self.stays_on_screen(window) {
                continue;
            }
            if server_frames
                .get(&window.window_id)
                .is_some_and(|frame| crate::geometry::shows_on(*frame, displays))
            {
                *counts.entry(&window.app).or_insert(0) += 1;
            }
        }
        counts
            .into_iter()
            .filter(|&(_, count)| count > 1)
            .map(|(app, _)| app.clone())
            .collect()
    }

    /// Whether a parked window that reappeared on screen was intentionally
    /// summoned rather than clamped back by a background bounds restore, Space
    /// slide (#489), native fullscreen sibling (#795), or `⌘H` unhide (#787).
    /// Requires per-window focus when another window holds focus; when no
    /// focused window is reported, still honors a lone frontmost overlay unless
    /// the app is undergoing a bulk or post-hide unhide.
    fn is_intentionally_summoned(
        &mut self,
        window: &crate::PhysicalWindowId,
        frontmost: Option<&AppInstanceId>,
        focused: Option<&crate::PhysicalWindowId>,
        bulk_reappeared: bool,
    ) -> bool {
        if frontmost != Some(&window.app) || self.returned_by_space_slide(window) {
            return false;
        }
        match focused {
            Some(focused) => focused == window,
            None => !bulk_reappeared && !self.app_recently_set_aside(&window.app),
        }
    }

    /// A window observed on-screen while still recorded as parked was brought back by
    /// its app or the user. Accessibility frames can be stale right after a park, so
    /// the reappearance must be confirmed by the window server before trusting it.
    /// Fighting a genuinely reappeared window back off-screen loses, so drop the
    /// stale recovery frame and re-home the window to the workspace it reappeared on.
    pub(super) fn heal_reappeared_window(
        &mut self,
        window: &crate::ObservedWindow,
        visible: &[ResolvedWorkspace],
        server_frames: &HashMap<u32, crate::Rect>,
    ) -> Option<WorkspaceId> {
        let original = self.parked.get(&window.id).copied()?;
        if self.is_shown_column(&window.id) {
            // At home already: it shows once focus scrolls to it, and is parked again if not.
            return None;
        }
        if self.parked.awaits_display(&window.id)
            || self.parked.settling(&window.id, self.backend.now())
        {
            // The park write may still be applying inside the app; wait it out.
            return None;
        }
        // The observation may be stale; only the window server is trusted.
        let frame = server_frames.get(&window.id.window_id).copied()?;
        let target = visible
            .iter()
            .find(|resolved| resolved.output.contains_center(frame))?;
        let frontmost = self.backend.frontmost_application();
        let focused = self.backend.focused_window();
        let displays: Vec<_> = visible.iter().map(|resolved| resolved.output).collect();
        let bulk = self
            .bulk_reappeared_apps(&displays, server_frames)
            .contains(&window.id.app);
        if !self.is_intentionally_summoned(&window.id, frontmost.as_ref(), focused.as_ref(), bulk) {
            return None;
        }
        self.honor_reappearance(&window.id, frame, original, target)
    }

    /// Honor a window that will not stay parked: drop the recovery frame and
    /// re-home it to the workspace it insists on appearing on. A second honor
    /// within five minutes exempts it from further parking.
    fn honor_reappearance(
        &mut self,
        window: &crate::PhysicalWindowId,
        frame: crate::Rect,
        original: crate::Rect,
        target: &ResolvedWorkspace,
    ) -> Option<WorkspaceId> {
        let record = self.commit_unparked(window);
        log_event!(
            "heal: {:?} reappeared at {:?}; dropping recovery frame {:?}",
            window,
            frame,
            original
        );
        self.persist_removals_or_rollback(record.map(|record| (window.clone(), record)));
        if self.parked.contains_key(window) {
            return None;
        }
        let repeatedly_unparked = self.parked.note_heal(window, self.backend.now());
        let workspace = target.workspace;
        let mut joined_fullscreen = None;
        if self.workspaces.floating_workspace_of(window).is_some() {
            log_event!(
                "heal: re-home floating {:?} -> workspace {}",
                window,
                workspace
            );
            self.workspaces.own_floating(window.clone(), workspace);
        } else if let Some(source) = self.move_tiled_to(window, workspace, target.output) {
            if self.workspaces.deck(workspace).is_monocle() {
                joined_fullscreen = Some(workspace);
            }
            self.clear_fullscreen_restore_if_inactive(source);
            self.clear_relocation_evidence(source, workspace, window);
            log_event!(
                "heal: re-home tiled {:?} workspace {} -> {}",
                window,
                source,
                workspace
            );
        }
        if repeatedly_unparked {
            // The app insists on managing its saved position. Keep workspace
            // ownership and tiling, but stop trying to hide this physical
            // window across workspace switches for the rest of the session.
            log_event!(
                "parking exemption: {:?} keeps un-parking itself; leaving it visible",
                window
            );
        }
        joined_fullscreen
    }

    pub(super) fn park_inactive(
        &mut self,
        outputs: &macos::DisplayOutputs,
        visible: &[ResolvedWorkspace],
        server_frames: &HashMap<u32, crate::Rect>,
        cancelled: &AtomicBool,
        failed: &mut usize,
    ) -> Option<WorkspaceId> {
        let visible_workspaces: HashSet<_> =
            visible.iter().map(|resolved| resolved.workspace).collect();
        let mut inactive = self.workspaces.inactive_windows_except(&visible_workspaces);
        for resolved in visible {
            let hidden = self.hidden_columns(resolved.workspace, resolved.output);
            inactive.extend(
                hidden
                    .into_iter()
                    .filter(|window| self.parked.contains_key(window))
                    .map(|window| (resolved.workspace, window)),
            );
        }
        let displays = outputs.frames().collect::<Vec<_>>();
        let screens = outputs.screens();
        let frontmost = self.backend.frontmost_application();
        let focused = self.backend.focused_window();
        let bulk_reappeared_apps = self.bulk_reappeared_apps(&displays, server_frames);
        let context = ParkContext {
            displays: &displays,
            screens: &screens,
            frontmost: &frontmost,
            focused: &focused,
            bulk_reappeared_apps: &bulk_reappeared_apps,
            server_frames,
            visible,
        };
        let lost = self.displays.lost_displays().to_vec();
        let mut fullscreen_hud = None;
        // Hidden scratchpad windows intentionally have no workspace owner, so
        // re-park any background bounds reassertions here before affinity sees them.
        for window in self.workspaces.scratchpad().hidden() {
            if cancelled.load(Ordering::Acquire) {
                return fullscreen_hud;
            }
            if self.stays_on_screen(&window) {
                continue;
            }
            if let Some(original) = self.parked.get(&window).copied()
                && let Some(ws) =
                    self.repark_drifted_window(&window, original, outputs.main().frame, &context)
            {
                fullscreen_hud = Some(ws);
            }
        }
        let mut candidates = Vec::new();
        for (workspace, window) in inactive {
            if cancelled.load(Ordering::Acquire) {
                return fullscreen_hud;
            }
            // Pinned windows show on every workspace; restore_visible brings back one pinned
            // while it was parked.
            if self.stays_on_screen(&window) {
                continue;
            }
            let output = output_for(&self.workspaces, workspace, outputs);
            if let Some(original) = self.parked.get(&window).copied() {
                // A parked window the window server stopped listing closed while its app kept
                // running; forget it so its hidden workspace stops counting as occupied
                // (#553). An empty snapshot means the server could not be read, and an app
                // that quit is left to the exited-app path, which notes its departure for
                // relaunch recall.
                if !server_frames.is_empty()
                    && !server_frames.contains_key(&window.window_id)
                    && !self.parked.awaits_display(&window)
                    && self.backend.is_process_running(&window.app)
                    && matches!(
                        self.backend.frame(&window),
                        Err(macos::WindowAccessError::Gone)
                    )
                    && self.retire_confirmed_gone_window_with(
                        workspace,
                        &window,
                        Some(server_frames),
                    )
                {
                    continue;
                }
                if let Some(ws) = self.repark_drifted_window(&window, original, output, &context) {
                    fullscreen_hud = Some(ws);
                }
                continue;
            }
            let frame = match self.backend.frame(&window) {
                Ok(frame) => {
                    self.inaccessible_since.remove(&window);
                    frame
                }
                Err(macos::WindowAccessError::Gone) => {
                    if self.confirm_gone_with(&window, Some(server_frames)) {
                        log_event!(
                            "forget {:?} (workspace {}): window closed",
                            window,
                            workspace
                        );
                        self.forget_window(workspace, &window);
                    } else {
                        *failed += 1;
                    }
                    continue;
                }
                Err(macos::WindowAccessError::Unavailable) => {
                    *failed += 1;
                    continue;
                }
            };
            let frame = server_frames
                .get(&window.window_id)
                .copied()
                .unwrap_or(frame);
            let recovery = if !crate::geometry::shows_on(frame, &displays) {
                if !crate::geometry::shows_on(frame, &lost)
                    || self.backend.confirms_set_aside(&window)
                {
                    // The app keeps this window off-screen itself (or it is minimized /
                    // hidden). There is nothing to hide and no on-screen frame worth
                    // recording for recovery.
                    log_event!("park skip: {:?} already off-screen at {:?}", window, frame);
                    continue;
                }
                // A live managed window left off-screen by the display that just went
                // away still needs a clamped recovery frame on `output` and an explicit
                // park write, so Pause/Quit or returning to the workspace brings it back
                // on screen.
                crate::geometry::onto_displays(frame, &[], output)
            } else {
                frame
            };
            // A window still on screen that an `ignore` rule now matches (loaded during
            // Pause, which restored it) is released where it is, not parked (#663).
            // One left off-screen by a lost display still parks with its clamped recovery
            // frame, so Pause or its workspace brings it back where the user can see it.
            if crate::geometry::shows_on(frame, &displays)
                && self.config.has_ignore_rules()
                && self.stale_window_ignored(&window, frame) == Some(true)
            {
                log_event!("release {:?} from workspace {}: ignored", window, workspace);
                self.forget_window(workspace, &window);
                continue;
            }
            let park_output = Self::display_for_frame(frame, &displays).unwrap_or(output);
            let target =
                crate::geometry::parked_frame_clear_of(park_output, &displays, &screens, frame);
            candidates.push((workspace, window, recovery, target, frame));
        }
        if candidates.is_empty() {
            return fullscreen_hud;
        }
        self.order_back_to_front(&mut candidates, |(_, window, ..)| window.window_id);
        for (_, window, frame, ..) in &candidates {
            let display = self.recovery_display(*frame);
            self.parked.insert(window.clone(), *frame, display);
        }
        if let Err(error) = self.persist_parked() {
            for (_, window, ..) in &candidates {
                self.parked.remove(window);
            }
            *failed += candidates.len();
            log_event!("failed to persist parked windows: {error}");
            return fullscreen_hud;
        }

        let mut by_display: Vec<(crate::Rect, Vec<crate::PhysicalWindowId>)> = Vec::new();
        for (workspace, window, _, _, from) in &candidates {
            let from_display = Self::display_for_frame(*from, &displays)
                .unwrap_or_else(|| output_for(&self.workspaces, *workspace, outputs));
            if let Some((_, group)) = by_display
                .iter_mut()
                .find(|(rect, _)| *rect == from_display)
            {
                group.push(window.clone());
            } else {
                by_display.push((from_display, vec![window.clone()]));
            }
        }
        let mut all_departing = Vec::new();
        for (from_display, group) in by_display {
            all_departing.extend(self.capture_departing_app_dialogs(
                &group,
                from_display,
                None,
                outputs,
            ));
        }

        let mut restored = Vec::new();
        let mut gone_windows = Vec::new();
        let mut applied_parks = Vec::new();
        for (workspace, window, frame, target, from) in candidates {
            let record = self.parked.record(&window).cloned();
            log_event!(
                "park inactive: {:?} (workspace {}) from {:?}",
                window,
                workspace,
                frame
            );
            let mut outcome = self.backend.set_parked_position(&window, target);
            if outcome == macos::ApplyOutcome::Gone && !self.confirm_gone(&window) {
                outcome = macos::ApplyOutcome::Unavailable;
            }
            match outcome {
                macos::ApplyOutcome::Applied => {
                    self.parked
                        .park_applied_from(&window, self.backend.now(), from);
                    self.omitted_windows.remove(&window);
                    applied_parks.push(window.clone());
                    self.clear_recently_restored_if_hidden(&window.app, outputs);
                }
                macos::ApplyOutcome::Gone => {
                    restored.extend(self.parked.remove(&window).map(|r| (window.clone(), r)));
                    gone_windows.push((workspace, window));
                }
                _ => {
                    *failed += 1;
                    // Only an applied or gone restore retires the entry.
                    self.restore_window_uncommitted(&window);
                    if !self.parked.contains_key(&window) {
                        restored.extend(record.map(|record| (window, record)));
                    }
                }
            }
        }
        self.record_parked_app_dialogs(all_departing, &applied_parks);
        self.persist_removals_or_rollback(restored);
        for (workspace, window) in gone_windows {
            if !self.parked.contains_key(&window) {
                self.forget_window(workspace, &window);
            }
        }
        fullscreen_hud
    }

    /// A parked window observed on-screen in the background re-asserted its
    /// saved bounds (Electron does this on screen-parameter changes). Push it
    /// back to its parked spot; the recovery frame is already recorded. A
    /// frontmost app's window is left for heal to re-home instead.
    fn repark_drifted_window(
        &mut self,
        window: &crate::PhysicalWindowId,
        original: crate::Rect,
        output: crate::Rect,
        context: &ParkContext<'_>,
    ) -> Option<WorkspaceId> {
        if self.parked.awaits_display(window) {
            return None;
        }
        let server = context.server_frames.get(&window.window_id).copied()?;
        let now = self.backend.now();
        if !crate::geometry::shows_on(server, context.displays) {
            // Only a window that STAYED parked past the settle grace ends a
            // fight; right after a re-park write the app may still undo it.
            self.parked.stayed_parked(window, now);
            return None;
        }
        if self.backend.displays_asleep() || self.backend.screen_locked() {
            return None;
        }
        // A stale readback right after a park still shows where the window was when the
        // park was issued (not necessarily its recovery frame, which a cross-display park
        // moves). A window that turns up somewhere else while its first park settles (a
        // background unhide, #693) moved since the park; re-park it now instead of
        // leaving it on screen for the rest of the grace.
        let moved_since_park = self.parked.settling_from(window, now).is_some_and(|from| {
            !server.position_approximately_equals(from, RESTORE_CONFIRM_TOLERANCE)
        });
        let bulk = context.bulk_reappeared_apps.contains(&window.app);
        let unhide_return = bulk || self.app_recently_set_aside(&window.app);
        if (self.parked.settling(window, now) && !moved_since_park)
            || self.is_intentionally_summoned(
                window,
                context.frontmost.as_ref(),
                context.focused.as_ref(),
                bulk,
            )
        {
            return None;
        }
        if self.backend.frame(window).is_ok_and(|ax| {
            !context
                .displays
                .iter()
                .any(|display| display.contains_center(ax))
                && ((server.width <= ax.width.saturating_sub(EXPOSE_THUMBNAIL_MIN_SHRINK)
                    && server.height <= ax.height.saturating_sub(EXPOSE_THUMBNAIL_MIN_SHRINK))
                    || (server.width < original.width.saturating_sub(RESTORE_CONFIRM_TOLERANCE)
                        && server.height
                            < original.height.saturating_sub(RESTORE_CONFIRM_TOLERANCE)))
        }) {
            // Mission Control / Exposé scales parked windows into on-screen
            // thumbnails in the window server while their Accessibility
            // position stays parked off-screen.
            return None;
        }
        if !unhide_return && self.parked.reparks(window) >= REPARK_ATTEMPT_LIMIT {
            // The app undoes every park. Fighting on would flicker forever;
            // honor the reappearance instead (re-home, then exempt it from
            // parking if it keeps happening).
            log_event!(
                "re-park escalation: {:?} will not stay parked after {} attempts",
                window,
                REPARK_ATTEMPT_LIMIT
            );
            return context
                .visible
                .iter()
                .find(|resolved| resolved.output.contains_center(server))
                .and_then(|target| self.honor_reappearance(window, server, original, target));
        }
        // Park by the size the window has now; the recovery frame's may be stale.
        let park_output = Self::display_for_frame(server, context.displays).unwrap_or(output);
        let target = crate::geometry::parked_frame_clear_of(
            park_output,
            context.displays,
            context.screens,
            server,
        );
        let outcome = self.backend.set_parked_position(window, target);
        log_event!(
            "re-park: {:?} drifted back on-screen to {:?} ({:?})",
            window,
            server,
            outcome
        );
        if outcome == macos::ApplyOutcome::Applied {
            // Bulk or post-hide unhides (#787) re-park cleanly without counting
            // toward re-park escalation or a parking exemption.
            if unhide_return {
                self.parked.park_applied(window, now);
            } else {
                // Only a confirmed park write that the app later undoes proves the
                // app is fighting parking; transient Gone/Unavailable errors during
                // display reconfiguration must not escalate and adopt the window.
                self.parked.repark_applied(window, now);
            }
            self.omitted_windows.remove(window);
        } else {
            // Throttle retries of a failed re-park without incrementing `reparks`
            // so a temporarily inaccessible or clamping app does not hammer AX
            // and spam the log every cycle.
            self.parked.park_issued(window, self.backend.now());
        }
        None
    }

    /// The connected display that currently owns `frame`: its center first,
    /// then the display with the largest on-screen overlap (ignoring the
    /// one-pixel parking strip).
    pub(super) fn display_for_frame(
        frame: crate::Rect,
        displays: &[crate::Rect],
    ) -> Option<crate::Rect> {
        crate::geometry::display_for_frame(frame, displays, 1)
    }

    /// The connected display where `window` currently sits, falling back to
    /// its recorded recovery frame when it is already parked off-screen.
    pub(super) fn window_display_output(
        &mut self,
        window: &crate::PhysicalWindowId,
        outputs: &macos::DisplayOutputs,
    ) -> Option<crate::Rect> {
        let displays: Vec<_> = outputs.frames().collect();
        self.backend
            .window_server_frame(window)
            .or_else(|| self.backend.frame(window).ok())
            .and_then(|frame| Self::display_for_frame(frame, &displays))
            .or_else(|| {
                self.parked
                    .get(window)
                    .copied()
                    .and_then(|frame| Self::display_for_frame(frame, &displays))
            })
    }
}
