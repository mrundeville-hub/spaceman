mod apply;
mod ax;
pub(crate) mod classify;
#[cfg(feature = "motion")]
mod display_link;
mod displays;
mod events;
mod keys;
mod observe;
mod option_click;
mod presenter;
pub mod secure_input;
pub(crate) mod spaces;
mod swipes;
pub mod switcher_tap;
pub mod symbolic_hotkeys;
mod tabs;
#[cfg(test)]
mod tests;
mod window_attributes;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement};
use objc2_core_foundation::CFArray;
use objc2_core_graphics::{
    CGEvent, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventType, CGMouseButton,
    CGWindowListOption,
};
use objc2_foundation::ns_string;

use crate::{AppInstanceId, AppObservation, NativeObservation, PhysicalWindowId, Rect, Settings};

pub use apply::{
    ApplyOutcome, ApplyResult, WindowAccessError, WindowLookup, WindowRuleProbe, apply,
    apply_managed, apply_while, focus_window, frame, is_rescuable_offscreen_window,
    keeps_failed_handle, raise_window, set_parked_position, set_position_only, set_restore_frame,
    warp_pointer, window_rule_probe,
};
pub use ax::{
    CLICK_THROUGH_OVERLAY_LEVEL, GHOST_OVERLAY_LEVEL, hover_window_at, mission_control_active,
    onscreen_window_frames, onscreen_window_order, window_server_frame, window_server_frames,
    window_server_frames_of, windows_at_point,
};
#[cfg(feature = "motion")]
pub use display_link::{DisplayFrame, DisplayLink, DisplayLinkError};
pub use displays::{
    DisplayOutput, DisplayOutputs, DisplayTopology, display_ids, display_sizes, display_topology,
    displays_asleep, outputs,
};
pub use events::WindowEventMonitor;
pub use keys::{KeyEvent, KeyMonitor, TapDisabled, key_press};
pub use option_click::OptionClickGuard;
pub use presenter::{
    AppSink, AxBackend, EnhancedUi, InteractivePresenter, Point, PresenterBackend, PresenterStats,
    WriteOutcome,
};
pub use spaces::{
    last_active_space_change, last_mission_control, last_space_gesture, take_active_space_changed,
};
pub use swipes::{SwipeEvent, SwipeMonitor};
pub use tabs::{TabDetachResult, detach_tab, window_has_multiple_tabs};

use apply::evict_managed_app;
use ax::{
    application_element, attribute, modal_window_server_entry, modal_window_server_windows,
    onscreen_windows, physical_window_id, window_server_windows,
};
use displays::main_output;
use observe::{WindowObservation, application_bundle_id, observe_application, observe_window};

#[derive(Debug)]
pub enum SnapshotError {
    AccessibilityPermissionRequired,
    MainThreadRequired,
    MainScreenUnavailable,
    WindowListUnavailable,
    TargetWindowUnavailable,
    /// The caller stopped the snapshot before every app was read.
    Cancelled,
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AccessibilityPermissionRequired => write!(
                formatter,
                "{} permission is required for live snapshots",
                crate::permission_guide::list_name()
            ),
            Self::MainThreadRequired => formatter.write_str("snapshot must run on the main thread"),
            Self::MainScreenUnavailable => formatter.write_str("the main display is unavailable"),
            Self::WindowListUnavailable => {
                formatter.write_str("the on-screen window list is unavailable")
            }
            Self::TargetWindowUnavailable => {
                formatter.write_str("the target window is unavailable on attached displays")
            }
            Self::Cancelled => formatter.write_str("snapshot cancelled"),
        }
    }
}

pub fn snapshot(cycle: u64) -> Result<(NativeObservation, Settings), SnapshotError> {
    if !accessibility_trusted() {
        return Err(SnapshotError::AccessibilityPermissionRequired);
    }
    snapshot_in_output(cycle, main_output()?)
}

/// Spaceman's own windows (Settings, Onboarding, HUD) are never managed, even when `spaceman` CLI
/// observes `Spaceman.app` from a second process.
pub(super) fn is_own_application(application: &NSRunningApplication) -> bool {
    application
        .bundleIdentifier()
        .is_some_and(|id| &*id == ns_string!("anomaly.spaceman"))
}

