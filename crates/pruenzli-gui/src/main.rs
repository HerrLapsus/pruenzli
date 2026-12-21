//! Standalone single-binary native Desktop GUI for `pruenzli` (`eframe`/`egui` + `rfd`,
//! `INV-01`: thin UI linked directly to `pruenzli-core` and `pruenzli-engine`, zero sidecar).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod state;
mod theme;

use crate::state::GuiState;
use crate::theme::{
    build_highlighted_snippet_job, configure_theme, post_merge_color, severity_color, status_color,
    verdict_color, ACCENT_CYAN, BG_CARD, BG_CODE, BORDER_SUBTLE, TEXT_MUTED,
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
    Run { repo: Option<String>, base: String },
}

fn parse_gui_args(args: &[String]) -> Result<GuiCliCmd, String> {
    let mut repo: Option<String> = None;
    let mut base = "main".to_string();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" | "help" => return Ok(GuiCliCmd::Help),
            "-V" | "--version" | "version" => return Ok(GuiCliCmd::Version),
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
    Ok(GuiCliCmd::Run { repo, base })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SnippetCacheKey {
    repo_epoch: u64,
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

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.state.drain_messages();

        // Top Bar: Brand, Native Folder Picker + Repo Path, Review History, Post-Merge, + New Review
        egui::TopBottomPanel::top("pruenzli_topbar")
            .frame(
                Frame::default()
                    .fill(theme::BG_PANEL)
                    .inner_margin(Margin::symmetric(12, 8))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("pruenzli")
                            .strong()
                            .size(16.0)
                            .color(ACCENT_CYAN),
                    );
                    ui.separator();

                    if ui
                        .add_enabled(!self.state.folder_picker_open, egui::Button::new("Browse…"))
                        .on_hover_text("Pick a local Git repository folder")
                        .clicked()
                    {
                        let mut dialog = rfd::AsyncFileDialog::new()
                            .set_title("Select Git Repository")
                            .set_parent(frame);
                        if let Some(dir) = &self.state.verified_repo_dir {
                            dialog = dialog.set_directory(dir);
                        }
                        self.state.spawn_folder_picker_fut(dialog.pick_folder());
                    }

                    let repo_edit = ui.add(
                        egui::TextEdit::singleline(&mut self.state.repo_input)
                            .desired_width(280.0)
                            .hint_text("Path to local Git repository"),
                    );
                    let enter_pressed =
                        repo_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let open_clicked = ui.button("Open").clicked();
                    if enter_pressed || open_clicked {
                        let target = self.state.repo_input.trim().to_string();
                        if !target.is_empty() {
                            self.state.trigger_repo_load(Some(target));
                        }
                    }

                    ui.separator();

                    // Persisted Review History selector
                    if !self.state.reviews.is_empty() {
                        let current_label = self
                            .state
                            .active_review()
                            .map(|r| {
                                let tgt = r
                                    .target
                                    .pr_number
                                    .map(|n| format!("PR #{n}"))
                                    .unwrap_or_else(|| r.target.base_ref.clone());
                                format!(
                                    "{} · {} ({} findings)",
                                    r.verdict.kind.as_str().to_uppercase(),
                                    tgt,
                                    r.findings.len()
                                )
                            })
                            .unwrap_or_else(|| "Select review".to_string());

                        egui::ComboBox::from_id_salt("review_history_combo")
                            .selected_text(current_label)
                            .width(220.0)
                            .show_ui(ui, |ui| {
                                let mut picked = None;
                                for (idx, rev) in self.state.reviews.iter().enumerate() {
                                    let tgt = rev
                                        .target
                                        .pr_number
                                        .map(|n| format!("PR #{n}"))
                                        .unwrap_or_else(|| rev.target.base_ref.clone());
                                    let label = format!(
                                        "#{} {} · {} ({} findings)",
                                        idx + 1,
                                        rev.verdict.kind.as_str().to_uppercase(),
                                        tgt,
                                        rev.findings.len()
                                    );
                                    if ui
                                        .selectable_label(
                                            idx == self.state.active_review_idx,
                                            label,
                                        )
                                        .clicked()
                                    {
                                        picked = Some(idx);
                                    }
                                }
                                if let Some(idx) = picked {
                                    self.state.active_review_idx = idx;
                                    if let Some(active_rf) = &self.state.runner_filter {
                                        let valid = self.state.active_review().is_some_and(|r| {
                                            r.runners.iter().any(|x| x == active_rf)
                                        });
                                        if !valid {
                                            self.state.runner_filter = None;
                                        }
                                    }
                                    self.state.sync_selection();
                                }
                            });
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let new_btn = egui::Button::new(
                            RichText::new(if self.state.launcher.open {
                                "Close Launcher"
                            } else {
                                "+ New Review"
                            })
                            .strong(),
                        );
                        if ui.add(new_btn).clicked() {
                            self.state.launcher.open = !self.state.launcher.open;
                        }
                        if ui
                            .selectable_label(self.state.post_merge.open, "Post-Merge CI")
                            .clicked()
                        {
                            self.state.post_merge.open = !self.state.post_merge.open;
                            if self.state.post_merge.open {
                                if let Some(pr) =
                                    self.state.active_review().and_then(|r| r.target.pr_number)
                                {
                                    self.state.post_merge.target_input = pr.to_string();
                                }
                            }
                        }
                    });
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
                    if self.state.review_running {
                        let frac = if self.state.progress_total > 0 {
                            self.state.progress_completed as f32 / self.state.progress_total as f32
                        } else {
                            0.15
                        };
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_width(220.0)
                                .text(&self.state.progress_label)
                                .animate(true),
                        );
                        ui.separator();
                    }
                    ui.label(RichText::new(&self.state.status_message).color(TEXT_MUTED));
                });
            });

        // Left Pane: Filters & Findings List
        egui::SidePanel::left("pruenzli_findings_panel")
            .default_width(360.0)
            .min_width(260.0)
            .resizable(true)
            .show(ctx, |ui| {
                self.render_findings_sidebar(ui);
            });

        // Central Pane: Finding Detail, Inline Syntax-Highlighted Hunk, and Per-Finding Chat
        egui::CentralPanel::default().show(ctx, |ui| {
            self.render_detail_workbench(ctx, ui);
        });

        // Floating Modals
        if self.state.launcher.open {
            self.render_launcher_window(ctx);
        }
        if self.state.post_merge.open {
            self.render_post_merge_window(ctx);
        }
        if self.state.publish_dialog.is_some() {
            self.render_publish_modal(ctx);
        }
    }
}

