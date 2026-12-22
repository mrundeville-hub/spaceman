use std::{collections::HashMap, ffi::c_void, ptr, ptr::NonNull, sync::OnceLock};

use objc2::rc::autoreleasepool;
use objc2_app_kit::NSRunningApplication;
use objc2_application_services::{AXError, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect,
    CGSize, ConcreteType,
};
use objc2_core_graphics::{
    CGRectMakeWithDictionaryRepresentation, CGWindowID, CGWindowListCopyWindowInfo,
    CGWindowListCreateDescriptionFromArray, CGWindowListOption, kCGWindowAlpha, kCGWindowBounds,
    kCGWindowLayer, kCGWindowNumber, kCGWindowOwnerName, kCGWindowOwnerPID,
};

use crate::{AppInstanceId, PhysicalWindowId, Rect};

use super::launch_time;

type WindowIdFunction = unsafe extern "C" fn(&AXUIElement, *mut CGWindowID) -> AXError;

const AX_MESSAGING_TIMEOUT: f32 = 0.5;

pub(super) struct WindowServerWindow {
    pub(super) pid: i32,
    pub(super) id: u32,
    /// `kCGWindowLayer`: 0 (normal) or 3 (floating).
    pub(super) layer: i64,
    pub(super) frame: Rect,
}

pub(super) fn set_position(window: &AXUIElement, frame: Rect) -> AXError {
    let Some(value) = ax_value(
        AXValueType::CGPoint,
        CGPoint {
            x: f64::from(frame.x),
            y: f64::from(frame.y),
        },
    ) else {
        return AXError::Failure;
    };
    set_attribute(window, "AXPosition", &value)
}

pub(super) fn set_size(window: &AXUIElement, frame: Rect) -> AXError {
    let Some(value) = ax_value(
        AXValueType::CGSize,
        CGSize {
            width: f64::from(frame.width),
            height: f64::from(frame.height),
        },
    ) else {
        return AXError::Failure;
    };
    set_attribute(window, "AXSize", &value)
}

pub(super) fn window_frame(window: &AXUIElement) -> Option<Rect> {
    let position = ax_point(window, "AXPosition")?;
    let size = ax_size(window, "AXSize")?;
    Some(Rect {
        x: position.x.round() as i32,
        y: position.y.round() as i32,
        width: size.width.round() as i32,
        height: size.height.round() as i32,
    })
}

pub(super) fn onscreen_windows() -> Option<HashMap<i32, HashMap<CGWindowID, i64>>> {
    let list = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        0,
    )?;
    let mut windows = HashMap::<i32, HashMap<CGWindowID, i64>>::new();
    for entry in cf_array_items::<CFDictionary>(&list) {
        if let Some((pid, id, layer)) = window_server_identity(entry) {
            windows.entry(pid).or_default().insert(id, layer);
        }
    }
    Some(windows)
}

/// The window server's authoritative frame for a window. Accessibility frame
/// reads can lag behind reality for apps with asynchronous accessibility
/// servers (Electron); Core Graphics reflects the real position immediately.
/// The single-window variant (`kCGWindowListOptionIncludingWindow`) silently
/// returns nothing for some applications' windows, so this asks by ID and
/// takes only the full window list's word that a window is gone.
pub fn window_server_frame(id: &PhysicalWindowId) -> Option<Rect> {
    let frame = |windows: Vec<WindowServerWindow>| {
        windows
            .into_iter()
            .find(|window| window.id == id.window_id && window.pid == id.app.pid)
            .map(|window| window.frame)
    };
    window_descriptions([id.window_id])
        .and_then(|list| frame(ordinary_windows(&list)))
        .or_else(|| frame(window_server_windows(CGWindowListOption::OptionAll)?))
}

/// Window-server frames that include those of `windows`. Asking for a few
/// windows takes a fraction of a millisecond; a copy of the full list takes
/// several with hundreds of windows open, so that is read only when one of
/// `windows` is missing from the answer.
pub fn window_server_frames_of(windows: &[PhysicalWindowId]) -> Option<HashMap<CGWindowID, Rect>> {
    window_descriptions(windows.iter().map(|window| window.window_id))
        .map(|list| frame_map(ordinary_windows(&list)))
        .filter(|frames| {
            windows
                .iter()
                .all(|window| frames.contains_key(&window.window_id))
        })
        .or_else(window_server_frames)
}

