use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::Deserialize;
use slim_core::context::{CompactionPolicy, SummaryModelPolicy};
use slim_core::mcp::McpExposure;

pub struct Config;

static CONFIG_WRITE_LOCK: Mutex<()> = Mutex::new(());
static CONFIG_TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

impl Config {
    pub fn resolve<'a>(
        cli: Option<&'a str>,
        environment: Option<&'a str>,
        project: Option<&'a str>,
        global: Option<&'a str>,
    ) -> Option<&'a str> {
        cli.or(environment).or(project).or(global)
    }
}

/// Defaults loaded from TOML config files. Unknown keys are ignored so the
/// format stays forward-compatible.
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize)]
pub struct FileConfig {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    pub codex_fast: Option<bool>,
    #[serde(default)]
    pub max_mutating_tool_calls: Option<usize>,
    #[serde(default)]
    pub max_read_tool_calls: Option<usize>,
    #[serde(default)]
    pub max_total_tool_calls: Option<usize>,
    #[serde(default)]
    pub max_turns: Option<usize>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub time_budget_secs: Option<u64>,
    #[serde(default)]
    pub max_result_bytes: Option<usize>,
    #[serde(default)]
    pub compaction: Option<FileCompactionConfig>,
    pub shell_jobs: Option<FileShellJobConfig>,
    #[serde(default)]
    pub mcp: Option<FileMcpConfig>,
    #[serde(default)]
    pub subagents: Option<FileSubagentConfig>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize)]
pub struct FileSubagentConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SubagentDefaultConfig {
    pub enabled: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileShellJobConfig {
    pub max_running: Option<usize>,
    pub max_retained: Option<usize>,
    pub memory_bytes: Option<usize>,
    pub interrupt_grace_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize)]
pub struct FileMcpConfig {
    #[serde(default)]
    pub servers: Option<BTreeMap<String, FileMcpServerConfig>>,
    /// How long the first model request waits for direct-exposure servers
    /// that are still connecting (milliseconds).
    #[serde(default)]
    pub startup_wait_ms: Option<u64>,
}

struct RedactedMap<'a>(&'a BTreeMap<String, String>);

impl std::fmt::Debug for RedactedMap<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_map()
            .entries(self.0.keys().map(|key| (key, &"[REDACTED]")))
            .finish()
    }
}

/// One `[mcp.servers.<name>]` entry: stdio (`command`) or streamable HTTP
/// (`url`). Exactly one transport key must be set; enforced by validation.
#[derive(Clone, Default, Eq, PartialEq, Deserialize)]
pub struct FileMcpServerConfig {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub exposure: Option<McpExposure>,
    #[serde(default)]
    pub tool_exposure: Option<BTreeMap<String, McpExposure>>,
    #[serde(default)]
    pub lazy: Option<bool>,
    #[serde(default)]
    pub oauth: Option<FileMcpOAuthConfig>,
}

impl std::fmt::Debug for FileMcpServerConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FileMcpServerConfig")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &self.env.as_ref().map(RedactedMap))
            .field("cwd", &self.cwd)
            .field("url", &self.url)
            .field("headers", &self.headers.as_ref().map(RedactedMap))
            .field("enabled", &self.enabled)
            .field("timeout_ms", &self.timeout_ms)
            .field("description", &self.description)
            .field("exposure", &self.exposure)
            .field("tool_exposure", &self.tool_exposure)
            .field("lazy", &self.lazy)
            .field("oauth", &self.oauth)
            .finish()
    }
}

/// `[mcp.servers.<name>.oauth]`: pre-registered client and discovery
/// overrides for an HTTP server.
#[derive(Clone, Default, Eq, PartialEq, Deserialize)]
pub struct FileMcpOAuthConfig {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub callback_port: Option<u16>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub client_name: Option<String>,
    #[serde(default)]
    pub auth_server_metadata_url: Option<String>,
}

impl std::fmt::Debug for FileMcpOAuthConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FileMcpOAuthConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("callback_port", &self.callback_port)
            .field("scope", &self.scope)
            .field("client_name", &self.client_name)
            .field("auth_server_metadata_url", &self.auth_server_metadata_url)
            .finish()
    }
}

/// Merged MCP configuration with defaults applied.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct McpConfig {
    pub servers: BTreeMap<String, McpServerConfig>,
    /// `[mcp] startup_wait_ms`; `None` keeps the default (10 s).
    pub startup_wait_ms: Option<u64>,
}

/// Which layer defines a merged server entry. Entries touched by the project
/// `slim.toml` are not started until the workspace is trusted.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum McpOrigin {
    #[default]
    Global,
    Project,
}

#[derive(Clone, Eq, PartialEq)]
pub struct McpServerConfig {
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub enabled: bool,
    pub timeout_ms: u64,
    pub description: Option<String>,
    pub exposure: McpExposure,
    pub tool_exposure: BTreeMap<String, McpExposure>,
    pub lazy: bool,
    pub oauth: Option<McpOAuthConfig>,
    pub origin: McpOrigin,
}

impl std::fmt::Debug for McpServerConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpServerConfig")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &RedactedMap(&self.env))
            .field("cwd", &self.cwd)
            .field("url", &self.url)
            .field("headers", &RedactedMap(&self.headers))
            .field("enabled", &self.enabled)
            .field("timeout_ms", &self.timeout_ms)
            .field("description", &self.description)
            .field("exposure", &self.exposure)
            .field("tool_exposure", &self.tool_exposure)
            .field("lazy", &self.lazy)
            .field("oauth", &self.oauth)
            .field("origin", &self.origin)
            .finish()
    }
}

/// Merged OAuth settings; `client_secret` is the raw (uninterpolated) value.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct McpOAuthConfig {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub callback_port: Option<u16>,
    pub scope: Option<String>,
    pub client_name: Option<String>,
    pub auth_server_metadata_url: Option<String>,
}

