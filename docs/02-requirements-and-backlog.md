# pruenzli — Requirements, Invariants & Backlog

> **Status:** Living Specification (v1.0.0 — Pure Rust)

## 1. Architectural Invariants (Do Not Regress)

- **INV-01 — Thin UI Frontends (`pruenzli-cli`, `pruenzli-tui`, `pruenzli-gui`):** Frontends handle presentation, user input, and native window/terminal lifecycle only. Never duplicate diff parsing, facet routing, merging, forge commands, or runner execution inside UI crates.
- **INV-02 — Pure Domain Core (`pruenzli-core`):** Review models, unified diff/hunk extraction, glob matching, per-facet routing resolution, finding merging, quality bars, syntax highlighting, and Markdown rendering stay 100% free of filesystem, subprocess, and network I/O.
- **INV-03 — Runner- & Forge-Agnostic Boundaries (`pruenzli-engine`):** Isolate `git`, GitHub (`gh`), official/custom read-only CLIs, HTTPS LLM APIs, persistent storage, and `$EDITOR` behind clean traits/modules.
- **INV-04 — Cross-Platform Standalone Parity:** Linux, Windows, and macOS remain green in CI across all 5 crates and ship standalone binaries requiring zero installers and zero external language runtimes.
- **INV-05 — Lean & Agent-First (Anti-Bloat):** `pruenzli` is an **agentic review workbench**, not a PR inbox, full-PR diff viewer, or CD orchestrator. Only display code hunks referenced by agent findings.
- **INV-06 — Provider Terms-of-Service Compliance:** Every AI runner must interact with external services exclusively through official documented HTTP APIs (user-supplied API keys) or official documented CLI headless modes / user-defined read-only CLI commands. Never scrape web UIs or harvest browser session tokens.

## 2. Explicit Non-Goals
- No PR inbox / triage queue / multi-repo backlog UI.
- No full-PR side-by-side diff viewer or mini-IDE.
- No comment tone/rephrase coach.
- No full CD / deployment orchestrator (only a minimal post-merge CI status check).
- No native OS installers (`.msi`/`.dmg`/`.deb`) — standalone binaries only.

## 3. Complete Requirements Checklist (`REQ-*`)
- `REQ-FAC-01`..`05`: 8 parallel specialist facets (`security`, `performance`, `sloppiness`, `architecture`, `correctness`, `contracts`, `tests`, `holistic`), bounded repo context docs, targeted inline diff hunks, severity/impact/likelihood + quality bars (`lenient`/`standard`/`strict`).
- `REQ-RUN-01`: Official CLIs (`claude`, `codex`, `gemini-cli`), **custom read-only CLI runner templates** (argv-only, zero shell), and official HTTPS APIs (`anthropic`, `openai`, `gemini`, `openai-compat`).
- `REQ-RUN-02`: Multi-model comparison & $O(k \log k)$ consensus merging.
- `REQ-RUN-03`: **Per-facet model routing** in `.pruenzli.yml`, CLI (`--route`), Desktop GUI, and TUI.
- `REQ-AGT-01`: Interactive per-finding follow-up chat (with optional runner override).
- `REQ-AGT-02`: Ad-hoc `--hint` focus questions and standing `.pruenzli.yml` hints.
- `REQ-AGT-03`: **Persistent review history & settled memory across restarts** (atomic JSON state store per repository).
- `REQ-AGT-04`: Private-by-default reviews, **Copy for Agent**, and **`$EDITOR` jump (`file:line`)** in Desktop & TUI.
- `REQ-AGT-05` / `06`: Repo-local `.pruenzli.yml` config + dogfoodable `pruenzli review` CLI.
- `REQ-UI-01`: Standalone pure-Rust Desktop GUI (`eframe`/`egui`) with **native OS folder picker (`rfd`)**, **language-aware token syntax highlighting** in inline hunks, **Publish to PR** confirmation dialog, `$EDITOR` jump, per-facet routing, model compare, and post-merge check.
- `REQ-UI-02`: Standalone keyboard-first Rust TUI (`ratatui`) with **in-TUI repo switcher**, **token syntax highlighting**, **Publish to PR confirmation modal**, **`$EDITOR` jump**, post-merge modal, and OSC 52 copy.
- `REQ-GH-01` / `REQ-POST-01`: Official `gh` CLI read-only PR loading, explicit confirmed PR comment publishing, and basic post-merge CI check with first error excerpt.
- `REQ-PKG-01`: Standalone 3-OS release binaries (`pruenzli`, `pruenzli-tui`, `pruenzli-gui`) with SHA-256 checksums.