/// What the window server knows of `ids` alone; those it does not answer for are left out.
fn window_descriptions(ids: impl IntoIterator<Item = CGWindowID>) -> Option<CFRetained<CFArray>> {
    let mut ids: Vec<*const c_void> = ids
        .into_iter()
        .map(|id| ptr::without_provenance(id as usize))
        .collect();
    // SAFETY: `ids` holds `ids.len()` values, copied by the call; null callbacks make the array
    // keep them as plain integers and never dereference them.
    let ids = unsafe {
        CFArray::new(
            None,
            ids.as_mut_ptr(),
            isize::try_from(ids.len()).ok()?,
            ptr::null(),
        )
    }?;
    // SAFETY: the array holds `CGWindowID`s as its values, as the function requires.
    unsafe { CGWindowListCreateDescriptionFromArray(Some(&ids)) }
}

/// `Dock` draws its Exposé surface here through macOS 26; `WindowManager` draws
/// its Show Desktop overlay here on macOS 27+.
pub(super) const EXPOSE_DOCK_LAYER: i64 = 18;
/// `WindowManager` draws its Mission Control and App Exposé shield here on macOS 27+.
pub(super) const EXPOSE_SHIELD_LAYER: i64 = 19;
/// macOS window level for Spaceman's non-activating, click-through visual overlays
/// (focus border, inactive-display dim, drag drop-zone outline): `NSFloatingWindowLevel (3) + 1`.
/// Sits above normal (0) and floating (3) app windows while staying below modal panels (8),
/// Dock (20), Spotlight (23), Menu Bar (24), Workspace HUD / Window Overlay (25), and Desk
/// Switcher (26), and is skipped by `hover_target` so Focus follows mouse passes through.
pub const CLICK_THROUGH_OVERLAY_LEVEL: i64 = 4;

/// macOS window level for Ghost Slots launch-reservation wells: `NSNormalWindowLevel (0) - 1`.
/// Sits above desktop wallpaper and icons while staying strictly below every normal (0) and
/// floating (3) app window, newly launched windows during AX settle/fade-out, focus/drag cues (4),
/// Dock (20), Spotlight (23), Menu Bar (24), Workspace HUD (25), and Desk Switcher (26), and is
/// skipped by `hover_target` so Focus follows mouse passes through.
pub const GHOST_OVERLAY_LEVEL: i64 = -1;

/// `kCGDockWindowLevel`: the Dock window sits at layer 20.
const DOCK_LAYER: i64 = 20;
/// `kCGPopUpMenuWindowLevel`: open menus, from the menu bar or a context menu.
const POP_UP_MENU_LAYER: i64 = 101;
/// A real Dock tile strip is always thinner than this along its short edge;
/// macOS 26/27's full-display Dock backdrop spans the entire screen (#729).
const DOCK_STRIP_MAX_THICKNESS: i32 = 200;
const DOCK_BUNDLE_ID: &str = "com.apple.dock";
const WINDOW_MANAGER_BUNDLE_ID: &str = "com.apple.WindowManager";

/// One on-screen window for [`hover_target`]: owner, ID, layer, alpha, frame
/// and WindowServer owner metadata.
#[derive(Clone, Debug)]
pub(super) struct StackedWindow<'a> {
    pub(super) pid: i32,
    pub(super) id: CGWindowID,
    pub(super) layer: i64,
    pub(super) alpha: f64,
    pub(super) frame: Rect,
    pub(super) owner_name: Option<&'a str>,
    pub(super) owner_bundle: Option<&'a str>,
}

fn is_visible_alpha(alpha: f64) -> bool {
    !alpha.is_nan() && alpha > 0.0
}

fn is_dock_owner(owner_bundle: Option<&str>, owner_name: Option<&str>) -> bool {
    match owner_bundle {
        Some(bundle) => bundle == DOCK_BUNDLE_ID,
        None => owner_name == Some("Dock"),
    }
}

fn is_window_manager_owner(owner_bundle: Option<&str>, owner_name: Option<&str>) -> bool {
    match owner_bundle {
        Some(bundle) => bundle == WINDOW_MANAGER_BUNDLE_ID,
        None => owner_name == Some("WindowManager"),
    }
}