#[must_use]
pub fn accessibility_trusted() -> bool {
    // SAFETY: `AXIsProcessTrusted` queries TCC state without taking caller pointers.
    unsafe { AXIsProcessTrusted() }
}

pub fn snapshot_in_outputs(
    cycle: u64,
    outputs: &DisplayOutputs,
) -> Result<NativeObservation, SnapshotError> {
    // Full bounds: a new window centered over the topmost display's menu bar strip is on
    // screen, though above every usable frame (#586).
    snapshot_in_output(cycle, outputs.screen_union()).map(|(observation, _)| observation)
}

/// [`snapshot_in_outputs`], asking `keep_going` before reading each app and
/// returning [`SnapshotError::Cancelled`] once it says no.
pub fn snapshot_in_outputs_while(
    cycle: u64,
    outputs: &DisplayOutputs,
    keep_going: impl Fn() -> bool,
) -> Result<NativeObservation, SnapshotError> {
    snapshot_in_output_while(cycle, outputs.screen_union(), keep_going)
        .map(|(observation, _)| observation)
}

pub fn snapshot_for_window(
    cycle: u64,
    window_id: u32,
) -> Result<(NativeObservation, Settings), SnapshotError> {
    if !accessibility_trusted() {
        return Err(SnapshotError::AccessibilityPermissionRequired);
    }
    let outputs = outputs()?;
    let (observation, _) = snapshot_in_output(cycle, outputs.union())?;
    let frame = observation
        .applications
        .iter()
        .find_map(|app| match app {
            AppObservation::Complete { windows, .. } => windows
                .iter()
                .find(|window| window.id.window_id == window_id)
                .map(|window| window.frame),
            _ => None,
        })
        .ok_or(SnapshotError::TargetWindowUnavailable)?;
    let output = outputs
        .frames()
        .find(|output| output.contains_center(frame))
        .ok_or(SnapshotError::TargetWindowUnavailable)?;
    snapshot_in_output(cycle, output)
}

pub fn snapshot_in_output(
    cycle: u64,
    output: Rect,
) -> Result<(NativeObservation, Settings), SnapshotError> {
    snapshot_in_output_while(cycle, output, || true)
}

fn snapshot_in_output_while(
    cycle: u64,
    output: Rect,
    keep_going: impl Fn() -> bool,
) -> Result<(NativeObservation, Settings), SnapshotError> {
    autoreleasepool(|_| {
        if !accessibility_trusted() {
            return Err(SnapshotError::AccessibilityPermissionRequired);
        }
        let onscreen = onscreen_windows().ok_or(SnapshotError::WindowListUnavailable)?;

        let running = NSWorkspace::sharedWorkspace().runningApplications();
        let screen_locked = is_screen_locked();
        let mut observed_pids = HashSet::new();
        let mut applications = Vec::new();
        let mut fullscreen_apps = HashSet::new();
        for index in 0..running.count() {
            let application = running.objectAtIndex(index);
            let pid = application.processIdentifier();
            let Some(windows) = onscreen.get(&pid) else {
                continue;
            };
            if !keep_going() {
                return Err(SnapshotError::Cancelled);
            }
            observed_pids.insert(pid);
            applications.extend(observe_application(
                &application,
                pid,
                windows,
                output,
                screen_locked,
                &mut fullscreen_apps,
            ));
        }
        let mut extra_pids: Vec<_> = onscreen
            .keys()
            .copied()
            .filter(|pid| *pid > 0 && !observed_pids.contains(pid))
            .collect();
        extra_pids.sort_unstable();
        for pid in extra_pids {
            if !keep_going() {
                return Err(SnapshotError::Cancelled);
            }
            if let Some(application) =
                NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
                && let Some(windows) = onscreen.get(&pid)
                && let Some(observed) = observe_application(
                    &application,
                    pid,
                    windows,
                    output,
                    screen_locked,
                    &mut fullscreen_apps,
                )
            {
                applications.push(observed);
            }
        }

        observe::set_observed_fullscreen_apps(fullscreen_apps);
        Ok((
            NativeObservation {
                cycle,
                mouse_down: mouse_down(),
                applications,
            },
            Settings::for_output(output),
        ))
    })
}

