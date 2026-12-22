//! Persistent review history, settled finding memory, last-opened repo, and per-finding chat
//! persistence across application restarts (`REQ-AGT-03`) using atomic temp-file writes and
//! serialized read-modify-write transactions.

use crate::proc::strip_windows_verbatim_prefix;
use pruenzli_core::codec::is_valid_settled_id;
use pruenzli_core::review::{
    collect_settled_ids, evaluate_bar, ChatMessage, FindingStatus, ReviewResult,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

const SCHEMA_VERSION: u32 = 1;
const MAX_REVIEWS_PER_REPO: usize = 20;
const MAX_SETTLED_PER_REPO: usize = 500;
const MAX_CHAT_THREADS_PER_REPO: usize = 100;
const MAX_CHAT_TURNS_PER_FINDING: usize = 40;
const MAX_CHAT_MESSAGE_BYTES: usize = 16 * 1024;
const MAX_GUI_PRS: usize = 50;
/// Maximum persisted `state.json` / `gui-prs.json` size read or written (32 MB).
const MAX_STATE_FILE_BYTES: u64 = 32 * 1024 * 1024;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn store_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn gui_store_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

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

    /// Load state from disk with a 32 MB size cap, returning empty defaults only if the file
    /// does not exist yet. Never silently wipes state on transient I/O errors.
    pub fn load(&self) -> Result<PersistedState, String> {
        let _guard = store_lock()
            .lock()
            .map_err(|_| "state store mutex poisoned".to_string())?;
        self.load_unlocked()
    }

    fn load_unlocked(&self) -> Result<PersistedState, String> {
        let file = match fs::File::open(&self.state_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PersistedState::default());
            }
            Err(e) => {
                return Err(format!(
                    "failed opening state file '{}': {e}",
                    self.state_path.display()
                ));
            }
        };

        let mut raw_bytes = Vec::new();
        file.take(MAX_STATE_FILE_BYTES + 1)
            .read_to_end(&mut raw_bytes)
            .map_err(|e| {
                format!(
                    "failed reading state file '{}': {e}",
                    self.state_path.display()
                )
            })?;
        if raw_bytes.len() as u64 > MAX_STATE_FILE_BYTES {
            return Err(format!(
                "state file '{}' exceeds 32 MB safety limit",
                self.state_path.display()
            ));
        }

        let raw = String::from_utf8(raw_bytes).map_err(|e| {
            format!(
                "state file '{}' is not valid UTF-8: {e}",
                self.state_path.display()
            )
        })?;
        let mut parsed: PersistedState = serde_json::from_str(&raw)
            .map_err(|e| format!("corrupt state file '{}': {e}", self.state_path.display()))?;

        if parsed.schema_version == 0 || parsed.schema_version > SCHEMA_VERSION {
            return Err(format!(
                "unsupported state schema_version {} in '{}' (expected <= {SCHEMA_VERSION})",
                parsed.schema_version,
                self.state_path.display()
            ));
        }

        for mem in parsed.repos.values_mut() {
            mem.settled_ids.retain(|id| is_valid_settled_id(id));
        }
        Ok(parsed)
    }

    /// Atomically persist `state` via sibling temp file + `sync_all()` + direct `fs::rename`
    /// (which is atomic on both POSIX and Windows via `ReplaceIfExists`).
    pub fn save(&self, state: &PersistedState) -> Result<(), String> {
        let _guard = store_lock()
            .lock()
            .map_err(|_| "state store mutex poisoned".to_string())?;
        self.save_unlocked(state)
    }

    fn save_unlocked(&self, state: &PersistedState) -> Result<(), String> {
        let serialized = serde_json::to_string_pretty(state)
            .map_err(|e| format!("failed serializing state: {e}"))?;
        write_json_atomic(&self.state_path, &serialized)
    }

    fn mutate<T, F>(&self, op: F) -> Result<T, String>
    where
        F: FnOnce(&mut PersistedState) -> T,
    {
        let _guard = store_lock()
            .lock()
            .map_err(|_| "state store mutex poisoned".to_string())?;
        let mut state = self.load_unlocked()?;
        let output = op(&mut state);
        self.save_unlocked(&state)?;
        Ok(output)
    }

    /// Normalize repository key consistently across invocations (stripping Windows `\\?\`).
    pub fn repo_key(repo_dir: &str) -> String {
        let trimmed = repo_dir.trim();
        fs::canonicalize(trimmed)
            .map(|p| {
                strip_windows_verbatim_prefix(&p)
                    .to_string_lossy()
                    .into_owned()
            })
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
        self.mutate(|state| {
            state
                .repos
                .get_mut(&key)
                .map(|m| {
                    let n = m.settled_ids.len();
                    m.settled_ids.clear();
                    n
                })
                .unwrap_or(0)
        })
    }

    /// Remember the most recently opened repository path.
    pub fn set_last_repo(&self, repo_dir: &str) -> Result<(), String> {
        let key = Self::repo_key(repo_dir);
        self.mutate(|state| {
            state.last_repo_dir = Some(key);
        })
    }

    /// Record a completed review into bounded history and sync settled finding IDs.
    pub fn record_review(&self, review: &ReviewResult) -> Result<(), String> {
        let key = Self::repo_key(&review.target.repo_dir);
        self.mutate(|state| {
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
        })
    }

    /// Update a finding's triage status in persisted state and recompute verdict & settled IDs.
    pub fn set_finding_status(
        &self,
        repo_dir: &str,
        review_id: &str,
        finding_id: &str,
        status: FindingStatus,
    ) -> Result<Option<ReviewResult>, String> {
        let key = Self::repo_key(repo_dir);
        self.mutate(|state| {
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
            updated_review
        })
    }

    /// Append user/assistant chat messages for a finding (bounded per finding and per repo).
    pub fn append_chat(
        &self,
        repo_dir: &str,
        finding_id: &str,
        messages: &[ChatMessage],
    ) -> Result<Vec<ChatMessage>, String> {
        let key = Self::repo_key(repo_dir);
        self.mutate(|state| {
            let mem = state.repos.entry(key).or_default();
            let entry = mem.finding_chats.entry(finding_id.to_string()).or_default();
            entry.extend(messages.iter().map(bound_chat_message));
            if entry.len() > MAX_CHAT_TURNS_PER_FINDING {
                let drain_count = entry.len() - MAX_CHAT_TURNS_PER_FINDING;
                entry.drain(..drain_count);
            }
            let cloned = entry.clone();

            // Evict oldest keys if total chat threads exceed cap.
            while mem.finding_chats.len() > MAX_CHAT_THREADS_PER_REPO {
                let evict_key = mem
                    .finding_chats
                    .keys()
                    .find(|k| k.as_str() != finding_id)
                    .cloned();
                match evict_key {
                    Some(k) => {
                        mem.finding_chats.remove(&k);
                    }
                    None => break,
                }
            }
            cloned
        })
    }
}

