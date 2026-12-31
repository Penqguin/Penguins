//! Isolated mock Environment and temporary Git repo helpers for Phase 4 review tests.
#![allow(dead_code)]

use crate::review_support::{key, make_meta, make_snap, sample_model};
use penguins::env::{
    EnvEvent, Environment, EnvironmentError, ProjectRecord, SendResult, ShellSnapshot,
    ThreadShellRecord,
};
use penguins::protocol::*;
use penguins::requests::RequestSnapshot;
use penguins::review::CommentAnchor;
use penguins::tui::review::{ReviewFocus, ReviewRenderMode, ReviewWorkspace};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as SysCommand;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct TempDirGuard(PathBuf);

impl TempDirGuard {
    pub fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = Path::new("/tmp").join(format!(
            "penguins-p4-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = SysCommand::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

pub fn init_repo(dir: &Path, initial_content: &str) {
    git(dir, &["init", "-b", "main"]);
    fs::write(dir.join("app.rs"), initial_content).unwrap();
    git(dir, &["add", "app.rs"]);
    git(dir, &["commit", "-m", "initial"]);
}

pub fn commit_all(dir: &Path, msg: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

pub fn buffer_text(term: &Terminal<TestBackend>) -> String {
    let buf = term.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

pub fn render_ws(ws: &mut ReviewWorkspace, w: u16, h: u16) -> String {
    let backend = TestBackend::new(w, h);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| ws.render(f, f.area())).unwrap();
    buffer_text(&term)
}

pub fn type_text(ws: &mut ReviewWorkspace, client: &mut dyn HubClient, text: &str) {
    for ch in text.chars() {
        let _ = ws.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE), client);
    }
}

pub fn new_ws(store_dir: &Path) -> ReviewWorkspace {
    ReviewWorkspace::new(ReviewRenderMode::StandaloneFullscreen, false, true)
        .with_store_dir(Some(store_dir.to_path_buf()))
}

pub fn add_comment_on_first_added_line(
    ws: &mut ReviewWorkspace,
    client: &mut dyn HubClient,
    body: &str,
) {
    let sess = ws.active_session_mut().unwrap();
    sess.focus = ReviewFocus::Diff;
    let target = sess
        .rows
        .iter()
        .position(|r| matches!(r.comment_anchor, Some(CommentAnchor::Line { .. })))
        .expect("expected an added/commentable line");
    sess.diff_cursor = target;
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), client);
    assert!(ws.comment_editor.is_some());
    type_text(ws, client, body);
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), client);
    assert!(ws.comment_editor.is_none());
}

#[derive(Clone, Debug)]
pub struct RecordedSend {
    pub thread_id: String,
    pub text: String,
    pub client_message_id: String,
}

#[derive(Clone, Debug)]
pub enum SendBehavior {
    Accept {
        queued: bool,
    },
    Reject(String),
    Unconfirmed {
        persisted_on_server: bool,
        queued: bool,
        reason: String,
    },
}

#[derive(Default)]
pub struct Phase4EnvState {
    pub projects: Vec<ProjectRecord>,
    pub threads: Vec<ThreadShellRecord>,
    pub snapshots: BTreeMap<String, ThreadSnapshotData>,
    pub sends: Vec<RecordedSend>,
    pub behaviors: VecDeque<SendBehavior>,
    pub reconcile_calls: Vec<(String, String)>,
}

pub struct Phase4Env {
    state: Arc<Mutex<Phase4EnvState>>,
}

impl Phase4Env {
    pub fn new(repo_a: &Path, repo_b: Option<&Path>) -> (Self, Arc<Mutex<Phase4EnvState>>) {
        let mut s = Phase4EnvState::default();
        s.projects.push(ProjectRecord {
            id: "proj-a".into(),
            title: "Project A".into(),
            workspace_root: repo_a.to_string_lossy().into_owned(),
            archived: false,
        });
        let mut meta_a = make_meta("local", "proj-a", "t-a", "Thread Alpha");
        meta_a.worktree_path = Some(repo_a.to_string_lossy().into_owned());
        s.threads.push(ThreadShellRecord {
            meta: meta_a.clone(),
            pending_request_ids: vec![],
            queued_count: 0,
            last_run_failed: false,
        });
        let mut snap_a = make_snap(meta_a, "alpha", AttentionState::Idle);
        snap_a.project_root = repo_a.to_string_lossy().into_owned();
        s.snapshots.insert("t-a".into(), snap_a);

        if let Some(rb) = repo_b {
            s.projects.push(ProjectRecord {
                id: "proj-b".into(),
                title: "Project B".into(),
                workspace_root: rb.to_string_lossy().into_owned(),
                archived: false,
            });
            let mut meta_b = make_meta("local", "proj-b", "t-b", "Thread Beta");
            meta_b.worktree_path = Some(rb.to_string_lossy().into_owned());
            s.threads.push(ThreadShellRecord {
                meta: meta_b.clone(),
                pending_request_ids: vec![],
                queued_count: 0,
                last_run_failed: false,
            });
            let mut snap_b = make_snap(meta_b, "beta", AttentionState::Idle);
            snap_b.project_root = rb.to_string_lossy().into_owned();
            s.snapshots.insert("t-b".into(), snap_b);
        }

        let arc = Arc::new(Mutex::new(s));
        (
            Self {
                state: Arc::clone(&arc),
            },
            arc,
        )
    }
}

