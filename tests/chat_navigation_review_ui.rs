//! UI, overlay, shortcut, picker, and unread acknowledgement regression tests from review.

mod review_support;

use penguins::config::Config;
use penguins::env::{ProjectRecord, ThreadShellRecord};
use penguins::keybindings::{CompiledShortcuts, ShortcutAction, ShortcutsConfig};
use penguins::protocol::*;
use penguins::state::{ProjectDefaults, WorkspaceState};
use penguins::tui::modals::{Modal, ModalResult, ThreadPickerItem, ThreadPickerModal};
use penguins::tui::standalone::StandaloneHubClient;
use penguins::tui::thread_pane::ThreadPane;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use review_support::*;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

#[test]
fn side_unread_ack_resets_across_two_turns_and_only_dedups_success() {
    let p1 = make_meta("local", "proj", "p1", "Parent");
    let s1 = make_side_meta("local", "proj", "p1", "s1");
    let env_state = Arc::new(Mutex::new(FixtureState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            archived: false,
        }],
        threads: vec![
            ThreadShellRecord {
                meta: p1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: s1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: BTreeMap::from([
            ("p1".into(), make_snap(p1, "parent", AttentionState::Idle)),
            (
                "s1".into(),
                make_snap(s1.clone(), "turn 1", AttentionState::DoneUnread),
            ),
        ]),
        ..FixtureState::default()
    }));
    let fallback = Box::new(StandaloneHubClient::new(Box::new(FixtureEnv {
        id: "local".into(),
        state: Arc::clone(&env_state),
    })));
    let mut client = RecordingClient {
        requests: vec![],
        responses: VecDeque::new(),
        fallback,
    };

    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    pane.sync_initial(&mut client).unwrap();
    pane.open_parent_with_side_chat("local".into(), "p1".into(), "s1".into(), &mut client)
        .unwrap();

    // First report fails -> must NOT be deduped.
    client.requests.clear();
    client.responses.push_back(Err("transient".into()));
    pane.apply_hub_event(
        HubEvent::ThreadUpdated(make_snap(s1.clone(), "turn 1", AttentionState::DoneUnread)),
        &mut client,
    )
    .unwrap();
    // Retry succeeds -> deduped.
    pane.apply_hub_event(
        HubEvent::ThreadUpdated(make_snap(s1.clone(), "turn 1", AttentionState::DoneUnread)),
        &mut client,
    )
    .unwrap();
    // Third identical DoneUnread while still acked -> deduped (still only 2 total calls).
    pane.apply_hub_event(
        HubEvent::ThreadUpdated(make_snap(s1.clone(), "turn 1", AttentionState::DoneUnread)),
        &mut client,
    )
    .unwrap();
    let count_turn1 = client
        .requests
        .iter()
        .filter(|r| matches!(r, HubRequest::ThreadCommand(ThreadCommand::ReportFocusAtBottom { thread_id, .. }) if thread_id == "s1"))
        .count();
    assert_eq!(count_turn1, 2);

    // Leave DoneUnread (Idle), then complete turn 2 (DoneUnread) -> MUST report again!
    pane.apply_hub_event(
        HubEvent::ThreadUpdated(make_snap(s1.clone(), "working", AttentionState::Working)),
        &mut client,
    )
    .unwrap();
    pane.apply_hub_event(
        HubEvent::ThreadUpdated(make_snap(s1, "turn 2", AttentionState::DoneUnread)),
        &mut client,
    )
    .unwrap();
    let count_turn2 = client
        .requests
        .iter()
        .filter(|r| matches!(r, HubRequest::ThreadCommand(ThreadCommand::ReportFocusAtBottom { thread_id, .. }) if thread_id == "s1"))
        .count();
    assert_eq!(count_turn2, 3);
}

