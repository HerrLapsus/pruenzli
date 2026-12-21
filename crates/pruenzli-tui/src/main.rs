//! Standalone in-process Rust TUI binary (`pruenzli-tui`, `INV-01`: thin UI over
//! `pruenzli-core` + `pruenzli-engine`, zero HTTP sidecar).

mod sanitize;
mod ui;

use crate::sanitize::build_osc52_sequence;
use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use pruenzli_core::config::parse_route_override;
use pruenzli_core::render::{format_finding_for_agent, format_pr_comment};
use pruenzli_core::review::{
    ChatMessage, ChatRole, Facet, Finding, FindingStatus, QualityBar, ReviewResult, RunnerKind,
};
use pruenzli_engine::editor::{launch_editor_from_tui, resolve_editor_plan, EditorPlan};
use pruenzli_engine::git::{load_repo_config, resolve_git_toplevel, validate_repo_dir};
use pruenzli_engine::github::{check_post_merge, publish_pr_comment, PostMergeStatus};
use pruenzli_engine::orchestrator::{
    chat_about_finding, run_review, ProgressEvent, ReviewRequest, DEFAULT_CONTEXT_BUDGET_BYTES,
    DEFAULT_DIFF_BUDGET_BYTES, DEFAULT_MAX_CONCURRENCY, DEFAULT_TIMEOUT_SECS,
};
use pruenzli_engine::proc::redact_secrets;
use pruenzli_engine::runner::{discover_runner_catalog, RunnerCatalogEntry};
use pruenzli_engine::store::StateStore;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;
use tokio::sync::mpsc;

const MAX_IN_MEMORY_REVIEWS: usize = 20;
const MAX_IN_MEMORY_CHAT_TURNS: usize = 40;

#[derive(Debug, PartialEq, Eq)]
enum TuiCliCmd {
    Help,
    Version,
    Run { repo: Option<String>, base: String },
}

/// Active launcher form field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherField {
    BaseRef,
    PrRef,
    Bar,
    Facets,
    Runners,
    Routes,
    Hint,
    AllowCustom,
}

impl LauncherField {
    const ORDER: [LauncherField; 8] = [
        LauncherField::BaseRef,
        LauncherField::PrRef,
        LauncherField::Bar,
        LauncherField::Facets,
        LauncherField::Runners,
        LauncherField::Routes,
        LauncherField::Hint,
        LauncherField::AllowCustom,
    ];

    fn next(self) -> Self {
        let idx = Self::ORDER.iter().position(|&f| f == self).unwrap_or(0);
        Self::ORDER[(idx + 1) % Self::ORDER.len()]
    }

    fn prev(self) -> Self {
        let idx = Self::ORDER.iter().position(|&f| f == self).unwrap_or(0);
        Self::ORDER[(idx + Self::ORDER.len() - 1) % Self::ORDER.len()]
    }
}

#[derive(Debug, Clone)]
pub struct LauncherForm {
    pub active: LauncherField,
    pub base_ref: String,
    pub pr_ref: String,
    pub bar: QualityBar,
    pub facets_csv: String,
    pub runners_csv: String,
    pub routes_spec: String,
    pub extra_hint: String,
    pub allow_custom_runners: bool,
}

#[derive(Debug, Clone)]
pub struct ChatModal {
    pub finding_id: String,
    pub runner_id: String,
    pub input: String,
    pub scroll_from_bottom: u16,
}

#[derive(Debug, Clone)]
pub struct PublishModal {
    pub repo_dir: String,
    pub pr_ref: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct PostMergeModal {
    pub target_input: String,
    pub loading: bool,
    pub active_req_id: u64,
    pub result: Option<PostMergeStatus>,
    pub error: Option<String>,
    pub scroll: u16,
}

#[derive(Debug, Clone)]
pub enum ModalState {
    None,
    Help,
    Launcher(LauncherForm),
    Chat(ChatModal),
    PublishConfirm(PublishModal),
    PostMerge(PostMergeModal),
    RepoSwitch(String),
}

enum StoreWriteOp {
    RecordReview(Box<ReviewResult>),
    SetFindingStatus {
        epoch: u64,
        repo_dir: String,
        review_id: String,
        finding_id: String,
        status: FindingStatus,
    },
    AppendChat {
        repo_dir: String,
        finding_id: String,
        messages: Vec<ChatMessage>,
    },
}

enum AppMsg {
    RepoLoaded {
        epoch: u64,
        repo_dir: String,
        reviews: Vec<ReviewResult>,
        settled_ids: Vec<String>,
        finding_chats: BTreeMap<String, Vec<ChatMessage>>,
        catalog: Vec<RunnerCatalogEntry>,
        default_bar: QualityBar,
        default_facets: Vec<Facet>,
        default_routes: String,
    },
    RepoLoadError {
        epoch: u64,
        error: String,
    },
    ReviewProgress {
        epoch: u64,
        event: ProgressEvent,
    },
    ReviewDone {
        epoch: u64,
        result: Result<ReviewResult, String>,
    },
    ChatDone {
        epoch: u64,
        origin_repo: String,
        finding_id: String,
        result: Result<ChatMessage, String>,
    },
    PublishDone {
        epoch: u64,
        result: Result<String, String>,
    },
    PostMergeDone {
        epoch: u64,
        req_id: u64,
        result: Result<PostMergeStatus, String>,
    },
    StatusSaved {
        epoch: u64,
        result: Result<Option<ReviewResult>, String>,
    },
    EditorPlanReady {
        epoch: u64,
        rel_path: String,
        result: Result<EditorPlan, String>,
    },
    EditorLaunched {
        epoch: u64,
        message: String,
    },
}

pub struct App {
    pub repo_dir: String,
    pub repo_epoch: u64,
    pub post_merge_req_seq: u64,
    pub default_base: String,
    pub default_bar: QualityBar,
    pub default_facets: Vec<Facet>,
    pub default_routes: String,
    pub reviews: Vec<ReviewResult>,
    pub active_review_idx: usize,
    pub settled_ids: Vec<String>,
    pub finding_chats: BTreeMap<String, Vec<ChatMessage>>,
    pub runner_catalog: Vec<RunnerCatalogEntry>,
    pub selected_idx: usize,
    pub detail_scroll: u16,
    pub facet_filter: Option<Facet>,
    pub runner_filter: Option<String>,
    pub consensus_only: bool,
    pub show_settled: bool,
    pub modal: ModalState,
    pub progress_line: Option<String>,
    pub status_message: String,
    pub review_running: bool,
    pub quit: bool,
    pub pending_terminal_editor: Option<(String, EditorPlan)>,
    pub pending_osc52: Option<String>,
    tx: mpsc::UnboundedSender<AppMsg>,
    rx: mpsc::UnboundedReceiver<AppMsg>,
    store_tx: mpsc::UnboundedSender<StoreWriteOp>,
    rt: tokio::runtime::Handle,
}

impl App {
    fn new(repo_dir: String, default_base: String, rt: tokio::runtime::Handle) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (store_tx, mut store_rx) = mpsc::unbounded_channel::<StoreWriteOp>();

