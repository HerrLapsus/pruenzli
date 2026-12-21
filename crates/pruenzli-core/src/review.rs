//! Core domain types, deterministic finding IDs, consensus merging, and quality bar evaluation.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// The 8 specialist review facets evaluated in parallel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Facet {
    Security,
    Performance,
    Sloppiness,
    Architecture,
    Correctness,
    Contracts,
    Tests,
    Holistic,
}

impl Facet {
    /// All 8 facets in canonical display order.
    pub const ALL: [Facet; 8] = [
        Facet::Security,
        Facet::Performance,
        Facet::Sloppiness,
        Facet::Architecture,
        Facet::Correctness,
        Facet::Contracts,
        Facet::Tests,
        Facet::Holistic,
    ];

    /// Default facets enabled when `.pruenzli.yml` omits `facets:`.
    pub fn default_facets() -> Vec<Facet> {
        Self::ALL.to_vec()
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Facet::Security => "security",
            Facet::Performance => "performance",
            Facet::Sloppiness => "sloppiness",
            Facet::Architecture => "architecture",
            Facet::Correctness => "correctness",
            Facet::Contracts => "contracts",
            Facet::Tests => "tests",
            Facet::Holistic => "holistic",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Facet::Security => "Security",
            Facet::Performance => "Performance",
            Facet::Sloppiness => "Sloppiness",
            Facet::Architecture => "Architecture",
            Facet::Correctness => "Correctness",
            Facet::Contracts => "Contracts",
            Facet::Tests => "Tests",
            Facet::Holistic => "Holistic",
        }
    }

    pub fn parse(raw: &str) -> Result<Facet, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "security" | "sec" => Ok(Facet::Security),
            "performance" | "perf" => Ok(Facet::Performance),
            "sloppiness" | "slop" | "hygiene" => Ok(Facet::Sloppiness),
            "architecture" | "arch" => Ok(Facet::Architecture),
            "correctness" | "bugs" => Ok(Facet::Correctness),
            "contracts" | "api" | "compat" => Ok(Facet::Contracts),
            "tests" | "testing" => Ok(Facet::Tests),
            "holistic" | "overall" => Ok(Facet::Holistic),
            other => Err(format!(
                "unknown facet '{other}' (expected one of: security, performance, sloppiness, architecture, correctness, contracts, tests, holistic)"
            )),
        }
    }
}

impl fmt::Display for Facet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Finding severity, ordered from most severe to least severe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
    Nit,
}

impl Severity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Severity::Critical => "critical",
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
            Severity::Nit => "nit",
        }
    }

    pub const fn badge(self) -> &'static str {
        match self {
            Severity::Critical => "CRIT",
            Severity::High => "HIGH",
            Severity::Medium => "MED",
            Severity::Low => "LOW",
            Severity::Nit => "NIT",
        }
    }

    /// Numeric weight where larger means more severe (used for taking max).
    pub const fn weight(self) -> u8 {
        match self {
            Severity::Critical => 5,
            Severity::High => 4,
            Severity::Medium => 3,
            Severity::Low => 2,
            Severity::Nit => 1,
        }
    }

    pub fn max_severity(a: Severity, b: Severity) -> Severity {
        if a.weight() >= b.weight() {
            a
        } else {
            b
        }
    }

    pub fn parse_lossy(raw: &str) -> Severity {
        match raw.trim().to_ascii_lowercase().as_str() {
            "critical" | "crit" | "blocker" => Severity::Critical,
            "high" | "error" | "major" => Severity::High,
            "medium" | "med" | "warning" | "warn" | "moderate" => Severity::Medium,
            "low" | "minor" => Severity::Low,
            _ => Severity::Nit,
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Impact or likelihood estimate for risk-prioritized triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskLevel {
    High,
    Medium,
    Low,
}

impl RiskLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            RiskLevel::High => "high",
            RiskLevel::Medium => "medium",
            RiskLevel::Low => "low",
        }
    }

    pub const fn weight(self) -> u8 {
        match self {
            RiskLevel::High => 3,
            RiskLevel::Medium => 2,
            RiskLevel::Low => 1,
        }
    }

    pub fn max_level(a: RiskLevel, b: RiskLevel) -> RiskLevel {
        if a.weight() >= b.weight() {
            a
        } else {
            b
        }
    }

    pub fn parse_lossy(raw: &str) -> RiskLevel {
        match raw.trim().to_ascii_lowercase().as_str() {
            "high" | "critical" | "severe" => RiskLevel::High,
            "medium" | "med" | "moderate" => RiskLevel::Medium,
            _ => RiskLevel::Low,
        }
    }
}

