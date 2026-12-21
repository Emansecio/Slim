pub mod antigravity_catalog;
mod auth;
mod bound_adapter;
pub(crate) mod catalog;
mod cli;
pub mod codex_catalog;
pub mod command_code_catalog;
mod config;
pub mod devin_catalog;
mod exit_codes;
pub mod fast_client;
mod headless;
mod mcp;
mod mcp_cli;
pub mod mcp_desktop;
mod opencode_catalog;
pub mod oauth;
pub mod open_design_catalog;
pub mod opencode_go_catalog;
pub mod opencode_zen_catalog;
mod provider_registry;
pub mod qoder_catalog;
mod subagent_client;
mod tui;

pub use auth::{
    delete_api_key, delete_api_key_file, load_auth_credential, load_auth_file, load_auth_snapshot,
    load_auth_snapshot_at, redact, resolve_api_key, resolve_provider_credential, save_api_key,
    save_api_key_file, AuthError, AuthSnapshot, ProviderCredential,
};
pub use cli::{classify_cli_invocation, run_cli, CliInvocation, CliOutput};
pub use config::{
    canonical_provider_key, global_config_fingerprint_without_subagents, global_config_path,
    load_layered_for, parse_provider_key, project_config_path, save_global_subagent_config,
    save_global_subagent_config_to, Config, LayeredConfig, SubagentDefaultConfig,
};
pub use exit_codes::ExitCode;
pub use fast_client::{
    resolve_fast_provider_auth, run_fast_micro_completion, FastMicroRequest, ResolvedFastAuth,
};
pub use headless::{
    build_in_process_mcp_server, load_local_images, render_jsonl, render_provider_jsonl,
    render_provider_text, render_provider_verbose_text, render_text, run_fake_headless,
    run_provider_headless_with_options, run_provider_headless_with_resume_and_options,
    run_provider_headless_with_session_and_options, shutdown_handles_blocking,
    HeadlessRequest,
    HeadlessResult, InProcessMcpServer, InProcessMcpToolHandler, InProcessMcpToolSpec,
    McpHandle, OutputFormat, ProviderHeadlessResult, ProviderRequest, ProviderRunOptions, ToolJobOutputFact,
    ToolProcessFact, UsageCostSummary, MAX_IMAGE_BYTES,
};
pub use mcp_cli::run_mcp_cli;
pub use tui::{
    build_project_mcp_handle, prewarm_provider,
    prewarm_provider_endpoint, prewarm_provider_with_flags, prewarm_provider_with_mode,
    reconcile_project_mcp_handle,
    run_provider_tui_turn, run_tui,
    shared_runtime, spawn_embedded_runtime, spawn_embedded_runtime_deferred,
    spawn_embedded_runtime_deferred_with_extras, spawn_tui_runtime, spawn_tui_runtime_with_resume,
    EmbeddedRuntimeExtras, TuiError, TuiRuntimeHandle,
};

pub fn is_workspace_trusted(workspace: &std::path::Path) -> bool {
    crate::mcp::trust::TrustStore::default_store()
        .ok()
        .and_then(|store| store.decision(workspace).ok().flatten())
        == Some(crate::mcp::trust::TrustDecision::Trusted)
}

pub(crate) fn canonical_provider_model(
    kind: slim_core::provider::ProviderKind,
    model: &str,
) -> String {
    if kind == slim_core::provider::ProviderKind::OpenAiCodex {
        if let Some(model) = slim_core::provider::codex_model(model) {
            return model.id.into();
        }
    }
    model.into()
}

/// G248: model strings are provider-specific — a globally configured model
/// (slim.toml, `SLIM_MODEL`, `--model`) belongs to the provider it was chosen
/// for. Returns `true` when `model` validates against `kind`; OpenAI-compatible
/// and Anthropic accept free-form ids, so they always pass.
pub(crate) fn provider_compatible_model(
    kind: slim_core::provider::ProviderKind,
    model: &str,
) -> bool {
    use slim_core::provider::{codex_model, zen_model, ProviderKind};
    match kind {
        // The bundled Codex list plus the account's fetched catalog: a model
        // newer than this release must not be rejected as foreign.
        ProviderKind::OpenAiCodex => {
            codex_model(model).is_some() || crate::codex_catalog::known_codex_model(model)
        }
        ProviderKind::OpenCodeGo => crate::opencode_go_catalog::known_model(model),
        ProviderKind::OpenCodeZen => zen_model(model).is_some(),
        ProviderKind::ClinePass => slim_core::provider::is_clinepass_model_id(model),
        ProviderKind::CommandCode => slim_core::provider::is_command_code_model_id(model),
        ProviderKind::Xai => slim_core::provider::is_xai_model_id(model),
        ProviderKind::OpenDesign => slim_core::provider::is_open_design_model_id(model),
        ProviderKind::Devin => slim_core::provider::is_devin_model_id(model),
        ProviderKind::AntigravityCli => slim_core::provider::is_antigravity_model_id(model),
        ProviderKind::QoderCli => slim_core::provider::is_qoder_model_id(model),
        ProviderKind::GoogleVertex => slim_core::provider::is_vertex_model_id(model),
        ProviderKind::GeminiWeb2Api => slim_core::provider::is_gemini_web2api_model_id(model),
        ProviderKind::Anthropic | ProviderKind::OpenAiCompatible => true,
    }
}

