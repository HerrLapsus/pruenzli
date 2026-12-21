//! Epoch-isolated Desktop GUI state, FIFO persistence worker, and async task dispatch.

use pruenzli_core::config::parse_route_override;
use pruenzli_core::render::format_pr_comment;
use pruenzli_core::review::{
    ChatMessage, ChatRole, Facet, Finding, FindingStatus, QualityBar, ReviewResult, RunnerKind,
};
use pruenzli_engine::editor::{launch_editor_detached, resolve_editor_plan};
use pruenzli_engine::git::{load_repo_config, resolve_git_toplevel, validate_repo_dir};
use pruenzli_engine::github::{check_post_merge, publish_pr_comment, PostMergeStatus};
use pruenzli_engine::orchestrator::{
    chat_about_finding, run_review, ProgressEvent, ReviewRequest, DEFAULT_CONTEXT_BUDGET_BYTES,
    DEFAULT_DIFF_BUDGET_BYTES, DEFAULT_MAX_CONCURRENCY, DEFAULT_TIMEOUT_SECS,
};
use pruenzli_engine::proc::redact_secrets;
use pruenzli_engine::runner::{discover_runner_catalog, RunnerCatalogEntry};
use pruenzli_engine::store::StateStore;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

const MAX_IN_MEMORY_REVIEWS: usize = 20;
const MAX_IN_MEMORY_CHAT_TURNS: usize = 40;

