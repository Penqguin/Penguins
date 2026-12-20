//! Shared mock Environment and helpers for review regression tests.
#![allow(dead_code)]

use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ThreadShellRecord,
};
use penguins::protocol::*;
use penguins::requests::{Choice, Question, Request, RequestSnapshot};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

pub fn temp_state_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "penguins-review-{label}-{}-{nanos}.json",
        std::process::id()
    ))
}

pub fn sample_model() -> ModelCatalogEntry {
    ModelCatalogEntry {
        instance_id: "codex".into(),
        provider_name: "Codex".into(),
        slug: "gpt-6".into(),
        display_name: "GPT-6".into(),
        options: vec![],
    }
}

pub fn make_meta(env_id: &str, project_id: &str, thread_id: &str, title: &str) -> ThreadMeta {
    ThreadMeta {
        env_id: env_id.into(),
        thread_id: thread_id.into(),
        project_id: project_id.into(),
        title: title.into(),
        status: "idle".into(),
        active_run_id: None,
        parent_thread_id: None,
        lineage: ThreadLineage::default(),
        worktree_path: None,
        branch: Some("main".into()),
        model: Some(ModelSelection {
            instance_id: "codex".into(),
            model: "gpt-6".into(),
            options: BTreeMap::new(),
        }),
        runtime_mode: RuntimeMode::FullAccess,
        interaction_mode: InteractionMode::Default,
        settled: false,
        updated_at: Some("2026-12-18T12:00:00Z".into()),
    }
}

pub fn make_side_meta(
    env_id: &str,
    project_id: &str,
    parent_id: &str,
    side_id: &str,
) -> ThreadMeta {
    let mut meta = make_meta(env_id, project_id, side_id, side_id);
    meta.parent_thread_id = Some(parent_id.into());
    meta.lineage = ThreadLineage {
        parent_thread_id: Some(parent_id.into()),
        root_thread_id: Some(parent_id.into()),
        relationship_to_parent: Some("fork".into()),
        side_chat: true,
        workflow_step: false,
        creation_source: Some("user".into()),
    };
    meta
}

pub fn make_snap(meta: ThreadMeta, text: &str, state: AttentionState) -> ThreadSnapshotData {
    ThreadSnapshotData {
        meta,
        project_root: "/tmp/proj".into(),
        messages: vec![TranscriptMessage {
            id: format!("m-{text}"),
            role: "assistant".into(),
            text: text.into(),
            run_id: None,
            streaming: false,
        }],
        activity: vec![],
        pending_requests: vec![],
        queued_messages: vec![],
        context_usage: None,
        attention: ThreadAttention {
            state,
            ..ThreadAttention::default()
        },
    }
}

pub fn make_question_req(id: &str) -> Request {
    Request::UserInputRequest {
        id: id.into(),
        questions: vec![Question {
            id: "q1".into(),
            header: "Confirm".into(),
            question: "Proceed?".into(),
            options: vec![Choice {
                label: "Yes".into(),
                description: String::new(),
                value: None,
            }],
            initial_answer: None,
            multi_select: false,
            allow_custom_answer: Some(false),
            required: Some(true),
        }],
    }
}

#[derive(Default)]
pub struct FixtureState {
    pub projects: Vec<ProjectRecord>,
    pub threads: Vec<ThreadShellRecord>,
    pub snapshots: BTreeMap<String, ThreadSnapshotData>,
    pub fork_calls: Vec<CreateSideChatSpec>,
    pub fail_next_side_fork_with: Option<String>,
    pub list_shell_calls: usize,
    pub unsubscribed: Vec<String>,
}

pub struct FixtureEnv {
    pub id: String,
    pub state: Arc<Mutex<FixtureState>>,
}

