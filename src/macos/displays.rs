//! Display discovery: each connected screen's stable ID, name and visible frame.

use std::{collections::HashMap, ptr::NonNull};

use objc2::{MainThreadMarker, rc::autoreleasepool};
use objc2_app_kit::{NSApplication, NSScreen};
use objc2_core_foundation::{CFRetained, CFUUID};
use objc2_foundation::{NSArray, NSNumber, ns_string};

use crate::{DisplaySelector, Rect, geometry::union_rect};

use super::SnapshotError;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *const CFUUID;
    fn CGDisplayIsBuiltin(display: u32) -> u32;
    fn CGDisplayIsAsleep(display: u32) -> u32;
    fn CGGetOnlineDisplayList(
        max_displays: u32,
        online_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
}

pub(super) fn main_output() -> Result<Rect, SnapshotError> {
    Ok(outputs()?.main().frame)
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct DisplayOutput {
    pub id: String,
    pub name: String,
    pub frame: Rect,
    pub is_main: bool,
}

/// Summary of connected built-in vs external displays, used for
/// `settings.pause_on_builtin_display`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DisplayTopology {
    pub builtin: usize,
    pub external: usize,
}

impl DisplayTopology {
    /// Builds a topology from each connected display's `is_builtin` flag.
    #[must_use]
    pub fn from_builtin_flags(displays: impl IntoIterator<Item = bool>) -> Self {
        let mut topology = Self::default();
        for is_builtin in displays {
            if is_builtin {
                topology.builtin += 1;
            } else {
                topology.external += 1;
            }
        }
        topology
    }

    /// True when at least one built-in display is connected and zero external displays are attached.
    /// Desktop Macs (0 built-in displays) return `false`.
    #[must_use]
    pub const fn is_builtin_only(self) -> bool {
        self.builtin > 0 && self.external == 0
    }

    /// True when at least one external display is connected.
    #[must_use]
    pub const fn has_external(self) -> bool {
        self.external > 0
    }
}

/// Maximum distance outside a display's visible tiling frame (in points) that a
/// synthetic `DisplayOutputs::new` still attributes to that display's reserved
/// menu-bar or Dock strip when full physical screen bounds were not provided.
const SYNTHETIC_STRIP_MARGIN: i64 = 256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayOutputs {
    displays: Vec<DisplayOutput>,
    /// Full physical screen bounds (including menu bar, notch, and Dock), parallel
    /// to `displays`, when discovered from macOS `NSScreen` or supplied via
    /// `with_bounds`. `None` when constructed from usable frames alone.
    bounds: Option<Vec<Rect>>,
    main_index: usize,
    /// The laptop's own panel, when it is on.
    builtin_index: Option<usize>,
}

impl DisplayOutputs {
    pub fn new(displays: Vec<DisplayOutput>) -> Result<Self, SnapshotError> {
        let Some(main_index) = displays.iter().position(|display| display.is_main) else {
            return Err(SnapshotError::MainScreenUnavailable);
        };
        Ok(Self {
            displays,
            bounds: None,
            main_index,
            builtin_index: None,
        })
    }

    #[must_use]
    pub const fn with_builtin(mut self, index: Option<usize>) -> Self {
        self.builtin_index = index;
        self
    }

    /// Whether `frame` is the built-in display's.
    #[must_use]
    pub fn is_builtin(&self, frame: Rect) -> bool {
        self.builtin_index
            .and_then(|index| self.displays.get(index))
            .is_some_and(|display| display.frame == frame)
    }

    pub fn with_bounds(
        displays: Vec<DisplayOutput>,
        bounds: Vec<Rect>,
    ) -> Result<Self, SnapshotError> {
        let mut outputs = Self::new(displays)?;
        if bounds.len() == outputs.displays.len() {
            outputs.bounds = Some(bounds);
        }
        Ok(outputs)
    }

    #[must_use]
    pub fn displays(&self) -> &[DisplayOutput] {
        &self.displays
    }

