# pruenzli — Architecture

> **Status:** Active (Pure-Rust Single-Workspace Architecture)

## 1. Why Pure Rust?
After prototyping an earlier polyglot version (`buenzli-gleam` using Gleam/BEAM + Tauri + SolidJS + Rust TUI), the multi-runtime packaging overhead (bundling an Erlang runtime, coordinating a loopback HTTP sidecar, avoiding port 4800 collisions, and maintaining three language toolchains) outweighed the benefits for a local developer tool.

`pruenzli` consolidates everything into **one pure-Rust Cargo workspace** producing **three self-contained standalone binaries** with zero runtime dependencies and zero installers:

```mermaid
flowchart LR
  Core["pruenzli-core (Pure Rust Domain, Diff, Config, Routing, Prompts, Codec, Syntax Highlight)"]
  Engine["pruenzli-engine (Tokio Parallel Orchestrator, Git, GitHub gh, ToS Runners, Persistent Store, $EDITOR)"]
  Core --> Engine
  Engine --> CLI["pruenzli (Standalone CLI Binary)"]
  Engine --> TUI["pruenzli-tui (Standalone ratatui Binary — In-Process)"]
  Engine --> GUI["pruenzli-gui (Standalone 3-Column PR egui Desktop Binary — In-Process)"]
```

## 2. Crate Boundaries
| Crate | Responsibility | Side Effects |
| :--- | :--- | :--- |
| `crates/pruenzli-core` | Pure review domain, 8 facets, quality bars, $O(k \log k)$ cluster merger, $O(n)$ diff parser & targeted hunk extractor, `.pruenzli.yml` parser + glob matcher + per-facet model routing + custom runner schemas, prompts, JSON codec, language-aware token syntax highlighter, Markdown renderer | **None** (100% pure & deterministic) |
| `crates/pruenzli-engine` | Isolated `git` & `gh` adapters, ToS-compliant CLI + custom read-only CLI + HTTPS API (`rustls`) runners, bounded `tokio` parallel orchestrator with per-facet routing & live `mpsc` progress, per-finding chat, persistent atomic JSON state store (settled IDs + history), `$EDITOR` jump | Disk, subprocess (argv-only), HTTPS |
| `crates/pruenzli-cli` | Standalone `pruenzli` CLI (`review`, `post-merge`, `comment --confirm`, `settled`) | Stdout/stderr, exit codes |
| `crates/pruenzli-tui` | Standalone keyboard-first `ratatui` + `crossterm` TUI (in-process engine, syntax-highlighted hunks, repo switcher, Publish to PR modal, `$EDITOR` suspend/resume, OSC 52 copy, post-merge modal) | Terminal UI |
| `crates/pruenzli-gui` | Standalone native GPU-accelerated 3-column `eframe`/`egui` PR Desktop GUI (in-process engine, PR URL list with Review/Delete, lightweight launch dialog, syntax-highlighted hunks, Publish to PR modal, clipboard, per-finding chat, reduced `gui-prs.json` state) | Native OS Window |
