use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use serde_json::{json, Value};

use crate::mcp::client::{ClientContext, McpLog, McpProgressSink, McpServerHandshake};
use crate::mcp::http::{is_transient_error, HttpConnection};
use crate::mcp::oauth::McpAuth;
use crate::mcp::spec::{
    McpCancellation, McpCleanupStatus, McpConnection, McpError, McpExposure, McpInterruption,
    McpRequestOutcome, McpServerBlock, McpServerInfo, McpServerSpec, McpServerStatus,
    McpToolSummary, McpTransport, DEFAULT_MCP_STARTUP_WAIT, MCP_PROTOCOL_VERSION,
};
use crate::mcp::stdio::StdioConnection;
use crate::mcp::tools_cache::ToolsDiskCache;
use crate::process::ExecutableResolver;
use crate::sync::{lock_mutex, read_lock, write_lock};

mod discovery;
mod resources;
pub(crate) use resources::clean_text;
pub use resources::{
    is_mcp_app_resource, McpResourceCounts, McpResourceItem, McpResourceListing, McpResourcePage,
    McpResourceTargets,
};

const MAX_TOOLS_PER_SERVER: usize = 256;
const MAX_LIST_SERVERS: usize = 64;
const MAX_LIST_TOOLS_PER_SERVER: usize = 32;
const MAX_DESCRIBE_BYTES: usize = 16 * 1024;
const MAX_TOOLS_PAGES: usize = 8;
const MAX_TOOLS_CURSOR_BYTES: usize = 4096;
/// Pauses before the retries of an HTTP connect that failed transiently
/// (network error, 408, 429, 5xx except 501). stdio connects are not retried.
const CONNECT_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(250), Duration::from_millis(1000)];

/// Outcome of waiting for servers that connect in the background.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct McpStartupWait {
    /// Direct-exposure servers that had not finished connecting when the
    /// wait ended. Empty: nothing was left to wait for.
    pub still_connecting: Vec<String>,
}

/// Header/env values, OAuth tokens and client secrets of every server.
fn collect_sensitive_values(servers: &RwLock<BTreeMap<String, Arc<ServerEntry>>>) -> Vec<String> {
    read_lock(servers)
        .values()
        .flat_map(|entry| {
            let mut values: Vec<String> =
                entry.spec.transport.sensitive_values().cloned().collect();
            if let Some(secret) = entry
                .spec
                .options
                .oauth
                .as_ref()
                .and_then(|oauth| oauth.client_secret.as_ref())
            {
                values.push(secret.clone());
            }
            // OAuth tokens and the registered client secret.
            if let Some(handle) = &entry.spec.options.auth {
                values.extend(handle.0.sensitive_values());
            }
            values
        })
        .collect()
}

/// Moves the potential teardown (process kill + thread joins, ~0.5 s) off the
/// caller: the last `Arc` drop runs `StdioConnection::drop` synchronously and
/// must not stall an executor thread or a `servers` write-lock hold.
fn drop_detached<T: Send + 'static>(value: T) {
    std::thread::spawn(move || drop(value));
}

fn drop_detached_opt<T: Send + 'static>(value: Option<T>) {
    if let Some(value) = value {
        drop_detached(value);
    }
}

fn drop_detached_vec<T: Send + 'static>(values: Vec<T>) {
    if !values.is_empty() {
        drop_detached(values);
    }
}

/// Owns every configured MCP server and its lazily established connection.
const MCP_READONLY_CACHE_MAX_ENTRIES: usize = 256;
const MCP_READONLY_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const MCP_READONLY_CACHE_TTL: Duration = Duration::from_secs(60);

static MCP_READONLY_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static MCP_READONLY_CACHE_MISSES: AtomicU64 = AtomicU64::new(0);

/// Process-wide (hits, misses) for the shared MCP read-only call cache.
pub fn read_only_cache_stats() -> (u64, u64) {
    (
        MCP_READONLY_CACHE_HITS.load(Ordering::Relaxed),
        MCP_READONLY_CACHE_MISSES.load(Ordering::Relaxed),
    )
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct McpCallCacheKey {
    server: String,
    tool: String,
    args_hash: [u8; 32],
    generation: u64,
}

struct CachedMcpCall {
    value: Value,
    bytes: usize,
    stored_at: std::time::Instant,
    last_used: u64,
}

fn estimate_json_value_bytes(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(_) => 16,
        Value::String(s) => s.len() + 2,
        Value::Array(items) => {
            2 + items
                .iter()
                .map(|v| estimate_json_value_bytes(v) + 1)
                .sum::<usize>()
        }
        Value::Object(map) => {
            2 + map
                .iter()
                .map(|(k, v)| k.len() + 4 + estimate_json_value_bytes(v))
                .sum::<usize>()
        }
    }
}

#[derive(Default)]
struct McpToolCallCache {
    entries: std::collections::HashMap<McpCallCacheKey, CachedMcpCall>,
    total_bytes: usize,
    clock: u64,
}

impl McpToolCallCache {
    fn get(&mut self, key: &McpCallCacheKey) -> Option<Value> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|e| e.stored_at.elapsed() >= MCP_READONLY_CACHE_TTL);
        if expired {
            if let Some(removed) = self.entries.remove(key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
            return None;
        }
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        if let Some(entry) = self.entries.get_mut(key) {
            entry.last_used = clock;
            MCP_READONLY_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
            return Some(entry.value.clone());
        }
        None
    }

    fn insert(&mut self, key: McpCallCacheKey, value: Value) {
        let bytes = estimate_json_value_bytes(&value);
        if bytes > MCP_READONLY_CACHE_MAX_BYTES / 4 {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
        }
        while (self.entries.len() >= MCP_READONLY_CACHE_MAX_ENTRIES
            || self.total_bytes.saturating_add(bytes) > MCP_READONLY_CACHE_MAX_BYTES)
            && !self.entries.is_empty()
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
        self.clock = self.clock.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            CachedMcpCall {
                value,
                bytes,
                stored_at: std::time::Instant::now(),
                last_used: self.clock,
            },
        );
    }

    fn invalidate_server(&mut self, server: &str) {
        let mut removed_bytes = 0usize;
        self.entries.retain(|k, v| {
            if k.server == server {
                removed_bytes = removed_bytes.saturating_add(v.bytes);
                false
            } else {
                true
            }
        });
        self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

#[derive(Default)]
struct CachedMcpSecrets {
    generation: Option<u64>,
    values: Arc<[String]>,
}

fn empty_secrets_arc() -> Arc<[String]> {
    static EMPTY: std::sync::OnceLock<Arc<[String]>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::from(Vec::<String>::new())))
}

fn entry_has_static_secrets(entry: &ServerEntry) -> bool {
    entry.spec.transport.sensitive_values().next().is_some()
        || entry
            .spec
            .options
            .oauth
            .as_ref()
            .and_then(|oauth| oauth.client_secret.as_ref())
            .is_some()
}

fn scan_server_secret_flags(
    servers: &BTreeMap<String, Arc<ServerEntry>>,
) -> (bool, bool) {
    let mut has_static = false;
    let mut has_oauth = false;
    for entry in servers.values() {
        if !has_static && entry_has_static_secrets(entry) {
            has_static = true;
        }
        if !has_oauth && entry.spec.options.auth.is_some() {
            has_oauth = true;
        }
        if has_static && has_oauth {
            break;
        }
    }
    (has_static, has_oauth)
}

/// Manages the lifecycle and RPC calls of configured MCP servers.
///
/// Nothing is spawned or connected at construction: the first `list_tools`,
/// `describe`, or `call` (or a `/mcp` test) performs the handshake. All state
/// transitions bump `revision` so UIs can poll cheaply.
pub struct McpManager {
    cwd: PathBuf,
    resolver: ExecutableResolver,
    /// Optional shared project-wide manager; when set, `self.servers` holds
    /// session-private overlays (e.g. per-member `slim_swarm`) that never
    /// leak to sibling sessions and never tear down `parent` on `disconnect_all`.
    parent: Option<Arc<McpManager>>,
    servers: Arc<RwLock<BTreeMap<String, Arc<ServerEntry>>>>,
    revision: AtomicU64,
    /// Monotonic counter bumped whenever configured server secrets or OAuth
    /// tokens change so callers can skip cloning unchanged secret lists.
    secrets_generation: AtomicU64,
    has_static_secrets: AtomicBool,
    has_oauth: AtomicBool,
    cached_secrets: Mutex<CachedMcpSecrets>,
    /// Where servers' `notifications/message` log entries go, if anywhere.
    log: Option<Arc<McpLog>>,
    /// Woken on every state change (`revision` bump) for waiters.
    changed: tokio::sync::Notify,
    /// Cancels the background connects of this session on shutdown.
    startup_cancel: Mutex<Option<McpCancellation>>,
    /// How long the first model request waits for direct-exposure servers.
    startup_wait_ms: AtomicU64,
    /// The first wait already happened; later runs do not wait again.
    startup_wait_spent: AtomicBool,
    /// Provider names of direct tools and the declarations built from them.
    direct: Mutex<crate::mcp::exposure::DirectState>,
    /// Complete resource listings per server (see `resources`).
    resource_cache: resources::ResourceCache,
    /// Shared LRU cache for read-only, non-destructive MCP tool calls.
    tool_call_cache: Mutex<McpToolCallCache>,
    /// On-disk catalogs (see [`Self::with_tools_cache_dir`]); `None`: off.
    tools_cache: Option<Arc<ToolsDiskCache>>,
}

struct ServerEntry {
    spec: McpServerSpec,
    status: RwLock<McpServerStatus>,
    /// `initialize` result of the live connection; cleared with it.
    handshake: RwLock<Option<Arc<McpServerHandshake>>>,
    /// Catalog of the last time this entry was `Ready`. Direct tools stay
    /// declared from it while the server is reconnecting or was dropped by a
    /// cancellation, so the request's tool set does not change under the
    /// prompt cache.
    last_tools: RwLock<Option<Arc<Vec<McpToolSummary>>>>,
    /// Handshake instructions that go with `last_tools`, shown while no live
    /// handshake exists.
    last_instructions: RwLock<Option<String>>,
    /// Digest of the catalog file this entry last read or wrote.
    catalog_digest: Mutex<Option<[u8; 32]>>,
    connection: tokio::sync::Mutex<Option<Arc<dyn McpConnection>>>,
    generation: AtomicU64,
    /// True only when injected in-process by the host (`insert_connection`).
    in_process_host: bool,
    /// Bumped before and after non-read-only calls so in-flight read-only calls
    /// do not cache stale responses after a concurrent write.
    mutation_epoch: AtomicU64,
    /// A background connect for this entry was scheduled and has not ended.
    startup_pending: AtomicBool,
}

/// Clears an entry's background-connect flag when the task ends, however it
/// ends, and wakes whoever waits for it.
struct StartupGuard {
    entry: Arc<ServerEntry>,
    manager: Weak<McpManager>,
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        self.entry.startup_pending.store(false, Ordering::Release);
        if let Some(manager) = self.manager.upgrade() {
            manager.bump_for(&self.entry.spec.name);
        }
    }
}

impl McpManager {
    pub fn new(
        specs: BTreeMap<String, McpServerSpec>,
        cwd: PathBuf,
        resolver: ExecutableResolver,
    ) -> Self {
        let servers: BTreeMap<String, Arc<ServerEntry>> = specs
            .into_values()
            .map(|spec| (spec.name.clone(), Arc::new(ServerEntry::new(spec))))
            .collect();
        let (has_static, has_oauth) = scan_server_secret_flags(&servers);
        Self {
            cwd,
            resolver,
            parent: None,
            servers: Arc::new(RwLock::new(servers)),
            revision: AtomicU64::new(0),
            secrets_generation: AtomicU64::new(1),
            has_static_secrets: AtomicBool::new(has_static),
            has_oauth: AtomicBool::new(has_oauth),
            cached_secrets: Mutex::new(CachedMcpSecrets::default()),
            log: None,
            changed: tokio::sync::Notify::new(),
            startup_cancel: Mutex::new(None),
            startup_wait_ms: AtomicU64::new(DEFAULT_MCP_STARTUP_WAIT.as_millis() as u64),
            startup_wait_spent: AtomicBool::new(false),
            direct: Mutex::new(Default::default()),
            resource_cache: resources::ResourceCache::default(),
            tool_call_cache: Mutex::new(McpToolCallCache::default()),
            tools_cache: None,
        }
    }

