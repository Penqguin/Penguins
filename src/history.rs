use crate::live::{ActivityItem, ActivityKind};
use crate::markdown;
use crate::requests::Request;
use crate::theme::{Theme, display_width, truncate_to_width};
use crate::{one_line, terminal_text};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

pub struct SessionHeaderMeta<'a> {
    pub model: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub runtime_mode: Option<&'a str>,
    pub directory: &'a str,
    pub branch: Option<&'a str>,
    pub thread_title: Option<&'a str>,
    pub thread_status: Option<&'a str>,
    pub project_open: bool,
}

pub struct StatusCardMeta<'a> {
    pub project_name: &'a str,
    pub project_root: &'a str,
    pub branch: Option<&'a str>,
    pub thread_title: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub status: &'a str,
    pub model: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub runtime_mode: Option<&'a str>,
    pub activity_count: usize,
    pub queued_count: usize,
    pub pending_requests: usize,
}

pub fn shorten_path(path: &str) -> String {
    if let Some(home) = std::env::home_dir()
        && let Some(home_str) = home.to_str()
        && let Some(rest) = path.strip_prefix(home_str)
    {
        if rest.is_empty() {
            return "~".to_owned();
        }
        if rest.starts_with('/') {
            return format!("~{rest}");
        }
    }
    path.to_owned()
}

pub fn relative_path(path: &str, project_root: &str) -> String {
    let clean_root = project_root.trim_end_matches('/');
    if let Some(rest) = path.strip_prefix(clean_root)
        && let Some(rel) = rest.strip_prefix('/')
    {
        return rel.to_owned();
    }
    shorten_path(path)
}

fn box_card(rows: Vec<Vec<Span<'static>>>, width: usize, theme: Theme) -> Vec<Line<'static>> {
    let box_width = width.saturating_sub(2).clamp(30, 72);
    let inner = box_width.saturating_sub(4);
    let border = theme.border();
    let rule = "─".repeat(box_width.saturating_sub(2));

    let mut out = Vec::with_capacity(rows.len() + 2);
    out.push(Line::from(vec![Span::styled(format!("╭{rule}╮"), border)]));

    for row in rows {
        let mut line_spans = vec![Span::styled("│ ", border)];
        let mut used = 0usize;
        for span in row {
            if used >= inner {
                break;
            }
            let remaining = inner - used;
            let text = truncate_to_width(&span.content, remaining);
            used += display_width(&text);
            if !text.is_empty() {
                line_spans.push(Span::styled(text, span.style));
            }
        }
        if used < inner {
            line_spans.push(Span::raw(" ".repeat(inner - used)));
        }
        line_spans.push(Span::styled(" │", border));
        out.push(Line::from(line_spans));
    }

    out.push(Line::from(vec![Span::styled(format!("╰{rule}╯"), border)]));
    out
}

pub fn session_header(
    meta: &SessionHeaderMeta<'_>,
    width: usize,
    theme: Theme,
) -> Vec<Line<'static>> {
    let dir = shorten_path(meta.directory);
    let model_text = match (meta.model, meta.provider, meta.runtime_mode) {
        (Some(m), Some(p), Some(r)) => format!("{m} ({p} · {r})"),
        (Some(m), Some(p), None) => format!("{m} ({p})"),
        (Some(m), None, _) => m.to_owned(),
        (None, _, _) => "T3 Code default".to_owned(),
    };

    let mut dir_spans = vec![Span::styled("directory: ", theme.dim()), Span::raw(dir)];
    if let Some(branch) = meta.branch
        && !branch.is_empty()
    {
        dir_spans.push(Span::styled(format!(" ({branch})"), theme.accent()));
    }

    let thread_spans = if !meta.project_open {
        vec![
            Span::styled("thread:    ", theme.dim()),
            Span::styled("No project open", theme.warning()),
        ]
    } else if let Some(title) = meta.thread_title {
        let status = meta.thread_status.unwrap_or("idle");
        vec![
            Span::styled("thread:    ", theme.dim()),
            Span::raw(one_line(title)),
            Span::styled(format!(" · {status}"), theme.badge(status)),
        ]
    } else {
        vec![
            Span::styled("thread:    ", theme.dim()),
            Span::styled("New thread", theme.dim()),
        ]
    };

    let rows = vec![
        vec![
            Span::styled("🐧 Penguins", theme.bold()),
            Span::styled(format!(" (v{})", env!("CARGO_PKG_VERSION")), theme.dim()),
            Span::styled(" · T3 Code", theme.dim()),
        ],
        vec![],
        vec![
            Span::styled("model:     ", theme.dim()),
            Span::styled(model_text, theme.accent()),
        ],
        dir_spans,
        thread_spans,
    ];

    let mut lines = box_card(rows, width, theme);
    lines.push(Line::from(vec![Span::styled(
        "  Type / for commands · $ for skills · @ for files · Ctrl+T threads · Ctrl+O activity",
        theme.dim(),
    )]));
    lines
}

