use std::time::Duration;

use slim_core::provider::{
    HttpProviderClient, ProviderAdapter, ProviderError, ProviderEvent, ProviderKind,
    ProviderTimeouts, ThinkingDisplay, DEFAULT_MAX_OUTPUT_TOKENS,
};
use slim_core::runtime::CancellationToken;
use slim_core::ProviderMessage;

use crate::auth::{resolve_provider_credential_scoped, ProviderCredential};
use crate::bound_adapter::{AdapterBuildSpec, BoundProviderAdapter};
use crate::headless::devin_entry;
use crate::oauth::{codex_account_id, OAuthProvider, OAuthService};
use crate::tui::shared_tui_runtime;

const DEFAULT_MICRO_SYSTEM_PROMPT: &str = "Answer concisely with only the requested output.";

#[derive(Clone, Debug)]
pub struct FastMicroRequest {
    pub provider: ProviderKind,
    pub endpoint: String,
    pub model: String,
    pub api_key: String,
    pub account_id: Option<String>,
    pub oauth: bool,
    pub system_prompt: Option<String>,
    pub prompt: String,
    pub max_output_tokens: u32,
    pub timeout: Duration,
}

#[derive(Clone, Debug)]
pub struct ResolvedFastAuth {
    pub api_key: String,
    pub account_id: Option<String>,
    pub oauth: bool,
}

/// Resolves and refreshes stored credentials asynchronously without calling
/// `block_on` so callers inside a Tokio runtime (like subagents) never panic.
pub async fn resolve_fast_provider_auth_async(
    provider: ProviderKind,
    ignore_generic_slim_api_key: bool,
) -> Result<ResolvedFastAuth, String> {
    let cred = match resolve_provider_credential_scoped(provider, ignore_generic_slim_api_key) {
        Ok(Some(c)) => c,
        Ok(None) if provider == ProviderKind::OpenCodeZen => ProviderCredential {
            access: slim_core::provider::OPENCODE_ZEN_PUBLIC_KEY.into(),
            account_id: None,
            oauth: false,
        },
        Ok(None) if provider == ProviderKind::QoderCli => {
            let logged_in =
                tokio::task::spawn_blocking(slim_core::provider::probe_qoder_cli_status_cached)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .is_some_and(|status| status.logged_in);
            if logged_in {
                ProviderCredential {
                    access: slim_core::provider::QODER_LOCAL_CLI_SENTINEL.into(),
                    account_id: None,
                    oauth: false,
                }
            } else {
                return Err("Qoder CLI não autenticado (execute `qodercli login` ou defina QODER_PERSONAL_ACCESS_TOKEN)".into());
            }
        }
        Ok(None) => return Err("nenhuma credencial encontrada para o provedor escolhido".into()),
        Err(e) => return Err(format!("não consegui ler o login do provedor: {e}")),
    };

    if !cred.oauth {
        let access = cred.access;
        let account_id = match provider {
            ProviderKind::OpenAiCodex => cred
                .account_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .or_else(|| codex_account_id(&access).ok()),
            _ => None,
        };
        return Ok(ResolvedFastAuth {
            api_key: access,
            account_id,
            oauth: false,
        });
    }

    let oauth_provider = match provider {
        ProviderKind::Anthropic => OAuthProvider::Anthropic,
        ProviderKind::OpenAiCodex => OAuthProvider::OpenAiCodex,
        ProviderKind::Xai => OAuthProvider::Xai,
        ProviderKind::AntigravityCli => OAuthProvider::AntigravityCli,
        _ => return Err("login OAuth não disponível para este provedor".into()),
    };

    let service = OAuthService::production().map_err(|e| e.to_string())?;
    let stored = service
        .credential(oauth_provider)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "login OAuth ausente no arquivo de credenciais".to_string())?;
    let fresh = service
        .fresh_credential(oauth_provider, stored)
        .await
        .map_err(|e| format!("não consegui renovar o login: {e}"))?;
    let access = if provider == ProviderKind::AntigravityCli {
        serde_json::to_string(&slim_core::provider::AgyCredential {
            access: fresh.credential.access,
            refresh: fresh.credential.refresh,
            expires_ms: fresh.credential.expires,
            email: fresh.credential.account_id.clone(),
            account_id: fresh.credential.account_id.clone(),
        })
        .unwrap_or_default()
    } else {
        fresh.credential.access
    };
    let account_id = match provider {
        ProviderKind::OpenAiCodex => fresh
            .credential
            .account_id
            .filter(|id| !id.is_empty())
            .or_else(|| codex_account_id(&access).ok()),
        _ => None,
    };
    Ok(ResolvedFastAuth {
        api_key: access,
        account_id,
        oauth: true,
    })
}

/// Resolves and refreshes stored credentials on the shared async runtime so
/// ephemeral micro-calls never construct a throwaway Tokio runtime.
pub fn resolve_fast_provider_auth(provider: ProviderKind) -> Result<ResolvedFastAuth, String> {
    let runtime = shared_tui_runtime()?;
    runtime.block_on(resolve_fast_provider_auth_async(provider, false))
}

