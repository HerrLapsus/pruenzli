//! Official ToS-compliant CLI & HTTPS API runners (`INV-06`) plus user-defined custom read-only
//! CLI runners (`REQ-RUN-01`).

use crate::proc::{
    redact_secrets, resolve_executable_path, resolve_safe_custom_executable, run_command_argv,
    ProcOptions, ProcOutput,
};
use pruenzli_core::config::{validate_model_name, CustomRunnerConfig, PromptMode};
use pruenzli_core::diff::truncate_utf8;
use pruenzli_core::review::{RunnerKind, RunnerSpec};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

/// Maximum stdout / HTTP response body accepted from a runner (4 MB).
const MAX_RUNNER_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum total argv bytes in `ArgPlaceholder` mode (24 KB — safely under Windows 32 KB cap).
const MAX_ARG_PROMPT_BYTES: usize = 24 * 1024;

/// Configured status of an available runner shown in GUI, TUI, and CLI diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerCatalogEntry {
    pub id: String,
    pub kind: RunnerKind,
    pub label: String,
    pub configured: bool,
    pub detail: String,
}

fn shared_http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(180))
                .user_agent(concat!("pruenzli/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|e| format!("failed to initialize HTTPS client: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Inspect PATH and environment variables (read-only) to build the live runner catalog.
pub fn discover_runner_catalog(custom_runners: &[CustomRunnerConfig]) -> Vec<RunnerCatalogEntry> {
    let claude_ok = resolve_executable_path("claude", true).is_some();
    let codex_ok = resolve_executable_path("codex", true).is_some();
    let gemini_cli_ok = resolve_executable_path("gemini", true).is_some();

    let anthropic_ok = env_non_empty("ANTHROPIC_API_KEY");
    let openai_ok = env_non_empty("OPENAI_API_KEY");
    let gemini_api_ok = env_non_empty("GEMINI_API_KEY") || env_non_empty("GOOGLE_API_KEY");
    let compat_status = std::env::var("PRUENZLI_COMPAT_BASE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|raw| validate_compat_base_url(&raw));

    let (compat_ok, compat_detail) = match compat_status {
        Some(Ok(safe_url)) => (true, format!("PRUENZLI_COMPAT_BASE_URL={safe_url}")),
        Some(Err(err)) => (false, format!("invalid PRUENZLI_COMPAT_BASE_URL: {err}")),
        None => (false, "set PRUENZLI_COMPAT_BASE_URL".to_string()),
    };

    let mut entries = vec![
        RunnerCatalogEntry {
            id: "claude".into(),
            kind: RunnerKind::Claude,
            label: "Claude Code CLI".into(),
            configured: claude_ok,
            detail: if claude_ok {
                "official `claude` binary on PATH".into()
            } else {
                "`claude` not found on PATH".into()
            },
        },
        RunnerCatalogEntry {
            id: "codex".into(),
            kind: RunnerKind::Codex,
            label: "Codex CLI".into(),
            configured: codex_ok,
            detail: if codex_ok {
                "official `codex` binary on PATH (read-only sandbox)".into()
            } else {
                "`codex` not found on PATH".into()
            },
        },
        RunnerCatalogEntry {
            id: "gemini-cli".into(),
            kind: RunnerKind::GeminiCli,
            label: "Gemini CLI".into(),
            configured: gemini_cli_ok,
            detail: if gemini_cli_ok {
                "official `gemini` binary on PATH".into()
            } else {
                "`gemini` not found on PATH".into()
            },
        },
        RunnerCatalogEntry {
            id: "anthropic".into(),
            kind: RunnerKind::Anthropic,
            label: "Anthropic API".into(),
            configured: anthropic_ok,
            detail: if anthropic_ok {
                "ANTHROPIC_API_KEY set".into()
            } else {
                "set ANTHROPIC_API_KEY".into()
            },
        },
        RunnerCatalogEntry {
            id: "openai".into(),
            kind: RunnerKind::OpenAi,
            label: "OpenAI API".into(),
            configured: openai_ok,
            detail: if openai_ok {
                "OPENAI_API_KEY set".into()
            } else {
                "set OPENAI_API_KEY".into()
            },
        },
        RunnerCatalogEntry {
            id: "gemini".into(),
            kind: RunnerKind::Gemini,
            label: "Gemini API".into(),
            configured: gemini_api_ok,
            detail: if gemini_api_ok {
                "GEMINI_API_KEY / GOOGLE_API_KEY set".into()
            } else {
                "set GEMINI_API_KEY or GOOGLE_API_KEY".into()
            },
        },
        RunnerCatalogEntry {
            id: "openai-compat".into(),
            kind: RunnerKind::OpenAiCompat,
            label: "OpenAI-Compatible API".into(),
            configured: compat_ok,
            detail: compat_detail,
        },
    ];

    for custom in custom_runners {
        let safe_resolved = resolve_safe_custom_executable(&custom.command);
        entries.push(RunnerCatalogEntry {
            id: format!("custom:{}", custom.name),
            kind: RunnerKind::CustomCli,
            label: format!("Custom CLI: {}", custom.name),
            configured: safe_resolved.is_ok(),
            detail: match safe_resolved {
                Ok(_) => format!(
                    "`{}` (requires allow_custom_runners opt-in)",
                    custom.command
                ),
                Err(reason) => reason,
            },
        });
    }

    entries
}

fn env_non_empty(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
}

/// Validate that a base URL for `openai-compat` is `https://` (or loopback `http://` for local
/// Ollama/vLLM servers). Rejects cleartext remote HTTP, embedded credentials, queries, and fragments.
pub fn validate_compat_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err("PRUENZLI_COMPAT_BASE_URL is empty or invalid".to_string());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| format!("invalid PRUENZLI_COMPAT_BASE_URL: {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("PRUENZLI_COMPAT_BASE_URL must not embed credentials in URL".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(
            "PRUENZLI_COMPAT_BASE_URL must not contain a query string or fragment".to_string(),
        );
    }
    match parsed.scheme() {
        "https" => Ok(trimmed.to_string()),
        "http" => {
            let host = parsed.host_str().unwrap_or("");
            if matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]") {
                Ok(trimmed.to_string())
            } else {
                Err(format!(
                    "PRUENZLI_COMPAT_BASE_URL must use https:// for non-loopback host '{host}'"
                ))
            }
        }
        other => Err(format!(
            "unsupported PRUENZLI_COMPAT_BASE_URL scheme '{other}' (expected https)"
        )),
    }
}

