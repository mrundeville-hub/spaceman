use crate::{AppInstanceId, BindingState, Slot, SlotId};

use super::SavedSlot;

use super::*;

fn window(id: u32) -> PhysicalWindowId {
    PhysicalWindowId {
        app: AppInstanceId {
            pid: 1,
            launched_at: 1,
        },
        window_id: id,
    }
}

#[test]
fn unresolved_affinity_reserves_candidates_without_owning_them() {
    let old = window(10);
    let replacement = window(11);
    let other = window(20);
    let mut workspaces = Workspaces::default();
    workspaces.engine_mut(WorkspaceId::ONE).insert_slot(Slot {
        id: SlotId(1),
        binding: BindingState::Unresolved {
            previous: old.clone(),
            candidates: vec![replacement.clone()],
            since: 1,
        },
    });
    assert_eq!(
        workspaces.workspace_for_app(&old.app),
        Some(WorkspaceId::ONE)
    );
    assert_eq!(workspaces.workspace_of(&replacement), None);
    assert_eq!(
        workspaces
            .replacement_workspaces(&replacement)
            .collect::<Vec<_>>(),
        vec![WorkspaceId::ONE]
    );
    workspaces.engine_mut(WorkspaceId::SIX).insert_slot(Slot {
        id: SlotId(1),
        binding: BindingState::Bound(other),
    });
    assert_eq!(workspaces.workspace_for_app(&old.app), None);
    assert!(workspaces.state().validate().is_ok());
}

#[test]
fn workspace_range_and_default_assignment_match_aerospace() {
    assert!(WorkspaceId::new(0).is_err());
    assert!(WorkspaceId::new(11).is_err());
    assert_eq!(
        WorkspaceId::parse("d").unwrap(),
        WorkspaceId::named('D').unwrap()
    );
    assert_eq!(
        Workspaces::default().assignment(WorkspaceId::new(5).unwrap()),
        &DisplaySelector::Main
    );
    assert_eq!(
        Workspaces::default().assignment(WorkspaceId::new(6).unwrap()),
        &DisplaySelector::Secondary
    );
    assert!(!Workspaces::default().is_enabled(WorkspaceId::named('D').unwrap()));
    assert_eq!(
        Workspaces::default().state().slots.len(),
        WorkspaceId::NUMBERED_COUNT
    );
}

#[test]
fn workspace_identity_serializes_numbers_compatibly_and_names_as_letters() {
    assert_eq!(
        serde_json::to_value(WorkspaceId::ONE).unwrap(),
        serde_json::json!(1)
    );
    assert_eq!(
        serde_json::to_value(WorkspaceId::named('D').unwrap()).unwrap(),
        serde_json::json!("D")
    );
    assert_eq!(
        serde_json::from_value::<WorkspaceId>(serde_json::json!("D")).unwrap(),
        WorkspaceId::named('D').unwrap()
    );
}

#[test]
fn switching_one_display_preserves_the_other() {
    let mut workspaces = Workspaces::default();
    workspaces.switch(WorkspaceId::new(3).unwrap());
    assert_eq!(
        workspaces.active_for(&DisplaySelector::Main),
        WorkspaceId::new(3).ok()
    );
    assert_eq!(
        workspaces.active_for(&DisplaySelector::Secondary),
        Some(WorkspaceId::SIX)
    );
}

#[test]
fn switching_to_a_named_workspace_preserves_the_other_display() {
    let mut workspaces = Workspaces::default();
    let named = WorkspaceId::named('D').unwrap();
    workspaces.enable(named);

    workspaces.switch(named);

    assert_eq!(workspaces.active_for(&DisplaySelector::Main), Some(named));
    assert_eq!(
        workspaces.active_for(&DisplaySelector::Secondary),
        Some(WorkspaceId::SIX)
    );
}

#[test]
fn unconfigured_named_workspaces_are_not_display_fallbacks() {
    let mut workspaces = Workspaces::default();
    for workspace in WorkspaceId::numbered().take(5) {
        workspaces.set_assignment(workspace, DisplaySelector::Secondary);
    }

    assert_eq!(workspaces.active_for(&DisplaySelector::Main), None);
}

/// Each display keeps its own previous workspace for moving a workspace off
/// it and for the HUD; Option+Tab uses the runtime's global focus history.
#[test]
fn per_display_previous_history_is_independent_for_moves() {
    let mut workspaces = Workspaces::default();
    let main_target = WorkspaceId::new(3).unwrap();
    let secondary_target = WorkspaceId::new(8).unwrap();

    workspaces.switch(main_target);
    workspaces.switch(secondary_target);

    assert_eq!(
        workspaces.previous_for(&DisplaySelector::Main),
        Some(WorkspaceId::ONE)
    );
    assert_eq!(
        workspaces.previous_for(&DisplaySelector::Secondary),
        Some(WorkspaceId::SIX)
    );
    workspaces.switch(WorkspaceId::ONE);
    assert_eq!(
        workspaces.previous_for(&DisplaySelector::Main),
        Some(main_target)
    );
    assert_eq!(
        workspaces.previous_for(&DisplaySelector::Secondary),
        Some(WorkspaceId::SIX)
    );
}