impl fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Interactive triage state of a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FindingStatus {
    #[default]
    Open,
    Accepted,
    Dismissed,
    Fixed,
}

impl FindingStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            FindingStatus::Open => "open",
            FindingStatus::Accepted => "accepted",
            FindingStatus::Dismissed => "dismissed",
            FindingStatus::Fixed => "fixed",
        }
    }

    /// Whether the finding is settled (carried across review rounds and non-blocking).
    pub const fn is_settled(self) -> bool {
        matches!(self, FindingStatus::Dismissed | FindingStatus::Fixed)
    }
}

impl fmt::Display for FindingStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Official ToS-compliant runner backends (`INV-06`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunnerKind {
    Claude,
    Codex,
    GeminiCli,
    CustomCli,
    Anthropic,
    OpenAi,
    Gemini,
    OpenAiCompat,
}

impl RunnerKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            RunnerKind::Claude => "claude",
            RunnerKind::Codex => "codex",
            RunnerKind::GeminiCli => "gemini-cli",
            RunnerKind::CustomCli => "custom-cli",
            RunnerKind::Anthropic => "anthropic",
            RunnerKind::OpenAi => "openai",
            RunnerKind::Gemini => "gemini",
            RunnerKind::OpenAiCompat => "openai-compat",
        }
    }

    pub const fn is_cli(self) -> bool {
        matches!(
            self,
            RunnerKind::Claude | RunnerKind::Codex | RunnerKind::GeminiCli | RunnerKind::CustomCli
        )
    }

    pub const fn is_api(self) -> bool {
        !self.is_cli()
    }
}

impl fmt::Display for RunnerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Concrete runner invocation specification (backend + optional model override or custom runner name).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RunnerSpec {
    pub kind: RunnerKind,
    /// Stable identifier (e.g. `"claude"`, `"anthropic:claude-sonnet-4-20250514"`, `"custom:local-llm"`).
    pub id: String,
    /// Optional explicit model name.
    pub model: Option<String>,
    /// Name of the custom CLI runner entry in `.pruenzli.yml` when `kind == RunnerKind::CustomCli`.
    pub custom_name: Option<String>,
}

impl RunnerSpec {
    pub fn built_in(kind: RunnerKind, model: Option<String>) -> Self {
        let cleaned_model = model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        let id = match &cleaned_model {
            Some(m) => format!("{}:{m}", kind.as_str()),
            None => kind.as_str().to_string(),
        };
        Self {
            kind,
            id,
            model: cleaned_model,
            custom_name: None,
        }
    }

    pub fn custom(name: String, model: Option<String>) -> Self {
        let cleaned_model = model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        let id = match &cleaned_model {
            Some(m) => format!("custom:{name}:{m}"),
            None => format!("custom:{name}"),
        };
        Self {
            kind: RunnerKind::CustomCli,
            id,
            model: cleaned_model,
            custom_name: Some(name),
        }
    }

    pub fn display_model(&self) -> &str {
        self.model
            .as_deref()
            .or(self.custom_name.as_deref())
            .unwrap_or(self.kind.as_str())
    }
}

/// Provenance entry tracking which runner + facet produced or corroborated a finding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunnerSource {
    pub runner_id: String,
    pub runner_kind: RunnerKind,
    pub model: String,
    pub facet: Facet,
    pub confidence: Option<f32>,
}

/// Line classification inside an inline diff snippet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
    Meta,
}

/// A single line inside a targeted inline diff hunk snippet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetLine {
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub kind: DiffLineKind,
    pub text: String,
}

/// Targeted code hunk referenced by a finding (no full-PR file viewer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunkSnippet {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub lines: Vec<SnippetLine>,
}

