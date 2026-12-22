//! Reduced one-shot PR-list state, monotonic `entry_id` isolation, FIFO `GuiPrStore` persistence,
//! and async task dispatch for the 3-column Desktop GUI.

use pruenzli_core::render::format_pr_comment;
use pruenzli_core::review::{
    collect_settled_ids, evaluate_bar, ChatMessage, ChatRole, Facet, Finding, FindingStatus,
    QualityBar, ReviewResult, RunnerKind,
};
use pruenzli_engine::github::{fetch_pr_metadata_by_url, parse_pr_url, publish_pr_comment};
use pruenzli_engine::orchestrator::{
    chat_about_finding, run_review, ProgressEvent, ReviewRequest, DEFAULT_CONTEXT_BUDGET_BYTES,
    DEFAULT_DIFF_BUDGET_BYTES, DEFAULT_MAX_CONCURRENCY, DEFAULT_TIMEOUT_SECS,
};
use pruenzli_engine::proc::redact_secrets;
use pruenzli_engine::runner::{discover_runner_catalog, RunnerCatalogEntry};
use pruenzli_engine::store::{GuiPrEntry, GuiPrStore};
use std::collections::BTreeMap;
use std::path::Path;
use tokio::sync::mpsc;

const MAX_GUI_PRS: usize = 50;
const MAX_IN_MEMORY_CHAT_TURNS: usize = 40;

/// In-memory PR item tracked in Column 1 with a monotonic `entry_id` so delete-then-readd
/// can never accept stale async completions from a deleted instance.
#[derive(Debug, Clone)]
pub struct PrItem {
    pub entry_id: u64,
    pub url: String,
    pub repo_slug: String,
    pub number: u64,
    pub title: Option<String>,
    pub loading_title: bool,
    pub status_save_seq: u64,
    pub review: Option<ReviewResult>,
    pub finding_chats: BTreeMap<String, Vec<ChatMessage>>,
}

impl PrItem {
    pub fn display_slug(&self) -> String {
        format!("{} #{}", self.repo_slug, self.number)
    }
}

/// Lightweight launch dialog opened when clicking "Review" on a PR in Column 1.
#[derive(Debug, Clone)]
pub struct LaunchDialog {
    pub entry_id: u64,
    pub pr_url: String,
    pub pr_label: String,
    pub pr_title: Option<String>,
    pub bar: QualityBar,
    pub enabled_facets: BTreeMap<Facet, bool>,
    pub selected_runners: BTreeMap<String, bool>,
    pub extra_hint: String,
    pub error: Option<String>,
}

/// Explicit confirmation modal for publishing a single finding to a GitHub PR (`REQ-GH-01`).
#[derive(Debug, Clone)]
pub struct PublishDialog {
    pub entry_id: u64,
    pub req_id: u64,
    pub pr_ref: String,
    pub body: String,
    pub confirmed: bool,
    pub publishing: bool,
    pub error: Option<String>,
}

pub enum StoreWriteOp {
    UpsertPr {
        url: String,
        repo_slug: String,
        number: u64,
        title: Option<String>,
    },
    DeletePr {
        url: String,
    },
    SetPrReview {
        url: String,
        review: Box<ReviewResult>,
    },
    SetFindingStatus {
        entry_id: u64,
        seq: u64,
        url: String,
        finding_id: String,
        status: FindingStatus,
    },
    AppendChat {
        url: String,
        finding_id: String,
        messages: Vec<ChatMessage>,
    },
}

pub enum GuiMsg {
    InitialLoaded {
        prs: Vec<GuiPrEntry>,
        catalog: Vec<RunnerCatalogEntry>,
        warning: Option<String>,
    },
    TitleLoaded {
        entry_id: u64,
        result: Result<String, String>,
    },
    ReviewProgress {
        entry_id: u64,
        run_id: u64,
        event: ProgressEvent,
    },
    ReviewDone {
        entry_id: u64,
        run_id: u64,
        result: Result<ReviewResult, String>,
    },
    ChatDone {
        entry_id: u64,
        chat_id: u64,
        finding_id: String,
        result: Result<ChatMessage, String>,
    },
    PublishDone {
        entry_id: u64,
        req_id: u64,
        result: Result<String, String>,
    },
    StatusSaved {
        entry_id: u64,
        seq: u64,
        result: Result<Option<ReviewResult>, String>,
    },
}

pub struct GuiState {
    pub loading_initial: bool,
    pub pending_cli_pr: Option<String>,
    pub next_entry_id: u64,
    pub prs: Vec<PrItem>,
    pub selected_entry_id: Option<u64>,
    pub pr_url_input: String,
    pub pr_url_error: Option<String>,

    // Column 2 (Findings) filters & selection
    pub selected_finding_id: Option<String>,
    pub facet_filter: Option<Facet>,
    pub runner_filter: Option<String>,
    pub consensus_only: bool,
    pub show_settled: bool,

    // Column 3 (Chat) & dialogs
    pub runner_catalog: Vec<RunnerCatalogEntry>,
    pub default_bar: QualityBar,
    pub default_facets: BTreeMap<Facet, bool>,
    pub default_runners: BTreeMap<String, bool>,
    pub launch_dialog: Option<LaunchDialog>,
    pub publish_dialog: Option<PublishDialog>,
    pub publish_req_seq: u64,

    // Active review & chat tracking (with AbortHandles so deleting a PR cancels work immediately)
    pub active_review: Option<(u64, u64, tokio::task::AbortHandle)>,
    pub review_run_seq: u64,
    pub progress_completed: usize,
    pub progress_total: usize,
    pub progress_label: String,

    pub chat_input: String,
    pub chat_runner_id: String,
    pub active_chat: Option<(u64, u64, tokio::task::AbortHandle)>,
    pub chat_req_seq: u64,