/// Launches or reopens the application identified by `bundle_id` via Launch Services
/// (`/usr/bin/open -b <bundle_id>`) without blocking the caller or invoking a shell.
#[must_use]
pub fn launch_application(bundle_id: &str) -> bool {
    if crate::config::validate_bundle_id(bundle_id).is_err() {
        return false;
    }
    let spawned = std::process::Command::new("/usr/bin/open")
        .arg("-b")
        .arg(bundle_id)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match spawned {
        Ok(mut child) => {
            drop(
                std::thread::Builder::new()
                    .name("spaceman-launch".into())
                    .spawn(move || drop(child.wait())),
            );
            true
        }
        Err(_) => false,
    }
}

/// When launched as an app bundle, stderr goes nowhere. Redirect it to a
/// size-capped, owner-only log file so runtime diagnostics survive. Terminal
/// launches keep stderr on the terminal.
pub(crate) fn redirect_stderr_to_log() {
    use std::io::IsTerminal;
    if std::io::stderr().is_terminal() {
        return;
    }
    if let Some(path) = crate::config::application_support_path("agent.log") {
        crate::agent_log::redirect_stderr(&path);
    }
}

#[must_use]
pub fn focused_window() -> Option<PhysicalWindowId> {
    let id = frontmost_application()?;
    let element = application_element(id.pid);
    let focused = attribute::<AXUIElement>(&element, "AXFocusedWindow").ok()?;
    let focused = ax::sheet_parent(&focused).unwrap_or(focused);
    physical_window_id(&id, &focused)
}

/// Whether the frontmost app's focused element is Finder's desktop, which has no
/// window ID: a click on a desktop item focuses it (#991).
#[must_use]
pub fn frontmost_focus_is_desktop() -> bool {
    let Some(id) = frontmost_application() else {
        return false;
    };
    let element = application_element(id.pid);
    attribute::<AXUIElement>(&element, "AXFocusedWindow")
        .is_ok_and(|focused| ax::is_desktop_element(&focused))
}

#[must_use]
pub fn frontmost_application() -> Option<AppInstanceId> {
    autoreleasepool(|_| {
        let application = NSWorkspace::sharedWorkspace().frontmostApplication()?;
        if is_lock_screen(&application) {
            return None;
        }
        let pid = resolve_application_pid(&application)?;
        Some(app_instance_with_pid(&application, pid))
    })
}

const LOCK_SCREEN_BUNDLE_ID: &str = "com.apple.loginwindow";

fn is_lock_screen(application: &NSRunningApplication) -> bool {
    application
        .bundleIdentifier()
        .is_some_and(|bundle| &*bundle == ns_string!("com.apple.loginwindow"))
}

/// Whether the lock screen (`loginwindow`) is the frontmost application.
#[must_use]
pub fn is_screen_locked() -> bool {
    autoreleasepool(|_| {
        NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .is_some_and(|app| is_lock_screen(&app))
    })
}

#[must_use]
pub fn mouse_down() -> bool {
    CGEventSource::button_state(CGEventSourceStateID::HIDSystemState, CGMouseButton::Left)
}

/// The modifier keys held now, combining the HID hardware state and the login session state:
/// no Accessibility, cheap enough for every main-thread tick. Combining both keeps physical keys
/// held even if a session-level `CGEventTap` (such as `OptionClickGuard`) strips `Option` from
/// a cross-app `LeftMouseDown` (#930), while still observing software-injected modifiers from
/// Screen Sharing, Universal Control, or automation tools.
#[must_use]
pub fn held_modifiers() -> crate::shortcuts::Modifiers {
    modifiers_from_flags(
        CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState),
        CGEventSource::flags_state(CGEventSourceStateID::CombinedSessionState),
    )
}

#[must_use]
const fn modifiers_from_flags(
    hid: CGEventFlags,
    session: CGEventFlags,
) -> crate::shortcuts::Modifiers {
    let flags = CGEventFlags(hid.0 | session.0);
    crate::shortcuts::Modifiers {
        command: flags.contains(CGEventFlags::MaskCommand),
        control: flags.contains(CGEventFlags::MaskControl),
        option: flags.contains(CGEventFlags::MaskAlternate),
        shift: flags.contains(CGEventFlags::MaskShift),
    }
}

