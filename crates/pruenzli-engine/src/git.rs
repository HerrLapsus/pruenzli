//! Local Git repository validation, safe diff loading, `.pruenzli.yml` loading, and bounded
//! symlink-safe context doc loading.

use crate::proc::{run_command_argv, ProcOptions};
use pruenzli_core::config::{parse_repo_config, RepoConfig};
use pruenzli_core::diff::truncate_utf8;
use pruenzli_core::review::ContextDoc;
use std::fs;
use std::path::{Path, PathBuf};

/// Maximum unified diff size loaded from git (8 MB).
pub const MAX_GIT_DIFF_BYTES: usize = 8 * 1024 * 1024;
/// Maximum `.pruenzli.yml` size (128 KB).
const MAX_CONFIG_BYTES: usize = 128 * 1024;
/// Maximum size of any single context document before truncation (24 KB).
const MAX_SINGLE_DOC_BYTES: usize = 24 * 1024;

/// Cross-platform absolute path check accepting POSIX `/...`, Windows drive-rooted `C:\...` /
/// `C:/...`, and Windows UNC `\\server\share\...`, while rejecting drive-relative `C:foo`.
pub fn is_absolute_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') {
        return true;
    }
    if trimmed.starts_with("\\\\") && trimmed.len() > 2 {
        return true;
    }
    let bytes = trimmed.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Validate a git ref name (e.g. `main`, `origin/main`, `HEAD~1`) against flag/control injection.
pub fn validate_git_ref(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return Err("git ref must be 1..=256 characters".to_string());
    }
    if trimmed.starts_with('-') {
        return Err(format!(
            "invalid git ref '{trimmed}': cannot start with '-'"
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "invalid git ref '{trimmed}': whitespace and control characters are not allowed"
        ));
    }
    if trimmed.contains("..") || trimmed.contains("@{") || trimmed.contains('\\') {
        return Err(format!(
            "invalid git ref '{trimmed}': forbidden sequence ('..', '@{{', or '\\')"
        ));
    }
    Ok(trimmed.to_string())
}

/// Validate and canonicalize a local repository directory path.
pub fn validate_repo_dir(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err("repository path cannot be empty or contain control characters".to_string());
    }
    let path = PathBuf::from(trimmed);
    if !path.exists() {
        return Err(format!("repository path does not exist: '{trimmed}'"));
    }
    if !path.is_dir() {
        return Err(format!("repository path is not a directory: '{trimmed}'"));
    }
    fs::canonicalize(&path).map_err(|e| format!("failed to canonicalize '{trimmed}': {e}"))
}

/// Verify that `repo_dir` is inside a Git worktree and return its canonical top-level path.
pub async fn resolve_git_toplevel(repo_dir: &Path, timeout_secs: u64) -> Result<PathBuf, String> {
    let out = run_command_argv(
        "git",
        &["rev-parse".to_string(), "--show-toplevel".to_string()],
        ProcOptions {
            cwd: Some(repo_dir),
            stdin: None,
            timeout_secs: timeout_secs.min(30),
            max_stdout_bytes: 16 * 1024,
            keep_prefix_on_overflow: false,
        },
    )
    .await?;

    if out.exit_code != 0 {
        return Err(format!(
            "'{}' is not a git repository: {}",
            repo_dir.display(),
            out.stderr.trim()
        ));
    }
    let toplevel = out.stdout.trim();
    if toplevel.is_empty() {
        return Err(format!(
            "git rev-parse returned empty toplevel for '{}'",
            repo_dir.display()
        ));
    }
    fs::canonicalize(toplevel).map_err(|e| format!("failed to canonicalize git root: {e}"))
}

/// Load a unified diff against `base_ref` (using `merge-base` when available) plus current `HEAD` SHA.
pub async fn load_local_diff(
    repo_dir: &Path,
    base_ref: &str,
    committed_only: bool,
    timeout_secs: u64,
) -> Result<(String, Option<String>), String> {
    let safe_base = validate_git_ref(base_ref)?;

    let head_sha = run_command_argv(
        "git",
        &["rev-parse".to_string(), "HEAD".to_string()],
        ProcOptions {
            cwd: Some(repo_dir),
            stdin: None,
            timeout_secs: 15,
            max_stdout_bytes: 4096,
            keep_prefix_on_overflow: false,
        },
    )
    .await
    .ok()
    .filter(|o| o.exit_code == 0)
    .map(|o| o.stdout.trim().to_string())
    .filter(|s| !s.is_empty());

    // Compute merge-base when comparing against a branch/ref other than HEAD.
    let diff_base = if safe_base == "HEAD" {
        "HEAD".to_string()
    } else {
        let mb = run_command_argv(
            "git",
            &[
                "merge-base".to_string(),
                safe_base.clone(),
                "HEAD".to_string(),
            ],
            ProcOptions {
                cwd: Some(repo_dir),
                stdin: None,
                timeout_secs: 15,
                max_stdout_bytes: 4096,
                keep_prefix_on_overflow: false,
            },
        )
        .await;
        match mb {
            Ok(o) if o.exit_code == 0 && !o.stdout.trim().is_empty() => o.stdout.trim().to_string(),
            _ => safe_base.clone(),
        }
    };

    let mut args = vec![
        "diff".to_string(),
        "--no-ext-diff".to_string(),
        "--no-textconv".to_string(),
        "--unified=3".to_string(),
    ];
    if committed_only {
        args.push(format!("{diff_base}..HEAD"));
    } else {
        args.push(diff_base);
    }

    let diff_out = run_command_argv(
        "git",
        &args,
        ProcOptions {
            cwd: Some(repo_dir),
            stdin: None,
            timeout_secs: timeout_secs.max(30),
            max_stdout_bytes: MAX_GIT_DIFF_BYTES,
            keep_prefix_on_overflow: true,
        },
    )
    .await?;

    if diff_out.exit_code != 0 {
        return Err(format!(
            "git diff against '{safe_base}' failed (exit {}): {}",
            diff_out.exit_code,
            diff_out.stderr.trim()
        ));
    }

    Ok((diff_out.stdout, head_sha))
}

