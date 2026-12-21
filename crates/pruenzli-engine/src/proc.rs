//! Safe argv-only subprocess execution (`INV-06`, zero shell), bounded pipe capture, overall
//! deadline + process-tree termination, safe executable resolution, and secret redaction.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::oneshot;

#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Maximum stderr bytes captured per subprocess invocation.
const MAX_STDERR_BYTES: usize = 64 * 1024;
/// Post-exit grace period for inherited pipe FDs before terminating the process group.
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Blocked shell interpreter stems (shared across custom runner & editor validation).
pub(crate) const BLOCKED_SHELL_STEMS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ash",
    "ksh",
    "csh",
    "tcsh",
    "fish",
    "cmd",
    "powershell",
    "pwsh",
    "wsl",
    "cscript",
    "wscript",
    "mshta",
];

/// Blocked Windows script/batch extensions for untrusted custom CLI runners.
pub(crate) const BLOCKED_SCRIPT_EXTS: &[&str] = &[
    ".bat", ".cmd", ".ps1", ".vbs", ".vbe", ".js", ".jse", ".wsf", ".wsh", ".hta", ".com", ".pif",
];

/// Strip Windows `\\?\` / `\\?\UNC\` verbatim prefixes after canonicalization so editors,
/// subprocess CWDs, and `.cmd` shims never fail on verbatim paths.
pub fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{unc}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                let bytes = rest.as_bytes();
                if bytes.len() >= 3
                    && bytes[0].is_ascii_alphabetic()
                    && bytes[1] == b':'
                    && bytes[2] == b'\\'
                {
                    return PathBuf::from(rest);
                }
            }
        }
    }
    path.to_path_buf()
}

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
    /// When `true`, retain the valid UTF-8 prefix up to `max_stdout_bytes` and drain the rest;
    /// when `false`, immediately terminate the child and return an overflow error.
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

struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn new(handle: tokio::task::JoinHandle<T>) -> Self {
        Self(Some(handle))
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

/// Execute `program` with explicit `args` (ZERO shell invocation) with an overall deadline
/// covering spawn + wait + pipe draining, immediate overflow abort when `keep_prefix_on_overflow`
/// is `false`, Windows `CREATE_NO_WINDOW`, process-tree cleanup, and redacted stderr.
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
        cmd.current_dir(strip_windows_verbatim_prefix(dir));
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
    let timeout_dur = Duration::from_secs(opts.timeout_secs.clamp(1, 3600));
    let deadline = Instant::now() + timeout_dur;

    let mut stdin_guard = if let Some(payload) = opts.stdin {
        let owned = payload.to_vec();
        let mut stdin_pipe = child
            .stdin
            .take()
            .ok_or_else(|| format!("failed to capture stdin for '{program}'"))?;
        Some(AbortOnDrop::new(tokio::spawn(async move {
            let _ = stdin_pipe.write_all(&owned).await;
            let _ = stdin_pipe.shutdown().await;
        })))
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

    let (overflow_tx, overflow_rx) = oneshot::channel::<()>();
    let max_out = opts.max_stdout_bytes;
    let keep_prefix = opts.keep_prefix_on_overflow;

    let mut stdout_guard = AbortOnDrop::new(tokio::spawn(read_bounded(
        stdout_pipe,
        max_out,
        keep_prefix,
        if keep_prefix { None } else { Some(overflow_tx) },
    )));
    let mut stderr_guard = AbortOnDrop::new(tokio::spawn(read_bounded(
        stderr_pipe,
        MAX_STDERR_BYTES,
        true,
        None,
    )));

    let overflow_fut = async move {
        if overflow_rx.await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(overflow_fut);

    // Wait for child exit, explicit overflow signal (`Ok(())`), or overall timeout.
    let status = tokio::select! {
        res = child.wait() => match res {
            Ok(s) => s,
            Err(err) => {
                terminate_process_tree(child_pid, &mut child).await;
                return Err(format!(
                    "failed waiting for '{program}': {}",
                    redact_secrets(&err.to_string())
                ));
            }
        },
        _ = &mut overflow_fut, if !keep_prefix => {
            terminate_process_tree(child_pid, &mut child).await;
            return Err(format!(
                "command '{program}' stdout exceeded {} byte limit",
                opts.max_stdout_bytes
            ));
        },
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
            terminate_process_tree(child_pid, &mut child).await;
            return Err(format!(
                "command '{program}' timed out after {}s",
                timeout_dur.as_secs()
            ));
        }
    };

    // Drain pipes within a single shared post-exit deadline while keeping `AbortOnDrop` armed
    // so timeout or future cancellation always aborts spawned pipe tasks.
    let drain_budget = deadline
        .saturating_duration_since(Instant::now())
        .min(PIPE_DRAIN_GRACE);
    let drain_deadline = tokio::time::Instant::from_std(Instant::now() + drain_budget);

    let drain_res = tokio::time::timeout_at(drain_deadline, async {
        if let Some(guard) = stdin_guard.as_mut() {
            if let Some(handle) = guard.0.as_mut() {
                let _ = handle.await;
                guard.0 = None;
            }
        }
        let stdout_res = match stdout_guard.0.as_mut() {
            Some(handle) => {
                let r = handle.await;
                stdout_guard.0 = None;
                r
            }
            None => unreachable!(),
        };
        let stderr_res = match stderr_guard.0.as_mut() {
            Some(handle) => {
                let r = handle.await;
                stderr_guard.0 = None;
                r
            }
            None => unreachable!(),
        };
        (stdout_res, stderr_res)
    })
    .await;

    let (stdout_joined, stderr_joined) = match drain_res {
        Ok(pair) => pair,
        Err(_) => {
            terminate_process_tree(child_pid, &mut child).await;
            return Err(format!(
                "command '{program}' exited but child processes kept stdout/stderr open past {}s drain grace",
                PIPE_DRAIN_GRACE.as_secs()
            ));
        }
    };

    let (stdout_bytes, stdout_truncated) =
        stdout_joined.map_err(|e| format!("stdout reader task failed: {e}"))??;
    let (stderr_bytes, _) =
        stderr_joined.map_err(|e| format!("stderr reader task failed: {e}"))??;

    if stdout_truncated && !keep_prefix {
        return Err(format!(
            "command '{program}' stdout exceeded {} byte limit",
            opts.max_stdout_bytes
        ));
    }

    let stdout = bytes_to_utf8_trimmed(&stdout_bytes, stdout_truncated);
    let stderr = redact_secrets(&bytes_to_utf8_trimmed(&stderr_bytes, true));

    Ok(ProcOutput {
        exit_code: status.code().unwrap_or(-1),
        stdout,
        stderr,
        stdout_truncated,
    })
}

/// Convert bounded bytes to UTF-8, trimming an incomplete trailing multi-byte UTF-8 sequence
/// when truncated so we never introduce spurious trailing `U+FFFD` replacement characters.
fn bytes_to_utf8_trimmed(bytes: &[u8], truncated: bool) -> String {
    let mut slice = bytes;
    if truncated && !slice.is_empty() {
        // Walk backwards past up to 3 UTF-8 continuation bytes (`10xxxxxx`) to locate the start
        // of the final UTF-8 scalar, then drop it if incomplete.
        let mut start = slice.len() - 1;
        let min_start = slice.len().saturating_sub(4);
        while start > min_start && (slice[start] & 0xC0) == 0x80 {
            start -= 1;
        }
        if let Err(err) = std::str::from_utf8(&slice[start..]) {
            if err.error_len().is_none() {
                slice = &slice[..start];
            }
        }
    }
    String::from_utf8_lossy(slice).into_owned()
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    keep_prefix: bool,
    mut overflow_signal: Option<oneshot::Sender<()>>,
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
                    if let Some(tx) = overflow_signal.take() {
                        let _ = tx.send(());
                    }
                    break;
                }
            }
        } else {
            truncated = true;
            if !keep_prefix {
                if let Some(tx) = overflow_signal.take() {
                    let _ = tx.send(());
                }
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
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                Command::new("kill")
                    .args(["-TERM", "--", &pgid])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .status(),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                Command::new("kill")
                    .args(["-KILL", "--", &pgid])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .status(),
            )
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
                .kill_on_drop(true)
                .creation_flags(CREATE_NO_WINDOW);
            let _ = tokio::time::timeout(Duration::from_secs(3), killer.status()).await;
        }
    }
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

