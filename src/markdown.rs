use crate::theme::Theme;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

pub struct MarkdownStream {
    theme: Theme,
    started: bool,
    in_code_block: bool,
    first_prefix: Span<'static>,
    hanging_indent: &'static str,
}

impl MarkdownStream {
    pub fn new(theme: Theme, first_prefix: Span<'static>, hanging_indent: &'static str) -> Self {
        Self {
            theme,
            started: false,
            in_code_block: false,
            first_prefix,
            hanging_indent,
        }
    }

    fn take_prefix(&mut self) -> Span<'static> {
        if !self.started {
            self.started = true;
            self.first_prefix.clone()
        } else {
            Span::raw(self.hanging_indent)
        }
    }

    pub fn push_line(&mut self, line: &str) -> Vec<Line<'static>> {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim();

        if let Some(rest) = trimmed.strip_prefix("```") {
            let prefix = self.take_prefix();
            if self.in_code_block {
                self.in_code_block = false;
                return vec![Line::from(vec![
                    prefix,
                    Span::styled("╰───", self.theme.border()),
                ])];
            }
            self.in_code_block = true;
            let lang = rest.trim();
            let fence = if lang.is_empty() {
                "╭───".to_owned()
            } else {
                format!("╭─ {lang}")
            };
            return vec![Line::from(vec![
                prefix,
                Span::styled(fence, self.theme.border()),
            ])];
        }

        if self.in_code_block {
            let prefix = self.take_prefix();
            return vec![Line::from(vec![
                prefix,
                Span::styled("│ ", self.theme.border()),
                Span::styled(line.to_owned(), self.theme.code()),
            ])];
        }

        if trimmed.is_empty() {
            if !self.started {
                return Vec::new();
            }
            return vec![Line::raw("")];
        }

        let prefix = self.take_prefix();

        if is_horizontal_rule(trimmed) {
            return vec![Line::from(vec![
                prefix,
                Span::styled("────────────────────────", self.theme.border()),
            ])];
        }

        if let Some((level, heading)) = parse_heading(trimmed) {
            let style = if level <= 2 {
                self.theme.accent_bold()
            } else {
                self.theme.bold()
            };
            let mut spans = vec![prefix];
            spans.extend(parse_inline(heading, style, self.theme));
            return vec![Line::from(spans)];
        }

        if let Some(quoted) = trimmed
            .strip_prefix("> ")
            .or_else(|| (trimmed == ">").then_some(""))
        {
            let mut spans = vec![prefix, Span::styled("│ ", self.theme.border())];
            spans.extend(parse_inline(quoted, self.theme.italic_dim(), self.theme));
            return vec![Line::from(spans)];
        }

        if let Some((indent, marker, rest)) = parse_list_item(line) {
            let mut spans = vec![prefix];
            if !indent.is_empty() {
                spans.push(Span::raw(indent.to_owned()));
            }
            spans.push(Span::styled(marker, self.theme.accent()));
            spans.extend(parse_inline(rest, Style::default(), self.theme));
            return vec![Line::from(spans)];
        }

        let mut spans = vec![prefix];
        spans.extend(parse_inline(line, Style::default(), self.theme));
        vec![Line::from(spans)]
    }

    pub fn preview_line(&self, partial: &str) -> Line<'static> {
        let prefix = if !self.started {
            self.first_prefix.clone()
        } else {
            Span::raw(self.hanging_indent)
        };
        if self.in_code_block {
            return Line::from(vec![
                prefix,
                Span::styled("│ ", self.theme.border()),
                Span::styled(partial.to_owned(), self.theme.code()),
            ]);
        }
        let mut spans = vec![prefix];
        spans.extend(parse_inline(partial, Style::default(), self.theme));
        Line::from(spans)
    }
}

pub fn render_markdown(
    text: &str,
    theme: Theme,
    first_prefix: Span<'static>,
    hanging_indent: &'static str,
) -> Vec<Line<'static>> {
    let mut stream = MarkdownStream::new(theme, first_prefix, hanging_indent);
    let mut lines = Vec::new();
    for raw_line in text.split('\n') {
        lines.extend(stream.push_line(raw_line));
    }
    if lines.is_empty() {
        lines.push(Line::from(vec![stream.first_prefix]));
    }
    lines
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3
        && (compact.chars().all(|c| c == '-')
            || compact.chars().all(|c| c == '*')
            || compact.chars().all(|c| c == '_'))
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = trimmed[hashes..].strip_prefix(' ')?;
    Some((hashes, rest.trim()))
}

fn parse_list_item(line: &str) -> Option<(&str, String, &str)> {
    let indent_len = line.len() - line.trim_start_matches(' ').len();
    let indent = &line[..indent_len];
    let rest = &line[indent_len..];
    for bullet in ["- ", "* ", "+ "] {
        if let Some(body) = rest.strip_prefix(bullet) {
            return Some((indent, "- ".to_owned(), body));
        }
    }
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0
        && digits <= 4
        && let Some(after) = rest[digits..].strip_prefix(". ")
    {
        return Some((indent, format!("{}. ", &rest[..digits]), after));
    }
    None
}

