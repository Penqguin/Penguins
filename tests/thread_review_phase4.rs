//! Phase 4 release regression tests covering both standalone (`ThreadPane` + `StandaloneHubClient`)
//! and tmux (`ReviewPane` + `HubServer` + `UnixSocketHubClient`) routing using isolated local
//! repositories and mock Environments (zero live user sends, zero Git mutations by Penguins).

mod review_support;
#[path = "thread_review_phase4/support.rs"]
mod support;

use penguins::config::Config;
use penguins::hub::client::UnixSocketHubClient;
use penguins::hub::server::HubServer;
use penguins::protocol::*;
use penguins::review::{BaselineSource, ReviewScope, load_thread_review_at};
use penguins::state::WorkspaceState;
use penguins::tui::review::{ReviewAction, ReviewFocus, ReviewPane};
use penguins::tui::standalone::StandaloneHubClient;
use penguins::tui::thread_pane::ThreadPane;
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use review_support::key;
use std::fs;
use std::sync::Arc;
use std::time::Duration;
use support::*;

#[test]
fn switch_threads_with_preview_open_delivers_only_to_origin() {
    let repo_a = TempDirGuard::new("origin-a");
    let repo_b = TempDirGuard::new("dest-b");
    let store = TempDirGuard::new("origin-store");
    init_repo(repo_a.path(), "fn alpha() {}\n");
    init_repo(repo_b.path(), "fn beta() {}\n");
    fs::write(
        repo_a.path().join("app.rs"),
        "fn alpha() {\n    let x = 1;\n}\n",
    )
    .unwrap();
    fs::write(
        repo_b.path().join("app.rs"),
        "fn beta() {\n    let y = 2;\n}\n",
    )
    .unwrap();

    let (env, env_state) = Phase4Env::new(repo_a.path(), Some(repo_b.path()));
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut ws = new_ws(store.path());
    ws.open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    let snap_a_id = ws.active_session().unwrap().snapshot.snapshot_id.clone();

    add_comment_on_first_added_line(&mut ws, &mut client, "Guard alpha value");
    let _ = ws.handle_key(key(KeyCode::Char('R'), KeyModifiers::SHIFT), &mut client);
    assert!(ws.review_preview.is_some());

    // Switch focus / follow Thread B while Thread A's preview stays open.
    ws.follow_thread("local", "t-b", &mut client);
    assert_eq!(ws.origin.as_ref().unwrap().thread_id, "t-b");
    let preview = ws.review_preview.as_ref().unwrap();
    assert_eq!(preview.thread_id, "t-a");
    assert_eq!(preview.snapshot_id, snap_a_id);
    assert!(preview.focus_changed_notice.is_some());

    let screen = render_ws(&mut ws, 110, 32);
    assert!(screen.contains("Thread Alpha (t-a)"), "screen:\n{screen}");
    assert!(screen.contains("Focus moved to t-b"), "screen:\n{screen}");

    // Submit preview: must send strictly to Thread A and keep Thread B session untouched.
    let action = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert_eq!(action, ReviewAction::None);
    assert!(ws.review_preview.is_none());
    assert!(ws.sessions.contains_key(&("local".into(), "t-b".into())));
    assert!(!ws.sessions.contains_key(&("local".into(), "t-a".into())));

    let s = env_state.lock().unwrap();
    assert_eq!(s.sends.len(), 1);
    assert_eq!(s.sends[0].thread_id, "t-a");
    assert!(
        s.sends[0]
            .text
            .contains("Request changes — Thread: Thread Alpha (t-a)")
    );
    assert!(s.sends[0].text.contains("app.rs"));
    assert!(s.sends[0].text.contains("Guard alpha value"));
}

