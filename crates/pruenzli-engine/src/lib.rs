//! `pruenzli-engine` — Async Tokio orchestration, external adapters (`git`, `gh`, official CLIs,
//! custom read-only CLIs, official HTTPS APIs), persistent state store, and `$EDITOR` launcher
//! (`INV-03`, `INV-06`).

pub mod editor;
pub mod git;
pub mod github;
pub mod orchestrator;
pub mod proc;
pub mod runner;
pub mod store;

/// Engine crate version (mirrors `pruenzli-core`).
pub fn engine_version() -> &'static str {
    pruenzli_core::APP_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_matches_core_version() {
        assert_eq!(engine_version(), pruenzli_core::APP_VERSION);
    }
}