impl std::fmt::Debug for McpOAuthConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpOAuthConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("callback_port", &self.callback_port)
            .field("scope", &self.scope)
            .field("client_name", &self.client_name)
            .field("auth_server_metadata_url", &self.auth_server_metadata_url)
            .finish()
    }
}



/// Default per-request timeout; progress notifications renew it.
pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 60_000;
const MAX_MCP_DESCRIPTION_BYTES: usize = 2048;

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            enabled: true,
            timeout_ms: DEFAULT_MCP_TIMEOUT_MS,
            description: None,
            exposure: McpExposure::Gateway,
            tool_exposure: BTreeMap::new(),
            lazy: false,
            oauth: None,
            origin: McpOrigin::Global,
        }
    }
}

/// `https://...`, or `http://` on a loopback host (`localhost`, `127.0.0.1`,
/// `[::1]`) - the only endpoints allowed to carry OAuth metadata.
fn https_or_loopback(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    ["localhost", "127.0.0.1", "[::1]"].iter().any(|host| {
        rest.strip_prefix(host)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with([':', '/', '?', '#']))
    })
}

/// Largest accepted `[mcp] startup_wait_ms`.
const MAX_MCP_STARTUP_WAIT_MS: u64 = 120_000;

impl McpConfig {
    /// Time the first model request waits for direct-exposure servers that
    /// are still connecting in the background.
    pub fn startup_wait(&self) -> std::time::Duration {
        self.startup_wait_ms.map_or(
            slim_core::mcp::DEFAULT_MCP_STARTUP_WAIT,
            std::time::Duration::from_millis,
        )
    }

    /// Fails loud on ambiguous server entries so a typo cannot silently
    /// disable or reroute a configured server.
    pub fn validate(&self) -> Result<(), String> {
        if self
            .startup_wait_ms
            .is_some_and(|wait| wait > MAX_MCP_STARTUP_WAIT_MS)
        {
            return Err(format!(
                "mcp.startup_wait_ms must be at most {MAX_MCP_STARTUP_WAIT_MS}"
            ));
        }
        let mut normalized_names = BTreeMap::new();
        for (name, server) in &self.servers {
            if name.is_empty()
                || name.len() > 64
                || !name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
            {
                return Err(format!(
                    "mcp.servers.{name}: name must match ^[A-Za-z0-9_-]{{1,64}}$"
                ));
            }
            // Tool names (`mcp__<server>__<tool>`) fold `-` into `_`, so two
            // servers differing only there would be indistinguishable.
            if let Some(other) = normalized_names.insert(name.replace('-', "_"), name) {
                return Err(format!(
                    "mcp.servers.{name}: name collides with mcp.servers.{other} (names that differ only in '-' and '_' are the same server)"
                ));
            }
            match (server.command.is_some(), server.url.is_some()) {
                (true, true) => {
                    return Err(format!(
                        "mcp.servers.{name}: set either command (stdio) or url (http), not both"
                    ))
                }
                (false, false) => {
                    return Err(format!(
                        "mcp.servers.{name}: missing command (stdio) or url (http)"
                    ))
                }
                _ => {}
            }
            if let Some(command) = &server.command {
                if command.trim().is_empty() {
                    return Err(format!("mcp.servers.{name}: command must not be empty"));
                }
            }
            if let Some(url) = &server.url {
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err(format!(
                        "mcp.servers.{name}: url must start with http:// or https://"
                    ));
                }
            }
            if let Some(cwd) = &server.cwd {
                if server.command.is_none() {
                    return Err(format!(
                        "mcp.servers.{name}: cwd applies to stdio servers (command) only"
                    ));
                }
                if cwd.trim().is_empty() || cwd.contains('\0') {
                    return Err(format!("mcp.servers.{name}: cwd must be a non-empty path"));
                }
            }
            if let Some(description) = &server.description {
                if description.trim().is_empty() {
                    return Err(format!("mcp.servers.{name}: description must not be empty"));
                }
                if description.len() > MAX_MCP_DESCRIPTION_BYTES {
                    return Err(format!(
                        "mcp.servers.{name}: description must be at most {MAX_MCP_DESCRIPTION_BYTES} bytes"
                    ));
                }
            }
            if server.tool_exposure.keys().any(String::is_empty) {
                return Err(format!(
                    "mcp.servers.{name}: tool_exposure keys must not be empty"
                ));
            }
            if let Some(oauth) = &server.oauth {
                if server.url.is_none() {
                    return Err(format!(
                        "mcp.servers.{name}: oauth applies to HTTP servers (url) only"
                    ));
                }
                if oauth.client_id.as_deref().is_some_and(str::is_empty) {
                    return Err(format!(
                        "mcp.servers.{name}: oauth.client_id must not be empty"
                    ));
                }
                if oauth.client_secret.is_some() && oauth.client_id.is_none() {
                    return Err(format!(
                        "mcp.servers.{name}: oauth.client_secret requires oauth.client_id"
                    ));
                }
                if oauth.callback_port == Some(0) {
                    return Err(format!(
                        "mcp.servers.{name}: oauth.callback_port must be between 1 and 65535"
                    ));
                }
                if let Some(url) = &oauth.auth_server_metadata_url {
                    if !https_or_loopback(url) {
                        return Err(format!(
                            "mcp.servers.{name}: oauth.auth_server_metadata_url must use https (http only on localhost, 127.0.0.1, or [::1])"
                        ));
                    }
                }
            }
            if !(1_000..=600_000).contains(&server.timeout_ms) {
                return Err(format!(
                    "mcp.servers.{name}: timeout_ms must be between 1000 and 600000"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize)]
pub struct FileCompactionConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub reserve_tokens: Option<u64>,
    #[serde(default)]
    pub keep_recent_tokens: Option<u64>,
    #[serde(default)]
    pub summary_max_bytes: Option<usize>,
    #[serde(default)]
    pub manual_instructions_max_bytes: Option<usize>,
    #[serde(default)]
    pub summary_model: Option<String>,
    #[serde(default)]
    pub speculative: Option<bool>,
}

/// Merged view of every config layer (project wins over global).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LayeredConfig {
    pub model: Option<String>,
    pub endpoint: Option<String>,
    pub project_endpoint: Option<String>,
    pub effort: Option<String>,
    pub codex_fast: Option<bool>,
    pub max_mutating_tool_calls: Option<usize>,
    pub max_read_tool_calls: Option<usize>,
    pub max_total_tool_calls: Option<usize>,
    pub max_turns: Option<usize>,
    pub max_output_tokens: Option<u32>,
    pub timeout_secs: Option<u64>,
    pub time_budget_secs: Option<u64>,
    pub max_result_bytes: Option<usize>,
    pub compaction: FileCompactionConfig,
    pub shell_jobs: slim_core::runtime::ShellJobLimits,
    pub mcp: McpConfig,
    pub subagents: SubagentDefaultConfig,
}

/// The run caps a config layer can set. `Copy`, so it can be taken before the
/// rest of the layered config is consumed field by field.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RunLimits {
    max_mutating_tool_calls: Option<usize>,
    max_read_tool_calls: Option<usize>,
    max_total_tool_calls: Option<usize>,
    max_turns: Option<usize>,
    time_budget_secs: Option<u64>,
    max_output_tokens: Option<u32>,
    max_result_bytes: Option<usize>,
}

