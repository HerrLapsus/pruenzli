//! Official `gh` CLI adapter for read-only PR loading, explicitly confirmed PR comment publishing
//! (`REQ-GH-01`), and basic post-merge CI check + first failing error excerpt (`REQ-POST-01`).

use crate::git::expand_commit_sha_local;
use crate::proc::{redact_secrets, run_command_argv, ProcOptions};
use crate::runner::redact_and_bound_cli_detail;
use crate::store::ensure_neutral_cwd;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Maximum PR diff bytes read from `gh pr diff` (8 MB).
const MAX_PR_DIFF_BYTES: usize = 8 * 1024 * 1024;
/// Maximum PR comment body size (24 KB).
const MAX_COMMENT_BYTES: usize = 24 * 1024;
/// Maximum failed workflow log bytes retained for error excerpt extraction (2 MB prefix).
const MAX_FAILED_LOG_BYTES: usize = 2 * 1024 * 1024;

/// Metadata fetched read-only via `gh pr view`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrMetadata {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub body: String,
    pub base_ref: String,
    pub head_sha: String,
    pub state: String,
    pub merge_commit_sha: Option<String>,
}

/// Loaded PR metadata + unified diff + raw 8 MB truncation flag.
#[derive(Debug, Clone)]
pub struct PrDiffLoad {
    pub meta: PrMetadata,
    pub diff: String,
    pub raw_truncated: bool,
}

/// Overall state of the basic post-merge CI check (`REQ-POST-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PostMergeState {
    Pass,
    Fail,
    Pending,
    Unknown,
}

impl PostMergeState {
    pub const fn as_str(self) -> &'static str {
        match self {
            PostMergeState::Pass => "pass",
            PostMergeState::Fail => "fail",
            PostMergeState::Pending => "pending",
            PostMergeState::Unknown => "unknown",
        }
    }
}

/// Result of a basic post-merge CI check (status + commit SHA + failing workflow URL + first error excerpt).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostMergeStatus {
    pub state: PostMergeState,
    pub commit_sha: String,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub workflow_name: Option<String>,
    pub run_url: Option<String>,
    pub summary: String,
    pub first_error_excerpt: Option<String>,
}

fn is_valid_github_slug(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= 100
        && seg != "."
        && seg != ".."
        && !seg.starts_with('-')
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn strip_github_prefix(raw: &str) -> Option<&str> {
    for prefix in ["https://github.com/", "https://www.github.com/"] {
        if raw.len() >= prefix.len()
            && raw.is_char_boundary(prefix.len())
            && raw[..prefix.len()].eq_ignore_ascii_case(prefix)
        {
            return Some(&raw[prefix.len()..]);
        }
    }
    None
}

fn is_allowed_pr_subpath(rest: &[&str]) -> bool {
    match rest {
        [] | [""] => true,
        [tab] | [tab, ""] => matches!(*tab, "files" | "commits" | "checks" | "changes"),
        ["commits", sha] | ["commits", sha, ""] => {
            !sha.is_empty() && sha.len() <= 64 && sha.chars().all(|c| c.is_ascii_hexdigit())
        }
        _ => false,
    }
}

/// Validate and parse a full GitHub PR URL (`https://github.com/<owner>/<repo>/pull/<n>`),
/// tolerating copied browser tabs (`/files`, `/commits`, `/checks`, `/changes`, `?query`, `#frag`).
/// Returns `(canonical_url, "owner/repo", number)`.
pub fn parse_pr_url(raw: &str) -> Result<(String, String, u64), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return Err("PR URL cannot be empty or exceed 512 chars".to_string());
    }
    if trimmed.starts_with('-') || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(
            "invalid PR URL (must not start with '-' or contain whitespace/control chars)"
                .to_string(),
        );
    }

    let safe_display = redact_secrets(trimmed);
    let Some(rest) = strip_github_prefix(trimmed) else {
        return Err(format!(
            "invalid PR URL '{safe_display}' (expected https://github.com/<owner>/<repo>/pull/<n>)"
        ));
    };
    let without_frag = rest.split('#').next().unwrap_or(rest);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let parts: Vec<&str> = without_query.split('/').collect();
    if parts.len() >= 4
        && parts[2] == "pull"
        && is_valid_github_slug(parts[0])
        && is_valid_github_slug(parts[1])
        && !parts[3].is_empty()
        && parts[3].chars().all(|c| c.is_ascii_digit())
        && is_allowed_pr_subpath(&parts[4..])
    {
        let num: u64 = parts[3]
            .parse()
            .map_err(|_| format!("invalid PR number in URL '{safe_display}'"))?;
        if num == 0 {
            return Err("PR number must be >= 1".to_string());
        }
        let slug = format!("{}/{}", parts[0], parts[1]);
        let canonical = format!("https://github.com/{slug}/pull/{num}");
        return Ok((canonical, slug, num));
    }

    Err(format!(
        "invalid PR URL '{safe_display}' (expected https://github.com/<owner>/<repo>/pull/<n>)"
    ))
}