        // Single serialized FIFO background worker for all `StateStore` writes so rapid
        // triage/review/chat writes can never reorder on disk.
        let status_tx = tx.clone();
        rt.spawn_blocking(move || {
            while let Some(op) = store_rx.blocking_recv() {
                let Ok(store) = StateStore::open_default() else {
                    if let StoreWriteOp::SetFindingStatus { epoch, .. } = op {
                        let _ = status_tx.send(AppMsg::StatusSaved {
                            epoch,
                            result: Err("could not open state store".to_string()),
                        });
                    }
                    continue;
                };
                match op {
                    StoreWriteOp::RecordReview(review) => {
                        let _ = store.record_review(&review);
                    }
                    StoreWriteOp::SetFindingStatus {
                        epoch,
                        repo_dir,
                        review_id,
                        finding_id,
                        status,
                    } => {
                        let res =
                            store.set_finding_status(&repo_dir, &review_id, &finding_id, status);
                        let _ = status_tx.send(AppMsg::StatusSaved { epoch, result: res });
                    }
                    StoreWriteOp::AppendChat {
                        repo_dir,
                        finding_id,
                        messages,
                    } => {
                        let _ = store.append_chat(&repo_dir, &finding_id, &messages);
                    }
                }
            }
        });

        Self {
            repo_dir,
            repo_epoch: 0,
            post_merge_req_seq: 0,
            default_base,
            default_bar: QualityBar::Standard,
            default_facets: Facet::default_facets(),
            default_routes: String::new(),
            reviews: Vec::new(),
            active_review_idx: 0,
            settled_ids: Vec::new(),
            finding_chats: BTreeMap::new(),
            runner_catalog: Vec::new(),
            selected_idx: 0,
            detail_scroll: 0,
            facet_filter: None,
            runner_filter: None,
            consensus_only: false,
            show_settled: false,
            modal: ModalState::None,
            progress_line: None,
            status_message: "Loading repository context...".to_string(),
            review_running: false,
            quit: false,
            pending_terminal_editor: None,
            pending_osc52: None,
            tx,
            rx,
            store_tx,
            rt,
        }
    }

