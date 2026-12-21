//! Single source of truth for provider keys, aliases, environment variables,
//! default endpoints/models, OAuth mappings, and auth-store policy.

use slim_core::provider::{
    provider_kind_name, ProviderKind, ANTIGRAVITY_DEFAULT_BASE_URL, ANTIGRAVITY_DEFAULT_MODEL,
    CLINEPASS_BASE_URL, CLINEPASS_DEFAULT_MODEL, CODEX_BACKEND_ENDPOINT, COMMANDCODE_BASE_URL,
    COMMANDCODE_DEFAULT_MODEL, DEVIN_DEFAULT_BASE_URL, DEVIN_DEFAULT_MODEL,
    GEMINI_WEB2API_BASE_URL, GEMINI_WEB2API_DEFAULT_MODEL,
    OPENCODE_GO_BASE_URL, OPENCODE_GO_DEFAULT_MODEL, OPENCODE_ZEN_BASE_URL,
    OPENCODE_ZEN_DEFAULT_MODEL, OPEN_DESIGN_BASE_URL,
    OPEN_DESIGN_DEFAULT_MODEL, QODER_DEFAULT_BASE_URL, QODER_DEFAULT_MODEL,
    VERTEX_DEFAULT_BASE_URL, VERTEX_DEFAULT_MODEL, XAI_BASE_URL, XAI_DEFAULT_MODEL,
};

use crate::oauth::OAuthProvider;

pub(crate) const OPENAI_COMPATIBLE_DEFAULT_ENDPOINT: &str =
    "https://api.openai.com/v1/chat/completions";
pub(crate) const OPENAI_COMPATIBLE_DEFAULT_MODEL: &str = "gpt-4o-mini";
pub(crate) const ANTHROPIC_DEFAULT_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
pub(crate) const ANTHROPIC_DEFAULT_MODEL: &str = "claude-sonnet-4-6";
pub(crate) const CODEX_DEFAULT_MODEL: &str = "gpt-5.4";

#[derive(Clone, Copy, Debug)]
pub(crate) struct ProviderDescriptor {
    pub kind: ProviderKind,
    pub key: &'static str,
    pub aliases: &'static [&'static str],
    pub auth_file_aliases: &'static [&'static str],
    pub env_vars: &'static [&'static str],
    pub default_endpoint: &'static str,
    pub default_model: &'static str,
    pub oauth_provider: Option<OAuthProvider>,
    pub api_key_store_supported: bool,
}

