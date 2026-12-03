use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::fmt::Write as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub color: bool,
}

impl Theme {
    pub fn detect() -> Self {
        Self {
            color: std::env::var_os("NO_COLOR").is_none(),
        }
    }

    pub fn accent(self) -> Style {
        if self.color {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default()
        }
    }

    pub fn accent_bold(self) -> Style {
        if self.color {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        }
    }

    pub fn bold(self) -> Style {
        Style::default().add_modifier(Modifier::BOLD)
    }

    pub fn dim(self) -> Style {
        Style::default().add_modifier(Modifier::DIM)
    }

    pub fn italic_dim(self) -> Style {
        Style::default().add_modifier(Modifier::DIM | Modifier::ITALIC)
    }

    pub fn border(self) -> Style {
        if self.color {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        }
    }

    pub fn success(self) -> Style {
        if self.color {
            Style::default().fg(Color::Green)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        }
    }

    pub fn warning(self) -> Style {
        if self.color {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default()
        }
    }

    pub fn warning_bold(self) -> Style {
        if self.color {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        }
    }

    pub fn error(self) -> Style {
        if self.color {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        }
    }

    pub fn code(self) -> Style {
        if self.color {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default()
        }
    }

    pub fn selected(self) -> Style {
        Style::default().add_modifier(Modifier::REVERSED)
    }

    pub fn badge(self, status: &str) -> Style {
        if !self.color {
            return Style::default().add_modifier(Modifier::DIM);
        }
        match status {
            "running" | "queued" => Style::default().fg(Color::Cyan),
            "waiting" => Style::default().fg(Color::Yellow),
            "completed" => Style::default().fg(Color::Green),
            "failed" | "cancelled" | "interrupted" | "rolled_back" => {
                Style::default().fg(Color::Red)
            }
            _ => Style::default().add_modifier(Modifier::DIM),
        }
    }
}

pub fn spinner_frame(elapsed_ms: u128) -> &'static str {
    const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[((elapsed_ms / 80) as usize) % FRAMES.len()]
}

pub fn shimmer_spans(text: &str, elapsed_ms: u128, theme: Theme) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let span = chars.len() + 14;
    let center = ((elapsed_ms / 45) % span as u128) as isize - 7;

    let style_for = |idx: usize| -> Style {
        let dist = (idx as isize - center).abs();
        if dist <= 1 {
            theme.accent_bold()
        } else if dist == 2 {
            Style::default()
        } else {
            theme.dim()
        }
    };

    let mut out = Vec::new();
    let mut current_style = style_for(0);
    let mut buf = String::new();
    for (idx, ch) in chars.into_iter().enumerate() {
        let style = style_for(idx);
        if style != current_style {
            if !buf.is_empty() {
                out.push(Span::styled(std::mem::take(&mut buf), current_style));
            }
            current_style = style;
        }
        buf.push(ch);
    }
    if !buf.is_empty() {
        out.push(Span::styled(buf, current_style));
    }
    out
}

pub fn display_width(text: &str) -> usize {
    Span::raw(text).width()
}

