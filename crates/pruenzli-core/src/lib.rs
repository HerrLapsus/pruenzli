//! `pruenzli-core` — 100% pure domain logic for pruenzli (`INV-02`).
//!
//! Zero filesystem I/O, zero network, zero subprocesses.

pub mod codec;
pub mod config;
pub mod diff;
pub mod highlight;
pub mod prompt;
pub mod render;
pub mod review;

/// Crate version shared across all pruenzli binaries.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_populated() {
        assert!(!APP_VERSION.is_empty());
    }
}