impl RunLimits {
    /// Applies the limits that are set; unset ones keep the options' defaults.
    pub(crate) fn apply(self, mut options: crate::ProviderRunOptions) -> crate::ProviderRunOptions {
        if let Some(calls) = self.max_mutating_tool_calls {
            options = options.with_max_tool_calls(calls);
        }
        if let Some(calls) = self.max_read_tool_calls {
            options = options.with_max_read_tool_calls(calls);
        }
        if let Some(calls) = self.max_total_tool_calls {
            options = options.with_max_total_tool_calls(calls);
        }
        if let Some(turns) = self.max_turns {
            options = options.with_max_turns(turns);
        }
        if let Some(secs) = self.time_budget_secs {
            options = options.with_time_budget_secs(secs);
        }
        if let Some(tokens) = self.max_output_tokens {
            options = options.with_max_output_tokens(tokens);
        }
        if let Some(bytes) = self.max_result_bytes {
            options = options.with_max_result_bytes(bytes);
        }
        options
    }
}

impl LayeredConfig {
    pub fn effective_endpoint(&self, trusted: bool) -> Option<&str> {
        if trusted && self.project_endpoint.is_some() {
            self.project_endpoint.as_deref()
        } else {
            self.endpoint.as_deref()
        }
    }

    pub fn has_untrusted_project_endpoint(&self, trusted: bool) -> bool {
        !trusted && self.project_endpoint.is_some()
    }

    pub(crate) fn run_limits(&self) -> RunLimits {
        RunLimits {
            max_mutating_tool_calls: self.max_mutating_tool_calls,
            max_read_tool_calls: self.max_read_tool_calls,
            max_total_tool_calls: self.max_total_tool_calls,
            max_turns: self.max_turns,
            time_budget_secs: self.time_budget_secs,
            max_output_tokens: self.max_output_tokens,
            max_result_bytes: self.max_result_bytes,
        }
    }
}

impl LayeredConfig {
    pub fn compaction_policy(&self) -> Result<CompactionPolicy, String> {
        let mut policy = CompactionPolicy::default();
        if let Some(value) = self.compaction.enabled {
            policy.enabled = value;
        }
        if let Some(value) = self.compaction.reserve_tokens {
            if value == 0 {
                return Err("compaction.reserve_tokens must be positive".into());
            }
            policy.reserve_tokens = value;
        }
        if let Some(value) = self.compaction.keep_recent_tokens {
            if value == 0 {
                return Err("compaction.keep_recent_tokens must be positive".into());
            }
            policy.keep_recent_tokens = value;
        }
        if let Some(value) = self.compaction.summary_max_bytes {
            if value == 0 || value > 64 * 1024 {
                return Err("compaction.summary_max_bytes must be between 1 and 65536".into());
            }
            policy.summary_max_bytes = value;
        }
        if let Some(value) = self.compaction.manual_instructions_max_bytes {
            if value == 0 || value > 4 * 1024 {
                return Err(
                    "compaction.manual_instructions_max_bytes must be between 1 and 4096".into(),
                );
            }
            policy.manual_instructions_max_bytes = value;
        }
        if let Some(ref value) = self.compaction.summary_model {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err("compaction.summary_model cannot be empty".into());
            }
            policy.summary_model = match trimmed.to_ascii_lowercase().as_str() {
                "auto" => SummaryModelPolicy::Auto,
                "same" => SummaryModelPolicy::Same,
                _ => SummaryModelPolicy::Explicit(trimmed.to_owned()),
            };
        }
        if let Some(value) = self.compaction.speculative {
            policy.speculative = value;
        }
        Ok(policy)
    }
}

/// Project-level file looked up relative to the working directory.
pub const PROJECT_CONFIG_FILE: &str = "slim.toml";
const MAX_CONFIG_BYTES: usize = 1024 * 1024;

fn read_config(path: &Path) -> std::io::Result<String> {
    let file = open_config_read(path)?;
    let mut contents = String::new();
    file.take((MAX_CONFIG_BYTES + 1) as u64)
        .read_to_string(&mut contents)?;
    if contents.len() > MAX_CONFIG_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("config exceeds the {MAX_CONFIG_BYTES}-byte safety limit"),
        ));
    }
    Ok(contents)
}

#[cfg(windows)]
fn open_config_read(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
}

#[cfg(not(windows))]
fn open_config_read(path: &Path) -> std::io::Result<fs::File> {
    fs::File::open(path)
}