    #[must_use]
    pub fn main(&self) -> &DisplayOutput {
        &self.displays[self.main_index]
    }

    #[must_use]
    pub fn secondary(&self) -> Option<&DisplayOutput> {
        self.displays.iter().find(|display| !display.is_main)
    }

    #[must_use]
    pub fn resolve_exact(&self, selector: &DisplaySelector) -> Option<&DisplayOutput> {
        match selector {
            DisplaySelector::Main => Some(self.main()),
            DisplaySelector::Secondary => self.secondary(),
            DisplaySelector::Preferred(preferred) => self
                .displays
                .iter()
                .find(|display| display.id == *preferred || display.name == *preferred),
        }
    }

    #[must_use]
    pub fn resolve(&self, selector: &DisplaySelector) -> &DisplayOutput {
        self.resolve_exact(selector).unwrap_or_else(|| self.main())
    }

    /// The canonical `config.toml` selector for `display`: `main`, `secondary` (the first
    /// non-main display), or the display's own ID for every display past those two.
    #[must_use]
    pub fn selector_for(&self, display: &DisplayOutput) -> DisplaySelector {
        if display.is_main {
            DisplaySelector::Main
        } else if self
            .secondary()
            .is_some_and(|secondary| secondary.id == display.id)
        {
            DisplaySelector::Secondary
        } else {
            DisplaySelector::Preferred(display.id.clone())
        }
    }

    /// Every display left to right, then top to bottom, ties broken by ID.
    #[must_use]
    pub fn ordered(&self) -> Vec<&DisplayOutput> {
        let mut displays: Vec<_> = self.displays.iter().collect();
        displays.sort_by(|left, right| {
            (left.frame.x, left.frame.y, left.id.as_str()).cmp(&(
                right.frame.x,
                right.frame.y,
                right.id.as_str(),
            ))
        });
        displays
    }

    /// `display`'s name for people: its product name, and when another connected display
    /// shares that name, where it sits among them in place of the "(1)" / "(2)" macOS appends.
    /// Twins whose horizontal ranges all overlap are a stack ("top", "bottom", "2 from top");
    /// any others go left to right ("left", "right", "2 from left").
    #[must_use]
    pub fn label(&self, display: &DisplayOutput) -> String {
        let base = product_name(&display.name);
        let mut twins: Vec<&DisplayOutput> = self
            .ordered()
            .into_iter()
            .filter(|other| product_name(&other.name) == base)
            .collect();
        if twins.len() < 2 || !twins.iter().any(|other| other.id == display.id) {
            return display.name.clone();
        }
        let stacked = twins.iter().enumerate().all(|(index, first)| {
            twins[index + 1..]
                .iter()
                .all(|second| overlap_horizontally(first.frame, second.frame))
        });
        if stacked {
            twins.sort_by_key(|twin| (twin.frame.y, twin.frame.x, twin.id.as_str()));
        }
        let Some(index) = twins.iter().position(|other| other.id == display.id) else {
            return display.name.clone();
        };
        let position = match (twins.len(), stacked, index) {
            (2, true, 0) => "top".to_owned(),
            (2, true, _) => "bottom".to_owned(),
            (2, false, 0) => "left".to_owned(),
            (2, false, _) => "right".to_owned(),
            (_, true, _) => format!("{} from top", index + 1),
            (_, false, _) => format!("{} from left", index + 1),
        };
        format!("{base} ({position})")
    }

