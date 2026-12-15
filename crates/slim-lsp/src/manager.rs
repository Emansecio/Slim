//! LspCodeIntelligence: the slim-lsp implementation of the
//! CodeIntelligence trait. It owns one shared process pool, resolves servers
//! per workspace, keeps documents synced, translates positions through the
//! negotiated encoding and produces compact, bounded, reliability-annotated
//! payloads for the agent-facing code_intel tool.

use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use lsp_types::{
    Diagnostic, DocumentSymbol, DocumentSymbolParams, DocumentSymbolResponse,
    GotoDefinitionResponse, HoverContents, Location, LocationLink, MarkedString, MarkupContent,
    OneOf, SymbolKind, WorkspaceSymbolParams, WorkspaceSymbolResponse,
};
use serde_json::{json, Value};

use slim_core::codeintel::{
    CodeIntelCompleteness, CodeIntelDiagnosticsQuery, CodeIntelMeta, CodeIntelOutcome,
    CodeIntelPositionQuery, CodeIntelServerState, CodeIntelSymbolQuery, CodeIntelligence,
    MAX_CODE_INTEL_RESULTS,
};

use crate::discovery::{ServerOptions, ServerSpec, RUST_ANALYZER, TYPESCRIPT_LANGUAGE_SERVER};
use crate::pool::{Lease, LspProcessPool, PoolConfig};
use crate::position::{PositionCodec, PositionEncoding};

/// Cap on a single file read for position math / context lines.
pub const MAX_CONTEXT_READ_BYTES: usize = 4 * 1024 * 1024;
/// Cap on hover text returned to the agent.
pub const MAX_HOVER_TEXT_CHARS: usize = 600;
/// Cap on an individual diagnostics message.
pub const MAX_DIAGNOSTIC_MESSAGE_CHARS: usize = 300;
/// Cap on one-line reference/symbol context.
pub const MAX_CONTEXT_LINE_CHARS: usize = 120;
/// Hard bound on locations scanned for one references call. The frame cap
/// already bounds the input, but a degenerate response could still hold
/// ~100k entries; scanning is cheap per item yet unbounded work is unbounded.
const FILE_NOT_SERVED: &str = "file is outside the workspace, too large, unreadable, or not served";
const URI_CONVERSION_FAILED: &str = "failed to convert document path to URI";
const MAX_REFERENCE_SCAN: usize = 65_536;
const MAX_DISCOVERY_CACHE_ENTRIES: usize = 64;
const MAX_RESOLVED_SERVER_CACHE_ENTRIES: usize = 64;
const MAX_TS_SOURCE_CACHE_ENTRIES: usize = 64;
/// TTL for cached negative discovery entries (missing root or missing binary).
const NEGATIVE_DISCOVERY_TTL: Duration = Duration::from_secs(30);
/// Timeout for explicit `code_intel(action="diagnostics")` pull requests
/// (`textDocument/diagnostic`), separate from the short post-edit deadline.
const EXPLICIT_PULL_DIAGNOSTICS_TIMEOUT: Duration = Duration::from_secs(4);
/// Timeout for explicit `code_intel(action="diagnostics")` push waits when a
/// server does not support LSP 3.17 pull diagnostics.
const EXPLICIT_PUSH_DIAGNOSTICS_TIMEOUT: Duration = Duration::from_millis(400);
/// Entries the catalog check walks looking for a JS/TS source file.
const MAX_CATALOG_SOURCE_SCAN: usize = 4_096;
/// Edited files validated per batch; the rest is left to `code_intel`.
const MAX_POST_EDIT_FILES: usize = 12;
/// Workspace sources tried, shallowest first, to load a TypeScript project
/// before a file-less symbol query.
const MAX_WORKSPACE_ANCHOR_ATTEMPTS: usize = 8;

#[derive(Clone, Debug)]
pub struct LspManagerConfig {
    pub idle_shutdown: Option<Duration>,
    pub max_servers: usize,
    pub request_timeout: Duration,
    pub max_open_documents: usize,
    /// Whether repository-local launchers (such as
    /// `workspace/node_modules/typescript-language-server`) are trusted to
    /// execute. Defaults to `false` (fail-closed).
    pub project_trusted: bool,
    pub servers: BTreeMap<String, ServerOptions>,
}

impl Default for LspManagerConfig {
    fn default() -> Self {
        Self {
            idle_shutdown: Some(Duration::from_secs(15 * 60)),
            max_servers: 4,
            request_timeout: Duration::from_secs(30),
            max_open_documents: crate::document::DEFAULT_MAX_OPEN_DOCUMENTS,
            project_trusted: false,
            servers: [RUST_ANALYZER, TYPESCRIPT_LANGUAGE_SERVER]
                .into_iter()
                .map(|id| (id.into(), ServerOptions::default()))
                .collect(),
        }
    }
}

static NEXT_MANAGER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct CachedDiscovery {
    result: crate::discovery::DiscoveryResult,
    cached_at: Instant,
    is_negative: bool,
}