pub(super) fn covers_any_screen(frame: Rect, screens: &[Rect]) -> bool {
    if frame.width <= 0 || frame.height <= 0 {
        return false;
    }
    let fx0 = i64::from(frame.x);
    let fy0 = i64::from(frame.y);
    let fx1 = fx0 + i64::from(frame.width);
    let fy1 = fy0 + i64::from(frame.height);
    screens.iter().any(|screen| {
        let sx0 = i64::from(screen.x);
        let sy0 = i64::from(screen.y);
        let sx1 = sx0 + i64::from(screen.width);
        let sy1 = sy0 + i64::from(screen.height);
        screen.width > 0
            && screen.height > 0
            && fx0 <= sx0 + 1
            && fy0 <= sy0 + 1
            && fx1 + 1 >= sx1
            && fy1 + 1 >= sy1
    })
}

/// Whether an on-screen window entry is a live Mission Control, App Exposé, or
/// Show Desktop overlay surface:
/// - macOS ≤26: `com.apple.dock` at layer 18 covering a display;
/// - macOS 27+: `com.apple.WindowManager` at layer 19 (Mission Control / App
///   Exposé shield) or layer 18 (Show Desktop) covering a display.
///
/// Requiring display-sized bounds rejects Stage Manager's small off-strip icon
/// surfaces at layer 19, and matching by bundle ID handles localized Dock owner
/// names while rejecting unrelated processes.
pub(super) fn is_expose_overlay_surface(
    layer: i64,
    frame: Rect,
    screens: &[Rect],
    owner_bundle: Option<&str>,
    owner_name: Option<&str>,
) -> bool {
    if !covers_any_screen(frame, screens) {
        return false;
    }
    match layer {
        EXPOSE_DOCK_LAYER => {
            is_dock_owner(owner_bundle, owner_name)
                || is_window_manager_owner(owner_bundle, owner_name)
        }
        EXPOSE_SHIELD_LAYER => is_window_manager_owner(owner_bundle, owner_name),
        _ => false,
    }
}

fn owner_bundle_for_pid(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .and_then(|app| app.bundleIdentifier())
        .map(|id| id.to_string())
}

/// Whether Mission Control, App Exposé, or Show Desktop is currently on screen.
#[must_use]
pub fn mission_control_active(screens: &[Rect]) -> bool {
    if screens.is_empty() {
        return false;
    }
    let active = autoreleasepool(|_| {
        let Some(list) = CGWindowListCopyWindowInfo(
            CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
            0,
        ) else {
            return false;
        };
        for entry in cf_array_items::<CFDictionary>(&list) {
            let Some((pid, _, layer)) = window_server_entry(entry) else {
                continue;
            };
            if !matches!(layer, EXPOSE_DOCK_LAYER | EXPOSE_SHIELD_LAYER) || pid <= 0 {
                continue;
            }
            let Some(frame) = window_server_bounds(entry) else {
                continue;
            };
            if !covers_any_screen(frame, screens) {
                continue;
            }
            let bundle = owner_bundle_for_pid(pid);
            let owner_name = window_server_owner_name(entry);
            if is_expose_overlay_surface(
                layer,
                frame,
                screens,
                bundle.as_deref(),
                owner_name.as_deref(),
            ) {
                return true;
            }
        }
        false
    });
    if active {
        super::spaces::note_mission_control();
    }
    active
}

/// Transparent overlays (`alpha <= 0`), Spaceman's own click-through visual
/// overlays at [CLICK_THROUGH_OVERLAY_LEVEL], and macOS 26/27's full-display
/// Dock backdrop at layer 20 do not intercept pointer focus (#729, #886). Narrow
/// Dock strips, menus, popovers, Spotlight and Spaceman's interactive windows
/// (HUD, Settings, Window Overlay, Desk Switcher) still block.
fn skip_hover_overlay(window: &StackedWindow<'_>, own_pid: i32) -> bool {
    if !is_visible_alpha(window.alpha) {
        return true;
    }
    if window.pid == own_pid
        && matches!(
            window.layer,
            CLICK_THROUGH_OVERLAY_LEVEL | GHOST_OVERLAY_LEVEL
        )
    {
        return true;
    }
    window.layer == DOCK_LAYER
        && is_dock_owner(window.owner_bundle, window.owner_name)
        && window.frame.width > DOCK_STRIP_MAX_THICKNESS
        && window.frame.height > DOCK_STRIP_MAX_THICKNESS
}