    pub fn frames(&self) -> impl Iterator<Item = Rect> + '_ {
        self.displays.iter().map(|display| display.frame)
    }

    /// Each display's full bounds, menu bar and Dock included, or its visible
    /// frame when only those were provided.
    #[must_use]
    pub fn screens(&self) -> Vec<Rect> {
        self.bounds
            .clone()
            .unwrap_or_else(|| self.frames().collect())
    }

    #[must_use]
    pub fn union(&self) -> Rect {
        self.frames().fold(self.main().frame, union_rect)
    }

    /// The smallest rectangle around every display's full bounds, menu bar and Dock strips
    /// included: where observation looks for windows (#586).
    #[must_use]
    pub fn screen_union(&self) -> Rect {
        let screens = self.screens();
        screens
            .iter()
            .copied()
            .fold(screens[self.main_index], union_rect)
    }

    /// Physical display containing `point`, including its menu-bar and Dock strips.
    ///
    /// Uses full `NSScreen::frame()` bounds when available (with a 1-point tolerance
    /// for rounded screen-edge pointer coordinates). When only usable frames were
    /// provided (synthetic fixtures), falls back to the nearest display whose frame
    /// lies within a reserved-strip margin.
    #[must_use]
    pub fn display_at(&self, point: (i32, i32)) -> Option<&DisplayOutput> {
        let (x, y) = point;
        if let Some(bounds) = &self.bounds {
            if let Some(index) = bounds.iter().position(|rect| rect.contains(x, y)) {
                return Some(&self.displays[index]);
            }
            return self.nearest_within(bounds, x, y, 1);
        }
        if let Some(display) = self.displays.iter().find(|d| d.frame.contains(x, y)) {
            return Some(display);
        }
        let frames: Vec<Rect> = self.displays.iter().map(|d| d.frame).collect();
        self.nearest_within(&frames, x, y, SYNTHETIC_STRIP_MARGIN)
    }

    /// Physical display for `point`, matching menu-bar and Dock strips and falling
    /// back to the nearest display rather than jumping straight to main.
    #[must_use]
    pub fn display_for_point(&self, point: (i32, i32)) -> &DisplayOutput {
        if let Some(display) = self.display_at(point) {
            return display;
        }
        let (x, y) = point;
        let rects = self.bounds.as_deref();
        self.displays
            .iter()
            .enumerate()
            .min_by_key(|(index, display)| {
                let rect = rects.map_or(display.frame, |bounds| bounds[*index]);
                let (dx, dy) = rect_axis_distance(rect, x, y);
                (dx * dx + dy * dy, !display.is_main)
            })
            .map_or_else(|| self.main(), |(_, display)| display)
    }

    fn nearest_within(
        &self,
        rects: &[Rect],
        x: i32,
        y: i32,
        max_margin: i64,
    ) -> Option<&DisplayOutput> {
        self.displays
            .iter()
            .enumerate()
            .filter_map(|(index, display)| {
                let (dx, dy) = rect_axis_distance(rects[index], x, y);
                (dx <= max_margin && dy <= max_margin).then_some((
                    dx * dx + dy * dy,
                    !display.is_main,
                    display,
                ))
            })
            .min_by_key(|(distance, not_main, _)| (*distance, *not_main))
            .map(|(_, _, display)| display)
    }
}

pub fn outputs() -> Result<DisplayOutputs, SnapshotError> {
    autoreleasepool(|_| {
        let marker = MainThreadMarker::new().ok_or(SnapshotError::MainThreadRequired)?;
        // Without an initialized `NSApplication` (e.g. in the standalone `spaceman displays`
        // CLI), AppKit reports `screensHaveSeparateSpaces == false` and includes secondary
        // displays' menu bars inside `NSScreen::visibleFrame` (#357).
        let _ = NSApplication::sharedApplication(marker);
        let screens = NSScreen::screens(marker);
        let primary_height =
            primary_screen_height(&screens).ok_or(SnapshotError::MainScreenUnavailable)?;
        let mut displays = Vec::with_capacity(screens.count());
        let mut bounds = Vec::with_capacity(screens.count());
        let mut builtin = None;
        for index in 0..screens.count() {
            let screen = screens.objectAtIndex(index);
            let frame = screen.frame();
            let display_id =
                screen_display_id(&screen).ok_or(SnapshotError::MainScreenUnavailable)?;
            if is_builtin(display_id) {
                builtin = Some(index);
            }
            displays.push(DisplayOutput {
                id: display_uuid(display_id).unwrap_or_else(|| display_id.to_string()),
                name: screen.localizedName().to_string(),
                frame: screen_output(&screen, primary_height),
                is_main: frame.origin.x == 0.0 && frame.origin.y == 0.0,
            });
            bounds.push(screen_rect(frame, primary_height));
        }
        Ok(DisplayOutputs::with_bounds(displays, bounds)?.with_builtin(builtin))
    })
}