    #[cfg(test)]
    fn new_detached(repo_dir: String, default_base: String, rt: tokio::runtime::Handle) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (store_tx, _store_rx) = mpsc::unbounded_channel::<StoreWriteOp>();
        Self {
            repo_dir,
            repo_epoch: 0,
            post_merge_req_seq: 0,
            default_base,
            default_bar: QualityBar::Standard,
            default_facets: Facet::default_facets(),
            default_routes: String::new(),
            reviews: Vec::new(),
            active_review_idx: 0,
            settled_ids: Vec::new(),
            finding_chats: BTreeMap::new(),
            runner_catalog: Vec::new(),
            selected_idx: 0,
            detail_scroll: 0,
            facet_filter: None,
            runner_filter: None,
            consensus_only: false,
            show_settled: false,
            modal: ModalState::None,
            progress_line: None,
            status_message: String::new(),
            review_running: false,
            quit: false,
            pending_terminal_editor: None,
            pending_osc52: None,
            tx,
            rx,
            store_tx,
            rt,
        }
    }

    pub fn repo_display_name(&self) -> &str {
        Path::new(&self.repo_dir)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&self.repo_dir)
    }

    pub fn active_review(&self) -> Option<&ReviewResult> {
        self.reviews.get(self.active_review_idx)
    }

    fn active_review_repo_dir(&self) -> String {
        self.active_review()
            .map(|r| r.target.repo_dir.clone())
            .unwrap_or_else(|| self.repo_dir.clone())
    }

    pub fn visible_findings(&self) -> Vec<&Finding> {
        let Some(review) = self.active_review() else {
            return Vec::new();
        };
        review
            .findings
            .iter()
            .filter(|f| self.show_settled || !f.status.is_settled())
            .filter(|f| self.facet_filter.is_none_or(|fac| f.facet == fac))
            .filter(|f| {
                self.runner_filter
                    .as_deref()
                    .is_none_or(|rid| f.sources.iter().any(|s| s.runner_id == rid))
            })
            .filter(|f| !self.consensus_only || f.agreement_count >= 2)
            .collect()
    }

    pub fn selected_finding(&self) -> Option<&Finding> {
        let vis = self.visible_findings();
        vis.get(self.selected_idx.min(vis.len().saturating_sub(1)))
            .copied()
    }

    pub fn chat_for_finding(&self, finding_id: &str) -> &[ChatMessage] {
        self.finding_chats
            .get(finding_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn clamp_selection(&mut self) {
        let len = self.visible_findings().len();
        if len == 0 {
            self.selected_idx = 0;
        } else if self.selected_idx >= len {
            self.selected_idx = len - 1;
        }
    }

    fn trigger_repo_load(&mut self, target_repo: Option<String>) {
        self.repo_epoch = self.repo_epoch.wrapping_add(1);
        let epoch = self.repo_epoch;
        self.review_running = false;
        self.progress_line = None;
        self.status_message = match &target_repo {
            Some(p) => format!("Loading repository '{p}'..."),
            None => "Loading last repository...".to_string(),
        };
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let res = load_repo_bundle(epoch, target_repo).await;
            match res {
                Ok(msg) => {
                    let _ = tx.send(msg);
                }
                Err(err) => {
                    let _ = tx.send(AppMsg::RepoLoadError {
                        epoch,
                        error: redact_secrets(&err),
                    });
                }
            }
        });
    }

    fn drain_messages(&mut self) -> bool {
        let mut changed = false;
        while let Ok(msg) = self.rx.try_recv() {
            changed = true;
            match msg {
                AppMsg::RepoLoaded {
                    epoch,
                    repo_dir,
                    reviews,
                    settled_ids,
                    finding_chats,
                    catalog,
                    default_bar,
                    default_facets,
                    default_routes,
                } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    self.repo_dir = repo_dir;
                    self.reviews = reviews;
                    self.reviews.truncate(MAX_IN_MEMORY_REVIEWS);
                    self.active_review_idx = 0;
                    self.settled_ids = settled_ids;
                    self.finding_chats = finding_chats;
                    self.runner_catalog = catalog;
                    self.default_bar = default_bar;
                    self.default_facets = default_facets;
                    self.default_routes = default_routes;
                    self.selected_idx = 0;
                    self.detail_scroll = 0;
                    self.facet_filter = None;
                    self.runner_filter = None;
                    self.consensus_only = false;
                    self.modal = ModalState::None;
                    self.status_message = format!(
                        "Loaded '{}' ({} review(s), {} settled ID(s)).",
                        self.repo_display_name(),
                        self.reviews.len(),
                        self.settled_ids.len()
                    );
                }
                AppMsg::RepoLoadError { epoch, error } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    self.status_message = format!("Repo error: {error}");
                }
                AppMsg::ReviewProgress { epoch, event } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    match event {
                        ProgressEvent::LoadingDiff => {
                            self.progress_line = Some("Loading diff...".to_string());
                        }
                        ProgressEvent::PlanReady {
                            total_slots,
                            diff_files,
                        } => {
                            self.progress_line =
                                Some(format!("0/{total_slots} slots ({diff_files} files)"));
                        }
                        ProgressEvent::SlotStarted { facet, runner_id } => {
                            self.status_message = format!("Running {facet} on {runner_id}...");
                        }
                        ProgressEvent::SlotFinished {
                            facet,
                            runner_id,
                            findings_count,
                            error,
                            completed,
                            total,
                        } => {
                            self.progress_line = Some(format!("{completed}/{total} slots"));
                            if let Some(e) = error {
                                self.status_message = format!("{facet}/{runner_id} failed: {e}");
                            } else {
                                self.status_message =
                                    format!("{facet}/{runner_id}: {findings_count} finding(s)");
                            }
                        }
                        ProgressEvent::Done => {
                            self.progress_line = None;
                        }
                    }
                }
                AppMsg::ReviewDone { epoch, result } => {
                    match result {
                        Ok(review) => {
                            // Always persist completed review under its own `target.repo_dir`.
                            let _ = self
                                .store_tx
                                .send(StoreWriteOp::RecordReview(Box::new(review.clone())));

                            if epoch != self.repo_epoch {
                                continue;
                            }
                            self.review_running = false;
                            self.progress_line = None;
                            let count = review.findings.len();
                            let verdict = review.verdict.kind.as_str().to_uppercase();
                            self.reviews.retain(|r| r.id != review.id);
                            self.reviews.insert(0, review);
                            self.reviews.truncate(MAX_IN_MEMORY_REVIEWS);
                            self.active_review_idx = 0;
                            self.selected_idx = 0;
                            self.detail_scroll = 0;
                            self.status_message =
                                format!("Review finished: {verdict} ({count} finding(s)).");
                        }
                        Err(err) => {
                            if epoch != self.repo_epoch {
                                continue;
                            }
                            self.review_running = false;
                            self.progress_line = None;
                            self.status_message = format!("Review failed: {err}");
                        }
                    }
                }
                AppMsg::ChatDone {
                    epoch,
                    origin_repo,
                    finding_id,
                    result,
                } => match result {
                    Ok(msg) => {
                        // Always persist under the originating repository, NEVER `self.repo_dir`.
                        let _ = self.store_tx.send(StoreWriteOp::AppendChat {
                            repo_dir: origin_repo,
                            finding_id: finding_id.clone(),
                            messages: vec![msg.clone()],
                        });
                        if epoch != self.repo_epoch {
                            continue;
                        }
                        let turns = self.finding_chats.entry(finding_id).or_default();
                        turns.push(msg);
                        if turns.len() > MAX_IN_MEMORY_CHAT_TURNS {
                            let drop_n = turns.len() - MAX_IN_MEMORY_CHAT_TURNS;
                            turns.drain(..drop_n);
                        }
                        if let ModalState::Chat(chat) = &mut self.modal {
                            chat.scroll_from_bottom = 0;
                        }
                        self.status_message = "Chat reply received.".to_string();
                    }
                    Err(err) => {
                        if epoch != self.repo_epoch {
                            continue;
                        }
                        self.status_message = format!("Chat failed: {err}");
                    }
                },
                AppMsg::PublishDone { epoch, result } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    match result {
                        Ok(url) => self.status_message = format!("Published to PR: {url}"),
                        Err(err) => self.status_message = format!("Publish failed: {err}"),
                    }
                }
                AppMsg::PostMergeDone {
                    epoch,
                    req_id,
                    result,
                } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    if let ModalState::PostMerge(pm) = &mut self.modal {
                        if pm.active_req_id != req_id {
                            continue;
                        }
                        pm.loading = false;
                        match result {
                            Ok(status) => {
                                pm.error = None;
                                pm.result = Some(status);
                            }
                            Err(err) => {
                                pm.error = Some(err);
                            }
                        }
                    }
                }
                AppMsg::StatusSaved { epoch, result } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    match result {
                        Ok(Some(updated)) => {
                            if let Some(slot) = self.reviews.iter_mut().find(|r| r.id == updated.id)
                            {
                                *slot = updated.clone();
                            }
                            self.settled_ids = updated.settled_ids;
                            self.clamp_selection();
                        }
                        Ok(None) => {}
                        Err(err) => {
                            self.status_message = format!("Save warning: {}", redact_secrets(&err));
                        }
                    }
                }
                AppMsg::EditorPlanReady {
                    epoch,
                    rel_path,
                    result,
                } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    match result {
                        Ok(plan) => {
                            if plan.is_terminal_editor {
                                self.pending_terminal_editor = Some((rel_path, plan));
                            } else {
                                // Spawn GUI editor off the UI event loop thread.
                                let tx = self.tx.clone();
                                let prog = plan.program.clone();
                                self.rt.spawn_blocking(move || {
                                    let message = match launch_editor_from_tui(&plan) {
                                        Ok(()) => format!("Opened {rel_path} in {prog}."),
                                        Err(err) => {
                                            format!("Editor error: {}", redact_secrets(&err))
                                        }
                                    };
                                    let _ = tx.send(AppMsg::EditorLaunched { epoch, message });
                                });
                            }
                        }
                        Err(err) => {
                            self.status_message = format!("Editor error: {}", redact_secrets(&err));
                        }
                    }
                }
                AppMsg::EditorLaunched { epoch, message } => {
                    if epoch == self.repo_epoch {
                        self.status_message = message;
                    }
                }
            }
        }
        changed
    }

    /// Process one key event; returns `true` only when UI state changed (preventing redundant
    /// Windows Release-event redraws).
    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        if key.code == KeyCode::Char('c') && is_ctrl_only(key.modifiers) {
            self.quit = true;
            return true;
        }

        match &self.modal {
            ModalState::None => self.handle_main_key(key),
            ModalState::Help => {
                if key.kind == KeyEventKind::Press
                    && matches!(
                        key.code,
                        KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q')
                    )
                {
                    self.modal = ModalState::None;
                    true
                } else {
                    false
                }
            }
            ModalState::Launcher(_) => self.handle_launcher_key(key),
            ModalState::Chat(_) => self.handle_chat_key(key),
            ModalState::PublishConfirm(_) => self.handle_publish_key(key),
            ModalState::PostMerge(_) => self.handle_post_merge_key(key),
            ModalState::RepoSwitch(_) => self.handle_repo_switch_key(key),
        }
    }

    fn handle_main_key(&mut self, key: KeyEvent) -> bool {
        // Ignore Ctrl/Alt chords so Ctrl+d / Alt+e don't accidentally fire single-key commands.
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return false;
        }

        let is_repeat = key.kind == KeyEventKind::Repeat;
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                let len = self.visible_findings().len();
                if len > 0 {
                    let prev = self.selected_idx;
                    self.selected_idx = (self.selected_idx + 1).min(len - 1);
                    if self.selected_idx != prev {
                        self.detail_scroll = 0;
                        return true;
                    }
                }
                false
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.clamp_selection();
                let prev = self.selected_idx;
                self.selected_idx = self.selected_idx.saturating_sub(1);
                if self.selected_idx != prev {
                    self.detail_scroll = 0;
                    true
                } else {
                    false
                }
            }
            KeyCode::Char('J') | KeyCode::PageDown => {
                self.detail_scroll = self.detail_scroll.saturating_add(6);
                true
            }
            KeyCode::Char('K') | KeyCode::PageUp => {
                let prev = self.detail_scroll;
                self.detail_scroll = self.detail_scroll.saturating_sub(6);
                self.detail_scroll != prev
            }
            // Non-nav actions must ignore Repeat to prevent accidental storms on held keys.
            _ if is_repeat => false,
            KeyCode::Char('q') => {
                self.quit = true;
                true
            }
            KeyCode::Char('?') => {
                self.modal = ModalState::Help;
                true
            }
            KeyCode::Char('f') => {
                self.facet_filter = match self.facet_filter {
                    None => Some(Facet::ALL[0]),
                    Some(cur) => {
                        let idx = Facet::ALL.iter().position(|&f| f == cur).unwrap_or(0);
                        Facet::ALL.get(idx + 1).copied()
                    }
                };
                self.selected_idx = 0;
                self.detail_scroll = 0;
                true
            }
            KeyCode::Char('m') => {
                let runners: Vec<String> = self
                    .active_review()
                    .map(|r| r.runners.clone())
                    .unwrap_or_default();
                if !runners.is_empty() {
                    self.runner_filter = match &self.runner_filter {
                        None => Some(runners[0].clone()),
                        Some(cur) => {
                            let idx = runners.iter().position(|r| r == cur);
                            idx.and_then(|i| runners.get(i + 1).cloned())
                        }
                    };
                    self.selected_idx = 0;
                    self.detail_scroll = 0;
                    true
                } else {
                    false
                }
            }
            KeyCode::Char('g') => {
                self.consensus_only = !self.consensus_only;
                self.selected_idx = 0;
                self.detail_scroll = 0;
                true
            }
            KeyCode::Char('h') => {
                self.show_settled = !self.show_settled;
                self.selected_idx = 0;
                self.detail_scroll = 0;
                true
            }
            KeyCode::Char('r') => {
                if !self.reviews.is_empty() {
                    self.active_review_idx = (self.active_review_idx + 1) % self.reviews.len();
                    self.selected_idx = 0;
                    self.detail_scroll = 0;
                    true
                } else {
                    false
                }
            }
            KeyCode::Char('a') => {
                self.set_selected_status(FindingStatus::Accepted);
                true
            }
            KeyCode::Char('d') => {
                self.set_selected_status(FindingStatus::Dismissed);
                true
            }
            KeyCode::Char('x') => {
                self.set_selected_status(FindingStatus::Fixed);
                true
            }
            KeyCode::Char('o') => {
                self.set_selected_status(FindingStatus::Open);
                true
            }
            KeyCode::Char('y') => {
                if let Some(finding) = self.selected_finding() {
                    let fid = finding.id.clone();
                    let repo_dir = self.active_review_repo_dir();
                    let payload = format_finding_for_agent(finding, Some(&repo_dir));
                    self.pending_osc52 = Some(build_osc52_sequence(&payload));
                    self.status_message =
                        format!("Copied finding '{fid}' for coding agent (OSC 52).");
                    true
                } else {
                    false
                }
            }
            KeyCode::Char('e') => {
                if let Some(finding) = self.selected_finding() {
                    if let Some(path) = finding.path.clone() {
                        let line = finding.line;
                        let repo_dir = self.active_review_repo_dir();
                        let epoch = self.repo_epoch;
                        let tx = self.tx.clone();
                        self.status_message = format!("Resolving $EDITOR for {path}...");
                        self.rt.spawn_blocking(move || {
                            let res = resolve_editor_plan(Path::new(&repo_dir), &path, line, None);
                            let _ = tx.send(AppMsg::EditorPlanReady {
                                epoch,
                                rel_path: path,
                                result: res,
                            });
                        });
                    } else {
                        self.status_message =
                            "Selected finding has no file path to open in $EDITOR.".to_string();
                    }
                    true
                } else {
                    false
                }
            }
            KeyCode::Char('c') => {
                if let Some(finding) = self.selected_finding() {
                    let default_runner = self
                        .runner_catalog
                        .iter()
                        .find(|r| r.configured && r.kind != RunnerKind::CustomCli)
                        .map(|r| r.id.clone())
                        .unwrap_or_else(|| "claude".to_string());
                    self.modal = ModalState::Chat(ChatModal {
                        finding_id: finding.id.clone(),
                        runner_id: default_runner,
                        input: String::new(),
                        scroll_from_bottom: 0,
                    });
                } else {
                    self.status_message = "Select a finding first to chat about it.".to_string();
                }
                true
            }
            KeyCode::Char('P') => {
                if let Some(finding) = self.selected_finding() {
                    let repo_dir = self.active_review_repo_dir();
                    let pr_prefill = self
                        .active_review()
                        .and_then(|r| r.target.pr_number.map(|n| n.to_string()))
                        .unwrap_or_default();
                    let body = format_pr_comment(finding);
                    self.modal = ModalState::PublishConfirm(PublishModal {
                        repo_dir,
                        pr_ref: pr_prefill,
                        body,
                    });
                } else {
                    self.status_message = "Select a finding first to publish.".to_string();
                }
                true
            }
            KeyCode::Char('n') => {
                let configured_runners: Vec<String> = self
                    .runner_catalog
                    .iter()
                    .filter(|r| r.configured && r.kind != RunnerKind::CustomCli)
                    .take(1)
                    .map(|r| r.id.clone())
                    .collect();
                let facets_csv = self
                    .default_facets
                    .iter()
                    .map(|f| f.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                self.modal = ModalState::Launcher(LauncherForm {
                    active: LauncherField::BaseRef,
                    base_ref: self.default_base.clone(),
                    pr_ref: String::new(),
                    bar: self.default_bar,
                    facets_csv,
                    runners_csv: if configured_runners.is_empty() {
                        "claude".to_string()
                    } else {
                        configured_runners.join(",")
                    },
                    routes_spec: self.default_routes.clone(),
                    extra_hint: String::new(),
                    allow_custom_runners: false,
                });
                true
            }
            KeyCode::Char('W') => {
                self.modal = ModalState::RepoSwitch(self.repo_dir.clone());
                true
            }
            KeyCode::Char('p') => {
                let default_target = self
                    .active_review()
                    .and_then(|r| r.target.pr_number.map(|n| n.to_string()))
                    .unwrap_or_else(|| "HEAD".to_string());
                self.modal = ModalState::PostMerge(PostMergeModal {
                    target_input: default_target,
                    loading: false,
                    active_req_id: 0,
                    result: None,
                    error: None,
                    scroll: 0,
                });
                true
            }
            _ => false,
        }
    }

    fn set_selected_status(&mut self, status: FindingStatus) {
        let Some((review_id, origin_repo, finding_id)) = self.active_review().and_then(|r| {
            self.selected_finding()
                .map(|f| (r.id.clone(), r.target.repo_dir.clone(), f.id.clone()))
        }) else {
            return;
        };

        if let Some(review) = self.reviews.get_mut(self.active_review_idx) {
            if let Some(f) = review.findings.iter_mut().find(|f| f.id == finding_id) {
                f.status = status;
            }
        }
        self.clamp_selection();
        self.detail_scroll = 0;
        self.status_message = format!("Marked '{}' as {}.", finding_id, status.as_str());

        let _ = self.store_tx.send(StoreWriteOp::SetFindingStatus {
            epoch: self.repo_epoch,
            repo_dir: origin_repo,
            review_id,
            finding_id,
            status,
        });
    }

    fn handle_launcher_key(&mut self, key: KeyEvent) -> bool {
        let ModalState::Launcher(form) = &mut self.modal else {
            return false;
        };
        let is_repeat = key.kind == KeyEventKind::Repeat;
        match key.code {
            KeyCode::Esc => {
                self.modal = ModalState::None;
                true
            }
            KeyCode::Tab | KeyCode::Down => {
                form.active = form.active.next();
                true
            }
            KeyCode::BackTab | KeyCode::Up => {
                form.active = form.active.prev();
                true
            }
            KeyCode::Char(' ') if form.active == LauncherField::Bar && !is_repeat => {
                form.bar = match form.bar {
                    QualityBar::Lenient => QualityBar::Standard,
                    QualityBar::Standard => QualityBar::Strict,
                    QualityBar::Strict => QualityBar::Lenient,
                };
                true
            }
            KeyCode::Char(' ') if form.active == LauncherField::AllowCustom && !is_repeat => {
                form.allow_custom_runners = !form.allow_custom_runners;
                true
            }
            KeyCode::Enter if !is_repeat => {
                let form_clone = form.clone();
                self.modal = ModalState::None;
                self.launch_review(form_clone);
                true
            }
            KeyCode::Backspace => {
                if let Some(buf) = active_launcher_buf(form) {
                    buf.pop();
                    true
                } else {
                    false
                }
            }
            KeyCode::Char(c) if is_printable_input(key.modifiers, c) => {
                if let Some(buf) = active_launcher_buf(form) {
                    buf.push(c);
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn launch_review(&mut self, form: LauncherForm) {
        if self.review_running {
            self.status_message = "A review is already running.".to_string();
            return;
        }
        let facets = if form.facets_csv.trim().is_empty() {
            None
        } else {
            match form
                .facets_csv
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(Facet::parse)
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(v) if !v.is_empty() => Some(v),
                Ok(_) => None,
                Err(err) => {
                    self.status_message = format!("Invalid facets: {err}");
                    return;
                }
            }
        };

        let runners: Vec<String> = form
            .runners_csv
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();

        let mut route_overrides: BTreeMap<Facet, Vec<String>> = BTreeMap::new();
        for part in form
            .routes_spec
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match parse_route_override(part) {
                Ok((f, rs)) => route_overrides.entry(f).or_default().extend(rs),
                Err(err) => {
                    self.status_message = format!("Invalid route override: {err}");
                    return;
                }
            }
        }

        let extra_hints = if form.extra_hint.trim().is_empty() {
            Vec::new()
        } else {
            vec![form.extra_hint.trim().to_string()]
        };

        let req = ReviewRequest {
            repo_dir: self.repo_dir.clone(),
            base_ref: if form.base_ref.trim().is_empty() {
                "main".to_string()
            } else {
                form.base_ref.trim().to_string()
            },
            pr_ref: Some(form.pr_ref.trim().to_string()).filter(|s| !s.is_empty()),
            committed_only: false,
            facets,
            runners,
            route_overrides,
            extra_hints,
            bar: Some(form.bar),
            settled_ids: self.settled_ids.clone(),
            allow_custom_runners: form.allow_custom_runners,
            diff_budget_bytes: DEFAULT_DIFF_BUDGET_BYTES,
            context_budget_bytes: DEFAULT_CONTEXT_BUDGET_BYTES,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        };

        self.review_running = true;
        self.progress_line = Some("Starting review...".to_string());
        self.status_message = "Launching parallel review...".to_string();

        let epoch = self.repo_epoch;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let (ptx, mut prx) = mpsc::unbounded_channel();
            let forward_tx = tx.clone();
            let fwd = tokio::spawn(async move {
                while let Some(event) = prx.recv().await {
                    let _ = forward_tx.send(AppMsg::ReviewProgress { epoch, event });
                }
            });
            let res = run_review(req, Some(ptx)).await;
            let _ = fwd.await;
            let _ = tx.send(AppMsg::ReviewDone {
                epoch,
                result: res.map_err(|e| redact_secrets(&e)),
            });
        });
    }

    fn handle_chat_key(&mut self, key: KeyEvent) -> bool {
        let ModalState::Chat(chat) = &mut self.modal else {
            return false;
        };
        let is_repeat = key.kind == KeyEventKind::Repeat;
        match key.code {
            KeyCode::Esc => {
                self.modal = ModalState::None;
                true
            }
            KeyCode::Up => {
                chat.scroll_from_bottom = chat.scroll_from_bottom.saturating_add(1);
                true
            }
            KeyCode::Down => {
                chat.scroll_from_bottom = chat.scroll_from_bottom.saturating_sub(1);
                true
            }
            KeyCode::PageUp => {
                chat.scroll_from_bottom = chat.scroll_from_bottom.saturating_add(6);
                true
            }
            KeyCode::PageDown => {
                chat.scroll_from_bottom = chat.scroll_from_bottom.saturating_sub(6);
                true
            }
            KeyCode::Tab if !is_repeat => {
                // Only cycle official built-in runners since chat keeps `allow_custom_runners = false`.
                let ids: Vec<&str> = self
                    .runner_catalog
                    .iter()
                    .filter(|r| r.kind != RunnerKind::CustomCli)
                    .map(|r| r.id.as_str())
                    .collect();
                if !ids.is_empty() {
                    let idx = ids
                        .iter()
                        .position(|&id| id == chat.runner_id)
                        .map_or(0, |i| (i + 1) % ids.len());
                    chat.runner_id = ids[idx].to_string();
                    return true;
                }
                false
            }
            KeyCode::Backspace => {
                chat.input.pop();
                true
            }
            KeyCode::Enter if !is_repeat => {
                let question = chat.input.trim().to_string();
                if question.is_empty() {
                    return false;
                }
                let finding_id = chat.finding_id.clone();
                let runner_id = chat.runner_id.clone();
                chat.input.clear();
                chat.scroll_from_bottom = 0;

                let Some(review) = self.active_review().cloned() else {
                    return true;
                };
                let origin_repo = review.target.repo_dir.clone();
                let user_msg = ChatMessage {
                    role: ChatRole::User,
                    content: question.clone(),
                    runner_id: None,
                };
                let history = self.finding_chats.entry(finding_id.clone()).or_default();
                let prior_history = history.clone();
                history.push(user_msg.clone());
                if history.len() > MAX_IN_MEMORY_CHAT_TURNS {
                    let drop_n = history.len() - MAX_IN_MEMORY_CHAT_TURNS;
                    history.drain(..drop_n);
                }

                let _ = self.store_tx.send(StoreWriteOp::AppendChat {
                    repo_dir: origin_repo.clone(),
                    finding_id: finding_id.clone(),
                    messages: vec![user_msg],
                });

                self.status_message = format!("Asking {runner_id}...");
                let epoch = self.repo_epoch;
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    let res = chat_about_finding(
                        &review,
                        &finding_id,
                        &runner_id,
                        &prior_history,
                        &question,
                        false,
                        120,
                    )
                    .await;
                    let _ = tx.send(AppMsg::ChatDone {
                        epoch,
                        origin_repo,
                        finding_id,
                        result: res.map_err(|e| redact_secrets(&e)),
                    });
                });
                true
            }
            KeyCode::Char(c) if is_printable_input(key.modifiers, c) => {
                chat.input.push(c);
                true
            }
            _ => false,
        }
    }

    fn handle_publish_key(&mut self, key: KeyEvent) -> bool {
        let ModalState::PublishConfirm(modal) = &mut self.modal else {
            return false;
        };
        let is_repeat = key.kind == KeyEventKind::Repeat;
        match key.code {
            KeyCode::Esc => {
                self.modal = ModalState::None;
                true
            }
            KeyCode::Char('s') if is_ctrl_only(key.modifiers) && !is_repeat => {
                let pr_ref = modal.pr_ref.trim().to_string();
                let body = modal.body.clone();
                let repo = modal.repo_dir.clone();
                if pr_ref.is_empty() {
                    self.status_message = "Enter a GitHub PR number or URL first.".to_string();
                    return true;
                }
                self.modal = ModalState::None;
                self.status_message = format!("Publishing confirmed comment to PR {pr_ref}...");
                let epoch = self.repo_epoch;
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    let res = publish_pr_comment(Path::new(&repo), &pr_ref, &body, true, 60).await;
                    let _ = tx.send(AppMsg::PublishDone {
                        epoch,
                        result: res.map_err(|e| redact_secrets(&e)),
                    });
                });
                true
            }
            KeyCode::Backspace => {
                modal.pr_ref.pop();
                true
            }
            KeyCode::Char(c) if is_printable_input(key.modifiers, c) => {
                modal.pr_ref.push(c);
                true
            }
            _ => false,
        }
    }

    fn handle_post_merge_key(&mut self, key: KeyEvent) -> bool {
        let ModalState::PostMerge(pm) = &mut self.modal else {
            return false;
        };
        let is_repeat = key.kind == KeyEventKind::Repeat;
        match key.code {
            KeyCode::Esc => {
                self.modal = ModalState::None;
                true
            }
            KeyCode::Up => {
                pm.scroll = pm.scroll.saturating_sub(1);
                true
            }
            KeyCode::Down => {
                pm.scroll = pm.scroll.saturating_add(1);
                true
            }
            KeyCode::PageUp => {
                pm.scroll = pm.scroll.saturating_sub(8);
                true
            }
            KeyCode::PageDown => {
                pm.scroll = pm.scroll.saturating_add(8);
                true
            }
            KeyCode::Backspace => {
                pm.target_input.pop();
                true
            }
            KeyCode::Enter if !is_repeat => {
                if pm.loading {
                    return false;
                }
                let target = pm.target_input.trim().to_string();
                if target.is_empty() {
                    return false;
                }
                self.post_merge_req_seq = self.post_merge_req_seq.wrapping_add(1);
                let req_id = self.post_merge_req_seq;
                pm.loading = true;
                pm.active_req_id = req_id;
                pm.error = None;
                pm.scroll = 0;
                let repo = self.repo_dir.clone();
                let epoch = self.repo_epoch;
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    let res = check_post_merge(Path::new(&repo), &target, 60).await;
                    let _ = tx.send(AppMsg::PostMergeDone {
                        epoch,
                        req_id,
                        result: res.map_err(|e| redact_secrets(&e)),
                    });
                });
                true
            }
            KeyCode::Char(c) if is_printable_input(key.modifiers, c) => {
                pm.target_input.push(c);
                true
            }
            _ => false,
        }
    }

    fn handle_repo_switch_key(&mut self, key: KeyEvent) -> bool {
        let ModalState::RepoSwitch(buf) = &mut self.modal else {
            return false;
        };
        let is_repeat = key.kind == KeyEventKind::Repeat;
        match key.code {
            KeyCode::Esc => {
                self.modal = ModalState::None;
                true
            }
            KeyCode::Backspace => {
                buf.pop();
                true
            }
            KeyCode::Enter if !is_repeat => {
                let target = buf.trim().to_string();
                if !target.is_empty() {
                    self.modal = ModalState::None;
                    self.trigger_repo_load(Some(target));
                    return true;
                }
                false
            }
            KeyCode::Char(c) if is_printable_input(key.modifiers, c) => {
                buf.push(c);
                true
            }
            _ => false,
        }
    }
}

