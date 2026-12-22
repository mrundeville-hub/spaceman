use super::*;

impl MainThreadAgent {
    pub(super) fn tick_automatic(&mut self) {
        self.tick_hotkey_health();
        if !self.automatic {
            // Hotkey failure may have paused inside this iteration.
            return;
        }
        // `NSWorkspace` flags activations; asking LaunchServices for the
        // frontmost app on every tick cost a synchronous XPC 40 times a second.
        let check_frontmost = self.events.take_frontmost_changed()
            || self.last_frontmost_check.elapsed() >= FRONTMOST_FALLBACK_INTERVAL;
        let frontmost_changed = check_frontmost && {
            self.last_frontmost_check = Instant::now();
            let current = macos::frontmost_application();
            std::mem::replace(&mut self.frontmost_application, current)
                != self.frontmost_application
        };
        if frontmost_changed {
            self.last_activity = Instant::now();
            self.opening_until = Some(Instant::now() + WINDOW_OPENING_SETTLE);
            self.activation_refresh_at = Some(Instant::now() + APPLICATION_ACTIVATION_SETTLE);
            // Background cycles and previews yield to activation changes. Explicit
            // user commands (switch, move, focus) change the frontmost app
            // themselves; cancelling them here would abort our own work.
            if self.worker.is_interruptible_busy() {
                self.cancelled.store(true, Ordering::Release);
            }
        }
        if macos::take_active_space_changed() {
            // A desktop or fullscreen slide, or fingers that may be swiping
            // to another desktop (#513): a background cycle under way would
            // lay out both Spaces' windows together, so stop it, and retile
            // once the slide settles (#334).
            self.last_activity = Instant::now();
            self.set_drag_outline(None);
            self.clear_ghost_displays();
            self.clear_focus_cues();
            if self.worker.is_interruptible_busy() {
                self.cancelled.store(true, Ordering::Release);
            }
            let settled = Instant::now() + SPACE_TRANSITION_SETTLE;
            self.observation_recheck = Some(
                self.observation_recheck
                    .map_or(settled, |recheck| recheck.min(settled)),
            );
        }
        let activation_ready = self
            .activation_refresh_at
            .is_none_or(|refresh_at| Instant::now() >= refresh_at);
        if activation_ready && self.activation_refresh_at.take().is_some() {
            self.events.invalidate();
        }
        let mouse_down = macos::mouse_down();
        if mouse_down {
            self.last_activity = Instant::now();
        }
        let mut tick_outputs: Option<macos::DisplayOutputs> = None;
        let pointer = (mouse_down || self.mouse_was_down)
            .then(macos::mouse_position)
            .flatten();
        // Probe Mission Control on press/release edges and every
        // MISSION_CONTROL_RECHECK while held rather than 40 times a second.
        let expose_active = if mouse_down || self.mouse_was_down {
            let edge = mouse_down != self.mouse_was_down;
            let now = Instant::now();
            let due = edge
                || self
                    .last_mc_probe
                    .is_none_or(|at| now.saturating_duration_since(at) >= MISSION_CONTROL_RECHECK);
            if due {
                self.last_mc_probe = Some(now);
                if tick_outputs.is_none() {
                    tick_outputs = macos::outputs().ok();
                }
                self.last_expose_active = tick_outputs
                    .as_ref()
                    .is_some_and(|outputs| macos::mission_control_active(&outputs.screens()));
            }
            self.last_expose_active
        } else {
            self.last_expose_active = false;
            false
        };
        if expose_active {
            self.gesture_tracker.clear();
            self.worker_gesture_in_flight = false;
            self.set_drag_outline(None);
            self.clear_ghost_displays();
            self.clear_focus_cues();
            if self.worker.is_interruptible_busy() {
                self.cancelled.store(true, Ordering::Release);
            }
            let recheck = Instant::now() + MISSION_CONTROL_RECHECK;
            self.observation_recheck = Some(
                self.observation_recheck
                    .map_or(recheck, |existing| existing.min(recheck)),
            );
        } else if !self.mouse_was_down && mouse_down {
            // Core Graphics hit-testing and readback do not send synchronous
            // AX messages to another app from the main-thread input loop.
            self.gesture_tracker.begin_pressed(
                pointer.map(macos::windows_at_point).unwrap_or_default(),
                pointer,
                Some(Instant::now()),
            );
        } else if mouse_down
            && self.gesture_tracker.is_active()
            && let Some(point) = pointer
        {
            self.gesture_tracker.observe_point_at(point, Instant::now());
        }
        if !expose_active && self.mouse_was_down && !mouse_down {
            if let Some(gesture) = self
                .gesture_tracker
                .finish(macos::window_server_frame, pointer)
            {
                self.queue_worker_input(QueuedInput::Gesture(gesture));
            }
            self.events.invalidate();
            self.sync_focus_cues();
        } else if !expose_active
            && mouse_down
            && !self.worker.is_busy()
            && self.pending_inputs.is_empty()
            && self.gesture_tracker.is_active()
            && self
                .gesture_tracker
                .should_sample_frames(pointer, Instant::now())
            // One on-screen window-list copy per moved/settling preview tick, however many candidates exist.
            && let Some(frames) = macos::onscreen_window_frames().inspect(|_| {
                self.gesture_tracker.note_frames_sampled(pointer);
            })
            && let Some(gesture) = self.gesture_tracker.preview(
                |window| frames.get(&window.window_id).copied(),
                pointer,
            )
        {
            let sent = match tick_outputs.take() {
                Some(outputs) => self
                    .worker
                    .send(WorkerCommand::Gesture(gesture, true, outputs)),
                None => self
                    .worker
                    .send_with_outputs(|outputs| WorkerCommand::Gesture(gesture, true, outputs)),
            };
            if sent {
                self.worker_gesture_in_flight = true;
            }
            self.sync_focus_cues();
        }
        self.tick_hover(mouse_down || self.mouse_was_down, &mut tick_outputs);
        self.mouse_was_down = mouse_down;
        self.dispatch_pending_input_with(&mut tick_outputs);
        if !mouse_down || !self.gesture_tracker.has_drop_preview() {
            self.set_drag_outline(None);
        }
        if !mouse_down
            && !self.worker.is_busy()
            && self.pending_inputs.is_empty()
            && {
                let now = Instant::now();
                let window_created = self.events.take_window_created();
                if window_created {
                    self.opening_until = Some(now + WINDOW_OPENING_SETTLE);
                }
                let event_dirty = (window_created || activation_ready)
                    && self.events.take_dirty(self.title_rules);
                if window_created || event_dirty {
                    self.last_activity = now;
                }
                let mut cleared_for_sleep = false;
                let due = refresh_due_awake(
                    &mut self.last_refresh,
                    now,
                    fallback_refresh_interval(now.saturating_duration_since(self.last_activity)),
                    RefreshSignals {
                        window_created,
                        event_dirty,
                        recheck_due: self.observation_recheck.is_some_and(|at| now >= at),
                        activation_ready,
                    },
                    || {
                        let asleep = macos::displays_asleep() || macos::is_screen_locked();
                        if asleep {
                            cleared_for_sleep = true;
                        }
                        asleep
                    },
                );
                if cleared_for_sleep {
                    self.clear_ghost_displays();
                }
                due
            }
            && match tick_outputs.take() {
                Some(outputs) => self
                    .worker
                    .send(WorkerCommand::Action(WorkerAction::Retile, outputs)),
                None => self.worker.send_with_outputs(|outputs| {
                    WorkerCommand::Action(WorkerAction::Retile, outputs)
                }),
            }
        {
            self.last_refresh = Instant::now();
            if self
                .observation_recheck
                .is_some_and(|at| self.last_refresh >= at)
            {
                self.observation_recheck = None;
            }
        }
    }

