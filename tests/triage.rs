use penguins::env::{ProjectRecord, ShellSnapshot, ThreadShellRecord};
use penguins::protocol::{
    AttentionState, EnvironmentKind, EnvironmentSummary, InteractionMode, RuntimeMode, ThreadMeta,
};
use penguins::triage::TriageEngine;

fn env() -> EnvironmentSummary {
    EnvironmentSummary {
        id: "local".into(),
        label: "Local".into(),
        kind: EnvironmentKind::Local,
        connected: true,
        ssh_host: None,
    }
}
fn thread(
    id: &str,
    parent: Option<&str>,
    requests: &[&str],
    active: bool,
    failed: bool,
) -> ThreadShellRecord {
    ThreadShellRecord {
        meta: ThreadMeta {
            env_id: "local".into(),
            thread_id: id.into(),
            project_id: "p".into(),
            title: id.into(),
            status: if active { "running" } else { "idle" }.into(),
            active_run_id: active.then(|| "run".into()),
            parent_thread_id: parent.map(str::to_owned),
            lineage: Default::default(),
            worktree_path: None,
            branch: None,
            model: None,
            runtime_mode: RuntimeMode::default(),
            interaction_mode: InteractionMode::default(),
            settled: false,
            updated_at: None,
        },
        pending_request_ids: requests.iter().map(|s| s.to_string()).collect(),
        queued_count: 0,
        last_run_failed: failed,
    }
}
fn setup(records: Vec<ThreadShellRecord>) -> TriageEngine {
    let mut triage = TriageEngine::default();
    triage.set_environment(env());
    triage.update_shell(
        "local",
        ShellSnapshot {
            projects: vec![ProjectRecord {
                id: "p".into(),
                title: "Project".into(),
                workspace_root: "/tmp".into(),
                archived: false,
            }],
            threads: records,
            workflows: vec![],
        },
    );
    triage
}

#[test]
fn next_blocked_prefers_fresh_requests_and_expands_ancestors() {
    let mut triage = setup(vec![
        thread("parent", None, &[], false, false),
        thread("child", Some("parent"), &["req-1"], false, false),
        thread("other", None, &["req-2"], false, false),
    ]);
    triage.defer_request("local", "child", "req-1");
    let next = triage.next_blocked(None).unwrap();
    assert_eq!(next.thread_id, "other");
    triage.defer_request("local", "other", "req-2");
    let next = triage.next_blocked(None).unwrap();
    assert_eq!(next.thread_id, "child");
    assert!(next.deferred_only);
    assert_eq!(next.expand_ancestors, vec!["parent"]);
}

#[test]
fn new_request_id_is_fresh_and_blocked_bubbles_to_parent() {
    let mut triage = setup(vec![
        thread("parent", None, &[], false, false),
        thread("child", Some("parent"), &["req-1"], false, false),
    ]);
    triage.defer_request("local", "child", "req-1");
    triage.update_thread(thread(
        "child",
        Some("parent"),
        &["req-1", "req-2"],
        false,
        false,
    ));
    let next = triage.next_blocked(None).unwrap();
    assert_eq!(next.thread_id, "child");
    assert!(!next.deferred_only);
    let snapshot = triage.sidebar_snapshot();
    let parent = &snapshot.projects[0].threads[0];
    assert!(parent.attention.bubbled_blocked);
    assert_eq!(parent.children[0].attention.state, AttentionState::Blocked);
}

#[test]
fn done_unread_clears_only_on_focus_at_bottom() {
    let mut triage = setup(vec![thread("done", None, &[], true, false)]);
    triage.update_thread(thread("done", None, &[], false, false));
    assert_eq!(
        triage.sidebar_snapshot().projects[0].threads[0]
            .attention
            .state,
        AttentionState::DoneUnread
    );
    triage.report_focus_at_bottom("local", "done");
    assert_eq!(
        triage.sidebar_snapshot().projects[0].threads[0]
            .attention
            .state,
        AttentionState::Idle
    );
}

#[test]
fn deferring_preserves_underlying_working_state_and_update_thread_clears_blocked() {
    let mut triage = setup(vec![thread("t1", None, &["req-1"], true, false)]);
    triage.defer_request("local", "t1", "req-1");
    let att = triage.thread_attention("local", "t1").unwrap();
    assert!(att.has_deferred);
    assert_eq!(att.state, AttentionState::Working);

    // Clearing pending requests and finishing run transitions to DoneUnread (never stuck Blocked).
    triage.update_thread(thread("t1", None, &[], false, false));
    assert_eq!(
        triage.thread_attention("local", "t1").unwrap().state,
        AttentionState::DoneUnread
    );

    // mark_request_resolved immediately clears Blocked without waiting for next shell poll.
    triage.update_thread(thread("t1", None, &["req-2"], false, false));
    assert_eq!(
        triage.thread_attention("local", "t1").unwrap().state,
        AttentionState::Blocked
    );
    triage.mark_request_resolved("local", "t1", "req-2");
    assert_eq!(
        triage.thread_attention("local", "t1").unwrap().state,
        AttentionState::DoneUnread
    );
}