/// Execute `(system_prompt, user_prompt)` against the selected ToS-compliant runner.
/// When `is_git_repo` is `false` (URL-only remote PR review), CLIs like Codex run with
/// `--skip-git-repo-check` inside a private empty working directory.
#[allow(clippy::too_many_arguments)]
pub async fn execute_prompt(
    runner: &RunnerSpec,
    system_prompt: &str,
    user_prompt: &str,
    repo_dir: &Path,
    custom_runners: &[CustomRunnerConfig],
    allow_custom_runners: bool,
    is_git_repo: bool,
    timeout_secs: u64,
) -> Result<String, String> {
    if let Some(model) = &runner.model {
        validate_model_name(model)?;
    }

    let res = match runner.kind {
        RunnerKind::Claude => {
            run_claude_cli(runner, system_prompt, user_prompt, repo_dir, timeout_secs).await
        }
        RunnerKind::Codex => {
            run_codex_cli(
                runner,
                system_prompt,
                user_prompt,
                repo_dir,
                is_git_repo,
                timeout_secs,
            )
            .await
        }
        RunnerKind::GeminiCli => {
            run_gemini_cli(runner, system_prompt, user_prompt, repo_dir, timeout_secs).await
        }
        RunnerKind::CustomCli => {
            if !allow_custom_runners {
                return Err(format!(
                    "custom runner '{}' is disabled by default for repository safety; pass --allow-custom-runners (or enable the UI toggle) to execute repo-defined custom CLIs",
                    runner.id
                ));
            }
            let name = runner
                .custom_name
                .as_deref()
                .ok_or_else(|| "missing custom runner name".to_string())?;
            let cfg = custom_runners
                .iter()
                .find(|c| c.name == name)
                .ok_or_else(|| format!("custom runner '{name}' not found in .pruenzli.yml"))?;
            run_custom_cli(
                cfg,
                runner,
                system_prompt,
                user_prompt,
                repo_dir,
                timeout_secs,
            )
            .await
        }
        RunnerKind::Anthropic => {
            run_anthropic_api(runner, system_prompt, user_prompt, timeout_secs).await
        }
        RunnerKind::OpenAi => {
            run_openai_api(runner, system_prompt, user_prompt, timeout_secs).await
        }
        RunnerKind::Gemini => {
            run_gemini_api(runner, system_prompt, user_prompt, timeout_secs).await
        }
        RunnerKind::OpenAiCompat => {
            run_openai_compat_api(runner, system_prompt, user_prompt, timeout_secs).await
        }
    };
    res.map_err(|e| redact_secrets(&e))
}

