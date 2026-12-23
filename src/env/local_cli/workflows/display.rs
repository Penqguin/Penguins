//! Sanitization and single-line display formatters for decoded workflow results.

use super::{
    WorkflowActionOutcome, WorkflowListPage, WorkflowQuestion, WorkflowQuestionKind,
    WorkflowRunDetail, WorkflowRunSummary,
};
use crate::env::remote::sanitize_diagnostic;
use crate::one_line;

/// Strips ANSI CSI/OSC escapes and control chars, collapsing whitespace to one line.
pub fn sanitize_workflow_text(text: &str) -> String {
    let sanitized = sanitize_diagnostic(text, None);
    let (mut out, mut it) = (
        String::with_capacity(sanitized.len()),
        sanitized.chars().peekable(),
    );
    while let Some(ch) = it.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match it.peek().copied() {
            Some('[') => {
                it.next();
                it.by_ref().find(|c| ('@'..='~').contains(c));
            }
            Some(']') => {
                it.next();
                let mut e = false;
                for c in it.by_ref() {
                    if c == '\u{7}' || (e && c == '\\') {
                        break;
                    }
                    e = c == '\u{1b}';
                }
            }
            Some(_) => {
                it.next();
            }
            None => break,
        }
    }
    one_line(&out)
}

pub fn format_run_line(r: &WorkflowRunSummary) -> String {
    let title = opt_clean(r.title.as_deref()).unwrap_or_else(|| clean(&r.workflow));
    let tail = opt_clean(r.detail.as_deref()).map_or_else(String::new, |d| format!(" — {d}"));
    format!(
        "{} [{}] {} ({}@{}){tail}",
        clean(&r.run_id),
        r.status.as_str(),
        title,
        clean(&r.workflow),
        r.version
    )
}

pub fn format_list_lines(page: &WorkflowListPage) -> Vec<String> {
    if page.runs.is_empty() {
        return vec!["No workflow runs.".into()];
    }
    let mut out: Vec<String> = page.runs.iter().map(format_run_line).collect();
    if let Some(c) = &page.next_before {
        out.push(format!("More runs follow (--before {})", clean(c)));
    }
    out
}

pub fn format_detail_lines(d: &WorkflowRunDetail) -> Vec<String> {
    let mut out = vec![format_run_line(&d.run)];
    if d.run.pauses > 0 {
        out.push(format!("pauses: {}", d.run.pauses));
    }
    if let Some(ts) = opt_clean(d.run.resumes_at.as_deref()) {
        out.push(format!("resumesAt: {ts}"));
    }
    if let Some(res) = &d.run.result {
        out.push(format!("result: {}", clean(&res.to_string())));
    }
    for st in &d.steps {
        let tail = opt_clean(st.detail.as_deref()).map_or_else(String::new, |x| format!(" — {x}"));
        out.push(format!(
            "  - {} ({}) [{}] attempts={}{tail}",
            clean(&st.name),
            clean(&st.kind),
            st.status.as_str(),
            st.attempts
        ));
    }
    out
}

pub fn format_question_lines(qs: &[WorkflowQuestion]) -> Vec<String> {
    if qs.is_empty() {
        return vec!["No open workflow questions.".into()];
    }
    qs.iter()
        .map(|q| {
            let k = q
                .kind
                .or(q.request.kind)
                .map_or("unspecified", WorkflowQuestionKind::as_str);
            let ch = q
                .request
                .choices
                .iter()
                .map(|c| clean(c))
                .collect::<Vec<_>>()
                .join(" | ");
            let (r, n, t, ts) = (
                clean(&q.run_id),
                clean(&q.name),
                clean(&q.request.title),
                clean(&q.asked_at),
            );
            format!("{r} {n} [{k}] {t} ({ch}) askedAt={ts}")
        })
        .collect()
}

pub fn format_action_lines(o: &WorkflowActionOutcome) -> Vec<String> {
    let rid = o.run_id.as_deref().map(clean).unwrap_or_default();
    let wait = o
        .wait
        .as_deref()
        .map(|w| format!(":{}", clean(w)))
        .unwrap_or_default();
    let noop = if o.noop { " [no-op]" } else { "" };
    let state = if o.settled { "settled" } else { "pending" };
    let mut out = vec![format!(
        "workflow {} {rid}{wait}{noop} [{state}]",
        clean(&o.action)
    )];
    if let Some(a) = &o.signal_ack {
        out.push(format!(
            "signal: {} ({})",
            a.delivery.as_str(),
            clean(&a.signal_id)
        ));
    }
    if let Some(n) = opt_clean(o.stderr_notice.as_deref()) {
        out.push(format!("notice: {n}"));
    }
    let st = o
        .reconciled_show
        .as_ref()
        .map(|s| ("reconciled", s))
        .or_else(|| o.immediate.as_ref().map(|i| ("immediate", i)));
    if let Some((tag, d)) = st {
        out.push(format!("{tag}: {}", d.run.status.as_str()));
    }
    if let Some(e) = opt_clean(o.reconciliation_error.as_deref()) {
        out.push(format!("reconciliation warning: {e}"));
    }
    out
}

use sanitize_workflow_text as clean;

fn opt_clean(s: Option<&str>) -> Option<String> {
    s.map(clean).filter(|v| !v.is_empty())
}