/// Validate a PR reference (`123`, `#123`, or `https://github.com/owner/repo/pull/123`).
pub fn normalize_pr_ref(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return Err("PR reference cannot be empty or exceed 512 chars".to_string());
    }
    if trimmed.starts_with('-') || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(
            "invalid PR reference (must not start with '-' or contain whitespace/control chars)"
                .to_string(),
        );
    }

    let stripped = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if !stripped.is_empty() && stripped.chars().all(|c| c.is_ascii_digit()) {
        let num: u64 = stripped
            .parse()
            .map_err(|_| format!("invalid PR number '{}'", redact_secrets(trimmed)))?;
        if num == 0 {
            return Err("PR number must be >= 1".to_string());
        }
        return Ok(num.to_string());
    }

    if let Ok((canonical, _, _)) = parse_pr_url(trimmed) {
        return Ok(canonical);
    }

    Err(format!(
        "invalid PR reference '{}' (expected a PR number like 42 or a https://github.com/<owner>/<repo>/pull/<n> URL)",
        redact_secrets(trimmed)
    ))
}

async fn resolve_gh_cwd(repo_dir: &Path, safe_ref: &str) -> Result<PathBuf, String> {
    if !repo_dir.as_os_str().is_empty() {
        return Ok(repo_dir.to_path_buf());
    }
    if !safe_ref.starts_with("https://github.com/") {
        return Err(
            "a full GitHub PR URL is required when running without a local repository".to_string(),
        );
    }
    tokio::task::spawn_blocking(ensure_neutral_cwd)
        .await
        .map_err(|e| format!("failed preparing neutral cwd: {e}"))?
}

fn gh_error_detail(out: &crate::proc::ProcOutput) -> String {
    let err = out.stderr.trim();
    if !err.is_empty() {
        return redact_and_bound_cli_detail(err);
    }
    let stdout = out.stdout.trim();
    if !stdout.is_empty() {
        return redact_and_bound_cli_detail(stdout);
    }
    "(no output)".to_string()
}

#[derive(Debug, Deserialize)]
struct GhPrView {
    number: u64,
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(rename = "baseRefName", default)]
    base_ref_name: String,
    #[serde(rename = "headRefOid", default)]
    head_ref_oid: String,
    #[serde(default)]
    state: String,
    #[serde(rename = "mergeCommit", default)]
    merge_commit: Option<GhCommitRef>,
}

#[derive(Debug, Deserialize)]
struct GhCommitRef {
    #[serde(default)]
    oid: String,
}

#[derive(Debug, Deserialize)]
struct GhWorkflowRun {
    #[serde(rename = "databaseId", default)]
    database_id: u64,
    #[serde(default)]
    name: String,
    #[serde(rename = "workflowName", default)]
    workflow_name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    url: String,
}

/// Fetch PR metadata read-only by full GitHub PR URL without requiring a local Git checkout.
pub async fn fetch_pr_metadata_by_url(
    pr_url: &str,
    timeout_secs: u64,
) -> Result<PrMetadata, String> {
    let (canonical, _, _) = parse_pr_url(pr_url)?;
    fetch_pr_metadata(Path::new(""), &canonical, timeout_secs).await
}

