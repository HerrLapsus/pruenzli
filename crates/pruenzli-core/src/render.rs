//! Pure Markdown report rendering, dry-run inspection, Copy-for-Agent, and PR comment formatting.

use crate::codec::safe_code_fence;
use crate::diff::{truncate_utf8, DiffFile};
use crate::review::{
    ContextDoc, DiffLineKind, ExecutionSlot, Finding, QualityBar, ReviewResult, ReviewTarget,
};

/// Render a full Markdown review report including inline referenced hunks and provenance.
pub fn render_review_markdown(review: &ReviewResult) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# pruenzli Review Report — {}\n\n",
        review.verdict.kind.as_str().to_uppercase()
    ));
    out.push_str(&format!(
        "- **Verdict:** {} — {}\n",
        review.verdict.kind.as_str(),
        review.verdict.reason
    ));
    out.push_str(&format!("- **Quality Bar:** {}\n", review.bar.as_str()));
    out.push_str(&format!("- **Repository:** `{}`\n", review.target.repo_dir));
    if let Some(pr) = review.target.pr_number {
        let title = review.target.pr_title.as_deref().unwrap_or("");
        out.push_str(&format!("- **Pull Request:** #{pr} {title}\n"));
    } else {
        out.push_str(&format!("- **Base Ref:** `{}`\n", review.target.base_ref));
    }
    out.push_str(&format!(
        "- **Diff Coverage:** {} file(s){}\n",
        review.diff_files_count,
        if review.diff_truncated {
            " (truncated to budget)"
        } else {
            ""
        }
    ));
    out.push_str(&format!(
        "- **Execution Plan:** {} slot(s) across {} facet(s) and {} runner(s)\n\n",
        review.execution_plan.len(),
        review.facets.len(),
        review.runners.len()
    ));

    if !review.execution_plan.is_empty() {
        out.push_str("## Routing Matrix\n\n");
        for slot in &review.execution_plan {
            out.push_str(&format!(
                "- `{}` -> `{}`\n",
                slot.facet.as_str(),
                slot.runner.id
            ));
        }
        out.push('\n');
    }

    if !review.hint_answers.is_empty() {
        out.push_str("## Hint Answers\n\n");
        for ha in &review.hint_answers {
            out.push_str(&format!(
                "- **{}** *(via `{}` / `{}`)*: {}\n",
                ha.hint,
                ha.runner_id,
                ha.facet.as_str(),
                ha.answer
            ));
        }
        out.push('\n');
    }

    out.push_str(&format!("## Findings ({})\n\n", review.findings.len()));
    if review.findings.is_empty() {
        out.push_str("No findings reported.\n\n");
    } else {
        for finding in &review.findings {
            let runners: Vec<&str> = finding
                .sources
                .iter()
                .map(|s| s.runner_id.as_str())
                .collect();
            out.push_str(&format!(
                "### [{}] {} (`{}`)\n\n",
                finding.severity.badge(),
                finding.title,
                finding.id
            ));
            out.push_str(&format!(
                "- **Facet:** `{}` | **Impact:** `{}` | **Likelihood:** `{}` | **Status:** `{}` | **Consensus:** {} ({})\n",
                finding.facet.as_str(),
                finding.impact.as_str(),
                finding.likelihood.as_str(),
                finding.status.as_str(),
                finding.agreement_count,
                runners.join(", ")
            ));
            out.push_str(&format!(
                "- **Location:** `{}`\n\n",
                finding.location_label()
            ));
            out.push_str(&finding.body);
            out.push_str("\n\n");

            if let Some(snippet) = &finding.snippet {
                let mut code = String::new();
                for line in &snippet.lines {
                    let prefix = match line.kind {
                        DiffLineKind::Added => "+",
                        DiffLineKind::Removed => "-",
                        DiffLineKind::Context => " ",
                        DiffLineKind::Meta => "",
                    };
                    let num = line
                        .new_line
                        .or(line.old_line)
                        .map_or_else(|| "    ".to_string(), |n| format!("{n:>4}"));
                    code.push_str(&format!("{num} {prefix}{}\n", line.text));
                }
                let fence = safe_code_fence(&code);
                out.push_str(&format!("{fence}diff\n{code}{fence}\n\n"));
            }

            if let Some(suggestion) = &finding.suggestion {
                out.push_str("**Suggested fix:**\n\n");
                out.push_str(suggestion);
                out.push_str("\n\n");
            }
        }
    }

    if !review.takeaways.is_empty() {
        out.push_str("## Takeaways\n\n");
        for takeaway in &review.takeaways {
            out.push_str(&format!("- {takeaway}\n"));
        }
        out.push('\n');
    }

    if !review.failures.is_empty() {
        out.push_str("## Task Failures\n\n");
        for fail in &review.failures {
            out.push_str(&format!(
                "- `{}` / `{}`: {}\n",
                fail.facet.as_str(),
                fail.runner_id,
                fail.error
            ));
        }
        out.push('\n');
    }

    out
}