    /// Dispatches the front pending user input to the worker if it is idle and not held by a
    /// Space slide. Called by both the 25 ms timer tick and the fast-path hotkey wake.
    pub(super) fn dispatch_pending_input(&mut self) {
        let mut outputs = None;
        self.dispatch_pending_input_with(&mut outputs);
    }

    fn dispatch_pending_input_with(&mut self, tick_outputs: &mut Option<macos::DisplayOutputs>) {
        if self.worker.is_busy() || (self.pending_inputs.is_empty() && !self.retile_before_input) {
            return;
        }
        let now = Instant::now();
        let mut hold_until = macos::last_mission_control()
            .map(|at| at + MISSION_CONTROL_SETTLE)
            .max(self.space_hold_until);
        let space_changed = macos::last_active_space_change();
        let space_gesture = macos::last_space_gesture();
        let mut held = self.pending_inputs.front().and_then(|input| {
            held_by_space_change(input, space_changed, space_gesture, hold_until, now)
        });
        // Focused-window commands have no Mission Control check on the worker;
        // probe live right before dispatching one whenever no existing hold
        // already blocks it (#869).
        if held.is_none()
            && self.pending_inputs.front().is_some_and(is_focused_command)
            && hold_until.is_none_or(|until| now >= until)
        {
            if tick_outputs.is_none() {
                *tick_outputs = macos::outputs().ok();
            }
            if tick_outputs
                .as_ref()
                .is_some_and(|outputs| macos::mission_control_active(&outputs.screens()))
            {
                hold_until = macos::last_mission_control()
                    .map(|at| at + MISSION_CONTROL_SETTLE)
                    .max(self.space_hold_until);
                held = self.pending_inputs.front().and_then(|input| {
                    held_by_space_change(input, space_changed, space_gesture, hold_until, now)
                });
            }
        }
        if held.is_some() {
            // A command on the focused window waits out the Space slide's
            // layout hold, or a desktop swipe's before macOS reports it, then
            // runs after a retile binds the arriving desktop's windows (#770, #777).
            self.retile_before_input = true;
        } else if self.retile_before_input {
            self.cancelled.store(false, Ordering::Release);
            let sent = match tick_outputs.take() {
                Some(outputs) => self
                    .worker
                    .send(WorkerCommand::Action(WorkerAction::Retile, outputs)),
                None => self.worker.send_with_outputs(|outputs| {
                    WorkerCommand::Action(WorkerAction::Retile, outputs)
                }),
            };
            if sent {
                self.retile_before_input = false;
                self.last_refresh = Instant::now();
            }
        } else if let Some(input) = self.pending_inputs.front().cloned() {
            self.cancelled.store(false, Ordering::Release);
            let is_gesture = matches!(input, QueuedInput::Gesture(_));
            let switch = switch_target(&input);
            let hover = match &input {
                QueuedInput::Action(WorkerAction::FocusHovered { point, .. }) => Some(*point),
                _ => None,
            };
            let build = |outputs| match input {
                QueuedInput::Action(action) => WorkerCommand::Action(action, outputs),
                QueuedInput::Gesture(gesture) => WorkerCommand::Gesture(gesture, false, outputs),
            };
            let sent = match tick_outputs.take() {
                Some(outputs) => self.worker.send(build(outputs)),
                None => self.worker.send_with_outputs(build),
            };
            if sent {
                self.worker_gesture_in_flight = is_gesture;
                self.switch_in_flight = switch;
                if let Some(point) = hover {
                    self.hover.dispatched(point);
                }
                self.pending_inputs.pop();
            }
        }
    }