    pub status_message: String,
    pub tx: mpsc::UnboundedSender<GuiMsg>,
    pub rx: mpsc::UnboundedReceiver<GuiMsg>,
    store_tx: Option<mpsc::UnboundedSender<StoreWriteOp>>,
    pub rt: tokio::runtime::Handle,
    repaint_cb: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

impl GuiState {
    pub fn new(
        initial_pr_url: Option<String>,
        rt: tokio::runtime::Handle,
        repaint_cb: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (store_tx, mut store_rx) = mpsc::unbounded_channel::<StoreWriteOp>();

        let worker_tx = tx.clone();
        let worker_repaint = repaint_cb.clone();
        rt.spawn_blocking(move || {
            while let Some(op) = store_rx.blocking_recv() {
                let Ok(store) = GuiPrStore::open_default() else {
                    if let StoreWriteOp::SetFindingStatus { entry_id, seq, .. } = op {
                        send_msg(
                            &worker_tx,
                            &worker_repaint,
                            GuiMsg::StatusSaved {
                                entry_id,
                                seq,
                                result: Err("could not open GUI PR state store".to_string()),
                            },
                        );
                    }
                    continue;
                };
                match op {
                    StoreWriteOp::UpsertPr {
                        url,
                        repo_slug,
                        number,
                        title,
                    } => {
                        let _ = store.upsert_pr(&url, &repo_slug, number, title);
                    }
                    StoreWriteOp::DeletePr { url } => {
                        let _ = store.delete_pr(&url);
                    }
                    StoreWriteOp::SetPrReview { url, review } => {
                        let _ = store.set_pr_review(&url, &review);
                    }
                    StoreWriteOp::SetFindingStatus {
                        entry_id,
                        seq,
                        url,
                        finding_id,
                        status,
                    } => {
                        let res = store.set_pr_finding_status(&url, &finding_id, status);
                        send_msg(
                            &worker_tx,
                            &worker_repaint,
                            GuiMsg::StatusSaved {
                                entry_id,
                                seq,
                                result: res,
                            },
                        );
                    }
                    StoreWriteOp::AppendChat {
                        url,
                        finding_id,
                        messages,
                    } => {
                        let _ = store.append_pr_chat(&url, &finding_id, &messages);
                    }
                }
            }
        });

        let mut default_facets = BTreeMap::new();
        for f in Facet::ALL {
            default_facets.insert(f, true);
        }

        let state = Self {
            loading_initial: true,
            pending_cli_pr: initial_pr_url,
            next_entry_id: 1,
            prs: Vec::new(),
            selected_entry_id: None,
            pr_url_input: String::new(),
            pr_url_error: None,
            selected_finding_id: None,
            facet_filter: None,
            runner_filter: None,
            consensus_only: false,
            show_settled: false,
            runner_catalog: Vec::new(),
            default_bar: QualityBar::Standard,
            default_facets,
            default_runners: BTreeMap::new(),
            launch_dialog: None,
            publish_dialog: None,
            publish_req_seq: 0,
            active_review: None,
            review_run_seq: 0,
            progress_completed: 0,
            progress_total: 0,
            progress_label: String::new(),
            chat_input: String::new(),
            chat_runner_id: "claude".to_string(),
            active_chat: None,
            chat_req_seq: 0,
            status_message: "Loading PR list and runner catalog...".to_string(),
            tx: tx.clone(),
            rx,
            store_tx: Some(store_tx),
            rt: rt.clone(),
            repaint_cb: repaint_cb.clone(),
        };

        rt.spawn_blocking(move || {
            let catalog = discover_runner_catalog(&[]);
            let mut warning = None;
            let prs = match GuiPrStore::open_default() {
                Ok(store) => match store.load() {
                    Ok(st) => st.prs,
                    Err(err) => {
                        warning = Some(format!(
                            "could not load saved PR list ({})",
                            redact_secrets(&err)
                        ));
                        Vec::new()
                    }
                },
                Err(err) => {
                    warning = Some(format!(
                        "PR state store unavailable ({})",
                        redact_secrets(&err)
                    ));
                    Vec::new()
                }
            };
            send_msg(
                &tx,
                &repaint_cb,
                GuiMsg::InitialLoaded {
                    prs,
                    catalog,
                    warning,
                },
            );
        });

        state
    }

    #[cfg(test)]
    pub fn new_detached(rt: tokio::runtime::Handle) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (store_tx, _store_rx) = mpsc::unbounded_channel();
        let mut default_facets = BTreeMap::new();
        for f in Facet::ALL {
            default_facets.insert(f, true);
        }
        Self {
            loading_initial: false,
            pending_cli_pr: None,
            next_entry_id: 1,
            prs: Vec::new(),
            selected_entry_id: None,
            pr_url_input: String::new(),
            pr_url_error: None,
            selected_finding_id: None,
            facet_filter: None,
            runner_filter: None,
            consensus_only: false,
            show_settled: false,
            runner_catalog: Vec::new(),
            default_bar: QualityBar::Standard,
            default_facets,
            default_runners: BTreeMap::new(),
            launch_dialog: None,
            publish_dialog: None,
            publish_req_seq: 0,
            active_review: None,
            review_run_seq: 0,
            progress_completed: 0,
            progress_total: 0,
            progress_label: String::new(),
            chat_input: String::new(),
            chat_runner_id: "claude".to_string(),
            active_chat: None,
            chat_req_seq: 0,
            status_message: String::new(),
            tx,
            rx,
            store_tx: Some(store_tx),
            rt,
            repaint_cb: None,
        }
    }

    /// Close the persistence channel so queued writes flush and the blocking worker exits cleanly
    /// before Tokio shuts down.
    pub fn shutdown_store(&mut self) {
        self.store_tx.take();
        self.repaint_cb = None;
    }

    fn send_store(&self, op: StoreWriteOp) {
        if let Some(tx) = &self.store_tx {
            let _ = tx.send(op);
        }
    }

    fn alloc_entry_id(&mut self) -> u64 {
        let id = self.next_entry_id;
        self.next_entry_id = self.next_entry_id.wrapping_add(1).max(1);
        id
    }

    pub fn review_running(&self) -> bool {
        self.active_review.is_some()
    }

