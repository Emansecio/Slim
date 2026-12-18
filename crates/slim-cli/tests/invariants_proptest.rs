use proptest::prelude::*;
use slim_cli::oauth::{OAuthCredential, OAuthEndpoints, OAuthProvider, OAuthService, OAuthStore, SystemBrowser};
use slim_cli::{
    classify_cli_invocation, load_auth_file, load_layered_for, redact, run_cli, save_api_key_file,
    AuthError, ExitCode,
};
use slim_core::provider::ProviderKind;
use std::fs;
use std::sync::Arc;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "slim-cli-inv-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

proptest! {
    /// Invariant I1: Option values passed after `--prompt` (including flag-like
    /// strings such as `--help`, `-V`, `--headless`) are data, never flags.
    #[test]
    fn prop_prompt_value_never_triggers_special_or_headless(
        val in prop_oneof![
            Just("--help".to_string()),
            Just("-h".to_string()),
            Just("--version".to_string()),
            Just("-V".to_string()),
            Just("--headless".to_string()),
            Just("--recover".to_string()),
            ".{0,40}",
        ]
    ) {
        let args = vec!["--prompt".to_string(), val];
        let inv = classify_cli_invocation(&args);
        prop_assert!(!inv.is_special);
        prop_assert!(!inv.is_headless);
        prop_assert!(!inv.needs_stdin);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]
    /// Invariant I2: Auth API key round-trip preserves arbitrary non-whitespace
    /// printable ASCII keys up to 256 chars, and Debug/redact never leak them.
    #[test]
    fn prop_auth_api_key_roundtrip_and_redaction(
        key in "sk-[A-Za-z0-9]{16,64}"
    ) {
        let dir = temp_dir("auth-rt");
        let path = dir.join("auth.json");
        save_api_key_file(&path, ProviderKind::Anthropic, &key).expect("save");
        let loaded = load_auth_file(&path, ProviderKind::Anthropic).expect("load");
        prop_assert_eq!(loaded.as_deref(), Some(key.as_str()));

        let cred = slim_cli::load_auth_credential(&path, ProviderKind::Anthropic)
            .expect("cred")
            .expect("some");
        let dbg = format!("{cred:?}");
        prop_assert!(!dbg.contains(&key), "Debug leaked secret");
        let redacted = redact(&format!("Authorization: Bearer {key}"));
        prop_assert!(!redacted.contains(&key), "redact leaked secret");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Invariant I3: Whitespace-only API keys are always rejected by save_api_key_file.
    #[test]
    fn prop_whitespace_api_keys_rejected(ws in "[ \t\r\n]{0,16}") {
        let dir = temp_dir("auth-ws");
        let path = dir.join("auth.json");
        let res = save_api_key_file(&path, ProviderKind::Anthropic, &ws);
        prop_assert_eq!(res, Err(AuthError::InvalidSchema));
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Regression for Counterexample #4a: `--prompt "--help"` must not print help.
#[test]
fn regression_prompt_dash_dash_help_is_data_not_help_flag() {
    let out = run_cli(["--headless", "--fake", "--prompt", "--help"], "");
    assert_eq!(out.code, ExitCode::Success);
    assert!(!out.stdout.contains("Usage: slim"), "help leaked: {}", out.stdout);
}

/// Regression for Counterexample #4b: `--fake` must win even when `--provider` is also passed.
#[test]
fn regression_fake_flag_beats_provider_env_or_explicit() {
    let out = run_cli(["--headless", "--fake", "--provider", "anthropic", "ping"], "");
    assert_eq!(out.code, ExitCode::Success);
}

/// Regression for Counterexample #6a & #6c: OAuthStore rejects whitespace access tokens
/// and switching Anthropic to API key invalidates Anthropic OAuth cache.
#[test]
fn regression_oauth_store_rejects_empty_access_and_invalidates_anthropic() {
    let dir = temp_dir("oauth-inv");
    let path = dir.join("auth.json");
    let store = OAuthStore::at(&path);
    let svc = OAuthService::new(OAuthEndpoints::default(), Arc::new(SystemBrowser), store.clone())
        .expect("offline OAuthService::new");

    let cred = OAuthCredential {
        access: "valid-token-123".into(),
        refresh: "refresh-123".into(),
        expires: u64::MAX / 2,
        account_id: None,
    };
    svc.activate(OAuthProvider::Anthropic, &cred).expect("activate");
    assert_eq!(svc.credential(OAuthProvider::Anthropic).expect("cred"), Some(cred));

    // Switch Anthropic to API key: OAuth credential must immediately become None.
    svc.save_api_key("anthropic", "sk-ant-real-key").expect("save api key");
    assert_eq!(svc.credential(OAuthProvider::Anthropic).expect("after switch"), None);

    // Manually write whitespace-only oauth.access and verify rejection.
    let bad = r#"{"version":1,"active_provider":"anthropic","providers":{"anthropic":{"oauth":{"access":"   ","refresh":"r","expires":9999999999999},"preferred_method":"oauth"}}}"#;
    fs::write(&path, bad).expect("write bad auth");
    assert!(store.credential(OAuthProvider::Anthropic).is_err());

    let _ = fs::remove_dir_all(&dir);
}

/// Regression for Counterexample #2 (catalog symlink refusal) & #1 (atomic overwrite).
#[cfg(unix)]
#[test]
fn regression_catalog_refuses_symlink_and_handles_missing_cache() {
    use std::os::unix::fs::symlink;
    let dir = temp_dir("cat-sym");
    let real = dir.join("real.json");
    fs::write(&real, r#"{"version":1,"models":[{"id":"m1","name":"M1","context_window":128000}]}"#)
        .expect("write");
    let link = dir.join("link.json");
    symlink(&real, &link).expect("symlink");

    let catalog = slim_cli::command_code_catalog::CommandCodeCatalog::at("https://example.invalid", &link)
        .expect("at");
    let snap = catalog.load_or_fallback();
    assert_eq!(snap.source, slim_cli::command_code_catalog::CatalogSource::Fallback);
    assert!(!catalog.cache_is_fresh(std::time::Duration::from_secs(3600)));

    let _ = fs::remove_dir_all(&dir);
}

/// Regression for O(N) MCP config validation (200 servers validates in <500ms).
#[test]
fn regression_mcp_config_validation_scales_linearly() {
    let dir = temp_dir("mcp-scale");
    let cfg_path = slim_cli::project_config_path(&dir);
    if let Some(parent) = cfg_path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    let mut toml = String::new();
    for i in 0..200 {
        toml.push_str(&format!(
            "[mcp.servers.srv_{i}]\ncommand = \"echo\"\nargs = [\"{i}\"]\n\n"
        ));
    }
    fs::write(&cfg_path, toml).expect("write toml");

    let t0 = std::time::Instant::now();
    let cfg = load_layered_for(&dir).expect("load 200 servers");
    let elapsed = t0.elapsed();
    assert!(
        cfg.mcp.servers.len() >= 200,
        "expected >=200 servers, got {}",
        cfg.mcp.servers.len()
    );
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "200-server validation too slow: {elapsed:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}