/// A deduplicated, consensus-merged specialist review finding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    pub id: String,
    pub facet: Facet,
    pub severity: Severity,
    pub impact: RiskLevel,
    pub likelihood: RiskLevel,
    pub title: String,
    pub body: String,
    pub path: Option<String>,
    pub line: Option<usize>,
    pub end_line: Option<usize>,
    pub suggestion: Option<String>,
    pub snippet: Option<DiffHunkSnippet>,
    pub sources: Vec<RunnerSource>,
    pub agreement_count: usize,
    pub status: FindingStatus,
}

impl Finding {
    /// Human-readable location string (`path:line`, `path:line-end`, or `general`).
    pub fn location_label(&self) -> String {
        match (&self.path, self.line, self.end_line) {
            (Some(p), Some(start), Some(end)) if end > start => format!("{p}:{start}-{end}"),
            (Some(p), Some(start), _) => format!("{p}:{start}"),
            (Some(p), None, _) => p.clone(),
            (None, _, _) => "general".to_string(),
        }
    }
}

/// Repository or PR quality bar controlling readiness verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum QualityBar {
    Lenient,
    #[default]
    Standard,
    Strict,
}

impl QualityBar {
    pub const fn as_str(self) -> &'static str {
        match self {
            QualityBar::Lenient => "lenient",
            QualityBar::Standard => "standard",
            QualityBar::Strict => "strict",
        }
    }

    pub fn parse(raw: &str) -> Result<QualityBar, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "lenient" | "relaxed" => Ok(QualityBar::Lenient),
            "standard" | "default" => Ok(QualityBar::Standard),
            "strict" | "hard" => Ok(QualityBar::Strict),
            other => Err(format!(
                "unknown quality bar '{other}' (expected lenient, standard, or strict)"
            )),
        }
    }

    /// Whether an active finding of `severity` blocks readiness under this quality bar.
    pub const fn blocks_severity(self, severity: Severity) -> bool {
        match self {
            QualityBar::Lenient => matches!(severity, Severity::Critical),
            QualityBar::Standard => matches!(severity, Severity::Critical | Severity::High),
            QualityBar::Strict => {
                matches!(
                    severity,
                    Severity::Critical | Severity::High | Severity::Medium
                )
            }
        }
    }
}

impl fmt::Display for QualityBar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Verdict classification for a completed review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerdictKind {
    Ready,
    NotReady,
    Blocked,
}

impl VerdictKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            VerdictKind::Ready => "ready",
            VerdictKind::NotReady => "not-ready",
            VerdictKind::Blocked => "blocked",
        }
    }
}

/// Evaluated readiness verdict for a review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarVerdict {
    pub kind: VerdictKind,
    pub reason: String,
    pub blocking_count: usize,
    pub failed_tasks: usize,
}

/// Direct answer to a standing or ad-hoc user hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HintAnswer {
    pub hint: String,
    pub answer: String,
    pub runner_id: String,
    pub facet: Facet,
}

/// Non-fatal failure of an individual `(facet, runner)` review task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFailure {
    pub facet: Facet,
    pub runner_id: String,
    pub error: String,
}

/// Resolved `(facet, runner)` pair scheduled by per-facet routing (`REQ-RUN-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionSlot {
    pub facet: Facet,
    pub runner: RunnerSpec,
}

/// Role in per-finding follow-up chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    User,
    Assistant,
}

/// A single turn in a per-finding chat conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    pub runner_id: Option<String>,
}

/// Bounded repository context document loaded from `AGENTS.md`, `CLAUDE.md`, or `docs/*.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextDoc {
    pub path: String,
    pub content: String,
    pub truncated: bool,
}

/// Metadata identifying what diff or PR was reviewed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewTarget {
    pub repo_dir: String,
    pub base_ref: String,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub pr_title: Option<String>,
    pub head_sha: Option<String>,
    pub committed_only: bool,
}

/// Complete, serializable result of a `pruenzli` multi-facet review run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewResult {
    pub id: String,
    pub created_at_unix: u64,
    pub target: ReviewTarget,
    pub bar: QualityBar,
    pub verdict: BarVerdict,
    pub facets: Vec<Facet>,
    pub runners: Vec<String>,
    pub execution_plan: Vec<ExecutionSlot>,
    pub findings: Vec<Finding>,
    pub takeaways: Vec<String>,
    pub hint_answers: Vec<HintAnswer>,
    pub failures: Vec<TaskFailure>,
    pub settled_ids: Vec<String>,
    pub diff_files_count: usize,
    pub diff_truncated: bool,
}