#[test]
fn switching_to_the_active_workspace_preserves_history() {
    let mut workspaces = Workspaces::default();
    let target = WorkspaceId::new(3).unwrap();
    workspaces.switch(target);

    workspaces.switch(target);

    assert_eq!(
        workspaces.previous_for(&DisplaySelector::Main),
        Some(WorkspaceId::ONE)
    );
}

#[test]
fn persisted_state_restores_active_workspaces_and_tile_order() {
    let first = window(10);
    let second = window(20);
    let mut workspaces = Workspaces::default();
    workspaces.engine_mut(WorkspaceId::ONE).insert_slot(Slot {
        id: SlotId(1),
        binding: BindingState::Bound(first.clone()),
    });
    workspaces.engine_mut(WorkspaceId::ONE).insert_slot(Slot {
        id: SlotId(2),
        binding: BindingState::Bound(second.clone()),
    });
    workspaces.engine_mut(WorkspaceId::ONE).toggle_axis();
    let third = WorkspaceId::new(3).unwrap();
    workspaces.switch(third);

    let encoded = serde_json::to_vec(&workspaces.state()).unwrap();
    let state = serde_json::from_slice(&encoded).unwrap();
    let mut restored = Workspaces::default();
    restored.restore(state);

    assert_eq!(restored.active_for(&DisplaySelector::Main), Some(third));
    assert_eq!(
        restored.previous_for(&DisplaySelector::Main),
        Some(WorkspaceId::ONE)
    );
    assert_eq!(
        restored.engine(WorkspaceId::ONE).layout().root_axis(),
        crate::Axis::Vertical
    );
    assert_eq!(
        restored.engine(WorkspaceId::ONE).bound_windows(),
        vec![first.clone(), second]
    );
    assert_eq!(restored.workspace_of(&first), Some(WorkspaceId::ONE));
}

#[test]
fn persisted_state_restores_focus_and_fullscreen_layout() {
    let first = window(10);
    let second = window(20);
    let mut workspaces = Workspaces::default();
    for (id, window) in [(1, &first), (2, &second)] {
        workspaces.engine_mut(WorkspaceId::ONE).insert_slot(Slot {
            id: SlotId(id),
            binding: BindingState::Bound(window.clone()),
        });
    }
    workspaces.remember_focus(WorkspaceId::ONE, &second);
    workspaces.set_deck(WorkspaceId::ONE, crate::workspace::DeckMode::Monocle);

    let encoded = serde_json::to_value(workspaces.state()).unwrap();
    assert_eq!(encoded["fullscreen_layout"], serde_json::json!([true]));
    assert!(encoded.get("maximized").is_none());
    let state: WorkspaceState = serde_json::from_value(encoded).unwrap();
    state.validate().unwrap();
    let mut restored = Workspaces::default();
    restored.restore(state);

    assert_eq!(
        restored.preferred_focus(WorkspaceId::ONE),
        Some(second.clone())
    );
    assert!(restored.deck(WorkspaceId::ONE).is_monocle());
}

#[test]
fn persisted_empty_workspace_cannot_restore_fullscreen_layout() {
    let mut state = Workspaces::default().state();
    state.fullscreen_layout = vec![true];
    let mut restored = Workspaces::default();

    restored.restore(state);

    assert!(!restored.deck(WorkspaceId::ONE).is_monocle());
}

#[test]
fn fullscreen_layout_survives_until_the_final_slot_is_removed() {
    let first = window(10);
    let second = window(20);
    let mut workspaces = Workspaces::default();
    for (id, window) in [(1, &first), (2, &second)] {
        workspaces.engine_mut(WorkspaceId::ONE).insert_slot(Slot {
            id: SlotId(id),
            binding: BindingState::Bound(window.clone()),
        });
    }
    workspaces.set_deck(WorkspaceId::ONE, crate::workspace::DeckMode::Monocle);

    workspaces.forget_window(WorkspaceId::ONE, &first);
    assert!(workspaces.deck(WorkspaceId::ONE).is_monocle());
    workspaces.forget_window(WorkspaceId::ONE, &second);

    assert!(!workspaces.deck(WorkspaceId::ONE).is_monocle());
}