/// Reduced per-PR state entry stored by the one-shot 3-column Desktop GUI (`gui-prs.json`).
/// Holds only the PR identity, its latest review (if any), and per-finding chat turns until deleted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuiPrEntry {
    pub url: String,
    pub repo_slug: String,
    pub number: u64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub review: Option<ReviewResult>,
    #[serde(default)]
    pub finding_chats: BTreeMap<String, Vec<ChatMessage>>,
}

/// Reduced persisted state file for `pruenzli-gui` (`gui-prs.json`), decoupled from CLI/TUI `state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuiPrState {
    pub schema_version: u32,
    #[serde(default)]
    pub prs: Vec<GuiPrEntry>,
}

impl Default for GuiPrState {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            prs: Vec::new(),
        }
    }
}

/// Atomic reduced-state store for the 3-column PR-focused Desktop GUI (`gui-prs.json`).
#[derive(Debug, Clone)]
pub struct GuiPrStore {
    path: PathBuf,
}

impl GuiPrStore {
    pub fn open_default() -> Result<Self, String> {
        let dir = resolve_state_dir()?;
        Ok(Self {
            path: dir.join("gui-prs.json"),
        })
    }

    pub fn open_in_dir(dir: &Path) -> Self {
        Self {
            path: dir.join("gui-prs.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<GuiPrState, String> {
        let _guard = gui_store_lock()
            .lock()
            .map_err(|_| "gui store mutex poisoned".to_string())?;
        self.load_unlocked()
    }

    fn load_unlocked(&self) -> Result<GuiPrState, String> {
        let file = match fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(GuiPrState::default());
            }
            Err(e) => {
                return Err(format!(
                    "failed opening GUI PR state '{}': {e}",
                    self.path.display()
                ));
            }
        };

        let mut raw_bytes = Vec::new();
        file.take(MAX_STATE_FILE_BYTES + 1)
            .read_to_end(&mut raw_bytes)
            .map_err(|e| format!("failed reading GUI PR state '{}': {e}", self.path.display()))?;
        if raw_bytes.len() as u64 > MAX_STATE_FILE_BYTES {
            return Err(format!(
                "GUI PR state '{}' exceeds 32 MB safety limit",
                self.path.display()
            ));
        }

        let raw = String::from_utf8(raw_bytes).map_err(|e| {
            format!(
                "GUI PR state '{}' is not valid UTF-8: {e}",
                self.path.display()
            )
        })?;
        let parsed: GuiPrState = serde_json::from_str(&raw)
            .map_err(|e| format!("corrupt GUI PR state '{}': {e}", self.path.display()))?;
        if parsed.schema_version == 0 || parsed.schema_version > SCHEMA_VERSION {
            return Err(format!(
                "unsupported GUI PR state schema_version {} in '{}' (expected <= {SCHEMA_VERSION})",
                parsed.schema_version,
                self.path.display()
            ));
        }
        Ok(parsed)
    }