pub struct LspCodeIntelligence {
    manager_id: u64,
    pool: Arc<LspProcessPool>,
    config: LspManagerConfig,
    discovery_cache: Mutex<HashMap<DiscoveryCacheKey, CachedDiscovery>>,
    resolved_server_cache: Mutex<HashMap<ResolvedServerCacheKey, ResolvedServer>>,
    ts_source_cache: Mutex<HashMap<(PathBuf, u64, u64), bool>>,
    stopped: AtomicBool,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct DiscoveryCacheKey {
    workspace: PathBuf,
    server: String,
    path_hint_dir: Option<PathBuf>,
    configured_server: Option<PathBuf>,
    config_hash: u64,
    path_generation: u64,
    fs_epoch: Option<(u64, u64)>,
    project_trusted: bool,
    local_ts_pkg_stamp: Option<crate::document::FileStamp>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ResolvedServerCacheKey {
    workspace: PathBuf,
    server: String,
    path_hint_dir: Option<PathBuf>,
    path_generation: u64,
    fs_epoch: Option<(u64, u64)>,
    local_ts_pkg_stamp: Option<crate::document::FileStamp>,
}

#[derive(Clone)]
struct ResolvedServer {
    /// Project root passed to the language server (`Cargo.toml` root or workspace).
    root: PathBuf,
    /// Canonical authorized workspace boundary for path filtering and rendering.
    workspace: PathBuf,
    spec: ServerSpec,
    initialization_options: Value,
    settings: Value,
}

/// A live server plus the pool lease that keeps it alive for the complete
/// operation. Cloning only the Arc would release the lease too early and allow
/// idle shutdown to race an in-flight JSON-RPC request.
pub struct AcquiredServer {
    lease: Lease,
}

impl AcquiredServer {
    fn new(lease: Lease) -> Self {
        Self { lease }
    }
}

impl std::ops::Deref for AcquiredServer {
    type Target = crate::instance::LspServerInstance;

    fn deref(&self) -> &Self::Target {
        self.lease.instance().as_ref()
    }
}

#[derive(Clone, Debug)]
struct SyncedDocument {
    path: PathBuf,
    version: i64,
    workspace_revision: u64,
    content: Arc<crate::document::DocumentContent>,
    modified_or_opened: bool,
}

#[derive(Debug)]
struct OperationDocuments {
    root: PathBuf,
    workspace_revision: u64,
    loaded: HashMap<PathBuf, Arc<crate::document::DocumentContent>>,
    resolved_uris: HashMap<String, Option<PathBuf>>,
}

impl OperationDocuments {
    fn new(workspace: &Path, workspace_revision: u64) -> Self {
        let root = crate::path_policy::canonical_root(workspace)
            .unwrap_or_else(|| workspace.to_path_buf());
        Self {
            root,
            workspace_revision,
            loaded: HashMap::new(),
            resolved_uris: HashMap::new(),
        }
    }

    fn load(&mut self, path: &Path) -> Option<(PathBuf, Arc<crate::document::DocumentContent>)> {
        if let Some(content) = self.loaded.get(path) {
            return Some((path.to_path_buf(), Arc::clone(content)));
        }
        let path =
            crate::path_policy::existing_workspace_path_canonical_root(&self.root, path)?;
        if let Some(content) = self.loaded.get(&path) {
            return Some((path, Arc::clone(content)));
        }
        let content = crate::document::DocumentContent::read_capped(&path, MAX_CONTEXT_READ_BYTES)?;
        self.loaded.insert(path.clone(), Arc::clone(&content));
        Some((path, content))
    }

    fn resolve_path(&self, path: &Path) -> Option<PathBuf> {
        if self.loaded.contains_key(path) {
            return Some(path.to_path_buf());
        }
        crate::path_policy::existing_workspace_path_canonical_root(&self.root, path)
    }

    fn remember(&mut self, path: PathBuf, content: Arc<crate::document::DocumentContent>) {
        self.loaded.insert(path, content);
    }

    fn resolve_url(&mut self, url: &url::Url) -> Option<PathBuf> {
        let key = url.as_str().to_owned();
        if let Some(path) = self.resolved_uris.get(&key) {
            return path.clone();
        }
        let path = crate::path_policy::url_workspace_path_canonical_root(&self.root, url);
        self.resolved_uris.insert(key, path.clone());
        path
    }

    fn resolve_uri(&mut self, uri: &lsp_types::Uri) -> Option<PathBuf> {
        self.resolve_url(&crate::instance::uri_to_url(uri)?)
    }

    fn relative_path(&self, path: &Path) -> Option<String> {
        path.strip_prefix(&self.root)
            .ok()
            .map(|relative| relative.to_string_lossy().into_owned())
    }
}

impl LspCodeIntelligence {
    pub fn new(pool: Arc<LspProcessPool>, config: LspManagerConfig) -> Arc<Self> {
        Arc::new(Self {
            manager_id: NEXT_MANAGER_ID.fetch_add(1, Ordering::Relaxed),
            pool,
            config,
            discovery_cache: Mutex::new(HashMap::new()),
            resolved_server_cache: Mutex::new(HashMap::new()),
            ts_source_cache: Mutex::new(HashMap::new()),
            stopped: AtomicBool::new(false),
        })
    }

    pub fn from_config(config: LspManagerConfig) -> Arc<Self> {
        let pool_config = PoolConfig {
            idle_shutdown: config.idle_shutdown,
            max_servers: config.max_servers,
            ..Default::default()
        };
        let pool = LspProcessPool::new(pool_config);
        Self::new(pool, config)
    }

    pub fn pool(&self) -> &Arc<LspProcessPool> {
        &self.pool
    }

    /// Gracefully closes every server owned by this application-scoped manager.
    pub async fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        self.pool.close_all().await;
    }

    fn profile_for_path(path: &Path) -> Option<&'static str> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "rs" => Some(RUST_ANALYZER),
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => {
                Some(TYPESCRIPT_LANGUAGE_SERVER)
            }
            _ => None,
        }
    }

    fn enabled(&self, server: &str) -> bool {
        self.config
            .servers
            .get(server)
            .is_some_and(|options| options.enabled)
    }

    fn active_fs_epoch(canonical_ws: &Path) -> Option<(u64, u64)> {
        slim_core::project_index::existing_for_path(canonical_ws)
            .filter(|daemon| daemon.watcher_active())
            .map(|daemon| (daemon.instance_id(), daemon.fs_epoch()))
    }

    fn path_env_generation() -> u64 {
        let mut path_hasher = std::collections::hash_map::DefaultHasher::new();
        std::env::var_os("PATH").hash(&mut path_hasher);
        path_hasher.finish()
    }

    fn local_ts_pkg_stamp(&self, canonical_ws: &Path, server: &str) -> Option<crate::document::FileStamp> {
        if server == TYPESCRIPT_LANGUAGE_SERVER && self.config.project_trusted {
            crate::document::FileStamp::for_path(
                &canonical_ws
                    .join("node_modules")
                    .join(TYPESCRIPT_LANGUAGE_SERVER)
                    .join("package.json"),
            )
        } else {
            None
        }
    }

    fn has_ts_project_or_source(&self, canonical_ws: &Path, fs_epoch: Option<(u64, u64)>) -> bool {
        if let Some((daemon_id, epoch)) = fs_epoch {
            let key = (canonical_ws.to_path_buf(), daemon_id, epoch);
            if let Some(&cached) = self
                .ts_source_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&key)
            {
                return cached;
            }
            let found = ["package.json", "tsconfig.json", "jsconfig.json"]
                .iter()
                .any(|marker| canonical_ws.join(marker).is_file())
                || crate::workspace::has_source(
                    canonical_ws,
                    TYPESCRIPT_LANGUAGE_SERVER,
                    MAX_CATALOG_SOURCE_SCAN,
                );
            let mut cache = self
                .ts_source_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if cache.len() >= MAX_TS_SOURCE_CACHE_ENTRIES {
                cache.clear();
            }
            cache.insert(key, found);
            return found;
        }
        ["package.json", "tsconfig.json", "jsconfig.json"]
            .iter()
            .any(|marker| canonical_ws.join(marker).is_file())
            || crate::workspace::has_source(
                canonical_ws,
                TYPESCRIPT_LANGUAGE_SERVER,
                MAX_CATALOG_SOURCE_SCAN,
            )
    }

    /// The server could answer here: Rust needs its Cargo root, JS/TS a
    /// project marker or a source file, and both a resolvable binary. The
    /// catalog asks once per prompt, so a project created mid-session gains
    /// the tool on the next prompt without changing a running loop's tools.
    fn serves_workspace(&self, workspace: &Path, server: &str) -> bool {
        if !self.enabled(server) {
            return false;
        }
        let canonical_ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.into());
        let fs_epoch = Self::active_fs_epoch(&canonical_ws);
        if server == TYPESCRIPT_LANGUAGE_SERVER
            && !self.has_ts_project_or_source(&canonical_ws, fs_epoch)
        {
            return false;
        }
        let discovery = self.discover_with_hint_canonical(&canonical_ws, None, server, fs_epoch);
        discovery.root.is_some() && discovery.spec.is_some() && !discovery.binary_missing
    }

    fn select_server(
        &self,
        workspace: &Path,
        path: Option<&Path>,
        filter: Option<&str>,
    ) -> Result<String, CodeIntelOutcome> {
        let inferred = path.and_then(Self::profile_for_path);
        if path.is_some() && inferred.is_none() {
            return Err(CodeIntelOutcome::unavailable(
                "lsp",
                "file extension is not served by a native LSP profile",
            ));
        }
        if let Some(server) = filter {
            if ![RUST_ANALYZER, TYPESCRIPT_LANGUAGE_SERVER].contains(&server) {
                return Err(CodeIntelOutcome::unavailable(
                    server,
                    "unknown native LSP server",
                ));
            }
            if inferred.is_some_and(|profile| profile != server) {
                return Err(CodeIntelOutcome::unavailable(
                    server,
                    "server filter is incompatible with the file extension",
                ));
            }
            if !self.enabled(server) {
                return Err(CodeIntelOutcome::unavailable(
                    server,
                    "language server is disabled",
                ));
            }
            return Ok(server.into());
        }
        if let Some(server) = inferred {
            if !self.enabled(server) {
                return Err(CodeIntelOutcome::unavailable(
                    server,
                    "language server is disabled",
                ));
            }
            return Ok(server.into());
        }
        let fs_epoch = Self::active_fs_epoch(workspace);
        let mut applicable = Vec::new();
        if self.enabled(RUST_ANALYZER) {
            let rust_present = if fs_epoch.is_some() {
                self.discover_with_hint_canonical(workspace, None, RUST_ANALYZER, fs_epoch)
                    .root
                    .is_some()
            } else {
                crate::discovery::find_root_marker(workspace, &["Cargo.toml"]).is_some()
                    || crate::discovery::find_nested_root_marker(workspace, &["Cargo.toml"], 2)
                        .is_some()
            };
            if rust_present {
                applicable.push(RUST_ANALYZER);
            }
        }
        if self.enabled(TYPESCRIPT_LANGUAGE_SERVER)
            && self.has_ts_project_or_source(workspace, fs_epoch)
        {
            applicable.push(TYPESCRIPT_LANGUAGE_SERVER);
        }
        match applicable.as_slice() {
            [server] => Ok((*server).into()),
            [] => Err(CodeIntelOutcome::unavailable(
                "lsp",
                "no enabled native LSP profile applies to this workspace",
            )),
            _ => Err(CodeIntelOutcome {
                meta: CodeIntelOutcome::unavailable("lsp", "ambiguous language server").meta,
                payload: json!({"error":format!("ambiguous language server ({}); repeat the query with server", applicable.join(", ")), "servers":applicable}),
            }),
        }
    }

    fn settings(&self, server: &str) -> (Value, Value) {
        let options = self.config.servers.get(server);
        let defaults = if server == RUST_ANALYZER {
            (
                json!({"checkOnSave":false}),
                json!({"rust-analyzer":{"checkOnSave":false}}),
            )
        } else {
            // TLS can route early queries to a syntax-only project while the
            // semantic project loads. Agent queries need the semantic result.
            (
                json!({"hostInfo":"slim","tsserver":{"useSyntaxServer":"never"}}),
                json!({}),
            )
        };
        (
            options
                .and_then(|o| o.initialization_options.clone())
                .unwrap_or(defaults.0),
            options
                .and_then(|o| o.settings.clone())
                .unwrap_or(defaults.1),
        )
    }

    fn discover(&self, workspace: &Path, server: &str) -> crate::discovery::DiscoveryResult {
        self.discover_with_hint(workspace, None, server)
    }

    fn discover_with_hint(
        &self,
        workspace: &Path,
        path_hint: Option<&Path>,
        server: &str,
    ) -> crate::discovery::DiscoveryResult {
        let canonical_ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.into());
        let fs_epoch = Self::active_fs_epoch(&canonical_ws);
        self.discover_with_hint_canonical(&canonical_ws, path_hint, server, fs_epoch)
    }

    fn discover_with_hint_canonical(
        &self,
        canonical_ws: &Path,
        path_hint: Option<&Path>,
        server: &str,
        fs_epoch: Option<(u64, u64)>,
    ) -> crate::discovery::DiscoveryResult {
        let default_options = ServerOptions::default();
        let options = self.config.servers.get(server).unwrap_or(&default_options);
        let path_hint_dir = if server == RUST_ANALYZER {
            path_hint.and_then(|p| p.parent()).map(Path::to_path_buf)
        } else {
            None
        };
        let local_ts_pkg_stamp = self.local_ts_pkg_stamp(canonical_ws, server);
        let (initialization_options, settings) = self.settings(server);
        let key = DiscoveryCacheKey {
            workspace: canonical_ws.to_path_buf(),
            server: server.to_owned(),
            path_hint_dir,
            configured_server: options.path.clone(),
            config_hash: crate::discovery::config_hash(
                &json!({"args":options.args,"initialization_options":initialization_options,"settings":settings}),
            ),
            path_generation: Self::path_env_generation(),
            fs_epoch,
            project_trusted: self.config.project_trusted,
            local_ts_pkg_stamp,
        };
        let cached = self
            .discovery_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .cloned();
        if let Some(cached) = cached {
            if cached.is_negative {
                let ttl_valid = cached.cached_at.elapsed() < NEGATIVE_DISCOVERY_TTL;
                // Without an active watcher, re-check if a configured binary
                // or root Cargo.toml just appeared so unit tests that mutate a
                // fresh temp dir observe the change immediately.
                let watcher_free_invalidated = fs_epoch.is_none()
                    && (options.path.as_ref().is_some_and(|p| p.is_file())
                        || (cached.result.root.is_none()
                            && server == RUST_ANALYZER
                            && canonical_ws.join("Cargo.toml").is_file()));
                if ttl_valid && !watcher_free_invalidated {
                    return cached.result;
                }
            } else {
                // When an active watcher backs `fs_epoch`, the workspace tree
                // has not changed since this entry was cached — skip the
                // `resolve_rust_root` walk on cache hit.
                let root_exists = if fs_epoch.is_some() {
                    cached.result.root.is_some()
                } else {
                    cached.result.root.as_ref().is_some_and(|root| {
                        if server == crate::discovery::RUST_ANALYZER {
                            crate::discovery::resolve_rust_root(canonical_ws, path_hint).as_ref()
                                == Some(root)
                        } else {
                            root == &key.workspace && root.is_dir()
                        }
                    })
                };
                let binary_exists = cached.result.spec.as_ref().is_some_and(|spec| {
                    if !Path::new(&spec.command).is_file() {
                        return false;
                    }
                    if server == crate::discovery::TYPESCRIPT_LANGUAGE_SERVER {
                        if let Some(entrypoint) = spec.args.first() {
                            if !entrypoint.starts_with('-') && !Path::new(entrypoint).is_file() {
                                return false;
                            }
                        }
                    }
                    true
                });
                if root_exists && binary_exists && !cached.result.binary_missing {
                    return cached.result;
                }
            }
        }
        let discovery = crate::discovery::discover_server_with_trust(
            canonical_ws,
            path_hint,
            server,
            options.path.as_deref(),
            options.args.as_deref(),
            self.config.project_trusted,
        );
        let is_negative =
            discovery.root.is_none() || discovery.spec.is_none() || discovery.binary_missing;
        let mut cache = self
            .discovery_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.remove(&key);
        if cache.len() >= MAX_DISCOVERY_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(
            key,
            CachedDiscovery {
                result: discovery.clone(),
                cached_at: Instant::now(),
                is_negative,
            },
        );
        discovery
    }

    fn resolve_discovery(
        &self,
        workspace: &Path,
        server: &str,
        discovery: crate::discovery::DiscoveryResult,
    ) -> Result<ResolvedServer, CodeIntelOutcome> {
        let unavailable = |message: &str| CodeIntelOutcome::unavailable(server, message);
        let root = discovery
            .root
            .ok_or_else(|| unavailable("no project root found for this language server"))?;
        let root = crate::path_policy::canonical_root(&root)
            .ok_or_else(|| unavailable("workspace root is missing or cannot be canonicalized"))?;
        let workspace = crate::path_policy::canonical_root(workspace).unwrap_or_else(|| root.clone());
        let spec = discovery
            .spec
            .ok_or_else(|| unavailable("no language server configured for this workspace"))?;
        if discovery.binary_missing {
            return Err(unavailable(
                discovery
                    .unavailable_reason
                    .as_deref()
                    .unwrap_or("language server binary is unavailable"),
            ));
        }
        let (initialization_options, settings) = self.settings(server);
        Ok(ResolvedServer {
            root,
            workspace,
            spec,
            initialization_options,
            settings,
        })
    }

    fn resolve(
        &self,
        workspace: &Path,
        path: Option<&Path>,
        filter: Option<&str>,
    ) -> Result<ResolvedServer, CodeIntelOutcome> {
        let hint = filter
            .or_else(|| path.and_then(Self::profile_for_path))
            .unwrap_or("lsp");
        let canonical_ws = crate::path_policy::canonical_root(workspace)
            .ok_or_else(|| CodeIntelOutcome::unavailable(hint, "workspace is unavailable"))?;
        let server = self.select_server(&canonical_ws, path, filter)?;
        self.resolve_selected(&canonical_ws, path, &server)
    }

    fn resolve_selected(
        &self,
        canonical_ws: &Path,
        path: Option<&Path>,
        server: &str,
    ) -> Result<ResolvedServer, CodeIntelOutcome> {
        if !self.enabled(server) {
            return Err(CodeIntelOutcome::unavailable(
                server,
                "language server is disabled",
            ));
        }
        if self.stopped.load(Ordering::Acquire) {
            return Err(CodeIntelOutcome::unavailable(
                server,
                "language servers shut down",
            ));
        }
        let canonical_path = if let Some(path) = path {
            let Some(resolved_path) =
                crate::path_policy::existing_workspace_path_canonical_root(canonical_ws, path)
            else {
                return Err(CodeIntelOutcome::unavailable(
                    server,
                    "file is outside the workspace or unavailable",
                ));
            };
            Some(resolved_path)
        } else {
            None
        };
        let fs_epoch = Self::active_fs_epoch(canonical_ws);
        let path_hint_dir = if server == RUST_ANALYZER {
            canonical_path
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
        } else {
            None
        };
        let cache_key = fs_epoch.map(|_| ResolvedServerCacheKey {
            workspace: canonical_ws.to_path_buf(),
            server: server.to_owned(),
            path_hint_dir,
            path_generation: Self::path_env_generation(),
            fs_epoch,
            local_ts_pkg_stamp: self.local_ts_pkg_stamp(canonical_ws, server),
        });
        if let Some(key) = &cache_key {
            if let Some(cached) = self
                .resolved_server_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(key)
                .cloned()
            {
                return Ok(cached);
            }
        }
        let discovery = self.discover_with_hint_canonical(
            canonical_ws,
            canonical_path.as_deref(),
            server,
            fs_epoch,
        );
        let resolved = self.resolve_discovery(canonical_ws, server, discovery)?;
        if let Some(key) = cache_key {
            let mut cache = self
                .resolved_server_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if cache.len() >= MAX_RESOLVED_SERVER_CACHE_ENTRIES {
                cache.clear();
            }
            cache.insert(key, resolved.clone());
        }
        Ok(resolved)
    }

    async fn acquire_warm(&self, resolved: &ResolvedServer) -> Option<Lease> {
        self.pool
            .acquire_warm(
                &resolved.root,
                &resolved.spec,
                &resolved.initialization_options,
                &resolved.settings,
            )
            .await
    }

    async fn timed_query(
        &self,
        server: &str,
        operation: impl std::future::Future<Output = CodeIntelOutcome>,
    ) -> CodeIntelOutcome {
        let started = Instant::now();
        match tokio::time::timeout(self.config.request_timeout, operation).await {
            Ok(outcome) => outcome,
            Err(_) => Self::degraded(server, "language server query deadline exceeded", started),
        }
    }

    /// Continuation token binding a result page to both the workspace
    /// revision and the exact server generation that produced it, so a page
    /// can never silently continue after an edit or a server restart.
    fn page_revision(workspace_revision: u64, instance_id: u64) -> u64 {
        (instance_id << 32) ^ workspace_revision
    }

    fn transport_options(&self) -> crate::transport::TransportOptions {
        crate::transport::TransportOptions {
            request_timeout: self.config.request_timeout,
            ..Default::default()
        }
    }

    async fn acquire(
        &self,
        resolved: ResolvedServer,
        cancellation: Option<&slim_core::runtime::CancellationToken>,
    ) -> Result<AcquiredServer, CodeIntelOutcome> {
        let root = &resolved.root;
        let server = &resolved.spec.id;
        let acquire = async {
            for _ in 0..2 {
                let lease = self
                    .pool
                    .acquire(
                        root.clone(),
                        resolved.spec.clone(),
                        &resolved.initialization_options,
                        &resolved.settings,
                        self.transport_options(),
                        self.config.max_open_documents,
                    )
                    .await
                    .map_err(|error| {
                        crate::transport::TransportError::Protocol(error.to_string())
                    })?;
                let _ = lease.instance().refresh_workspace().await?;
                if !lease.instance().is_closed() {
                    return Ok(lease);
                }
            }
            Err(crate::transport::TransportError::Protocol(
                "workspace changed again during server refresh; retry the query".into(),
            ))
        };
        let cancelled = async {
            match cancellation {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let lease = tokio::select! {
            biased;
            _ = cancelled => return Err(CodeIntelOutcome::unavailable(server, "request cancelled during server acquisition")),
            result = acquire => result,
        }.map_err(|error| CodeIntelOutcome::unavailable(server, &error.to_string()))?;
        Ok(AcquiredServer::new(lease))
    }

    fn base_meta(
        server: &str,
        state: CodeIntelServerState,
        completeness: CodeIntelCompleteness,
        document_version: Option<i64>,
        stale: bool,
        started: Instant,
    ) -> CodeIntelMeta {
        CodeIntelMeta {
            server: server.into(),
            state,
            completeness,
            document_version,
            stale,
            elapsed_ms: elapsed_ms(started),
        }
    }

    /// Server state for a successful query outcome: indexing servers report
    /// partial completeness instead of masquerading as warm and complete.
    /// A server that never reported indexing progress (or whose workspace scan
    /// was truncated) is ready to answer but cannot certify full completeness.
    fn indexing_state(
        metrics: &crate::instance::InstanceMetrics,
    ) -> (CodeIntelServerState, CodeIntelCompleteness) {
        if metrics.indexing_active {
            (
                CodeIntelServerState::Indexing,
                CodeIntelCompleteness::Partial,
            )
        } else if metrics.scan_truncated {
            (CodeIntelServerState::Ready, CodeIntelCompleteness::Unknown)
        } else if metrics.indexing_observed {
            (CodeIntelServerState::Ready, CodeIntelCompleteness::Complete)
        } else {
            (CodeIntelServerState::Ready, CodeIntelCompleteness::Unknown)
        }
    }

    fn degraded(server: &str, error: &str, started: Instant) -> CodeIntelOutcome {
        CodeIntelOutcome {
            meta: Self::base_meta(
                server,
                CodeIntelServerState::Degraded,
                CodeIntelCompleteness::Unknown,
                None,
                false,
                started,
            ),
            payload: json!({ "error": error }),
        }
    }

    async fn degraded_document(
        &self,
        instance: &crate::instance::LspServerInstance,
        document: &SyncedDocument,
        error: &str,
        started: Instant,
    ) -> CodeIntelOutcome {
        CodeIntelOutcome {
            meta: self
                .document_meta(
                    instance,
                    document,
                    CodeIntelServerState::Degraded,
                    CodeIntelCompleteness::Unknown,
                    started,
                )
                .await,
            payload: json!({ "error": error }),
        }
    }

    async fn ensure_document(
        instance: &crate::instance::LspServerInstance,
        documents: &mut OperationDocuments,
        path: &Path,
    ) -> Option<SyncedDocument> {
        let path = documents.resolve_path(path)?;
        let existing = instance.document_content_snapshot_canonical(&path).await;
        if let Some((version, content)) = &existing {
            if content.stamp_matches_path(&path) {
                documents.remember(path.clone(), Arc::clone(content));
                return Some(SyncedDocument {
                    path,
                    version: *version,
                    workspace_revision: documents.workspace_revision,
                    content: Arc::clone(content),
                    modified_or_opened: false,
                });
            }
        }
        let previous_version = existing.map(|(version, _)| version);
        let (path, content) = documents.load(&path)?;
        let version = instance
            .sync_document_content_canonical(&path, Arc::clone(&content))
            .await?;
        Some(SyncedDocument {
            path,
            version,
            workspace_revision: documents.workspace_revision,
            content,
            modified_or_opened: previous_version != Some(version),
        })
    }

    async fn operation_document(
        instance: &crate::instance::LspServerInstance,
        documents: &mut OperationDocuments,
        path: &Path,
    ) -> Option<(PathBuf, Arc<crate::document::DocumentContent>)> {
        let path = documents.resolve_path(path)?;
        if let Some(content) = documents.loaded.get(&path) {
            return Some((path, Arc::clone(content)));
        }
        if let Some((_version, content)) = instance.document_content_snapshot_canonical(&path).await
        {
            if content.stamp_matches_path(&path) {
                documents.remember(path.clone(), Arc::clone(&content));
                return Some((path, content));
            }
        }
        documents.load(&path)
    }

    async fn document_is_stale(
        &self,
        instance: &crate::instance::LspServerInstance,
        document: &SyncedDocument,
    ) -> bool {
        if instance.workspace_revision() != document.workspace_revision {
            return true;
        }
        let Some((version, _content)) = instance
            .document_content_snapshot_canonical(&document.path)
            .await
        else {
            return true;
        };
        if version != document.version {
            return true;
        }
        !document.content.stamp_matches_path(&document.path)
    }

    async fn document_meta(
        &self,
        instance: &crate::instance::LspServerInstance,
        document: &SyncedDocument,
        state: CodeIntelServerState,
        completeness: CodeIntelCompleteness,
        started: Instant,
    ) -> CodeIntelMeta {
        Self::base_meta(
            &instance.spec().id,
            state,
            completeness,
            Some(document.version),
            self.document_is_stale(instance, document).await,
            started,
        )
    }

    fn human_position(
        encoding: PositionEncoding,
        content: &crate::document::DocumentContent,
        lsp_line: u32,
        lsp_character: u32,
    ) -> (u32, u32) {
        let human_line = lsp_line.saturating_add(1);
        let Some(line) = content.line(lsp_line) else {
            return (human_line, lsp_character.saturating_add(1));
        };
        // Human columns count Unicode scalar values (1-based), not encoding
        // units: translate the LSP character to a byte offset, then count
        // chars. An out-of-range character clamps to the end of the line so
        // the diagnostic/result stays visible instead of shifting.
        let byte =
            PositionCodec::character_to_byte(encoding, line, lsp_character).unwrap_or(line.len());
        let column = line
            .get(..byte)
            .map(|prefix| prefix.chars().count())
            .unwrap_or_default();
        (
            human_line,
            u32::try_from(column.saturating_add(1)).unwrap_or(u32::MAX),
        )
    }

    fn human_to_lsp(
        encoding: PositionEncoding,
        content: &crate::document::DocumentContent,
        human_line: u32,
        human_column: u32,
    ) -> Option<(u32, u32)> {
        let line_index = human_line.checked_sub(1)?;
        let line = content.line(line_index)?;
        let char_index = usize::try_from(human_column.checked_sub(1)?).ok()?;
        let char_count = line.chars().count();
        if char_index > char_count {
            return None;
        }
        let byte = if char_index == char_count {
            line.len()
        } else {
            line.char_indices()
                .nth(char_index)
                .map(|(index, _)| index)?
        };
        let lsp_column = PositionCodec::byte_to_character(encoding, line, byte)?;
        Some((line_index, lsp_column))
    }

    fn diagnostic_row(
        encoding: PositionEncoding,
        content: &crate::document::DocumentContent,
        item: Diagnostic,
    ) -> Value {
        let (line, column) = Self::human_position(
            encoding,
            content,
            item.range.start.line,
            item.range.start.character,
        );
        let message = truncate_text(&item.message, MAX_DIAGNOSTIC_MESSAGE_CHARS);
        json!({
            "severity": severity_name(item.severity),
            "code": item.code.as_ref().map(diagnostic_code_string),
            "source": item.source,
            "line": line,
            "column": column,
            "message": message,
        })
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn line_context(content: &crate::document::DocumentContent, line_index: u32) -> Option<String> {
    let raw = content.line(line_index)?;
    Some(truncate_text(raw, MAX_CONTEXT_LINE_CHARS))
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        truncated.push_str("...");
    }
    truncated
}

fn symbol_kind_name(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::FILE => "file",
        SymbolKind::MODULE => "module",
        SymbolKind::NAMESPACE => "namespace",
        SymbolKind::PACKAGE => "package",
        SymbolKind::CLASS => "class",
        SymbolKind::METHOD => "method",
        SymbolKind::PROPERTY => "property",
        SymbolKind::FIELD => "field",
        SymbolKind::CONSTRUCTOR => "constructor",
        SymbolKind::ENUM => "enum",
        SymbolKind::INTERFACE => "interface",
        SymbolKind::FUNCTION => "function",
        SymbolKind::VARIABLE => "variable",
        SymbolKind::CONSTANT => "constant",
        SymbolKind::STRING => "string",
        SymbolKind::NUMBER => "number",
        SymbolKind::BOOLEAN => "boolean",
        SymbolKind::ARRAY => "array",
        SymbolKind::OBJECT => "object",
        SymbolKind::KEY => "key",
        SymbolKind::NULL => "null",
        SymbolKind::ENUM_MEMBER => "enum member",
        SymbolKind::STRUCT => "struct",
        SymbolKind::EVENT => "event",
        SymbolKind::OPERATOR => "operator",
        SymbolKind::TYPE_PARAMETER => "type parameter",
        _ => "symbol",
    }
}

/// Lower is better; without a query every symbol ranks equally, so the stable
/// sort keeps document order. A hint only reorders — it never drops results.
fn symbol_query_rank(name: &str, query: Option<&str>) -> u8 {
    let Some(query) = query else {
        return 0;
    };
    let lower = name.to_lowercase();
    let needle = query.to_lowercase();
    if lower == needle {
        0
    } else if lower.starts_with(&needle) {
        1
    } else if lower.contains(&needle) {
        2
    } else {
        3
    }
}

fn severity_name(severity: Option<lsp_types::DiagnosticSeverity>) -> &'static str {
    match severity {
        Some(lsp_types::DiagnosticSeverity::ERROR) => "error",
        Some(lsp_types::DiagnosticSeverity::WARNING) => "warning",
        Some(lsp_types::DiagnosticSeverity::INFORMATION) => "info",
        Some(lsp_types::DiagnosticSeverity::HINT) => "hint",
        _ => "diagnostic",
    }
}