/// Fetch PR metadata and unified diff read-only via `gh`.
/// When `repo_dir` is empty, `pr_ref` must be a full `https://github.com/<owner>/<repo>/pull/<n>` URL.
pub async fn load_pr(
    repo_dir: &Path,
    pr_ref: &str,
    timeout_secs: u64,
) -> Result<PrDiffLoad, String> {
    let safe_ref = normalize_pr_ref(pr_ref)?;
    let cwd = resolve_gh_cwd(repo_dir, &safe_ref).await?;
    let meta = fetch_pr_metadata(repo_dir, &safe_ref, timeout_secs).await?;

    let diff_out = run_command_argv(
        "gh",
        &["pr".to_string(), "diff".to_string(), safe_ref],
        ProcOptions {
            cwd: Some(&cwd),
            stdin: None,
            timeout_secs: timeout_secs.max(30),
            max_stdout_bytes: MAX_PR_DIFF_BYTES,
            keep_prefix_on_overflow: true,
        },
    )
    .await?;

    if diff_out.exit_code != 0 {
        return Err(format!(
            "gh pr diff failed (exit {}): {}",
            diff_out.exit_code,
            gh_error_detail(&diff_out)
        ));
    }

    Ok(PrDiffLoad {
        meta,
        diff: diff_out.stdout,
        raw_truncated: diff_out.stdout_truncated,
    })
}

async fn fetch_pr_metadata(
    repo_dir: &Path,
    safe_ref: &str,
    timeout_secs: u64,
) -> Result<PrMetadata, String> {
    let cwd = resolve_gh_cwd(repo_dir, safe_ref).await?;
    let out = run_command_argv(
        "gh",
        &[
            "pr".to_string(),
            "view".to_string(),
            safe_ref.to_string(),
            "--json".to_string(),
            "number,url,title,body,baseRefName,headRefOid,state,mergeCommit".to_string(),
        ],
        ProcOptions {
            cwd: Some(&cwd),
            stdin: None,
            timeout_secs: timeout_secs.min(60),
            max_stdout_bytes: 512 * 1024,
            keep_prefix_on_overflow: false,
        },
    )
    .await?;

    if out.exit_code != 0 {
        return Err(format!(
            "gh pr view '{safe_ref}' failed (exit {}): {}",
            out.exit_code,
            gh_error_detail(&out)
        ));
    }

    let parsed: GhPrView = serde_json::from_str(&out.stdout)
        .map_err(|e| format!("failed to parse gh pr view JSON: {e}"))?;

    let merge_commit_sha = parsed
        .merge_commit
        .map(|c| c.oid.trim().to_string())
        .filter(|oid| oid.len() == 40 && oid.chars().all(|c| c.is_ascii_hexdigit()));

    Ok(PrMetadata {
        number: parsed.number,
        url: parsed.url,
        title: parsed.title,
        body: parsed.body,
        base_ref: parsed.base_ref_name,
        head_sha: parsed.head_ref_oid,
        state: parsed.state,
        merge_commit_sha,
    })
}

/// Publish a comment to a GitHub PR via `gh pr comment --body-file -` (stdin avoids Windows 32 KB
/// `CreateProcessW` command-line limits completely), strictly requiring `confirm == true` (`REQ-GH-01`).
pub async fn publish_pr_comment(
    repo_dir: &Path,
    pr_ref: &str,
    body: &str,
    confirm: bool,
    timeout_secs: u64,
) -> Result<String, String> {
    if !confirm {
        return Err(
            "refusing to publish PR comment without explicit confirmation (confirm=true / --confirm)"
                .to_string(),
        );
    }
    let safe_ref = normalize_pr_ref(pr_ref)?;
    let cwd = resolve_gh_cwd(repo_dir, &safe_ref).await?;
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err("PR comment body cannot be empty".to_string());
    }
    let (bounded, _) = pruenzli_core::diff::truncate_utf8(trimmed, MAX_COMMENT_BYTES);

    let out = run_command_argv(
        "gh",
        &[
            "pr".to_string(),
            "comment".to_string(),
            "--body-file".to_string(),
            "-".to_string(),
            "--".to_string(),
            safe_ref,
        ],
        ProcOptions {
            cwd: Some(&cwd),
            stdin: Some(bounded.as_bytes()),
            timeout_secs: timeout_secs.min(60),
            max_stdout_bytes: 64 * 1024,
            keep_prefix_on_overflow: false,
        },
    )
    .await?;

    if out.exit_code != 0 {
        return Err(format!(
            "gh pr comment failed (exit {}): {}",
            out.exit_code,
            gh_error_detail(&out)
        ));
    }

    let url = out.stdout.trim();
    if url.is_empty() {
        Ok("Comment published to PR.".to_string())
    } else {
        Ok(url.to_string())
    }
}