    /// Creates a lightweight per-session overlay backed by a shared project-wide
    /// `parent` manager. Calls to [`Self::insert_connection`] stay private to
    /// this overlay (e.g. per-member `slim_swarm`), while all other servers are
    /// transparently served by `parent`. [`Self::disconnect_all`] tears down
    /// only local overlays and never disconnects `parent`.
    pub fn with_session_overlays(parent: Arc<McpManager>) -> Arc<Self> {
        Arc::new(Self {
            cwd: parent.cwd.clone(),
            resolver: parent.resolver.clone(),
            parent: Some(Arc::clone(&parent)),
            servers: Arc::new(RwLock::new(BTreeMap::new())),
            revision: AtomicU64::new(0),
            secrets_generation: AtomicU64::new(1),
            has_static_secrets: AtomicBool::new(false),
            has_oauth: AtomicBool::new(false),
            cached_secrets: Mutex::new(CachedMcpSecrets::default()),
            log: parent.log.clone(),
            changed: tokio::sync::Notify::new(),
            startup_cancel: Mutex::new(None),
            startup_wait_ms: AtomicU64::new(parent.startup_wait_ms.load(Ordering::Relaxed)),
            startup_wait_spent: AtomicBool::new(false),
            direct: Mutex::new(Default::default()),
            resource_cache: resources::ResourceCache::default(),
            tool_call_cache: Mutex::new(McpToolCallCache::default()),
            tools_cache: parent.tools_cache.clone(),
        })
    }

    /// True if this manager is a session overlay wrapping a shared project manager.
    pub fn has_shared_parent(&self) -> bool {
        self.parent.is_some()
    }

    /// Appends server log messages (`notifications/message`) to `path`
    /// (`<config dir>/logs/mcp.log`). Entries are redacted with the secrets
    /// this manager holds when each entry is written, so tokens obtained or
    /// rotated after construction (sign-in, refresh) are covered too.
    pub fn with_log_path(mut self, path: PathBuf) -> Self {
        let log = Arc::new(McpLog::new(path));
        let servers = Arc::downgrade(&self.servers);
        log.set_secret_source(Arc::new(move || {
            servers
                .upgrade()
                .map(|servers| collect_sensitive_values(&servers))
                .unwrap_or_default()
        }));
        self.log = Some(log);
        self
    }

    /// Keeps each server's last catalog in `dir` (see `tools_cache`): a new
    /// process declares and searches a server's tools from it while the
    /// handshake runs, the first model request does not wait for a direct
    /// server that has one, and the live `tools/list` replaces it (bumping
    /// the revision) when it arrives. Calls still connect first.
    pub fn with_tools_cache_dir(mut self, dir: PathBuf) -> Self {
        self.tools_cache = Some(Arc::new(ToolsDiskCache::new(dir)));
        let entries: Vec<Arc<ServerEntry>> = read_lock(&self.servers).values().cloned().collect();
        let mut problems = Vec::new();
        for entry in &entries {
            self.seed_from_disk(entry, &mut problems);
        }
        self.log_cache_problems(problems);
        self
    }

    /// A configured entry, with its cached catalog when there is one. Read
    /// errors go to `problems`: callers may hold the server table lock,
    /// which the log's redaction reads.
    fn new_entry(
        &self,
        spec: McpServerSpec,
        problems: &mut Vec<(String, String)>,
    ) -> Arc<ServerEntry> {
        let entry = Arc::new(ServerEntry::new(spec));
        self.seed_from_disk(&entry, problems);
        entry
    }

    fn seed_from_disk(&self, entry: &ServerEntry, problems: &mut Vec<(String, String)>) {
        let Some(cache) = &self.tools_cache else {
            return;
        };
        if !entry.spec.enabled || entry.spec.options.block.is_some() {
            return;
        }
        match cache.load(&entry.spec, &self.cwd) {
            Ok(Some(catalog)) => {
                *write_lock(&entry.last_tools) = Some(catalog.tools);
                *write_lock(&entry.last_instructions) = catalog.instructions;
                *lock_mutex(&entry.catalog_digest) = Some(catalog.digest);
            }
            Ok(None) => {}
            Err(error) => problems.push((entry.spec.name.clone(), format!("ignored: {error}"))),
        }
    }

    /// Cache read/write problems go to the MCP log (`<config>/logs/mcp.log`);
    /// the server then simply connects uncached.
    fn log_cache_problems(&self, problems: Vec<(String, String)>) {
        let Some(log) = &self.log else {
            return;
        };
        for (server, text) in problems {
            log.write(
                &server,
                &json!({"level": "warning", "logger": "slim.tools-cache", "data": text}),
            );
        }
    }

    /// Records the catalog a live connection reported, in memory and (when
    /// enabled and changed) on disk, off the async workers.
    fn remember_catalog(
        &self,
        entry: &Arc<ServerEntry>,
        tools: &Arc<Vec<McpToolSummary>>,
        instructions: Option<String>,
    ) {
        *write_lock(&entry.last_instructions) = instructions.clone();
        let Some(cache) = self.tools_cache.clone() else {
            return;
        };
        let secrets = self.sensitive_values();
        let entry = Arc::clone(entry);
        let tools = Arc::clone(tools);
        let workspace = self.cwd.clone();
        let log = self.log.clone();
        let job = move || {
            let result = ToolsDiskCache::encode(&entry.spec, &tools, instructions.as_deref(), &secrets)
                .and_then(|(bytes, digest)| {
                    let mut current = lock_mutex(&entry.catalog_digest);
                    if *current == Some(digest) {
                        return Ok(());
                    }
                    cache.store(&entry.spec, &workspace, &bytes)?;
                    *current = Some(digest);
                    Ok(())
                });
            if let (Err(error), Some(log)) = (result, log) {
                log.write(
                    &entry.spec.name,
                    &json!({"level": "warning", "logger": "slim.tools-cache", "data": format!("not saved: {error}")}),
                );
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(job)),
            Err(_) => job(),
        }
    }

    /// Test hook: registers a server backed by a prebuilt connection so the
    /// agent loop can be exercised without a real process or socket.
    pub fn insert_connection(
        &self,
        spec: McpServerSpec,
        connection: Arc<dyn McpConnection>,
        tools: Vec<McpToolSummary>,
    ) {
        let tools = Arc::new(tools);
        let entry = Arc::new(ServerEntry {
            status: RwLock::new(McpServerStatus::Ready {
                tools: Arc::clone(&tools),
            }),
            handshake: RwLock::new(None),
            last_tools: RwLock::new(Some(tools)),
            last_instructions: RwLock::new(None),
            catalog_digest: Mutex::new(None),
            connection: tokio::sync::Mutex::new(Some(connection)),
            generation: AtomicU64::new(0),
            in_process_host: true,
            mutation_epoch: AtomicU64::new(0),
            startup_pending: AtomicBool::new(false),
            spec,
        });
        {
            let mut servers = write_lock(&self.servers);
            servers.insert(entry.spec.name.clone(), entry);
            self.update_secret_flags_locked(&servers);
        }
        self.bump_secrets();
        self.bump();
    }

    pub fn is_empty(&self) -> bool {
        read_lock(&self.servers).is_empty()
            && self.parent.as_ref().is_none_or(|parent| parent.is_empty())
    }