/// Resolve an executable on `PATH` (or absolute path) safely across Windows and Unix.
/// - On Windows: never matches extensionless POSIX shell shims; checks `.exe` (and `.cmd` ONLY
///   when `allow_cmd_shim == true`, e.g., official npm-installed `claude`/`codex`/`gemini`/`code`
///   shims — NEVER for custom runners). Never searches empty / `.` `PATH` entries.
/// - On Unix: checks regular file AND execute permission bit (`mode & 0o111 != 0`).
pub fn resolve_executable_path(name: &str, allow_cmd_shim: bool) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.ends_with('.') || trimmed.chars().any(char::is_control) {
        return None;
    }

    let path_obj = Path::new(trimmed);
    let has_sep = trimmed.contains('/') || trimmed.contains('\\');

    if path_obj.is_absolute() {
        return resolve_candidate_file(path_obj, allow_cmd_shim);
    }
    if has_sep {
        // Never resolve relative paths against PATH or cwd.
        return None;
    }

    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let dir_str = dir.to_string_lossy();
        if dir_str.trim().is_empty() || dir_str == "." {
            continue;
        }
        let candidate = dir.join(trimmed);
        if let Some(found) = resolve_candidate_file(&candidate, allow_cmd_shim) {
            return Some(found);
        }
    }
    None
}

fn resolve_candidate_file(base: &Path, allow_cmd_shim: bool) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let lower = base.to_string_lossy().to_ascii_lowercase();
        if lower.ends_with(".exe") {
            return is_runnable_file(base).then(|| base.to_path_buf());
        }
        if allow_cmd_shim && lower.ends_with(".cmd") {
            return is_runnable_file(base).then(|| base.to_path_buf());
        }
        if base.extension().is_some() {
            return None;
        }
        let exe = PathBuf::from(format!("{}.exe", base.to_string_lossy()));
        if is_runnable_file(&exe) {
            return Some(exe);
        }
        if allow_cmd_shim {
            let cmd = PathBuf::from(format!("{}.cmd", base.to_string_lossy()));
            if is_runnable_file(&cmd) {
                return Some(cmd);
            }
        }
        None
    }

    #[cfg(not(windows))]
    {
        let _ = allow_cmd_shim;
        is_runnable_file(base).then(|| base.to_path_buf())
    }
}

fn is_runnable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Strictly resolve & canonicalize a user-configured custom CLI executable (`REQ-RUN-01`),
/// blocking Windows `.bat`/`.cmd` shims, trailing dots, `cwd` resolution, and symlinks that point
/// to shells or script interpreters.
pub fn resolve_safe_custom_executable(command: &str) -> Result<PathBuf, String> {
    if command.is_empty()
        || command != command.trim()
        || command.ends_with('.')
        || command.chars().any(char::is_control)
    {
        return Err(format!("invalid custom runner command '{command}'"));
    }

    let resolved = resolve_executable_path(command, false).ok_or_else(|| {
        format!(
            "custom runner executable '{command}' not found on PATH (only native binaries/.exe are permitted; .bat/.cmd scripts and relative paths are blocked)"
        )
    })?;

    let canon = fs::canonicalize(&resolved)
        .map_err(|e| format!("failed to canonicalize custom runner '{command}': {e}"))?;
    if !is_runnable_file(&canon) {
        return Err(format!(
            "custom runner target '{}' is not an executable regular file",
            canon.display()
        ));
    }

    let stripped = strip_windows_verbatim_prefix(&canon);
    let basename_lower = stripped
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if BLOCKED_SCRIPT_EXTS
        .iter()
        .any(|ext| basename_lower.ends_with(ext))
    {
        return Err(format!(
            "custom runner '{command}' resolves to blocked script executable '{basename_lower}'"
        ));
    }
    let stem = basename_lower
        .strip_suffix(".exe")
        .unwrap_or(basename_lower.as_str());
    if BLOCKED_SHELL_STEMS.contains(&stem) {
        return Err(format!(
            "custom runner '{command}' resolves to blocked shell interpreter '{stem}'"
        ));
    }

    Ok(stripped)
}

