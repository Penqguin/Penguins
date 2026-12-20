use crate::theme::{Theme, spinner_frame};
use ratatui::text::{Line, Span};

pub(super) fn working_frame(ms: u128, width: usize) -> &'static str {
    if width < 64 {
        return spinner_frame(ms);
    }
    const STEPS: [&str; 8] = [
        "🐧    ", " 🐧   ", "  🐧  ", "   🐧 ", "    🐧", "   🐧 ", "  🐧  ", " 🐧   ",
    ];
    STEPS[((ms / 180) % 8) as usize]
}

pub(super) fn snowboarder(theme: Theme, width: u16, height: u16) -> Vec<Line<'static>> {
    if width < 64 || height < 15 {
        return vec![Line::raw("")];
    }
    let ice = theme.accent_bold();
    let gold = theme.warning_bold();
    let ink = theme.bold();
    vec![
        Line::styled("          ▄██▄       ✦", ice),
        Line::styled("        ▄██████▄", ice),
        Line::styled("       ▐██▀▀▀▀██▌", ink),
        Line::from(vec![
            Span::styled("       ▐█ •", ink),
            Span::styled("▼", gold),
            Span::styled("• █▌", ink),
        ]),
        Line::styled("    ▀█▄█████████▄", ice),
        Line::styled("      ▀█▌     ▐█▀█▄", ink),
        Line::styled("       ▀█▄▄▄▄▄█▀  ▀", ink),
        Line::from(vec![
            Span::styled("   ✧    ▀▀   ▀▀", gold),
            Span::styled(" ▄▄█▀", ice),
        ]),
        Line::styled("    ▀█▄▄▄▄▄████▀▀", ice),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_preserves_badge_width() {
        for step in 0..=8 {
            let frame = working_frame(step * 180, 64);
            assert_eq!(Span::raw(frame).width(), 6);
            assert_eq!(
                frame.find('🐧'),
                Some(step.abs_diff(4).abs_diff(4) as usize)
            );
            assert_eq!(Span::raw(working_frame(step * 180, 63)).width(), 1);
        }
    }

    #[test]
    fn compact_welcome_reserves_space_for_controls() {
        let theme = Theme { color: false };
        assert_eq!(snowboarder(theme, 63, 30).len(), 1);
        assert_eq!(snowboarder(theme, 90, 14).len(), 1);
        let art = snowboarder(theme, 64, 15);
        assert_eq!(art.len(), 9);
        assert!(
            art.iter()
                .flat_map(|line| &line.spans)
                .all(|s| s.style.fg.is_none())
        );
    }
}
