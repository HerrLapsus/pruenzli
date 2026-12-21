//! Unified diff parser, ignore/focus filtering, UTF-8 safe budgets, and inline snippet extraction.

use crate::config::glob_match;
use crate::review::{normalize_rel_path, DiffHunkSnippet, DiffLineKind, Finding, SnippetLine};
use serde::{Deserialize, Serialize};

/// Parsed unified diff for a single file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFile {
    pub old_path: Option<String>,
    pub new_path: String,
    pub is_binary: bool,
    pub is_deleted: bool,
    pub is_renamed: bool,
    pub hunks: Vec<DiffHunk>,
}

/// A single unified diff hunk with tracked old/new line numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub header: String,
    pub lines: Vec<SnippetLine>,
}

/// Truncate a UTF-8 string cleanly at or below `max_bytes` without ever panicking.
pub fn truncate_utf8(input: &str, max_bytes: usize) -> (&str, bool) {
    if input.len() <= max_bytes {
        return (input, false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (&input[..end], true)
}

/// Parse a standard `git diff` unified diff in a single $O(n)$ pass.
pub fn parse_unified_diff(raw: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut current_file: Option<DiffFile> = None;
    let mut current_hunk: Option<DiffHunk> = None;
    let mut old_cursor: usize = 0;
    let mut new_cursor: usize = 0;

    let flush_hunk = |file: &mut Option<DiffFile>, hunk: &mut Option<DiffHunk>| {
        if let (Some(f), Some(h)) = (file.as_mut(), hunk.take()) {
            f.hunks.push(h);
        }
    };

    let flush_file =
        |files: &mut Vec<DiffFile>, file: &mut Option<DiffFile>, hunk: &mut Option<DiffHunk>| {
            flush_hunk(file, hunk);
            if let Some(f) = file.take() {
                files.push(f);
            }
        };

    for raw_line in raw.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);

        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush_file(&mut files, &mut current_file, &mut current_hunk);
            let (old_p, new_p) = parse_diff_git_header(rest);
            current_file = Some(DiffFile {
                old_path: Some(old_p),
                new_path: new_p,
                is_binary: false,
                is_deleted: false,
                is_renamed: false,
                hunks: Vec::new(),
            });
            continue;
        }

        if let Some(file) = current_file.as_mut() {
            if current_hunk.is_none() {
                if let Some(from) = line.strip_prefix("rename from ") {
                    file.old_path = Some(clean_diff_path(from, false));
                    file.is_renamed = true;
                    continue;
                }
                if let Some(to) = line.strip_prefix("rename to ") {
                    file.new_path = clean_diff_path(to, false);
                    file.is_renamed = true;
                    continue;
                }
                if line.starts_with("deleted file mode ") {
                    file.is_deleted = true;
                    continue;
                }
                if line.starts_with("Binary files ") || line == "GIT binary patch" {
                    file.is_binary = true;
                    continue;
                }
                if let Some(old_hdr) = line.strip_prefix("--- ") {
                    if old_hdr == "/dev/null" {
                        file.old_path = None;
                    } else {
                        file.old_path = Some(clean_diff_path(old_hdr, true));
                    }
                    continue;
                }
                if let Some(new_hdr) = line.strip_prefix("+++ ") {
                    if new_hdr == "/dev/null" {
                        file.is_deleted = true;
                    } else {
                        file.new_path = clean_diff_path(new_hdr, true);
                    }
                    continue;
                }
            }

            if line.starts_with("@@ ") {
                flush_hunk(&mut current_file, &mut current_hunk);
                if let Some((os, oc, ns, nc)) = parse_hunk_header(line) {
                    old_cursor = os;
                    new_cursor = ns;
                    current_hunk = Some(DiffHunk {
                        old_start: os,
                        old_count: oc,
                        new_start: ns,
                        new_count: nc,
                        header: line.to_string(),
                        lines: Vec::new(),
                    });
                }
                continue;
            }

            if let Some(hunk) = current_hunk.as_mut() {
                if let Some(added) = line.strip_prefix('+') {
                    hunk.lines.push(SnippetLine {
                        old_line: None,
                        new_line: Some(new_cursor),
                        kind: DiffLineKind::Added,
                        text: added.to_string(),
                    });
                    new_cursor = new_cursor.saturating_add(1);
                } else if let Some(removed) = line.strip_prefix('-') {
                    hunk.lines.push(SnippetLine {
                        old_line: Some(old_cursor),
                        new_line: None,
                        kind: DiffLineKind::Removed,
                        text: removed.to_string(),
                    });
                    old_cursor = old_cursor.saturating_add(1);
                } else if let Some(ctx) = line.strip_prefix(' ') {
                    hunk.lines.push(SnippetLine {
                        old_line: Some(old_cursor),
                        new_line: Some(new_cursor),
                        kind: DiffLineKind::Context,
                        text: ctx.to_string(),
                    });
                    old_cursor = old_cursor.saturating_add(1);
                    new_cursor = new_cursor.saturating_add(1);
                } else if line.starts_with("\\ No newline") {
                    hunk.lines.push(SnippetLine {
                        old_line: None,
                        new_line: None,
                        kind: DiffLineKind::Meta,
                        text: line.to_string(),
                    });
                }
            }
        }
    }

    flush_file(&mut files, &mut current_file, &mut current_hunk);
    files
}

