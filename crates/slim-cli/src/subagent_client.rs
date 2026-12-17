use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use slim_core::provider::{
    AnthropicAdapter, ClinePassAdapter, CommandCodeAdapter, DevinAdapter, HttpProviderClient,
    OpenAiCodexAdapter, OpenAiCompatibleAdapter, OpenCodeGoAdapter, OpenCodeZenAdapter,
    OpenDesignAdapter, ProviderConfig, ProviderKind, ProviderTimeouts, XaiAdapter,
};
use slim_core::runtime::{
    prepare_subagent_worktree, run_subagent_with_client, SubagentClientFactory,
    SubagentClientRunOutcome, SubagentRunArgs, SubagentRuntimeContext,
};

use crate::cli::{default_provider_endpoint, default_provider_model};
use crate::codex_catalog::{should_fetch_live_codex_catalog, CodexCatalog};
use crate::config::{canonical_provider_key, parse_provider_key, SubagentDefaultConfig};
use crate::fast_client::resolve_fast_provider_auth_async;
use crate::headless::{
    command_code_zero_data_retention, devin_entry, known_model_context_window,
    resolve_max_output_tokens,
};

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
            use crate::bound_adapter::BoundProviderAdapter;

            let adapter_res: Result<BoundProviderAdapter, slim_core::ProviderError> = match kind {
                ProviderKind::OpenAiCompatible => {
                    let config = ProviderConfig::openai(endpoint, model, auth.api_key)
                        .with_max_output_tokens(max_output_tokens);
                    OpenAiCompatibleAdapter::new(config)
                        .map(|a| BoundProviderAdapter::OpenAiCompatible(Box::new(a)))
                }
                ProviderKind::OpenAiCodex => {
                    let Some(account_id) = auth.account_id.filter(|id| !id.is_empty()) else {
                        return SubagentClientRunOutcome::FallbackToParent {
                            reason: "conta OAuth do Codex sem account_id".to_owned(),
                            args,
                        };
                    };
                    let config =
                        ProviderConfig::openai_codex(endpoint, model, auth.api_key, account_id)
                            .with_max_output_tokens(max_output_tokens);
                    OpenAiCodexAdapter::new(config)
                        .map(|a| BoundProviderAdapter::OpenAiCodex(Box::new(a.with_fast_mode(codex_fast))))
                }
                ProviderKind::Anthropic => {
                    let config = if auth.oauth {
                        ProviderConfig::anthropic_oauth(endpoint, model, auth.api_key)
                    } else {
                        ProviderConfig::anthropic(endpoint, model, auth.api_key)
                    }
                    .with_max_output_tokens(max_output_tokens);
                    AnthropicAdapter::new(config)
                        .map(|a| BoundProviderAdapter::Anthropic(Box::new(a.with_fast_mode(anthropic_fast))))
                }
                ProviderKind::OpenCodeGo => {
                    OpenCodeGoAdapter::new(&endpoint, &model, &auth.api_key, None).map(|a| {
                        BoundProviderAdapter::OpenCodeGo(Box::new(
                            a.with_max_output_tokens(max_output_tokens),
                        ))
                    })
                }
                ProviderKind::OpenCodeZen => {
                    OpenCodeZenAdapter::new(&endpoint, &model, &auth.api_key, None).map(|a| {
                        BoundProviderAdapter::OpenCodeZen(Box::new(
                            a.with_max_output_tokens(max_output_tokens),
                        ))
                    })
                }
                ProviderKind::ClinePass => {
                    ClinePassAdapter::new(&endpoint, &model, &auth.api_key, None).map(|a| {
                        BoundProviderAdapter::ClinePass(Box::new(
                            a.with_max_output_tokens(max_output_tokens),
                        ))
                    })
                }
                ProviderKind::CommandCode => {
                    CommandCodeAdapter::new(&endpoint, &model, &auth.api_key, None).map(|a| {
                        BoundProviderAdapter::CommandCode(Box::new(
                            a.with_max_output_tokens(max_output_tokens)
                                .with_zero_data_retention(command_code_zero_data_retention()),
                        ))
                    })
                }
                ProviderKind::Xai => XaiAdapter::new(&endpoint, &model, &auth.api_key, None).map(
                    |a| {
                        BoundProviderAdapter::Xai(Box::new(
                            a.with_max_output_tokens(max_output_tokens),
                        ))
                    },
                ),
                ProviderKind::OpenDesign => {
                    OpenDesignAdapter::new(&endpoint, &model, &auth.api_key, None).map(|a| {
                        BoundProviderAdapter::OpenDesign(Box::new(
                            a.with_max_output_tokens(max_output_tokens),
                        ))
                    })
                }
                ProviderKind::Devin => DevinAdapter::new(&endpoint, &model, &auth.api_key, None)
                    .and_then(|a| {
                        let a = a.with_max_output_tokens(max_output_tokens);
                        if let Some(entry) = devin_entry(&model) {
                            a.with_catalog_entry(&entry)
                        } else {
                            Ok(a)
                        }
                    })
                    .map(|a| BoundProviderAdapter::Devin(Box::new(a))),
                ProviderKind::AntigravityCli => {
                    let child_cwd = match prepare_subagent_worktree(&ctx, &mut args).await {
                        Ok(cwd) => cwd,
                        Err(err) => return SubagentClientRunOutcome::Done(Err(err)),
                    };
                    let cred = match slim_core::provider::AntigravityCliAdapter::credential_from_api_key(
                        &auth.api_key,
                    ) {
                        Ok(cred) => cred,
                        Err(reason) => {
                            return SubagentClientRunOutcome::FallbackToParent { reason, args };
                        }
                    };
                    let config = ProviderConfig::openai(endpoint, model, "")
                        .with_max_output_tokens(max_output_tokens);
                    let adapter =
                        slim_core::provider::AntigravityCliAdapter::new(config, cred, child_cwd);
                    Ok(BoundProviderAdapter::AntigravityCli(Box::new(adapter)))
                }
                ProviderKind::QoderCli => {
                    let config = ProviderConfig::openai(endpoint, model, "")
                        .with_max_output_tokens(max_output_tokens);
                    let adapter =
                        slim_core::provider::QoderCliAdapter::new(config, Some(auth.api_key));
                    Ok(BoundProviderAdapter::QoderCli(Box::new(adapter)))
                }
            };
            let adapter = match adapter_res {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_subagent_target_and_live_factory_update_cover_disabled_fallback_and_valid() {
        let factory = CliSubagentClientFactory::new(
            SubagentDefaultConfig::default(),
            Duration::from_secs(30),
            false,
            false,
        );
        assert_eq!(resolve_subagent_target(&factory.snapshot()), Ok(None));

        factory.update(SubagentDefaultConfig {
            enabled: true,
            provider: None,
            model: None,
        });
        assert!(resolve_subagent_target(&factory.snapshot()).is_err());

        factory.update(SubagentDefaultConfig {
            enabled: true,
            provider: Some("unknown-provider".into()),
            model: None,
        });
        assert!(resolve_subagent_target(&factory.snapshot()).is_err());

        factory.update(SubagentDefaultConfig {
            enabled: true,
            provider: Some("devin".into()),
            model: Some("fusion-2026".into()),
        });
        assert!(resolve_subagent_target(&factory.snapshot()).is_err());

        factory.update(SubagentDefaultConfig {
            enabled: true,
            provider: Some("cline-pass".into()),
            model: None,
        });
        let resolved = resolve_subagent_target(&factory.snapshot()).unwrap().unwrap();
        assert_eq!(resolved.0, ProviderKind::ClinePass);
        assert!(!resolved.1.is_empty());

        assert!(!factory.codex_fast.load(Ordering::Relaxed));
        assert!(!factory.anthropic_fast.load(Ordering::Relaxed));
        factory.set_codex_fast(true);
        factory.set_anthropic_fast(true);
        assert!(factory.codex_fast.load(Ordering::Relaxed));
        assert!(factory.anthropic_fast.load(Ordering::Relaxed));
    }
}
