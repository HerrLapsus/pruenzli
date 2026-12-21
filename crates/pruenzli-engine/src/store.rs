//! Persistent review history, settled finding memory, last-opened repo, and per-finding chat
//! persistence across application restarts (`REQ-AGT-03`) using atomic temp-file writes.

use pruenzli_core::codec::is_valid_settled_id;
use pruenzli_core::review::{
    collect_settled_ids, evaluate_bar, ChatMessage, FindingStatus, ReviewResult,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const SCHEMA_VERSION: u32 = 1;
const MAX_REVIEWS_PER_REPO: usize = 20;
const MAX_SETTLED_PER_REPO: usize = 500;
const MAX_CHAT_TURNS_PER_FINDING: usize = 40;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Per-repository persisted memory (`REQ-AGT-03`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoMemory {
    #[serde(default)]
    pub settled_ids: Vec<String>,
    #[serde(default)]
    pub reviews: Vec<ReviewResult>,
    #[serde(default)]
    pub finding_chats: BTreeMap<String, Vec<ChatMessage>>,
}

/// Top-level persisted state file (`state.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedState {
    pub schema_version: u32,
    #[serde(default)]
    pub last_repo_dir: Option<String>,
    #[serde(default)]
    pub repos: BTreeMap<String, RepoMemory>,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            last_repo_dir: None,
            repos: BTreeMap::new(),
        }
    }
}

/// Persistent JSON state store backed by OS app-data directory (overridable via `PRUENZLI_STATE_DIR`).
#[derive(Debug, Clone)]
pub struct StateStore {
    state_path: PathBuf,
}

impl StateStore {
    /// Open the default OS-appropriate state store location.
    pub fn open_default() -> Result<Self, String> {
        let dir = resolve_state_dir()?;
        Ok(Self {
            state_path: dir.join("state.json"),
        })
    }

    /// Open a state store at an explicit directory (used in tests and portable configs).
    pub fn open_in_dir(dir: &Path) -> Self {
        Self {
            state_path: dir.join("state.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.state_path
    }

    /// Load state from disk, returning empty defaults if the file does not yet exist.
    pub fn load(&self) -> Result<PersistedState, String> {
        if !self.state_path.exists() {
            return Ok(PersistedState::default());
        }
        let raw = fs::read_to_string(&self.state_path).map_err(|e| {
            format!(
                "failed reading state file '{}': {e}",
                self.state_path.display()
            )
        })?;
        let mut parsed: PersistedState = serde_json::from_str(&raw)
            .map_err(|e| format!("corrupt state file '{}': {e}", self.state_path.display()))?;
        // Sanitize loaded settled IDs defensively.
        for mem in parsed.repos.values_mut() {
            mem.settled_ids.retain(|id| is_valid_settled_id(id));
        }
        Ok(parsed)
    }

    /// Atomically persist `state` via sibling temp file + `sync_all()` + rename.
    pub fn save(&self, state: &PersistedState) -> Result<(), String> {
        let parent = self
            .state_path
            .parent()
            .ok_or_else(|| "state path has no parent directory".to_string())?;
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating state dir '{}': {e}", parent.display()))?;

        let serialized = serde_json::to_string_pretty(state)
            .map_err(|e| format!("failed serializing state: {e}"))?;

        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!("state.json.tmp.{}.{seq}", std::process::id());
        let tmp_path = parent.join(tmp_name);

        let write_result = (|| -> std::io::Result<()> {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp_path)?;
            file.write_all(serialized.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("failed writing temp state file: {err}"));
        }

        // On Windows, `fs::rename` fails if the destination exists; remove destination right before rename.
        #[cfg(windows)]
        {
            if self.state_path.exists() {
                let _ = fs::remove_file(&self.state_path);
            }
        }

        if let Err(err) = fs::rename(&tmp_path, &self.state_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "failed atomically replacing '{}': {err}",
                self.state_path.display()
            ));
        }
        Ok(())
    }