    pub fn has_enabled_servers(&self) -> bool {
        read_lock(&self.servers)
            .values()
            .any(|entry| entry.spec.enabled)
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.has_enabled_servers())
    }

    pub fn revision(&self) -> u64 {
        let local = self.revision.load(Ordering::Relaxed);
        let parent = self
            .parent
            .as_ref()
            .map_or(0, |parent| parent.revision());
        local.wrapping_add(parent)
    }

    fn update_secret_flags_locked(&self, servers: &BTreeMap<String, Arc<ServerEntry>>) {
        let (has_static, has_oauth) = scan_server_secret_flags(servers);
        self.has_static_secrets.store(has_static, Ordering::Release);
        self.has_oauth.store(has_oauth, Ordering::Release);
    }

    fn has_any_static_secrets(&self) -> bool {
        self.has_static_secrets.load(Ordering::Acquire)
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.has_any_static_secrets())
    }

    fn has_any_oauth(&self) -> bool {
        self.has_oauth.load(Ordering::Acquire)
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.has_any_oauth())
    }

    fn bump_secrets(&self) {
        self.secrets_generation.fetch_add(1, Ordering::AcqRel);
    }

    fn raw_secrets_generation(&self) -> u64 {
        let mut acc = 0xcbf2_9ce4_8422_2325_u64;
        let mut mix = |value: u64| {
            acc ^= value;
            acc = acc.wrapping_mul(0x0000_0100_0000_01b3);
        };
        mix(self.secrets_generation.load(Ordering::Acquire));
        if self.has_oauth.load(Ordering::Acquire) {
            for (index, entry) in read_lock(&self.servers).values().enumerate() {
                if let Some(handle) = &entry.spec.options.auth {
                    mix(index as u64 + 1);
                    mix(handle.0.secrets_generation());
                }
            }
        }
        if let Some(parent) = &self.parent {
            mix(parent.raw_secrets_generation());
        }
        acc
    }

    /// Monotonic generation for configured and OAuth sensitive values.
    /// Reads only atomic counters even when OAuth handles are configured.
    pub fn secrets_generation(&self) -> u64 {
        self.raw_secrets_generation()
    }

    /// Shared snapshot of sensitive values across all servers; skips walking
    /// the server table and cloning strings when unchanged.
    pub fn sensitive_values_shared(&self) -> Arc<[String]> {
        if !self.has_any_oauth() && !self.has_any_static_secrets() {
            return empty_secrets_arc();
        }
        let gen = self.raw_secrets_generation();
        {
            let cached = lock_mutex(&self.cached_secrets);
            if cached.generation == Some(gen) {
                return Arc::clone(&cached.values);
            }
        }
        let mut values = collect_sensitive_values(&self.servers);
        if let Some(parent) = &self.parent {
            values.extend(parent.sensitive_values_shared().iter().cloned());
        }
        let shared: Arc<[String]> = Arc::from(values);
        let mut cached = lock_mutex(&self.cached_secrets);
        if cached.generation == Some(gen) {
            return Arc::clone(&cached.values);
        }
        cached.generation = Some(gen);
        cached.values = Arc::clone(&shared);
        shared
    }

    /// Configured header/env values across all servers; callers register them
    /// for redaction so secrets never reach prompts, events, or logs.
    pub fn sensitive_values(&self) -> Vec<String> {
        let shared = self.sensitive_values_shared();
        if shared.is_empty() {
            Vec::new()
        } else {
            shared.to_vec()
        }
    }

    fn bump(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_waiters();
    }

    fn bump_for(&self, server: &str) {
        self.bump();
        if let Some(parent) = &self.parent {
            if !read_lock(&self.servers).contains_key(server) {
                parent.bump();
            }
        }
    }

    fn resource_cache_for(&self, server: &str) -> &resources::ResourceCache {
        if read_lock(&self.servers).contains_key(server) {
            &self.resource_cache
        } else if let Some(parent) = &self.parent {
            parent.resource_cache_for(server)
        } else {
            &self.resource_cache
        }
    }

    /// How long the first model request waits for direct-exposure servers
    /// that are still connecting in the background (`[mcp] startup_wait_ms`).
    pub fn startup_wait(&self) -> Duration {
        Duration::from_millis(self.startup_wait_ms.load(Ordering::Relaxed))
    }

    pub fn set_startup_wait(&self, wait: Duration) {
        self.startup_wait_ms.store(
            u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Connects every enabled, trusted, non-lazy, non-hidden server that is
    /// not connected yet, in the background and without blocking the caller.
    /// Servers that fail stay listed as failed and are retried on use, like
    /// any lazy server. Safe to call again after a config reload: servers
    /// already connecting or connected are left alone. Returns how many
    /// connects were started; without a tokio runtime nothing is started.
    pub fn start_background_connect(self: &Arc<Self>) -> usize {
        let parent_started = self
            .parent
            .as_ref()
            .map_or(0, |parent| parent.start_background_connect());
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return parent_started;
        };
        let cancellation = {
            let mut slot = lock_mutex(&self.startup_cancel);
            match slot.as_ref() {
                Some(existing) if !existing.is_cancelled() => existing.clone(),
                _ => {
                    let fresh = McpCancellation::new();
                    *slot = Some(fresh.clone());
                    fresh
                }
            }
        };
        let entries: Vec<Arc<ServerEntry>> = read_lock(&self.servers).values().cloned().collect();
        let mut started = parent_started;
        for entry in entries {
            if !entry.wants_startup_connect() || entry.startup_pending.swap(true, Ordering::AcqRel)
            {
                continue;
            }
            if entry.spec.options.has_direct_tools() {
                self.startup_wait_spent.store(false, Ordering::Release);
            }
            started += 1;
            let manager = Arc::downgrade(self);
            let cancellation = cancellation.clone();
            drop(runtime.spawn(async move {
                let _pending = StartupGuard {
                    entry: Arc::clone(&entry),
                    manager: manager.clone(),
                };
                let Some(manager) = manager.upgrade() else {
                    return;
                };
                let _ = manager
                    .ensure_connected_cancellable(&entry, cancellation)
                    .await;
            }));
        }
        started
    }

    /// Whether any background connect started by
    /// [`Self::start_background_connect`] has not ended. An entry is pending
    /// from the moment its connect is scheduled, before the task has marked
    /// it `Connecting`, so this is the reliable "still settling" signal.
    pub fn startup_in_progress(&self) -> bool {
        read_lock(&self.servers)
            .values()
            .any(|entry| entry.startup_pending.load(Ordering::Acquire))
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.startup_in_progress())
    }

    /// Direct-exposure servers whose background connect has not ended.
    fn pending_direct_servers_scoped(&self, include_parent: bool) -> Vec<String> {
        let mut pending: Vec<String> = read_lock(&self.servers)
            .values()
            .filter(|entry| {
                // A catalog from disk (or an earlier connection) already
                // declares the server's direct tools; calls connect first.
                entry.spec.options.has_direct_tools()
                    && entry.startup_pending.load(Ordering::Acquire)
                    && read_lock(&entry.last_tools).is_none()
            })
            .map(|entry| entry.spec.name.clone())
            .collect();
        if include_parent {
            if let Some(parent) = &self.parent {
                for name in parent.pending_direct_servers_scoped(true) {
                    if !pending.contains(&name) {
                        pending.push(name);
                    }
                }
            }
        }
        pending
    }

    /// Waits until the direct-exposure servers started by
    /// [`Self::start_background_connect`] have connected or failed, at most
    /// `timeout`. Only the first call per session waits: after it (finished
    /// or timed out) later calls return at once, so a slow server delays one
    /// run, not every run. Gateway servers are never waited for here; a call
    /// that names one waits for that server alone.
    pub async fn wait_for_direct_servers(&self, timeout: Duration) -> McpStartupWait {
        if self.startup_wait_spent.load(Ordering::Acquire) {
            return McpStartupWait::default();
        }
        let wait_parent = self
            .parent
            .as_ref()
            .is_some_and(|parent| !parent.startup_wait_spent.load(Ordering::Acquire));
        let deadline = tokio::time::Instant::now() + timeout;
        let report = loop {
            let local_notified = self.changed.notified();
            tokio::pin!(local_notified);
            local_notified.as_mut().enable();
            let parent_notified = if wait_parent {
                self.parent.as_deref().map(|parent| parent.changed.notified())
            } else {
                None
            };
            tokio::pin!(parent_notified);
            if let Some(parent_wait) = parent_notified.as_mut().as_pin_mut() {
                parent_wait.enable();
            }
            let pending = self.pending_direct_servers_scoped(wait_parent);
            if pending.is_empty() {
                break McpStartupWait::default();
            }
            tokio::select! {
                () = &mut local_notified => {}
                () = async {
                    match parent_notified.as_mut().as_pin_mut() {
                        Some(parent_wait) => parent_wait.await,
                        None => std::future::pending().await,
                    }
                } => {}
                () = tokio::time::sleep_until(deadline) => {
                    break McpStartupWait { still_connecting: pending };
                }
            }
        };
        if wait_parent {
            if let Some(parent) = &self.parent {
                parent.startup_wait_spent.store(true, Ordering::Release);
            }
        }
        self.startup_wait_spent.store(true, Ordering::Release);
        report
    }

    fn entry(&self, name: &str) -> Result<Arc<ServerEntry>, McpError> {
        if let Some(local) = read_lock(&self.servers).get(name).cloned() {
            return Ok(local);
        }
        if let Some(parent) = &self.parent {
            return parent.entry(name);
        }
        Err(McpError::UnknownServer(name.to_owned()))
    }

    fn set_status(entry: &ServerEntry, status: McpServerStatus) {
        if let McpServerStatus::Ready { tools } = &status {
            *write_lock(&entry.last_tools) = Some(Arc::clone(tools));
        }
        // What the server reported belongs to the live connection only.
        if !matches!(status, McpServerStatus::Ready { .. }) {
            *write_lock(&entry.handshake) = None;
        }
        *write_lock(&entry.status) = status;
    }

    /// What the connected server reported in `initialize` (protocol version,
    /// identity, capabilities, instructions); `None` while not connected.
    pub fn handshake(&self, server: &str) -> Option<Arc<McpServerHandshake>> {
        self.entry(server)
            .ok()
            .and_then(|entry| read_lock(&entry.handshake).clone())
    }

    /// True once after the server announced
    /// `notifications/resources/list_changed`; resource caches must refresh.
    /// A server that is mid-connect (or not connected) reports false: there
    /// is no cache to invalidate yet.
    pub fn take_resources_stale(&self, server: &str) -> bool {
        let Ok(entry) = self.entry(server) else {
            return false;
        };
        let Ok(slot) = entry.connection.try_lock() else {
            return false;
        };
        slot.as_ref()
            .is_some_and(|connection| connection.take_resources_stale())
    }

    /// Replaces the configured server set (config reload): new servers are
    /// added disconnected, changed specs drop their connection, removed
    /// servers disappear.
    pub fn reconcile(&self, specs: BTreeMap<String, McpServerSpec>) {
        if let Some(parent) = &self.parent {
            parent.reconcile(specs);
            self.bump();
            return;
        }
        let existing_specs: BTreeMap<String, McpServerSpec> = read_lock(&self.servers)
            .iter()
            .map(|(name, entry)| (name.clone(), entry.spec.clone()))
            .collect();
        let mut problems = Vec::new();
        let mut prepared = BTreeMap::new();
        for (name, spec) in &specs {
            if !existing_specs.get(name).is_some_and(|old| old == spec) {
                prepared.insert(name.clone(), self.new_entry(spec.clone(), &mut problems));
            }
        }
        let mut replaced: Vec<Arc<ServerEntry>> = Vec::new();
        {
            let mut servers = write_lock(&self.servers);
            let current: Vec<String> = servers.keys().cloned().collect();
            for name in &current {
                match specs.get(name) {
                    Some(spec) if servers[name].spec == *spec => {}
                    Some(spec) => {
                        let next = prepared.remove(name).unwrap_or_else(|| {
                            Arc::new(ServerEntry::new(spec.clone()))
                        });
                        if let Some(old) = servers.insert(name.clone(), next) {
                            replaced.push(old);
                        }
                    }
                    None => {
                        if let Some(old) = servers.remove(name) {
                            replaced.push(old);
                        }
                    }
                }
            }
            for (name, spec) in specs {
                if !servers.contains_key(&name) {
                    let entry = prepared
                        .remove(&name)
                        .unwrap_or_else(|| Arc::new(ServerEntry::new(spec)));
                    servers.insert(name, entry);
                }
            }
            self.update_secret_flags_locked(&servers);
        }
        self.bump_secrets();
        self.log_cache_problems(problems);
        {
            let mut cache = lock_mutex(&self.tool_call_cache);
            for old in &replaced {
                cache.invalidate_server(&old.spec.name);
            }
        }
        for old in &replaced {
            old.retire();
        }
        drop_detached_vec(replaced);
        self.bump();
    }

    pub fn statuses(&self) -> Vec<McpServerInfo> {
        self.entries_snapshot()
            .into_iter()
            .map(|entry| McpServerInfo {
                name: entry.spec.name.clone(),
                transport: entry.spec.transport.kind(),
                target: entry.spec.transport.target(),
                enabled: entry.spec.enabled,
                description: entry.spec.options.description.clone(),
                exposure: entry.spec.options.exposure,
                status: read_lock(&entry.status).clone(),
                handshake: read_lock(&entry.handshake).clone(),
            })
            .collect()
    }

    /// Server list for the model: names, transport and status only. Never
    /// connects — tool discovery happens per server via [`Self::list_tools`].
    pub fn list_servers(&self) -> String {
        self.render_server_list()
    }

    /// Connects if needed and returns this server's tool summaries.
    pub async fn list_tools(&self, server: &str) -> Result<Arc<Vec<McpToolSummary>>, McpError> {
        self.list_tools_cancellable(server, McpCancellation::new())
            .await
            .into_result()
    }

    pub async fn list_tools_cancellable(
        &self,
        server: &str,
        cancellation: McpCancellation,
    ) -> McpRequestOutcome<Arc<Vec<McpToolSummary>>> {
        if cancellation.is_cancelled() {
            return McpRequestOutcome::cancelled_before_send();
        }
        let entry = match self.entry(server) {
            Ok(entry) => entry,
            Err(error) => return McpRequestOutcome::Completed(Err(error)),
        };
        let (connection, generation) = match self
            .ensure_connected_cancellable(&entry, cancellation.clone())
            .await
            .pass()
        {
            Ok(connected) => connected,
            Err(outcome) => return outcome,
        };
        let stale = connection.take_tools_stale();
        let cached = read_lock(&entry.status).clone();
        if let McpServerStatus::Ready { tools } = &cached {
            if !stale {
                return McpRequestOutcome::Completed(Ok(Arc::clone(tools)));
            }
        }
        let outcome =
            fetch_tools_pages_cancellable(connection.as_ref(), cancellation.clone()).await;
        match outcome {
            McpRequestOutcome::Completed(Ok(tools)) => {
                let slot = entry.connection.lock().await;
                if entry.generation.load(Ordering::Acquire) == generation
                    && slot
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &connection))
                {
                    let instructions = read_lock(&entry.handshake)
                        .as_ref()
                        .and_then(|handshake| handshake.instructions.clone());
                    self.remember_catalog(&entry, &tools, instructions);
                    Self::set_status(
                        &entry,
                        McpServerStatus::Ready {
                            tools: Arc::clone(&tools),
                        },
                    );
                    self.bump_for(&entry.spec.name);
                }
                McpRequestOutcome::Completed(Ok(tools))
            }
            McpRequestOutcome::OutcomeUncertain {
                interruption: McpInterruption::ConnectionClosed,
                ..
            } if !cancellation.is_cancelled() => {
                let _ = connection.close_for_cleanup().await;
                self.disconnect_if_generation(&entry, generation, &connection)
                    .await;
                let (reconnected, reconnected_generation) = match self
                    .ensure_connected_cancellable(&entry, cancellation)
                    .await
                    .pass()
                {
                    Ok(reconnected) => reconnected,
                    Err(outcome) => return outcome,
                };
                let slot = entry.connection.lock().await;
                if entry.generation.load(Ordering::Acquire) == reconnected_generation
                    && slot
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &reconnected))
                {
                    match &*read_lock(&entry.status) {
                        McpServerStatus::Ready { tools } => {
                            McpRequestOutcome::Completed(Ok(Arc::clone(tools)))
                        }
                        _ => McpRequestOutcome::Completed(Err(McpError::Closed)),
                    }
                } else {
                    McpRequestOutcome::Completed(Err(McpError::Closed))
                }
            }
            McpRequestOutcome::OutcomeUncertain {
                interruption,
                cleanup,
            } => {
                let cleanup = merge_cleanup(cleanup, connection.close_for_cleanup().await);
                self.disconnect_if_generation(&entry, generation, &connection)
                    .await;
                McpRequestOutcome::OutcomeUncertain {
                    interruption,
                    cleanup,
                }
            }
            McpRequestOutcome::Completed(Err(
                error @ (McpError::Closed | McpError::Protocol(_) | McpError::SessionExpired),
            )) if connection.is_closed() => {
                let _ = connection.close_for_cleanup().await;
                self.disconnect_if_generation(&entry, generation, &connection)
                    .await;
                if cancellation.is_cancelled() {
                    return McpRequestOutcome::Completed(Err(error));
                }
                let (reconnected, reconnected_generation) = match self
                    .ensure_connected_cancellable(&entry, cancellation)
                    .await
                    .pass()
                {
                    Ok(reconnected) => reconnected,
                    Err(outcome) => return outcome,
                };
                let slot = entry.connection.lock().await;
                if entry.generation.load(Ordering::Acquire) == reconnected_generation
                    && slot
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &reconnected))
                {
                    match &*read_lock(&entry.status) {
                        McpServerStatus::Ready { tools } => {
                            McpRequestOutcome::Completed(Ok(Arc::clone(tools)))
                        }
                        _ => McpRequestOutcome::Completed(Err(McpError::Closed)),
                    }
                } else {
                    McpRequestOutcome::Completed(Err(McpError::Closed))
                }
            }
            McpRequestOutcome::InterruptedBeforeSend {
                interruption,
                cleanup,
            } if connection.is_closed() => {
                let cleanup = merge_cleanup(cleanup, connection.close_for_cleanup().await);
                self.disconnect_if_generation(&entry, generation, &connection)
                    .await;
                McpRequestOutcome::InterruptedBeforeSend {
                    interruption,
                    cleanup,
                }
            }
            outcome @ (McpRequestOutcome::InterruptedBeforeSend { .. }
            | McpRequestOutcome::Completed(Err(_))) => {
                if stale {
                    connection.mark_tools_stale();
                }
                outcome
            }
        }
    }

    /// Tool names (+short descriptions) for the model, bounded. Pages of
    /// `MAX_LIST_TOOLS_PER_SERVER` entries are selected with `offset`; the
    /// trailing "… N more tools" line never counts toward the page size.
    pub async fn list_tools_text(&self, server: &str, offset: usize) -> Result<String, McpError> {
        self.ensure_reachable(server)?;
        let tools = self.list_tools(server).await?;
        Ok(self.tools_page_text(server, &tools, offset))
    }

    /// A global search reads connected catalogs only. Naming a server permits
    /// its usual lazy connection, keeping discovery out of startup.
    pub async fn search_tools_cancellable(
        &self,
        server: Option<&str>,
        query: &str,
        offset: usize,
        cancellation: McpCancellation,
    ) -> McpRequestOutcome<String> {
        if query.trim().is_empty() || query.len() > 512 {
            return McpRequestOutcome::Completed(Err(McpError::Protocol(
                "query must contain 1-512 bytes".into(),
            )));
        }
        if let Some(server) = server {
            if let Err(error) = self.ensure_reachable(server) {
                return McpRequestOutcome::Completed(Err(error));
            }
            return self
                .list_tools_cancellable(server, cancellation)
                .await
                .map(|tools| self.search_one_text(server, tools, query, offset));
        }
        McpRequestOutcome::Completed(Ok(self.search_all_text(query, offset)))
    }

    pub async fn list_tools_text_cancellable(
        &self,
        server: &str,
        offset: usize,
        cancellation: McpCancellation,
    ) -> McpRequestOutcome<String> {
        if let Err(error) = self.ensure_reachable(server) {
            return McpRequestOutcome::Completed(Err(error));
        }
        self.list_tools_cancellable(server, cancellation)
            .await
            .map(|tools| self.tools_page_text(server, &tools, offset))
    }

    pub async fn describe_cancellable(
        &self,
        server: &str,
        tool: &str,
        cancellation: McpCancellation,
    ) -> McpRequestOutcome<String> {
        if let Err(error) = self
            .ensure_reachable(server)
            .and_then(|()| self.ensure_tool_reachable(server, tool))
        {
            return McpRequestOutcome::Completed(Err(error));
        }
        let tools = match self
            .list_tools_cancellable(server, cancellation)
            .await
            .pass()
        {
            Ok(tools) => tools,
            Err(outcome) => return outcome,
        };
        let Some(tool) = tools.iter().find(|candidate| candidate.name == tool) else {
            return McpRequestOutcome::Completed(Err(McpError::Protocol(format!(
                "unknown tool {tool} on server {server}"
            ))));
        };
        McpRequestOutcome::Completed(render_tool_schema(tool))
    }

    pub async fn describe(&self, server: &str, tool: &str) -> Result<String, McpError> {
        self.ensure_reachable(server)?;
        self.ensure_tool_reachable(server, tool)?;
        let tools = self.list_tools(server).await?;
        let tool = tools
            .iter()
            .find(|candidate| candidate.name == tool)
            .ok_or_else(|| McpError::Protocol(format!("unknown tool {tool} on server {server}")))?;
        render_tool_schema(tool)
    }

    pub async fn call(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, McpError> {
        self.call_cancellable(server, tool, arguments, McpCancellation::new())
            .await
            .into_result()
    }

    /// Runs one non-replayable tools/call with cancellation classified at the
    /// transport's Queued -> Sending boundary.
    pub async fn call_cancellable(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
        cancellation: McpCancellation,
    ) -> McpRequestOutcome<Value> {
        self.call_with_progress(server, tool, arguments, cancellation, None)
            .await
    }

    /// [`Self::call_cancellable`] that also reports the server's
    /// `notifications/progress` to `progress`. The call always carries a
    /// progress token: progress renews the request timeout whether or not
    /// anyone listens. `progress` runs on a transport thread and must not
    /// block.
    pub async fn call_with_progress(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
        cancellation: McpCancellation,
        progress: Option<McpProgressSink>,
    ) -> McpRequestOutcome<Value> {
        if cancellation.is_cancelled() {
            return McpRequestOutcome::cancelled_before_send();
        }
        if !arguments.is_object() {
            return McpRequestOutcome::Completed(Err(McpError::Protocol(
                "MCP tool arguments must be an object".into(),
            )));
        }
        // Delegate non-overlay servers directly to the shared parent manager so
        // all sessions share both warm connections and the read-only call cache.
        if let Some(parent) = &self.parent {
            if !read_lock(&self.servers).contains_key(server) {
                return Box::pin(parent.call_with_progress(
                    server,
                    tool,
                    arguments,
                    cancellation,
                    progress,
                ))
                .await;
            }
        }
        let entry = match self.entry(server) {
            Ok(entry) => entry,
            Err(error) => return McpRequestOutcome::Completed(Err(error)),
        };
        // Hidden tools are unreachable for every caller, before any connect.
        if let Err(error) = self.ensure_tool_reachable(server, tool) {
            return McpRequestOutcome::Completed(Err(error));
        }
        let (connection, generation) = match self
            .ensure_connected_cancellable(&entry, cancellation.clone())
            .await
        {
            McpRequestOutcome::OutcomeUncertain {
                interruption,
                cleanup,
            } => {
                // Lazy initialize/notifications/tools/list may have reached
                // the server, but the requested tool itself was not admitted.
                return McpRequestOutcome::InterruptedBeforeSend {
                    interruption,
                    cleanup,
                };
            }
            connected => match connected.pass() {
                Ok(connected) => connected,
                Err(outcome) => return outcome,
            },
        };

        if cancellation.is_cancelled() {
            return McpRequestOutcome::cancelled_before_send();
        }
        // Never cache session-private overlays (e.g. in-process `slim_swarm::board_read`
        // advances cursors even though it sets `read_only_hint = true`).
        let is_session_overlay = self.parent.is_some();
        let is_read_only = !is_session_overlay && self.is_tool_cacheable_read_only(&entry, tool);
        let cache_key = if is_read_only {
            let mutation_epoch = entry.mutation_epoch.load(Ordering::Acquire);
            let args_hash = hash_canonical_json(&arguments);
            let key = McpCallCacheKey {
                server: server.to_owned(),
                tool: tool.to_owned(),
                args_hash,
                generation,
            };
            if let Some(cached) = lock_mutex(&self.tool_call_cache).get(&key) {
                return McpRequestOutcome::Completed(Ok(cached));
            }
            MCP_READONLY_CACHE_MISSES.fetch_add(1, Ordering::Relaxed);
            Some((key, mutation_epoch))
        } else {
            if !is_session_overlay {
                entry.mutation_epoch.fetch_add(1, Ordering::AcqRel);
                lock_mutex(&self.tool_call_cache).invalidate_server(server);
            }
            None
        };
        let progress = progress.unwrap_or_else(|| Arc::new(|_| {}));
        let outcome = connection
            .request_with_progress(
                "tools/call",
                json!({"name": tool, "arguments": arguments}),
                cancellation,
                Some(progress),
            )
            .await;
        let settled = self
            .settle_request(&entry, generation, &connection, outcome)
            .await;
        if !is_session_overlay && !is_read_only {
            entry.mutation_epoch.fetch_add(1, Ordering::AcqRel);
            lock_mutex(&self.tool_call_cache).invalidate_server(server);
        }
        if let (Some((key, read_epoch)), McpRequestOutcome::Completed(Ok(value))) =
            (cache_key, &settled)
        {
            if value.get("isError").and_then(Value::as_bool) != Some(true) {
                let mut cache = lock_mutex(&self.tool_call_cache);
                if entry.mutation_epoch.load(Ordering::Acquire) == read_epoch {
                    cache.insert(key, value.clone());
                }
            }
        }
        settled
    }

    fn is_tool_cacheable_read_only(&self, entry: &ServerEntry, tool_name: &str) -> bool {
        let tools = match read_lock(&entry.status).clone() {
            McpServerStatus::Ready { tools } => Some(tools),
            McpServerStatus::Disconnected | McpServerStatus::Connecting => {
                read_lock(&entry.last_tools).clone()
            }
            _ => None,
        };
        tools.is_some_and(|list| {
            list.iter()
                .find(|summary| summary.name == tool_name)
                .is_some_and(|summary| summary.read_only_hint && !summary.destructive_hint)
        })
    }

    /// Transport clean-up every manager request performs once its outcome is
    /// known: a connection that was lost, or a request cancelled after it may
    /// have been sent, drops the connection so the next use starts a fresh one.
    async fn settle_request(
        &self,
        entry: &Arc<ServerEntry>,
        generation: u64,
        connection: &Arc<dyn McpConnection>,
        outcome: McpRequestOutcome<Value>,
    ) -> McpRequestOutcome<Value> {
        match outcome {
            McpRequestOutcome::OutcomeUncertain {
                interruption,
                cleanup,
            } => {
                let cleanup = merge_cleanup(cleanup, connection.close_for_cleanup().await);
                self.disconnect_if_generation(entry, generation, connection)
                    .await;
                McpRequestOutcome::OutcomeUncertain {
                    interruption,
                    cleanup,
                }
            }
            McpRequestOutcome::Completed(Err(error)) if connection.is_closed() => {
                let _ = connection.close_for_cleanup().await;
                self.disconnect_if_generation(entry, generation, connection)
                    .await;
                McpRequestOutcome::Completed(Err(error))
            }
            McpRequestOutcome::InterruptedBeforeSend {
                interruption,
                cleanup,
            } if connection.is_closed() => {
                let cleanup = merge_cleanup(cleanup, connection.close_for_cleanup().await);
                self.disconnect_if_generation(entry, generation, connection)
                    .await;
                McpRequestOutcome::InterruptedBeforeSend {
                    interruption,
                    cleanup,
                }
            }
            // The server rejected the call before running it and the user
            // has to sign in: the entry shows it only if this is still the
            // active generation, and the next use starts a fresh connection.
            McpRequestOutcome::Completed(Err(McpError::AuthRequired(reason))) => {
                self.disconnect_if_generation_with_status(
                    entry,
                    generation,
                    connection,
                    Some(McpServerStatus::NeedsAuth {
                        reason: reason.clone(),
                    }),
                )
                .await;
                McpRequestOutcome::Completed(Err(McpError::AuthRequired(reason)))
            }
            result => result,
        }
    }

    /// `/mcp` test action: connect and report the tool count.
    pub async fn test(&self, name: &str) -> Result<usize, McpError> {
        Ok(self.list_tools(name).await?.len())
    }

    pub async fn reconnect(&self, name: &str) -> Result<(), McpError> {
        let entry = self.entry(name)?;
        self.reconnect_entry(&entry).await.map(|_| ())
    }

    pub async fn disconnect(&self, name: &str) -> Result<(), McpError> {
        if self.parent.is_some() && !read_lock(&self.servers).contains_key(name) {
            return Err(McpError::Blocked(format!(
                "cannot disconnect shared parent MCP server {name} from session overlay"
            )));
        }
        let entry = self.entry(name)?;
        entry.generation.fetch_add(1, Ordering::AcqRel);
        let taken = {
            let mut slot = entry.connection.lock().await;
            let taken = slot.take();
            Self::set_status(&entry, entry.idle_status());
            taken
        };
        if let Some(connection) = &taken {
            connection.end_session().await;
        }
        drop_detached_opt(taken);
        self.bump_for(name);
        Ok(())
    }

    pub fn remove(&self, name: &str) -> bool {
        let removed = {
            let mut servers = write_lock(&self.servers);
            let removed = servers.remove(name);
            if removed.is_some() {
                self.update_secret_flags_locked(&servers);
            }
            removed
        };
        if let Some(entry) = removed {
            entry.retire();
            drop_detached(entry);
            self.bump_secrets();
            self.bump();
            true
        } else {
            false
        }
    }

    /// Live-add or replace one server (from `/mcp add` or config edits). An
    /// identical spec keeps its warm connection.
    pub fn upsert(&self, spec: McpServerSpec) {
        if read_lock(&self.servers)
            .get(&spec.name)
            .is_some_and(|existing| existing.spec == spec)
        {
            return;
        }
        let mut problems = Vec::new();
        let new_entry = self.new_entry(spec.clone(), &mut problems);
        let replaced = {
            let mut servers = write_lock(&self.servers);
            if servers
                .get(&spec.name)
                .is_some_and(|existing| existing.spec == spec)
            {
                return;
            }
            let prev = servers.insert(spec.name.clone(), new_entry);
            self.update_secret_flags_locked(&servers);
            prev
        };
        self.log_cache_problems(problems);
        if let Some(old) = replaced {
            old.retire();
            drop_detached(old);
        }
        self.bump_secrets();
        self.bump();
    }

    /// Drops every connection; configured servers stay listed as
    /// `Disconnected`. Called on shutdown and usable to force laziness.
    /// Entries mid-handshake self-abort via the generation check in
    /// `ensure_connected` instead of publishing a connection.
    pub async fn disconnect_all(&self) {
        // Background connects of this session stop with it.
        if let Some(cancellation) = lock_mutex(&self.startup_cancel).take() {
            cancellation.cancel();
        }
        let entries: Vec<Arc<ServerEntry>> = read_lock(&self.servers).values().cloned().collect();
        for entry in &entries {
            entry.generation.fetch_add(1, Ordering::AcqRel);
        }
        let taken_connections: Vec<Arc<dyn McpConnection>> = futures_util::future::join_all(
            entries.into_iter().map(|entry| async move {
                let mut slot = entry.connection.lock().await;
                let taken = slot.take();
                Self::set_status(&entry, entry.idle_status());
                taken
            }),
        )
        .await
        .into_iter()
        .flatten()
        .collect();
        lock_mutex(&self.tool_call_cache).clear();
        self.bump();
        // once: each is bounded to a second, so shutdown waits for the
        // slowest rather than the sum.
        futures_util::future::join_all(
            taken_connections
                .iter()
                .map(|connection| connection.end_session()),
        )
        .await;
        drop_detached_vec(taken_connections);
    }

    async fn ensure_connected_cancellable(
        &self,
        entry: &Arc<ServerEntry>,
        cancellation: McpCancellation,
    ) -> McpRequestOutcome<(Arc<dyn McpConnection>, u64)> {
        if cancellation.is_cancelled() {
            return McpRequestOutcome::cancelled_before_send();
        }
        if !entry.spec.enabled {
            Self::set_status(entry, McpServerStatus::Disabled);
            self.bump_for(&entry.spec.name);
            return McpRequestOutcome::Completed(Err(McpError::Disabled(entry.spec.name.clone())));
        }
        if let Some(block) = entry.spec.options.block.as_ref() {
            Self::set_status(entry, idle_status(&entry.spec));
            self.bump_for(&entry.spec.name);
            return McpRequestOutcome::Completed(Err(McpError::Blocked(blocked_message(
                &entry.spec.name,
                block,
            ))));
        }
        let mut slot = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return McpRequestOutcome::cancelled_before_send();
            }
            slot = entry.connection.lock() => slot,
        };
        if cancellation.is_cancelled() {
            return McpRequestOutcome::cancelled_before_send();
        }
        let mut generation = entry.generation.load(Ordering::Acquire);
        if let Some(connection) = slot.as_ref() {
            if !connection.is_closed() {
                return McpRequestOutcome::Completed(Ok((Arc::clone(connection), generation)));
            }
            drop_detached_opt(slot.take());
            entry.generation.fetch_add(1, Ordering::AcqRel);
            generation = entry.generation.load(Ordering::Acquire);
        }
        Self::set_status(entry, McpServerStatus::Connecting);
        self.bump_for(&entry.spec.name);
        match connect_cancellable(
            &entry.spec,
            &self.cwd,
            &self.resolver,
            self.log.clone(),
            cancellation.clone(),
        )
        .await
        {
            McpRequestOutcome::Completed(Ok((connection, tools, handshake))) => {
                if entry.generation.load(Ordering::Acquire) != generation {
                    let cleanup = connection.close_for_cleanup().await;
                    return McpRequestOutcome::InterruptedBeforeSend {
                        interruption: McpInterruption::ConnectionClosed,
                        cleanup,
                    };
                }
                if cancellation.is_cancelled() {
                    let cleanup = connection.close_for_cleanup().await;
                    if entry.generation.load(Ordering::Acquire) == generation {
                        Self::set_status(entry, McpServerStatus::Disconnected);
                        self.bump_for(&entry.spec.name);
                    }
                    return McpRequestOutcome::InterruptedBeforeSend {
                        interruption: McpInterruption::Cancelled,
                        cleanup,
                    };
                }
                self.remember_catalog(entry, &tools, handshake.instructions.clone());
                Self::set_status(entry, McpServerStatus::Ready { tools });
                *write_lock(&entry.handshake) = Some(handshake);
                *slot = Some(Arc::clone(&connection));
                self.bump_for(&entry.spec.name);
                McpRequestOutcome::Completed(Ok((connection, generation)))
            }
            McpRequestOutcome::Completed(Err(error)) => {
                if entry.generation.load(Ordering::Acquire) == generation {
                    Self::set_status(entry, failure_status(&error));
                    self.bump_for(&entry.spec.name);
                }
                McpRequestOutcome::Completed(Err(error))
            }
            McpRequestOutcome::InterruptedBeforeSend {
                interruption,
                cleanup,
            } => {
                if entry.generation.load(Ordering::Acquire) == generation {
                    Self::set_status(entry, McpServerStatus::Disconnected);
                    self.bump_for(&entry.spec.name);
                }
                McpRequestOutcome::InterruptedBeforeSend {
                    interruption,
                    cleanup,
                }
            }
            McpRequestOutcome::OutcomeUncertain {
                interruption,
                cleanup,
            } => {
                if entry.generation.load(Ordering::Acquire) == generation {
                    Self::set_status(entry, McpServerStatus::Disconnected);
                    self.bump_for(&entry.spec.name);
                }
                // Discovery retains handshake uncertainty. The call path
                // separately records that tools/call has not been sent yet.
                McpRequestOutcome::OutcomeUncertain {
                    interruption,
                    cleanup,
                }
            }
        }
    }

    async fn disconnect_if_generation(
        &self,
        entry: &Arc<ServerEntry>,
        generation: u64,
        connection: &Arc<dyn McpConnection>,
    ) {
        self.disconnect_if_generation_with_status(entry, generation, connection, None)
            .await;
    }

    async fn disconnect_if_generation_with_status(
        &self,
        entry: &Arc<ServerEntry>,
        generation: u64,
        connection: &Arc<dyn McpConnection>,
        status: Option<McpServerStatus>,
    ) {
        let mut slot = entry.connection.lock().await;
        if entry.generation.load(Ordering::Acquire) != generation
            || !slot
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, connection))
        {
            return;
        }
        let taken = slot.take();
        entry.generation.fetch_add(1, Ordering::AcqRel);
        Self::set_status(entry, status.unwrap_or_else(|| entry.idle_status()));
        self.bump_for(&entry.spec.name);
        drop(slot);
        drop_detached_opt(taken);
    }

    async fn reconnect_entry(
        &self,
        entry: &Arc<ServerEntry>,
    ) -> Result<Arc<dyn McpConnection>, McpError> {
        let taken = {
            let mut slot = entry.connection.lock().await;
            let taken = slot.take();
            entry.generation.fetch_add(1, Ordering::AcqRel);
            Self::set_status(entry, entry.idle_status());
            taken
        };
        drop_detached_opt(taken);
        self.ensure_connected_cancellable(entry, McpCancellation::new())
            .await
            .map(|(connection, _)| connection)
            .into_result()
    }
}