/// Each display's top menu-bar strip, read live from `NSScreen` `frame()` and
/// `visibleFrame()` without display-UUID lookups or `localizedName()` allocation.
/// Main thread only; empty elsewhere or when no display reserves a menu bar.
#[must_use]
pub(super) fn menu_bar_strips() -> Vec<Rect> {
    autoreleasepool(|_| {
        let Some(marker) = MainThreadMarker::new() else {
            return Vec::new();
        };
        let _ = NSApplication::sharedApplication(marker);
        let screens = NSScreen::screens(marker);
        let Some(primary_height) = primary_screen_height(&screens) else {
            return Vec::new();
        };
        (0..screens.count())
            .filter_map(|index| {
                let screen = screens.objectAtIndex(index);
                let full = screen_rect(screen.frame(), primary_height);
                let visible = screen_output(&screen, primary_height);
                menu_bar_strip(full, visible)
            })
            .collect()
    })
}

fn primary_screen_height(screens: &NSArray<NSScreen>) -> Option<f64> {
    (0..screens.count())
        .map(|index| screens.objectAtIndex(index).frame())
        .find(|frame| frame.origin.x == 0.0 && frame.origin.y == 0.0)
        .map(|frame| frame.size.height)
}

const fn menu_bar_strip(full: Rect, visible: Rect) -> Option<Rect> {
    let height = visible.y - full.y;
    if height > 0 {
        Some(Rect {
            x: full.x,
            y: full.y,
            width: full.width,
            height,
        })
    } else {
        None
    }
}

/// Counts online built-in and external displays via `CGGetOnlineDisplayList` and
/// `CGDisplayIsBuiltin`, including displays in a hardware mirror set that `NSScreen::screens`
/// collapses into one screen. Returns `None` when Core Graphics reports no online displays.
#[must_use]
pub fn display_topology() -> Option<DisplayTopology> {
    let displays = online_displays().filter(|displays| !displays.is_empty())?;
    let flags = displays.iter().map(|&display_id| is_builtin(display_id));
    Some(DisplayTopology::from_builtin_flags(flags))
}

fn is_builtin(display_id: u32) -> bool {
    // SAFETY: `CGDisplayIsBuiltin` queries Core Graphics display metadata for a display ID
    // and returns a `boolean_t` (0 = false, non-zero = true) without taking pointers.
    unsafe { CGDisplayIsBuiltin(display_id) != 0 }
}

/// Whether no online display is awake: the lid is closed with no external display, or every
/// display sleeps (including a background "dark" wake). Accessibility can stop reaching windows
/// then, so its failures prove nothing about them (#739). A Core Graphics query failure fails
/// awake so fallback refreshes are not suppressed.
#[must_use]
pub fn displays_asleep() -> bool {
    let displays = online_displays();
    all_displays_asleep(displays.as_deref(), |display_id| {
        // SAFETY: `CGDisplayIsAsleep` queries Core Graphics display state for a display ID
        // and returns a `boolean_t` (0 = false, non-zero = true) without taking pointers.
        unsafe { CGDisplayIsAsleep(display_id) != 0 }
    })
}

fn all_displays_asleep(online: Option<&[u32]>, is_asleep: impl Fn(u32) -> bool) -> bool {
    online.is_some_and(|displays| displays.iter().all(|&display_id| is_asleep(display_id)))
}