#[test]
fn legacy_maximize_intent_migrates_to_fullscreen_layout() {
    let first = window(10);
    let state = serde_json::json!({
        "active": [],
        "slots": [[
            {
                "id": 7,
                "weight": 1,
                "binding": {
                    "state": "bound",
                    "app": { "pid": 1, "launched_at": 1 },
                    "window_id": 10
                }
            },
            {
                "id": 8,
                "weight": 1,
                "binding": {
                    "state": "bound",
                    "app": { "pid": 1, "launched_at": 1 },
                    "window_id": 20
                }
            }
        ]],
        "last_focused": [8],
        "maximized": [7]
    });
    let mut workspaces = Workspaces::default();

    workspaces.restore(serde_json::from_value(state).unwrap());

    assert!(workspaces.deck(WorkspaceId::ONE).is_monocle());
    assert_eq!(workspaces.preferred_focus(WorkspaceId::ONE), Some(first));
}

#[test]
fn persisted_state_round_trips_a_named_workspace() {
    let named = WorkspaceId::named('D').unwrap();
    let owned = window(40);
    let mut workspaces = Workspaces::default();
    workspaces.enable(named);
    workspaces.engine_mut(named).insert_slot(Slot {
        id: SlotId(1),
        binding: BindingState::Bound(owned.clone()),
    });
    workspaces.switch(named);

    let encoded = serde_json::to_value(workspaces.state()).unwrap();
    let state: WorkspaceState = serde_json::from_value(encoded).unwrap();
    state.validate().unwrap();
    let mut restored = Workspaces::default();
    restored.restore(state);

    assert_eq!(restored.active_for(&DisplaySelector::Main), Some(named));
    assert_eq!(restored.workspace_of(&owned), Some(named));
    assert!(restored.is_enabled(named));
}

#[test]
fn persisted_state_restores_floating_window_ownership() {
    let floating = window(30);
    let workspace = WorkspaceId::new(3).unwrap();
    let mut workspaces = Workspaces::default();
    workspaces.own_floating(floating.clone(), workspace);

    let encoded = serde_json::to_vec(&workspaces.state()).unwrap();
    let state: WorkspaceState = serde_json::from_slice(&encoded).unwrap();
    state.validate().unwrap();
    let mut restored = Workspaces::default();
    restored.restore(state);

    assert_eq!(restored.floating_workspace_of(&floating), Some(workspace));
    assert_eq!(restored.workspace_of(&floating), None);
}

#[test]
fn nested_layout_round_trips_without_flattening() {
    let first = window(10);
    let second = window(20);
    let third = window(30);
    let mut workspaces = Workspaces::default();
    for (id, window) in [(1, &first), (2, &second), (3, &third)] {
        workspaces.engine_mut(WorkspaceId::ONE).insert_slot(Slot {
            id: SlotId(id),
            binding: BindingState::Bound(window.clone()),
        });
    }
    assert!(
        workspaces
            .engine_mut(WorkspaceId::ONE)
            .create_implicit_split(&second, crate::Direction::Up)
    );

    let expected = workspaces.engine(WorkspaceId::ONE).preview(crate::Rect {
        x: 0,
        y: 0,
        width: 1200,
        height: 800,
    });
    let encoded = serde_json::to_value(workspaces.state()).unwrap();
    assert!(encoded.get("layouts").is_some());
    assert!(encoded.get("axes").is_none());
    let mut restored = Workspaces::default();
    restored.restore(serde_json::from_value(encoded).unwrap());

    assert_eq!(
        restored.engine(WorkspaceId::ONE).preview(crate::Rect {
            x: 0,
            y: 0,
            width: 1200,
            height: 800,
        }),
        expected
    );
}

#[test]
fn persisted_state_rejects_layout_with_wrong_slot_membership() {
    let mut state = Workspaces::default().state();
    state.slots[0].push(SavedSlot {
        id: SlotId(1),
        weight: 1,
        column_width: None,
        binding: BindingState::Bound(window(10)),
    });

    assert!(state.validate().is_err());
}

#[test]
fn persisted_state_rejects_zero_weight_slots() {
    let mut state = Workspaces::default().state();
    state.slots[0].push(SavedSlot {
        id: SlotId(1),
        weight: 0,
        column_width: None,
        binding: BindingState::Bound(window(10)),
    });
    state.layouts[0] = crate::layout_tree::LayoutTree::flat(crate::Axis::Horizontal, [SlotId(1)]);

    assert!(state.validate().is_err());
}

#[test]
fn persisted_state_rejects_a_window_owned_by_multiple_workspaces() {
    let mut state = Workspaces::default().state();
    state.slots[0].push(SavedSlot {
        id: SlotId(1),
        weight: 1,
        column_width: None,
        binding: BindingState::Bound(window(10)),
    });
    state.slots[1].push(SavedSlot {
        id: SlotId(1),
        weight: 1,
        column_width: None,
        binding: BindingState::Unresolved {
            previous: window(10),
            candidates: vec![window(20)],
            since: 1,
        },
    });
    for index in [0, 1] {
        state.layouts[index] =
            crate::layout_tree::LayoutTree::flat(crate::Axis::Horizontal, [SlotId(1)]);
    }

    assert_eq!(
        state.validate().unwrap_err(),
        "tiled window is owned by multiple workspaces"
    );
}

