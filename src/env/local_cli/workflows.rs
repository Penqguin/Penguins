//! Typed L4 workflow operations, validation, decoders, and reconciliation (ADR-0016).
//!
//! Verified contract (`t3 v0.1.18-nightly.20261222.6640`):
//! - `signal` has no `--json` flag; prints plain text (`Delivered.` / `Already delivered.`).
//! - `list --limit N --json` returns a bare array on stdout and `--before <runId>` on stderr.
//! - `cancel`/`resume`/`withdraw` exit `0` with stderr notices on no-op; `withdraw`/`resume`
//!   return pre-transition snapshots requiring follow-up reads.
//! - Mutations never auto-retry. `signal` rechecks fresh `show` + `questions` for matching
//!   `runId`, `waiting` status, `name`, `askedAt`, and listed `choice`; unknown schemas fail closed.

mod decode;
mod display;

pub use decode::{
    classify_workflow_error, decode_detail_output, decode_list_output, decode_questions_output,
    decode_signal_ack, parse_next_before_cursor, validate_question_schema,
};
pub use display::{
    format_action_lines, format_detail_lines, format_list_lines, format_question_lines,
    format_run_line, sanitize_workflow_text,
};

use super::{LocalCliError, LocalCliOpKind};
use decode::scan_stderr_notice;
use display::sanitize_workflow_text as clean;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_ID_LEN: usize = 256;
const MAX_REASON_LEN: usize = 1024;
const MAX_JSON_INPUT_LEN: usize = 64 * 1024;
const MAX_LIST_LIMIT: u32 = 1000;

/// Raw output from executing one validated `t3 workflow ...` argv slice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRawOutput {
    pub exit_code: Option<i32>,
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Typed workflow CLI operations. Never carries arbitrary argv.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "args", rename_all = "snake_case")]
pub enum WorkflowOperation {
    List(WorkflowListQuery),
    Show(WorkflowShowQuery),
    Questions(WorkflowQuestionsQuery),
    Start(WorkflowStartRequest),
    Resume(WorkflowResumeRequest),
    Cancel(WorkflowCancelRequest),
    Withdraw(WorkflowWithdrawRequest),
    Signal(WorkflowSignalRequest),
}

