# pruenzli — Living Codebase Guide

> **Last Updated:** Bootstrap Scaffold (Pure-Rust Workspace Ready)  
> **Purpose:** Single-stop map of how `pruenzli` works—updated at every milestone so every crate, data flow, and Rust pattern is immediately inspectable.

---

## 1. Crate & Module Map

| Crate | Purpose | Status |
| :--- | :--- | :--- |
| `crates/pruenzli-core` | Pure review domain, diff parser, `.pruenzli.yml` + per-facet routing + custom runner schemas, prompts, JSON codec, syntax highlighter, Markdown renderer | Scaffold (PR #1 next) |
| `crates/pruenzli-engine` | Async `tokio` orchestrator, `git`, `gh`, official + custom read-only CLI & HTTPS API runners, persistent atomic JSON store, `$EDITOR` launcher | Scaffold (PR #2 next) |
| `crates/pruenzli-cli` | Standalone `pruenzli` CLI binary (`review`, `post-merge`, `comment`, `settled`) | Scaffold (PR #3 next) |
| `crates/pruenzli-tui` | Standalone in-process `ratatui` TUI client | Scaffold (PR #4 next) |
| `crates/pruenzli-gui` | Standalone in-process `eframe`/`egui` + `rfd` Desktop GUI binary | Scaffold (PR #5 next) |

---

## 2. End-to-End Data Flow

```mermaid
flowchart LR
  UI["pruenzli (CLI) / pruenzli-tui / pruenzli-gui"] --> Engine["pruenzli-engine (In-Process Tokio Runtime)"]
  Engine --> Git["git + .pruenzli.yml + AGENTS.md/docs"]
  Engine --> GH["gh CLI (PR diff, confirmed comment, post-merge CI)"]
  Engine --> Store["Persistent Atomic JSON Store (History & Settled IDs)"]
  Engine --> Editor["$EDITOR Jump (file:line)"]
  Git --> Core["pruenzli-core (Diff, Routing, Prompts, Codec, Merger, Highlight)"]
  GH --> Core
  Core --> Orch["Bounded Parallel Facet Pool (Per-Facet Model Routing)"]
  Orch --> Runners["Official CLIs, Custom Read-Only CLIs, Official HTTPS APIs"]
  Runners --> Core
  Core --> UI
```
