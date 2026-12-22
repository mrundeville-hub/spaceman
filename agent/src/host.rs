//! Single-process macOS Rune host: runs Rune's AppKit event loop on the main
//! thread alongside the native status item, updater, AppKit termination gate,
//! a zero-polling `CFRunLoopSource` fast-path wake for global hotkeys, and a
//! 25 ms `NSTimer` periodic pump in `NSRunLoopCommonModes`, slowed while the Mac is idle.

#![allow(unsafe_code)]

use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    ptr::{self, NonNull},
    sync::Arc,
    time::Duration,
};

use block2::RcBlock;
use objc2::{
    MainThreadMarker,
    rc::{Retained, autoreleasepool},
};
use objc2_app_kit::NSApplication;
use objc2_core_foundation::{
    CFRetained, CFRunLoop, CFRunLoopSource, CFRunLoopSourceContext, kCFRunLoopCommonModes,
};
use objc2_foundation::{NSDate, NSRunLoop, NSRunLoopCommonModes, NSTimer};
use spaceman::app::{HostCallbacks, MainThreadAgent, PreparedAgent, TICK_INTERVAL, TickOutcome};

use crate::Ui;

struct Launch {
    prepared: PreparedAgent,
    window: rune::AppHandle<Ui>,
    setup_tour_open: bool,
}

/// Version-0 `CFRunLoopSource` installed on a run loop so hotkeys wake the loop immediately
/// without waiting for the 25 ms `NSTimer`.
struct WakeSource {
    run_loop: CFRetained<CFRunLoop>,
    source: CFRetained<CFRunLoopSource>,
}

impl WakeSource {
    fn install_on(
        run_loop: CFRetained<CFRunLoop>,
        perform: unsafe extern "C-unwind" fn(*mut c_void),
    ) -> Result<Self, String> {
        let mut context = CFRunLoopSourceContext {
            version: 0,
            info: ptr::null_mut(),
            retain: None,
            release: None,
            copyDescription: None,
            equal: None,
            hash: None,
            schedule: None,
            cancel: None,
            perform: Some(perform),
        };
        // SAFETY: `context` is a valid version-0 `CFRunLoopSourceContext` with null `info` and
        // `perform` pointing to a static C-unwind function. `CFRunLoopSourceCreate` copies the
        // context struct during creation.
        let source = unsafe { CFRunLoopSource::new(None, 0, &raw mut context) }
            .ok_or_else(|| "could not create fast-path run loop source".to_owned())?;
        // SAFETY: `kCFRunLoopCommonModes` is a static Core Foundation mode constant.
        run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
        Ok(Self { run_loop, source })
    }

    #[cfg(test)]
    fn signal(&self) {
        self.source.signal();
        self.run_loop.wake_up();
    }
}

impl Drop for WakeSource {
    fn drop(&mut self) {
        // SAFETY: `kCFRunLoopCommonModes` is a static Core Foundation mode constant.
        self.run_loop
            .remove_source(Some(&self.source), unsafe { kCFRunLoopCommonModes });
        self.source.invalidate();
    }
}

/// Owns the main run loop's fast-path `WakeSource` and clears thread-local wake state on drop.
struct MainWake {
    _source: WakeSource,
}

impl MainWake {
    fn install() -> Result<Self, String> {
        let main =
            CFRunLoop::main().ok_or_else(|| "the main run loop is unavailable".to_owned())?;
        let wake = WakeSource::install_on(main, wake_perform)?;
        FAST_WAKE.with(|slot| *slot.borrow_mut() = Some(wake.source.clone()));
        Ok(Self { _source: wake })
    }
}

impl Drop for MainWake {
    fn drop(&mut self) {
        FAST_WAKE.with(|slot| *slot.borrow_mut() = None);
        FAST_WAKE_DEFERRED.with(|deferred| deferred.set(false));
    }
}

struct PumpState {
    agent: MainThreadAgent,
    window: rune::AppHandle<Ui>,
    timer: Retained<NSTimer>,
    timer_tolerance: Duration,
    tick_interval: Duration,
    _wake: MainWake,
}

impl Drop for PumpState {
    fn drop(&mut self) {
        self.timer.invalidate();
    }
}

