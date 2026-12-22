//! `layout = "scrolling"` on the worker: what shows, what is parked, and what moves the strip.

use super::*;

const SCROLLING: &str = "version = 1\n[settings]\nlayout = \"scrolling\"\n";

fn at(x: i32, width: i32) -> crate::Rect {
    crate::Rect {
        x,
        y: 0,
        width,
        height: 800,
    }
}

/// `count` windows of one app on workspace 1, the first focused, after one cycle.
fn strip_of(count: u32) -> (WorkspaceRuntime<FakeBackend>, Vec<crate::PhysicalWindowId>) {
    let windows: Vec<_> = (1..=count).map(|index| window(index * 10)).collect();
    let frames: Vec<_> = windows.iter().map(|w| (w.clone(), frame(100))).collect();
    let backend = FakeBackend {
        frames: frames.iter().cloned().collect(),
        focused: Some(windows[0].clone()),
        frontmost: Some(windows[0].app.clone()),
        observation: Some(observation_for_windows(
            "com.example.Test",
            &windows[0],
            &frames,
        )),
        ..FakeBackend::default()
    };
    let mut runtime = runtime_with_config(backend, Config::parse(SCROLLING).unwrap());
    for window in &windows {
        bind(&mut runtime, WorkspaceId::ONE, window);
    }
    cycle(&mut runtime);
    (runtime, windows)
}

fn cycle(runtime: &mut WorkspaceRuntime<FakeBackend>) {
    let status = runtime.cycle(outputs(), &AtomicBool::new(false)).unwrap();
    assert_eq!(status.failed, 0);
}

/// Runs `action`, then the cycle that follows it, which must agree with where it left things.
fn press(runtime: &mut WorkspaceRuntime<FakeBackend>, action: WorkerAction) {
    let result = runtime.execute(
        WorkerCommand::Action(action, outputs()),
        &AtomicBool::new(false),
    );
    let Some(WorkerResult::Status { result, .. }) = result else {
        panic!("an action returns status");
    };
    assert_eq!(result.unwrap().failed, 0);
    let after = runtime.backend.frames.clone();
    cycle(runtime);
    assert_eq!(
        after, runtime.backend.frames,
        "the next cycle moved windows"
    );
}

/// Each window's frame, or `None` when it is parked, its recovery frame durable.
fn shown(
    runtime: &WorkspaceRuntime<FakeBackend>,
    windows: &[crate::PhysicalWindowId],
) -> Vec<Option<crate::Rect>> {
    windows
        .iter()
        .map(|window| {
            let frame = runtime.backend.frames[window];
            let parked = runtime.parked.contains_key(window);
            let displays: Vec<_> = outputs().frames().collect();
            assert_eq!(
                parked,
                !crate::geometry::shows_on(frame, &displays),
                "{window:?} at {frame:?}"
            );
            assert_eq!(parked, runtime.backend.persisted.contains_key(window));
            (!parked).then_some(frame)
        })
        .collect()
}

impl super::super::strip::Glider for FakeBackend {
    fn move_to(&mut self, positions: &[(crate::PhysicalWindowId, macos::Point)]) {
        self.glide_budget = self.glide_budget.map(|left| left - 1);
        for (window, (x, y)) in positions {
            let frame = self.frames.get_mut(window).unwrap();
            (frame.x, frame.y) = (*x, *y);
            assert!(
                (0..1000).contains(&(x + frame.width / 2)) || self.persisted.contains_key(window),
                "{window:?} left the display without a durable recovery frame"
            );
        }
    }

    fn finish(&mut self) {}
}

#[test]
fn a_glide_ends_where_a_jump_does_even_when_newer_input_cuts_it() {
    for budget in [1000, 3] {
        let (mut runtime, windows) = strip_of(5);
        runtime.backend.glide_budget = Some(budget);

        press(&mut runtime, WorkerAction::Focus(Direction::Right));
        assert_eq!(
            runtime.backend.glide_budget,
            Some(budget),
            "in view already"
        );
        press(&mut runtime, WorkerAction::Focus(Direction::Right));

        let ran = budget - runtime.backend.glide_budget.unwrap();
        assert!(ran == 3 || (15..40).contains(&ran), "{ran} frames");
        assert_eq!(
            shown(&runtime, &windows),
            [None, Some(at(0, 500)), Some(at(500, 500)), None, None]
        );
        // From the last column back to the first, past columns that stay hidden.
        press(&mut runtime, WorkerAction::Focus(Direction::Left));
        press(&mut runtime, WorkerAction::CycleFocusPrevious);
        press(&mut runtime, WorkerAction::CycleFocusPrevious);
        assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[4]));
        assert_eq!(
            shown(&runtime, &windows),
            [None, None, None, Some(at(0, 500)), Some(at(500, 500))]
        );
    }
}

