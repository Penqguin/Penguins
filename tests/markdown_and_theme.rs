use penguins::markdown::{MarkdownStream, render_markdown};
use penguins::theme::{Theme, render_lines_to_ansi, wrap_styled_line};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

#[test]
fn renders_headings_inline_styles_lists_and_fenced_code_blocks() {
    let theme = Theme { color: true };
    let md = "# Title\nHello **bold** and `code`.\n- first\n```rust\nlet x = **not_bold**;\n```";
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