fn has_expose_overlay(stack: &[StackedWindow<'_>], screens: &[Rect]) -> bool {
    stack.iter().any(|window| {
        is_expose_overlay_surface(
            window.layer,
            window.frame,
            screens,
            window.owner_bundle,
            window.owner_name,
        )
    })
}

fn hover_target_unchecked(
    stack: &[StackedWindow<'_>],
    point: (i32, i32),
    own_pid: i32,
) -> Option<CGWindowID> {
    if stack
        .iter()
        .any(|window| window.layer == POP_UP_MENU_LAYER && is_visible_alpha(window.alpha))
    {
        return None;
    }
    let front = stack.iter().find(|window| {
        window.frame.contains(point.0, point.1) && !skip_hover_overlay(window, own_pid)
    })?;
    (front.layer == 0 && front.pid != own_pid).then_some(front.id)
}

/// The window focus follows mouse may focus at `point`: the front-most
/// interactive window there, when it is an ordinary (layer 0) window of
/// another process and no menu or Mission Control / Exposé overlay is open.
/// The menu bar, a narrow Dock strip, a menu, a popover, Spotlight or
/// Spaceman's own HUD and Settings in front of the point give nothing, while
/// transparent overlays and the Dock's full-display layer-20 backdrop are
/// skipped (#729). `stack` is front to back.
#[cfg(test)]
pub(super) fn hover_target(
    stack: &[StackedWindow<'_>],
    screens: &[Rect],
    point: (i32, i32),
    own_pid: i32,
) -> Option<CGWindowID> {
    if has_expose_overlay(stack, screens) {
        return None;
    }
    hover_target_unchecked(stack, point, own_pid)
}

/// [`hover_target`] over the windows on screen now. Core Graphics and PID
/// bundle lookup only: no Accessibility calls, so the main thread may ask on
/// every pointer rest.
pub fn hover_window_at(point: (i32, i32), screens: &[Rect]) -> Option<CGWindowID> {
    autoreleasepool(|_| {
        let list = CGWindowListCopyWindowInfo(
            CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
            0,
        )?;
        let owned: Vec<_> = cf_array_items::<CFDictionary>(&list)
            .filter_map(|entry| {
                let (pid, id, layer) = window_server_entry(entry)?;
                let frame = window_server_bounds(entry)?;
                let alpha = window_server_alpha(entry);
                let owner_name = window_server_owner_name(entry);
                let owner_bundle =
                    matches!(layer, EXPOSE_DOCK_LAYER | EXPOSE_SHIELD_LAYER | DOCK_LAYER)
                        .then(|| owner_bundle_for_pid(pid))
                        .flatten();
                Some((pid, id, layer, alpha, frame, owner_name, owner_bundle))
            })
            .collect();
        let stack: Vec<_> = owned
            .iter()
            .map(
                |(pid, id, layer, alpha, frame, owner_name, owner_bundle)| StackedWindow {
                    pid: *pid,
                    id: *id,
                    layer: *layer,
                    alpha: *alpha,
                    frame: *frame,
                    owner_name: owner_name.as_deref(),
                    owner_bundle: owner_bundle.as_deref(),
                },
            )
            .collect();
        if has_expose_overlay(&stack, screens) {
            super::spaces::note_mission_control();
            return None;
        }
        let own_pid = i32::try_from(std::process::id()).ok()?;
        hover_target_unchecked(&stack, point, own_pid)
    })
}

/// How far outside its frame the pointer can still grab a window's edge to
/// resize it. macOS puts much of a window's resize border outside the frame,
/// so an edge drag often starts in a gap or over the neighboring window.
const RESIZE_BORDER_REACH: i32 = 10;

/// Every window the pointer may be acting on, front to back with its current
/// frame: the window under the point and any whose resize border reaches it.
/// Hit-tests window-server geometry, without synchronous AX calls or native
/// handles crossing the main-thread/worker boundary.
pub fn windows_at_point(point: (i32, i32)) -> Vec<(PhysicalWindowId, Rect)> {
    autoreleasepool(|_| {
        let Some(windows) = window_server_windows(CGWindowListOption::OptionOnScreenOnly) else {
            return Vec::new();
        };
        windows_reaching_point(&windows, point)
            .filter_map(|window| {
                let application =
                    NSRunningApplication::runningApplicationWithProcessIdentifier(window.pid)?;
                let launched_at = launch_time(&application, window.pid);
                (launched_at != 0).then_some((
                    PhysicalWindowId {
                        app: AppInstanceId {
                            pid: window.pid,
                            launched_at,
                        },
                        window_id: window.id,
                    },
                    window.frame,
                ))
            })
            .collect()
    })
}

pub(super) fn windows_reaching_point(
    windows: &[WindowServerWindow],
    point: (i32, i32),
) -> impl Iterator<Item = &WindowServerWindow> {
    windows.iter().filter(move |window| {
        window
            .frame
            .contains_within(point.0, point.1, RESIZE_BORDER_REACH)
    })
}

/// Window-server frames for every ordinary window in one list copy. Use this
/// instead of [`window_server_frame`] when checking more than one window.
pub fn window_server_frames() -> Option<HashMap<CGWindowID, Rect>> {
    window_server_frame_map(CGWindowListOption::OptionAll)
}

/// On-screen window-server IDs, front-most first.
pub fn onscreen_window_order() -> Option<Vec<CGWindowID>> {
    Some(
        window_server_windows(CGWindowListOption::OptionOnScreenOnly)?
            .into_iter()
            .map(|window| window.id)
            .collect(),
    )
}

/// Window layers eligible for off-screen modal dialog rescue (#894):
/// - `0` (`kCGNormalWindowLevel`): normal dialogs and sheets
/// - `3` (`NSFloatingWindowLevel`): JetBrains Runtime owned `JDialog`s (IntelliJ Confirm Exit)
/// - `8` (`NSModalPanelWindowLevel`): AppKit `runModalForWindow:` / `NSAlert` panels
fn is_modal_rescue_layer(layer: i64) -> bool {
    matches!(layer, 0 | 3 | 8)
}

/// Visible-alpha windows on modal-rescue layers (0, 3, 8) across the full window server list.
pub(super) fn modal_window_server_windows() -> Option<Vec<WindowServerWindow>> {
    let list = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionAll | CGWindowListOption::ExcludeDesktopElements,
        0,
    )?;
    let mut windows = Vec::new();
    for entry in cf_array_items::<CFDictionary>(&list) {
        let Some((pid, id, layer)) = window_server_entry(entry) else {
            continue;
        };
        if !is_modal_rescue_layer(layer) || !is_visible_alpha(window_server_alpha(entry)) {
            continue;
        }
        let Some(frame) = window_server_bounds(entry) else {
            continue;
        };
        windows.push(WindowServerWindow {
            pid,
            id,
            layer,
            frame,
        });
    }
    Some(windows)
}

/// Frame and layer of `id` if it is a visible-alpha window on a modal-rescue layer (0, 3, 8).
pub(super) fn modal_window_server_entry(id: &PhysicalWindowId) -> Option<(Rect, i64)> {
    // `Some(None)`: listed, but not such a window.
    let find = |list: CFRetained<CFArray>| {
        cf_array_items::<CFDictionary>(&list).find_map(|entry| {
            let (pid, wid, layer) = window_server_entry(entry)?;
            (pid == id.app.pid && wid == id.window_id).then(|| {
                (is_modal_rescue_layer(layer) && is_visible_alpha(window_server_alpha(entry)))
                    .then(|| window_server_bounds(entry).map(|frame| (frame, layer)))
                    .flatten()
            })
        })
    };
    window_descriptions([id.window_id])
        .and_then(find)
        .or_else(|| {
            find(CGWindowListCopyWindowInfo(
                CGWindowListOption::OptionAll | CGWindowListOption::ExcludeDesktopElements,
                0,
            )?)
        })
        .flatten()
}

/// Window-server frames for every ordinary window currently on screen. A
/// window listed here exists and is visible even when an app's Accessibility
/// snapshot momentarily omits it.
pub fn onscreen_window_frames() -> Option<HashMap<CGWindowID, Rect>> {
    window_server_frame_map(CGWindowListOption::OptionOnScreenOnly)
}

pub(super) fn window_server_windows(
    options: CGWindowListOption,
) -> Option<Vec<WindowServerWindow>> {
    let list = CGWindowListCopyWindowInfo(options | CGWindowListOption::ExcludeDesktopElements, 0)?;
    Some(ordinary_windows(&list))
}

/// The ordinary windows among the window server's descriptions in `list`.
fn ordinary_windows(list: &CFArray) -> Vec<WindowServerWindow> {
    cf_array_items::<CFDictionary>(list)
        .filter_map(|entry| {
            let (pid, id, layer) = window_server_identity(entry)?;
            Some(WindowServerWindow {
                pid,
                id,
                layer,
                frame: window_server_bounds(entry)?,
            })
        })
        .collect()
}

fn frame_map(windows: Vec<WindowServerWindow>) -> HashMap<CGWindowID, Rect> {
    windows
        .into_iter()
        .map(|window| (window.id, window.frame))
        .collect()
}

fn window_server_frame_map(options: CGWindowListOption) -> Option<HashMap<CGWindowID, Rect>> {
    window_server_windows(options).map(frame_map)
}

/// An ordinary window's owner, ID and layer: layers 0 (normal) and 3 (floating) only.
fn window_server_identity(entry: &CFDictionary) -> Option<(i32, u32, i64)> {
    window_server_entry(entry).filter(|(_, _, layer)| matches!(layer, 0 | 3))
}

/// Any on-screen window's owner, ID and layer, menus and the menu bar included.
pub(super) fn window_server_entry(entry: &CFDictionary) -> Option<(i32, u32, i64)> {
    // SAFETY: CoreGraphics window-info keys are process-lifetime static `CFString`s.
    let layer = dictionary_number(entry, unsafe { kCGWindowLayer })?;
    // SAFETY: CoreGraphics window-info keys are process-lifetime static `CFString`s.
    let id = dictionary_number(entry, unsafe { kCGWindowNumber })
        .and_then(|id| u32::try_from(id).ok())?;
    // SAFETY: CoreGraphics window-info keys are process-lifetime static `CFString`s.
    let pid = dictionary_number(entry, unsafe { kCGWindowOwnerPID })
        .and_then(|pid| i32::try_from(pid).ok())?;
    Some((pid, id, layer))
}

pub(super) fn window_server_bounds(entry: &CFDictionary) -> Option<Rect> {
    // SAFETY: `kCGWindowBounds` is a process-lifetime static `CFString`.
    let bounds = dictionary_value::<CFDictionary>(entry, unsafe { kCGWindowBounds })?;
    let mut frame = CGRect::ZERO;
    // SAFETY: `bounds` is a valid CoreGraphics rect dictionary and `frame` is writable stack storage.
    unsafe { CGRectMakeWithDictionaryRepresentation(Some(bounds), ptr::from_mut(&mut frame)) }
        .then_some(Rect {
            x: frame.origin.x.round() as i32,
            y: frame.origin.y.round() as i32,
            width: frame.size.width.round() as i32,
            height: frame.size.height.round() as i32,
        })
}

pub(super) fn dictionary_value<'a, T: ConcreteType>(
    dictionary: &'a CFDictionary,
    key: &CFString,
) -> Option<&'a T> {
    // SAFETY: `dictionary` retains its Core Foundation values for the lifetime `'a`, and `key`
    // is a valid `CFStringRef`.
    let raw = unsafe { dictionary.value((key as *const CFString).cast::<c_void>()) };
    // SAFETY: `raw` is either null or a Core Foundation object owned by `dictionary`.
    unsafe { raw.cast::<CFType>().as_ref() }?.downcast_ref::<T>()
}