impl McpManager {
    /// Flushes any queued background MCP log entries to disk.
    pub fn flush_logs(&self) {
        if let Some(log) = &self.log {
            log.flush();
        }
    }

    /// OAuth state machine of an HTTP server that signs in with OAuth; the
    /// host drives `/mcp login` and `/mcp logout` through it.
    pub fn auth_handle(&self, server: &str) -> Option<Arc<McpAuth>> {
        self.entry(server)
            .ok()?
            .spec
            .options
            .auth
            .as_ref()
            .map(|handle| Arc::clone(&handle.0))
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        // Dropping each entry drops its connection, whose Drop terminates the
        // child process tree; no async needed.
        write_lock(&self.servers).clear();
    }
}

impl ServerEntry {
    fn new(spec: McpServerSpec) -> Self {
        Self {
            status: RwLock::new(idle_status(&spec)),
            handshake: RwLock::new(None),
            last_tools: RwLock::new(None),
            last_instructions: RwLock::new(None),
            catalog_digest: Mutex::new(None),
            connection: tokio::sync::Mutex::new(None),
            generation: AtomicU64::new(0),
            in_process_host: false,
            mutation_epoch: AtomicU64::new(0),
            startup_pending: AtomicBool::new(false),
            spec,
        }
    }

    /// Whether session start should connect this server in the background.
    fn wants_startup_connect(&self) -> bool {
        self.spec.enabled
            && self.spec.options.block.is_none()
            && !self.spec.options.lazy
            && !self.spec.options.fully_hidden()
            && matches!(*read_lock(&self.status), McpServerStatus::Disconnected)
    }

