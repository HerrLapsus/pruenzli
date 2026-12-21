# ADR-0002: Parallel Specialist Facets, Per-Facet Routing & ToS-Compliant Runner Boundary

## Context
`pruenzli` runs 8 specialist review facets across one or multiple AI models while supporting per-facet model routing (e.g. a deep reasoning model for `security`/`architecture` and a fast model for `sloppiness`) and user-defined custom read-only CLI runners.

## Decision
1. **Per-Facet Routing (`REQ-RUN-03`):** Each `(facet, runner)` execution pair is computed deterministically in `pruenzli-core`: if a facet has explicit routes configured (via CLI `--route`, UI, or `.pruenzli.yml` `facet_routes:`), those runners execute for that facet; otherwise the default selected runner list runs.
2. **Bounded Tokio Task Pool:** `pruenzli-engine` runs tasks through a `tokio::sync::Semaphore`-bounded `JoinSet` with per-task timeouts, panic isolation (`JoinError`), and live `mpsc::UnboundedSender<ProgressEvent>` streaming to CLI/TUI/GUI.
3. **Strict ToS & Argv Boundary (`INV-06`):** Official CLIs (`claude`, `codex`, `gemini-cli`), custom read-only CLI templates (structured argv arrays—never shell strings!), and official HTTPS APIs (`reqwest` + `rustls-tls`) live exclusively in `pruenzli-engine::runner`.

## Trade-offs
Structured argv templates for custom CLI runners prevent shell injection by construction while letting users plug in any local or corporate read-only CLI tool safely.