pub(crate) const PROVIDERS: &[ProviderDescriptor] = &[
    ProviderDescriptor {
        kind: ProviderKind::OpenAiCompatible,
        key: "openai-compatible",
        aliases: &["openai", "openai_compatible"],
        auth_file_aliases: &["openai_compatible", "openai"],
        env_vars: &["OPENAI_API_KEY"],
        default_endpoint: OPENAI_COMPATIBLE_DEFAULT_ENDPOINT,
        default_model: OPENAI_COMPATIBLE_DEFAULT_MODEL,
        oauth_provider: None,
        api_key_store_supported: false,
    },
    ProviderDescriptor {
        kind: ProviderKind::OpenAiCodex,
        key: "openai-codex",
        aliases: &["codex"],
        auth_file_aliases: &[],
        env_vars: &["CODEX_ACCESS_TOKEN"],
        default_endpoint: CODEX_BACKEND_ENDPOINT,
        default_model: CODEX_DEFAULT_MODEL,
        oauth_provider: Some(OAuthProvider::OpenAiCodex),
        api_key_store_supported: false,
    },
    ProviderDescriptor {
        kind: ProviderKind::Anthropic,
        key: "anthropic",
        aliases: &["claude"],
        auth_file_aliases: &[],
        env_vars: &["ANTHROPIC_API_KEY"],
        default_endpoint: ANTHROPIC_DEFAULT_ENDPOINT,
        default_model: ANTHROPIC_DEFAULT_MODEL,
        oauth_provider: Some(OAuthProvider::Anthropic),
        api_key_store_supported: true,
    },
    ProviderDescriptor {
        kind: ProviderKind::OpenCodeGo,
        key: "opencode-go",
        aliases: &["opencode_go", "go"],
        auth_file_aliases: &["opencode_go"],
        env_vars: &["OPENCODE_API_KEY"],
        default_endpoint: OPENCODE_GO_BASE_URL,
        default_model: OPENCODE_GO_DEFAULT_MODEL,
        oauth_provider: None,
        api_key_store_supported: true,
    },
    ProviderDescriptor {
        kind: ProviderKind::OpenCodeZen,
        key: "opencode-zen",
        aliases: &["opencode_zen", "zen"],
        auth_file_aliases: &["opencode_zen"],
        // The Zen account key is the same OPENCODE_API_KEY issued for Go.
        env_vars: &["OPENCODE_API_KEY"],
        default_endpoint: OPENCODE_ZEN_BASE_URL,
        default_model: OPENCODE_ZEN_DEFAULT_MODEL,
        oauth_provider: None,
        api_key_store_supported: true,
    },
    ProviderDescriptor {
        kind: ProviderKind::ClinePass,
        key: "cline-pass",
        aliases: &["clinepass", "cline_pass", "cp"],
        auth_file_aliases: &["clinepass"],
        env_vars: &["CLINEPASS_API_KEY"],
        default_endpoint: CLINEPASS_BASE_URL,
        default_model: CLINEPASS_DEFAULT_MODEL,
        oauth_provider: None,
        api_key_store_supported: true,
    },
    ProviderDescriptor {
        kind: ProviderKind::CommandCode,
        key: "command-code",
        aliases: &["commandcode", "command_code", "cmd"],
        auth_file_aliases: &["commandcode", "command_code"],
        env_vars: &["COMMANDCODE_API_KEY", "CMD_API_KEY"],
        default_endpoint: COMMANDCODE_BASE_URL,
        default_model: COMMANDCODE_DEFAULT_MODEL,
        oauth_provider: None,
        api_key_store_supported: true,
    },
    ProviderDescriptor {
        kind: ProviderKind::Xai,
        key: "xai",
        aliases: &["grok"],
        auth_file_aliases: &[],
        env_vars: &["XAI_API_KEY"],
        default_endpoint: XAI_BASE_URL,
        default_model: XAI_DEFAULT_MODEL,
        oauth_provider: Some(OAuthProvider::Xai),
        api_key_store_supported: true,
    },
    ProviderDescriptor {
        kind: ProviderKind::OpenDesign,
        key: "open-design",
        aliases: &["opendesign", "open_design", "od"],
        auth_file_aliases: &["opendesign", "open_design"],
        env_vars: &["OPEN_DESIGN_API_KEY"],
        default_endpoint: OPEN_DESIGN_BASE_URL,
        default_model: OPEN_DESIGN_DEFAULT_MODEL,
        oauth_provider: None,
        api_key_store_supported: true,
    },
    ProviderDescriptor {
        kind: ProviderKind::Devin,
        key: "devin",
        aliases: &["devin-agent", "swe"],
        auth_file_aliases: &[],
        env_vars: &["DEVIN_API_KEY"],
        default_endpoint: DEVIN_DEFAULT_BASE_URL,
        default_model: DEVIN_DEFAULT_MODEL,
        oauth_provider: None,
        api_key_store_supported: true,
    },
    ProviderDescriptor {
        kind: ProviderKind::AntigravityCli,
        key: "antigravity-cli",
        aliases: &["antigravity", "antigravity_cli", "agy"],
        auth_file_aliases: &["antigravity"],
        env_vars: &["ANTIGRAVITY_CLI_TOKEN"],
        default_endpoint: ANTIGRAVITY_DEFAULT_BASE_URL,
        default_model: ANTIGRAVITY_DEFAULT_MODEL,
        oauth_provider: Some(OAuthProvider::AntigravityCli),
        api_key_store_supported: false,
    },
    ProviderDescriptor {
        kind: ProviderKind::QoderCli,
        key: "qoder-cli",
        aliases: &["qoder", "qoder_cli"],
        auth_file_aliases: &["qoder", "qoder_cli"],
        env_vars: &["QODER_PERSONAL_ACCESS_TOKEN"],
        default_endpoint: QODER_DEFAULT_BASE_URL,
        default_model: QODER_DEFAULT_MODEL,
        oauth_provider: None,
        api_key_store_supported: true,
    },
    ProviderDescriptor {
        kind: ProviderKind::GeminiWeb2Api,
        key: "gemini-web2api",
        aliases: &["geminiweb2api", "gemini_web2api", "web2api", "gemini-web"],
        auth_file_aliases: &["geminiweb2api", "gemini_web2api", "gemini-web2api"],
        env_vars: &["GEMINI_WEB2API_KEY"],
        default_endpoint: GEMINI_WEB2API_BASE_URL,
        default_model: GEMINI_WEB2API_DEFAULT_MODEL,
        oauth_provider: None,
        api_key_store_supported: true,
    },
    ProviderDescriptor {
        kind: ProviderKind::GoogleVertex,
        key: "google-vertex",
        aliases: &["vertex", "vertex-ai", "google_vertex"],
        auth_file_aliases: &["vertex", "vertex-ai"],
        env_vars: &["GOOGLE_CLOUD_API_KEY", "VERTEX_API_KEY"],
        default_endpoint: VERTEX_DEFAULT_BASE_URL,
        default_model: VERTEX_DEFAULT_MODEL,
        oauth_provider: None,
        api_key_store_supported: true,
    },
];

