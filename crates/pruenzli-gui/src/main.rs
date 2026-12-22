//! Standalone single-binary native 3-column Desktop GUI for `pruenzli` (`eframe`/`egui`).
//!
//! Layout:
//! 1. Left column: PR list (quick-add by GitHub PR URL + only `Review` and `Delete` actions).
//! 2. Middle column: Findings list with facet/runner/consensus/settled filters.
//! 3. Right column: Finding detail, inline syntax-highlighted diff hunk, and per-finding chat.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod state;
mod theme;

use crate::state::GuiState;
use crate::theme::{
    build_highlighted_snippet_job, configure_theme, severity_color, status_color, verdict_color,
    ACCENT_CYAN, BG_CARD, BG_CODE, BORDER_SUBTLE, TEXT_MUTED,
};
use eframe::egui::{self, Color32, Frame, Margin, RichText, ScrollArea, Stroke};
use pruenzli_core::render::format_finding_for_agent;
use pruenzli_core::review::{ChatRole, Facet, FindingStatus, QualityBar, RunnerKind};
use pruenzli_engine::proc::redact_secrets;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console() {
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // SAFETY: Standard Win32 API call with documented ATTACH_PARENT_PROCESS constant.
    // Returns 0 when launched without a parent console (e.g. Explorer double-click), which is safe.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(all(windows, not(debug_assertions))))]
fn attach_parent_console() {}

#[derive(Debug, PartialEq, Eq)]
enum GuiCliCmd {
    Help,
    Version,
    Run { pr_url: Option<String> },
}

fn parse_gui_args(args: &[String]) -> Result<GuiCliCmd, String> {
    let mut pr_url: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" | "help" => return Ok(GuiCliCmd::Help),
            "-V" | "--version" | "version" => return Ok(GuiCliCmd::Version),
            "--pr" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value for --pr".to_string())?;
                if val.starts_with('-') {
                    return Err(format!("missing value for --pr (got '{val}')"));
                }
                pr_url = Some(val.clone());
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
        i += 1;
    }
    Ok(GuiCliCmd::Run { pr_url })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SnippetCacheKey {
    entry_id: u64,
    review_id: String,
    finding_id: String,
    path: String,
    start_line: usize,
    end_line: usize,
    dpi_bits: u32,
}

struct CachedSnippet {
    key: SnippetCacheKey,
    galley: Arc<egui::Galley>,
}

struct PruenzliGuiApp {
    state: GuiState,
    snippet_cache: Option<CachedSnippet>,
    rt: Option<tokio::runtime::Runtime>,
}

impl eframe::App for PruenzliGuiApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Close the store channel first so the blocking store worker flushes and exits cleanly,
        // preventing Tokio shutdown from stalling until the timeout.
        self.state.shutdown_store();
        if let Some(rt) = self.rt.take() {
            rt.shutdown_timeout(Duration::from_secs(2));
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.state.drain_messages();

        // Minimal Top Bar
        egui::TopBottomPanel::top("pruenzli_topbar")
            .frame(
                Frame::default()
                    .fill(theme::BG_PANEL)
                    .inner_margin(Margin::symmetric(12, 8))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("pruenzli")
                            .strong()
                            .size(16.0)
                            .color(ACCENT_CYAN),
                    );
                    if let Some(pr) = self.state.selected_pr() {
                        ui.separator();
                        ui.label(RichText::new(pr.display_slug()).strong().monospace());
                        if let Some(title) = &pr.title {
                            ui.label(RichText::new(title).color(TEXT_MUTED));
                        }
                    }
                });
            });

        // Bottom Status & Live Progress Bar
        egui::TopBottomPanel::bottom("pruenzli_bottombar")
            .frame(
                Frame::default()
                    .fill(theme::BG_PANEL)
                    .inner_margin(Margin::symmetric(12, 6))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if self.state.review_running() {
                        let frac = if self.state.progress_total > 0 {
                            self.state.progress_completed as f32 / self.state.progress_total as f32
                        } else {
                            0.15
                        };
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_width(240.0)
                                .text(&self.state.progress_label)
                                .animate(true),
                        );
                        ui.separator();
                    }
                    ui.label(RichText::new(&self.state.status_message).color(TEXT_MUTED));
                });
            });

        // Column 1: List of PRs (Quick-add URL + Review / Delete)
        egui::SidePanel::left("pruenzli_prs_panel")
            .default_width(280.0)
            .min_width(230.0)
            .resizable(true)
            .show(ctx, |ui| {
                self.render_pr_list_column(ui);
            });

        // Column 2: List of Findings
        egui::SidePanel::left("pruenzli_findings_panel")
            .default_width(340.0)
            .min_width(250.0)
            .resizable(true)
            .show(ctx, |ui| {
                self.render_findings_column(ui);
            });

        // Column 3: Finding Details including Inline Syntax-Highlighted Hunk & Per-Finding Chat
        egui::CentralPanel::default().show(ctx, |ui| {
            self.render_detail_column(ctx, ui);
        });

        // Lightweight Modals
        if self.state.launch_dialog.is_some() {
            self.render_launch_modal(ctx);
        }
        if self.state.publish_dialog.is_some() {
            self.render_publish_modal(ctx);
        }
    }
}