#[test]
fn restoring_unresolved_state_restarts_its_settling_window() {
    let mut state = Workspaces::default().state();
    state.slots[0].push(SavedSlot {
        id: SlotId(1),
        weight: 1,
        column_width: None,
        binding: BindingState::Unresolved {
            previous: window(10),
            candidates: vec![window(20)],
            since: 10_000,
        },
    });
    state.layouts[0] = crate::layout_tree::LayoutTree::flat(crate::Axis::Horizontal, [SlotId(1)]);
    let mut workspaces = Workspaces::default();

    workspaces.restore(state);

    assert!(matches!(
        workspaces.engine(WorkspaceId::ONE).model().workspace.slots[0].binding,
        BindingState::Unresolved { since: 0, .. }
    ));
}

#[test]
fn persisted_state_rejects_intent_for_a_missing_slot() {
    let mut state = Workspaces::default().state();
    state.maximized = vec![Some(SlotId(99))];

    assert!(state.validate().is_err());
}

#[test]
fn legacy_flat_state_migrates_to_a_root_split() {
    let first = window(10);
    let state = serde_json::json!({
        "active": [],
        "axes": ["vertical"],
        "slots": [[{
            "id": 7,
            "weight": 3,
            "binding": {
                "state": "bound",
                "app": { "pid": 1, "launched_at": 1 },
                "window_id": 10
            }
        }]]
    });
    let mut workspaces = Workspaces::default();

    workspaces.restore(serde_json::from_value(state).unwrap());

    assert_eq!(
        workspaces.engine(WorkspaceId::ONE).root_axis(),
        crate::Axis::Vertical
    );
    assert_eq!(
        workspaces.engine(WorkspaceId::ONE).bound_windows(),
        vec![first]
    );
}

#[test]
fn preferred_monitor_creates_an_independent_active_lane() {
    let mut workspaces = Workspaces::default();
    let ninth = WorkspaceId::new(9).unwrap();

    workspaces.set_assignment(ninth, DisplaySelector::Preferred("third-id".into()));

    assert_eq!(
        workspaces.active_for(&DisplaySelector::Main),
        Some(WorkspaceId::ONE)
    );
    assert_eq!(
        workspaces.active_for(&DisplaySelector::Secondary),
        Some(WorkspaceId::SIX)
    );
    assert_eq!(
        workspaces.active_for(&DisplaySelector::Preferred("third-id".into())),
        Some(ninth)
    );
}

#[test]
fn moving_preserves_the_logical_slot() {
    let mut workspaces = Workspaces::default();
    let window = window(10);
    let slot = Slot {
        id: SlotId(7),
        binding: BindingState::Bound(window.clone()),
    };
    workspaces.engine_mut(WorkspaceId::ONE).insert_slot(slot);
    workspaces.set_deck(WorkspaceId::ONE, crate::workspace::DeckMode::Monocle);

    assert_eq!(
        workspaces.move_window(&window, WorkspaceId::new(3).unwrap()),
        Some(WorkspaceId::ONE)
    );
    assert!(
        workspaces
            .engine(WorkspaceId::ONE)
            .model()
            .workspace
            .slots
            .is_empty()
    );
    assert!(!workspaces.deck(WorkspaceId::ONE).is_monocle());
    let moved = &workspaces
        .engine(WorkspaceId::new(3).unwrap())
        .model()
        .workspace
        .slots[0];
    assert_eq!(moved.id, SlotId(7));
    assert_eq!(moved.bound_window(), Some(&window));
}

#[test]
fn move_to_display_activates_on_target_and_promotes_source_previous() {
    let mut workspaces = Workspaces::default();
    workspaces.switch(WorkspaceId::THREE);
    workspaces.switch(WorkspaceId::ONE);

    workspaces.move_to_display(
        WorkspaceId::ONE,
        DisplaySelector::Secondary,
        Some(WorkspaceId::THREE),
    );

    assert_eq!(
        workspaces.assignment(WorkspaceId::ONE),
        &DisplaySelector::Secondary
    );
    assert_eq!(
        workspaces.active_for(&DisplaySelector::Secondary),
        Some(WorkspaceId::ONE)
    );
    assert_eq!(
        workspaces.previous_for(&DisplaySelector::Secondary),
        Some(WorkspaceId::SIX)
    );
    assert_eq!(
        workspaces.active_for(&DisplaySelector::Main),
        Some(WorkspaceId::THREE)
    );
    assert_eq!(workspaces.previous_for(&DisplaySelector::Main), None);
    assert!(workspaces.state().validate().is_ok());
}

