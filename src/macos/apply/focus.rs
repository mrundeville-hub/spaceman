//! Single-window and whole-app focus orchestration on top of Accessibility and SkyLight.

use std::time::Duration;

use objc2::rc::autoreleasepool;
use objc2_app_kit::NSApplicationActivationOptions;
use objc2_application_services::AXError;
use objc2_core_foundation::{CFBoolean, CFString};

use crate::PhysicalWindowId;

use super::{WindowAccessError, evict_managed_app, single_window, with_managed_window_result};
use crate::macos::{
    ax::{application_element, set_attribute, window_frame},
    focused_window, frontmost_application, process_incarnation_matches, running_application,
};

const FRONTMOST_POLL: Duration = Duration::from_millis(10);
const FRONTMOST_REASSERT_EVERY: u32 = 5;
const FRONTMOST_REASSERTS: u32 = 3;

/// Focus a single window from the background without raising its application's
/// other windows across displays.
///
/// Prefers SkyLight's single-window front-process switch and synthetic key-window
/// event record (`single_window::activate_single_window`) followed by `AXRaise`,
/// which brings only `id` forward. If SkyLight is unavailable or refuses, or if
/// the application stays behind after one single-window retry (#268), falls back
/// automatically to `AXFrontmost` + AppKit's `activateWithOptions` (#92).
pub fn focus_window(id: &PhysicalWindowId) -> bool {
    focus_window_with(
        || focus_single_window_once(id),
        || focus_app_once(id),
        || frontmost_application().is_some_and(|app| app.pid == id.app.pid),
        std::thread::sleep,
    ) || took_focus_anyway(|| focused_window().as_ref() == Some(id), std::thread::sleep)
}

/// Some apps answer `AXRaise` with an error although the window took focus, so a
/// refusal counts only once the window still lacks it a moment later.
fn took_focus_anyway(
    mut is_focused: impl FnMut() -> bool,
    mut sleep: impl FnMut(Duration),
) -> bool {
    (0..FRONTMOST_REASSERT_EVERY).any(|_| {
        is_focused() || {
            sleep(FRONTMOST_POLL);
            false
        }
    })
}

