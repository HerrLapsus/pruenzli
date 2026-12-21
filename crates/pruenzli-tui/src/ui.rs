//! Pure `ratatui` rendering for `pruenzli-tui` including token syntax-highlighted inline hunks.

use crate::sanitize::{sanitize_single_line, sanitize_terminal_text, token_color};
use crate::{App, LauncherField, ModalState};
use pruenzli_core::diff::truncate_utf8;
use pruenzli_core::highlight::{detect_language, highlight_line};
use pruenzli_core::review::{ChatRole, DiffLineKind, FindingStatus, Severity, VerdictKind};
use pruenzli_engine::github::PostMergeState;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

/// Cap individual diff lines before token highlighting so minified bundles cannot stall frames.
const MAX_HIGHLIGHT_LINE_BYTES: usize = 512;

pub fn draw(frame: &mut Frame<'_>, app: &App) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(2),
        ])
        .split(frame.area());

    draw_header(frame, outer[0], app);

    let main_split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(outer[1]);

    draw_findings_list(frame, main_split[0], app);
    draw_finding_detail(frame, main_split[1], app);
    draw_footer(frame, outer[2], app);

    match &app.modal {
        ModalState::None => {}
        ModalState::Help => draw_help_modal(frame),
        ModalState::Launcher(form) => draw_launcher_modal(frame, form, app),
        ModalState::Chat(chat) => draw_chat_modal(frame, chat, app),
        ModalState::PublishConfirm(pub_modal) => draw_publish_modal(frame, pub_modal),
        ModalState::PostMerge(pm) => draw_post_merge_modal(frame, pm),
        ModalState::RepoSwitch(buf) => draw_repo_switch_modal(frame, buf, app),
    }
}