/// Maximum bytes shown in a CLI failure message (after redaction).
const MAX_CLI_ERROR_DISPLAY_BYTES: usize = 512;
/// Lookahead window redacted before truncating to `MAX_CLI_ERROR_DISPLAY_BYTES` so secrets
/// straddling byte 512 are always scrubbed while keeping redaction O(1) bounded.
const MAX_CLI_ERROR_REDACT_WINDOW_BYTES: usize = 4096;

pub(crate) fn redact_and_bound_cli_detail(raw: &str) -> String {
    let (window, window_cut) = truncate_utf8(raw.trim(), MAX_CLI_ERROR_REDACT_WINDOW_BYTES);
    let redacted = redact_secrets(window);
    let (bounded, display_cut) = truncate_utf8(&redacted, MAX_CLI_ERROR_DISPLAY_BYTES);
    if window_cut || display_cut {
        format!("{bounded}...")
    } else {
        bounded.to_string()
    }
}

fn format_cli_failure(label: &str, out: &ProcOutput) -> String {
    let stderr = out.stderr.trim();
    if !stderr.is_empty() {
        return format!(
            "{label} failed (exit {}): {}",
            out.exit_code,
            redact_and_bound_cli_detail(stderr)
        );
    }
    let stdout = out.stdout.trim();
    if !stdout.is_empty() {
        return format!(
            "{label} failed (exit {}): {}",
            out.exit_code,
            redact_and_bound_cli_detail(stdout)
        );
    }
    format!(
        "{label} failed (exit {}): (no output on stderr or stdout)",
        out.exit_code
    )
}

async fn resolve_official_cli(name: &'static str) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        resolve_executable_path(name, true)
            .map(|p| p.to_string_lossy().into_owned())
            .ok_or_else(|| format!("official `{name}` CLI was not found on PATH"))
    })
    .await
    .map_err(|e| format!("failed resolving `{name}` on PATH: {e}"))?
}

async fn run_claude_cli(
    runner: &RunnerSpec,
    system_prompt: &str,
    user_prompt: &str,
    repo_dir: &Path,
    timeout_secs: u64,
) -> Result<String, String> {
    let exe = resolve_official_cli("claude").await?;
    let mut args = vec![
        "-p".to_string(),
        "--output-format".to_string(),
        "text".to_string(),
        "--permission-mode".to_string(),
        "plan".to_string(),
    ];
    if let Some(model) = &runner.model {
        args.push("--model".to_string());
        args.push(model.clone());
    }
    let combined = format!("{system_prompt}\n\n{user_prompt}");
    let out = run_command_argv(
        &exe,
        &args,
        ProcOptions {
            cwd: Some(repo_dir),
            stdin: Some(combined.as_bytes()),
            timeout_secs,
            max_stdout_bytes: MAX_RUNNER_OUTPUT_BYTES,
            keep_prefix_on_overflow: false,
        },
    )
    .await?;

    if out.exit_code != 0 {
        return Err(format_cli_failure("claude CLI", &out));
    }
    Ok(out.stdout)
}

