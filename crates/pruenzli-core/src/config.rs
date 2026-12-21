//! Zero-dependency `.pruenzli.yml` parser, polynomial glob matcher, custom read-only CLI runners,
//! and per-facet model routing (`REQ-RUN-01`, `REQ-RUN-03`).

use crate::review::{ExecutionSlot, Facet, QualityBar, RunnerKind, RunnerSpec};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// How a custom read-only CLI runner receives its prompt (always argv-only, zero shell).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PromptMode {
    /// Pipe the combined prompt to the child process's `stdin`.
    #[default]
    Stdin,
    /// Substitute `{prompt}` (and optional `{model}`) inside configured argv elements.
    ArgPlaceholder,
}

/// User-defined read-only CLI runner template from `.pruenzli.yml` (`REQ-RUN-01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomRunnerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub prompt_mode: PromptMode,
    pub model: Option<String>,
    pub timeout_secs: Option<u64>,
}

/// Validate a model identifier against CLI option injection and URL path/query traversal.
pub fn validate_model_name(model: &str) -> Result<(), String> {
    if model.is_empty() || model.len() > 128 {
        return Err(format!(
            "invalid model name '{model}' (must be 1..=128 bytes)"
        ));
    }
    if model.starts_with('-') || model.starts_with('.') || model.contains("..") {
        return Err(format!(
            "invalid model name '{model}' (cannot start with '-' or '.' or contain '..')"
        ));
    }
    if !model
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | ':' | '@' | '-'))
    {
        return Err(format!(
            "invalid model name '{model}' (only [A-Za-z0-9._/:@-] allowed)"
        ));
    }
    Ok(())
}

impl CustomRunnerConfig {
    /// Validate that a custom runner definition is safe and well-formed (`INV-06`, zero shell).
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty()
            || self.name != self.name.trim()
            || self.name.chars().any(char::is_control)
        {
            return Err(
                "custom runner name cannot be empty, untrimmed, or contain control characters"
                    .to_string(),
            );
        }
        let name = self.name.as_str();
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!(
                "custom runner name '{name}' may only contain ASCII letters, digits, '-' and '_'"
            ));
        }
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "claude"
                | "claude-code"
                | "codex"
                | "gemini-cli"
                | "geminicli"
                | "anthropic"
                | "openai"
                | "gemini"
                | "gemini-api"
                | "openai-compat"
                | "compat"
                | "custom"
                | "custom-cli"
        ) {
            return Err(format!(
                "custom runner name '{name}' collides with a built-in runner or reserved alias"
            ));
        }

        if self.command.is_empty()
            || self.command != self.command.trim()
            || self.command.chars().any(char::is_control)
        {
            return Err(format!(
                "custom runner '{name}' has an empty, untrimmed, or control-character command"
            ));
        }
        let cmd = self.command.as_str();
        if cmd.starts_with('-') {
            return Err(format!(
                "custom runner '{name}' command cannot start with '-'"
            ));
        }
        if cmd.split(['/', '\\']).any(|seg| seg == "..") {
            return Err(format!(
                "custom runner '{name}' command cannot contain '..' traversal segments"
            ));
        }
        let has_sep = cmd.contains('/') || cmd.contains('\\');
        if has_sep && !is_absolute_executable_path(cmd) {
            return Err(format!(
                "custom runner '{name}' command must be a bare executable name or an absolute path (relative paths are disallowed)"
            ));
        }

        let basename_lower = cmd
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(cmd)
            .to_ascii_lowercase();
        let blocked_script_ext = [
            ".bat", ".cmd", ".ps1", ".vbs", ".vbe", ".js", ".jse", ".wsf", ".wsh", ".hta", ".com",
            ".pif",
        ];
        if blocked_script_ext
            .iter()
            .any(|ext| basename_lower.ends_with(ext))
        {
            return Err(format!(
                "custom runner '{name}' cannot invoke script/batch executable '{basename_lower}'"
            ));
        }
        let stem = basename_lower
            .strip_suffix(".exe")
            .unwrap_or(basename_lower.as_str());
        if matches!(
            stem,
            "sh" | "bash"
                | "zsh"
                | "dash"
                | "ash"
                | "ksh"
                | "csh"
                | "tcsh"
                | "fish"
                | "cmd"
                | "powershell"
                | "pwsh"
                | "wsl"
                | "cscript"
                | "wscript"
                | "mshta"
        ) {
            return Err(format!(
                "custom runner '{name}' cannot invoke a shell interpreter ('{stem}')"
            ));
        }

        for arg in &self.args {
            if arg.contains('\0') {
                return Err(format!(
                    "custom runner '{name}' contains a NUL byte in args"
                ));
            }
        }
        if self.prompt_mode == PromptMode::ArgPlaceholder
            && !self.args.iter().any(|a| a.contains("{prompt}"))
        {
            return Err(format!(
                "custom runner '{name}' uses prompt_mode 'arg-placeholder' but no arg contains '{{prompt}}'"
            ));
        }
        if let Some(model) = &self.model {
            validate_model_name(model)?;
        }
        if let Some(timeout) = self.timeout_secs {
            if !(1..=3600).contains(&timeout) {
                return Err(format!(
                    "custom runner '{name}' timeout_secs must be between 1 and 3600 (got {timeout})"
                ));
            }
        }
        Ok(())
    }
}