#[derive(Debug, Clone)]
pub struct PublishDialog {
    pub req_id: u64,
    pub repo_dir: String,
    pub pr_ref: String,
    pub body: String,
    pub confirmed: bool,
    pub publishing: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PostMergeStateUi {
    pub open: bool,
    pub target_input: String,
    pub loading: bool,
    pub active_req_id: u64,
    pub result: Option<PostMergeStatus>,
    pub error: Option<String>,
}

impl Default for PostMergeStateUi {
    fn default() -> Self {
        Self {
            open: false,
            target_input: "HEAD".to_string(),
            loading: false,
            active_req_id: 0,
            result: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LauncherUi {
    pub open: bool,
    pub base_ref: String,
    pub pr_ref: String,
    pub committed_only: bool,
    pub bar: QualityBar,
    pub enabled_facets: BTreeMap<Facet, bool>,
    pub selected_runners: BTreeMap<String, bool>,
    /// Per-facet model routing overrides (`REQ-RUN-03`): facet -> `runner1+runner2` string.
    pub facet_route_inputs: BTreeMap<Facet, String>,
    pub extra_hint: String,
    pub allow_custom_runners: bool,
    pub standing_hints: Vec<String>,
    pub error: Option<String>,
}

impl Default for LauncherUi {
    fn default() -> Self {
        let mut enabled_facets = BTreeMap::new();
        let mut facet_route_inputs = BTreeMap::new();
        for f in Facet::ALL {
            enabled_facets.insert(f, true);
            facet_route_inputs.insert(f, String::new());
        }
        Self {
            open: false,
            base_ref: "main".to_string(),
            pr_ref: String::new(),
            committed_only: false,
            bar: QualityBar::Standard,
            enabled_facets,
            selected_runners: BTreeMap::new(),
            facet_route_inputs,
            extra_hint: String::new(),
            allow_custom_runners: false,
            standing_hints: Vec::new(),
            error: None,
        }
    }
}

pub enum StoreWriteOp {
    SetLastRepo(String),
    RecordReview(Box<ReviewResult>),
    SetFindingStatus {
        epoch: u64,
        seq: u64,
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
    ClearSettled {
        epoch: u64,
        repo_dir: String,
    },
}

pub enum GuiMsg {
    FolderPicked {
        epoch: u64,
        path: Option<String>,
    },
    RepoLoaded {
        epoch: u64,
        repo_dir: String,
        reviews: Vec<ReviewResult>,
        settled_ids: Vec<String>,
        finding_chats: BTreeMap<String, Vec<ChatMessage>>,
        catalog: Vec<RunnerCatalogEntry>,
        default_bar: QualityBar,
        default_facets: Vec<Facet>,
        default_routes: BTreeMap<Facet, String>,
        standing_hints: Vec<String>,
        warning: Option<String>,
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
        req_id: u64,
        result: Result<String, String>,
    },
    PostMergeDone {
        epoch: u64,
        req_id: u64,
        result: Result<PostMergeStatus, String>,
    },
    StatusSaved {
        epoch: u64,
        seq: u64,
        result: Result<Option<ReviewResult>, String>,
    },
    SettledCleared {
        epoch: u64,
        result: Result<usize, String>,
    },
    EditorDone {
        epoch: u64,
        message: String,
    },
}

pub struct GuiState {
    pub repo_dir: String,
    pub repo_input: String,
    pub verified_repo_dir: Option<PathBuf>,
    pub repo_epoch: u64,
    pub repo_loading: bool,
    pub folder_picker_open: bool,
    pub post_merge_req_seq: u64,
    pub publish_req_seq: u64,
    pub status_save_seq: u64,
    pub reviews: Vec<ReviewResult>,
    pub active_review_idx: usize,
    pub settled_ids: Vec<String>,
    pub finding_chats: BTreeMap<String, Vec<ChatMessage>>,
    pub runner_catalog: Vec<RunnerCatalogEntry>,
    pub selected_finding_id: Option<String>,
    pub facet_filter: Option<Facet>,
    pub runner_filter: Option<String>,
    pub consensus_only: bool,
    pub show_settled: bool,
    pub launcher: LauncherUi,
    pub post_merge: PostMergeStateUi,
    pub publish_dialog: Option<PublishDialog>,
    pub chat_input: String,
    pub chat_runner_id: String,
    pub chat_sending: bool,
    pub review_running: bool,
    pub progress_completed: usize,
    pub progress_total: usize,
    pub progress_label: String,
    pub status_message: String,
    pub tx: mpsc::UnboundedSender<GuiMsg>,
    pub rx: mpsc::UnboundedReceiver<GuiMsg>,
    store_tx: Option<mpsc::UnboundedSender<StoreWriteOp>>,
    pub rt: tokio::runtime::Handle,
    repaint_cb: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

impl GuiState {
    pub fn new(
        initial_repo: Option<String>,
        base_ref: String,
        rt: tokio::runtime::Handle,
        repaint_cb: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (store_tx, mut store_rx) = mpsc::unbounded_channel::<StoreWriteOp>();

        let worker_tx = tx.clone();
        let worker_repaint = repaint_cb.clone();
        rt.spawn_blocking(move || {
            while let Some(op) = store_rx.blocking_recv() {
                let Ok(store) = StateStore::open_default() else {
                    match op {
                        StoreWriteOp::SetFindingStatus { epoch, seq, .. } => {
                            send_msg(
                                &worker_tx,
                                &worker_repaint,
                                GuiMsg::StatusSaved {
                                    epoch,
                                    seq,
                                    result: Err("could not open state store".to_string()),
                                },
                            );
                        }
                        StoreWriteOp::ClearSettled { epoch, .. } => {
                            send_msg(
                                &worker_tx,
                                &worker_repaint,
                                GuiMsg::SettledCleared {
                                    epoch,
                                    result: Err("could not open state store".to_string()),
                                },
                            );
                        }
                        _ => {}
                    }
                    continue;
                };
                match op {
                    StoreWriteOp::SetLastRepo(repo_dir) => {
                        let _ = store.set_last_repo(&repo_dir);
                    }
                    StoreWriteOp::RecordReview(review) => {
                        let _ = store.record_review(&review);
                    }
                    StoreWriteOp::SetFindingStatus {
                        epoch,
                        seq,
                        repo_dir,
                        review_id,
                        finding_id,
                        status,
                    } => {
                        let res =
                            store.set_finding_status(&repo_dir, &review_id, &finding_id, status);
                        send_msg(
                            &worker_tx,
                            &worker_repaint,
                            GuiMsg::StatusSaved {
                                epoch,
                                seq,
                                result: res,
                            },
                        );
                    }
                    StoreWriteOp::AppendChat {
                        repo_dir,
                        finding_id,
                        messages,
                    } => {
                        let _ = store.append_chat(&repo_dir, &finding_id, &messages);
                    }
                    StoreWriteOp::ClearSettled { epoch, repo_dir } => {
                        let res = store.clear_settled_for(&repo_dir);
                        send_msg(
                            &worker_tx,
                            &worker_repaint,
                            GuiMsg::SettledCleared { epoch, result: res },
                        );
                    }
                }
            }
        });

        let launcher = LauncherUi {
            base_ref,
            ..Default::default()
        };

        let display_repo = initial_repo.clone().unwrap_or_else(|| ".".to_string());
        let mut state = Self {
            repo_dir: display_repo.clone(),
            repo_input: display_repo,
            verified_repo_dir: None,
            repo_epoch: 0,
            repo_loading: false,
            folder_picker_open: false,
            post_merge_req_seq: 0,
            publish_req_seq: 0,
            status_save_seq: 0,
            reviews: Vec::new(),
            active_review_idx: 0,
            settled_ids: Vec::new(),
            finding_chats: BTreeMap::new(),
            runner_catalog: Vec::new(),
            selected_finding_id: None,
            facet_filter: None,
            runner_filter: None,
            consensus_only: false,
            show_settled: false,
            launcher,
            post_merge: PostMergeStateUi::default(),
            publish_dialog: None,
            chat_input: String::new(),
            chat_runner_id: "claude".to_string(),
            chat_sending: false,
            review_running: false,
            progress_completed: 0,
            progress_total: 0,
            progress_label: String::new(),
            status_message: "Loading repository context...".to_string(),
            tx,
            rx,
            store_tx: Some(store_tx),
            rt,
            repaint_cb,
        };
        state.trigger_repo_load(initial_repo);
        state
    }

    /// Close the persistence worker channel so pending writes flush and the blocking worker exits
    /// immediately before Tokio shuts down.
    pub fn shutdown_store(&mut self) {
        self.store_tx.take();
        self.repaint_cb = None;
    }

    fn send_store(&self, op: StoreWriteOp) {
        if let Some(tx) = &self.store_tx {
            let _ = tx.send(op);
        }
    }

    #[cfg(test)]
    pub fn new_detached(repo_dir: String, rt: tokio::runtime::Handle) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (store_tx, _store_rx) = mpsc::unbounded_channel();
        Self {
            repo_dir: repo_dir.clone(),
            repo_input: repo_dir,
            verified_repo_dir: None,
            repo_epoch: 0,
            repo_loading: false,
            folder_picker_open: false,
            post_merge_req_seq: 0,
            publish_req_seq: 0,
            status_save_seq: 0,
            reviews: Vec::new(),
            active_review_idx: 0,
            settled_ids: Vec::new(),
            finding_chats: BTreeMap::new(),
            runner_catalog: Vec::new(),
            selected_finding_id: None,
            facet_filter: None,
            runner_filter: None,
            consensus_only: false,
            show_settled: false,
            launcher: LauncherUi::default(),
            post_merge: PostMergeStateUi::default(),
            publish_dialog: None,
            chat_input: String::new(),
            chat_runner_id: "claude".to_string(),
            chat_sending: false,
            review_running: false,
            progress_completed: 0,
            progress_total: 0,
            progress_label: String::new(),
            status_message: String::new(),
            tx,
            rx,
            store_tx: Some(store_tx),
            rt,
            repaint_cb: None,
        }
    }

    pub fn active_review(&self) -> Option<&ReviewResult> {
        self.reviews.get(self.active_review_idx)
    }

    pub fn active_review_repo_dir(&self) -> String {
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
        if let Some(id) = &self.selected_finding_id {
            if let Some(found) = vis.iter().find(|f| f.id == *id) {
                return Some(*found);
            }
        }
        vis.first().copied()
    }

    pub fn sync_selection(&mut self) {
        let next_id = self.selected_finding().map(|f| f.id.clone());
        self.selected_finding_id = next_id;
    }

    pub fn chat_for_finding(&self, finding_id: &str) -> &[ChatMessage] {
        self.finding_chats
            .get(finding_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Await a native folder picker future constructed on the UI thread (with `.set_parent`),
    /// guarding against duplicate dialogs and stale repository switches.
    pub fn spawn_folder_picker_fut<F>(&mut self, fut: F)
    where
        F: Future<Output = Option<rfd::FileHandle>> + Send + 'static,
    {
        if self.folder_picker_open {
            return;
        }
        self.folder_picker_open = true;
        let epoch = self.repo_epoch;
        let tx = self.tx.clone();
        let repaint = self.repaint_cb.clone();
        self.rt.spawn(async move {
            let path = fut
                .await
                .map(|handle| handle.path().to_string_lossy().into_owned());
            send_msg(&tx, &repaint, GuiMsg::FolderPicked { epoch, path });
        });
    }

    pub fn trigger_repo_load(&mut self, target_repo: Option<String>) {
        self.repo_epoch = self.repo_epoch.wrapping_add(1);
        let epoch = self.repo_epoch;
        self.repo_loading = true;
        self.review_running = false;
        self.chat_sending = false;
        self.publish_dialog = None;
        self.launcher.allow_custom_runners = false;
        self.launcher.error = None;
        self.post_merge_req_seq = self.post_merge_req_seq.wrapping_add(1);
        self.post_merge.active_req_id = self.post_merge_req_seq;
        self.post_merge.loading = false;
        self.progress_completed = 0;
        self.progress_total = 0;
        self.progress_label.clear();
        self.status_message = match &target_repo {
            Some(p) => format!("Loading repository '{p}'..."),
            None => "Loading last repository...".to_string(),
        };
        let tx = self.tx.clone();
        let repaint = self.repaint_cb.clone();
        self.rt.spawn(async move {
            match load_repo_bundle(epoch, target_repo).await {
                Ok(msg) => send_msg(&tx, &repaint, msg),
                Err(err) => send_msg(
                    &tx,
                    &repaint,
                    GuiMsg::RepoLoadError {
                        epoch,
                        error: redact_secrets(&err),
                    },
                ),
            }
        });
    }

    pub fn trigger_review(&mut self) {
        self.launcher.error = None;
        if self.repo_loading {
            let msg = "Wait for repository load to finish before launching a review.".to_string();
            self.launcher.error = Some(msg.clone());
            self.status_message = msg;
            return;
        }
        if self.review_running {
            let msg = "A review is already running.".to_string();
            self.launcher.error = Some(msg.clone());
            self.status_message = msg;
            return;
        }
        let facets: Vec<Facet> = Facet::ALL
            .into_iter()
            .filter(|f| *self.launcher.enabled_facets.get(f).unwrap_or(&true))
            .collect();
        if facets.is_empty() {
            let msg = "Select at least one review facet.".to_string();
            self.launcher.error = Some(msg.clone());
            self.status_message = msg;
            return;
        }

        let runners: Vec<String> = self
            .launcher
            .selected_runners
            .iter()
            .filter_map(|(id, &checked)| checked.then_some(id.clone()))
            .collect();

        let mut route_overrides: BTreeMap<Facet, Vec<String>> = BTreeMap::new();
        for (&facet, raw) in &self.launcher.facet_route_inputs {
            if !*self.launcher.enabled_facets.get(&facet).unwrap_or(&true) {
                continue;
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let spec = format!("{}={trimmed}", facet.as_str());
            match parse_route_override(&spec) {
                Ok((f, rs)) => route_overrides.entry(f).or_default().extend(rs),
                Err(err) => {
                    let msg =
                        redact_secrets(&format!("Invalid route for '{}': {err}", facet.as_str()));
                    self.launcher.error = Some(msg.clone());
                    self.status_message = msg;
                    return;
                }
            }
        }

        let extra_hints = if self.launcher.extra_hint.trim().is_empty() {
            Vec::new()
        } else {
            vec![self.launcher.extra_hint.trim().to_string()]
        };

        let req = ReviewRequest {
            repo_dir: self.repo_dir.clone(),
            base_ref: if self.launcher.base_ref.trim().is_empty() {
                "main".to_string()
            } else {
                self.launcher.base_ref.trim().to_string()
            },
            pr_ref: Some(self.launcher.pr_ref.trim().to_string()).filter(|s| !s.is_empty()),
            committed_only: self.launcher.committed_only,
            facets: Some(facets),
            runners,
            route_overrides,
            extra_hints,
            bar: Some(self.launcher.bar),
            settled_ids: self.settled_ids.clone(),
            allow_custom_runners: self.launcher.allow_custom_runners,
            diff_budget_bytes: DEFAULT_DIFF_BUDGET_BYTES,
            context_budget_bytes: DEFAULT_CONTEXT_BUDGET_BYTES,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        };

        self.launcher.open = false;
        self.review_running = true;
        self.progress_completed = 0;
        self.progress_total = 0;
        self.progress_label = "Loading diff...".to_string();
        self.status_message = "Starting parallel review...".to_string();

        let epoch = self.repo_epoch;
        let tx = self.tx.clone();
        let repaint = self.repaint_cb.clone();
        self.rt.spawn(async move {
            let (ptx, mut prx) = mpsc::unbounded_channel();
            let fwd_tx = tx.clone();
            let fwd_repaint = repaint.clone();
            let fwd = tokio::spawn(async move {
                while let Some(event) = prx.recv().await {
                    send_msg(
                        &fwd_tx,
                        &fwd_repaint,
                        GuiMsg::ReviewProgress { epoch, event },
                    );
                }
            });
            let res = run_review(req, Some(ptx)).await;
            let _ = fwd.await;
            send_msg(
                &tx,
                &repaint,
                GuiMsg::ReviewDone {
                    epoch,
                    result: res.map_err(|e| redact_secrets(&e)),
                },
            );
        });
    }

    pub fn set_finding_status(&mut self, finding_id: &str, status: FindingStatus) {
        if self.repo_loading {
            return;
        }
        let Some((review_id, origin_repo)) = self
            .active_review()
            .map(|r| (r.id.clone(), r.target.repo_dir.clone()))
        else {
            return;
        };
        if let Some(rev) = self.reviews.get_mut(self.active_review_idx) {
            if let Some(f) = rev.findings.iter_mut().find(|f| f.id == finding_id) {
                f.status = status;
            }
        }
        self.status_save_seq = self.status_save_seq.wrapping_add(1);
        let seq = self.status_save_seq;
        self.sync_selection();
        self.status_message = format!("Marked '{finding_id}' as {}.", status.as_str());
        self.send_store(StoreWriteOp::SetFindingStatus {
            epoch: self.repo_epoch,
            seq,
            repo_dir: origin_repo,
            review_id,
            finding_id: finding_id.to_string(),
            status,
        });
    }

    pub fn clear_settled_for_repo(&mut self) {
        if self.repo_loading {
            return;
        }
        self.send_store(StoreWriteOp::ClearSettled {
            epoch: self.repo_epoch,
            repo_dir: self.repo_dir.clone(),
        });
    }

    pub fn trigger_open_in_editor(&mut self, rel_path: String, line: Option<usize>) {
        if self.repo_loading {
            return;
        }
        let repo_dir = self.active_review_repo_dir();
        let epoch = self.repo_epoch;
        let tx = self.tx.clone();
        let repaint = self.repaint_cb.clone();
        self.status_message = format!("Opening {rel_path} in $EDITOR...");
        self.rt.spawn_blocking(move || {
            let msg = match resolve_editor_plan(Path::new(&repo_dir), &rel_path, line, None) {
                Ok(plan) => match launch_editor_detached(&plan) {
                    Ok(()) => format!("Opened {rel_path} in {}.", plan.program),
                    Err(err) => format!("Editor error: {}", redact_secrets(&err)),
                },
                Err(err) => format!("Editor error: {}", redact_secrets(&err)),
            };
            send_msg(
                &tx,
                &repaint,
                GuiMsg::EditorDone {
                    epoch,
                    message: msg,
                },
            );
        });
    }

    pub fn open_publish_dialog(&mut self, finding: &Finding) {
        if self.repo_loading {
            return;
        }
        let repo_dir = self.active_review_repo_dir();
        let pr_ref = self
            .active_review()
            .and_then(|r| r.target.pr_number.map(|n| n.to_string()))
            .unwrap_or_default();
        self.publish_req_seq = self.publish_req_seq.wrapping_add(1);
        self.publish_dialog = Some(PublishDialog {
            req_id: self.publish_req_seq,
            repo_dir,
            pr_ref,
            body: format_pr_comment(finding),
            confirmed: false,
            publishing: false,
            error: None,
        });
    }

    pub fn confirm_and_publish(&mut self) {
        if self.repo_loading {
            return;
        }
        let Some(dlg) = self.publish_dialog.as_mut() else {
            return;
        };
        if !dlg.confirmed || dlg.publishing {
            return;
        }
        let pr_ref = dlg.pr_ref.trim().to_string();
        if pr_ref.is_empty() {
            let msg = "Enter a PR number or GitHub PR URL first.".to_string();
            dlg.error = Some(msg.clone());
            self.status_message = msg;
            return;
        }
        dlg.error = None;
        dlg.publishing = true;
        let req_id = dlg.req_id;
        let repo_dir = dlg.repo_dir.clone();
        let body = dlg.body.clone();
        let epoch = self.repo_epoch;
        let tx = self.tx.clone();
        let repaint = self.repaint_cb.clone();
        self.status_message = format!("Publishing confirmed comment to PR {pr_ref}...");

        self.rt.spawn(async move {
            let res = publish_pr_comment(Path::new(&repo_dir), &pr_ref, &body, true, 60).await;
            send_msg(
                &tx,
                &repaint,
                GuiMsg::PublishDone {
                    epoch,
                    req_id,
                    result: res.map_err(|e| redact_secrets(&e)),
                },
            );
        });
    }

    pub fn trigger_chat_send(&mut self, finding_id: String) {
        if self.repo_loading || self.chat_sending {
            return;
        }
        let question = self.chat_input.trim().to_string();
        if question.is_empty() {
            return;
        }
        let Some(review) = self.active_review().cloned() else {
            return;
        };
        self.chat_input.clear();
        self.chat_sending = true;

        let origin_repo = review.target.repo_dir.clone();
        let runner_id = self.chat_runner_id.clone();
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

        self.send_store(StoreWriteOp::AppendChat {
            repo_dir: origin_repo.clone(),
            finding_id: finding_id.clone(),
            messages: vec![user_msg],
        });

        self.status_message = format!("Asking {runner_id}...");
        let epoch = self.repo_epoch;
        let tx = self.tx.clone();
        let repaint = self.repaint_cb.clone();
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
            send_msg(
                &tx,
                &repaint,
                GuiMsg::ChatDone {
                    epoch,
                    origin_repo,
                    finding_id,
                    result: res.map_err(|e| redact_secrets(&e)),
                },
            );
        });
    }

    pub fn trigger_post_merge_check(&mut self) {
        if self.repo_loading || self.post_merge.loading {
            return;
        }
        let target = self.post_merge.target_input.trim().to_string();
        if target.is_empty() {
            return;
        }
        self.post_merge_req_seq = self.post_merge_req_seq.wrapping_add(1);
        let req_id = self.post_merge_req_seq;
        self.post_merge.loading = true;
        self.post_merge.active_req_id = req_id;
        self.post_merge.error = None;
        let repo = self.repo_dir.clone();
        let epoch = self.repo_epoch;
        let tx = self.tx.clone();
        let repaint = self.repaint_cb.clone();
        self.rt.spawn(async move {
            let res = check_post_merge(Path::new(&repo), &target, 60).await;
            send_msg(
                &tx,
                &repaint,
                GuiMsg::PostMergeDone {
                    epoch,
                    req_id,
                    result: res.map_err(|e| redact_secrets(&e)),
                },
            );
        });
    }

    pub fn drain_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                GuiMsg::FolderPicked { epoch, path } => {
                    self.folder_picker_open = false;
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    if let Some(path) = path {
                        self.repo_input = path.clone();
                        self.trigger_repo_load(Some(path));
                    }
                }
                GuiMsg::RepoLoaded {
                    epoch,
                    repo_dir,
                    reviews,
                    settled_ids,
                    finding_chats,
                    catalog,
                    default_bar,
                    default_facets,
                    default_routes,
                    standing_hints,
                    warning,
                } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    self.repo_loading = false;
                    self.repo_dir = repo_dir.clone();
                    self.repo_input = repo_dir.clone();
                    self.verified_repo_dir = Some(PathBuf::from(&repo_dir));
                    self.send_store(StoreWriteOp::SetLastRepo(repo_dir));
                    self.reviews = reviews;
                    self.reviews.truncate(MAX_IN_MEMORY_REVIEWS);
                    self.active_review_idx = 0;
                    self.settled_ids = settled_ids;
                    self.finding_chats = finding_chats;
                    self.runner_catalog = catalog;
                    self.facet_filter = None;
                    self.runner_filter = None;
                    self.consensus_only = false;
                    self.publish_dialog = None;
                    self.chat_input.clear();
                    self.post_merge.target_input = "HEAD".to_string();
                    self.post_merge.result = None;
                    self.post_merge.error = None;
                    self.post_merge.loading = false;

                    // Configure launcher defaults from `.pruenzli.yml` + detected runners
                    self.launcher.bar = default_bar;
                    self.launcher.standing_hints = standing_hints;
                    self.launcher.allow_custom_runners = false;
                    self.launcher.error = None;
                    for f in Facet::ALL {
                        self.launcher
                            .enabled_facets
                            .insert(f, default_facets.contains(&f));
                        self.launcher
                            .facet_route_inputs
                            .insert(f, default_routes.get(&f).cloned().unwrap_or_default());
                    }
                    self.launcher.selected_runners.clear();
                    let mut picked_one = false;
                    for entry in &self.runner_catalog {
                        let auto_select =
                            !picked_one && entry.configured && entry.kind != RunnerKind::CustomCli;
                        if auto_select {
                            picked_one = true;
                        }
                        self.launcher
                            .selected_runners
                            .insert(entry.id.clone(), auto_select);
                    }
                    self.chat_runner_id = self
                        .runner_catalog
                        .iter()
                        .find(|r| r.configured && r.kind != RunnerKind::CustomCli)
                        .map(|r| r.id.clone())
                        .unwrap_or_else(|| "claude".to_string());

                    self.sync_selection();
                    self.status_message = match warning {
                        Some(w) => format!(
                            "Loaded '{}' ({} review(s), {} settled ID(s)) — warning: {w}",
                            self.repo_dir,
                            self.reviews.len(),
                            self.settled_ids.len()
                        ),
                        None => format!(
                            "Loaded '{}' ({} review(s), {} settled ID(s)).",
                            self.repo_dir,
                            self.reviews.len(),
                            self.settled_ids.len()
                        ),
                    };
                }
                GuiMsg::RepoLoadError { epoch, error } => {
                    if epoch == self.repo_epoch {
                        self.repo_loading = false;
                        self.status_message = format!("Repo error: {error}");
                    }
                }
                GuiMsg::ReviewProgress { epoch, event } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    match event {
                        ProgressEvent::LoadingDiff => {
                            self.progress_label = "Loading diff...".to_string();
                        }
                        ProgressEvent::PlanReady {
                            total_slots,
                            diff_files,
                        } => {
                            self.progress_completed = 0;
                            self.progress_total = total_slots;
                            self.progress_label = format!(
                                "Running 0/{total_slots} slots across {diff_files} file(s)"
                            );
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
                            self.progress_completed = completed;
                            self.progress_total = total;
                            self.progress_label = format!("Completed {completed}/{total} slots");
                            self.status_message = match error {
                                Some(e) => {
                                    format!("{facet}/{runner_id} failed: {}", redact_secrets(&e))
                                }
                                None => format!("{facet}/{runner_id}: {findings_count} finding(s)"),
                            };
                        }
                        ProgressEvent::Done => {
                            self.progress_label.clear();
                        }
                    }
                }
                GuiMsg::ReviewDone { epoch, result } => match result {
                    Ok(review) => {
                        self.send_store(StoreWriteOp::RecordReview(Box::new(review.clone())));
                        if epoch != self.repo_epoch {
                            continue;
                        }
                        self.review_running = false;
                        self.progress_label.clear();
                        let count = review.findings.len();
                        let verdict = review.verdict.kind.as_str().to_uppercase();
                        self.reviews.retain(|r| r.id != review.id);
                        self.reviews.insert(0, review);
                        self.reviews.truncate(MAX_IN_MEMORY_REVIEWS);
                        self.active_review_idx = 0;
                        self.sync_selection();
                        self.status_message =
                            format!("Review finished: {verdict} ({count} finding(s)).");
                    }
                    Err(err) => {
                        if epoch != self.repo_epoch {
                            continue;
                        }
                        self.review_running = false;
                        self.progress_label.clear();
                        self.status_message = format!("Review failed: {err}");
                    }
                },
                GuiMsg::ChatDone {
                    epoch,
                    origin_repo,
                    finding_id,
                    result,
                } => match result {
                    Ok(msg) => {
                        self.send_store(StoreWriteOp::AppendChat {
                            repo_dir: origin_repo,
                            finding_id: finding_id.clone(),
                            messages: vec![msg.clone()],
                        });
                        if epoch != self.repo_epoch {
                            continue;
                        }
                        self.chat_sending = false;
                        let turns = self.finding_chats.entry(finding_id).or_default();
                        turns.push(msg);
                        if turns.len() > MAX_IN_MEMORY_CHAT_TURNS {
                            let drop_n = turns.len() - MAX_IN_MEMORY_CHAT_TURNS;
                            turns.drain(..drop_n);
                        }
                        self.status_message = "Chat reply received.".to_string();
                    }
                    Err(err) => {
                        if epoch != self.repo_epoch {
                            continue;
                        }
                        self.chat_sending = false;
                        self.status_message = format!("Chat failed: {err}");
                    }
                },
                GuiMsg::PublishDone {
                    epoch,
                    req_id,
                    result,
                } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    if self.publish_dialog.as_ref().map(|d| d.req_id) != Some(req_id) {
                        continue;
                    }
                    match result {
                        Ok(url) => {
                            self.publish_dialog = None;
                            self.status_message = format!("Published to PR: {url}");
                        }
                        Err(err) => {
                            if let Some(dlg) = self.publish_dialog.as_mut() {
                                dlg.publishing = false;
                                dlg.error = Some(err.clone());
                            }
                            self.status_message = format!("Publish failed: {err}");
                        }
                    }
                }
                GuiMsg::PostMergeDone {
                    epoch,
                    req_id,
                    result,
                } => {
                    if epoch != self.repo_epoch || self.post_merge.active_req_id != req_id {
                        continue;
                    }
                    self.post_merge.loading = false;
                    match result {
                        Ok(status) => {
                            self.post_merge.error = None;
                            self.post_merge.result = Some(status);
                        }
                        Err(err) => {
                            self.post_merge.error = Some(err);
                        }
                    }
                }
                GuiMsg::StatusSaved { epoch, seq, result } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    match result {
                        Ok(Some(updated)) => {
                            if seq == self.status_save_seq {
                                if let Some(slot) =
                                    self.reviews.iter_mut().find(|r| r.id == updated.id)
                                {
                                    *slot = updated.clone();
                                }
                                self.settled_ids = updated.settled_ids;
                                self.sync_selection();
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            self.status_message = format!("Save warning: {}", redact_secrets(&err));
                        }
                    }
                }
                GuiMsg::SettledCleared { epoch, result } => {
                    if epoch != self.repo_epoch {
                        continue;
                    }
                    match result {
                        Ok(n) => {
                            self.settled_ids.clear();
                            self.status_message = format!("Cleared {n} persisted settled ID(s).");
                        }
                        Err(err) => {
                            self.status_message =
                                format!("Clear settled failed: {}", redact_secrets(&err));
                        }
                    }
                }
                GuiMsg::EditorDone { epoch, message } => {
                    if epoch == self.repo_epoch {
                        self.status_message = message;
                    }
                }
            }
        }
    }
}

