# pruenzli

[![CI](https://github.com/HerrLapsus/pruenzli/actions/workflows/ci.yml/badge.svg)](https://github.com/HerrLapsus/pruenzli/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**pruenzli** *(PR + Swiss German Bünzli/Brünzli)* — a lean, cross-platform, **100% pure-Rust** agentic code review workbench shipping as **single standalone binaries** (**CLI + TUI + Desktop GUI**) with zero installers, zero external runtimes, and zero sidecar servers.

*(Looking for our earlier Gleam + Tauri + SolidJS exploration? It is archived at [HerrLapsus/buenzli-gleam](https://github.com/HerrLapsus/buenzli-gleam).)*

## Standalone Binaries

- **`pruenzli`** (`crates/pruenzli-cli`) — Pre-PR & GitHub PR review CLI (`review`, `post-merge`, `comment --confirm`, `settled`).
- **`pruenzli-tui`** (`crates/pruenzli-tui`) — Keyboard-first `ratatui` terminal workbench running in-process (zero background server).
- **`pruenzli-gui`** (`crates/pruenzli-gui`) — Native GPU-accelerated `egui` Desktop workbench with native OS folder picker (`rfd`), running in-process (zero WebView, zero port conflicts).

## Documentation

- [docs/01-architecture.md](docs/01-architecture.md) — Pure-Rust workspace architecture and crate boundaries
- [docs/02-requirements-and-backlog.md](docs/02-requirements-and-backlog.md) — Invariants (`INV-01`–`INV-06`) & requirements (`REQ-*`)
- [docs/03-review-checklist.md](docs/03-review-checklist.md) — 4-facet adversarial review checklist
- [docs/04-codebase-guide.md](docs/04-codebase-guide.md) — Living Codebase Guide
- [docs/adr/](docs/adr/) — Architecture Decision Records

## License

Licensed under the [MIT License](LICENSE).
