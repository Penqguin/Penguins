use crate::theme::{Theme, spinner_frame};
use ratatui::style::{Color, Style};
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

// The 24 × 22 pixel grid of docs/assets/mascot.svg. Each terminal cell holds
// two vertical pixels so the snowboard keeps its proportions.
const LOGO: [&[u8; 24]; 22] = [
    b"...........TT...........",
    b"...........TT...........",
    b".........TTTTTT.....I...",
    b"........TTTTTTTT...III..",
    b".......IIIIIIIIII...I...",
    b".......TTTTTTTTTT.......",
    b"........NNWWWWNN........",
    b"........NWWWWWWN........",
    b"....TT..NWEWWEWN........",
    b"....TTTTNWWGGWWN........",
    b".....TTTTTTTTTTTT.......",
    b".....NNTTTTTTTTTTNN.....",
    b".......NNNWWWWWNNNNN....",
    b"...G...NNNWWWWWNN.NN....",
    b"..GGG..NNNWWWWNNN.......",
    b"...G.....NNNNNN.........",
    b".........GG...GG...TT...",
    b".................TTTT...",
    b"...TT.......TTTTTTTT....",
    b"...TTIIIIIIITTTTT.......",
    b".....TTTTTTT............",
    b"........................",
];

fn pixel(code: u8) -> Color {
    match code {
        b'T' => Color::Rgb(7, 155, 189),
        b'I' => Color::Rgb(98, 220, 242),
        b'N' => Color::Rgb(32, 53, 75),
        b'W' => Color::Rgb(245, 251, 255),
        b'E' => Color::Rgb(22, 40, 61),
        b'G' => Color::Rgb(255, 172, 61),
        b'.' => Color::Reset,
        _ => unreachable!("unknown logo pixel"),
    }
}

fn logo_cell(top: u8, bottom: u8) -> Span<'static> {
    let style = Style::default();
    match (top, bottom) {
        (b'.', b'.') => Span::raw(" "),
        (b'.', b) => Span::styled("▄", style.fg(pixel(b))),
        (t, b'.') => Span::styled("▀", style.fg(pixel(t))),
        (t, b) if t == b => Span::styled("█", style.fg(pixel(t))),
        (t, b) => Span::styled("▀", style.fg(pixel(t)).bg(pixel(b))),
    }
}

pub(super) fn snowboarder(theme: Theme, width: u16, available_rows: usize) -> Vec<Line<'static>> {
    if width < 64 || available_rows < 9 {
        return vec![Line::raw("")];
    }
    if theme.color && available_rows >= LOGO.len() / 2 {
        return LOGO
            .chunks_exact(2)
            .map(|pair| {
                Line::from(
                    pair[0]
                        .iter()
                        .zip(pair[1])
                        .map(|(&top, &bottom)| logo_cell(top, bottom))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
    }
    let ice = theme.accent_bold();
    let gold = theme.warning_bold();
    let ink = theme.bold();
    vec![
        Line::styled("          ▄█▄        ✦", ice),
        Line::styled("        ▄█████▄", ice),
        Line::styled("       ▐██▀▀▀██▌", ink),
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
    fn head_is_symmetric_about_the_beak() {
        for row in &LOGO[..10] {
            // The fluttering scarf tail sits outside the face.
            assert!(row[8..16].iter().eq(row[8..16].iter().rev()));
            assert_ne!(row[16], b'N');
            assert_ne!(row[7], b'N');
        }
    }

    #[test]
    fn logo_preserves_face_and_board_pixels() {
        let art = snowboarder(Theme { color: true }, 80, 20);
        assert_eq!(art.len(), 11);
        assert!(art.iter().all(|line| line.width() == 24));
        assert_eq!(art[4].spans[10], logo_cell(b'E', b'W'));
        assert_eq!(art[4].spans[13], logo_cell(b'E', b'W'));
        assert_eq!(art[4].spans[11], logo_cell(b'W', b'G'));
        assert_eq!(art[9].spans[5], logo_cell(b'.', b'I'));
        assert_eq!(art[10].spans[5], logo_cell(b'T', b'.'));
    }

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
        assert_eq!(snowboarder(theme, 90, 8).len(), 1);
        let art = snowboarder(theme, 64, 9);
        assert_eq!(art.len(), 9);
        assert!(
            art.iter()
                .flat_map(|line| &line.spans)
                .all(|s| s.style.fg.is_none())
        );
    }
}
