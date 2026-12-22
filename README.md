# pruenzli

**Pure-Rust, cross-platform, multi-facet agentic code review workbench — shipped as standalone binaries (`pruenzli`, `pruenzli-tui`, `pruenzli-gui`) with zero runtime dependencies and zero installers.**

> *Named from Swiss German ("PR" + "Brünzli" / "Bünzli") — pedantic on code quality, effortless to run.*

---

## Highlights

- **3 Differentiated Standalone Binaries (Windows, macOS, Linux — zero installers):**
  - `pruenzli` — fast CLI for local diffs, GitHub PRs, per-facet `--route`, CI gating (`--require-ready`), dry-run inspection, and post-merge checks.
  - `pruenzli-tui` — in-process `ratatui` terminal workbench for local repositories (with `$EDITOR` jump, per-facet routing, and post-merge checks).
  - `pruenzli-gui` — streamlined 3-column one-shot PR Desktop GUI (`eframe`/`egui`, zero WebView/Node/Erlang/GTK overhead): **PR List** (quick-add by GitHub PR URL + `Review` / `Delete`) → **Findings List** → **Finding Details + Inline Syntax-Highlighted Hunk + Per-Finding Chat**. *(See tag `v0.1.0` for the earlier full local-repo workbench reference.)*
- **8 Parallel Specialist Facets:** `security`, `performance`, `sloppiness`, `architecture`, `correctness`, `contracts`, `tests`, `holistic` — merged via deterministic $O(k \log k)$ cross-model consensus scoring.
- **Per-Facet Model Routing (`REQ-RUN-03`):** Assign heavy models to `security`/`architecture` and fast models to `sloppiness` in `.pruenzli.yml` (`facet_routes:`), CLI (`--route`), Desktop GUI, or TUI.
- **All ToS-Compliant Runners (`INV-06`) + Custom Read-Only CLIs (`REQ-RUN-01`):**
  - Official CLIs: `claude`, `codex`, `gemini-cli`
  - Official HTTPS APIs: `anthropic`, `openai`, `gemini`, `openai-compat`
  - Repo-defined custom read-only CLI templates (`custom_runners:` in `.pruenzli.yml`, guarded by explicit opt-in `--allow-custom-runners` / UI checkbox and strict zero-shell canonical validation).
- **Focused Agent Workbench (`INV-05`):**
  - Token syntax-highlighted inline diff hunks (`pruenzli_core::highlight`) — no full-PR file browser or PR inbox bloat.
  - Interactive per-finding follow-up chat with runner switcher.
  - `$EDITOR` / `$VISUAL` direct `file:line` jump + **Copy for Agent**.
  - Explicit confirmed **Publish to PR** action in CLI, TUI, and Desktop GUI.
  - Persistent review history, settled finding IDs, and chat threads across restarts (`StateStore`).
  - Basic post-merge CI check (`gh run list` + first failing error excerpt).

---

## Quick Start

### 1. Download Standalone Binaries (No Installer Needed)
Grab the portable archive for your OS from [GitHub Releases](https://github.com/HerrLapsus/pruenzli/releases) (verify with `SHA256SUMS.txt`), unzip, and run `pruenzli-gui`, `pruenzli-tui`, or `pruenzli` directly.

### 2. CLI Usage

```bash
# Inspect configured runners (official CLIs, API keys, custom CLIs)
pruenzli runners --repo .

# Dry-run execution plan & diff coverage (zero LLM calls)
pruenzli review --repo . --base main --dry-run

# Run multi-facet review with per-facet model routing
pruenzli review --repo . --base main \
  --runners claude \
  --route security=claude+anthropic:claude-sonnet-4-20250514 \
  --route sloppiness=codex \
  --hint "Verify Windows path handling" \
  --require-ready

# Review a GitHub PR read-only via `gh`
pruenzli review --pr 42 --runners claude,codex

# Publish an explicitly confirmed PR comment
pruenzli comment --pr 42 --body "Fix verified" --confirm

# Basic post-merge CI check (PR #, URL, commit SHA, or HEAD)
pruenzli post-merge 42 --require-pass

# Manage persisted settled finding IDs
pruenzli settled list --repo .
pruenzli settled clear --repo .
```

### 3. `.pruenzli.yml` Example

```yaml
bar: strict
facets:
  - security
  - performance
  - sloppiness
  - architecture
  - correctness
  - contracts
  - tests
  - holistic
runners: [claude]
facet_routes:
  security: [claude, anthropic:claude-sonnet-4-20250514]
  architecture: [claude, openai:gpt-4.1]
  sloppiness: [gemini:gemini-2.5-flash]
ignore:
  - "**/Cargo.lock"
  - "target/**"
focus:
  - "crates/pruenzli-core/src/**"
published:
  - "docs/02-requirements-and-backlog.md"
hints:
  - "Verify Windows, macOS, and Linux portability (zero shell invocation)."
```

---

## Workspace Architecture

| Crate | Role |
| --- | --- |
| [`crates/pruenzli-core`](crates/pruenzli-core) | 100% pure domain logic (`INV-02`): 8 facets, consensus merger, diff parser & snippet extractor, `.pruenzli.yml` + per-facet router, prompts, JSON codec, shared 12-language syntax highlighter, Markdown/PR renderers. |
| [`crates/pruenzli-engine`](crates/pruenzli-engine) | Isolated async Tokio engine (`INV-03`): argv-only subprocess runner, `git` & `gh` adapters (supporting both local repos and URL-only remote PRs), ToS-compliant CLI/HTTPS API runners, bounded parallel orchestrator, atomic `StateStore` & reduced `GuiPrStore`, safe `$EDITOR` launcher. |
| [`crates/pruenzli-cli`](crates/pruenzli-cli) | Standalone `pruenzli` CLI binary. |
| [`crates/pruenzli-tui`](crates/pruenzli-tui) | Standalone in-process `ratatui` TUI (`pruenzli-tui`) for local repositories. |
| [`crates/pruenzli-gui`](crates/pruenzli-gui) | Standalone in-process 3-column PR-focused `eframe`/`egui` desktop app (`pruenzli-gui`, reduced `gui-prs.json` state). |

See [`docs/01-architecture.md`](docs/01-architecture.md), [`docs/04-codebase-guide.md`](docs/04-codebase-guide.md), and [`docs/adr/`](docs/adr/) for detailed walkthroughs and ADRs.

---

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p pruenzli-cli -- review --repo . --base HEAD --no-persist --dry-run
```

## License

MIT — see [`LICENSE`](LICENSE).
