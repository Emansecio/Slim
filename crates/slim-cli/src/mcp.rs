//! Builds the application-scoped MCP manager from layered `[mcp]` config.
//! The TUI owns one manager for its lifetime; headless runs own one per turn.
//! Connections stay lazy: building a manager never spawns a process or
//! opens a socket.
//!
//! Turning config into runtime specs is where the trust gate and value
//! interpolation live: servers defined by an untrusted project `slim.toml`
//! become `Untrusted` placeholders (no environment read, no command run), and
//! `env`/`headers`/`oauth.client_secret` values are resolved here so a
//! missing variable or failing command blocks only that server.

pub(crate) mod import;
pub(crate) mod interpolate;
pub(crate) mod oauth;
pub(crate) mod trust;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use slim_core::mcp::{
    McpManager, McpOAuthSpec, McpServerBlock, McpServerOptions, McpServerSpec, McpTransport,
};
use slim_core::process::ExecutableResolver;

use crate::config::{McpConfig, McpOrigin, McpServerConfig};
use interpolate::{resolve_value, SystemSource, ValueSource};
use trust::{TrustDecision, TrustStore};

/// Result of turning merged config into runtime specs.
#[derive(Debug, Default)]
pub struct McpLoad {
    pub specs: BTreeMap<String, McpServerSpec>,
    /// Project-defined servers held back until the workspace is trusted.
    pub untrusted: Vec<String>,
    /// Servers whose values could not be resolved: `(name, reason)`.
    pub invalid: Vec<(String, String)>,
    /// The user chose "never" for this workspace; do not nag.
    pub denied: bool,
    /// The trust store could not be read (treated as not trusted).
    pub trust_error: Option<String>,
    /// `[mcp] startup_wait_ms`: how long the first model request waits for
    /// direct-exposure servers that are still connecting.
    pub startup_wait: Duration,
}

fn home_directory() -> Option<PathBuf> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// `~` and `~/...` name the home directory (command, arguments and cwd).
fn expand_home(text: &str, home: Option<&Path>) -> String {
    let Some(home) = home else {
        return text.to_owned();
    };
    if text == "~" {
        return home.to_string_lossy().into_owned();
    }
    match text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        Some(rest) => home.join(rest).to_string_lossy().into_owned(),
        None => text.to_owned(),
    }
}

fn resolve_map(
    owner: &str,
    values: &BTreeMap<String, String>,
    workspace: &Path,
    source: &dyn ValueSource,
) -> Result<BTreeMap<String, String>, String> {
    values
        .iter()
        .map(|(key, raw)| {
            resolve_value(raw, workspace, source)
                .map(|value| (key.clone(), value))
                .map_err(|error| format!("{owner} \"{key}\": {error}"))
        })
        .collect()
}

struct Resolved {
    env: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    client_secret: Option<String>,
}

fn resolve_server(
    server: &McpServerConfig,
    workspace: &Path,
    source: &dyn ValueSource,
) -> Result<Resolved, String> {
    let env = resolve_map("env", &server.env, workspace, source)?;
    let headers = resolve_map("header", &server.headers, workspace, source)?;
    let client_secret = server
        .oauth
        .as_ref()
        .and_then(|oauth| oauth.client_secret.as_deref())
        .map(|raw| {
            resolve_value(raw, workspace, source)
                .map_err(|error| format!("oauth.client_secret: {error}"))
        })
        .transpose()?;
    Ok(Resolved {
        env,
        headers,
        client_secret,
    })
}