/// Compute a deterministic, stable 16-hex-char FNV-1a ID for a finding so settled state survives
/// across re-runs and application restarts (`REQ-AGT-03`).
pub fn stable_finding_id(
    facet: Facet,
    path: Option<&str>,
    line: Option<usize>,
    title: &str,
) -> String {
    let norm_path = path.map(normalize_rel_path).unwrap_or_default();
    let line_bucket = line.map(|l| l / 8).unwrap_or(0);
    let norm_title = normalize_tokens(title).join(" ");

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in [
        facet.as_str(),
        "|",
        norm_path.as_str(),
        "|",
        &line_bucket.to_string(),
        "|",
        norm_title.as_str(),
    ] {
        for b in part.as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("f-{hash:016x}")
}

/// Normalize a relative repository path (`\` -> `/`, strip leading `./` and `/`).
/// Rejects control characters, Windows drive prefixes (`C:...`), and `..` traversal components
/// by returning an empty string so callers drop unsafe paths.
///
/// NOTE: Does NOT strip `a/` or `b/` (git synthetic diff prefixes are stripped once in `diff.rs`).
pub fn normalize_rel_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return String::new();
    }
    let replaced = trimmed.replace('\\', "/");
    let bytes = replaced.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return String::new();
    }

    let mut clean_segments = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return String::new();
        }
        clean_segments.push(seg);
    }
    clean_segments.join("/")
}

/// Extract normalized lowercase Unicode alphanumeric tokens for fuzzy title matching.
pub fn normalize_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn sorted_unique_tokens(tokens: &[String]) -> Vec<String> {
    let mut unique = tokens.to_vec();
    unique.sort();
    unique.dedup();
    unique
}

/// Zero-allocation two-pointer Jaccard similarity over pre-sorted, deduplicated token slices.
fn jaccard_sorted(a: &[String], b: &[String]) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (mut i, mut j, mut inter) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                inter += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    let union = a.len() + b.len() - inter;
    if union == 0 {
        0.0
    } else {
        inter as f32 / union as f32
    }
}

struct FindingCluster {
    finding: Finding,
    sorted_tokens: Vec<String>,
    max_line: Option<usize>,
}