#[test]
fn moving_into_a_populated_workspace_avoids_slot_id_collisions() {
    let mut workspaces = Workspaces::default();
    let source = window(10);
    let existing = window(20);
    workspaces.engine_mut(WorkspaceId::ONE).insert_slot(Slot {
        id: SlotId(1),
        binding: BindingState::Bound(source.clone()),
    });
    let target = WorkspaceId::new(2).unwrap();
    workspaces.engine_mut(target).insert_slot(Slot {
        id: SlotId(1),
        binding: BindingState::Bound(existing),
    });

    workspaces.move_window(&source, target).unwrap();
    let ids: std::collections::HashSet<_> = workspaces
        .engine(target)
        .model()
        .workspace
        .slots
        .iter()
        .map(|slot| slot.id)
        .collect();
    assert_eq!(ids.len(), 2);
    workspaces.engine(target).model().validate().unwrap();
}

#[test]
fn hand_pins_persist_for_floating_windows_and_rule_pins_do_not() {
    let note = window(30);
    let ruled = window(31);
    let mut workspaces = Workspaces::default();
    assert!(!workspaces.pin(note.clone()), "only a float can be pinned");
    workspaces.own_floating(note.clone(), WorkspaceId::TWO);
    workspaces.own_floating(ruled.clone(), WorkspaceId::ONE);
    assert!(workspaces.pin(note.clone()));
    workspaces.set_rule_pinned(&ruled, true);
    assert!(workspaces.is_pinned(&ruled));

    let state = workspaces.state();
    state.validate().unwrap();
    assert_eq!(state.pinned, vec![note.clone()]);
    let json = serde_json::to_string(&state).unwrap();
    let mut restored = Workspaces::default();
    restored.restore(serde_json::from_str(&json).unwrap());
    assert!(restored.is_pinned_by_hand(&note));
    assert!(!restored.is_pinned(&ruled));

    // Tiling or forgetting the float drops its pin.
    restored.forget_floating(&note);
    assert!(!restored.is_pinned(&note));
    assert!(restored.state().pinned.is_empty());

    let mut orphaned = state;
    orphaned.floating.clear();
    assert_eq!(
        orphaned.validate().err().as_deref(),
        Some("pinned window is not floating")
    );
    // State with no pins (as written before pins existed) has no `pinned` key and still loads.
    let older = serde_json::to_string(&Workspaces::default().state()).unwrap();
    assert!(!older.contains("pinned"), "{older}");
    let older: WorkspaceState = serde_json::from_str(&older).unwrap();
    older.validate().unwrap();
}

#[test]
fn workspace_steps_stop_at_either_end_of_the_list() {
    let id = |number| WorkspaceId::new(number).unwrap();
    let listed = [id(1), id(3), id(5)];
    assert_eq!(WorkspaceStep::Next.target(&listed, id(1)), Some(id(3)));
    assert_eq!(WorkspaceStep::Next.target(&listed, id(3)), Some(id(5)));
    assert_eq!(WorkspaceStep::Next.target(&listed, id(5)), None);
    assert_eq!(WorkspaceStep::Prev.target(&listed, id(5)), Some(id(3)));
    assert_eq!(WorkspaceStep::Prev.target(&listed, id(1)), None);
    assert_eq!(WorkspaceStep::Next.target(&listed, id(2)), None);
    assert_eq!(WorkspaceStep::parse("next"), Some(WorkspaceStep::Next));
    assert_eq!(WorkspaceStep::parse("prev"), Some(WorkspaceStep::Prev));
    assert_eq!(WorkspaceStep::parse("previous"), None);
}

#[test]
fn pinned_floats_do_not_place_their_app_on_a_workspace() {
    let pinned = window(40);
    let mut workspaces = Workspaces::default();
    workspaces.own_floating(pinned.clone(), WorkspaceId::TWO);
    assert_eq!(
        workspaces.workspace_for_app(&pinned.app),
        Some(WorkspaceId::TWO)
    );
    // A pinned window shows on every workspace, so activating its app never
    // follows it to its home workspace (#465).
    workspaces.set_rule_pinned(&pinned, true);
    assert_eq!(workspaces.workspace_for_app(&pinned.app), None);

    // The app's other, unpinned windows still place it.
    let tiled = PhysicalWindowId {
        window_id: 41,
        ..pinned.clone()
    };
    workspaces.engine_mut(WorkspaceId::SIX).insert_slot(Slot {
        id: SlotId(1),
        binding: BindingState::Bound(tiled),
    });
    assert_eq!(
        workspaces.workspace_for_app(&pinned.app),
        Some(WorkspaceId::SIX)
    );
}