pub(super) fn window_server_alpha(entry: &CFDictionary) -> f64 {
    // SAFETY: `kCGWindowAlpha` is a process-lifetime static `CFString`.
    dictionary_value::<CFNumber>(entry, unsafe { kCGWindowAlpha })
        .and_then(CFNumber::as_f64)
        .unwrap_or(1.0)
}

pub(super) fn window_server_owner_name(entry: &CFDictionary) -> Option<String> {
    // SAFETY: `kCGWindowOwnerName` is a process-lifetime static `CFString`.
    dictionary_value::<CFString>(entry, unsafe { kCGWindowOwnerName }).map(ToString::to_string)
}

fn dictionary_number(dictionary: &CFDictionary, key: &CFString) -> Option<i64> {
    dictionary_value::<CFNumber>(dictionary, key)?.as_i64()
}

pub(super) fn physical_window_id(
    app: &AppInstanceId,
    element: &AXUIElement,
) -> Option<PhysicalWindowId> {
    static FUNCTION: OnceLock<Option<WindowIdFunction>> = OnceLock::new();
    let function = FUNCTION
        .get_or_init(|| {
            // SAFETY: Looks up the private HIServices symbol in the current process image.
            let symbol =
                unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"_AXUIElementGetWindow".as_ptr()) };
            if symbol.is_null() {
                crate::agent_log::write_line(
                    "spaceman: private symbol _AXUIElementGetWindow is unavailable; Accessibility window ID matching is disabled\n",
                );
                return None;
            }
            // SAFETY: `_AXUIElementGetWindow` has C signature `(AXUIElementRef, CGWindowID*) -> AXError`.
            Some(unsafe { std::mem::transmute::<*mut libc::c_void, WindowIdFunction>(symbol) })
        })
        .as_ref()?;
    let mut window_id = 0;
    // SAFETY: `element` is a live `AXUIElement` and `window_id` is a valid out-pointer.
    let error = unsafe { function(element, &mut window_id) };
    (error == AXError::Success && window_id != 0).then(|| PhysicalWindowId {
        app: app.clone(),
        window_id,
    })
}