fn is_absolute_executable_path(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Parsed `.pruenzli.yml` repository configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoConfig {
    pub bar: QualityBar,
    pub facets: Vec<Facet>,
    pub default_runners: Vec<String>,
    /// Optional per-facet model routing (`REQ-RUN-03`), e.g. `security: [claude, anthropic:claude-sonnet-4-20250514]`.
    pub facet_routes: BTreeMap<Facet, Vec<String>>,
    /// Optional user-defined custom read-only CLI runners (`REQ-RUN-01`).
    pub custom_runners: Vec<CustomRunnerConfig>,
    pub ignore: Vec<String>,
    pub focus: Vec<String>,
    pub hints: Vec<String>,
    pub published: bool,
    #[serde(default)]
    pub published_paths: Vec<String>,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            bar: QualityBar::Standard,
            facets: Facet::default_facets(),
            default_runners: Vec::new(),
            facet_routes: BTreeMap::new(),
            custom_runners: Vec::new(),
            ignore: Vec::new(),
            focus: Vec::new(),
            hints: Vec::new(),
            published: false,
            published_paths: Vec::new(),
        }
    }
}

/// Parse `.pruenzli.yml` without external YAML crates.
pub fn parse_repo_config(raw: &str) -> Result<RepoConfig, String> {
    let mut cfg = RepoConfig::default();
    let mut active_section: Option<String> = None;
    let mut active_route_facet: Option<Facet> = None;
    let mut custom_list_mode = false;
    let mut current_custom: Option<CustomRunnerConfig> = None;
    let mut custom_item_indent: usize = 0;
    let mut custom_args_list_mode = false;

    let flush_custom = |cfg: &mut RepoConfig,
                        current_custom: &mut Option<CustomRunnerConfig>|
     -> Result<(), String> {
        if let Some(c) = current_custom.take() {
            c.validate()?;
            if cfg
                .custom_runners
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(&c.name))
            {
                return Err(format!(
                    "duplicate custom runner name '{}' in .pruenzli.yml",
                    c.name
                ));
            }
            cfg.custom_runners.push(c);
        }
        Ok(())
    };

    for (line_idx, raw_line) in raw.lines().enumerate() {
        let line_no = line_idx + 1;
        let line = strip_yaml_comment(raw_line.strip_suffix('\r').unwrap_or(raw_line));
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with('\t') {
            return Err(format!(
                ".pruenzli.yml:{line_no}: tab indentation is not supported; use spaces"
            ));
        }

        let indent = line.len() - line.trim_start_matches(' ').len();
        let trimmed = line.trim();

        if indent == 0 {
            flush_custom(&mut cfg, &mut current_custom)?;
            active_route_facet = None;
            custom_list_mode = false;
            custom_args_list_mode = false;

            let Some((key_raw, val_raw)) = trimmed.split_once(':') else {
                return Err(format!(".pruenzli.yml:{line_no}: expected 'key: value'"));
            };
            let key = key_raw.trim();
            let val = val_raw.trim();

            match key {
                "bar" => {
                    cfg.bar = QualityBar::parse(unquote(val))
                        .map_err(|e| format!(".pruenzli.yml:{line_no}: {e}"))?;
                    active_section = None;
                }
                "published" => {
                    cfg.published_paths.clear();
                    if val.is_empty() {
                        cfg.published = false;
                        active_section = Some("published".to_string());
                    } else if let Some(b) = parse_bool(unquote(val)) {
                        cfg.published = b;
                        active_section = None;
                    } else if val.starts_with('[') && val.ends_with(']') {
                        cfg.published_paths = parse_inline_list(val)
                            .into_iter()
                            .filter(|s| !s.trim().is_empty())
                            .collect();
                        cfg.published = !cfg.published_paths.is_empty();
                        active_section = None;
                    } else {
                        return Err(format!(
                            ".pruenzli.yml:{line_no}: invalid published value '{val}' (expected bool or [glob, ...])"
                        ));
                    }
                }
                "facets" => {
                    if val.is_empty() {
                        cfg.facets.clear();
                        active_section = Some("facets".to_string());
                    } else {
                        cfg.facets = parse_inline_list(val)
                            .into_iter()
                            .map(|s| {
                                Facet::parse(&s)
                                    .map_err(|e| format!(".pruenzli.yml:{line_no}: {e}"))
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        active_section = None;
                    }
                }
                "runners" | "default_runners" => {
                    if val.is_empty() {
                        cfg.default_runners.clear();
                        active_section = Some("runners".to_string());
                    } else {
                        cfg.default_runners = parse_inline_list(val);
                        active_section = None;
                    }
                }
                "ignore" | "focus" | "hints" => {
                    let target = match key {
                        "ignore" => &mut cfg.ignore,
                        "focus" => &mut cfg.focus,
                        _ => &mut cfg.hints,
                    };
                    if val.is_empty() {
                        active_section = Some(key.to_string());
                    } else {
                        *target = parse_inline_list(val);
                        active_section = None;
                    }
                }
                "facet_routes" => {
                    active_section = Some("facet_routes".to_string());
                }
                "custom_runners" => {
                    active_section = Some("custom_runners".to_string());
                    custom_list_mode = true;
                }
                _ => {
                    active_section = Some("_ignored".to_string());
                }
            }
            continue;
        }

        match active_section.as_deref() {
            Some("facets") => {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    let facet = Facet::parse(unquote(item))
                        .map_err(|e| format!(".pruenzli.yml:{line_no}: {e}"))?;
                    if !cfg.facets.contains(&facet) {
                        cfg.facets.push(facet);
                    }
                }
            }
            Some("runners") => {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    let cleaned = unquote(item).trim().to_string();
                    if !cleaned.is_empty() {
                        cfg.default_runners.push(cleaned);
                    }
                }
            }
            Some("ignore") => {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    cfg.ignore.push(unquote(item).to_string());
                }
            }
            Some("focus") => {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    cfg.focus.push(unquote(item).to_string());
                }
            }
            Some("hints") => {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    cfg.hints.push(unquote(item).to_string());
                }
            }
            Some("published") => {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    let s = unquote(item).to_string();
                    if !s.is_empty() {
                        cfg.published_paths.push(s);
                        cfg.published = true;
                    }
                }
            }
            Some("facet_routes") => {
                if let Some(item) = trimmed.strip_prefix("- ") {
                    let facet = active_route_facet.ok_or_else(|| {
                        format!(
                            ".pruenzli.yml:{line_no}: list item under facet_routes without facet key"
                        )
                    })?;
                    let runner = unquote(item).trim().to_string();
                    if !runner.is_empty() {
                        cfg.facet_routes.entry(facet).or_default().push(runner);
                    }
                } else if let Some((fkey, fval)) = trimmed.split_once(':') {
                    let facet = Facet::parse(unquote(fkey))
                        .map_err(|e| format!(".pruenzli.yml:{line_no}: {e}"))?;
                    let v = fval.trim();
                    if v.is_empty() {
                        cfg.facet_routes.entry(facet).or_default();
                        active_route_facet = Some(facet);
                    } else {
                        let list = parse_inline_list(v);
                        cfg.facet_routes.insert(facet, list);
                        active_route_facet = None;
                    }
                }
            }
            Some("custom_runners") if custom_list_mode => {
                if let Some(after_dash) = trimmed.strip_prefix("- ") {
                    if custom_args_list_mode && indent > custom_item_indent {
                        if let Some(c) = current_custom.as_mut() {
                            c.args.push(unquote(after_dash).to_string());
                        }
                        continue;
                    }
                    flush_custom(&mut cfg, &mut current_custom)?;
                    custom_item_indent = indent;
                    custom_args_list_mode = false;
                    let mut entry = CustomRunnerConfig {
                        name: String::new(),
                        command: String::new(),
                        args: Vec::new(),
                        prompt_mode: PromptMode::Stdin,
                        model: None,
                        timeout_secs: None,
                    };
                    if let Some((k, v)) = after_dash.split_once(':') {
                        apply_custom_field(
                            &mut entry,
                            k.trim(),
                            v.trim(),
                            line_no,
                            &mut custom_args_list_mode,
                        )?;
                    }
                    current_custom = Some(entry);
                } else if let Some((k, v)) = trimmed.split_once(':') {
                    custom_args_list_mode = false;
                    let entry = current_custom.as_mut().ok_or_else(|| {
                        format!(".pruenzli.yml:{line_no}: custom_runners field outside list item")
                    })?;
                    apply_custom_field(
                        entry,
                        k.trim(),
                        v.trim(),
                        line_no,
                        &mut custom_args_list_mode,
                    )?;
                }
            }
            _ => {}
        }
    }

    flush_custom(&mut cfg, &mut current_custom)?;

    if cfg.facets.is_empty() {
        cfg.facets = Facet::default_facets();
    }
    Ok(cfg)
}