    fn save_unlocked(&self, state: &GuiPrState) -> Result<(), String> {
        let serialized = serde_json::to_string_pretty(state)
            .map_err(|e| format!("failed serializing GUI PR state: {e}"))?;
        write_json_atomic(&self.path, &serialized)
    }

    fn mutate<T, F>(&self, op: F) -> Result<T, String>
    where
        F: FnOnce(&mut GuiPrState) -> (bool, T),
    {
        let _guard = gui_store_lock()
            .lock()
            .map_err(|_| "gui store mutex poisoned".to_string())?;
        let mut state = self.load_unlocked()?;
        let (dirty, output) = op(&mut state);
        if dirty {
            self.save_unlocked(&state)?;
        }
        Ok(output)
    }

    /// Insert a PR URL (or promote/update its title if already present, ASCII case-insensitively).
    pub fn upsert_pr(
        &self,
        url: &str,
        repo_slug: &str,
        number: u64,
        title: Option<String>,
    ) -> Result<(), String> {
        let clean_title = title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        self.mutate(|state| {
            if let Some(pos) = state
                .prs
                .iter()
                .position(|p| p.url.eq_ignore_ascii_case(url))
            {
                let mut dirty = false;
                if let Some(t) = clean_title {
                    if state.prs[pos].title.as_deref() != Some(t.as_str()) {
                        state.prs[pos].title = Some(t);
                        dirty = true;
                    }
                }
                if pos > 0 {
                    let item = state.prs.remove(pos);
                    state.prs.insert(0, item);
                    dirty = true;
                }
                (dirty, ())
            } else {
                state.prs.insert(
                    0,
                    GuiPrEntry {
                        url: url.to_string(),
                        repo_slug: repo_slug.to_string(),
                        number,
                        title: clean_title,
                        review: None,
                        finding_chats: BTreeMap::new(),
                    },
                );
                state.prs.truncate(MAX_GUI_PRS);
                (true, ())
            }
        })
    }

    /// Completely remove a PR entry (including its latest review and chat turns).
    pub fn delete_pr(&self, url: &str) -> Result<bool, String> {
        self.mutate(|state| {
            let before = state.prs.len();
            state.prs.retain(|p| !p.url.eq_ignore_ascii_case(url));
            let deleted = state.prs.len() != before;
            (deleted, deleted)
        })
    }

    /// Store the latest review for a PR (replacing any previous one-shot review and pruning
    /// orphaned chat threads). Returns `Ok(false)` without writing if the PR was deleted.
    pub fn set_pr_review(&self, url: &str, review: &ReviewResult) -> Result<bool, String> {
        self.mutate(|state| {
            let Some(entry) = state
                .prs
                .iter_mut()
                .find(|p| p.url.eq_ignore_ascii_case(url))
            else {
                return (false, false);
            };
            if let Some(title) = &review.target.pr_title {
                let trimmed = title.trim();
                if !trimmed.is_empty() {
                    entry.title = Some(trimmed.to_string());
                }
            }
            let live_ids: BTreeSet<&str> = review.findings.iter().map(|f| f.id.as_str()).collect();
            entry
                .finding_chats
                .retain(|fid, _| live_ids.contains(fid.as_str()));
            entry.review = Some(review.clone());
            (true, true)
        })
    }

    /// Update a finding's triage status in a PR's latest review and recompute its verdict.
    /// Returns `Ok(None)` without rewriting disk if the PR, review, or finding does not exist.
    pub fn set_pr_finding_status(
        &self,
        url: &str,
        finding_id: &str,
        status: FindingStatus,
    ) -> Result<Option<ReviewResult>, String> {
        self.mutate(|state| {
            let Some(entry) = state
                .prs
                .iter_mut()
                .find(|p| p.url.eq_ignore_ascii_case(url))
            else {
                return (false, None);
            };
            let Some(review) = entry.review.as_mut() else {
                return (false, None);
            };
            let Some(finding) = review.findings.iter_mut().find(|f| f.id == finding_id) else {
                return (false, None);
            };
            if finding.status == status {
                return (false, Some(review.clone()));
            }
            finding.status = status;
            review.settled_ids = collect_settled_ids(&review.findings, &[]);
            review.verdict = evaluate_bar(
                review.bar,
                &review.findings,
                &review.failures,
                review.execution_plan.len(),
            );
            (true, Some(review.clone()))
        })
    }

