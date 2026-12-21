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
