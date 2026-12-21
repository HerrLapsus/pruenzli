# ADR-0001: Pure-Rust Workspace & In-Process Standalone Binaries

## Context
Our earlier prototype (`HerrLapsus/buenzli-gleam`) paired a Gleam/OTP backend with a Tauri v2 + SolidJS desktop shell and a Rust `ratatui` TUI over a loopback HTTP+SSE server. While fun to explore Gleam, shipping a zero-dependency executable required bundling a ~25 MB Erlang runtime alongside the Tauri binary, managing child-process lifecycles, probing loopback ports, and working around port conflicts (e.g., WSL/Docker relays on port `4800`), plus maintaining three toolchains (Gleam/Erlang, Node/TypeScript, Rust).

## Decision
Build **`pruenzli`** as a **100% pure-Rust Cargo workspace** where `pruenzli` (CLI), `pruenzli-tui` (`ratatui`), and `pruenzli-gui` (`eframe`/`egui` + `rfd`) link `pruenzli-core` and `pruenzli-engine` **directly in-process**, shipping as single standalone executables on Windows, macOS, and Linux with zero installers and zero external runtimes.

## Alternatives Considered
- **Keep Gleam/BEAM + Tauri + SolidJS:** Higher runtime/packaging overhead, sidecar port lifecycle complexity, and 3-language maintenance burden.
- **Rust backend + Tauri WebView:** Eliminates Erlang but still requires Node/Vite/WebView2/WebKitGTK and an IPC bridge instead of direct Rust structs and channels.
- **GPUI / Iced / Slint:** Good Rust GUI options, but `eframe`/`egui` + `rfd` is mature, battle-tested on Linux/macOS/Windows CI, supports immediate-mode split-pane code workbenches cleanly, and keeps compile times and dependency count lean.

## Trade-offs
- **Pros:** Single standalone `.exe`/binary per tool; instant startup; zero port conflicts; zero sidecar process leaks; shared pure-Rust syntax highlighter and models across GUI, TUI, and CLI; single `cargo test` & `cargo-deny` supply-chain check.
- **Cons:** `egui` has a utilitarian developer-tool aesthetic rather than CSS web styling—which fits a lean Swiss code-review workbench well.

## Revisit Trigger
If rich HTML/CSS layout or embedded browser widgets ever become a hard product requirement, `pruenzli-core` and `pruenzli-engine` remain completely UI-agnostic and can power any frontend without rewriting domain or orchestration logic.
