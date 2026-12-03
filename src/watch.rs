use crate::history;
use crate::live::{ActivityItem, ActivityKind, LiveConnection, LiveEvent};
use crate::markdown::MarkdownStream;
use crate::models::ContextUsage;
use crate::one_line;
use crate::requests::Request;
use crate::t3::Result;
use crate::theme::{Theme, truncate_to_width};
use ratatui::text::{Line, Span};
use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

pub type HistorySink = Arc<dyn Fn(Vec<Line<'static>>) -> io::Result<()> + Send + Sync>;

#[derive(Clone, Default)]
pub struct WatchHud {
    pub status: String,
    pub context_usage: Option<Option<ContextUsage>>,
    pub model: Option<String>,
    pub active: bool,
    pub elapsed: Option<Duration>,
    pub activity: Option<String>,
    pub streaming_preview: Option<Line<'static>>,
    pub queued_prompts: Vec<String>,
    pub pending_request: Option<Request>,
}

pub struct Watch {
    jobs: mpsc::Sender<Job>,
    stopped: Arc<AtomicBool>,
    progress: Arc<Mutex<Progress>>,
}

struct Job {
    run_id: String,
    status: String,
    was_queued: bool,
}

#[derive(Default)]
struct Progress {
    status: String,
    outstanding: usize,
    context_usage: Option<Option<ContextUsage>>,
    model: Option<String>,
    started_at: Option<Instant>,
    current_activity: Option<String>,
    streaming_preview: Option<Line<'static>>,
    queued_prompts: VecDeque<String>,
    followed_runs: BTreeSet<String>,
    activity_log: Vec<ActivityItem>,
    emitted_activity: BTreeSet<String>,
    requests: Vec<Request>,
    answered: BTreeSet<String>,
}

impl Watch {
    pub fn start(
        thread_id: String,
        project_root: String,
        theme: Theme,
        connection: LiveConnection,
        sink: HistorySink,
    ) -> Result<Self> {
        let (jobs, incoming) = mpsc::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(Progress::default()));
        let worker_stopped = stopped.clone();
        let worker_progress = progress.clone();
        std::thread::Builder::new()
            .name("penguins-live".to_owned())
            .spawn(move || {
                follow_jobs(
                    thread_id,
                    project_root,
                    theme,
                    connection,
                    sink,
                    incoming,
                    &worker_stopped,
                    &worker_progress,
                );
            })?;
        Ok(Self {
            jobs,
            stopped,
            progress,
        })
    }

    pub fn follow(&self, run_id: String, status: String) -> Result<()> {
        let mut progress = self.progress.lock().unwrap();
        if progress.followed_runs.contains(&run_id) {
            return Ok(());
        }
        let was_queued = status == "queued";
        self.jobs
            .send(Job {
                run_id: run_id.clone(),
                status: status.clone(),
                was_queued,
            })
            .map_err(|_| "Live replies stopped. Use /refresh to check the thread.")?;
        if progress.outstanding == 0 {
            progress.status = status;
            progress.started_at = Some(Instant::now());
        }
        progress.followed_runs.insert(run_id);
        progress.outstanding += 1;
        Ok(())
    }

    pub fn push_queued(&self, prompt: String) {
        let mut progress = self.progress.lock().unwrap();
        progress.queued_prompts.push_back(prompt);
    }

    pub fn hud(&self) -> WatchHud {
        let progress = self.progress.lock().unwrap();
        let active = progress.outstanding > 0;
        WatchHud {
            status: progress.status.clone(),
            context_usage: progress.context_usage,
            model: progress.model.clone(),
            active,
            elapsed: if active {
                progress.started_at.map(|t| t.elapsed())
            } else {
                None
            },
            activity: progress.current_activity.clone(),
            streaming_preview: progress.streaming_preview.clone(),
            queued_prompts: progress.queued_prompts.iter().cloned().collect(),
            pending_request: progress.requests.first().cloned(),
        }
    }

    pub fn set_model(&self, model: &str, clear_usage: bool) {
        let mut progress = self.progress.lock().unwrap();
        progress.model = Some(model.to_owned());
        if clear_usage {
            progress.context_usage = Some(None);
        }
    }

    pub fn status(&self) -> String {
        self.progress.lock().unwrap().status.clone()
    }

    pub fn request(&self) -> Option<Request> {
        self.progress.lock().unwrap().requests.first().cloned()
    }

    pub fn activity_log(&self) -> Vec<ActivityItem> {
        self.progress.lock().unwrap().activity_log.clone()
    }

    pub fn mark_answered(&self, id: &str) {
        let mut progress = self.progress.lock().unwrap();
        progress.requests.retain(|request| request.id() != id);
        progress.answered.insert(id.to_owned());
    }

    pub fn still_pending(&self, id: &str) -> Option<bool> {
        let progress = self.progress.lock().unwrap();
        (progress.outstanding > 0)
            .then(|| progress.requests.iter().any(|request| request.id() == id))
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

#[allow(clippy::too_many_arguments)]
fn follow_jobs(
    thread_id: String,
    project_root: String,
    theme: Theme,
    mut connection: LiveConnection,
    sink: HistorySink,
    incoming: mpsc::Receiver<Job>,
    stopped: &AtomicBool,
    progress: &Mutex<Progress>,
) {
    let emit = |lines: Vec<Line<'static>>| -> io::Result<()> {
        if lines.is_empty() || stopped.load(Ordering::Relaxed) {
            return Ok(());
        }
        sink(lines)
    };

    for job in incoming {
        if stopped.load(Ordering::Relaxed) {
            break;
        }
        let mut last_status = job.status.clone();
        let mut pending_queued_pop = job.was_queued;
        {
            let mut p = progress.lock().unwrap();
            p.status.clone_from(&last_status);
            if p.started_at.is_none() {
                p.started_at = Some(Instant::now());
            }
            p.streaming_preview = None;
            if pending_queued_pop && last_status != "queued" {
                p.queued_prompts.pop_front();
                pending_queued_pop = false;
            }
        }

        let mut text_buffer = TextBuffer::new(theme);
        let result = connection.follow(
            &thread_id,
            &job.run_id,
            stopped,
            |status| {
                if status == last_status {
                    return Ok(false);
                }
                let emit_waiting = {
                    let mut p = progress.lock().unwrap();
                    p.status = status.to_owned();
                    if pending_queued_pop && status != "queued" {
                        p.queued_prompts.pop_front();
                        pending_queued_pop = false;
                    }
                    status == "waiting" && p.requests.is_empty()
                };
                if emit_waiting {
                    emit(history::info_line("T3 Code is waiting for input.", theme))?;
                }
                last_status = status.to_owned();
                Ok(false)
            },
            |event| match event {
                LiveEvent::AssistantText {
                    text,
                    fresh,
                    finished,
                } => {
                    let (lines, preview) = text_buffer.push(&text, fresh, finished);
                    progress.lock().unwrap().streaming_preview = preview;
                    emit(lines)
                }
                LiveEvent::Activity {
                    item,
                    is_active_run,
                } => {
                    let mut should_emit = false;
                    let mut flushed = Vec::new();
                    {
                        let mut p = progress.lock().unwrap();
                        upsert_activity(&mut p.activity_log, &item);
                        if is_active_run {
                            if item.status == "running"
                                || matches!(item.kind, ActivityKind::Reasoning { .. })
                            {
                                p.current_activity =
                                    Some(format_activity_status(&item, &project_root));
                            }
                            if matches!(item.status.as_str(), "completed" | "failed")
                                && !matches!(item.kind, ActivityKind::Reasoning { .. })
                                && p.emitted_activity.insert(item.id.clone())
                            {
                                should_emit = true;
                                if !text_buffer.pending.is_empty() {
                                    let (lines, preview) = text_buffer.push("", false, true);
                                    p.streaming_preview = preview;
                                    flushed = lines;
                                }
                            }
                        }
                    }
                    if !flushed.is_empty() {
                        emit(flushed)?;
                    }
                    if should_emit
                        && let Some(cell) = history::activity_cell(&item, &project_root, theme)
                    {
                        emit(cell)?;
                    }
                    Ok(())
                }
                LiveEvent::SelectedModel(model) => {
                    progress.lock().unwrap().model = Some(model);
                    Ok(())
                }
                LiveEvent::ContextUsage(usage) => {
                    progress.lock().unwrap().context_usage = Some(usage);
                    Ok(())
                }
                LiveEvent::Failure(message) => emit(history::error_line(&message, theme)),
            },
            |mut requests| {
                let new_requests = {
                    let mut p = progress.lock().unwrap();
                    requests.retain(|request| !p.answered.contains(request.id()));
                    let added: Vec<Request> = requests
                        .iter()
                        .filter(|new| !p.requests.iter().any(|old| old.id() == new.id()))
                        .cloned()
                        .collect();
                    p.requests = requests;
                    added
                };
                for req in new_requests {
                    emit(history::request_notice(&req, theme))?;
                }
                Ok(())
            },
        );

        let outstanding_left = {
            let mut p = progress.lock().unwrap();
            p.outstanding = p.outstanding.saturating_sub(1);
            if pending_queued_pop {
                p.queued_prompts.pop_front();
            }
            p.streaming_preview = None;
            p.current_activity = None;
            if p.outstanding == 0 {
                p.started_at = None;
            }
            if result.is_err() {
                p.followed_runs.remove(&job.run_id);
                p.requests.clear();
                p.status = "unknown".to_owned();
            }
            p.outstanding
        };

        let notice = match result {
            Err(error) => Some(history::error_line(
                &format!(
                    "Live replies stopped for this turn. Use /refresh to check the thread. {}",
                    crate::terminal_text(&error.to_string())
                ),
                theme,
            )),
            Ok(Some(status)) if status != "completed" => Some(history::info_line(
                &format!("Turn {}.", one_line(&status)),
                theme,
            )),
            Ok(Some(_)) => None,
            Ok(None) => break,
        };
        if let Some(lines) = notice
            && emit(lines).is_err()
        {
            break;
        }
        let _ = outstanding_left;
    }
}

fn upsert_activity(log: &mut Vec<ActivityItem>, item: &ActivityItem) {
    if let Some(existing) = log.iter_mut().find(|entry| entry.id == item.id) {
        *existing = item.clone();
    } else {
        log.push(item.clone());
        log.sort_by_key(|entry| entry.ordinal);
    }
}

fn format_activity_status(item: &ActivityItem, project_root: &str) -> String {
    match &item.kind {
        ActivityKind::Reasoning { text } => truncate_to_width(text, 48),
        ActivityKind::Command { command, .. } => {
            format!("Running {}", truncate_to_width(command, 42))
        }
        ActivityKind::FileChange { verb, paths } => {
            let first = paths
                .first()
                .map(|p| history::relative_path(p, project_root))
                .unwrap_or_default();
            format!("{verb} {}", truncate_to_width(&first, 40))
        }
        ActivityKind::WebSearch { query } => {
            format!("Searching {}", truncate_to_width(query, 40))
        }
        ActivityKind::Tool { name } => format!("Using {name}"),
        ActivityKind::Subagent { title, progress } => {
            if let Some(p) = progress {
                format!("Agent {title}: {}", truncate_to_width(p, 32))
            } else {
                format!("Agent {title}")
            }
        }
        ActivityKind::Error { message } => format!("Error: {}", truncate_to_width(message, 40)),
    }
}

struct TextBuffer {
    theme: Theme,
    stream: MarkdownStream,
    pending: String,
    emitted_any: bool,
}

impl TextBuffer {
    fn new(theme: Theme) -> Self {
        Self {
            theme,
            stream: MarkdownStream::new(theme, Span::styled("• ", theme.bold()), "  "),
            pending: String::new(),
            emitted_any: false,
        }
    }

    fn push(
        &mut self,
        text: &str,
        fresh: bool,
        finished: bool,
    ) -> (Vec<Line<'static>>, Option<Line<'static>>) {
        let mut out = Vec::new();
        if fresh && self.emitted_any {
            if !self.pending.is_empty() {
                let tail = std::mem::take(&mut self.pending);
                out.extend(self.stream.push_line(&tail));
            }
            self.stream =
                MarkdownStream::new(self.theme, Span::styled("• ", self.theme.bold()), "  ");
            self.emitted_any = false;
        }
        self.pending.push_str(text);

        while let Some(newline_idx) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=newline_idx).collect();
            let line = line.strip_suffix('\n').unwrap_or(&line);
            let rendered = self.stream.push_line(line);
            if !rendered.is_empty() && !self.emitted_any {
                out.push(Line::raw(""));
                self.emitted_any = true;
            }
            out.extend(rendered);
        }

        if finished && !self.pending.is_empty() {
            let tail = std::mem::take(&mut self.pending);
            let rendered = self.stream.push_line(&tail);
            if !rendered.is_empty() && !self.emitted_any {
                out.push(Line::raw(""));
                self.emitted_any = true;
            }
            out.extend(rendered);
        }

        let preview = (!finished && !self.pending.is_empty())
            .then(|| self.stream.preview_line(&self.pending));
        (out, preview)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopening_a_followed_run_does_not_queue_another_subscription() {
        let (jobs, incoming) = mpsc::channel();
        let watch = Watch {
            jobs,
            stopped: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(Mutex::new(Progress::default())),
        };

        watch.follow("active".into(), "running".into()).unwrap();
        watch.follow("next".into(), "queued".into()).unwrap();
        watch.follow("active".into(), "running".into()).unwrap();

        assert_eq!(watch.status(), "running");
        assert_eq!(incoming.try_recv().unwrap().run_id, "active");
        assert_eq!(incoming.try_recv().unwrap().run_id, "next");
        assert!(matches!(
            incoming.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn redraws_only_at_complete_lines_or_message_boundaries() {
        let theme = Theme { color: false };
        let mut buf = TextBuffer::new(theme);

        let (lines, preview) = buf.push("First line\nSec", true, false);
        let texts: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(texts, ["", "• First line"]);
        let preview_str: String = preview
            .unwrap()
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(preview_str, "  Sec");

        let (lines2, preview2) = buf.push("ond line", false, false);
        assert!(lines2.is_empty());
        let preview2_str: String = preview2
            .unwrap()
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(preview2_str, "  Second line");

        let (lines3, preview3) = buf.push("", false, true);
        let texts3: Vec<String> = lines3
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(texts3, ["  Second line"]);
        assert!(preview3.is_none());
    }
}