/// Render a `--dry-run` inspection report (zero network or LLM calls).
pub fn render_dry_run_markdown(
    target: &ReviewTarget,
    bar: QualityBar,
    plan: &[ExecutionSlot],
    diff_files: &[DiffFile],
    diff_truncated: bool,
    context_docs: &[ContextDoc],
    hints: &[String],
) -> String {
    let mut out = String::new();
    out.push_str("# pruenzli Dry Run\n\n");
    out.push_str(&format!("- **Repository:** `{}`\n", target.repo_dir));
    out.push_str(&format!("- **Base Ref:** `{}`\n", target.base_ref));
    if let Some(pr) = target.pr_number {
        out.push_str(&format!("- **Pull Request:** #{pr}\n"));
    }
    out.push_str(&format!("- **Quality Bar:** `{}`\n", bar.as_str()));
    out.push_str(&format!(
        "- **Filtered Diff Files:** {}{}\n",
        diff_files.len(),
        if diff_truncated { " (truncated)" } else { "" }
    ));
    out.push_str(&format!(
        "- **Context Docs Loaded:** {}\n",
        context_docs.len()
    ));
    out.push_str(&format!("- **Hints:** {}\n\n", hints.len()));

    out.push_str("## Execution Plan\n\n");
    if plan.is_empty() {
        out.push_str("- *(no runners selected)*\n\n");
    } else {
        for slot in plan {
            out.push_str(&format!(
                "- `{}` -> `{}`\n",
                slot.facet.as_str(),
                slot.runner.id
            ));
        }
        out.push('\n');
    }

    if !diff_files.is_empty() {
        out.push_str("## Diff Files\n\n");
        for f in diff_files {
            out.push_str(&format!("- `{}` ({} hunk(s))\n", f.new_path, f.hunks.len()));
        }
        out.push('\n');
    }

    if !context_docs.is_empty() {
        out.push_str("## Context Docs\n\n");
        for d in context_docs {
            out.push_str(&format!(
                "- `{}` ({} bytes{})\n",
                d.path,
                d.content.len(),
                if d.truncated { ", truncated" } else { "" }
            ));
        }
        out.push('\n');
    }

    out
}

