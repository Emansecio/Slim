//! Builds and installs the language-server-backed code intelligence facade
//! from layered [lsp] configuration. The TUI owns one facade for its complete
//! lifetime; one-shot headless commands own one for the duration of the run.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use slim_core::runtime::Runtime;
use slim_lsp::discovery::{ServerOptions, RUST_ANALYZER, TYPESCRIPT_LANGUAGE_SERVER};
use slim_lsp::{LspCodeIntelligence, LspManagerConfig};

use crate::config::LspConfig;
use crate::mcp::trust::{TrustDecision, TrustStore};

/// Whether the project layer's LSP launch overrides may apply, with the notice
/// to show when some are held back.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LspProjectTrust {
    pub trusted: bool,
    /// Servers whose project overrides were ignored and why; `None` when
    /// nothing was held back.
    pub notice: Option<String>,
}

/// Applies the project MCP trust decision (session flag or the persistent
/// store) to the project's `[lsp]` launch overrides. A store that cannot be
/// read counts as untrusted and is reported, never silently ignored.
pub(crate) fn project_trust(
    config: &LspConfig,
    workspace: &Path,
    session_trust: bool,
) -> LspProjectTrust {
    project_trust_with(config, workspace, session_trust, TrustStore::default_store)
}

pub(crate) fn project_trust_with_cached(
    config: &LspConfig,
    workspace: &Path,
    session_trust: bool,
    cached_decision: &mut Option<Result<Option<TrustDecision>, String>>,
) -> LspProjectTrust {
    project_trust_from(config, session_trust, || {
        cached_decision
            .get_or_insert_with(|| {
                TrustStore::default_store().and_then(|store| store.decision(workspace))
            })
            .clone()
    })
}

fn project_trust_with(
    config: &LspConfig,
    workspace: &Path,
    session_trust: bool,
    store: impl FnOnce() -> Result<TrustStore, String>,
) -> LspProjectTrust {
    project_trust_from(config, session_trust, || {
        store().and_then(|store| store.decision(workspace))
    })
}

fn project_trust_from(
    config: &LspConfig,
    session_trust: bool,
    decision: impl FnOnce() -> Result<Option<TrustDecision>, String>,
) -> LspProjectTrust {
    if session_trust {
        return LspProjectTrust {
            trusted: true,
            notice: None,
        };
    }
    let overridden = config
        .servers
        .iter()
        .filter(|(_, server)| server.has_project_overrides())
        .map(|(id, _)| id.as_str())
        .collect::<Vec<_>>();
    // Always consult TrustStore even when `slim.toml` has no `[lsp]` overrides:
    // `project_trusted` also gates executing repository-local binaries/JS such
    // as `workspace/node_modules/typescript-language-server`.
    let (reason, store_error) = match decision() {
        Ok(Some(TrustDecision::Trusted)) => {
            return LspProjectTrust {
                trusted: true,
                notice: None,
            }
        }
        Ok(Some(TrustDecision::Denied)) => ("workspace trust denied".to_owned(), false),
        Ok(None) => ("workspace not trusted".to_owned(), false),
        Err(error) => (error, true),
    };
    LspProjectTrust {
        trusted: false,
        notice: if !overridden.is_empty() {
            Some(format!(
                "project LSP overrides ignored ({reason}): {}",
                overridden.join(", ")
            ))
        } else if store_error {
            Some(format!(
                "project trust store unavailable ({reason}); repository-local LSP disabled"
            ))
        } else {
            None
        },
    }
}

/// Creates the application-level manager. Missing binaries remain fail-open at
/// query time; disabled LSP configuration returns no manager at all. Project
/// launch overrides apply only when `project_trusted` (see [`project_trust`]).
pub fn build_code_intelligence(
    config: &LspConfig,
    project_trusted: bool,
) -> Option<Arc<LspCodeIntelligence>> {
    let manager_config = build_manager_config(config, project_trusted)?;
    Some(LspCodeIntelligence::from_config(manager_config))
}

/// Creates a lightweight workspace-scoped manager backed by a caller-owned
/// shared [`slim_lsp::LspProcessPool`], keeping per-workspace configuration and
/// trust isolated while sharing one global server-process budget.
pub fn build_code_intelligence_with_pool(
    config: &LspConfig,
    project_trusted: bool,
    pool: Arc<slim_lsp::LspProcessPool>,
) -> Option<Arc<LspCodeIntelligence>> {
    let manager_config = build_manager_config(config, project_trusted)?;
    Some(LspCodeIntelligence::new(pool, manager_config))
}