impl FileConfig {
    pub fn parse(contents: &str) -> Result<Self, String> {
        toml::from_str(contents).map_err(|error| error.to_string())
    }

    /// Missing file yields `Ok(None)`; present-but-invalid surfaces an error
    /// carrying the path so callers can point at the offending file.
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        match read_config(path) {
            Ok(contents) => Self::parse(&contents)
                .map(Some)
                .map_err(|error| format!("{}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }
}

/// OS config directory for Slim (e.g. `%APPDATA%\slim\config` on Windows).
pub fn global_config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SLIM_CONFIG_FILE").filter(|path| !path.is_empty()) {
        return Some(PathBuf::from(path));
    }
    #[cfg(test)]
    {
        Some(std::env::temp_dir().join(format!(
            "slim-test-global-config-{}.toml",
            std::process::id()
        )))
    }
    #[cfg(not(test))]
    {
        directories::ProjectDirs::from("", "", "slim")
            .map(|dirs| dirs.config_dir().join(PROJECT_CONFIG_FILE))
    }
}

/// Persists the selected model and effort into the global config TOML
/// (`%APPDATA%\slim\config\slim.toml`), preserving unknown keys (endpoint, future
/// fields) by editing a parsed table instead of rewriting from scratch.
/// Returns the path written on success so callers can surface it in toasts.
pub fn save_global_model(
    model: &str,
    effort: &str,
    codex_fast: Option<bool>,
) -> Result<PathBuf, String> {
    let path = global_config_path()
        .ok_or_else(|| "unable to resolve the global config directory".to_owned())?;
    save_global_model_to(&path, model, effort, codex_fast)?;
    Ok(path)
}

/// Writes `model`/`effort` into the TOML file at `path`, preserving unknown
/// keys. Exposed for hermetic tests; production uses [`save_global_model`].
fn save_global_model_to(
    path: &Path,
    model: &str,
    effort: &str,
    codex_fast: Option<bool>,
) -> Result<(), String> {
    let _write_guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    let existing = match read_config(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let mut table: toml::Table = existing
        .parse()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    table.insert("model".into(), model.into());
    table.insert("effort".into(), effort.into());
    if let Some(fast) = codex_fast {
        table.insert("codex_fast".into(), fast.into());
    }
    let serialized =
        toml::to_string(&table).map_err(|error| format!("{}: {error}", path.display()))?;
    write_config_atomic(path, serialized.as_bytes())
}

pub fn canonical_provider_key(kind: slim_core::provider::ProviderKind) -> &'static str {
    slim_core::runtime::canonical_subagent_provider_key(kind)
}

pub fn parse_provider_key(raw: &str) -> Option<slim_core::provider::ProviderKind> {
    use slim_core::provider::ProviderKind;
    match raw.trim().to_ascii_lowercase().as_str() {
        "openai-compatible" | "openai" => Some(ProviderKind::OpenAiCompatible),
        "openai-codex" | "codex" => Some(ProviderKind::OpenAiCodex),
        "anthropic" => Some(ProviderKind::Anthropic),
        "opencode-go" | "opencode_go" => Some(ProviderKind::OpenCodeGo),
        "opencode-zen" | "opencode_zen" => Some(ProviderKind::OpenCodeZen),
        "clinepass" | "cline-pass" | "cline_pass" => Some(ProviderKind::ClinePass),
        "command-code" | "command_code" => Some(ProviderKind::CommandCode),
        "xai" => Some(ProviderKind::Xai),
        "open-design" | "open_design" => Some(ProviderKind::OpenDesign),
        "devin" => Some(ProviderKind::Devin),
        "antigravity-cli" | "antigravity_cli" => Some(ProviderKind::AntigravityCli),
        "qoder-cli" | "qoder" | "qoder_cli" => Some(ProviderKind::QoderCli),
        _ => None,
    }
}

/// Persists the `[subagents]` section into the global `slim.toml`, preserving
/// all other keys and tables. Respects `SLIM_CONFIG_FILE`.
pub fn save_global_subagent_config(cfg: &SubagentDefaultConfig) -> Result<PathBuf, String> {
    let path = global_config_path()
        .ok_or_else(|| "unable to resolve the global config directory".to_owned())?;
    save_global_subagent_config_to(&path, cfg)?;
    Ok(path)
}

/// Writes `[subagents]` into the TOML file at `path`, preserving unknown keys.
pub fn save_global_subagent_config_to(
    path: &Path,
    cfg: &SubagentDefaultConfig,
) -> Result<(), String> {
    let _write_guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    let existing = match read_config(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let mut table: toml::Table = existing
        .parse()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let mut sub_table = match table.remove("subagents") {
        Some(toml::Value::Table(existing_sub)) => existing_sub,
        _ => toml::Table::new(),
    };
    sub_table.insert("enabled".into(), toml::Value::Boolean(cfg.enabled));
    match cfg
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        Some(provider) => {
            sub_table.insert("provider".into(), toml::Value::String(provider.to_owned()));
        }
        None => {
            sub_table.remove("provider");
        }
    }
    match cfg
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        Some(model) => {
            sub_table.insert("model".into(), toml::Value::String(model.to_owned()));
        }
        None => {
            sub_table.remove("model");
        }
    }
    table.insert("subagents".into(), toml::Value::Table(sub_table));
    let serialized =
        toml::to_string(&table).map_err(|error| format!("{}: {error}", path.display()))?;
    write_config_atomic(path, serialized.as_bytes())
}

/// Returns `Some(Some(hash))` when non-`[subagents]` config exists, `Some(None)` when
/// only `[subagents]` (or an empty table) is present, and `None` when missing/invalid TOML.
pub fn global_config_fingerprint_without_subagents(path: &Path) -> Option<Option<u64>> {
    let contents = read_config(path).ok()?;
    let mut table: toml::Table = contents.parse().ok()?;
    table.remove("subagents");
    if table.is_empty() {
        return Some(None);
    }
    let serialized = toml::to_string(&table).ok()?;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in serialized.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    Some(Some(h))
}