/// Whether any mouse button is held: left, right or middle. A pointer warp
/// under a held button would yank a drag or a context menu away (#422).
#[must_use]
pub fn any_mouse_button_down() -> bool {
    any_button_down(|button| {
        CGEventSource::button_state(CGEventSourceStateID::HIDSystemState, button)
    })
}

fn any_button_down(pressed: impl Fn(CGMouseButton) -> bool) -> bool {
    [
        CGMouseButton::Left,
        CGMouseButton::Right,
        CGMouseButton::Center,
    ]
    .into_iter()
    .any(pressed)
}

/// How long ago the user last typed, clicked, or changed modifiers, and
/// whether Command is held. Tells Command-Tab apart from an app activating
/// itself in focus-follow logs, without recording which keys were pressed.
#[derive(Clone, Copy, Debug)]
pub struct RecentInput {
    pub key_down: f64,
    pub mouse_down: f64,
    pub modifiers_changed: f64,
    pub command_held: bool,
}

impl std::fmt::Display for RecentInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "key {:.2}s ago, click {:.2}s ago, modifiers {:.2}s ago, command {}",
            self.key_down,
            self.mouse_down,
            self.modifiers_changed,
            if self.command_held { "held" } else { "up" }
        )
    }
}

#[must_use]
pub fn recent_input() -> RecentInput {
    let state = CGEventSourceStateID::HIDSystemState;
    let since = |event| CGEventSource::seconds_since_last_event_type(state, event);
    RecentInput {
        key_down: since(CGEventType::KeyDown),
        mouse_down: since(CGEventType::LeftMouseDown).min(since(CGEventType::RightMouseDown)),
        modifiers_changed: since(CGEventType::FlagsChanged),
        command_held: CGEventSource::flags_state(state).contains(CGEventFlags::MaskCommand),
    }
}

/// How long ago the keyboard, mouse or trackpad last sent anything.
#[must_use]
pub fn since_any_input() -> Duration {
    // `kCGAnyInputEventType`, which the bindings leave out.
    let any = CGEventType(u32::MAX);
    let state = CGEventSourceStateID::CombinedSessionState;
    let seconds = CGEventSource::seconds_since_last_event_type(state, any);
    Duration::try_from_secs_f64(seconds).unwrap_or_default()
}

#[must_use]
pub fn mouse_position() -> Option<(i32, i32)> {
    let event = CGEvent::new(None)?;
    let point = CGEvent::location(Some(&event));
    Some((point.x.round() as i32, point.y.round() as i32))
}

pub(super) fn running_application(
    id: &AppInstanceId,
) -> Option<objc2::rc::Retained<NSRunningApplication>> {
    autoreleasepool(|_| {
        NSRunningApplication::runningApplicationWithProcessIdentifier(id.pid)
            .filter(|application| same_launch(launch_time(application, id.pid), id.launched_at))
    })
}

/// How far apart two reads of one process's launch time may be. `launchDate` and the
/// kernel start time it falls back to differ by a few milliseconds (#735); a reused pid
/// starts long after the process it replaces has exited.
const LAUNCH_TIME_TOLERANCE_MS: u64 = 250;

fn same_launch(observed: u64, recorded: u64) -> bool {
    observed == recorded
        || (observed != 0
            && recorded != 0
            && observed.abs_diff(recorded) <= LAUNCH_TIME_TOLERANCE_MS)
}

/// Whether the recorded launch of the app is still running. `LaunchServices` briefly reports
/// no app at all as running whenever another app registers or exits (#1014), so its "no" only
/// counts when the kernel has no live process from that launch either.
pub(super) fn process_incarnation_matches(id: &AppInstanceId) -> bool {
    autoreleasepool(|_| running_application(id).is_some()) || kernel_incarnation_matches(id)
}

/// Whether the kernel has a live process `id.pid` started by the recorded launch.
fn kernel_incarnation_matches(id: &AppInstanceId) -> bool {
    process_start_time(id.pid)
        .is_some_and(|started| kernel_start_matches_launch(started, id.launched_at))
}