pub(super) fn should_ignore_missing_window_id(role: Option<&str>, subrole: Option<&str>) -> bool {
    match role {
        Some("AXWindow") => subrole.is_some_and(|subrole| subrole != "AXStandardWindow"),
        Some(_) => true,
        None => false,
    }
}

/// Returns true when an Accessibility entry in `AXWindows` / `AXFocusedWindow` that has no
/// `CGWindowID` is demonstrably not a standard window (for example Finder's `AXScrollArea` /
/// `AXDesktop` entry), so callers can skip it instead of marking the entire app unavailable.
pub(super) fn is_non_standard_window_element(element: &AXUIElement) -> bool {
    let role = attribute::<CFString>(element, "AXRole")
        .ok()
        .map(|value| value.to_string());
    if role.as_deref().is_some_and(|value| value != "AXWindow") {
        return true;
    }
    let subrole = attribute::<CFString>(element, "AXSubrole")
        .ok()
        .map(|value| value.to_string());
    should_ignore_missing_window_id(role.as_deref(), subrole.as_deref())
}

/// Whether an Accessibility role/subrole pair names Finder's desktop (`AXDesktop`).
pub(super) fn is_desktop_role(role: Option<&str>, subrole: Option<&str>) -> bool {
    role == Some("AXDesktop") || subrole == Some("AXDesktop")
}

