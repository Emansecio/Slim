use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};

use slim_cli::{run_cli, ExitCode};

static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Every test here either mutates or reads (in-process or through a spawned
/// child) the credential environment, so all of them serialize on this lock.
/// A failed assertion must not poison it for the remaining tests.
fn env_lock() -> MutexGuard<'static, ()> {
    ENV_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[test]
fn headless_without_provider_is_auth_not_silent_success() {
    let _lock = env_lock();
    let prev_auth = std::env::var_os("SLIM_AUTH_FILE");
    let prev_provider = std::env::var_os("SLIM_PROVIDER");
    std::env::set_var("SLIM_AUTH_FILE", "/nonexistent/slim-test-auth.json");
    std::env::remove_var("SLIM_PROVIDER");
    let output = run_cli(["--headless", "--prompt", "Reply exactly READY."], "");
    match prev_auth {
        Some(value) => std::env::set_var("SLIM_AUTH_FILE", value),
        None => std::env::remove_var("SLIM_AUTH_FILE"),
    }
    match prev_provider {
        Some(value) => std::env::set_var("SLIM_PROVIDER", value),
        None => std::env::remove_var("SLIM_PROVIDER"),
    }
    assert_eq!(output.code, ExitCode::Auth);
    assert!(
        output.stderr.contains("--fake") || output.stderr.contains("provider"),
        "must name how to connect or opt into fake: {}",
        output.stderr
    );
    assert_ne!(output.stdout, "success\n");
}

#[test]
fn recover_error_with_jsonl_emits_jsonl_and_prompt_value_is_not_jsonl_flag() {
    let _lock = env_lock();
    let out = run_cli(
        [
            "--headless",
            "--jsonl",
            "--recover",
            "/nonexistent/session.jsonl",
            "--prompt",
            "extra",
        ],
        "",
    );
    assert_eq!(out.code, ExitCode::InputRequired);
    assert!(
        out.stdout.contains("\"kind\":\"error\""),
        "expected jsonl error payload: stdout={:?} stderr={:?}",
        out.stdout,
        out.stderr
    );

    let prompt_flag_value = run_cli(["--headless", "--fake", "--prompt", "--jsonl"], "");
    assert_eq!(prompt_flag_value.code, ExitCode::Success);
    assert_eq!(prompt_flag_value.stdout, "success\n");
}








#[test]
fn binary_defaults_to_tui_and_headless_requires_its_flag() {
    let _lock = env_lock();
    let tui = Command::new(env!("CARGO_BIN_EXE_slim"))
        .args(["--provider", "unsupported"])
        .output()
        .expect("default tui");
    assert_eq!(tui.status.code(), Some(ExitCode::Provider.as_i32()));
    assert!(String::from_utf8_lossy(&tui.stderr).contains("tui error: unsupported provider"));

    let headless = Command::new(env!("CARGO_BIN_EXE_slim"))
        .args(["--headless", "--fake", "--prompt", "hello"])
        .output()
        .expect("headless");
    assert!(headless.status.success());
    assert_eq!(String::from_utf8_lossy(&headless.stdout), "success\n");

    for removed in ["--plan", "--read-only", "--code"] {
        let out = run_cli(["--headless", "--fake", removed, "hello"], "");
        assert_ne!(out.code, ExitCode::Success, "{removed} should be rejected");
    }
}



#[test]
fn help_version_and_unknown_flags_are_stable() {
    let _lock = env_lock();
    assert_eq!(
        run_cli(["--help"], "").stdout,
        "Slim coding agent\n\nUsage:\n  Slim [TUI OPTIONS]\n  Slim --headless [OPTIONS] [PROMPT...]\n  Slim mcp COMMAND [ARGS...]    Manage MCP servers (Slim mcp --help)\n\nModes:\n  --tui              Open the fullscreen TUI (default)\n  --headless         Run one prompt without the TUI\n  --fake             Use the deterministic offline provider\n\nProvider:\n  --provider NAME    Provider route\n  --model MODEL      Model identifier (Codex: astra, sol, terra, luna)\n  --effort LEVEL     Reasoning effort\n  --thinking-display MODE  Thinking text: summarized or omitted\n  --fast             Enable Codex Fast (higher usage)\n  --normal           Use normal Codex speed\n  --anthropic-fast   Enable Anthropic fast mode (higher usage)\n  --adaptive-reasoning  Lower reasoning effort after clean verification\n  --endpoint URL     Override the provider endpoint\n\nInput and sessions:\n  --prompt TEXT      Prompt text; positional text or stdin also works\n  --image PATH       Attach a local image (repeatable)\n  --session PATH     Persist the run to a session file\n  --resume PATH      Continue an existing session\n  --recover PATH     Repair a durable session without running a prompt\n  --abandon-pending  With --recover: abandon unfinished work; effects stay unverified\n  --experiment-id ID Label durable run telemetry for a benchmark experiment\n  --task-id ID       Label durable run telemetry for a benchmark task\n\nOutput:\n  --verbose          Include detailed human-readable events\n  --jsonl            Emit machine-readable JSON Lines\n\nOther:\n  --trust-project    Trust this project's slim.toml (MCP servers, endpoint overrides) for this run\n  --mcp-config <file>\n                     Add the [mcp.servers] of this TOML file for this run (trusted, never saved)\n  -h, --help         Show this help\n  -V, --version      Show the version\n\nExamples:\n  Slim\n  Slim --headless --fake \"Summarize this repository\"\n  Slim --headless --provider anthropic --model MODEL --prompt \"Review src\"\n"
    );
    assert_eq!(run_cli(["--version"], "").stdout, "slim 0.1.0\n");
}