    /// Append bounded chat messages to a finding under a PR entry.
    /// Returns `Ok(false)` without rewriting disk if `messages` is empty or the PR was deleted.
    pub fn append_pr_chat(
        &self,
        url: &str,
        finding_id: &str,
        messages: &[ChatMessage],
    ) -> Result<bool, String> {
        if messages.is_empty() {
            return Ok(false);
        }
        self.mutate(|state| {
            let Some(entry) = state
                .prs
                .iter_mut()
                .find(|p| p.url.eq_ignore_ascii_case(url))
            else {
                return (false, false);
            };
            let turns = entry
                .finding_chats
                .entry(finding_id.to_string())
                .or_default();
            turns.extend(messages.iter().map(bound_chat_message));
            if turns.len() > MAX_CHAT_TURNS_PER_FINDING {
                let drop_n = turns.len() - MAX_CHAT_TURNS_PER_FINDING;
                turns.drain(..drop_n);
            }
            while entry.finding_chats.len() > MAX_CHAT_THREADS_PER_REPO {
                let evict_key = entry
                    .finding_chats
                    .keys()
                    .find(|k| k.as_str() != finding_id)
                    .cloned();
                match evict_key {
                    Some(k) => {
                        entry.finding_chats.remove(&k);
                    }
                    None => break,
                }
            }
            (true, true)
        })
    }
}

fn bound_chat_message(msg: &ChatMessage) -> ChatMessage {
    let (bounded, cut) = pruenzli_core::diff::truncate_utf8(&msg.content, MAX_CHAT_MESSAGE_BYTES);
    let content = if cut {
        format!("{bounded}\n...[truncated]")
    } else {
        bounded.to_string()
    };
    ChatMessage {
        role: msg.role,
        content,
        runner_id: msg.runner_id.clone(),
    }
}

/// Return a dedicated, empty, owner-private (`0o700` on Unix) working directory inside the user's
/// private `pruenzli` app-data directory for URL-only CLI runs (never shared `/tmp` or `%TEMP%`,
/// preventing upward config/hook discovery and unrelated temp-file access).
pub(crate) fn ensure_neutral_cwd() -> Result<PathBuf, String> {
    let base = resolve_state_dir()?;
    fs::create_dir_all(&base).map_err(|e| {
        format!(
            "failed creating private state dir '{}': {e}",
            base.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&base, fs::Permissions::from_mode(0o700));
    }

    let neutral = base.join("sandbox-cwd");
    if let Ok(meta) = fs::symlink_metadata(&neutral) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "refusing to use non-directory or symlink neutral cwd '{}'",
                neutral.display()
            ));
        }
    } else {
        fs::create_dir_all(&neutral)
            .map_err(|e| format!("failed creating neutral cwd '{}': {e}", neutral.display()))?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&neutral, fs::Permissions::from_mode(0o700));
    }

    let canon = fs::canonicalize(&neutral).unwrap_or(neutral);
    Ok(strip_windows_verbatim_prefix(&canon))
}

