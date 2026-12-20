//! Fixture for `bare_cargo_bin_exe` (`cargo xtask check-disallowed`).

fn with_nextest_fallback() -> String {
    std::env::var("NEXTEST_BIN_EXE_my-bin")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_my-bin"))
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_my-bin").to_string())
}

fn non_bin_env_is_ok() -> &'static str {
    env!("CARGO_MANIFEST_DIR")
}

fn bare_env() -> &'static str {
    env!("CARGO_BIN_EXE_other-bin") // VIOLATION: bare CARGO_BIN_EXE without NEXTEST_BIN_EXE
}

fn bare_option_env() -> Option<&'static str> {
    option_env!("CARGO_BIN_EXE_third-bin") // VIOLATION: bare option_env CARGO_BIN_EXE
}

fn bare_qualified_raw() -> &'static str {
    std::env!(r#"CARGO_BIN_EXE_fourth-bin"#) // VIOLATION: bare qualified raw CARGO_BIN_EXE
}