#[test]
fn edit_after_capture_advances_baseline_only_to_inspected_snapshot_and_commit_unchanged_is_empty() {
    let repo = TempDirGuard::new("frozen-snap");
    let store = TempDirGuard::new("frozen-store");
    init_repo(repo.path(), "line1\nline2\n");
    fs::write(repo.path().join("app.rs"), "line1\nline2_v1\n").unwrap();
    let head_before = git(repo.path(), &["rev-parse", "HEAD"]);

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut ws = new_ws(store.path());
    ws.open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    let snap_v1 = ws.active_session().unwrap().snapshot.clone();
    let worktree = snap_v1.checkout.worktree.clone();
    assert_eq!(
        snap_v1.comparison.baseline_source,
        BaselineSource::UncommittedFallback
    );
    assert!(snap_v1.comparison.is_full_review_eligible);

    // Edit file on disk AFTER capture (v2 should NOT be included in baseline).
    fs::write(repo.path().join("app.rs"), "line1\nline2_v2\n").unwrap();
    let notice = ws.check_newer_changes_sync();
    assert!(notice.is_some());

    // Finish with RequestChanges on the frozen v1 snapshot (queued acceptance!).
    env_state
        .lock()
        .unwrap()
        .behaviors
        .push_back(SendBehavior::Accept { queued: true });
    let _ = ws.handle_key(key(KeyCode::Char('R'), KeyModifiers::SHIFT), &mut client);
    let screen = render_ws(&mut ws, 110, 32);
    assert!(screen.contains("Newer edits detected"), "screen:\n{screen}");
    let action = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert_eq!(action, ReviewAction::Return { close_pane: true });

    let loaded = load_thread_review_at(store.path(), "local", "proj-a", "t-a", &worktree)
        .unwrap()
        .unwrap();
    assert_eq!(
        loaded
            .record
            .reviewed_baseline
            .as_ref()
            .unwrap()
            .snapshot_id,
        snap_v1.snapshot_id
    );
    assert_eq!(git(repo.path(), &["rev-parse", "HEAD"]), head_before);

    // Reopen Auto review: must show the post-v1 delta (v2), NOT an empty diff!
    let mut ws2 = new_ws(store.path());
    ws2.open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    let delta_snap = ws2.active_session().unwrap().snapshot.clone();
    assert_eq!(
        delta_snap.comparison.baseline_source,
        BaselineSource::ReviewedSnapshot
    );
    assert_eq!(delta_snap.files.len(), 1);
    let delta_text = delta_snap.files[0]
        .hunks
        .iter()
        .flat_map(|h| h.lines.iter().map(|l| l.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(delta_text.contains("line2_v2"), "delta:\n{delta_text}");

    // Now test committing exact unchanged reviewed content -> subsequent comparison is empty.
    fs::write(repo.path().join("app.rs"), "line1\nline2_v1\n").unwrap();
    commit_all(repo.path(), "commit exact reviewed v1");
    let mut ws3 = new_ws(store.path());
    ws3.open_for("local", "t-a", Some(ReviewScope::Auto), None, &mut client)
        .unwrap();
    assert!(
        ws3.active_session().unwrap().snapshot.files.is_empty(),
        "committing unchanged reviewed content must produce empty comparison"
    );
}

#[test]
fn stale_comments_excluded_preserved_reattached_discarded_and_explicit_original_context_send() {
    let repo = TempDirGuard::new("stale");
    let store = TempDirGuard::new("stale-store");
    init_repo(repo.path(), "a\nb\nc\n");
    fs::write(repo.path().join("app.rs"), "a\nunique_block\nc\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut ws = new_ws(store.path());
    ws.open_for("local", "t-a", None, None, &mut client)
        .unwrap();

    // Add valid comment on the `unique_block` line, then duplicate block to make it stale on refresh.
    {
        let sess = ws.active_session_mut().unwrap();
        sess.focus = ReviewFocus::Diff;
        let target = sess
            .rows
            .iter()
            .position(|r| r.text.contains("unique_block"))
            .expect("expected unique_block row");
        sess.diff_cursor = target;
    }
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    assert!(ws.comment_editor.is_some());
    type_text(&mut ws, &mut client, "Keep this block clean");
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    assert!(ws.comment_editor.is_none());
    fs::write(
        repo.path().join("app.rs"),
        "a\nunique_block\nunique_block\nc\n",
    )
    .unwrap();
    let _ = ws.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client);
    assert!(ws.active_session().unwrap().comments[0].stale);
    let stale_id = ws.active_session().unwrap().comments[0].id.clone();

    // Add a second fresh comment on the file header.
    ws.active_session_mut().unwrap().focus = ReviewFocus::Navigator;
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    type_text(&mut ws, &mut client, "Fresh file note");
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);

    // Batch SendFeedback excludes stale comment by default, sends valid comment, keeps review open.
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    let p = ws.review_preview.as_ref().unwrap();
    assert!(!p.included_ids.contains(&stale_id));
    assert_eq!(p.included_ids.len(), 1);
    let text = p.message_text();
    assert!(text.contains("Fresh file note"));
    assert!(!text.contains("Keep this block clean"));
    let action = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert_eq!(action, ReviewAction::None);
    assert!(ws.active_session().is_some());
    assert!(ws.active_session().unwrap().reviewed_baseline.is_none());
    assert_eq!(ws.active_session().unwrap().comments.len(), 1);
    assert!(ws.active_session().unwrap().comments[0].stale);

    // Reopen SendFeedback preview and explicitly opt in to original-context send for stale comment.
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut client);
    let opted_text = ws.review_preview.as_ref().unwrap().message_text();
    assert!(opted_text.contains("STALE — original context"));
    assert!(opted_text.contains("Keep this block clean"));
    assert!(opted_text.contains("unique_block"));
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);

    // Test reattach stale comment via `a` on inline stale comment row.
    let sess = ws.active_session_mut().unwrap();
    sess.focus = ReviewFocus::Diff;
    let stale_row = sess
        .rows
        .iter()
        .position(|r| matches!(r.kind, penguins::tui::review::DiffRowKind::InlineComment { ref comment_id } if comment_id == &stale_id))
        .unwrap();
    sess.diff_cursor = stale_row;
    let _ = ws.handle_key(key(KeyCode::Char('a'), KeyModifiers::NONE), &mut client);
    assert!(ws.reattach_target.is_some());
    let file_hdr = ws.active_session().unwrap().file_header_row(0).unwrap();
    ws.active_session_mut().unwrap().diff_cursor = file_hdr;
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    assert!(ws.reattach_target.is_none());
    assert!(!ws.active_session().unwrap().comments[0].stale);

    // Test immediate single-comment send (`Alt+S` in editor) and discard (`D`).
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    type_text(&mut ws, &mut client, " updated");
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::ALT), &mut client);
    assert!(
        ws.review_preview
            .as_ref()
            .unwrap()
            .immediate_comment_id
            .is_some()
    );
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert!(ws.active_session().unwrap().comments.is_empty());

    assert_eq!(env_state.lock().unwrap().sends.len(), 2);
}