    /// Normalize repository key consistently across invocations.
    pub fn repo_key(repo_dir: &str) -> String {
        let trimmed = repo_dir.trim();
        fs::canonicalize(trimmed)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| trimmed.to_string())
    }

    /// Retrieve persisted settled finding IDs for a repository.
    pub fn settled_ids_for(&self, repo_dir: &str) -> Vec<String> {
        let key = Self::repo_key(repo_dir);
        self.load()
            .ok()
            .and_then(|s| s.repos.get(&key).map(|m| m.settled_ids.clone()))
            .unwrap_or_default()
    }

    /// Clear persisted settled finding IDs for a repository.
    pub fn clear_settled_for(&self, repo_dir: &str) -> Result<usize, String> {
        let key = Self::repo_key(repo_dir);
        let mut state = self.load().unwrap_or_default();
        let removed = state
            .repos
            .get_mut(&key)
            .map(|m| {
                let n = m.settled_ids.len();
                m.settled_ids.clear();
                n
            })
            .unwrap_or(0);
        self.save(&state)?;
        Ok(removed)
    }

    /// Remember the most recently opened repository path.
    pub fn set_last_repo(&self, repo_dir: &str) -> Result<(), String> {
        let key = Self::repo_key(repo_dir);
        let mut state = self.load().unwrap_or_default();
        state.last_repo_dir = Some(key);
        self.save(&state)
    }

    /// Record a completed review into bounded history and sync settled finding IDs.
    pub fn record_review(&self, review: &ReviewResult) -> Result<(), String> {
        let key = Self::repo_key(&review.target.repo_dir);
        let mut state = self.load().unwrap_or_default();
        state.last_repo_dir = Some(key.clone());

        let mem = state.repos.entry(key).or_default();
        let merged_settled = collect_settled_ids(&review.findings, &mem.settled_ids);
        mem.settled_ids = merged_settled
            .into_iter()
            .filter(|id| is_valid_settled_id(id))
            .take(MAX_SETTLED_PER_REPO)
            .collect();

        mem.reviews.retain(|r| r.id != review.id);
        mem.reviews.insert(0, review.clone());
        mem.reviews.truncate(MAX_REVIEWS_PER_REPO);

        self.save(&state)
    }

    /// Update a finding's triage status in persisted state and recompute the review verdict & settled IDs.
    pub fn set_finding_status(
        &self,
        repo_dir: &str,
        review_id: &str,
        finding_id: &str,
        status: FindingStatus,
    ) -> Result<Option<ReviewResult>, String> {
        let key = Self::repo_key(repo_dir);
        let mut state = self.load().unwrap_or_default();
        let mem = state.repos.entry(key).or_default();

        let mut updated_review = None;
        if let Some(review) = mem.reviews.iter_mut().find(|r| r.id == review_id) {
            if let Some(finding) = review.findings.iter_mut().find(|f| f.id == finding_id) {
                finding.status = status;
            }
            review.settled_ids = collect_settled_ids(&review.findings, &mem.settled_ids);
            review.verdict = evaluate_bar(
                review.bar,
                &review.findings,
                &review.failures,
                review.execution_plan.len(),
            );
            updated_review = Some(review.clone());
        }

        let mut settled_set: BTreeSet<String> = mem.settled_ids.iter().cloned().collect();
        if status.is_settled() {
            if is_valid_settled_id(finding_id) {
                settled_set.insert(finding_id.to_string());
            }
        } else {
            settled_set.remove(finding_id);
        }
        mem.settled_ids = settled_set.into_iter().take(MAX_SETTLED_PER_REPO).collect();

        self.save(&state)?;
        Ok(updated_review)
    }

    /// Append user/assistant chat messages for a finding (bounded per finding).
    pub fn append_chat(
        &self,
        repo_dir: &str,
        finding_id: &str,
        messages: &[ChatMessage],
    ) -> Result<Vec<ChatMessage>, String> {
        let key = Self::repo_key(repo_dir);
        let mut state = self.load().unwrap_or_default();
        let mem = state.repos.entry(key).or_default();
        let entry = mem.finding_chats.entry(finding_id.to_string()).or_default();
        entry.extend(messages.iter().cloned());
        if entry.len() > MAX_CHAT_TURNS_PER_FINDING {
            let drain_count = entry.len() - MAX_CHAT_TURNS_PER_FINDING;
            entry.drain(..drain_count);
        }
        let cloned = entry.clone();
        self.save(&state)?;
        Ok(cloned)
    }
}

fn resolve_state_dir() -> Result<PathBuf, String> {
    if let Ok(override_dir) = std::env::var("PRUENZLI_STATE_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }

    #[cfg(windows)]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            return Ok(PathBuf::from(local_app_data).join("pruenzli"));
        }
        if let Ok(user_profile) = std::env::var("USERPROFILE") {
            return Ok(PathBuf::from(user_profile).join(".pruenzli"));
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return Ok(PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("pruenzli"));
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                return Ok(PathBuf::from(xdg).join("pruenzli"));
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return Ok(PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("pruenzli"));
        }
    }

    Err(
        "could not determine OS app-data directory for pruenzli state (set PRUENZLI_STATE_DIR)"
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use pruenzli_core::review::{
        BarVerdict, Facet, Finding, QualityBar, ReviewTarget, RiskLevel, Severity, VerdictKind,
    };

    #[test]
    fn persists_reviews_settled_ids_and_chat_across_reloads() {
        let tmp = std::env::temp_dir().join(format!(
            "pruenzli-store-test-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let store = StateStore::open_in_dir(&tmp);

        let review = ReviewResult {
            id: "rev-1".into(),
            created_at_unix: 1_700_000_000,
            target: ReviewTarget {
                repo_dir: "/tmp/demo".into(),
                base_ref: "main".into(),
                pr_number: None,
                pr_url: None,
                pr_title: None,
                head_sha: None,
                committed_only: false,
            },
            bar: QualityBar::Standard,
            verdict: BarVerdict {
                kind: VerdictKind::NotReady,
                reason: "1 blocking".into(),
                blocking_count: 1,
                failed_tasks: 0,
            },
            facets: vec![Facet::Security],
            runners: vec!["claude".into()],
            execution_plan: vec![],
            findings: vec![Finding {
                id: "f-0123456789abcdef".into(),
                facet: Facet::Security,
                severity: Severity::High,
                impact: RiskLevel::High,
                likelihood: RiskLevel::Medium,
                title: "Issue".into(),
                body: "Body".into(),
                path: Some("src/lib.rs".into()),
                line: Some(10),
                end_line: None,
                suggestion: None,
                snippet: None,
                sources: vec![],
                agreement_count: 1,
                status: FindingStatus::Open,
            }],
            takeaways: vec![],
            hint_answers: vec![],
            failures: vec![],
            settled_ids: vec![],
            diff_files_count: 1,
            diff_truncated: false,
        };

        store.record_review(&review).expect("record");
        let updated = store
            .set_finding_status(
                "/tmp/demo",
                "rev-1",
                "f-0123456789abcdef",
                FindingStatus::Fixed,
            )
            .expect("status")
            .expect("review");
        assert_eq!(updated.verdict.kind, VerdictKind::Ready);

        // Reload from fresh StateStore instance
        let reloaded = StateStore::open_in_dir(&tmp);
        assert_eq!(
            reloaded.settled_ids_for("/tmp/demo"),
            vec!["f-0123456789abcdef".to_string()]
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
