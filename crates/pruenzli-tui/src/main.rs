//! Standalone in-process Rust TUI binary (`pruenzli-tui`, `INV-01`: thin UI over
//! `pruenzli-core` + `pruenzli-engine`, zero HTTP sidecar).

mod sanitize;
mod ui;

use crate::sanitize::build_osc52_sequence;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use pruenzli_core::config::parse_route_override;
use pruenzli_core::render::{format_finding_for_agent, format_pr_comment};
use pruenzli_core::review::{
    ChatMessage, ChatRole, Facet, Finding, FindingStatus, QualityBar, ReviewResult,
};
use pruenzli_engine::editor::{launch_editor_from_tui, resolve_editor_plan};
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
}

#[derive(Debug, Clone)]
pub struct PublishModal {
    pub pr_ref: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct PostMergeModal {
    pub target_input: String,
    pub loading: bool,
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

enum AppMsg {
    RepoLoaded {
        repo_dir: String,
        reviews: Vec<ReviewResult>,
        settled_ids: Vec<String>,
        finding_chats: BTreeMap<String, Vec<ChatMessage>>,
        catalog: Vec<RunnerCatalogEntry>,
        default_bar: QualityBar,
        default_facets: Vec<Facet>,
        default_routes: String,
    },
    RepoLoadError(String),
    ReviewProgress(ProgressEvent),
    ReviewDone(Result<ReviewResult, String>),
    ChatDone {
        finding_id: String,
        result: Result<ChatMessage, String>,
    },
    PublishDone(Result<String, String>),
    PostMergeDone(Result<PostMergeStatus, String>),
    StatusSaved(Result<Option<ReviewResult>, String>),
}

pub struct App {
    pub repo_dir: String,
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
    pub pending_editor: Option<(String, Option<usize>)>,
    tx: mpsc::UnboundedSender<AppMsg>,
    rx: mpsc::UnboundedReceiver<AppMsg>,
    rt: tokio::runtime::Handle,
}

impl App {
    fn new(repo_dir: String, default_base: String, rt: tokio::runtime::Handle) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            repo_dir,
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
            pending_editor: None,
            tx,
            rx,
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

    fn trigger_repo_load(&mut self, target_repo: String) {
        self.status_message = format!("Loading repository '{target_repo}'...");
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let res = load_repo_bundle(&target_repo).await;
            match res {
                Ok(msg) => {
                    let _ = tx.send(msg);
                }
                Err(err) => {
                    let _ = tx.send(AppMsg::RepoLoadError(redact_secrets(&err)));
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
                    repo_dir,
                    reviews,
                    settled_ids,
                    finding_chats,
                    catalog,
                    default_bar,
                    default_facets,
                    default_routes,
                } => {
                    self.repo_dir = repo_dir;
                    self.reviews = reviews;
                    self.active_review_idx = 0;
                    self.settled_ids = settled_ids;
                    self.finding_chats = finding_chats;
                    self.runner_catalog = catalog;
                    self.default_bar = default_bar;
                    self.default_facets = default_facets;
                    self.default_routes = default_routes;
                    self.selected_idx = 0;
                    self.detail_scroll = 0;
                    self.status_message = format!(
                        "Loaded '{}' ({} review(s), {} settled ID(s)).",
                        self.repo_display_name(),
                        self.reviews.len(),
                        self.settled_ids.len()
                    );
                }
                AppMsg::RepoLoadError(err) => {
                    self.status_message = format!("Repo error: {err}");
                }
                AppMsg::ReviewProgress(ev) => match ev {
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
                },
                AppMsg::ReviewDone(res) => {
                    self.review_running = false;
                    self.progress_line = None;
                    match res {
                        Ok(review) => {
                            let count = review.findings.len();
                            let verdict = review.verdict.kind.as_str().to_uppercase();
                            self.reviews.retain(|r| r.id != review.id);
                            self.reviews.insert(0, review.clone());
                            self.active_review_idx = 0;
                            self.selected_idx = 0;
                            self.detail_scroll = 0;
                            self.status_message =
                                format!("Review finished: {verdict} ({count} finding(s)).");
                            self.rt.spawn_blocking(move || {
                                if let Ok(store) = StateStore::open_default() {
                                    let _ = store.record_review(&review);
                                }
                            });
                        }
                        Err(err) => {
                            self.status_message = format!("Review failed: {err}");
                        }
                    }
                }
                AppMsg::ChatDone { finding_id, result } => match result {
                    Ok(msg) => {
                        self.finding_chats
                            .entry(finding_id.clone())
                            .or_default()
                            .push(msg.clone());
                        let repo = self.repo_dir.clone();
                        self.rt.spawn_blocking(move || {
                            if let Ok(store) = StateStore::open_default() {
                                let _ = store.append_chat(&repo, &finding_id, &[msg]);
                            }
                        });
                        self.status_message = "Chat reply received.".to_string();
                    }
                    Err(err) => {
                        self.status_message = format!("Chat failed: {err}");
                    }
                },
                AppMsg::PublishDone(res) => match res {
                    Ok(url) => {
                        self.status_message = format!("Published to PR: {url}");
                    }
                    Err(err) => {
                        self.status_message = format!("Publish failed: {err}");
                    }
                },
                AppMsg::PostMergeDone(res) => {
                    if let ModalState::PostMerge(pm) = &mut self.modal {
                        pm.loading = false;
                        match res {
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
                AppMsg::StatusSaved(res) => match res {
                    Ok(Some(updated)) => {
                        if let Some(slot) = self.reviews.iter_mut().find(|r| r.id == updated.id) {
                            *slot = updated.clone();
                        }
                        self.settled_ids = updated.settled_ids;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        self.status_message = format!("Save warning: {err}");
                    }
                },
            }
        }
        changed
    }

    fn handle_key(&mut self, key: KeyEvent) {
        // Ignore Windows duplicate Release/Repeat-free noise; only handle Press (and Repeat for nav).
        if key.kind == KeyEventKind::Release {
            return;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }

        match &self.modal {
            ModalState::None => self.handle_main_key(key),
            ModalState::Help => {
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q')
                ) {
                    self.modal = ModalState::None;
                }
            }
            ModalState::Launcher(_) => self.handle_launcher_key(key),
            ModalState::Chat(_) => self.handle_chat_key(key),
            ModalState::PublishConfirm(_) => self.handle_publish_key(key),
            ModalState::PostMerge(_) => self.handle_post_merge_key(key),
            ModalState::RepoSwitch(_) => self.handle_repo_switch_key(key),
        }
    }

    fn handle_main_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.modal = ModalState::Help,
            KeyCode::Char('j') | KeyCode::Down => {
                let len = self.visible_findings().len();
                if len > 0 {
                    self.selected_idx = (self.selected_idx + 1).min(len - 1);
                    self.detail_scroll = 0;
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected_idx = self.selected_idx.saturating_sub(1);
                self.detail_scroll = 0;
            }
            KeyCode::Char('J') | KeyCode::PageDown => {
                self.detail_scroll = self.detail_scroll.saturating_add(6);
            }
            KeyCode::Char('K') | KeyCode::PageUp => {
                self.detail_scroll = self.detail_scroll.saturating_sub(6);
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
                }
            }
            KeyCode::Char('g') => {
                self.consensus_only = !self.consensus_only;
                self.selected_idx = 0;
            }
            KeyCode::Char('h') => {
                self.show_settled = !self.show_settled;
                self.selected_idx = 0;
            }
            KeyCode::Char('r') => {
                if !self.reviews.is_empty() {
                    self.active_review_idx = (self.active_review_idx + 1) % self.reviews.len();
                    self.selected_idx = 0;
                    self.detail_scroll = 0;
                }
            }
            KeyCode::Char('a') => self.set_selected_status(FindingStatus::Accepted),
            KeyCode::Char('d') => self.set_selected_status(FindingStatus::Dismissed),
            KeyCode::Char('x') => self.set_selected_status(FindingStatus::Fixed),
            KeyCode::Char('o') => self.set_selected_status(FindingStatus::Open),
            KeyCode::Char('y') => {
                if let Some(finding) = self.selected_finding() {
                    let payload = format_finding_for_agent(finding, Some(&self.repo_dir));
                    let osc = build_osc52_sequence(&payload);
                    let mut stdout = io::stdout();
                    let _ = stdout.write_all(osc.as_bytes());
                    let _ = stdout.flush();
                    self.status_message =
                        format!("Copied finding '{}' for coding agent (OSC 52).", finding.id);
                }
            }
            KeyCode::Char('e') => {
                if let Some(finding) = self.selected_finding() {
                    if let Some(path) = &finding.path {
                        self.pending_editor = Some((path.clone(), finding.line));
                    } else {
                        self.status_message =
                            "Selected finding has no file path to open in $EDITOR.".to_string();
                    }
                }
            }
            KeyCode::Char('c') => {
                if let Some(finding) = self.selected_finding() {
                    let default_runner = self
                        .runner_catalog
                        .iter()
                        .find(|r| r.configured)
                        .map(|r| r.id.clone())
                        .unwrap_or_else(|| "claude".to_string());
                    self.modal = ModalState::Chat(ChatModal {
                        finding_id: finding.id.clone(),
                        runner_id: default_runner,
                        input: String::new(),
                    });
                } else {
                    self.status_message = "Select a finding first to chat about it.".to_string();
                }
            }
            KeyCode::Char('P') => {
                if let Some(finding) = self.selected_finding() {
                    let pr_prefill = self
                        .active_review()
                        .and_then(|r| r.target.pr_number.map(|n| n.to_string()))
                        .unwrap_or_default();
                    let body = format_pr_comment(finding);
                    self.modal = ModalState::PublishConfirm(PublishModal {
                        pr_ref: pr_prefill,
                        body,
                    });
                } else {
                    self.status_message = "Select a finding first to publish.".to_string();
                }
            }
            KeyCode::Char('n') => {
                let configured_runners: Vec<String> = self
                    .runner_catalog
                    .iter()
                    .filter(|r| {
                        r.configured && r.kind != pruenzli_core::review::RunnerKind::CustomCli
                    })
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
            }
            KeyCode::Char('W') => {
                self.modal = ModalState::RepoSwitch(self.repo_dir.clone());
            }
            KeyCode::Char('p') => {
                let default_target = self
                    .active_review()
                    .and_then(|r| r.target.pr_number.map(|n| n.to_string()))
                    .unwrap_or_else(|| "HEAD".to_string());
                self.modal = ModalState::PostMerge(PostMergeModal {
                    target_input: default_target,
                    loading: false,
                    result: None,
                    error: None,
                    scroll: 0,
                });
            }
            _ => {}
        }
    }

    fn set_selected_status(&mut self, status: FindingStatus) {
        let Some((review_id, finding_id)) = self.active_review().and_then(|r| {
            self.selected_finding()
                .map(|f| (r.id.clone(), f.id.clone()))
        }) else {
            return;
        };

        // Optimistic in-memory update
        if let Some(review) = self.reviews.get_mut(self.active_review_idx) {
            if let Some(f) = review.findings.iter_mut().find(|f| f.id == finding_id) {
                f.status = status;
            }
        }
        self.status_message = format!("Marked '{}' as {}.", finding_id, status.as_str());

        let repo = self.repo_dir.clone();
        let tx = self.tx.clone();
        self.rt.spawn_blocking(move || {
            let res = StateStore::open_default()
                .and_then(|s| s.set_finding_status(&repo, &review_id, &finding_id, status));
            let _ = tx.send(AppMsg::StatusSaved(res));
        });
    }

    fn handle_launcher_key(&mut self, key: KeyEvent) {
        let ModalState::Launcher(form) = &mut self.modal else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.modal = ModalState::None,
            KeyCode::Tab | KeyCode::Down => form.active = form.active.next(),
            KeyCode::BackTab | KeyCode::Up => form.active = form.active.prev(),
            KeyCode::Char(' ') if form.active == LauncherField::Bar => {
                form.bar = match form.bar {
                    QualityBar::Lenient => QualityBar::Standard,
                    QualityBar::Standard => QualityBar::Strict,
                    QualityBar::Strict => QualityBar::Lenient,
                };
            }
            KeyCode::Char(' ') if form.active == LauncherField::AllowCustom => {
                form.allow_custom_runners = !form.allow_custom_runners;
            }
            KeyCode::Enter => {
                let form_clone = form.clone();
                self.modal = ModalState::None;
                self.launch_review(form_clone);
            }
            KeyCode::Backspace => {
                if let Some(buf) = active_launcher_buf(form) {
                    buf.pop();
                }
            }
            KeyCode::Char(c) if is_printable_input(key.modifiers) => {
                if let Some(buf) = active_launcher_buf(form) {
                    buf.push(c);
                }
            }
            _ => {}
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

        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let (ptx, mut prx) = mpsc::unbounded_channel();
            let forward_tx = tx.clone();
            let fwd = tokio::spawn(async move {
                while let Some(ev) = prx.recv().await {
                    let _ = forward_tx.send(AppMsg::ReviewProgress(ev));
                }
            });
            let res = run_review(req, Some(ptx)).await;
            let _ = fwd.await;
            let _ = tx.send(AppMsg::ReviewDone(res.map_err(|e| redact_secrets(&e))));
        });
    }

    fn handle_chat_key(&mut self, key: KeyEvent) {
        let ModalState::Chat(chat) = &mut self.modal else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.modal = ModalState::None,
            KeyCode::Tab => {
                let ids: Vec<&str> = self.runner_catalog.iter().map(|r| r.id.as_str()).collect();
                if !ids.is_empty() {
                    let idx = ids
                        .iter()
                        .position(|&id| id == chat.runner_id)
                        .map_or(0, |i| (i + 1) % ids.len());
                    chat.runner_id = ids[idx].to_string();
                }
            }
            KeyCode::Backspace => {
                chat.input.pop();
            }
            KeyCode::Enter => {
                let question = chat.input.trim().to_string();
                if question.is_empty() {
                    return;
                }
                let finding_id = chat.finding_id.clone();
                let runner_id = chat.runner_id.clone();
                chat.input.clear();

                let Some(review) = self.active_review().cloned() else {
                    return;
                };
                let user_msg = ChatMessage {
                    role: ChatRole::User,
                    content: question.clone(),
                    runner_id: None,
                };
                let history = self.finding_chats.entry(finding_id.clone()).or_default();
                let prior_history = history.clone();
                history.push(user_msg.clone());

                let repo_save = self.repo_dir.clone();
                let fid_save = finding_id.clone();
                self.rt.spawn_blocking(move || {
                    if let Ok(store) = StateStore::open_default() {
                        let _ = store.append_chat(&repo_save, &fid_save, &[user_msg]);
                    }
                });

                self.status_message = format!("Asking {runner_id}...");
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
                        finding_id,
                        result: res.map_err(|e| redact_secrets(&e)),
                    });
                });
            }
            KeyCode::Char(c) if is_printable_input(key.modifiers) => {
                chat.input.push(c);
            }
            _ => {}
        }
    }

    fn handle_publish_key(&mut self, key: KeyEvent) {
        let ModalState::PublishConfirm(modal) = &mut self.modal else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.modal = ModalState::None,
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let pr_ref = modal.pr_ref.trim().to_string();
                let body = modal.body.clone();
                if pr_ref.is_empty() {
                    self.status_message = "Enter a GitHub PR number or URL first.".to_string();
                    return;
                }
                self.modal = ModalState::None;
                self.status_message = format!("Publishing confirmed comment to PR {pr_ref}...");
                let repo = self.repo_dir.clone();
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    let res = publish_pr_comment(Path::new(&repo), &pr_ref, &body, true, 60).await;
                    let _ = tx.send(AppMsg::PublishDone(res.map_err(|e| redact_secrets(&e))));
                });
            }
            KeyCode::Backspace => {
                modal.pr_ref.pop();
            }
            KeyCode::Char(c) if is_printable_input(key.modifiers) => {
                modal.pr_ref.push(c);
            }
            _ => {}
        }
    }

    fn handle_post_merge_key(&mut self, key: KeyEvent) {
        let ModalState::PostMerge(pm) = &mut self.modal else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.modal = ModalState::None,
            KeyCode::Up => pm.scroll = pm.scroll.saturating_sub(1),
            KeyCode::Down => pm.scroll = pm.scroll.saturating_add(1),
            KeyCode::PageUp => pm.scroll = pm.scroll.saturating_sub(8),
            KeyCode::PageDown => pm.scroll = pm.scroll.saturating_add(8),
            KeyCode::Backspace => {
                pm.target_input.pop();
            }
            KeyCode::Enter => {
                let target = pm.target_input.trim().to_string();
                if target.is_empty() {
                    return;
                }
                pm.loading = true;
                pm.error = None;
                pm.scroll = 0;
                let repo = self.repo_dir.clone();
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    let res = check_post_merge(Path::new(&repo), &target, 60).await;
                    let _ = tx.send(AppMsg::PostMergeDone(res.map_err(|e| redact_secrets(&e))));
                });
            }
            KeyCode::Char(c) if is_printable_input(key.modifiers) => {
                pm.target_input.push(c);
            }
            _ => {}
        }
    }

    fn handle_repo_switch_key(&mut self, key: KeyEvent) {
        let ModalState::RepoSwitch(buf) = &mut self.modal else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.modal = ModalState::None,
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Enter => {
                let target = buf.trim().to_string();
                if !target.is_empty() {
                    self.modal = ModalState::None;
                    self.trigger_repo_load(target);
                }
            }
            KeyCode::Char(c) if is_printable_input(key.modifiers) => {
                buf.push(c);
            }
            _ => {}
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

/// Accept printable characters including Windows AltGr combinations (`CONTROL | ALT`).
fn is_printable_input(modifiers: KeyModifiers) -> bool {
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    let alt = modifiers.contains(KeyModifiers::ALT);
    (!ctrl && !alt) || (ctrl && alt)
}

async fn load_repo_bundle(raw_repo: &str) -> Result<AppMsg, String> {
    let raw = raw_repo.to_string();
    let dir = tokio::task::spawn_blocking(move || validate_repo_dir(&raw))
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

/// RAII terminal guard restoring raw mode and leaving alternate screen on drop.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(Self)
    }

    fn suspend(&self) -> io::Result<()> {
        disable_raw_mode()?;
        execute!(io::stdout(), LeaveAlternateScreen)?;
        Ok(())
    }

    fn resume(&self) -> io::Result<()> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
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

    let initial_repo = repo_override
        .or_else(|| {
            StateStore::open_default()
                .ok()
                .and_then(|s| s.load().ok())
                .and_then(|st| st.last_repo_dir)
                .filter(|p| Path::new(p).is_dir())
        })
        .unwrap_or_else(|| ".".to_string());

    // Restore terminal on panic
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        prev_hook(info);
    }));

    let guard = TerminalGuard::enter().map_err(|e| format!("failed entering TUI mode: {e}"))?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal =
        Terminal::new(backend).map_err(|e| format!("failed creating terminal: {e}"))?;

    let mut app = App::new(initial_repo.clone(), base, rt.handle().clone());
    app.trigger_repo_load(initial_repo);

    let mut dirty = true;

    while !app.quit {
        if app.drain_messages() {
            dirty = true;
        }

        if let Some((rel_path, line)) = app.pending_editor.take() {
            match resolve_editor_plan(Path::new(&app.repo_dir), &rel_path, line, None) {
                Ok(plan) => {
                    if plan.is_terminal_editor {
                        let _ = guard.suspend();
                        let res = launch_editor_from_tui(&plan);
                        let _ = guard.resume();
                        let _ = terminal.clear();
                        app.status_message = match res {
                            Ok(()) => format!("Returned from editor ({rel_path})."),
                            Err(err) => format!("Editor error: {}", redact_secrets(&err)),
                        };
                    } else {
                        app.status_message = match launch_editor_from_tui(&plan) {
                            Ok(()) => format!("Opened {rel_path} in {}.", plan.program),
                            Err(err) => format!("Editor error: {}", redact_secrets(&err)),
                        };
                    }
                }
                Err(err) => {
                    app.status_message = format!("Editor error: {}", redact_secrets(&err));
                }
            }
            dirty = true;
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
            match event::read().map_err(|e| format!("terminal event read failed: {e}"))? {
                Event::Key(key) => {
                    app.handle_key(key);
                    dirty = true;
                }
                Event::Resize(_, _) => {
                    dirty = true;
                }
                _ => {}
            }
        }
    }

    drop(guard);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn printable_input_allows_windows_altgr() {
        assert!(is_printable_input(KeyModifiers::NONE));
        assert!(is_printable_input(KeyModifiers::SHIFT));
        assert!(is_printable_input(
            KeyModifiers::CONTROL | KeyModifiers::ALT
        ));
        assert!(!is_printable_input(KeyModifiers::CONTROL));
        assert!(!is_printable_input(KeyModifiers::ALT));
    }
}
