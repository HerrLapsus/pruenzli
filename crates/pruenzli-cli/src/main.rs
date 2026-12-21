//! Standalone `pruenzli` CLI binary (`INV-01`: thin UI over `pruenzli-core` + `pruenzli-engine`).

use pruenzli_core::codec::{decode_settled_json, encode_settled_json};
use pruenzli_core::config::parse_route_override;
use pruenzli_core::render::{render_dry_run_markdown, render_review_markdown};
use pruenzli_core::review::{Facet, QualityBar, VerdictKind};
use pruenzli_engine::git::{load_repo_config, validate_repo_dir};
use pruenzli_engine::github::{check_post_merge, publish_pr_comment, PostMergeState};
use pruenzli_engine::orchestrator::{
    run_dry_run, run_review, ReviewRequest, DEFAULT_CONTEXT_BUDGET_BYTES,
    DEFAULT_DIFF_BUDGET_BYTES, DEFAULT_MAX_CONCURRENCY, DEFAULT_TIMEOUT_SECS,
};
use pruenzli_engine::proc::redact_secrets;
use pruenzli_engine::runner::discover_runner_catalog;
use pruenzli_engine::store::StateStore;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::process::ExitCode;

const MAX_SETTLE_FILE_BYTES: u64 = 1024 * 1024;
const MAX_COMMENT_FILE_BYTES: u64 = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Version,
    Review(ReviewCliArgs),
    PostMerge(PostMergeCliArgs),
    Comment(CommentCliArgs),
    Runners {
        repo: String,
        json: bool,
    },
    Settled {
        action: SettledAction,
        repo: String,
        json: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum SettledAction {
    List,
    Clear,
}

#[derive(Debug, PartialEq, Eq)]
struct ReviewCliArgs {
    repo: String,
    base: String,
    pr: Option<String>,
    committed: bool,
    facets: Option<Vec<Facet>>,
    runners: Vec<String>,
    routes: BTreeMap<Facet, Vec<String>>,
    hints: Vec<String>,
    bar: Option<QualityBar>,
    settle_file: Option<String>,
    no_persist: bool,
    allow_custom_runners: bool,
    diff_budget: usize,
    context_budget: usize,
    concurrency: usize,
    timeout: u64,
    json: bool,
    require_ready: bool,
    dry_run: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct PostMergeCliArgs {
    target: String,
    repo: String,
    json: bool,
    require_pass: bool,
    timeout: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct CommentCliArgs {
    pr: String,
    repo: String,
    body: Option<String>,
    body_file: Option<String>,
    confirm: bool,
    timeout: u64,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match parse_args(&args) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err}\n\nRun `pruenzli --help` for usage.");
            return ExitCode::from(1);
        }
    };

    match dispatch(cmd).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {}", redact_secrets(&err));
            ExitCode::from(1)
        }
    }
}

async fn dispatch(cmd: Command) -> Result<ExitCode, String> {
    match cmd {
        Command::Help => {
            print_help();
            Ok(ExitCode::SUCCESS)
        }
        Command::Version => {
            println!("pruenzli {}", pruenzli_core::APP_VERSION);
            Ok(ExitCode::SUCCESS)
        }
        Command::Review(args) => handle_review(args).await,
        Command::PostMerge(args) => handle_post_merge(args).await,
        Command::Comment(args) => handle_comment(args).await,
        Command::Runners { repo, json } => handle_runners(&repo, json).await,
        Command::Settled { action, repo, json } => handle_settled(action, &repo, json).await,
    }
}

