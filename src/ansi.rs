use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Parse a single line containing optional ANSI escape sequences into a styled `Line`.
/// If `default_style` is provided, unstyled text inherits it.
pub fn parse_ansi_line(input: &str, default_style: Style) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut style = default_style;
    let mut current = String::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            if !current.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut current), style));
            }
            if i + 1 >= bytes.len() {
                break;
            }
            match bytes[i + 1] {
                b'[' => {
                    // CSI sequence: ESC [ params intermediate final (0x40..=0x7E)
                    i += 2;
                    let start = i;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        let final_byte = bytes[i];
                        let params = &input[start..i];
                        i += 1;
                        if final_byte == b'm' {
                            apply_sgr(params, &mut style, default_style);
                        }
                    }
                }
                b']' => {
                    // OSC sequence: terminated by BEL (0x07) or ST (ESC \)
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    // Two-byte escape sequence; skip it.
                    i += 2;
                }
            }
        } else if b == b'\r' {
            i += 1;
        } else if b == b'\t' {
            let spaces = 4 - (current.chars().count() % 4);
            for _ in 0..spaces {
                current.push(' ');
            }
            i += 1;
        } else {
            // Decode UTF-8 char starting at i.
            let ch = input[i..].chars().next().unwrap_or('\u{fffd}');
            current.push(ch);
            i += ch.len_utf8();
        }
    }

    if !current.is_empty() {
        spans.push(Span::styled(current, style));
    }

    Line::from(spans)
}

fn apply_sgr(params: &str, style: &mut Style, default_style: Style) {
    if params.is_empty() {
        *style = default_style;
        return;
    }

    let codes: Vec<u16> = params
        .split(';')
        .map(|s| s.trim().parse::<u16>().unwrap_or(0))
        .collect();

    let mut idx = 0;
    while idx < codes.len() {
        match codes[idx] {
            0 => *style = default_style,
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            5 | 6 => *style = style.add_modifier(Modifier::SLOW_BLINK),
            7 => *style = style.add_modifier(Modifier::REVERSED),
            8 => *style = style.add_modifier(Modifier::HIDDEN),
            9 => *style = style.add_modifier(Modifier::CROSSED_OUT),
            22 => {
                *style = style
                    .remove_modifier(Modifier::BOLD)
                    .remove_modifier(Modifier::DIM);
            }
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            25 => *style = style.remove_modifier(Modifier::SLOW_BLINK),
            27 => *style = style.remove_modifier(Modifier::REVERSED),
            28 => *style = style.remove_modifier(Modifier::HIDDEN),
            29 => *style = style.remove_modifier(Modifier::CROSSED_OUT),
            30..=37 => *style = style.fg(basic_color(codes[idx] - 30, false)),
            39 => style.fg = default_style.fg,
            40..=47 => *style = style.bg(basic_color(codes[idx] - 40, false)),
            49 => style.bg = default_style.bg,
            90..=97 => *style = style.fg(basic_color(codes[idx] - 90, true)),
            100..=107 => *style = style.bg(basic_color(codes[idx] - 100, true)),
            38 => {
                if let Some((color, consumed)) = parse_extended_color(&codes[idx + 1..]) {
                    *style = style.fg(color);
                    idx += consumed;
                }
            }
            48 => {
                if let Some((color, consumed)) = parse_extended_color(&codes[idx + 1..]) {
                    *style = style.bg(color);
                    idx += consumed;
                }
            }
            _ => {}
        }
        idx += 1;
    }
}

fn parse_extended_color(rest: &[u16]) -> Option<(Color, usize)> {
    match rest.first().copied()? {
        5 => {
            let n = rest.get(1).copied()? as u8;
            Some((Color::Indexed(n), 2))
        }
        2 => {
            let r = rest.get(1).copied()? as u8;
            let g = rest.get(2).copied()? as u8;
            let b = rest.get(3).copied()? as u8;
            Some((Color::Rgb(r, g, b), 4))
        }
        _ => None,
    }
}

fn basic_color(code: u16, bright: bool) -> Color {
    match (code, bright) {
        (0, false) => Color::Black,
        (1, false) => Color::Red,
        (2, false) => Color::Green,
        (3, false) => Color::Yellow,
        (4, false) => Color::Blue,
        (5, false) => Color::Magenta,
        (6, false) => Color::Cyan,
        (7, false) => Color::Gray,
        (0, true) => Color::DarkGray,
        (1, true) => Color::LightRed,
        (2, true) => Color::LightGreen,
        (3, true) => Color::LightYellow,
        (4, true) => Color::LightBlue,
        (5, true) => Color::LightMagenta,
        (6, true) => Color::LightCyan,
        (7, true) => Color::White,
        _ => Color::Reset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_color_and_reset() {
        let line = parse_ansi_line("\x1b[31merr\x1b[0m ok", Style::default());
        assert_eq!(line.spans.len(), 2);
        assert_eq!(line.spans[0].content, "err");
        assert_eq!(line.spans[0].style.fg, Some(Color::Red));
        assert_eq!(line.spans[1].content, " ok");
        assert_eq!(line.spans[1].style.fg, None);
    }

    #[test]
    fn parses_256_and_truecolor() {
        let line = parse_ansi_line(
            "\x1b[38;5;208morange\x1b[38;2;10;20;30mrgb\x1b[0m",
            Style::default(),
        );
        assert_eq!(line.spans[0].style.fg, Some(Color::Indexed(208)));
        assert_eq!(line.spans[1].style.fg, Some(Color::Rgb(10, 20, 30)));
    }

    #[test]
    fn strips_osc_and_non_sgr_csi() {
        let line = parse_ansi_line("\x1b]0;title\x07\x1b[2Jhello", Style::default());
        assert_eq!(line.spans.len(), 1);
        assert_eq!(line.spans[0].content, "hello");
    }
}