impl PruenzliGuiApp {
    fn render_pr_list_column(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Pull Requests").strong().size(14.5));
        ui.add_space(6.0);

        let mut add_requested = false;
        ui.horizontal(|ui| {
            let edit = ui.add_enabled(
                !self.state.loading_initial,
                egui::TextEdit::singleline(&mut self.state.pr_url_input)
                    .desired_width((ui.available_width() - 56.0).max(120.0))
                    .hint_text("https://github.com/owner/repo/pull/42"),
            );
            let non_empty = !self.state.pr_url_input.trim().is_empty();
            let enter = non_empty
                && edit.lost_focus()
                && ui.input(|i| i.key_pressed(egui::Key::Enter) && i.modifiers.is_none());
            let add_clicked = ui
                .add_enabled(
                    !self.state.loading_initial && non_empty,
                    egui::Button::new("Add"),
                )
                .clicked();
            if enter || add_clicked {
                add_requested = true;
            }
        });
        if add_requested {
            let raw = self.state.pr_url_input.clone();
            self.state.add_pr_url(&raw);
        }

        if let Some(err) = &self.state.pr_url_error {
            ui.add_space(4.0);
            ui.label(
                RichText::new(err)
                    .small()
                    .color(Color32::from_rgb(255, 106, 112)),
            );
        }

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);

        if self.state.prs.is_empty() {
            ui.add_space(12.0);
            ui.label(
                RichText::new("Paste a GitHub PR URL above and click Add.")
                    .small()
                    .color(TEXT_MUTED),
            );
            return;
        }

        let mut select_id: Option<u64> = None;
        let mut review_id: Option<u64> = None;
        let mut delete_id: Option<u64> = None;

        let selected_entry = self.state.selected_entry_id;
        let any_review_running = self.state.review_running();
        let loading_initial = self.state.loading_initial;

