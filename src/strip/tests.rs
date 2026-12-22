use super::*;

const DISPLAY: Rect = Rect {
    x: 0,
    y: 30,
    width: 1000,
    height: 800,
};

fn view(gap: i32) -> StripView {
    StripView {
        usable: DISPLAY,
        single: DISPLAY,
        gap,
        bounds: ScrollingDisplayBounds::new(DISPLAY, []),
    }
}

fn columns(percents: &[u8]) -> Vec<Column> {
    (1..)
        .zip(percents)
        .map(|(id, &percent)| Column {
            slot: SlotId(id),
            percent: Some(percent),
            minimum: 0,
        })
        .collect()
}

fn spans(layout: &StripLayout, count: u64) -> Vec<Option<(i32, i32)>> {
    (1..=count)
        .map(|id| layout.frame(SlotId(id)).map(|frame| (frame.x, frame.width)))
        .collect()
}

#[test]
fn width_steps_walk_the_presets_and_stop_at_the_ends() {
    let mut widths = vec![33];
    while let Some(&width) = widths.last()
        && step_width(width, true) != width
    {
        widths.push(step_width(width, true));
    }
    assert_eq!(widths, WIDTH_PRESETS);
    assert_eq!(step_width(100, false), 80);
    assert_eq!(step_width(33, false), 33);
    assert_eq!(step_width(60, true), 67);
    assert_eq!(step_width(60, false), 50);
}

#[test]
fn columns_adding_up_to_the_display_fill_it_with_gaps_between() {
    let halves = StripLayout::new(view(10), &columns(&[50, 50]), None, 0);
    assert_eq!(spans(&halves, 2), [Some((0, 495)), Some((505, 495))]);
    let thirds = StripLayout::new(view(0), &columns(&[33, 67]), None, 0);
    assert_eq!(spans(&thirds, 2), [Some((0, 333)), Some((333, 666))]);
}

#[test]
fn the_camera_moves_only_as_far_as_the_active_column_needs() {
    let columns = columns(&[50, 50, 50, 50]);
    let at = |active, camera| StripLayout::new(view(0), &columns, Some(SlotId(active)), camera);
    assert_eq!(at(1, 0).camera, 0);
    assert_eq!(at(2, 0).camera, 0);
    let third = at(3, 0);
    assert_eq!(third.camera, 500);
    assert_eq!(
        spans(&third, 4),
        [None, Some((0, 500)), Some((500, 500)), None]
    );
    assert_eq!(third.hidden().collect::<Vec<_>>(), [SlotId(1), SlotId(4)]);
    // Back one column, still in view: nothing moves.
    assert_eq!(at(2, 500).camera, 500);
    assert_eq!(at(1, 500).camera, 0);
    // A camera past the end (columns closed) comes back.
    assert_eq!(at(4, 5000).camera, 1000);
}

#[test]
fn a_neighbor_cut_by_a_free_edge_hangs_off_it() {
    let layout = StripLayout::new(view(0), &columns(&[80, 80]), Some(SlotId(2)), 0);
    assert_eq!(layout.camera, 600);
    assert_eq!(spans(&layout, 2), [Some((-600, 800)), Some((200, 800))]);
}

#[test]
fn a_neighbor_cut_by_a_shared_edge_stays_on_its_own_display() {
    let right = Rect { x: 1000, ..DISPLAY };
    let view = StripView {
        bounds: ScrollingDisplayBounds::new(DISPLAY, [right]),
        ..view(0)
    };
    let layout = StripLayout::new(view, &columns(&[80, 80]), Some(SlotId(1)), 0);
    assert_eq!(spans(&layout, 2), [Some((0, 800)), Some((200, 800))]);
}

#[test]
fn a_strip_narrower_than_the_display_is_centered() {
    let layout = StripLayout::new(view(0), &columns(&[33, 33]), Some(SlotId(1)), 700);
    assert_eq!(spans(&layout, 2), [Some((167, 333)), Some((500, 333))]);
}