fn build_spec(
    name: &str,
    server: &McpServerConfig,
    workspace: &Path,
    trusted: bool,
    source: &dyn ValueSource,
    home: Option<&Path>,
) -> Option<(McpServerSpec, Option<McpServerBlock>)> {
    let (block, resolved) = if server.origin == McpOrigin::Project && !trusted {
        (Some(McpServerBlock::Untrusted), None)
    } else if !server.enabled {
        // Disabled servers never read the environment or run commands.
        (None, None)
    } else {
        match resolve_server(server, workspace, source) {
            Ok(resolved) => (None, Some(resolved)),
            Err(error) => (Some(McpServerBlock::Invalid(error)), None),
        }
    };
    let (env, headers, client_secret) = match resolved {
        Some(resolved) => (resolved.env, resolved.headers, resolved.client_secret),
        None => (BTreeMap::new(), BTreeMap::new(), None),
    };
    let transport = match (&server.command, &server.url) {
        (Some(command), None) => McpTransport::Stdio {
            command: expand_home(command, home),
            args: server
                .args
                .iter()
                .map(|arg| expand_home(arg, home))
                .collect(),
            env,
        },
        (None, Some(url)) => McpTransport::Http {
            url: url.clone(),
            headers,
        },
        _ => return None,
    };
    let oauth = server.oauth.as_ref().map(|oauth| McpOAuthSpec {
        client_id: oauth.client_id.clone(),
        client_secret,
        callback_port: oauth.callback_port,
        scope: oauth.scope.clone(),
        client_name: oauth.client_name.clone(),
        auth_server_metadata_url: oauth.auth_server_metadata_url.clone(),
    });
    // HTTP servers without an Authorization header of their own sign in with
    // OAuth when they ask for it (never automatically: `/mcp login`).
    let auth = match &transport {
        McpTransport::Http { url, headers }
            if server.enabled
                && block.is_none()
                && !headers
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case("authorization")) =>
        {
            oauth::build_auth(name, url, oauth.clone().unwrap_or_default())
        }
        _ => None,
    };
    let spec = McpServerSpec {
        name: name.to_owned(),
        transport,
        enabled: server.enabled,
        timeout: Duration::from_millis(server.timeout_ms),
        options: McpServerOptions {
            cwd: server
                .cwd
                .as_deref()
                .map(|cwd| PathBuf::from(expand_home(cwd, home))),
            description: server.description.clone(),
            exposure: server.exposure,
            tool_exposure: server.tool_exposure.clone(),
            lazy: server.lazy,
            oauth,
            block: block.clone(),
            auth,
        },
    };
    Some((spec, block))
}