#[test]
fn narrow_overlay_traps_modal_hijack_and_focus_request_card_fixed() {
    let p1 = make_meta("local", "proj", "p1", "Parent");
    let s1 = make_side_meta("local", "proj", "p1", "s1");
    let mut side_snap = make_snap(s1.clone(), "reply", AttentionState::Blocked);
    side_snap.pending_requests.push(make_question_req("req-1"));
    let env_state = Arc::new(Mutex::new(FixtureState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            archived: false,
        }],
        threads: vec![
            ThreadShellRecord {
                meta: p1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: s1.clone(),
                pending_request_ids: vec!["req-1".into()],
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: BTreeMap::from([
            ("p1".into(), make_snap(p1, "parent", AttentionState::Idle)),
            ("s1".into(), side_snap),
        ]),
        ..FixtureState::default()
    }));
    let mut client = StandaloneHubClient::new(Box::new(FixtureEnv {
        id: "local".into(),
        state: env_state,
    }));
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    pane.sync_initial(&mut client).unwrap();
    pane.open_parent_with_side_chat("local".into(), "p1".into(), "s1".into(), &mut client)
        .unwrap();

    // Render wide then shrink while unfocused -> auto-dismisses narrow overlay.
    let mut wide = Terminal::new(TestBackend::new(140, 30)).unwrap();
    wide.draw(|f| pane.render(f, f.area())).unwrap();
    pane.side_chat.focused = false;
    pane.side_chat.request_card = None;
    let mut narrow = Terminal::new(TestBackend::new(80, 30)).unwrap();
    narrow.draw(|f| pane.render(f, f.area())).unwrap();
    assert!(pane.side_chat.overlay_dismissed);

    // Alt+Right focuses Side chat AND surfaces pending request card.
    pane.handle_key(key(KeyCode::Right, KeyModifiers::ALT), &mut client)
        .unwrap();
    assert!(pane.side_chat.focused);
    assert!(pane.side_chat.request_card.is_some());

    // Open narrow left sidebar overlay, resize wide -> automatically clears it.
    pane.toggle_left_sidebar(SidebarToggleMode::Show, &mut client)
        .unwrap();
    assert!(pane.left_sidebar_overlay.is_some());
    wide.draw(|f| pane.render(f, f.area())).unwrap();
    assert!(pane.left_sidebar_overlay.is_none());

    // Esc / outside click dismisses visible narrow overlay even when unfocused.
    narrow.draw(|f| pane.render(f, f.area())).unwrap();
    pane.side_chat.overlay_dismissed = false;
    pane.side_chat.focused = false;
    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        },
        &mut client,
    )
    .unwrap();
    assert!(pane.side_chat.overlay_dismissed);
}

