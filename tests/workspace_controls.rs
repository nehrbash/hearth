use hearth::{
    workspace_panel,
    workspaces::{Monitor, Workspace, WorkspaceAction, WorkspaceSnapshot},
};

fn snapshot() -> WorkspaceSnapshot {
    WorkspaceSnapshot {
        instance: "current".into(),
        monitors: vec![
            Monitor {
                name: "DP-1".into(),
                focused: true,
                active_workspace: 12,
                special_workspace: Some(-98),
            },
            Monitor {
                name: "DP-2".into(),
                focused: false,
                active_workspace: 4,
                special_workspace: None,
            },
        ],
        workspaces: vec![
            Workspace {
                id: 12,
                name: "writing".into(),
                monitor: "DP-1".into(),
                windows: 2,
            },
            Workspace {
                id: -98,
                name: "special:mini".into(),
                monitor: "DP-1".into(),
                windows: 1,
            },
            Workspace {
                id: 4,
                name: "4".into(),
                monitor: "DP-2".into(),
                windows: 1,
            },
        ],
    }
}

#[test]
fn displayed_slot_bounds_capture_only_their_workspace_and_selected_output() {
    let state = snapshot();
    let view = workspace_panel::build(
        &state,
        "DP-1",
        (120, 1200),
        7,
        &workspace_panel::Clock {
            date: "Thu 3".into(),
            time: "12:34".into(),
        },
        &hearth::bar_status::BarStatus::unavailable(),
        &mut workspace_panel::TrayImageCache::default(),
    )
    .expect("panel");
    let slot = view
        .slots
        .iter()
        .find(|slot| slot.id == 12)
        .expect("extra slot");
    let x = slot.bounds.x + slot.bounds.width / 2.0;
    let y = slot.bounds.y + slot.bounds.height / 2.0;

    let target = workspace_panel::hit_test(&view.slots, x, y).expect("hit target");
    assert_eq!(target, 12);
    assert!(WorkspaceAction::capture(&state, "DP-1", target).is_ok());
    assert!(WorkspaceAction::capture(&state, "missing", target).is_err());
    assert!(WorkspaceAction::capture(&state, "DP-1", 900).is_err());
    assert_eq!(workspace_panel::hit_test(&view.slots, 0.0, y), None);
}