fn draw_header(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let repo_label = sanitize_single_line(app.repo_display_name());
    let mut spans = vec![
        Span::styled(
            " pruenzli TUI ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!("  repo: {repo_label}  ")),
    ];

    if let Some(review) = app.active_review() {
        let (v_label, v_color) = match review.verdict.kind {
            VerdictKind::Ready => ("READY", Color::Green),
            VerdictKind::NotReady => ("NOT-READY", Color::Red),
            VerdictKind::Blocked => ("BLOCKED", Color::Magenta),
        };
        spans.push(Span::styled(
            format!(" {v_label} "),
            Style::default()
                .fg(Color::Black)
                .bg(v_color)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw(format!(
            "  bar:{}  review:{}/{}  settled:{}",
            review.bar.as_str(),
            app.active_review_idx + 1,
            app.reviews.len(),
            app.settled_ids.len()
        )));
    } else {
        spans.push(Span::styled(
            " No review loaded — press [n] to launch ",
            Style::default().fg(Color::Yellow),
        ));
    }

    if let Some(prog) = &app.progress_line {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            sanitize_single_line(prog),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let runner_label = app
        .runner_filter
        .as_deref()
        .map(sanitize_single_line)
        .unwrap_or_else(|| "all".to_string());
    let filters = format!(
        "Filters: facet={} | runner={} | consensus={} | settled={}",
        app.facet_filter.map_or("all", |f| f.as_str()),
        runner_label,
        if app.consensus_only { "2+" } else { "all" },
        if app.show_settled { "shown" } else { "hidden" }
    );

    let text = vec![
        Line::from(spans),
        Line::from(Span::styled(filters, Style::default().fg(Color::DarkGray))),
    ];
    let block = Block::default().borders(Borders::BOTTOM);
    frame.render_widget(Paragraph::new(text).block(block), area);
}

fn draw_findings_list(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let visible = app.visible_findings();
    let title = format!(" Findings ({}) ", visible.len());
    let block = Block::default().title(title).borders(Borders::ALL);

    if visible.is_empty() {
        let msg = if app.active_review().is_some() {
            "No findings match the current filters.\nPress [h] to toggle settled or [f]/[m]/[g] to reset filters."
        } else {
            "No reviews for this repository yet.\n\nPress [n] to launch a new multi-facet review\nPress [W] to switch repository\nPress [p] for post-merge CI check"
        };
        frame.render_widget(
            Paragraph::new(msg).block(block).wrap(Wrap { trim: true }),
            area,
        );
        return;
    }

    let items: Vec<ListItem<'_>> = visible
        .iter()
        .map(|f| {
            let sev_style = Style::default()
                .fg(severity_color(f.severity))
                .add_modifier(Modifier::BOLD);
            let status_tag = match f.status {
                FindingStatus::Open => "",
                FindingStatus::Accepted => "[ACC] ",
                FindingStatus::Dismissed => "[DIS] ",
                FindingStatus::Fixed => "[FIX] ",
            };
            let consensus = if f.agreement_count > 1 {
                format!("x{} ", f.agreement_count)
            } else {
                String::new()
            };
            let line1 = Line::from(vec![
                Span::styled(format!("[{}] ", f.severity.badge()), sev_style),
                Span::styled(status_tag, Style::default().fg(Color::Yellow)),
                Span::styled(consensus, Style::default().fg(Color::Cyan)),
                Span::raw(sanitize_single_line(&f.title)),
            ]);
            let line2 = Line::from(Span::styled(
                format!(
                    "  {} · {}",
                    f.facet.as_str(),
                    sanitize_single_line(&f.location_label())
                ),
                Style::default().fg(Color::DarkGray),
            ));
            ListItem::new(vec![line1, line2])
        })
        .collect();

    let mut state = ListState::default();
    if !visible.is_empty() {
        state.select(Some(app.selected_idx.min(visible.len() - 1)));
    }

    let list = List::new(items)
        .block(block)
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    frame.render_stateful_widget(list, area, &mut state);
}

fn draw_finding_detail(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let block = Block::default()
        .title(" Detail · Inline Hunk · Chat ")
        .borders(Borders::ALL);

    let Some(finding) = app.selected_finding() else {
        let summary = if let Some(rev) = app.active_review() {
            let mut lines = vec![
                Line::from(format!(
                    "Verdict: {} — {}",
                    rev.verdict.kind.as_str().to_uppercase(),
                    sanitize_single_line(&rev.verdict.reason)
                )),
                Line::from(format!(
                    "Coverage: {} diff file(s), {} routed slot(s), {} failure(s)",
                    rev.diff_files_count,
                    rev.execution_plan.len(),
                    rev.failures.len()
                )),
                Line::from(""),
            ];
            if !rev.takeaways.is_empty() {
                lines.push(Line::from(Span::styled(
                    "Takeaways:",
                    Style::default().add_modifier(Modifier::BOLD),
                )));
                for t in &rev.takeaways {
                    lines.push(Line::from(format!("  • {}", sanitize_single_line(t))));
                }
            }
            if !rev.failures.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "Task Failures:",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )));
                for fail in &rev.failures {
                    lines.push(Line::from(format!(
                        "  ! {}/{}: {}",
                        fail.facet.as_str(),
                        sanitize_single_line(&fail.runner_id),
                        sanitize_single_line(&fail.error)
                    )));
                }
            }
            lines
        } else {
            vec![Line::from(
                "Select a finding or press [n] to start a review.",
            )]
        };
        frame.render_widget(
            Paragraph::new(summary)
                .block(block)
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    };

    let mut lines: Vec<Line<'_>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            format!("[{}] ", finding.severity.badge()),
            Style::default()
                .fg(severity_color(finding.severity))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            sanitize_single_line(&finding.title),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ]));

    let runners: Vec<String> = finding
        .sources
        .iter()
        .map(|s| sanitize_single_line(&s.runner_id))
        .collect();
    lines.push(Line::from(Span::styled(
        format!(
            "ID: {} | Facet: {} | Impact: {} | Likelihood: {} | Status: {}",
            sanitize_single_line(&finding.id),
            finding.facet.as_str(),
            finding.impact.as_str(),
            finding.likelihood.as_str(),
            finding.status.as_str()
        ),
        Style::default().fg(Color::DarkGray),
    )));
    lines.push(Line::from(Span::styled(
        format!(
            "Location: {} | Consensus: {} ({})",
            sanitize_single_line(&finding.location_label()),
            finding.agreement_count,
            runners.join(", ")
        ),
        Style::default().fg(Color::Cyan),
    )));
    lines.push(Line::from(""));

    for body_line in sanitize_terminal_text(&finding.body).lines() {
        lines.push(Line::from(body_line.to_string()));
    }

    if let Some(suggestion) = &finding.suggestion {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Suggested Fix:",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )));
        for s_line in sanitize_terminal_text(suggestion).lines() {
            lines.push(Line::from(s_line.to_string()));
        }
    }

    if let Some(snippet) = &finding.snippet {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                "Referenced Diff Hunk — {} ({}-{}):",
                sanitize_single_line(&snippet.path),
                snippet.start_line,
                snippet.end_line
            ),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
        let lang = detect_language(&snippet.path);
        for sl in &snippet.lines {
            let num = sl
                .new_line
                .or(sl.old_line)
                .map_or_else(|| "    ".to_string(), |n| format!("{n:>4}"));
            let (prefix, gutter_color) = match sl.kind {
                DiffLineKind::Added => ("+", Color::Green),
                DiffLineKind::Removed => ("-", Color::Red),
                DiffLineKind::Context => (" ", Color::DarkGray),
                DiffLineKind::Meta => ("\\", Color::DarkGray),
            };
            let clean_text = sanitize_single_line(&sl.text);
            let (bounded_text, was_cut) = truncate_utf8(&clean_text, MAX_HIGHLIGHT_LINE_BYTES);
            let mut spans = vec![Span::styled(
                format!("{num} {prefix} "),
                Style::default().fg(gutter_color),
            )];
            for tok in highlight_line(lang, bounded_text) {
                let fg = match sl.kind {
                    DiffLineKind::Removed => Color::Red,
                    _ => token_color(tok.kind),
                };
                spans.push(Span::styled(tok.text.to_string(), Style::default().fg(fg)));
            }
            if was_cut {
                spans.push(Span::styled("...", Style::default().fg(Color::DarkGray)));
            }
            lines.push(Line::from(spans));
        }
    }

    let chat_history = app.chat_for_finding(&finding.id);
    if !chat_history.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("Follow-Up Chat ({} message(s)):", chat_history.len()),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )));
        for msg in chat_history {
            let (prefix, color) = match msg.role {
                ChatRole::User => ("You: ".to_string(), Color::Yellow),
                ChatRole::Assistant => (
                    format!(
                        "{}: ",
                        sanitize_single_line(msg.runner_id.as_deref().unwrap_or("Reviewer"))
                    ),
                    Color::Green,
                ),
            };
            lines.push(Line::from(Span::styled(
                prefix,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            )));
            for cline in sanitize_terminal_text(&msg.content).lines() {
                lines.push(Line::from(format!("  {cline}")));
            }
        }
    }

    let max_scroll = lines.len().saturating_sub(1).min(u16::MAX as usize) as u16;
    let clamped_scroll = app.detail_scroll.min(max_scroll);

    let para = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((clamped_scroll, 0));
    frame.render_widget(para, area);
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let status = sanitize_single_line(&app.status_message);
    let keys = " [n]New [W]Repo [r]Hist [f/m/g/h]Filter [a/d/x/o]Status [e]$EDITOR [y]Copy [c]Chat [P]Publish [p]PostMerge [?]Help [q]Quit ";
    let lines = vec![
        Line::from(Span::styled(status, Style::default().fg(Color::Yellow))),
        Line::from(Span::styled(
            keys,
            Style::default().fg(Color::Black).bg(Color::Gray),
        )),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_launcher_modal(frame: &mut Frame<'_>, form: &crate::LauncherForm, app: &App) {
    let area = centered_rect(76, 75, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::default()
        .title(" Launch Multi-Facet Review (Tab: field · Enter: run · Esc: cancel) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    let field_line = |field: LauncherField, label: &str, value: &str| {
        let active = form.active == field;
        let marker = if active { "▶ " } else { "  " };
        let style = if active {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        Line::from(vec![
            Span::styled(format!("{marker}{label:<20}: "), style),
            Span::raw(sanitize_single_line(value)),
            Span::styled(
                if active { "_" } else { "" },
                Style::default().fg(Color::Yellow),
            ),
        ])
    };

    let custom_label = if form.allow_custom_runners {
        "[x] enabled (Space to toggle)"
    } else {
        "[ ] disabled (Space to toggle)"
    };
    let configured: Vec<String> = app
        .runner_catalog
        .iter()
        .filter(|r| r.configured)
        .map(|r| sanitize_single_line(&r.id))
        .collect();

    let lines = vec![
        Line::from(Span::styled(
            format!(
                "Repository: {}  |  Ready runners: {}",
                sanitize_single_line(&app.repo_dir),
                if configured.is_empty() {
                    "none detected".to_string()
                } else {
                    configured.join(", ")
                }
            ),
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(""),
        field_line(LauncherField::BaseRef, "Base Git Ref", &form.base_ref),
        field_line(LauncherField::PrRef, "GitHub PR (opt)", &form.pr_ref),
        field_line(LauncherField::Bar, "Quality Bar", form.bar.as_str()),
        field_line(LauncherField::Facets, "Facets (csv)", &form.facets_csv),
        field_line(LauncherField::Runners, "Runners (csv)", &form.runners_csv),
        field_line(LauncherField::Routes, "Facet Routes", &form.routes_spec),
        field_line(LauncherField::Hint, "Extra Hint", &form.extra_hint),
        field_line(
            LauncherField::AllowCustom,
            "Allow Custom CLIs",
            custom_label,
        ),
        Line::from(""),
        Line::from(Span::styled(
            "Facet Routes syntax: security=claude+anthropic:claude-sonnet-4-20250514;sloppiness=codex",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::styled(
            "Bar field: press Space to cycle lenient / standard / strict",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_chat_modal(frame: &mut Frame<'_>, chat: &crate::ChatModal, app: &App) {
    let area = centered_rect(78, 72, frame.area());
    frame.render_widget(Clear, area);
    let outer_block = Block::default()
        .title(" Per-Finding Chat (Tab: runner · Up/Down: scroll · Enter: send · Esc: close) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Green));
    let inner = outer_block.inner(area);
    frame.render_widget(outer_block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(4),
            Constraint::Length(3),
        ])
        .split(inner);

    let header = Line::from(vec![
        Span::styled("Runner: ", Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(
            sanitize_single_line(&chat.runner_id),
            Style::default().fg(Color::Cyan),
        ),
        Span::raw("  (Tab to cycle official runners)"),
    ]);
    frame.render_widget(Paragraph::new(header), chunks[0]);

    let mut history_lines: Vec<Line<'_>> = Vec::new();
    let history = app.chat_for_finding(&chat.finding_id);
    if history.is_empty() {
        history_lines.push(Line::from(Span::styled(
            "Ask a follow-up question about this finding (e.g. 'Is this reachable?' or 'Show a minimal fix').",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for msg in history {
            let who = match msg.role {
                ChatRole::User => "You".to_string(),
                ChatRole::Assistant => {
                    sanitize_single_line(msg.runner_id.as_deref().unwrap_or("Reviewer"))
                }
            };
            history_lines.push(Line::from(Span::styled(
                format!("{who}:"),
                Style::default()
                    .fg(if msg.role == ChatRole::User {
                        Color::Yellow
                    } else {
                        Color::Green
                    })
                    .add_modifier(Modifier::BOLD),
            )));
            for l in sanitize_terminal_text(&msg.content).lines() {
                history_lines.push(Line::from(format!("  {l}")));
            }
            history_lines.push(Line::from(""));
        }
    }

    let visible_rows = chunks[1].height as usize;
    let total_rows = history_lines.len();
    let max_scroll = total_rows
        .saturating_sub(visible_rows)
        .min(u16::MAX as usize) as u16;
    // `scroll_from_bottom == 0` pins cleanly to the latest replies so replies are always visible.
    let scroll_top = max_scroll.saturating_sub(chat.scroll_from_bottom.min(max_scroll));
    frame.render_widget(
        Paragraph::new(history_lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll_top, 0)),
        chunks[1],
    );

    let input_block = Block::default()
        .title(" Question ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    let input_line = Line::from(vec![
        Span::raw(sanitize_single_line(&chat.input)),
        Span::styled("_", Style::default().fg(Color::Yellow)),
    ]);
    frame.render_widget(
        Paragraph::new(input_line)
            .block(input_block)
            .wrap(Wrap { trim: false }),
        chunks[2],
    );
}

fn draw_publish_modal(frame: &mut Frame<'_>, modal: &crate::PublishModal) {
    let area = centered_rect(76, 65, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::default()
        .title(" Publish Finding to GitHub PR — Explicit Confirmation Required (`REQ-GH-01`) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));

    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                "Target PR (# or URL): ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(sanitize_single_line(&modal.pr_ref)),
            Span::styled("_", Style::default().fg(Color::Yellow)),
        ]),
        Line::from(Span::styled(
            format!("Repo: {}", sanitize_single_line(&modal.repo_dir)),
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::styled(
            "Press [Ctrl+S] to CONFIRM and publish this comment via `gh pr comment`, or [Esc] to cancel.",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "Comment Preview:",
            Style::default().add_modifier(Modifier::BOLD),
        )),
    ];
    for l in sanitize_terminal_text(&modal.body).lines().take(20) {
        lines.push(Line::from(l.to_string()));
    }

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_post_merge_modal(frame: &mut Frame<'_>, modal: &crate::PostMergeModal) {
    let area = centered_rect(78, 70, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::default()
        .title(" Basic Post-Merge CI Check (Enter: check · Up/Down: scroll · Esc: close) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Magenta));

    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                "Target (PR #, URL, SHA, or HEAD): ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(sanitize_single_line(&modal.target_input)),
            Span::styled("_", Style::default().fg(Color::Yellow)),
        ]),
        Line::from(""),
    ];

    if modal.loading {
        lines.push(Line::from(Span::styled(
            "Checking GitHub Actions status via `gh`...",
            Style::default().fg(Color::Yellow),
        )));
    } else if let Some(err) = &modal.error {
        lines.push(Line::from(Span::styled(
            format!("Error: {}", sanitize_single_line(err)),
            Style::default().fg(Color::Red),
        )));
    } else if let Some(status) = &modal.result {
        let color = match status.state {
            PostMergeState::Pass => Color::Green,
            PostMergeState::Fail => Color::Red,
            PostMergeState::Pending => Color::Yellow,
            PostMergeState::Unknown => Color::Gray,
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {} ", status.state.as_str().to_uppercase()),
                Style::default()
                    .fg(Color::Black)
                    .bg(color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!("  {}", sanitize_single_line(&status.summary))),
        ]));
        lines.push(Line::from(format!(
            "Commit: {}",
            sanitize_single_line(&status.commit_sha)
        )));
        if let Some(wf) = &status.workflow_name {
            lines.push(Line::from(format!(
                "Workflow: {}",
                sanitize_single_line(wf)
            )));
        }
        if let Some(url) = &status.run_url {
            lines.push(Line::from(format!(
                "Run URL: {}",
                sanitize_single_line(url)
            )));
        }
        if let Some(excerpt) = &status.first_error_excerpt {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "First Failing Error Excerpt:",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )));
            for l in sanitize_terminal_text(excerpt).lines() {
                lines.push(Line::from(l.to_string()));
            }
        }
    }

    let max_scroll = lines.len().saturating_sub(1).min(u16::MAX as usize) as u16;
    let clamped = modal.scroll.min(max_scroll);

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .scroll((clamped, 0)),
        area,
    );
}

fn draw_repo_switch_modal(frame: &mut Frame<'_>, buf: &str, app: &App) {
    let area = centered_rect(72, 32, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::default()
        .title(" Switch Active Repository (Enter: switch · Esc: cancel) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    let lines = vec![
        Line::from(format!("Current: {}", sanitize_single_line(&app.repo_dir))),
        Line::from(""),
        Line::from(vec![
            Span::styled("Path> ", Style::default().fg(Color::Yellow)),
            Span::raw(sanitize_single_line(buf)),
            Span::styled("_", Style::default().fg(Color::Yellow)),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "Enter an absolute or relative path to any local Git repository.",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: true }),
        area,
    );
}

fn draw_help_modal(frame: &mut Frame<'_>) {
    let area = centered_rect(70, 70, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::default()
        .title(" pruenzli-tui Keybindings (Esc or ? to close) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    let lines = vec![
        Line::from("  j / k or Up / Down   Select next / previous finding"),
        Line::from("  J / K or PgDn / PgUp Scroll detail & diff hunk pane"),
        Line::from("  f / m / g / h        Filter facet / runner / consensus(2+) / settled"),
        Line::from("  a / d / x / o        Accept / Dismiss / Mark Fixed / Reopen (persisted)"),
        Line::from("  e                    Jump to finding file:line in $EDITOR"),
        Line::from("  y                    Copy finding for coding agent (OSC 52)"),
        Line::from("  c                    Open per-finding interactive chat"),
        Line::from("  P                    Publish finding to GitHub PR (with confirmation)"),
        Line::from("  n                    Launch a new multi-facet review (with routing)"),
        Line::from("  W                    Switch active repository"),
        Line::from("  r                    Cycle persisted review history"),
        Line::from("  p                    Run basic post-merge CI check"),
        Line::from("  q / Ctrl+C           Quit"),
    ];
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

const fn severity_color(sev: Severity) -> Color {
    match sev {
        Severity::Critical => Color::LightRed,
        Severity::High => Color::Red,
        Severity::Medium => Color::Yellow,
        Severity::Low => Color::Cyan,
        Severity::Nit => Color::DarkGray,
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}