/// Core Graphics IDs of the online displays, including hardware mirror set members.
/// Returns `Some(vec![])` when Core Graphics succeeds with zero online displays (closed lid
/// with no external display), and `None` when `CGGetOnlineDisplayList` fails.
fn online_displays() -> Option<Vec<u32>> {
    let mut count: u32 = 0;
    // SAFETY: Passing a null buffer with `max_displays = 0` queries the number of online
    // displays without writing through the buffer pointer; `count` is a valid out-pointer.
    let status = unsafe { CGGetOnlineDisplayList(0, std::ptr::null_mut(), &mut count) };
    if status != 0 {
        return None;
    }
    if count == 0 {
        return Some(Vec::new());
    }
    let capacity = count.saturating_add(4);
    let mut displays = vec![0u32; usize::try_from(capacity).ok()?];
    let mut filled: u32 = 0;
    // SAFETY: `displays` holds `capacity` elements and `filled` is a valid out-pointer;
    // Core Graphics writes at most `capacity` online display IDs.
    let status = unsafe { CGGetOnlineDisplayList(capacity, displays.as_mut_ptr(), &mut filled) };
    if status != 0 {
        return None;
    }
    displays.truncate(usize::try_from(filled).ok()?);
    Some(displays)
}

/// Each connected display's Core Graphics ID, keyed by the ID `outputs` gives it. Main thread
/// only; empty elsewhere.
#[must_use]
pub fn display_ids() -> HashMap<String, u32> {
    display_sizes()
        .into_iter()
        .map(|(id, (display_id, _))| (id, display_id))
        .collect()
}

/// Each connected display's Core Graphics ID and full frame size in points, keyed by the ID
/// `outputs` gives it. Main thread only; empty elsewhere.
#[must_use]
pub fn display_sizes() -> HashMap<String, (u32, (f32, f32))> {
    autoreleasepool(|_| {
        let Some(marker) = MainThreadMarker::new() else {
            return HashMap::new();
        };
        let screens = NSScreen::screens(marker);
        (0..screens.count())
            .filter_map(|index| {
                let screen = screens.objectAtIndex(index);
                let display_id = screen_display_id(&screen)?;
                let frame = screen.frame();
                let id = display_uuid(display_id).unwrap_or_else(|| display_id.to_string());
                Some((
                    id,
                    (
                        display_id,
                        (frame.size.width as f32, frame.size.height as f32),
                    ),
                ))
            })
            .collect()
    })
}

pub(super) fn screen_display_id(screen: &NSScreen) -> Option<u32> {
    let description = screen.deviceDescription();
    let number = description.objectForKey(ns_string!("NSScreenNumber"))?;
    number
        .downcast_ref::<NSNumber>()
        .map(NSNumber::unsignedIntValue)
}

fn display_uuid(display_id: u32) -> Option<String> {
    // SAFETY: `CGDisplayCreateUUIDFromDisplayID` returns null or a +1 retained `CFUUIDRef`.
    let raw = unsafe { CGDisplayCreateUUIDFromDisplayID(display_id) };
    // SAFETY: `raw` is non-null and +1 retained under the Core Foundation Create rule.
    let uuid = unsafe { CFRetained::from_raw(NonNull::new(raw.cast_mut())?) };
    CFUUID::new_string(None, Some(&uuid)).map(|uuid| uuid.to_string())
}

fn screen_output(screen: &NSScreen, primary_height: f64) -> Rect {
    screen_rect(screen.visibleFrame(), primary_height)
}

fn screen_rect(rect: objc2_foundation::NSRect, primary_height: f64) -> Rect {
    Rect {
        x: rect.origin.x.round() as i32,
        y: (primary_height - rect.origin.y - rect.size.height).round() as i32,
        width: rect.size.width.round() as i32,
        height: rect.size.height.round() as i32,
    }
}