    pub fn is_reviewing_entry(&self, entry_id: u64) -> bool {
        self.active_review
            .as_ref()
            .is_some_and(|(eid, _, _)| *eid == entry_id)
    }

    pub fn chat_sending(&self) -> bool {
        self.active_chat.is_some()
    }

    pub fn selected_pr(&self) -> Option<&PrItem> {
        let id = self.selected_entry_id?;
        self.prs.iter().find(|p| p.entry_id == id)
    }

    pub fn active_review(&self) -> Option<&ReviewResult> {
        self.selected_pr().and_then(|p| p.review.as_ref())
    }

    pub fn select_pr(&mut self, entry_id: u64) {
        if self.selected_entry_id == Some(entry_id) {
            return;
        }
        if !self.prs.iter().any(|p| p.entry_id == entry_id) {
            return;
        }
        self.selected_entry_id = Some(entry_id);
        self.facet_filter = None;
        self.runner_filter = None;
        self.consensus_only = false;
        self.chat_input.clear();
        self.sync_selection();
    }

    pub fn visible_findings_iter(&self) -> impl Iterator<Item = &Finding> {
        self.active_review()
            .into_iter()
            .flat_map(|review| review.findings.iter())
            .filter(|f| self.show_settled || !f.status.is_settled())
            .filter(|f| self.facet_filter.is_none_or(|fac| f.facet == fac))
            .filter(|f| {
                self.runner_filter
                    .as_deref()
                    .is_none_or(|rid| f.sources.iter().any(|s| s.runner_id == rid))
            })
            .filter(|f| !self.consensus_only || f.agreement_count >= 2)
    }

    pub fn visible_findings(&self) -> Vec<&Finding> {
        self.visible_findings_iter().collect()
    }

    pub fn selected_finding(&self) -> Option<&Finding> {
        let mut first = None;
        for f in self.visible_findings_iter() {
            if first.is_none() {
                first = Some(f);
            }
            if self.selected_finding_id.as_deref() == Some(f.id.as_str()) {
                return Some(f);
            }
        }
        first
    }

    fn clear_entry_ephemeral_state(&mut self, entry_id: u64) {
        if self
            .launch_dialog
            .as_ref()
            .is_some_and(|d| d.entry_id == entry_id)
        {
            self.launch_dialog = None;
        }
        if self
            .publish_dialog
            .as_ref()
            .is_some_and(|d| d.entry_id == entry_id)
        {
            self.publish_dialog = None;
        }
        if self
            .active_review
            .as_ref()
            .is_some_and(|(eid, _, _)| *eid == entry_id)
        {
            if let Some((_, _, handle)) = self.active_review.take() {
                handle.abort();
            }
            self.progress_completed = 0;
            self.progress_total = 0;
            self.progress_label.clear();
        }
        if self
            .active_chat
            .as_ref()
            .is_some_and(|(eid, _, _)| *eid == entry_id)
        {
            if let Some((_, _, handle)) = self.active_chat.take() {
                handle.abort();
            }
        }
    }

    pub fn sync_selection(&mut self) {
        let next_id = self.selected_finding().map(|f| f.id.clone());
        self.selected_finding_id = next_id;
    }