fn diagnostic_code_string(code: &lsp_types::NumberOrString) -> String {
    match code {
        lsp_types::NumberOrString::Number(number) => number.to_string(),
        lsp_types::NumberOrString::String(text) => text.clone(),
    }
}

fn file_uri_string(path: &Path) -> Option<String> {
    crate::instance::file_uri(path).map(|url| url.to_string())
}

fn hover_text(contents: &HoverContents) -> String {
    match contents {
        HoverContents::Scalar(marked) => marked_string_text(marked),
        HoverContents::Array(items) => items
            .iter()
            .map(marked_string_text)
            .collect::<Vec<_>>()
            .join("\n"),
        HoverContents::Markup(markup) => markup_text(markup),
    }
}

fn marked_string_text(marked: &MarkedString) -> String {
    match marked {
        MarkedString::String(text) => text.clone(),
        MarkedString::LanguageString(language) => {
            format!("{}: {}", language.language, language.value)
        }
    }
}

fn markup_text(markup: &MarkupContent) -> String {
    markup.value.clone()
}

fn parse_location(
    documents: &mut OperationDocuments,
    location: &Location,
) -> Option<(PathBuf, u32, u32)> {
    let path = documents.resolve_uri(&location.uri)?;
    Some((
        path,
        location.range.start.line,
        location.range.start.character,
    ))
}

#[async_trait::async_trait]
impl CodeIntelligence for LspCodeIntelligence {
    fn supports_workspace(&self, workspace: &Path) -> bool {
        !self.stopped.load(Ordering::Acquire)
            && [RUST_ANALYZER, TYPESCRIPT_LANGUAGE_SERVER]
                .into_iter()
                .any(|server| self.serves_workspace(workspace, server))
    }

    fn cache_scope(&self) -> u64 {
        self.manager_id
    }

    fn cache_generation(&self) -> u64 {
        self.pool.generation()
    }