fn active_launcher_buf(form: &mut LauncherForm) -> Option<&mut String> {
    match form.active {
        LauncherField::BaseRef => Some(&mut form.base_ref),
        LauncherField::PrRef => Some(&mut form.pr_ref),
        LauncherField::Facets => Some(&mut form.facets_csv),
        LauncherField::Runners => Some(&mut form.runners_csv),
        LauncherField::Routes => Some(&mut form.routes_spec),
        LauncherField::Hint => Some(&mut form.extra_hint),
        LauncherField::Bar | LauncherField::AllowCustom => None,
    }
}

/// True for `Ctrl+<key>` WITHOUT `Alt` (so Windows AltGr `CONTROL|ALT` never triggers Ctrl chords).
fn is_ctrl_only(modifiers: KeyModifiers) -> bool {
    modifiers.contains(KeyModifiers::CONTROL) && !modifiers.contains(KeyModifiers::ALT)
}

/// Accept printable characters including Windows AltGr combinations (`CONTROL | ALT`), rejecting
/// control characters and `SUPER`/`META` shortcuts.
fn is_printable_input(modifiers: KeyModifiers, ch: char) -> bool {
    if ch.is_control() || modifiers.intersects(KeyModifiers::SUPER | KeyModifiers::META) {
        return false;
    }
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    let alt = modifiers.contains(KeyModifiers::ALT);
    (!ctrl && !alt) || (ctrl && alt)
}