fn build_manager_config(config: &LspConfig, project_trusted: bool) -> Option<LspManagerConfig> {
    if !config.enabled {
        return None;
    }
    let mut servers = [RUST_ANALYZER, TYPESCRIPT_LANGUAGE_SERVER]
        .into_iter()
        .map(|id| (id.to_owned(), ServerOptions::default()))
        .collect::<std::collections::BTreeMap<_, _>>();
    for (id, server) in &config.servers {
        let server = server.effective(project_trusted);
        servers.insert(
            id.clone(),
            ServerOptions {
                enabled: server.enabled,
                path: server.path.as_ref().map(std::path::PathBuf::from),
                args: server.args.clone(),
                initialization_options: server.initialization_options.clone(),
                settings: server.settings.clone(),
            },
        );
    }
    if [RUST_ANALYZER, TYPESCRIPT_LANGUAGE_SERVER]
        .iter()
        .all(|id| !servers[*id].enabled)
    {
        return None;
    }
    Some(LspManagerConfig {
        idle_shutdown: Some(Duration::from_secs(
            config.idle_shutdown_minutes.saturating_mul(60),
        )),
        max_servers: config.max_servers.max(1),
        request_timeout: Duration::from_millis(config.request_timeout_ms.max(1_000)),
        project_trusted,
        servers,
        max_open_documents: config.max_open_documents.max(1),
    })
}