/// How long after the recorded launch its process may have been started by the kernel.
/// `launchDate` is stamped when the launch is requested, which can precede the process by over
/// a second (#1014); a process that reused the pid starts long after the original exited.
const KERNEL_START_LAG_MS: u64 = 10_000;

/// Whether a process the kernel started at `started` ms is the launch recorded at `recorded` ms.
fn kernel_start_matches_launch(started: u64, recorded: u64) -> bool {
    same_launch(started, recorded)
        || (recorded != 0 && started > recorded && started - recorded <= KERNEL_START_LAG_MS)
}

/// Whether the app is still running; when it is not, its cached Accessibility handles go.
#[must_use]
pub fn is_process_incarnation_running(id: &AppInstanceId) -> bool {
    let running = process_incarnation_matches(id);
    if !running {
        evict_managed_app(id);
    }
    running
}

/// The running application instance owning each of `window_ids`, per the window server.
/// Windows it no longer lists, windows off the normal layer (always-on-top windows, which
/// observation ignores), windows of background/XPC processes (`Prohibited`), Spaceman's own
/// process, or processes that are not a running application, are left out.
#[must_use]
pub fn window_owners(window_ids: &HashSet<u32>) -> HashMap<u32, AppInstanceId> {
    autoreleasepool(|_| {
        let Some(windows) = window_server_windows(CGWindowListOption::OptionAll) else {
            return HashMap::new();
        };
        windows
            .into_iter()
            .filter(|window| window.pid > 0 && window.layer == 0 && window_ids.contains(&window.id))
            .filter_map(|window| {
                let application =
                    NSRunningApplication::runningApplicationWithProcessIdentifier(window.pid)?;
                if application.activationPolicy() == NSApplicationActivationPolicy::Prohibited
                    || is_own_application(&application)
                {
                    return None;
                }
                Some((window.id, app_instance_with_pid(&application, window.pid)))
            })
            .collect()
    })
}

/// A visible-alpha window-server entry on a modal-rescue layer (0, 3, or 8) owned by a running
/// non-prohibited application (#894).
#[derive(Clone, Debug)]
pub struct ModalWindowCandidate {
    pub window: PhysicalWindowId,
    pub frame: Rect,
    pub layer: i64,
}

/// Visible-alpha windows on layers 0, 3 (JetBrains `JDialog`), and 8 (AppKit modal panels)
/// of the running non-prohibited applications among `pids`.
#[must_use]
pub fn modal_window_candidates(pids: &HashSet<i32>) -> Option<Vec<ModalWindowCandidate>> {
    autoreleasepool(|_| {
        let windows = modal_window_server_windows()?;
        let mut apps: HashMap<i32, Option<AppInstanceId>> = HashMap::new();
        let mut candidates = Vec::new();
        for window in windows {
            // Looking an application up asks LaunchServices, so only those wanted are.
            if window.pid <= 0 || !pids.contains(&window.pid) {
                continue;
            }
            let app = apps.entry(window.pid).or_insert_with(|| {
                let application =
                    NSRunningApplication::runningApplicationWithProcessIdentifier(window.pid)?;
                if application.activationPolicy() == NSApplicationActivationPolicy::Prohibited
                    || is_own_application(&application)
                {
                    return None;
                }
                Some(app_instance_with_pid(&application, window.pid))
            });
            let Some(app) = app.clone() else {
                continue;
            };
            candidates.push(ModalWindowCandidate {
                window: PhysicalWindowId {
                    app,
                    window_id: window.id,
                },
                frame: window.frame,
                layer: window.layer,
            });
        }
        Some(candidates)
    })
}

/// Frame and layer of `id` if it is a visible-alpha window on a modal-rescue layer (0, 3, 8).
#[must_use]
pub fn modal_window_frame(id: &PhysicalWindowId) -> Option<(Rect, i64)> {
    autoreleasepool(|_| {
        if !process_incarnation_matches(&id.app) {
            return None;
        }
        modal_window_server_entry(id)
    })
}

pub(super) fn app_instance_with_pid(application: &NSRunningApplication, pid: i32) -> AppInstanceId {
    AppInstanceId {
        pid,
        launched_at: launch_time(application, pid),
    }
}