/// Run the basic post-merge CI check (`REQ-POST-01`) for a merged PR (`123` / URL) or commit SHA
/// (short, full, or `HEAD`).
pub async fn check_post_merge(
    repo_dir: &Path,
    target: &str,
    timeout_secs: u64,
) -> Result<PostMergeStatus, String> {
    if repo_dir.as_os_str().is_empty() {
        return Err("check_post_merge requires a local repository directory".to_string());
    }
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.chars().any(char::is_control) {
        return Err(format!("invalid post-merge target '{target}'"));
    }

    let (commit_sha, pr_number, pr_url) = if let Ok(safe_pr) = normalize_pr_ref(trimmed) {
        let meta = fetch_pr_metadata(repo_dir, &safe_pr, timeout_secs).await?;
        let Some(merge_sha) = meta.merge_commit_sha else {
            return Ok(PostMergeStatus {
                state: PostMergeState::Unknown,
                commit_sha: meta.head_sha,
                pr_number: Some(meta.number),
                pr_url: Some(meta.url),
                workflow_name: None,
                run_url: None,
                summary: format!(
                    "PR #{} has state '{}' and no merge commit SHA yet.",
                    meta.number, meta.state
                ),
                first_error_excerpt: None,
            });
        };
        (merge_sha, Some(meta.number), Some(meta.url))
    } else {
        let full_sha = resolve_full_commit_sha(repo_dir, trimmed, timeout_secs).await?;
        (full_sha, None, None)
    };

    let runs_out = run_command_argv(
        "gh",
        &[
            "run".to_string(),
            "list".to_string(),
            "--commit".to_string(),
            commit_sha.clone(),
            "--json".to_string(),
            "databaseId,name,workflowName,status,conclusion,url".to_string(),
            "--limit".to_string(),
            "20".to_string(),
        ],
        ProcOptions {
            cwd: Some(repo_dir),
            stdin: None,
            timeout_secs: timeout_secs.min(60),
            max_stdout_bytes: 512 * 1024,
            keep_prefix_on_overflow: false,
        },
    )
    .await?;

    if runs_out.exit_code != 0 {
        return Err(format!(
            "gh run list --commit {commit_sha} failed (exit {}): {}",
            runs_out.exit_code,
            gh_error_detail(&runs_out)
        ));
    }

    let runs: Vec<GhWorkflowRun> = serde_json::from_str(&runs_out.stdout)
        .map_err(|e| format!("failed to parse gh run list JSON: {e}"))?;

    if runs.is_empty() {
        return Ok(PostMergeStatus {
            state: PostMergeState::Unknown,
            commit_sha,
            pr_number,
            pr_url,
            workflow_name: None,
            run_url: None,
            summary: "No GitHub Actions workflow runs found for this commit yet.".to_string(),
            first_error_excerpt: None,
        });
    }

    let failing = runs.iter().find(|r| {
        matches!(
            r.conclusion
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str(),
            "failure" | "timed_out" | "cancelled" | "startup_failure" | "action_required"
        )
    });

    if let Some(failed_run) = failing {
        let wf = if failed_run.workflow_name.is_empty() {
            failed_run.name.clone()
        } else {
            failed_run.workflow_name.clone()
        };
        let excerpt = if failed_run.database_id > 0 {
            fetch_first_failed_excerpt(repo_dir, failed_run.database_id, timeout_secs).await
        } else {
            None
        };
        return Ok(PostMergeStatus {
            state: PostMergeState::Fail,
            commit_sha,
            pr_number,
            pr_url,
            workflow_name: Some(wf.clone()),
            run_url: if failed_run.url.is_empty() {
                None
            } else {
                Some(failed_run.url.clone())
            },
            summary: format!(
                "CI failed on workflow '{}' ({} total run(s)).",
                wf,
                runs.len()
            ),
            first_error_excerpt: excerpt,
        });
    }

    let pending = runs
        .iter()
        .find(|r| !r.status.eq_ignore_ascii_case("completed"));
    if let Some(p) = pending {
        let wf = if p.workflow_name.is_empty() {
            p.name.clone()
        } else {
            p.workflow_name.clone()
        };
        return Ok(PostMergeStatus {
            state: PostMergeState::Pending,
            commit_sha,
            pr_number,
            pr_url,
            workflow_name: Some(wf.clone()),
            run_url: if p.url.is_empty() {
                None
            } else {
                Some(p.url.clone())
            },
            summary: format!(
                "CI still running: '{}' is {} ({} total run(s)).",
                wf,
                p.status,
                runs.len()
            ),
            first_error_excerpt: None,
        });
    }

    let first = &runs[0];
    let wf = if first.workflow_name.is_empty() {
        first.name.clone()
    } else {
        first.workflow_name.clone()
    };
    Ok(PostMergeStatus {
        state: PostMergeState::Pass,
        commit_sha,
        pr_number,
        pr_url,
        workflow_name: Some(wf),
        run_url: if first.url.is_empty() {
            None
        } else {
            Some(first.url.clone())
        },
        summary: format!("All {} post-merge workflow run(s) passed.", runs.len()),
        first_error_excerpt: None,
    })
}

