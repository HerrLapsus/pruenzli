//! Safe `$EDITOR` / `$VISUAL` launcher (`REQ-AGT-04`) jumping directly to `file:line` from both
//! Desktop GUI (detached with Unix zombie reaping) and TUI (blocking while raw mode is suspended).

use crate::git::is_absolute_path;
use crate::proc::{resolve_executable_path, strip_windows_verbatim_prefix, BLOCKED_SHELL_STEMS};
use pruenzli_core::review::normalize_rel_path;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Validated, shell-free editor launch plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorPlan {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub is_terminal_editor: bool,
}

/// Resolve a safe `$VISUAL` / `$EDITOR` invocation for `rel_path` (at optional `line`) strictly
/// verifying that the canonical target file resides inside `repo_dir` and stripping Windows `\\?\`
/// verbatim prefixes after containment verification.
pub fn resolve_editor_plan(
    repo_dir: &Path,
    rel_path: &str,
    line: Option<usize>,
    editor_override: Option<&str>,
) -> Result<EditorPlan, String> {
    if is_absolute_path(rel_path) {
        return Err(format!(
            "refusing to open absolute file path '{rel_path}'; expected a repository-relative path"
        ));
    }
    let clean_rel = normalize_rel_path(rel_path);
    if clean_rel.is_empty() {
        return Err(format!("invalid or unsafe relative file path '{rel_path}'"));
    }

    let canon_repo = fs::canonicalize(repo_dir).map_err(|e| {
        format!(
            "failed to canonicalize repository '{}': {e}",
            repo_dir.display()
        )
    })?;
    let candidate = canon_repo.join(&clean_rel);
    if !candidate.exists() {
        return Err(format!(
            "file '{}' does not exist in repository '{}'",
            clean_rel,
            strip_windows_verbatim_prefix(&canon_repo).display()
        ));
    }
    let canon_target = fs::canonicalize(&candidate)
        .map_err(|e| format!("failed to canonicalize '{}': {e}", candidate.display()))?;
    if !canon_target.starts_with(&canon_repo) || !canon_target.is_file() {
        return Err(format!(
            "refusing to open '{}': resolved path escapes repository boundary",
            clean_rel
        ));
    }

    let clean_repo_cwd = strip_windows_verbatim_prefix(&canon_repo);
    let clean_target = strip_windows_verbatim_prefix(&canon_target);

    let editor_raw = editor_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("VISUAL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(default_editor_command);

    let tokens = split_command_tokens(&editor_raw)?;
    let Some((raw_program, base_args)) = tokens.split_first() else {
        return Err("resolved $EDITOR command is empty".to_string());
    };

    validate_editor_program(raw_program)?;
    for arg in base_args {
        if arg.chars().any(char::is_control) {
            return Err("invalid control character in $EDITOR arguments".to_string());
        }
    }

    // Resolve bare executable names via PATH (allowing official GUI `.cmd` shims like `code.cmd`
    // on Windows while falling back to `raw_program` for tests / unit-level planning).
    let program = resolve_executable_path(raw_program, true)
        .map(|p| {
            strip_windows_verbatim_prefix(&p)
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| raw_program.clone());

    let mut args: Vec<String> = base_args.to_vec();
    let target_str = clean_target.to_string_lossy().into_owned();
    let stem = editor_stem(raw_program);
    let line_num = line.filter(|&l| l > 0);

    let is_terminal_editor = match stem.as_str() {
        "code" | "code-insiders" | "cursor" | "windsurf" | "codium" => {
            if let Some(l) = line_num {
                args.push("-g".to_string());
                args.push(format!("{target_str}:{l}"));
            } else {
                args.push(target_str);
            }
            false
        }
        "idea" | "goland" | "rustrover" | "pycharm" | "webstorm" | "clion" => {
            if let Some(l) = line_num {
                args.push("--line".to_string());
                args.push(l.to_string());
            }
            args.push(target_str);
            false
        }
        "zed" | "subl" | "sublime_text" => {
            if let Some(l) = line_num {
                args.push(format!("{target_str}:{l}"));
            } else {
                args.push(target_str);
            }
            false
        }
        "hx" | "helix" => {
            args.push("--".to_string());
            if let Some(l) = line_num {
                args.push(format!("{target_str}:{l}"));
            } else {
                args.push(target_str);
            }
            true
        }
        "vim" | "nvim" | "vi" | "nano" | "emacs" | "emacsclient" | "kak" | "micro" => {
            if let Some(l) = line_num {
                args.push(format!("+{l}"));
            }
            args.push("--".to_string());
            args.push(target_str);
            true
        }
        "notepad" | "notepad++" => {
            if stem == "notepad++" {
                if let Some(l) = line_num {
                    args.push(format!("-n{l}"));
                }
            }
            args.push(target_str);
            false
        }
        _ => {
            args.push(target_str);
            cfg!(unix)
        }
    };

    Ok(EditorPlan {
        program,
        args,
        cwd: clean_repo_cwd,
        is_terminal_editor,
    })
}

/// Launch a GUI editor non-blocking (for Desktop GUI) and reap its exit status on a lightweight
/// background thread so Unix never accumulates `<defunct>` zombie processes.
pub fn launch_editor_detached(plan: &EditorPlan) -> Result<(), String> {
    if plan.is_terminal_editor {
        return Err(format!(
            "configured editor '{}' is a terminal editor; set VISUAL/EDITOR to a GUI editor (e.g. 'code', 'cursor', 'zed') or open from pruenzli-tui",
            plan.program
        ));
    }
    spawn_detached_reaped(plan)
}

/// Launch an editor from TUI (inherits stdio for terminal editors, detached for GUI editors).
pub fn launch_editor_from_tui(plan: &EditorPlan) -> Result<(), String> {
    if plan.is_terminal_editor {
        let status = Command::new(&plan.program)
            .args(&plan.args)
            .current_dir(&plan.cwd)
            .status()
            .map_err(|e| format!("failed to launch terminal editor '{}': {e}", plan.program))?;
        if !status.success() {
            return Err(format!(
                "editor '{}' exited with status {}",
                plan.program,
                status.code().unwrap_or(-1)
            ));
        }
        Ok(())
    } else {
        spawn_detached_reaped(plan)
    }
}

fn spawn_detached_reaped(plan: &EditorPlan) -> Result<(), String> {
    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args)
        .current_dir(&plan.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(crate::proc::CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch editor '{}': {e}", plan.program))?;
    let _ = std::thread::Builder::new()
        .name("pruenzli-editor-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

fn default_editor_command() -> String {
    if resolve_executable_path("code", true).is_some() {
        return "code".to_string();
    }
    #[cfg(windows)]
    {
        "notepad".to_string()
    }
    #[cfg(not(windows))]
    {
        "vi".to_string()
    }
}

fn editor_stem(program: &str) -> String {
    let base = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".cmd"))
        .or_else(|| base.strip_suffix(".bat"))
        .or_else(|| base.strip_suffix(".com"))
        .unwrap_or(&base)
        .to_string()
}

fn validate_editor_program(program: &str) -> Result<(), String> {
    if program.is_empty()
        || program.starts_with('-')
        || program.ends_with('.')
        || program.chars().any(char::is_control)
    {
        return Err(format!("invalid $EDITOR executable '{program}'"));
    }
    if program.split(['/', '\\']).any(|seg| seg == "..") {
        return Err(format!(
            "refusing $EDITOR path containing '..': '{program}'"
        ));
    }
    let has_sep = program.contains('/') || program.contains('\\');
    if has_sep && !is_absolute_path(program) {
        return Err(format!(
            "refusing relative $EDITOR path '{program}' (use a bare command name or absolute path)"
        ));
    }

    let base_lower = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    let blocked_exts = [
        ".bat", ".ps1", ".vbs", ".vbe", ".js", ".jse", ".wsf", ".wsh", ".hta", ".com", ".pif",
    ];
    if blocked_exts.iter().any(|ext| base_lower.ends_with(ext)) {
        return Err(format!("refusing script executable '{program}' as $EDITOR"));
    }

    let stem = editor_stem(program);
    if BLOCKED_SHELL_STEMS.contains(&stem.as_str()) {
        return Err(format!("refusing to launch shell '{program}' as $EDITOR"));
    }
    Ok(())
}

/// Split an `$EDITOR` command string into argv tokens respecting single/double quotes (no shell)
/// and Win32 backslash-before-quote runs (`\"`, `\\"`).
pub fn split_command_tokens(raw: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_token = false;
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && !in_single {
            let mut bs_count = 0usize;
            while i + bs_count < chars.len() && chars[i + bs_count] == '\\' {
                bs_count += 1;
            }
            if i + bs_count < chars.len() && chars[i + bs_count] == '"' {
                // Win32 / POSIX rule: 2k backslashes + `"` => k literal backslashes + quote toggle;
                // 2k+1 backslashes + `"` => k literal backslashes + literal `"`.
                for _ in 0..(bs_count / 2) {
                    current.push('\\');
                }
                if bs_count % 2 == 1 {
                    current.push('"');
                } else {
                    in_double = !in_double;
                }
                has_token = true;
                i += bs_count + 1;
                continue;
            }
            if cfg!(unix)
                && !in_double
                && bs_count == 1
                && i + 1 < chars.len()
                && (chars[i + 1].is_whitespace() || chars[i + 1] == '\'')
            {
                current.push(chars[i + 1]);
                has_token = true;
                i += 2;
                continue;
            }
            for _ in 0..bs_count {
                current.push('\\');
            }
            has_token = true;
            i += bs_count;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            has_token = true;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
            has_token = true;
        } else if ch.is_whitespace() && !in_single && !in_double {
            if has_token {
                tokens.push(std::mem::take(&mut current));
                has_token = false;
            }
        } else {
            current.push(ch);
            has_token = true;
        }
        i += 1;
    }

    if in_single || in_double {
        return Err("unterminated quote in $EDITOR / $VISUAL".to_string());
    }
    if has_token {
        tokens.push(current);
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn resolves_vscode_jetbrains_nvim_line_jumps_and_blocks_traversal_and_shells() {
        let tmp = std::env::temp_dir().join(format!(
            "pruenzli-editor-test-{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let src = tmp.join("src");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("lib.rs");
        fs::write(&file, "pub fn ok() {}\n").unwrap();

        let vs = resolve_editor_plan(&tmp, "src/lib.rs", Some(42), Some("code --reuse-window"))
            .expect("vscode plan");
        assert!(!vs.is_terminal_editor);
        assert_eq!(vs.args[0], "--reuse-window");
        assert_eq!(vs.args[1], "-g");
        assert!(vs.args[2].ends_with(":42"));

        let jb = resolve_editor_plan(&tmp, "src/lib.rs", Some(15), Some("rustrover"))
            .expect("jetbrains plan");
        assert!(!jb.is_terminal_editor);
        assert_eq!(jb.args[0], "--line");
        assert_eq!(jb.args[1], "15");

        let nv = resolve_editor_plan(&tmp, "src/lib.rs", Some(7), Some("nvim")).expect("nvim plan");
        assert!(nv.is_terminal_editor);
        assert_eq!(nv.args[0], "+7");
        assert_eq!(nv.args[1], "--");

        assert!(resolve_editor_plan(&tmp, "/etc/passwd", Some(1), Some("nvim")).is_err());
        assert!(resolve_editor_plan(&tmp, "../../etc/passwd", Some(1), Some("nvim")).is_err());
        assert!(resolve_editor_plan(&tmp, "src/lib.rs", Some(1), Some("bash -c evil")).is_err());
        assert!(resolve_editor_plan(&tmp, "src/lib.rs", Some(1), Some("./evil-editor")).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn splits_quoted_windows_editor_paths_and_trailing_backslashes() {
        let toks = split_command_tokens("\"C:\\Program Files\\VS Code\\Code.exe\" --wait").unwrap();
        assert_eq!(toks, vec!["C:\\Program Files\\VS Code\\Code.exe", "--wait"]);

        let escaped = split_command_tokens("\"C:\\dir\\\\\" --flag").unwrap();
        assert_eq!(escaped, vec!["C:\\dir\\", "--flag"]);
    }
}