    async fn status(&self, workspace: &Path) -> CodeIntelOutcome {
        let started = Instant::now();
        let stopped = self.stopped.load(Ordering::Acquire);
        let mut servers = Vec::new();
        let mut ready = false;
        let mut indexing = false;
        let mut configured = false;
        for (id, options) in &self.config.servers {
            if ![RUST_ANALYZER, TYPESCRIPT_LANGUAGE_SERVER].contains(&id.as_str()) {
                servers.push(json!({"server":id,"state":"unsupported","reason":"unknown native LSP profile"}));
                continue;
            }
            if stopped || !options.enabled {
                servers.push(json!({"server":id,"state":if stopped {"stopped"} else {"disabled"}}));
                continue;
            }
            let discovery = self.discover(workspace, id);
            let mut row = json!({
                "server":id,
                "root":discovery.root.as_ref().map(|root| crate::path_policy::canonical_root(root).unwrap_or_else(|| root.clone())),
                "binary":discovery.spec.as_ref().map(|spec| &spec.command),
                "binary_missing":discovery.binary_missing,
                "reason":discovery.unavailable_reason,
                "state":if discovery.binary_missing || discovery.root.is_none() {"unavailable"} else {"configured"},
            });
            configured |= !discovery.binary_missing && discovery.root.is_some();
            if let Ok(resolved) = self.resolve_discovery(workspace, id, discovery) {
                if let Some(lease) = self.acquire_warm(&resolved).await {
                    let metrics = lease.instance().metrics().await;
                    indexing |= metrics.indexing_active;
                    ready |= !metrics.indexing_active;
                    row["state"] = json!(if metrics.indexing_active {
                        "indexing"
                    } else {
                        "ready"
                    });
                    row["indexing"] = json!(metrics.indexing_active);
                    row["indexing_observed"] = json!(metrics.indexing_observed);
                    row["open_documents"] = json!(metrics.open_documents);
                    row["diagnostic_uris"] = json!(metrics.diagnostic_uris);
                }
            }
            servers.push(row);
        }
        let state = if stopped {
            CodeIntelServerState::Stopped
        } else if indexing {
            CodeIntelServerState::Indexing
        } else if ready {
            CodeIntelServerState::Ready
        } else if configured {
            // Launchable but not started yet: servers start on first query.
            CodeIntelServerState::Starting
        } else {
            CodeIntelServerState::Unavailable
        };
        let server = if self.config.servers.len() == 1 {
            self.config.servers.keys().next().unwrap().as_str()
        } else {
            "lsp"
        };
        CodeIntelOutcome {
            meta: Self::base_meta(
                server,
                state,
                CodeIntelCompleteness::Unknown,
                None,
                false,
                started,
            ),
            payload: json!({"servers":servers,"summary":if stopped {"language servers shut down"} else {"native language servers start automatically on semantic queries; configured does not mean running"}}),
        }
    }

    async fn prewarm_file(
        &self,
        workspace: &Path,
        path: &Path,
        allow_spawn: bool,
        cancellation: Option<slim_core::runtime::CancellationToken>,
    ) {
        if cancellation
            .as_ref()
            .is_some_and(slim_core::runtime::CancellationToken::is_cancelled)
        {
            return;
        }
        let Ok(resolved) = self.resolve(workspace, Some(path), None) else {
            return;
        };
        let allowed_workspace = resolved.workspace.clone();
        // Hold the pool lease across `ensure_document` so idle shutdown or
        // `max_servers` eviction cannot race the in-flight `didOpen`.
        let lease: Lease = if allow_spawn {
            let Ok(acq) = self.acquire(resolved, cancellation.as_ref()).await else {
                return;
            };
            acq.lease
        } else {
            let Some(lease) = self.acquire_warm(&resolved).await else {
                return;
            };
            lease
        };
        let instance = lease.instance();
        let rev = instance.workspace_revision();
        let mut docs = OperationDocuments::new(&allowed_workspace, rev);
        let _ = Self::ensure_document(instance, &mut docs, path).await;
    }