thread_local! {
    static LAUNCH: RefCell<Option<Launch>> = const { RefCell::new(None) };
    static PUMP: RefCell<Option<PumpState>> = const { RefCell::new(None) };
    static FAST_WAKE: RefCell<Option<CFRetained<CFRunLoopSource>>> = const { RefCell::new(None) };
    /// Set if the fast-path `CFRunLoopSource` fires while `PUMP` is already mutably borrowed
    /// (for example inside a nested AppKit run loop). Re-signaled once the outer borrow ends.
    static FAST_WAKE_DEFERRED: Cell<bool> = const { Cell::new(false) };
    static STARTUP_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Settings › Shortcuts is recording a chord; the next tick holds the hotkeys off.
    static RECORDING_SHORTCUT: Cell<bool> = const { Cell::new(false) };
    /// The setup tour's Try it step is showing; each tick its window is key holds the hotkeys off.
    static PRACTICING_SHORTCUTS: Cell<bool> = const { Cell::new(false) };
    /// A `[shortcuts]` table Settings just saved, for the next tick to register.
    static SAVED_SHORTCUTS: RefCell<Option<spaceman::shortcuts::Shortcuts>> =
        const { RefCell::new(None) };
}

/// Holds the global hotkeys off while Settings › Shortcuts records a chord, so pressing one
/// reaches the recorder instead of moving windows. The agent takes it on its next tick, outside
/// any Rune callback.
pub fn set_shortcut_recording(recording: bool) {
    RECORDING_SHORTCUT.with(|slot| slot.set(recording));
}

/// Holds the global hotkeys off while the setup tour's Try it step is showing and its window has
/// the keyboard, so the step's shortcuts drive its miniature desktop instead of the real
/// windows. With another window in front the shortcuts work as usual.
pub fn set_shortcut_practice(practicing: bool) {
    PRACTICING_SHORTCUTS.with(|slot| slot.set(practicing));
}

/// Whether the Settings window, which the setup tour draws in, is the key window.
fn setup_window_is_key() -> bool {
    MainThreadMarker::new().is_some_and(|mtm| {
        NSApplication::sharedApplication(mtm)
            .keyWindow()
            .is_some_and(|window| window.title().to_string() == "Spaceman")
    })
}

/// Registers a `[shortcuts]` table Settings saved, without waiting for the config probe.
pub fn shortcuts_saved(shortcuts: spaceman::shortcuts::Shortcuts) {
    SAVED_SHORTCUTS.with(|slot| *slot.borrow_mut() = Some(shortcuts));
}

pub fn bring_window_forward(window: &rune::AppHandle<Ui>) {
    window.set_dock_icon(true);
    if let Some(mtm) = MainThreadMarker::new() {
        move_settings_to_active_space(mtm);
        NSApplication::sharedApplication(mtm).activate();
    }
    window.open();
}

/// Lets an already-open Settings window come to the desktop (Space) in use when Spaceman
/// activates, instead of macOS switching to the desktop it was left on. A window not yet
/// created opens on the active desktop anyway.
fn move_settings_to_active_space(mtm: MainThreadMarker) {
    use objc2_app_kit::NSWindowCollectionBehavior;
    for window in NSApplication::sharedApplication(mtm).windows().iter() {
        // The HUD's panels keep their own behavior; only the titled Settings window moves.
        if window.title().to_string() != "Spaceman" {
            continue;
        }
        let behavior = window.collectionBehavior();
        if !behavior.contains(NSWindowCollectionBehavior::MoveToActiveSpace) {
            window.setCollectionBehavior(behavior | NSWindowCollectionBehavior::MoveToActiveSpace);
        }
    }
}

/// Keeps the setup window above other apps' windows without activating it, so the Try it
/// step stays in view while its shortcuts bring real windows forward. Off puts it back.
pub fn float_setup_window(floating: bool) {
    use objc2_app_kit::{NSFloatingWindowLevel, NSNormalWindowLevel};
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let level = if floating {
        NSFloatingWindowLevel
    } else {
        NSNormalWindowLevel
    };
    for window in NSApplication::sharedApplication(mtm).windows().iter() {
        // The HUD's panels keep their own level; only the titled Settings window moves.
        let ours = window.title().to_string() == "Spaceman";
        if ours && window.level() != level && (floating || window.level() == NSFloatingWindowLevel)
        {
            window.setLevel(level);
        }
    }
}

fn launch_links() -> Vec<spaceman::deep_link::DeepLink> {
    std::env::args()
        .skip(1)
        .filter(|arg| arg.contains("://"))
        .filter_map(|arg| match spaceman::deep_link::parse_url(&arg) {
            Ok(link) => Some(link),
            Err(error) => {
                let line = format!("spaceman: ignored launch deep link ({error})\n");
                drop(std::io::Write::write_all(
                    &mut std::io::stderr().lock(),
                    line.as_bytes(),
                ));
                None
            }
        })
        .collect()
}

