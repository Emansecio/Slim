//! Worker side of the `/mcp` manager beyond sign-in (`mcp_login.rs`):
//! enable/disable written back to the config file that defines the server,
//! the project trust decision, resource-count priming and the one startup
//! notice (DESIGN-SLIM-TUI §15.7.2).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use slim_core::mcp::{
    McpCancellation, McpManager, McpRequestOutcome, McpServerInfo, McpServerStatus,
};
use slim_tui::api::{UiCommand, UiEvent};

use super::{mcp_server_views, mcp_workspace, redact_mcp_text, reload_mcp, EventSink, TuiStartup};
use crate::config::{self, FileMcpServerConfig};

/// How long the startup notice waits for background connections to settle
/// before listing what already failed.
const STARTUP_NOTICE_WAIT: Duration = Duration::from_secs(15);
const STARTUP_NOTICE_POLL: Duration = Duration::from_millis(100);
/// Names listed per group in the startup notice.
const STARTUP_NOTICE_NAMES: usize = 5;

fn notify(sink: &EventSink, message: String) {
    let _ = sink.send(UiEvent::Notification { message });
}

fn publish(manager: &McpManager, seen_revision: &AtomicU64, sink: &EventSink) {
    seen_revision.store(manager.revision(), Ordering::Relaxed);
    let _ = sink.send(UiEvent::McpServersChanged {
        servers: mcp_server_views(manager),
    });
}

/// The config file that defines `name`: the workspace's project file when it
/// does, else the global one. Returns the path and how to name it to the
/// user.
fn defining_file(workspace: &Path, name: &str) -> Result<(PathBuf, &'static str), String> {
    defining_file_in(workspace, config::global_config_path(), name)
}

fn defining_file_in(
    workspace: &Path,
    global: Option<PathBuf>,
    name: &str,
) -> Result<(PathBuf, &'static str), String> {
    let project = config::project_config_path(workspace);
    if config::mcp_server_defined_in(&project, name)? {
        return Ok((project, "slim.toml do projeto"));
    }
    if let Some(global) = global {
        if config::mcp_server_defined_in(&global, name)? {
            return Ok((global, "slim.toml global"));
        }
    }
    Err("não está definido em nenhum slim.toml (nada a gravar)".into())
}

/// What a run in progress answers to `/mcp` actions that change servers.
const RUN_ACTIVE_NOTICE: &str = "Aguarde ou cancele a execução antes de alterar servidores MCP";

/// Whether `command` changes MCP state (servers, trust, sign-in) and so must
/// wait for the run that owns the manager. Read-only commands and finishing
/// or dismissing a sign-in already waiting for the browser are not mutations.
pub(super) fn is_mutation(command: &UiCommand) -> bool {
    matches!(
        command,
        UiCommand::McpTest { .. }
            | UiCommand::McpReconnect { .. }
            | UiCommand::McpDisconnect { .. }
            | UiCommand::McpRemove { .. }
            | UiCommand::McpAdd { .. }
            | UiCommand::McpTrust { .. }
            | UiCommand::McpEnable { .. }
            | UiCommand::McpLogout { .. }
            | UiCommand::McpLogin {
                redirect_url: None,
                ..
            }
    )
}

/// Says why a mutating `/mcp` action was not carried out.
pub(super) fn refuse_mutation(sink: &EventSink) {
    notify(sink, RUN_ACTIVE_NOTICE.to_owned());
}

/// `a` / `/mcp enable|disable <name>`: writes `enabled` into the file that
/// defines the server (merging into its entry, everything else untouched) and
/// reloads the live manager.
pub(super) async fn set_enabled(
    startup: &mut TuiStartup,
    mcp_manager: &mut Option<Arc<McpManager>>,
    seen_revision: &AtomicU64,
    sink: &EventSink,
    name: &str,
    enabled: bool,
) {
    let workspace = mcp_workspace(startup);
    let verb = if enabled { "ativado" } else { "desativado" };
    let message = match defining_file(&workspace, name).and_then(|(path, layer)| {
        // A project entry that only disables a global server is lifted by
        // deleting it: `enabled = true` would make it a project definition
        // that needs the workspace to be trusted.
        if enabled
            && path == config::project_config_path(&workspace)
            && config::clear_mcp_disable_override_to(&path, name)?
        {
            return Ok(layer);
        }
        let update = FileMcpServerConfig {
            enabled: Some(enabled),
            ..FileMcpServerConfig::default()
        };
        config::upsert_mcp_server_to(&path, name, &update).map(|()| layer)
    }) {
        Ok(layer) => match reload_mcp(startup, mcp_manager).await {
            Ok(load) => {
                let mut message = format!("mcp {name}: {verb} (gravado no {layer})");
                if enabled && load.untrusted.contains(&name.to_owned()) && !load.denied {
                    message.push_str(" \u{b7} projeto sem confiança: /mcp trust para iniciar");
                }
                message
            }
            Err(error) => format!(
                "mcp {name}: {verb} no {layer}, mas recarregar a configuração falhou: {error}"
            ),
        },
        Err(error) => format!("mcp {name}: {error}"),
    };
    if let Some(manager) = mcp_manager.as_ref() {
        publish(manager, seen_revision, sink);
    }
    notify(sink, message);
}