/// Merge duplicate / corroborating findings deterministically (order-independent) in $O(k \log k)$
/// time by normalizing paths, pre-sorting inputs canonically, bucketing on `(facet, path)`, and
/// scanning only the nearby `<= 8` line window with zero-allocation sorted-token Jaccard matching.
pub fn merge_findings(mut raw: Vec<Finding>) -> Vec<Finding> {
    for f in &mut raw {
        f.path = f
            .path
            .as_deref()
            .map(normalize_rel_path)
            .filter(|p| !p.is_empty());
    }

    // Deterministic pre-sort so concurrent runner completion order never alters Finding.id or title.
    raw.sort_by(|a, b| {
        let a_norm = normalize_tokens(&a.title).join(" ");
        let b_norm = normalize_tokens(&b.title).join(" ");
        let a_runner = a
            .sources
            .first()
            .map(|s| s.runner_id.as_str())
            .unwrap_or("");
        let b_runner = b
            .sources
            .first()
            .map(|s| s.runner_id.as_str())
            .unwrap_or("");
        a.facet
            .cmp(&b.facet)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a_norm.cmp(&b_norm))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a_runner.cmp(b_runner))
    });

    let mut buckets: BTreeMap<(Facet, String), Vec<FindingCluster>> = BTreeMap::new();

    for incoming in raw {
        let path_key = incoming.path.clone().unwrap_or_default();
        let raw_tokens = normalize_tokens(&incoming.title);
        let sorted_tokens = sorted_unique_tokens(&raw_tokens);
        let group = buckets.entry((incoming.facet, path_key)).or_default();

        // Scan backwards through the line-sorted bucket; stop early once outside the 8-line window.
        let mut matched_idx = None;
        for (idx, cluster) in group.iter().enumerate().rev() {
            let existing = &cluster.finding;
            match (cluster.max_line, incoming.line) {
                (Some(ex_line), Some(in_line)) => {
                    if in_line.saturating_sub(ex_line) > 8 {
                        break;
                    }
                }
                (None, None) => {}
                _ => continue,
            }

            let sim = jaccard_sorted(&cluster.sorted_tokens, &sorted_tokens);
            let exact_nonempty_title =
                !incoming.title.trim().is_empty() && existing.title.trim() == incoming.title.trim();
            if exact_nonempty_title
                || sim >= 0.45
                || (existing.line.is_some()
                    && existing.line == incoming.line
                    && existing.path.is_some()
                    && sim >= 0.25)
            {
                matched_idx = Some(idx);
                break;
            }
        }

        if let Some(idx) = matched_idx {
            let cluster = &mut group[idx];
            let existing = &mut cluster.finding;
            existing.severity = Severity::max_severity(existing.severity, incoming.severity);
            existing.impact = RiskLevel::max_level(existing.impact, incoming.impact);
            existing.likelihood = RiskLevel::max_level(existing.likelihood, incoming.likelihood);
            if incoming.body.len() > existing.body.len() {
                existing.body = incoming.body;
            }
            if existing.suggestion.is_none()
                || incoming
                    .suggestion
                    .as_ref()
                    .is_some_and(|s| s.len() > existing.suggestion.as_ref().map_or(0, String::len))
            {
                existing.suggestion = incoming.suggestion;
            }
            if existing.snippet.is_none() {
                existing.snippet = incoming.snippet;
            }
            if let (Some(a), Some(b)) = (existing.line, incoming.line) {
                existing.line = Some(a.min(b));
                cluster.max_line = Some(cluster.max_line.map_or(b, |m| m.max(b)));
            }
            if let (Some(a), Some(b)) = (existing.end_line, incoming.end_line) {
                existing.end_line = Some(a.max(b));
            } else if existing.end_line.is_none() {
                existing.end_line = incoming.end_line;
            }

            for src in incoming.sources {
                let duplicate = existing
                    .sources
                    .iter()
                    .any(|s| s.runner_id == src.runner_id && s.facet == src.facet);
                if !duplicate {
                    existing.sources.push(src);
                }
            }
        } else {
            let max_line = incoming.line;
            group.push(FindingCluster {
                finding: incoming,
                sorted_tokens,
                max_line,
            });
        }
    }

    let mut merged: Vec<Finding> = buckets
        .into_values()
        .flatten()
        .map(|cluster| {
            let mut f = cluster.finding;
            f.sources.sort_by(|a, b| {
                a.runner_id
                    .cmp(&b.runner_id)
                    .then_with(|| a.facet.cmp(&b.facet))
            });
            let unique_runners: BTreeSet<&str> =
                f.sources.iter().map(|s| s.runner_id.as_str()).collect();
            f.agreement_count = unique_runners.len().max(1);
            f.id = stable_finding_id(f.facet, f.path.as_deref(), f.line, &f.title);
            f
        })
        .collect();

    merged.sort_by(|a, b| {
        b.severity
            .weight()
            .cmp(&a.severity.weight())
            .then_with(|| b.agreement_count.cmp(&a.agreement_count))
            .then_with(|| b.impact.weight().cmp(&a.impact.weight()))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.id.cmp(&b.id))
    });

    merged
}

/// Apply previously settled finding IDs so dismissed/fixed findings remain settled across rounds.
pub fn apply_settled(findings: &mut [Finding], settled_ids: &[String]) {
    if settled_ids.is_empty() {
        return;
    }
    let settled: BTreeSet<&str> = settled_ids.iter().map(String::as_str).collect();
    for finding in findings {
        if settled.contains(finding.id.as_str()) && finding.status == FindingStatus::Open {
            finding.status = FindingStatus::Dismissed;
        }
    }
}

/// Collect the deduplicated, sorted list of settled finding IDs from a review.
pub fn collect_settled_ids(findings: &[Finding], existing: &[String]) -> Vec<String> {
    let mut ids: BTreeSet<String> = existing.iter().cloned().collect();
    for finding in findings {
        if finding.status.is_settled() {
            ids.insert(finding.id.clone());
        } else if finding.status == FindingStatus::Open || finding.status == FindingStatus::Accepted
        {
            ids.remove(&finding.id);
        }
    }
    ids.into_iter().collect()
}

