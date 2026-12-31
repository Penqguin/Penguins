//! Phase 4 delivery safety regressions covering Alt+D reconciliation uncertainty, two-pane
//! duplicate dispatch prevention under the store lock, passive cross-Thread acknowledgement
//! isolation, and post-confirmation persistence failure recovery.

mod review_support;
#[path = "thread_review_phase4/support.rs"]
mod support;

use penguins::protocol::*;
use penguins::review::{
    PendingReviewDelivery, PersistedReviewUiState, ReviewActionKind, ReviewMergeBase,
    begin_pending_delivery_versioned_at, load_thread_review_at, save_review_progress_at,
    thread_review_storage_key,
};
use penguins::tui::review::{ReviewAction, ReviewFocus};
use penguins::tui::standalone::StandaloneHubClient;
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use review_support::key;
use std::collections::VecDeque;
use std::fs;
use support::*;

struct ScriptedHubClient {
    inner: StandaloneHubClient,
    reconcile_replies: VecDeque<Result<HubResponse, String>>,
    send_replies: VecDeque<Result<HubResponse, String>>,
    sent_requests: Vec<HubRequest>,
}

impl ScriptedHubClient {
    fn new(inner: StandaloneHubClient) -> Self {
        Self {
            inner,
            reconcile_replies: VecDeque::new(),
            send_replies: VecDeque::new(),
            sent_requests: Vec::new(),
        }
    }
}

impl HubClient for ScriptedHubClient {
    fn request(&mut self, request: HubRequest) -> Result<HubResponse, String> {
        match &request {
            HubRequest::ReconcileSend { .. } => {
                if let Some(reply) = self.reconcile_replies.pop_front() {
                    return reply;
                }
            }
            HubRequest::ThreadCommand(ThreadCommand::SendMessage { .. }) => {
                self.sent_requests.push(request.clone());
                if let Some(reply) = self.send_replies.pop_front() {
                    return reply;
                }
            }
            _ => {}
        }
        self.inner.request(request)
    }

    fn poll_event(&mut self, timeout: std::time::Duration) -> Result<Option<HubEvent>, String> {
        self.inner.poll_event(timeout)
    }
}

struct RenameDuringSendClient {
    inner: StandaloneHubClient,
    src: std::path::PathBuf,
    dst: std::path::PathBuf,
    armed: bool,
}

impl HubClient for RenameDuringSendClient {
    fn request(&mut self, request: HubRequest) -> Result<HubResponse, String> {
        let reply = self.inner.request(request.clone());
        if self.armed
            && matches!(
                request,
                HubRequest::ThreadCommand(ThreadCommand::SendMessage { .. })
            )
        {
            self.armed = false;
            fs::rename(&self.src, &self.dst).unwrap();
        }
        reply
    }

    fn poll_event(&mut self, timeout: std::time::Duration) -> Result<Option<HubEvent>, String> {
        self.inner.poll_event(timeout)
    }
}

fn send_unconfirmed(env_id: &str, thread_id: &str, cmid: &str, reason: &str) -> HubResponse {
    HubResponse::SendOutcome(SendDispatchResult::Unconfirmed {
        env_id: env_id.into(),
        thread_id: thread_id.into(),
        client_message_id: cmid.into(),
        text: "msg".into(),
        reason: reason.into(),
    })
}