async fn resolve_full_commit_sha(
    repo_dir: &Path,
    raw: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    if raw.len() == 40 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(raw.to_ascii_lowercase());
    }
    if let Some(local) = expand_commit_sha_local(repo_dir, raw).await {
        return Ok(local);
    }

    if !(raw.eq_ignore_ascii_case("HEAD")
        || ((4..=40).contains(&raw.len()) && raw.chars().all(|c| c.is_ascii_hexdigit())))
    {
        return Err(format!(
            "target '{raw}' is neither a valid PR reference nor a commit SHA"
        ));
    }

    let endpoint = format!("repos/{{owner}}/{{repo}}/commits/{raw}");
    let out = run_command_argv(
        "gh",
        &[
            "api".to_string(),
            endpoint,
            "--jq".to_string(),
            ".sha".to_string(),
        ],
        ProcOptions {
            cwd: Some(repo_dir),
            stdin: None,
            timeout_secs: timeout_secs.min(30),
            max_stdout_bytes: 1024,
            keep_prefix_on_overflow: false,
        },
    )
    .await?;

    if out.exit_code == 0 {
        let sha = out.stdout.trim();
        if sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(sha.to_string());
        }
    }

    Err(format!(
        "could not resolve full 40-char commit SHA for '{raw}'"
    ))
}

async fn fetch_first_failed_excerpt(
    repo_dir: &Path,
    run_id: u64,
    timeout_secs: u64,
) -> Option<String> {
    let out = run_command_argv(
        "gh",
        &[
            "run".to_string(),
            "view".to_string(),
            run_id.to_string(),
            "--log-failed".to_string(),
        ],
        ProcOptions {
            cwd: Some(repo_dir),
            stdin: None,
            timeout_secs: timeout_secs.min(60),
            max_stdout_bytes: MAX_FAILED_LOG_BYTES,
            keep_prefix_on_overflow: true,
        },
    )
    .await
    .ok()?;

    if out.exit_code != 0 || out.stdout.trim().is_empty() {
        return None;
    }

    Some(extract_first_error_excerpt(&out.stdout))
}