async fn load_repo_bundle(epoch: u64, requested_repo: Option<String>) -> Result<AppMsg, String> {
    let resolved_input = tokio::task::spawn_blocking(move || match requested_repo {
        Some(p) => p,
        None => StateStore::open_default()
            .ok()
            .and_then(|s| s.load().ok())
            .and_then(|st| st.last_repo_dir)
            .filter(|p| Path::new(p).is_dir())
            .unwrap_or_else(|| ".".to_string()),
    })
    .await
    .map_err(|e| format!("initial repo lookup failed: {e}"))?;

    let dir = tokio::task::spawn_blocking(move || validate_repo_dir(&resolved_input))
        .await
        .map_err(|e| format!("repo validation failed: {e}"))??;
    let toplevel = resolve_git_toplevel(&dir, 15).await.unwrap_or(dir);
    let key = toplevel.to_string_lossy().into_owned();

    tokio::task::spawn_blocking(move || {
        let cfg = load_repo_config(&toplevel).unwrap_or_default();
        let catalog = discover_runner_catalog(&cfg.custom_runners);
        let default_routes = cfg
            .facet_routes
            .iter()
            .map(|(f, rs)| format!("{}={}", f.as_str(), rs.join("+")))
            .collect::<Vec<_>>()
            .join(";");

        let (reviews, settled_ids, finding_chats) = match StateStore::open_default() {
            Ok(store) => {
                let _ = store.set_last_repo(&key);
                let state = store.load().unwrap_or_default();
                if let Some(mem) = state.repos.get(&key) {
                    (
                        mem.reviews.clone(),
                        mem.settled_ids.clone(),
                        mem.finding_chats.clone(),
                    )
                } else {
                    (Vec::new(), Vec::new(), BTreeMap::new())
                }
            }
            Err(_) => (Vec::new(), Vec::new(), BTreeMap::new()),
        };

        Ok(AppMsg::RepoLoaded {
            epoch,
            repo_dir: key,
            reviews,
            settled_ids,
            finding_chats,
            catalog,
            default_bar: cfg.bar,
            default_facets: cfg.facets,
            default_routes,
        })
    })
    .await
    .map_err(|e| format!("repo loader task failed: {e}"))?
}