/// Evaluate the repository quality bar against current findings and task failures.
pub fn evaluate_bar(
    bar: QualityBar,
    findings: &[Finding],
    failures: &[TaskFailure],
    total_tasks: usize,
) -> BarVerdict {
    let failed_tasks = failures.len();
    let blocking_count = findings
        .iter()
        .filter(|f| !f.status.is_settled() && bar.blocks_severity(f.severity))
        .count();

    if failed_tasks > 0 && failed_tasks >= total_tasks {
        return BarVerdict {
            kind: VerdictKind::Blocked,
            reason: format!("All {failed_tasks} review task(s) failed; review cannot be trusted."),
            blocking_count,
            failed_tasks,
        };
    }

    if bar == QualityBar::Strict && failed_tasks > 0 {
        return BarVerdict {
            kind: VerdictKind::Blocked,
            reason: format!(
                "Strict bar blocked: {failed_tasks}/{total_tasks} review task(s) failed and {blocking_count} blocking finding(s) remain."
            ),
            blocking_count,
            failed_tasks,
        };
    }

    if blocking_count > 0 {
        let suffix = if failed_tasks > 0 {
            format!(" ({failed_tasks} task failure(s) also occurred)")
        } else {
            String::new()
        };
        return BarVerdict {
            kind: VerdictKind::NotReady,
            reason: format!(
                "{blocking_count} active finding(s) exceed the '{bar}' quality bar{suffix}."
            ),
            blocking_count,
            failed_tasks,
        };
    }

    let reason = if failed_tasks > 0 {
        format!(
            "No findings exceed the '{bar}' quality bar ({failed_tasks}/{total_tasks} task failure(s) degraded coverage)."
        )
    } else {
        format!("All active findings satisfy the '{bar}' quality bar.")
    };

    BarVerdict {
        kind: VerdictKind::Ready,
        reason,
        blocking_count: 0,
        failed_tasks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_finding(
        facet: Facet,
        severity: Severity,
        path: &str,
        line: usize,
        title: &str,
        runner_id: &str,
    ) -> Finding {
        Finding {
            id: stable_finding_id(facet, Some(path), Some(line), title),
            facet,
            severity,
            impact: RiskLevel::Medium,
            likelihood: RiskLevel::Medium,
            title: title.to_string(),
            body: format!("Details from {runner_id}"),
            path: Some(path.to_string()),
            line: Some(line),
            end_line: Some(line + 2),
            suggestion: None,
            snippet: None,
            sources: vec![RunnerSource {
                runner_id: runner_id.to_string(),
                runner_kind: RunnerKind::Claude,
                model: "claude".to_string(),
                facet,
                confidence: Some(0.9),
            }],
            agreement_count: 1,
            status: FindingStatus::Open,
        }
    }

    #[test]
    fn merge_findings_combines_corroborating_runners_and_keeps_max_severity() {
        let a = sample_finding(
            Facet::Security,
            Severity::Medium,
            "src/auth.rs",
            42,
            "Unvalidated redirect target in login handler",
            "claude",
        );
        let b = sample_finding(
            Facet::Security,
            Severity::High,
            "./src\\auth.rs",
            45,
            "Unvalidated redirect target in login",
            "codex",
        );
        let c = sample_finding(
            Facet::Performance,
            Severity::Low,
            "src/auth.rs",
            42,
            "Unnecessary clone on login",
            "codex",
        );

        let merged = merge_findings(vec![a, b, c]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].facet, Facet::Security);
        assert_eq!(merged[0].severity, Severity::High);
        assert_eq!(merged[0].agreement_count, 2);
        assert_eq!(merged[0].sources.len(), 2);
        assert_eq!(merged[0].path.as_deref(), Some("src/auth.rs"));
    }

    #[test]
    fn quality_bars_evaluate_settled_and_failures_properly() {
        let mut f = sample_finding(
            Facet::Correctness,
            Severity::High,
            "src/lib.rs",
            10,
            "Off by one",
            "claude",
        );
        let verdict = evaluate_bar(QualityBar::Standard, std::slice::from_ref(&f), &[], 2);
        assert_eq!(verdict.kind, VerdictKind::NotReady);
        assert_eq!(verdict.blocking_count, 1);

        let lenient = evaluate_bar(QualityBar::Lenient, std::slice::from_ref(&f), &[], 2);
        assert_eq!(lenient.kind, VerdictKind::Ready);

        let settled_id = f.id.clone();
        apply_settled(std::slice::from_mut(&mut f), &[settled_id]);
        assert_eq!(f.status, FindingStatus::Dismissed);
        let after_settle = evaluate_bar(QualityBar::Standard, &[f], &[], 2);
        assert_eq!(after_settle.kind, VerdictKind::Ready);

        let strict_fail = evaluate_bar(
            QualityBar::Strict,
            &[],
            &[TaskFailure {
                facet: Facet::Security,
                runner_id: "claude".into(),
                error: "timeout".into(),
            }],
            2,
        );
        assert_eq!(strict_fail.kind, VerdictKind::Blocked);
    }

    #[test]
    fn stable_finding_id_is_deterministic_across_path_separators() {
        let id1 = stable_finding_id(Facet::Security, Some("./src/foo.rs"), Some(17), "SQL bug!");
        let id2 = stable_finding_id(Facet::Security, Some(".\\src\\foo.rs"), Some(18), "sql bug");
        assert_eq!(id1, id2);
    }

    #[test]
    fn merge_findings_is_order_independent_and_preserves_non_ascii_distinction() {
        let a = sample_finding(
            Facet::Security,
            Severity::Medium,
            "src/auth.rs",
            42,
            "Unvalidated redirect target in login handler",
            "claude",
        );
        let b = sample_finding(
            Facet::Security,
            Severity::High,
            "src/auth.rs",
            44,
            "Unvalidated redirect target in login",
            "codex",
        );
        let merged_ab = merge_findings(vec![a.clone(), b.clone()]);
        let merged_ba = merge_findings(vec![b, a]);
        assert_eq!(merged_ab.len(), 1);
        assert_eq!(merged_ba.len(), 1);
        assert_eq!(merged_ab[0].id, merged_ba[0].id);
        assert_eq!(merged_ab[0].title, merged_ba[0].title);

        let jp1 = sample_finding(
            Facet::Correctness,
            Severity::Medium,
            "src/a.rs",
            10,
            "配列境界エラー",
            "claude",
        );
        let jp2 = sample_finding(
            Facet::Correctness,
            Severity::Medium,
            "src/a.rs",
            12,
            "暗号鍵の漏洩",
            "codex",
        );
        let merged_jp = merge_findings(vec![jp1, jp2]);
        assert_eq!(merged_jp.len(), 2);
    }

    #[test]
    fn normalize_rel_path_rejects_traversal_and_preserves_a_dir() {
        assert_eq!(normalize_rel_path("a/src/lib.rs"), "a/src/lib.rs");
        assert_eq!(normalize_rel_path("../../etc/passwd"), "");
        assert_eq!(normalize_rel_path("C:\\Windows\\System32"), "");
        assert_eq!(normalize_rel_path("src/foo\nbar.rs"), "");
    }

    #[test]
    fn evaluate_bar_blocks_when_all_tasks_fail_and_collect_settled_reopens() {
        let mut f = sample_finding(
            Facet::Security,
            Severity::High,
            "src/x.rs",
            5,
            "Bug",
            "claude",
        );
        f.status = FindingStatus::Accepted;
        let v = evaluate_bar(QualityBar::Standard, std::slice::from_ref(&f), &[], 1);
        assert_eq!(v.kind, VerdictKind::NotReady);

        let blocked = evaluate_bar(
            QualityBar::Lenient,
            &[],
            &[TaskFailure {
                facet: Facet::Security,
                runner_id: "claude".into(),
                error: "boom".into(),
            }],
            0,
        );
        assert_eq!(blocked.kind, VerdictKind::Blocked);

        let settled = collect_settled_ids(&[f.clone()], &[f.id.clone(), "f-old".into()]);
        assert_eq!(settled, vec!["f-old".to_string()]);
    }
}