pub fn thread_divider(
    title: &str,
    status: &str,
    model: Option<&str>,
    theme: Theme,
) -> Vec<Line<'static>> {
    let mut spans = vec![
        Span::styled("── ", theme.border()),
        Span::styled(one_line(title), theme.bold()),
        Span::styled(format!(" · {status}"), theme.badge(status)),
    ];
    if let Some(model) = model {
        spans.push(Span::styled(format!(" · {model}"), theme.dim()));
    }
    spans.push(Span::styled(" ──", theme.border()));
    vec![Line::raw(""), Line::from(spans)]
}

pub fn user_message(text: &str, theme: Theme) -> Vec<Line<'static>> {
    let clean = terminal_text(text);
    let mut lines = vec![Line::raw("")];
    for (idx, row) in clean.split('\n').enumerate() {
        let mut spans = vec![if idx == 0 {
            Span::styled("› ", theme.accent_bold())
        } else {
            Span::raw("  ")
        }];
        spans.extend(highlight_user_line(row, theme));
        lines.push(Line::from(spans));
    }
    lines
}

fn highlight_user_line(row: &str, theme: Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut plain_start = 0usize;
    let mut i = 0usize;

    while i < row.len() {
        let rest = &row[i..];
        if let Some(after) = rest.strip_prefix('$')
            && row[..i].chars().next_back().is_none_or(char::is_whitespace)
        {
            let tok_len: usize = after
                .char_indices()
                .take_while(|&(_, ch)| ch.is_ascii_alphanumeric() || matches!(ch, ':' | '_' | '-'))
                .map(|(idx, ch)| idx + ch.len_utf8())
                .last()
                .unwrap_or(0);
            let token = &after[..tok_len];
            let next_ok = after[tok_len..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace);
            if next_ok && is_skill_token(token) {
                if plain_start < i {
                    spans.push(Span::styled(row[plain_start..i].to_owned(), theme.bold()));
                }
                spans.push(Span::styled(format!("${token}"), theme.accent_bold()));
                i += 1 + tok_len;
                plain_start = i;
                continue;
            }
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }

    if plain_start < row.len() {
        spans.push(Span::styled(row[plain_start..].to_owned(), theme.bold()));
    } else if spans.is_empty() {
        spans.push(Span::styled(String::new(), theme.bold()));
    }
    spans
}

fn is_skill_token(token: &str) -> bool {
    if token.is_empty() || !token.chars().any(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    // Exclude currency amounts like $50k, $10m, $2e6.
    if token.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        let digits = token
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b'_')
            .count();
        let suffix = &token[digits..];
        if suffix.is_empty()
            || matches!(suffix, "k" | "K" | "m" | "M" | "b" | "B" | "t" | "T")
            || ((suffix.starts_with('e') || suffix.starts_with('E'))
                && suffix.len() > 1
                && suffix[1..].bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
    }
    true
}

pub fn assistant_message(text: &str, theme: Theme) -> Vec<Line<'static>> {
    let clean = terminal_text(text);
    let mut lines = vec![Line::raw("")];
    lines.extend(markdown::render_markdown(
        &clean,
        theme,
        Span::styled("• ", theme.bold()),
        "  ",
    ));
    lines
}