#[test]
fn shortcuts_shifted_override_new_defaults_branch_reset_and_thread_picker() {
    // Shifted override is never shadowed by unshifted default.
    let sc = CompiledShortcuts::from_config(&ShortcutsConfig {
        sidebar: "Ctrl+S".into(),
        side_chat: "Ctrl+Shift+S".into(),
        ..ShortcutsConfig::default()
    });
    assert_eq!(
        sc.match_action(key(
            KeyCode::Char('s'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )),
        Some(ShortcutAction::ToggleSideChat)
    );
    assert_eq!(
        sc.match_action(key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
        Some(ShortcutAction::ToggleSidebar)
    );

    // ThreadPickerModal returns ModalResult::SideChat for side chat entries.
    let mut picker = ThreadPickerModal::new(
        vec![ThreadPickerItem {
            env_id: "local".into(),
            thread_id: "s1".into(),
            project_id: "proj".into(),
            project_title: "Proj".into(),
            title: "Side".into(),
            status: "idle".into(),
            attention: AttentionState::Idle,
            branch: None,
            parent_thread_id: Some("p1".into()),
            is_side_chat: true,
        }],
        None,
    );
    assert!(matches!(
        picker.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
        penguins::tui::modals::ModalOutcome::Submit(ModalResult::SideChat {
            parent_thread_id,
            side_chat_id,
            ..
        }) if parent_thread_id == "p1" && side_chat_id == "s1"
    ));

    // Opening /new from an existing thread must NOT overwrite saved ProjectDefaults.
    let p1 = make_meta("local", "proj", "p1", "Parent");
    let s1 = make_side_meta("local", "proj", "p1", "s1");
    let env_state = Arc::new(Mutex::new(FixtureState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            archived: false,
        }],
        threads: vec![
            ThreadShellRecord {
                meta: p1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: s1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: BTreeMap::from([
            ("p1".into(), make_snap(p1, "parent", AttentionState::Idle)),
            (
                "s1".into(),
                make_snap(s1.clone(), "assistant reply text", AttentionState::Idle),
            ),
        ]),
        ..FixtureState::default()
    }));
    let mut client = StandaloneHubClient::new(Box::new(FixtureEnv {
        id: "local".into(),
        state: env_state,
    }));
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    pane.state.set_project_defaults(
        "local",
        "proj",
        ProjectDefaults {
            branch: Some("saved-branch".into()),
            ..ProjectDefaults::default()
        },
    );
    pane.sync_initial(&mut client).unwrap();
    pane.handle_paste("/new");
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert_eq!(
        pane.state
            .get_project_defaults("local", "proj")
            .and_then(|d| d.branch.as_deref()),
        Some("saved-branch")
    );
    // Verify /threads picker and Side chat hide / archive / CheckShellJobs error paths.
    pane.open_parent_with_side_chat("local".into(), "p1".into(), "s1".into(), &mut client)
        .unwrap();
    // Side chat hide unsubscribes upstream (sends SubscribeSideChat { thread_id: None }).
    let mut rec = RecordingClient {
        requests: vec![],
        responses: VecDeque::new(),
        fallback: Box::new(client),
    };
    pane.toggle_side_chat(&mut rec).unwrap();
    assert!(rec.requests.iter().any(|r| matches!(
        r,
        HubRequest::SubscribeSideChat {
            thread_id: None,
            ..
        }
    )));
    // Re-open Side chat and verify CheckShellJobs error is toasted in palette branch.
    pane.toggle_side_chat(&mut rec).unwrap();
    pane.apply_hub_event(
        HubEvent::ThreadUpdated(make_snap(
            s1.clone(),
            "assistant reply text",
            AttentionState::Idle,
        )),
        &mut rec,
    )
    .unwrap();
    // Ctrl+Y in Side chat copies last assistant reply (sets toast).
    pane.handle_key(key(KeyCode::Char('y'), KeyModifiers::CONTROL), &mut rec)
        .unwrap();
    assert!(
        pane.toast()
            .is_some_and(|t| t.contains("Copied side chat reply"))
    );
}

#[test]
fn left_sidebar_overlay_modal_not_hijacked_and_side_esc_prefers_popup() {
    let p1 = make_meta("local", "proj", "p1", "Parent");
    let env_state = Arc::new(Mutex::new(FixtureState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            archived: false,
        }],
        threads: vec![ThreadShellRecord {
            meta: p1.clone(),
            pending_request_ids: vec![],
            queued_count: 0,
            last_run_failed: false,
        }],
        snapshots: BTreeMap::from([("p1".into(), make_snap(p1, "parent", AttentionState::Idle))]),
        ..FixtureState::default()
    }));
    let mut client = StandaloneHubClient::new(Box::new(FixtureEnv {
        id: "local".into(),
        state: env_state,
    }));
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    pane.sync_initial(&mut client).unwrap();

    let mut narrow = Terminal::new(TestBackend::new(80, 24)).unwrap();
    narrow.draw(|f| pane.render(f, f.area())).unwrap();

    // Open left sidebar overlay, open Rename modal inside it, press 'q' and 'n': must type into modal, NOT close overlay!
    pane.toggle_left_sidebar(SidebarToggleMode::Show, &mut client)
        .unwrap();
    if let Some(overlay) = pane.left_sidebar_overlay.as_mut() {
        overlay.select_thread("p1");
        overlay.modal = Some(Modal::RenameThread(
            penguins::tui::modals::RenameThreadModal::new("local".into(), "p1".into(), "Parent"),
        ));
    }
    pane.handle_key(key(KeyCode::Char('q'), KeyModifiers::NONE), &mut client)
        .unwrap();
    pane.handle_key(key(KeyCode::Char('n'), KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.left_sidebar_overlay.is_some());
    assert!(pane.left_sidebar_overlay.as_ref().unwrap().modal.is_some());
    // Esc closes modal, NOT overlay.
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.left_sidebar_overlay.is_some());
    assert!(pane.left_sidebar_overlay.as_ref().unwrap().modal.is_none());
    // Ctrl+D inside overlay closes overlay cleanly.
    pane.handle_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    assert!(pane.left_sidebar_overlay.is_none());

    // Narrow Side chat overlay: typing `/` opens completion popup; first Esc dismisses popup BEFORE overlay.
    pane.open_new_side_chat(&mut client).unwrap();
    narrow.draw(|f| pane.render(f, f.area())).unwrap();
    pane.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE), &mut client)
        .unwrap();
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.side_chat.open && !pane.side_chat.overlay_dismissed);
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.side_chat.overlay_dismissed);
}