        ScrollArea::vertical()
            .id_salt("pr_list_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for pr in &self.state.prs {
                    let is_selected = selected_entry == Some(pr.entry_id);
                    let is_running_this = self.state.is_reviewing_entry(pr.entry_id);
                    let bg = if is_selected {
                        Color32::from_rgb(35, 52, 78)
                    } else {
                        BG_CARD
                    };
                    let stroke = if is_selected {
                        Stroke::new(1.5_f32, ACCENT_CYAN)
                    } else {
                        Stroke::new(1.0_f32, BORDER_SUBTLE)
                    };

                    let card_resp = ui
                        .scope_builder(
                            egui::UiBuilder::new()
                                .id_salt(("pr_card", pr.entry_id))
                                .sense(egui::Sense::click()),
                            |ui| {
                                ui.style_mut().interaction.selectable_labels = false;
                                Frame::default()
                                    .fill(bg)
                                    .stroke(stroke)
                                    .corner_radius(6.0)
                                    .inner_margin(Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new(pr.display_slug())
                                                    .strong()
                                                    .monospace()
                                                    .color(ACCENT_CYAN),
                                            );
                                            if is_running_this {
                                                ui.label(
                                                    RichText::new("RUNNING")
                                                        .small()
                                                        .strong()
                                                        .color(Color32::from_rgb(245, 198, 74)),
                                                );
                                            } else if let Some(rev) = &pr.review {
                                                ui.label(
                                                    RichText::new(format!(
                                                        " {} ",
                                                        rev.verdict.kind.as_str().to_uppercase()
                                                    ))
                                                    .small()
                                                    .strong()
                                                    .color(Color32::BLACK)
                                                    .background_color(verdict_color(
                                                        rev.verdict.kind,
                                                    )),
                                                );
                                            }
                                        });

                                        if let Some(title) = &pr.title {
                                            ui.label(RichText::new(title).small());
                                        } else if pr.loading_title {
                                            ui.label(
                                                RichText::new("Loading PR title…")
                                                    .small()
                                                    .color(TEXT_MUTED),
                                            );
                                        }

                                        if let Some(rev) = &pr.review {
                                            let open_cnt = rev
                                                .findings
                                                .iter()
                                                .filter(|f| !f.status.is_settled())
                                                .count();
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} finding(s) · {} open",
                                                    rev.findings.len(),
                                                    open_cnt
                                                ))
                                                .small()
                                                .color(TEXT_MUTED),
                                            );
                                        }

                                        ui.add_space(6.0);
                                        ui.horizontal(|ui| {
                                            if ui
                                                .add_enabled(
                                                    !loading_initial && !any_review_running,
                                                    egui::Button::new(if is_running_this {
                                                        "Reviewing…"
                                                    } else {
                                                        "Review"
                                                    })
                                                    .small(),
                                                )
                                                .clicked()
                                            {
                                                review_id = Some(pr.entry_id);
                                            }
                                            if ui.small_button("Delete").clicked() {
                                                delete_id = Some(pr.entry_id);
                                            }
                                        });
                                    });
                            },
                        )
                        .response;

                    if card_resp.clicked() {
                        select_id = Some(pr.entry_id);
                    }
                    ui.add_space(6.0);
                }
            });

        if let Some(id) = delete_id {
            self.state.delete_pr(id);
        } else if let Some(id) = review_id {
            self.state.open_launch_dialog(id);
        } else if let Some(id) = select_id {
            self.state.select_pr(id);
        }
    }

    fn render_findings_column(&mut self, ui: &mut egui::Ui) {
        if let Some(rev) = self.state.active_review() {
            ui.horizontal_wrapped(|ui| {
                let v_color = verdict_color(rev.verdict.kind);
                ui.label(
                    RichText::new(format!(" {} ", rev.verdict.kind.as_str().to_uppercase()))
                        .strong()
                        .color(Color32::BLACK)
                        .background_color(v_color),
                );
                ui.label(
                    RichText::new(format!(
                        "bar: {} · {} files",
                        rev.bar.as_str(),
                        rev.diff_files_count,
                    ))
                    .small()
                    .color(TEXT_MUTED),
                );
            });
            ui.add_space(4.0);
        }

        // Filter Controls
        ui.horizontal_wrapped(|ui| {
            let facet_text = self.state.facet_filter.map_or("All facets", |f| f.label());
            egui::ComboBox::from_id_salt("facet_filter")
                .selected_text(facet_text)
                .width(110.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(self.state.facet_filter.is_none(), "All facets")
                        .clicked()
                    {
                        self.state.facet_filter = None;
                        self.state.sync_selection();
                    }
                    for f in Facet::ALL {
                        if ui
                            .selectable_label(self.state.facet_filter == Some(f), f.label())
                            .clicked()
                        {
                            self.state.facet_filter = Some(f);
                            self.state.sync_selection();
                        }
                    }
                });

            let mut picked_runner: Option<Option<String>> = None;
            {
                let runner_text = self.state.runner_filter.as_deref().unwrap_or("All runners");
                egui::ComboBox::from_id_salt("runner_filter")
                    .selected_text(runner_text)
                    .width(120.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(self.state.runner_filter.is_none(), "All runners")
                            .clicked()
                        {
                            picked_runner = Some(None);
                        }
                        if let Some(rev) = self.state.active_review() {
                            for r in &rev.runners {
                                if ui
                                    .selectable_label(
                                        self.state.runner_filter.as_deref() == Some(r.as_str()),
                                        r,
                                    )
                                    .clicked()
                                {
                                    picked_runner = Some(Some(r.clone()));
                                }
                            }
                        }
                    });
            }
            if let Some(next_runner) = picked_runner {
                self.state.runner_filter = next_runner;
                self.state.sync_selection();
            }
        });

        ui.horizontal(|ui| {
            if ui
                .checkbox(&mut self.state.consensus_only, "Consensus (2+)")
                .changed()
            {
                self.state.sync_selection();
            }
            if ui
                .checkbox(&mut self.state.show_settled, "Show settled")
                .changed()
            {
                self.state.sync_selection();
            }
        });
        ui.separator();

        let mut clicked_id: Option<String> = None;
        {
            let visible = self.state.visible_findings();
            if visible.is_empty() {
                ui.add_space(16.0);
                if self.state.active_review().is_some() {
                    ui.label(
                        RichText::new("No findings match the current filters.").color(TEXT_MUTED),
                    );
                } else if self.state.selected_pr().is_some() {
                    ui.label(
                        RichText::new(
                            "Not reviewed yet.\nClick 'Review' on this PR in the left column.",
                        )
                        .color(TEXT_MUTED),
                    );
                } else {
                    ui.label(
                        RichText::new("Add a GitHub PR URL in the left column to begin.")
                            .color(TEXT_MUTED),
                    );
                }
                return;
            }

            let selected_id = self
                .state
                .selected_finding_id
                .as_deref()
                .filter(|id| visible.iter().any(|f| f.id == *id))
                .or_else(|| visible.first().map(|f| f.id.as_str()));
            ScrollArea::vertical()
                .id_salt("findings_list_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for finding in &visible {
                        let is_selected = selected_id == Some(finding.id.as_str());
                        let bg = if is_selected {
                            Color32::from_rgb(35, 52, 78)
                        } else {
                            BG_CARD
                        };
                        let stroke = if is_selected {
                            Stroke::new(1.5_f32, ACCENT_CYAN)
                        } else {
                            Stroke::new(1.0_f32, BORDER_SUBTLE)
                        };
                        let resp = Frame::default()
                            .fill(bg)
                            .stroke(stroke)
                            .corner_radius(6.0)
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(finding.severity.badge())
                                            .strong()
                                            .small()
                                            .color(severity_color(finding.severity)),
                                    );
                                    ui.label(
                                        RichText::new(finding.facet.as_str())
                                            .small()
                                            .color(ACCENT_CYAN),
                                    );
                                    if finding.agreement_count > 1 {
                                        ui.label(
                                            RichText::new(format!("x{}", finding.agreement_count))
                                                .strong()
                                                .small()
                                                .color(Color32::from_rgb(132, 232, 168)),
                                        );
                                    }
                                    if finding.status != FindingStatus::Open {
                                        ui.label(
                                            RichText::new(finding.status.as_str().to_uppercase())
                                                .small()
                                                .color(status_color(finding.status)),
                                        );
                                    }
                                });
                                ui.label(RichText::new(&finding.title).strong());
                                ui.label(
                                    RichText::new(finding.location_label())
                                        .small()
                                        .monospace()
                                        .color(TEXT_MUTED),
                                );
                            })
                            .response
                            .interact(egui::Sense::click());

                        if resp.clicked() {
                            clicked_id = Some(finding.id.clone());
                        }
                        ui.add_space(4.0);
                    }
                });
        }
        if let Some(id) = clicked_id {
            self.state.selected_finding_id = Some(id);
        }
    }

    fn render_detail_column(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        if self.state.selected_finding().is_none() {
            self.render_review_overview(ui);
            return;
        }

        enum DetailAction {
            SetStatus(String, FindingStatus),
            CopyForAgent(String, String),
            OpenPublish(String),
            SendChat(String),
        }

        let mut action: Option<DetailAction> = None;
        let mut next_chat_runner: Option<String> = None;

        ScrollArea::vertical()
            .id_salt("finding_detail_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let finding_id_for_chat: String;
                {
                    let Some(finding) = self.state.selected_finding() else {
                        return;
                    };
                    finding_id_for_chat = finding.id.clone();

                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(" {} ", finding.severity.badge()))
                                .strong()
                                .color(Color32::BLACK)
                                .background_color(severity_color(finding.severity)),
                        );
                        ui.label(RichText::new(&finding.title).strong().size(17.0));
                    });

                    let runners: Vec<&str> = finding
                        .sources
                        .iter()
                        .map(|s| s.runner_id.as_str())
                        .collect();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "Facet: {}  |  Impact: {}  |  Likelihood: {}  |  Status: {}  |  Consensus: {} ({})",
                                finding.facet.as_str(),
                                finding.impact.as_str(),
                                finding.likelihood.as_str(),
                                finding.status.as_str(),
                                finding.agreement_count,
                                runners.join(", ")
                            ))
                            .small()
                            .color(TEXT_MUTED),
                        );
                    });
                    ui.label(
                        RichText::new(format!("{}   ({})", finding.location_label(), finding.id))
                            .monospace()
                            .color(ACCENT_CYAN),
                    );
                    ui.add_space(8.0);

                    ui.add_enabled_ui(!self.state.loading_initial, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .selectable_label(
                                    finding.status == FindingStatus::Accepted,
                                    "Accept",
                                )
                                .clicked()
                            {
                                action = Some(DetailAction::SetStatus(
                                    finding.id.clone(),
                                    FindingStatus::Accepted,
                                ));
                            }
                            if ui
                                .selectable_label(
                                    finding.status == FindingStatus::Dismissed,
                                    "Dismiss",
                                )
                                .clicked()
                            {
                                action = Some(DetailAction::SetStatus(
                                    finding.id.clone(),
                                    FindingStatus::Dismissed,
                                ));
                            }
                            if ui
                                .selectable_label(
                                    finding.status == FindingStatus::Fixed,
                                    "Mark Fixed",
                                )
                                .clicked()
                            {
                                action = Some(DetailAction::SetStatus(
                                    finding.id.clone(),
                                    FindingStatus::Fixed,
                                ));
                            }
                            if finding.status != FindingStatus::Open
                                && ui.button("Reopen").clicked()
                            {
                                action = Some(DetailAction::SetStatus(
                                    finding.id.clone(),
                                    FindingStatus::Open,
                                ));
                            }

                            ui.separator();

                            if ui.button("Copy for Agent").clicked() {
                                let repo_hint = self.state.selected_pr().map(|p| p.url.as_str());
                                let text = format_finding_for_agent(finding, repo_hint);
                                action = Some(DetailAction::CopyForAgent(
                                    finding.id.clone(),
                                    text,
                                ));
                            }

                            if ui
                                .button("Publish to PR…")
                                .on_hover_text("Review and confirm before posting to GitHub PR")
                                .clicked()
                            {
                                action = Some(DetailAction::OpenPublish(finding.id.clone()));
                            }
                        });
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    ui.label(RichText::new(&finding.body).size(13.5));

                    if let Some(suggestion) = &finding.suggestion {
                        ui.add_space(10.0);
                        Frame::default()
                            .fill(BG_CARD)
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(56, 110, 82)))
                            .corner_radius(6.0)
                            .inner_margin(Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new("Suggested Fix")
                                        .strong()
                                        .color(Color32::from_rgb(104, 220, 146)),
                                );
                                ui.add_space(4.0);
                                ui.label(suggestion);
                            });
                    }

                    if let Some(snippet) = &finding.snippet {
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new(format!(
                                "Referenced Diff Hunk — {} (lines {}-{})",
                                snippet.path, snippet.start_line, snippet.end_line
                            ))
                            .strong()
                            .color(Color32::from_rgb(245, 198, 74)),
                        );
                        ui.add_space(4.0);

                        let active_entry_id = self.state.selected_entry_id.unwrap_or(0);
                        let active_review_id = self
                            .state
                            .active_review()
                            .map(|r| r.id.as_str())
                            .unwrap_or("");
                        let galley = cached_snippet_galley(
                            &mut self.snippet_cache,
                            ctx,
                            active_entry_id,
                            active_review_id,
                            &finding.id,
                            snippet,
                        );

                        Frame::default()
                            .fill(BG_CODE)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .corner_radius(6.0)
                            .inner_margin(Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ScrollArea::horizontal()
                                    .id_salt("inline_hunk_hscroll")
                                    .show(ui, |ui| {
                                        ui.label(galley);
                                    });
                            });
                    }

                    ui.add_space(16.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Per-Finding Agent Chat").strong().size(14.5));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            egui::ComboBox::from_id_salt("chat_runner_selector")
                                .selected_text(&self.state.chat_runner_id)
                                .width(150.0)
                                .show_ui(ui, |ui| {
                                    for entry in &self.state.runner_catalog {
                                        if entry.kind == RunnerKind::CustomCli {
                                            continue;
                                        }
                                        let label = if entry.configured {
                                            format!("{} (ready)", entry.id)
                                        } else {
                                            format!("{} (off)", entry.id)
                                        };
                                        if ui
                                            .selectable_label(
                                                self.state.chat_runner_id == entry.id,
                                                label,
                                            )
                                            .clicked()
                                        {
                                            next_chat_runner = Some(entry.id.clone());
                                        }
                                    }
                                });
                            ui.label(RichText::new("Runner:").small().color(TEXT_MUTED));
                        });
                    });
                    ui.add_space(6.0);

                    let history = self.state.chat_for_finding(&finding.id);
                    if history.is_empty() {
                        ui.label(
                            RichText::new("Ask a follow-up question about this finding (e.g. 'Is this reachable?' or 'Suggest a minimal patch').")
                                .small()
                                .color(TEXT_MUTED),
                        );
                    } else {
                        for msg in history {
                            let (who, border) = match msg.role {
                                ChatRole::User => ("You", Color32::from_rgb(76, 132, 196)),
                                ChatRole::Assistant => (
                                    msg.runner_id.as_deref().unwrap_or("Reviewer"),
                                    Color32::from_rgb(66, 148, 98),
                                ),
                            };
                            Frame::default()
                                .fill(BG_CARD)
                                .stroke(Stroke::new(1.0_f32, border))
                                .corner_radius(6.0)
                                .inner_margin(Margin::same(8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(RichText::new(who).strong().small().color(border));
                                    ui.label(&msg.content);
                                });
                            ui.add_space(4.0);
                        }
                    }
                }

                ui.add_space(6.0);
                let chat_sending = self.state.chat_sending();
                ui.horizontal(|ui| {
                    let edit = ui.add_enabled(
                        !self.state.loading_initial && !chat_sending,
                        egui::TextEdit::singleline(&mut self.state.chat_input)
                            .desired_width((ui.available_width() - 80.0).max(160.0))
                            .hint_text("Ask a question about this finding…"),
                    );
                    let non_empty = !self.state.chat_input.trim().is_empty();
                    let enter = non_empty
                        && edit.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter) && i.modifiers.is_none());
                    let ask_btn = ui.add_enabled(
                        !self.state.loading_initial && !chat_sending && non_empty,
                        egui::Button::new(if chat_sending { "Asking…" } else { "Ask" }),
                    );
                    if enter || ask_btn.clicked() {
                        action = Some(DetailAction::SendChat(finding_id_for_chat));
                    }
                });
            });

        if let Some(runner) = next_chat_runner {
            self.state.chat_runner_id = runner;
        }
        if let Some(act) = action {
            match act {
                DetailAction::SetStatus(fid, status) => {
                    self.state.set_finding_status(&fid, status);
                }
                DetailAction::CopyForAgent(fid, text) => {
                    ctx.copy_text(text);
                    self.state.status_message =
                        format!("Copied finding '{fid}' prompt to clipboard.");
                }
                DetailAction::OpenPublish(fid) => {
                    self.state.open_publish_dialog_by_id(&fid);
                }
                DetailAction::SendChat(fid) => {
                    self.state.trigger_chat_send(fid);
                }
            }
        }
    }

    fn render_review_overview(&self, ui: &mut egui::Ui) {
        if let Some(rev) = self.state.active_review() {
            ScrollArea::vertical()
                .id_salt("review_overview_scroll")
                .show(ui, |ui| {
                    ui.heading(format!(
                        "Review Summary — {}",
                        rev.verdict.kind.as_str().to_uppercase()
                    ));
                    ui.label(&rev.verdict.reason);
                    ui.add_space(8.0);
                    if !rev.takeaways.is_empty() {
                        ui.label(RichText::new("Takeaways").strong());
                        for t in &rev.takeaways {
                            ui.label(format!("• {t}"));
                        }
                        ui.add_space(8.0);
                    }
                    if !rev.hint_answers.is_empty() {
                        ui.label(RichText::new("Hint Answers").strong());
                        for ha in &rev.hint_answers {
                            ui.label(format!("• {} ({}): {}", ha.hint, ha.runner_id, ha.answer));
                        }
                        ui.add_space(8.0);
                    }
                    if !rev.failures.is_empty() {
                        ui.label(
                            RichText::new("Task Failures")
                                .strong()
                                .color(Color32::from_rgb(255, 106, 112)),
                        );
                        for fail in &rev.failures {
                            ui.label(format!(
                                "! {}/{}: {}",
                                fail.facet.as_str(),
                                fail.runner_id,
                                redact_secrets(&fail.error)
                            ));
                        }
                    }
                });
        } else {
            ui.vertical_centered(|ui| {
                ui.add_space(48.0);
                ui.heading("pruenzli — One-Shot Agentic PR Reviewer");
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "1. Paste a GitHub PR URL in the left column.\n2. Click 'Review' to run specialist facets in parallel.\n3. Inspect findings, inline code hunks, and ask follow-up questions here.",
                    )
                    .color(TEXT_MUTED),
                );
            });
        }
    }

    fn render_launch_modal(&mut self, ctx: &egui::Context) {
        let mut close = false;
        let mut run_clicked = false;
        let review_running = self.state.review_running();
        let catalog = &self.state.runner_catalog;

        egui::Window::new("Review Pull Request")
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .show(ctx, |ui| {
                if let Some(dlg) = self.state.launch_dialog.as_mut() {
                    ui.label(
                        RichText::new(&dlg.pr_label)
                            .strong()
                            .monospace()
                            .color(ACCENT_CYAN),
                    );
                    if let Some(title) = &dlg.pr_title {
                        ui.label(RichText::new(title).small().color(TEXT_MUTED));
                    }
                    ui.add_space(8.0);

                    ui.label(RichText::new("Runners").strong());
                    for entry in catalog {
                        if entry.kind == RunnerKind::CustomCli {
                            continue;
                        }
                        if let Some(checked) = dlg.selected_runners.get_mut(&entry.id) {
                            ui.horizontal(|ui| {
                                ui.checkbox(checked, &entry.id);
                                let badge = if entry.configured { "READY" } else { "OFF" };
                                let color = if entry.configured {
                                    Color32::from_rgb(78, 204, 128)
                                } else {
                                    TEXT_MUTED
                                };
                                ui.label(RichText::new(badge).small().strong().color(color));
                                ui.label(RichText::new(&entry.detail).small().color(TEXT_MUTED));
                            });
                        }
                    }

                    ui.add_space(8.0);
                    ui.label(RichText::new("Specialist Facets").strong());
                    ui.horizontal_wrapped(|ui| {
                        for f in Facet::ALL {
                            let entry = dlg.enabled_facets.entry(f).or_insert(true);
                            ui.checkbox(entry, f.label());
                        }
                    });

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Quality Bar:").strong());
                        ui.selectable_value(&mut dlg.bar, QualityBar::Lenient, "Lenient");
                        ui.selectable_value(&mut dlg.bar, QualityBar::Standard, "Standard");
                        ui.selectable_value(&mut dlg.bar, QualityBar::Strict, "Strict");
                    });

                    ui.add_space(8.0);
                    ui.label(RichText::new("Extra Hint (optional)").strong());
                    ui.add(
                        egui::TextEdit::singleline(&mut dlg.extra_hint)
                            .desired_width(f32::INFINITY)
                            .hint_text("Ask reviewers a specific question about this PR…"),
                    );

                    if let Some(err) = &dlg.error {
                        ui.add_space(6.0);
                        ui.label(RichText::new(err).color(Color32::from_rgb(255, 106, 112)));
                    }

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    !review_running,
                                    egui::Button::new(RichText::new("Run Review").strong()),
                                )
                                .clicked()
                            {
                                run_clicked = true;
                            }
                        });
                    });
                }
            });

        if close {
            self.state.launch_dialog = None;
        } else if run_clicked {
            self.state.confirm_launch_review();
        }
    }

    fn render_publish_modal(&mut self, ctx: &egui::Context) {
        let mut close = false;
        let mut do_publish = false;

        egui::Window::new("Publish Finding to GitHub PR (Confirmation Required)")
            .collapsible(false)
            .resizable(true)
            .default_width(600.0)
            .show(ctx, |ui| {
                if let Some(dlg) = self.state.publish_dialog.as_mut() {
                    ui.horizontal(|ui| {
                        ui.label("Target PR URL:");
                        let pr_resp = ui.add_enabled(
                            !dlg.publishing,
                            egui::TextEdit::singleline(&mut dlg.pr_ref)
                                .desired_width(380.0)
                                .hint_text("https://github.com/owner/repo/pull/42"),
                        );
                        if pr_resp.changed() {
                            dlg.confirmed = false;
                            dlg.error = None;
                        }
                    });
                    ui.add_space(6.0);
                    ui.label(RichText::new("Formatted Comment Preview:").strong());
                    Frame::default()
                        .fill(BG_CODE)
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| {
                            ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                                ui.label(RichText::new(&dlg.body).monospace().size(12.0));
                            });
                        });
                    ui.add_space(8.0);
                    ui.add_enabled(
                        !dlg.publishing,
                        egui::Checkbox::new(
                            &mut dlg.confirmed,
                            "I confirm publishing this comment to the GitHub Pull Request via `gh`",
                        ),
                    );
                    if let Some(err) = &dlg.error {
                        ui.add_space(6.0);
                        ui.label(RichText::new(err).color(Color32::from_rgb(255, 106, 112)));
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!dlg.publishing, egui::Button::new("Cancel"))
                            .clicked()
                        {
                            close = true;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let can_send = dlg.confirmed
                                && !dlg.publishing
                                && !self.state.loading_initial
                                && !dlg.pr_ref.trim().is_empty();
                            if ui
                                .add_enabled(
                                    can_send,
                                    egui::Button::new(
                                        RichText::new(if dlg.publishing {
                                            "Publishing…"
                                        } else {
                                            "Confirm & Publish"
                                        })
                                        .strong(),
                                    ),
                                )
                                .clicked()
                            {
                                do_publish = true;
                            }
                        });
                    });
                }
            });

        if close {
            self.state.publish_dialog = None;
        } else if do_publish {
            self.state.confirm_and_publish();
        }
    }
}