async fn execute_adapter<A: ProviderAdapter>(
    adapter: A,
    prompt: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<String, ProviderError> {
    let timeouts = if timeout.is_zero() {
        ProviderTimeouts::production(Duration::from_secs(30))
    } else {
        ProviderTimeouts::production(timeout)
    };
    let client = HttpProviderClient::with_shared_transport(adapter, timeouts)?;
    for attempt in 0..2 {
        let prepared = client.prepare_ephemeral_messages(&[ProviderMessage::user(prompt)])?;
        let mut out = String::new();
        match client
            .stream_prepared_cancellable(prepared, cancel.cancelled(), |event| {
                if let ProviderEvent::TextDelta(delta) = event {
                    out.push_str(&delta);
                }
            })
            .await
        {
            Ok(_) => return Ok(out),
            Err(ProviderError::TransientRemote { .. }) if attempt == 0 && !cancel.is_cancelled() => {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("loop returns on attempt 1")
}

fn pick_lowest_micro_effort<S: AsRef<str>>(levels: &[S]) -> Option<&'static str> {
    ["none", "minimal", "low"]
        .into_iter()
        .find(|&candidate| levels.iter().any(|level| level.as_ref() == candidate))
}

/// Picks the lowest supported reasoning effort (turning reasoning off where
/// supported) for a single-turn micro-completion without ever producing an
/// `InvalidResponse` from any provider adapter's validation checks.
pub(crate) fn fast_micro_reasoning_effort(
    provider: ProviderKind,
    model: &str,
) -> Option<&'static str> {
    match provider {
        ProviderKind::OpenAiCompatible => {
            if let Some(codex) = slim_core::provider::codex_model(model) {
                return pick_lowest_micro_effort(codex.reasoning_levels);
            }
            let slug = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
            if slug.starts_with("deepseek-")
                || slug.starts_with("kimi-k2")
                || slug.starts_with("glm-")
            {
                Some("none")
            } else if slug.starts_with("gpt-5") || slug.starts_with("o1") || slug.starts_with("o3") || slug.starts_with("o4") {
                Some("low")
            } else {
                None
            }
        }
        ProviderKind::OpenAiCodex => match slim_core::provider::codex_model(model) {
            Some(spec) => pick_lowest_micro_effort(spec.reasoning_levels),
            None => Some("low"),
        },
        ProviderKind::Anthropic => {
            let slug = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
            // Opus/Sonnet 4.6+ default adaptive thinking on unless lowered.
            if (slug.starts_with("claude-opus-4-6")
                || slug.starts_with("claude-opus-4-7")
                || slug.starts_with("claude-opus-4-8")
                || slug.starts_with("claude-opus-5")
                || slug.starts_with("claude-sonnet-4-6")
                || slug.starts_with("claude-sonnet-5"))
                && !slug.contains("haiku")
            {
                Some("low")
            } else {
                None
            }
        }
        ProviderKind::OpenCodeGo => slim_core::provider::resolve_open_code_model(model)
            .and_then(|spec| pick_lowest_micro_effort(&spec.reasoning_levels)),
        ProviderKind::OpenCodeZen => slim_core::provider::zen_model(model)
            .and_then(|spec| pick_lowest_micro_effort(spec.reasoning_levels)),
        ProviderKind::Xai
        | ProviderKind::ClinePass
        | ProviderKind::CommandCode
        | ProviderKind::OpenDesign => {
            let levels = slim_core::provider::gateway_reasoning_levels(provider, model);
            pick_lowest_micro_effort(levels)
        }
        ProviderKind::Devin => devin_entry(model).and_then(|entry| {
            let routes: Vec<&str> = entry.effort_routes.iter().map(|(r, _)| r.as_str()).collect();
            pick_lowest_micro_effort(&routes)
        }),
        ProviderKind::AntigravityCli => Some("low"),
        ProviderKind::QoderCli => Some("low"),
    }
}

/// Runs a zero-overhead single-turn completion directly against the provider
/// adapter: no LSP, no MCP servers, no repo_map, no tool schemas, no cache writes.
pub fn run_fast_micro_completion(
    req: FastMicroRequest,
    cancel: CancellationToken,
) -> Result<String, ProviderError> {
    if cancel.is_cancelled() {
        return Err(ProviderError::Cancelled);
    }
    let runtime = shared_tui_runtime().map_err(|message| ProviderError::InvalidResponse {
        message: format!("shared runtime unavailable: {message}"),
    })?;
    let max_output_tokens = if req.max_output_tokens == 0 {
        DEFAULT_MAX_OUTPUT_TOKENS
    } else {
        req.max_output_tokens
    };
    let system_prompt = req
        .system_prompt
        .unwrap_or_else(|| DEFAULT_MICRO_SYSTEM_PROMPT.to_owned());

    runtime.block_on(async move {
        let model = crate::canonical_provider_model(req.provider, &req.model);
        let endpoint = req.endpoint;
        let api_key = req.api_key;
        let prompt = req.prompt;
        let timeout = req.timeout;
        let effort = fast_micro_reasoning_effort(req.provider, &model).map(str::to_owned);
        let adapter = BoundProviderAdapter::build(AdapterBuildSpec {
            kind: req.provider,
            endpoint,
            model,
            api_key,
            account_id: req.account_id,
            oauth: req.oauth,
            max_output_tokens,
            effort,
            system_prompt: Some(system_prompt),
            thinking_display: Some(ThinkingDisplay::Omitted),
            codex_fast: false,
            anthropic_fast: false,
            ephemeral: true,
            cwd: None,
            provider_session_id: None,
        })?;
        execute_adapter(adapter, &prompt, timeout, cancel).await
    })
}