fn apply_custom_field(
    entry: &mut CustomRunnerConfig,
    key: &str,
    val: &str,
    line_no: usize,
    args_list_mode: &mut bool,
) -> Result<(), String> {
    match key {
        "name" => entry.name = unquote(val).trim().to_string(),
        "command" => entry.command = unquote(val).trim().to_string(),
        "args" => {
            if val.is_empty() {
                *args_list_mode = true;
            } else {
                entry.args = parse_inline_list(val);
            }
        }
        "prompt_mode" => {
            entry.prompt_mode = match unquote(val).trim().to_ascii_lowercase().as_str() {
                "stdin" => PromptMode::Stdin,
                "arg-placeholder" | "arg" => PromptMode::ArgPlaceholder,
                other => {
                    return Err(format!(
                        ".pruenzli.yml:{line_no}: unknown prompt_mode '{other}' (expected stdin or arg-placeholder)"
                    ));
                }
            };
        }
        "model" => {
            let m = unquote(val).trim().to_string();
            entry.model = if m.is_empty() { None } else { Some(m) };
        }
        "timeout_secs" => {
            let secs = unquote(val)
                .trim()
                .parse::<u64>()
                .map_err(|_| format!(".pruenzli.yml:{line_no}: invalid timeout_secs '{val}'"))?;
            entry.timeout_secs = Some(secs);
        }
        other => {
            return Err(format!(
                ".pruenzli.yml:{line_no}: unknown custom_runners field '{other}'"
            ));
        }
    }
    Ok(())
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_double {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '#' && !in_single && !in_double {
            let preceded_by_space = idx == 0
                || line[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            if preceded_by_space {
                return &line[..idx];
            }
        }
    }
    line
}

fn unquote(raw: &str) -> &str {
    let t = raw.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Some(true),
        "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_inline_list(val: &str) -> Vec<String> {
    let trimmed = val.trim();
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let mut items = Vec::new();
        let mut current = String::new();
        let mut was_quoted = false;
        let mut in_single = false;
        let mut in_double = false;
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                current.push(ch);
                escaped = false;
            } else if ch == '\\' && in_double {
                escaped = true;
            } else if ch == '\'' && !in_double {
                if !in_single && !was_quoted {
                    current.clear();
                }
                in_single = !in_single;
                was_quoted = true;
            } else if ch == '"' && !in_single {
                if !in_double && !was_quoted {
                    current.clear();
                }
                in_double = !in_double;
                was_quoted = true;
            } else if ch == ',' && !in_single && !in_double {
                if was_quoted {
                    items.push(std::mem::take(&mut current));
                } else {
                    let s = current.trim().to_string();
                    if !s.is_empty() {
                        items.push(s);
                    }
                    current.clear();
                }
                was_quoted = false;
            } else if in_single || in_double || !was_quoted {
                current.push(ch);
            }
        }
        if was_quoted {
            items.push(current);
        } else {
            let s = current.trim().to_string();
            if !s.is_empty() {
                items.push(s);
            }
        }
        items
    } else {
        let single = unquote(trimmed).to_string();
        if single.is_empty() {
            Vec::new()
        } else {
            vec![single]
        }
    }
}