#[test]
fn per_display_workspace_pools_format_and_persist_cleanly() {
    for pool in 0..=WorkspaceId::EXTRA_DISPLAY_POOLS {
        for n in 1..=10u8 {
            let ws = WorkspaceId::for_pool(pool, n).unwrap();
            assert_eq!(ws.pool(), Some(pool));
            assert_eq!(ws.number(), Some(n));
            assert_eq!(ws.letter(), None);
            assert_eq!(ws.canonical(), WorkspaceId::new(n).unwrap());
            assert_eq!(ws.to_string(), n.to_string());
        }
    }
    let named = WorkspaceId::named('D').unwrap();
    assert_eq!(named.pool(), None);
    assert_eq!(named.canonical(), named);

    // Default mode emits no display_pools key (100% byte-for-byte compatible).
    let default_json = serde_json::to_string(&Workspaces::default().state()).unwrap();
    assert!(!default_json.contains("display_pools"), "{default_json}");

    // Per-display mode persists extra display pools and validates cleanly.
    let mut workspaces = Workspaces::default();
    workspaces.set_per_display(true);
    let ext = DisplaySelector::Preferred("ext-uuid".into());
    workspaces.upgrade_pool_selector(1, &DisplaySelector::Secondary, ext.clone());
    let main_win = window(101);
    let ext_win = window(202);
    let ext_float = window(203);
    workspaces.engine_mut(WorkspaceId::TWO).insert_slot(Slot {
        id: SlotId(1),
        binding: BindingState::Bound(main_win.clone()),
    });
    let ext_ws2 = WorkspaceId::for_pool(1, 2).unwrap();
    let ext_ws4 = WorkspaceId::for_pool(1, 4).unwrap();
    workspaces.engine_mut(ext_ws2).insert_slot(Slot {
        id: SlotId(1),
        binding: BindingState::Bound(ext_win.clone()),
    });
    workspaces.own_floating(ext_float.clone(), ext_ws4);
    workspaces.switch(ext_ws2);

    let state = workspaces.state();
    state.validate().unwrap();
    let json = serde_json::to_string(&state).unwrap();
    assert!(json.contains("display_pools"), "{json}");

    let mut restored = Workspaces::default();
    restored.set_per_display(true);
    restored.restore(serde_json::from_str(&json).unwrap());
    assert_eq!(restored.workspace_of(&main_win), Some(WorkspaceId::TWO));
    assert_eq!(restored.workspace_of(&ext_win), Some(ext_ws2));
    assert_eq!(restored.floating_workspace_of(&ext_float), Some(ext_ws4));
    assert_eq!(restored.active_for(&ext), Some(ext_ws2));

    // If per_display_workspaces was turned off while stopped, saved pool windows merge into
    // Main's 1..=10 so no parked window is left unowned.
    let mut merged = Workspaces::default();
    merged.restore(serde_json::from_str(&json).unwrap());
    assert_eq!(merged.workspace_of(&main_win), Some(WorkspaceId::TWO));
    assert_eq!(merged.workspace_of(&ext_win), Some(WorkspaceId::TWO));
    assert_eq!(
        merged.floating_workspace_of(&ext_float),
        Some(WorkspaceId::FOUR)
    );
    merged.state().validate().unwrap();
}

#[test]
fn per_display_named_workspace_lane_survives_restart() {
    let ext = DisplaySelector::Preferred("ext-display".into());
    let named_a = WorkspaceId::named('A').unwrap();
    let mut workspaces = Workspaces::default();
    workspaces.set_per_display(true);
    workspaces.bind_pool_selector(1, ext.clone());
    workspaces.enable(named_a);
    workspaces.set_assignment(named_a, ext.clone());
    workspaces.switch(named_a);
    assert_eq!(workspaces.active_for(&ext), Some(named_a));

    let state = workspaces.state();
    state.validate().unwrap();
    let json = serde_json::to_string(&state).unwrap();

    let mut restored = Workspaces::default();
    restored.set_per_display(true);
    restored.enable(named_a);
    restored.set_assignment(named_a, ext.clone());
    restored.restore(serde_json::from_str(&json).unwrap());
    assert_eq!(restored.active_for(&ext), Some(named_a));
    assert_eq!(
        restored.previous_for(&ext),
        Some(WorkspaceId::for_pool(1, 1).unwrap())
    );
}

#[test]
fn retain_named_clears_layout_deck_and_assignment_when_disabling_empty_workspace() {
    let ext = DisplaySelector::Preferred("ext-display".into());
    let named_a = WorkspaceId::named('A').unwrap();
    let mut workspaces = Workspaces::default();
    workspaces.set_assignment(WorkspaceId::TWO, ext.clone());
    workspaces.set_assignment(WorkspaceId::THREE, ext.clone());
    workspaces.switch(WorkspaceId::TWO);
    workspaces.switch(WorkspaceId::THREE);
    workspaces.enable(named_a);
    workspaces.set_assignment(named_a, ext);
    let tile = window(90);
    workspaces.engine_mut(named_a).insert_slot(Slot {
        id: SlotId(1),
        binding: BindingState::Bound(tile.clone()),
    });
    workspaces.set_deck(named_a, crate::workspace::DeckMode::Monocle);
    assert!(workspaces.deck(named_a).is_monocle());
    workspaces.forget_window(named_a, &tile);
    // Simulate a persisted/pre-existing monocle deck on an emptied named workspace.
    workspaces.set_deck(named_a, crate::workspace::DeckMode::Monocle);
    workspaces.retain_named(|_| false);
    assert!(!workspaces.is_enabled(named_a));
    assert!(!workspaces.deck(named_a).is_monocle());
    assert_eq!(
        workspaces.assignment(named_a),
        &Workspaces::default_assignment(named_a)
    );
}