#[test]
fn rejection_keeps_review_open_and_comments_editable_with_composer_draft_preserved() {
    let repo = TempDirGuard::new("reject");
    let store = TempDirGuard::new("reject-store");
    let state_path = TempDirGuard::new("reject-ws").path().join("state.json");
    init_repo(repo.path(), "fn run() {}\n");
    fs::write(repo.path().join("app.rs"), "fn run() {\n    panic!();\n}\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));
    let state = WorkspaceState::for_path(&state_path);
    let mut pane = ThreadPane::new_with_state(
        "pane-1".into(),
        "local".into(),
        Some("t-a".into()),
        Some("proj-a".into()),
        &Config::default(),
        state,
    );
    pane.standalone_mode = true;
    pane.in_tmux = false;
    pane.review = new_ws(store.path());
    pane.sync_initial(&mut client).unwrap();

    // Populate a normal composer draft before opening review.
    for ch in "NORMAL COMPOSER DRAFT".chars() {
        pane.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), &mut client)
            .unwrap();
    }
    assert_eq!(pane.composer.text(), "NORMAL COMPOSER DRAFT");

    // Open review via `/review`, add comment, simulate authoritative rejection.
    pane.open_review_entrypoint(None, None, &mut client)
        .unwrap();
    add_comment_on_first_added_line(&mut pane.review, &mut client, "Avoid panic");
    env_state
        .lock()
        .unwrap()
        .behaviors
        .push_back(SendBehavior::Reject("provider rate limited".into()));
    pane.handle_key(key(KeyCode::Char('R'), KeyModifiers::SHIFT), &mut client)
        .unwrap();
    pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client)
        .unwrap();

    // Rejection leaves review open, preview open and editable, comments intact, draft untouched!
    assert!(pane.review.is_open());
    assert!(pane.review.review_preview.is_some());
    assert_eq!(
        pane.review
            .review_preview
            .as_ref()
            .unwrap()
            .error
            .as_deref(),
        Some("provider rate limited")
    );
    assert_eq!(pane.review.active_session().unwrap().comments.len(), 1);
    assert_eq!(pane.composer.text(), "NORMAL COMPOSER DRAFT");

    // Edit preview message and retry -> succeeds!
    pane.handle_key(key(KeyCode::Char('!'), KeyModifiers::NONE), &mut client)
        .unwrap();
    pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client)
        .unwrap();
    assert!(!pane.review.is_open());
    assert_eq!(pane.composer.text(), "NORMAL COMPOSER DRAFT");
    assert_eq!(env_state.lock().unwrap().sends.len(), 2);
}