fn send_msg(
    tx: &mpsc::UnboundedSender<GuiMsg>,
    repaint: &Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    msg: GuiMsg,
) {
    let _ = tx.send(msg);
    if let Some(cb) = repaint {
        cb();
    }
}

async fn load_repo_bundle(epoch: u64, requested_repo: Option<String>) -> Result<GuiMsg, String> {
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
    let mut warnings: Vec<String> = Vec::new();
    let toplevel = match resolve_git_toplevel(&dir, 15).await {
        Ok(top) => top,
        Err(_) => {
            warnings.push("not a Git worktree (some review/git actions may fail)".to_string());
            dir
        }
    };
    let key = toplevel.to_string_lossy().into_owned();

    tokio::task::spawn_blocking(move || {
        let cfg = match load_repo_config(&toplevel) {
            Ok(c) => c,
            Err(err) => {
                warnings.push(format!(".pruenzli.yml ignored ({})", redact_secrets(&err)));
                Default::default()
            }
        };
        let catalog = discover_runner_catalog(&cfg.custom_runners);
        let default_routes: BTreeMap<Facet, String> = cfg
            .facet_routes
            .iter()
            .map(|(&f, rs)| (f, rs.join("+")))
            .collect();

        let (reviews, settled_ids, finding_chats) = match StateStore::open_default() {
            Ok(store) => match store.load() {
                Ok(state) => {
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
                Err(err) => {
                    warnings.push(format!(
                        "state store load failed ({})",
                        redact_secrets(&err)
                    ));
                    (Vec::new(), Vec::new(), BTreeMap::new())
                }
            },
            Err(err) => {
                warnings.push(format!(
                    "state store unavailable ({})",
                    redact_secrets(&err)
                ));
                (Vec::new(), Vec::new(), BTreeMap::new())
            }
        };

        let warning = if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("; "))
        };

        Ok(GuiMsg::RepoLoaded {
            epoch,
            repo_dir: key,
            reviews,
            settled_ids,
            finding_chats,
            catalog,
            default_bar: cfg.bar,
            default_facets: cfg.facets,
            default_routes,
            standing_hints: cfg.hints,
            warning,
        })
    })
    .await
    .map_err(|e| format!("repo loader task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use pruenzli_core::review::{
        BarVerdict, ReviewTarget, RiskLevel, RunnerSource, Severity, VerdictKind,
    };

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    fn demo_review(repo: &str, id: &str) -> ReviewResult {
        ReviewResult {
            id: id.into(),
            created_at_unix: 1,
            target: ReviewTarget {
                repo_dir: repo.into(),
                base_ref: "main".into(),
                pr_number: Some(10),
                pr_url: None,
                pr_title: None,
                head_sha: None,
                committed_only: false,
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
                id: "f-demo-1".into(),
                facet: Facet::Security,
                severity: Severity::High,
                impact: RiskLevel::High,
                likelihood: RiskLevel::Medium,
                title: "Issue".into(),
                body: "Details".into(),
                path: Some("src/lib.rs".into()),
                line: Some(10),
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
                agreement_count: 2,
                status: FindingStatus::Open,
            }],
            takeaways: vec![],
            hint_answers: vec![],
            failures: vec![],
            settled_ids: vec![],
            diff_files_count: 1,
            diff_truncated: false,
        }
    }

    #[test]
    fn epoch_guard_ignores_stale_review_and_publish_requires_confirm() {
        let runtime = rt();
        let mut st = GuiState::new_detached("/repo-b".into(), runtime.handle().clone());
        st.repo_epoch = 2;
        st.reviews.push(demo_review("/repo-b", "rev-b"));
        st.sync_selection();

        let _ = st.tx.send(GuiMsg::ReviewDone {
            epoch: 1,
            result: Ok(demo_review("/repo-a", "rev-a")),
        });
        st.drain_messages();
        assert_eq!(st.reviews.len(), 1);
        assert_eq!(st.reviews[0].id, "rev-b");

        let f = st.selected_finding().unwrap().clone();
        st.open_publish_dialog(&f);
        assert!(st.publish_dialog.as_ref().is_some_and(|d| !d.confirmed));
        // Must not start publishing until confirmed == true
        st.confirm_and_publish();
        assert!(st.publish_dialog.as_ref().is_some_and(|d| !d.publishing));
    }

    #[test]
    fn publish_dialog_retains_state_on_error_and_ignores_stale_req_id() {
        let runtime = rt();
        let mut st = GuiState::new_detached("/repo-a".into(), runtime.handle().clone());
        st.repo_epoch = 3;
        st.reviews.push(demo_review("/repo-a", "rev-1"));
        st.sync_selection();

        let f = st.selected_finding().unwrap().clone();
        st.open_publish_dialog(&f);
        let req1 = st.publish_dialog.as_ref().unwrap().req_id;

        // Reopen (e.g., user canceled and opened another dialog)
        st.open_publish_dialog(&f);
        let req2 = st.publish_dialog.as_ref().unwrap().req_id;
        assert_ne!(req1, req2);
        st.publish_dialog.as_mut().unwrap().pr_ref = "42".into();
        st.publish_dialog.as_mut().unwrap().publishing = true;

        // Stale req1 completion must NOT close req2 dialog
        let _ = st.tx.send(GuiMsg::PublishDone {
            epoch: 3,
            req_id: req1,
            result: Ok("https://github.com/o/r/pull/10#c1".into()),
        });
        st.drain_messages();
        assert!(st.publish_dialog.is_some());

        // Matching req2 error keeps dialog open with pr_ref and error message intact
        let _ = st.tx.send(GuiMsg::PublishDone {
            epoch: 3,
            req_id: req2,
            result: Err("gh auth expired".into()),
        });
        st.drain_messages();
        let dlg = st.publish_dialog.as_ref().unwrap();
        assert!(!dlg.publishing);
        assert_eq!(dlg.pr_ref, "42");
        assert_eq!(dlg.error.as_deref(), Some("gh auth expired"));

        // Matching req2 success closes dialog
        let _ = st.tx.send(GuiMsg::PublishDone {
            epoch: 3,
            req_id: req2,
            result: Ok("https://github.com/o/r/pull/42#c2".into()),
        });
        st.drain_messages();
        assert!(st.publish_dialog.is_none());
    }

    #[test]
    fn repo_loading_gates_mutations_and_clears_on_error() {
        let runtime = rt();
        let mut st = GuiState::new_detached("/repo-a".into(), runtime.handle().clone());
        st.repo_epoch = 1;
        st.repo_loading = true;
        st.reviews.push(demo_review("/repo-a", "rev-1"));
        st.sync_selection();

        st.trigger_review();
        assert!(!st.review_running);
        assert!(st.launcher.error.is_some());

        st.set_finding_status("f-demo-1", FindingStatus::Accepted);
        assert_eq!(st.reviews[0].findings[0].status, FindingStatus::Open);

        let _ = st.tx.send(GuiMsg::RepoLoadError {
            epoch: 1,
            error: "missing dir".into(),
        });
        st.drain_messages();
        assert!(!st.repo_loading);
    }

    #[test]
    fn launcher_validates_facets_and_skips_unchecked_facet_routes() {
        let runtime = rt();
        let mut st = GuiState::new_detached("/repo-a".into(), runtime.handle().clone());
        for f in Facet::ALL {
            st.launcher.enabled_facets.insert(f, false);
        }
        st.trigger_review();
        assert!(!st.review_running);
        assert!(st
            .launcher
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Select at least one")));

        // Enable only Security, put an invalid route on unchecked Performance — must not fail on Performance
        st.launcher.enabled_facets.insert(Facet::Security, true);
        st.launcher
            .facet_route_inputs
            .insert(Facet::Performance, "+++".into());
        // Put invalid route on checked Security — must fail and record error in launcher.error
        st.launcher
            .facet_route_inputs
            .insert(Facet::Security, "+++".into());
        st.trigger_review();
        assert!(!st.review_running);
        assert!(st
            .launcher
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Invalid route for 'security'")));
    }

    #[test]
    fn visible_findings_filters_and_status_save_seq_guard() {
        let runtime = rt();
        let mut st = GuiState::new_detached("/repo-a".into(), runtime.handle().clone());
        st.repo_epoch = 4;
        let mut rev = demo_review("/repo-a", "rev-1");
        let mut second = rev.findings[0].clone();
        second.id = "f-demo-2".into();
        second.facet = Facet::Performance;
        second.agreement_count = 1;
        second.status = FindingStatus::Dismissed;
        rev.findings.push(second);
        st.reviews.push(rev);
        st.sync_selection();

        assert_eq!(st.visible_findings().len(), 1);
        st.show_settled = true;
        assert_eq!(st.visible_findings().len(), 2);
        st.consensus_only = true;
        assert_eq!(st.visible_findings().len(), 1);
        st.consensus_only = false;
        st.facet_filter = Some(Facet::Performance);
        assert_eq!(st.visible_findings().len(), 1);
        assert_eq!(st.visible_findings()[0].id, "f-demo-2");

        // Stale StatusSaved seq must not overwrite newer optimistic status
        st.status_save_seq = 5;
        let mut stale = demo_review("/repo-a", "rev-1");
        stale.findings[0].status = FindingStatus::Fixed;
        let _ = st.tx.send(GuiMsg::StatusSaved {
            epoch: 4,
            seq: 4,
            result: Ok(Some(stale)),
        });
        st.drain_messages();
        assert_eq!(st.reviews[0].findings[0].status, FindingStatus::Open);
    }

    #[test]
    fn folder_picker_resets_open_flag_on_cancel_and_shutdown_closes_store() {
        let runtime = rt();
        let mut st = GuiState::new_detached("/repo-a".into(), runtime.handle().clone());
        st.repo_epoch = 2;
        st.folder_picker_open = true;

        let _ = st.tx.send(GuiMsg::FolderPicked {
            epoch: 2,
            path: None,
        });
        st.drain_messages();
        assert!(!st.folder_picker_open);
        assert_eq!(st.repo_epoch, 2);

        st.shutdown_store();
        assert!(st.store_tx.is_none());
    }
}