/// Parse a runner specification string such as `"claude"`, `"anthropic:claude-sonnet-4-20250514"`,
/// `"openai:gpt-4.1"`, `"gemini:gemini-2.5-pro"`, `"openai-compat:qwen2.5"`, or `"custom:<name>"`.
pub fn parse_runner_spec(
    raw: &str,
    custom_runners: &[CustomRunnerConfig],
) -> Result<RunnerSpec, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("runner specification cannot be empty".to_string());
    }

    if let Some(rest) = trimmed.strip_prefix("custom:") {
        let (name, model) = match rest.split_once(':') {
            Some((n, m)) => {
                let m = m.trim();
                let opt = if m.is_empty() {
                    None
                } else {
                    validate_model_name(m)?;
                    Some(m.to_string())
                };
                (n.trim(), opt)
            }
            None => (rest.trim(), None),
        };
        let cfg = custom_runners.iter().find(|c| c.name == name).ok_or_else(|| {
            format!("unknown custom runner '{name}' (define it under custom_runners in .pruenzli.yml)")
        })?;
        return Ok(RunnerSpec::custom(
            cfg.name.clone(),
            model.or_else(|| cfg.model.clone()),
        ));
    }

    let (head, model) = match trimmed.split_once(':') {
        Some((h, m)) => {
            let m = m.trim();
            let opt = if m.is_empty() {
                None
            } else {
                validate_model_name(m)?;
                Some(m.to_string())
            };
            (h.trim(), opt)
        }
        None => (trimmed, None),
    };

    let kind = match head.to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Some(RunnerKind::Claude),
        "codex" => Some(RunnerKind::Codex),
        "gemini-cli" | "geminicli" => Some(RunnerKind::GeminiCli),
        "anthropic" => Some(RunnerKind::Anthropic),
        "openai" => Some(RunnerKind::OpenAi),
        "gemini" | "gemini-api" => Some(RunnerKind::Gemini),
        "openai-compat" | "compat" => Some(RunnerKind::OpenAiCompat),
        _ => None,
    };

    if let Some(k) = kind {
        return Ok(RunnerSpec::built_in(k, model));
    }

    if let Some(cfg) = custom_runners.iter().find(|c| c.name == head) {
        return Ok(RunnerSpec::custom(
            cfg.name.clone(),
            model.or_else(|| cfg.model.clone()),
        ));
    }

    Err(format!(
        "unknown runner '{trimmed}' (supported: claude, codex, gemini-cli, anthropic[:model], openai[:model], gemini[:model], openai-compat[:model], or custom:<name>)"
    ))
}

