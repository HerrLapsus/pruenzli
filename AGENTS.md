# AGENTS.md — Autonomous Coworking & Adversarial Review Rules (`pruenzli`)

## 1. Mission & Product Philosophy
`pruenzli` is a lean, cross-platform (Windows, macOS, Linux), **100% pure-Rust** agent-first code review workbench delivering three standalone binaries over one shared engine:
- `pruenzli` (CLI)
- `pruenzli-tui` (keyboard-first `ratatui` TUI, in-process engine — zero sidecar)
- `pruenzli-gui` (standalone native `eframe`/`egui` Desktop GUI + `rfd` folder picker, in-process engine — zero sidecar, zero Erlang, zero Node/WebView2, zero installer)

Read `docs/02-requirements-and-backlog.md` (`INV-01`–`INV-06`) and `docs/03-review-checklist.md` before designing or reviewing any change.

## 2. Autonomous 3-Layer PR Loop
1. **Small Vertical PRs:** Never push feature changes directly to `main` (after initial bootstrap). Branch cleanly, run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and dogfood `cargo run -p pruenzli-cli -- review --repo . --base main --dry-run`.
2. **PR Narrative & ADRs:** Every PR includes *Decisions & Alternatives Considered* and a *Rust Walkthrough*. Major architectural seams get an ADR in `docs/adr/`.
3. **Layer 2 — Fresh-Context 4-Facet Adversarial Review:** Before merging any PR, spawn two independent read-only reviewer subagents auditing `origin/main...HEAD` against `docs/03-review-checklist.md`:
   - Reviewer 1: **Facet 1 (Correctness & 3-OS Portability)** + **Facet 3 (Performance)**
   - Reviewer 2: **Facet 2 (Security & Invariants `INV-01`–`INV-06`)** + **Facet 4 (Sloppiness & Anti-Bloat `INV-05`)**
   - Fix every `[BLOCKER]` and re-review until both return `APPROVE`. Post the **Agentic Review Report** as a PR comment.
4. **Layer 1 — Hard Machine Gates:** All GitHub Actions CI checks (Linux, Windows, macOS + `cargo-deny` + dogfood dry-run + dev container image) must be GREEN.
5. **Layer 3 — Squash-Merge & Living Guide:** Squash-merge cleanly once Layer 1 + Layer 2 pass, and keep `docs/04-codebase-guide.md` current at every milestone.

## 3. Hard Non-Negotiables
- Zero `unwrap()`/`expect()` in non-test production code unless mathematically infallible and commented.
- Zero shell invocation (`sh -c`, `cmd /C`) for `git`, `gh`, editors, or CLI runners — strict argv-only `Command::new`.
- Strict Provider Terms-of-Service compliance (`INV-06`): official documented APIs and official CLI headless modes only.
- Clean 3-OS portability (`INV-04`): handle Windows drive/UNC paths, `AltGr`, `CREATE_NO_WINDOW`, and process-tree cleanup properly.