/// Converts merged config into runtime specs. `trusted` says whether
/// project-defined servers may start. `load_layered` validates before this
/// runs; a server with neither transport is skipped defensively.
pub(crate) fn specs_from_config(
    config: &McpConfig,
    workspace: &Path,
    trusted: bool,
    source: &(dyn ValueSource + Sync),
) -> McpLoad {
    let home = home_directory();
    let mut load = McpLoad {
        startup_wait: config.startup_wait(),
        ..McpLoad::default()
    };
    let active_count = config
        .servers
        .values()
        .filter(|server| server.enabled && !(server.origin == McpOrigin::Project && !trusted))
        .count();
    let built: Vec<(String, Option<(McpServerSpec, Option<McpServerBlock>)>)> = if active_count > 1 {
        std::thread::scope(|scope| {
            let handles: Vec<_> = config
                .servers
                .iter()
                .map(|(name, server)| {
                    let home = home.as_deref();
                    scope.spawn(move || {
                        (
                            name.clone(),
                            build_spec(name, server, workspace, trusted, source, home),
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|handle| handle.join().ok())
                .collect()
        })
    } else {
        config
            .servers
            .iter()
            .map(|(name, server)| {
                (
                    name.clone(),
                    build_spec(name, server, workspace, trusted, source, home.as_deref()),
                )
            })
            .collect()
    };
    for (name, maybe_spec) in built {
        let Some((spec, block)) = maybe_spec else {
            continue;
        };
        match block {
            Some(McpServerBlock::Untrusted) => load.untrusted.push(name.clone()),
            Some(McpServerBlock::Invalid(error)) => load.invalid.push((name.clone(), error)),
            None => {}
        }
        load.specs.insert(name, spec);
    }
    load
}

/// Async version of [`load_mcp`] that runs potentially slow `!command`
/// interpolations off the Tokio runtime worker pool.
pub(crate) async fn load_mcp_async(
    workspace: PathBuf,
    session_trust: bool,
    host: Option<PathBuf>,
) -> Result<McpLoad, String> {
    tokio::task::spawn_blocking(move || load_mcp(&workspace, session_trust, host.as_deref()))
        .await
        .map_err(|error| format!("MCP load task failed: {error}"))?
}

/// Loads layered config for `workspace`, applies the trust decision and
/// builds specs. `session_trust` is `--trust-project` (this run only).
/// Errors are configuration errors the caller must surface.
pub(crate) fn load_mcp(
    workspace: &Path,
    session_trust: bool,
    host: Option<&Path>,
) -> Result<McpLoad, String> {
    let layered = crate::config::load_layered_with_host(workspace, host)?;
    Ok(load_mcp_from(&layered, workspace, session_trust))
}

/// [`load_mcp`] for config that is already loaded (the `slim mcp` commands load
/// leniently so one invalid entry does not hide the rest).
pub(crate) fn load_mcp_from(
    layered: &crate::config::LayeredConfig,
    workspace: &Path,
    session_trust: bool,
) -> McpLoad {
    load_mcp_from_cached(layered, workspace, session_trust, None)
}

pub(crate) fn load_mcp_from_cached(
    layered: &crate::config::LayeredConfig,
    workspace: &Path,
    session_trust: bool,
    cached_decision: Option<&Result<Option<TrustDecision>, String>>,
) -> McpLoad {
    let needs_trust = layered
        .mcp
        .servers
        .values()
        .any(|server| server.origin == McpOrigin::Project);
    let mut trust_error = None;
    let mut denied = false;
    let trusted = if !needs_trust || session_trust {
        true
    } else {
        let fetched;
        let decision = match cached_decision {
            Some(decision) => decision,
            None => {
                fetched = TrustStore::default_store().and_then(|store| store.decision(workspace));
                &fetched
            }
        };
        match decision {
            Ok(Some(TrustDecision::Trusted)) => true,
            Ok(Some(TrustDecision::Denied)) => {
                denied = true;
                false
            }
            Ok(None) => false,
            Err(error) => {
                trust_error = Some(error.clone());
                false
            }
        }
    };
    let mut load = specs_from_config(&layered.mcp, workspace, trusted, &SystemSource);
    load.denied = denied;
    load.trust_error = trust_error;
    load
}

/// Records the user's decision for the workspace's project MCP servers
/// (`None` forgets it). Returns the store path for messages.
pub(crate) fn set_project_trust(
    workspace: &Path,
    decision: Option<TrustDecision>,
) -> Result<PathBuf, String> {
    let store = TrustStore::default_store()?;
    store.set(workspace, decision)?;
    Ok(store.path().to_path_buf())
}

/// Human-readable lines for servers that did not start, for stderr and
/// startup notices. Never contains configuration values.
pub(crate) fn load_diagnostics(load: &McpLoad, trust_hint: &str) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(error) = &load.trust_error {
        lines.push(format!("{error}; project MCP servers stay disabled"));
    }
    if !load.untrusted.is_empty() && !load.denied {
        lines.push(format!(
            "project MCP servers not started (workspace not trusted): {}. {trust_hint}",
            load.untrusted.join(", ")
        ));
    }
    for (name, error) in &load.invalid {
        lines.push(format!("MCP server {name} not started: {error}"));
    }
    lines
}

/// Creates the shared manager, or `None` when no server is configured.
/// `cwd` is the workspace root stdio servers are spawned in. Building spawns
/// nothing; [`McpManager::start_background_connect`] starts the connections.
pub(crate) fn build_mcp_manager(load: &McpLoad, cwd: &Path) -> Option<Arc<McpManager>> {
    if load.specs.is_empty() {
        return None;
    }
    let mut manager = McpManager::new(
        load.specs.clone(),
        cwd.to_path_buf(),
        ExecutableResolver::default(),
    );
    if let Some(path) = mcp_log_path() {
        manager = manager.with_log_path(path);
    }
    if let Some(dir) = mcp_tools_cache_dir() {
        manager = manager.with_tools_cache_dir(dir);
    }
    manager.set_startup_wait(load.startup_wait);
    Some(Arc::new(manager))
}

pub(crate) fn build_empty_mcp_manager(cwd: &Path) -> Arc<McpManager> {
    let mut manager = McpManager::new(
        std::collections::BTreeMap::new(),
        cwd.to_path_buf(),
        ExecutableResolver::default(),
    );
    if let Some(path) = mcp_log_path() {
        manager = manager.with_log_path(path);
    }
    if let Some(dir) = mcp_tools_cache_dir() {
        manager = manager.with_tools_cache_dir(dir);
    }
    Arc::new(manager)
}

/// Before the first model request of a session: waits (bounded by
/// `[mcp] startup_wait_ms`) for the direct-exposure servers that are still
/// connecting in the background. Returns the notice to show when some did not
/// make it in time; the run then proceeds without them. `None` when nothing
/// had to be waited for, the wait is disabled, or the run was cancelled.
pub(crate) async fn await_direct_startup(
    manager: &McpManager,
    cancellation: Option<&slim_core::runtime::CancellationToken>,
) -> Option<String> {
    let wait = manager.startup_wait();
    if wait.is_zero() {
        return None;
    }
    let report = match cancellation {
        Some(token) => tokio::select! {
            report = manager.wait_for_direct_servers(wait) => report,
            () = token.cancelled() => return None,
        },
        None => manager.wait_for_direct_servers(wait).await,
    };
    if report.still_connecting.is_empty() {
        return None;
    }
    Some(format!(
        "MCP servers still connecting after {}s, continuing without them: {}. Their tools appear once they are ready.",
        wait.as_secs().max(1),
        report.still_connecting.join(", ")
    ))
}

/// Where each server's last `tools/list` is kept between processes
/// (`~/.slim/cache/mcp`). Off in unit tests, which must not read or write
/// the user's cache.
fn mcp_tools_cache_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    slim_core::mcp::default_tools_cache_dir()
}

/// `<Slim config dir>/logs/mcp.log`: where servers' log notifications go.
fn mcp_log_path() -> Option<PathBuf> {
    let config = crate::config::global_config_path()?;
    Some(config.parent()?.join("logs").join("mcp.log"))
}