/// RAII terminal guard restoring raw mode, alternate screen, and cursor visibility on drop.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(err) = execute!(io::stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        Ok(Self)
    }

    fn suspend(&self) -> io::Result<()> {
        let r1 = disable_raw_mode();
        let r2 = execute!(io::stdout(), LeaveAlternateScreen, Show);
        r1.and(r2)
    }

    fn resume(&self) -> io::Result<()> {
        enable_raw_mode()?;
        if let Err(err) = execute!(io::stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
    }
}

fn parse_tui_args(args: &[String]) -> Result<TuiCliCmd, String> {
    let mut repo: Option<String> = None;
    let mut base = "main".to_string();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" | "help" => return Ok(TuiCliCmd::Help),
            "-V" | "--version" | "version" => return Ok(TuiCliCmd::Version),
            "--repo" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --repo".to_string())?;
                if val.starts_with('-') {
                    return Err(format!("missing value for --repo (got '{val}')"));
                }
                repo = Some(val.clone());
            }
            "--base" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --base".to_string())?;
                if val.starts_with('-') {
                    return Err(format!("missing value for --base (got '{val}')"));
                }
                base = val.clone();
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
        i += 1;
    }
    Ok(TuiCliCmd::Run { repo, base })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match parse_tui_args(&args) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err}\nRun `pruenzli-tui --help` for usage.");
            return ExitCode::from(1);
        }
    };

    match cmd {
        TuiCliCmd::Help => {
            println!(
                "pruenzli-tui {} — Standalone in-process Rust TUI\n\nUSAGE:\n  pruenzli-tui [--repo <dir>] [--base <ref>]\n\nPress [?] inside the TUI for keybindings.",
                pruenzli_core::APP_VERSION
            );
            return ExitCode::SUCCESS;
        }
        TuiCliCmd::Version => {
            println!("pruenzli-tui {}", pruenzli_core::APP_VERSION);
            return ExitCode::SUCCESS;
        }
        TuiCliCmd::Run { repo, base } => {
            if let Err(err) = run_tui(repo, base) {
                eprintln!("error: {}", redact_secrets(&err));
                return ExitCode::from(1);
            }
        }
    }
    ExitCode::SUCCESS
}