fn cached_snippet_galley(
    cache: &mut Option<CachedSnippet>,
    ctx: &egui::Context,
    entry_id: u64,
    review_id: &str,
    finding_id: &str,
    snippet: &pruenzli_core::review::DiffHunkSnippet,
) -> Arc<egui::Galley> {
    let dpi_bits = ctx.pixels_per_point().to_bits();
    if let Some(cached) = cache.as_ref() {
        let k = &cached.key;
        if k.entry_id == entry_id
            && k.review_id == review_id
            && k.finding_id == finding_id
            && k.path == snippet.path
            && k.start_line == snippet.start_line
            && k.end_line == snippet.end_line
            && k.dpi_bits == dpi_bits
        {
            return Arc::clone(&cached.galley);
        }
    }
    let job = build_highlighted_snippet_job(snippet);
    let galley = ctx.fonts(|f| f.layout_job(job));
    *cache = Some(CachedSnippet {
        key: SnippetCacheKey {
            entry_id,
            review_id: review_id.to_string(),
            finding_id: finding_id.to_string(),
            path: snippet.path.clone(),
            start_line: snippet.start_line,
            end_line: snippet.end_line,
            dpi_bits,
        },
        galley: Arc::clone(&galley),
    });
    galley
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match parse_gui_args(&args) {
        Ok(c) => c,
        Err(err) => {
            attach_parent_console();
            eprintln!(
                "error: {}\nRun `pruenzli-gui --help` for usage.",
                redact_secrets(&err)
            );
            return ExitCode::from(1);
        }
    };

    match cmd {
        GuiCliCmd::Help => {
            attach_parent_console();
            println!(
                "pruenzli-gui {} — Standalone pure-Rust 3-Column PR Review GUI\n\nUSAGE:\n  pruenzli-gui [--pr <https://github.com/owner/repo/pull/n>]",
                pruenzli_core::APP_VERSION
            );
            return ExitCode::SUCCESS;
        }
        GuiCliCmd::Version => {
            attach_parent_console();
            println!("pruenzli-gui {}", pruenzli_core::APP_VERSION);
            return ExitCode::SUCCESS;
        }
        GuiCliCmd::Run { pr_url } => {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(err) => {
                    attach_parent_console();
                    eprintln!(
                        "error: failed starting Tokio runtime: {}",
                        redact_secrets(&err.to_string())
                    );
                    return ExitCode::from(1);
                }
            };
            let handle = rt.handle().clone();
            let mut rt_holder = Some(rt);

            let native_options = eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default()
                    .with_title(format!("pruenzli {}", pruenzli_core::APP_VERSION))
                    .with_inner_size([1360.0, 820.0])
                    .with_min_inner_size([960.0, 580.0]),
                ..Default::default()
            };

            let run_res = eframe::run_native(
                "pruenzli",
                native_options,
                Box::new(move |cc| {
                    configure_theme(&cc.egui_ctx);
                    let repaint_ctx = cc.egui_ctx.clone();
                    let repaint_cb: Arc<dyn Fn() + Send + Sync> =
                        Arc::new(move || repaint_ctx.request_repaint());
                    let state = GuiState::new(pr_url, handle, Some(repaint_cb));
                    Ok(Box::new(PruenzliGuiApp {
                        state,
                        snippet_cache: None,
                        rt: rt_holder.take(),
                    }))
                }),
            );

            if let Err(err) = run_res {
                attach_parent_console();
                eprintln!(
                    "error: failed launching GUI window: {}",
                    redact_secrets(&err.to_string())
                );
                return ExitCode::from(1);
            }
        }
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use pruenzli_core::review::{DiffHunkSnippet, DiffLineKind, SnippetLine};

    #[test]
    fn parses_gui_cli_flags() {
        assert_eq!(parse_gui_args(&["--help".into()]).unwrap(), GuiCliCmd::Help);
        assert_eq!(
            parse_gui_args(&["--version".into()]).unwrap(),
            GuiCliCmd::Version
        );
        assert_eq!(
            parse_gui_args(&[
                "--pr".into(),
                "https://github.com/HerrLapsus/pruenzli/pull/10".into(),
            ])
            .unwrap(),
            GuiCliCmd::Run {
                pr_url: Some("https://github.com/HerrLapsus/pruenzli/pull/10".into()),
            }
        );
        assert!(parse_gui_args(&["--pr".into(), "--version".into()]).is_err());
        assert!(parse_gui_args(&["--unknown".into()]).is_err());
    }

    #[test]
    fn snippet_cache_invalidates_across_prs_and_reviews_with_same_finding_id() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let state = GuiState::new_detached(rt.handle().clone());
        let mut app = PruenzliGuiApp {
            state,
            snippet_cache: None,
            rt: None,
        };

        let s1 = DiffHunkSnippet {
            path: "src/lib.rs".into(),
            start_line: 1,
            end_line: 2,
            lines: vec![SnippetLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(1),
                text: "let old_v = 1;".into(),
            }],
        };
        let s2 = DiffHunkSnippet {
            path: "src/lib.rs".into(),
            start_line: 1,
            end_line: 2,
            lines: vec![SnippetLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(1),
                text: "let new_v = 2;".into(),
            }],
        };

        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |ctx| {
            let g1 = cached_snippet_galley(&mut app.snippet_cache, ctx, 1, "rev-1", "f-same", &s1);
            let g1_again =
                cached_snippet_galley(&mut app.snippet_cache, ctx, 1, "rev-1", "f-same", &s1);
            assert!(Arc::ptr_eq(&g1, &g1_again));
            assert!(g1.text().contains("old_v"));

            let g2 = cached_snippet_galley(&mut app.snippet_cache, ctx, 2, "rev-1", "f-same", &s2);
            assert!(!Arc::ptr_eq(&g1, &g2));
            assert!(g2.text().contains("new_v"));
        });
    }

    #[test]
    fn pr_card_buttons_are_clickable_without_outer_card_stealing_clicks() {
        let ctx = egui::Context::default();
        let screen = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(600.0, 400.0),
            )),
            ..Default::default()
        };

        let mut review_rect = None;
        let mut delete_rect = None;
        let mut title_rect = None;

        // Pass 1: measure button and background rects inside the exact UiBuilder::sense card layout.
        let _ = ctx.run(screen.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ui.scope_builder(
                    egui::UiBuilder::new()
                        .id_salt(("pr_card_test", 1u64))
                        .sense(egui::Sense::click()),
                    |ui| {
                        ui.style_mut().interaction.selectable_labels = false;
                        Frame::default()
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                title_rect = Some(ui.label("HerrLapsus/pruenzli #11").rect);
                                ui.horizontal(|ui| {
                                    review_rect = Some(ui.small_button("Review").rect);
                                    delete_rect = Some(ui.small_button("Delete").rect);
                                });
                            });
                    },
                );
            });
        });

        let click_at = |pt: egui::Pos2| {
            let mut input = screen.clone();
            input.events = vec![
                egui::Event::PointerMoved(pt),
                egui::Event::PointerButton {
                    pos: pt,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: pt,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let mut got = (false, false, false);
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = ui
                        .scope_builder(
                            egui::UiBuilder::new()
                                .id_salt(("pr_card_test", 1u64))
                                .sense(egui::Sense::click()),
                            |ui| {
                                ui.style_mut().interaction.selectable_labels = false;
                                Frame::default()
                                    .inner_margin(Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.label("HerrLapsus/pruenzli #11");
                                        ui.horizontal(|ui| {
                                            if ui.small_button("Review").clicked() {
                                                got.0 = true;
                                            }
                                            if ui.small_button("Delete").clicked() {
                                                got.1 = true;
                                            }
                                        });
                                    });
                            },
                        )
                        .response;
                    if resp.clicked() {
                        got.2 = true;
                    }
                });
            });
            got
        };

        assert_eq!(
            click_at(review_rect.unwrap().center()),
            (true, false, false),
            "Review button must receive clicks without outer card stealing them"
        );
        assert_eq!(
            click_at(delete_rect.unwrap().center()),
            (false, true, false),
            "Delete button must receive clicks without outer card stealing them"
        );
        assert_eq!(
            click_at(title_rect.unwrap().center()),
            (false, false, true),
            "Clicking card background must select the PR card"
        );
    }
}