impl PruenzliGuiApp {
    fn render_findings_sidebar(&mut self, ui: &mut egui::Ui) {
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
                        "bar: {} · {} files · {} settled",
                        rev.bar.as_str(),
                        rev.diff_files_count,
                        self.state.settled_ids.len()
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

            let runners: Vec<String> = self
                .state
                .active_review()
                .map(|r| r.runners.clone())
                .unwrap_or_default();
            let runner_text = self.state.runner_filter.as_deref().unwrap_or("All runners");
            egui::ComboBox::from_id_salt("runner_filter")
                .selected_text(runner_text)
                .width(120.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(self.state.runner_filter.is_none(), "All runners")
                        .clicked()
                    {
                        self.state.runner_filter = None;
                        self.state.sync_selection();
                    }
                    for r in runners {
                        if ui
                            .selectable_label(
                                self.state.runner_filter.as_deref() == Some(r.as_str()),
                                &r,
                            )
                            .clicked()
                        {
                            self.state.runner_filter = Some(r);
                            self.state.sync_selection();
                        }
                    }
                });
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
                } else {
                    ui.label(
                        RichText::new("No review loaded for this repository yet.\nClick '+ New Review' above to launch a parallel multi-facet review.")
                            .color(TEXT_MUTED),
                    );
                }
                return;
            }

            let selected_id = self.state.selected_finding().map(|f| f.id.as_str());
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

    fn render_detail_workbench(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let Some(finding) = self.state.selected_finding().cloned() else {
            self.render_review_overview(ui);
            return;
        };

        ScrollArea::vertical()
            .id_salt("finding_detail_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Header card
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
                    RichText::new(format!(
                        "{}   ({})",
                        finding.location_label(),
                        finding.id
                    ))
                    .monospace()
                    .color(ACCENT_CYAN),
                );
                ui.add_space(8.0);

                // Interactive Action Bar: Status Triage + $EDITOR + Copy for Agent + Publish to PR
                let actions_enabled = !self.state.repo_loading;
                ui.add_enabled_ui(actions_enabled, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .selectable_label(finding.status == FindingStatus::Accepted, "Accept")
                            .clicked()
                        {
                            self.state
                                .set_finding_status(&finding.id, FindingStatus::Accepted);
                        }
                        if ui
                            .selectable_label(finding.status == FindingStatus::Dismissed, "Dismiss")
                            .clicked()
                        {
                            self.state
                                .set_finding_status(&finding.id, FindingStatus::Dismissed);
                        }
                        if ui
                            .selectable_label(finding.status == FindingStatus::Fixed, "Mark Fixed")
                            .clicked()
                        {
                            self.state
                                .set_finding_status(&finding.id, FindingStatus::Fixed);
                        }
                        if finding.status != FindingStatus::Open && ui.button("Reopen").clicked() {
                            self.state
                                .set_finding_status(&finding.id, FindingStatus::Open);
                        }

                        ui.separator();

                        if let Some(rel_path) = &finding.path {
                            if ui
                                .button("Open in $EDITOR")
                                .on_hover_text("Jump directly to file:line in $VISUAL / $EDITOR")
                                .clicked()
                            {
                                self.state
                                    .trigger_open_in_editor(rel_path.clone(), finding.line);
                            }
                        }

                        if ui.button("Copy for Agent").clicked() {
                            let repo_dir = self.state.active_review_repo_dir();
                            let text = format_finding_for_agent(&finding, Some(&repo_dir));
                            ctx.copy_text(text);
                            self.state.status_message =
                                format!("Copied finding '{}' prompt to clipboard.", finding.id);
                        }

                        if ui
                            .button("Publish to PR…")
                            .on_hover_text("Review and confirm before posting to GitHub PR")
                            .clicked()
                        {
                            self.state.open_publish_dialog(&finding);
                        }
                    });
                });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);

                // Finding rationale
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

                // Token Syntax-Highlighted Inline Diff Hunk (`REQ-UI-01`)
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

                    let active_review_id = self
                        .state
                        .active_review()
                        .map(|r| r.id.as_str())
                        .unwrap_or("");
                    let cache_key = SnippetCacheKey {
                        repo_epoch: self.state.repo_epoch,
                        review_id: active_review_id.to_string(),
                        finding_id: finding.id.clone(),
                        path: snippet.path.clone(),
                        start_line: snippet.start_line,
                        end_line: snippet.end_line,
                        dpi_bits: ctx.pixels_per_point().to_bits(),
                    };
                    let galley = self.cached_snippet_galley(ctx, cache_key, snippet);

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

                // Interactive Per-Finding Follow-Up Chat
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
                                    ui.selectable_value(
                                        &mut self.state.chat_runner_id,
                                        entry.id.clone(),
                                        label,
                                    );
                                }
                            });
                        ui.label(RichText::new("Runner:").small().color(TEXT_MUTED));
                    });
                });
                ui.add_space(6.0);

                {
                    let history = self.state.chat_for_finding(&finding.id);
                    if history.is_empty() {
                        ui.label(
                            RichText::new("Ask a follow-up question about this finding (e.g. 'Is this reachable on Windows?' or 'Write a minimal patch').")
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
                ui.horizontal(|ui| {
                    let edit = ui.add_enabled(
                        !self.state.repo_loading && !self.state.chat_sending,
                        egui::TextEdit::singleline(&mut self.state.chat_input)
                            .desired_width((ui.available_width() - 80.0).max(160.0))
                            .hint_text("Ask a question about this finding…"),
                    );
                    let enter = edit.lost_focus()
                        && ui.input(|i| {
                            i.key_pressed(egui::Key::Enter)
                                && !i.modifiers.shift
                                && !i.modifiers.ctrl
                                && !i.modifiers.alt
                        });
                    let ask_btn = ui.add_enabled(
                        !self.state.repo_loading
                            && !self.state.chat_sending
                            && !self.state.chat_input.trim().is_empty(),
                        egui::Button::new(if self.state.chat_sending {
                            "Asking…"
                        } else {
                            "Ask"
                        }),
                    );
                    if enter || ask_btn.clicked() {
                        self.state.trigger_chat_send(finding.id.clone());
                    }
                });
            });
    }

    fn render_review_overview(&self, ui: &mut egui::Ui) {
        if let Some(rev) = self.state.active_review() {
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
        } else {
            ui.vertical_centered(|ui| {
                ui.add_space(48.0);
                ui.heading("pruenzli — Pure-Rust Agentic Review Workbench");
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Pick a repository with 'Browse…', then click '+ New Review' to run up to 8 specialist facets in parallel with per-facet model routing.",
                    )
                    .color(TEXT_MUTED),
                );
            });
        }
    }

    fn render_launcher_window(&mut self, ctx: &egui::Context) {
        let mut open = self.state.launcher.open;
        let mut launch_clicked = false;
        let mut clear_settled_clicked = false;

        egui::Window::new("Launch Multi-Facet Review")
            .open(&mut open)
            .resizable(true)
            .default_width(680.0)
            .show(ctx, |ui| {
                ScrollArea::vertical()
                    .max_height(520.0)
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("Repository: {}", self.state.repo_dir))
                                .small()
                                .color(TEXT_MUTED),
                        );
                        ui.add_space(6.0);

                        egui::Grid::new("launcher_target_grid")
                            .num_columns(2)
                            .spacing([12.0, 6.0])
                            .show(ui, |ui| {
                                ui.label("Base Git Ref:");
                                ui.text_edit_singleline(&mut self.state.launcher.base_ref);
                                ui.end_row();

                                ui.label("GitHub PR (optional):");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.state.launcher.pr_ref)
                                        .hint_text("e.g. 42 or https://github.com/owner/repo/pull/42"),
                                );
                                ui.end_row();

                                ui.label("Scope:");
                                ui.checkbox(
                                    &mut self.state.launcher.committed_only,
                                    "Committed changes only (merge-base..HEAD)",
                                );
                                ui.end_row();

                                ui.label("Quality Bar:");
                                ui.horizontal(|ui| {
                                    ui.selectable_value(
                                        &mut self.state.launcher.bar,
                                        QualityBar::Lenient,
                                        "Lenient",
                                    );
                                    ui.selectable_value(
                                        &mut self.state.launcher.bar,
                                        QualityBar::Standard,
                                        "Standard",
                                    );
                                    ui.selectable_value(
                                        &mut self.state.launcher.bar,
                                        QualityBar::Strict,
                                        "Strict",
                                    );
                                });
                                ui.end_row();
                            });

                        ui.add_space(8.0);
                        ui.label(RichText::new("Specialist Facets").strong());
                        ui.horizontal_wrapped(|ui| {
                            for f in Facet::ALL {
                                let entry =
                                    self.state.launcher.enabled_facets.entry(f).or_insert(true);
                                ui.checkbox(entry, f.label());
                            }
                        });

                        ui.add_space(8.0);
                        ui.label(RichText::new("Default Runners (ToS-Compliant)").strong());
                        for entry in &self.state.runner_catalog {
                            let checked = self
                                .state
                                .launcher
                                .selected_runners
                                .entry(entry.id.clone())
                                .or_insert(false);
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
                        ui.checkbox(
                            &mut self.state.launcher.allow_custom_runners,
                            "Allow repo-defined custom CLI runners from .pruenzli.yml (opt-in)",
                        );

                        // Per-Facet Model Routing Editor (`REQ-RUN-03`)
                        ui.add_space(8.0);
                        ui.collapsing("Per-Facet Model Routing Overrides (optional)", |ui| {
                            ui.label(
                                RichText::new("Assign specific models/runners per facet (e.g. 'claude+anthropic:claude-sonnet-4-20250514'). Blank uses default runners.")
                                    .small()
                                    .color(TEXT_MUTED),
                            );
                            egui::Grid::new("facet_routes_grid")
                                .num_columns(2)
                                .spacing([10.0, 4.0])
                                .show(ui, |ui| {
                                    for f in Facet::ALL {
                                        ui.label(f.label());
                                        let buf = self
                                            .state
                                            .launcher
                                            .facet_route_inputs
                                            .entry(f)
                                            .or_default();
                                        ui.add(
                                            egui::TextEdit::singleline(buf)
                                                .desired_width(360.0)
                                                .hint_text("default runners"),
                                        );
                                        ui.end_row();
                                    }
                                });
                        });

                        ui.add_space(8.0);
                        ui.label(RichText::new("Extra Hint (optional)").strong());
                        ui.add(
                            egui::TextEdit::singleline(&mut self.state.launcher.extra_hint)
                                .desired_width(f32::INFINITY)
                                .hint_text("Ask reviewers a specific question about this change…"),
                        );
                        if !self.state.launcher.standing_hints.is_empty() {
                            ui.label(
                                RichText::new(format!(
                                    "+ {} standing hint(s) from .pruenzli.yml",
                                    self.state.launcher.standing_hints.len()
                                ))
                                .small()
                                .color(TEXT_MUTED),
                            );
                        }

                        if let Some(err) = &self.state.launcher.error {
                            ui.add_space(6.0);
                            ui.label(RichText::new(err).color(Color32::from_rgb(255, 106, 112)));
                        }

                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Carrying {} persisted settled finding ID(s)",
                                    self.state.settled_ids.len()
                                ))
                                .small()
                                .color(TEXT_MUTED),
                            );
                            if !self.state.settled_ids.is_empty()
                                && ui
                                    .add_enabled(
                                        !self.state.repo_loading,
                                        egui::Button::new("Clear Settled").small(),
                                    )
                                    .clicked()
                            {
                                clear_settled_clicked = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .add_enabled(
                                        !self.state.review_running && !self.state.repo_loading,
                                        egui::Button::new(
                                            RichText::new("Run Parallel Review").strong(),
                                        ),
                                    )
                                    .clicked()
                                {
                                    launch_clicked = true;
                                }
                            });
                        });
                    });
            });

        self.state.launcher.open = open;
        if clear_settled_clicked {
            self.state.clear_settled_for_repo();
        }
        if launch_clicked {
            self.state.trigger_review();
        }
    }

    fn render_post_merge_window(&mut self, ctx: &egui::Context) {
        let mut open = self.state.post_merge.open;
        let mut run_check = false;

        egui::Window::new("Basic Post-Merge CI Check")
            .open(&mut open)
            .resizable(true)
            .default_width(620.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("PR #, URL, Commit SHA, or HEAD:");
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.state.post_merge.target_input)
                            .desired_width(280.0),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let btn_clicked = ui
                        .add_enabled(
                            !self.state.post_merge.loading && !self.state.repo_loading,
                            egui::Button::new(if self.state.post_merge.loading {
                                "Checking…"
                            } else {
                                "Check CI"
                            }),
                        )
                        .clicked();
                    if enter || btn_clicked {
                        run_check = true;
                    }
                });
                ui.add_space(8.0);

                if let Some(err) = &self.state.post_merge.error {
                    ui.label(RichText::new(err).color(Color32::from_rgb(255, 106, 112)));
                } else if let Some(status) = &self.state.post_merge.result {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(" {} ", status.state.as_str().to_uppercase()))
                                .strong()
                                .color(Color32::BLACK)
                                .background_color(post_merge_color(status.state)),
                        );
                        ui.label(&status.summary);
                    });
                    ui.label(
                        RichText::new(format!("Commit: {}", status.commit_sha))
                            .monospace()
                            .small(),
                    );
                    if let Some(wf) = &status.workflow_name {
                        ui.label(format!("Workflow: {wf}"));
                    }
                    if let Some(url) = &status.run_url {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(url).small().color(ACCENT_CYAN));
                            if ui.small_button("Copy URL").clicked() {
                                ctx.copy_text(url.clone());
                            }
                        });
                    }
                    if let Some(excerpt) = &status.first_error_excerpt {
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("First Failing Error Excerpt")
                                .strong()
                                .color(Color32::from_rgb(255, 106, 112)),
                        );
                        Frame::default()
                            .fill(BG_CODE)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ScrollArea::both().max_height(260.0).show(ui, |ui| {
                                    ui.label(RichText::new(excerpt).monospace().size(12.0));
                                });
                            });
                    }
                }
            });

        self.state.post_merge.open = open;
        if run_check {
            self.state.trigger_post_merge_check();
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
                    ui.label(
                        RichText::new(format!("Repository: {}", dlg.repo_dir))
                            .small()
                            .color(TEXT_MUTED),
                    );
                    ui.horizontal(|ui| {
                        ui.label("Target PR (# or URL):");
                        let pr_resp = ui.add_enabled(
                            !dlg.publishing,
                            egui::TextEdit::singleline(&mut dlg.pr_ref)
                                .desired_width(340.0)
                                .hint_text("e.g. 42 or https://github.com/owner/repo/pull/42"),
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
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let can_send = dlg.confirmed
                                && !dlg.publishing
                                && !self.state.repo_loading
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

    fn cached_snippet_galley(
        &mut self,
        ctx: &egui::Context,
        key: SnippetCacheKey,
        snippet: &pruenzli_core::review::DiffHunkSnippet,
    ) -> Arc<egui::Galley> {
        if let Some(cached) = &self.snippet_cache {
            if cached.key == key {
                return Arc::clone(&cached.galley);
            }
        }
        let job = build_highlighted_snippet_job(snippet);
        let galley = ctx.fonts(|f| f.layout_job(job));
        self.snippet_cache = Some(CachedSnippet {
            key,
            galley: Arc::clone(&galley),
        });
        galley
    }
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
                "pruenzli-gui {} — Standalone pure-Rust Desktop GUI\n\nUSAGE:\n  pruenzli-gui [--repo <dir>] [--base <ref>]",
                pruenzli_core::APP_VERSION
            );
            return ExitCode::SUCCESS;
        }
        GuiCliCmd::Version => {
            attach_parent_console();
            println!("pruenzli-gui {}", pruenzli_core::APP_VERSION);
            return ExitCode::SUCCESS;
        }
        GuiCliCmd::Run { repo, base } => {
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
                    .with_inner_size([1280.0, 820.0])
                    .with_min_inner_size([900.0, 580.0]),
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
                    let state = GuiState::new(repo, base, handle, Some(repaint_cb));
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
                "--repo".into(),
                "/tmp/r".into(),
                "--base".into(),
                "dev".into()
            ])
            .unwrap(),
            GuiCliCmd::Run {
                repo: Some("/tmp/r".into()),
                base: "dev".into()
            }
        );
        assert!(parse_gui_args(&["--repo".into(), "--base".into()]).is_err());
    }

    #[test]
    fn snippet_cache_invalidates_across_reviews_with_same_finding_id() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let state = GuiState::new_detached("/tmp/r".into(), rt.handle().clone());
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
            let k1 = SnippetCacheKey {
                repo_epoch: 1,
                review_id: "rev-1".into(),
                finding_id: "f-same".into(),
                path: s1.path.clone(),
                start_line: s1.start_line,
                end_line: s1.end_line,
                dpi_bits: ctx.pixels_per_point().to_bits(),
            };
            let g1 = app.cached_snippet_galley(ctx, k1.clone(), &s1);
            let g1_again = app.cached_snippet_galley(ctx, k1, &s1);
            assert!(Arc::ptr_eq(&g1, &g1_again));
            assert!(g1.text().contains("old_v"));

            let k2 = SnippetCacheKey {
                repo_epoch: 1,
                review_id: "rev-2".into(),
                finding_id: "f-same".into(),
                path: s2.path.clone(),
                start_line: s2.start_line,
                end_line: s2.end_line,
                dpi_bits: ctx.pixels_per_point().to_bits(),
            };
            let g2 = app.cached_snippet_galley(ctx, k2, &s2);
            assert!(!Arc::ptr_eq(&g1, &g2));
            assert!(g2.text().contains("new_v"));
        });
    }
}