fn run_tui(repo_override: Option<String>, base: String) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed creating Tokio runtime: {e}"))?;

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
        prev_hook(info);
    }));

    let guard = TerminalGuard::enter().map_err(|e| format!("failed entering TUI mode: {e}"))?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal =
        Terminal::new(backend).map_err(|e| format!("failed creating terminal: {e}"))?;

    let initial_label = repo_override.clone().unwrap_or_else(|| ".".to_string());
    let mut app = App::new(initial_label, base, rt.handle().clone());
    app.trigger_repo_load(repo_override);

    let mut dirty = true;

    while !app.quit {
        if app.drain_messages() {
            dirty = true;
        }

        if let Some(osc) = app.pending_osc52.take() {
            let mut stdout = io::stdout();
            if let Err(err) = stdout
                .write_all(osc.as_bytes())
                .and_then(|_| stdout.flush())
            {
                app.status_message = format!("Clipboard write error: {err}");
                dirty = true;
            }
        }

        if let Some((rel_path, plan)) = app.pending_terminal_editor.take() {
            if let Err(err) = guard.suspend() {
                app.status_message = format!("Could not suspend terminal for $EDITOR: {err}");
                dirty = true;
            } else {
                let res = launch_editor_from_tui(&plan);
                guard
                    .resume()
                    .map_err(|e| format!("failed restoring TUI after $EDITOR: {e}"))?;
                terminal
                    .clear()
                    .map_err(|e| format!("failed clearing terminal after $EDITOR: {e}"))?;
                app.status_message = match res {
                    Ok(()) => format!("Returned from editor ({rel_path})."),
                    Err(err) => format!("Editor error: {}", redact_secrets(&err)),
                };
                dirty = true;
            }
        }

        if dirty {
            terminal
                .draw(|frame| ui::draw(frame, &app))
                .map_err(|e| format!("terminal draw failed: {e}"))?;
            dirty = false;
        }

        if event::poll(Duration::from_millis(50))
            .map_err(|e| format!("terminal event poll failed: {e}"))?
        {
            // Batch-drain all immediately available input events before next redraw.
            loop {
                match event::read().map_err(|e| format!("terminal event read failed: {e}"))? {
                    Event::Key(key) => {
                        dirty |= app.handle_key(key);
                    }
                    Event::Resize(_, _) => {
                        dirty = true;
                    }
                    _ => {}
                }
                if app.quit
                    || !event::poll(Duration::ZERO)
                        .map_err(|e| format!("terminal event poll failed: {e}"))?
                {
                    break;
                }
            }
        }
    }

    drop(app);
    drop(guard);
    rt.shutdown_timeout(Duration::from_secs(2));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pruenzli_core::review::{
        BarVerdict, ReviewTarget, RiskLevel, RunnerSource, Severity, VerdictKind,
    };

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Press)
    }

    fn sample_review(repo: &str, id: &str, count: usize) -> ReviewResult {
        let findings = (0..count)
            .map(|i| Finding {
                id: format!("f-{id}-{i}"),
                facet: if i % 2 == 0 {
                    Facet::Security
                } else {
                    Facet::Performance
                },
                severity: Severity::High,
                impact: RiskLevel::High,
                likelihood: RiskLevel::Medium,
                title: format!("Finding {i}"),
                body: "Body".into(),
                path: Some("src/lib.rs".into()),
                line: Some(i + 1),
                end_line: None,
                suggestion: None,
                snippet: None,
                sources: vec![RunnerSource {
                    runner_id: "claude".into(),
                    runner_kind: RunnerKind::Claude,
                    model: "claude".into(),
                    facet: Facet::Security,
                    confidence: None,
                }],
                agreement_count: if i == 0 { 2 } else { 1 },
                status: FindingStatus::Open,
            })
            .collect();

        ReviewResult {
            id: id.into(),
            created_at_unix: 1,
            target: ReviewTarget {
                repo_dir: repo.into(),
                base_ref: "main".into(),
                pr_number: Some(9),
                pr_url: None,
                pr_title: None,
                head_sha: None,
                committed_only: false,
            },
            bar: QualityBar::Standard,
            verdict: BarVerdict {
                kind: VerdictKind::NotReady,
                reason: "blocking".into(),
                blocking_count: count,
                failed_tasks: 0,
            },
            facets: vec![Facet::Security, Facet::Performance],
            runners: vec!["claude".into()],
            execution_plan: vec![],
            findings,
            takeaways: vec![],
            hint_answers: vec![],
            failures: vec![],
            settled_ids: vec![],
            diff_files_count: 1,
            diff_truncated: false,
        }
    }

    #[test]
    fn parses_tui_cli_flags_cleanly() {
        let h = parse_tui_args(&["--help".into()]).unwrap();
        assert_eq!(h, TuiCliCmd::Help);

        let v = parse_tui_args(&["--version".into()]).unwrap();
        assert_eq!(v, TuiCliCmd::Version);

        let r = parse_tui_args(&[
            "--repo".into(),
            "/tmp/repo".into(),
            "--base".into(),
            "dev".into(),
        ])
        .unwrap();
        assert_eq!(
            r,
            TuiCliCmd::Run {
                repo: Some("/tmp/repo".into()),
                base: "dev".into()
            }
        );

        assert!(parse_tui_args(&["--repo".into(), "--base".into()]).is_err());
    }

    #[test]
    fn printable_input_allows_windows_altgr_and_rejects_control_super() {
        assert!(is_printable_input(KeyModifiers::NONE, 'a'));
        assert!(is_printable_input(KeyModifiers::SHIFT, 'A'));
        assert!(is_printable_input(
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            '@'
        ));
        assert!(!is_printable_input(KeyModifiers::CONTROL, 's'));
        assert!(!is_printable_input(KeyModifiers::ALT, 'e'));
        assert!(!is_printable_input(KeyModifiers::SUPER, 'c'));
        assert!(!is_printable_input(KeyModifiers::NONE, '\x1b'));
    }

    #[test]
    fn selection_clamps_on_settle_and_filters_reset_scroll() {
        let rt = test_runtime();
        let mut app = App::new_detached("/repo-a".into(), "main".into(), rt.handle().clone());
        app.reviews.push(sample_review("/repo-a", "rev-1", 3));

        // Move to last finding (index 2) and scroll down
        assert!(app.handle_key(press(KeyCode::Char('j'))));
        assert!(app.handle_key(press(KeyCode::Char('j'))));
        assert_eq!(app.selected_idx, 2);
        assert!(app.handle_key(press(KeyCode::Char('J'))));
        assert!(app.detail_scroll > 0);

        // Dismissing index 2 while `!show_settled` shrinks visible list to 2 -> clamps to 1 & resets scroll
        assert!(app.handle_key(press(KeyCode::Char('d'))));
        assert_eq!(app.visible_findings().len(), 2);
        assert_eq!(app.selected_idx, 1);
        assert_eq!(app.detail_scroll, 0);

        // Next `k` moves cleanly to 0 on the very first keypress (no dead presses)
        assert!(app.handle_key(press(KeyCode::Char('k'))));
        assert_eq!(app.selected_idx, 0);

        // Consensus filter (`g`) keeps only agreement_count >= 2 (finding 0)
        assert!(app.handle_key(press(KeyCode::Char('g'))));
        assert_eq!(app.visible_findings().len(), 1);

        // Release events do not trigger dirty redraws; Repeat on `d` is ignored
        assert!(!app.handle_key(KeyEvent::new_with_kind(
            KeyCode::Char('d'),
            KeyModifiers::NONE,
            KeyEventKind::Release
        )));
        assert!(!app.handle_key(KeyEvent::new_with_kind(
            KeyCode::Char('d'),
            KeyModifiers::NONE,
            KeyEventKind::Repeat
        )));
    }

    #[test]
    fn rejects_stale_epoch_messages_after_repo_switch_and_guards_publish_altgr() {
        let rt = test_runtime();
        let mut app = App::new_detached("/repo-a".into(), "main".into(), rt.handle().clone());
        app.repo_epoch = 2;
        app.reviews.push(sample_review("/repo-b", "rev-b", 1));

        // Stale epoch 1 ReviewDone must NOT overwrite repo-b's active review
        let _ = app.tx.send(AppMsg::ReviewDone {
            epoch: 1,
            result: Ok(sample_review("/repo-a", "rev-a", 2)),
        });
        let _ = app.tx.send(AppMsg::StatusSaved {
            epoch: 1,
            result: Ok(Some(sample_review("/repo-a", "rev-a", 2))),
        });
        app.drain_messages();
        assert_eq!(app.reviews.len(), 1);
        assert_eq!(app.reviews[0].id, "rev-b");

        // Open PublishConfirm modal: Ctrl+Alt+S (Windows AltGr) must NOT publish!
        assert!(app.handle_key(press(KeyCode::Char('P'))));
        assert!(matches!(app.modal, ModalState::PublishConfirm(_)));
        let _ = app.handle_key(KeyEvent::new_with_kind(
            KeyCode::Char('s'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyEventKind::Press,
        ));
        assert!(matches!(app.modal, ModalState::PublishConfirm(_)));

        // Esc cancels publish cleanly
        assert!(app.handle_key(press(KeyCode::Esc)));
        assert!(matches!(app.modal, ModalState::None));
    }
}