pub fn truncate_to_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(text) <= max_width {
        return text.to_owned();
    }
    if max_width == 1 {
        return "…".to_owned();
    }
    let target = max_width - 1;
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let mut tmp = [0u8; 4];
        let w = display_width(ch.encode_utf8(&mut tmp));
        if used + w > target {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

#[derive(Clone)]
struct Segment {
    text: String,
    style: Style,
    is_space: bool,
}

fn segment_line(line: &Line<'_>) -> Vec<Segment> {
    let mut segments = Vec::new();
    for span in &line.spans {
        let style = line.style.patch(span.style);
        let mut iter = span.content.char_indices().peekable();
        while let Some(&(start, ch)) = iter.peek() {
            let is_space = ch == ' ';
            let mut end = start + ch.len_utf8();
            iter.next();
            while let Some(&(next_idx, next_ch)) = iter.peek() {
                if (next_ch == ' ') != is_space {
                    break;
                }
                end = next_idx + next_ch.len_utf8();
                iter.next();
            }
            segments.push(Segment {
                text: span.content[start..end].to_owned(),
                style,
                is_space,
            });
        }
    }
    segments
}

pub fn wrap_styled_line(
    line: &Line<'_>,
    width: usize,
    continuation_prefix: &[Span<'static>],
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let owned = || -> Line<'static> {
        Line::from(
            line.spans
                .iter()
                .map(|span| Span::styled(span.content.to_string(), line.style.patch(span.style)))
                .collect::<Vec<_>>(),
        )
    };
    let line_width: usize = line.spans.iter().map(|s| display_width(&s.content)).sum();
    if line_width <= width {
        return vec![owned()];
    }

    let prefix_width: usize = continuation_prefix
        .iter()
        .map(|s| display_width(&s.content))
        .sum();
    let segments = segment_line(line);
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_w = 0usize;

    let push_span = |row: &mut Vec<Span<'static>>, text: String, style: Style| {
        if text.is_empty() {
            return;
        }
        if let Some(last) = row.last_mut()
            && last.style == style
        {
            last.content.to_mut().push_str(&text);
        } else {
            row.push(Span::styled(text, style));
        }
    };

    let start_continuation =
        |rows: &mut Vec<Line<'static>>, current: &mut Vec<Span<'static>>, current_w: &mut usize| {
            rows.push(Line::from(std::mem::take(current)));
            *current_w = 0;
            if prefix_width < width {
                for pref in continuation_prefix {
                    push_span(current, pref.content.to_string(), pref.style);
                    *current_w += display_width(&pref.content);
                }
            }
        };

    for seg in segments {
        let seg_w = display_width(&seg.text);
        if seg.is_space {
            if current_w == 0 && !rows.is_empty() {
                continue;
            }
            if current_w + seg_w <= width {
                push_span(&mut current, seg.text, seg.style);
                current_w += seg_w;
            } else {
                start_continuation(&mut rows, &mut current, &mut current_w);
            }
            continue;
        }

        if current_w + seg_w <= width {
            push_span(&mut current, seg.text, seg.style);
            current_w += seg_w;
            continue;
        }

        let avail_after_prefix = if prefix_width < width {
            width - prefix_width
        } else {
            width
        };

        if seg_w <= avail_after_prefix {
            if current_w > if rows.is_empty() { 0 } else { prefix_width } {
                start_continuation(&mut rows, &mut current, &mut current_w);
            }
            push_span(&mut current, seg.text, seg.style);
            current_w += seg_w;
            continue;
        }

        // Split oversized tokens by character boundary.
        for ch in seg.text.chars() {
            let mut tmp = [0u8; 4];
            let s = ch.encode_utf8(&mut tmp);
            let ch_w = display_width(s);
            if current_w + ch_w > width && current_w > 0 {
                start_continuation(&mut rows, &mut current, &mut current_w);
            }
            push_span(&mut current, s.to_owned(), seg.style);
            current_w += ch_w;
        }
    }

    if !current.is_empty() || rows.is_empty() {
        rows.push(Line::from(current));
    }
    rows
}

