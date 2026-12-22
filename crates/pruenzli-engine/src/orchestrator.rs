//! Bounded parallel Tokio review orchestrator with per-facet model routing (`REQ-RUN-03`),
//! live progress events, dry-run inspection, and per-finding follow-up chat.

use crate::git::{
    load_context_docs, load_local_diff, load_repo_config, resolve_git_toplevel, validate_repo_dir,
};
use crate::github::{load_pr, parse_pr_url};
use crate::proc::redact_secrets;
use crate::runner::{discover_runner_catalog, execute_prompt};
use crate::store::ensure_neutral_cwd;
use pruenzli_core::codec::{decode_facet_response, DecodedFacetOutput};
use pruenzli_core::config::{
    parse_runner_spec, resolve_execution_plan, CustomRunnerConfig, RepoConfig,
};
use pruenzli_core::diff::{
    attach_snippets, filter_diff_files, parse_unified_diff, render_filtered_diff, DiffFile,
};
use pruenzli_core::prompt::{build_facet_prompt, build_finding_chat_prompt, FacetPromptInput};
use pruenzli_core::review::{
    apply_settled, evaluate_bar, merge_findings, ChatMessage, ChatRole, ContextDoc, ExecutionSlot,
    Facet, Finding, HintAnswer, QualityBar, ReviewResult, ReviewTarget, RunnerSpec, TaskFailure,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinSet;

static REVIEW_SEQ: AtomicU64 = AtomicU64::new(1);

/// Default diff byte budget sent to each specialist facet prompt (180 KB).
pub const DEFAULT_DIFF_BUDGET_BYTES: usize = 180_000;
/// Default repo context docs byte budget (24 KB).
pub const DEFAULT_CONTEXT_BUDGET_BYTES: usize = 24_000;
/// Default maximum concurrent `(facet, runner)` tasks.
pub const DEFAULT_MAX_CONCURRENCY: usize = 4;
/// Default per-slot timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Full review request accepted from CLI, TUI, or Desktop GUI.
#[derive(Debug, Clone)]
pub struct ReviewRequest {
    pub repo_dir: String,
    pub base_ref: String,
    pub pr_ref: Option<String>,
    pub committed_only: bool,
    pub facets: Option<Vec<Facet>>,
    pub runners: Vec<String>,
    /// Per-facet routing overrides (`REQ-RUN-03`), taking precedence over `.pruenzli.yml`.
    pub route_overrides: BTreeMap<Facet, Vec<String>>,
    pub extra_hints: Vec<String>,
    pub bar: Option<QualityBar>,
    pub settled_ids: Vec<String>,
    /// Explicit opt-in required to execute repo-defined `custom_runners` from `.pruenzli.yml`.
    pub allow_custom_runners: bool,
    pub diff_budget_bytes: usize,
    pub context_budget_bytes: usize,
    pub max_concurrency: usize,
    pub timeout_secs: u64,
}

impl Default for ReviewRequest {
    fn default() -> Self {
        Self {
            repo_dir: ".".to_string(),
            base_ref: "main".to_string(),
            pr_ref: None,
            committed_only: false,
            facets: None,
            runners: Vec::new(),
            route_overrides: BTreeMap::new(),
            extra_hints: Vec::new(),
            bar: None,
            settled_ids: Vec::new(),
            allow_custom_runners: false,
            diff_budget_bytes: DEFAULT_DIFF_BUDGET_BYTES,
            context_budget_bytes: DEFAULT_CONTEXT_BUDGET_BYTES,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

/// Live progress notifications streamed to TUI/GUI while a parallel review is running.
#[derive(Debug, Clone)]
pub enum ProgressEvent {
    LoadingDiff,
    PlanReady {
        total_slots: usize,
        diff_files: usize,
    },
    SlotStarted {
        facet: Facet,
        runner_id: String,
    },
    SlotFinished {
        facet: Facet,
        runner_id: String,
        findings_count: usize,
        error: Option<String>,
        completed: usize,
        total: usize,
    },
    Done,
}

/// Result of `--dry-run` preparation (zero LLM or network calls except optional PR fetch).
#[derive(Debug, Clone)]
pub struct DryRunOutcome {
    pub target: ReviewTarget,
    pub bar: QualityBar,
    pub plan: Vec<ExecutionSlot>,
    pub diff_files: Vec<DiffFile>,
    pub diff_truncated: bool,
    pub context_docs: Vec<ContextDoc>,
    pub hints: Vec<String>,
}

struct PreparedReview {
    repo_root: PathBuf,
    remote_url_only: bool,
    target: ReviewTarget,
    bar: QualityBar,
    facets: Vec<Facet>,
    plan: Vec<ExecutionSlot>,
    custom_runners: Vec<CustomRunnerConfig>,
    diff_files: Vec<DiffFile>,
    diff_text: String,
    diff_truncated: bool,
    context_docs: Vec<ContextDoc>,
    hints: Vec<String>,
    pr_title: Option<String>,
    pr_body: Option<String>,
}

async fn prepare_review(req: &ReviewRequest) -> Result<PreparedReview, String> {
    let remote_url_only = req.repo_dir.trim().is_empty();
    let (repo_root, cfg, context_docs, auto_runner_id, remote_pr_url) = if remote_url_only {
        let raw_pr = req.pr_ref.as_deref().ok_or_else(|| {
            "a GitHub PR URL is required when no local repository directory is provided".to_string()
        })?;
        let (canonical_url, _, _) = parse_pr_url(raw_pr)?;
        let need_auto_runner = req.runners.is_empty();
        let (neutral_cwd, auto_runner) = tokio::task::spawn_blocking(move || {
            let cwd = ensure_neutral_cwd()?;
            let auto = if need_auto_runner {
                discover_runner_catalog(&[])
                    .into_iter()
                    .find(|c| {
                        c.configured && c.kind != pruenzli_core::review::RunnerKind::CustomCli
                    })
                    .map(|c| c.id)
            } else {
                None
            };
            Ok::<_, String>((cwd, auto))
        })
        .await
        .map_err(|e| format!("runner discovery task failed: {e}"))??;
        (
            neutral_cwd,
            RepoConfig::default(),
            Vec::new(),
            auto_runner,
            Some(canonical_url),
        )
    } else {
        let repo_dir_raw = req.repo_dir.clone();
        let raw_dir = tokio::task::spawn_blocking(move || validate_repo_dir(&repo_dir_raw))
            .await
            .map_err(|e| format!("repo validation task failed: {e}"))??;
        let repo_root = resolve_git_toplevel(&raw_dir, req.timeout_secs).await?;

        let context_budget = req.context_budget_bytes.min(200_000);
        let repo_for_fs = repo_root.clone();
        let need_auto_runner = req.runners.is_empty();
        let (cfg, context_docs, auto_runner_id) = tokio::task::spawn_blocking(move || {
            let cfg = load_repo_config(&repo_for_fs)?;
            let docs = load_context_docs(&repo_for_fs, context_budget);
            let auto_runner = if need_auto_runner && cfg.default_runners.is_empty() {
                discover_runner_catalog(&cfg.custom_runners)
                    .into_iter()
                    .find(|c| {
                        c.configured && c.kind != pruenzli_core::review::RunnerKind::CustomCli
                    })
                    .map(|c| c.id)
            } else {
                None
            };
            Ok::<_, String>((cfg, docs, auto_runner))
        })
        .await
        .map_err(|e| format!("repo context loader task failed: {e}"))??;
        (repo_root, cfg, context_docs, auto_runner_id, None)
    };

    let bar = req.bar.unwrap_or(cfg.bar);
    let facets = match &req.facets {
        Some(f) if !f.is_empty() => f.clone(),
        _ => cfg.facets.clone(),
    };

    let runner_strings: Vec<String> = if !req.runners.is_empty() {
        req.runners.clone()
    } else if !cfg.default_runners.is_empty() {
        cfg.default_runners.clone()
    } else {
        vec![auto_runner_id.unwrap_or_else(|| "claude".to_string())]
    };

    let default_runners: Vec<RunnerSpec> = runner_strings
        .iter()
        .map(|s| parse_runner_spec(s, &cfg.custom_runners))
        .collect::<Result<Vec<_>, _>>()?;

    let plan = resolve_execution_plan(
        &facets,
        &default_runners,
        &cfg.facet_routes,
        &req.route_overrides,
        &cfg.custom_runners,
    )?;

    let (raw_diff, raw_truncated, target, pr_title, pr_body) = if let Some(url) = remote_pr_url {
        let loaded = load_pr(std::path::Path::new(""), &url, req.timeout_secs).await?;
        let canonical_pr_url = parse_pr_url(&loaded.meta.url)
            .map(|(c, _, _)| c)
            .unwrap_or(url);
        let target = ReviewTarget {
            repo_dir: String::new(),
            base_ref: loaded.meta.base_ref.clone(),
            pr_number: Some(loaded.meta.number),
            pr_url: Some(canonical_pr_url),
            pr_title: Some(loaded.meta.title.clone()),
            head_sha: Some(loaded.meta.head_sha.clone()),
            committed_only: true,
        };
        (
            loaded.diff,
            loaded.raw_truncated,
            target,
            Some(loaded.meta.title),
            Some(loaded.meta.body),
        )
    } else if let Some(pr_ref) = &req.pr_ref {
        let loaded = load_pr(&repo_root, pr_ref, req.timeout_secs).await?;
        let canonical_pr_url = parse_pr_url(&loaded.meta.url).map(|(c, _, _)| c).ok();
        let target = ReviewTarget {
            repo_dir: repo_root.to_string_lossy().into_owned(),
            base_ref: loaded.meta.base_ref.clone(),
            pr_number: Some(loaded.meta.number),
            pr_url: canonical_pr_url,
            pr_title: Some(loaded.meta.title.clone()),
            head_sha: Some(loaded.meta.head_sha.clone()),
            committed_only: true,
        };
        (
            loaded.diff,
            loaded.raw_truncated,
            target,
            Some(loaded.meta.title),
            Some(loaded.meta.body),
        )
    } else {
        let loaded = load_local_diff(
            &repo_root,
            &req.base_ref,
            req.committed_only,
            req.timeout_secs,
        )
        .await?;
        let target = ReviewTarget {
            repo_dir: repo_root.to_string_lossy().into_owned(),
            base_ref: req.base_ref.clone(),
            pr_number: None,
            pr_url: None,
            pr_title: None,
            head_sha: loaded.head_sha,
            committed_only: req.committed_only,
        };
        (loaded.diff, loaded.raw_truncated, target, None, None)
    };

    let parsed_files = parse_unified_diff(&raw_diff);
    let filtered_files = filter_diff_files(parsed_files, &cfg.ignore, &cfg.focus);
    let diff_budget = req.diff_budget_bytes.clamp(4_096, 2_000_000);
    let (diff_text, budget_truncated) = render_filtered_diff(&filtered_files, diff_budget);
    let diff_truncated = raw_truncated || budget_truncated;

    let mut hints = cfg.hints.clone();
    for h in &req.extra_hints {
        let trimmed = h.trim();
        if !trimmed.is_empty() && !hints.iter().any(|x| x == trimmed) {
            hints.push(trimmed.to_string());
        }
    }

    Ok(PreparedReview {
        repo_root,
        remote_url_only,
        target,
        bar,
        facets,
        plan,
        custom_runners: cfg.custom_runners,
        diff_files: filtered_files,
        diff_text,
        diff_truncated,
        context_docs,
        hints,
        pr_title,
        pr_body,
    })
}

/// Inspect the diff, context docs, and per-facet routing execution plan without calling any LLM.
pub async fn run_dry_run(req: &ReviewRequest) -> Result<DryRunOutcome, String> {
    let prepared = prepare_review(req).await?;
    Ok(DryRunOutcome {
        target: prepared.target,
        bar: prepared.bar,
        plan: prepared.plan,
        diff_files: prepared.diff_files,
        diff_truncated: prepared.diff_truncated,
        context_docs: prepared.context_docs,
        hints: prepared.hints,
    })
}

/// Execute a full parallel multi-facet review across all routed `(facet, runner)` slots.
pub async fn run_review(
    req: ReviewRequest,
    progress: Option<mpsc::UnboundedSender<ProgressEvent>>,
) -> Result<ReviewResult, String> {
    emit(&progress, ProgressEvent::LoadingDiff);
    let prepared = prepare_review(&req).await?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let seq = REVIEW_SEQ.fetch_add(1, Ordering::Relaxed);
    let review_id = format!("rev-{now}-{}-{seq}", std::process::id());

    let unique_runners: Vec<String> = prepared
        .plan
        .iter()
        .map(|s| s.runner.id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    if prepared.diff_files.is_empty() || prepared.diff_text.trim().is_empty() {
        let verdict = evaluate_bar(prepared.bar, &[], &[], 0);
        emit(&progress, ProgressEvent::Done);
        return Ok(ReviewResult {
            id: review_id,
            created_at_unix: now,
            target: prepared.target,
            bar: prepared.bar,
            verdict,
            facets: prepared.facets,
            runners: unique_runners,
            execution_plan: prepared.plan,
            findings: Vec::new(),
            takeaways: vec!["Diff is empty after ignore filters; nothing to review.".to_string()],
            hint_answers: Vec::new(),
            failures: Vec::new(),
            settled_ids: req.settled_ids,
            diff_files_count: 0,
            diff_truncated: prepared.diff_truncated,
        });
    }

    let total_slots = prepared.plan.len();
    emit(
        &progress,
        ProgressEvent::PlanReady {
            total_slots,
            diff_files: prepared.diff_files.len(),
        },
    );

    let concurrency = req.max_concurrency.clamp(1, 16);
    let semaphore = Arc::new(Semaphore::new(concurrency));
    let shared_diff = Arc::new(prepared.diff_text);
    let shared_docs = Arc::new(prepared.context_docs);
    let shared_hints = Arc::new(prepared.hints);
    let shared_settled = Arc::new(req.settled_ids.clone());
    let shared_custom = Arc::new(prepared.custom_runners);
    let shared_repo = Arc::new(prepared.repo_root);
    let shared_pr_title = Arc::new(prepared.pr_title);
    let shared_pr_body = Arc::new(prepared.pr_body);
    let timeout_secs = req.timeout_secs.clamp(5, 3600);
    let allow_custom = req.allow_custom_runners && !prepared.remote_url_only;
    let is_git_repo = !prepared.remote_url_only;
    let context_budget = req.context_budget_bytes.min(200_000);
    let bar = prepared.bar;

    struct SlotOutcome {
        facet: Facet,
        runner_id: String,
        result: Result<DecodedFacetOutput, String>,
    }

    let mut join_set: JoinSet<SlotOutcome> = JoinSet::new();
    let mut task_meta: HashMap<tokio::task::Id, (Facet, String)> = HashMap::new();

    for slot in prepared.plan.clone() {
        let sem = Arc::clone(&semaphore);
        let diff_ref = Arc::clone(&shared_diff);
        let docs_ref = Arc::clone(&shared_docs);
        let hints_ref = Arc::clone(&shared_hints);
        let settled_ref = Arc::clone(&shared_settled);
        let custom_ref = Arc::clone(&shared_custom);
        let repo_ref = Arc::clone(&shared_repo);
        let pr_title_ref = Arc::clone(&shared_pr_title);
        let pr_body_ref = Arc::clone(&shared_pr_body);
        let prog = progress.clone();
        let meta_facet = slot.facet;
        let meta_runner = slot.runner.id.clone();

        let abort_handle = join_set.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return SlotOutcome {
                    facet: slot.facet,
                    runner_id: slot.runner.id,
                    result: Err("concurrency semaphore closed".to_string()),
                };
            };

            emit(
                &prog,
                ProgressEvent::SlotStarted {
                    facet: slot.facet,
                    runner_id: slot.runner.id.clone(),
                },
            );

            let input = FacetPromptInput {
                facet: slot.facet,
                diff_text: &diff_ref,
                context_docs: &docs_ref,
                hints: &hints_ref,
                pr_title: pr_title_ref.as_deref(),
                pr_body: pr_body_ref.as_deref(),
                settled_summary: &settled_ref,
                bar,
                context_budget_bytes: context_budget,
            };
            let (sys, user) = build_facet_prompt(&input);

            let exec = execute_prompt(
                &slot.runner,
                &sys,
                &user,
                &repo_ref,
                &custom_ref,
                allow_custom,
                is_git_repo,
                timeout_secs,
            )
            .await;

            let outcome = match exec {
                Ok(raw) => decode_facet_response(&raw, slot.facet, &slot.runner)
                    .map_err(|e| redact_secrets(&e)),
                Err(err) => Err(redact_secrets(&err)),
            };

            SlotOutcome {
                facet: slot.facet,
                runner_id: slot.runner.id,
                result: outcome,
            }
        });
        task_meta.insert(abort_handle.id(), (meta_facet, meta_runner));
    }

    let mut raw_findings: Vec<Finding> = Vec::new();
    let mut takeaways_set: BTreeSet<String> = BTreeSet::new();
    let mut hint_answers: Vec<HintAnswer> = Vec::new();
    let mut failures: Vec<TaskFailure> = Vec::new();
    let mut completed = 0usize;

    while let Some(joined) = join_set.join_next().await {
        completed += 1;
        match joined {
            Ok(slot_out) => match slot_out.result {
                Ok(decoded) => {
                    let count = decoded.findings.len();
                    raw_findings.extend(decoded.findings);
                    for t in decoded.takeaways {
                        takeaways_set.insert(t);
                    }
                    hint_answers.extend(decoded.hint_answers);
                    emit(
                        &progress,
                        ProgressEvent::SlotFinished {
                            facet: slot_out.facet,
                            runner_id: slot_out.runner_id,
                            findings_count: count,
                            error: None,
                            completed,
                            total: total_slots,
                        },
                    );
                }
                Err(err) => {
                    emit(
                        &progress,
                        ProgressEvent::SlotFinished {
                            facet: slot_out.facet,
                            runner_id: slot_out.runner_id.clone(),
                            findings_count: 0,
                            error: Some(err.clone()),
                            completed,
                            total: total_slots,
                        },
                    );
                    failures.push(TaskFailure {
                        facet: slot_out.facet,
                        runner_id: slot_out.runner_id,
                        error: err,
                    });
                }
            },
            Err(join_err) => {
                let (facet, runner_id) = task_meta
                    .remove(&join_err.id())
                    .unwrap_or_else(|| (Facet::Holistic, "internal".to_string()));
                let err_msg = redact_secrets(&format!("worker task failed: {join_err}"));
                emit(
                    &progress,
                    ProgressEvent::SlotFinished {
                        facet,
                        runner_id: runner_id.clone(),
                        findings_count: 0,
                        error: Some(err_msg.clone()),
                        completed,
                        total: total_slots,
                    },
                );
                failures.push(TaskFailure {
                    facet,
                    runner_id,
                    error: err_msg,
                });
            }
        }
    }

    let mut findings = merge_findings(raw_findings);
    attach_snippets(&mut findings, &prepared.diff_files);
    apply_settled(&mut findings, &req.settled_ids);

    hint_answers.sort_by(|a, b| {
        a.hint
            .cmp(&b.hint)
            .then_with(|| a.facet.cmp(&b.facet))
            .then_with(|| a.runner_id.cmp(&b.runner_id))
    });
    failures.sort_by(|a, b| {
        a.facet
            .cmp(&b.facet)
            .then_with(|| a.runner_id.cmp(&b.runner_id))
    });
    let verdict = evaluate_bar(bar, &findings, &failures, total_slots);

    emit(&progress, ProgressEvent::Done);

    Ok(ReviewResult {
        id: review_id,
        created_at_unix: now,
        target: prepared.target,
        bar,
        verdict,
        facets: prepared.facets,
        runners: unique_runners,
        execution_plan: prepared.plan,
        findings,
        takeaways: takeaways_set.into_iter().collect(),
        hint_answers,
        failures,
        settled_ids: req.settled_ids,
        diff_files_count: prepared.diff_files.len(),
        diff_truncated: prepared.diff_truncated,
    })
}

/// Send a follow-up question about a specific finding using the review's original `repo_dir`.
pub async fn chat_about_finding(
    review: &ReviewResult,
    finding_id: &str,
    runner_spec_raw: &str,
    history: &[ChatMessage],
    question: &str,
    allow_custom_runners: bool,
    timeout_secs: u64,
) -> Result<ChatMessage, String> {
    let trimmed_q = question.trim();
    if trimmed_q.is_empty() {
        return Err("chat question cannot be empty".to_string());
    }
    let finding = review
        .findings
        .iter()
        .find(|f| f.id == finding_id)
        .ok_or_else(|| format!("finding '{finding_id}' not found in review '{}'", review.id))?;

    let repo_raw = review.target.repo_dir.clone();
    let remote_url_only = repo_raw.trim().is_empty();
    let (repo_dir, cfg, context_docs) = if remote_url_only {
        let neutral = tokio::task::spawn_blocking(ensure_neutral_cwd)
            .await
            .map_err(|e| format!("neutral cwd task failed: {e}"))??;
        (neutral, RepoConfig::default(), Vec::new())
    } else {
        tokio::task::spawn_blocking(move || {
            let dir = validate_repo_dir(&repo_raw)?;
            let cfg = load_repo_config(&dir).unwrap_or_default();
            let docs = load_context_docs(&dir, 8_000);
            Ok::<_, String>((dir, cfg, docs))
        })
        .await
        .map_err(|e| format!("chat context loader task failed: {e}"))??
    };

    let runner = parse_runner_spec(runner_spec_raw, &cfg.custom_runners)?;
    let (sys, user) = build_finding_chat_prompt(finding, history, trimmed_q, &context_docs);
    let reply = execute_prompt(
        &runner,
        &sys,
        &user,
        &repo_dir,
        &cfg.custom_runners,
        allow_custom_runners && !remote_url_only,
        !remote_url_only,
        timeout_secs.clamp(5, 600),
    )
    .await?;

    Ok(ChatMessage {
        role: ChatRole::Assistant,
        content: reply.trim().to_string(),
        runner_id: Some(runner.id),
    })
}

fn emit(tx: &Option<mpsc::UnboundedSender<ProgressEvent>>, event: ProgressEvent) {
    if let Some(sender) = tx {
        let _ = sender.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn url_only_review_requires_full_github_pr_url() {
        let req_missing = ReviewRequest {
            repo_dir: String::new(),
            pr_ref: None,
            ..Default::default()
        };
        let err = run_dry_run(&req_missing).await.unwrap_err();
        assert!(err.contains("GitHub PR URL"));

        let req_bare_num = ReviewRequest {
            repo_dir: String::new(),
            pr_ref: Some("42".into()),
            ..Default::default()
        };
        let err = run_dry_run(&req_bare_num).await.unwrap_err();
        assert!(err.contains("invalid PR URL"));
    }

    #[tokio::test]
    async fn url_only_chat_blocks_custom_runners() {
        let rev = ReviewResult {
            id: "rev-remote".into(),
            created_at_unix: 1,
            target: ReviewTarget {
                repo_dir: String::new(),
                base_ref: "main".into(),
                pr_number: Some(10),
                pr_url: Some("https://github.com/HerrLapsus/pruenzli/pull/10".into()),
                pr_title: None,
                head_sha: None,
                committed_only: true,
            },
            bar: QualityBar::Standard,
            verdict: pruenzli_core::review::BarVerdict {
                kind: pruenzli_core::review::VerdictKind::Ready,
                reason: "ok".into(),
                blocking_count: 0,
                failed_tasks: 0,
            },
            facets: vec![Facet::Security],
            runners: vec!["claude".into()],
            execution_plan: vec![],
            findings: vec![Finding {
                id: "f-1".into(),
                facet: Facet::Security,
                severity: pruenzli_core::review::Severity::High,
                impact: pruenzli_core::review::RiskLevel::High,
                likelihood: pruenzli_core::review::RiskLevel::Medium,
                title: "t".into(),
                body: "b".into(),
                path: None,
                line: None,
                end_line: None,
                suggestion: None,
                snippet: None,
                sources: vec![],
                agreement_count: 1,
                status: pruenzli_core::review::FindingStatus::Open,
            }],
            takeaways: vec![],
            hint_answers: vec![],
            failures: vec![],
            settled_ids: vec![],
            diff_files_count: 1,
            diff_truncated: false,
        };
        let err = chat_about_finding(&rev, "f-1", "custom:evil", &[], "hello?", true, 10)
            .await
            .unwrap_err();
        assert!(err.contains("custom") || err.contains("unknown"));
    }
}