#[test]
fn per_display_named_previous_survives_restart_and_disable_pool_resets_empty_layout() {
    let ext = DisplaySelector::Preferred("ext-display".into());
    let named_a = WorkspaceId::named('A').unwrap();
    let pool1_ws3 = WorkspaceId::for_pool(1, 3).unwrap();

    let mut workspaces = Workspaces::default();
    workspaces.set_per_display(true);
    workspaces.bind_pool_selector(1, ext.clone());
    workspaces.enable(named_a);
    workspaces.set_assignment(named_a, ext.clone());
    workspaces.switch(named_a);
    workspaces.switch(pool1_ws3);
    assert_eq!(workspaces.active_for(&ext), Some(pool1_ws3));
    assert_eq!(workspaces.previous_for(&ext), Some(named_a));

    let state = workspaces.state();
    state.validate().unwrap();
    let mut restored = Workspaces::default();
    restored.set_per_display(true);
    restored.enable(named_a);
    restored.set_assignment(named_a, ext.clone());
    restored.restore(state);
    assert_eq!(restored.active_for(&ext), Some(pool1_ws3));
    assert_eq!(restored.previous_for(&ext), Some(named_a));

    // Empty pool workspace with non-default layout resets to default when disabled.
    restored
        .engine_mut(pool1_ws3)
        .restore_layout(crate::layout_tree::LayoutTree::flat(
            crate::Axis::Vertical,
            std::iter::empty(),
        ));
    restored.disable_pool(1);
    assert_eq!(
        *restored.engine(pool1_ws3).layout(),
        crate::layout_tree::LayoutTree::default()
    );
    assert_ne!(restored.previous_for(&ext), Some(named_a));
}