#[test]
fn lost_ack_persists_no_auto_resend_and_reconciles_on_restart_via_hub_tmux_pane() {
    let repo = TempDirGuard::new("tmux-lost");
    let store = TempDirGuard::new("tmux-store");
    let sock_dir = TempDirGuard::new("tmux-sock");
    let sock = sock_dir.path().join("hub.sock");
    init_repo(repo.path(), "pub fn work() {}\n");
    fs::write(
        repo.path().join("app.rs"),
        "pub fn work() {\n    todo!();\n}\n",
    )
    .unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let server = Arc::new(HubServer::new(&sock, vec![Box::new(env)]).with_state_path(None));
    let hub_thread = {
        let s = Arc::clone(&server);
        std::thread::spawn(move || s.run())
    };
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut hub_client = UnixSocketHubClient::connect(&sock).unwrap();

    let mut pane = ReviewPane::new("review-1".into(), &Config::default())
        .with_store_dir(Some(store.path().to_path_buf()));
    pane.sync_initial("local", Some("t-a"), None, &mut hub_client)
        .unwrap();
    let snap_id = pane
        .workspace
        .active_session()
        .unwrap()
        .snapshot
        .snapshot_id
        .clone();
    let worktree = pane
        .workspace
        .active_session()
        .unwrap()
        .snapshot
        .checkout
        .worktree
        .clone();

    add_comment_on_first_added_line(&mut pane.workspace, &mut hub_client, "Implement todo");
    env_state
        .lock()
        .unwrap()
        .behaviors
        .push_back(SendBehavior::Unconfirmed {
            persisted_on_server: true,
            queued: true,
            reason: "connection reset after write".into(),
        });
    let _ = pane.workspace.handle_key(
        key(KeyCode::Char('R'), KeyModifiers::SHIFT),
        &mut hub_client,
    );
    let action = pane.workspace.handle_key(
        key(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &mut hub_client,
    );
    assert_eq!(action, ReviewAction::None);

    // Persisted pending delivery, server send count == 1 (ZERO automatic resend!).
    let persisted = load_thread_review_at(store.path(), "local", "proj-a", "t-a", &worktree)
        .unwrap()
        .unwrap();
    assert!(persisted.record.pending_delivery.is_some());
    assert_eq!(env_state.lock().unwrap().sends.len(), 1);
    let pending_msg_id = persisted
        .record
        .pending_delivery
        .as_ref()
        .unwrap()
        .client_message_id
        .clone();

    // Even attempting to open a new preview or refresh while pending is blocked without resend.
    let _ = pane
        .workspace
        .handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut hub_client);
    assert!(pane.workspace.review_preview.is_none());
    assert_eq!(env_state.lock().unwrap().sends.len(), 1);

    // Edit files on disk before restart — reconciliation must advance baseline ONLY to original snap_id.
    fs::write(
        repo.path().join("app.rs"),
        "pub fn work() {\n    // later edit\n}\n",
    )
    .unwrap();

    // Simulate full restart of ReviewPane against the same Hub and store_dir!
    drop(pane);
    drop(hub_client);
    let mut hub_client2 = UnixSocketHubClient::connect(&sock).unwrap();
    let mut pane2 = ReviewPane::new("review-2".into(), &Config::default())
        .with_store_dir(Some(store.path().to_path_buf()));
    pane2
        .sync_initial("local", Some("t-a"), None, &mut hub_client2)
        .unwrap();

    // Auto-reconciled read-only on restart with ZERO extra sends!
    assert_eq!(env_state.lock().unwrap().sends.len(), 1);
    assert_eq!(
        env_state.lock().unwrap().sends[0].client_message_id,
        pending_msg_id
    );
    let after = load_thread_review_at(store.path(), "local", "proj-a", "t-a", &worktree)
        .unwrap()
        .unwrap();
    assert!(after.record.pending_delivery.is_none());
    assert_eq!(
        after.record.reviewed_baseline.as_ref().unwrap().snapshot_id,
        snap_id
    );
    let _ = hub_client2.request(HubRequest::Shutdown);
    let _ = hub_thread.join();
    drop(server);
}