/// `t` / `/mcp trust|untrust [name]`: records the project decision and
/// reloads. The decision covers the whole project; `name` is validated and
/// echoed so the notice says what the user pointed at.
pub(super) async fn set_trust(
    startup: &mut TuiStartup,
    mcp_manager: &mut Option<Arc<McpManager>>,
    seen_revision: &AtomicU64,
    sink: &EventSink,
    trust: bool,
    name: Option<&str>,
) {
    if let Some(name) = name {
        let known = mcp_manager
            .as_ref()
            .is_some_and(|manager| manager.statuses().iter().any(|info| info.name == name));
        if !known {
            notify(
                sink,
                format!(
                    "mcp {}: servidor {name} não existe na configuração",
                    if trust { "trust" } else { "untrust" }
                ),
            );
            return;
        }
    }
    let workspace = mcp_workspace(startup);
    let decision = if trust {
        crate::mcp::trust::TrustDecision::Trusted
    } else {
        crate::mcp::trust::TrustDecision::Denied
    };
    let message = match crate::mcp::set_project_trust(&workspace, Some(decision)) {
        Ok(_) => {
            let outcome = reload_mcp(startup, mcp_manager).await;
            if let Some(manager) = mcp_manager.as_ref() {
                publish(manager, seen_revision, sink);
            }
            let subject = name.map_or_else(String::new, |name| format!(" ({name})"));
            match (outcome, trust) {
                (Ok(_), true) => format!(
                    "mcp: projeto confiável{subject}; vale para todos os servidores do slim.toml do projeto, que conectam em segundo plano (os lazy no primeiro uso)"
                ),
                (Ok(_), false) => format!(
                    "mcp: projeto marcado como nunca confiar{subject}; os servidores do slim.toml do projeto ficam desativados (/mcp trust para permitir)"
                ),
                (Err(error), _) => format!(
                    "mcp: decisão de confiança salva, mas recarregar a configuração falhou: {error}"
                ),
            }
        }
        Err(error) => format!("mcp trust: {error}"),
    };
    notify(sink, message);
}

/// After a successful test or reconnect: fills the manager's resource-list
/// caches (when the server offers resources) so `/mcp` can show their counts.
/// Best effort: a refusal or failure just leaves the counts unknown.
pub(super) async fn prime_resources(manager: &McpManager, name: &str) -> Option<usize> {
    let offers = manager
        .handshake(name)
        .is_some_and(|handshake| handshake.has_resources());
    if !offers {
        return None;
    }
    let count = match manager
        .all_resources_cancellable(name, McpCancellation::new())
        .await
    {
        McpRequestOutcome::Completed(Ok(listing)) => Some(listing.items.len()),
        _ => None,
    };
    // Templates are optional for servers; ignore the outcome.
    let _ = manager
        .all_resource_templates_cancellable(name, McpCancellation::new())
        .await;
    count
}

fn listed_names(names: &[String]) -> String {
    let shown: Vec<String> = names
        .iter()
        .take(STARTUP_NOTICE_NAMES)
        .map(|name| name.chars().filter(|ch| !ch.is_control()).collect())
        .collect();
    let mut text = shown.join(", ");
    if names.len() > STARTUP_NOTICE_NAMES {
        text.push_str(&format!(" +{}", names.len() - STARTUP_NOTICE_NAMES));
    }
    text
}

/// The one notice of a session start: what failed, what needs a login and
/// what waits for the project to be trusted. `None` when all is well.
pub(super) fn startup_notice(
    servers: &[McpServerInfo],
    denied: bool,
    trust_unreadable: bool,
) -> Option<String> {
    let mut failed = Vec::new();
    let mut needs_auth = Vec::new();
    let mut untrusted = Vec::new();
    for info in servers.iter().filter(|info| info.enabled) {
        match info.status {
            McpServerStatus::Failed { .. } => failed.push(info.name.clone()),
            McpServerStatus::NeedsAuth { .. } => needs_auth.push(info.name.clone()),
            // "never" was the user's decision: nothing to announce.
            McpServerStatus::Untrusted if !denied => untrusted.push(info.name.clone()),
            _ => {}
        }
    }
    let mut parts = Vec::new();
    if !failed.is_empty() {
        parts.push(format!("falhou: {}", listed_names(&failed)));
    }
    if !needs_auth.is_empty() {
        parts.push(format!("requer login: {}", listed_names(&needs_auth)));
    }
    if !untrusted.is_empty() {
        parts.push(format!(
            "projeto sem confiança: {}",
            listed_names(&untrusted)
        ));
    }
    if trust_unreadable {
        parts.push("confiança do projeto indisponível".into());
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("MCP \u{b7} {}. Use /mcp", parts.join(" \u{b7} ")))
    }
}

/// Whether connections are still being established. A background connect is
/// pending from the moment it is scheduled but only shows as `Connecting`
/// once its task runs, so `Connecting` alone can report "settled" too early.
fn settling(manager: &McpManager, servers: &[McpServerInfo]) -> bool {
    manager.startup_in_progress()
        || servers
            .iter()
            .any(|info| matches!(info.status, McpServerStatus::Connecting))
}

/// Sends the startup notice once the background connections settle (or after
/// [`STARTUP_NOTICE_WAIT`], listing only what already ended badly).
pub(super) fn spawn_startup_notice(
    manager: Arc<McpManager>,
    sink: EventSink,
    denied: bool,
    trust_unreadable: bool,
) {
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + STARTUP_NOTICE_WAIT;
        loop {
            let servers = manager.statuses();
            if !settling(&manager, &servers) || tokio::time::Instant::now() >= deadline {
                if let Some(notice) = startup_notice(&servers, denied, trust_unreadable) {
                    notify(&sink, redact_mcp_text(&manager, &notice));
                }
                return;
            }
            tokio::time::sleep(STARTUP_NOTICE_POLL).await;
        }
    });
}