    /// Suggested `NSTimer` leeway for the next tick so macOS can coalesce idle wakeups
    /// while keeping live gestures, scrubs, overlays, and in-flight work responsive.
    #[must_use]
    pub fn timer_tolerance(&self) -> Duration {
        let now = Instant::now();
        let restore_or_exit = self.worker.is_busy()
            || self.worker.is_restoring_or_pending()
            || self.exit_intent.is_some()
            || self.pending_restart.is_some()
            || self.pending_quit.is_some()
            || self.next_restore_retry.is_some();
        let automatic_interactive = self.automatic && {
            let overlay = self.input.overlay_hold();
            !self.pending_inputs.is_empty()
                || self.retile_before_input
                || self.mouse_was_down
                || self.gesture_tracker.is_active()
                || self.worker_gesture_in_flight
                || self.active_scrub.is_some()
                || self.strip_swipe.is_some()
                || self.command_tab.switcher.is_active()
                || overlay.is_armed()
                || overlay.is_shown()
                || self.activation_refresh_at.is_some()
                || self.observation_recheck.is_some()
                || self.opening_until.is_some_and(|until| now < until)
                || self.cancelled_retry_until.is_some_and(|until| now < until)
        };
        let recent_activity = now.saturating_duration_since(self.last_activity) < RECENT_ACTIVITY;
        select_timer_tolerance(
            self.automatic,
            restore_or_exit,
            automatic_interactive,
            recent_activity,
            self.focus_follows_mouse,
        )
    }

    /// How long the host waits before the next tick, given this tick's `timer_tolerance`.
    #[must_use]
    pub fn tick_interval(&self, tolerance: Duration) -> Duration {
        select_tick_interval(tolerance, macos::since_any_input)
    }
}

