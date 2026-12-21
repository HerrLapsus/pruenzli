//! Native dark theme palette and `pruenzli_core::highlight` -> `egui::text::LayoutJob` mapper.

use eframe::egui::{self, Color32, FontId, Stroke, TextFormat, Visuals};
use pruenzli_core::diff::truncate_utf8;
use pruenzli_core::highlight::{detect_language, highlight_line, TokenKind};
use pruenzli_core::review::{DiffHunkSnippet, DiffLineKind, FindingStatus, Severity, VerdictKind};
use pruenzli_engine::github::PostMergeState;

/// Cap individual diff lines before highlighting so minified files never drop frames.
const MAX_HIGHLIGHT_LINE_BYTES: usize = 512;

pub const BG_CANVAS: Color32 = Color32::from_rgb(18, 21, 28);
pub const BG_PANEL: Color32 = Color32::from_rgb(24, 28, 37);
pub const BG_CARD: Color32 = Color32::from_rgb(31, 36, 48);
pub const BG_CODE: Color32 = Color32::from_rgb(15, 18, 24);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(48, 56, 72);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(148, 160, 180);
pub const ACCENT_CYAN: Color32 = Color32::from_rgb(76, 194, 255);
pub const DIFF_ADD_BG: Color32 = Color32::from_rgb(22, 48, 36);
pub const DIFF_DEL_BG: Color32 = Color32::from_rgb(56, 26, 32);

/// Apply crisp high-contrast dark theme to the `egui::Context`.
pub fn configure_theme(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.panel_fill = BG_PANEL;
    visuals.window_fill = BG_CARD;
    visuals.extreme_bg_color = BG_CODE;
    visuals.faint_bg_color = BG_CANVAS;
    visuals.widgets.noninteractive.bg_fill = BG_PANEL;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.bg_fill = BG_CARD;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(42, 50, 66);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
    visuals.selection.bg_fill = Color32::from_rgb(38, 72, 112);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_CYAN);
    ctx.set_visuals(visuals);
}

pub const fn severity_color(sev: Severity) -> Color32 {
    match sev {
        Severity::Critical => Color32::from_rgb(255, 86, 102),
        Severity::High => Color32::from_rgb(255, 134, 82),
        Severity::Medium => Color32::from_rgb(245, 198, 74),
        Severity::Low => Color32::from_rgb(92, 188, 255),
        Severity::Nit => Color32::from_rgb(148, 160, 180),
    }
}

pub const fn verdict_color(kind: VerdictKind) -> Color32 {
    match kind {
        VerdictKind::Ready => Color32::from_rgb(78, 204, 128),
        VerdictKind::NotReady => Color32::from_rgb(255, 96, 106),
        VerdictKind::Blocked => Color32::from_rgb(206, 126, 255),
    }
}

pub const fn status_color(status: FindingStatus) -> Color32 {
    match status {
        FindingStatus::Open => Color32::from_rgb(220, 226, 236),
        FindingStatus::Accepted => Color32::from_rgb(245, 198, 74),
        FindingStatus::Dismissed => Color32::from_rgb(130, 140, 158),
        FindingStatus::Fixed => Color32::from_rgb(78, 204, 128),
    }
}

pub const fn post_merge_color(state: PostMergeState) -> Color32 {
    match state {
        PostMergeState::Pass => Color32::from_rgb(78, 204, 128),
        PostMergeState::Fail => Color32::from_rgb(255, 96, 106),
        PostMergeState::Pending => Color32::from_rgb(245, 198, 74),
        PostMergeState::Unknown => Color32::from_rgb(148, 160, 180),
    }
}

pub const fn token_color(kind: TokenKind) -> Color32 {
    match kind {
        TokenKind::Plain => Color32::from_rgb(214, 222, 235),
        TokenKind::Keyword => Color32::from_rgb(199, 146, 234),
        TokenKind::Type => Color32::from_rgb(255, 203, 107),
        TokenKind::String => Color32::from_rgb(152, 214, 134),
        TokenKind::Number => Color32::from_rgb(247, 140, 108),
        TokenKind::Comment => Color32::from_rgb(112, 126, 148),
        TokenKind::Function => Color32::from_rgb(130, 170, 255),
        TokenKind::Macro => Color32::from_rgb(236, 126, 198),
        TokenKind::Attribute => Color32::from_rgb(240, 190, 112),
        TokenKind::Operator => Color32::from_rgb(137, 221, 255),
    }
}

