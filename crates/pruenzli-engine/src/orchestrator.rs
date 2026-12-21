//! Bounded parallel Tokio review orchestrator with per-facet model routing (`REQ-RUN-03`),
//! live progress events, dry-run inspection, and per-finding follow-up chat.

use crate::git::{
    load_context_docs, load_local_diff, load_repo_config, resolve_git_toplevel, validate_repo_dir,
};
use crate::github::load_pr;
use crate::proc::redact_secrets;
use crate::runner::{discover_runner_catalog, execute_prompt};
use pruenzli_core::codec::{decode_facet_response, DecodedFacetOutput};
use pruenzli_core::config::{parse_runner_spec, resolve_execution_plan, CustomRunnerConfig};
use pruenzli_core::diff::{
    attach_snippets, filter_diff_files, parse_unified_diff, render_filtered_diff, DiffFile,
};
use pruenzli_core::prompt::{build_facet_prompt, build_finding_chat_prompt, FacetPromptInput};
use pruenzli_core::review::{
    apply_settled, evaluate_bar, merge_findings, ChatMessage, ChatRole, ContextDoc, ExecutionSlot,
    Facet, Finding, HintAnswer, QualityBar, ReviewResult, ReviewTarget, RunnerSpec, TaskFailure,
};
use std::collections::{BTreeMap, BTreeSet};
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
    let raw_dir = validate_repo_dir(&req.repo_dir)?;
    let repo_root = resolve_git_toplevel(&raw_dir, req.timeout_secs).await?;
    let cfg = load_repo_config(&repo_root)?;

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
        // Auto-select the first configured built-in runner if none specified.
        let catalog = discover_runner_catalog(&cfg.custom_runners);
        catalog
            .into_iter()
            .find(|c| c.configured && c.kind != pruenzli_core::review::RunnerKind::CustomCli)
            .map(|c| vec![c.id])
            .unwrap_or_else(|| vec!["claude".to_string()])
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

    let (raw_diff, target, pr_title, pr_body) = if let Some(pr_ref) = &req.pr_ref {
        let (meta, diff) = load_pr(&repo_root, pr_ref, req.timeout_secs).await?;
        let target = ReviewTarget {
            repo_dir: repo_root.to_string_lossy().into_owned(),
            base_ref: meta.base_ref.clone(),
            pr_number: Some(meta.number),
            pr_url: Some(meta.url.clone()),
            pr_title: Some(meta.title.clone()),
            head_sha: Some(meta.head_sha.clone()),
            committed_only: true,
        };
        (diff, target, Some(meta.title), Some(meta.body))
    } else {
        let (diff, head_sha) = load_local_diff(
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
            head_sha,
            committed_only: req.committed_only,
        };
        (diff, target, None, None)
    };

    let parsed_files = parse_unified_diff(&raw_diff);
    let filtered_files = filter_diff_files(parsed_files, &cfg.ignore, &cfg.focus);
    let diff_budget = req.diff_budget_bytes.clamp(4_096, 2_000_000);
    let (diff_text, diff_truncated) = render_filtered_diff(&filtered_files, diff_budget);

    let context_budget = req.context_budget_bytes.min(200_000);
    let context_docs = load_context_docs(&repo_root, context_budget);

    let mut hints = cfg.hints.clone();
    for h in &req.extra_hints {
        let trimmed = h.trim();
        if !trimmed.is_empty() && !hints.iter().any(|x| x == trimmed) {
            hints.push(trimmed.to_string());
        }
    }

    Ok(PreparedReview {
        repo_root,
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
    let review_id = format!("rev-{now}-{seq}");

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
            diff_truncated: false,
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
    let allow_custom = req.allow_custom_runners;
    let context_budget = req.context_budget_bytes.min(200_000);
    let bar = prepared.bar;

    struct SlotOutcome {
        facet: Facet,
        runner_id: String,
        result: Result<DecodedFacetOutput, String>,
    }

    let mut join_set: JoinSet<SlotOutcome> = JoinSet::new();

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

        join_set.spawn(async move {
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
                timeout_secs,
            )
            .await;

            let outcome = match exec {
                Ok(raw) => decode_facet_response(&raw, slot.facet, &slot.runner),
                Err(err) => Err(redact_secrets(&err)),
            };

            SlotOutcome {
                facet: slot.facet,
                runner_id: slot.runner.id,
                result: outcome,
            }
        });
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
                failures.push(TaskFailure {
                    facet: Facet::Holistic,
                    runner_id: "internal".to_string(),
                    error: format!("worker task failed: {join_err}"),
                });
            }
        }
    }

    let mut findings = merge_findings(raw_findings);
    attach_snippets(&mut findings, &prepared.diff_files);
    apply_settled(&mut findings, &req.settled_ids);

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

    let repo_dir = validate_repo_dir(&review.target.repo_dir)?;
    let cfg = load_repo_config(&repo_dir).unwrap_or_default();
    let runner = parse_runner_spec(runner_spec_raw, &cfg.custom_runners)?;
    let context_docs = load_context_docs(&repo_dir, 8_000);

    let (sys, user) = build_finding_chat_prompt(finding, history, trimmed_q, &context_docs);
    let reply = execute_prompt(
        &runner,
        &sys,
        &user,
        &repo_dir,
        &cfg.custom_runners,
        allow_custom_runners,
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