fn select_tick_interval(tolerance: Duration, since_input: impl FnOnce() -> Duration) -> Duration {
    if tolerance == IDLE_TIMER_TOLERANCE && since_input() >= RECENT_ACTIVITY {
        IDLE_TICK_INTERVAL
    } else {
        TICK_INTERVAL
    }
}

/// Small leeway during active tiling outside live gestures or overlays (20% of
/// `TICK_INTERVAL`, above Apple's 10% guideline for repeating timers).
const ACTIVE_TIMER_TOLERANCE: Duration = Duration::from_millis(5);
/// Maximum leeway CoreFoundation applies to a repeating `NSTimer` (`interval / 2`,
/// 12.5 ms for a 25 ms tick). Used while idle or paused; global hotkeys still wake
/// the main run loop immediately via `CFRunLoopSource`.
const IDLE_TIMER_TOLERANCE: Duration = Duration::from_micros(12_500);

const fn select_timer_tolerance(
    automatic: bool,
    restore_or_exit: bool,
    automatic_interactive: bool,
    recent_activity: bool,
    focus_follows_mouse: bool,
) -> Duration {
    if restore_or_exit || (automatic && automatic_interactive) {
        Duration::ZERO
    } else if automatic && (recent_activity || focus_follows_mouse) {
        ACTIVE_TIMER_TOLERANCE
    } else {
        IDLE_TIMER_TOLERANCE
    }
}

#[derive(Clone, Copy)]
struct RefreshSignals {
    window_created: bool,
    event_dirty: bool,
    recheck_due: bool,
    activation_ready: bool,
}

