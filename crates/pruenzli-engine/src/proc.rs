//! Safe argv-only subprocess execution (`INV-06`, zero shell), bounded pipe capture, timeout
//! process-tree termination, and secret redaction.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Maximum stderr bytes captured per subprocess invocation.
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Captured result of a single argv-only subprocess invocation.
#[derive(Debug, Clone)]
pub struct ProcOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
}

/// Options controlling argv-only subprocess execution.
#[derive(Debug, Clone)]
pub struct ProcOptions<'a> {
    pub cwd: Option<&'a Path>,
    pub stdin: Option<&'a [u8]>,
    pub timeout_secs: u64,
    pub max_stdout_bytes: usize,
    /// When `true`, retain the first `max_stdout_bytes` (valid UTF-8) and drain the rest;
    /// when `false`, return an error if stdout exceeds `max_stdout_bytes`.
    pub keep_prefix_on_overflow: bool,
}

impl Default for ProcOptions<'_> {
    fn default() -> Self {
        Self {
            cwd: None,
            stdin: None,
            timeout_secs: 60,
            max_stdout_bytes: 2 * 1024 * 1024,
            keep_prefix_on_overflow: false,
        }
    }
}

/// Execute `program` with explicit `args` (ZERO shell invocation) with bounded concurrent pipe
/// draining, Windows `CREATE_NO_WINDOW`, and process-tree cleanup on timeout.
pub async fn run_command_argv(
    program: &str,
    args: &[String],
    opts: ProcOptions<'_>,
) -> Result<ProcOutput, String> {
    if program.trim().is_empty() || program.contains('\0') {
        return Err("subprocess program name cannot be empty or contain NUL".to_string());
    }
    if args.iter().any(|a| a.contains('\0')) {
        return Err("subprocess arguments cannot contain NUL bytes".to_string());
    }

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(if opts.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(dir) = opts.cwd {
        cmd.current_dir(dir);
    }

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    #[cfg(unix)]
    {
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "failed to spawn '{program}': {}",
            redact_secrets(&e.to_string())
        )
    })?;

    let child_pid = child.id();

    let stdin_task = if let Some(payload) = opts.stdin {
        let owned = payload.to_vec();
        let mut stdin_pipe = child
            .stdin
            .take()
            .ok_or_else(|| format!("failed to capture stdin for '{program}'"))?;
        Some(tokio::spawn(async move {
            let _ = stdin_pipe.write_all(&owned).await;
            let _ = stdin_pipe.shutdown().await;
        }))
    } else {
        None
    };

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| format!("failed to capture stdout for '{program}'"))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| format!("failed to capture stderr for '{program}'"))?;

    let max_out = opts.max_stdout_bytes;
    let keep_prefix = opts.keep_prefix_on_overflow;
    let stdout_task = tokio::spawn(read_bounded(stdout_pipe, max_out, keep_prefix));
    let stderr_task = tokio::spawn(read_bounded(stderr_pipe, MAX_STDERR_BYTES, true));

    let timeout_dur = Duration::from_secs(opts.timeout_secs.clamp(1, 3600));
    let status = match tokio::time::timeout(timeout_dur, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            terminate_process_tree(child_pid, &mut child).await;
            return Err(format!(
                "failed waiting for '{program}': {}",
                redact_secrets(&err.to_string())
            ));
        }
        Err(_) => {
            terminate_process_tree(child_pid, &mut child).await;
            if let Some(t) = stdin_task {
                t.abort();
            }
            stdout_task.abort();
            stderr_task.abort();
            return Err(format!(
                "command '{program}' timed out after {}s",
                timeout_dur.as_secs()
            ));
        }
    };

    if let Some(t) = stdin_task {
        let _ = t.await;
    }

    let (stdout_bytes, stdout_truncated) = stdout_task
        .await
        .map_err(|e| format!("stdout reader task failed: {e}"))??;
    let (stderr_bytes, _) = stderr_task
        .await
        .map_err(|e| format!("stderr reader task failed: {e}"))??;

    if stdout_truncated && !keep_prefix {
        return Err(format!(
            "command '{program}' stdout exceeded {} byte limit",
            opts.max_stdout_bytes
        ));
    }

    Ok(ProcOutput {
        exit_code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        stdout_truncated,
    })
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    keep_prefix: bool,
) -> Result<(Vec<u8>, bool), String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;

    loop {
        let n = reader
            .read(&mut chunk)
            .await
            .map_err(|e| format!("pipe read error: {e}"))?;
        if n == 0 {
            break;
        }
        if buf.len() < limit {
            let take = (limit - buf.len()).min(n);
            buf.extend_from_slice(&chunk[..take]);
            if take < n {
                truncated = true;
                if !keep_prefix {
                    // Drain remaining bytes briefly to avoid broken-pipe noise, or stop quickly.
                    break;
                }
            }
        } else {
            truncated = true;
            if !keep_prefix {
                break;
            }
        }
    }

    Ok((buf, truncated))
}