    /// An entry that left the server set: a connect still in flight for it
    /// must not publish its connection.
    fn retire(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Resting status of an entry without a live connection.
    fn idle_status(&self) -> McpServerStatus {
        idle_status(&self.spec)
    }
}

/// Status after a failed connect: a server that needs sign-in is not just
/// broken.
fn failure_status(error: &McpError) -> McpServerStatus {
    match error {
        McpError::AuthRequired(reason) => McpServerStatus::NeedsAuth {
            reason: reason.clone(),
        },
        other => McpServerStatus::Failed {
            error: other.to_string(),
        },
    }
}

fn idle_status(spec: &McpServerSpec) -> McpServerStatus {
    if !spec.enabled {
        return McpServerStatus::Disabled;
    }
    match &spec.options.block {
        Some(McpServerBlock::Untrusted) => McpServerStatus::Untrusted,
        Some(McpServerBlock::Invalid(error)) => McpServerStatus::Failed {
            error: error.clone(),
        },
        None => McpServerStatus::Disconnected,
    }
}

const MAX_SIGNATURE_PARAMS: usize = 5;

fn simplify_type_name(ty: &str, schema: &Value) -> String {
    match ty {
        "string" => "string".to_owned(),
        "number" => "number".to_owned(),
        "integer" => "int".to_owned(),
        "boolean" => "bool".to_owned(),
        "object" => "object".to_owned(),
        "null" => "null".to_owned(),
        "array" => match schema.get("items").filter(|items| items.is_object()) {
            Some(items) => {
                let inner = simplify_schema_type(items);
                if inner == "any" {
                    "array".to_owned()
                } else {
                    format!("{inner}[]")
                }
            }
            None => "array".to_owned(),
        },
        _ => "any".to_owned(),
    }
}

fn simplify_schema_type(schema: &Value) -> String {
    if schema.get("enum").is_some() {
        return "enum".to_owned();
    }
    if schema.get("anyOf").is_some()
        || schema.get("oneOf").is_some()
        || schema.get("allOf").is_some()
    {
        return "union".to_owned();
    }
    match schema.get("type") {
        Some(Value::String(ty)) => simplify_type_name(ty, schema),
        Some(Value::Array(types)) => {
            let parts: Vec<String> = types
                .iter()
                .filter_map(Value::as_str)
                .map(|ty| simplify_type_name(ty, schema))
                .collect();
            if parts.is_empty() {
                "any".to_owned()
            } else {
                parts.join("|")
            }
        }
        _ => "any".to_owned(),
    }
}

fn format_tool_signature(tool: &McpToolSummary) -> String {
    let required: Vec<&str> = tool
        .schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if required.is_empty() {
        return tool.name.clone();
    }
    let properties = tool.schema.get("properties").and_then(Value::as_object);
    let shown = required.len().min(MAX_SIGNATURE_PARAMS);
    let mut params: Vec<String> = required[..shown]
        .iter()
        .map(|name| {
            let ty = properties
                .and_then(|props| props.get(*name))
                .map_or_else(|| "any".to_owned(), simplify_schema_type);
            format!("{name}: {ty}")
        })
        .collect();
    if required.len() > MAX_SIGNATURE_PARAMS {
        params.push(format!("+{} more", required.len() - MAX_SIGNATURE_PARAMS));
    }
    format!("{}({})", tool.name, params.join(", "))
}

fn render_tools_page(tools: &[McpToolSummary], offset: usize) -> String {
    let mut lines = Vec::new();
    for tool in tools.iter().skip(offset).take(MAX_LIST_TOOLS_PER_SERVER) {
        let signature = format_tool_signature(tool);
        match &tool.description {
            Some(description) => {
                let short = description.lines().next().unwrap_or("");
                let short = if short.chars().count() > 80 {
                    format!("{}…", short.chars().take(80).collect::<String>())
                } else {
                    short.to_owned()
                };
                lines.push(format!("{signature} — {short}"));
            }
            None => lines.push(signature),
        }
    }
    let next_offset = offset.saturating_add(lines.len());
    let remaining = tools.len().saturating_sub(next_offset);
    if remaining > 0 {
        lines.push(format!(
            "… {remaining} more tools (call again with \"offset\": {next_offset})"
        ));
    }
    if lines.is_empty() {
        lines.push(if offset == 0 {
            "(no tools)".to_owned()
        } else {
            format!("(no tools at offset {offset}; {} total)", tools.len())
        });
    }
    lines.join("\n")
}

fn render_tool_schema(tool: &McpToolSummary) -> Result<String, McpError> {
    let rendered = match &tool.output_schema {
        Some(output) => serde_json::to_string_pretty(&json!({
            "inputSchema": tool.schema, "outputSchema": output,
        }))?,
        None => serde_json::to_string_pretty(&tool.schema)?,
    };
    Ok(if rendered.len() > MAX_DESCRIBE_BYTES {
        let mut end = MAX_DESCRIBE_BYTES;
        while !rendered.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…(truncated)", &rendered[..end])
    } else {
        rendered
    })
}

fn blocked_message(name: &str, block: &McpServerBlock) -> String {
    match block {
        McpServerBlock::Untrusted => format!(
            "MCP server {name} is defined by the project configuration, which is not trusted; \
             trust the project (/mcp trust, or --trust-project for one headless run) to start it"
        ),
        McpServerBlock::Invalid(error) => format!("MCP server {name} is misconfigured: {error}"),
    }
}

/// Working directory for a stdio server: the configured `cwd` (relative to
/// the workspace root) or the workspace root itself. Must be an existing
/// directory so a typo reports a clear error instead of an OS spawn failure.
fn server_cwd(spec: &McpServerSpec, workspace: &Path) -> Result<PathBuf, McpError> {
    let Some(configured) = spec.options.cwd.as_ref() else {
        return Ok(workspace.to_path_buf());
    };
    let resolved = if configured.is_absolute() {
        configured.clone()
    } else {
        workspace.join(configured)
    };
    if !resolved.is_dir() {
        return Err(McpError::Blocked(format!(
            "MCP server {} cwd is not a directory: {}",
            spec.name,
            resolved.display()
        )));
    }
    Ok(resolved)
}

type ConnectedServer = (
    Arc<dyn McpConnection>,
    Arc<Vec<McpToolSummary>>,
    Arc<McpServerHandshake>,
);

/// One connect with the retry policy: an HTTP server that fails transiently
/// (network error, 408, 429, 5xx except 501) is tried again after 250 ms and
/// after 1 s. Anything else, and every stdio failure, is final. The handshake
/// requests are all idempotent, so a retry cannot repeat a side effect.
async fn connect_cancellable(
    spec: &McpServerSpec,
    cwd: &Path,
    resolver: &ExecutableResolver,
    log: Option<Arc<McpLog>>,
    cancellation: McpCancellation,
) -> McpRequestOutcome<ConnectedServer> {
    let retries: &[Duration] = match spec.transport {
        McpTransport::Http { .. } => &CONNECT_RETRY_DELAYS,
        McpTransport::Stdio { .. } => &[],
    };
    let mut attempt = 0;
    loop {
        let outcome =
            connect_once_cancellable(spec, cwd, resolver, log.clone(), cancellation.clone()).await;
        let McpRequestOutcome::Completed(Err(error)) = &outcome else {
            return outcome;
        };
        let Some(delay) = retries.get(attempt).filter(|_| is_transient_error(error)) else {
            return outcome;
        };
        attempt += 1;
        tokio::select! {
            biased;
            () = cancellation.cancelled() => {
                return McpRequestOutcome::cancelled_before_send();
            }
            () = tokio::time::sleep(*delay) => {}
        }
    }
}

async fn connect_once_cancellable(
    spec: &McpServerSpec,
    cwd: &Path,
    resolver: &ExecutableResolver,
    log: Option<Arc<McpLog>>,
    cancellation: McpCancellation,
) -> McpRequestOutcome<ConnectedServer> {
    // What the client offers back to the server: the workspace root for
    // `roots/list`, `ping`, and the log sink for `notifications/message`.
    let context = ClientContext::new(&spec.name, cwd, log);
    let connection: Arc<dyn McpConnection> = match &spec.transport {
        McpTransport::Stdio { command, args, env } => {
            let server_cwd = match server_cwd(spec, cwd) {
                Ok(path) => path,
                Err(error) => return McpRequestOutcome::Completed(Err(error)),
            };
            match StdioConnection::spawn(
                command,
                args,
                env,
                &server_cwd,
                spec.timeout,
                resolver,
                context,
            ) {
                Ok(connection) => connection,
                Err(error) => return McpRequestOutcome::Completed(Err(error)),
            }
        }
        McpTransport::Http { url, headers } => {
            match HttpConnection::new(url.clone(), headers.clone(), spec.timeout) {
                Ok(connection) => {
                    let connection = connection.with_context(context);
                    match &spec.options.auth {
                        Some(handle) => Arc::new(connection.with_auth(Arc::clone(&handle.0))),
                        None => Arc::new(connection),
                    }
                }
                Err(error) => return McpRequestOutcome::Completed(Err(error)),
            }
        }
    };
    let initialized = connection
        .request_cancellable(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {"roots": {}},
                "clientInfo": {"name": "slim", "version": env!("CARGO_PKG_VERSION")},
            }),
            cancellation.clone(),
        )
        .await;
    let result = match close_after_connect_step(
        connection.as_ref(),
        initialized,
        ConnectStep::Request,
    )
    .await
    {
        Ok(result) => result,
        Err(outcome) => return outcome,
    };
    let handshake = match McpServerHandshake::from_initialize(&result) {
        Ok(handshake) => Arc::new(handshake),
        Err(error) => {
            let _ = connection.close_for_cleanup().await;
            return McpRequestOutcome::Completed(Err(error));
        }
    };
    // The negotiated revision is what later HTTP requests announce.
    connection.set_protocol_version(&handshake.protocol_version);
    if cancellation.is_cancelled() {
        let cleanup = connection.close_for_cleanup().await;
        return McpRequestOutcome::InterruptedBeforeSend {
            interruption: McpInterruption::Cancelled,
            cleanup,
        };
    }
    let notified = connection
        .notify_cancellable("notifications/initialized", json!({}), cancellation.clone())
        .await;
    if let Err(outcome) =
        close_after_connect_step(connection.as_ref(), notified, ConnectStep::Notification).await
    {
        return outcome;
    }
    // A server that does not declare the tools capability does not answer
    // `tools/list`; skipping it keeps resource-only servers connectable.
    let tools = if handshake.has_tools() {
        fetch_tools_pages_cancellable(connection.as_ref(), cancellation.clone()).await
    } else {
        McpRequestOutcome::Completed(Ok(Arc::new(Vec::new())))
    };
    let tools =
        match close_after_connect_step(connection.as_ref(), tools, ConnectStep::Request).await {
            Ok(tools) => tools,
            Err(outcome) => return outcome,
        };
    if cancellation.is_cancelled() {
        let cleanup = connection.close_for_cleanup().await;
        return McpRequestOutcome::InterruptedBeforeSend {
            interruption: McpInterruption::Cancelled,
            cleanup,
        };
    }
    McpRequestOutcome::Completed(Ok((connection, tools, handshake)))
}

