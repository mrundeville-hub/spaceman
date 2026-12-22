//! #1023: On an overloaded Mac, one float whose app answered Accessibility too
//! slowly rolled back every switch to its workspace, though its tiles had
//! restored. The switch now goes ahead without that float, which keeps its
//! recovery frame and workspace; a slow tile still rolls the switch back
//! (#722). Reported by @austeane.

use super::super::*;

fn target() -> WorkspaceId {
    WorkspaceId::new(2).unwrap()
}

struct Slow {
    runtime: WorkspaceRuntime<FakeBackend>,
    outgoing: crate::PhysicalWindowId,
    tile: crate::PhysicalWindowId,
    float: crate::PhysicalWindowId,
    original: crate::Rect,
}

/// Workspace 1 shows a tile; workspace 2 holds a parked tile and a parked
/// float of another app.
fn fixture() -> Slow {
    let outgoing = window(10);
    let tile = window(40);
    let float = crate::PhysicalWindowId {
        app: AppInstanceId {
            pid: 2,
            launched_at: 1,
        },
        window_id: 70,
    };
    let original = frame(300);
    let mut backend = FakeBackend::default();
    backend.frames.insert(outgoing.clone(), frame(50));
    backend
        .frames
        .insert(tile.clone(), main_parked_frame(frame(100)));
    backend
        .frames
        .insert(float.clone(), main_parked_frame(original));
    // Spaceman parked the float earlier, so it holds a handle to it.
    backend.handles.insert(float.clone());
    let mut runtime = runtime_with_parked(
        backend,
        [(tile.clone(), frame(100)), (float.clone(), original)],
    );
    bind(&mut runtime, WorkspaceId::ONE, &outgoing);
    bind(&mut runtime, target(), &tile);
    runtime.workspaces.own_floating(float.clone(), target());
    Slow {
        runtime,
        outgoing,
        tile,
        float,
        original,
    }
}

fn assert_float_kept(slow: &Slow) {
    assert_eq!(slow.runtime.parked.get(&slow.float), Some(&slow.original));
    assert_eq!(
        slow.runtime.backend.persisted.get(&slow.float),
        Some(&slow.original)
    );
    assert_eq!(
        slow.runtime.workspaces.floating_workspace_of(&slow.float),
        Some(target())
    );
}

#[test]
fn a_float_whose_app_is_not_answering_no_longer_rolls_back_its_switch() {
    let mut slow = fixture();
    slow.runtime
        .backend
        .unanswering
        .insert(slow.float.app.clone());

    slow.runtime
        .switch(target(), outputs(), &AtomicBool::new(false))
        .unwrap();

    assert_eq!(
        slow.runtime.workspaces.active_for(&DisplaySelector::Main),
        Some(target())
    );
    assert!(!slow.runtime.parked.contains_key(&slow.tile));
    // Restored and then laid out alone, as when the float's app answers.
    let mut answering = fixture();
    answering
        .runtime
        .switch(target(), outputs(), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(
        slow.runtime.backend.frames[&slow.tile],
        answering.runtime.backend.frames[&answering.tile]
    );
    assert!(slow.runtime.parked.contains_key(&slow.outgoing));
    assert_float_kept(&slow);
    // The attempt is recorded, so cycles retry it at the restore throttle.
    assert!(slow.runtime.parked.last_write(&slow.float).is_some());
}

#[test]
fn leaving_before_the_slow_float_arrives_keeps_it_off_screen_once_its_app_answers() {
    let mut slow = fixture();
    slow.runtime
        .backend
        .unanswering
        .insert(slow.float.app.clone());
    let cancelled = AtomicBool::new(false);
    let displays = outputs().frames().collect::<Vec<_>>();

    slow.runtime
        .switch(target(), outputs(), &cancelled)
        .unwrap();
    slow.runtime
        .switch(WorkspaceId::ONE, outputs(), &cancelled)
        .unwrap();
    slow.runtime.backend.answer_again(&slow.float.app);

    assert_eq!(
        slow.runtime.workspaces.active_for(&DisplaySelector::Main),
        Some(WorkspaceId::ONE)
    );
    assert_float_kept(&slow);
    let landed = slow.runtime.backend.frames[&slow.float];
    assert!(
        !crate::geometry::shows_on(landed, &displays),
        "the float came on screen at {landed:?} once its app answered"
    );
}

#[test]
fn a_float_whose_restore_has_not_arrived_no_longer_rolls_back_its_switch() {
    let mut slow = fixture();
    let parked_at = slow.runtime.backend.frames[&slow.float];
    slow.runtime
        .backend
        .server_frames
        .insert(slow.float.clone(), parked_at);
    // Only the float has a window-server frame of its own, and it lags.
    slow.runtime.backend.frozen_server_frames = true;

    slow.runtime
        .switch(target(), outputs(), &AtomicBool::new(false))
        .unwrap();

    assert_eq!(
        slow.runtime.workspaces.active_for(&DisplaySelector::Main),
        Some(target())
    );
    assert!(!slow.runtime.parked.contains_key(&slow.tile));
    assert_float_kept(&slow);
}

/// Each write to an app that does not answer waits out the Accessibility
/// timeout, so while the float's workspace shows, the cycles' restore retries
/// for it keep the retry interval rather than writing to it every cycle.
#[test]
fn retries_of_a_float_whose_app_stays_unanswering_keep_the_retry_interval() {
    let mut slow = fixture();
    slow.runtime
        .backend
        .unanswering
        .insert(slow.float.app.clone());
    slow.runtime
        .switch(target(), outputs(), &AtomicBool::new(false))
        .unwrap();
    let outputs = outputs();
    let visible = slow.runtime.visible_workspaces(&outputs);
    let float = slow.float.clone();
    let writes = |runtime: &WorkspaceRuntime<FakeBackend>| {
        runtime
            .backend
            .calls
            .iter()
            .filter(|call| matches!(call, BackendCall::SetPosition(window, _) if *window == float))
            .count()
    };
    // The restore step of several cycles, as `cycle` runs it.
    let retry = |runtime: &mut WorkspaceRuntime<FakeBackend>| {
        let mut failed = 0;
        runtime.restore_visible(
            &visible,
            &outputs,
            &mut HashSet::new(),
            &AtomicBool::new(false),
            &mut failed,
        );
    };
    slow.runtime.backend.advance(Duration::from_millis(1_500));
    slow.runtime.backend.calls.clear();

    for _ in 0..5 {
        retry(&mut slow.runtime);
        slow.runtime.backend.advance(Duration::from_millis(100));
    }
    assert_eq!(writes(&slow.runtime), 1, "one retry per interval");

    slow.runtime.backend.advance(Duration::from_secs(1));
    for _ in 0..5 {
        retry(&mut slow.runtime);
        slow.runtime.backend.advance(Duration::from_millis(100));
    }
    assert_eq!(
        writes(&slow.runtime),
        2,
        "one more once the interval passed"
    );
    assert_float_kept(&slow);
}
