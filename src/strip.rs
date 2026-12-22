//! The scrolling layout's geometry (`layout = "scrolling"`), after niri: a workspace's tiles are
//! full-height columns on one endless strip, and the display is a camera over it. A column keeps
//! its own width, a share of the display; the camera moves only as far as it must to bring the
//! focused column into view. Everything here is pure: the worker decides what to do with it.

use crate::{Rect, SlotId, motion::ScrollingDisplayBounds};

/// The widths `resize shrink|grow` steps through, in percent of the display.
const WIDTH_PRESETS: [u8; 5] = [33, 50, 67, 80, 100];

/// A column's width until it is resized, when the lone-window settings leave a lone column the
/// whole display: two fill it.
const DEFAULT_WIDTH: u8 = 50;

/// How far past an end of the strip a swipe can pull it, in points.
const STRETCH: f64 = 60.0;

/// A column showing less than this many points at an edge is out of view: a narrower sliver
/// (a rounding leftover, or a minimum width a few points over) is only noise.
const MIN_SHOWN: i32 = 16;

/// The next width preset past `percent`.
#[must_use]
pub(crate) fn step_width(percent: u8, wider: bool) -> u8 {
    let mut presets = WIDTH_PRESETS.into_iter();
    if wider {
        presets.find(|preset| *preset > percent)
    } else {
        presets.rfind(|preset| *preset < percent)
    }
    .unwrap_or(percent)
}

/// `percent` of `width` points less its share of the gaps, so columns adding up to 100% fill
/// `width` exactly. 33% and 67% stand for thirds.
#[must_use]
fn share(percent: u8, width: i32, gap: i32) -> i32 {
    let (part, whole) = match percent {
        33 => (1, 3),
        67 => (2, 3),
        percent => (i64::from(percent), 100),
    };
    (i64::from(width + gap) * part / whole) as i32 - gap
}

/// The nearest whole share of the display to `points`.
#[must_use]
pub(crate) fn percent_of(points: i32, settings: &crate::Settings) -> u8 {
    let gap = i64::from(settings.spacing.inner);
    let whole = (i64::from(settings.usable().width) + gap).max(1);
    let percent = ((i64::from(points) + gap) * 100 + whole / 2) / whole;
    percent.clamp(1, 100) as u8
}

/// A lone column's width when the lone-window settings give it one. Every column starts out
/// as wide, so a window keeps its width when another joins it.
fn lone_width(single: Rect, usable: Rect) -> Option<i32> {
    (single.width < usable.width).then_some(single.width)
}

/// The width in percent of a column never resized.
#[must_use]
pub(crate) fn default_width(settings: &crate::Settings) -> u8 {
    lone_width(settings.single(), settings.usable())
        .map_or(DEFAULT_WIDTH, |width| percent_of(width, settings))
}

/// What a strip is laid out in.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StripView {
    /// The display less its padding: columns are this tall and scroll within this width.
    pub(crate) usable: Rect,
    /// A lone column's frame: the lone-window rules apply to it.
    pub(crate) single: Rect,
    pub(crate) gap: i32,
    /// Keeps a column cut by an edge shared with another display off that display.
    pub(crate) bounds: ScrollingDisplayBounds,
}

/// One column as asked for: its width in percent once resized, and the least its window accepts
/// in points.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Column {
    pub(crate) slot: SlotId,
    pub(crate) percent: Option<u8>,
    pub(crate) minimum: i32,
}

/// One column on the strip: where it starts, counted from the first one's left edge.
#[derive(Clone, Copy, Debug)]
struct Span {
    slot: SlotId,
    x: i32,
    width: i32,
}

/// Every column's place on the strip, and where the camera rests over it.
#[derive(Clone, Debug)]
pub(crate) struct StripLayout {
    view: StripView,
    /// The strip point at the view's left edge.
    pub(crate) camera: i32,
    spans: Vec<Span>,
}

impl StripLayout {
    /// Lays `columns` end to end and scrolls from `camera` the least distance that shows
    /// `active` whole. A strip narrower than the display is centered.
    #[must_use]
    pub(crate) fn new(
        view: StripView,
        columns: &[Column],
        active: Option<SlotId>,
        camera: i32,
    ) -> Self {
        let (gap, visible) = (view.gap, view.usable.width);
        let unsized_width = lone_width(view.single, view.usable)
            .unwrap_or_else(|| share(DEFAULT_WIDTH, visible, gap));
        let mut end = 0;
        let spans: Vec<_> = columns
            .iter()
            .map(|column| {
                let width = column
                    .percent
                    .map_or(unsized_width, |percent| share(percent, visible, gap))
                    .max(column.minimum)
                    .clamp(1, visible.max(1));
                let x = end;
                end += width + gap;
                Span {
                    slot: column.slot,
                    x,
                    width,
                }
            })
            .collect();
        let slack = (end - gap) - visible;
        let camera = if spans.len() == 1 {
            0
        } else if slack <= 0 {
            slack / 2
        } else {
            let active = spans.iter().find(|span| Some(span.slot) == active);
            active
                .map_or(camera, |span| {
                    camera.clamp(span.x + span.width - visible, span.x)
                })
                .clamp(0, slack)
        };
        Self {
            view,
            camera,
            spans,
        }
    }