async fn run_codex_cli(
    runner: &RunnerSpec,
    system_prompt: &str,
    user_prompt: &str,
    repo_dir: &Path,
    is_git_repo: bool,
    timeout_secs: u64,
) -> Result<String, String> {
    let exe = resolve_official_cli("codex").await?;
    let mut args = vec![
        "exec".to_string(),
        "--sandbox".to_string(),
        "read-only".to_string(),
    ];
    if !is_git_repo {
        args.push("--skip-git-repo-check".to_string());
    }
    if let Some(model) = &runner.model {
        args.push("-m".to_string());
        args.push(model.clone());
    }
    args.push("-".to_string());

    let combined = format!("{system_prompt}\n\n{user_prompt}");
    let out = run_command_argv(
        &exe,
        &args,
        ProcOptions {
            cwd: Some(repo_dir),
            stdin: Some(combined.as_bytes()),
            timeout_secs,
            max_stdout_bytes: MAX_RUNNER_OUTPUT_BYTES,
            keep_prefix_on_overflow: false,
        },
    )
    .await?;

    if out.exit_code != 0 {
        return Err(format_cli_failure("codex CLI", &out));
    }
    Ok(out.stdout)
}

async fn run_gemini_cli(
    runner: &RunnerSpec,
    system_prompt: &str,
    user_prompt: &str,
    repo_dir: &Path,
    timeout_secs: u64,
) -> Result<String, String> {
    let exe = resolve_official_cli("gemini").await?;
    let mut args = vec!["--output-format".to_string(), "text".to_string()];
    if let Some(model) = &runner.model {
        args.push("-m".to_string());
        args.push(model.clone());
    }
    let combined = format!("{system_prompt}\n\n{user_prompt}");
    let out = run_command_argv(
        &exe,
        &args,
        ProcOptions {
            cwd: Some(repo_dir),
            stdin: Some(combined.as_bytes()),
            timeout_secs,
            max_stdout_bytes: MAX_RUNNER_OUTPUT_BYTES,
            keep_prefix_on_overflow: false,
        },
    )
    .await?;

    if out.exit_code != 0 {
        return Err(format_cli_failure("gemini CLI", &out));
    }
    Ok(out.stdout)
}

async fn run_custom_cli(
    cfg: &CustomRunnerConfig,
    runner: &RunnerSpec,
    system_prompt: &str,
    user_prompt: &str,
    repo_dir: &Path,
    timeout_secs: u64,
) -> Result<String, String> {
    cfg.validate()?;
    let cmd_owned = cfg.command.clone();
    let safe_exe = tokio::task::spawn_blocking(move || resolve_safe_custom_executable(&cmd_owned))
        .await
        .map_err(|e| format!("failed resolving custom runner: {e}"))??;
    let exe_str = safe_exe.to_string_lossy().into_owned();

    let combined = format!("{system_prompt}\n\n{user_prompt}");
    let model_val = runner
        .model
        .as_deref()
        .or(cfg.model.as_deref())
        .unwrap_or("default");

    let mut resolved_args = Vec::with_capacity(cfg.args.len());
    let stdin_payload = match cfg.prompt_mode {
        PromptMode::Stdin => {
            for arg in &cfg.args {
                resolved_args.push(arg.replace("{model}", model_val));
            }
            Some(combined.as_bytes())
        }
        PromptMode::ArgPlaceholder => {
            for arg in &cfg.args {
                resolved_args.push(
                    arg.replace("{model}", model_val)
                        .replace("{prompt}", &combined),
                );
            }
            let total_argv_bytes: usize = exe_str.len()
                + resolved_args
                    .iter()
                    .map(|a| a.len().saturating_add(4))
                    .sum::<usize>();
            if total_argv_bytes > MAX_ARG_PROMPT_BYTES {
                return Err(format!(
                    "custom runner '{}' expanded argv ({total_argv_bytes} bytes) exceeds 24 KB safety limit; switch prompt_mode to 'stdin' or lower --diff-budget",
                    cfg.name
                ));
            }
            None
        }
    };

    let effective_timeout = cfg.timeout_secs.unwrap_or(timeout_secs).clamp(1, 3600);
    let out = run_command_argv(
        &exe_str,
        &resolved_args,
        ProcOptions {
            cwd: Some(repo_dir),
            stdin: stdin_payload,
            timeout_secs: effective_timeout,
            max_stdout_bytes: MAX_RUNNER_OUTPUT_BYTES,
            keep_prefix_on_overflow: false,
        },
    )
    .await?;

    if out.exit_code != 0 {
        return Err(format_cli_failure(
            &format!("custom runner '{}'", cfg.name),
            &out,
        ));
    }
    Ok(out.stdout)
}