async fn terminate_process_tree(pid: Option<u32>, child: &mut tokio::process::Child) {
    if let Some(pid) = pid {
        #[cfg(unix)]
        {
            let pgid = format!("-{pid}");
            let _ = Command::new("kill")
                .args(["-TERM", "--", &pgid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = Command::new("kill")
                .args(["-KILL", "--", &pgid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        #[cfg(windows)]
        {
            let mut killer = Command::new("taskkill");
            killer
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            let _ = killer.status().await;
        }
    }
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

/// Check whether an executable name exists on `PATH` (read-only metadata check, never spawns).
pub fn executable_on_path(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path_obj = Path::new(trimmed);
    if path_obj.is_absolute() {
        return path_obj.is_file();
    }
    let Some(path_env) = std::env::var_os("PATH") else {
        return false;
    };

    #[cfg(windows)]
    let exts: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_string())
        .split(';')
        .filter(|e| !e.is_empty())
        .map(|e| e.to_ascii_lowercase())
        .collect();

    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(trimmed);
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            let lower = trimmed.to_ascii_lowercase();
            if !exts.iter().any(|ext| lower.ends_with(ext)) {
                for ext in &exts {
                    let with_ext = dir.join(format!("{trimmed}{ext}"));
                    if with_ext.is_file() {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Redact known API key / token env values and bearer/sk- patterns from errors and logs (`INV-06`).
pub fn redact_secrets(input: &str) -> String {
    let mut out = input.to_string();
    const SECRET_ENVS: &[&str] = &[
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "PRUENZLI_COMPAT_API_KEY",
        "GH_TOKEN",
        "GITHUB_TOKEN",
    ];

    for key in SECRET_ENVS {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if trimmed.len() >= 8 {
                out = out.replace(trimmed, "[REDACTED]");
            }
        }
    }

    // Mask inline `Bearer <token>` or `sk-<token>` / `AIza<token>` sequences defensively.
    redact_prefix_token(&mut out, "Bearer ");
    redact_prefix_token(&mut out, "sk-");
    redact_prefix_token(&mut out, "AIza");
    redact_prefix_token(&mut out, "ghp_");
    redact_prefix_token(&mut out, "github_pat_");

    out
}

fn redact_prefix_token(text: &mut String, prefix: &str) {
    let mut search_from = 0usize;
    while let Some(rel) = text[search_from..].find(prefix) {
        let start = search_from + rel;
        let tok_start = start + prefix.len();
        let tok_len = text[tok_start..]
            .bytes()
            .take_while(|&b| {
                b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
            })
            .count();
        if tok_len >= 12 {
            let replacement = if prefix.ends_with(' ') {
                format!("{prefix}[REDACTED]")
            } else {
                "[REDACTED]".to_string()
            };
            text.replace_range(start..tok_start + tok_len, &replacement);
            search_from = start + replacement.len();
        } else {
            search_from = tok_start;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secrets_scrubs_bearer_and_api_key_prefixes() {
        let raw = "HTTP 401 Authorization: Bearer sk-ant-api03-1234567890abcdef and AIzaSyD1234567890abcd";
        let clean = redact_secrets(raw);
        assert!(!clean.contains("1234567890"));
        assert!(clean.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn run_command_argv_rejects_nul_bytes() {
        let res = run_command_argv("git", &["--version\0".into()], ProcOptions::default()).await;
        assert!(res.is_err());
    }
}