/// Parse a CLI per-facet routing override such as `"security=claude+anthropic:claude-sonnet-4-20250514"`.
pub fn parse_route_override(raw: &str) -> Result<(Facet, Vec<String>), String> {
    let Some((facet_raw, runners_raw)) = raw.split_once('=') else {
        return Err(format!(
            "invalid route override '{raw}' (expected format: <facet>=<runner>[+<runner>...])"
        ));
    };
    let facet = Facet::parse(facet_raw)?;
    let runners: Vec<String> = runners_raw
        .split(['+', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if runners.is_empty() {
        return Err(format!(
            "route override for '{facet}' must specify at least one runner"
        ));
    }
    Ok((facet, runners))
}

/// Resolve the deterministic execution plan of `(facet, runner)` slots (`REQ-RUN-03`).
/// Precedence per facet: `cli_routes` > `config_routes` > `default_runners`.
pub fn resolve_execution_plan(
    facets: &[Facet],
    default_runners: &[RunnerSpec],
    config_routes: &BTreeMap<Facet, Vec<String>>,
    cli_routes: &BTreeMap<Facet, Vec<String>>,
    custom_runners: &[CustomRunnerConfig],
) -> Result<Vec<ExecutionSlot>, String> {
    let mut plan = Vec::new();
    let mut seen: BTreeSet<(Facet, String)> = BTreeSet::new();

    for &facet in facets {
        let runners_for_facet: Vec<RunnerSpec> =
            if let Some(cli_list) = cli_routes.get(&facet).filter(|l| !l.is_empty()) {
                cli_list
                    .iter()
                    .map(|r| parse_runner_spec(r, custom_runners))
                    .collect::<Result<Vec<_>, _>>()?
            } else if let Some(cfg_list) = config_routes.get(&facet).filter(|l| !l.is_empty()) {
                cfg_list
                    .iter()
                    .map(|r| parse_runner_spec(r, custom_runners))
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                default_runners.to_vec()
            };

        for runner in runners_for_facet {
            if seen.insert((facet, runner.id.clone())) {
                plan.push(ExecutionSlot { facet, runner });
            }
        }
    }

    Ok(plan)
}

/// Iterative polynomial-time glob matcher supporting `*`, `**`, and `?` (zero regex/ReDoS).
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let norm_pat = pattern.trim().replace('\\', "/");
    let norm_path = path.trim().replace('\\', "/");
    let pat_segs: Vec<&str> = norm_pat.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = norm_path.split('/').filter(|s| !s.is_empty()).collect();

    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star_pi, mut star_si): (Option<usize>, usize) = (None, 0);

    while si < path_segs.len() {
        if pi < pat_segs.len() && pat_segs[pi] == "**" {
            star_pi = Some(pi);
            star_si = si;
            pi += 1;
        } else if pi < pat_segs.len() && segment_match(pat_segs[pi], path_segs[si]) {
            pi += 1;
            si += 1;
        } else if let Some(sp) = star_pi {
            star_si += 1;
            si = star_si;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < pat_segs.len() && pat_segs[pi] == "**" {
        pi += 1;
    }
    pi == pat_segs.len()
}

fn segment_match(pat: &str, seg: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let s: Vec<char> = seg.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star_pi, mut star_si): (Option<usize>, usize) = (None, 0);

    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_si = si;
            pi += 1;
        } else if let Some(sp) = star_pi {
            star_si += 1;
            si = star_si;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_with_facet_routes_and_custom_runners() {
        let yaml = r#"
bar: strict
published: true
facets:
  - security
  - sloppiness
  - performance
runners: [claude]
facet_routes:
  security: [claude, anthropic:claude-sonnet-4-20250514]
  sloppiness: [custom:local-fast]
custom_runners:
  - name: local-fast
    command: my-reviewer
    args: ["--read-only", "--prompt", "{prompt}"]
    prompt_mode: arg-placeholder
    model: fast-7b
    timeout_secs: 45
ignore:
  - "Cargo.lock"
  - "target/**"
focus:
  - "crates/pruenzli-core/**"
hints:
  - "Verify INV-02 purity"
"#;
        let cfg = parse_repo_config(yaml).expect("valid config");
        assert_eq!(cfg.bar, QualityBar::Strict);
        assert!(cfg.published);
        assert_eq!(cfg.facets.len(), 3);
        assert_eq!(cfg.facet_routes[&Facet::Security].len(), 2);
        assert_eq!(cfg.custom_runners.len(), 1);
        assert_eq!(cfg.custom_runners[0].name, "local-fast");
        assert_eq!(
            cfg.custom_runners[0].prompt_mode,
            PromptMode::ArgPlaceholder
        );
        assert_eq!(cfg.custom_runners[0].timeout_secs, Some(45));

        let defaults = vec![parse_runner_spec("claude", &cfg.custom_runners).unwrap()];
        let mut cli_routes = BTreeMap::new();
        cli_routes.insert(Facet::Performance, vec!["codex".to_string()]);

        let plan = resolve_execution_plan(
            &cfg.facets,
            &defaults,
            &cfg.facet_routes,
            &cli_routes,
            &cfg.custom_runners,
        )
        .expect("plan");

        assert_eq!(plan.len(), 4);
        assert_eq!(plan[0].facet, Facet::Security);
        assert_eq!(plan[0].runner.id, "claude");
        assert_eq!(plan[1].facet, Facet::Security);
        assert_eq!(plan[1].runner.id, "anthropic:claude-sonnet-4-20250514");
        assert_eq!(plan[2].facet, Facet::Sloppiness);
        assert_eq!(plan[2].runner.id, "custom:local-fast:fast-7b");
        assert_eq!(plan[3].facet, Facet::Performance);
        assert_eq!(plan[3].runner.id, "codex");
    }

    #[test]
    fn glob_matcher_handles_double_star_and_windows_separators() {
        assert!(glob_match(
            "crates/**/*.rs",
            "crates\\pruenzli-core\\src\\lib.rs"
        ));
        assert!(glob_match("**/Cargo.lock", "Cargo.lock"));
        assert!(glob_match("src/?.rs", "src/a.rs"));
        assert!(!glob_match("src/?.rs", "src/ab.rs"));
        assert!(!glob_match(
            "a/**/a/**/a/**/a/**/b",
            "a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/a/c"
        ));
    }

    #[test]
    fn rejects_invalid_custom_runner_without_placeholder() {
        let yaml = r#"
custom_runners:
  - name: bad-runner
    command: tool
    args: ["--flag"]
    prompt_mode: arg-placeholder
"#;
        let err = parse_repo_config(yaml).unwrap_err();
        assert!(err.contains("{prompt}"));
    }

    #[test]
    fn rejects_shells_batch_files_relative_paths_timeout_and_model_injection() {
        for cmd in [
            "sh",
            "/bin/bash",
            "cmd.exe",
            "runner.bat",
            "./local-script",
            "/usr/bin/../bin/tool",
            "-flag",
            "tool\n",
        ] {
            let c = CustomRunnerConfig {
                name: "x".into(),
                command: cmd.into(),
                args: vec![],
                prompt_mode: PromptMode::Stdin,
                model: None,
                timeout_secs: Some(30),
            };
            assert!(
                c.validate().is_err(),
                "expected rejection for command '{cmd}'"
            );
        }
        let zero_timeout = CustomRunnerConfig {
            name: "x".into(),
            command: "reviewer".into(),
            args: vec![],
            prompt_mode: PromptMode::Stdin,
            model: None,
            timeout_secs: Some(0),
        };
        assert!(zero_timeout.validate().is_err());

        assert!(parse_runner_spec("claude:--dangerously-skip-permissions", &[]).is_err());
        assert!(parse_runner_spec("gemini:../../v1beta/files?alt=media", &[]).is_err());
        assert!(parse_runner_spec("anthropic:claude-sonnet-4-20250514", &[]).is_ok());
    }

    #[test]
    fn supports_flush_yaml_args_list_cli_override_and_quoted_whitespace() {
        let yaml = "custom_runners:\r\n  - name: flush-runner\r\n    command: reviewer\r\n    args:\r\n    - \"--read-only\"\r\n    - \"{prompt}\"\r\n    prompt_mode: arg-placeholder\r\n    model: fast-1\r\nfacet_routes:\r\n  security: [claude]\r\n";
        let cfg = parse_repo_config(yaml).expect("flush yaml");
        assert_eq!(cfg.custom_runners[0].args, vec!["--read-only", "{prompt}"]);

        let trailing_colon =
            parse_runner_spec("custom:flush-runner:", &cfg.custom_runners).unwrap();
        assert_eq!(trailing_colon.model.as_deref(), Some("fast-1"));

        let (facet, runners) =
            parse_route_override("security=codex+gemini:gemini-2.5-pro").unwrap();
        assert_eq!(facet, Facet::Security);
        let mut cli_routes = BTreeMap::new();
        cli_routes.insert(facet, runners);
        let defaults = vec![parse_runner_spec("claude", &cfg.custom_runners).unwrap()];
        let plan = resolve_execution_plan(
            &[Facet::Security],
            &defaults,
            &cfg.facet_routes,
            &cli_routes,
            &cfg.custom_runners,
        )
        .unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].runner.id, "codex");
        assert_eq!(plan[1].runner.id, "gemini:gemini-2.5-pro");

        assert_eq!(parse_inline_list("[\"--sep\", \" \"]"), vec!["--sep", " "]);
    }

    #[test]
    fn parses_published_as_bool_block_list_or_inline_list_and_rejects_malformed() {
        let block = "published:\n  - \"docs/02-requirements-and-backlog.md\"\n";
        let cfg = parse_repo_config(block).expect("block published");
        assert!(cfg.published);
        assert_eq!(
            cfg.published_paths,
            vec!["docs/02-requirements-and-backlog.md".to_string()]
        );

        let inline = "published: [\"api/*.md\", \"\"]\n";
        let cfg2 = parse_repo_config(inline).expect("inline published");
        assert!(cfg2.published);
        assert_eq!(cfg2.published_paths, vec!["api/*.md".to_string()]);

        let empty_inline = "published: []\n";
        let cfg3 = parse_repo_config(empty_inline).expect("empty inline");
        assert!(!cfg3.published);
        assert!(cfg3.published_paths.is_empty());

        assert!(parse_repo_config("published: [unclosed\n").is_err());
        assert!(parse_repo_config("published: maybe\n").is_err());
    }
}
