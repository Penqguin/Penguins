//! Read-only, scrollable `/usage` modal displaying Limits, Tokens, and Cost (L2, ADR-0016).

use super::{ModalOutcome, ModalResult};
use crate::env::capabilities::EnvironmentCapabilities;
use crate::env::local_cli::{
    UsageCostReport, UsageKind, UsageLimitsReport, UsageReport, UsageTokensReport,
    format_token_count,
};
use crate::one_line;
use crate::theme::{Theme, truncate_to_width};
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use std::cell::Cell;

pub struct UsageModal {
    pub env_id: String,
    active_tab: UsageKind,
    since: Option<String>,
    until: Option<String>,
    capabilities: EnvironmentCapabilities,
    report: Option<UsageReport>,
    loading: bool,
    error: Option<String>,
    active_job_id: Option<u64>,
    scroll: usize,
    last_max_scroll: Cell<usize>,
    last_page_height: Cell<usize>,
}

impl UsageModal {
    pub fn new(
        env_id: String,
        active_tab: UsageKind,
        since: Option<String>,
        until: Option<String>,
        capabilities: EnvironmentCapabilities,
    ) -> Self {
        Self {
            env_id,
            active_tab,
            since,
            until,
            capabilities,
            report: None,
            loading: false,
            error: None,
            active_job_id: None,
            scroll: 0,
            last_max_scroll: Cell::new(0),
            last_page_height: Cell::new(8),
        }
    }

    pub fn active_tab(&self) -> UsageKind {
        self.active_tab
    }

    pub fn since(&self) -> Option<&str> {
        self.since.as_deref()
    }

    pub fn until(&self) -> Option<&str> {
        self.until.as_deref()
    }

    pub fn active_job_id(&self) -> Option<u64> {
        self.active_job_id
    }

    pub fn scroll_offset(&self) -> usize {
        self.scroll
    }

    pub fn set_capabilities(&mut self, capabilities: EnvironmentCapabilities) {
        self.capabilities = capabilities;
    }