pub fn run() -> Result<(), String> {
    let links = launch_links();
    let (prepared, bridge) = match spaceman::app::prepare() {
        Ok(ready) => ready,
        Err(error) => {
            // If another Spaceman agent already owns control.sock, hand off any
            // launch deep links to the running instance and exit cleanly.
            if !links.is_empty() {
                let mut forwarded = false;
                for link in &links {
                    if spaceman::control::send(&["open".into(), link.canonical_url()]).is_ok() {
                        forwarded = true;
                    }
                }
                if forwarded {
                    return Ok(());
                }
            }
            return Err(error);
        }
    };
    let initial_target = links.last().map(spaceman::deep_link::DeepLink::resolve);
    let accessibility = spaceman::macos::accessibility_trusted();
    let initial_tour = crate::onboarding::launch_step(accessibility);
    let open_at_launch = initial_tour.is_some() || !accessibility || initial_target.is_some();
    let mut app = crate::live_app(bridge, initial_tour, accessibility, initial_target)
        .args(Vec::new())
        .accessory();
    app = if open_at_launch {
        app.keep_running()
    } else {
        app.windowless()
    };
    let window = app.handle();
    if open_at_launch {
        window.set_dock_icon(true);
    }
    LAUNCH.with(|slot| {
        *slot.borrow_mut() = Some(Launch {
            prepared,
            window: window.clone(),
            setup_tour_open: initial_tour.is_some(),
        });
    });
    window.update_if(|_, _| {
        start_main_thread();
        false
    });
    let run_result = app.try_run();
    drop(PUMP.with(|slot| slot.borrow_mut().take()));
    if let Some(error) = STARTUP_ERROR.with(|slot| slot.borrow_mut().take()) {
        return Err(error);
    }
    run_result
}

fn signal_fast_wake() {
    FAST_WAKE.with(|slot| {
        if let Ok(guard) = slot.try_borrow()
            && let Some(source) = guard.as_ref()
        {
            source.signal();
            if let Some(main) = CFRunLoop::main() {
                main.wake_up();
            }
        }
    });
}

unsafe extern "C-unwind" fn wake_perform(_info: *mut c_void) {
    autoreleasepool(|_| run_pump(true));
}

fn start_main_thread() {
    let Some(Launch {
        prepared,
        window,
        setup_tour_open,
    }) = LAUNCH.with(|slot| slot.borrow_mut().take())
    else {
        return;
    };
    let wake = match MainWake::install() {
        Ok(wake) => wake,
        Err(error) => {
            STARTUP_ERROR.with(|slot| *slot.borrow_mut() = Some(error));
            spaceman::app::allow_immediate_termination();
            window.quit();
            return;
        }
    };
    let settings_window = window.clone();
    let target_window = window.clone();
    let setup_window = window.clone();
    let arrange_window = window.clone();
    let callbacks = HostCallbacks {
        open_settings: Box::new(move || {
            bring_window_forward(&settings_window);
            Ok(())
        }),
        open_target: Box::new(move |target| {
            target_window.update_if(move |ui, tx| {
                // A pane change lands in one frame (`Ui::switch_pane`).
                tx.instant();
                ui.open_target(target);
                true
            });
            bring_window_forward(&target_window);
            Ok(())
        }),
        open_setup: Box::new(move || {
            setup_window.update_if(|ui, _| {
                ui.start_tour();
                true
            });
            bring_window_forward(&setup_window);
            Ok(())
        }),
        open_arrange: Box::new(move || {
            arrange_window.update_if(|ui, _| {
                ui.open_arrange_preview();
                true
            });
            bring_window_forward(&arrange_window);
            Ok(())
        }),
        save_hud: Box::new(|enabled| {
            let mut doc = crate::rules::Doc::load();
            doc.edit_and_save(|doc| {
                doc.set_hud(enabled);
                Ok(())
            })
        }),
        wake_main_loop: Arc::new(signal_fast_wake),
    };
    let agent = match prepared.start_main_thread(callbacks, setup_tour_open) {
        Ok(agent) => agent,
        Err(error) => {
            STARTUP_ERROR.with(|slot| *slot.borrow_mut() = Some(error));
            spaceman::app::allow_immediate_termination();
            window.quit();
            return;
        }
    };
    let block = RcBlock::new(|_: NonNull<NSTimer>| {
        autoreleasepool(|_| run_pump(false));
    });
    let timer_tolerance = agent.timer_tolerance();
    // SAFETY: Scheduled on the main thread's run loop; the block touches only main-thread state.
    let timer = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_repeats_block(
            TICK_INTERVAL.as_secs_f64(),
            true,
            &block,
        )
    };
    timer.setTolerance(timer_tolerance.as_secs_f64());
    // Keep pumping while the status-bar menu tracks pointer input.
    // SAFETY: `mainRunLoop` and `NSRunLoopCommonModes` are valid on the main thread.
    unsafe {
        NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
    }
    PUMP.with(|slot| {
        *slot.borrow_mut() = Some(PumpState {
            agent,
            window,
            timer,
            timer_tolerance,
            tick_interval: TICK_INTERVAL,
            _wake: wake,
        });
    });
}