/// Trampoline-launched bundles (such as Xcode's `DeviceHub.app`, whose
/// `CFBundleExecutable` is `DevicesTrampoline`) can register an `LSASN` whose
/// `NSRunningApplication.processIdentifier()` reports `-1` even while the real
/// process owns windows in the window server. Match against window-server
/// owner PIDs to recover the real process identifier.
fn resolve_application_pid(application: &NSRunningApplication) -> Option<i32> {
    let pid = application.processIdentifier();
    if pid > 0 {
        return Some(pid);
    }
    let windows = window_server_windows(CGWindowListOption::OptionAll)?;
    let mut checked = HashSet::new();
    for window in windows {
        if window.pid <= 0 || !checked.insert(window.pid) {
            continue;
        }
        if NSRunningApplication::runningApplicationWithProcessIdentifier(window.pid)
            .is_some_and(|candidate| *candidate == *application)
        {
            return Some(window.pid);
        }
    }
    None
}

/// Processes started outside LaunchServices (a bare executable run from a
/// terminal) have no `launchDate`; their kernel start time identifies the
/// process incarnation instead.
pub(super) fn launch_time(application: &NSRunningApplication, pid: i32) -> u64 {
    application.launchDate().map_or_else(
        || process_start_time(pid).unwrap_or(0),
        |date| (date.timeIntervalSince1970() * 1000.0).round() as u64,
    )
}

/// `SZOMB` from `<sys/proc.h>`: the process has exited and awaits collection by its parent.
const ZOMBIE_PROCESS_STATUS: u32 = 5;

/// The kernel start time, in ms since the epoch, of the live process `pid`.
pub(super) fn process_start_time(pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: `info` is a writable buffer of exactly `size` bytes, and
    // `PROC_PIDTBSDINFO` writes at most one `proc_bsdinfo` into it.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: the kernel filled the whole struct.
    let info = unsafe { info.assume_init() };
    // An exited process its parent has not reaped yet is still listed, as a zombie.
    if info.pbi_status == ZOMBIE_PROCESS_STATUS {
        return None;
    }
    let millis = info.pbi_start_tvsec * 1000 + info.pbi_start_tvusec / 1000;
    (millis > 0).then_some(millis)
}

/// A fresh, unfiltered empty AXWindows list can confirm that an ordered-out
/// surface is stale. A hidden or unresponsive app provides no such evidence.
pub(crate) fn confirms_no_windows(id: &AppInstanceId) -> bool {
    let Some(application) = running_application(id) else {
        return false;
    };
    if application.isHidden() {
        return false;
    }
    let element = application_element(id.pid);
    // SAFETY: This fresh application element is valid. Bound this optional
    // request so an unresponsive app cannot hold up neighboring frame writes.
    if unsafe { element.set_messaging_timeout(0.05) } != AXError::Success {
        return false;
    }
    attribute::<CFArray>(&element, "AXWindows").is_ok_and(|windows| windows.count() == 0)
}

/// The user set the window aside: its app is hidden (⌘H) or the window is
/// minimized (⌘M). Its ordered-out surface then proves it left the layout,
/// unlike a snapshot that merely omitted it.
pub(crate) fn confirms_set_aside(window: &PhysicalWindowId) -> bool {
    match running_application(&window.app) {
        Some(application) => application.isHidden() || apply::cached_window_is_minimized(window),
        // During a `LaunchServices` gap (#1014) the hidden flag is unknown; minimized is not.
        None => {
            kernel_incarnation_matches(&window.app) && apply::cached_window_is_minimized(window)
        }
    }
}

/// The window is in macOS native fullscreen, on its own Space. Observation
/// skips such a window, so its tile leaves the layout until it exits (#740).
pub(crate) fn confirms_native_fullscreen(window: &PhysicalWindowId) -> bool {
    process_incarnation_matches(&window.app) && apply::cached_window_is_fullscreen(window)
}

/// True when `app` is running and has any window in macOS native fullscreen, either
/// observed during the latest snapshot (covering uncached HTML5 video fullscreen windows,
/// #1000) or via a cached handle.
pub(crate) fn confirms_app_native_fullscreen(app: &AppInstanceId) -> bool {
    process_incarnation_matches(app)
        && (observe::app_observed_native_fullscreen(app) || apply::cached_app_has_fullscreen(app))
}