fn write_json_atomic(target_path: &Path, serialized: &str) -> Result<(), String> {
    if serialized.len() as u64 > MAX_STATE_FILE_BYTES {
        return Err(format!(
            "refusing to write state file '{}': serialized size ({} bytes) exceeds 32 MB safety limit",
            target_path.display(),
            serialized.len()
        ));
    }
    let parent = target_path
        .parent()
        .ok_or_else(|| "state path has no parent directory".to_string())?;
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating state dir '{}': {e}", parent.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    let file_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.json");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = if parent.as_os_str().is_empty() {
        PathBuf::from(tmp_name)
    } else {
        parent.join(tmp_name)
    };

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

    let mut last_err = None;
    for attempt in 0..4u32 {
        match fs::rename(&tmp_path, target_path) {
            Ok(()) => return Ok(()),
            Err(err)
                if cfg!(windows)
                    && err.kind() == std::io::ErrorKind::PermissionDenied
                    && attempt < 3 =>
            {
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(
                    25 * u64::from(attempt + 1),
                ));
            }
            Err(err) => {
                last_err = Some(err);
                break;
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    Err(format!(
        "failed atomically replacing '{}': {}",
        target_path.display(),
        last_err.map_or_else(|| "unknown error".to_string(), |e| e.to_string())
    ))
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
    fn persists_reviews_settled_ids_and_propagates_corrupt_state_error() {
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

        let reloaded = StateStore::open_in_dir(&tmp);
        assert_eq!(
            reloaded.settled_ids_for("/tmp/demo"),
            vec!["f-0123456789abcdef".to_string()]
        );

        // Corrupt state must return Err rather than silently wiping persisted data
        fs::write(store.path(), "{not valid json").unwrap();
        assert!(store.set_last_repo("/tmp/other").is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn gui_pr_store_persists_reduced_per_pr_state_and_wipes_on_delete() {
        let tmp = std::env::temp_dir().join(format!(
            "pruenzli-gui-store-test-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let store = GuiPrStore::open_in_dir(&tmp);
        let url = "https://github.com/HerrLapsus/pruenzli/pull/10";

        store
            .upsert_pr(url, "HerrLapsus/pruenzli", 10, Some("GUI PR".into()))
            .expect("upsert");

        let review = ReviewResult {
            id: "rev-pr-10".into(),
            created_at_unix: 1_700_000_000,
            target: ReviewTarget {
                repo_dir: String::new(),
                base_ref: "main".into(),
                pr_number: Some(10),
                pr_url: Some(url.into()),
                pr_title: Some("GUI PR Updated".into()),
                head_sha: None,
                committed_only: true,
            },
            bar: QualityBar::Standard,
            verdict: BarVerdict {
                kind: VerdictKind::NotReady,
                reason: "1 high".into(),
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

        assert!(store.set_pr_review(url, &review).expect("set_pr_review"));
        assert!(store
            .set_pr_finding_status(url, "f-does-not-exist", FindingStatus::Fixed)
            .expect("missing finding")
            .is_none());

        let updated = store
            .set_pr_finding_status(
                "https://github.com/herrlapsus/pruenzli/pull/10",
                "f-0123456789abcdef",
                FindingStatus::Fixed,
            )
            .expect("status")
            .expect("review");
        assert_eq!(updated.verdict.kind, VerdictKind::Ready);

        assert!(!store
            .append_pr_chat(url, "f-0123456789abcdef", &[])
            .expect("empty chat"));

        let huge = "a".repeat(MAX_CHAT_MESSAGE_BYTES + 1024);
        assert!(store
            .append_pr_chat(
                url,
                "f-0123456789abcdef",
                &[ChatMessage {
                    role: pruenzli_core::review::ChatRole::User,
                    content: huge,
                    runner_id: None,
                }],
            )
            .expect("chat"));
        assert!(store
            .append_pr_chat(
                url,
                "f-orphan",
                &[ChatMessage {
                    role: pruenzli_core::review::ChatRole::User,
                    content: "old thread".into(),
                    runner_id: None,
                }],
            )
            .expect("orphan chat"));

        assert!(store.set_pr_review(url, &review).expect("re-review"));
        let reloaded = GuiPrStore::open_in_dir(&tmp).load().expect("reload");
        assert_eq!(reloaded.prs.len(), 1);
        assert_eq!(reloaded.prs[0].title.as_deref(), Some("GUI PR Updated"));
        assert!(reloaded.prs[0]
            .finding_chats
            .contains_key("f-0123456789abcdef"));
        assert!(!reloaded.prs[0].finding_chats.contains_key("f-orphan"));
        assert!(reloaded.prs[0].finding_chats["f-0123456789abcdef"][0]
            .content
            .ends_with("...[truncated]"));

        assert!(store.delete_pr(url).expect("delete"));
        assert!(!store.set_pr_review(url, &review).expect("after delete"));
        assert!(!store
            .append_pr_chat(
                url,
                "f-0123456789abcdef",
                &[ChatMessage {
                    role: pruenzli_core::review::ChatRole::User,
                    content: "late".into(),
                    runner_id: None,
                }],
            )
            .expect("chat after delete"));
        let after_delete = GuiPrStore::open_in_dir(&tmp).load().expect("reload2");
        assert!(after_delete.prs.is_empty());

        fs::write(store.path(), r#"{"schema_version":0,"prs":[]}"#).unwrap();
        assert!(store.load().is_err());
        fs::write(store.path(), r#"{"schema_version":99,"prs":[]}"#).unwrap();
        assert!(store.load().is_err());
        fs::write(store.path(), "{bad json").unwrap();
        assert!(store
            .upsert_pr(url, "HerrLapsus/pruenzli", 10, None)
            .is_err());
        assert_eq!(fs::read_to_string(store.path()).unwrap(), "{bad json");

        let _ = fs::remove_dir_all(&tmp);
    }
}