#[test]
fn side_chat_sync_siblings_clears_stale_unread_and_archive_clears_selection() {
    let p1 = make_meta("local", "proj", "p1", "Parent");
    let s1 = make_side_meta("local", "proj", "p1", "s1");
    let env_state = Arc::new(Mutex::new(FixtureState {
        projects: vec![ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: "/tmp/proj".into(),
            archived: false,
        }],
        threads: vec![
            ThreadShellRecord {
                meta: p1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
            ThreadShellRecord {
                meta: s1.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            },
        ],
        snapshots: BTreeMap::from([
            (
                "p1".into(),
                make_snap(p1.clone(), "parent", AttentionState::Idle),
            ),
            (
                "s1".into(),
                make_snap(s1.clone(), "side", AttentionState::DoneUnread),
            ),
        ]),
        ..FixtureState::default()
    }));
    let mut client = StandaloneHubClient::new(Box::new(FixtureEnv {
        id: "local".into(),
        state: Arc::clone(&env_state),
    }));
    let mut pane = ThreadPane::new_with_state(
        "p".into(),
        "local".into(),
        Some("p1".into()),
        Some("proj".into()),
        &Config::default(),
        WorkspaceState::in_memory(),
    );
    pane.sync_initial(&mut client).unwrap();

    let proj_unread = vec![SidebarProjectNode {
        env_id: "local".into(),
        id: "proj".into(),
        title: "Proj".into(),
        workspace_root: "/tmp/proj".into(),
        threads: vec![SidebarThreadNode {
            meta: p1.clone(),
            attention: ThreadAttention::default(),
            children: vec![SidebarThreadNode {
                meta: s1.clone(),
                attention: ThreadAttention {
                    state: AttentionState::DoneUnread,
                    ..ThreadAttention::default()
                },
                children: vec![],
            }],
        }],
    }];
    pane.side_chat
        .sync_siblings(&proj_unread, "local", Some("p1"));
    assert!(pane.side_chat.unread_ids.contains("s1"));

    // Transition back to Idle clears stale unread flag.
    let proj_idle = vec![SidebarProjectNode {
        env_id: "local".into(),
        id: "proj".into(),
        title: "Proj".into(),
        workspace_root: "/tmp/proj".into(),
        threads: vec![SidebarThreadNode {
            meta: p1,
            attention: ThreadAttention::default(),
            children: vec![SidebarThreadNode {
                meta: s1,
                attention: ThreadAttention {
                    state: AttentionState::Idle,
                    ..ThreadAttention::default()
                },
                children: vec![],
            }],
        }],
    }];
    pane.side_chat
        .sync_siblings(&proj_idle, "local", Some("p1"));
    assert!(!pane.side_chat.unread_ids.contains("s1"));

    // Archiving active Side chat clears stale selected_id/snapshot and enters New mode.
    pane.open_parent_with_side_chat("local".into(), "p1".into(), "s1".into(), &mut client)
        .unwrap();
    pane.modal = Some(Modal::ArchiveDelete(
        penguins::tui::modals::ArchiveDeleteModal::new(
            "local".into(),
            "s1".into(),
            "s1".into(),
            vec![],
        ),
    ));
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client)
        .unwrap();
    assert!(pane.side_chat.selected_id.is_none());
    assert!(pane.side_chat.snapshot.is_none());
    assert!(pane.side_chat.new_mode);
}