async fn handle_review(args: ReviewCliArgs) -> Result<ExitCode, String> {
    let settled_ids = if let Some(path) = &args.settle_file {
        let p = path.clone();
        tokio::task::spawn_blocking(move || read_settled_file(&p))
            .await
            .map_err(|e| format!("failed reading settle file: {e}"))??
    } else if !args.no_persist {
        let repo_for_store = args.repo.clone();
        tokio::task::spawn_blocking(move || {
            StateStore::open_default()
                .map(|s| s.settled_ids_for(&repo_for_store))
                .unwrap_or_default()
        })
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };

    let req = ReviewRequest {
        repo_dir: args.repo.clone(),
        base_ref: args.base,
        pr_ref: args.pr,
        committed_only: args.committed,
        facets: args.facets,
        runners: args.runners,
        route_overrides: args.routes,
        extra_hints: args.hints,
        bar: args.bar,
        settled_ids,
        allow_custom_runners: args.allow_custom_runners,
        diff_budget_bytes: args.diff_budget,
        context_budget_bytes: args.context_budget,
        max_concurrency: args.concurrency,
        timeout_secs: args.timeout,
    };

    if args.dry_run {
        let outcome = run_dry_run(&req).await?;
        if args.json {
            let payload = serde_json::json!({
                "mode": "dry-run",
                "target": outcome.target,
                "bar": outcome.bar,
                "execution_plan": outcome.plan,
                "diff_files_count": outcome.diff_files.len(),
                "diff_files": outcome.diff_files.iter().map(|f| &f.new_path).collect::<Vec<_>>(),
                "diff_truncated": outcome.diff_truncated,
                "context_docs": outcome.context_docs.iter().map(|d| &d.path).collect::<Vec<_>>(),
                "hints": outcome.hints,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("JSON serialization failed: {e}"))?
            );
        } else {
            print!(
                "{}",
                render_dry_run_markdown(
                    &outcome.target,
                    outcome.bar,
                    &outcome.plan,
                    &outcome.diff_files,
                    outcome.diff_truncated,
                    &outcome.context_docs,
                    &outcome.hints,
                )
            );
        }
        return Ok(ExitCode::SUCCESS);
    }

    let result = run_review(req, None).await?;

    if !args.no_persist {
        let review_clone = result.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(store) = StateStore::open_default() {
                if let Err(err) = store.record_review(&review_clone) {
                    eprintln!("warning: could not persist review history: {err}");
                }
            }
        })
        .await;
    }

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&result)
                .map_err(|e| format!("JSON serialization failed: {e}"))?
        );
    } else {
        print!("{}", render_review_markdown(&result));
    }

    if args.require_ready && result.verdict.kind != VerdictKind::Ready {
        return Ok(ExitCode::from(2));
    }
    Ok(ExitCode::SUCCESS)
}

async fn handle_post_merge(args: PostMergeCliArgs) -> Result<ExitCode, String> {
    let repo_raw = args.repo.clone();
    let repo_dir = tokio::task::spawn_blocking(move || validate_repo_dir(&repo_raw))
        .await
        .map_err(|e| format!("repo validation task failed: {e}"))??;
    let status = check_post_merge(&repo_dir, &args.target, args.timeout).await?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status)
                .map_err(|e| format!("JSON serialization failed: {e}"))?
        );
    } else {
        println!(
            "Post-Merge CI Status: {}",
            status.state.as_str().to_uppercase()
        );
        println!("Commit: {}", status.commit_sha);
        if let Some(pr) = status.pr_number {
            println!("PR: #{pr}");
        }
        if let Some(wf) = &status.workflow_name {
            println!("Workflow: {wf}");
        }
        if let Some(url) = &status.run_url {
            println!("Run URL: {url}");
        }
        println!("Summary: {}", status.summary);
        if let Some(excerpt) = &status.first_error_excerpt {
            println!("\nFirst failing error excerpt:\n{excerpt}");
        }
    }

    if args.require_pass && status.state != PostMergeState::Pass {
        return Ok(ExitCode::from(2));
    }
    Ok(ExitCode::SUCCESS)
}

async fn handle_comment(args: CommentCliArgs) -> Result<ExitCode, String> {
    if !args.confirm {
        return Err(
            "publishing a PR comment requires explicit --confirm flag (`REQ-GH-01`)".to_string(),
        );
    }
    let body = match (args.body, args.body_file) {
        (Some(b), None) => b,
        (None, Some(path)) => tokio::task::spawn_blocking(move || {
            read_bounded_text_file(&path, MAX_COMMENT_FILE_BYTES)
        })
        .await
        .map_err(|e| format!("failed reading --body-file: {e}"))??,
        (Some(_), Some(_)) => {
            return Err("specify either --body or --body-file, not both".to_string());
        }
        (None, None) => {
            return Err("comment requires --body <text> or --body-file <path>".to_string());
        }
    };

    let repo_raw = args.repo.clone();
    let repo_dir = tokio::task::spawn_blocking(move || validate_repo_dir(&repo_raw))
        .await
        .map_err(|e| format!("repo validation task failed: {e}"))??;
    let out = publish_pr_comment(&repo_dir, &args.pr, &body, args.confirm, args.timeout).await?;
    println!("{out}");
    Ok(ExitCode::SUCCESS)
}