#[test]
fn focus_scrolls_the_strip_and_parks_what_leaves_the_display() {
    let (mut runtime, windows) = strip_of(4);
    let start = [Some(at(0, 500)), Some(at(500, 500)), None, None];
    assert_eq!(shown(&runtime, &windows), start);

    press(&mut runtime, WorkerAction::Focus(Direction::Right));
    assert_eq!(shown(&runtime, &windows), start, "in view already");
    press(&mut runtime, WorkerAction::Focus(Direction::Right));
    assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[2]));
    assert_eq!(
        shown(&runtime, &windows),
        [None, Some(at(0, 500)), Some(at(500, 500)), None]
    );
    press(&mut runtime, WorkerAction::Focus(Direction::Left));
    press(&mut runtime, WorkerAction::Focus(Direction::Left));
    assert_eq!(shown(&runtime, &windows), start);
    assert_eq!(
        runtime.workspaces.engine(WorkspaceId::ONE).bound_windows(),
        windows,
        "parked columns keep their places"
    );
}

#[test]
fn a_focus_change_from_outside_scrolls_too() {
    let (mut runtime, windows) = strip_of(4);
    runtime.backend.focused = Some(windows[3].clone());

    cycle(&mut runtime);

    assert_eq!(
        shown(&runtime, &windows),
        [None, None, Some(at(0, 500)), Some(at(500, 500))]
    );
}

#[test]
fn columns_resize_alone_and_balance_resets_them() {
    let (mut runtime, windows) = strip_of(3);

    press(&mut runtime, WorkerAction::Resize(ResizeDirection::Grow));
    let wider = [Some(at(0, 666)), Some(at(500, 500)), None];
    // The display to the right is off limits, so the column cut there tucks under the first.
    let widths = |frames: Vec<Option<crate::Rect>>| -> Vec<_> {
        frames.iter().map(|f| f.map(|f| f.width)).collect()
    };
    assert_eq!(widths(shown(&runtime, &windows)), widths(wider.to_vec()));

    press(
        &mut runtime,
        WorkerAction::ResizeTo(crate::Axis::Horizontal, 300),
    );
    assert_eq!(shown(&runtime, &windows)[0], Some(at(0, 300)));
    press(&mut runtime, WorkerAction::Balance);
    assert_eq!(
        shown(&runtime, &windows),
        [Some(at(0, 500)), Some(at(500, 500)), None]
    );
}

#[test]
fn a_window_that_refuses_its_width_widens_its_own_column() {
    let (mut runtime, windows) = strip_of(3);
    runtime
        .backend
        .minimum_widths
        .insert(windows[0].clone(), 700);

    press(&mut runtime, WorkerAction::Resize(ResizeDirection::Shrink));

    let frames = shown(&runtime, &windows);
    assert_eq!(frames[0], Some(at(0, 700)));
    assert_eq!(frames[1].unwrap().width, 500);
}

#[test]
fn moving_a_column_swaps_it_with_its_neighbor_out_of_view() {
    let (mut runtime, windows) = strip_of(3);
    press(&mut runtime, WorkerAction::Focus(Direction::Right));

    press(&mut runtime, WorkerAction::Reorder(Direction::Right));

    let order = runtime.workspaces.engine(WorkspaceId::ONE).bound_windows();
    assert_eq!(
        order,
        [windows[0].clone(), windows[2].clone(), windows[1].clone()]
    );
    assert_eq!(
        shown(&runtime, &order),
        [None, Some(at(0, 500)), Some(at(500, 500))]
    );
}