/// Where in the connect handshake an outcome came from; it decides how an
/// uncertain outcome is classified.
#[derive(Clone, Copy)]
enum ConnectStep {
    /// `initialize` and `tools/list`: a server closing the connection mid-request
    /// is a failed connect, and any other cut-short request stays uncertain.
    Request,
    /// `notifications/initialized`: the tool the user asked for was not
    /// admitted yet, so an uncertain outcome counts as interrupted before send.
    Notification,
}

/// The value of a handshake step, or the connect outcome after closing the
/// connection when the step failed or was interrupted.
async fn close_after_connect_step<T, U>(
    connection: &dyn McpConnection,
    outcome: McpRequestOutcome<T>,
    step: ConnectStep,
) -> Result<T, McpRequestOutcome<U>> {
    match outcome {
        McpRequestOutcome::Completed(Ok(value)) => Ok(value),
        McpRequestOutcome::Completed(Err(error)) => {
            let _ = connection.close_for_cleanup().await;
            Err(McpRequestOutcome::Completed(Err(error)))
        }
        McpRequestOutcome::InterruptedBeforeSend {
            interruption,
            cleanup,
        } => {
            let cleanup = merge_cleanup(cleanup, connection.close_for_cleanup().await);
            Err(McpRequestOutcome::InterruptedBeforeSend {
                interruption,
                cleanup,
            })
        }
        McpRequestOutcome::OutcomeUncertain {
            interruption,
            cleanup,
        } => {
            let closed = match step {
                ConnectStep::Request => handshake_closed(connection, &interruption).await,
                ConnectStep::Notification => None,
            };
            let cleanup = merge_cleanup(cleanup, connection.close_for_cleanup().await);
            if let Some(error) = closed {
                return Err(McpRequestOutcome::Completed(Err(error)));
            }
            Err(match step {
                ConnectStep::Request => McpRequestOutcome::OutcomeUncertain {
                    interruption,
                    cleanup,
                },
                ConnectStep::Notification => McpRequestOutcome::InterruptedBeforeSend {
                    interruption,
                    cleanup,
                },
            })
        }
    }
}

/// A handshake request cut short by the server closing the connection is a
/// failed connect, not an unknown outcome: nothing the user asked for was
/// sent. The error carries the transport's own diagnostics (the stderr tail
/// of a stdio server that crashed on startup). Cancellation and timeouts keep
/// their classification.
async fn handshake_closed(
    connection: &dyn McpConnection,
    interruption: &McpInterruption,
) -> Option<McpError> {
    match interruption {
        McpInterruption::ConnectionClosed => connection.closed_reason().await,
        _ => None,
    }
}