    pub fn set_loading(&mut self, job_id: Option<u64>) {
        self.loading = true;
        self.error = None;
        self.active_job_id = job_id;
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn error_message(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn set_report(&mut self, kind: UsageKind, report: UsageReport) {
        if kind != self.active_tab {
            return;
        }
        self.loading = false;
        self.error = None;
        self.active_job_id = None;
        self.report = Some(report);
        self.scroll = 0;
    }

    pub fn set_report_for_job(
        &mut self,
        job_id: u64,
        kind: UsageKind,
        report: UsageReport,
    ) -> bool {
        if self.active_job_id != Some(job_id) || kind != self.active_tab {
            return false;
        }
        self.set_report(kind, report);
        true
    }

    pub fn set_error_for_job(&mut self, job_id: u64, message: impl Into<String>) -> bool {
        if self.active_job_id != Some(job_id) {
            return false;
        }
        self.set_error(message);
        true
    }

    pub fn set_error(&mut self, message: impl Into<String>) {
        self.loading = false;
        self.active_job_id = None;
        self.error = Some(message.into());
        self.scroll = 0;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ModalOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => ModalOutcome::Cancel,
            KeyCode::Char('c') if ctrl => ModalOutcome::Cancel,
            KeyCode::Tab if !shift => self.switch_tab(self.active_tab.next()),
            KeyCode::BackTab => self.switch_tab(self.active_tab.prev()),
            KeyCode::Tab => self.switch_tab(self.active_tab.prev()),
            KeyCode::Right | KeyCode::Char('l') => self.switch_tab(self.active_tab.next()),
            KeyCode::Left | KeyCode::Char('h') => self.switch_tab(self.active_tab.prev()),
            KeyCode::Char('1') => self.switch_tab(UsageKind::Limits),
            KeyCode::Char('2') => self.switch_tab(UsageKind::Tokens),
            KeyCode::Char('3') => self.switch_tab(UsageKind::Cost),
            KeyCode::Char('r') => {
                self.loading = true;
                self.error = None;
                self.active_job_id = None;
                self.scroll = 0;
                ModalOutcome::Submit(self.request_for_active())
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll_by(1);
                ModalOutcome::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll = self.scroll.saturating_sub(1);
                ModalOutcome::Continue
            }
            KeyCode::PageDown => {
                self.scroll_by(self.last_page_height.get().max(1));
                ModalOutcome::Continue
            }
            KeyCode::PageUp => {
                self.scroll = self
                    .scroll
                    .saturating_sub(self.last_page_height.get().max(1));
                ModalOutcome::Continue
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.scroll = 0;
                ModalOutcome::Continue
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.scroll = self.last_max_scroll.get();
                ModalOutcome::Continue
            }
            _ => ModalOutcome::Continue,
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent, _popup: Rect) -> ModalOutcome {
        match mouse.kind {
            MouseEventKind::ScrollDown => self.scroll_by(3),
            MouseEventKind::ScrollUp => self.scroll = self.scroll.saturating_sub(3),
            _ => {}
        }
        ModalOutcome::Continue
    }

    fn switch_tab(&mut self, next: UsageKind) -> ModalOutcome {
        self.active_tab = next;
        self.report = None;
        self.error = None;
        self.active_job_id = None;
        self.loading = true;
        self.scroll = 0;
        ModalOutcome::Submit(self.request_for_active())
    }

    fn request_for_active(&self) -> ModalResult {
        let (since, until) = if self.active_tab == UsageKind::Limits {
            (None, None)
        } else {
            (self.since.clone(), self.until.clone())
        };
        ModalResult::UsageRequest {
            kind: self.active_tab,
            since,
            until,
        }
    }

    fn scroll_by(&mut self, delta: usize) {
        let max_scroll = self.last_max_scroll.get();
        let next = self.scroll.saturating_add(delta);
        self.scroll = if max_scroll == 0 {
            next
        } else {
            next.min(max_scroll)
        };
    }

    pub fn render(&self, area: Rect, frame: &mut Frame<'_>, theme: Theme) {
        let title = format!(" Usage ({}) ", one_line(&self.env_id));
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.accent())
            .title(Span::styled(title, theme.accent_bold()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width < 12 {
            return;
        }

        let has_mismatch = self.capabilities.version_mismatch;
        let [tab_area, banner_area, body_area, hint_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(u16::from(has_mismatch)),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        let tabs_text = UsageKind::ALL
            .iter()
            .map(|kind| {
                if *kind == self.active_tab {
                    format!("[{}]", kind.label())
                } else {
                    format!(" {} ", kind.label())
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        frame.render_widget(
            Paragraph::new(truncate_to_width(&tabs_text, tab_area.width as usize))
                .style(theme.bold()),
            tab_area,
        );

        if has_mismatch && let Some(banner) = self.capabilities.mismatch_banner() {
            frame.render_widget(
                Paragraph::new(truncate_to_width(&banner, banner_area.width as usize))
                    .style(theme.warning_bold()),
                banner_area,
            );
        }

        let body_lines = self.build_body_lines(body_area.width as usize, theme);
        let view_h = body_area.height as usize;
        let max_scroll = body_lines.len().saturating_sub(view_h);
        self.last_max_scroll.set(max_scroll);
        self.last_page_height.set(view_h.max(1));
        let clamped_scroll = self.scroll.min(max_scroll);
        let visible: Vec<Line<'static>> = body_lines
            .into_iter()
            .skip(clamped_scroll)
            .take(view_h)
            .collect();
        frame.render_widget(Paragraph::new(visible), body_area);

        let hint = if self.active_tab == UsageKind::Limits {
            "Tab/←→ view · ↑↓ scroll · r refresh · Esc close · cached"
        } else if self.active_tab == UsageKind::Cost {
            "Tab/←→ view · ↑↓ scroll · r refresh · Esc close · est. API"
        } else {
            "Tab/←→ view · ↑↓ scroll · r refresh · Esc close"
        };
        frame.render_widget(
            Paragraph::new(truncate_to_width(hint, hint_area.width as usize)).style(theme.dim()),
            hint_area,
        );
    }

    fn build_body_lines(&self, width: usize, theme: Theme) -> Vec<Line<'static>> {
        let trunc = |text: &str| truncate_to_width(text, width);
        let mut lines = vec![Line::styled(
            trunc(self.active_tab.disclaimer()),
            theme.dim(),
        )];
        if self.active_tab != UsageKind::Limits && (self.since.is_some() || self.until.is_some()) {
            let range = format!(
                "Range: {} .. {}",
                self.since.as_deref().unwrap_or("today"),
                self.until.as_deref().unwrap_or("today")
            );
            lines.push(Line::styled(trunc(&range), theme.dim()));
        }
        lines.push(Line::raw(""));

        if let Some(err) = &self.error {
            lines.push(Line::styled(trunc("Unavailable:"), theme.warning_bold()));
            for part in wrap_simple(&one_line(err), width.max(10)) {
                lines.push(Line::raw(part));
            }
            return lines;
        }
        if self.loading {
            lines.push(Line::styled(
                trunc("Loading usage from local T3 CLI..."),
                theme.accent(),
            ));
            return lines;
        }
        let Some(report) = &self.report else {
            lines.push(Line::styled(trunc("No usage data loaded."), theme.dim()));
            return lines;
        };

        match report {
            UsageReport::Limits(r) => render_limits_lines(r, width, theme, &mut lines),
            UsageReport::Tokens(r) => render_tokens_lines(r, width, theme, &mut lines),
            UsageReport::Cost(r) => render_cost_lines(r, width, theme, &mut lines),
        }
        lines
    }
}

fn render_limits_lines(
    report: &UsageLimitsReport,
    width: usize,
    theme: Theme,
    lines: &mut Vec<Line<'static>>,
) {
    let trunc = |text: &str| truncate_to_width(text, width);
    let read_at = report.read_at.as_deref().unwrap_or("unknown");
    let cache_tag = if report.cached { "cached" } else { "live" };
    lines.push(Line::styled(
        trunc(&format!("Read at: {} ({cache_tag})", one_line(read_at))),
        theme.dim(),
    ));
    if report.accounts.is_empty() {
        lines.push(Line::raw("No accounts reported."));
        return;
    }
    for acc in &report.accounts {
        lines.push(Line::raw(""));
        let name = if acc.display_name.is_empty() {
            &acc.driver
        } else {
            &acc.display_name
        };
        let plan = acc
            .plan
            .as_deref()
            .map(|p| format!(" · {}", one_line(p)))
            .unwrap_or_default();
        lines.push(Line::styled(
            trunc(&format!("{}{plan}", one_line(name))),
            theme.bold(),
        ));
        if let Some(email) = &acc.email {
            lines.push(Line::styled(trunc(&one_line(email)), theme.dim()));
        }
        if let Some(checked) = &acc.limits.checked_at {
            lines.push(Line::styled(
                trunc(&format!("Checked: {}", one_line(checked))),
                theme.dim(),
            ));
        }
        for win in &acc.limits.windows {
            let label = if win.label.is_empty() {
                &win.id
            } else {
                &win.label
            };
            let rem = win
                .remaining_percent
                .map(|r| format!(" ({r:.0}% left)"))
                .unwrap_or_default();
            let reset = win
                .resets_at
                .as_deref()
                .map(|r| format!(" · resets {}", one_line(r)))
                .unwrap_or_default();
            lines.push(Line::raw(trunc(&format!(
                "  {}: {:.0}% used{rem}{reset}",
                one_line(label),
                win.used_percent
            ))));
        }
        if let Some(credits) = &acc.limits.reset_credits {
            let exp = credits
                .next_expires_at
                .as_deref()
                .map(|e| format!(" (next exp {})", one_line(e)))
                .unwrap_or_default();
            lines.push(Line::raw(trunc(&format!(
                "  Reset credits: {}{exp}",
                credits.available_count
            ))));
        }
    }
    if !report.notices.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::styled("Notices:", theme.bold()));
        for notice in &report.notices {
            let text = notice
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| notice.to_string());
            lines.push(Line::raw(trunc(&format!("  - {}", one_line(&text)))));
        }
    }
}

fn render_tokens_lines(
    report: &UsageTokensReport,
    width: usize,
    theme: Theme,
    lines: &mut Vec<Line<'static>>,
) {
    let trunc = |text: &str| truncate_to_width(text, width);
    let since = report.since_day.as_deref().unwrap_or("today");
    let until = report.until_day.as_deref().unwrap_or("today");
    lines.push(Line::styled(
        trunc(&format!(
            "Window: {} .. {}",
            one_line(since),
            one_line(until)
        )),
        theme.dim(),
    ));
    lines.push(Line::styled(
        trunc(&format!(
            "Total: {} ({} in · {} cached · {} out · {} reason)",
            format_token_count(report.total_tokens),
            format_token_count(report.totals.uncached_input_tokens),
            format_token_count(report.totals.cached_input_tokens),
            format_token_count(report.totals.output_tokens),
            format_token_count(report.totals.reasoning_tokens),
        )),
        theme.bold(),
    ));
    lines.push(Line::raw(""));
    if report.buckets.is_empty() {
        lines.push(Line::raw("No token buckets for this range."));
        return;
    }
    for bucket in &report.buckets {
        let total = bucket
            .totals
            .uncached_input_tokens
            .saturating_add(bucket.totals.cached_input_tokens)
            .saturating_add(bucket.totals.cache_creation_tokens)
            .saturating_add(bucket.totals.output_tokens);
        lines.push(Line::raw(trunc(&format!(
            "{}  {}/{}  {}",
            one_line(&bucket.day),
            one_line(&bucket.provider),
            one_line(&bucket.model),
            format_token_count(total)
        ))));
        lines.push(Line::styled(
            trunc(&format!(
                "  in {} · cache {} · out {} · reason {}",
                format_token_count(bucket.totals.uncached_input_tokens),
                format_token_count(bucket.totals.cached_input_tokens),
                format_token_count(bucket.totals.output_tokens),
                format_token_count(bucket.totals.reasoning_tokens),
            )),
            theme.dim(),
        ));
    }
}

fn render_cost_lines(
    report: &UsageCostReport,
    width: usize,
    theme: Theme,
    lines: &mut Vec<Line<'static>>,
) {
    let trunc = |text: &str| truncate_to_width(text, width);
    let since = report.since_day.as_deref().unwrap_or("today");
    let until = report.until_day.as_deref().unwrap_or("today");
    lines.push(Line::styled(
        trunc(&format!(
            "Window: {} .. {}",
            one_line(since),
            one_line(until)
        )),
        theme.dim(),
    ));
    let kind = report.cost_kind.as_deref().unwrap_or("api-equivalent");
    lines.push(Line::styled(
        trunc(&format!(
            "Estimated ({}): ${:.2}",
            one_line(kind),
            report.cost_usd
        )),
        theme.bold(),
    ));
    if let Some(savings) = report.cache_savings_usd {
        let status = report
            .cache_savings_status
            .as_deref()
            .map(|s| format!(" ({})", one_line(s)))
            .unwrap_or_default();
        lines.push(Line::styled(
            trunc(&format!("Cache savings: ${savings:.2}{status}")),
            theme.dim(),
        ));
    }
    if let Some(unpriced) = report.unpriced_records
        && unpriced > 0
    {
        lines.push(Line::styled(
            trunc(&format!("Unpriced records: {unpriced}")),
            theme.warning_bold(),
        ));
    }
    lines.push(Line::raw(""));
    if report.buckets.is_empty() {
        lines.push(Line::raw("No cost buckets for this range."));
        return;
    }
    for bucket in &report.buckets {
        let cost_label = bucket
            .cost_usd
            .map(|c| format!("${c:.2}"))
            .unwrap_or_else(|| "unpriced".into());
        let src = bucket
            .cost_source
            .as_deref()
            .map(|s| format!(" ({})", one_line(s)))
            .unwrap_or_default();
        lines.push(Line::raw(trunc(&format!(
            "{}  {}/{}  {cost_label}{src}",
            one_line(&bucket.day),
            one_line(&bucket.provider),
            one_line(&bucket.model),
        ))));
    }
}

fn wrap_simple(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_owned()];
    }
    textwrap::wrap(text, width)
        .into_iter()
        .map(|s| s.into_owned())
        .collect()
}