/// Check whether an official CLI binary is discoverable on `PATH`.
pub fn executable_on_path(name: &str) -> bool {
    resolve_executable_path(name, true).is_some()
}

/// Redact known API key / token env values and inline credential patterns from errors and logs (`INV-06`).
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

    // Case-insensitive header/key patterns
    redact_prefix_case_insensitive(&mut out, "bearer ", true);
    redact_prefix_case_insensitive(&mut out, "x-api-key:", true);
    redact_prefix_case_insensitive(&mut out, "x-goog-api-key:", true);
    redact_prefix_case_insensitive(&mut out, "api_key=", true);
    redact_prefix_case_insensitive(&mut out, "key=", true);

    // Known provider & GitHub token prefixes
    for prefix in [
        "sk-",
        "AIza",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
    ] {
        redact_prefix_token(&mut out, prefix);
    }

    out
}

fn redact_prefix_case_insensitive(text: &mut String, prefix_lower: &str, keep_prefix: bool) {
    let mut search_from = 0usize;
    while search_from < text.len() {
        let lower = text[search_from..].to_ascii_lowercase();
        let Some(rel) = lower.find(prefix_lower) else {
            break;
        };
        let start = search_from + rel;
        let after_prefix = start + prefix_lower.len();
        let ws_len = text[after_prefix..]
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        let tok_start = after_prefix + ws_len;
        let tok_len = text[tok_start..]
            .bytes()
            .take_while(|&b| {
                b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
            })
            .count();
        if tok_len >= 8 {
            let replacement = if keep_prefix {
                format!("{}[REDACTED]", &text[start..tok_start])
            } else {
                "[REDACTED]".to_string()
            };
            text.replace_range(start..tok_start + tok_len, &replacement);
            search_from = start + replacement.len();
        } else {
            search_from = tok_start.max(start + 1);
        }
    }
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
            text.replace_range(start..tok_start + tok_len, "[REDACTED]");
            search_from = start + "[REDACTED]".len();
        } else {
            search_from = tok_start;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secrets_scrubs_case_insensitive_headers_and_github_tokens() {
        let raw = "HTTP 401 authorization: bearer sk-ant-api03-1234567890abcdef x-api-key: secretkey99999 gho_1234567890abcdef key=mysecretvalue123";
        let clean = redact_secrets(raw);
        assert!(!clean.contains("1234567890"));
        assert!(!clean.contains("secretkey99999"));
        assert!(!clean.contains("mysecretvalue123"));
        assert!(clean.contains("[REDACTED]"));
    }

    #[test]
    fn bytes_to_utf8_trimmed_drops_incomplete_trailing_sequence() {
        let bytes = [b'h', 0xC3];
        assert_eq!(bytes_to_utf8_trimmed(&bytes, true), "h");

        // Two 4-byte emojis cut at byte 7 (mid-second emoji) must preserve the first emoji cleanly.
        let two_emojis = "😀😀".as_bytes();
        assert_eq!(bytes_to_utf8_trimmed(&two_emojis[..7], true), "😀");
    }

    #[tokio::test]
    async fn run_command_argv_rejects_nul_bytes_and_handles_normal_eof_and_overflow() {
        let res = run_command_argv("git", &["--version\0".into()], ProcOptions::default()).await;
        assert!(res.is_err());

        // Normal EOF with `keep_prefix_on_overflow: false` must NOT misreport overflow.
        let ok = run_command_argv(
            "git",
            &["--version".into()],
            ProcOptions {
                max_stdout_bytes: 4096,
                keep_prefix_on_overflow: false,
                ..ProcOptions::default()
            },
        )
        .await
        .expect("git --version should succeed");
        assert_eq!(ok.exit_code, 0);
        assert!(ok.stdout.to_ascii_lowercase().contains("git version"));

        // Deliberate tiny limit with `keep_prefix_on_overflow: false` must return overflow error.
        let over = run_command_argv(
            "git",
            &["--version".into()],
            ProcOptions {
                max_stdout_bytes: 3,
                keep_prefix_on_overflow: false,
                ..ProcOptions::default()
            },
        )
        .await
        .unwrap_err();
        assert!(over.contains("exceeded 3 byte limit"));
    }
}