/// Decides whether the automatic loop should dispatch a background retile on this tick,
/// skipping periodic fallback Accessibility snapshots while every display is asleep
/// (closed lid, display sleep, or background dark wake). When displays are asleep,
/// `last_refresh` advances to `now` so `displays_asleep` is probed at most once per
/// fallback interval; `NSWorkspaceScreensDidWakeNotification` marks `event_dirty` so
/// waking displays still triggers a retile on the very next tick.
fn refresh_due_awake(
    last_refresh: &mut Instant,
    now: Instant,
    fallback_interval: Duration,
    signals: RefreshSignals,
    displays_asleep: impl FnOnce() -> bool,
) -> bool {
    if refresh_due(
        signals.window_created,
        signals.event_dirty,
        signals.recheck_due,
        signals.activation_ready,
    ) {
        return true;
    }
    let fallback_elapsed = now.saturating_duration_since(*last_refresh) >= fallback_interval;
    if !(signals.activation_ready && fallback_elapsed) {
        return false;
    }
    if displays_asleep() {
        *last_refresh = now;
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    const IDLE_READY: RefreshSignals = RefreshSignals {
        window_created: false,
        event_dirty: false,
        recheck_due: false,
        activation_ready: true,
    };

    #[test]
    fn fallback_retile_throttles_sleep_probes_and_retiles_immediately_on_wake() {
        let probes = Cell::new(0usize);
        let asleep = Cell::new(true);
        let probe = || {
            probes.set(probes.get() + 1);
            asleep.get()
        };
        let fallback = IDLE_FALLBACK_REFRESH_INTERVAL;
        let start = Instant::now();
        let mut last_refresh = start;

        // First elapsed fallback while displays sleep: probes once and advances `last_refresh`.
        let t1 = start + fallback;
        assert!(!refresh_due_awake(
            &mut last_refresh,
            t1,
            fallback,
            IDLE_READY,
            probe
        ));
        assert_eq!(probes.get(), 1);
        assert_eq!(last_refresh, t1);

        // Subsequent ticks inside the next fallback interval do NOT re-probe `displays_asleep`.
        assert!(!refresh_due_awake(
            &mut last_refresh,
            t1 + TICK_INTERVAL,
            fallback,
            IDLE_READY,
            probe
        ));
        assert!(!refresh_due_awake(
            &mut last_refresh,
            t1 + fallback - Duration::from_millis(1),
            fallback,
            IDLE_READY,
            probe
        ));
        assert_eq!(probes.get(), 1);

        // Once the fallback interval elapses again, probe once more while still asleep.
        let t2 = t1 + fallback;
        assert!(!refresh_due_awake(
            &mut last_refresh,
            t2,
            fallback,
            IDLE_READY,
            probe
        ));
        assert_eq!(probes.get(), 2);
        assert_eq!(last_refresh, t2);

        // Wake invalidation (`NSWorkspaceScreensDidWakeNotification` -> `event_dirty`)
        // retiles immediately without waiting for the next fallback or probing sleep.
        let wake_tick = t2 + TICK_INTERVAL;
        assert!(refresh_due_awake(
            &mut last_refresh,
            wake_tick,
            fallback,
            RefreshSignals {
                event_dirty: true,
                ..IDLE_READY
            },
            probe
        ));
        assert_eq!(probes.get(), 2);

        // Even without a wake notification, the next fallback tick detects wake and retiles
        // without advancing `last_refresh` until the caller sends the retile.
        asleep.set(false);
        let t3 = t2 + fallback;
        assert!(refresh_due_awake(
            &mut last_refresh,
            t3,
            fallback,
            IDLE_READY,
            probe
        ));
        assert_eq!(probes.get(), 3);
        assert_eq!(last_refresh, t2);
    }

    #[test]
    fn refresh_due_awake_avoids_sleep_probe_when_fallback_not_decisive() {
        let never_called = || -> bool { panic!("displays_asleep should not be probed") };
        let fallback = IDLE_FALLBACK_REFRESH_INTERVAL;
        let start = Instant::now();
        let mut last_refresh = start;
        let due = start + fallback;

        assert!(!refresh_due_awake(
            &mut last_refresh,
            start + TICK_INTERVAL,
            fallback,
            IDLE_READY,
            never_called
        ));
        assert!(!refresh_due_awake(
            &mut last_refresh,
            due,
            fallback,
            RefreshSignals {
                activation_ready: false,
                ..IDLE_READY
            },
            never_called
        ));
        assert!(refresh_due_awake(
            &mut last_refresh,
            start,
            fallback,
            RefreshSignals {
                window_created: true,
                activation_ready: false,
                ..IDLE_READY
            },
            never_called
        ));
        assert!(refresh_due_awake(
            &mut last_refresh,
            due,
            fallback,
            RefreshSignals {
                event_dirty: true,
                ..IDLE_READY
            },
            never_called
        ));
        assert!(refresh_due_awake(
            &mut last_refresh,
            due,
            fallback,
            RefreshSignals {
                recheck_due: true,
                ..IDLE_READY
            },
            never_called
        ));
    }

    #[test]
    fn timer_tolerance_relaxes_when_idle_or_paused_and_tightens_when_interactive() {
        assert_eq!(
            select_timer_tolerance(true, true, false, false, false),
            Duration::ZERO
        );
        assert_eq!(
            select_timer_tolerance(true, false, true, false, false),
            Duration::ZERO
        );
        // Restoration and exit work keep 0 ms tolerance even while paused.
        assert_eq!(
            select_timer_tolerance(false, true, false, false, false),
            Duration::ZERO
        );
        // Paused never pins tolerance to 0 ms for stale automatic-only flags.
        assert_eq!(
            select_timer_tolerance(false, false, true, true, true),
            IDLE_TIMER_TOLERANCE
        );
        assert_eq!(
            select_timer_tolerance(true, false, false, true, false),
            ACTIVE_TIMER_TOLERANCE
        );
        assert_eq!(
            select_timer_tolerance(true, false, false, false, true),
            ACTIVE_TIMER_TOLERANCE
        );
        assert_eq!(
            select_timer_tolerance(true, false, false, false, false),
            IDLE_TIMER_TOLERANCE
        );
        assert_eq!(
            select_timer_tolerance(false, false, false, false, false),
            IDLE_TIMER_TOLERANCE
        );
        assert!(IDLE_TIMER_TOLERANCE <= TICK_INTERVAL / 2);
    }

    #[test]
    fn ticks_slow_down_only_when_nothing_runs_and_nobody_touches_the_mac() {
        let interval = |tolerance, since_input| select_tick_interval(tolerance, || since_input);
        assert_eq!(
            interval(IDLE_TIMER_TOLERANCE, RECENT_ACTIVITY),
            IDLE_TICK_INTERVAL
        );
        assert_eq!(
            interval(IDLE_TIMER_TOLERANCE, Duration::from_secs(1)),
            TICK_INTERVAL
        );
        for tolerance in [Duration::ZERO, ACTIVE_TIMER_TOLERANCE] {
            assert_eq!(interval(tolerance, Duration::MAX), TICK_INTERVAL);
        }
    }
}