#[test]
fn display_map_invariants_drop_absent_lane_and_self_referential_previous() {
    let ext = DisplaySelector::Preferred("ext-display".into());
    let named_a = WorkspaceId::named('A').unwrap();
    let named_b = WorkspaceId::named('B').unwrap();
    let pool1_ws1 = WorkspaceId::for_pool(1, 1).unwrap();
    let pool1_ws2 = WorkspaceId::for_pool(1, 2).unwrap();

    // (a) Restoring a state with per_display=false drops previous on absent pool lane and lets retain_named disable A.
    let mut per_disp = Workspaces::default();
    per_disp.set_per_display(true);
    per_disp.bind_pool_selector(1, ext.clone());
    per_disp.enable(named_a);
    per_disp.set_previous(ext.clone(), named_a);
    assert_eq!(per_disp.previous_for(&ext), Some(named_a));
    let saved = per_disp.state();

    let mut plain = Workspaces::default();
    plain.restore(saved);
    plain.retain_named(|_| false);
    assert_eq!(plain.previous_for(&ext), None);
    assert!(!plain.is_enabled(named_a));

    // (b) Removing the last workspace on a lane via set_assignment / move_to_display clears cross-selector previous.
    let mut moved = Workspaces::default();
    moved.enable(named_a);
    moved.enable(named_b);
    moved.set_assignment(named_a, ext.clone());
    moved.set_previous(ext.clone(), named_b);
    assert_eq!(moved.previous_for(&ext), Some(named_b));
    moved.move_to_display(named_a, DisplaySelector::Main, None);
    assert_eq!(moved.active_for(&ext), None);
    assert_eq!(moved.previous_for(&ext), None);

    // (c) upgrade_pool_selector preserves front recency order (renaming before remove_lane)
    //     and never orphans non-pool previous(from) or sets previous[to] == lanes[to].
    let mut upgraded = Workspaces::default();
    upgraded.set_per_display(true);
    upgraded.enable(named_a);
    upgraded.set_previous(DisplaySelector::Secondary, named_a);
    upgraded.seed_display_front("ext-id", &DisplaySelector::Secondary);
    upgraded.seed_display_front("main-id", &DisplaySelector::Main);
    upgraded.upgrade_pool_selector(1, &DisplaySelector::Secondary, ext.clone());
    assert_eq!(upgraded.previous_for(&DisplaySelector::Secondary), None);
    assert_ne!(upgraded.previous_for(&ext), upgraded.active_for(&ext));
    assert_eq!(
        upgraded.state().fronts,
        vec![
            ("ext-id".into(), ext.clone()),
            ("main-id".into(), DisplaySelector::Main),
        ]
    );

    let mut self_ref = Workspaces::default();
    self_ref.set_per_display(true);
    self_ref.switch(pool1_ws2);
    self_ref.switch(pool1_ws1);
    self_ref.switch(pool1_ws2);
    assert_eq!(
        self_ref.previous_for(&DisplaySelector::Secondary),
        Some(pool1_ws1)
    );
    // Put named_a on Secondary so upgrade takes the !moved_pool_lane branch (setting to = pool1_ws1).
    self_ref.enable(named_a);
    self_ref.set_assignment(named_a, DisplaySelector::Secondary);
    self_ref.switch(named_a);
    self_ref.set_previous(DisplaySelector::Secondary, pool1_ws1);
    self_ref.upgrade_pool_selector(1, &DisplaySelector::Secondary, ext.clone());
    assert_eq!(self_ref.active_for(&ext), Some(pool1_ws1));
    assert_eq!(self_ref.previous_for(&ext), None);

    // (d) Ordinary per_display=false state round-trip preserves Secondary named workspace even when Main is fronted.
    let mut single = Workspaces::default();
    single.enable(named_a);
    single.set_assignment(named_a, DisplaySelector::Secondary);
    single.switch_on("main-id", named_a, Some(WorkspaceId::ONE));
    single.switch_on("main-id", WorkspaceId::ONE, Some(named_a));
    let saved_single = single.state();
    let mut restored_single = Workspaces::default();
    restored_single.enable(named_a);
    restored_single.set_assignment(named_a, DisplaySelector::Secondary);
    restored_single.restore(saved_single.clone());
    assert_eq!(
        restored_single.active_for(&DisplaySelector::Secondary),
        Some(named_a)
    );
    assert_eq!(restored_single.state(), saved_single);

    // (e) retain_named in per_display mode cleans disabled named lanes and previous entries
    //     (restoring pool_ws1 on pool lanes and removing non-pool lanes).
    let named_c = WorkspaceId::named('C').unwrap();
    let mut rt_clean = Workspaces::default();
    rt_clean.set_per_display(true);
    rt_clean.bind_pool_selector(1, ext.clone());
    rt_clean.enable(named_a);
    rt_clean.enable(named_b);
    rt_clean.enable(named_c);
    rt_clean.set_assignment(named_a, DisplaySelector::Secondary);
    rt_clean.set_assignment(named_b, DisplaySelector::Secondary);
    rt_clean.set_assignment(named_c, ext.clone());
    rt_clean.switch_on("ext-id", named_b, None);
    rt_clean.switch_on("ext-id", named_a, Some(named_b));
    rt_clean.switch_on("ext-id", pool1_ws2, Some(named_a));
    rt_clean.switch_on("ext-id", pool1_ws1, Some(pool1_ws2));
    // Now lanes[Secondary] = A, previous[Secondary] = B, fronts[ext-id] = ext.
    rt_clean.retain_named(|ws| ws == named_c);
    assert_eq!(rt_clean.active_for(&DisplaySelector::Secondary), None);
    assert_eq!(rt_clean.previous_for(&DisplaySelector::Secondary), None);

    // Pool lane holding a now-disabled named workspace falls back to pool1_ws1.
    rt_clean.switch_on("ext-id", named_c, None);
    rt_clean.enable(named_a);
    rt_clean.enable(named_b);
    rt_clean.set_assignment(named_a, DisplaySelector::Secondary);
    rt_clean.set_assignment(named_b, DisplaySelector::Secondary);
    rt_clean.switch_on("ext-id", named_b, Some(named_c));
    rt_clean.switch_on("ext-id", named_a, Some(named_b));
    rt_clean.retain_named(|ws| ws == named_a || ws == named_b);
    assert_eq!(rt_clean.active_for(&ext), Some(pool1_ws1));
}

#[test]
fn a_columns_width_survives_a_restart_and_older_state_has_none() {
    let mut workspaces = Workspaces::default();
    let engine = workspaces.engine_mut(WorkspaceId::ONE);
    for id in [1, 2] {
        engine.insert_slot(Slot {
            id: SlotId(id),
            binding: BindingState::Bound(window(id as u32 * 10)),
        });
    }
    let older = serde_json::to_string(&workspaces.state()).unwrap();
    assert!(!older.contains("column_width"));
    workspaces
        .engine_mut(WorkspaceId::ONE)
        .set_column_width(SlotId(2), Some(67));
    let saved = serde_json::to_string(&workspaces.state()).unwrap();

    for (json, expected) in [(older, None), (saved, Some(67))] {
        let state: WorkspaceState = serde_json::from_str(&json).unwrap();
        state.validate().unwrap();
        let mut restored = Workspaces::default();
        restored.restore(state);
        let engine = restored.engine(WorkspaceId::ONE);
        assert_eq!(engine.column_width(SlotId(1)), None);
        assert_eq!(engine.column_width(SlotId(2)), expected);
    }
}