impl Environment for FixtureEnv {
    fn id(&self) -> &str {
        &self.id
    }
    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: self.id.clone(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }
    }
    fn fetch_shell(&mut self) -> Result<penguins::env::ShellSnapshot, EnvironmentError> {
        let mut s = self.state.lock().unwrap();
        s.list_shell_calls += 1;
        Ok(penguins::env::ShellSnapshot {
            projects: s.projects.clone(),
            threads: s.threads.clone(),
            workflows: vec![],
        })
    }
    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        let s = self.state.lock().unwrap();
        s.snapshots
            .get(thread_id)
            .cloned()
            .ok_or_else(|| EnvironmentError::Unavailable(format!("missing thread {thread_id}")))
    }
    fn subscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn unsubscribe_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        self.state
            .lock()
            .unwrap()
            .unsubscribed
            .push(thread_id.into());
        Ok(())
    }
    fn poll_events(&mut self, _timeout: Duration) -> Result<Vec<EnvEvent>, EnvironmentError> {
        Ok(vec![])
    }
    fn pending_requests_snapshot(
        &mut self,
        _thread_id: &str,
    ) -> Result<RequestSnapshot, EnvironmentError> {
        Ok(RequestSnapshot::default())
    }
    fn list_skills(
        &mut self,
        _project_root: &str,
        _provider_instance_id: Option<&str>,
    ) -> Result<Vec<penguins::skills::Skill>, EnvironmentError> {
        Ok(vec![])
    }
    fn list_models(&mut self) -> Result<Vec<ModelCatalogEntry>, EnvironmentError> {
        Ok(vec![sample_model()])
    }
    fn list_branches(&mut self, _project_id: &str) -> Result<Vec<BranchInfo>, EnvironmentError> {
        Ok(vec![
            BranchInfo {
                name: "main".into(),
                is_default: true,
                is_remote: false,
            },
            BranchInfo {
                name: "feat/x".into(),
                is_default: false,
                is_remote: false,
            },
        ])
    }
    fn add_project(&mut self, path: &str) -> Result<ProjectRecord, EnvironmentError> {
        Ok(ProjectRecord {
            id: "proj".into(),
            title: "Proj".into(),
            workspace_root: path.into(),
            archived: false,
        })
    }
    fn create_thread(&mut self, _spec: &CreateThreadSpec) -> Result<String, EnvironmentError> {
        Ok("t-new".into())
    }
    fn create_side_chat(&mut self, spec: &CreateSideChatSpec) -> Result<String, EnvironmentError> {
        let mut s = self.state.lock().unwrap();
        s.fork_calls.push(spec.clone());
        if let Some(target_id) = s.fail_next_side_fork_with.take() {
            let meta = make_side_meta(
                &self.id,
                &spec.project_id,
                &spec.parent_thread_id,
                &target_id,
            );
            s.threads.push(ThreadShellRecord {
                meta: meta.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            });
            s.snapshots
                .insert(target_id.clone(), make_snap(meta, "", AttentionState::Idle));
            return Err(EnvironmentError::SideChatPending {
                target_thread_id: target_id,
                reason: "simulated delivery failure".into(),
            });
        }
        let id = spec
            .target_thread_id
            .clone()
            .unwrap_or_else(|| format!("side-{}", s.fork_calls.len()));
        if !s.snapshots.contains_key(&id) {
            let meta = make_side_meta(&self.id, &spec.project_id, &spec.parent_thread_id, &id);
            s.threads.push(ThreadShellRecord {
                meta: meta.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            });
            s.snapshots.insert(
                id.clone(),
                make_snap(meta, &spec.prompt, AttentionState::Idle),
            );
        }
        Ok(id)
    }
    fn send_message(
        &mut self,
        thread_id: &str,
        _text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        Ok(SendResult {
            thread_id: thread_id.into(),
            run_id: Some("run-1".into()),
            queued: false,
        })
    }
    fn interrupt_turn(
        &mut self,
        _thread_id: &str,
        _run_id: &str,
        _hold_queue: bool,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn respond_request(
        &mut self,
        _thread_id: &str,
        _request_id: &str,
        _response: RequestResponse,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_model(
        &mut self,
        _thread_id: &str,
        _model: &ModelSelection,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_runtime_mode(
        &mut self,
        _thread_id: &str,
        _mode: RuntimeMode,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn set_interaction_mode(
        &mut self,
        _thread_id: &str,
        _mode: InteractionMode,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn edit_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
        _text: &str,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn cancel_queued_message(
        &mut self,
        _thread_id: &str,
        _message_id: &str,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn resume_held_queue(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn rename_thread(&mut self, _thread_id: &str, _title: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn archive_thread(&mut self, thread_id: &str) -> Result<(), EnvironmentError> {
        let mut s = self.state.lock().unwrap();
        s.threads.retain(|t| t.meta.thread_id != thread_id);
        s.snapshots.remove(thread_id);
        Ok(())
    }
    fn delete_thread(
        &mut self,
        thread_id: &str,
        _delete_worktree: bool,
    ) -> Result<(), EnvironmentError> {
        let mut s = self.state.lock().unwrap();
        s.threads.retain(|t| t.meta.thread_id != thread_id);
        s.snapshots.remove(thread_id);
        Ok(())
    }
}

pub struct RecordingClient {
    pub requests: Vec<HubRequest>,
    pub responses: VecDeque<Result<HubResponse, String>>,
    pub fallback: Box<dyn HubClient>,
}

impl HubClient for RecordingClient {
    fn request(&mut self, req: HubRequest) -> Result<HubResponse, String> {
        self.requests.push(req.clone());
        if let Some(next) = self.responses.pop_front() {
            return next;
        }
        self.fallback.request(req)
    }
    fn poll_event(&mut self, timeout: Duration) -> Result<Option<HubEvent>, String> {
        self.fallback.poll_event(timeout)
    }
}
