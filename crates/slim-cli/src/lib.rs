pub mod antigravity_catalog;
mod auth;
mod bound_adapter;
mod cli;
mod code_intel;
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
pub mod qoder_catalog;
mod subagent_client;
mod tui;

pub use auth::{
    delete_api_key, delete_api_key_file, load_auth_credential, load_auth_file, load_auth_snapshot,
    load_auth_snapshot_at, redact, resolve_api_key, resolve_provider_credential, save_api_key,
    save_api_key_file, AuthError, AuthSnapshot, ProviderCredential,
};
pub use cli::{run_cli, CliOutput};
pub use code_intel::install_code_intel;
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
    run_provider_headless, run_provider_headless_with_options, run_provider_headless_with_resume,
    run_provider_headless_with_resume_and_options, run_provider_headless_with_session,
    run_provider_headless_with_session_and_options, shutdown_handles_blocking,
    CodeIntelligenceHandle, HeadlessRequest,
    HeadlessResult, InProcessMcpServer, InProcessMcpToolHandler, InProcessMcpToolSpec,
    LspPoolHandle, McpHandle, OutputFormat, ProviderHeadlessResult, ProviderRequest, ProviderRunOptions, ToolJobOutputFact,
    ToolProcessFact, UsageCostSummary, MAX_IMAGE_BYTES,
};
pub use mcp_cli::run_mcp_cli;
pub use tui::{
    build_project_code_intelligence, build_project_code_intelligence_with_pool,
    build_project_mcp_handle, build_shared_lsp_pool, prewarm_provider,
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
        ProviderKind::Anthropic | ProviderKind::OpenAiCompatible => true,
    }
}

#[cfg(test)]
mod provider_model_tests {
    use slim_core::provider::ProviderKind;

    use super::provider_compatible_model;
    use crate::cli::default_provider_model;
    use slim_tui::api::ModelAlias;

    #[test]
    fn headless_codex_default_matches_tui_sol() {
        assert_eq!(
            default_provider_model(ProviderKind::OpenAiCodex),
            ModelAlias::Sol.id()
        );
    }

    #[test]
    fn codex_accepts_bundled_and_account_catalog_ids() {
        assert!(provider_compatible_model(ProviderKind::OpenAiCodex, "luna"));
        assert!(provider_compatible_model(
            ProviderKind::OpenAiCodex,
            "gpt-5.6-terra"
        ));
        // Retired subscription models are rejected instead of sent.
        assert!(!provider_compatible_model(
            ProviderKind::OpenAiCodex,
            "astra"
        ));
        assert!(!provider_compatible_model(
            ProviderKind::OpenAiCodex,
            "gpt-6.1-sol"
        ));
        assert_eq!(
            crate::canonical_provider_model(ProviderKind::OpenAiCodex, "SOL"),
            "gpt-5.6-sol"
        );
        assert!(!provider_compatible_model(
            ProviderKind::OpenAiCodex,
            "deepseek-v4-flash"
        ));
        assert!(!provider_compatible_model(
            ProviderKind::OpenAiCodex,
            "cline-pass/kimi-k3"
        ));
    }

    #[test]
    fn opencode_go_accepts_catalog_ids_only() {
        assert!(provider_compatible_model(
            ProviderKind::OpenCodeGo,
            "deepseek-v4-flash"
        ));
        assert!(provider_compatible_model(
            ProviderKind::OpenCodeGo,
            "deepseek-flash"
        ));
        assert!(provider_compatible_model(
            ProviderKind::OpenCodeGo,
            "deepseek-v4.1-flash"
        ));
        assert!(!provider_compatible_model(ProviderKind::OpenCodeGo, "luna"));
        assert!(!provider_compatible_model(
            ProviderKind::OpenCodeGo,
            "cline-pass/kimi-k3"
        ));
    }

    #[test]
    fn clinepass_accepts_catalog_ids_only() {
        assert!(provider_compatible_model(
            ProviderKind::ClinePass,
            "cline-pass/kimi-k3"
        ));
        assert!(!provider_compatible_model(ProviderKind::ClinePass, "luna"));
        assert!(!provider_compatible_model(
            ProviderKind::ClinePass,
            "deepseek-v4-flash"
        ));
        assert!(provider_compatible_model(
            ProviderKind::ClinePass,
            "cline-pass/future-open-model"
        ));
    }

    #[test]
    fn command_code_accepts_live_ids() {
        assert!(provider_compatible_model(
            ProviderKind::CommandCode,
            "deepseek/deepseek-v4-flash"
        ));
        assert!(provider_compatible_model(
            ProviderKind::CommandCode,
            "stealth/ox-alpha"
        ));
        assert!(!provider_compatible_model(
            ProviderKind::CommandCode,
            "bad id"
        ));
    }

    #[test]
    fn open_design_accepts_live_ids() {
        assert!(provider_compatible_model(
            ProviderKind::OpenDesign,
            "deepseek-v4.1-flash"
        ));
        assert!(provider_compatible_model(
            ProviderKind::OpenDesign,
            "vendor/future-model"
        ));
        assert!(!provider_compatible_model(
            ProviderKind::OpenDesign,
            "bad id"
        ));
    }

    #[test]
    fn free_form_providers_accept_anything() {
        assert!(provider_compatible_model(
            ProviderKind::Anthropic,
            "claude-anything"
        ));
        assert!(provider_compatible_model(
            ProviderKind::OpenAiCompatible,
            "anything/9.9"
        ));
    }
}
