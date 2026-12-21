//! Terminal text sanitization (ANSI/C0/C1/BiDi), OSC 52 clipboard encoding, and syntax token palette.

use pruenzli_core::highlight::TokenKind;
use ratatui::style::Color;

/// Strip ANSI CSI/OSC escapes, C0/C1 control characters, and Unicode BiDi override/isolate
/// characters from untrusted text before rendering in a terminal.
pub fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            // Skip CSI (`ESC [ ... final`) or OSC (`ESC ] ... BEL/ST`) or single-char escape.
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        if c == '\x07' || (prev_esc && c == '\\') {
                            break;
                        }
                        prev_esc = c == '\x1b';
                    }
                }
                Some(_) => {
                    let _ = chars.next();
                }
                None => {}
            }
            continue;
        }

        if ch == '\t' {
            out.push_str("    ");
            continue;
        }
        if ch == '\n' {
            out.push('\n');
            continue;
        }
        if ch.is_control() || is_bidi_override(ch) {
            continue;
        }
        out.push(ch);
    }

    out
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
    fn strips_ansi_osc_and_bidi_overrides() {
        let evil = "ok\x1b[31mred\x1b[0m \x1b]52;c;evil\x07\u{202E}rtl\r\nline2";
        assert_eq!(sanitize_terminal_text(evil), "okred rtl\nline2");
    }

    #[test]
    fn encodes_base64_and_osc52_cleanly() {
        assert_eq!(encode_base64(b"hi!"), "aGkh");
        assert_eq!(encode_base64(b"a"), "YQ==");
        assert_eq!(encode_base64(b"ab"), "YWI=");
        assert_eq!(build_osc52_sequence("hi!"), "\x1b]52;c;aGkh\x07");
    }
}