fn continuation_for_line(line: &Line<'_>, theme: Theme) -> Vec<Span<'static>> {
    let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    if plain.starts_with("  │ ") {
        vec![Span::styled("  │ ", theme.border())]
    } else if plain.starts_with("│ ") {
        vec![Span::styled("│ ", theme.border())]
    } else if plain.starts_with("› ")
        || plain.starts_with("• ")
        || plain.starts_with("▲ ")
        || plain.starts_with("■ ")
        || plain.starts_with("  ")
    {
        vec![Span::raw("  ")]
    } else {
        Vec::new()
    }
}

pub fn render_lines_to_ansi(lines: &[Line<'_>], width: usize, color: bool) -> Vec<String> {
    let wrap_width = width.saturating_sub(1).max(1);
    let theme = Theme { color };
    let mut rendered = Vec::new();
    for line in lines {
        let continuation = continuation_for_line(line, theme);
        for wrapped in wrap_styled_line(line, wrap_width, &continuation) {
            rendered.push(line_to_ansi(&wrapped, color));
        }
    }
    rendered
}

pub fn line_to_ansi(line: &Line<'_>, color: bool) -> String {
    let mut out = String::new();
    for span in &line.spans {
        let text = span.content.as_ref();
        if text.is_empty() {
            continue;
        }
        let style = line.style.patch(span.style);
        if !color || style == Style::default() {
            out.push_str(text);
            continue;
        }
        let sgr = style_to_sgr(style);
        if sgr.is_empty() {
            out.push_str(text);
        } else {
            let _ = write!(out, "\x1b[{sgr}m{text}\x1b[0m");
        }
    }
    out
}

fn style_to_sgr(style: Style) -> String {
    let mut codes: Vec<String> = Vec::new();
    let mods = style.add_modifier;
    if mods.contains(Modifier::BOLD) {
        codes.push("1".into());
    }
    if mods.contains(Modifier::DIM) {
        codes.push("2".into());
    }
    if mods.contains(Modifier::ITALIC) {
        codes.push("3".into());
    }
    if mods.contains(Modifier::UNDERLINED) {
        codes.push("4".into());
    }
    if mods.contains(Modifier::REVERSED) {
        codes.push("7".into());
    }
    if mods.contains(Modifier::CROSSED_OUT) {
        codes.push("9".into());
    }
    if let Some(fg) = style.fg {
        push_color_sgr(&mut codes, fg, false);
    }
    if let Some(bg) = style.bg {
        push_color_sgr(&mut codes, bg, true);
    }
    codes.join(";")
}

fn push_color_sgr(codes: &mut Vec<String>, color: Color, bg: bool) {
    let base = if bg { 40 } else { 30 };
    let bright = if bg { 100 } else { 90 };
    match color {
        Color::Reset => codes.push(if bg { "49" } else { "39" }.into()),
        Color::Black => codes.push(base.to_string()),
        Color::Red => codes.push((base + 1).to_string()),
        Color::Green => codes.push((base + 2).to_string()),
        Color::Yellow => codes.push((base + 3).to_string()),
        Color::Blue => codes.push((base + 4).to_string()),
        Color::Magenta => codes.push((base + 5).to_string()),
        Color::Cyan => codes.push((base + 6).to_string()),
        Color::Gray => codes.push((base + 7).to_string()),
        Color::DarkGray => codes.push(bright.to_string()),
        Color::LightRed => codes.push((bright + 1).to_string()),
        Color::LightGreen => codes.push((bright + 2).to_string()),
        Color::LightYellow => codes.push((bright + 3).to_string()),
        Color::LightBlue => codes.push((bright + 4).to_string()),
        Color::LightMagenta => codes.push((bright + 5).to_string()),
        Color::LightCyan => codes.push((bright + 6).to_string()),
        Color::White => codes.push((bright + 7).to_string()),
        Color::Indexed(idx) => {
            codes.push(if bg { "48" } else { "38" }.into());
            codes.push("5".into());
            codes.push(idx.to_string());
        }
        Color::Rgb(r, g, b) => {
            codes.push(if bg { "48" } else { "38" }.into());
            codes.push("2".into());
            codes.push(r.to_string());
            codes.push(g.to_string());
            codes.push(b.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_preserves_styles_and_applies_hanging_indent() {
        let theme = Theme { color: true };
        let line = Line::from(vec![
            Span::styled("• ", theme.bold()),
            Span::styled("alpha", theme.accent()),
            Span::raw(" beta gamma delta"),
        ]);
        let wrapped = wrap_styled_line(&line, 12, &[Span::raw("  ")]);
        assert!(wrapped.len() >= 2);
        let texts: Vec<String> = wrapped
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(texts[0], "• alpha beta");
        assert!(texts[1].starts_with("  gamma"));
        assert_eq!(wrapped[0].spans[1].style, theme.accent());
    }

    #[test]
    fn render_lines_to_ansi_respects_no_color_and_emits_sgr_when_colored() {
        let lines = vec![Line::from(vec![
            Span::styled("› ", Theme { color: true }.accent_bold()),
            Span::raw("hello world"),
        ])];
        let plain = render_lines_to_ansi(&lines, 40, false);
        assert_eq!(plain, vec!["› hello world"]);
        assert!(!plain[0].contains('\x1b'));

        let colored = render_lines_to_ansi(&lines, 40, true);
        assert!(colored[0].contains("\x1b[1;36m› \x1b[0mhello world"));
    }
}