/// Path of the project config layer for `workspace`.
pub fn project_config_path(workspace: &Path) -> PathBuf {
    workspace.join(PROJECT_CONFIG_FILE)
}

fn toml_string_table(entries: &BTreeMap<String, String>) -> toml::Table {
    entries
        .iter()
        .map(|(key, value)| (key.clone(), toml::Value::String(value.clone())))
        .collect()
}

/// Updates `fields[key]` (a table) key by key, creating it when missing or
/// when the existing value is not a table.
fn merge_into_table(fields: &mut toml::Table, key: &str, update: toml::Table) {
    let slot = fields
        .entry(key)
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if !slot.is_table() {
        *slot = toml::Value::Table(toml::Table::new());
    }
    if let Some(table) = slot.as_table_mut() {
        table.extend(update);
    }
}

/// Writes `[mcp.servers.<name>]` in the TOML at `path`, preserving all other
/// keys. An existing entry is merged, not replaced: only fields set on
/// `server` change; `env`, `headers`, `tool_exposure` and `oauth` update key
/// by key. A new `command` replaces the old one's `args` and `cwd`. Choosing
/// one transport removes the other transport's keys so the entry stays valid.
pub fn upsert_mcp_server_to(
    path: &Path,
    name: &str,
    server: &FileMcpServerConfig,
) -> Result<(), String> {
    write_mcp_server(path, name, server, false)
}

/// Replaces `[mcp.servers.<name>]` outright (no merge with an existing
/// entry); used by tests.
#[cfg(test)]
pub fn replace_mcp_server_to(
    path: &Path,
    name: &str,
    server: &FileMcpServerConfig,
) -> Result<(), String> {
    write_mcp_server(path, name, server, true)
}

/// Whether the TOML at `path` already defines `[mcp.servers.<name>]`.
pub fn mcp_server_defined_in(path: &Path, name: &str) -> Result<bool, String> {
    let _write_guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut table = read_config_table_locked(path)?;
    Ok(mcp_servers_table(&mut table).contains_key(name))
}

/// Returns all server names configured under `[mcp.servers]` in `path`.
pub fn mcp_server_names_in(path: &Path) -> Result<Vec<String>, String> {
    let _write_guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut table = read_config_table_locked(path)?;
    Ok(mcp_servers_table(&mut table).keys().cloned().collect())
}

/// Applies many server entries in one read/parse/write pass under `CONFIG_WRITE_LOCK`.
/// Returns `(written, kept_existing)`.
pub fn apply_mcp_servers_to(
    path: &Path,
    servers: &BTreeMap<String, FileMcpServerConfig>,
    replace_existing: bool,
) -> Result<(Vec<String>, Vec<String>), String> {
    for (name, server) in servers {
        if server.command.is_some() && server.url.is_some() {
            return Err(format!(
                "mcp.servers.{name}: set either command (stdio) or url (http), not both"
            ));
        }
    }
    let _write_guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut table = read_config_table_locked(path)?;
    let mut written = Vec::new();
    let mut kept_existing = Vec::new();
    {
        let entry = mcp_servers_table(&mut table);
        for (name, server) in servers {
            if !replace_existing && entry.contains_key(name) {
                kept_existing.push(name.clone());
                continue;
            }
            write_mcp_server_fields(entry, name, server, replace_existing);
            written.push(name.clone());
        }
    }
    if !written.is_empty() {
        write_config_table_locked(path, &table)?;
    }
    Ok((written, kept_existing))
}

fn write_mcp_server(
    path: &Path,
    name: &str,
    server: &FileMcpServerConfig,
    replace: bool,
) -> Result<(), String> {
    if server.command.is_some() && server.url.is_some() {
        return Err(format!(
            "mcp.servers.{name}: set either command (stdio) or url (http), not both"
        ));
    }
    let _write_guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut table = read_config_table_locked(path)?;
    write_mcp_server_fields(mcp_servers_table(&mut table), name, server, replace);
    write_config_table_locked(path, &table)
}

fn write_mcp_server_fields(
    entry: &mut toml::Table,
    name: &str,
    server: &FileMcpServerConfig,
    replace: bool,
) {
    let mut fields = match entry.remove(name) {
        Some(toml::Value::Table(existing)) if !replace => existing,
        _ => toml::Table::new(),
    };
    if server.command.is_some() {
        // A new command brings its own arguments and working directory: the
        // old ones belong to the command it replaces.
        for key in ["url", "headers", "oauth", "args", "cwd"] {
            fields.remove(key);
        }
    }
    if server.url.is_some() {
        for key in ["command", "args", "env", "cwd"] {
            fields.remove(key);
        }
    }
    if let Some(command) = &server.command {
        fields.insert("command".into(), command.clone().into());
    }
    if let Some(args) = &server.args {
        fields.insert(
            "args".into(),
            toml::Value::Array(args.iter().cloned().map(toml::Value::String).collect()),
        );
    }
    if let Some(env) = &server.env {
        merge_into_table(&mut fields, "env", toml_string_table(env));
    }
    if let Some(cwd) = &server.cwd {
        fields.insert("cwd".into(), cwd.clone().into());
    }
    if let Some(url) = &server.url {
        fields.insert("url".into(), url.clone().into());
    }
    if let Some(headers) = &server.headers {
        merge_into_table(&mut fields, "headers", toml_string_table(headers));
    }
    if let Some(enabled) = server.enabled {
        fields.insert("enabled".into(), enabled.into());
    }
    if let Some(timeout_ms) = server.timeout_ms {
        // TOML integers are i64; an unchecked `as` cast wraps huge values to
        // negatives and writes a file the next load cannot parse.
        fields.insert(
            "timeout_ms".into(),
            i64::try_from(timeout_ms).unwrap_or(i64::MAX).into(),
        );
    }
    if let Some(description) = &server.description {
        fields.insert("description".into(), description.clone().into());
    }
    if let Some(exposure) = server.exposure {
        fields.insert("exposure".into(), exposure.as_str().into());
    }
    if let Some(tool_exposure) = &server.tool_exposure {
        let update = tool_exposure
            .iter()
            .map(|(tool, exposure)| (tool.clone(), toml::Value::from(exposure.as_str())))
            .collect();
        merge_into_table(&mut fields, "tool_exposure", update);
    }
    if let Some(lazy) = server.lazy {
        fields.insert("lazy".into(), lazy.into());
    }
    if let Some(oauth) = &server.oauth {
        let mut update = toml::Table::new();
        for (key, value) in [
            ("client_id", &oauth.client_id),
            ("client_secret", &oauth.client_secret),
            ("scope", &oauth.scope),
            ("client_name", &oauth.client_name),
            ("auth_server_metadata_url", &oauth.auth_server_metadata_url),
        ] {
            if let Some(value) = value {
                update.insert(key.into(), value.clone().into());
            }
        }
        if let Some(port) = oauth.callback_port {
            update.insert("callback_port".into(), i64::from(port).into());
        }
        merge_into_table(&mut fields, "oauth", update);
    }
    entry.insert(name.to_owned(), toml::Value::Table(fields));
}