pub fn activity_cell(
    item: &ActivityItem,
    project_root: &str,
    theme: Theme,
) -> Option<Vec<Line<'static>>> {
    let line = match &item.kind {
        ActivityKind::Command { command, exit_code } => {
            let preview = truncate_to_width(command, 86);
            let mut spans = vec![
                Span::styled("• ", theme.dim()),
                Span::styled("Ran ", theme.bold()),
                Span::styled(preview, theme.dim()),
            ];
            if let Some(code) = exit_code
                && *code != 0
            {
                spans.push(Span::styled(format!(" (exit {code})"), theme.error()));
            }
            Line::from(spans)
        }
        ActivityKind::FileChange { verb, paths } => {
            let first = paths
                .first()
                .map(|p| relative_path(p, project_root))
                .unwrap_or_default();
            let summary = if paths.len() > 1 {
                format!("{first} (+{} more)", paths.len() - 1)
            } else {
                first
            };
            Line::from(vec![
                Span::styled("• ", theme.dim()),
                Span::styled(format!("{verb} "), theme.bold()),
                Span::styled(summary, theme.accent()),
            ])
        }
        ActivityKind::WebSearch { query } => Line::from(vec![
            Span::styled("• ", theme.dim()),
            Span::styled("Searched ", theme.bold()),
            Span::styled(truncate_to_width(query, 80), theme.dim()),
        ]),
        ActivityKind::Tool { name } => Line::from(vec![
            Span::styled("• ", theme.dim()),
            Span::styled("Tool ", theme.bold()),
            Span::styled(name.clone(), theme.dim()),
        ]),
        ActivityKind::Subagent { title, .. } => Line::from(vec![
            Span::styled("• ", theme.dim()),
            Span::styled("Agent ", theme.bold()),
            Span::styled(title.clone(), theme.dim()),
        ]),
        ActivityKind::Error { message } => Line::from(vec![
            Span::styled("■ ", theme.error()),
            Span::styled(one_line(message), theme.error()),
        ]),
        ActivityKind::Reasoning { .. } => return None,
    };
    Some(vec![line])
}

pub fn queued_notice(text: &str, theme: Theme) -> Vec<Line<'static>> {
    let preview = truncate_to_width(&one_line(text), 72);
    vec![Line::from(vec![
        Span::styled("  ↳ ", theme.accent()),
        Span::styled("Queued in T3 Code: ", theme.dim()),
        Span::styled(preview, theme.dim()),
    ])]
}

pub fn request_notice(request: &Request, theme: Theme) -> Vec<Line<'static>> {
    let mut lines = vec![Line::raw("")];
    let summary = request.summary();
    for (idx, row) in summary.split('\n').enumerate() {
        if idx == 0 {
            lines.push(Line::from(vec![
                Span::styled("▲ ", theme.warning_bold()),
                Span::styled(row.to_owned(), theme.warning_bold()),
            ]));
        } else {
            lines.push(Line::from(vec![Span::raw("  "), Span::raw(row.to_owned())]));
        }
    }
    lines.push(Line::from(vec![Span::styled(
        "  Press Enter or /requests to respond (your draft is kept).",
        theme.dim(),
    )]));
    lines
}

pub fn info_line(text: &str, theme: Theme) -> Vec<Line<'static>> {
    let clean = terminal_text(text);
    clean
        .split('\n')
        .enumerate()
        .map(|(idx, row)| {
            if idx == 0 {
                Line::from(vec![
                    Span::styled("  └ ", theme.border()),
                    Span::styled(row.to_owned(), theme.dim()),
                ])
            } else {
                Line::from(vec![
                    Span::raw("    "),
                    Span::styled(row.to_owned(), theme.dim()),
                ])
            }
        })
        .collect()
}

pub fn error_line(text: &str, theme: Theme) -> Vec<Line<'static>> {
    let clean = terminal_text(text);
    clean
        .split('\n')
        .enumerate()
        .map(|(idx, row)| {
            if idx == 0 {
                Line::from(vec![
                    Span::styled("■ ", theme.error()),
                    Span::styled(row.to_owned(), theme.error()),
                ])
            } else {
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(row.to_owned(), theme.error()),
                ])
            }
        })
        .collect()
}

