use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use slim_core::provider::{HttpProviderClient, ProviderKind, ProviderTimeouts};
use slim_core::runtime::{
    prepare_subagent_worktree, run_subagent_with_client, SubagentClientFactory,
    SubagentClientRunOutcome, SubagentRunArgs, SubagentRuntimeContext,
};

use crate::bound_adapter::{AdapterBuildSpec, BoundProviderAdapter};
use crate::cli::{default_provider_endpoint, default_provider_model};
use crate::codex_catalog::{should_fetch_live_codex_catalog, CodexCatalog};
use crate::config::{canonical_provider_key, parse_provider_key, SubagentDefaultConfig};
use crate::fast_client::resolve_fast_provider_auth_async;
use crate::headless::{known_model_context_window, resolve_max_output_tokens};

pub(crate) struct CliSubagentClientFactory {
    config: Arc<RwLock<SubagentDefaultConfig>>,
    timeout: Duration,
    codex_fast: AtomicBool,
    anthropic_fast: AtomicBool,
}

impl CliSubagentClientFactory {
    pub(crate) fn new(
        config: SubagentDefaultConfig,
        timeout: Duration,
        codex_fast: bool,
        anthropic_fast: bool,
    ) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
            timeout,
            codex_fast: AtomicBool::new(codex_fast),
            anthropic_fast: AtomicBool::new(anthropic_fast),
        }
    }

    pub(crate) fn update(&self, config: SubagentDefaultConfig) {
        let mut guard = self
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = config;
    }

    pub(crate) fn set_codex_fast(&self, fast: bool) {
        self.codex_fast.store(fast, Ordering::Relaxed);
    }

    pub(crate) fn set_anthropic_fast(&self, fast: bool) {
        self.anthropic_fast.store(fast, Ordering::Relaxed);
    }

    fn snapshot(&self) -> SubagentDefaultConfig {
        self.config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

fn subagent_context_window(
    kind: ProviderKind,
    endpoint: &str,
    model: &str,
    account_id: Option<&str>,
) -> Option<u64> {
    match kind {
        ProviderKind::OpenCodeGo => {
            crate::opencode_go_catalog::resolve_model(model).and_then(|m| m.context_window)
        }
        ProviderKind::OpenCodeZen => {
            slim_core::provider::zen_model(model).and_then(|m| m.context_window)
        }
        ProviderKind::OpenAiCodex => {
            let live = if should_fetch_live_codex_catalog(endpoint) {
                account_id.and_then(|id| {
                    CodexCatalog::production()
                        .ok()?
                        .load_cached(endpoint, id)
                        .ok()
                        .flatten()
                        .map(|snapshot| snapshot.entries)
                })
            } else {
                None
            };
            known_model_context_window(kind, model, live.as_deref())
        }
        _ => known_model_context_window(kind, model, None),
    }
}

impl SubagentClientFactory for CliSubagentClientFactory {
    fn try_run(
        &self,
        mut ctx: SubagentRuntimeContext,
        mut args: SubagentRunArgs,
    ) -> Pin<Box<dyn Future<Output = SubagentClientRunOutcome> + Send + 'static>> {
        let cfg = self.snapshot();
        let timeout = self.timeout;
        let codex_fast = self.codex_fast.load(Ordering::Relaxed);
        let anthropic_fast = self.anthropic_fast.load(Ordering::Relaxed);

        Box::pin(async move {
            let (kind, model) = match resolve_subagent_target(&cfg) {
                Ok(Some(target)) => target,
                Ok(None) => return SubagentClientRunOutcome::Disabled(args),
                Err(reason) => {
                    return SubagentClientRunOutcome::FallbackToParent { reason, args };
                }
            };

            let ignore_generic_slim_api_key = kind != ctx.parent_provider_kind();
            let auth = match resolve_fast_provider_auth_async(kind, ignore_generic_slim_api_key).await
            {
                Ok(auth) => auth,
                Err(reason) => {
                    return SubagentClientRunOutcome::FallbackToParent { reason, args };
                }
            };

            let endpoint = default_provider_endpoint(kind).to_owned();
            let max_output_tokens = match resolve_max_output_tokens(None, kind, &model) {
                Ok(tokens) => tokens,
                Err(err) => {
                    return SubagentClientRunOutcome::FallbackToParent {
                        reason: format_provider_error(&err),
                        args,
                    };
                }
            };
            if let Some(window) =
                subagent_context_window(kind, &endpoint, &model, auth.account_id.as_deref())
            {
                ctx.set_context_window_tokens(window);
            }

            let timeouts = ProviderTimeouts::production(timeout);
            let cwd = if kind == ProviderKind::AntigravityCli {
                match prepare_subagent_worktree(&ctx, &mut args).await {
                    Ok(cwd) => Some(cwd),
                    Err(err) => return SubagentClientRunOutcome::Done(Err(err)),
                }
            } else {
                None
            };
            let adapter = match BoundProviderAdapter::build(AdapterBuildSpec {
                kind,
                endpoint,
                model,
                api_key: auth.api_key,
                account_id: auth.account_id,
                oauth: auth.oauth,
                max_output_tokens,
                effort: None,
                system_prompt: None,
                thinking_display: None,
                codex_fast,
                anthropic_fast,
                ephemeral: false,
                cwd,
                provider_session_id: None,
            }) {
                Ok(adapter) => adapter,
                Err(err) => {
                    return SubagentClientRunOutcome::FallbackToParent {
                        reason: format_provider_error(&err),
                        args,
                    };
                }
            };
            let client = match HttpProviderClient::with_shared_transport(adapter, timeouts) {
                Ok(client) => client,
                Err(err) => {
                    return SubagentClientRunOutcome::FallbackToParent {
                        reason: format_provider_error(&err),
                        args,
                    };
                }
            };
            run_subagent_with_client(client, ctx, args, true).await
        })
    }
}

fn format_provider_error(err: &slim_core::ProviderError) -> String {
    use slim_core::ProviderError;
    match err {
        ProviderError::Transport { message, .. }
        | ProviderError::Remote { message }
        | ProviderError::TransientRemote { message }
        | ProviderError::Http { message, .. }
        | ProviderError::Api { message, .. }
        | ProviderError::InvalidResponse { message } => message.clone(),
        ProviderError::MalformedToolCall => "resposta malformada do provedor".to_owned(),
        ProviderError::Cancelled => "cancelado".to_owned(),
    }
}

fn resolve_subagent_target(
    cfg: &SubagentDefaultConfig,
) -> Result<Option<(ProviderKind, String)>, String> {
    if !cfg.enabled {
        return Ok(None);
    }
    let Some(raw_provider) = cfg
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    else {
        return Err("nenhum provedor selecionado".to_owned());
    };
    let Some(kind) = parse_provider_key(raw_provider) else {
        return Err(format!("provedor desconhecido '{raw_provider}'"));
    };
    let prov_key = canonical_provider_key(kind);
    let configured_model = cfg
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty());
    let model = if let Some(m) = configured_model {
        if m.to_ascii_lowercase().starts_with("fusion-")
            || !crate::provider_compatible_model(kind, m)
        {
            return Err(format!(
                "modelo '{m}' incompatível ou indisponível em {prov_key}"
            ));
        }
        crate::canonical_provider_model(kind, m)
    } else {
        crate::canonical_provider_model(kind, default_provider_model(kind))
    };
    Ok(Some((kind, model)))
}