#[test]
fn mark_reviewed_sends_nothing_warns_preserves_comments_and_narrow_scope_keeps_baseline() {
    let repo = TempDirGuard::new("mark-rev");
    let store = TempDirGuard::new("mark-store");
    init_repo(repo.path(), "let a = 1;\n");
    fs::write(repo.path().join("app.rs"), "let a = 2;\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));

    // 1. Explicit narrow scope (`Uncommitted`) Mark reviewed: sends nothing, baseline stays None.
    let mut ws_narrow = new_ws(store.path());
    ws_narrow
        .open_for(
            "local",
            "t-a",
            Some(ReviewScope::Uncommitted),
            None,
            &mut client,
        )
        .unwrap();
    let worktree = ws_narrow
        .active_session()
        .unwrap()
        .snapshot
        .checkout
        .worktree
        .clone();
    add_comment_on_first_added_line(&mut ws_narrow, &mut client, "Narrow note");
    let _ = ws_narrow.handle_key(key(KeyCode::Char('M'), KeyModifiers::SHIFT), &mut client);
    let screen = render_ws(&mut ws_narrow, 110, 32);
    assert!(screen.contains("sends nothing"), "screen:\n{screen}");
    assert!(screen.contains("still unviewed"), "screen:\n{screen}");
    assert!(screen.contains("will be preserved"), "screen:\n{screen}");
    assert!(screen.contains("Narrow scope"), "screen:\n{screen}");
    let act = ws_narrow.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    assert_eq!(act, ReviewAction::Return { close_pane: true });

    let rec_narrow = load_thread_review_at(store.path(), "local", "proj-a", "t-a", &worktree)
        .unwrap()
        .unwrap();
    assert!(rec_narrow.record.reviewed_baseline.is_none());
    assert_eq!(rec_narrow.record.narrow_completions.len(), 1);
    assert_eq!(rec_narrow.record.comments.len(), 1);
    assert_eq!(env_state.lock().unwrap().sends.len(), 0);

    // 2. Auto full-review fallback Mark reviewed: sends nothing, preserves comment, advances baseline!
    let mut ws_full = new_ws(store.path());
    ws_full
        .open_for("local", "t-a", Some(ReviewScope::Auto), None, &mut client)
        .unwrap();
    let full_snap_id = ws_full
        .active_session()
        .unwrap()
        .snapshot
        .snapshot_id
        .clone();
    let _ = ws_full.handle_key(key(KeyCode::Char('M'), KeyModifiers::SHIFT), &mut client);
    let act = ws_full.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    assert_eq!(act, ReviewAction::Return { close_pane: true });

    let rec_full = load_thread_review_at(store.path(), "local", "proj-a", "t-a", &worktree)
        .unwrap()
        .unwrap();
    assert_eq!(
        rec_full
            .record
            .reviewed_baseline
            .as_ref()
            .unwrap()
            .snapshot_id,
        full_snap_id
    );
    assert_eq!(rec_full.record.comments.len(), 1);
    assert_eq!(env_state.lock().unwrap().sends.len(), 0);
}

#[test]
fn alt_d_dismiss_checks_reconcile_first_before_cancelling_pending() {
    let repo = TempDirGuard::new("alt-d");
    let store = TempDirGuard::new("alt-d-store");
    init_repo(repo.path(), "x = 1\n");
    fs::write(repo.path().join("app.rs"), "x = 2\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut ws = new_ws(store.path());
    ws.open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    let snap_id = ws.active_session().unwrap().snapshot.snapshot_id.clone();
    let worktree = ws
        .active_session()
        .unwrap()
        .snapshot
        .checkout
        .worktree
        .clone();

    // Case 1: unconfirmed where reconciliation stays Unconfirmed -> Alt+D preserves pending!
    env_state
        .lock()
        .unwrap()
        .behaviors
        .push_back(SendBehavior::Unconfirmed {
            persisted_on_server: false,
            queued: false,
            reason: "lost before write".into(),
        });
    let _ = ws.handle_key(key(KeyCode::Char('R'), KeyModifiers::SHIFT), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert!(ws.active_session().unwrap().pending_delivery.is_some());
    let act = ws.handle_key(key(KeyCode::Char('d'), KeyModifiers::ALT), &mut client);
    assert_eq!(act, ReviewAction::None);
    assert!(ws.active_session().unwrap().pending_delivery.is_some());
    let still_pending = load_thread_review_at(store.path(), "local", "proj-a", "t-a", &worktree)
        .unwrap()
        .unwrap();
    assert!(still_pending.record.pending_delivery.is_some());

    // Case 2: server DID accept -> Alt+D reconciles FIRST and confirms without resending!
    env_state
        .lock()
        .unwrap()
        .snapshots
        .get_mut("t-a")
        .unwrap()
        .messages
        .push(TranscriptMessage {
            id: still_pending
                .record
                .pending_delivery
                .as_ref()
                .unwrap()
                .client_message_id
                .clone(),
            role: "user".into(),
            text: "accepted later".into(),
            run_id: Some("run-late".into()),
            streaming: false,
        });
    let act = ws.handle_key(key(KeyCode::Char('d'), KeyModifiers::ALT), &mut client);
    assert_eq!(act, ReviewAction::Return { close_pane: true });
    let rec = load_thread_review_at(store.path(), "local", "proj-a", "t-a", &worktree)
        .unwrap()
        .unwrap();
    assert!(rec.record.pending_delivery.is_none());
    assert_eq!(
        rec.record.reviewed_baseline.as_ref().unwrap().snapshot_id,
        snap_id
    );
    assert_eq!(env_state.lock().unwrap().sends.len(), 1);
}

#[test]
fn range_comment_grouped_by_path_discard_and_tmux_follow_event_keep_preview_bound() {
    let repo_a = TempDirGuard::new("tmux-range-a");
    let repo_b = TempDirGuard::new("tmux-range-b");
    let store = TempDirGuard::new("tmux-range-store");
    let sock_dir = TempDirGuard::new("tmux-range-sock");
    let sock = sock_dir.path().join("hub.sock");
    init_repo(repo_a.path(), "fn one() {}\nfn two() {}\n");
    init_repo(repo_b.path(), "fn other() {}\n");
    fs::write(
        repo_a.path().join("app.rs"),
        "fn one() {\n    let a = 1;\n    let b = 2;\n}\nfn two() {}\n",
    )
    .unwrap();
    fs::write(repo_a.path().join("z_extra.rs"), "pub const K: i32 = 1;\n").unwrap();
    fs::write(
        repo_b.path().join("app.rs"),
        "fn other() {\n    let c = 3;\n}\n",
    )
    .unwrap();

    let (env, env_state) = Phase4Env::new(repo_a.path(), Some(repo_b.path()));
    let server = Arc::new(HubServer::new(&sock, vec![Box::new(env)]).with_state_path(None));
    let hub_thread = {
        let s = Arc::clone(&server);
        std::thread::spawn(move || s.run())
    };
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut hub_client = UnixSocketHubClient::connect(&sock).unwrap();

    let mut pane = ReviewPane::new("review-1".into(), &Config::default())
        .with_store_dir(Some(store.path().to_path_buf()));
    pane.sync_initial("local", Some("t-a"), None, &mut hub_client)
        .unwrap();

    // Add a range comment (`v` + `j` + `c`) in app.rs.
    let app_idx = pane
        .workspace
        .active_session()
        .unwrap()
        .snapshot
        .files
        .iter()
        .position(|f| f.path == "app.rs")
        .unwrap();
    let app_added = pane
        .workspace
        .active_session()
        .unwrap()
        .rows
        .iter()
        .position(|r| r.file_idx == app_idx && r.text.contains("let a = 1"))
        .unwrap();
    {
        let sess = pane.workspace.active_session_mut().unwrap();
        sess.focus = ReviewFocus::Diff;
        sess.diff_cursor = app_added;
    }
    let _ = pane
        .workspace
        .handle_key(key(KeyCode::Char('v'), KeyModifiers::NONE), &mut hub_client);
    let _ = pane
        .workspace
        .handle_key(key(KeyCode::Char('j'), KeyModifiers::NONE), &mut hub_client);
    let _ = pane
        .workspace
        .handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut hub_client);
    type_text(&mut pane.workspace, &mut hub_client, "Combine bindings");
    let _ = pane
        .workspace
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut hub_client);

    // Add a second comment in z_extra.rs (file-level) and a third disposable comment.
    let extra_idx = pane
        .workspace
        .active_session()
        .unwrap()
        .snapshot
        .files
        .iter()
        .position(|f| f.path == "z_extra.rs")
        .unwrap();
    {
        let sess = pane.workspace.active_session_mut().unwrap();
        sess.focus = ReviewFocus::Navigator;
        sess.selected_file_idx = extra_idx;
    }
    let _ = pane
        .workspace
        .handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut hub_client);
    type_text(&mut pane.workspace, &mut hub_client, "Document constant");
    let _ = pane
        .workspace
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut hub_client);

    // Verify discard (`D`) on an inline comment row removes it cleanly.
    let extra_hdr = pane
        .workspace
        .active_session()
        .unwrap()
        .file_header_row(extra_idx)
        .unwrap();
    {
        let sess = pane.workspace.active_session_mut().unwrap();
        sess.focus = ReviewFocus::Diff;
        sess.diff_cursor = extra_hdr;
    }
    let _ = pane
        .workspace
        .handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut hub_client);
    type_text(&mut pane.workspace, &mut hub_client, " temp");
    let _ = pane
        .workspace
        .handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut hub_client);
    assert_eq!(pane.workspace.active_session().unwrap().comments.len(), 2);
    let inline_row = pane
        .workspace
        .active_session()
        .unwrap()
        .rows
        .iter()
        .position(|r| r.text.contains("Document constant temp"))
        .unwrap();
    pane.workspace.active_session_mut().unwrap().diff_cursor = inline_row;
    let _ = pane.workspace.handle_key(
        key(KeyCode::Char('D'), KeyModifiers::SHIFT),
        &mut hub_client,
    );
    assert_eq!(pane.workspace.active_session().unwrap().comments.len(), 1);

    // Re-open preview and deliver while HubEvent::FollowReviewTarget switches to Thread Beta.
    let _ = pane
        .workspace
        .handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut hub_client);
    pane.apply_hub_event(
        HubEvent::FollowReviewTarget {
            env_id: "local".into(),
            thread_id: "t-b".into(),
        },
        &mut hub_client,
    );
    let msg = pane
        .workspace
        .review_preview
        .as_ref()
        .unwrap()
        .message_text();
    assert!(msg.contains("app.rs"), "msg:\n{msg}");
    assert!(msg.contains("L2-3"), "msg:\n{msg}");
    assert!(msg.contains("Combine bindings"), "msg:\n{msg}");

    let _ = pane.workspace.handle_key(
        key(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &mut hub_client,
    );
    let s = env_state.lock().unwrap();
    assert_eq!(s.sends.len(), 1);
    assert_eq!(s.sends[0].thread_id, "t-a");
    drop(s);

    let _ = hub_client.request(HubRequest::Shutdown);
    let _ = hub_thread.join();
    drop(server);
}