/// Format a finding into a clean, actionable prompt ready to paste into a coding agent (`REQ-AGT-04`).
pub fn format_finding_for_agent(finding: &Finding, repo_dir: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Please fix this {} [{}] finding from pruenzli ({}):\n\n",
        finding.facet.as_str(),
        finding.severity.badge(),
        finding.id
    ));
    if let Some(repo) = repo_dir {
        out.push_str(&format!("Repository: {repo}\n"));
    }
    out.push_str(&format!("Location: {}\n", finding.location_label()));
    out.push_str(&format!("Title: {}\n\n", finding.title));
    out.push_str(&format!("Details:\n{}\n", finding.body));

    if let Some(suggestion) = &finding.suggestion {
        out.push_str(&format!("\nSuggested approach:\n{suggestion}\n"));
    }

    if let Some(snippet) = &finding.snippet {
        let mut code = String::new();
        for line in &snippet.lines {
            let prefix = match line.kind {
                DiffLineKind::Added => "+",
                DiffLineKind::Removed => "-",
                DiffLineKind::Context => " ",
                DiffLineKind::Meta => "",
            };
            code.push_str(&format!("{prefix}{}\n", line.text));
        }
        let fence = safe_code_fence(&code);
        out.push_str(&format!(
            "\nReferenced diff hunk ({}:{}-{}):\n{fence}diff\n{code}{fence}\n",
            snippet.path, snippet.start_line, snippet.end_line
        ));
    }

    out
}

/// Format an approved finding into a bounded, sanitized GitHub PR comment (`REQ-GH-01`).
/// Keeps output safely <= 20 KB so Windows `CreateProcessW` argv limits (32 KB) are never hit.
pub fn format_pr_comment(finding: &Finding) -> String {
    // Strictly sanitize marker ID so HTML comment cannot contain `--` or breakout chars.
    let mut safe_id: String = finding
        .id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    while safe_id.contains("--") {
        safe_id = safe_id.replace("--", "-");
    }
    let safe_id = safe_id.trim_matches('-').to_string();

    let runners: Vec<&str> = finding
        .sources
        .iter()
        .map(|s| s.runner_id.as_str())
        .collect();

    let mut body = String::new();
    body.push_str(&format!("<!-- pruenzli-finding:{safe_id} -->\n"));
    body.push_str(&format!(
        "### [{}] {} (`{}`)\n\n",
        finding.severity.badge(),
        finding.title,
        finding.facet.as_str()
    ));
    body.push_str(&format!(
        "- **Location:** `{}`\n- **Impact / Likelihood:** `{}` / `{}`\n- **Runners:** {}\n\n",
        finding.location_label(),
        finding.impact.as_str(),
        finding.likelihood.as_str(),
        if runners.is_empty() {
            "manual".to_string()
        } else {
            runners.join(", ")
        }
    ));
    body.push_str(&finding.body);
    body.push('\n');

    if let Some(suggestion) = &finding.suggestion {
        body.push_str("\n**Suggested fix:**\n\n");
        body.push_str(suggestion);
        body.push('\n');
    }

    const MAX_PR_COMMENT_BYTES: usize = 20_000;
    let (bounded, truncated) = truncate_utf8(&body, MAX_PR_COMMENT_BYTES);
    if truncated {
        format!("{bounded}\n\n*(truncated by pruenzli)*")
    } else {
        bounded.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{FindingStatus, RiskLevel, RunnerKind, RunnerSource, Severity};

    #[test]
    fn pr_comment_sanitizes_html_marker_and_bounds_length() {
        let finding = Finding {
            id: "f-abc-->evil".into(),
            facet: crate::review::Facet::Security,
            severity: Severity::High,
            impact: RiskLevel::High,
            likelihood: RiskLevel::Medium,
            title: "Test finding".into(),
            body: "x".repeat(25_000),
            path: Some("src/main.rs".into()),
            line: Some(12),
            end_line: None,
            suggestion: Some("Use safe call".into()),
            snippet: None,
            sources: vec![RunnerSource {
                runner_id: "claude".into(),
                runner_kind: RunnerKind::Claude,
                model: "claude".into(),
                facet: crate::review::Facet::Security,
                confidence: None,
            }],
            agreement_count: 1,
            status: FindingStatus::Accepted,
        };

        let comment = format_pr_comment(&finding);
        assert!(comment.starts_with("<!-- pruenzli-finding:f-abc-evil -->"));
        assert!(comment.len() <= 20_100);
    }
}