pub(crate) fn descriptor(kind: ProviderKind) -> &'static ProviderDescriptor {
    PROVIDERS
        .iter()
        .find(|d| d.kind == kind)
        .expect("every ProviderKind has a registry descriptor")
}

pub(crate) fn find_by_alias(raw: &str) -> Option<&'static ProviderDescriptor> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    PROVIDERS
        .iter()
        .find(|d| d.key == normalized || d.aliases.contains(&normalized.as_str()))
}

pub(crate) fn find_by_oauth(provider: OAuthProvider) -> &'static ProviderDescriptor {
    PROVIDERS
        .iter()
        .find(|d| d.oauth_provider == Some(provider))
        .expect("every OAuthProvider has a registry descriptor")
}

pub(crate) fn auth_file_aliases(canonical: &str) -> &'static [&'static str] {
    PROVIDERS
        .iter()
        .find(|d| d.key == canonical)
        .map_or(&[], |d| d.auth_file_aliases)
}

pub(crate) fn canonical_key_for_kind(kind: ProviderKind) -> &'static str {
    let desc = descriptor(kind);
    debug_assert_eq!(desc.key, provider_kind_name(kind));
    desc.key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_covers_all_provider_keys_and_aliases_consistently() {
        for desc in PROVIDERS {
            assert_eq!(desc.key, provider_kind_name(desc.kind));
            assert_eq!(crate::config::parse_provider_key(desc.key), Some(desc.kind));
            for alias in desc.aliases {
                assert_eq!(crate::config::parse_provider_key(alias), Some(desc.kind));
                assert_eq!(find_by_alias(alias).map(|d| d.kind), Some(desc.kind));
            }
            for alias in desc.auth_file_aliases {
                assert_eq!(find_by_alias(alias).map(|d| d.kind), Some(desc.kind));
            }
            if let Some(oauth) = desc.oauth_provider {
                assert_eq!(find_by_oauth(oauth).kind, desc.kind);
                assert_eq!(crate::oauth::store::parse_provider(desc.key), Some(oauth));
                for alias in desc.aliases {
                    assert_eq!(crate::oauth::store::parse_provider(alias), Some(oauth));
                }
            }
            assert_eq!(
                crate::oauth::store::validate_api_key_provider(desc.key).is_ok(),
                desc.api_key_store_supported,
                "api_key_store_supported mismatch for {}",
                desc.key
            );
            for alias in desc.aliases {
                assert_eq!(
                    crate::oauth::store::validate_api_key_provider(alias).is_ok(),
                    desc.api_key_store_supported,
                    "api_key_store_supported alias mismatch for {alias}"
                );
            }
        }
    }
}