#[test]
fn a_new_window_opens_beside_the_focused_column_and_is_scrolled_to() {
    let (mut runtime, mut windows) = strip_of(3);
    let new = window(90);
    runtime.backend.open_window(&new, frame(50));
    runtime.backend.focused = Some(new.clone());

    cycle(&mut runtime);

    windows.insert(1, new);
    assert_eq!(
        runtime.workspaces.engine(WorkspaceId::ONE).bound_windows(),
        windows
    );
    assert_eq!(
        shown(&runtime, &windows),
        [Some(at(0, 500)), Some(at(500, 500)), None, None]
    );
}

#[test]
fn closing_a_parked_column_releases_its_place() {
    let (mut runtime, windows) = strip_of(3);
    runtime.backend.frames.remove(&windows[2]);

    for _ in 0..3 {
        cycle(&mut runtime);
        runtime.backend.advance(Duration::from_secs(2));
    }

    assert_eq!(
        runtime.workspaces.engine(WorkspaceId::ONE).bound_windows(),
        windows[..2]
    );
    assert!(!runtime.parked.contains_key(&windows[2]));
}

#[test]
fn a_lone_column_follows_the_lone_window_settings() {
    let (runtime, windows) = strip_of(1);
    assert_eq!(shown(&runtime, &windows), [Some(at(0, 1000))]);
}

#[test]
fn switching_away_and_back_leaves_hidden_columns_parked() {
    let (mut runtime, windows) = strip_of(4);
    let before = shown(&runtime, &windows);
    let hidden = runtime.backend.frames[&windows[3]];

    press(
        &mut runtime,
        WorkerAction::SwitchWorkspace(WorkspaceId::new(2).unwrap()),
    );
    assert_eq!(shown(&runtime, &windows), [None; 4]);
    press(
        &mut runtime,
        WorkerAction::SwitchWorkspace(WorkspaceId::ONE),
    );

    assert_eq!(shown(&runtime, &windows), before);
    assert_eq!(runtime.backend.frames[&windows[3]], hidden);
}

#[test]
fn moving_the_focused_column_away_focuses_the_one_beside_it() {
    let (mut runtime, windows) = strip_of(4);
    press(&mut runtime, WorkerAction::Focus(Direction::Right));

    press(
        &mut runtime,
        WorkerAction::MoveFocused(WorkspaceId::new(2).unwrap()),
    );

    assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[2]));
    assert_eq!(
        shown(&runtime, &windows),
        [Some(at(0, 500)), None, Some(at(500, 500)), None]
    );
}

#[test]
fn leaving_restores_every_parked_column() {
    let (mut runtime, windows) = strip_of(4);

    assert_eq!(runtime.restore_all(), 0);

    assert!(shown(&runtime, &windows).iter().all(Option::is_some));
}

#[test]
fn fullscreen_layout_and_back() {
    let (mut runtime, windows) = strip_of(3);
    let strip = shown(&runtime, &windows);

    press(&mut runtime, WorkerAction::ToggleFullscreenLayout);
    assert_eq!(shown(&runtime, &windows), [Some(at(0, 1000)); 3]);
    press(&mut runtime, WorkerAction::ToggleFullscreenLayout);

    assert_eq!(shown(&runtime, &windows), strip);
}

#[test]
fn a_swipe_steps_through_columns_then_on_to_the_next_workspace() {
    let (mut runtime, windows) = strip_of(3);
    let two = WorkspaceId::new(2).unwrap();
    press(&mut runtime, WorkerAction::MoveFocused(two));
    let swipe = || WorkerAction::Swipe(Swipe::Left, Fingers::Three, (500, 400));
    assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[1]));

    press(&mut runtime, swipe());
    assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[2]));
    assert!(runtime.is_visible(WorkspaceId::ONE, &outputs()));
    press(&mut runtime, swipe());

    assert!(runtime.is_visible(two, &outputs()));
}

/// A swipe that has the strip `points` past where it began after each frame, then lifts.
fn drag(runtime: &mut WorkspaceRuntime<FakeBackend>, points: impl IntoIterator<Item = i32>) {
    let step = 2.0 * runtime.config.trackpad_swipe_threshold().fraction() * 2.5 * 1000.0;
    let steps = points.into_iter().map(|x| (f64::from(x) / step) as f32);
    let swipe = super::super::strip::StripSwipe::default();
    runtime.backend.fingers = Some((swipe.clone(), steps.collect()));
    press(runtime, WorkerAction::ScrollStrip(swipe, (500, 400)));
    runtime.backend.fingers = None;
}