pub fn raise_window(id: &PhysicalWindowId) -> bool {
    raise_window_with_focus(id, false).is_ok()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SingleWindowFocus {
    /// SkyLight fronted the process for this window alone and Accessibility raised it.
    Focused,
    /// SkyLight symbols are missing, WindowServer refused, or Accessibility was
    /// transiently unavailable; fall back to `AXFrontmost`.
    Unavailable,
    /// The target process incarnation exited or the window itself is gone.
    WindowUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AppFocus {
    /// Accessibility raised the window and activated its application.
    Focused,
    /// Accessibility or activation failed transiently; the window was not proven gone.
    Unavailable,
    /// The target window is gone (`AXError::InvalidUIElement` or vanished from the app).
    WindowGone,
}

fn reassert_whole_app(
    focus_whole_app: &mut impl FnMut() -> AppFocus,
    window_gone: &mut bool,
) -> bool {
    match focus_whole_app() {
        AppFocus::Focused | AppFocus::Unavailable => true,
        AppFocus::WindowGone => {
            *window_gone = true;
            false
        }
    }
}

fn focus_window_with(
    mut focus_single_window: impl FnMut() -> SingleWindowFocus,
    mut focus_whole_app: impl FnMut() -> AppFocus,
    mut is_frontmost: impl FnMut() -> bool,
    sleep: impl FnMut(Duration),
) -> bool {
    match focus_single_window() {
        SingleWindowFocus::Focused => {
            let mut retried_single = false;
            let mut window_gone = false;
            confirm_frontmost(
                &mut is_frontmost,
                || {
                    if !retried_single {
                        retried_single = true;
                        match focus_single_window() {
                            SingleWindowFocus::Focused => true,
                            SingleWindowFocus::Unavailable => {
                                reassert_whole_app(&mut focus_whole_app, &mut window_gone)
                            }
                            SingleWindowFocus::WindowUnavailable => {
                                window_gone = true;
                                false
                            }
                        }
                    } else {
                        reassert_whole_app(&mut focus_whole_app, &mut window_gone)
                    }
                },
                sleep,
            );
            !window_gone
        }
        SingleWindowFocus::Unavailable => match focus_whole_app() {
            AppFocus::Focused => {
                let mut window_gone = false;
                confirm_frontmost(
                    &mut is_frontmost,
                    || reassert_whole_app(&mut focus_whole_app, &mut window_gone),
                    sleep,
                );
                !window_gone
            }
            AppFocus::Unavailable | AppFocus::WindowGone => false,
        },
        SingleWindowFocus::WindowUnavailable => false,
    }
}

/// Some apps (Arc) accept a focus request yet stay behind while the app focus
/// left keeps the keyboard (#268). Poll the frontmost app briefly and repeat
/// the focus every `FRONTMOST_REASSERT_EVERY` polls, at most
/// `FRONTMOST_REASSERTS` times, stopping early if `reassert` reports the
/// target window is gone. An app already in front needs no wait at all (#628).
/// Returns how many repeats were attempted.
fn confirm_frontmost(
    mut is_frontmost: impl FnMut() -> bool,
    mut reassert: impl FnMut() -> bool,
    mut sleep: impl FnMut(Duration),
) -> u32 {
    if is_frontmost() {
        return 0;
    }
    let mut reasserts = 0;
    for poll in 1..=FRONTMOST_REASSERT_EVERY * (FRONTMOST_REASSERTS + 1) {
        sleep(FRONTMOST_POLL);
        if is_frontmost() {
            break;
        }
        if poll % FRONTMOST_REASSERT_EVERY == 0 && reasserts < FRONTMOST_REASSERTS {
            reasserts += 1;
            if !reassert() {
                break;
            }
        }
    }
    reasserts
}

fn focus_single_window_once(id: &PhysicalWindowId) -> SingleWindowFocus {
    autoreleasepool(|_| {
        single_window_sequence(
            || process_incarnation_matches(&id.app),
            || evict_managed_app(&id.app),
            || prepare_single_window(id),
            || single_window::activate_single_window(id.app.pid, id.window_id),
            || raise_fronted_window(id),
        )
    })
}

fn prepare_single_window(id: &PhysicalWindowId) -> Result<(), WindowAccessError> {
    with_managed_window_result(id, |window| {
        interpret_main_preflight(
            set_attribute(window, "AXMain", CFBoolean::new(true)),
            || window_frame(window).is_some(),
        )
    })
}

fn interpret_main_preflight(
    main_error: AXError,
    has_frame: impl FnOnce() -> bool,
) -> Result<(), WindowAccessError> {
    match main_error {
        AXError::Success => Ok(()),
        AXError::InvalidUIElement => Err(WindowAccessError::Gone),
        _ if has_frame() => Ok(()),
        _ => Err(WindowAccessError::Unavailable),
    }
}

fn raise_fronted_window(id: &PhysicalWindowId) -> Result<(), WindowAccessError> {
    with_managed_window_result(id, |window| {
        // SAFETY: `window` is a live `AXUIElement` and `"AXRaise"` is a standard AX action.
        let raised = unsafe { window.perform_action(&CFString::from_static_str("AXRaise")) };
        let _: AXError = set_attribute(window, "AXFocused", CFBoolean::new(true));
        match raised {
            AXError::Success => Ok(()),
            AXError::InvalidUIElement => Err(WindowAccessError::Gone),
            _ => Err(WindowAccessError::Unavailable),
        }
    })
}

/// Resolve the target window and mark it `AXMain` before asking SkyLight to
/// front the process for this window alone, so a closed or unreachable window
/// never fronts its application; then run `AXRaise` + `AXFocused` once the
/// process is frontmost in WindowServer without raising sibling windows.
fn single_window_sequence(
    incarnation_matches: impl FnOnce() -> bool,
    evict_stale_app: impl FnOnce(),
    prepare_window: impl FnOnce() -> Result<(), WindowAccessError>,
    activate_single_window: impl FnOnce() -> bool,
    raise: impl FnOnce() -> Result<(), WindowAccessError>,
) -> SingleWindowFocus {
    if !incarnation_matches() {
        evict_stale_app();
        return SingleWindowFocus::WindowUnavailable;
    }
    match prepare_window() {
        Ok(()) => {}
        Err(WindowAccessError::Gone) => return SingleWindowFocus::WindowUnavailable,
        Err(WindowAccessError::Unavailable) => return SingleWindowFocus::Unavailable,
    }
    if !activate_single_window() {
        return SingleWindowFocus::Unavailable;
    }
    match raise() {
        Ok(()) => SingleWindowFocus::Focused,
        Err(WindowAccessError::Gone) => SingleWindowFocus::WindowUnavailable,
        Err(WindowAccessError::Unavailable) => SingleWindowFocus::Unavailable,
    }
}

fn focus_app_once(id: &PhysicalWindowId) -> AppFocus {
    autoreleasepool(|_| {
        focus_sequence(
            || raise_window_with_focus(id, true),
            || {
                set_attribute(
                    &application_element(id.app.pid),
                    "AXFrontmost",
                    CFBoolean::new(true),
                )
            },
            || {
                running_application(&id.app).is_some_and(|application| {
                    #[allow(deprecated)]
                    let options = NSApplicationActivationOptions::ActivateIgnoringOtherApps;
                    application.activateWithOptions(options)
                })
            },
        )
    })
}

/// Raise the target window and make it main first, so the app brings that
/// window (not whichever of its windows was main before) forward when it
/// activates; then bring the app forward both ways. Either app step is
/// enough: `AXFrontmost` is the one macOS 14 and later honour, the AppKit
/// call the one older releases do.
fn focus_sequence(
    raise: impl FnOnce() -> Result<(), WindowAccessError>,
    bring_frontmost: impl FnOnce() -> AXError,
    activate: impl FnOnce() -> bool,
) -> AppFocus {
    match raise() {
        Ok(()) => {}
        Err(WindowAccessError::Gone) => return AppFocus::WindowGone,
        Err(WindowAccessError::Unavailable) => return AppFocus::Unavailable,
    }
    let frontmost = bring_frontmost() == AXError::Success;
    let activated = activate();
    if frontmost || activated {
        AppFocus::Focused
    } else {
        AppFocus::Unavailable
    }
}

fn raise_window_with_focus(id: &PhysicalWindowId, focus: bool) -> Result<(), WindowAccessError> {
    with_managed_window_result(id, |window| {
        if focus {
            // Best-effort attributes before `AXRaise`; some apps ignore them.
            // `AXMain` picks which of the app's windows becomes key when the
            // app activates.
            let _: AXError = set_attribute(window, "AXMain", CFBoolean::new(true));
            let _: AXError = set_attribute(window, "AXFocused", CFBoolean::new(true));
        }
        // SAFETY: `window` is a live `AXUIElement` and `"AXRaise"` is a standard AX action.
        match unsafe { window.perform_action(&CFString::from_static_str("AXRaise")) } {
            AXError::Success => Ok(()),
            AXError::InvalidUIElement => Err(WindowAccessError::Gone),
            _ => Err(WindowAccessError::Unavailable),
        }
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use objc2_application_services::AXError;

    use super::{
        AppFocus, FRONTMOST_POLL, FRONTMOST_REASSERTS, SingleWindowFocus, WindowAccessError,
        confirm_frontmost, focus_sequence, focus_window_with, interpret_main_preflight,
        single_window_sequence, took_focus_anyway,
    };

    #[test]
    fn focus_raises_the_target_window_before_bringing_the_app_forward() {
        let calls = RefCell::new(Vec::new());
        let focused = focus_sequence(
            || {
                calls.borrow_mut().push("raise");
                Ok(())
            },
            || {
                calls.borrow_mut().push("frontmost");
                AXError::Success
            },
            || {
                calls.borrow_mut().push("activate");
                false
            },
        );

        assert_eq!(focused, AppFocus::Focused);
        assert_eq!(*calls.borrow(), ["raise", "frontmost", "activate"]);
    }

    #[test]
    fn either_app_step_brings_the_app_forward() {
        // macOS 14+ ignores the AppKit call from a background app.
        assert_eq!(
            focus_sequence(|| Ok(()), || AXError::Success, || false),
            AppFocus::Focused
        );
        // An app that refuses `AXFrontmost` but honours AppKit.
        assert_eq!(
            focus_sequence(|| Ok(()), || AXError::CannotComplete, || true),
            AppFocus::Focused
        );
    }

    #[test]
    fn focus_fails_when_the_app_stays_behind_or_the_window_cannot_raise() {
        assert_eq!(
            focus_sequence(|| Ok(()), || AXError::CannotComplete, || false),
            AppFocus::Unavailable
        );
        assert_eq!(
            focus_sequence(
                || Err(WindowAccessError::Unavailable),
                || panic!("AXFrontmost must not run when the window cannot raise"),
                || panic!("activateWithOptions must not run when the window cannot raise"),
            ),
            AppFocus::Unavailable
        );
        assert_eq!(
            focus_sequence(
                || Err(WindowAccessError::Gone),
                || panic!("AXFrontmost must not run when the window is gone"),
                || panic!("activateWithOptions must not run when the window is gone"),
            ),
            AppFocus::WindowGone
        );
    }

    #[test]
    fn single_window_sequence_preflights_window_before_skylight_and_guards_stale_pids() {
        let calls = RefCell::new(Vec::new());
        assert_eq!(
            single_window_sequence(
                || {
                    calls.borrow_mut().push("incarnation");
                    true
                },
                || calls.borrow_mut().push("evict"),
                || {
                    calls.borrow_mut().push("prepare");
                    Ok(())
                },
                || {
                    calls.borrow_mut().push("skylight");
                    true
                },
                || {
                    calls.borrow_mut().push("raise");
                    Ok(())
                },
            ),
            SingleWindowFocus::Focused
        );
        assert_eq!(
            *calls.borrow(),
            ["incarnation", "prepare", "skylight", "raise"]
        );

        // Stale PID incarnation evicts the cached app without preflighting, SkyLight, or AXRaise.
        calls.borrow_mut().clear();
        assert_eq!(
            single_window_sequence(
                || {
                    calls.borrow_mut().push("incarnation");
                    false
                },
                || calls.borrow_mut().push("evict"),
                || panic!("AXMain preflight must not run for a stale PID"),
                || panic!("SkyLight must not run for a stale PID"),
                || panic!("AXRaise must not run for a stale PID"),
            ),
            SingleWindowFocus::WindowUnavailable
        );
        assert_eq!(*calls.borrow(), ["incarnation", "evict"]);

        // Gone AXUIElement aborts before SkyLight can front the process.
        calls.borrow_mut().clear();
        assert_eq!(
            single_window_sequence(
                || {
                    calls.borrow_mut().push("incarnation");
                    true
                },
                || panic!("live PID must not evict"),
                || {
                    calls.borrow_mut().push("prepare");
                    Err(WindowAccessError::Gone)
                },
                || panic!("SkyLight must never run when the target AXUIElement is gone"),
                || panic!("AXRaise must not run when the target AXUIElement is gone"),
            ),
            SingleWindowFocus::WindowUnavailable
        );
        assert_eq!(*calls.borrow(), ["incarnation", "prepare"]);

        // Transient AX preflight failure (busy app) falls back instead of reporting gone.
        calls.borrow_mut().clear();
        assert_eq!(
            single_window_sequence(
                || true,
                || panic!("live PID must not evict"),
                || {
                    calls.borrow_mut().push("prepare");
                    Err(WindowAccessError::Unavailable)
                },
                || panic!("SkyLight should be skipped when preflight is transiently unavailable"),
                || panic!("AXRaise belongs to the fallback when preflight is unavailable"),
            ),
            SingleWindowFocus::Unavailable
        );
        assert_eq!(*calls.borrow(), ["prepare"]);

        // SkyLight refusal skips AXRaise so the AXFrontmost fallback raises the window once.
        calls.borrow_mut().clear();
        assert_eq!(
            single_window_sequence(
                || true,
                || {},
                || {
                    calls.borrow_mut().push("prepare");
                    Ok(())
                },
                || {
                    calls.borrow_mut().push("skylight");
                    false
                },
                || panic!("AXRaise belongs to the fallback when SkyLight is unavailable"),
            ),
            SingleWindowFocus::Unavailable
        );
        assert_eq!(*calls.borrow(), ["prepare", "skylight"]);

        // Window gone during post-SkyLight AXRaise reports WindowUnavailable (no fallback).
        assert_eq!(
            single_window_sequence(
                || true,
                || {},
                || Ok(()),
                || true,
                || Err(WindowAccessError::Gone),
            ),
            SingleWindowFocus::WindowUnavailable
        );
        // Transient post-SkyLight AXRaise failure (e.g. busy app after restore) falls back.
        assert_eq!(
            single_window_sequence(
                || true,
                || {},
                || Ok(()),
                || true,
                || Err(WindowAccessError::Unavailable),
            ),
            SingleWindowFocus::Unavailable
        );

        assert_eq!(
            interpret_main_preflight(AXError::Success, || {
                panic!("frame read unnecessary when AXMain succeeds")
            }),
            Ok(())
        );
        assert_eq!(
            interpret_main_preflight(AXError::InvalidUIElement, || {
                panic!("invalid element is gone immediately")
            }),
            Err(WindowAccessError::Gone)
        );
        assert_eq!(
            interpret_main_preflight(AXError::AttributeUnsupported, || true),
            Ok(())
        );
        assert_eq!(
            interpret_main_preflight(AXError::CannotComplete, || false),
            Err(WindowAccessError::Unavailable)
        );
    }

    #[test]
    fn single_window_focus_succeeds_without_calling_ax_frontmost() {
        let single_calls = RefCell::new(0);
        let slept = RefCell::new(0);
        assert!(focus_window_with(
            || {
                *single_calls.borrow_mut() += 1;
                SingleWindowFocus::Focused
            },
            || panic!("AXFrontmost fallback must not run when single-window focus succeeds"),
            || true,
            |_| *slept.borrow_mut() += 1,
        ));
        assert_eq!(*single_calls.borrow(), 1);
        assert_eq!(*slept.borrow(), 0);

        // Cross-app switch where frontmost settles on the first poll still avoids AXFrontmost.
        let polls = RefCell::new(0);
        assert!(focus_window_with(
            || SingleWindowFocus::Focused,
            || panic!("AXFrontmost fallback must not run when single-window focus lands"),
            || {
                *polls.borrow_mut() += 1;
                *polls.borrow() >= 2
            },
            |_| {},
        ));
        assert_eq!(*polls.borrow(), 2);
    }

    #[test]
    fn a_refused_raise_is_no_failure_once_the_window_has_focus() {
        let polls = RefCell::new(0);
        assert!(took_focus_anyway(
            || *polls.borrow() == 2,
            |_| *polls.borrow_mut() += 1
        ));
        assert!(!took_focus_anyway(|| false, |_| {}));
    }

    #[test]
    fn unavailable_single_window_focus_falls_back_immediately_to_ax_frontmost() {
        let calls = RefCell::new(Vec::new());
        let slept = RefCell::new(0);
        assert!(focus_window_with(
            || {
                calls.borrow_mut().push("single");
                SingleWindowFocus::Unavailable
            },
            || {
                calls.borrow_mut().push("app");
                AppFocus::Focused
            },
            || true,
            |_| *slept.borrow_mut() += 1,
        ));
        assert_eq!(*calls.borrow(), ["single", "app"]);
        assert_eq!(*slept.borrow(), 0);

        // When fallback also fails, focus_window reports failure without polling.
        assert!(!focus_window_with(
            || SingleWindowFocus::Unavailable,
            || AppFocus::Unavailable,
            || false,
            |_| panic!("failed fallback must not poll"),
        ));
        assert!(!focus_window_with(
            || SingleWindowFocus::WindowUnavailable,
            || panic!("gone window must not activate app"),
            || false,
            |_| panic!("gone window must not poll"),
        ));
    }

    #[test]
    fn fallback_reassert_keeps_polling_on_transient_unavailable_and_aborts_on_window_gone() {
        // Initial fallback succeeds, reassert #1 is transiently unavailable, then frontmost settles.
        let app_calls = RefCell::new(0);
        let polls = RefCell::new(0);
        assert!(focus_window_with(
            || SingleWindowFocus::Unavailable,
            || {
                *app_calls.borrow_mut() += 1;
                if *app_calls.borrow() == 1 {
                    AppFocus::Focused
                } else {
                    AppFocus::Unavailable
                }
            },
            || {
                *polls.borrow_mut() += 1;
                *polls.borrow() >= 7
            },
            |_| {},
        ));
        assert_eq!(*app_calls.borrow(), 2);
        assert_eq!(*polls.borrow(), 7);

        // Initial fallback succeeds, reassert #1 proves the window vanished -> aborts at 50 ms.
        let app_calls = RefCell::new(0);
        let slept = RefCell::new(0);
        assert!(!focus_window_with(
            || SingleWindowFocus::Unavailable,
            || {
                *app_calls.borrow_mut() += 1;
                if *app_calls.borrow() == 1 {
                    AppFocus::Focused
                } else {
                    AppFocus::WindowGone
                }
            },
            || false,
            |_| *slept.borrow_mut() += 1,
        ));
        assert_eq!(*app_calls.borrow(), 2);
        assert_eq!(*slept.borrow(), 5);
    }

    #[test]
    fn single_window_focus_retries_once_then_falls_back_to_ax_frontmost_when_app_stays_behind() {
        // First reassert (#268) retries single-window so sibling windows stay tucked behind.
        let calls = RefCell::new(Vec::new());
        assert!(focus_window_with(
            || {
                calls.borrow_mut().push("single");
                SingleWindowFocus::Focused
            },
            || panic!("first reassert should retry single-window before AXFrontmost"),
            || calls.borrow().len() >= 2,
            |_| {},
        ));
        assert_eq!(*calls.borrow(), ["single", "single"]);

        // If the app still stays behind after the single-window retry, fall back to AXFrontmost.
        calls.borrow_mut().clear();
        assert!(focus_window_with(
            || {
                calls.borrow_mut().push("single");
                SingleWindowFocus::Focused
            },
            || {
                calls.borrow_mut().push("app");
                AppFocus::Focused
            },
            || calls.borrow().contains(&"app"),
            |_| {},
        ));
        assert_eq!(*calls.borrow(), ["single", "single", "app"]);

        // Never-frontmost app bounds total retries to FRONTMOST_REASSERTS.
        calls.borrow_mut().clear();
        assert!(focus_window_with(
            || {
                calls.borrow_mut().push("single");
                SingleWindowFocus::Focused
            },
            || {
                calls.borrow_mut().push("app");
                AppFocus::Focused
            },
            || false,
            |_| {},
        ));
        assert_eq!(*calls.borrow(), ["single", "single", "app", "app"]);

        // If reassert #2 (whole-app fallback) proves the window vanished, abort at 100 ms.
        let slept = RefCell::new(0);
        assert!(!focus_window_with(
            || SingleWindowFocus::Focused,
            || AppFocus::WindowGone,
            || false,
            |_| *slept.borrow_mut() += 1,
        ));
        assert_eq!(*slept.borrow(), 10);
    }

    #[test]
    fn transient_reassert_unavailability_keeps_polling_and_preserves_initial_focus() {
        // Initial single-window focus lands, but the app is transiently AX-busy at the
        // 50 ms reassert before NSWorkspace reports it frontmost at 60 ms.
        let single_calls = RefCell::new(0);
        let app_calls = RefCell::new(0);
        let polls = RefCell::new(0);
        let focused = focus_window_with(
            || {
                *single_calls.borrow_mut() += 1;
                if *single_calls.borrow() == 1 {
                    SingleWindowFocus::Focused
                } else {
                    SingleWindowFocus::Unavailable
                }
            },
            || {
                *app_calls.borrow_mut() += 1;
                AppFocus::Unavailable
            },
            || {
                *polls.borrow_mut() += 1;
                // Poll 0 (initial) + polls 1..=5 behind, poll 6 frontmost.
                *polls.borrow() >= 7
            },
            |_| {},
        );
        assert!(focused);
        assert_eq!(*single_calls.borrow(), 2);
        assert_eq!(*app_calls.borrow(), 1);
        assert_eq!(*polls.borrow(), 7);

        // If the fallback proves the window is actually gone during a reassert, abort and fail.
        let attempts = RefCell::new(0);
        let slept = RefCell::new(0);
        let gone = focus_window_with(
            || {
                *attempts.borrow_mut() += 1;
                if *attempts.borrow() == 1 {
                    SingleWindowFocus::Focused
                } else {
                    SingleWindowFocus::Unavailable
                }
            },
            || AppFocus::WindowGone,
            || false,
            |_| *slept.borrow_mut() += 1,
        );
        assert!(!gone);
        assert_eq!(*slept.borrow(), 5);
    }

    #[test]
    fn window_unavailable_on_reassert_aborts_polling_immediately_and_returns_false() {
        let attempts = RefCell::new(0);
        let looks = RefCell::new(0);
        let slept = RefCell::new(0);
        let focused = focus_window_with(
            || {
                *attempts.borrow_mut() += 1;
                if *attempts.borrow() == 1 {
                    SingleWindowFocus::Focused
                } else {
                    SingleWindowFocus::WindowUnavailable
                }
            },
            || panic!("AXFrontmost fallback must not run once the window is gone"),
            || {
                *looks.borrow_mut() += 1;
                // Even if another window of the same app becomes frontmost after abort,
                // the gone target window must still report false.
                *looks.borrow() > 6
            },
            |_| *slept.borrow_mut() += 1,
        );
        assert!(!focused);
        assert_eq!(*attempts.borrow(), 2);
        assert_eq!(*slept.borrow(), 5);
    }

    #[test]
    fn an_app_that_comes_forward_needs_no_repeat() {
        let polls = RefCell::new(0);
        let repeats = confirm_frontmost(
            || {
                *polls.borrow_mut() += 1;
                *polls.borrow() >= 2
            },
            || panic!("no repeat expected"),
            |_| {},
        );
        assert_eq!(repeats, 0);
        assert_eq!(*polls.borrow(), 2);
    }

    /// #628: an app that is already in front costs no poll interval.
    #[test]
    fn an_app_already_in_front_is_confirmed_without_sleeping() {
        let slept = RefCell::new(0);
        let repeats = confirm_frontmost(
            || true,
            || panic!("no repeat expected"),
            |_| *slept.borrow_mut() += 1,
        );
        assert_eq!(repeats, 0);
        assert_eq!(*slept.borrow(), 0);
    }

    /// The fast path must not skip Arc's repeat (#92): an app behind at
    /// the first look still gets polled and the focus repeated.
    #[test]
    fn an_app_behind_at_the_first_look_still_gets_polled_and_repeated() {
        let looks = RefCell::new(0);
        let repeats = confirm_frontmost(
            || {
                *looks.borrow_mut() += 1;
                *looks.borrow() >= 7
            },
            || true,
            |_| {},
        );
        assert_eq!(repeats, 1);
        assert_eq!(*looks.borrow(), 7);
    }

    #[test]
    fn confirm_frontmost_bounds_reasserts_when_app_never_comes_forward() {
        let sleeps = RefCell::new(Vec::new());
        let repeats = confirm_frontmost(
            || false,
            || true,
            |duration| sleeps.borrow_mut().push(duration),
        );
        assert_eq!(repeats, FRONTMOST_REASSERTS);
        assert!(sleeps.borrow().iter().all(|&d| d == FRONTMOST_POLL));
    }

    #[test]
    fn an_app_that_stays_behind_gets_the_focus_repeated() {
        // Arc accepts `AXFrontmost` and stays behind; a repeat brings it forward.
        let repeats = RefCell::new(0);
        let count = confirm_frontmost(
            || *repeats.borrow() >= 1,
            || {
                *repeats.borrow_mut() += 1;
                true
            },
            |_| {},
        );
        assert_eq!(count, 1);
    }

    #[test]
    fn an_app_that_never_comes_forward_stops_after_a_bounded_wait() {
        let waited = RefCell::new(std::time::Duration::ZERO);
        let count = confirm_frontmost(|| false, || true, |step| *waited.borrow_mut() += step);
        assert_eq!(count, FRONTMOST_REASSERTS);
        assert!(*waited.borrow() <= FRONTMOST_POLL * 20);
    }
}