    async fn definition(&self, query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
        self.timed_query(Self::profile_for_path(&query.path).unwrap_or("lsp"), async {
        let started = Instant::now();
        let resolved = match self.resolve(&query.workspace, Some(&query.path), None) {
            Ok(resolved) => resolved,
            Err(outcome) => return outcome,
        };
        let allowed_workspace = resolved.workspace.clone();
        let instance = match self
            .acquire(resolved, query.cancellation.as_ref())
            .await
        {
            Ok(instance) => instance,
            Err(outcome) => return outcome,
        };
        let mut documents =
            OperationDocuments::new(&allowed_workspace, instance.workspace_revision());
        let Some(document) = Self::ensure_document(&instance, &mut documents, &query.path).await
        else {
            return CodeIntelOutcome::unavailable(
                &instance.spec().id,
                FILE_NOT_SERVED,
            );
        };
        let metrics = instance.metrics().await;
        let encoding = metrics.encoding;
        let (state, completeness) = Self::indexing_state(&metrics);
        let Some((lsp_line, lsp_char)) =
            Self::human_to_lsp(encoding, &document.content, query.line, query.column)
        else {
            return CodeIntelOutcome {
                meta: self
                    .document_meta(&instance, &document, state, completeness, started)
                    .await,
                payload: json!({
                    "error": format!(
                        "position {}:{} is outside {}",
                        query.line,
                        query.column,
                        document.path.display()
                    )
                }),
            };
        };
        let Some(uri) = file_uri_string(&document.path) else {
            return self
                .degraded_document(
                    &instance,
                    &document,
                    URI_CONVERSION_FAILED,
                    started,
                )
                .await;
        };
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": lsp_line, "character": lsp_char },
        });
        let response_value = match instance
            .request_value_cancellable(
                "textDocument/definition",
                params,
                query.cancellation.as_ref(),
            )
            .await
        {
            Ok(value) => value,
            Err(error) => {
                return self
                    .degraded_document(&instance, &document, &error.to_string(), started)
                    .await;
            }
        };
        instance.mark_semantic_ready().await;
        let (state, completeness) = Self::indexing_state(&instance.metrics().await);

        let mut found = false;
        let mut preview = None;
        let mut file = String::new();
        let mut line = 1_u32;
        let mut column = 1_u32;
        let mut locations_received = 0usize;
        let mut locations_out_of_scope = 0usize;
        if !response_value.is_null() {
            let response: GotoDefinitionResponse = match serde_json::from_value(response_value) {
                Ok(response) => response,
                Err(error) => {
                    return self
                        .degraded_document(
                            &instance,
                            &document,
                            &format!("definition response: {error}"),
                            started,
                        )
                        .await;
                }
            };
            let locations: Vec<Location> = match response {
                GotoDefinitionResponse::Scalar(location) => vec![location],
                GotoDefinitionResponse::Array(locations) => locations,
                GotoDefinitionResponse::Link(links) => links
                    .into_iter()
                    .map(|link: LocationLink| Location {
                        uri: link.target_uri,
                        range: link.target_selection_range,
                    })
                    .collect(),
            };
            locations_received = locations.len();
            // Scan every location so the out-of-scope count is exact — URI
            // resolution is cached per file, so the extra passes are cheap.
            let mut located = None;
            for location in &locations {
                match parse_location(&mut documents, location) {
                    Some(parsed) => {
                        if located.is_none() {
                            located = Some(parsed);
                        }
                    }
                    None => locations_out_of_scope += 1,
                }
            }
            if let Some((target, target_line, target_char)) = located {
                if let Some(relative) = documents.relative_path(&target) {
                    let Some((_path, content)) =
                        Self::operation_document(&instance, &mut documents, &target).await
                    else {
                        return self.degraded_document(&instance, &document,
                            &format!("definition target {relative} is too large, unreadable, or not UTF-8; position unavailable"), started).await;
                    };
                    (line, column) =
                        Self::human_position(encoding, &content, target_line, target_char);
                    preview = line_context(&content, target_line);
                    found = true;
                    file = relative;
                }
            }
        }
        // `found` alone cannot distinguish "no definition" from "the
        // definition lives outside the allowed workspace scope" — the
        // counts make that difference visible to the renderer.
        CodeIntelOutcome {
            meta: self
                .document_meta(&instance, &document, state, completeness, started)
                .await,
            payload: json!({
                "found": found,
                "preview": preview,
                "file": file,
                "line": line,
                "column": column,
                "symbol": query.symbol.clone(),
                "locations_received": locations_received,
                "locations_out_of_scope": locations_out_of_scope,
            }),
        }
        }).await
    }

    async fn references(&self, query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
        self.timed_query(Self::profile_for_path(&query.path).unwrap_or("lsp"), async {
        let started = Instant::now();
        let max_results = query.max_results.clamp(1, MAX_CODE_INTEL_RESULTS);
        let resolved = match self.resolve(&query.workspace, Some(&query.path), None) {
            Ok(resolved) => resolved,
            Err(outcome) => return outcome,
        };
        let allowed_workspace = resolved.workspace.clone();
        let instance = match self
            .acquire(resolved, query.cancellation.as_ref())
            .await
        {
            Ok(instance) => instance,
            Err(outcome) => return outcome,
        };
        let mut documents =
            OperationDocuments::new(&allowed_workspace, instance.workspace_revision());
        let revision = Self::page_revision(documents.workspace_revision, instance.id());
        if query.revision.is_some_and(|expected| expected != revision) {
            return Self::degraded(&instance.spec().id,
                "workspace or server state changed since the previous page; re-run with \"offset\": 0",
                started,
            );
        }
        let Some(document) = Self::ensure_document(&instance, &mut documents, &query.path).await
        else {
            return CodeIntelOutcome::unavailable(
                &instance.spec().id,
                FILE_NOT_SERVED,
            );
        };
        let metrics = instance.metrics().await;
        let encoding = metrics.encoding;
        let (state, completeness) = Self::indexing_state(&metrics);
        let Some((lsp_line, lsp_char)) =
            Self::human_to_lsp(encoding, &document.content, query.line, query.column)
        else {
            return CodeIntelOutcome {
                meta: self
                    .document_meta(&instance, &document, state, completeness, started)
                    .await,
                payload: json!({ "error": "position is outside the file" }),
            };
        };
        let Some(uri) = file_uri_string(&document.path) else {
            return self
                .degraded_document(
                    &instance,
                    &document,
                    URI_CONVERSION_FAILED,
                    started,
                )
                .await;
        };
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": lsp_line, "character": lsp_char },
            "context": { "includeDeclaration": false },
        });
        let response_value = match instance
            .request_value_cancellable(
                "textDocument/references",
                params,
                query.cancellation.as_ref(),
            )
            .await
        {
            Ok(value) => value,
            Err(error) => {
                return self
                    .degraded_document(&instance, &document, &error.to_string(), started)
                    .await;
            }
        };
        let locations = match serde_json::from_value::<Option<Vec<Location>>>(response_value) {
            Ok(locations) => locations.unwrap_or_default(),
            Err(error) => {
                return self
                    .degraded_document(
                        &instance,
                        &document,
                        &format!("references response: {error}"),
                        started,
                    )
                    .await
            }
        };
        instance.mark_semantic_ready().await;
        let post_metrics = instance.metrics().await;
        let mut by_file: BTreeMap<String, Vec<(u32, u32, Option<String>)>> = BTreeMap::new();
        let received = locations.len();
        let scan_truncated = received > MAX_REFERENCE_SCAN;
        let offset = query.offset;
        let mut total = 0_usize;
        let mut shown = 0_usize;
        // Cursor of the next page: one past the last in-window index. Items
        // that fail resolution still advance the cursor — they can never be
        // displayed, so later pages skip them instead of repeating siblings.
        let mut next_offset = offset;
        let mut total_files = std::collections::BTreeSet::new();
        for location in locations.into_iter().take(MAX_REFERENCE_SCAN) {
            let Some((path, target_line, target_char)) = parse_location(&mut documents, &location)
            else {
                continue;
            };
            let Some(relative) = documents.relative_path(&path) else {
                continue;
            };
            let index = total;
            total = total.saturating_add(1);
            total_files.insert(relative.clone());
            // Only the page window pays for document opens and context lines;
            // everything outside [offset, offset + max_results) is counted
            // but never resolved.
            if index < offset || shown >= max_results {
                continue;
            }
            next_offset = index.saturating_add(1);
            let Some((_path, content)) =
                Self::operation_document(&instance, &mut documents, &path).await
            else {
                continue;
            };
            let (line, column) = Self::human_position(encoding, &content, target_line, target_char);
            by_file.entry(relative).or_default().push((
                line,
                column,
                line_context(&content, target_line),
            ));
            shown = shown.saturating_add(1);
        }
        let files: Vec<Value> = by_file
            .into_iter()
            .map(|(file, results)| {
                let count = results.len();
                let results: Vec<Value> = results
                    .into_iter()
                    .map(|(line, column, context)| {
                        json!({ "line": line, "column": column, "context": context })
                    })
                    .collect();
                json!({ "file": file, "count": count, "results": results })
            })
            .collect();
        let (state, completeness) = Self::indexing_state(&post_metrics);
        CodeIntelOutcome {
            meta: self
                .document_meta(&instance, &document, state, completeness, started)
                .await,
            payload: json!({
                "total": total,
                "total_files": total_files.len(),
                "shown": shown,
                "offset": offset,
                "has_more": next_offset < total,
                "next_offset": next_offset,
                "received": received,
                "scanned": received.min(MAX_REFERENCE_SCAN),
                "scan_truncated": scan_truncated,
                "revision": revision,
                "files": files,
                "symbol": query.symbol.clone(),
            }),
        }
        }).await
    }

    async fn hover(&self, query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
        self.timed_query(
            Self::profile_for_path(&query.path).unwrap_or("lsp"),
            async {
                let started = Instant::now();
                let resolved = match self.resolve(&query.workspace, Some(&query.path), None) {
                    Ok(resolved) => resolved,
                    Err(outcome) => return outcome,
                };
                let allowed_workspace = resolved.workspace.clone();
                let instance = match self.acquire(resolved, query.cancellation.as_ref()).await {
                    Ok(instance) => instance,
                    Err(outcome) => return outcome,
                };
                let mut documents =
                    OperationDocuments::new(&allowed_workspace, instance.workspace_revision());
                let Some(document) =
                    Self::ensure_document(&instance, &mut documents, &query.path).await
                else {
                    return CodeIntelOutcome::unavailable(
                        &instance.spec().id,
                        FILE_NOT_SERVED,
                    );
                };
                let metrics = instance.metrics().await;
                let encoding = metrics.encoding;
                let (state, completeness) = Self::indexing_state(&metrics);
                let Some((lsp_line, lsp_char)) =
                    Self::human_to_lsp(encoding, &document.content, query.line, query.column)
                else {
                    return CodeIntelOutcome {
                        meta: self
                            .document_meta(&instance, &document, state, completeness, started)
                            .await,
                        payload: json!({ "error": "position is outside the file" }),
                    };
                };
                let Some(uri) = file_uri_string(&document.path) else {
                    return self
                        .degraded_document(
                            &instance,
                            &document,
                            URI_CONVERSION_FAILED,
                            started,
                        )
                        .await;
                };
                let response_value = match instance
                    .request_value_cancellable(
                        "textDocument/hover",
                        json!({
                            "textDocument": { "uri": uri },
                            "position": { "line": lsp_line, "character": lsp_char },
                        }),
                        query.cancellation.as_ref(),
                    )
                    .await
                {
                    Ok(value) => value,
                    Err(error) => {
                        return self
                            .degraded_document(&instance, &document, &error.to_string(), started)
                            .await;
                    }
                };
                let payload =
                    match serde_json::from_value::<Option<lsp_types::Hover>>(response_value) {
                        Ok(Some(hover)) => {
                            let raw = hover_text(&hover.contents);
                            let text = truncate_text(&raw, MAX_HOVER_TEXT_CHARS);
                            json!({
                                "found": !raw.is_empty(),
                                "text": text,
                                "truncated": text != raw,
                            })
                        }
                        Ok(None) => json!({ "found": false, "text": "", "truncated": false }),
                        Err(error) => {
                            return self
                                .degraded_document(
                                    &instance,
                                    &document,
                                    &format!("hover response: {error}"),
                                    started,
                                )
                                .await
                        }
                    };
                instance.mark_semantic_ready().await;
                let (state, completeness) = Self::indexing_state(&instance.metrics().await);
                CodeIntelOutcome {
                    meta: self
                        .document_meta(&instance, &document, state, completeness, started)
                        .await,
                    payload,
                }
            },
        )
        .await
    }

    async fn symbols(&self, query: &CodeIntelSymbolQuery) -> CodeIntelOutcome {
        let hint = query
            .server
            .as_deref()
            .or_else(|| query.path.as_deref().and_then(Self::profile_for_path))
            .unwrap_or("lsp");
        let canonical_ws = match crate::path_policy::canonical_root(&query.workspace) {
            Some(ws) => ws,
            None => return CodeIntelOutcome::unavailable(hint, "workspace is unavailable"),
        };
        let selected = match self.select_server(
            &canonical_ws,
            query.path.as_deref(),
            query.server.as_deref(),
        ) {
            Ok(server) => server,
            Err(outcome) => return outcome,
        };
        self.timed_query(&selected, async {
        let started = Instant::now();
        let max_results = query.max_results.clamp(1, MAX_CODE_INTEL_RESULTS);
        let resolved =
            match self.resolve_selected(&canonical_ws, query.path.as_deref(), &selected) {
                Ok(resolved) => resolved,
                Err(outcome) => return outcome,
            };
        let allowed_workspace = resolved.workspace.clone();
        let instance = match self
            .acquire(resolved, query.cancellation.as_ref())
            .await
        {
            Ok(instance) => instance,
            Err(outcome) => return outcome,
        };
        let metrics = instance.metrics().await;
        let encoding = metrics.encoding;
        let mut documents =
            OperationDocuments::new(&allowed_workspace, instance.workspace_revision());
        let revision = Self::page_revision(documents.workspace_revision, instance.id());
        if query.revision.is_some_and(|expected| expected != revision) {
            return Self::degraded(&instance.spec().id,
                "workspace or server state changed since the previous page; re-run with \"offset\": 0",
                started,
            );
        }
        let offset = query.offset;

        if let Some(path) = &query.path {
            let Some(document) = Self::ensure_document(&instance, &mut documents, path).await
            else {
                return CodeIntelOutcome::unavailable(
                    &instance.spec().id,
                    FILE_NOT_SERVED,
                );
            };
            let Some(lsp_uri) = crate::instance::file_uri(&document.path)
                .and_then(|uri| crate::instance::to_lsp_uri(&uri))
            else {
                return self
                    .degraded_document(
                        &instance,
                        &document,
                        URI_CONVERSION_FAILED,
                        started,
                    )
                    .await;
            };
            let params = DocumentSymbolParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: lsp_uri },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            };
            let response_value = match instance
                .request_value_cancellable(
                    "textDocument/documentSymbol",
                    serde_json::to_value(&params).unwrap_or(Value::Null),
                    query.cancellation.as_ref(),
                )
                .await
            {
                Ok(value) => value,
                Err(error) => {
                    return self
                        .degraded_document(&instance, &document, &error.to_string(), started)
                        .await;
                }
            };
            let response =
                match serde_json::from_value::<Option<DocumentSymbolResponse>>(response_value) {
                    Ok(response) => {
                        response.unwrap_or_else(|| DocumentSymbolResponse::Flat(Vec::new()))
                    }
                    Err(error) => {
                        return self
                            .degraded_document(
                                &instance,
                                &document,
                                &format!("document symbols response: {error}"),
                                started,
                            )
                            .await;
                    }
                };
            // Ranking happens before the page window, so a `query` match pulls
            // the target into view even when it sits past the display limit;
            // equal ranks keep document order. Items outside the window are
            // counted but never resolved.
            let name_rank = |name: &str| symbol_query_rank(name, query.query.as_deref());
            let mut symbols = Vec::new();
            let mut next_offset = offset;
            let total: usize;
            let received;
            match response {
                DocumentSymbolResponse::Flat(flat) => {
                    received = flat.len();
                    let mut candidates = Vec::new();
                    for item in flat {
                        let Some((target, target_line, target_char)) =
                            parse_location(&mut documents, &item.location)
                        else {
                            continue;
                        };
                        let Some(file) = documents.relative_path(&target) else {
                            continue;
                        };
                        candidates.push((
                            name_rank(&item.name),
                            item.name,
                            symbol_kind_name(item.kind),
                            item.container_name,
                            target,
                            target_line,
                            target_char,
                            file,
                        ));
                    }
                    candidates.sort_by_key(|candidate| candidate.0);
                    total = candidates.len();
                    for (
                        index,
                        (_rank, name, kind, container, target, target_line, target_char, file),
                    ) in candidates.into_iter().enumerate()
                    {
                        if index < offset || symbols.len() >= max_results {
                            continue;
                        }
                        next_offset = index.saturating_add(1);
                        let Some((_path, content)) =
                            Self::operation_document(&instance, &mut documents, &target).await
                        else {
                            continue;
                        };
                        let (line, column) =
                            Self::human_position(encoding, &content, target_line, target_char);
                        symbols.push(json!({
                            "name": name,
                            "kind": kind,
                            "file": file,
                            "line": line,
                            "column": column,
                            "container": container,
                        }));
                    }
                }
                DocumentSymbolResponse::Nested(nested) => {
                    let mut stack: Vec<(DocumentSymbol, usize)> = nested
                        .into_iter()
                        .rev()
                        .map(|item| (item, 0_usize))
                        .collect();
                    // Nested symbols live in the queried document itself, so
                    // positions convert against its content (no per-item
                    // lookup). selectionRange is the navigation target.
                    let file = documents.relative_path(&document.path).unwrap_or_default();
                    let mut candidates = Vec::new();
                    while let Some((item, depth)) = stack.pop() {
                        let (line, column) = Self::human_position(
                            encoding,
                            &document.content,
                            item.selection_range.start.line,
                            item.selection_range.start.character,
                        );
                        candidates.push((
                            name_rank(&item.name),
                            format!("{}{}", "  ".repeat(depth), item.name),
                            symbol_kind_name(item.kind),
                            item.detail,
                            line,
                            column,
                        ));
                        if let Some(children) = item.children {
                            for child in children.into_iter().rev() {
                                stack.push((child, depth.saturating_add(1)));
                            }
                        }
                    }
                    received = candidates.len();
                    candidates.sort_by_key(|candidate| candidate.0);
                    total = candidates.len();
                    for (index, (_rank, name, kind, detail, line, column)) in
                        candidates.into_iter().enumerate()
                    {
                        if index < offset || symbols.len() >= max_results {
                            continue;
                        }
                        next_offset = index.saturating_add(1);
                        symbols.push(json!({
                            "name": name,
                            "kind": kind,
                            "detail": detail,
                            "file": file,
                            "line": line,
                            "column": column,
                        }));
                    }
                }
            }
            instance.mark_semantic_ready().await;
            let (state, completeness) = Self::indexing_state(&instance.metrics().await);
            let shown = symbols.len();
            return CodeIntelOutcome {
                meta: self
                    .document_meta(&instance, &document, state, completeness, started)
                    .await,
                payload: json!({
                    "kind": "document",
                    "query": query.query.clone(),
                    "received": received,
                    "total": total,
                    "shown": shown,
                    "offset": offset,
                    "has_more": next_offset < total,
                    "next_offset": next_offset,
                    "revision": revision,
                    "symbols": symbols,
                }),
            };
        }

        if instance.spec().id == TYPESCRIPT_LANGUAGE_SERVER {
            // tsserver has no loaded project until a source has been opened.
            // An oversized, unreadable or non-UTF-8 shallowest source (e.g. a
            // generated bundle) must not block the query: try the next ones.
            let anchors = instance
                .workspace_source_anchors(MAX_WORKSPACE_ANCHOR_ATTEMPTS)
                .await;
            let mut opened = anchors.is_empty();
            for anchor in &anchors {
                if instance.is_closed() {
                    break;
                }
                if Self::ensure_document(&instance, &mut documents, anchor)
                    .await
                    .is_some()
                {
                    opened = true;
                    break;
                }
            }
            if !opened {
                return CodeIntelOutcome::unavailable(
                    &instance.spec().id,
                    "workspace source could not be opened to load the TypeScript project",
                );
            }
        }
        let params = WorkspaceSymbolParams {
            query: query.query.clone().unwrap_or_default(),
            ..Default::default()
        };
        let response_value = match instance
            .request_value_cancellable(
                "workspace/symbol",
                serde_json::to_value(&params).unwrap_or(Value::Null),
                query.cancellation.as_ref(),
            )
            .await
        {
            Ok(value) => value,
            Err(error) => return Self::degraded(&instance.spec().id, &error.to_string(), started),
        };
        let response =
            match serde_json::from_value::<Option<WorkspaceSymbolResponse>>(response_value) {
                Ok(response) => {
                    response.unwrap_or_else(|| WorkspaceSymbolResponse::Flat(Vec::new()))
                }
                Err(error) => {
                    return Self::degraded(&instance.spec().id,
                        &format!("workspace symbols response: {error}"),
                        started,
                    );
                }
            };
        // The server already searched by `query`, so workspace results keep
        // server order; only the page window pays for document opens.
        let mut symbols = Vec::new();
        let mut next_offset = offset;
        let mut total = 0_usize;
        let received;
        match response {
            WorkspaceSymbolResponse::Flat(flat) => {
                received = flat.len();
                for item in flat {
                    let Some((target, target_line, target_char)) =
                        parse_location(&mut documents, &item.location)
                    else {
                        continue;
                    };
                    let Some(file) = documents.relative_path(&target) else {
                        continue;
                    };
                    let index = total;
                    total = total.saturating_add(1);
                    if index < offset || symbols.len() >= max_results {
                        continue;
                    }
                    next_offset = index.saturating_add(1);
                    let Some((_path, content)) =
                        Self::operation_document(&instance, &mut documents, &target).await
                    else {
                        continue;
                    };
                    let (line, column) =
                        Self::human_position(encoding, &content, target_line, target_char);
                    symbols.push(json!({
                        "name": item.name,
                        "kind": symbol_kind_name(item.kind),
                        "file": file,
                        "line": line,
                        "column": column,
                        "container": item.container_name,
                    }));
                }
            }
            WorkspaceSymbolResponse::Nested(nested) => {
                received = nested.len();
                for item in nested {
                    match item.location {
                        OneOf::Left(location) => {
                            let Some(target) = documents.resolve_uri(&location.uri) else {
                                continue;
                            };
                            let Some(file) = documents.relative_path(&target) else {
                                continue;
                            };
                            let index = total;
                            total = total.saturating_add(1);
                            if index < offset || symbols.len() >= max_results {
                                continue;
                            }
                            next_offset = index.saturating_add(1);
                            let Some((_path, content)) =
                                Self::operation_document(&instance, &mut documents, &target).await
                            else {
                                continue;
                            };
                            let (line, column) = Self::human_position(
                                encoding,
                                &content,
                                location.range.start.line,
                                location.range.start.character,
                            );
                            symbols.push(json!({
                                "name": item.name,
                                "kind": symbol_kind_name(item.kind),
                                "file": file,
                                "line": line,
                                "column": column,
                                "container": item.container_name,
                            }));
                        }
                        OneOf::Right(symbol_location) => {
                            let Some(target) = documents.resolve_uri(&symbol_location.uri) else {
                                continue;
                            };
                            let Some(file) = documents.relative_path(&target) else {
                                continue;
                            };
                            let index = total;
                            total = total.saturating_add(1);
                            if index < offset || symbols.len() >= max_results {
                                continue;
                            }
                            next_offset = index.saturating_add(1);
                            symbols.push(json!({
                                "name": item.name,
                                "kind": symbol_kind_name(item.kind),
                                "file": file,
                                "line": null,
                                "column": null,
                                "container": item.container_name,
                            }));
                        }
                    }
                }
            }
        }
        instance.mark_semantic_ready().await;
        let (state, completeness) = Self::indexing_state(&instance.metrics().await);
        let shown = symbols.len();
        CodeIntelOutcome {
            meta: Self::base_meta(&instance.spec().id, state, completeness, None, false, started),
            payload: json!({
                "kind": "workspace",
                "query": query.query.clone(),
                "received": received,
                "total": total,
                "shown": shown,
                "offset": offset,
                "has_more": next_offset < total,
                "next_offset": next_offset,
                "revision": revision,
                "symbols": symbols,
            }),
        }
        }).await
    }

    async fn diagnostics(&self, query: &CodeIntelDiagnosticsQuery) -> CodeIntelOutcome {
        let hint = query
            .server
            .as_deref()
            .or_else(|| query.path.as_deref().and_then(Self::profile_for_path))
            .unwrap_or("lsp");
        let canonical_ws = match crate::path_policy::canonical_root(&query.workspace) {
            Some(ws) => ws,
            None => return CodeIntelOutcome::unavailable(hint, "workspace is unavailable"),
        };
        let selected = match self.select_server(
            &canonical_ws,
            query.path.as_deref(),
            query.server.as_deref(),
        ) {
            Ok(server) => server,
            Err(outcome) => return outcome,
        };
        self.timed_query(&selected, async {
            let started = Instant::now();
            let max_results = query.max_results.clamp(1, MAX_CODE_INTEL_RESULTS);
            let resolved =
                match self.resolve_selected(&canonical_ws, query.path.as_deref(), &selected) {
                    Ok(resolved) => resolved,
                    Err(outcome) => return outcome,
                };
            let allowed_workspace = resolved.workspace.clone();
            let instance = match self.acquire(resolved, query.cancellation.as_ref()).await {
                Ok(instance) => instance,
                Err(outcome) => return outcome,
            };
            if query
                .cancellation
                .as_ref()
                .is_some_and(slim_core::runtime::CancellationToken::is_cancelled)
            {
                return Self::degraded(&instance.spec().id, "diagnostics query cancelled", started);
            }
            let metrics = instance.metrics().await;
            let encoding = metrics.encoding;
            let mut documents =
                OperationDocuments::new(&allowed_workspace, instance.workspace_revision());
            let (state, completeness) = Self::indexing_state(&metrics);

            if let Some(path) = &query.path {
                let Some(document) = Self::ensure_document(&instance, &mut documents, path).await
                else {
                    return CodeIntelOutcome::unavailable(
                        &instance.spec().id,
                        FILE_NOT_SERVED,
                    );
                };
                if query
                    .cancellation
                    .as_ref()
                    .is_some_and(slim_core::runtime::CancellationToken::is_cancelled)
                {
                    return self
                        .degraded_document(
                            &instance,
                            &document,
                            "diagnostics query cancelled",
                            started,
                        )
                        .await;
                }
                if crate::instance::file_uri(&document.path).is_none() {
                    return self
                        .degraded_document(
                            &instance,
                            &document,
                            URI_CONVERSION_FAILED,
                            started,
                        )
                        .await;
                }
                let already_fresh = !document.modified_or_opened
                    && instance.has_fresh_settled_diagnostics(&document.path).await;
                if !already_fresh {
                    if instance.supports_pull_diagnostics().await {
                        let pull_deadline = tokio::time::Instant::now()
                            + EXPLICIT_PULL_DIAGNOSTICS_TIMEOUT.min(self.config.request_timeout);
                        let pulled = instance
                            .pull_diagnostics(
                                &document.path,
                                pull_deadline,
                                query.cancellation.as_ref(),
                            )
                            .await;
                        if pulled.is_none() {
                            let push_deadline = tokio::time::Instant::now()
                                + EXPLICIT_PUSH_DIAGNOSTICS_TIMEOUT;
                            instance
                                .wait_for_diagnostics(
                                    &document.path,
                                    push_deadline,
                                    query.cancellation.as_ref(),
                                )
                                .await;
                        }
                    } else {
                        let push_deadline =
                            tokio::time::Instant::now() + EXPLICIT_PUSH_DIAGNOSTICS_TIMEOUT;
                        instance
                            .wait_for_diagnostics(
                                &document.path,
                                push_deadline,
                                query.cancellation.as_ref(),
                            )
                            .await;
                    }
                }
                if query
                    .cancellation
                    .as_ref()
                    .is_some_and(slim_core::runtime::CancellationToken::is_cancelled)
                {
                    return self
                        .degraded_document(
                            &instance,
                            &document,
                            "diagnostics query cancelled",
                            started,
                        )
                        .await;
                }
                if instance.is_closed() {
                    return self
                        .degraded_document(
                            &instance,
                            &document,
                            "server closed during diagnostics wait",
                            started,
                        )
                        .await;
                }
                let diagnostics = instance
                    .diagnostics_snapshot_canonical(&document.path, query.include_info)
                    .await;
                let diagnostic_version = diagnostics.as_ref().and_then(|stored| stored.version);
                let received = diagnostics.is_some();
                let publication_stale = diagnostics.as_ref().is_some_and(|stored| stored.stale);
                let total = diagnostics.as_ref().map(|stored| stored.total);
                let storage_truncated = diagnostics.as_ref().is_some_and(|stored| stored.truncated);
                let mut rows = Vec::new();
                if let Some(diagnostics) = diagnostics {
                    for item in diagnostics.items.into_iter().take(max_results) {
                        rows.push(Self::diagnostic_row(encoding, &document.content, item));
                    }
                }
                let stale = self.document_is_stale(&instance, &document).await
                    || publication_stale
                    || diagnostic_version.is_some_and(|version| version != document.version);
                let has_more = total.is_some_and(|total| total > rows.len());
                // A versionless publication can be useful, but cannot certify
                // which document version the server actually validated.
                let completeness = if !received || stale || diagnostic_version.is_none() {
                    CodeIntelCompleteness::Unknown
                } else if has_more || storage_truncated {
                    CodeIntelCompleteness::Partial
                } else {
                    completeness
                };
                let file = documents.relative_path(&document.path).unwrap_or_default();
                return CodeIntelOutcome {
                    meta: Self::base_meta(
                        &instance.spec().id,
                        state,
                        completeness,
                        Some(document.version),
                        stale,
                        started,
                    ),
                    payload: json!({
                        "shown": rows.len(),
                        "total": total,
                        "has_more": has_more,
                        "storage_truncated": storage_truncated,
                        "files": [{
                            "file": file,
                            "count": rows.len(),
                            "document_version": document.version,
                            "diagnostic_version": diagnostic_version,
                            "received": received,
                            "stale": stale,
                            "diagnostics": rows,
                        }]
                    }),
                };
            }

            let (mut published_total, mut storage_truncated, publication_revision) =
                instance.diagnostic_totals(query.include_info).await;
            let mut total = 0_usize;
            let mut any_stale = false;
            let mut files = Vec::new();
            for uri in instance.diagnostic_uris().await {
                if total >= max_results {
                    break;
                }
                if query
                    .cancellation
                    .as_ref()
                    .is_some_and(slim_core::runtime::CancellationToken::is_cancelled)
                {
                    return Self::degraded(
                        &instance.spec().id,
                        "diagnostics query cancelled",
                        started,
                    );
                }
                let Some(path) = documents.resolve_url(&uri) else {
                    continue;
                };
                let Some(file) = documents.relative_path(&path) else {
                    continue;
                };
                let Some(diagnostics) = instance
                    .diagnostics_snapshot_canonical(&path, query.include_info)
                    .await
                else {
                    continue;
                };
                let document = instance.document_content_snapshot_canonical(&path).await;
                let document_version = document.as_ref().map(|(version, _)| *version);
                let stamp_stale = document
                    .as_ref()
                    .is_none_or(|(_, content)| !content.stamp_matches_path(&path));
                let stale = diagnostics.stale
                    || diagnostics
                        .version
                        .zip(document_version)
                        .is_some_and(|(published, version)| published != version)
                    || stamp_stale;
                let content = match document.as_ref() {
                    Some((_, content)) if !stamp_stale => Arc::clone(content),
                    _ => match documents.load(&path) {
                        Some((_path, content)) => content,
                        None => match document.as_ref() {
                            Some((_, content)) => Arc::clone(content),
                            None => continue,
                        },
                    },
                };
                any_stale |= stale;
                let mut rows = Vec::new();
                for item in diagnostics.items {
                    if total >= max_results {
                        break;
                    }
                    rows.push(Self::diagnostic_row(encoding, &content, item));
                    total = total.saturating_add(1);
                }
                if !rows.is_empty() {
                    files.push(json!({
                        "file": file,
                        "count": rows.len(),
                        "document_version": document_version,
                        "diagnostic_version": diagnostics.version,
                        "stale": stale,
                        "diagnostics": rows,
                    }));
                }
            }
            any_stale |= instance.workspace_revision() != documents.workspace_revision;
            let (_, latest_truncated, latest_revision) =
                instance.diagnostic_totals(query.include_info).await;
            if latest_revision != publication_revision {
                // Do not combine counts from one publication with rows from another.
                published_total = None;
            }
            storage_truncated |= latest_truncated;
            CodeIntelOutcome {
                // Push diagnostics cover only publications received so far. Even
                // an idle server does not certify coverage of every workspace file.
                meta: Self::base_meta(
                    &instance.spec().id,
                    state,
                    CodeIntelCompleteness::Unknown,
                    None,
                    any_stale,
                    started,
                ),
                payload: json!({
                    "scope": "published",
                    "shown": total,
                    "total": published_total,
                    "has_more": published_total.map(|available| available > total),
                    "storage_truncated": storage_truncated,
                    "files": files,
                }),
            }
        })
        .await
    }

    async fn diagnostics_after_edits(
        &self,
        workspace: &Path,
        paths: &[PathBuf],
        budget: Duration,
        cancellation: Option<slim_core::runtime::CancellationToken>,
    ) -> Option<slim_core::codeintel::EditDiagnosticsReport> {
        use slim_core::codeintel::{EditDiagnosticsReport, EditFileDiagnostics, EditVerification};
        if cancellation
            .as_ref()
            .is_some_and(slim_core::runtime::CancellationToken::is_cancelled)
        {
            return None;
        }
        let deadline = tokio::time::Instant::now()
            .checked_add(budget)
            .unwrap_or_else(|| {
                tokio::time::Instant::now() + std::time::Duration::from_secs(86_400 * 365)
            });
        let workspace_buf = workspace.to_path_buf();
        let raw_paths = paths.to_vec();
        let (root, resolved_inputs) = tokio::task::spawn_blocking(move || {
            let root = crate::path_policy::canonical_root(&workspace_buf)
                .unwrap_or(workspace_buf);
            let resolved = raw_paths
                .into_iter()
                .map(|input| {
                    let path =
                        crate::path_policy::existing_workspace_path_canonical_root(&root, &input);
                    (input, path)
                })
                .collect::<Vec<_>>();
            (root, resolved)
        })
        .await
        .ok()?;
        let mut seen = std::collections::HashSet::new();
        let mut inputs = Vec::new();
        for (input, path) in resolved_inputs {
            let identity = path.clone().unwrap_or_else(|| {
                if input.is_absolute() {
                    input.clone()
                } else {
                    root.join(&input)
                }
            });
            if !seen.insert(identity.clone()) {
                continue;
            }
            let profile = Self::profile_for_path(&identity);
            let relative = identity
                .strip_prefix(&root)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| input.to_string_lossy().into_owned());
            inputs.push((
                path,
                profile,
                EditFileDiagnostics {
                    path: relative,
                    server: profile.map(str::to_owned),
                    verification: if profile.is_none() {
                        EditVerification::Unsupported
                    } else {
                        EditVerification::ServerUnavailable
                    },
                    errors: Vec::new(),
                },
            ));
        }
        // Group files by `(server_id, server_root)` so multi-root monorepos
        // (e.g. `services/a/Cargo.toml` + `services/b/Cargo.toml` with no root
        // `Cargo.toml`) check every edited file against its own server instead
        // of only the first file's root.
        let mut groups: Vec<(ResolvedServer, Vec<(usize, PathBuf)>)> = Vec::new();
        let mut group_indices: HashMap<(String, PathBuf), usize> = HashMap::new();
        let mut resolved_per_input: Vec<Option<usize>> = vec![None; inputs.len()];
        for (index, (path, profile, _)) in inputs.iter().enumerate() {
            let (Some(path), Some(profile)) = (path.as_deref(), *profile) else {
                continue;
            };
            let Ok(resolved) = self.resolve(&root, Some(path), Some(profile)) else {
                continue;
            };
            let key = (resolved.spec.id.clone(), resolved.root.clone());
            let group_idx = if let Some(&idx) = group_indices.get(&key) {
                idx
            } else {
                let idx = groups.len();
                group_indices.insert(key, idx);
                groups.push((resolved, Vec::new()));
                idx
            };
            resolved_per_input[index] = Some(group_idx);
        }
        let mut leases: Vec<Option<Lease>> = Vec::with_capacity(groups.len());
        for (resolved, _) in &groups {
            if cancellation
                .as_ref()
                .is_some_and(slim_core::runtime::CancellationToken::is_cancelled)
            {
                return None;
            }
            leases.push(
                self.warm_for_batch(Some(resolved), deadline, cancellation.as_ref())
                    .await,
            );
        }
        let mut attempted = 0;
        for (index, (path, profile, report)) in inputs.iter_mut().enumerate() {
            let Some(path) = path else {
                report.verification = EditVerification::FileUnavailable;
                continue;
            };
            if profile.is_none() {
                continue;
            }
            let Some(group_idx) = resolved_per_input[index] else {
                continue;
            };
            if leases[group_idx].is_none() {
                continue;
            }
            if attempted >= MAX_POST_EDIT_FILES {
                report.verification = EditVerification::LimitExceeded;
                continue;
            }
            attempted += 1;
            report.verification = EditVerification::Unverified;
            groups[group_idx].1.push((index, path.clone()));
        }
        let mut group_tasks = tokio::task::JoinSet::new();
        let max_open = self.config.max_open_documents;
        for (lease, (_, group_paths)) in leases.into_iter().zip(groups) {
            let Some(lease) = lease else {
                continue;
            };
            if group_paths.is_empty() {
                continue;
            }
            let allowed_workspace = root.clone();
            let cancellation = cancellation.clone();
            group_tasks.spawn(async move {
                Self::check_edit_group(
                    max_open,
                    &lease,
                    &allowed_workspace,
                    &group_paths,
                    deadline,
                    cancellation.as_ref(),
                )
                .await
            });
        }
        let mut group_results = Vec::new();
        loop {
            let joined = if let Some(cancel) = cancellation.as_ref() {
                if cancel.is_cancelled() {
                    group_tasks.abort_all();
                    return None;
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        group_tasks.abort_all();
                        return None;
                    }
                    joined = group_tasks.join_next() => joined,
                }
            } else {
                group_tasks.join_next().await
            };
            let Some(joined) = joined else {
                break;
            };
            if let Ok(rows) = joined {
                group_results.extend(rows);
            }
        }
        if cancellation
            .as_ref()
            .is_some_and(slim_core::runtime::CancellationToken::is_cancelled)
        {
            return None;
        }
        for (index, verification, errors) in group_results {
            inputs[index].2.verification = verification;
            inputs[index].2.errors = errors;
        }
        let files: Vec<_> = inputs.into_iter().map(|(_, _, report)| report).collect();
        let mut profiles = files.iter().filter_map(|file| file.server.as_deref());
        let first = profiles.next();
        let server = match first {
            Some(first) if profiles.all(|profile| profile == first) => first.to_owned(),
            _ => "lsp".into(),
        };
        (!files.is_empty()).then_some(EditDiagnosticsReport { server, files })
    }

    async fn notify_file_changed(&self, workspace: &Path, path: &Path, text: Option<String>) {
        self.notify_update(workspace, path, text, None).await;
    }

    async fn notify_file_updated(
        &self,
        workspace: &Path,
        path: &Path,
        update: slim_core::codeintel::CodeIntelFileUpdate,
    ) {
        self.notify_update(workspace, path, Some(update.text), update.patch.as_ref())
            .await;
    }
}