/// Whether an Accessibility role names a sheet, which macOS attaches to another window.
pub(super) fn is_sheet_role(role: Option<&str>) -> bool {
    role == Some("AXSheet")
}

/// The window `element` is attached to when it is a sheet, else `None`. A sheet (such as
/// Chrome's "Allow remote debugging?") becomes the app's `AXFocusedWindow` with a window ID of
/// its own that no workspace owns; its parent is the window a workspace owns (#1017).
pub(super) fn sheet_parent(element: &AXUIElement) -> Option<CFRetained<AXUIElement>> {
    set_ax_timeout(element);
    let role = attribute::<CFString>(element, "AXRole").ok()?.to_string();
    if !is_sheet_role(Some(&role)) {
        return None;
    }
    let parent = attribute::<AXUIElement>(element, "AXWindow").ok()?;
    set_ax_timeout(&parent);
    Some(parent)
}

/// Whether `element` is Finder's desktop: selecting a desktop item makes it Finder's
/// `AXFocusedWindow`, which has no `CGWindowID` (#991).
pub(super) fn is_desktop_element(element: &AXUIElement) -> bool {
    let role = attribute::<CFString>(element, "AXRole")
        .ok()
        .map(|value| value.to_string());
    let subrole = attribute::<CFString>(element, "AXSubrole")
        .ok()
        .map(|value| value.to_string());
    is_desktop_role(role.as_deref(), subrole.as_deref())
}