impl Environment for Phase4Env {
    fn id(&self) -> &str {
        "local"
    }
    fn summary(&self) -> EnvironmentSummary {
        EnvironmentSummary {
            id: "local".into(),
            label: "Local".into(),
            kind: EnvironmentKind::Local,
            connected: true,
            ssh_host: None,
        }
    }
    fn fetch_shell(&mut self) -> Result<ShellSnapshot, EnvironmentError> {
        let s = self.state.lock().unwrap();
        Ok(ShellSnapshot {
            projects: s.projects.clone(),
            threads: s.threads.clone(),
            workflows: vec![],
        })
    }
    fn fetch_thread(&mut self, thread_id: &str) -> Result<ThreadSnapshotData, EnvironmentError> {
        let mut s = self.state.lock().unwrap();
        s.reconcile_calls
            .push((thread_id.to_owned(), "fetch".into()));
        s.snapshots
            .get(thread_id)
            .cloned()
            .ok_or_else(|| EnvironmentError::Unavailable(format!("missing thread {thread_id}")))
    }
    fn subscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn unsubscribe_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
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
        Ok(vec![BranchInfo {
            name: "main".into(),
            is_default: true,
            is_remote: false,
        }])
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
    fn create_side_chat(&mut self, _spec: &CreateSideChatSpec) -> Result<String, EnvironmentError> {
        Ok("side-1".into())
    }
    fn send_message(
        &mut self,
        thread_id: &str,
        text: &str,
    ) -> Result<SendResult, EnvironmentError> {
        self.send_message_with_id(thread_id, text, "legacy-id")
    }
    fn send_message_with_id(
        &mut self,
        thread_id: &str,
        text: &str,
        client_message_id: &str,
    ) -> Result<SendResult, EnvironmentError> {
        let mut s = self.state.lock().unwrap();
        s.sends.push(RecordedSend {
            thread_id: thread_id.to_owned(),
            text: text.to_owned(),
            client_message_id: client_message_id.to_owned(),
        });
        let behavior = s
            .behaviors
            .pop_front()
            .unwrap_or(SendBehavior::Accept { queued: false });
        match behavior {
            SendBehavior::Accept { queued } => {
                if let Some(snap) = s.snapshots.get_mut(thread_id) {
                    if queued {
                        snap.queued_messages.push(QueuedMessage {
                            id: client_message_id.to_owned(),
                            text: text.to_owned(),
                            held: false,
                        });
                    } else {
                        snap.messages.push(TranscriptMessage {
                            id: client_message_id.to_owned(),
                            role: "user".into(),
                            text: text.to_owned(),
                            run_id: Some("run-feedback".into()),
                            streaming: false,
                        });
                    }
                }
                Ok(SendResult {
                    thread_id: thread_id.to_owned(),
                    run_id: Some("run-feedback".into()),
                    queued,
                })
            }
            SendBehavior::Reject(reason) => Err(EnvironmentError::Rejected(reason)),
            SendBehavior::Unconfirmed {
                persisted_on_server,
                queued,
                reason,
            } => {
                if persisted_on_server && let Some(snap) = s.snapshots.get_mut(thread_id) {
                    if queued {
                        snap.queued_messages.push(QueuedMessage {
                            id: client_message_id.to_owned(),
                            text: text.to_owned(),
                            held: false,
                        });
                    } else {
                        snap.messages.push(TranscriptMessage {
                            id: client_message_id.to_owned(),
                            role: "user".into(),
                            text: text.to_owned(),
                            run_id: Some("run-lost".into()),
                            streaming: false,
                        });
                    }
                }
                Err(EnvironmentError::Unconfirmed(reason))
            }
        }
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
    fn archive_thread(&mut self, _thread_id: &str) -> Result<(), EnvironmentError> {
        Ok(())
    }
    fn delete_thread(
        &mut self,
        _thread_id: &str,
        _delete_worktree: bool,
    ) -> Result<(), EnvironmentError> {
        Ok(())
    }
}
