# pruenzli — Living Codebase Guide

> Study guide & exact module map for the pure-Rust `pruenzli` workspace (`v0.2.0`).

---

## 1. Crate & Module Map

```mermaid
flowchart TD
  CLI["pruenzli-cli (pruenzli)"] --> CORE["pruenzli-core (100% pure, zero I/O)"]
  CLI --> ENG["pruenzli-engine (Tokio, git, gh, HTTP, store, editor)"]
  TUI["pruenzli-tui (ratatui + crossterm)"] --> CORE
  TUI --> ENG
  GUI["pruenzli-gui (3-column PR eframe/egui)"] --> CORE
  GUI --> ENG
  ENG --> CORE
```

### `crates/pruenzli-core/src/` (Pure Domain — `INV-02`)
| File | Responsibility |
| --- | --- |
| `review.rs` | 8 `Facet`s, `Severity`/`RiskLevel`/`FindingStatus`/`QualityBar`, deterministic FNV-1a `stable_finding_id`, order-independent $O(k \log k)$ `merge_findings`, `apply_settled`, `evaluate_bar`. |
| `diff.rs` | Single-pass $O(n)$ `parse_unified_diff` (quoted/octal UTF-8/CRLF/renames/binaries/deleted files), `filter_diff_files`, UTF-8-safe `truncate_utf8`, targeted `extract_snippet` & `attach_snippets`. |
| `config.rs` | Zero-dep `.pruenzli.yml` parser (`published:` bool/list, `facet_routes:`, `custom_runners:`), `CustomRunnerConfig::validate` (zero-shell & script blocklist), `validate_model_name`, iterative polynomial `glob_match`, `resolve_execution_plan`. |
| `prompt.rs` | 8 specialist facet prompt builders + per-finding chat prompt builder, single-pass $O(n)$ `neutralize_untrusted`, wrapped `<<<UNTRUSTED_*>>>` boundaries. |
| `codec.rs` | Line-based fence + balanced JSON candidate extractor (`HashSet` dedup), strict `decode_facet_response` (requires `findings` array), `safe_code_fence`, validated `settled_ids` JSON codecs. |
| `highlight.rs` | 12-language zero-allocation borrowed-slice single-line syntax highlighter (`detect_language`, `highlight_line`) shared by Desktop GUI and TUI. |
| `render.rs` | Markdown report, `--dry-run` plan, `format_finding_for_agent`, and strictly bounded (`<= 20 KB`) HTML-comment-sanitized `format_pr_comment`. |

### `crates/pruenzli-engine/src/` (Async Orchestrator & Adapters — `INV-03`, `INV-06`)
| File | Responsibility |
| --- | --- |
| `proc.rs` | Shell-free `run_command_argv` (Windows `CREATE_NO_WINDOW`, Unix `process_group(0)` / Windows `taskkill /T /F`, single overall deadline + pipe-drain grace, `AbortOnDrop`, `overflow_fut`), `resolve_executable_path`, `resolve_safe_custom_executable`, `strip_windows_verbatim_prefix`, `redact_secrets`. |
| `git.rs` | Cross-platform `is_absolute_path`, `validate_repo_dir`, `resolve_git_toplevel`, `load_local_diff` (with `--` terminator), streaming bounded `read_repo_file_bounded`, symlink-contained `load_context_docs`. |
| `github.rs` | Read-only `load_pr` & `fetch_pr_metadata_by_url` (supporting URL-only remote PRs in a private empty neutral CWD), explicitly confirmed `publish_pr_comment` (`--body-file -` via stdin), `check_post_merge` (short-SHA expansion + 2 MB bounded `--log-failed` excerpt). |
| `runner.rs` | `discover_runner_catalog`, `execute_prompt` across `claude`, `codex` (with `--skip-git-repo-check` in URL-only mode), `gemini-cli`, opt-in `custom-cli`, and official HTTPS APIs (`anthropic`, `openai`, `gemini`, `openai-compat`) with `redirect::Policy::none()`, 4 MB streaming body caps, and redact-before-truncate stdout/stderr failure details. |
| `orchestrator.rs` | `run_dry_run`, bounded `Semaphore` + `JoinSet` `run_review` with per-facet routing (`REQ-RUN-03`), URL-only remote PR mode (private empty neutral CWD, custom runners disabled), live `ProgressEvent` channel, `spawn_blocking` FS offload, and `chat_about_finding`. |
| `store.rs` | `StateStore` (`state.json` for CLI/TUI repo history + settled IDs) and reduced `GuiPrStore` (`gui-prs.json` for 3-column GUI PR list + latest review + chats until deleted), both sharing mutex-serialized atomic writes (`0o700`/`0o600`, 32 MB read/write caps, 16 KB per-message chat cap) plus `ensure_neutral_cwd()`. |
| `editor.rs` | Safe `$VISUAL`/`$EDITOR` launcher (`resolve_editor_plan`, `launch_editor_detached`, `launch_editor_from_tui`) with repo-containment verification, Win32 quote parsing, multi-IDE line-jump args, and Unix background zombie reaping. |