async fn handle_runners(repo: &str, json: bool) -> Result<ExitCode, String> {
    let repo_owned = repo.to_string();
    let catalog = tokio::task::spawn_blocking(move || {
        let custom = validate_repo_dir(&repo_owned)
            .ok()
            .and_then(|dir| load_repo_config(&dir).ok())
            .map(|c| c.custom_runners)
            .unwrap_or_default();
        discover_runner_catalog(&custom)
    })
    .await
    .map_err(|e| format!("runner discovery failed: {e}"))?;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&catalog)
                .map_err(|e| format!("JSON serialization failed: {e}"))?
        );
    } else {
        for entry in &catalog {
            let status = if entry.configured { "READY" } else { "OFF  " };
            println!(
                "[{status}] {:<18} {} — {}",
                entry.id, entry.label, entry.detail
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn handle_settled(action: SettledAction, repo: &str, json: bool) -> Result<ExitCode, String> {
    let repo_owned = repo.to_string();
    match action {
        SettledAction::List => {
            let ids = tokio::task::spawn_blocking(move || {
                let store = StateStore::open_default()?;
                Ok::<_, String>(store.settled_ids_for(&repo_owned))
            })
            .await
            .map_err(|e| format!("settled list task failed: {e}"))??;

            if json {
                println!("{}", encode_settled_json(&ids));
            } else if ids.is_empty() {
                println!("No persisted settled finding IDs for this repository.");
            } else {
                for id in ids {
                    println!("{id}");
                }
            }
        }
        SettledAction::Clear => {
            let removed = tokio::task::spawn_blocking(move || {
                let store = StateStore::open_default()?;
                store.clear_settled_for(&repo_owned)
            })
            .await
            .map_err(|e| format!("settled clear task failed: {e}"))??;
            if json {
                println!("{}", serde_json::json!({ "cleared": removed }));
            } else {
                println!("Cleared {removed} persisted settled finding ID(s).");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn read_settled_file(path: &str) -> Result<Vec<String>, String> {
    let content = read_bounded_text_file(path, MAX_SETTLE_FILE_BYTES)?;
    decode_settled_json(&content)
}

fn read_bounded_text_file(path: &str, max_bytes: u64) -> Result<String, String> {
    let p = Path::new(path);
    let file = fs::File::open(p).map_err(|e| format!("failed opening '{path}': {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("failed reading metadata for '{path}': {e}"))?;
    if !meta.is_file() {
        return Err(format!("'{path}' is not a regular file"));
    }
    let mut buf = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed reading '{path}': {e}"))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!("'{path}' exceeds {max_bytes} byte limit"));
    }
    String::from_utf8(buf).map_err(|e| format!("'{path}' is not valid UTF-8: {e}"))
}

fn parse_args(args: &[String]) -> Result<Command, String> {
    let Some((first, rest)) = args.split_first() else {
        return Ok(Command::Help);
    };
    match first.as_str() {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" | "version" => Ok(Command::Version),
        "review" => parse_review_args(rest).map(Command::Review),
        "post-merge" => parse_post_merge_args(rest).map(Command::PostMerge),
        "comment" => parse_comment_args(rest).map(Command::Comment),
        "runners" => parse_runners_args(rest),
        "settled" => parse_settled_args(rest),
        other => Err(format!("unknown subcommand '{other}'")),
    }
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_review_args(args: &[String]) -> Result<ReviewCliArgs, String> {
    let mut out = ReviewCliArgs {
        repo: ".".to_string(),
        base: "main".to_string(),
        pr: None,
        committed: false,
        facets: None,
        runners: Vec::new(),
        routes: BTreeMap::new(),
        hints: Vec::new(),
        bar: None,
        settle_file: None,
        no_persist: false,
        allow_custom_runners: false,
        diff_budget: DEFAULT_DIFF_BUDGET_BYTES,
        context_budget: DEFAULT_CONTEXT_BUDGET_BYTES,
        concurrency: DEFAULT_MAX_CONCURRENCY,
        timeout: DEFAULT_TIMEOUT_SECS,
        json: false,
        require_ready: false,
        dry_run: false,
    };

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            "--repo" => out.repo = next_val(args, &mut i, "--repo")?.to_string(),
            "--base" => out.base = next_val(args, &mut i, "--base")?.to_string(),
            "--pr" => out.pr = Some(next_val(args, &mut i, "--pr")?.to_string()),
            "--committed" => out.committed = true,
            "--facets" => {
                let raw = next_val(args, &mut i, "--facets")?;
                let parsed: Vec<Facet> = raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(Facet::parse)
                    .collect::<Result<Vec<_>, _>>()?;
                if parsed.is_empty() {
                    return Err("--facets requires at least one facet".to_string());
                }
                out.facets = Some(parsed);
            }
            "--runners" => {
                let raw = next_val(args, &mut i, "--runners")?;
                for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    out.runners.push(item.to_string());
                }
            }
            "--route" => {
                let raw = next_val(args, &mut i, "--route")?;
                let (facet, runners) = parse_route_override(raw)?;
                out.routes.insert(facet, runners);
            }
            "--hint" => out
                .hints
                .push(next_val(args, &mut i, "--hint")?.to_string()),
            "--bar" => {
                let raw = next_val(args, &mut i, "--bar")?;
                out.bar = Some(QualityBar::parse(raw)?);
            }
            "--settle" => out.settle_file = Some(next_val(args, &mut i, "--settle")?.to_string()),
            "--no-persist" => out.no_persist = true,
            "--allow-custom-runners" => out.allow_custom_runners = true,
            "--diff-budget" => {
                let raw = next_val(args, &mut i, "--diff-budget")?;
                out.diff_budget = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --diff-budget '{raw}'"))?;
            }
            "--context-budget" => {
                let raw = next_val(args, &mut i, "--context-budget")?;
                out.context_budget = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --context-budget '{raw}'"))?;
            }
            "--concurrency" => {
                let raw = next_val(args, &mut i, "--concurrency")?;
                out.concurrency = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --concurrency '{raw}'"))?;
            }
            "--timeout" => {
                let raw = next_val(args, &mut i, "--timeout")?;
                out.timeout = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --timeout '{raw}'"))?;
            }
            "--json" => out.json = true,
            "--require-ready" => out.require_ready = true,
            "--dry-run" => out.dry_run = true,
            other => return Err(format!("unknown flag for review: '{other}'")),
        }
        i += 1;
    }

    Ok(out)
}

fn parse_post_merge_args(args: &[String]) -> Result<PostMergeCliArgs, String> {
    let mut target: Option<String> = None;
    let mut repo = ".".to_string();
    let mut json = false;
    let mut require_pass = false;
    let mut timeout = 60u64;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => repo = next_val(args, &mut i, "--repo")?.to_string(),
            "--json" => json = true,
            "--require-pass" => require_pass = true,
            "--timeout" => {
                let raw = next_val(args, &mut i, "--timeout")?;
                timeout = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --timeout '{raw}'"))?;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown flag for post-merge: '{other}'"));
            }
            positional => {
                if target.is_some() {
                    return Err(format!("unexpected extra argument '{positional}'"));
                }
                target = Some(positional.to_string());
            }
        }
        i += 1;
    }

    let target = target.unwrap_or_else(|| "HEAD".to_string());
    Ok(PostMergeCliArgs {
        target,
        repo,
        json,
        require_pass,
        timeout,
    })
}

fn parse_comment_args(args: &[String]) -> Result<CommentCliArgs, String> {
    let mut pr: Option<String> = None;
    let mut repo = ".".to_string();
    let mut body: Option<String> = None;
    let mut body_file: Option<String> = None;
    let mut confirm = false;
    let mut timeout = 60u64;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--pr" => pr = Some(next_val(args, &mut i, "--pr")?.to_string()),
            "--repo" => repo = next_val(args, &mut i, "--repo")?.to_string(),
            "--body" => body = Some(next_val(args, &mut i, "--body")?.to_string()),
            "--body-file" => body_file = Some(next_val(args, &mut i, "--body-file")?.to_string()),
            "--confirm" => confirm = true,
            "--timeout" => {
                let raw = next_val(args, &mut i, "--timeout")?;
                timeout = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --timeout '{raw}'"))?;
            }
            other => return Err(format!("unknown flag for comment: '{other}'")),
        }
        i += 1;
    }

    let pr = pr.ok_or_else(|| "comment requires --pr <number|url>".to_string())?;
    Ok(CommentCliArgs {
        pr,
        repo,
        body,
        body_file,
        confirm,
        timeout,
    })
}