async fn read_response_text_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<String, String> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(format!(
                "{label} response Content-Length ({len} bytes) exceeds {max_bytes} byte limit"
            ));
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("failed reading {label} response stream: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "{label} response exceeded {max_bytes} byte safety limit"
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn run_anthropic_api(
    runner: &RunnerSpec,
    system_prompt: &str,
    user_prompt: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    let api_key = std::env::var("ANTHROPIC_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "ANTHROPIC_API_KEY is not set".to_string())?;
    let model = runner
        .model
        .as_deref()
        .unwrap_or("claude-sonnet-4-20250514");

    let client = shared_http_client()?;
    let payload = serde_json::json!({
        "model": model,
        "max_tokens": 4096,
        "system": system_prompt,
        "messages": [
            { "role": "user", "content": user_prompt }
        ]
    });

    let resp = client
        .post("https://api.anthropic.com/v1/messages")
        .timeout(Duration::from_secs(timeout_secs.clamp(5, 600)))
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("Anthropic API request failed: {e}"))?;

    let status = resp.status();
    let text = read_response_text_bounded(resp, MAX_RUNNER_OUTPUT_BYTES, "Anthropic API").await?;
    if !status.is_success() {
        return Err(format!("Anthropic API HTTP {status}: {}", snippet(&text)));
    }

    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("invalid Anthropic JSON: {e}"))?;
    let content = json
        .get("content")
        .and_then(|v| v.as_array())
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();

    if content.trim().is_empty() {
        return Err("Anthropic API returned empty content".to_string());
    }
    Ok(content)
}

async fn run_openai_api(
    runner: &RunnerSpec,
    system_prompt: &str,
    user_prompt: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    let api_key = std::env::var("OPENAI_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "OPENAI_API_KEY is not set".to_string())?;
    let model = runner.model.as_deref().unwrap_or("gpt-4.1");

    post_openai_chat(
        "https://api.openai.com/v1/chat/completions",
        Some(&api_key),
        model,
        system_prompt,
        user_prompt,
        timeout_secs,
        "OpenAI API",
    )
    .await
}

async fn run_openai_compat_api(
    runner: &RunnerSpec,
    system_prompt: &str,
    user_prompt: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    let base_raw = std::env::var("PRUENZLI_COMPAT_BASE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "PRUENZLI_COMPAT_BASE_URL is not set".to_string())?;
    let base = validate_compat_base_url(&base_raw)?;
    let api_key = std::env::var("PRUENZLI_COMPAT_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env_model = std::env::var("PRUENZLI_COMPAT_MODEL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let model = runner
        .model
        .as_deref()
        .or(env_model.as_deref())
        .unwrap_or("default");

    let url = format!("{base}/chat/completions");
    post_openai_chat(
        &url,
        api_key.as_deref(),
        model,
        system_prompt,
        user_prompt,
        timeout_secs,
        "OpenAI-compatible API",
    )
    .await
}

async fn post_openai_chat(
    url: &str,
    api_key: Option<&str>,
    model: &str,
    system_prompt: &str,
    user_prompt: &str,
    timeout_secs: u64,
    label: &str,
) -> Result<String, String> {
    let client = shared_http_client()?;
    let payload = serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_prompt }
        ]
    });

    let mut req = client
        .post(url)
        .timeout(Duration::from_secs(timeout_secs.clamp(5, 600)))
        .json(&payload);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| format!("{label} request failed: {e}"))?;
    let status = resp.status();
    let text = read_response_text_bounded(resp, MAX_RUNNER_OUTPUT_BYTES, label).await?;
    if !status.is_success() {
        return Err(format!("{label} HTTP {status}: {}", snippet(&text)));
    }

    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("invalid {label} JSON: {e}"))?;
    let content = json
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if content.trim().is_empty() {
        return Err(format!("{label} returned empty message content"));
    }
    Ok(content)
}