### Thin Frontends (`INV-01`)
- **`crates/pruenzli-cli/src/main.rs`**: Subcommands `review`, `post-merge`, `comment`, `runners`, `settled`, `version`, `help` + CI dogfooding.
- **`crates/pruenzli-tui/src/{main.rs,ui.rs,sanitize.rs}`**: In-process `ratatui` TUI for local repositories with 7-bit/8-bit ANSI & BiDi sanitizer, epoch-isolated async callbacks, FIFO store writer, RAII `TerminalGuard`, syntax-highlighted inline hunks, `$EDITOR` suspend/resume, Publish confirmation modal, Post-Merge modal, Chat modal, and Repo Switcher.
- **`crates/pruenzli-gui/src/{main.rs,state.rs,theme.rs}`**: Streamlined 3-column one-shot PR Desktop GUI (`eframe`/`egui`): Column 1 **PR List** (quick-add by GitHub PR URL + `Review` / `Delete`), Column 2 **Findings List** (facet/runner/consensus/settled filters), Column 3 **Finding Details + cached `Arc<Galley>` syntax-highlighted inline hunk + Per-Finding Chat**, lightweight Launch Dialog, explicit Publish confirmation modal, monotonic `entry_id` isolation, and reduced `GuiPrStore` persistence. *(See tag `v0.1.0` for the earlier full local-repo desktop workbench reference.)*

---

## 2. End-to-End Data Flow (One Review Round)

```mermaid
sequenceDiagram
  participant UI as CLI / TUI / GUI
  participant Orch as orchestrator::run_review
  participant Git as git / github adapter
  participant Core as pruenzli-core
  participant Run as runner::execute_prompt
  participant Store as StateStore (state.json)

  UI->>Orch: ReviewRequest (repo, base/PR, facets, runners, routes, settled_ids)
  Orch->>Git: validate_repo_dir + resolve_git_toplevel + load_repo_config + load_context_docs
  Orch->>Git: load_local_diff or load_pr (bounded 8 MB)
  Orch->>Core: parse_unified_diff -> filter_diff_files -> resolve_execution_plan
  par Bounded Semaphore (1..16) JoinSet
    Orch->>Core: build_facet_prompt (neutralized untrusted fences)
    Orch->>Run: execute_prompt (official CLI / HTTPS API / opt-in custom CLI)
    Run-->>Orch: raw text (redacted errors on failure)
    Orch->>Core: decode_facet_response (strict findings array)
  end
  Orch->>Core: merge_findings -> attach_snippets -> apply_settled -> evaluate_bar
  Orch-->>UI: ReviewResult + live ProgressEvents
  UI->>Store: FIFO RecordReview / SetFindingStatus / AppendChat (atomic rename)
```

---

## 3. Rust Patterns Used in `pruenzli`

- **Pure/Impure Crate Seam (`INV-02`/`INV-03`)**: `pruenzli-core` has zero I/O crates, making every diff parser, YAML parser, consensus merger, prompt sanitizer, and syntax highlighter trivially unit-testable in 0.00s.
- **Bounded Async Fan-Out (`orchestrator.rs`)**: `Arc<Semaphore>` + `JoinSet` + `HashMap<tokio::task::Id, (Facet, String)>` for panic-safe parallel execution with live `mpsc::UnboundedSender<ProgressEvent>` streaming.
- **Epoch / Entry-ID-Gated UI State (`pruenzli-tui` & `pruenzli-gui`)**: `pruenzli-tui` increments `repo_epoch: u64` on every repo switch, while `pruenzli-gui` assigns a monotonic `entry_id: u64` per added PR entry (so deleting and re-adding a PR never accepts stale async completions), both backed by serialized FIFO persistence workers.
- **Zero-Allocation Token Slicing (`highlight.rs`)**: `highlight_line<'a>(lang, &'a str) -> Vec<Token<'a>>` borrows slices directly from the input line with a round-trip invariant verified by tests.
- **RAII Terminal Safety (`pruenzli-tui/src/main.rs`)**: `TerminalGuard` + panic hook always restore raw mode, leave alternate screen, and re-show the cursor.