fn parse_runners_args(args: &[String]) -> Result<Command, String> {
    let mut repo = ".".to_string();
    let mut json = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => repo = next_val(args, &mut i, "--repo")?.to_string(),
            "--json" => json = true,
            other => return Err(format!("unknown flag for runners: '{other}'")),
        }
        i += 1;
    }
    Ok(Command::Runners { repo, json })
}

fn parse_settled_args(args: &[String]) -> Result<Command, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err("settled requires a subcommand: 'list' or 'clear'".to_string());
    };
    let action = match sub.as_str() {
        "list" => SettledAction::List,
        "clear" => SettledAction::Clear,
        other => {
            return Err(format!(
                "unknown settled action '{other}' (expected list or clear)"
            ))
        }
    };
    let mut repo = ".".to_string();
    let mut json = false;
    let mut i = 0usize;
    while i < rest.len() {
        match rest[i].as_str() {
            "--repo" => repo = next_val(rest, &mut i, "--repo")?.to_string(),
            "--json" => json = true,
            other => return Err(format!("unknown flag for settled: '{other}'")),
        }
        i += 1;
    }
    Ok(Command::Settled { action, repo, json })
}

fn print_help() {
    println!(
        "\
pruenzli {} — Pure-Rust multi-facet agentic code review CLI

USAGE:
  pruenzli <COMMAND> [OPTIONS]

COMMANDS:
  review       Run a parallel multi-facet review on a local diff or GitHub PR
  post-merge   Check post-merge CI workflow status + first failing error excerpt
  comment      Publish an explicitly confirmed comment to a GitHub PR
  runners      List official CLI, HTTPS API, and custom read-only CLI runners
  settled      Inspect or clear persisted settled finding IDs for a repo
  version      Show version
  help         Show this help message

REVIEW OPTIONS:
  --repo <dir>                   Repository path (default: .)
  --base <ref>                   Base git ref for local diff (default: main)
  --pr <number|url>              Review a GitHub PR read-only via `gh`
  --committed                    Diff only committed changes (merge-base..HEAD)
  --facets <csv>                 Facets (security,performance,sloppiness,architecture,
                                 correctness,contracts,tests,holistic)
  --runners <csv>                Default runners (claude,codex,gemini-cli,
                                 anthropic[:model],openai[:model],gemini[:model],
                                 openai-compat[:model],custom:<name>)
  --route <facet=r1[+r2]>        Per-facet model routing override (repeatable)
  --hint <text>                  Extra reviewer question / hint (repeatable)
  --bar <lenient|standard|strict> Quality bar override
  --settle <file.json>           Load settled finding IDs from JSON file
  --no-persist                   Skip reading/writing persistent review store
  --allow-custom-runners         Opt in to executing repo-defined custom CLIs
  --diff-budget <bytes>          Max diff bytes sent per prompt (default: 180000)
  --context-budget <bytes>       Max repo context bytes (default: 24000)
  --concurrency <n>              Max parallel slots 1..16 (default: 4)
  --timeout <secs>               Per-slot timeout seconds (default: 120)
  --json                         Emit machine-readable JSON output
  --require-ready                Exit with code 2 if verdict != ready
  --dry-run                      Print execution plan & diff stats without calling LLMs",
        pruenzli_core::APP_VERSION
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_review_with_per_facet_routes_and_flags() {
        let args: Vec<String> = [
            "review",
            "--repo",
            ".",
            "--base",
            "main",
            "--facets",
            "security,sloppiness",
            "--runners",
            "claude",
            "--route",
            "security=claude+anthropic:claude-sonnet-4-20250514",
            "--hint",
            "Check Windows paths",
            "--bar",
            "strict",
            "--dry-run",
            "--json",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();

        let Command::Review(r) = parse_args(&args).expect("parse") else {
            panic!("expected review");
        };
        assert_eq!(r.facets, Some(vec![Facet::Security, Facet::Sloppiness]));
        assert_eq!(
            r.routes[&Facet::Security],
            vec![
                "claude".to_string(),
                "anthropic:claude-sonnet-4-20250514".to_string()
            ]
        );
        assert_eq!(r.bar, Some(QualityBar::Strict));
        assert!(r.dry_run);
        assert!(r.json);
    }

    #[test]
    fn parses_comment_and_post_merge_and_settled() {
        let pm: Vec<String> = ["post-merge", "6", "--require-pass", "--json"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let Command::PostMerge(p) = parse_args(&pm).expect("pm") else {
            panic!("expected post-merge");
        };
        assert_eq!(p.target, "6");
        assert!(p.require_pass);

        let cm: Vec<String> = ["comment", "--pr", "6", "--body", "LGTM", "--confirm"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let Command::Comment(c) = parse_args(&cm).expect("comment") else {
            panic!("expected comment");
        };
        assert!(c.confirm);
        assert_eq!(c.pr, "6");

        let st: Vec<String> = ["settled", "list", "--json"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(
            parse_args(&st).expect("settled"),
            Command::Settled {
                action: SettledAction::List,
                repo: ".".to_string(),
                json: true,
            }
        );
    }
}