#[test]
fn a_lone_column_takes_the_lone_window_frame() {
    let single = Rect {
        x: 200,
        width: 600,
        ..DISPLAY
    };
    let view = StripView { single, ..view(0) };
    let layout = StripLayout::new(view, &columns(&[33]), Some(SlotId(1)), 300);
    assert_eq!(layout.frame(SlotId(1)), Some(single));
    assert_eq!(layout.camera, 0);
}

#[test]
fn a_column_never_resized_is_as_wide_as_a_lone_one() {
    let mut columns = columns(&[50, 33]);
    columns[0].percent = None;
    let single = Rect {
        x: 120,
        width: 760,
        ..DISPLAY
    };
    let lone = StripView { single, ..view(10) };
    let layout = StripLayout::new(lone, &columns, Some(SlotId(1)), 0);
    assert_eq!(layout.frame(SlotId(1)).unwrap().width, 760);
    // With no lone width set, two fill the display.
    let layout = StripLayout::new(view(10), &columns, Some(SlotId(1)), 0);
    assert_eq!(layout.frame(SlotId(1)).unwrap().width, 495);
}

#[test]
fn a_swipe_comes_to_rest_with_a_column_flush_and_gives_way_past_the_ends() {
    let layout = StripLayout::new(view(0), &columns(&[80, 80, 80]), Some(SlotId(1)), 0);
    assert_eq!(layout.slack(), 1400);
    let rest = |camera, focused| {
        let (rest, column) = layout.rest_near(camera, Some(SlotId(focused)));
        (rest.camera, column.0)
    };
    // Flush positions: 0, 600 (2 at the right), 800 (2 at the left), 1400.
    assert_eq!(rest(250.0, 1), (0, 1));
    assert_eq!(rest(350.0, 1), (600, 2));
    assert_eq!(rest(790.0, 1), (800, 2));
    assert_eq!(rest(9000.0, 1), (1400, 3));
    assert_eq!(rest(-9000.0, 3), (0, 1));

    let halves = StripLayout::new(view(0), &columns(&[50; 4]), None, 0);
    // The focused column stays so while it is in full view, else the nearest one takes over.
    assert_eq!(halves.rest_near(480.0, Some(SlotId(3))).1, SlotId(3));
    assert_eq!(halves.rest_near(480.0, Some(SlotId(1))).1, SlotId(2));
    assert_eq!(halves.rest_near(480.0, Some(SlotId(4))).1, SlotId(3));

    assert_eq!(layout.stretched(700.4), 700);
    assert_eq!(layout.stretched(-60.0), -30);
    assert!((1400..=1460).contains(&layout.stretched(9000.0)));
}

#[test]
fn a_column_is_never_narrower_than_its_window_accepts() {
    let mut columns = columns(&[50, 50]);
    columns[0].minimum = 700;
    columns[1].minimum = 4000;
    let layout = StripLayout::new(view(0), &columns, Some(SlotId(1)), 0);
    assert_eq!(spans(&layout, 2), [Some((0, 700)), Some((700, 1000))]);
    // Three points of overflow are not a column in view.
    columns[0].minimum = 997;
    let layout = StripLayout::new(view(0), &columns, Some(SlotId(1)), 0);
    assert_eq!(spans(&layout, 2), [Some((0, 997)), None]);
}

#[test]
fn a_glide_moves_every_column_it_passes_and_ends_where_the_layout_does() {
    let columns = columns(&[50, 50, 50, 50, 50]);
    let layout = StripLayout::new(view(0), &columns, Some(SlotId(4)), 0);
    assert_eq!(layout.camera, 1000);
    let at = |camera| -> Vec<_> {
        layout
            .passing((0, 1000), camera)
            .map(|(slot, (x, _))| (slot.0, x))
            .collect()
    };
    // The fifth column is never seen. One off the display keeps a point on it.
    assert_eq!(at(0), [(1, 0), (2, 500), (3, 999), (4, 999)]);
    assert_eq!(at(700), [(1, -499), (2, -200), (3, 300), (4, 800)]);
    assert_eq!(at(1000)[2..], [(3, 0), (4, 500)]);
}