/// Deletes `[mcp.servers.<name>]` from the first layer that defines it
/// (the workspace's project file first, then global). Returns the edited
/// path, or `None` when the server was not configured anywhere.
pub fn remove_mcp_server(workspace: &Path, name: &str) -> Result<Option<PathBuf>, String> {
    let _write_guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut paths = vec![project_config_path(workspace)];
    if let Some(global) = global_config_path() {
        paths.push(global);
    }
    for path in paths {
        let mut table = match read_config_table_locked(&path) {
            Ok(table) => table,
            Err(_) if !path.exists() => continue,
            Err(error) => return Err(error),
        };
        if mcp_servers_table(&mut table).remove(name).is_some() {
            write_config_table_locked(&path, &table)?;
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// Deletes `[mcp.servers.<name>]` from the TOML at `path` only. `true` when it
/// was there.
pub fn remove_mcp_server_from(path: &Path, name: &str) -> Result<bool, String> {
    let _write_guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut table = read_config_table_locked(path)?;
    if mcp_servers_table(&mut table).remove(name).is_none() {
        return Ok(false);
    }
    write_config_table_locked(path, &table)?;
    Ok(true)
}

/// Undoes a project "disable-only" override: when `[mcp.servers.<name>]` in
/// the TOML at `path` holds nothing but `enabled = false`, the entry is
/// deleted (the server is then governed by the file that really defines it)
/// and `true` is returned. Any other entry is left alone and gives `false`.
/// Writing `enabled = true` instead would turn the override into a project
/// definition that needs the workspace to be trusted.
pub fn clear_mcp_disable_override_to(path: &Path, name: &str) -> Result<bool, String> {
    let _write_guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut table = read_config_table_locked(path)?;
    let servers = mcp_servers_table(&mut table);
    let only_disabled = servers
        .get(name)
        .and_then(toml::Value::as_table)
        .is_some_and(|entry| {
            entry.len() == 1 && entry.get("enabled").and_then(toml::Value::as_bool) == Some(false)
        });
    if !only_disabled {
        return Ok(false);
    }
    servers.remove(name);
    write_config_table_locked(path, &table)?;
    Ok(true)
}

fn read_config_table_locked(path: &Path) -> Result<toml::Table, String> {
    match read_config(path) {
        Ok(contents) => contents
            .parse()
            .map_err(|error| format!("{}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn mcp_servers_table(table: &mut toml::Table) -> &mut toml::Table {
    let mcp = table
        .entry("mcp")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if !mcp.is_table() {
        *mcp = toml::Value::Table(toml::Table::new());
    }
    let servers = mcp
        .as_table_mut()
        .expect("mcp table")
        .entry("servers")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if !servers.is_table() {
        *servers = toml::Value::Table(toml::Table::new());
    }
    servers.as_table_mut().expect("servers table")
}

fn write_config_table_locked(path: &Path, table: &toml::Table) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    let serialized =
        toml::to_string(table).map_err(|error| format!("{}: {error}", path.display()))?;
    write_config_atomic(path, serialized.as_bytes())
}

fn write_config_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{}: missing parent directory", path.display()))?;
    let temporary = parent.join(format!(
        ".slim-config-{}-{}.tmp",
        std::process::id(),
        CONFIG_TEMP_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut open = OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = open
            .open(&temporary)
            .map_err(|error| format!("{}: {error}", temporary.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let target_mode = match fs::symlink_metadata(path) {
                Ok(meta) if meta.mode() & 0o077 == 0 => meta.mode() & 0o600,
                _ => 0o600,
            };
            file.set_permissions(fs::Permissions::from_mode(target_mode))
                .map_err(|error| format!("{}: {error}", temporary.display()))?;
        }
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|error| format!("{}: {error}", temporary.display()))?;
        drop(file);
        replace_config_file(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(windows)]
fn replace_config_file(source: &Path, destination: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let source_wide = source
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    let destination_wide = destination
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        let success = unsafe {
            MoveFileExW(
                source_wide.as_ptr(),
                destination_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if success != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(5 | 32 | 33)) || Instant::now() >= deadline {
            return Err(format!("{}: {error}", destination.display()));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(not(windows))]
fn replace_config_file(source: &Path, destination: &Path) -> Result<(), String> {
    fs::rename(source, destination).map_err(|error| format!("{}: {error}", destination.display()))
}

/// Loads global first, then the project `slim.toml` in the current directory.
/// Later layers override keys they set and fill remaining gaps (`project`
/// wins over `global`).
pub fn load_layered() -> Result<LayeredConfig, String> {
    load_layered_with_project(PathBuf::from(PROJECT_CONFIG_FILE))
}

/// Like [`load_layered`] but reads the project layer from `workspace`, the
/// root MCP servers and sessions actually run in. It differs from the process
/// directory when a session is resumed from its recorded workspace.
pub fn load_layered_for(workspace: &Path) -> Result<LayeredConfig, String> {
    load_layered_with_project(project_config_path(workspace))
}

/// [`load_layered_for`] plus the host's `--mcp-config` file, read last. Only
/// its `[mcp]` section counts, and its servers need no project trust: the
/// host that started the run chose them. A named file that is missing is an
/// error, never silently skipped.
pub(crate) fn load_layered_with_host(
    workspace: &Path,
    host: Option<&Path>,
) -> Result<LayeredConfig, String> {
    let mut layered = load_layered_for(workspace)?;
    if let Some(path) = host {
        merge_host_mcp(&mut layered, path)?;
    }
    Ok(layered)
}

/// Merges only the `[mcp]` section of the host file over `layered`, as a
/// trusted (global-origin) layer. See [`load_layered_with_host`].
pub(crate) fn merge_host_mcp(layered: &mut LayeredConfig, path: &Path) -> Result<(), String> {
    let config = FileConfig::load(path)?
        .ok_or_else(|| format!("{}: --mcp-config file not found", path.display()))?;
    if let Some(servers) = config.mcp.as_ref().and_then(|mcp| mcp.servers.as_ref()) {
        for (name, server) in servers {
            if let Some(error) = layer_server_error(name, server) {
                return Err(error);
            }
        }
    }
    let mcp_only = FileConfig {
        mcp: config.mcp,
        ..FileConfig::default()
    };
    merge_layer_as(layered, mcp_only, McpOrigin::Global);
    Ok(())
}

fn load_layered_with_project(project: PathBuf) -> Result<LayeredConfig, String> {
    let mut config = load_layers(layer_paths(project))?;
    // A file value is a default, not an explicit ProviderRunOptions override.
    // Leave env-backed values unset so the shared resolvers validate them;
    // invalid/empty environment settings must not silently fall back to TOML.
    config.max_mutating_tool_calls = file_default(
        config.max_mutating_tool_calls,
        "SLIM_MAX_MUTATING_TOOL_CALLS",
    );
    config.max_read_tool_calls =
        file_default(config.max_read_tool_calls, "SLIM_MAX_READ_TOOL_CALLS");
    config.max_total_tool_calls =
        file_default(config.max_total_tool_calls, "SLIM_MAX_TOTAL_TOOL_CALLS");
    config.max_turns = file_default(config.max_turns, "SLIM_MAX_TURNS");
    config.max_output_tokens = file_default(config.max_output_tokens, "SLIM_MAX_OUTPUT_TOKENS");
    config.timeout_secs = file_default(config.timeout_secs, "SLIM_TIMEOUT_SECS");
    config.time_budget_secs = file_default(config.time_budget_secs, "SLIM_TIME_BUDGET_SECS");
    config.max_result_bytes = file_default(config.max_result_bytes, "SLIM_MAX_RESULT_BYTES");
    config.mcp.validate()?;
    Ok(config)
}

/// Config layers in precedence order: the global file (when a home exists),
/// then the project file, which wins.
fn layer_paths(project: PathBuf) -> Vec<(PathBuf, McpOrigin)> {
    let mut layers = Vec::new();
    if let Some(global) = global_config_path() {
        layers.push((global, McpOrigin::Global));
    }
    layers.push((project, McpOrigin::Project));
    layers
}

fn file_default<T>(value: Option<T>, env_key: &str) -> Option<T> {
    value.filter(|_| std::env::var_os(env_key).is_none())
}

fn load_layers(
    layers: impl IntoIterator<Item = (PathBuf, McpOrigin)>,
) -> Result<LayeredConfig, String> {
    let mut layered = LayeredConfig::default();
    for (path, origin) in layers {
        if let Some(config) = FileConfig::load(&path)? {
            // Per-layer rejection: one file setting both transports is a
            // typo; merging then can no longer detect it (a layer's `command`
            // legitimately clears an inherited `url` and vice versa).
            if let Some(servers) = config.mcp.as_ref().and_then(|mcp| mcp.servers.as_ref()) {
                for (name, server) in servers {
                    if let Some(error) = layer_server_error(name, server) {
                        return Err(error);
                    }
                }
            }
            merge_layer_as(&mut layered, config, origin);
        }
    }
    Ok(layered)
}

/// Per-layer rule for one server entry (see [`load_layers`]).
fn layer_server_error(name: &str, server: &FileMcpServerConfig) -> Option<String> {
    if server.command.is_some() && server.url.is_some() {
        return Some(format!(
            "mcp.servers.{name}: set either command (stdio) or url (http), not both"
        ));
    }
    if server.url.is_some() && server.cwd.is_some() {
        return Some(format!(
            "mcp.servers.{name}: cwd applies to stdio servers (command) only"
        ));
    }
    if server.command.is_some() && server.oauth.is_some() {
        return Some(format!(
            "mcp.servers.{name}: oauth applies to HTTP servers (url) only"
        ));
    }
    None
}

/// Like [`load_layered_for`] for the MCP CLI: one invalid server entry does not
/// fail the load. Invalid entries are dropped from the result and returned as
/// `(name, error)` so `slim mcp list` can report them next to the good ones.
/// A file that cannot be read or parsed is still an error.
pub(crate) fn load_layered_lenient_for(
    workspace: &Path,
) -> Result<(LayeredConfig, Vec<(String, String)>), String> {
    let mut layered = LayeredConfig::default();
    let mut invalid: BTreeMap<String, String> = BTreeMap::new();
    for (path, origin) in layer_paths(project_config_path(workspace)) {
        let Some(mut config) = FileConfig::load(&path)? else {
            continue;
        };
        if let Some(servers) = config.mcp.as_mut().and_then(|mcp| mcp.servers.as_mut()) {
            servers.retain(|name, server| match layer_server_error(name, server) {
                Some(error) => {
                    invalid.entry(name.clone()).or_insert(error);
                    false
                }
                None => true,
            });
        }
        merge_layer_as(&mut layered, config, origin);
    }
    // An entry invalid in one layer is invalid as a whole: showing the other
    // layer's version would hide the error.
    layered
        .mcp
        .servers
        .retain(|name, _| !invalid.contains_key(name));
    // Merged entries are checked one at a time, then added together so a name
    // collision blames the later name only.
    let candidates = std::mem::take(&mut layered.mcp.servers);
    let mut accepted = McpConfig {
        startup_wait_ms: layered.mcp.startup_wait_ms,
        ..McpConfig::default()
    };
    accepted.validate()?;
    for (name, server) in candidates {
        accepted.servers.insert(name.clone(), server);
        if let Err(error) = accepted.validate() {
            accepted.servers.remove(&name);
            invalid.insert(name, error);
        }
    }
    layered.mcp = accepted;
    Ok((layered, invalid.into_iter().collect()))
}

/// A project entry that only turns a server off cannot start anything, so it
/// does not need the workspace to be trusted.
fn is_disable_only(server: &FileMcpServerConfig) -> bool {
    server.enabled == Some(false)
        && FileMcpServerConfig {
            enabled: None,
            ..server.clone()
        } == FileMcpServerConfig::default()
}

pub(crate) fn merge_layer(target: &mut LayeredConfig, source: FileConfig) {
    merge_layer_as(target, source, McpOrigin::Global);
}

/// Copies each `Option` field the source layer sets over the same-named
/// `Option` field of the target; unset fields leave the target untouched.
macro_rules! overlay_option {
    ($target:expr, $source:expr; $($field:ident),+ $(,)?) => {
        $(
            if $source.$field.is_some() {
                $target.$field = $source.$field;
            }
        )+
    };
}

/// Like [`overlay_option!`] for targets that hold a plain value: a set source
/// field replaces it.
macro_rules! overlay_value {
    ($target:expr, $source:expr; $($field:ident),+ $(,)?) => {
        $(
            if let Some(value) = $source.$field {
                $target.$field = value;
            }
        )+
    };
}

pub(crate) fn merge_layer_as(target: &mut LayeredConfig, source: FileConfig, origin: McpOrigin) {
    if origin == McpOrigin::Project {
        if source.endpoint.is_some() {
            target.project_endpoint = source.endpoint;
        }
    } else if source.endpoint.is_some() {
        target.endpoint = source.endpoint;
    }
    overlay_option!(target, source; model, effort, codex_fast, max_mutating_tool_calls, max_read_tool_calls, max_total_tool_calls, max_turns, max_output_tokens, timeout_secs, time_budget_secs, max_result_bytes);
    if let Some(jobs) = source.shell_jobs {
        overlay_value!(
            target.shell_jobs, jobs;
            max_running, max_retained, memory_bytes, interrupt_grace_ms
        );
    }
    if let Some(mcp) = source.mcp {
        if let Some(wait) = mcp.startup_wait_ms {
            target.mcp.startup_wait_ms = Some(wait);
        }
        if let Some(servers) = mcp.servers {
            for (name, server) in servers {
                let touches_beyond_disable = !is_disable_only(&server);
                let entry = target.mcp.servers.entry(name).or_default();
                // The project layer owns an entry once it sets anything but
                // `enabled = false` (which can only reduce what runs).
                if origin == McpOrigin::Project && touches_beyond_disable {
                    entry.origin = McpOrigin::Project;
                }
                // A layer that picks one transport clears the other's keys so
                // `command`+`url` never coexist in the merged entry.
                if let Some(command) = server.command {
                    entry.command = Some(command);
                    entry.url = None;
                    entry.headers.clear();
                    entry.oauth = None;
                }
                if let Some(args) = server.args {
                    entry.args = args;
                }
                if let Some(env) = server.env {
                    entry.env.extend(env);
                }
                if let Some(url) = server.url {
                    entry.url = Some(url);
                    entry.command = None;
                    entry.args.clear();
                    entry.env.clear();
                    entry.cwd = None;
                }
                if let Some(headers) = server.headers {
                    entry.headers.extend(headers);
                }
                // `cwd` comes after the `url` branch above, which clears it.
                overlay_option!(entry, server; cwd, description);
                overlay_value!(entry, server; enabled, timeout_ms, exposure);
                if let Some(tool_exposure) = server.tool_exposure {
                    entry.tool_exposure.extend(tool_exposure);
                }
                overlay_value!(entry, server; lazy);
                if let Some(oauth) = server.oauth {
                    let merged = entry.oauth.get_or_insert_with(McpOAuthConfig::default);
                    overlay_option!(
                        merged, oauth;
                        client_id, client_secret, callback_port, scope, client_name,
                        auth_server_metadata_url
                    );
                }
            }
        }
    }
    if let Some(compaction) = source.compaction {
        overlay_option!(
            target.compaction, compaction;
            enabled, reserve_tokens, keep_recent_tokens, summary_max_bytes,
            manual_instructions_max_bytes, summary_model, speculative
        );
    }
    // `[subagents]` is strictly global-only: ignore project overrides for security.
    if origin == McpOrigin::Global {
        if let Some(subagents) = source.subagents {
            if let Some(enabled) = subagents.enabled {
                target.subagents.enabled = enabled;
            }
            if subagents.provider.is_some() {
                target.subagents.provider = subagents
                    .provider
                    .map(|p| p.trim().to_owned())
                    .filter(|p| !p.is_empty());
            }
            if subagents.model.is_some() {
                target.subagents.model = subagents
                    .model
                    .map(|m| m.trim().to_owned())
                    .filter(|m| !m.is_empty());
            }
        }
    }
}