pub fn status_card(meta: &StatusCardMeta<'_>, width: usize, theme: Theme) -> Vec<Line<'static>> {
    let dir = shorten_path(meta.project_root);
    let model = match (meta.model, meta.provider, meta.runtime_mode) {
        (Some(m), Some(p), Some(r)) => format!("{m} ({p} · {r})"),
        (Some(m), Some(p), None) => format!("{m} ({p})"),
        (Some(m), None, _) => m.to_owned(),
        _ => "T3 Code default".to_owned(),
    };
    let mut rows = vec![
        vec![Span::styled("Session Status", theme.bold())],
        vec![],
        vec![
            Span::styled("project:   ", theme.dim()),
            Span::raw(one_line(meta.project_name)),
            Span::styled(format!(" ({dir})"), theme.dim()),
        ],
    ];
    if let Some(branch) = meta.branch
        && !branch.is_empty()
    {
        rows.push(vec![
            Span::styled("branch:    ", theme.dim()),
            Span::styled(branch.to_owned(), theme.accent()),
        ]);
    }
    rows.push(vec![
        Span::styled("model:     ", theme.dim()),
        Span::styled(model, theme.accent()),
    ]);
    rows.push(vec![
        Span::styled("thread:    ", theme.dim()),
        Span::raw(
            meta.thread_title
                .map(one_line)
                .unwrap_or_else(|| "New thread".into()),
        ),
        Span::styled(format!(" · {}", meta.status), theme.badge(meta.status)),
    ]);
    if let Some(id) = meta.thread_id {
        rows.push(vec![
            Span::styled("thread id: ", theme.dim()),
            Span::styled(id.to_owned(), theme.dim()),
        ]);
    }
    rows.push(vec![
        Span::styled("activity:  ", theme.dim()),
        Span::raw(format!(
            "{} items · {} queued · {} pending",
            meta.activity_count, meta.queued_count, meta.pending_requests
        )),
    ]);
    let mut lines = vec![Line::raw("")];
    lines.extend(box_card(rows, width, theme));
    lines
}

pub fn help_card(entries: &[(&str, &str)], theme: Theme) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::raw(""),
        Line::from(vec![Span::styled("Commands & Shortcuts", theme.bold())]),
        Line::from(vec![Span::styled(
            "  Enter send   Shift/Alt+Enter newline   / commands   $ skills   @ files   // literal",
            theme.dim(),
        )]),
        Line::from(vec![Span::styled(
            "  Ctrl+T threads   Ctrl+O activity   Ctrl+P palette   Ctrl+L clear   Esc interrupt",
            theme.dim(),
        )]),
        Line::from(vec![Span::styled(
            "  ↑↓ prompt history   Ctrl+C clear / double-quit   Ctrl+D exit",
            theme.dim(),
        )]),
        Line::raw(""),
    ];
    for (usage, help) in entries {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{usage:<18}"), theme.accent()),
            Span::styled((*help).to_owned(), theme.dim()),
        ]));
    }
    lines
}

#[allow(dead_code)]
fn _style_ref(_: Style) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_header_has_rounded_borders_and_aligned_rows() {
        let theme = Theme { color: false };
        let lines = session_header(
            &SessionHeaderMeta {
                model: Some("gpt-6.2-sol"),
                provider: Some("codex"),
                runtime_mode: Some("full-access"),
                directory: "/tmp/penguins",
                branch: Some("main"),
                thread_title: Some("Codex TUI"),
                thread_status: Some("running"),
                project_open: true,
            },
            76,
            theme,
        );
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(rendered[0].starts_with('╭'));
        assert!(rendered[0].ends_with('╮'));
        let expected_w = display_width(&rendered[0]);
        for row in &rendered[..rendered.len() - 1] {
            assert_eq!(display_width(row), expected_w, "misaligned row: {row}");
        }
        assert!(rendered.iter().any(|r| r.contains("gpt-6.2-sol")));
        assert!(rendered.iter().any(|r| r.contains("(main)")));
    }

    #[test]
    fn user_message_highlights_skill_mentions_without_currency() {
        let theme = Theme { color: true };
        let lines = user_message("run $plan and $50 or foo$bar ($50k)", theme);
        let msg = &lines[1];
        assert!(
            msg.spans
                .iter()
                .any(|s| s.content == "$plan" && s.style == theme.accent_bold())
        );
        assert!(
            !msg.spans
                .iter()
                .any(|s| s.content == "$50" && s.style == theme.accent_bold())
        );
        assert!(
            !msg.spans
                .iter()
                .any(|s| s.content.contains("foo$bar") && s.style == theme.accent_bold())
        );
    }
}