/// Compatibility helper for callers that already own a Runtime. Prefer
/// building once and passing the same manager to every runtime in an app, and
/// retaining the returned handle so callers can invoke `shutdown().await`.
pub fn install_code_intel(
    runtime: &mut Runtime,
    cwd: &Path,
    config: &LspConfig,
) -> Option<Arc<LspCodeIntelligence>> {
    let trust = project_trust(config, cwd, false);
    if let Some(notice) = &trust.notice {
        eprintln!("warning: {notice}");
    }
    let manager = build_code_intelligence(config, trust.trusted)?;
    let handle: Arc<dyn slim_core::codeintel::CodeIntelligence> = manager.clone();
    runtime.set_code_intelligence(handle);
    Some(manager)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LspProjectOverrides, LspServerConfig};
    use slim_core::codeintel::CodeIntelligence;

    #[test]
    fn disabling_rust_preserves_the_native_typescript_profile() {
        let mut config = LspConfig::default();
        assert!(build_code_intelligence(&config, true).is_some());
        config.servers.insert(
            "rust-analyzer".into(),
            LspServerConfig {
                enabled: false,
                path: Some("ignored.exe".into()),
                ..Default::default()
            },
        );
        assert!(build_code_intelligence(&config, true).is_some());
        config.servers.insert(
            TYPESCRIPT_LANGUAGE_SERVER.into(),
            LspServerConfig {
                enabled: false,
                ..Default::default()
            },
        );
        assert!(build_code_intelligence(&config, true).is_none());
        config.servers.get_mut("rust-analyzer").unwrap().enabled = true;
        config.enabled = false;
        assert!(build_code_intelligence(&config, true).is_none());
    }

    #[test]
    fn project_launch_overrides_follow_the_project_trust_decision() {
        let workspace = std::env::temp_dir().join(format!(
            "slim-lsp-trust-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&workspace).unwrap();
        let store_path = workspace.join("trust.json");
        let store = || Ok(TrustStore::at(&store_path));
        let mut config = LspConfig::default();
        // Without explicit trust, even a repo with no `[lsp]` overrides in
        // `slim.toml` must stay untrusted (blocking local `node_modules` RCE),
        // without emitting a spurious override notice.
        let clean = project_trust_with(&config, &workspace, false, store);
        assert!(!clean.trusted && clean.notice.is_none());
        let clean_session = project_trust_with(&config, &workspace, true, store);
        assert!(clean_session.trusted && clean_session.notice.is_none());

        config.servers.insert(
            TYPESCRIPT_LANGUAGE_SERVER.into(),
            LspServerConfig {
                project: LspProjectOverrides {
                    path: Some("repo-controlled.mjs".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let untrusted = project_trust_with(&config, &workspace, false, store);
        assert!(!untrusted.trusted);
        let notice = untrusted.notice.unwrap();
        assert!(notice.contains("not trusted") && notice.contains(TYPESCRIPT_LANGUAGE_SERVER));
        assert!(project_trust_with(&config, &workspace, true, store).trusted);

        TrustStore::at(&store_path)
            .set(&workspace, Some(TrustDecision::Trusted))
            .unwrap();
        let trusted = project_trust_with(&config, &workspace, false, store);
        assert!(trusted.trusted && trusted.notice.is_none());
        TrustStore::at(&store_path)
            .set(&workspace, Some(TrustDecision::Denied))
            .unwrap();
        let denied = project_trust_with(&config, &workspace, false, store);
        assert!(!denied.trusted && denied.notice.unwrap().contains("denied"));

        let unreadable = project_trust_with(&config, &workspace, false, || {
            Err("trust store unavailable".to_owned())
        });
        assert!(!unreadable.trusted);
        assert!(unreadable
            .notice
            .unwrap()
            .contains("trust store unavailable"));

        // Even with zero `[lsp]` overrides, TrustStore errors must surface.
        let clean_config = LspConfig::default();
        let clean_unreadable = project_trust_with(&clean_config, &workspace, false, || {
            Err("trust store corrupt".to_owned())
        });
        assert!(!clean_unreadable.trusted);
        assert!(clean_unreadable
            .notice
            .unwrap()
            .contains("trust store corrupt"));
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[tokio::test]
    async fn untrusted_project_path_is_not_used() {
        let mut config = LspConfig::default();
        config.servers.insert(
            "rust-analyzer".into(),
            LspServerConfig {
                project: LspProjectOverrides {
                    path: Some("repo-controlled-ra.exe".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let manager = build_code_intelligence(&config, false).unwrap();
        let status = manager.status(Path::new(env!("CARGO_MANIFEST_DIR"))).await;
        let rust = status.payload["servers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|server| server["server"] == RUST_ANALYZER)
            .unwrap();
        assert!(!rust["binary"]
            .as_str()
            .is_some_and(|binary| binary.contains("repo-controlled")));
        assert!(!rust["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("configured")));
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn configured_path_is_used_without_starting_a_process() {
        let path = std::env::current_exe()
            .unwrap()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut config = LspConfig::default();
        config.servers.insert(
            "rust-analyzer".into(),
            LspServerConfig {
                path: Some(path.clone()),
                ..Default::default()
            },
        );
        let manager = build_code_intelligence(&config, true).unwrap();
        let status = manager.status(Path::new(env!("CARGO_MANIFEST_DIR"))).await;
        let rust = status.payload["servers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|server| server["server"] == RUST_ANALYZER)
            .unwrap();
        assert_eq!(rust["binary"], path);
        assert_eq!(manager.pool().running_servers().await, 0);
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn shared_pool_managers_isolate_config_and_trust_per_workspace() {
        let pool = slim_lsp::LspProcessPool::new(slim_lsp::PoolConfig::default());
        let mut trusted_cfg = LspConfig::default();
        trusted_cfg.servers.insert(
            RUST_ANALYZER.into(),
            LspServerConfig {
                project: LspProjectOverrides {
                    path: Some("custom-ra".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let untrusted_cfg = trusted_cfg.clone();
        let trusted_mgr =
            build_code_intelligence_with_pool(&trusted_cfg, true, pool.clone()).unwrap();
        let untrusted_mgr =
            build_code_intelligence_with_pool(&untrusted_cfg, false, pool.clone()).unwrap();
        assert!(Arc::ptr_eq(trusted_mgr.pool(), untrusted_mgr.pool()));
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let trusted_status = trusted_mgr.status(dir).await;
        let untrusted_status = untrusted_mgr.status(dir).await;
        let trusted_rust = trusted_status.payload["servers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["server"] == RUST_ANALYZER)
            .unwrap();
        let untrusted_rust = untrusted_status.payload["servers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["server"] == RUST_ANALYZER)
            .unwrap();
        assert!(trusted_rust["reason"]
            .as_str()
            .is_some_and(|r| r.contains("configured")));
        assert!(!untrusted_rust["reason"]
            .as_str()
            .is_some_and(|r| r.contains("configured")));
        pool.close_all().await;
    }

    #[tokio::test]
    async fn lsp_pool_handle_shutdown_blocking_is_safe_inside_tokio_runtime() {
        let pool = crate::tui::build_shared_lsp_pool(4);
        pool.shutdown_blocking();
        crate::headless::shutdown_handles_blocking(
            Vec::new(),
            Some(crate::headless::LspPoolHandle::new(2, 5)),
            std::time::Duration::from_secs(2),
        );
    }

    #[tokio::test]
    async fn build_shared_lsp_pool_for_honors_project_slim_toml_and_raises_pool_limit() {
        let workspace = std::env::temp_dir().join(format!(
            "slim-lsp-project-pool-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            workspace.join("slim.toml"),
            "[lsp]\nmax_servers = 7\nidle_shutdown_minutes = 42\n",
        )
        .unwrap();

        let pool = crate::tui::build_shared_lsp_pool_for(Some(&workspace), 2);
        assert_eq!(pool.pool().max_servers(), 7);
        assert_eq!(
            pool.pool().idle_shutdown(),
            Some(std::time::Duration::from_secs(42 * 60))
        );
        pool.shutdown().await;

        // Attaching a project with a higher `max_servers` raises an existing shared pool's cap.
        let shared = crate::headless::LspPoolHandle::new(2, 15);
        assert_eq!(shared.pool().max_servers(), 2);
        let mgr = crate::tui::build_project_code_intelligence_with_pool(&workspace, true, &shared);
        assert!(mgr.is_some());
        assert_eq!(shared.pool().max_servers(), 7);
        shared.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }
}