enum PumpAttempt {
    Reentered,
    Ran(Option<TickOutcome>),
}

fn run_pump(fast_only: bool) {
    let attempt = PUMP.with(|slot| {
        let Ok(mut guard) = slot.try_borrow_mut() else {
            if fast_only {
                FAST_WAKE_DEFERRED.with(|deferred| deferred.set(true));
            }
            return PumpAttempt::Reentered;
        };
        let Some(state) = guard.as_mut() else {
            return PumpAttempt::Ran(None);
        };
        let recording = RECORDING_SHORTCUT.with(Cell::get);
        let practicing = PRACTICING_SHORTCUTS.with(Cell::get) && setup_window_is_key();
        let saved =
            SAVED_SHORTCUTS.with(|slot| slot.try_borrow_mut().ok().and_then(|mut s| s.take()));
        // A table saved by the recorder registers before the recording's hold ends, so
        // the hotkeys come back once, with the new chord.
        if let Some(shortcuts) = saved {
            state.agent.apply_shortcuts(shortcuts);
        }
        state.agent.hold_hotkeys(recording, practicing);
        let outcome = if fast_only {
            state.agent.drain_fast_actions()
        } else {
            state.agent.tick()
        };
        let tolerance = state.agent.timer_tolerance();
        if tolerance != state.timer_tolerance {
            state.timer.setTolerance(tolerance.as_secs_f64());
            state.timer_tolerance = tolerance;
        }
        let interval = state.agent.tick_interval(tolerance);
        // The timer repeats at `TICK_INTERVAL`; a longer wait is set anew on every tick.
        if interval != TICK_INTERVAL || state.tick_interval != TICK_INTERVAL {
            let next = NSDate::dateWithTimeIntervalSinceNow(interval.as_secs_f64());
            state.timer.setFireDate(&next);
            state.tick_interval = interval;
        }
        PumpAttempt::Ran(Some(outcome))
    });
    let PumpAttempt::Ran(outcome) = attempt else {
        return;
    };
    if handle_outcome(outcome) {
        return;
    }
    if FAST_WAKE_DEFERRED.with(|deferred| deferred.replace(false)) {
        signal_fast_wake();
    }
}

fn handle_outcome(outcome: Option<TickOutcome>) -> bool {
    match outcome {
        Some(TickOutcome::Continue) | None => false,
        Some(TickOutcome::Quit) => {
            if let Some(state) = PUMP.with(|slot| slot.borrow_mut().take()) {
                let window = state.window.clone();
                drop(state);
                window.quit();
            }
            true
        }
        Some(TickOutcome::TerminateAppKit) => {
            if let Some(state) = PUMP.with(|slot| slot.borrow_mut().take()) {
                drop(state);
            }
            spaceman::app::finish_appkit_termination();
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant},
    };

    use objc2_core_foundation::kCFRunLoopDefaultMode;

    use super::*;

    static TEST_PERFORM_COUNT: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C-unwind" fn test_perform(_info: *mut c_void) {
        TEST_PERFORM_COUNT.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn wake_source_wakes_run_loop_without_waiting_for_timer() {
        let run_loop = CFRunLoop::current().expect("current thread has a CFRunLoop");
        let wake = WakeSource::install_on(run_loop, test_perform).expect("wake source installs");
        let before = TEST_PERFORM_COUNT.load(Ordering::SeqCst);

        let started = Instant::now();
        wake.signal();
        // SAFETY: `kCFRunLoopDefaultMode` is a static Core Foundation mode constant.
        CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, 0.25, true);
        let elapsed = started.elapsed();

        assert_eq!(TEST_PERFORM_COUNT.load(Ordering::SeqCst), before + 1);
        assert!(
            elapsed < Duration::from_millis(25),
            "expected fast-path wake well under the 25 ms timer, took {elapsed:?}"
        );

        let source = wake.source.clone();
        drop(wake);
        assert!(
            !source.is_valid(),
            "dropping WakeSource must invalidate the CFRunLoopSource"
        );
    }

    #[test]
    fn reentrant_fast_pump_defers_instead_of_panicking() {
        FAST_WAKE_DEFERRED.with(|deferred| deferred.set(false));
        PUMP.with(|slot| {
            let _held = slot.borrow_mut();
            run_pump(true);
        });
        assert!(FAST_WAKE_DEFERRED.with(|deferred| deferred.replace(false)));
    }
}