impl LspCodeIntelligence {
    async fn warm_for_batch(
        &self,
        resolved: Option<&ResolvedServer>,
        deadline: tokio::time::Instant,
        cancellation: Option<&slim_core::runtime::CancellationToken>,
    ) -> Option<Lease> {
        let resolved = resolved?;
        if let Some(cancel) = cancellation {
            if cancel.is_cancelled() {
                return None;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                res = tokio::time::timeout_at(deadline, self.acquire_warm(resolved)) => {
                    res.ok().flatten()
                }
            }
        } else {
            tokio::time::timeout_at(deadline, self.acquire_warm(resolved))
                .await
                .ok()
                .flatten()
        }
    }

    async fn check_edit_group(
        max_open_documents: usize,
        lease: &Lease,
        allowed_workspace: &Path,
        paths: &[(usize, PathBuf)],
        deadline: tokio::time::Instant,
        cancellation: Option<&slim_core::runtime::CancellationToken>,
    ) -> Vec<(
        usize,
        slim_core::codeintel::EditVerification,
        Vec<slim_core::codeintel::EditDiagnostic>,
    )> {
        use slim_core::codeintel::{EditDiagnostic, EditVerification};
        if paths.is_empty()
            || cancellation.is_some_and(slim_core::runtime::CancellationToken::is_cancelled)
        {
            return Vec::new();
        }
        let instance = lease.instance();
        // Each profile runs refresh and document checks independently. A slow
        // refresh must not consume the other profile's chance to certify files.
        let refresh = if let Some(cancel) = cancellation {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Vec::new(),
                res = tokio::time::timeout_at(deadline, instance.refresh_workspace()) => res,
            }
        } else {
            tokio::time::timeout_at(deadline, instance.refresh_workspace()).await
        };
        match refresh {
            Ok(Ok(_)) => {}
            _ => {
                return paths
                    .iter()
                    .map(|(index, _)| (*index, EditVerification::RefreshFailed, Vec::new()))
                    .collect()
            }
        }
        if instance.is_closed() {
            return paths
                .iter()
                .map(|(index, _)| (*index, EditVerification::ServerUnavailable, Vec::new()))
                .collect();
        }
        let revision = instance.workspace_revision();
        let mut checks = tokio::task::JoinSet::new();
        let mut pending = paths.iter();
        let concurrency = max_open_documents.clamp(1, MAX_POST_EDIT_FILES);
        let mut results = Vec::new();
        loop {
            while checks.len() < concurrency && tokio::time::Instant::now() < deadline {
                if cancellation.is_some_and(slim_core::runtime::CancellationToken::is_cancelled) {
                    checks.abort_all();
                    return Vec::new();
                }
                let Some((index, path)) = pending.next() else {
                    break;
                };
                let index = *index;
                let path = path.clone();
                let allowed_workspace = allowed_workspace.to_path_buf();
                let instance = Arc::clone(instance);
                let cancellation = cancellation.cloned();
                // At most twelve jobs, owned and drained by this operation. Silent
                // documents cannot delay synchronization or checks of ready ones.
                checks.spawn(async move {
                    let mut documents = OperationDocuments::new(&allowed_workspace, revision);
                    let ensured = if let Some(cancel) = cancellation.as_ref() {
                        if cancel.is_cancelled() {
                            return (index, EditVerification::Unverified, Vec::new());
                        }
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return (index, EditVerification::Unverified, Vec::new()),
                            res = tokio::time::timeout_at(
                                deadline,
                                Self::ensure_document(&instance, &mut documents, &path),
                            ) => res,
                        }
                    } else {
                        tokio::time::timeout_at(
                            deadline,
                            Self::ensure_document(&instance, &mut documents, &path),
                        )
                        .await
                    };
                    let verification = match ensured {
                        Ok(Some(_)) => None,
                        Ok(None) => Some(EditVerification::FileUnavailable),
                        Err(_) => Some(EditVerification::Unverified),
                    };
                    if let Some(verification) = verification {
                        return (index, verification, Vec::new());
                    }
                    let Some(outcome) = instance
                        .edit_diagnostics(&path, deadline, cancellation.as_ref())
                        .await
                        .filter(|outcome| outcome.fresh)
                    else {
                        return (index, EditVerification::Unverified, Vec::new());
                    };
                    let errors = outcome
                        .errors
                        .into_iter()
                        .map(|item| {
                            let (line, column) = Self::human_position(
                                outcome.encoding,
                                &outcome.content,
                                item.range.start.line,
                                item.range.start.character,
                            );
                            EditDiagnostic {
                                line,
                                column,
                                code: item.code.as_ref().map(diagnostic_code_string),
                                message: item.message,
                            }
                        })
                        .collect();
                    (
                        index,
                        if outcome.baseline_known {
                            EditVerification::Verified
                        } else {
                            EditVerification::VerifiedWithoutBaseline
                        },
                        errors,
                    )
                });
            }
            let next_result = if let Some(cancel) = cancellation {
                if cancel.is_cancelled() {
                    checks.abort_all();
                    return Vec::new();
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        checks.abort_all();
                        return Vec::new();
                    }
                    result = checks.join_next() => result,
                }
            } else {
                checks.join_next().await
            };
            let Some(result) = next_result else {
                break;
            };
            if let Ok(result) = result {
                results.push(result);
            }
        }
        results
    }

    async fn notify_update(
        &self,
        workspace: &Path,
        path: &Path,
        text: Option<String>,
        patch: Option<&slim_core::codeintel::CodeIntelPatch>,
    ) {
        let Ok(resolved) = self.resolve(workspace, Some(path), None) else {
            return;
        };
        let canonical_workspace = resolved.workspace.clone();
        let raw_path = path.to_path_buf();
        let Ok(Some(path)) = tokio::task::spawn_blocking(move || {
            crate::path_policy::existing_workspace_path_canonical_root(
                &canonical_workspace,
                &raw_path,
            )
        })
        .await
        else {
            return;
        };
        let Some(instance) = self.acquire_warm(&resolved).await else {
            self.pool.bump_generation();
            return;
        };
        instance.instance().bump_workspace_revision();
        if !instance.instance().document_is_open(&path).await {
            instance.instance().notify_watched_file_changed(&path).await;
            return;
        }
        let read_path = path.clone();
        let Ok(Some(content)) = tokio::task::spawn_blocking(move || {
            if let Some(text) = text {
                Some(crate::document::DocumentContent::from_text_verified(
                    &read_path, text,
                ))
            } else {
                crate::document::DocumentContent::read_capped(&read_path, MAX_CONTEXT_READ_BYTES)
            }
        })
        .await
        else {
            return;
        };
        instance
            .instance()
            .notify_file_updated_content(&path, content, patch)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typescript_defaults_use_a_semantic_server_and_explicit_options_replace_them() {
        let manager = LspCodeIntelligence::from_config(LspManagerConfig::default());
        assert_eq!(
            manager.settings(TYPESCRIPT_LANGUAGE_SERVER),
            (
                json!({"hostInfo":"slim","tsserver":{"useSyntaxServer":"never"}}),
                json!({}),
            )
        );
        assert_eq!(
            manager.settings(RUST_ANALYZER),
            (
                json!({"checkOnSave":false}),
                json!({"rust-analyzer":{"checkOnSave":false}}),
            )
        );
        for options in [
            json!({}),
            json!({"hostInfo":"custom"}),
            json!({"tsserver":{"useSyntaxServer":"auto"}}),
        ] {
            let mut config = LspManagerConfig::default();
            config
                .servers
                .get_mut(TYPESCRIPT_LANGUAGE_SERVER)
                .unwrap()
                .initialization_options = Some(options.clone());
            let manager = LspCodeIntelligence::from_config(config);
            assert_eq!(
                manager.settings(TYPESCRIPT_LANGUAGE_SERVER),
                (options, json!({}))
            );
        }
    }

    #[test]
    fn truncation_preserves_boundaries_and_unicode() {
        for (text, limit, expected) in [
            ("", 0, ""),
            ("a", 0, "..."),
            ("ab", 3, "ab"),
            ("ab", 2, "ab"),
            ("abc", 2, "ab..."),
            ("é🚀中", 2, "é🚀..."),
            ("é🚀中", 3, "é🚀中"),
            ("e\u{301}x", 2, "e\u{301}..."),
        ] {
            assert_eq!(truncate_text(text, limit), expected);
        }
    }

    #[test]
    fn human_columns_follow_chars_through_utf16() {
        let content = crate::document::DocumentContent::from_text("a\u{1F680}b\n".to_owned(), None);
        let encoding = PositionEncoding::Utf16;
        assert_eq!(
            LspCodeIntelligence::human_to_lsp(encoding, &content, 1, 2),
            Some((0, 1))
        );
        assert_eq!(
            LspCodeIntelligence::human_to_lsp(encoding, &content, 1, 3),
            Some((0, 3))
        );
        assert_eq!(
            LspCodeIntelligence::human_to_lsp(encoding, &content, 1, 5),
            None
        );
        assert_eq!(
            LspCodeIntelligence::human_position(encoding, &content, 0, 3),
            (1, 3)
        );
        // Out-of-range LSP characters clamp to the end of the line.
        assert_eq!(
            LspCodeIntelligence::human_position(encoding, &content, 0, 99),
            (1, 4)
        );
    }

    #[test]
    fn human_coordinates_are_one_based_and_bounded_to_line_end() {
        let content = crate::document::DocumentContent::from_text(
            "first\nsecond line\r\nthird".to_owned(),
            None,
        );
        let enc = PositionEncoding::Utf16;
        assert_eq!(
            LspCodeIntelligence::human_to_lsp(enc, &content, 2, 1),
            Some((1, 0))
        );
        assert_eq!(
            LspCodeIntelligence::human_to_lsp(enc, &content, 2, 8),
            Some((1, 7))
        );
        // One past the last char of the 11-char "second line" (CR excluded)
        // addresses the line end; further is not a position.
        assert_eq!(
            LspCodeIntelligence::human_to_lsp(enc, &content, 2, 12),
            Some((1, 11))
        );
        assert_eq!(
            LspCodeIntelligence::human_to_lsp(enc, &content, 2, 13),
            None
        );
        // 0-based inputs and lines beyond the file are rejected.
        assert_eq!(LspCodeIntelligence::human_to_lsp(enc, &content, 0, 1), None);
        assert_eq!(LspCodeIntelligence::human_to_lsp(enc, &content, 2, 0), None);
        assert_eq!(LspCodeIntelligence::human_to_lsp(enc, &content, 4, 1), None);
        assert_eq!(
            LspCodeIntelligence::human_position(enc, &content, 1, 7),
            (2, 8)
        );
    }

    #[test]
    fn human_columns_count_chars_in_utf8_encoding() {
        // UTF-8: "\u{e9}x" is 2 + 1 bytes; scalars \u{e9}, x.
        let content = crate::document::DocumentContent::from_text("\u{e9}x".to_owned(), None);
        let utf8 = PositionEncoding::Utf8;
        assert_eq!(
            LspCodeIntelligence::human_to_lsp(utf8, &content, 1, 2),
            Some((0, 2))
        );
        assert_eq!(
            LspCodeIntelligence::human_position(utf8, &content, 0, 2),
            (1, 2)
        );
    }

    #[test]
    fn operation_uses_one_immutable_snapshot_per_file() {
        let root = std::env::temp_dir().join(format!(
            "slim-lsp-operation-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("create operation cache root");
        let path = root.join("sample.rs");
        std::fs::write(&path, "fn first() {}\n").expect("write first content");

        let mut documents = OperationDocuments::new(&root, 0);
        let (_, first) = documents.load(&path).expect("first snapshot");
        std::fs::write(&path, "fn second() {}\n").expect("write changed content");
        let (_, second) = documents.load(&path).expect("cached snapshot");

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(second.text(), "fn first() {}\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn negative_discovery_and_resolved_server_caches_respect_fs_epoch() {
        let dir = std::env::temp_dir().join(format!(
            "slim-lsp-neg-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let canonical = std::fs::canonicalize(&dir).unwrap();
        let daemon = slim_core::project_index::for_workspace(&canonical).unwrap();
        let fake_bin = std::env::current_exe().unwrap();
        let mut config = LspManagerConfig::default();
        config.servers.insert(
            RUST_ANALYZER.into(),
            ServerOptions {
                path: Some(fake_bin),
                ..Default::default()
            },
        );
        let manager = LspCodeIntelligence::from_config(config);

        // No Cargo.toml yet -> negative discovery entry must be cached.
        let first = manager.discover(&canonical, RUST_ANALYZER);
        assert!(first.root.is_none());
        let first_cached_at = {
            let cache = manager.discovery_cache.lock().unwrap();
            assert_eq!(cache.len(), 1, "negative discovery must be stored in cache");
            let entry = cache.values().next().unwrap();
            assert!(entry.is_negative);
            entry.cached_at
        };

        // Repeat query hits the same cached negative entry.
        let second = manager.discover(&canonical, RUST_ANALYZER);
        assert!(second.root.is_none());
        {
            let cache = manager.discovery_cache.lock().unwrap();
            let entry = cache.values().next().unwrap();
            assert_eq!(entry.cached_at, first_cached_at);
        }

        // Create Cargo.toml and bump fs_epoch -> negative cache invalidates immediately.
        let manifest = canonical.join("Cargo.toml");
        std::fs::write(
            &manifest,
            "[package]\nname=\"demo\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
        )
        .unwrap();
        daemon.notify_local_write(&manifest, None);
        let found = manager.discover(&canonical, RUST_ANALYZER);
        assert_eq!(found.root.as_deref(), Some(canonical.as_path()));

        // Positive `resolve_selected` populates `resolved_server_cache` when watcher is active.
        let src = canonical.join("lib.rs");
        std::fs::write(&src, "fn demo() {}\n").unwrap();
        daemon.notify_local_write(&src, None);
        let resolved_one = manager
            .resolve_selected(&canonical, Some(&src), RUST_ANALYZER)
            .expect("resolved");
        let resolved_two = manager
            .resolve_selected(&canonical, Some(&src), RUST_ANALYZER)
            .expect("cached resolved");
        assert_eq!(resolved_one.root, resolved_two.root);
        if daemon.watcher_active() {
            assert!(
                !manager.resolved_server_cache.lock().unwrap().is_empty(),
                "resolved_server_cache must cache (canonical_ws, path_hint_dir) -> ResolvedServer"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn explicit_diagnostics_uses_extended_pull_timeout_and_zero_ms_settled_fast_path() {
        use std::sync::atomic::AtomicUsize;

        struct SlowPullFactory {
            pulls: Arc<AtomicUsize>,
        }

        impl crate::pool::ProcessFactory for SlowPullFactory {
            fn spawn(
                &self,
                _spec: &ServerSpec,
                _root: &Path,
            ) -> Result<crate::pool::SpawnedServer, String> {
                let (client, server) = tokio::io::duplex(64 * 1024);
                let pulls = Arc::clone(&self.pulls);
                tokio::spawn(async move {
                    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
                    let (read_half, mut write_half) = tokio::io::split(server);
                    let mut reader = BufReader::new(read_half);
                    loop {
                        let mut content_len = None;
                        let mut line = String::new();
                        loop {
                            line.clear();
                            let n = reader.read_line(&mut line).await.unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                break;
                            }
                            if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
                                content_len = rest.trim().parse::<usize>().ok();
                            }
                        }
                        let Some(len) = content_len else {
                            continue;
                        };
                        let mut body = vec![0u8; len];
                        if reader.read_exact(&mut body).await.is_err() {
                            return;
                        }
                        let msg: Value = match serde_json::from_slice(&body) {
                            Ok(val) => val,
                            Err(_) => return,
                        };
                        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                        if let Some(id) = msg.get("id") {
                            let result = match method {
                                "initialize" => json!({
                                    "capabilities": {
                                        "textDocumentSync": 1,
                                        "diagnosticProvider": {
                                            "interFileDependencies": false,
                                            "workspaceDiagnostics": false
                                        }
                                    }
                                }),
                                "textDocument/diagnostic" => {
                                    pulls.fetch_add(1, Ordering::AcqRel);
                                    // Exceeds the old 400 ms timeout; succeeds under
                                    // EXPLICIT_PULL_DIAGNOSTICS_TIMEOUT (4 s).
                                    tokio::time::sleep(Duration::from_millis(500)).await;
                                    json!({
                                        "kind": "full",
                                        "resultId": "r1",
                                        "items": [{
                                            "range": {
                                                "start": { "line": 0, "character": 0 },
                                                "end": { "line": 0, "character": 2 }
                                            },
                                            "severity": 1,
                                            "message": "slow pull error"
                                        }]
                                    })
                                }
                                _ => Value::Null,
                            };
                            let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                            let bytes = serde_json::to_vec(&reply).unwrap();
                            let header = format!("Content-Length: {}\r\n\r\n", bytes.len());
                            if write_half.write_all(header.as_bytes()).await.is_err()
                                || write_half.write_all(&bytes).await.is_err()
                                || write_half.flush().await.is_err()
                            {
                                return;
                            }
                        } else if method == "exit" {
                            return;
                        }
                    }
                });
                Ok(crate::pool::SpawnedServer::new(
                    Box::new(client),
                    Arc::new(tokio::sync::Mutex::new(String::new())),
                    None,
                ))
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "slim-lsp-pull-timeout-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname=\"demo\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
        )
        .unwrap();
        let src = dir.join("src/lib.rs");
        std::fs::write(&src, "fn slow() {}\n").unwrap();

        let pulls = Arc::new(AtomicUsize::new(0));
        let pool = LspProcessPool::new(PoolConfig {
            idle_shutdown: None,
            factory: Arc::new(SlowPullFactory {
                pulls: Arc::clone(&pulls),
            }),
            ..PoolConfig::default()
        });
        let mut config = LspManagerConfig::default();
        config.servers.insert(
            RUST_ANALYZER.into(),
            ServerOptions {
                path: Some(std::env::current_exe().unwrap()),
                ..Default::default()
            },
        );
        let manager = LspCodeIntelligence::new(pool, config);
        let query = CodeIntelDiagnosticsQuery {
            workspace: dir.clone(),
            path: Some(src.clone()),
            max_results: 20,
            ..Default::default()
        };

        let first = manager.diagnostics(&query).await;
        assert_eq!(first.payload["files"][0]["received"], true, "{first:?}");
        assert_eq!(first.payload["files"][0]["count"], 1, "{first:?}");
        assert_eq!(pulls.load(Ordering::Acquire), 1);

        // Wait past settle window, then re-query unmodified file -> 0 ms fast path, no second pull.
        tokio::time::sleep(crate::instance::EDIT_DIAGNOSTICS_SETTLE + Duration::from_millis(15))
            .await;
        let fast_start = Instant::now();
        let second = manager.diagnostics(&query).await;
        assert!(
            fast_start.elapsed() < Duration::from_millis(50),
            "settled unmodified diagnostics must return immediately, took {:?}",
            fast_start.elapsed()
        );
        assert_eq!(second.payload["files"][0]["count"], 1);
        assert_eq!(
            pulls.load(Ordering::Acquire),
            1,
            "settled unmodified diagnostics must not re-pull"
        );

        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn diagnostics_after_edits_handles_huge_budget_and_cancellation() {
        let dir = std::env::temp_dir().join(format!(
            "slim-lsp-after-edits-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let src = dir.join("src/lib.rs");
        std::fs::write(&src, "fn ok() {}\n").unwrap();

        let pool = LspProcessPool::new(PoolConfig {
            idle_shutdown: None,
            ..PoolConfig::default()
        });
        let manager = LspCodeIntelligence::new(pool, LspManagerConfig::default());

        // Huge budget must saturate cleanly without panicking in Instant addition.
        let cancel = slim_core::runtime::CancellationToken::new();
        cancel.cancel();
        let cancelled = CodeIntelligence::diagnostics_after_edits(
            manager.as_ref(),
            &dir,
            std::slice::from_ref(&src),
            Duration::MAX,
            Some(cancel),
        )
        .await;
        assert!(cancelled.is_none());

        // Unsupported file or non-cancelled Duration::MAX also never panics.
        let unknown = dir.join("notes.txt");
        std::fs::write(&unknown, "plain").unwrap();
        let report = CodeIntelligence::diagnostics_after_edits(
            manager.as_ref(),
            &dir,
            &[unknown],
            Duration::MAX,
            None,
        )
        .await
        .expect("report for unsupported file");
        assert_eq!(report.files.len(), 1);
        assert_eq!(
            report.files[0].verification,
            slim_core::codeintel::EditVerification::Unsupported
        );

        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn references_pagination_has_more_false_at_end_even_when_scan_truncated() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        struct TruncatedRefsFactory;

        impl crate::pool::ProcessFactory for TruncatedRefsFactory {
            fn spawn(
                &self,
                _spec: &ServerSpec,
                _root: &Path,
            ) -> Result<crate::pool::SpawnedServer, String> {
                let (client, server) = tokio::io::duplex(2 * 1024 * 1024);
                tokio::spawn(async move {
                    let (reader_half, mut write_half) = tokio::io::split(server);
                    let mut reader = BufReader::new(reader_half);
                    loop {
                        let mut content_len = None;
                        let mut line = String::new();
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                break;
                            }
                            if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
                                content_len = rest.trim().parse::<usize>().ok();
                            }
                        }
                        let Some(len) = content_len else { continue };
                        let mut body = vec![0u8; len];
                        if reader.read_exact(&mut body).await.is_err() {
                            return;
                        }
                        let msg: Value = serde_json::from_slice(&body).unwrap();
                        let Some(method) = msg.get("method").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        if let Some(id) = msg.get("id").cloned() {
                            let result = match method {
                                "initialize" => json!({ "capabilities": { "referencesProvider": true } }),
                                "textDocument/references" => {
                                    // Unresolvable path -> 0 resolved items, yet scan_truncated = true
                                    // (`MAX_REFERENCE_SCAN + 1` raw entries). `has_more` must still be false
                                    // when `next_offset >= total`!
                                    let fake_uri = "file:///outside_workspace/nonexistent.rs";
                                    let items = vec![
                                        json!({
                                            "uri": fake_uri,
                                            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }
                                        });
                                        MAX_REFERENCE_SCAN + 1
                                    ];
                                    Value::Array(items)
                                }
                                _ => Value::Null,
                            };
                            let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                            let bytes = serde_json::to_vec(&reply).unwrap();
                            let header = format!("Content-Length: {}\r\n\r\n", bytes.len());
                            if write_half.write_all(header.as_bytes()).await.is_err()
                                || write_half.write_all(&bytes).await.is_err()
                                || write_half.flush().await.is_err()
                            {
                                return;
                            }
                        } else if method == "exit" {
                            return;
                        }
                    }
                });
                Ok(crate::pool::SpawnedServer::new(
                    Box::new(client),
                    Arc::new(tokio::sync::Mutex::new(String::new())),
                    None,
                ))
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "slim-lsp-refs-truncated-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname=\"demo\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
        )
        .unwrap();
        let src = dir.join("src/lib.rs");
        std::fs::write(&src, "fn target() {}\n").unwrap();

        let pool = LspProcessPool::new(PoolConfig {
            idle_shutdown: None,
            factory: Arc::new(TruncatedRefsFactory),
            ..PoolConfig::default()
        });
        let mut config = LspManagerConfig::default();
        config.servers.insert(
            RUST_ANALYZER.into(),
            ServerOptions {
                path: Some(std::env::current_exe().unwrap()),
                ..Default::default()
            },
        );
        let manager = LspCodeIntelligence::new(pool, config);
        let outcome = CodeIntelligence::references(
            manager.as_ref(),
            &CodeIntelPositionQuery {
                workspace: dir.clone(),
                path: src,
                line: 1,
                column: 4,
                symbol: Some("target".into()),
                max_results: 20,
                offset: 0,
                revision: None,
                cancellation: None,
            },
        )
        .await;
        assert_eq!(outcome.payload["scan_truncated"], json!(true));
        assert_eq!(outcome.payload["total"], json!(0));
        assert_eq!(outcome.payload["has_more"], json!(false));

        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
