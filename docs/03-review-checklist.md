# pruenzli — 4-Facet Adversarial Review Checklist

Every PR must pass independent fresh-context review across all 4 facets (0 `[BLOCKER]` findings):

## Facet 1: Correctness & 3-OS Portability (`INV-04`)
- No `unwrap()`/`expect()` in non-test production code unless mathematically infallible.
- Async safety: never hold `std::sync::Mutex` across `.await`; never block the `tokio` runtime with sync I/O; clean task cancellation and process-tree cleanup on Windows/macOS/Linux.
- 3-OS path handling: POSIX `/`, Windows drive `C:\` & UNC `\\server\share`, Windows `AltGr` keys, Windows `CREATE_NO_WINDOW`, and UTF-8 safe byte truncation (never slicing mid-char!).
- Edge cases: empty diffs, binary/deleted/renamed files, malformed LLM JSON, timeouts, panics, and non-zero exit codes.

## Facet 2: Security & Architectural Invariants (`INV-01`–`INV-06`)
- Zero shell execution (`sh -c`, `cmd /C`): strict argv-only `Command::new` for `git`, `gh`, editors, and custom CLI runners.
- Option injection protection: validate git refs, PR numbers/URLs, commit SHAs, run IDs; use `--` or `--flag=value`.
- Prompt injection & output hygiene: neutralize untrusted diff/PR fences, sanitize HTML comment markers (`-->`/`--!>`), strip ANSI/BiDi escapes in TUI, redact secrets in logs/errors.
- Symlink-safe bounded file reads for `.pruenzli.yml` and context docs; atomic safe writes for persistent state.
- Strict `INV-06` ToS compliance and `INV-01`–`INV-03` crate boundaries.

## Facet 3: Performance
- Linear $O(n)$ diff parsing, polynomial glob matching (no regex ReDoS / exponential backtracking), $O(k \log k)$ cluster merging.
- Bounded memory caps for stdout/stderr, HTTP bodies, stored reviews, and chat histories.
- Responsive UI: zero blocking I/O on the `egui` render thread or `ratatui` event loop; dirty-flag TUI redraws.

## Facet 4: Sloppiness & Anti-Bloat (`INV-05`)
- Zero dead code, unused helpers, or speculative abstractions.
- Meaningful deterministic unit tests covering negative/failure paths (no tautological mocks).
- Accurate docs (`README.md`, `docs/04-codebase-guide.md`) and zero clippy warnings (`-D warnings`).