pub fn parse_inline(text: &str, base: Style, theme: Theme) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut pos = 0usize;
    let mut plain_start = 0usize;

    let flush_plain = |spans: &mut Vec<Span<'static>>, plain_start: &mut usize, end: usize| {
        if *plain_start < end {
            spans.push(Span::styled(text[*plain_start..end].to_owned(), base));
        }
        *plain_start = end;
    };

    while pos < text.len() {
        let rest = &text[pos..];

        // Inline code: `code`
        if let Some(after_tick) = rest.strip_prefix('`')
            && let Some(close) = after_tick.find('`')
        {
            flush_plain(&mut spans, &mut plain_start, pos);
            let code = &after_tick[..close];
            spans.push(Span::styled(code.to_owned(), base.patch(theme.code())));
            pos += 2 + close;
            plain_start = pos;
            continue;
        }

        // Bold: **text** or __text__
        if let Some(delim) = rest
            .starts_with("**")
            .then_some("**")
            .or_else(|| rest.starts_with("__").then_some("__"))
            && let Some(close) = rest[2..].find(delim)
            && close > 0
        {
            flush_plain(&mut spans, &mut plain_start, pos);
            let inner = &rest[2..2 + close];
            spans.extend(parse_inline(
                inner,
                base.add_modifier(Modifier::BOLD),
                theme,
            ));
            pos += 4 + close;
            plain_start = pos;
            continue;
        }

        // Strikethrough: ~~text~~
        if rest.starts_with("~~")
            && let Some(close) = rest[2..].find("~~")
            && close > 0
        {
            flush_plain(&mut spans, &mut plain_start, pos);
            let inner = &rest[2..2 + close];
            spans.extend(parse_inline(
                inner,
                base.add_modifier(Modifier::CROSSED_OUT),
                theme,
            ));
            pos += 4 + close;
            plain_start = pos;
            continue;
        }

        // Italic: *text* (only when not preceded/followed cleanly into **)
        if rest.starts_with('*')
            && !rest.starts_with("**")
            && let Some(close) = rest[1..].find('*')
            && close > 0
            && !rest[1..].starts_with(' ')
        {
            flush_plain(&mut spans, &mut plain_start, pos);
            let inner = &rest[1..1 + close];
            spans.extend(parse_inline(
                inner,
                base.add_modifier(Modifier::ITALIC),
                theme,
            ));
            pos += 2 + close;
            plain_start = pos;
            continue;
        }

        // Markdown link: [label](url)
        if rest.starts_with('[')
            && let Some(mid) = rest[1..].find("](")
            && let Some(end) = rest[1 + mid + 2..].find(')')
        {
            let label = &rest[1..1 + mid];
            let url = &rest[1 + mid + 2..1 + mid + 2 + end];
            if !label.is_empty() && !url.is_empty() {
                flush_plain(&mut spans, &mut plain_start, pos);
                let link_style = if theme.color {
                    base.patch(theme.accent())
                        .add_modifier(Modifier::UNDERLINED)
                } else {
                    base.add_modifier(Modifier::UNDERLINED)
                };
                spans.push(Span::styled(label.to_owned(), link_style));
                if url != label && !url.starts_with("file://") {
                    spans.push(Span::styled(format!(" ({url})"), base.patch(theme.dim())));
                }
                pos += 1 + mid + 2 + end + 1;
                plain_start = pos;
                continue;
            }
        }

        let ch_len = rest.chars().next().map_or(1, char::len_utf8);
        pos += ch_len;
    }

    flush_plain(&mut spans, &mut plain_start, text.len());
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_inline_styles_lists_and_fenced_code_blocks() {
        let theme = Theme { color: true };
        let md =
            "# Title\nHello **bold** and `code`.\n- first\n```rust\nlet x = **not_bold**;\n```";
        let lines = render_markdown(md, theme, Span::styled("• ", theme.bold()), "  ");
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(text[0], "• Title");
        assert_eq!(text[1], "  Hello bold and code.");
        assert_eq!(text[2], "  - first");
        assert_eq!(text[3], "  ╭─ rust");
        assert_eq!(text[4], "  │ let x = **not_bold**;");
        assert_eq!(text[5], "  ╰───");
        assert!(
            lines[0].spans[1]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            lines[1].spans[2]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(
            lines[1].spans[4].style.fg,
            Some(ratatui::style::Color::Cyan)
        );
    }

    #[test]
    fn streaming_preserves_code_block_state_across_lines() {
        let theme = Theme { color: false };
        let mut stream = MarkdownStream::new(theme, Span::raw("• "), "  ");
        assert_eq!(
            stream.push_line("```sh")[0]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "• ╭─ sh"
        );
        let preview = stream.preview_line("echo hi");
        assert_eq!(
            preview
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "  │ echo hi"
        );
        assert_eq!(
            stream.push_line("```")[0]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "  ╰───"
        );
    }
}