/// Extract a compact, high-signal, secret-redacted first error excerpt (<= 4 KB) from a failed log.
pub fn extract_first_error_excerpt(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    let hit = lines.iter().position(|line| {
        let l = line.to_ascii_lowercase();
        l.contains("error[")
            || l.contains("error:")
            || l.contains("##[error]")
            || l.contains("panicked at")
            || l.contains("assertion")
            || l.contains("failed")
    });

    let slice = match hit {
        Some(idx) => {
            let start = idx.saturating_sub(2);
            let end = (idx + 22).min(lines.len());
            &lines[start..end]
        }
        None => {
            let start = lines.len().saturating_sub(25);
            &lines[start..]
        }
    };

    let joined = redact_secrets(&slice.join("\n"));
    let (bounded, truncated) = pruenzli_core::diff::truncate_utf8(&joined, 4000);
    if truncated {
        format!("{bounded}\n...[excerpt truncated]")
    } else {
        bounded.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_pr_ref_accepts_numbers_and_urls_and_rejects_flags_and_bad_slugs() {
        assert_eq!(normalize_pr_ref("42").unwrap(), "42");
        assert_eq!(normalize_pr_ref("#42").unwrap(), "42");
        assert_eq!(
            normalize_pr_ref("https://github.com/HerrLapsus/pruenzli/pull/6/files?w=1#diff-1")
                .unwrap(),
            "https://github.com/HerrLapsus/pruenzli/pull/6"
        );
        assert_eq!(
            parse_pr_url("HTTPS://GitHub.com/HerrLapsus/pruenzli/pull/12/files#top").unwrap(),
            (
                "https://github.com/HerrLapsus/pruenzli/pull/12".into(),
                "HerrLapsus/pruenzli".into(),
                12
            )
        );
        assert_eq!(
            parse_pr_url("https://www.github.com/HerrLapsus/pruenzli/pull/12/")
                .unwrap()
                .2,
            12
        );
        assert!(
            parse_pr_url("https://github.com/HerrLapsus/pruenzli/pull/12/../../issues/9").is_err()
        );
        assert!(parse_pr_url("https://github.com/HerrLapsus/pruenzli/pull/12/arbitrary").is_err());
        assert!(parse_pr_url("42").is_err());
        let ctrl_err = parse_pr_url("https://github.com/o/r/pull/1\x1b[31m").unwrap_err();
        assert!(!ctrl_err.contains('\x1b'));
        let cred_err =
            parse_pr_url("https://user:ghp_1234567890abcdef@github.com/o/r/pull/1").unwrap_err();
        assert!(!cred_err.contains("ghp_1234567890abcdef"));
        assert!(normalize_pr_ref("0").is_err());
        assert!(normalize_pr_ref("https://github.com/HerrLapsus/pruenzli/pull/0").is_err());
        assert!(normalize_pr_ref("https://github.com/../pruenzli/pull/6").is_err());
        assert!(normalize_pr_ref("--web").is_err());
        assert!(normalize_pr_ref("https://evil.example/a/b/pull/1").is_err());
    }

    #[tokio::test]
    async fn url_only_load_publish_and_post_merge_reject_missing_repo_or_bare_pr_numbers() {
        let err = load_pr(Path::new(""), "42", 10).await.unwrap_err();
        assert!(err.contains("full GitHub PR URL"));
        let err2 = publish_pr_comment(Path::new(""), "42", "hi", true, 10)
            .await
            .unwrap_err();
        assert!(err2.contains("full GitHub PR URL"));
        let err3 = check_post_merge(Path::new(""), "42", 10).await.unwrap_err();
        assert!(err3.contains("local repository"));
        let err4 = fetch_pr_metadata_by_url("42", 10).await.unwrap_err();
        assert!(err4.contains("invalid PR URL"));
    }

    #[test]
    fn gh_error_detail_redacts_secrets_across_512_byte_boundary() {
        let out = crate::proc::ProcOutput {
            exit_code: 1,
            stdout: format!("{} ghp_1234567890abcdef1234567890 tail", "a".repeat(506)),
            stderr: String::new(),
            stdout_truncated: false,
        };
        let detail = gh_error_detail(&out);
        assert!(!detail.contains("ghp_"));
        assert!(!detail.contains("1234567890"));
        assert!(detail.ends_with("..."));
    }

    #[tokio::test]
    async fn publish_pr_comment_refuses_without_confirm() {
        let err = publish_pr_comment(Path::new("."), "6", "hello", false, 10)
            .await
            .unwrap_err();
        assert!(err.contains("confirmation"));
    }

    #[test]
    fn extract_first_error_excerpt_focuses_on_first_error_context_and_redacts_secrets() {
        let log = "step 1 ok\nerror: auth failed with Bearer sk-ant-1234567890abcdef\n  --> src/lib.rs:10:5\n";
        let excerpt = extract_first_error_excerpt(log);
        assert!(excerpt.contains("src/lib.rs:10:5"));
        assert!(!excerpt.contains("1234567890"));
        assert!(excerpt.contains("[REDACTED]"));
    }
}