#[test]
fn columns_follow_the_fingers_and_stop_flush_with_the_display() {
    // Uncut, cut short by newer input, and with Reduce motion on.
    for budget in [Some(1000), Some(45), None] {
        let (mut runtime, windows) = strip_of(5);
        runtime.backend.glide_budget = budget;

        // Slowly, then resting: no speed left when the fingers lift.
        drag(&mut runtime, (0..300).step_by(10).chain([300; 30]));

        assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[1]));
        assert_eq!(
            shown(&runtime, &windows),
            [None, Some(at(0, 500)), Some(at(500, 500)), None, None]
        );
        if budget != Some(45) {
            // Not far enough: back to where it was.
            drag(&mut runtime, (0..200).step_by(10).chain([200; 30]));
            assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[1]));
            assert_eq!(shown(&runtime, &windows)[1], Some(at(0, 500)));
            // A flick coasts on.
            drag(&mut runtime, [-20, -45, -70]);
            assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[1]));
            assert_eq!(shown(&runtime, &windows)[0], Some(at(0, 500)));
        }
    }
}

#[test]
fn a_swipe_stays_where_it_stopped_when_the_app_there_refuses_focus() {
    let (mut runtime, windows) = strip_of(4);
    runtime.backend.focus_outcome = Some(false);

    drag(&mut runtime, (0..900).step_by(30));

    assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[0]));
    assert_eq!(shown(&runtime, &windows)[3], Some(at(500, 500)));
}

#[test]
fn a_swipe_past_the_end_goes_on_to_the_next_workspace() {
    let (mut runtime, windows) = strip_of(4);
    let two = WorkspaceId::new(2).unwrap();
    press(&mut runtime, WorkerAction::MoveFocused(two));
    runtime.backend.glide_budget = Some(1000);

    drag(&mut runtime, (0..900).step_by(30));
    assert_eq!(shown(&runtime, &windows)[3], Some(at(500, 500)));
    assert!(runtime.is_visible(WorkspaceId::ONE, &outputs()));
    // Only one begun at the end, with its last column focused, leaves.
    press(&mut runtime, WorkerAction::Focus(Direction::Right));
    drag(&mut runtime, (0..900).step_by(30));
    assert!(runtime.is_visible(two, &outputs()));
}

#[test]
fn a_swipe_with_nothing_to_scroll_steps_as_before() {
    let (mut runtime, windows) = strip_of(2);
    for budget in [Some(1000), None] {
        runtime.backend.glide_budget = budget;
        press(&mut runtime, WorkerAction::Focus(Direction::Left));
        drag(&mut runtime, [10, 20]);
        assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[0]));
        drag(&mut runtime, (0..900).step_by(30));
        assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[1]));
    }
}

#[test]
fn a_window_keeps_its_width_when_another_joins_it() {
    let (mut runtime, windows) = strip_of(1);
    let config = SCROLLING.to_owned()
        + "single_window_width_builtin = 76\n\
        single_window_width_external = 76\n";
    runtime.replace_config(Config::parse(&config).unwrap());
    cycle(&mut runtime);
    assert_eq!(shown(&runtime, &windows), [Some(at(120, 760))]);
    let new = window(90);
    runtime.backend.open_window(&new, frame(50));
    runtime.backend.focused = Some(new.clone());

    cycle(&mut runtime);

    let frames = shown(&runtime, &[windows[0].clone(), new]);
    assert_eq!(frames, [Some(at(-520, 760)), Some(at(240, 760))]);
    press(&mut runtime, WorkerAction::Resize(ResizeDirection::Grow));
    assert_eq!(runtime.backend.frames[&windows[0]].width, 760);
    assert_eq!(runtime.backend.frames[&window(90)].width, 800);
}

#[test]
fn the_most_recent_window_can_be_a_column_out_of_view() {
    let (mut runtime, windows) = strip_of(3);
    press(&mut runtime, WorkerAction::Focus(Direction::Right));
    press(&mut runtime, WorkerAction::Focus(Direction::Right));
    runtime.backend.focused = Some(windows[0].clone());
    cycle(&mut runtime);

    press(&mut runtime, WorkerAction::FocusRecent);

    assert_eq!(runtime.backend.focused.as_ref(), Some(&windows[2]));
    assert_eq!(shown(&runtime, &windows)[2], Some(at(500, 500)));
}