pub(super) fn is_settable(element: &AXUIElement, name: &'static str) -> Result<bool, AXError> {
    let attribute = CFString::from_static_str(name);
    let mut settable = 0;
    // SAFETY: `attribute` is valid and `settable` is writable stack storage.
    let error = unsafe { element.is_attribute_settable(&attribute, NonNull::from(&mut settable)) };
    (error == AXError::Success)
        .then_some(settable != 0)
        .ok_or(error)
}

pub(super) fn optional_bool_attribute(
    element: &AXUIElement,
    name: &'static str,
) -> Result<bool, AXError> {
    match attribute::<CFBoolean>(element, name).map(|value| value.value()) {
        Ok(value) => Ok(value),
        Err(AXError::NoValue | AXError::AttributeUnsupported) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn attribute<T: ConcreteType>(
    element: &AXUIElement,
    name: &'static str,
) -> Result<CFRetained<T>, AXError> {
    let name = CFString::from_static_str(name);
    let mut raw: *const CFType = ptr::null();
    // SAFETY: `copy_attribute_value` follows the Core Foundation Copy rule into `raw`.
    let error = unsafe { element.copy_attribute_value(&name, NonNull::from(&mut raw)) };
    if error != AXError::Success {
        return Err(error);
    }
    let Some(raw) = NonNull::new(raw.cast_mut()) else {
        return Err(AXError::NoValue);
    };
    // SAFETY: `raw` is a +1 retained `CFTypeRef` returned on `AXError::Success`.
    unsafe { CFRetained::from_raw(raw) }
        .downcast()
        .map_err(|_| AXError::IllegalArgument)
}

pub(super) fn cf_array_items<'a, T: ConcreteType + 'a>(
    array: &'a CFArray,
) -> impl Iterator<Item = &'a T> + 'a {
    (0..array.count()).filter_map(move |index| {
        // SAFETY: `index` is within `0..array.count()`.
        let raw = unsafe { array.value_at_index(index) };
        // SAFETY: `raw` is null or a Core Foundation object retained by `array` for `'a`.
        unsafe { raw.cast::<CFType>().as_ref() }?.downcast_ref::<T>()
    })
}

pub(super) fn application_element(pid: i32) -> CFRetained<AXUIElement> {
    // SAFETY: `AXUIElementCreateApplication` safely creates a wrapper for any PID.
    let application = unsafe { AXUIElement::new_application(pid) };
    set_ax_timeout(&application);
    application
}

pub(super) fn set_ax_timeout(element: &AXUIElement) {
    // SAFETY: Setting a messaging timeout on a live `AXUIElement` has no pointer preconditions.
    let _: AXError = unsafe { element.set_messaging_timeout(AX_MESSAGING_TIMEOUT) };
}

pub(super) fn set_attribute(element: &AXUIElement, name: &'static str, value: &CFType) -> AXError {
    // SAFETY: Both `CFString` and `value` are valid Core Foundation objects for the call.
    unsafe { element.set_attribute_value(&CFString::from_static_str(name), value) }
}

fn ax_value<T>(kind: AXValueType, mut value: T) -> Option<CFRetained<AXValue>> {
    // SAFETY: `value` matches the caller's `AXValueType` (`CGPoint` or `CGSize`) on the stack.
    unsafe { AXValue::new(kind, NonNull::from(&mut value).cast::<c_void>()) }
}

fn ax_value_get<T: Copy>(
    element: &AXUIElement,
    name: &'static str,
    kind: AXValueType,
    mut zero: T,
) -> Option<T> {
    let value = attribute::<AXValue>(element, name).ok()?;
    // SAFETY: `zero` matches the layout expected by `kind` (`CGPoint` or `CGSize`).
    unsafe {
        value
            .value(kind, NonNull::from(&mut zero).cast::<c_void>())
            .then_some(zero)
    }
}

fn ax_point(element: &AXUIElement, name: &'static str) -> Option<CGPoint> {
    ax_value_get(element, name, AXValueType::CGPoint, CGPoint::ZERO)
}

fn ax_size(element: &AXUIElement, name: &'static str) -> Option<CGSize> {
    ax_value_get(element, name, AXValueType::CGSize, CGSize::ZERO)
}
