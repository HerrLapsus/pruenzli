//! Terminal text sanitization (7-bit & 8-bit ANSI CSI/OSC/DCS/SOS/PM/APC/nF, C0/C1, BiDi),
//! OSC 52 clipboard encoding, and syntax token palette.

use pruenzli_core::highlight::TokenKind;
use ratatui::style::Color;
use std::iter::Peekable;
use std::str::Chars;

/// Strip 7-bit & 8-bit ANSI escape sequences (CSI, OSC, DCS, SOS, PM, APC, nF), C0/C1 control
/// characters, and Unicode BiDi override/isolate characters from untrusted text before rendering.
pub fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => skip_esc_sequence(&mut chars),
            // 8-bit C1 CSI (`0x9B`)
            '\u{009B}' => skip_csi(&mut chars),
            // 8-bit C1 OSC (`0x9D`)
            '\u{009D}' => skip_osc(&mut chars),
            // 8-bit C1 DCS (`0x90`), SOS (`0x98`), PM (`0x9E`), APC (`0x9F`)
            '\u{0090}' | '\u{0098}' | '\u{009E}' | '\u{009F}' => skip_st_string(&mut chars),
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            c if c.is_control() || is_bidi_override(c) => {}
            c => out.push(c),
        }
    }

    out
}

fn skip_esc_sequence(chars: &mut Peekable<Chars<'_>>) {
    match chars.peek().copied() {
        Some('[') => {
            let _ = chars.next();
            skip_csi(chars);
        }
        Some(']') => {
            let _ = chars.next();
            skip_osc(chars);
        }
        Some('P' | 'X' | '^' | '_') => {
            let _ = chars.next();
            skip_st_string(chars);
        }
        Some(c) if (' '..='/').contains(&c) => {
            // nF sequence: ESC <0x20..=0x2F>+ <0x30..=0x7E>
            while let Some(&next) = chars.peek() {
                if (' '..='/').contains(&next) {
                    let _ = chars.next();
                } else {
                    if ('0'..='~').contains(&next) {
                        let _ = chars.next();
                    }
                    break;
                }
            }
        }
        Some(_) => {
            let _ = chars.next();
        }
        None => {}
    }
}

fn skip_csi(chars: &mut Peekable<Chars<'_>>) {
    while let Some(&next) = chars.peek() {
        if next == '\x1b' {
            break;
        }
        let _ = chars.next();
        if ('@'..='~').contains(&next) {
            break;
        }
    }
}

fn skip_osc(chars: &mut Peekable<Chars<'_>>) {
    let mut prev_esc = false;
    for c in chars.by_ref() {
        if c == '\x07' || c == '\u{009C}' || (prev_esc && c == '\\') {
            break;
        }
        prev_esc = c == '\x1b';
    }
}

fn skip_st_string(chars: &mut Peekable<Chars<'_>>) {
    let mut prev_esc = false;
    for c in chars.by_ref() {
        if c == '\u{009C}' || (prev_esc && c == '\\') {
            break;
        }
        prev_esc = c == '\x1b';
    }
}

/// Sanitize single-line terminal labels (also replaces newlines with spaces).
pub fn sanitize_single_line(input: &str) -> String {
    sanitize_terminal_text(input).replace('\n', " ")
}

fn is_bidi_override(ch: char) -> bool {
    matches!(
        ch as u32,
        0x200E..=0x200F | 0x202A..=0x202E | 0x2066..=0x2069 | 0x061C
    )
}

/// Map `pruenzli_core::highlight::TokenKind` to high-contrast terminal colors.
pub const fn token_color(kind: TokenKind) -> Color {
    match kind {
        TokenKind::Plain => Color::Reset,
        TokenKind::Keyword => Color::Magenta,
        TokenKind::Type => Color::Yellow,
        TokenKind::String => Color::Green,
        TokenKind::Number => Color::Cyan,
        TokenKind::Comment => Color::DarkGray,
        TokenKind::Function => Color::Blue,
        TokenKind::Macro => Color::LightMagenta,
        TokenKind::Attribute => Color::LightYellow,
        TokenKind::Operator => Color::LightCyan,
    }
}

/// Standard RFC 4648 Base64 encoder (zero extra dependencies) for OSC 52 clipboard writes.
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }
    match rem.len() {
        1 => {
            let n = (rem[0] as u32) << 16;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Build an OSC 52 clipboard sequence bounded to 64 KB UTF-8 safe.
pub fn build_osc52_sequence(text: &str) -> String {
    let (bounded, _) = pruenzli_core::diff::truncate_utf8(text, 64 * 1024);
    let b64 = encode_base64(bounded.as_bytes());
    format!("\x1b]52;c;{b64}\x07")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_csi_osc_dcs_apc_pm_sos_c1_st_nf_and_bidi() {
        let evil = "ok\x1b[31mred\x1b[0m \
            \x1b]52;c;evil\x07\
            \x1b]0;title\u{009C}after_st \
            \x1bPtmux;payload\x1b\\after_dcs \
            \x1b_kitty_gfx\x1b\\after_apc \
            \x1b^pm_msg\u{009C}after_pm \
            \x1bXsos_msg\x1b\\after_sos \
            \u{009B}31mc1_csi \
            \u{009D}0;c1_osc\u{009C}after_c1_osc \
            \x1b(Bnf \
            \u{202E}rtl\r\nline2";
        assert_eq!(
            sanitize_terminal_text(evil),
            "okred after_st after_dcs after_apc after_pm after_sos c1_csi after_c1_osc nf rtl\nline2"
        );
    }

    #[test]
    fn encodes_base64_and_osc52_cleanly() {
        assert_eq!(encode_base64(b"hi!"), "aGkh");
        assert_eq!(encode_base64(b"a"), "YQ==");
        assert_eq!(encode_base64(b"ab"), "YWI=");
        assert_eq!(build_osc52_sequence("hi!"), "\x1b]52;c;aGkh\x07");
    }
}