fn strip_trailing_tab_outside_quotes(raw: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == '\t' && !in_quotes {
            return &raw[..idx];
        }
    }
    raw
}

fn unescape_git_quoted(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            match next {
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'0'..=b'3' if i + 3 < bytes.len() => {
                    let b1 = bytes[i + 1];
                    let b2 = bytes[i + 2];
                    let b3 = bytes[i + 3];
                    if (b'0'..=b'7').contains(&b2) && (b'0'..=b'7').contains(&b3) {
                        let val = ((b1 - b'0') << 6) | ((b2 - b'0') << 3) | (b3 - b'0');
                        out.push(val);
                        i += 4;
                    } else {
                        out.push(next);
                        i += 2;
                    }
                }
                _ => {
                    out.push(next);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn clean_diff_path(raw: &str, strip_git_ab_prefix: bool) -> String {
    let without_tab = strip_trailing_tab_outside_quotes(raw).trim();
    let unquoted =
        if without_tab.len() >= 2 && without_tab.starts_with('"') && without_tab.ends_with('"') {
            unescape_git_quoted(&without_tab[1..without_tab.len() - 1])
        } else {
            without_tab.to_string()
        };

    let stripped = if strip_git_ab_prefix {
        unquoted
            .strip_prefix("a/")
            .or_else(|| unquoted.strip_prefix("b/"))
            .unwrap_or(&unquoted)
    } else {
        unquoted.as_str()
    };
    normalize_rel_path(stripped)
}

fn take_diff_header_token(input: &str) -> (String, &str) {
    let trimmed = input.trim_start();
    if let Some(after_open) = trimmed.strip_prefix('"') {
        let mut escaped = false;
        for (idx, ch) in after_open.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                let raw_tok = &trimmed[..idx + 2];
                let rest = &after_open[idx + 1..];
                return (raw_tok.to_string(), rest);
            }
        }
        return (trimmed.to_string(), "");
    }

    if let Some(split_idx) = trimmed.find(" \"b/") {
        return (trimmed[..split_idx].to_string(), &trimmed[split_idx + 1..]);
    }
    if let Some(split_idx) = trimmed.find(" b/") {
        return (trimmed[..split_idx].to_string(), &trimmed[split_idx + 1..]);
    }
    match trimmed.split_once(char::is_whitespace) {
        Some((tok, rest)) => (tok.to_string(), rest),
        None => (trimmed.to_string(), ""),
    }
}

fn parse_diff_git_header(rest: &str) -> (String, String) {
    let (tok_a, remainder) = take_diff_header_token(rest);
    let (tok_b, _) = take_diff_header_token(remainder);
    let a = clean_diff_path(&tok_a, true);
    let b = if tok_b.trim().is_empty() {
        a.clone()
    } else {
        clean_diff_path(&tok_b, true)
    };
    (a, b)
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix("@@ ")?;
    let end_idx = rest.find(" @@")?;
    let ranges = &rest[..end_idx];
    let mut parts = ranges.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let (os, oc) = parse_range(old_part)?;
    let (ns, nc) = parse_range(new_part)?;
    Some((os, oc, ns, nc))
}

fn parse_range(raw: &str) -> Option<(usize, usize)> {
    if let Some((start, count)) = raw.split_once(',') {
        Some((start.parse().ok()?, count.parse().ok()?))
    } else {
        Some((raw.parse().ok()?, 1))
    }
}

/// Filter out ignored files and prioritize `focus` globs first (preserving relative order).
pub fn filter_diff_files(
    files: Vec<DiffFile>,
    ignore_globs: &[String],
    focus_globs: &[String],
) -> Vec<DiffFile> {
    let mut focused = Vec::new();
    let mut normal = Vec::new();

    for file in files {
        let path = file.new_path.as_str();
        if ignore_globs.iter().any(|g| glob_match(g, path)) {
            continue;
        }
        if focus_globs.iter().any(|g| glob_match(g, path)) {
            focused.push(file);
        } else {
            normal.push(file);
        }
    }

    focused.extend(normal);
    focused
}

/// Render parsed diff files back into unified diff text within a UTF-8 safe byte budget.
pub fn render_filtered_diff(files: &[DiffFile], byte_budget: usize) -> (String, bool) {
    let mut out = String::new();
    let mut truncated = false;

    for file in files {
        let mut block = String::new();
        let old_p = file.old_path.as_deref().unwrap_or(&file.new_path);
        block.push_str(&format!("diff --git a/{old_p} b/{}\n", file.new_path));
        if file.is_binary {
            block.push_str(&format!(
                "Binary files a/{old_p} and b/{} differ\n",
                file.new_path
            ));
        } else {
            if file.old_path.is_none() {
                block.push_str("--- /dev/null\n");
            } else {
                block.push_str(&format!("--- a/{old_p}\n"));
            }
            if file.is_deleted {
                block.push_str("+++ /dev/null\n");
            } else {
                block.push_str(&format!("+++ b/{}\n", file.new_path));
            }
            for hunk in &file.hunks {
                block.push_str(&hunk.header);
                block.push('\n');
                for l in &hunk.lines {
                    match l.kind {
                        DiffLineKind::Added => block.push('+'),
                        DiffLineKind::Removed => block.push('-'),
                        DiffLineKind::Context => block.push(' '),
                        DiffLineKind::Meta => {}
                    }
                    block.push_str(&l.text);
                    block.push('\n');
                }
            }
        }

        if out.len().saturating_add(block.len()) > byte_budget {
            let remaining = byte_budget.saturating_sub(out.len());
            if remaining > 0 {
                let (head, _) = truncate_utf8(&block, remaining);
                out.push_str(head);
            }
            truncated = true;
            break;
        }
        out.push_str(&block);
    }

    (out, truncated)
}

/// Extract a bounded inline diff snippet centered around `line..=end_line` for quick inspection.
pub fn extract_snippet(
    files: &[DiffFile],
    path: &str,
    line: usize,
    end_line: Option<usize>,
    radius: usize,
) -> Option<DiffHunkSnippet> {
    let target_path = normalize_rel_path(path);
    if target_path.is_empty() {
        return None;
    }

    // Prefer exact match first, falling back to a path-boundary suffix match.
    let file = files
        .iter()
        .find(|f| f.new_path == target_path || f.old_path.as_deref() == Some(target_path.as_str()))
        .or_else(|| {
            let suffix = format!("/{target_path}");
            files.iter().find(|f| f.new_path.ends_with(&suffix))
        })?;

    if file.hunks.is_empty() {
        return None;
    }

    let target_end = end_line.unwrap_or(line).max(line);
    let best_hunk = file.hunks.iter().min_by_key(|h| {
        let (h_start, h_count) = if file.is_deleted || (h.new_count == 0 && h.old_count > 0) {
            (h.old_start, h.old_count)
        } else {
            (h.new_start, h.new_count)
        };
        let h_end = h_start.saturating_add(h_count.saturating_sub(1));
        if line >= h_start && line <= h_end {
            0usize
        } else if line < h_start {
            h_start - line
        } else {
            line - h_end
        }
    })?;

    let mut first_match: Option<usize> = None;
    let mut last_match: Option<usize> = None;
    for (idx, sl) in best_hunk.lines.iter().enumerate() {
        let num = if file.is_deleted {
            sl.old_line.or(sl.new_line)
        } else {
            sl.new_line.or(sl.old_line)
        };
        if let Some(n) = num {
            if n >= line && n <= target_end {
                if first_match.is_none() {
                    first_match = Some(idx);
                }
                last_match = Some(idx);
            }
        }
    }

    const MAX_LINES: usize = 40;
    let (slice_start, slice_end) = match (first_match, last_match) {
        (Some(f), Some(l)) => {
            let start = f.saturating_sub(radius);
            let end = l
                .saturating_add(radius)
                .saturating_add(1)
                .min(best_hunk.lines.len());
            if end - start > MAX_LINES {
                (start, start + MAX_LINES)
            } else {
                (start, end)
            }
        }
        _ => {
            let end = best_hunk.lines.len().min(MAX_LINES);
            (0, end)
        }
    };

    let lines = best_hunk.lines[slice_start..slice_end].to_vec();
    let start_line = lines
        .iter()
        .find_map(|l| l.new_line.or(l.old_line))
        .unwrap_or(best_hunk.new_start);
    let actual_end_line = lines
        .iter()
        .rev()
        .find_map(|l| l.new_line.or(l.old_line))
        .unwrap_or(start_line);

    Some(DiffHunkSnippet {
        path: file.new_path.clone(),
        start_line,
        end_line: actual_end_line,
        lines,
    })
}

/// Populate `finding.snippet` for every finding that references a file & line in the diff.
pub fn attach_snippets(findings: &mut [Finding], files: &[DiffFile]) {
    for finding in findings {
        if finding.snippet.is_some() {
            continue;
        }
        if let Some(path) = finding.path.as_deref() {
            let line = finding.line.unwrap_or(1);
            finding.snippet = extract_snippet(files, path, line, finding.end_line, 6);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_DIFF: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,4 +10,5 @@ pub fn add(a: i32, b: i32) -> i32 {
     let x = a;
-    x + b
+    let y = b;
+    x.saturating_add(y)
 }
diff --git a/docs/old.md b/docs/new.md
similarity index 100%
rename from docs/old.md
rename to docs/new.md
diff --git a/assets/logo.png b/assets/logo.png
Binary files a/assets/logo.png and b/assets/logo.png differ
";

    #[test]
    fn parses_hunks_renames_and_binaries() {
        let files = parse_unified_diff(SAMPLE_DIFF);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].new_path, "src/lib.rs");
        assert_eq!(files[0].hunks.len(), 1);
        assert_eq!(files[0].hunks[0].lines.len(), 5);
        assert_eq!(files[0].hunks[0].lines[2].new_line, Some(11));
        assert_eq!(files[0].hunks[0].lines[2].kind, DiffLineKind::Added);

        assert!(files[1].is_renamed);
        assert_eq!(files[1].old_path.as_deref(), Some("docs/old.md"));
        assert_eq!(files[1].new_path, "docs/new.md");

        assert!(files[2].is_binary);
    }

    #[test]
    fn extracts_targeted_snippet_for_finding() {
        let files = parse_unified_diff(SAMPLE_DIFF);
        let snippet = extract_snippet(&files, "src/lib.rs", 12, None, 2).expect("snippet");
        assert_eq!(snippet.path, "src/lib.rs");
        assert!(snippet
            .lines
            .iter()
            .any(|l| l.text.contains("saturating_add")));
    }

    #[test]
    fn filters_ignore_and_prioritizes_focus() {
        let files = parse_unified_diff(SAMPLE_DIFF);
        let filtered =
            filter_diff_files(files, &["assets/**".to_string()], &["docs/**".to_string()]);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].new_path, "docs/new.md");
        assert_eq!(filtered[1].new_path, "src/lib.rs");
    }

    #[test]
    fn truncate_utf8_respects_multibyte_boundaries() {
        let s = "héllo 🌍";
        let (head, truncated) = truncate_utf8(s, 2);
        assert!(truncated);
        assert_eq!(head, "h");
    }

    #[test]
    fn handles_a_prefix_repo_dirs_mixed_quotes_octal_utf8_crlf_and_deleted_files() {
        let diff = "diff --git a/a/foo.rs \"b/caf\\303\\251 file.rs\"\r\n\
--- a/a/foo.rs\t2026-01-01\r\n\
+++ \"b/caf\\303\\251 file.rs\"\t2026-01-01\r\n\
@@ -1,1 +1,1 @@\r\n\
-old\r\n\
+new\r\n\
diff --git a/dead.rs b/dead.rs\r\n\
deleted file mode 100644\r\n\
--- a/dead.rs\r\n\
+++ /dev/null\r\n\
@@ -5,2 +0,0 @@\r\n\
-gone1\r\n\
-gone2\r\n";
        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].old_path.as_deref(), Some("a/foo.rs"));
        assert_eq!(files[0].new_path, "café file.rs");
        assert!(files[1].is_deleted);
        assert!(parse_unified_diff("").is_empty());

        // Extreme radius must not overflow
        let snip = extract_snippet(&files, "café file.rs", 1, None, usize::MAX).expect("snip");
        assert_eq!(snip.lines.len(), 2);

        let del_snip = extract_snippet(&files, "dead.rs", 6, None, 2).expect("deleted snip");
        assert!(del_snip.lines.iter().any(|l| l.text == "gone2"));

        let (rendered, truncated) = render_filtered_diff(&files, 45);
        assert!(truncated);
        assert!(rendered.len() <= 45);
    }
}