#[test]
fn alt_d_preserves_pending_on_uncertain_or_outage_and_cancels_only_on_proven_negative() {
    let repo = TempDirGuard::new("alt-d-uncertain");
    let store = TempDirGuard::new("alt-d-uncertain-store");
    init_repo(repo.path(), "fn a() {}\n");
    fs::write(repo.path().join("app.rs"), "fn a() { 1 }\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = ScriptedHubClient::new(StandaloneHubClient::new(Box::new(env)));
    let mut ws = new_ws(store.path());
    ws.open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    let worktree = ws
        .active_session()
        .unwrap()
        .snapshot
        .checkout
        .worktree
        .clone();
    add_comment_on_first_added_line(&mut ws, &mut client, "Keep editable comment");

    env_state
        .lock()
        .unwrap()
        .behaviors
        .push_back(SendBehavior::Unconfirmed {
            persisted_on_server: false,
            queued: false,
            reason: "socket reset".into(),
        });
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    let pending_id = ws
        .active_session()
        .unwrap()
        .pending_delivery
        .as_ref()
        .unwrap()
        .client_message_id
        .clone();

    // 1. Unconfirmed -> preserve pending.
    client.reconcile_replies.push_back(Ok(send_unconfirmed(
        "local",
        "t-a",
        &pending_id,
        "not visible yet",
    )));
    assert_eq!(ws.dismiss_active_pending(&mut client), ReviewAction::None);
    assert!(ws.active_session().unwrap().pending_delivery.is_some());
    assert!(ws.toast().unwrap_or_default().contains("uncertain"));

    // 2. Hub outage (Err) -> preserve pending.
    client
        .reconcile_replies
        .push_back(Err("hub unreachable".into()));
    assert_eq!(ws.dismiss_active_pending(&mut client), ReviewAction::None);
    assert!(ws.active_session().unwrap().pending_delivery.is_some());
    assert!(
        load_thread_review_at(store.path(), "local", "proj-a", "t-a", &worktree)
            .unwrap()
            .unwrap()
            .record
            .pending_delivery
            .is_some()
    );

    // 3. HubResponse::Error -> preserve pending.
    client
        .reconcile_replies
        .push_back(Ok(HubResponse::Error("env offline".into())));
    assert_eq!(ws.dismiss_active_pending(&mut client), ReviewAction::None);
    assert!(ws.active_session().unwrap().pending_delivery.is_some());

    // 4. Proven negative (PreWriteFailed) -> cancel pending, keep review & comment editable.
    client
        .reconcile_replies
        .push_back(Ok(HubResponse::SendOutcome(
            SendDispatchResult::PreWriteFailed {
                reason: "never dispatched".into(),
            },
        )));
    assert_eq!(ws.dismiss_active_pending(&mut client), ReviewAction::None);
    assert!(ws.active_session().unwrap().pending_delivery.is_none());
    assert_eq!(ws.active_session().unwrap().comments.len(), 1);
    assert!(
        load_thread_review_at(store.path(), "local", "proj-a", "t-a", &worktree)
            .unwrap()
            .unwrap()
            .record
            .pending_delivery
            .is_none()
    );

    // 5. Proven negative (Rejected) also cancels cleanly.
    env_state
        .lock()
        .unwrap()
        .behaviors
        .push_back(SendBehavior::Unconfirmed {
            persisted_on_server: false,
            queued: false,
            reason: "timeout".into(),
        });
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert!(ws.active_session().unwrap().pending_delivery.is_some());
    client
        .reconcile_replies
        .push_back(Ok(HubResponse::SendOutcome(SendDispatchResult::Rejected {
            reason: "authoritatively rejected".into(),
        })));
    assert_eq!(ws.dismiss_active_pending(&mut client), ReviewAction::None);
    assert!(ws.active_session().unwrap().pending_delivery.is_none());
    assert_eq!(env_state.lock().unwrap().sends.len(), 2);
}

#[test]
fn stale_identical_previews_in_two_panes_never_dispatch_twice_after_first_accepted() {
    let repo = TempDirGuard::new("two-panes");
    let store = TempDirGuard::new("two-panes-store");
    init_repo(repo.path(), "pub fn work() {}\n");
    fs::write(repo.path().join("app.rs"), "pub fn work() { 1 }\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));

    // Scenario A: SendFeedback with an included comment in two panes.
    let mut pane1 = new_ws(store.path());
    pane1
        .open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    add_comment_on_first_added_line(&mut pane1, &mut client, "Fix magic number");

    let mut pane2 = new_ws(store.path());
    pane2
        .open_for("local", "t-a", None, None, &mut client)
        .unwrap();

    let _ = pane1.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    let _ = pane2.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    assert!(pane1.review_preview.is_some() && pane2.review_preview.is_some());

    // First pane dispatches and is accepted + confirmed.
    let _ = pane1.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert_eq!(env_state.lock().unwrap().sends.len(), 1);
    assert!(pane1.review_preview.is_none());

    // Second pane submits stale identical preview -> rejected under store lock before dispatch!
    let _ = pane2.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert_eq!(env_state.lock().unwrap().sends.len(), 1);
    assert!(pane2.review_preview.is_some());
    assert!(
        pane2
            .review_preview
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("not sent")
    );

    // Scenario B: Comment-less SendFeedback in two panes + stale scroll flush in pane2!
    let mut p1 = new_ws(store.path());
    p1.open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    let mut p2 = new_ws(store.path());
    p2.open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    let _ = p1.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    let _ = p2.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);

    let _ = p1.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert_eq!(env_state.lock().unwrap().sends.len(), 2);

    // Simulate a stale scroll flush in pane2 bumping session merge_base revision before submit.
    {
        let sess = p2.active_session_mut().unwrap();
        sess.diff_scroll = 1;
        sess.ui_dirty = true;
    }
    p2.flush_persistence().unwrap();

    let _ = p2.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert_eq!(env_state.lock().unwrap().sends.len(), 2);
    assert!(p2.review_preview.is_some());

    // Scenario C: RequestChanges in two panes -> second rejected even with zero comments!
    let mut rc1 = new_ws(store.path());
    rc1.open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    let mut rc2 = new_ws(store.path());
    rc2.open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    let _ = rc1.handle_key(key(KeyCode::Char('R'), KeyModifiers::SHIFT), &mut client);
    let _ = rc2.handle_key(key(KeyCode::Char('R'), KeyModifiers::SHIFT), &mut client);

    let act1 = rc1.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert_eq!(act1, ReviewAction::Return { close_pane: true });
    assert_eq!(env_state.lock().unwrap().sends.len(), 3);

    let act2 = rc2.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert_eq!(act2, ReviewAction::None);
    assert_eq!(env_state.lock().unwrap().sends.len(), 3);
    assert!(rc2.review_preview.is_some());
}

#[test]
fn store_validates_included_ids_and_versions_under_lock_on_edits_and_deletes() {
    let repo = TempDirGuard::new("validate-lock");
    let store = TempDirGuard::new("validate-lock-store");
    init_repo(repo.path(), "let v = 0;\n");
    fs::write(repo.path().join("app.rs"), "let v = 1;\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));

    let mut pane1 = new_ws(store.path());
    pane1
        .open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    add_comment_on_first_added_line(&mut pane1, &mut client, "Original note");

    let mut pane2 = new_ws(store.path());
    pane2
        .open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    let snap = pane2.active_session().unwrap().snapshot.clone();
    let comment_v1 = pane2.active_session().unwrap().comments[0].clone();
    let base = ReviewMergeBase::from_record(
        &load_thread_review_at(
            store.path(),
            "local",
            "proj-a",
            "t-a",
            &snap.checkout.worktree,
        )
        .unwrap()
        .unwrap()
        .record,
    );

    // 1. Missing included ID in submitted comments is rejected directly under store API.
    let missing_delivery = PendingReviewDelivery {
        action: ReviewActionKind::SendFeedback,
        snapshot_id: snap.snapshot_id.clone(),
        client_message_id: "cmid-missing".into(),
        payload_text: "body".into(),
        included_comment_ids: vec!["does-not-exist".into()],
        created_at_ms: 100,
    };
    assert!(
        begin_pending_delivery_versioned_at(
            store.path(),
            &snap,
            missing_delivery,
            vec![comment_v1.clone()],
            Some(&base),
        )
        .is_err()
    );

    // 2. Concurrent edit of included comment blocks pane2's open preview before dispatch.
    let _ = pane2.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    let mut comment_v2 = comment_v1.clone();
    comment_v2.body = "Edited concurrently in pane 1".into();
    save_review_progress_at(
        store.path(),
        "local",
        "proj-a",
        "t-a",
        &snap.checkout.worktree,
        Some(&snap.snapshot_id),
        PersistedReviewUiState::default(),
        Default::default(),
        vec![comment_v2],
    )
    .unwrap()
    .unwrap();
    let _ = pane2.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert_eq!(env_state.lock().unwrap().sends.len(), 0);
    assert!(pane2.review_preview.is_some());

    // 3. Concurrent delete of included comment also blocks dispatch even after stale flush.
    save_review_progress_at(
        store.path(),
        "local",
        "proj-a",
        "t-a",
        &snap.checkout.worktree,
        Some(&snap.snapshot_id),
        PersistedReviewUiState::default(),
        Default::default(),
        Vec::new(),
    )
    .unwrap()
    .unwrap();
    let _ = pane2.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert_eq!(env_state.lock().unwrap().sends.len(), 0);
    assert!(pane2.review_preview.is_some());

    let delete_delivery = PendingReviewDelivery {
        action: ReviewActionKind::SendFeedback,
        snapshot_id: snap.snapshot_id.clone(),
        client_message_id: "cmid-del".into(),
        payload_text: "body".into(),
        included_comment_ids: vec![comment_v1.id.clone()],
        created_at_ms: 101,
    };
    assert!(
        begin_pending_delivery_versioned_at(
            store.path(),
            &snap,
            delete_delivery,
            vec![comment_v1],
            Some(&base),
        )
        .is_err()
    );
}

#[test]
fn passive_thread_a_ack_preserves_thread_b_preview_and_unrelated_edits() {
    let repo_a = TempDirGuard::new("passive-a");
    let repo_b = TempDirGuard::new("passive-b");
    let store = TempDirGuard::new("passive-store");
    init_repo(repo_a.path(), "fn alpha() {}\n");
    init_repo(repo_b.path(), "fn beta() {}\n");
    fs::write(repo_a.path().join("app.rs"), "fn alpha() { 1 }\n").unwrap();
    fs::write(repo_b.path().join("app.rs"), "fn beta() { 2 }\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo_a.path(), Some(repo_b.path()));
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut ws = new_ws(store.path());
    ws.open_for("local", "t-a", None, None, &mut client)
        .unwrap();
    add_comment_on_first_added_line(&mut ws, &mut client, "Sent comment A1");

    // SendFeedback for Thread A returns Unconfirmed (actually written on server).
    env_state
        .lock()
        .unwrap()
        .behaviors
        .push_back(SendBehavior::Unconfirmed {
            persisted_on_server: true,
            queued: false,
            reason: "lost ack".into(),
        });
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert!(ws.active_session().unwrap().pending_delivery.is_some());

    // Add unrelated comment edit & unsaved UI state (collapsed file + viewed file) on Thread A.
    {
        let sess = ws.active_session_mut().unwrap();
        sess.focus = ReviewFocus::Navigator;
    }
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    type_text(&mut ws, &mut client, "Unrelated note A2");
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    // Switch to Thread B first, then stage unrelated unsaved edits on Thread A
    // (simulating an unflushed background Thread A session when passive ack arrives).
    ws.follow_thread("local", "t-b", &mut client);
    {
        let sess_a = ws
            .sessions
            .get_mut(&("local".into(), "t-a".into()))
            .unwrap();
        sess_a.comments[1].body = "Unrelated unsaved edit A2".into();
        sess_a.collapsed_files.insert("app.rs".into());
        sess_a.viewed_files.insert("app.rs".into(), None);
        sess_a.ui_dirty = true;
    }
    let a_collapsed_before = ws.sessions[&("local".into(), "t-a".into())]
        .collapsed_files
        .clone();
    let a_viewed_before = ws.sessions[&("local".into(), "t-a".into())]
        .viewed_files
        .clone();
    add_comment_on_first_added_line(&mut ws, &mut client, "Thread B draft note");
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char('!'), KeyModifiers::NONE), &mut client);
    let b_text_before = ws.review_preview.as_ref().unwrap().message_text();
    let b_included_before = ws.review_preview.as_ref().unwrap().included_ids.clone();

    // Passive ThreadUpdated ack for Thread A arrives while Thread B preview is open!
    let snap_a = env_state.lock().unwrap().snapshots["t-a"].clone();
    let act = ws.reconcile_pending_from_thread_snapshot(&snap_a);
    assert_eq!(act, ReviewAction::None);

    // Thread B preview and session must remain completely untouched.
    let preview_b = ws
        .review_preview
        .as_ref()
        .expect("Thread B preview cleared!");
    assert_eq!(preview_b.thread_id, "t-b");
    assert_eq!(preview_b.message_text(), b_text_before);
    assert_eq!(preview_b.included_ids, b_included_before);
    assert_eq!(ws.active_session().unwrap().comments.len(), 1);

    // Thread A pending cleared, A1 delivered/removed, unrelated A2 edit and UI edits preserved!
    let sess_a = &ws.sessions[&("local".into(), "t-a".into())];
    assert!(sess_a.pending_delivery.is_none());
    assert_eq!(sess_a.comments.len(), 1);
    assert_eq!(sess_a.comments[0].body, "Unrelated unsaved edit A2");
    assert_eq!(sess_a.collapsed_files, a_collapsed_before);
    assert_eq!(sess_a.viewed_files, a_viewed_before);
    assert!(sess_a.ui_dirty);
}

#[test]
fn failed_persistence_after_confirmation_retains_recovery_state_and_warning_without_success_toast()
{
    let repo = TempDirGuard::new("persist-fail");
    let store = TempDirGuard::new("persist-fail-store");
    init_repo(repo.path(), "fn f() {}\n");
    fs::write(repo.path().join("app.rs"), "fn f() { 1 }\n").unwrap();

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
    let storage_key = thread_review_storage_key("local", "proj-a", "t-a", &worktree).unwrap();
    let snap_file = store
        .path()
        .join("snapshots")
        .join(&storage_key)
        .join(format!("{snap_id}.json"));
    let snap_backup = store.path().join("snap-backup.json");

    // 1. Active submit succeeds (`Accepted`), then confirmation persistence fails.
    let mut hook_client = RenameDuringSendClient {
        inner: client,
        src: snap_file.clone(),
        dst: snap_backup.clone(),
        armed: true,
    };
    let _ = ws.handle_key(
        key(KeyCode::Char('R'), KeyModifiers::SHIFT),
        &mut hook_client,
    );
    let act = ws.handle_key(
        key(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &mut hook_client,
    );
    assert_eq!(act, ReviewAction::None);
    assert!(ws.review_preview.is_none());
    let sess = ws.active_session().unwrap();
    assert!(sess.pending_delivery.is_some());
    assert!(
        sess.persistence_warning
            .as_deref()
            .unwrap_or_default()
            .contains("failed saving confirmation")
    );
    let toast0 = ws.toast().unwrap_or_default().to_ascii_lowercase();
    assert!(
        toast0.contains("failed saving confirmation"),
        "expected warning toast after active submit failure, got: {toast0}"
    );
    assert!(
        !toast0.contains("baseline advanced") && !toast0.contains("request changes accepted"),
        "must not emit success toast: {toast0}"
    );

    // 2. Ctrl+R confirms on server, fails persistence -> MUST retain pending, warning, NO success toast!
    let act = ws.reconcile_active_pending(&mut hook_client);
    assert_eq!(act, ReviewAction::None);
    let sess = ws.active_session().unwrap();
    assert!(sess.pending_delivery.is_some());
    assert!(
        sess.persistence_warning
            .as_deref()
            .unwrap_or_default()
            .contains("failed saving confirmation")
    );
    let toast = ws.toast().unwrap_or_default().to_ascii_lowercase();
    assert!(
        toast.contains("failed saving confirmation"),
        "expected warning toast, got: {toast}"
    );
    assert!(
        !toast.contains("baseline advanced") && !toast.contains("request changes accepted"),
        "must not emit success toast: {toast}"
    );

    // 3. Alt+D when confirmation persistence fails must ALSO retain recovery state and warning toast!
    let act = ws.dismiss_active_pending(&mut hook_client);
    assert_eq!(act, ReviewAction::None);
    assert!(ws.active_session().unwrap().pending_delivery.is_some());
    let toast2 = ws.toast().unwrap_or_default().to_ascii_lowercase();
    assert!(
        toast2.contains("failed saving confirmation"),
        "expected warning toast on Alt+D, got: {toast2}"
    );
    assert!(
        !toast2.contains("baseline advanced") && !toast2.contains("dismissed"),
        "must not emit success/dismissed toast: {toast2}"
    );

    // 4. Passive ack with failed persistence must also retain pending & warning without success toast!
    let snap_a = env_state.lock().unwrap().snapshots["t-a"].clone();
    let act = ws.reconcile_pending_from_thread_snapshot(&snap_a);
    assert_eq!(act, ReviewAction::None);
    assert!(ws.active_session().unwrap().pending_delivery.is_some());
    let toast3 = ws.toast().unwrap_or_default().to_ascii_lowercase();
    assert!(toast3.contains("failed saving confirmation"));
    assert!(!toast3.contains("baseline advanced"));

    // 5. Restore snapshot file -> Ctrl+R recovers cleanly with ZERO extra sends!
    fs::rename(&snap_backup, &snap_file).unwrap();
    let act = ws.reconcile_active_pending(&mut hook_client);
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