async fn run_gemini_api(
    runner: &RunnerSpec,
    system_prompt: &str,
    user_prompt: &str,
    timeout_secs: u64,
) -> Result<String, String> {
    let api_key = std::env::var("GEMINI_API_KEY")
        .or_else(|_| std::env::var("GOOGLE_API_KEY"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "GEMINI_API_KEY (or GOOGLE_API_KEY) is not set".to_string())?;
    let model = runner.model.as_deref().unwrap_or("gemini-2.5-pro");
    validate_model_name(model)?;
    if model.contains('/') || model.contains(':') || model.contains('@') {
        return Err(format!(
            "invalid Gemini model identifier '{model}' (cannot contain '/', ':', or '@')"
        ));
    }

    let url =
        format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent");
    let client = shared_http_client()?;
    let payload = serde_json::json!({
        "systemInstruction": {
            "parts": [{ "text": system_prompt }]
        },
        "contents": [{
            "role": "user",
            "parts": [{ "text": user_prompt }]
        }]
    });

    let resp = client
        .post(&url)
        .timeout(Duration::from_secs(timeout_secs.clamp(5, 600)))
        .header("x-goog-api-key", api_key)
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("Gemini API request failed: {e}"))?;

    let status = resp.status();
    let text = read_response_text_bounded(resp, MAX_RUNNER_OUTPUT_BYTES, "Gemini API").await?;
    if !status.is_success() {
        return Err(format!("Gemini API HTTP {status}: {}", snippet(&text)));
    }

    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("invalid Gemini JSON: {e}"))?;
    let content = json
        .pointer("/candidates/0/content/parts")
        .and_then(|v| v.as_array())
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();

    if content.trim().is_empty() {
        return Err("Gemini API returned empty candidate text".to_string());
    }
    Ok(content)
}

fn snippet(raw: &str) -> String {
    let (head, _) = pruenzli_core::diff::truncate_utf8(raw.trim(), 300);
    head.replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_compat_base_url_enforces_https_or_loopback_without_query_or_creds() {
        assert!(validate_compat_base_url("https://api.example.com/v1").is_ok());
        assert!(validate_compat_base_url("http://127.0.0.1:11434/v1").is_ok());
        assert!(validate_compat_base_url("http://localhost:8000/v1").is_ok());
        assert!(validate_compat_base_url("http://192.168.1.50:8000/v1").is_err());
        assert!(validate_compat_base_url("https://user:pass@api.example.com/v1").is_err());
        assert!(validate_compat_base_url("https://api.example.com/v1?x=1").is_err());
        assert!(validate_compat_base_url("https://api.example.com/v1#frag").is_err());
    }

    #[tokio::test]
    async fn custom_runner_refuses_without_explicit_opt_in() {
        let runner = RunnerSpec::custom("local".into(), None);
        let err = execute_prompt(&runner, "sys", "user", Path::new("."), &[], false, true, 10)
            .await
            .unwrap_err();
        assert!(err.contains("--allow-custom-runners"));
    }

    #[test]
    fn format_cli_failure_falls_back_to_bounded_stdout_and_redacts_across_512_boundary() {
        let out_stdout = ProcOutput {
            exit_code: 1,
            stdout: "Not logged in · Please run /login\n".into(),
            stderr: String::new(),
            stdout_truncated: false,
        };
        let msg = format_cli_failure("claude CLI", &out_stdout);
        assert!(msg.contains("exit 1"));
        assert!(msg.contains("Not logged in"));

        let prefix = "x".repeat(506);
        let boundary_stdout = format!("{prefix} sk-ant-secret1234567890abcdef tail");
        let boundary_out = ProcOutput {
            exit_code: 1,
            stdout: boundary_stdout,
            stderr: String::new(),
            stdout_truncated: false,
        };
        let boundary_msg = format_cli_failure("claude CLI", &boundary_out);
        assert!(!boundary_msg.contains("sk-ant"));
        assert!(!boundary_msg.contains("secret1234"));
        assert!(boundary_msg.ends_with("..."));

        let out_stderr = ProcOutput {
            exit_code: 2,
            stdout: "ignored stdout".into(),
            stderr: "bad flag".into(),
            stdout_truncated: false,
        };
        let msg2 = format_cli_failure("claude CLI", &out_stderr);
        assert!(msg2.contains("bad flag"));
        assert!(!msg2.contains("ignored stdout"));

        let out_empty = ProcOutput {
            exit_code: 1,
            stdout: "  ".into(),
            stderr: "  ".into(),
            stdout_truncated: false,
        };
        assert!(format_cli_failure("claude CLI", &out_empty).contains("no output"));
    }
}