    /// The columns in order.
    pub(crate) fn slots(&self) -> impl Iterator<Item = SlotId> + '_ {
        self.spans.iter().map(|span| span.slot)
    }

    /// The width columns scroll within.
    #[must_use]
    pub(crate) fn width(&self) -> i32 {
        self.view.usable.width
    }

    /// How far the camera can go: what of the strip the display has no room for.
    #[must_use]
    pub(crate) fn slack(&self) -> i32 {
        self.spans
            .last()
            .map_or(0, |span| (span.x + span.width - self.width()).max(0))
    }

    /// Where a swipe that asks for `camera` holds it: past either end the strip gives way less
    /// and less.
    #[must_use]
    pub(crate) fn stretched(&self, camera: f64) -> i32 {
        let end = camera.clamp(0.0, f64::from(self.slack()));
        let over = camera - end;
        (end + STRETCH * over / (STRETCH + over.abs())).round() as i32
    }

    /// The strip at rest as near `camera` as it can be with a column flush with an edge of the
    /// view, and the column in full view there that is nearest `focused`.
    #[must_use]
    pub(crate) fn rest_near(&self, camera: f64, focused: Option<SlotId>) -> (Self, SlotId) {
        let camera = self
            .spans
            .iter()
            .flat_map(|span| [span.x, span.x + span.width - self.width()])
            .map(|flush| flush.clamp(0, self.slack()))
            .min_by_key(|flush| (f64::from(*flush) - camera).abs().round() as i64)
            .unwrap_or(0);
        let whole = |span: &Span| span.x >= camera && span.x + span.width <= camera + self.width();
        let first = self.spans.iter().position(whole).unwrap_or(0);
        let last = self.spans.iter().rposition(whole).unwrap_or(first);
        let index = self
            .slots()
            .position(|slot| Some(slot) == focused)
            .unwrap_or(first)
            .clamp(first, last);
        let rest = Self {
            camera,
            ..self.clone()
        };
        (rest, self.spans[index].slot)
    }

    fn in_view(&self, span: Span) -> bool {
        let x = span.x - self.camera;
        let shown = (x + span.width).min(self.view.usable.width) - x.max(0);
        self.spans.len() == 1 || shown >= MIN_SHOWN.min(span.width)
    }

    /// `span`'s left edge with the strip at `camera`. One past an edge of the display keeps its
    /// last point on it, or stays whole on it where another display begins.
    fn x_at(&self, span: Span, camera: i32) -> i32 {
        let x = self.view.usable.x + span.x - camera;
        self.view.bounds.clamp_column_x(x, span.width, 1)
    }

    /// `slot`'s frame when it is in view.
    #[must_use]
    pub(crate) fn frame(&self, slot: SlotId) -> Option<Rect> {
        let span = *self.spans.iter().find(|span| span.slot == slot)?;
        if let [_] = self.spans[..] {
            return Some(self.view.single);
        }
        self.in_view(span).then(|| Rect {
            x: self.x_at(span, self.camera),
            width: span.width,
            ..self.view.usable
        })
    }

    /// The columns scrolled out of view.
    pub(crate) fn hidden(&self) -> impl Iterator<Item = SlotId> + '_ {
        self.spans
            .iter()
            .filter(|span| !self.in_view(**span))
            .map(|span| span.slot)
    }

    /// The columns seen on the camera's way between two positions, and their top-left corners as
    /// it passes `camera`.
    pub(crate) fn passing(
        &self,
        way: (i32, i32),
        camera: i32,
    ) -> impl Iterator<Item = (SlotId, (i32, i32))> + '_ {
        let left = way.0.min(way.1);
        let right = way.0.max(way.1) + self.view.usable.width;
        self.spans
            .iter()
            .filter(move |span| span.x < right && span.x + span.width > left)
            .map(move |span| (span.slot, (self.x_at(*span, camera), self.view.usable.y)))
    }
}

#[cfg(test)]
mod tests;