/// Expand a full or short commit SHA via `git rev-parse --verify <sha>^{commit}`.
pub async fn expand_commit_sha_local(repo_dir: &Path, sha: &str) -> Option<String> {
    let trimmed = sha.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.chars().any(char::is_control) {
        return None;
    }
    let spec = format!("{trimmed}^{{commit}}");
    let out = run_command_argv(
        "git",
        &["rev-parse".to_string(), "--verify".to_string(), spec],
        ProcOptions {
            cwd: Some(repo_dir),
            stdin: None,
            timeout_secs: 15,
            max_stdout_bytes: 1024,
            keep_prefix_on_overflow: false,
        },
    )
    .await
    .ok()?;

    if out.exit_code == 0 {
        let resolved = out.stdout.trim();
        if resolved.len() == 40 && resolved.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(resolved.to_string());
        }
    }
    None
}

/// Safely read a file strictly contained within `repo_root` (blocking symlinks that escape the repo)
/// up to `max_bytes`.
fn read_repo_file_bounded(
    repo_root: &Path,
    candidate: &Path,
    max_bytes: usize,
) -> Result<Option<(String, bool)>, String> {
    if !candidate.exists() {
        return Ok(None);
    }
    let canon_root = fs::canonicalize(repo_root)
        .map_err(|e| format!("failed to canonicalize repo root: {e}"))?;
    let canon_file = match fs::canonicalize(candidate) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    if !canon_file.starts_with(&canon_root) || !canon_file.is_file() {
        return Ok(None);
    }

    let bytes = fs::read(&canon_file)
        .map_err(|e| format!("failed reading '{}': {e}", candidate.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let (head, truncated) = truncate_utf8(&text, max_bytes);
    Ok(Some((head.to_string(), truncated)))
}

/// Load `.pruenzli.yml` from `repo_dir` (returning defaults if absent).
pub fn load_repo_config(repo_dir: &Path) -> Result<RepoConfig, String> {
    let cfg_path = repo_dir.join(".pruenzli.yml");
    let Some((content, truncated)) = read_repo_file_bounded(repo_dir, &cfg_path, MAX_CONFIG_BYTES)?
    else {
        return Ok(RepoConfig::default());
    };
    if truncated {
        return Err(".pruenzli.yml exceeds 128 KB maximum size".to_string());
    }
    parse_repo_config(&content)
}

/// Load bounded repository context docs (`AGENTS.md`, `CLAUDE.md`, `README.md`, `docs/*.md`,
/// `docs/adr/*.md`) safely contained inside `repo_dir`.
pub fn load_context_docs(repo_dir: &Path, total_budget_bytes: usize) -> Vec<ContextDoc> {
    if total_budget_bytes == 0 {
        return Vec::new();
    }

    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
    for root_doc in ["AGENTS.md", "CLAUDE.md", "README.md"] {
        let p = repo_dir.join(root_doc);
        if p.exists() {
            candidates.push((root_doc.to_string(), p));
        }
    }

    for sub in ["docs", "docs/adr"] {
        let dir = repo_dir.join(sub);
        if let Ok(entries) = fs::read_dir(&dir) {
            let mut md_files: Vec<(String, PathBuf)> = entries
                .filter_map(Result::ok)
                .filter_map(|e| {
                    let path = e.path();
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.to_ascii_lowercase().ends_with(".md") {
                        Some((format!("{sub}/{name}"), path))
                    } else {
                        None
                    }
                })
                .collect();
            md_files.sort_by(|a, b| a.0.cmp(&b.0));
            candidates.extend(md_files);
        }
    }

    let mut docs = Vec::new();
    let mut remaining = total_budget_bytes;

    for (rel, path) in candidates {
        if remaining == 0 {
            break;
        }
        let cap = remaining.min(MAX_SINGLE_DOC_BYTES);
        if let Ok(Some((content, truncated))) = read_repo_file_bounded(repo_dir, &path, cap) {
            if !content.trim().is_empty() {
                remaining = remaining.saturating_sub(content.len());
                docs.push(ContextDoc {
                    path: rel,
                    content,
                    truncated,
                });
            }
        }
    }

    docs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_absolute_path_handles_posix_windows_drive_and_unc() {
        assert!(is_absolute_path("/home/user/repo"));
        assert!(is_absolute_path("C:\\Users\\chris\\repo"));
        assert!(is_absolute_path("D:/work/repo"));
        assert!(is_absolute_path("\\\\server\\share\\repo"));
        assert!(!is_absolute_path("C:relative\\path"));
        assert!(!is_absolute_path("./relative"));
    }

    #[test]
    fn validate_git_ref_rejects_flags_and_traversal() {
        assert!(validate_git_ref("main").is_ok());
        assert!(validate_git_ref("origin/main").is_ok());
        assert!(validate_git_ref("HEAD~1").is_ok());
        assert!(validate_git_ref("--exec=evil").is_err());
        assert!(validate_git_ref("main..HEAD").is_err());
        assert!(validate_git_ref("main branch").is_err());
    }
}