/// Build a language-aware token syntax-highlighted `LayoutJob` for an inline diff hunk snippet
/// (`REQ-UI-01`).
pub fn build_highlighted_snippet_job(snippet: &DiffHunkSnippet) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let lang = detect_language(&snippet.path);
    let mono = FontId::monospace(12.5);

    for (idx, line) in snippet.lines.iter().enumerate() {
        let (prefix, gutter_fg, bg) = match line.kind {
            DiffLineKind::Added => ("+", Color32::from_rgb(104, 220, 146), DIFF_ADD_BG),
            DiffLineKind::Removed => ("-", Color32::from_rgb(255, 122, 132), DIFF_DEL_BG),
            DiffLineKind::Context => (" ", TEXT_MUTED, Color32::TRANSPARENT),
            DiffLineKind::Meta => ("\\", TEXT_MUTED, Color32::TRANSPARENT),
        };
        let old_s = line
            .old_line
            .map_or_else(|| "    ".to_string(), |n| format!("{n:>4}"));
        let new_s = line
            .new_line
            .map_or_else(|| "    ".to_string(), |n| format!("{n:>4}"));

        job.append(
            &format!("{old_s} {new_s} {prefix} "),
            0.0,
            TextFormat {
                font_id: mono.clone(),
                color: gutter_fg,
                background: bg,
                ..Default::default()
            },
        );

        let (bounded, cut) = truncate_utf8(&line.text, MAX_HIGHLIGHT_LINE_BYTES);
        for tok in highlight_line(lang, bounded) {
            let color = match line.kind {
                DiffLineKind::Removed => Color32::from_rgb(255, 168, 174),
                _ => token_color(tok.kind),
            };
            job.append(
                tok.text,
                0.0,
                TextFormat {
                    font_id: mono.clone(),
                    color,
                    background: bg,
                    ..Default::default()
                },
            );
        }
        if cut {
            job.append(
                "...",
                0.0,
                TextFormat {
                    font_id: mono.clone(),
                    color: TEXT_MUTED,
                    background: bg,
                    ..Default::default()
                },
            );
        }

        if idx + 1 < snippet.lines.len() {
            job.append(
                "\n",
                0.0,
                TextFormat {
                    font_id: mono.clone(),
                    color: TEXT_MUTED,
                    ..Default::default()
                },
            );
        }
    }

    job
}

#[cfg(test)]
mod tests {
    use super::*;
    use pruenzli_core::review::SnippetLine;

    #[test]
    fn snippet_job_highlights_tokens_and_truncates_utf8_safely() {
        let long_utf8 = "let s = \"".to_string() + &"ü".repeat(400) + "\";";
        let snippet = DiffHunkSnippet {
            path: "src/main.rs".into(),
            start_line: 10,
            end_line: 12,
            lines: vec![
                SnippetLine {
                    kind: DiffLineKind::Context,
                    old_line: Some(10),
                    new_line: Some(10),
                    text: "fn demo() {".into(),
                },
                SnippetLine {
                    kind: DiffLineKind::Added,
                    old_line: None,
                    new_line: Some(11),
                    text: long_utf8,
                },
                SnippetLine {
                    kind: DiffLineKind::Removed,
                    old_line: Some(11),
                    new_line: None,
                    text: "    old_call();".into(),
                },
            ],
        };

        let job = build_highlighted_snippet_job(&snippet);
        assert!(job.text.contains("  10   10   fn demo() {"));
        assert!(job.text.contains("       11 + "));
        assert!(job.text.contains("..."));
        assert!(job.text.contains("  11      -     old_call();"));
        assert!(job.sections.len() > 5);
    }
}