    pub fn chat_for_finding(&self, finding_id: &str) -> &[ChatMessage] {
        self.selected_pr()
            .and_then(|p| p.finding_chats.get(finding_id))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Add a GitHub PR URL to Column 1, select it, persist it, and fetch its PR title in the background.
    pub fn add_pr_url(&mut self, raw_url: &str) -> bool {
        if self.loading_initial {
            self.pr_url_error = Some("Still loading saved PR list...".to_string());
            return false;
        }
        let (canonical_url, repo_slug, number) = match parse_pr_url(raw_url) {
            Ok(parsed) => parsed,
            Err(err) => {
                let msg = redact_secrets(&err);
                self.pr_url_error = Some(msg.clone());
                self.status_message = msg;
                return false;
            }
        };

        self.pr_url_error = None;
        self.pr_url_input.clear();

        if let Some(pos) = self
            .prs
            .iter()
            .position(|p| p.url.eq_ignore_ascii_case(&canonical_url))
        {
            let existing_id = self.prs[pos].entry_id;
            let existing_title = self.prs[pos].title.clone();
            if pos > 0 {
                let item = self.prs.remove(pos);
                self.prs.insert(0, item);
            }
            self.send_store(StoreWriteOp::UpsertPr {
                url: canonical_url.clone(),
                repo_slug,
                number,
                title: existing_title,
            });
            self.select_pr(existing_id);
            self.status_message = format!("Selected existing PR {canonical_url}.");
            return true;
        }

        let entry_id = self.alloc_entry_id();
        self.prs.insert(
            0,
            PrItem {
                entry_id,
                url: canonical_url.clone(),
                repo_slug: repo_slug.clone(),
                number,
                title: None,
                loading_title: true,
                status_save_seq: 0,
                review: None,
                finding_chats: BTreeMap::new(),
            },
        );
        if self.prs.len() > MAX_GUI_PRS {
            let evicted_ids: Vec<u64> = self
                .prs
                .drain(MAX_GUI_PRS..)
                .map(|evicted| evicted.entry_id)
                .collect();
            for evicted_id in evicted_ids {
                self.clear_entry_ephemeral_state(evicted_id);
            }
        }
        self.send_store(StoreWriteOp::UpsertPr {
            url: canonical_url.clone(),
            repo_slug: repo_slug.clone(),
            number,
            title: None,
        });
        self.select_pr(entry_id);
        self.status_message = format!("Added {repo_slug} #{number}. Fetching title...");

        let tx = self.tx.clone();
        let repaint = self.repaint_cb.clone();
        let url_bg = canonical_url;
        self.rt.spawn(async move {
            let res = fetch_pr_metadata_by_url(&url_bg, 30)
                .await
                .map(|m| m.title)
                .map_err(|e| redact_secrets(&e));
            send_msg(
                &tx,
                &repaint,
                GuiMsg::TitleLoaded {
                    entry_id,
                    result: res,
                },
            );
        });

        true
    }

    /// Delete a PR from Column 1, wiping its review and chat turns from memory and `gui-prs.json`,
    /// and aborting any in-flight review or chat task for that PR.
    pub fn delete_pr(&mut self, entry_id: u64) {
        let Some(pos) = self.prs.iter().position(|p| p.entry_id == entry_id) else {
            return;
        };
        let removed = self.prs.remove(pos);
        self.send_store(StoreWriteOp::DeletePr {
            url: removed.url.clone(),
        });
        self.clear_entry_ephemeral_state(entry_id);

        if self.selected_entry_id == Some(entry_id) {
            let next_id = self
                .prs
                .get(pos)
                .or_else(|| self.prs.last())
                .map(|p| p.entry_id);
            self.selected_entry_id = next_id;
            self.facet_filter = None;
            self.runner_filter = None;
            self.consensus_only = false;
            self.chat_input.clear();
            self.sync_selection();
        }
        self.status_message = format!("Deleted {}.", removed.display_slug());
    }

    /// Open the lightweight launch dialog pre-targeted at the chosen PR in Column 1.
    pub fn open_launch_dialog(&mut self, entry_id: u64) {
        if self.loading_initial || self.review_running() {
            return;
        }
        let Some(pr) = self.prs.iter().find(|p| p.entry_id == entry_id).cloned() else {
            return;
        };
        self.select_pr(entry_id);
        let mut selected_runners = self.default_runners.clone();
        for entry in &self.runner_catalog {
            if entry.kind != RunnerKind::CustomCli {
                selected_runners.entry(entry.id.clone()).or_insert(false);
            }
        }
        self.launch_dialog = Some(LaunchDialog {
            entry_id: pr.entry_id,
            pr_url: pr.url.clone(),
            pr_label: pr.display_slug(),
            pr_title: pr.title,
            bar: self.default_bar,
            enabled_facets: self.default_facets.clone(),
            selected_runners,
            extra_hint: String::new(),
            error: None,
        });
    }

    /// Validate and launch the parallel review from the open launch dialog.
    pub fn confirm_launch_review(&mut self) {
        if self.loading_initial || self.review_running() {
            return;
        }
        let Some(dlg) = self.launch_dialog.as_mut() else {
            return;
        };
        dlg.error = None;

        let facets: Vec<Facet> = Facet::ALL
            .into_iter()
            .filter(|f| *dlg.enabled_facets.get(f).unwrap_or(&true))
            .collect();
        if facets.is_empty() {
            dlg.error = Some("Select at least one specialist facet.".to_string());
            return;
        }

        let runners: Vec<String> = dlg
            .selected_runners
            .iter()
            .filter_map(|(id, &checked)| checked.then_some(id.clone()))
            .collect();
        if runners.is_empty() {
            dlg.error = Some("Select at least one runner.".to_string());
            return;
        }

        let entry_id = dlg.entry_id;
        let pr_url = dlg.pr_url.clone();
        let pr_label = dlg.pr_label.clone();
        let bar = dlg.bar;
        let extra_hints = if dlg.extra_hint.trim().is_empty() {
            Vec::new()
        } else {
            vec![dlg.extra_hint.trim().to_string()]
        };

        // Remember runner/facet/bar choices for the next one-shot review in this session
        self.default_bar = bar;
        self.default_facets = dlg.enabled_facets.clone();
        self.default_runners = dlg.selected_runners.clone();
        self.launch_dialog = None;

        if !self.prs.iter().any(|p| p.entry_id == entry_id) {
            return;
        }

        self.review_run_seq = self.review_run_seq.wrapping_add(1);
        let run_id = self.review_run_seq;
        self.progress_completed = 0;
        self.progress_total = 0;
        self.progress_label = format!("Fetching diff for {pr_label}...");
        self.status_message = format!("Reviewing {pr_label}...");

        let req = ReviewRequest {
            repo_dir: String::new(),
            base_ref: "main".to_string(),
            pr_ref: Some(pr_url),
            committed_only: true,
            facets: Some(facets),
            runners,
            route_overrides: BTreeMap::new(),
            extra_hints,
            bar: Some(bar),
            settled_ids: Vec::new(),
            allow_custom_runners: false,
            diff_budget_bytes: DEFAULT_DIFF_BUDGET_BYTES,
            context_budget_bytes: DEFAULT_CONTEXT_BUDGET_BYTES,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        };

        let tx = self.tx.clone();
        let repaint = self.repaint_cb.clone();
        let handle = self.rt.spawn(async move {
            let (ptx, mut prx) = mpsc::unbounded_channel();
            let fwd_tx = tx.clone();
            let fwd_repaint = repaint.clone();
            let fwd = tokio::spawn(async move {
                while let Some(event) = prx.recv().await {
                    send_msg(
                        &fwd_tx,
                        &fwd_repaint,
                        GuiMsg::ReviewProgress {
                            entry_id,
                            run_id,
                            event,
                        },
                    );
                }
            });
            let res = run_review(req, Some(ptx)).await;
            let _ = fwd.await;
            send_msg(
                &tx,
                &repaint,
                GuiMsg::ReviewDone {
                    entry_id,
                    run_id,
                    result: res.map_err(|e| redact_secrets(&e)),
                },
            );
        });
        self.active_review = Some((entry_id, run_id, handle.abort_handle()));
    }

    pub fn set_finding_status(&mut self, finding_id: &str, status: FindingStatus) {
        if self.loading_initial {
            return;
        }
        let Some(entry_id) = self.selected_entry_id else {
            return;
        };
        let Some(pr) = self.prs.iter_mut().find(|p| p.entry_id == entry_id) else {
            return;
        };
        let Some(rev) = pr.review.as_mut() else {
            return;
        };
        let Some(finding) = rev.findings.iter_mut().find(|f| f.id == finding_id) else {
            return;
        };
        finding.status = status;
        rev.settled_ids = collect_settled_ids(&rev.findings, &[]);
        rev.verdict = evaluate_bar(
            rev.bar,
            &rev.findings,
            &rev.failures,
            rev.execution_plan.len(),
        );
        pr.status_save_seq = pr.status_save_seq.wrapping_add(1);
        let seq = pr.status_save_seq;
        let pr_url = pr.url.clone();

        self.sync_selection();
        self.status_message = format!("Marked '{finding_id}' as {}.", status.as_str());
        self.send_store(StoreWriteOp::SetFindingStatus {
            entry_id,
            seq,
            url: pr_url,
            finding_id: finding_id.to_string(),
            status,
        });
    }

    pub fn open_publish_dialog_by_id(&mut self, finding_id: &str) {
        if let Some(finding) = self
            .active_review()
            .and_then(|r| r.findings.iter().find(|f| f.id == finding_id))
            .cloned()
        {
            self.open_publish_dialog(&finding);
        }
    }

    pub fn open_publish_dialog(&mut self, finding: &Finding) {
        if self.loading_initial {
            return;
        }
        let Some(pr) = self.selected_pr() else {
            return;
        };
        let entry_id = pr.entry_id;
        let pr_ref = pr.url.clone();
        self.publish_req_seq = self.publish_req_seq.wrapping_add(1);
        self.publish_dialog = Some(PublishDialog {
            entry_id,
            req_id: self.publish_req_seq,
            pr_ref,
            body: format_pr_comment(finding),
            confirmed: false,
            publishing: false,
            error: None,
        });
    }

    pub fn confirm_and_publish(&mut self) {
        if self.loading_initial {
            return;
        }
        let Some(dlg) = self.publish_dialog.as_mut() else {
            return;
        };
        if !dlg.confirmed || dlg.publishing {
            return;
        }
        let raw_ref = dlg.pr_ref.trim();
        let canonical_url = match parse_pr_url(raw_ref) {
            Ok((url, _, _)) => url,
            Err(err) => {
                let msg = redact_secrets(&err);
                dlg.error = Some(msg.clone());
                self.status_message = msg;
                return;
            }
        };
        dlg.pr_ref = canonical_url.clone();
        dlg.error = None;
        dlg.publishing = true;
        let entry_id = dlg.entry_id;
        let req_id = dlg.req_id;
        let body = dlg.body.clone();
        let tx = self.tx.clone();
        let repaint = self.repaint_cb.clone();
        self.status_message = format!("Publishing confirmed comment to {canonical_url}...");

        self.rt.spawn(async move {
            let res = publish_pr_comment(Path::new(""), &canonical_url, &body, true, 60).await;
            send_msg(
                &tx,
                &repaint,
                GuiMsg::PublishDone {
                    entry_id,
                    req_id,
                    result: res.map_err(|e| redact_secrets(&e)),
                },
            );
        });
    }

    pub fn trigger_chat_send(&mut self, finding_id: String) {
        if self.loading_initial || self.chat_sending() {
            return;
        }
        let question = self.chat_input.trim().to_string();
        if question.is_empty() {
            return;
        }
        let Some(entry_id) = self.selected_entry_id else {
            return;
        };
        let Some(pr) = self.prs.iter_mut().find(|p| p.entry_id == entry_id) else {
            return;
        };
        let Some(review) = pr.review.clone() else {
            return;
        };

        self.chat_input.clear();
        self.chat_req_seq = self.chat_req_seq.wrapping_add(1);
        let chat_id = self.chat_req_seq;

        let pr_url = pr.url.clone();
        let runner_id = self.chat_runner_id.clone();
        let user_msg = ChatMessage {
            role: ChatRole::User,
            content: question.clone(),
            runner_id: None,
        };
        let history = pr.finding_chats.entry(finding_id.clone()).or_default();
        let prior_history = history.clone();
        history.push(user_msg.clone());
        if history.len() > MAX_IN_MEMORY_CHAT_TURNS {
            let drop_n = history.len() - MAX_IN_MEMORY_CHAT_TURNS;
            history.drain(..drop_n);
        }

        self.send_store(StoreWriteOp::AppendChat {
            url: pr_url,
            finding_id: finding_id.clone(),
            messages: vec![user_msg],
        });

        self.status_message = format!("Asking {runner_id}...");
        let tx = self.tx.clone();
        let repaint = self.repaint_cb.clone();
        let handle = self.rt.spawn(async move {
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
                    entry_id,
                    chat_id,
                    finding_id,
                    result: res.map_err(|e| redact_secrets(&e)),
                },
            );
        });
        self.active_chat = Some((entry_id, chat_id, handle.abort_handle()));
    }

    pub fn drain_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                GuiMsg::InitialLoaded {
                    prs,
                    catalog,
                    warning,
                } => {
                    self.loading_initial = false;
                    self.runner_catalog = catalog;
                    self.default_runners.clear();
                    let mut picked_one = false;
                    for entry in &self.runner_catalog {
                        if entry.kind == RunnerKind::CustomCli {
                            continue;
                        }
                        let auto_select = !picked_one && entry.configured;
                        if auto_select {
                            picked_one = true;
                        }
                        self.default_runners.insert(entry.id.clone(), auto_select);
                    }
                    self.chat_runner_id = self
                        .runner_catalog
                        .iter()
                        .find(|r| r.configured && r.kind != RunnerKind::CustomCli)
                        .map(|r| r.id.clone())
                        .unwrap_or_else(|| "claude".to_string());

                    self.prs.clear();
                    for saved in prs.into_iter().take(MAX_GUI_PRS) {
                        let entry_id = self.alloc_entry_id();
                        self.prs.push(PrItem {
                            entry_id,
                            url: saved.url,
                            repo_slug: saved.repo_slug,
                            number: saved.number,
                            title: saved.title,
                            loading_title: false,
                            status_save_seq: 0,
                            review: saved.review,
                            finding_chats: saved.finding_chats,
                        });
                    }
                    self.selected_entry_id = self.prs.first().map(|p| p.entry_id);
                    self.sync_selection();

                    if let Some(cli_pr) = self.pending_cli_pr.take() {
                        self.add_pr_url(&cli_pr);
                    } else {
                        self.status_message = match warning {
                            Some(w) => format!(
                                "Loaded {} PR(s) — warning: {}",
                                self.prs.len(),
                                redact_secrets(&w)
                            ),
                            None if self.prs.is_empty() => {
                                "Paste a GitHub PR URL in the left column to start a review."
                                    .to_string()
                            }
                            None => format!("Loaded {} PR(s).", self.prs.len()),
                        };
                    }
                }
                GuiMsg::TitleLoaded { entry_id, result } => {
                    let Some(pr) = self.prs.iter_mut().find(|p| p.entry_id == entry_id) else {
                        continue;
                    };
                    pr.loading_title = false;
                    let display_slug = pr.display_slug();
                    match result {
                        Ok(title) => {
                            let clean = title.trim().to_string();
                            if !clean.is_empty() {
                                pr.title = Some(clean.clone());
                                let url = pr.url.clone();
                                let slug = pr.repo_slug.clone();
                                let number = pr.number;
                                if let Some(dlg) = self.launch_dialog.as_mut() {
                                    if dlg.entry_id == entry_id {
                                        dlg.pr_title = Some(clean.clone());
                                    }
                                }
                                self.send_store(StoreWriteOp::UpsertPr {
                                    url,
                                    repo_slug: slug,
                                    number,
                                    title: Some(clean),
                                });
                            }
                            if !self.review_running() {
                                self.status_message = format!("Ready to review {display_slug}.");
                            }
                        }
                        Err(err) => {
                            if !self.review_running() {
                                self.status_message = format!(
                                    "Could not load title for {display_slug}: {}",
                                    redact_secrets(&err)
                                );
                            }
                        }
                    }
                }
                GuiMsg::ReviewProgress {
                    entry_id,
                    run_id,
                    event,
                } => {
                    if !self
                        .active_review
                        .as_ref()
                        .is_some_and(|(eid, rid, _)| *eid == entry_id && *rid == run_id)
                    {
                        continue;
                    }
                    match event {
                        ProgressEvent::LoadingDiff => {
                            self.progress_label = "Fetching PR diff...".to_string();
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
                GuiMsg::ReviewDone {
                    entry_id,
                    run_id,
                    result,
                } => {
                    if !self
                        .active_review
                        .as_ref()
                        .is_some_and(|(eid, rid, _)| *eid == entry_id && *rid == run_id)
                    {
                        continue;
                    }
                    self.active_review = None;
                    self.progress_label.clear();

                    let Some(pr) = self.prs.iter_mut().find(|p| p.entry_id == entry_id) else {
                        continue;
                    };
                    match result {
                        Ok(review) => {
                            if let Some(title) = &review.target.pr_title {
                                let trimmed = title.trim();
                                if !trimmed.is_empty() {
                                    pr.title = Some(trimmed.to_string());
                                }
                            }
                            let live_ids: std::collections::BTreeSet<&str> =
                                review.findings.iter().map(|f| f.id.as_str()).collect();
                            pr.finding_chats
                                .retain(|fid, _| live_ids.contains(fid.as_str()));
                            pr.status_save_seq = pr.status_save_seq.wrapping_add(1);
                            let count = review.findings.len();
                            let verdict = review.verdict.kind.as_str().to_uppercase();
                            let pr_url = pr.url.clone();
                            let slug = pr.display_slug();
                            pr.review = Some(review.clone());
                            if self
                                .active_chat
                                .as_ref()
                                .is_some_and(|(eid, _, _)| *eid == entry_id)
                            {
                                if let Some((_, _, handle)) = self.active_chat.take() {
                                    handle.abort();
                                }
                            }
                            self.send_store(StoreWriteOp::SetPrReview {
                                url: pr_url,
                                review: Box::new(review),
                            });
                            if self.selected_entry_id == Some(entry_id) {
                                self.runner_filter = None;
                                self.sync_selection();
                            }
                            self.status_message =
                                format!("{slug} finished: {verdict} ({count} finding(s)).");
                        }
                        Err(err) => {
                            self.status_message = format!(
                                "Review failed for {}: {}",
                                pr.display_slug(),
                                redact_secrets(&err)
                            );
                        }
                    }
                }
                GuiMsg::ChatDone {
                    entry_id,
                    chat_id,
                    finding_id,
                    result,
                } => {
                    if !self
                        .active_chat
                        .as_ref()
                        .is_some_and(|(eid, cid, _)| *eid == entry_id && *cid == chat_id)
                    {
                        continue;
                    }
                    self.active_chat = None;
                    let Some(pr) = self.prs.iter_mut().find(|p| p.entry_id == entry_id) else {
                        continue;
                    };
                    match result {
                        Ok(msg) => {
                            let finding_exists = pr
                                .review
                                .as_ref()
                                .is_some_and(|r| r.findings.iter().any(|f| f.id == finding_id));
                            if !finding_exists {
                                continue;
                            }
                            let pr_url = pr.url.clone();
                            let turns = pr.finding_chats.entry(finding_id.clone()).or_default();
                            turns.push(msg.clone());
                            if turns.len() > MAX_IN_MEMORY_CHAT_TURNS {
                                let drop_n = turns.len() - MAX_IN_MEMORY_CHAT_TURNS;
                                turns.drain(..drop_n);
                            }
                            self.send_store(StoreWriteOp::AppendChat {
                                url: pr_url,
                                finding_id,
                                messages: vec![msg],
                            });
                            self.status_message = "Chat reply received.".to_string();
                        }
                        Err(err) => {
                            self.status_message = format!("Chat failed: {}", redact_secrets(&err));
                        }
                    }
                }
                GuiMsg::PublishDone {
                    entry_id,
                    req_id,
                    result,
                } => {
                    let matches = self
                        .publish_dialog
                        .as_ref()
                        .is_some_and(|d| d.entry_id == entry_id && d.req_id == req_id);
                    if !matches {
                        continue;
                    }
                    match result {
                        Ok(url) => {
                            self.publish_dialog = None;
                            self.status_message =
                                format!("Published to PR: {}", redact_secrets(&url));
                        }
                        Err(err) => {
                            let safe_err = redact_secrets(&err);
                            if let Some(dlg) = self.publish_dialog.as_mut() {
                                dlg.publishing = false;
                                dlg.error = Some(safe_err.clone());
                            }
                            self.status_message = format!("Publish failed: {safe_err}");
                        }
                    }
                }
                GuiMsg::StatusSaved {
                    entry_id,
                    seq,
                    result,
                } => match result {
                    Ok(Some(updated)) => {
                        if let Some(pr) = self.prs.iter_mut().find(|p| p.entry_id == entry_id) {
                            let same_review =
                                pr.review.as_ref().is_some_and(|r| r.id == updated.id);
                            if seq == pr.status_save_seq && same_review {
                                pr.review = Some(updated);
                                if self.selected_entry_id == Some(entry_id) {
                                    self.sync_selection();
                                }
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        self.status_message = format!("Save warning: {}", redact_secrets(&err));
                    }
                },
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

    fn demo_review(pr_url: &str, id: &str) -> ReviewResult {
        ReviewResult {
            id: id.into(),
            created_at_unix: 1,
            target: ReviewTarget {
                repo_dir: String::new(),
                base_ref: "main".into(),
                pr_number: Some(10),
                pr_url: Some(pr_url.into()),
                pr_title: Some("Demo PR".into()),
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
    fn add_pr_url_validates_deduplicates_case_insensitively_and_promotes() {
        let runtime = rt();
        let mut st = GuiState::new_detached(runtime.handle().clone());

        assert!(!st.add_pr_url("42"));
        assert!(st.pr_url_error.is_some());
        assert!(st.prs.is_empty());

        assert!(st.add_pr_url("https://github.com/HerrLapsus/pruenzli/pull/10/files#diff-1"));
        assert_eq!(st.prs.len(), 1);
        assert_eq!(
            st.prs[0].url,
            "https://github.com/HerrLapsus/pruenzli/pull/10"
        );
        let id10 = st.prs[0].entry_id;

        assert!(st.add_pr_url("https://github.com/HerrLapsus/pruenzli/pull/11"));
        assert_eq!(st.prs.len(), 2);
        assert_eq!(st.prs[0].number, 11);

        // Re-adding PR #10 with different casing deduplicates and promotes to top
        assert!(st.add_pr_url("https://github.com/herrlapsus/pruenzli/pull/10"));
        assert_eq!(st.prs.len(), 2);
        assert_eq!(st.prs[0].entry_id, id10);
        assert_eq!(st.selected_entry_id, Some(id10));
    }

    #[test]
    fn delete_pr_wipes_state_and_entry_id_blocks_stale_completions_after_readd() {
        let runtime = rt();
        let mut st = GuiState::new_detached(runtime.handle().clone());
        let url = "https://github.com/HerrLapsus/pruenzli/pull/10";
        assert!(st.add_pr_url(url));
        let old_id = st.prs[0].entry_id;
        let dummy = runtime.spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        st.active_review = Some((old_id, 1, dummy.abort_handle()));

        st.delete_pr(old_id);
        assert!(st.prs.is_empty());
        assert!(!st.review_running());

        assert!(st.add_pr_url(url));
        let new_id = st.prs[0].entry_id;
        assert_ne!(old_id, new_id);

        let _ = st.tx.send(GuiMsg::TitleLoaded {
            entry_id: old_id,
            result: Ok("Stale Title".into()),
        });
        let _ = st.tx.send(GuiMsg::ReviewProgress {
            entry_id: old_id,
            run_id: 1,
            event: ProgressEvent::LoadingDiff,
        });
        let _ = st.tx.send(GuiMsg::ReviewDone {
            entry_id: old_id,
            run_id: 1,
            result: Ok(demo_review(url, "rev-stale")),
        });
        let _ = st.tx.send(GuiMsg::ChatDone {
            entry_id: old_id,
            chat_id: 1,
            finding_id: "f-demo-1".into(),
            result: Ok(ChatMessage {
                role: ChatRole::Assistant,
                content: "stale".into(),
                runner_id: None,
            }),
        });
        st.drain_messages();
        assert!(st.prs[0].review.is_none());
        assert!(st.prs[0].title.is_none());
        assert!(st.prs[0].finding_chats.is_empty());
    }

    #[test]
    fn set_finding_status_updates_verdict_optimistically_and_blocks_stale_status_vs_review_done() {
        let runtime = rt();
        let mut st = GuiState::new_detached(runtime.handle().clone());
        let url_a = "https://github.com/HerrLapsus/pruenzli/pull/10";
        let url_b = "https://github.com/HerrLapsus/pruenzli/pull/11";
        assert!(st.add_pr_url(url_a));
        let id_a = st.prs[0].entry_id;
        st.prs[0].review = Some(demo_review(url_a, "rev-a-1"));
        assert!(st.add_pr_url(url_b));
        let id_b = st.prs[0].entry_id;
        st.prs[0].review = Some(demo_review(url_b, "rev-b-1"));

        st.select_pr(id_a);
        st.set_finding_status("f-demo-1", FindingStatus::Fixed);
        let seq_a = st
            .prs
            .iter()
            .find(|p| p.entry_id == id_a)
            .unwrap()
            .status_save_seq;
        assert_eq!(
            st.prs
                .iter()
                .find(|p| p.entry_id == id_a)
                .unwrap()
                .review
                .as_ref()
                .unwrap()
                .verdict
                .kind,
            VerdictKind::Ready
        );

        st.select_pr(id_b);
        st.set_finding_status("f-demo-1", FindingStatus::Dismissed);

        let dummy = runtime.spawn(async {});
        st.active_review = Some((id_a, 7, dummy.abort_handle()));
        let _ = st.tx.send(GuiMsg::ReviewDone {
            entry_id: id_a,
            run_id: 7,
            result: Ok(demo_review(url_a, "rev-a-2")),
        });
        let _ = st.tx.send(GuiMsg::StatusSaved {
            entry_id: id_a,
            seq: seq_a,
            result: Ok(Some(demo_review(url_a, "rev-a-1"))),
        });
        st.drain_messages();
        assert_eq!(
            st.prs
                .iter()
                .find(|p| p.entry_id == id_a)
                .unwrap()
                .review
                .as_ref()
                .unwrap()
                .id,
            "rev-a-2"
        );
    }

    #[test]
    fn confirm_and_publish_validates_pr_url_upfront_and_redacts_secrets() {
        let runtime = rt();
        let mut st = GuiState::new_detached(runtime.handle().clone());
        let url = "https://github.com/HerrLapsus/pruenzli/pull/10";
        assert!(st.add_pr_url(url));
        st.prs[0].review = Some(demo_review(url, "rev-1"));
        st.sync_selection();

        let f = st.selected_finding().unwrap().clone();
        st.open_publish_dialog(&f);
        let dlg = st.publish_dialog.as_mut().unwrap();
        dlg.confirmed = true;
        dlg.pr_ref = "https://user:ghp_1234567890abcdef@github.com/o/r/pull/10".into();
        st.confirm_and_publish();

        let dlg = st.publish_dialog.as_ref().unwrap();
        assert!(!dlg.publishing);
        assert!(dlg.error.is_some());
        assert!(!st.status_message.contains("ghp_1234567890abcdef"));
    }

    #[test]
    fn initial_loaded_gates_actions_and_applies_pending_cli_pr() {
        let runtime = rt();
        let mut st = GuiState::new_detached(runtime.handle().clone());
        st.loading_initial = true;
        st.pending_cli_pr = Some("https://github.com/HerrLapsus/pruenzli/pull/99".into());

        assert!(!st.add_pr_url("https://github.com/HerrLapsus/pruenzli/pull/1"));

        let _ = st.tx.send(GuiMsg::InitialLoaded {
            prs: vec![],
            catalog: vec![],
            warning: None,
        });
        st.drain_messages();
        assert!(!st.loading_initial);
        assert_eq!(st.prs.len(), 1);
        assert_eq!(st.prs[0].number, 99);
    }

    #[test]
    fn launch_dialog_validates_facets_and_runners() {
        let runtime = rt();
        let mut st = GuiState::new_detached(runtime.handle().clone());
        assert!(st.add_pr_url("https://github.com/HerrLapsus/pruenzli/pull/10"));
        let eid = st.prs[0].entry_id;

        st.open_launch_dialog(eid);
        assert!(st.launch_dialog.is_some());

        // No runners selected -> validation error inside dialog
        st.confirm_launch_review();
        assert!(!st.review_running());
        assert!(st
            .launch_dialog
            .as_ref()
            .and_then(|d| d.error.as_deref())
            .is_some_and(|e| e.contains("runner")));

        // No facets selected -> validation error inside dialog
        let dlg = st.launch_dialog.as_mut().unwrap();
        for v in dlg.enabled_facets.values_mut() {
            *v = false;
        }
        dlg.selected_runners.insert("claude".into(), true);
        st.confirm_launch_review();
        assert!(!st.review_running());
        assert!(st
            .launch_dialog
            .as_ref()
            .and_then(|d| d.error.as_deref())
            .is_some_and(|e| e.contains("facet")));
    }

    #[test]
    fn publish_dialog_requires_confirm_retains_error_and_checks_req_id() {
        let runtime = rt();
        let mut st = GuiState::new_detached(runtime.handle().clone());
        let url = "https://github.com/HerrLapsus/pruenzli/pull/10";
        assert!(st.add_pr_url(url));
        let eid = st.prs[0].entry_id;
        st.prs[0].review = Some(demo_review(url, "rev-1"));
        st.sync_selection();

        let f = st.selected_finding().unwrap().clone();
        st.open_publish_dialog(&f);
        assert!(st.publish_dialog.as_ref().is_some_and(|d| !d.confirmed));
        st.confirm_and_publish();
        assert!(st.publish_dialog.as_ref().is_some_and(|d| !d.publishing));

        let req1 = st.publish_dialog.as_ref().unwrap().req_id;
        st.open_publish_dialog(&f);
        let req2 = st.publish_dialog.as_ref().unwrap().req_id;
        assert_ne!(req1, req2);
        st.publish_dialog.as_mut().unwrap().publishing = true;

        // Stale req1 completion ignored
        let _ = st.tx.send(GuiMsg::PublishDone {
            entry_id: eid,
            req_id: req1,
            result: Ok("https://github.com/o/r/pull/10#c1".into()),
        });
        st.drain_messages();
        assert!(st.publish_dialog.is_some());

        // Error retains dialog & pr_ref
        let _ = st.tx.send(GuiMsg::PublishDone {
            entry_id: eid,
            req_id: req2,
            result: Err("gh auth expired".into()),
        });
        st.drain_messages();
        let dlg = st.publish_dialog.as_ref().unwrap();
        assert!(!dlg.publishing);
        assert_eq!(dlg.pr_ref, url);
        assert_eq!(dlg.error.as_deref(), Some("gh auth expired"));

        // Success closes dialog
        let _ = st.tx.send(GuiMsg::PublishDone {
            entry_id: eid,
            req_id: req2,
            result: Ok("https://github.com/o/r/pull/10#c2".into()),
        });
        st.drain_messages();
        assert!(st.publish_dialog.is_none());
    }

    #[test]
    fn visible_findings_filters_and_shutdown_closes_store() {
        let runtime = rt();
        let mut st = GuiState::new_detached(runtime.handle().clone());
        let url = "https://github.com/HerrLapsus/pruenzli/pull/10";
        assert!(st.add_pr_url(url));
        let mut rev = demo_review(url, "rev-1");
        let mut second = rev.findings[0].clone();
        second.id = "f-demo-2".into();
        second.facet = Facet::Performance;
        second.agreement_count = 1;
        second.status = FindingStatus::Dismissed;
        rev.findings.push(second);
        st.prs[0].review = Some(rev);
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

        st.shutdown_store();
        assert!(st.store_tx.is_none());
    }
}