/// Paginated `tools/list`: pages stop at `nextCursor` exhaustion (absent, null
/// or empty), a cursor the server already handed out, `MAX_TOOLS_PAGES`, or
/// `MAX_TOOLS_PER_SERVER`. A repeated cursor keeps the tools collected so far.
async fn fetch_tools_pages_cancellable(
    connection: &dyn McpConnection,
    cancellation: McpCancellation,
) -> McpRequestOutcome<Arc<Vec<McpToolSummary>>> {
    let mut summaries = Vec::new();
    let mut cursor = Value::Null;
    let mut seen_cursors = std::collections::HashSet::new();
    for _ in 0..MAX_TOOLS_PAGES {
        if cancellation.is_cancelled() {
            return McpRequestOutcome::cancelled_before_send();
        }
        let params = if cursor.is_null() {
            json!({})
        } else {
            json!({"cursor": cursor})
        };
        let response = match connection
            .request_cancellable("tools/list", params, cancellation.clone())
            .await
            .pass()
        {
            Ok(response) => response,
            Err(outcome) => return outcome,
        };
        let Some(tools) = response.get("tools").and_then(Value::as_array) else {
            return McpRequestOutcome::Completed(Err(McpError::Protocol(
                "tools/list missing tools array".into(),
            )));
        };
        for tool in tools {
            if summaries.len() >= MAX_TOOLS_PER_SERVER {
                break;
            }
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            summaries.push(McpToolSummary {
                name: name.to_owned(),
                output_schema: tool.get("outputSchema").cloned(),
                description: tool
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                schema: tool
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"})),
                read_only_hint: tool
                    .get("annotations")
                    .and_then(|annotations| annotations.get("readOnlyHint"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                destructive_hint: tool
                    .get("annotations")
                    .and_then(|annotations| annotations.get("destructiveHint"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                idempotent_hint: tool
                    .get("annotations")
                    .and_then(|annotations| annotations.get("idempotentHint"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
        // Some servers end pagination with `null` or `""`.
        match response
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|next| !next.is_empty() && next.len() <= MAX_TOOLS_CURSOR_BYTES)
        {
            Some(next)
                if summaries.len() < MAX_TOOLS_PER_SERVER
                    && seen_cursors.insert(next.to_owned()) =>
            {
                cursor = Value::String(next.to_owned());
            }
            _ => break,
        }
    }
    McpRequestOutcome::Completed(Ok(Arc::new(summaries)))
}

struct DigestWriter<'a>(&'a mut sha2::Sha256);

impl std::io::Write for DigestWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn hash_canonical_json(value: &Value) -> [u8; 32] {
    use sha2::{Digest, Sha256};

    fn feed(hasher: &mut Sha256, v: &Value) {
        match v {
            Value::Null => hasher.update(b"n"),
            Value::Bool(true) => hasher.update(b"T"),
            Value::Bool(false) => hasher.update(b"F"),
            Value::Number(num) => {
                hasher.update(b"N");
                let _ = serde_json::to_writer(DigestWriter(hasher), num);
                hasher.update(b";");
            }
            Value::String(text) => {
                hasher.update(b"S");
                hasher.update((text.len() as u64).to_le_bytes());
                hasher.update(text.as_bytes());
            }
            Value::Array(items) => {
                hasher.update(b"A");
                hasher.update((items.len() as u64).to_le_bytes());
                for item in items {
                    feed(hasher, item);
                }
            }
            Value::Object(map) => {
                hasher.update(b"O");
                hasher.update((map.len() as u64).to_le_bytes());
                let mut entries: Vec<(&str, &Value)> =
                    map.iter().map(|(k, val)| (k.as_str(), val)).collect();
                entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
                for (k, val) in entries {
                    hasher.update((k.len() as u64).to_le_bytes());
                    hasher.update(k.as_bytes());
                    feed(hasher, val);
                }
            }
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(b"slim-mcp-ro-v2");
    feed(&mut hasher, value);
    hasher.finalize().into()
}

fn merge_cleanup(first: McpCleanupStatus, second: McpCleanupStatus) -> McpCleanupStatus {
    match (first, second) {
        (_, McpCleanupStatus::Confirmed) | (McpCleanupStatus::Confirmed, _) => {
            McpCleanupStatus::Confirmed
        }
        (McpCleanupStatus::Unconfirmed, _) | (_, McpCleanupStatus::Unconfirmed) => {
            McpCleanupStatus::Unconfirmed
        }
        _ => McpCleanupStatus::NotRequired,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::oauth::{McpOAuthState, McpOAuthStore, MemoryOAuthStore, OAuthTokens};
    use crate::mcp::McpAuthHandle;
    use crate::mcp::McpOAuthSpec;

    #[tokio::test]
    async fn the_log_redacts_oauth_tokens_obtained_after_the_manager_was_built() {
        let url = "https://mcp.example.com/rpc";
        let store = Arc::new(MemoryOAuthStore::new());
        let auth = McpAuth::new("web", url, McpOAuthSpec::default(), store.clone()).unwrap();
        let mut spec = McpServerSpec::new(
            "web",
            McpTransport::Http {
                url: url.into(),
                headers: BTreeMap::new(),
            },
        );
        spec.options.auth = Some(McpAuthHandle(auth.clone()));
        let directory = std::env::temp_dir().join(format!(
            "slim-mcp-log-secrets-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = directory.join("mcp.log");
        let manager = McpManager::new(
            BTreeMap::from([("web".to_owned(), spec)]),
            PathBuf::from("."),
            ExecutableResolver::default(),
        )
        .with_log_path(path.clone());
        assert!(manager.sensitive_values().is_empty());

        // Sign-in happens after the manager exists (another process stored
        // the credentials; the next request adopts them).
        store
            .save(&McpOAuthState {
                server_url: auth.server_url().to_owned(),
                tokens: Some(OAuthTokens {
                    access_token: "late-access-token".into(),
                    refresh_token: Some("late-refresh-token".into()),
                    scope: None,
                    expires_at_ms: None,
                }),
                ..McpOAuthState::default()
            })
            .unwrap();
        auth.prepare().await;
        assert!(manager
            .sensitive_values()
            .contains(&"late-access-token".to_owned()));

        manager.log.as_ref().expect("log").write(
            "web",
            &json!({"data": "Authorization: Bearer late-access-token / late-refresh-token"}),
        );
        manager.flush_logs();
        let written = std::fs::read_to_string(&path).expect("log written");
        let _ = std::fs::remove_dir_all(&directory);
        assert!(!written.contains("late-"), "{written}");
        assert!(written.contains("[REDACTED]"), "{written}");
    }

    fn summary(name: &str, description: Option<&str>, schema: Value) -> McpToolSummary {
        McpToolSummary {
            name: name.to_owned(),
            description: description.map(str::to_owned),
            schema,
            output_schema: None,
            read_only_hint: false,
            destructive_hint: false,
            idempotent_hint: false,
        }
    }

    #[test]
    fn render_tools_page_formats_required_param_signatures_and_omits_empty_parens() {
        let tools = vec![
            summary(
                "create_issue",
                Some("Create a repository issue"),
                json!({
                    "type": "object",
                    "required": ["repo", "count", "ratio", "draft"],
                    "properties": {
                        "repo": { "type": "string" },
                        "count": { "type": "integer" },
                        "ratio": { "type": "number" },
                        "draft": { "type": "boolean" },
                        "optional_body": { "type": "string" }
                    }
                }),
            ),
            summary(
                "list_repos",
                Some("List repositories"),
                json!({
                    "type": "object",
                    "properties": {
                        "visibility": { "type": "string" }
                    }
                }),
            ),
            summary(
                "ping",
                None,
                json!({
                    "type": "object",
                    "required": []
                }),
            ),
        ];

        let rendered = render_tools_page(&tools, 0);
        assert_eq!(
            rendered,
            concat!(
                "create_issue(repo: string, count: int, ratio: number, draft: bool) — Create a repository issue\n",
                "list_repos — List repositories\n",
                "ping"
            )
        );
    }

    #[test]
    fn render_tools_page_handles_nullable_enum_union_array_and_caps_params() {
        let tools = vec![
            summary(
                "complex_types",
                Some("Handle rich JSON Schema types"),
                json!({
                    "type": "object",
                    "required": ["target", "mode", "payload", "tags", "raw"],
                    "properties": {
                        "target": { "type": ["string", "null"] },
                        "mode": { "type": "string", "enum": ["fast", "thorough"] },
                        "payload": { "anyOf": [{ "type": "string" }, { "type": "object" }] },
                        "tags": { "type": "array", "items": { "type": "string" } },
                        "raw": {}
                    }
                }),
            ),
            summary(
                "many_required",
                Some("Has seven required params"),
                json!({
                    "type": "object",
                    "required": ["p1", "p2", "p3", "p4", "p5", "p6", "p7"],
                    "properties": {
                        "p1": { "type": "string" },
                        "p2": { "type": "integer" },
                        "p3": { "oneOf": [{ "type": "string" }] },
                        "p4": { "allOf": [{ "type": "object" }] },
                        "p5": { "type": "array" },
                        "p6": { "type": "boolean" },
                        "p7": { "type": "number" }
                    }
                }),
            ),
        ];

        let rendered = render_tools_page(&tools, 0);
        assert_eq!(
            rendered,
            concat!(
                "complex_types(target: string|null, mode: enum, payload: union, tags: string[], raw: any) — Handle rich JSON Schema types\n",
                "many_required(p1: string, p2: int, p3: union, p4: union, p5: array, +2 more) — Has seven required params"
            )
        );
    }

    #[tokio::test]
    async fn read_only_cache_hits_even_when_progress_sink_is_provided() {
        use std::sync::atomic::AtomicUsize;

        struct CountingConn {
            calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl McpConnection for CountingConn {
            async fn request(&self, _method: &str, _params: Value) -> Result<Value, McpError> {
                let n = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
                Ok(json!({"content": [{"type": "text", "text": format!("call-{n}")}]}))
            }

            async fn request_with_progress(
                &self,
                _method: &str,
                _params: Value,
                _cancellation: McpCancellation,
                progress: Option<McpProgressSink>,
            ) -> McpRequestOutcome<Value> {
                let n = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
                if let Some(sink) = progress {
                    sink(crate::mcp::McpProgress {
                        progress: 1.0,
                        total: Some(1.0),
                        message: Some(format!("step-{n}")),
                    });
                }
                McpRequestOutcome::Completed(Ok(
                    json!({"content": [{"type": "text", "text": format!("call-{n}")}]}),
                ))
            }

            async fn notify(&self, _method: &str, _params: Value) {}

            fn is_closed(&self) -> bool {
                false
            }
        }

        let conn = Arc::new(CountingConn {
            calls: AtomicUsize::new(0),
        });
        let manager = McpManager::new(
            BTreeMap::new(),
            PathBuf::from("."),
            ExecutableResolver::default(),
        );
        let spec = McpServerSpec::new(
            "docs",
            McpTransport::Stdio {
                command: "controlled-test-connection".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
            },
        );
        manager.insert_connection(
            spec,
            conn.clone(),
            vec![
                McpToolSummary {
                    name: "lookup".into(),
                    description: Some("Read-only lookup".into()),
                    schema: json!({"type": "object"}),
                    output_schema: None,
                    read_only_hint: true,
                    destructive_hint: false,
                    idempotent_hint: true,
                },
                McpToolSummary {
                    name: "mutate".into(),
                    description: Some("Mutating write".into()),
                    schema: json!({"type": "object"}),
                    output_schema: None,
                    read_only_hint: false,
                    destructive_hint: false,
                    idempotent_hint: false,
                },
            ],
        );

        let progress_count = Arc::new(AtomicUsize::new(0));
        let make_sink = || -> McpProgressSink {
            let counter = Arc::clone(&progress_count);
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::AcqRel);
            })
        };

        let (hits_before, _) = read_only_cache_stats();
        let first = manager
            .call_with_progress(
                "docs",
                "lookup",
                json!({"q": "rust"}),
                McpCancellation::new(),
                Some(make_sink()),
            )
            .await
            .into_result()
            .expect("first lookup succeeds");
        assert_eq!(conn.calls.load(Ordering::Acquire), 1);
        assert_eq!(progress_count.load(Ordering::Acquire), 1);

        // Repeated read-only call with a progress sink hits cache immediately
        // without calling the transport or emitting progress events.
        let second = manager
            .call_with_progress(
                "docs",
                "lookup",
                json!({"q": "rust"}),
                McpCancellation::new(),
                Some(make_sink()),
            )
            .await
            .into_result()
            .expect("cached lookup succeeds");
        assert_eq!(second, first);
        assert_eq!(conn.calls.load(Ordering::Acquire), 1);
        assert_eq!(progress_count.load(Ordering::Acquire), 1);
        let (hits_after, _) = read_only_cache_stats();
        assert!(hits_after > hits_before, "expected cache hit count to grow");

        // A mutating call on the same server invalidates cached entries.
        let _ = manager
            .call_with_progress(
                "docs",
                "mutate",
                json!({}),
                McpCancellation::new(),
                Some(make_sink()),
            )
            .await
            .into_result()
            .expect("mutate succeeds");
        assert_eq!(conn.calls.load(Ordering::Acquire), 2);

        let third = manager
            .call_with_progress(
                "docs",
                "lookup",
                json!({"q": "rust"}),
                McpCancellation::new(),
                Some(make_sink()),
            )
            .await
            .into_result()
            .expect("post-invalidation lookup succeeds");
        assert_ne!(third, first);
        assert_eq!(conn.calls.load(Ordering::Acquire), 3);
        assert_eq!(progress_count.load(Ordering::Acquire), 3);
    }

    #[tokio::test]
    async fn secrets_generation_tracks_static_and_oauth_changes() {
        let mut env = BTreeMap::new();
        env.insert("API_TOKEN".into(), "secret-1".into());
        let spec = McpServerSpec::new(
            "api",
            McpTransport::Stdio {
                command: "echo".into(),
                args: Vec::new(),
                env,
            },
        );
        let manager = McpManager::new(
            BTreeMap::from([("api".into(), spec)]),
            PathBuf::from("."),
            ExecutableResolver::default(),
        );
        let gen1 = manager.secrets_generation();
        let snap1 = manager.sensitive_values_shared();
        let gen2 = manager.secrets_generation();
        let snap2 = manager.sensitive_values_shared();
        assert_eq!(gen1, gen2);
        assert!(Arc::ptr_eq(&snap1, &snap2));
        assert_eq!(snap1.as_ref(), &["secret-1".to_owned()]);

        // Upserting a server with an OAuth handle bumps generation and detects token updates.
        let url = "https://oauth.example.com/rpc";
        let store = Arc::new(MemoryOAuthStore::new());
        let auth = McpAuth::new("web", url, McpOAuthSpec::default(), store.clone()).unwrap();
        let mut oauth_spec = McpServerSpec::new(
            "web",
            McpTransport::Http {
                url: url.into(),
                headers: BTreeMap::new(),
            },
        );
        oauth_spec.options.auth = Some(McpAuthHandle(auth.clone()));
        manager.upsert(oauth_spec);
        let gen3 = manager.secrets_generation();
        assert_ne!(gen3, gen2);

        store
            .save(&McpOAuthState {
                server_url: auth.server_url().to_owned(),
                tokens: Some(OAuthTokens {
                    access_token: "fresh-oauth-token".into(),
                    refresh_token: None,
                    scope: None,
                    expires_at_ms: None,
                }),
                ..McpOAuthState::default()
            })
            .unwrap();
        auth.prepare().await;
        let gen4 = manager.secrets_generation();
        assert_ne!(gen4, gen3);
        assert!(manager
            .sensitive_values_shared()
            .contains(&"fresh-oauth-token".to_owned()));
        assert_eq!(manager.secrets_generation(), gen4);
        assert!(manager.remove("web"));
        assert_ne!(manager.secrets_generation(), gen4);
    }

    #[tokio::test]
    async fn disconnect_all_waits_for_locked_connection_instead_of_leaking() {
        struct TrackedConn {
            ended: Arc<AtomicBool>,
        }

        #[async_trait::async_trait]
        impl McpConnection for TrackedConn {
            async fn request(&self, _method: &str, _params: Value) -> Result<Value, McpError> {
                Ok(json!({}))
            }
            async fn request_with_progress(
                &self,
                _method: &str,
                _params: Value,
                _cancellation: McpCancellation,
                _progress: Option<McpProgressSink>,
            ) -> McpRequestOutcome<Value> {
                McpRequestOutcome::Completed(Ok(json!({})))
            }
            async fn notify(&self, _method: &str, _params: Value) {}
            fn is_closed(&self) -> bool {
                false
            }
            async fn end_session(&self) {
                self.ended.store(true, Ordering::Release);
            }
        }

        let ended = Arc::new(AtomicBool::new(false));
        let conn = Arc::new(TrackedConn {
            ended: Arc::clone(&ended),
        });
        let manager = Arc::new(McpManager::new(
            BTreeMap::new(),
            PathBuf::from("."),
            ExecutableResolver::default(),
        ));
        manager.insert_connection(
            McpServerSpec::new(
                "srv",
                McpTransport::Stdio {
                    command: "tracked".into(),
                    args: Vec::new(),
                    env: BTreeMap::new(),
                },
            ),
            conn,
            Vec::new(),
        );
        let entry = manager.entry("srv").expect("entry");
        let guard = entry.connection.lock().await;
        let manager_task = Arc::clone(&manager);
        let handle = tokio::spawn(async move {
            manager_task.disconnect_all().await;
        });
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert!(!ended.load(Ordering::Acquire));
        drop(guard);
        handle.await.expect("disconnect_all");
        assert!(
            ended.load(Ordering::Acquire),
            "disconnect_all must wait for locked connection instead of skipping via try_lock"
        );
        assert!(matches!(
            manager.statuses()[0].status,
            McpServerStatus::Disconnected
        ));
    }

    #[tokio::test]
    async fn in_flight_readonly_call_does_not_cache_across_concurrent_mutation() {
        use std::sync::atomic::AtomicUsize;

        struct RacingConn {
            ro_calls: AtomicUsize,
            read_started: tokio::sync::Notify,
            allow_read_finish: tokio::sync::Notify,
        }

        #[async_trait::async_trait]
        impl McpConnection for RacingConn {
            async fn request(&self, _method: &str, _params: Value) -> Result<Value, McpError> {
                Ok(json!({}))
            }
            async fn request_with_progress(
                &self,
                _method: &str,
                params: Value,
                _cancellation: McpCancellation,
                _progress: Option<McpProgressSink>,
            ) -> McpRequestOutcome<Value> {
                if params["name"] == "read" {
                    let n = self.ro_calls.fetch_add(1, Ordering::AcqRel) + 1;
                    if n == 1 {
                        self.read_started.notify_one();
                        self.allow_read_finish.notified().await;
                    }
                    McpRequestOutcome::Completed(Ok(
                        json!({"content": [{"type": "text", "text": format!("v{n}")}]}),
                    ))
                } else {
                    McpRequestOutcome::Completed(Ok(json!({"content": []})))
                }
            }
            async fn notify(&self, _method: &str, _params: Value) {}
            fn is_closed(&self) -> bool {
                false
            }
        }

        let conn = Arc::new(RacingConn {
            ro_calls: AtomicUsize::new(0),
            read_started: tokio::sync::Notify::new(),
            allow_read_finish: tokio::sync::Notify::new(),
        });
        let manager = Arc::new(McpManager::new(
            BTreeMap::new(),
            PathBuf::from("."),
            ExecutableResolver::default(),
        ));
        manager.insert_connection(
            McpServerSpec::new(
                "docs",
                McpTransport::Stdio {
                    command: "racing".into(),
                    args: Vec::new(),
                    env: BTreeMap::new(),
                },
            ),
            conn.clone(),
            vec![
                McpToolSummary {
                    name: "read".into(),
                    description: None,
                    schema: json!({"type": "object"}),
                    output_schema: None,
                    read_only_hint: true,
                    destructive_hint: false,
                    idempotent_hint: true,
                },
                McpToolSummary {
                    name: "write".into(),
                    description: None,
                    schema: json!({"type": "object"}),
                    output_schema: None,
                    read_only_hint: false,
                    destructive_hint: false,
                    idempotent_hint: false,
                },
            ],
        );

        let reader_mgr = Arc::clone(&manager);
        let read_task = tokio::spawn(async move {
            reader_mgr.call("docs", "read", json!({})).await.expect("r1")
        });
        conn.read_started.notified().await;
        manager.call("docs", "write", json!({})).await.expect("write");
        conn.allow_read_finish.notify_one();
        let _ = read_task.await.expect("join");

        let second = manager.call("docs", "read", json!({})).await.expect("r2");
        assert_eq!(conn.ro_calls.load(Ordering::Acquire), 2);
        assert_eq!(second["content"][0]["text"], "v2");
    }

    #[tokio::test]
    async fn stale_auth_required_does_not_overwrite_newer_reconnection() {
        struct DummyConn;
        #[async_trait::async_trait]
        impl McpConnection for DummyConn {
            async fn request(&self, _method: &str, _params: Value) -> Result<Value, McpError> {
                Ok(json!({}))
            }
            async fn request_with_progress(
                &self,
                _method: &str,
                _params: Value,
                _cancellation: McpCancellation,
                _progress: Option<McpProgressSink>,
            ) -> McpRequestOutcome<Value> {
                McpRequestOutcome::Completed(Ok(json!({})))
            }
            async fn notify(&self, _method: &str, _params: Value) {}
            fn is_closed(&self) -> bool {
                false
            }
        }

        let old_conn: Arc<dyn McpConnection> = Arc::new(DummyConn);
        let new_conn: Arc<dyn McpConnection> = Arc::new(DummyConn);
        let manager = McpManager::new(
            BTreeMap::new(),
            PathBuf::from("."),
            ExecutableResolver::default(),
        );
        let spec = McpServerSpec::new(
            "srv",
            McpTransport::Stdio {
                command: "dummy".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
            },
        );
        manager.insert_connection(spec, Arc::clone(&new_conn), Vec::new());
        let entry = manager.entry("srv").expect("entry");
        // Current entry is at generation 0 with `new_conn`; pass stale `old_conn`.
        let _ = manager
            .settle_request(
                &entry,
                0,
                &old_conn,
                McpRequestOutcome::Completed(Err(McpError::AuthRequired("expired".into()))),
            )
            .await;
        assert!(matches!(
            manager.statuses()[0].status,
            McpServerStatus::Ready { .. }
        ));
    }

    #[tokio::test]
    async fn wait_for_direct_servers_wakes_on_parent_change_with_single_timeout() {
        let mut spec = McpServerSpec::new(
            "direct",
            McpTransport::Stdio {
                command: "direct".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
            },
        );
        spec.options.exposure = McpExposure::Direct;
        let parent = Arc::new(McpManager::new(
            BTreeMap::from([("direct".into(), spec)]),
            PathBuf::from("."),
            ExecutableResolver::default(),
        ));
        let entry = parent.entry("direct").expect("entry");
        entry.startup_pending.store(true, Ordering::Release);
        let overlay = McpManager::with_session_overlays(Arc::clone(&parent));

        let parent_clone = Arc::clone(&parent);
        let entry_clone = Arc::clone(&entry);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            entry_clone.startup_pending.store(false, Ordering::Release);
            parent_clone.bump();
        });
        let started = std::time::Instant::now();
        let wait = overlay
            .wait_for_direct_servers(Duration::from_millis(400))
            .await;
        assert!(wait.still_connecting.is_empty());
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "overlay should wake immediately on parent.changed instead of polling to timeout"
        );
    }

    #[tokio::test]
    async fn oversized_next_cursor_stops_tools_pagination() {
        use std::sync::atomic::AtomicUsize;

        struct HugeCursorConn {
            calls: AtomicUsize,
        }
        #[async_trait::async_trait]
        impl McpConnection for HugeCursorConn {
            async fn request(&self, _method: &str, _params: Value) -> Result<Value, McpError> {
                self.calls.fetch_add(1, Ordering::AcqRel);
                Ok(json!({
                    "tools": [{"name": "a", "inputSchema": {"type": "object"}}],
                    "nextCursor": "x".repeat(MAX_TOOLS_CURSOR_BYTES + 1),
                }))
            }
            async fn request_with_progress(
                &self,
                method: &str,
                params: Value,
                _cancellation: McpCancellation,
                _progress: Option<McpProgressSink>,
            ) -> McpRequestOutcome<Value> {
                McpRequestOutcome::Completed(self.request(method, params).await)
            }
            async fn notify(&self, _method: &str, _params: Value) {}
            fn is_closed(&self) -> bool {
                false
            }
        }
        let conn = HugeCursorConn {
            calls: AtomicUsize::new(0),
        };
        let tools = fetch_tools_pages_cancellable(&conn, McpCancellation::new())
            .await
            .into_result()
            .expect("page 1 accepted");
        assert_eq!(tools.len(), 1);
        assert_eq!(conn.calls.load(Ordering::Acquire), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_connection_closed_during_tools_list_triggers_auto_reconnect() {
        let dir = std::env::temp_dir().join(format!(
            "slim-mcp-stdio-reconnect-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("first_run_done");
        let script = dir.join("server.sh");
        let body = format!(
            r#"#!/bin/sh
MARKER="{marker}"
if [ ! -f "$MARKER" ]; then
  touch "$MARKER"
  first=1
else
  first=0
fi
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-11-25","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"s","version":"1"}}}}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      if [ "$first" = "1" ]; then
        first=2
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"before","inputSchema":{{"type":"object"}}}}]}}}}\n' "$id"
      elif [ "$first" = "2" ]; then
        exit 0
      else
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"after_reconnect","inputSchema":{{"type":"object"}}}}]}}}}\n' "$id"
      fi
      ;;
  esac
done
"#,
            marker = marker.display()
        );
        std::fs::write(&script, body).unwrap();

        let spec = McpServerSpec::new(
            "srv",
            McpTransport::Stdio {
                command: "/bin/sh".into(),
                args: vec![script.to_string_lossy().into_owned()],
                env: BTreeMap::new(),
            },
        );
        let manager = McpManager::new(
            BTreeMap::from([("srv".into(), spec)]),
            dir.clone(),
            ExecutableResolver::default(),
        );

        let initial = manager.list_tools("srv").await.expect("initial tools");
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].name, "before");

        // Mark tools stale so the next `list_tools` issues `tools/list` on child 1,
        // which closes stdout (`OutcomeUncertain { ConnectionClosed }`) and triggers
        // automatic reconnection to child 2.
        {
            let entry = manager.entry("srv").unwrap();
            let slot = entry.connection.lock().await;
            slot.as_ref().unwrap().mark_tools_stale();
        }

        let reconnected = manager
            .list_tools("srv")
            .await
            .expect("auto-reconnect after ConnectionClosed during tools/list");
        assert_eq!(reconnected.len(), 1);
        assert_eq!(reconnected[0].name, "after_reconnect");

        let _ = manager.disconnect("srv").await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