impl WorkflowOperation {
    pub fn kind(&self) -> LocalCliOpKind {
        let mut_op = |k, t| LocalCliOpKind::Mutating {
            idempotency_key: k,
            reconcile_target: t,
        };
        match self {
            Self::List(_) | Self::Show(_) | Self::Questions(_) => LocalCliOpKind::ReadOnly,
            Self::Start(r) => mut_op(
                r.idempotency_key.clone(),
                format!("workflow:{}", r.workflow),
            ),
            Self::Resume(r) => mut_op(None, format!("workflow_run:{}", r.run_id)),
            Self::Cancel(r) => mut_op(None, format!("workflow_run:{}", r.run_id)),
            Self::Withdraw(r) => mut_op(None, format!("workflow_wait:{}:{}", r.run_id, r.wait)),
            Self::Signal(r) => mut_op(
                Some(r.signal_id.clone()),
                format!("workflow_wait:{}:{}", r.run_id, r.wait),
            ),
        }
    }
    pub fn is_mutating(&self) -> bool {
        matches!(self.kind(), LocalCliOpKind::Mutating { .. })
    }
    pub fn expects_json(&self) -> bool {
        !matches!(self, Self::Signal(_))
    }
    pub fn capability_name(&self) -> &'static str {
        match self {
            Self::List(_) => "list",
            Self::Show(_) => "show",
            Self::Questions(_) => "questions",
            Self::Start(_) => "start",
            Self::Resume(_) => "resume",
            Self::Cancel(_) => "cancel",
            Self::Withdraw(_) => "withdraw",
            Self::Signal(_) => "signal",
        }
    }
    pub fn label(&self) -> String {
        format!("t3 workflow {}", self.capability_name())
    }
    pub fn validate(&self) -> Result<(), LocalCliError> {
        self.args().map(|_| ())
    }

    /// Validates all fields and builds the exact `t3` argv slice (omitting `--json` for `signal`).
    pub fn args(&self) -> Result<Vec<String>, LocalCliError> {
        let mut a = wf_argv(&[self.capability_name()]);
        match self {
            Self::List(q) => {
                push_opt(&mut a, "--status", q.status.map(WorkflowRunStatus::as_str));
                push_opt_id(&mut a, "--tag", "tag", q.tag.as_deref())?;
                push_opt_id(&mut a, "--subject", "subject", q.subject.as_deref())?;
                if let Some(n) = q.limit {
                    if !(1..=MAX_LIST_LIMIT).contains(&n) {
                        return Err(invalid(format!("Invalid --limit `{n}`.")));
                    }
                    a.extend(["--limit".into(), n.to_string()]);
                }
                push_opt_id(&mut a, "--before", "before", q.before.as_deref())?;
            }
            Self::Show(q) => {
                id("run_id", &q.run_id)?;
                a.push(q.run_id.clone());
            }
            Self::Questions(q) => push_opt_id(&mut a, "--kind", "kind", q.kind.as_deref())?,
            Self::Start(r) => {
                id("workflow", &r.workflow)?;
                push_opt_id(
                    &mut a,
                    "--key",
                    "idempotency_key",
                    r.idempotency_key.as_deref(),
                )?;
                if let Some(t) = r.input_json.as_deref().map(str::trim) {
                    if t.is_empty() || t.len() > MAX_JSON_INPUT_LEN {
                        return Err(invalid("Invalid `input_json`."));
                    }
                    serde_json::from_str::<Value>(t)
                        .map_err(|e| invalid(format!("Invalid `input_json`: {e}")))?;
                    push_opt(&mut a, "--input", Some(t));
                }
                a.extend(["--json".into(), r.workflow.clone()]);
                return Ok(a);
            }
            Self::Resume(r) => {
                id("run_id", &r.run_id)?;
                a.push(r.run_id.clone());
            }
            Self::Cancel(r) => {
                id("run_id", &r.run_id)?;
                opt_reason(r.reason.as_deref())?;
                a.push(r.run_id.clone());
                push_opt(&mut a, "--reason", r.reason.as_deref());
            }
            Self::Withdraw(r) => {
                id("run_id", &r.run_id)?;
                id("wait", &r.wait)?;
                opt_reason(r.reason.as_deref())?;
                id("expected_asked_at", require_expected_asked_at(r)?)?;
                a.extend([
                    "--run".into(),
                    r.run_id.clone(),
                    "--wait".into(),
                    r.wait.clone(),
                ]);
                push_opt(&mut a, "--reason", r.reason.as_deref());
            }
            Self::Signal(r) => return r.args(),
        }
        a.push("--json".into());
        Ok(a)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowListQuery {
    #[serde(default)]
    pub status: Option<WorkflowRunStatus>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub before: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowShowQuery {
    pub run_id: String,
}
impl WorkflowShowQuery {
    pub fn new(run_id: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowQuestionsQuery {
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowStartRequest {
    pub workflow: String,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub input_json: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowResumeRequest {
    pub run_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowCancelRequest {
    pub run_id: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowWithdrawRequest {
    pub run_id: String,
    pub wait: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub expected_asked_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowSignalRequest {
    pub run_id: String,
    pub wait: String,
    pub asked_at: String,
    pub choice: String,
    pub signal_id: String,
}

impl WorkflowSignalRequest {
    /// Builds a signal request for a validated question choice with a deterministic signal ID.
    pub fn for_question(
        env_id: &str,
        q: &WorkflowQuestion,
        choice: impl Into<String>,
    ) -> Result<Self, LocalCliError> {
        validate_question_schema(q)?;
        let choice = choice.into();
        if !q.request.choices.iter().any(|c| c == &choice) {
            return Err(rejected(format!("Invalid choice `{}`.", clean(&choice))));
        }
        let signal_id = deterministic_signal_id(env_id, &q.run_id, &q.name, &q.asked_at, &choice);
        let r = Self {
            run_id: q.run_id.clone(),
            wait: q.name.clone(),
            asked_at: q.asked_at.clone(),
            choice,
            signal_id,
        };
        r.validate()?;
        Ok(r)
    }
    pub fn validate(&self) -> Result<(), LocalCliError> {
        id("run_id", &self.run_id)?;
        id("wait", &self.wait)?;
        id("asked_at", &self.asked_at)?;
        check_choice(&self.choice)?;
        id("signal_id", &self.signal_id)
    }
    /// Exact argv for `t3 workflow signal`. Intentionally omits `--json`.
    pub fn args(&self) -> Result<Vec<String>, LocalCliError> {
        self.validate()?;
        let p = serde_json::json!({ "choice": self.choice }).to_string();
        Ok(wf_argv(&[
            "signal",
            "--run",
            &self.run_id,
            "--wait",
            &self.wait,
            "--id",
            &self.signal_id,
            &p,
        ]))
    }
}

/// Stable, platform-independent, length-prefixed deterministic signal ID.
pub fn deterministic_signal_id(env: &str, run: &str, wait: &str, ts: &str, choice: &str) -> String {
    let (mut a, mut b) = (0xcbf2_9ce4_8422_2325u64, 0x8422_2325_cbf2_9ce4u64);
    for p in [env, run, wait, ts, choice] {
        for x in (p.len() as u64).to_le_bytes().into_iter().chain(p.bytes()) {
            a = (a ^ u64::from(x)).wrapping_mul(0x0100_0000_01b3);
            b = (b ^ u64::from(x))
                .rotate_left(7)
                .wrapping_mul(0x9e37_79b1_85eb_ca87);
        }
        a = (a ^ 0xff).wrapping_mul(0x0100_0000_01b3);
        b = (b ^ 0xa5a5_a5a5_a5a5_a5a5).wrapping_mul(0xc2b2_ae3d_27d4_eb4f);
    }
    format!("pgw-{a:016x}{b:016x}")
}

macro_rules! str_enum {
    ($name:ident { $($var:ident => $str:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($var,)+ }
        impl $name { pub fn as_str(self) -> &'static str { match self { $(Self::$var => $str,)+ } } }
    };
}
str_enum!(WorkflowRunStatus { Running => "running", Waiting => "waiting", Paused => "paused", Completed => "completed", Stopped => "stopped", Cancelled => "cancelled", Failed => "failed" });
str_enum!(WorkflowStepStatus { Pending => "pending", Running => "running", Paused => "paused", Completed => "completed", Failed => "failed", Cancelled => "cancelled", Skipped => "skipped" });
str_enum!(WorkflowQuestionKind { Approval => "approval" });
str_enum!(WorkflowSignalDelivery { Delivered => "delivered", AlreadyDelivered => "already_delivered" });

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunSummary {
    pub run_id: String,
    pub workflow: String,
    pub version: u64,
    pub title: Option<String>,
    pub status: WorkflowRunStatus,
    pub detail: Option<String>,
    pub result: Option<Value>,
    pub pauses: u64,
    pub retired: bool,
    pub resumes_at: Option<String>,
    pub parent_run_id: Option<String>,
    pub parent_step: Option<String>,
    pub started_at: String,
    pub updated_at: String,
    pub ended_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStepRecord {
    pub name: String,
    pub kind: String,
    pub status: WorkflowStepStatus,
    pub attempts: u64,
    pub detail: Option<String>,
    pub thread_id: Option<String>,
    pub environment_id: Option<String>,
    pub result: Option<Value>,
    pub said: Option<Value>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunDetail {
    pub run: WorkflowRunSummary,
    pub steps: Vec<WorkflowStepRecord>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkflowListPage {
    pub runs: Vec<WorkflowRunSummary>,
    #[serde(default)]
    pub next_before: Option<String>,
    #[serde(default)]
    pub notices: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowQuestionRequest {
    pub title: String,
    pub choices: Vec<String>,
    #[serde(default)]
    pub kind: Option<WorkflowQuestionKind>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowQuestion {
    pub run_id: String,
    pub name: String,
    pub request: WorkflowQuestionRequest,
    #[serde(default)]
    pub kind: Option<WorkflowQuestionKind>,
    pub asked_at: String,
    #[serde(default)]
    pub thread: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowSignalAck {
    pub signal_id: String,
    pub delivery: WorkflowSignalDelivery,
    #[serde(default)]
    pub notice: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowActionOutcome {
    pub action: String,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub wait: Option<String>,
    pub noop: bool,
    #[serde(default)]
    pub stderr_notice: Option<String>,
    #[serde(default)]
    pub immediate: Option<WorkflowRunDetail>,
    #[serde(default)]
    pub signal_ack: Option<WorkflowSignalAck>,
    #[serde(default)]
    pub reconciled_show: Option<WorkflowRunDetail>,
    #[serde(default)]
    pub reconciled_questions: Option<Vec<WorkflowQuestion>>,
    pub reconciled: bool,
    #[serde(default)]
    pub reconciliation_error: Option<String>,
    pub settled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum WorkflowResult {
    List(WorkflowListPage),
    Show(Box<WorkflowRunDetail>),
    Questions(Vec<WorkflowQuestion>),
    Action(Box<WorkflowActionOutcome>),
}

/// Executes a typed workflow operation via an injected runner callback (no auto-retry).
pub fn run_workflow_operation<F>(
    op: &WorkflowOperation,
    mut run: F,
) -> Result<WorkflowResult, LocalCliError>
where
    F: FnMut(&[String]) -> Result<WorkflowRawOutput, LocalCliError>,
{
    let argv = op.args()?;
    let (rid, wait, noop_msg, with_qs, exp_ts, choice) = match op {
        WorkflowOperation::List(_) => {
            let o = exec(&argv, &mut run)?;
            return decode_list_output(&o.stdout, &o.stderr).map(WorkflowResult::List);
        }
        WorkflowOperation::Show(q) => {
            return fetch_show(&q.run_id, &mut run).map(|d| WorkflowResult::Show(Box::new(d)));
        }
        WorkflowOperation::Questions(_) => {
            return decode_questions_output(&exec(&argv, &mut run)?.stdout)
                .map(WorkflowResult::Questions);
        }
        WorkflowOperation::Start(_) => (None, None, None, false, None, None),
        WorkflowOperation::Resume(r) => (
            Some(&*r.run_id),
            None,
            Some("nothing to resume"),
            false,
            None,
            None,
        ),
        WorkflowOperation::Cancel(r) => (
            Some(&*r.run_id),
            None,
            Some("nothing to cancel"),
            true,
            None,
            None,
        ),
        WorkflowOperation::Withdraw(r) => (
            Some(&*r.run_id),
            Some(&*r.wait),
            Some("nothing to withdraw"),
            true,
            Some(require_expected_asked_at(r)?),
            None,
        ),
        WorkflowOperation::Signal(r) => (
            Some(&*r.run_id),
            Some(&*r.wait),
            None,
            true,
            Some(&*r.asked_at),
            Some(r),
        ),
    };
    if let (Some(r), Some(w), Some(ts)) = (rid, wait, exp_ts) {
        recheck_question(r, w, ts, choice.map(|s| &*s.choice), &mut run)?;
    }
    let raw = exec(&argv, &mut run)?;
    let (target, imm, signal_ack, noop, stderr_notice) = if let Some(req) = choice {
        let ack = match decode_signal_ack(&req.signal_id, &raw.stdout, &raw.stderr) {
            Ok(ack) => ack,
            Err(err) => {
                return Err(unconfirmed_after_exec(
                    op.capability_name(),
                    Some(&req.run_id),
                    true,
                    &err.to_string(),
                    &mut run,
                ));
            }
        };
        let n = ack.notice.clone();
        let np = ack.delivery == WorkflowSignalDelivery::AlreadyDelivered;
        (req.run_id.clone(), None, Some(ack), np, n)
    } else {
        let imm = match decode_detail_output(&raw.stdout) {
            Ok(imm) => imm,
            Err(err) => {
                return Err(unconfirmed_after_exec(
                    op.capability_name(),
                    rid,
                    with_qs,
                    &err.to_string(),
                    &mut run,
                ));
            }
        };
        if let Some(expected_rid) = rid
            && imm.run.run_id != expected_rid
        {
            let detail = format!(
                "returned runId `{}` instead of `{}`",
                clean(&imm.run.run_id),
                clean(expected_rid),
            );
            return Err(unconfirmed_after_exec(
                op.capability_name(),
                Some(expected_rid),
                with_qs,
                &detail,
                &mut run,
            ));
        }
        let target = rid.unwrap_or(&imm.run.run_id).to_owned();
        let (n, np) = scan_stderr_notice(&raw.stderr, noop_msg);
        (target, Some(imm), None, np, n)
    };
    let (reconciled_show, reconciled_questions, reconciliation_error) =
        reconcile(&target, with_qs, &mut run);
    let reconciled = reconciled_show.is_some() && (!with_qs || reconciled_questions.is_some());
    let s = reconciled_show.as_ref().map(|d| d.run.status);
    let q = reconciled_questions.as_deref();
    let settled = match op {
        WorkflowOperation::Signal(r) => {
            reconciled && !has_q(q, &r.run_id, &r.wait, Some(&r.asked_at))
        }
        WorkflowOperation::Start(_) => s.is_some(),
        WorkflowOperation::Resume(_) => s.is_some_and(|st| st != WorkflowRunStatus::Paused),
        WorkflowOperation::Cancel(_) => {
            s == Some(WorkflowRunStatus::Cancelled)
                && q.is_some_and(|l| !l.iter().any(|x| x.run_id == target))
        }
        WorkflowOperation::Withdraw(r) => {
            reconciled && !has_q(q, &r.run_id, &r.wait, r.expected_asked_at.as_deref())
        }
        _ => reconciled,
    };
    Ok(WorkflowResult::Action(Box::new(WorkflowActionOutcome {
        action: op.capability_name().into(),
        run_id: Some(target),
        wait: wait.map(str::to_owned),
        noop,
        stderr_notice,
        immediate: imm,
        signal_ack,
        reconciled_show,
        reconciled_questions,
        reconciled,
        reconciliation_error,
        settled,
    })))
}

fn has_q(qs: Option<&[WorkflowQuestion]>, rid: &str, wait: &str, ts: Option<&str>) -> bool {
    qs.is_some_and(|l| {
        l.iter()
            .any(|q| q.run_id == rid && q.name == wait && ts.is_none_or(|t| q.asked_at == t))
    })
}

fn recheck_question<F>(
    rid: &str,
    w: &str,
    ts: &str,
    ch: Option<&str>,
    run: &mut F,
) -> Result<(), LocalCliError>
where
    F: FnMut(&[String]) -> Result<WorkflowRawOutput, LocalCliError>,
{
    let show = fetch_show(rid, run)?;
    if show.run.status != WorkflowRunStatus::Waiting {
        return Err(rejected(format!(
            "Run `{}` stale ({}).",
            clean(rid),
            show.run.status.as_str()
        )));
    }
    let qs = decode_questions_output(&exec(&wf_argv(&["questions", "--json"]), run)?.stdout)?;
    let mut hits = qs.into_iter().filter(|q| q.run_id == rid && q.name == w);
    let q = hits
        .next()
        .ok_or_else(|| rejected(format!("Question `{}` missing.", clean(w))))?;
    if hits.next().is_some() {
        return Err(unsupported(format!("Ambiguous `{}`.", clean(w))));
    }
    if q.asked_at != ts {
        return Err(rejected(format!("Question `{}` changed.", clean(w))));
    }
    if let Some(c) = ch
        && !q.request.choices.iter().any(|x| x == c)
    {
        return Err(rejected(format!("Invalid choice `{}`.", clean(c))));
    }
    Ok(())
}

fn fetch_show<F: FnMut(&[String]) -> Result<WorkflowRawOutput, LocalCliError>>(
    rid: &str,
    run: &mut F,
) -> Result<WorkflowRunDetail, LocalCliError> {
    let argv = WorkflowOperation::Show(WorkflowShowQuery::new(rid)).args()?;
    let detail = decode_detail_output(&exec(&argv, run)?.stdout)?;
    if detail.run.run_id != rid {
        return Err(pe(format!(
            "Show returned runId `{}` instead of `{}`.",
            clean(&detail.run.run_id),
            clean(rid),
        )));
    }
    Ok(detail)
}

fn reconcile<F: FnMut(&[String]) -> Result<WorkflowRawOutput, LocalCliError>>(
    rid: &str,
    with_qs: bool,
    run: &mut F,
) -> (
    Option<WorkflowRunDetail>,
    Option<Vec<WorkflowQuestion>>,
    Option<String>,
) {
    let mut errs = Vec::new();
    let show = fetch_show(rid, run)
        .map_err(|e| errs.push(format!("show: {}", clean(&e.to_string()))))
        .ok();
    let qs = with_qs
        .then(|| {
            exec(&wf_argv(&["questions", "--json"]), run)
                .and_then(|o| decode_questions_output(&o.stdout))
                .map_err(|e| errs.push(format!("questions: {}", clean(&e.to_string()))))
                .ok()
        })
        .flatten();
    (show, qs, (!errs.is_empty()).then(|| errs.join("; ")))
}

fn unconfirmed_after_exec<F: FnMut(&[String]) -> Result<WorkflowRawOutput, LocalCliError>>(
    action: &str,
    known_rid: Option<&str>,
    with_qs: bool,
    detail: &str,
    run: &mut F,
) -> LocalCliError {
    let mut msg = format!(
        "Workflow {} exited successfully with invalid output: {}",
        clean(action),
        clean(detail)
    );
    if let Some(target) = known_rid {
        let (show, qs, err) = reconcile(target, with_qs, run);
        let mut parts = Vec::new();
        if let Some(d) = show {
            parts.push(format!("status={}", d.run.status.as_str()));
        }
        if let Some(list) = qs {
            let open = list.iter().filter(|q| q.run_id == target).count();
            parts.push(format!("open_questions={open}"));
        }
        if let Some(e) = err {
            parts.push(format!("reconcile_error={}", clean(&e)));
        }
        if !parts.is_empty() {
            msg.push_str(&format!(
                " (reconciled {}: {})",
                clean(target),
                parts.join(", ")
            ));
        }
    }
    LocalCliError::Unconfirmed { reason: msg }
}

fn exec<F: FnMut(&[String]) -> Result<WorkflowRawOutput, LocalCliError>>(
    argv: &[String],
    run: &mut F,
) -> Result<WorkflowRawOutput, LocalCliError> {
    let out = run(argv)?;
    if out.success {
        Ok(out)
    } else {
        Err(classify_workflow_error(
            out.exit_code,
            &out.stderr,
            &out.stdout,
        ))
    }
}

fn wf_argv(rest: &[&str]) -> Vec<String> {
    ["workflow"]
        .into_iter()
        .chain(rest.iter().copied())
        .map(str::to_owned)
        .collect()
}
fn push_opt_id(
    a: &mut Vec<String>,
    fl: &str,
    f: &str,
    v: Option<&str>,
) -> Result<(), LocalCliError> {
    if let Some(s) = v {
        id(f, s)?;
        a.extend([fl.into(), s.into()]);
    }
    Ok(())
}
fn push_opt(a: &mut Vec<String>, flag: &str, val: Option<&str>) {
    if let Some(v) = val {
        a.extend([flag.into(), v.into()]);
    }
}
fn validate_run(r: &WorkflowRunSummary) -> Result<(), LocalCliError> {
    id("run_id", &r.run_id)?;
    id("workflow", &r.workflow)?;
    id("started_at", &r.started_at)?;
    id("updated_at", &r.updated_at)
}
fn require_expected_asked_at(r: &WorkflowWithdrawRequest) -> Result<&str, LocalCliError> {
    r.expected_asked_at
        .as_deref()
        .ok_or_else(|| invalid("Missing `expected_asked_at` for withdraw."))
}
fn check_str(f: &str, v: &str, max: usize, no_ws: bool) -> Result<(), LocalCliError> {
    let bad = v.trim().is_empty()
        || v.len() > max
        || (f != "choice" && v.starts_with('-'))
        || v.chars()
            .any(|c| c.is_control() || (no_ws && c.is_whitespace()));
    if bad {
        Err(invalid(format!("Invalid `{f}`.")))
    } else {
        Ok(())
    }
}
fn id(f: &str, v: &str) -> Result<(), LocalCliError> {
    check_str(f, v, MAX_ID_LEN, true)
}
fn opt_reason(r: Option<&str>) -> Result<(), LocalCliError> {
    r.map_or(Ok(()), |s| check_str("reason", s, MAX_REASON_LEN, false))
}
fn check_choice(c: &str) -> Result<(), LocalCliError> {
    check_str("choice", c, MAX_ID_LEN, false)
}
fn invalid(r: impl Into<String>) -> LocalCliError {
    LocalCliError::InvalidInput { reason: r.into() }
}
fn rejected(r: impl Into<String>) -> LocalCliError {
    LocalCliError::Rejected {
        exit_code: None,
        reason: r.into(),
    }
}
fn unsupported(r: impl Into<String>) -> LocalCliError {
    LocalCliError::Unsupported { reason: r.into() }
}
fn pe(r: impl Into<String>) -> LocalCliError {
    LocalCliError::ParseError { reason: r.into() }
}