/// Non-negative distance along each axis from `(x, y)` to the closed pixel
/// region covered by `rect`.
fn rect_axis_distance(rect: Rect, x: i32, y: i32) -> (i64, i64) {
    let min_x = i64::from(rect.x);
    let max_x = min_x + i64::from(rect.width).saturating_sub(1).max(0);
    let min_y = i64::from(rect.y);
    let max_y = min_y + i64::from(rect.height).saturating_sub(1).max(0);
    let dx = if i64::from(x) < min_x {
        min_x - i64::from(x)
    } else if i64::from(x) > max_x {
        i64::from(x) - max_x
    } else {
        0
    };
    let dy = if i64::from(y) < min_y {
        min_y - i64::from(y)
    } else if i64::from(y) > max_y {
        i64::from(y) - max_y
    } else {
        0
    };
    (dx, dy)
}

/// Whether `first` and `second` share some horizontal span, as stacked displays do.
const fn overlap_horizontally(first: Rect, second: Rect) -> bool {
    first.x < second.x + second.width && second.x < first.x + first.width
}

/// `name` without the " (1)" / " (2)" macOS appends to tell same-model displays apart.
fn product_name(name: &str) -> &str {
    name.rsplit_once(" (")
        .filter(|(_, suffix)| {
            suffix.strip_suffix(')').is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            })
        })
        .map_or(name, |(base, _)| base)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(id: &str, name: &str, x: i32, is_main: bool) -> DisplayOutput {
        DisplayOutput {
            id: id.into(),
            name: name.into(),
            frame: Rect {
                x,
                y: 0,
                width: 100,
                height: 100,
            },
            is_main,
        }
    }

    fn three_displays() -> DisplayOutputs {
        DisplayOutputs::new(vec![
            display("built-in", "Built-in Retina Display", 0, true),
            display("studio-a", "Studio Display", 100, false),
            display("studio-b", "Studio Display", -100, false),
        ])
        .unwrap()
    }

    #[test]
    fn selector_for_names_main_secondary_and_every_further_display_by_id() {
        let outputs = three_displays();
        let selectors: Vec<String> = outputs
            .displays()
            .iter()
            .map(|display| outputs.selector_for(display).as_str().to_owned())
            .collect();
        assert_eq!(selectors, ["main", "secondary", "studio-b"]);
    }

    #[test]
    fn label_tells_same_named_displays_apart_by_position() {
        let outputs = DisplayOutputs::new(vec![
            display("built-in", "Built-in Retina Display", 0, true),
            display("dell-a", "DELL U2720Q (1)", -100, false),
            display("dell-b", "DELL U2720Q (2)", 100, false),
        ])
        .unwrap();
        let labels: Vec<String> = outputs
            .displays()
            .iter()
            .map(|display| outputs.label(display))
            .collect();
        assert_eq!(
            labels,
            [
                "Built-in Retina Display",
                "DELL U2720Q (left)",
                "DELL U2720Q (right)"
            ]
        );
        let stacked = DisplayOutputs::new(vec![
            display("upper", "Studio Display", 0, true),
            DisplayOutput {
                frame: Rect {
                    y: 100,
                    ..display("lower", "Studio Display", 0, false).frame
                },
                ..display("lower", "Studio Display", 0, false)
            },
        ])
        .unwrap();
        assert_eq!(
            stacked.label(&stacked.displays()[1]),
            "Studio Display (bottom)"
        );
        // Offset sideways but still above one another: a stack, not left and right.
        let offset = DisplayOutputs::new(vec![
            display("upper", "Studio Display", 0, true),
            DisplayOutput {
                frame: Rect {
                    x: 40,
                    y: 100,
                    ..display("lower", "Studio Display", 0, false).frame
                },
                ..display("lower", "Studio Display", 0, false)
            },
        ])
        .unwrap();
        assert_eq!(offset.label(&offset.displays()[0]), "Studio Display (top)");
        assert_eq!(
            offset.label(&offset.displays()[1]),
            "Studio Display (bottom)"
        );
        let tower = DisplayOutputs::new(
            [(0, 0), (10, 100), (-10, 200)]
                .into_iter()
                .enumerate()
                .map(|(index, (x, y))| DisplayOutput {
                    frame: Rect {
                        x,
                        y,
                        ..display("", "LG", 0, false).frame
                    },
                    ..display(
                        &format!("t{index}"),
                        &format!("LG ({})", index + 1),
                        0,
                        index == 0,
                    )
                })
                .collect(),
        )
        .unwrap();
        assert_eq!(tower.label(&tower.displays()[2]), "LG (3 from top)");
        let three = DisplayOutputs::new(vec![
            display("a", "LG (1)", 0, true),
            display("b", "LG (2)", 100, false),
            display("c", "LG (3)", 200, false),
        ])
        .unwrap();
        assert_eq!(three.label(&three.displays()[1]), "LG (2 from left)");
        assert_eq!(product_name("Display (Work)"), "Display (Work)");
    }

    #[test]
    fn ordered_lists_displays_left_to_right() {
        let outputs = three_displays();
        let ids: Vec<&str> = outputs
            .ordered()
            .iter()
            .map(|display| display.id.as_str())
            .collect();
        assert_eq!(ids, ["studio-b", "built-in", "studio-a"]);
    }

    #[test]
    fn display_at_matches_reserved_strips_with_bounds_and_synthetic_frames() {
        let visible = Rect {
            x: 0,
            y: 25,
            width: 1000,
            height: 750,
        };
        let second_visible = Rect { x: 1000, ..visible };
        let synthetic = DisplayOutputs::new(vec![
            DisplayOutput {
                id: "main".into(),
                name: "Main".into(),
                frame: visible,
                is_main: true,
            },
            DisplayOutput {
                id: "second".into(),
                name: "Second".into(),
                frame: second_visible,
                is_main: false,
            },
        ])
        .unwrap();
        assert_eq!(
            synthetic.display_at((500, 10)).map(|d| d.id.as_str()),
            Some("main")
        );
        assert_eq!(
            synthetic.display_at((500, 790)).map(|d| d.id.as_str()),
            Some("main")
        );
        assert_eq!(
            synthetic.display_at((1500, 10)).map(|d| d.id.as_str()),
            Some("second")
        );
        assert_eq!(
            synthetic.display_at((1500, 790)).map(|d| d.id.as_str()),
            Some("second")
        );
        assert_eq!(synthetic.display_at((5000, 5000)), None);
        assert_eq!(synthetic.display_for_point((1500, 10)).id, "second");

        // Full physical bounds also resolve asymmetric Docks unambiguously (e.g. a
        // bottom Dock on main adjacent to a full-height secondary display).
        let with_bounds = DisplayOutputs::with_bounds(
            vec![
                DisplayOutput {
                    id: "main".into(),
                    name: "Main".into(),
                    frame: Rect {
                        x: 0,
                        y: 25,
                        width: 1000,
                        height: 700,
                    },
                    is_main: true,
                },
                DisplayOutput {
                    id: "second".into(),
                    name: "Second".into(),
                    frame: Rect {
                        x: 1000,
                        y: 25,
                        width: 1000,
                        height: 775,
                    },
                    is_main: false,
                },
            ],
            vec![
                Rect {
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 800,
                },
                Rect {
                    x: 1000,
                    y: 0,
                    width: 1000,
                    height: 800,
                },
            ],
        )
        .unwrap();
        assert_eq!(
            with_bounds.display_at((990, 750)).map(|d| d.id.as_str()),
            Some("main")
        );
        assert_eq!(
            with_bounds.display_at((1000, 10)).map(|d| d.id.as_str()),
            Some("second")
        );
        assert_eq!(
            with_bounds.display_at((2000, 800)).map(|d| d.id.as_str()),
            Some("second")
        );
        assert_eq!(with_bounds.display_at((2010, 800)), None);
    }

    #[test]
    fn screen_rect_converts_visible_frames_excluding_menu_bars_on_side_displays() {
        use objc2_foundation::{NSPoint, NSRect, NSSize};

        // Main 2560x1440 with 30pt menu bar flanked by two 1440x2560 portrait displays (#357).
        let primary_height = 1440.0;
        let rect = |x, y, width, height| {
            screen_rect(
                NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)),
                primary_height,
            )
        };
        assert_eq!(
            rect(0.0, 0.0, 2560.0, 1410.0),
            Rect {
                x: 0,
                y: 30,
                width: 2560,
                height: 1410,
            }
        );
        // Side displays' visible frames exclude their 30pt menu bars just like main.
        assert_eq!(
            rect(-1440.0, -507.0, 1440.0, 2530.0),
            Rect {
                x: -1440,
                y: -583,
                width: 1440,
                height: 2530,
            }
        );
        assert_eq!(
            rect(2560.0, -551.0, 1440.0, 2530.0),
            Rect {
                x: 2560,
                y: -539,
                width: 1440,
                height: 2530,
            }
        );
    }

    #[test]
    fn display_topology_distinguishes_laptop_builtin_clamshell_and_desktop_macs() {
        // MacBook alone: built-in only.
        let laptop_only = DisplayTopology::from_builtin_flags([true]);
        assert!(laptop_only.is_builtin_only());
        assert!(!laptop_only.has_external());

        // MacBook + external monitor: not built-in only, has external.
        let laptop_docked = DisplayTopology::from_builtin_flags([true, false]);
        assert!(!laptop_docked.is_builtin_only());
        assert!(laptop_docked.has_external());

        // MacBook in clamshell mode with one external monitor.
        let clamshell = DisplayTopology::from_builtin_flags([false]);
        assert!(!clamshell.is_builtin_only());
        assert!(clamshell.has_external());

        // Mac Studio / Mac mini with 1 or 2 external monitors: 0 built-in displays.
        let studio_single = DisplayTopology::from_builtin_flags([false]);
        let studio_dual = DisplayTopology::from_builtin_flags([false, false]);
        assert!(!studio_single.is_builtin_only());
        assert!(!studio_dual.is_builtin_only());

        // Empty / headless: neither built-in only nor external.
        let empty = DisplayTopology::from_builtin_flags([]);
        assert!(!empty.is_builtin_only());
        assert!(!empty.has_external());
    }

    #[test]
    fn menu_bar_strips_match_notched_and_standard_displays_and_skip_hidden_bars() {
        // Notched built-in display.
        assert_eq!(
            menu_bar_strip(
                Rect {
                    x: 0,
                    y: 0,
                    width: 1728,
                    height: 1117,
                },
                Rect {
                    x: 0,
                    y: 37,
                    width: 1728,
                    height: 1080,
                },
            ),
            Some(Rect {
                x: 0,
                y: 0,
                width: 1728,
                height: 37,
            })
        );
        // Standard external display.
        assert_eq!(
            menu_bar_strip(
                Rect {
                    x: 1728,
                    y: 0,
                    width: 2560,
                    height: 1440,
                },
                Rect {
                    x: 1728,
                    y: 25,
                    width: 2560,
                    height: 1415,
                },
            ),
            Some(Rect {
                x: 1728,
                y: 0,
                width: 2560,
                height: 25,
            })
        );
        // Display with auto-hidden menu bar.
        assert_eq!(
            menu_bar_strip(
                Rect {
                    x: -1440,
                    y: 0,
                    width: 1440,
                    height: 900,
                },
                Rect {
                    x: -1440,
                    y: 0,
                    width: 1440,
                    height: 900,
                },
            ),
            None
        );
    }

    #[test]
    fn displays_asleep_fails_awake_on_cg_error_and_treats_empty_online_list_as_asleep() {
        assert!(!all_displays_asleep(None, |_| true));
        assert!(all_displays_asleep(Some(&[]), |_| false));
        assert!(all_displays_asleep(Some(&[1, 2]), |_| true));
        assert!(!all_displays_asleep(Some(&[1, 2]), |id| id == 1));
    }
}
