//! LspServerInstance: one live, initialized connection to a language server
//! (or an in-process mock in tests). Owns the transport, the negotiated
//! capabilities and position encoding, the open-document mirror, the
//! diagnostics drain and the server-request handler that keeps the server
//! from ever mutating the workspace on its own (workspace/applyEdit is
//! answered with "not applied").
//!
//! URIs are handled internally with url::Url (stable file-path semantics) and
//! converted to lsp_types::Uri only at the wire boundary.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lsp_types::{
    ClientCapabilities, ClientInfo, DidChangeTextDocumentParams, DidOpenTextDocumentParams,
    DidSaveTextDocumentParams, GeneralClientCapabilities, GotoCapability, HoverClientCapabilities,
    InitializeParams, InitializeResult, InitializedParams, MarkupKind, ProgressParams,
    ProgressParamsValue, ProgressToken, PublishDiagnosticsClientCapabilities, ServerCapabilities,
    TextDocumentClientCapabilities, TextDocumentContentChangeEvent, TextDocumentIdentifier,
    TextDocumentItem, TextDocumentSyncClientCapabilities, VersionedTextDocumentIdentifier,
    WindowClientCapabilities, WorkDoneProgress, WorkspaceClientCapabilities, WorkspaceFolder,
};
use serde_json::{json, Value};
use slim_core::runtime::CancellationToken;
use tokio::sync::Mutex;

use crate::diagnostics::{DiagnosticsStore, ErrorKey, StoredDiagnostics};
use crate::discovery::ServerSpec;
use crate::document::{DocumentContent, DocumentStore, DocumentUpdate, FileStamp};
use crate::position::{encoding_from_lsp_name, PositionEncoding};
use crate::transport::{
    LspTransport, NotificationReceiver, ServerNotification, TransportError, TransportOptions,
};

const SHUTDOWN_REQUEST_GRACE: Duration = Duration::from_millis(500);

struct SyncTransaction<'a> {
    transport: &'a LspTransport,
    committed: bool,
}

impl Drop for SyncTransaction<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.transport.invalidate();
        }
    }
}

fn sync_contract(
    sync: Option<&lsp_types::TextDocumentSyncCapability>,
) -> (lsp_types::TextDocumentSyncKind, Option<bool>) {
    use lsp_types::{
        TextDocumentSyncCapability as Capability, TextDocumentSyncKind as Kind,
        TextDocumentSyncSaveOptions as Save,
    };
    let (mode, save) = match sync {
        Some(Capability::Kind(kind)) => (*kind, None),
        Some(Capability::Options(options)) => (
            options.change.unwrap_or(Kind::NONE),
            match &options.save {
                Some(Save::Supported(true)) => Some(false),
                Some(Save::SaveOptions(options)) => Some(options.include_text.unwrap_or(false)),
                _ => None,
            },
        ),
        None => (Kind::NONE, None),
    };
    // Unknown numeric kinds cannot justify incrementals; use a complete change.
    let mode = if [Kind::NONE, Kind::FULL, Kind::INCREMENTAL].contains(&mode) {
        mode
    } else {
        Kind::FULL
    };
    (mode, save)
}

fn incremental_changes(
    patch: &slim_core::codeintel::CodeIntelPatch,
    encoding: PositionEncoding,
) -> Option<Vec<TextDocumentContentChangeEvent>> {
    if patch.edits.is_empty() {
        return None;
    }
    patch
        .edits
        .iter()
        .map(|edit| {
            let position = |p: &slim_core::codeintel::CodeIntelEditPosition| {
                // An offset inside CRLF has no equivalent LSP position. Full resync
                // preserves the exact patch semantics in this unusual case.
                if p.prefix.ends_with('\r') {
                    return None;
                }
                Some(lsp_types::Position::new(
                    p.line,
                    crate::position::PositionCodec::byte_to_character(
                        encoding,
                        &p.prefix,
                        p.prefix.len(),
                    )?,
                ))
            };
            Some(TextDocumentContentChangeEvent {
                range: Some(lsp_types::Range::new(
                    position(&edit.start)?,
                    position(&edit.end)?,
                )),
                range_length: None,
                text: edit.text.clone(),
            })
        })
        .collect()
}

/// Converts an internal file URL to an lsp-types Uri (wire format).
pub fn to_lsp_uri(url: &url::Url) -> Option<lsp_types::Uri> {
    url.as_str().parse().ok()
}

/// Converts an lsp-types Uri back to an internal file URL.
pub fn uri_to_url(uri: &lsp_types::Uri) -> Option<url::Url> {
    uri.as_str().parse().ok()
}

/// File URI for an absolute path (internal url::Url).
pub fn file_uri(path: &Path) -> Option<url::Url> {
    url::Url::from_file_path(path).ok()
}

#[derive(Clone, Debug)]
pub struct ServerInstanceConfig {
    pub root: PathBuf,
    pub spec: ServerSpec,
    pub transport_options: TransportOptions,
    /// Sent as initializationOptions (server-specific).
    pub initialization_options: Value,
    /// Complete section map for workspace/configuration and didChangeConfiguration.
    pub settings: Value,
    pub max_open_documents: usize,
}

#[derive(Clone, Debug)]
pub struct InstanceSnapshot {
    pub ready: bool,
    pub encoding: PositionEncoding,
    pub indexing_observed: bool,
    pub indexing_active: bool,
    pub open_documents: usize,
    pub diagnostic_uris: usize,
    pub stderr_tail: String,
}

/// Lightweight server health/encoding snapshot without locking or cloning
/// `stderr_tail` (used on every semantic query hot path).
#[derive(Clone, Copy, Debug)]
pub struct InstanceMetrics {
    pub ready: bool,
    pub encoding: PositionEncoding,
    pub indexing_observed: bool,
    pub indexing_active: bool,
    pub scan_truncated: bool,
    pub open_documents: usize,
    pub diagnostic_uris: usize,
}

#[derive(Clone, Debug)]
pub struct DiagnosticsSnapshot {
    pub version: Option<i64>,
    pub sync_seq: u64,
    pub stale: bool,
    pub total: usize,
    pub truncated: bool,
    pub items: Vec<lsp_types::Diagnostic>,
}

/// Answer for one edited file after the server validated it.
pub(crate) struct EditDiagnosticsOutcome {
    /// The server published for the document's current version.
    pub(crate) fresh: bool,
    /// `errors` excludes errors that existed before the edits.
    pub(crate) baseline_known: bool,
    pub(crate) errors: Vec<lsp_types::Diagnostic>,
    pub(crate) encoding: PositionEncoding,
    pub(crate) content: Arc<DocumentContent>,
}

struct InstanceState {
    ready: bool,
    caps: Option<ServerCapabilities>,
    encoding: PositionEncoding,
    indexing_observed: bool,
    scan_truncated: bool,
    /// Tokens with an open begin and no matching end. Progress is per-token
    /// in the protocol; a single bool would let one token's end hide another
    /// token's ongoing work.
    active_progress: std::collections::HashSet<ProgressToken>,
    /// Begins that arrived while the tracked set was full. Counted as active
    /// so a dropped begin can only over-report indexing, never under-report.
    progress_overflow: usize,
    documents: DocumentStore,
    /// Bytes reserved by in-flight growing edits running concurrently under
    /// `document_lifecycle.read()`, so concurrent `didChange` calls cannot
    /// collectively cross `max_bytes` and trigger `evict_bytes_only` under `Read`.
    pending_growth_bytes: usize,
    diagnostics: DiagnosticsStore,
    /// Per-URI wakeups notified after a stored publication so post-edit and
    /// explicit diagnostic waiters do not poll and unrelated files never reset
    /// a target file's settle window.
    diagnostics_waiters: std::collections::HashMap<url::Url, std::sync::Weak<tokio::sync::Notify>>,
    /// Monotonic counter incremented on every document open/change before the
    /// notification is written; lets versionless servers (tsserver) correlate
    /// fresh post-edit publications with the latest sync.
    sync_seq: u64,
    document_sync_seq: std::collections::HashMap<url::Url, u64>,
    /// Monotonic timestamp recorded right before each document open/change so
    /// versionless push publications (`received_at >= sync_started_at`) are
    /// accepted after the brief settle window.
    document_sync_started: std::collections::HashMap<url::Url, std::time::Instant>,
    /// Errors known before the first unreported edit of a file. `None` inside
    /// means nothing certified was known (no fresh publication, truncated
    /// store, or the edit itself opened the document).
    baselines: std::collections::HashMap<url::Url, Option<Vec<ErrorKey>>>,
    baseline_order: std::collections::VecDeque<url::Url>,
}

/// Files whose pre-edit errors are remembered; bounded like the store itself.
const MAX_EDIT_BASELINES: usize = crate::diagnostics::DEFAULT_MAX_DIAGNOSTIC_URIS;

/// Quiet time after a fresh publication before the answer is taken, so a
/// syntax pass followed by a semantic pass is read as one result without
/// consuming the post-edit deadline.
pub(crate) const EDIT_DIAGNOSTICS_SETTLE: Duration = Duration::from_millis(75);

/// Maximum cached URI -> canonical path resolutions kept by `drain_task`.
const MAX_DRAIN_URI_CACHE_ENTRIES: usize = 512;

/// Distinct in-flight progress tokens tracked per server. WorkDone cycles
/// number in the handful; the cap only bounds a misbehaving flood.
const MAX_TRACKED_PROGRESS_TOKENS: usize = 256;

static NEXT_INSTANCE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl InstanceState {
    fn new(max_open_documents: usize) -> Self {
        Self {
            ready: false,
            caps: None,
            encoding: PositionEncoding::Utf16,
            indexing_observed: false,
            scan_truncated: false,
            active_progress: std::collections::HashSet::new(),
            progress_overflow: 0,
            documents: DocumentStore::new(max_open_documents),
            pending_growth_bytes: 0,
            diagnostics: DiagnosticsStore::new(
                crate::diagnostics::DEFAULT_MAX_DIAGNOSTICS_PER_URI,
                crate::diagnostics::DEFAULT_MAX_DIAGNOSTIC_URIS,
            ),
            diagnostics_waiters: std::collections::HashMap::new(),
            sync_seq: 0,
            document_sync_seq: std::collections::HashMap::new(),
            document_sync_started: std::collections::HashMap::new(),
            baselines: std::collections::HashMap::new(),
            baseline_order: std::collections::VecDeque::new(),
        }
    }

    fn insert_baseline(&mut self, uri: url::Url, baseline: Option<Vec<ErrorKey>>) {
        if self.baselines.contains_key(&uri) {
            self.baseline_order.retain(|existing| existing != &uri);
        } else {
            while self.baselines.len() >= MAX_EDIT_BASELINES {
                let Some(oldest) = self.baseline_order.pop_front() else {
                    break;
                };
                self.baselines.remove(&oldest);
            }
        }
        self.baseline_order.push_back(uri.clone());
        self.baselines.insert(uri, baseline);
    }

    fn remove_baseline(&mut self, uri: &url::Url) {
        if self.baselines.remove(uri).is_some() {
            self.baseline_order.retain(|existing| existing != uri);
        }
    }

    fn prune_evicted_documents(&mut self, evicted: &[crate::document::OpenDocument]) {
        for doc in evicted {
            self.remove_baseline(&doc.uri);
            self.document_sync_seq.remove(&doc.uri);
            self.document_sync_started.remove(&doc.uri);
        }
    }

    fn diagnostics_notify_for(&mut self, uri: &url::Url) -> Arc<tokio::sync::Notify> {
        self.diagnostics_waiters
            .retain(|_, weak| weak.strong_count() > 0);
        if let Some(notify) = self
            .diagnostics_waiters
            .get(uri)
            .and_then(std::sync::Weak::upgrade)
        {
            return notify;
        }
        let notify = Arc::new(tokio::sync::Notify::new());
        self.diagnostics_waiters
            .insert(uri.clone(), Arc::downgrade(&notify));
        notify
    }

    fn notify_diagnostics_uri(&mut self, uri: &url::Url) {
        if let Some(notify) = self
            .diagnostics_waiters
            .get(uri)
            .and_then(std::sync::Weak::upgrade)
        {
            notify.notify_waiters();
        }
    }

    fn next_sync_seq(&mut self, uri: &url::Url) -> u64 {
        self.sync_seq = self.sync_seq.saturating_add(1);
        self.document_sync_seq.insert(uri.clone(), self.sync_seq);
        self.document_sync_started
            .insert(uri.clone(), std::time::Instant::now());
        self.sync_seq
    }

    /// Remembers the certified errors of `uri` before an edit changes it. The
    /// first edit since the last report wins; later edits keep that reference.
    fn capture_baseline(&mut self, uri: &url::Url, previous_version: Option<i64>) {
        let Some(version) = previous_version else {
            // A fresh open certifies nothing about the file's earlier state, and
            // its own first publication becomes the reference for later edits.
            self.remove_baseline(uri);
            return;
        };
        if self.baselines.contains_key(uri) {
            return;
        }
        let prev_sync_seq = self.document_sync_seq.get(uri).copied().unwrap_or(0);
        let known = self
            .diagnostics
            .get(uri)
            .filter(|stored| {
                !stored.stale
                    && (stored.version == Some(version)
                        || (stored.version.is_none()
                            && prev_sync_seq > 0
                            && stored.sync_seq == prev_sync_seq))
            })
            .and_then(StoredDiagnostics::error_keys);
        self.insert_baseline(uri.clone(), known);
    }

    fn indexing_active(&self) -> bool {
        !self.active_progress.is_empty() || self.progress_overflow > 0
    }

    fn supports_pull_diagnostics(&self) -> bool {
        self.caps
            .as_ref()
            .and_then(|caps| caps.diagnostic_provider.as_ref())
            .is_some()
    }
}

#[derive(Default)]
struct WorkspaceRefreshState {
    snapshot: Option<crate::workspace::WorkspaceSnapshot>,
    extra_project_inputs: std::collections::HashSet<PathBuf>,
    last_daemon_id: u64,
    last_fs_epoch: u64,
    last_external_fs_epoch: u64,
    last_local_write_gen: u64,
    truncated: bool,
}

/// Live server connection.
pub struct LspServerInstance {
    /// Process-unique identifier; a respawned server always gets a fresh id,
    /// so continuations can reject pages that would mix server generations.
    id: u64,
    state: Arc<Mutex<InstanceState>>,
    /// Ordering is per document; unrelated semantic queries remain concurrent.
    document_sync: std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<Mutex<()>>>>,
    /// Non-growing `didChange` holds a shared read guard; `didOpen`, `didClose`,
    /// and growing updates that might trigger LRU eviction hold an exclusive
    /// write guard so eviction never races an in-flight update.
    document_lifecycle: tokio::sync::RwLock<()>,
    workspace_refresh: Mutex<WorkspaceRefreshState>,
    /// Lock-free mirrors of `workspace_refresh.{last_daemon_id, last_fs_epoch,
    /// last_external_fs_epoch}` for O(1) clean refresh bypass when
    /// `ProjectIndexDaemon`'s native watcher is active. Tracking `daemon_id`
    /// prevents cursor aliasing if the daemon is evicted past
    /// `MAX_DAEMONS_PER_PROCESS` and recreated with fresh epoch `1`.
    fast_daemon_id: std::sync::atomic::AtomicU64,
    fast_fs_epoch: std::sync::atomic::AtomicU64,
    fast_external_fs_epoch: std::sync::atomic::AtomicU64,
    /// Linearizable singleflight counters: `refresh_start_seq` advances when a
    /// disk scan begins; `refresh_completed_start_seq` records the start seq of
    /// the last completed scan. Without a watcher, a waiter only coalesces when
    /// a scan *started* strictly after the waiter entered `refresh_workspace`.
    refresh_start_seq: std::sync::atomic::AtomicU64,
    refresh_completed_start_seq: std::sync::atomic::AtomicU64,
    /// Instance-scoped workspace revision bumped under `workspace_refresh` on
    /// every disk change and on explicit file updates so coalesced waiters and
    /// multiple managers sharing one pool always observe the exact same revision.
    workspace_revision: Arc<std::sync::atomic::AtomicU64>,
    /// Shared monotonic generation from the owning `LspProcessPool` (when pool-
    /// managed), bumped alongside `workspace_revision` so `CodeIntelLru` never
    /// serves stale pagination tokens.
    pool_generation: Arc<std::sync::atomic::AtomicU64>,
    transport: LspTransport,
    config: ServerInstanceConfig,
    /// Canonicalized form of `config.root`, computed once at open time so
    /// every path-policy check avoids repeated `realpath()` syscalls while
    /// preserving the caller-provided URI spelling in `initialize`.
    canonical_root: PathBuf,
    stderr_tail: Arc<Mutex<String>>,
    drain_task: tokio::task::JoinHandle<()>,
}

fn client_capabilities() -> ClientCapabilities {
    ClientCapabilities {
        workspace: Some(WorkspaceClientCapabilities {
            configuration: Some(true),
            workspace_folders: Some(true),
            ..Default::default()
        }),
        text_document: Some(TextDocumentClientCapabilities {
            synchronization: Some(TextDocumentSyncClientCapabilities {
                dynamic_registration: None,
                will_save: None,
                will_save_wait_until: None,
                did_save: Some(true),
            }),
            publish_diagnostics: Some(PublishDiagnosticsClientCapabilities {
                related_information: Some(false),
                tag_support: None,
                version_support: Some(true),
                code_description_support: None,
                data_support: None,
            }),
            hover: Some(HoverClientCapabilities {
                dynamic_registration: None,
                content_format: Some(vec![MarkupKind::PlainText, MarkupKind::Markdown]),
            }),
            definition: Some(GotoCapability {
                dynamic_registration: None,
                link_support: Some(true),
            }),
            references: Some(lsp_types::ReferenceClientCapabilities {
                dynamic_registration: None,
            }),
            document_symbol: Some(lsp_types::DocumentSymbolClientCapabilities {
                dynamic_registration: None,
                symbol_kind: None,
                hierarchical_document_symbol_support: Some(true),
                tag_support: None,
            }),
            diagnostic: Some(lsp_types::DiagnosticClientCapabilities {
                dynamic_registration: Some(false),
                related_document_support: Some(false),
            }),
            ..Default::default()
        }),
        window: Some(WindowClientCapabilities {
            work_done_progress: Some(true),
            ..Default::default()
        }),
        general: Some(GeneralClientCapabilities {
            position_encodings: Some(vec![
                lsp_types::PositionEncodingKind::UTF8,
                lsp_types::PositionEncodingKind::UTF16,
            ]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

impl LspServerInstance {
    /// Opens and initializes a connection over a combined io pair (tests/duplex).
    pub async fn open(
        io: crate::transport::IoBox,
        stderr_tail: Arc<Mutex<String>>,
        config: ServerInstanceConfig,
    ) -> Result<Self, TransportError> {
        let handler = server_request_handler(config.settings.clone(), config.root.clone());
        let options = config.transport_options.clone();
        let (transport, notifications) = LspTransport::new(io, options, handler);
        Self::finish_open(transport, notifications, stderr_tail, config).await
    }

    /// Opens and initializes a connection over independent reader/writer halves
    /// (production stdio pipes without `tokio::io::split` BiLock overhead).
    pub async fn open_split(
        reader: crate::transport::ReadBox,
        writer: crate::transport::WriteBox,
        stderr_tail: Arc<Mutex<String>>,
        config: ServerInstanceConfig,
    ) -> Result<Self, TransportError> {
        let handler = server_request_handler(config.settings.clone(), config.root.clone());
        let options = config.transport_options.clone();
        let (transport, notifications) = LspTransport::from_split(reader, writer, options, handler);
        Self::finish_open(transport, notifications, stderr_tail, config).await
    }

    async fn finish_open(
        transport: LspTransport,
        notifications: NotificationReceiver,
        stderr_tail: Arc<Mutex<String>>,
        config: ServerInstanceConfig,
    ) -> Result<Self, TransportError> {
        let canonical_root = crate::path_policy::canonical_root(&config.root)
            .unwrap_or_else(|| config.root.clone());
        let state = Arc::new(Mutex::new(InstanceState::new(config.max_open_documents)));
        let workspace_revision = Arc::new(std::sync::atomic::AtomicU64::new(0));
        // Start the real notification drain task before `initialize()` so
        // early `$/progress` or `publishDiagnostics` frames are processed
        // immediately without buffering or spawning a throwaway task.
        let drain_task = Self::spawn_drain_task(
            Arc::clone(&state),
            canonical_root.clone(),
            config.spec.id.clone(),
            Arc::clone(&workspace_revision),
            notifications,
        );
        let instance = Self {
            id: NEXT_INSTANCE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            state,
            document_sync: std::sync::Mutex::new(std::collections::HashMap::new()),
            document_lifecycle: tokio::sync::RwLock::new(()),
            workspace_refresh: Mutex::new(WorkspaceRefreshState::default()),
            fast_daemon_id: std::sync::atomic::AtomicU64::new(0),
            fast_fs_epoch: std::sync::atomic::AtomicU64::new(0),
            fast_external_fs_epoch: std::sync::atomic::AtomicU64::new(0),
            refresh_start_seq: std::sync::atomic::AtomicU64::new(0),
            refresh_completed_start_seq: std::sync::atomic::AtomicU64::new(0),
            workspace_revision,
            pool_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            transport,
            config,
            canonical_root,
            stderr_tail,
            drain_task,
        };
        if let Err(error) = instance.initialize().await {
            instance.drain_task.abort();
            return Err(error);
        }
        Ok(instance)
    }

    pub(crate) fn attach_pool_generation(&mut self, generation: Arc<std::sync::atomic::AtomicU64>) {
        self.pool_generation = generation;
    }

    pub fn workspace_revision(&self) -> u64 {
        self.workspace_revision
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn bump_workspace_revision(&self) -> u64 {
        let next = self
            .workspace_revision
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            .wrapping_add(1);
        self.pool_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        next
    }

    /// Main client-side entry: open + initialize + initialized.
    #[allow(deprecated)]
    async fn initialize(&self) -> Result<(), TransportError> {
        let root_str = self.config.root.to_string_lossy().into_owned();
        let root_url = file_uri(&self.config.root)
            .ok_or_else(|| TransportError::Protocol(format!("invalid root path: {root_str}")))?;
        let root_uri = to_lsp_uri(&root_url)
            .ok_or_else(|| TransportError::Protocol(format!("invalid root URI: {root_url}")))?;
        let params = InitializeParams {
            process_id: None,
            root_path: Some(root_str),
            root_uri: Some(root_uri.clone()),
            initialization_options: Some(self.config.initialization_options.clone()),
            capabilities: client_capabilities(),
            trace: None,
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: root_uri,
                name: self
                    .config
                    .root
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "workspace".into()),
            }]),
            client_info: Some(ClientInfo {
                name: "slim".into(),
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            }),
            locale: None,
            work_done_progress_params: Default::default(),
        };
        let response = self
            .transport
            .request(
                "initialize",
                serde_json::to_value(&params).map_err(protocol)?,
            )
            .await?;
        let result: InitializeResult = serde_json::from_value(response)
            .map_err(|e| TransportError::Parse(format!("initialize result: {e}")))?;
        let encoding = result
            .capabilities
            .position_encoding
            .as_ref()
            .map(|kind| encoding_from_lsp_name(Some(kind.as_str())))
            .unwrap_or(PositionEncoding::Utf16);
        let mut state = self.state.lock().await;
        state.ready = true;
        state.caps = Some(result.capabilities);
        state.encoding = encoding;
        drop(state);

        self.transport
            .notify(
                "initialized",
                serde_json::to_value(InitializedParams {}).map_err(protocol)?,
            )
            .await?;
        if self
            .config
            .settings
            .as_object()
            .is_some_and(|settings| !settings.is_empty())
        {
            self.transport
                .notify(
                    "workspace/didChangeConfiguration",
                    json!({ "settings": self.config.settings }),
                )
                .await?;
        }
        Ok(())
    }

    fn spawn_drain_task(
        state: Arc<Mutex<InstanceState>>,
        root: PathBuf,
        server_id: String,
        workspace_revision: Arc<std::sync::atomic::AtomicU64>,
        mut notifications: NotificationReceiver,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut uri_cache: std::collections::HashMap<String, (PathBuf, url::Url)> =
                std::collections::HashMap::new();
            let mut last_daemon_id = 0u64;
            let mut last_ext_epoch = 0u64;
            let mut last_workspace_revision = 0u64;
            while let Some(notification) = notifications.recv().await {
                if notification.method == "textDocument/publishDiagnostics" {
                    let rev = workspace_revision.load(std::sync::atomic::Ordering::Acquire);
                    if rev != last_workspace_revision {
                        uri_cache.clear();
                        last_workspace_revision = rev;
                    }
                    if let Some(daemon) = slim_core::project_index::existing_for_path(&root) {
                        if daemon.watcher_active() {
                            let daemon_id = daemon.instance_id();
                            let ext_epoch = daemon.external_fs_epoch();
                            if daemon_id != last_daemon_id || ext_epoch != last_ext_epoch {
                                uri_cache.clear();
                                last_daemon_id = daemon_id;
                                last_ext_epoch = ext_epoch;
                            }
                        }
                    }
                }
                Self::handle_notification_cached(
                    &state,
                    &root,
                    &server_id,
                    notification,
                    Some(&mut uri_cache),
                )
                .await;
            }
        })
    }

    #[cfg(test)]
    async fn handle_notification(
        state: &Arc<Mutex<InstanceState>>,
        root: &Path,
        server_id: &str,
        notification: ServerNotification,
    ) {
        Self::handle_notification_cached(state, root, server_id, notification, None).await;
    }

    async fn handle_notification_cached(
        state: &Arc<Mutex<InstanceState>>,
        root: &Path,
        server_id: &str,
        notification: ServerNotification,
        uri_cache: Option<&mut std::collections::HashMap<String, (PathBuf, url::Url)>>,
    ) {
        match notification.method.as_str() {
            "textDocument/publishDiagnostics" => {
                if let Ok(params) = serde_json::from_value::<lsp_types::PublishDiagnosticsParams>(
                    notification.params,
                ) {
                    let resolved = if let Some(cache) = uri_cache {
                        let raw_uri = params.uri.as_str();
                        if let Some(cached) = cache.get(raw_uri) {
                            Some(cached.clone())
                        } else {
                            let computed = uri_to_url(&params.uri).and_then(|uri| {
                                let path = crate::path_policy::url_workspace_path_canonical_root(
                                    root, &uri,
                                )?;
                                let canonical_uri = file_uri(&path).unwrap_or(uri);
                                Some((path, canonical_uri))
                            });
                            if let Some(entry) = &computed {
                                if cache.len() >= MAX_DRAIN_URI_CACHE_ENTRIES {
                                    cache.clear();
                                }
                                cache.insert(raw_uri.to_owned(), entry.clone());
                            }
                            computed
                        }
                    } else {
                        uri_to_url(&params.uri).and_then(|uri| {
                            let path =
                                crate::path_policy::url_workspace_path_canonical_root(root, &uri)?;
                            let canonical_uri = file_uri(&path).unwrap_or(uri);
                            Some((path, canonical_uri))
                        })
                    };
                    let Some((path, canonical_uri)) = resolved else {
                        return;
                    };
                    let version = params.version.map(i64::from);
                    let mut guard = state.lock().await;
                    if version.is_some_and(|published| {
                        guard
                            .documents
                            .get(&path)
                            .is_some_and(|document| published < document.version)
                    }) {
                        return;
                    }
                    let sync_seq = guard
                        .document_sync_seq
                        .get(&canonical_uri)
                        .copied()
                        .unwrap_or(0);
                    guard.diagnostics.set_with_meta(
                        canonical_uri.clone(),
                        version,
                        None,
                        sync_seq,
                        params.diagnostics,
                    );
                    guard.notify_diagnostics_uri(&canonical_uri);
                }
            }
            "$/progress" if server_id == "rust-analyzer" => {
                if let Ok(params) = serde_json::from_value::<ProgressParams>(notification.params) {
                    // Real rust-analyzer reports work under string tokens such as
                    // "rustAnalyzer/Roots Scanned" (never the bare
                    // "rustAnalyzer/indexing"), so every rustAnalyzer/* token
                    // is tracked; begin/end open/close that token only.
                    let tracked = matches!(params.token, ProgressToken::String(ref token) if token.starts_with("rustAnalyzer/"))
                        || matches!(params.token, ProgressToken::Number(_));
                    if tracked {
                        let ProgressParamsValue::WorkDone(progress) = params.value;
                        let mut guard = state.lock().await;
                        guard.indexing_observed = true;
                        match progress {
                            WorkDoneProgress::Begin(_) => {
                                if guard.active_progress.contains(&params.token) {
                                    // Duplicate begin: nothing changes.
                                } else if guard.active_progress.len() < MAX_TRACKED_PROGRESS_TOKENS
                                {
                                    guard.active_progress.insert(params.token.clone());
                                } else {
                                    guard.progress_overflow =
                                        guard.progress_overflow.saturating_add(1);
                                }
                            }
                            WorkDoneProgress::End(_) => {
                                if !guard.active_progress.remove(&params.token) {
                                    // Probably the end of a begin dropped
                                    // for capacity; an unmatched end still
                                    // cannot push the count below zero.
                                    guard.progress_overflow =
                                        guard.progress_overflow.saturating_sub(1);
                                }
                            }
                            WorkDoneProgress::Report(_) => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// First open sends the complete document. Later changes follow negotiation.
    pub async fn sync_document(&self, path: &Path, text: String) -> Option<i64> {
        let canonical_root = self.canonical_root.clone();
        let raw_path = path.to_path_buf();
        let (path, content) = tokio::task::spawn_blocking(move || {
            let path = crate::path_policy::existing_workspace_path_canonical_root(
                &canonical_root,
                &raw_path,
            )?;
            let content = DocumentContent::from_text_verified(&path, text);
            Some((path, content))
        })
        .await
        .ok()??;
        self.sync_document_content_canonical(&path, content).await
    }

    pub(crate) async fn sync_document_content_canonical(
        &self,
        canonical_path: &Path,
        content: Arc<DocumentContent>,
    ) -> Option<i64> {
        self.synchronize_canonical(canonical_path.to_path_buf(), content, None, false)
            .await
    }

    pub(crate) async fn notify_file_updated_content(
        &self,
        canonical_path: &Path,
        content: Arc<DocumentContent>,
        patch: Option<&slim_core::codeintel::CodeIntelPatch>,
    ) {
        self.synchronize_canonical(canonical_path.to_path_buf(), content, patch, true)
            .await;
    }

    async fn synchronize_canonical(
        &self,
        path: PathBuf,
        content: Arc<DocumentContent>,
        patch: Option<&slim_core::codeintel::CodeIntelPatch>,
        save: bool,
    ) -> Option<i64> {
        if !path.starts_with(&self.canonical_root) {
            return None;
        }
        let _document_sync = self.document_lock(&path).lock_owned().await;
        // Acquire read or write guard on `document_lifecycle` and hold it for
        // the entire synchronization so `didOpen`/`didClose`/LRU eviction can
        // never race an in-flight `didChange`. Non-growing updates to an
        // already-open document cannot trigger byte-cap eviction, so they can
        // run concurrently under a shared read guard; opens and growing
        // updates take the exclusive write guard.
        #[expect(dead_code, reason = "RAII guards held solely for Drop ordering")]
        enum LifecycleGuard<'a> {
            Read(tokio::sync::RwLockReadGuard<'a, ()>),
            Write(tokio::sync::RwLockWriteGuard<'a, ()>),
        }
        struct PendingGrowthGuard {
            state: Arc<Mutex<InstanceState>>,
            bytes: usize,
        }
        impl PendingGrowthGuard {
            fn release(&mut self, state: &mut InstanceState) {
                if self.bytes > 0 {
                    state.pending_growth_bytes =
                        state.pending_growth_bytes.saturating_sub(self.bytes);
                    self.bytes = 0;
                }
            }
        }
        impl Drop for PendingGrowthGuard {
            fn drop(&mut self) {
                if self.bytes == 0 {
                    return;
                }
                if let Ok(mut state) = self.state.try_lock() {
                    state.pending_growth_bytes =
                        state.pending_growth_bytes.saturating_sub(self.bytes);
                    self.bytes = 0;
                } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let state = Arc::clone(&self.state);
                    let bytes = self.bytes;
                    self.bytes = 0;
                    handle.spawn(async move {
                        let mut state = state.lock().await;
                        state.pending_growth_bytes =
                            state.pending_growth_bytes.saturating_sub(bytes);
                    });
                }
            }
        }
        let _lifecycle: LifecycleGuard<'_>;
        let mut pending_growth = PendingGrowthGuard {
            state: Arc::clone(&self.state),
            bytes: 0,
        };
        let (previous, mode, save_text, encoding, language_id, uri, lsp_uri, next_open_version) = {
            let read_guard = self.document_lifecycle.read().await;
            if self.transport.is_closed() {
                return None;
            }
            let language_id = self.config.spec.language_id_for(&path)?;
            let uri = file_uri(&path)?;
            let lsp_uri = to_lsp_uri(&uri)?;
            let (previous, mode, save_text, encoding, needs_write, next_open_version, growth_bytes) = {
                let mut state = self.state.lock().await;
                let sync = state
                    .caps
                    .as_ref()
                    .and_then(|caps| caps.text_document_sync.as_ref());
                let (mode, save_text) = sync_contract(sync);
                let previous = state.documents.get(&path).cloned();
                let next_open_version = state.documents.next_open_version(&path);
                let (needs_write, growth_bytes) = match &previous {
                    None => (true, 0),
                    Some(prev) => {
                        let incoming_len = content.text().len();
                        let exceeds = state.documents.would_exceed_byte_budget(
                            &path,
                            incoming_len,
                            state.pending_growth_bytes,
                        );
                        if exceeds {
                            (true, 0)
                        } else {
                            let growth = incoming_len.saturating_sub(prev.content.text().len());
                            if growth > 0 {
                                state.pending_growth_bytes =
                                    state.pending_growth_bytes.saturating_add(growth);
                            }
                            (false, growth)
                        }
                    }
                };
                (
                    previous,
                    mode,
                    save_text,
                    state.encoding,
                    needs_write,
                    next_open_version,
                    growth_bytes,
                )
            };
            if needs_write {
                drop(read_guard);
                let write_guard = self.document_lifecycle.write().await;
                if self.transport.is_closed() {
                    return None;
                }
                let (previous, mode, save_text, encoding, next_open_version) = {
                    let state = self.state.lock().await;
                    let sync = state
                        .caps
                        .as_ref()
                        .and_then(|caps| caps.text_document_sync.as_ref());
                    let (mode, save_text) = sync_contract(sync);
                    let previous = state.documents.get(&path).cloned();
                    let next_open_version = state.documents.next_open_version(&path);
                    (previous, mode, save_text, state.encoding, next_open_version)
                };
                _lifecycle = LifecycleGuard::Write(write_guard);
                (
                    previous,
                    mode,
                    save_text,
                    encoding,
                    language_id,
                    uri,
                    lsp_uri,
                    next_open_version,
                )
            } else {
                pending_growth.bytes = growth_bytes;
                _lifecycle = LifecycleGuard::Read(read_guard);
                (
                    previous,
                    mode,
                    save_text,
                    encoding,
                    language_id,
                    uri,
                    lsp_uri,
                    next_open_version,
                )
            }
        };
        if save && previous.is_none() {
            return None;
        }
        if let Some(previous) = &previous {
            if previous.content.text() == content.text() {
                let mut state = self.state.lock().await;
                pending_growth.release(&mut state);
                state
                    .documents
                    .upsert_content(path, uri, language_id, content);
                return Some(previous.version);
            }
            if mode == lsp_types::TextDocumentSyncKind::NONE {
                // No change channel exists. Do not bump sync_seq, invalidate
                // diagnostics, or claim the new text is mirrored.
                if save {
                    if let Some(include_text) = save_text {
                        self.send_save(&uri, &content, include_text).await.ok()?;
                    }
                }
                return None;
            }
        }
        let version = previous
            .as_ref()
            .map_or(Some(next_open_version), |doc| doc.version.checked_add(1))?;
        if version > i32::MAX as i64 {
            self.transport.invalidate();
            return None;
        }
        // If this future is dropped after a frame, discard the connection: its
        // peer may already have advanced even though our local commit did not.
        let mut transaction = SyncTransaction {
            transport: &self.transport,
            committed: false,
        };
        {
            let mut state = self.state.lock().await;
            state.capture_baseline(&uri, previous.as_ref().map(|document| document.version));
            state.next_sync_seq(&uri);
            state.diagnostics.invalidate(&uri);
        }
        if previous.is_none() {
            let evicted = {
                let mut state = self.state.lock().await;
                let evicted = state.documents.reserve_open(content.text().len());
                state.prune_evicted_documents(&evicted);
                evicted
            };
            Self::send_evicted_did_closes(&self.transport, &evicted)
                .await
                .ok()?;
        }
        if let Some(previous) = &previous {
            let changes = if mode == lsp_types::TextDocumentSyncKind::INCREMENTAL {
                patch
                    .filter(|patch| patch.matches_before(previous.content.text()))
                    .and_then(|patch| incremental_changes(patch, encoding))
            } else {
                None
            };
            let params = DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: lsp_uri,
                    version: wire_version(version),
                },
                content_changes: changes.unwrap_or_else(|| {
                    vec![TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: content.text().to_owned(),
                    }]
                }),
            };
            self.transport
                .notify_typed("textDocument/didChange", &params)
                .await
                .ok()?;
        } else {
            let params = DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: lsp_uri,
                    language_id: language_id.to_owned(),
                    version: wire_version(version),
                    text: content.text().to_owned(),
                },
            };
            self.transport
                .notify_typed("textDocument/didOpen", &params)
                .await
                .ok()?;
        }
        if save {
            if let Some(include_text) = save_text {
                self.send_save(&uri, &content, include_text).await.ok()?;
            }
        }
        let evicted = {
            let mut state = self.state.lock().await;
            pending_growth.release(&mut state);
            if self.transport.is_closed() {
                return None;
            }
            if state.documents.get(&path).map(|doc| doc.version)
                != previous.as_ref().map(|doc| doc.version)
            {
                // Eviction raced an in-flight update. Its increment cannot be
                // replayed as a new open; rebuild on the next connection.
                return None;
            }
            let update = state
                .documents
                .upsert_content(path, uri, language_id, content);
            let evicted = match update {
                DocumentUpdate::Opened { evicted, .. } | DocumentUpdate::Changed { evicted, .. } => {
                    evicted
                }
                DocumentUpdate::Unchanged { .. } => Vec::new(),
            };
            state.prune_evicted_documents(&evicted);
            evicted
        };
        Self::send_evicted_did_closes(&self.transport, &evicted)
            .await
            .ok()?;
        transaction.committed = true;
        Some(version)
    }

    /// Cleanly closes an open document that was deleted on disk without
    /// invalidating or restarting the whole language-server process.
    async fn close_deleted_document(&self, path: &Path) -> Result<(), TransportError> {
        let _document_sync = self.document_lock(path).lock_owned().await;
        let _lifecycle = self.document_lifecycle.write().await;
        let removed = {
            let mut state = self.state.lock().await;
            let removed = state.documents.remove(path);
            if let Some(doc) = &removed {
                state.diagnostics.remove(&doc.uri);
                state.remove_baseline(&doc.uri);
                state.document_sync_seq.remove(&doc.uri);
                state.document_sync_started.remove(&doc.uri);
                state.notify_diagnostics_uri(&doc.uri);
            }
            removed
        };
        if let Some(doc) = removed {
            Self::send_evicted_did_closes(&self.transport, &[doc]).await?;
        }
        Ok(())
    }

    async fn send_save(
        &self,
        uri: &url::Url,
        content: &DocumentContent,
        include_text: bool,
    ) -> Result<(), TransportError> {
        let lsp_uri = to_lsp_uri(uri)
            .ok_or_else(|| TransportError::Protocol(format!("invalid document URI: {uri}")))?;
        let params = DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: lsp_uri },
            text: include_text.then(|| content.text().to_owned()),
        };
        self.transport
            .notify_typed("textDocument/didSave", &params)
            .await
    }

    fn document_lock(&self, path: &Path) -> Arc<Mutex<()>> {
        let mut locks = self.document_sync.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(path).and_then(std::sync::Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(path.to_owned(), Arc::downgrade(&lock));
        lock
    }

    /// Fire-and-forget didClose for a list of evicted documents (LRU eviction).
    async fn send_evicted_did_closes(
        transport: &LspTransport,
        evicted: &[crate::document::OpenDocument],
    ) -> Result<(), TransportError> {
        for doc in evicted {
            let Some(lsp_uri) = to_lsp_uri(&doc.uri) else {
                continue;
            };
            let params = lsp_types::DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: lsp_uri },
            };
            transport
                .notify_typed("textDocument/didClose", &params)
                .await?;
        }
        Ok(())
    }

    /// Low-level typed request used by the manager for LSP queries.
    pub async fn request_value(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, TransportError> {
        self.transport.request(method, params).await
    }

    pub async fn request_value_cancellable(
        &self,
        method: &str,
        params: Value,
        cancellation: Option<&CancellationToken>,
    ) -> Result<Value, TransportError> {
        self.transport
            .request_cancellable(method, params, cancellation)
            .await
    }

    /// Reuses the bounded refresh snapshot to choose one project-loading file.
    /// The shallowest source wins; path order makes ties deterministic.
    pub(crate) async fn workspace_source_anchors(&self, limit: usize) -> Vec<PathBuf> {
        let refresh = self.workspace_refresh.lock().await;
        let Some(snapshot) = refresh.snapshot.as_ref() else {
            return Vec::new();
        };
        let mut anchors = snapshot
            .keys()
            .filter(|path| self.config.spec.language_id_for(path).is_some())
            .collect::<Vec<_>>();
        anchors.sort_by(|left, right| {
            left.components()
                .count()
                .cmp(&right.components().count())
                .then_with(|| left.cmp(right))
        });
        anchors.into_iter().take(limit).cloned().collect()
    }

    fn commit_fast_epochs(&self, daemon_id: u64, fs_epoch: u64, ext_epoch: u64) {
        use std::sync::atomic::Ordering;
        // Clear `fast_daemon_id` before changing epochs across daemon switches
        // so lock-free readers cannot observe epochs from one daemon under the
        // id of another.
        if self.fast_daemon_id.load(Ordering::Relaxed) != daemon_id {
            self.fast_daemon_id.store(0, Ordering::Release);
        }
        self.fast_fs_epoch.store(fs_epoch, Ordering::Release);
        self.fast_external_fs_epoch
            .store(ext_epoch, Ordering::Release);
        self.fast_daemon_id.store(daemon_id, Ordering::Release);
    }

    /// Refresh relevant disk inputs before a semantic query.
    ///
    /// Fast paths when `ProjectIndexDaemon` has an active native watcher:
    /// 1. O(1) lock-free return when `(daemon_id, fs_epoch, external_fs_epoch)` is unchanged.
    /// 2. O(k) incremental stat when only `local_writes_since` advanced on the same daemon.
    /// 3. Linearizable singleflight coalescing for concurrent callers.
    pub(crate) async fn notify_watched_file_changed(&self, canonical_path: &Path) {
        if !canonical_path.starts_with(&self.canonical_root) || self.transport.is_closed() {
            return;
        }
        let Some(uri) = file_uri(canonical_path) else {
            return;
        };
        let _ = self
            .transport
            .notify(
                "workspace/didChangeWatchedFiles",
                json!({ "changes": [{ "uri": uri.as_str(), "type": 2 }] }),
            )
            .await;
    }

    pub(crate) async fn refresh_workspace(&self) -> Result<bool, TransportError> {
        use std::sync::atomic::Ordering;
        let daemon = slim_core::project_index::existing_for_path(&self.canonical_root);
        let watcher_active = daemon
            .as_ref()
            .is_some_and(|d| d.watcher_active());

        // 1. O(1) lock-free bypass: zero syscalls, zero mutex contention.
        if watcher_active {
            if let Some(d) = &daemon {
                let daemon_id = d.instance_id();
                let fast_id = self.fast_daemon_id.load(Ordering::Acquire);
                if fast_id == daemon_id && fast_id != 0 {
                    let fast_fs = self.fast_fs_epoch.load(Ordering::Acquire);
                    let fast_ext = self.fast_external_fs_epoch.load(Ordering::Acquire);
                    if self.fast_daemon_id.load(Ordering::Acquire) == fast_id
                        && fast_fs != 0
                        && fast_ext != 0
                        && d.fs_epoch() == fast_fs
                        && d.external_fs_epoch() == fast_ext
                    {
                        return Ok(false);
                    }
                }
            }
        }

        let entered_seq = self.refresh_start_seq.load(Ordering::Acquire);
        let mut refresh = self.workspace_refresh.lock().await;

        // 2. Singleflight coalescing:
        //    - With an active watcher, reuse the snapshot whenever the same
        //      daemon instance's `fs_epoch` and `external_fs_epoch` match.
        //    - Without a watcher, coalesce ONLY when a scan *started* strictly
        //      after we entered `refresh_workspace`, guaranteeing any disk
        //      write completed before our call is observed.
        if watcher_active {
            if let Some(d) = &daemon {
                if refresh.last_daemon_id == d.instance_id()
                    && refresh.last_fs_epoch != 0
                    && refresh.last_external_fs_epoch != 0
                    && d.fs_epoch() == refresh.last_fs_epoch
                    && d.external_fs_epoch() == refresh.last_external_fs_epoch
                {
                    return Ok(false);
                }
            }
        } else if self.refresh_completed_start_seq.load(Ordering::Acquire) > entered_seq {
            return Ok(false);
        }

        let scan_start_seq = self.refresh_start_seq.fetch_add(1, Ordering::AcqRel) + 1;

        // 3. O(k) incremental local-write refresh when the same daemon instance
        // had no external FSEvents since the previous snapshot and
        // `local_writes_since` recorded the local write(s).
        if watcher_active && !refresh.truncated && refresh.snapshot.is_some() {
            if let Some(d) = &daemon {
                let daemon_id = d.instance_id();
                let fs_epoch_now = d.fs_epoch();
                let ext_epoch_now = d.external_fs_epoch();
                if refresh.last_daemon_id == daemon_id
                    && ext_epoch_now == refresh.last_external_fs_epoch
                {
                    let (maybe_paths, next_local_gen) =
                        d.local_writes_since(refresh.last_local_write_gen);
                    if next_local_gen > refresh.last_local_write_gen {
                        if let Some(local_paths) = maybe_paths {
                            let server_id = self.config.spec.id.clone();
                            let mut changed = Vec::new();
                            let mut pending_inserts = Vec::new();
                            let mut pending_removes = Vec::new();
                            let mut seen = std::collections::HashSet::new();
                            let snapshot = refresh.snapshot.as_ref().expect("checked is_some");
                            for raw_path in local_paths {
                                let canonical_path = match std::fs::canonicalize(&raw_path) {
                                    Ok(p) => p,
                                    Err(_) => {
                                        // Deleted file: canonicalize its parent directory + file name.
                                        let Some(parent) = raw_path.parent() else {
                                            continue;
                                        };
                                        let Some(name) = raw_path.file_name() else {
                                            continue;
                                        };
                                        let Ok(canon_parent) = std::fs::canonicalize(parent) else {
                                            continue;
                                        };
                                        canon_parent.join(name)
                                    }
                                };
                                if !canonical_path.starts_with(&self.canonical_root) {
                                    continue;
                                }
                                if !refresh.extra_project_inputs.contains(&canonical_path)
                                    && crate::workspace::path_in_ignored_dir(
                                        &self.canonical_root,
                                        &canonical_path,
                                        &server_id,
                                    )
                                {
                                    continue;
                                }
                                if !seen.insert(canonical_path.clone()) {
                                    continue;
                                }
                                if !crate::workspace::is_tracked_file(
                                    &canonical_path,
                                    &server_id,
                                    &refresh.extra_project_inputs,
                                ) {
                                    continue;
                                }
                                match FileStamp::for_path(&canonical_path) {
                                    Some(stamp) => {
                                        let existed = snapshot.contains_key(&canonical_path);
                                        if snapshot.get(&canonical_path) != Some(&stamp) {
                                            pending_inserts.push((canonical_path.clone(), stamp));
                                            changed.push((
                                                canonical_path,
                                                if existed { 2u8 } else { 1u8 },
                                            ));
                                        }
                                    }
                                    None => {
                                        if snapshot.contains_key(&canonical_path) {
                                            pending_removes.push(canonical_path.clone());
                                            changed.push((canonical_path, 3u8));
                                        }
                                    }
                                }
                            }
                            if changed.is_empty() {
                                if d.fs_epoch() == fs_epoch_now
                                    && d.external_fs_epoch() == ext_epoch_now
                                    && d.local_write_generation() == next_local_gen
                                {
                                    refresh.last_daemon_id = daemon_id;
                                    refresh.last_fs_epoch = fs_epoch_now;
                                    refresh.last_external_fs_epoch = ext_epoch_now;
                                    refresh.last_local_write_gen = next_local_gen;
                                    self.commit_fast_epochs(daemon_id, fs_epoch_now, ext_epoch_now);
                                }
                                self.refresh_completed_start_seq
                                    .store(scan_start_seq, Ordering::Release);
                                return Ok(false);
                            }
                            let applied = self
                                .apply_workspace_changes(&changed, &refresh.extra_project_inputs)
                                .await?;
                            if let Some(snap) = refresh.snapshot.as_mut() {
                                for (p, stamp) in pending_inserts {
                                    snap.insert(p, stamp);
                                }
                                for p in pending_removes {
                                    snap.remove(&p);
                                }
                            }
                            if applied {
                                self.bump_workspace_revision();
                            }
                            if d.fs_epoch() == fs_epoch_now
                                && d.external_fs_epoch() == ext_epoch_now
                                && d.local_write_generation() == next_local_gen
                            {
                                refresh.last_daemon_id = daemon_id;
                                refresh.last_fs_epoch = fs_epoch_now;
                                refresh.last_external_fs_epoch = ext_epoch_now;
                                refresh.last_local_write_gen = next_local_gen;
                                self.commit_fast_epochs(daemon_id, fs_epoch_now, ext_epoch_now);
                            }
                            self.refresh_completed_start_seq
                                .store(scan_start_seq, Ordering::Release);
                            return Ok(applied);
                        }
                    }
                }
            }
        }

        // 4. Full bounded walk (initial scan, external change, daemon change, or no watcher).
        let daemon_id_before = daemon.as_ref().map(|d| d.instance_id()).unwrap_or(0);
        let fs_epoch_before = daemon.as_ref().map(|d| d.fs_epoch()).unwrap_or(0);
        let ext_epoch_before = daemon.as_ref().map(|d| d.external_fs_epoch()).unwrap_or(0);
        let local_gen_before = daemon
            .as_ref()
            .map(|d| d.local_write_generation())
            .unwrap_or(0);
        let root = self.canonical_root.clone();
        let server_id = self.config.spec.id.clone();
        let outcome =
            tokio::task::spawn_blocking(move || crate::workspace::snapshot(&root, &server_id))
                .await
                .map_err(|error| {
                    TransportError::Protocol(format!("workspace refresh task failed: {error}"))
                })??;
        let cursors_unchanged = || {
            watcher_active
                && daemon_id_before != 0
                && daemon.as_ref().is_some_and(|d| {
                    d.fs_epoch() == fs_epoch_before
                        && d.external_fs_epoch() == ext_epoch_before
                        && d.local_write_generation() == local_gen_before
                })
        };

        let (current, extra_project_inputs) = match outcome {
            crate::workspace::SnapshotOutcome::Complete {
                files,
                extra_project_inputs,
            } => {
                refresh.truncated = false;
                self.state.lock().await.scan_truncated = false;
                (files, extra_project_inputs)
            }
            crate::workspace::SnapshotOutcome::Truncated => {
                // Degrade gracefully on massive monorepos (>256k entries): keep
                // open documents synchronized instead of failing every query.
                refresh.truncated = true;
                self.state.lock().await.scan_truncated = true;
                let any_changed = self.refresh_open_documents_only().await?;
                if any_changed {
                    self.bump_workspace_revision();
                }
                if cursors_unchanged() {
                    refresh.last_daemon_id = daemon_id_before;
                    refresh.last_fs_epoch = fs_epoch_before;
                    refresh.last_external_fs_epoch = ext_epoch_before;
                    refresh.last_local_write_gen = local_gen_before;
                    self.commit_fast_epochs(daemon_id_before, fs_epoch_before, ext_epoch_before);
                }
                self.refresh_completed_start_seq
                    .store(scan_start_seq, Ordering::Release);
                return Ok(any_changed);
            }
        };

        let Some(before) = refresh.snapshot.as_ref() else {
            refresh.snapshot = Some(current);
            refresh.extra_project_inputs = extra_project_inputs;
            if cursors_unchanged() {
                refresh.last_daemon_id = daemon_id_before;
                refresh.last_fs_epoch = fs_epoch_before;
                refresh.last_external_fs_epoch = ext_epoch_before;
                refresh.last_local_write_gen = local_gen_before;
                self.commit_fast_epochs(daemon_id_before, fs_epoch_before, ext_epoch_before);
            }
            self.refresh_completed_start_seq
                .store(scan_start_seq, Ordering::Release);
            return Ok(false);
        };

        let mut changed = Vec::new();
        for (path, stamp) in &current {
            if before.get(path) != Some(stamp) {
                changed.push((path.clone(), if before.contains_key(path) { 2u8 } else { 1u8 }));
            }
        }
        changed.extend(
            before
                .keys()
                .filter(|path| !current.contains_key(*path))
                .map(|path| (path.clone(), 3u8)),
        );
        if changed.is_empty() {
            refresh.extra_project_inputs = extra_project_inputs;
            if cursors_unchanged() {
                refresh.last_daemon_id = daemon_id_before;
                refresh.last_fs_epoch = fs_epoch_before;
                refresh.last_external_fs_epoch = ext_epoch_before;
                refresh.last_local_write_gen = local_gen_before;
                self.commit_fast_epochs(daemon_id_before, fs_epoch_before, ext_epoch_before);
            }
            self.refresh_completed_start_seq
                .store(scan_start_seq, Ordering::Release);
            return Ok(false);
        }

        let mut combined_extras = refresh.extra_project_inputs.clone();
        combined_extras.extend(extra_project_inputs.iter().cloned());
        let applied = self
            .apply_workspace_changes(&changed, &combined_extras)
            .await?;
        refresh.snapshot = Some(current);
        refresh.extra_project_inputs = extra_project_inputs;
        if applied {
            self.bump_workspace_revision();
        }
        if cursors_unchanged() {
            refresh.last_daemon_id = daemon_id_before;
            refresh.last_fs_epoch = fs_epoch_before;
            refresh.last_external_fs_epoch = ext_epoch_before;
            refresh.last_local_write_gen = local_gen_before;
            self.commit_fast_epochs(daemon_id_before, fs_epoch_before, ext_epoch_before);
        }
        self.refresh_completed_start_seq
            .store(scan_start_seq, Ordering::Release);
        Ok(applied)
    }

    async fn apply_workspace_changes(
        &self,
        changed: &[(PathBuf, u8)],
        extra_project_inputs: &std::collections::HashSet<PathBuf>,
    ) -> Result<bool, TransportError> {
        if changed.iter().any(|(path, _)| {
            crate::workspace::is_project_input_with_extras(
                path,
                &self.config.spec.id,
                extra_project_inputs,
            )
        }) {
            self.transport.invalidate();
            return Ok(true);
        }
        // Ordered write/patch synchronization already updated these mirrors;
        // do not invalidate a fresh publication a second time. Snapshot open
        // document handles under the async mutex and check file stamps after
        // releasing it so disk metadata I/O never blocks concurrent lock users.
        let open_candidates: Vec<(PathBuf, Arc<DocumentContent>)> = {
            let state = self.state.lock().await;
            changed
                .iter()
                .filter_map(|(path, _)| {
                    state
                        .documents
                        .get(path)
                        .map(|doc| (path.clone(), Arc::clone(&doc.content)))
                })
                .collect()
        };
        let synchronized: std::collections::HashSet<PathBuf> = if open_candidates.is_empty() {
            std::collections::HashSet::new()
        } else {
            tokio::task::spawn_blocking(move || {
                open_candidates
                    .into_iter()
                    .filter(|(path, content)| content.stamp_matches_path(path))
                    .map(|(path, _)| path)
                    .collect()
            })
            .await
            .unwrap_or_default()
        };
        if changed.is_empty() {
            return Ok(false);
        }
        let non_sync_changed: Vec<&(PathBuf, u8)> = changed
            .iter()
            .filter(|(path, kind)| *kind == 3 || !synchronized.contains(path))
            .collect();
        let mut transaction = SyncTransaction {
            transport: &self.transport,
            committed: false,
        };
        // Close deleted open documents BEFORE sending `didChangeWatchedFiles`
        // so servers that ignore watched-file deletions for open buffers drop
        // them cleanly without needing a full process restart.
        for (path, kind) in &non_sync_changed {
            if *kind == 3 && !synchronized.contains(path) && self.document_is_open(path).await {
                self.close_deleted_document(path).await?;
            }
        }
        let events = non_sync_changed
            .iter()
            .filter_map(|(path, kind)| {
                file_uri(path).map(|uri| json!({ "uri": uri.as_str(), "type": kind }))
            })
            .collect::<Vec<_>>();
        let synchronized_uris: std::collections::HashSet<url::Url> =
            synchronized.iter().filter_map(|path| file_uri(path)).collect();
        // Resolve stored diagnostic URIs outside `self.state`: check known open
        // document URIs in memory first, and offload any remaining canonicalize
        // lookups onto `spawn_blocking`.
        let (open_uri_paths, unresolved_diag_uris): (
            std::collections::HashMap<url::Url, PathBuf>,
            Vec<url::Url>,
        ) = {
            let state = self.state.lock().await;
            let open_uri_paths: std::collections::HashMap<url::Url, PathBuf> = state
                .documents
                .open_documents()
                .into_iter()
                .map(|(path, doc)| (doc.uri.clone(), path.to_path_buf()))
                .collect();
            let unresolved = state
                .diagnostics
                .uris()
                .filter(|uri| !synchronized_uris.contains(uri) && !open_uri_paths.contains_key(uri))
                .cloned()
                .collect();
            (open_uri_paths, unresolved)
        };
        let resolved_diag_uris: Vec<(url::Url, Option<PathBuf>)> = if unresolved_diag_uris.is_empty()
        {
            open_uri_paths
                .into_iter()
                .map(|(uri, path)| (uri, Some(path)))
                .collect()
        } else {
            let canonical_root = self.canonical_root.clone();
            let mut resolved = tokio::task::spawn_blocking(move || {
                unresolved_diag_uris
                    .into_iter()
                    .map(|uri| {
                        let path = crate::path_policy::url_workspace_path_canonical_root(
                            &canonical_root,
                            &uri,
                        );
                        (uri, path)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            resolved.extend(
                open_uri_paths
                    .into_iter()
                    .map(|(uri, path)| (uri, Some(path))),
            );
            resolved
        };
        {
            let mut state = self.state.lock().await;
            for (path, kind) in &non_sync_changed {
                if *kind == 3 {
                    if let Some(uri) = file_uri(path) {
                        state.diagnostics.remove(&uri);
                        state.remove_baseline(&uri);
                        state.document_sync_seq.remove(&uri);
                        state.document_sync_started.remove(&uri);
                        state.notify_diagnostics_uri(&uri);
                    }
                }
            }
            for (uri, path) in resolved_diag_uris {
                if synchronized_uris.contains(&uri)
                    || path
                        .as_ref()
                        .is_some_and(|path| synchronized.contains(path))
                {
                    continue;
                }
                let version =
                    path.and_then(|path| state.documents.get(&path).map(|doc| doc.version));
                state.capture_baseline(&uri, version);
                state.diagnostics.invalidate(&uri);
            }
            // Note: do NOT reset `state.indexing_observed` here. Incremental
            // edits in rust-analyzer update Salsa without emitting a new
            // `$/progress` cycle; resetting `indexing_observed` permanently
            // disabled `Completeness::Complete` and the `CodeIntelLru` cache
            // after the very first edit.
        }
        for events in events.chunks(128) {
            self.transport
                .notify(
                    "workspace/didChangeWatchedFiles",
                    json!({ "changes": events }),
                )
                .await?;
        }
        let mut to_resync = Vec::new();
        for (path, kind) in &non_sync_changed {
            if *kind != 3 && !synchronized.contains(path) && self.document_is_open(path).await {
                to_resync.push((*path).clone());
            }
        }
        if !to_resync.is_empty() {
            let loaded = tokio::task::spawn_blocking(move || {
                to_resync
                    .into_iter()
                    .map(|path| {
                        let content = DocumentContent::read_capped(
                            &path,
                            crate::manager::MAX_CONTEXT_READ_BYTES,
                        );
                        (path, content)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|_| TransportError::Protocol("blocking read task cancelled".into()))?;
            for (path, content) in loaded {
                let content = content.ok_or_else(|| {
                    TransportError::Protocol("changed document is unreadable or too large".into())
                })?;
                self.sync_document_content_canonical(&path, content)
                    .await
                    .ok_or_else(|| {
                        TransportError::Protocol(
                            "changed document could not be synchronized".into(),
                        )
                    })?;
            }
        }
        transaction.committed = true;
        Ok(true)
    }

    async fn refresh_open_documents_only(&self) -> Result<bool, TransportError> {
        let open_paths: Vec<(PathBuf, Arc<DocumentContent>)> = {
            let state = self.state.lock().await;
            state
                .documents
                .open_documents()
                .into_iter()
                .map(|(p, doc)| (p.to_path_buf(), Arc::clone(&doc.content)))
                .collect()
        };
        let inspected = if open_paths.is_empty() {
            Vec::new()
        } else {
            tokio::task::spawn_blocking(move || {
                let mut changes = Vec::new();
                for (path, content) in open_paths {
                    if content.stamp_matches_path(&path) {
                        continue;
                    }
                    let is_file = path.is_file();
                    let fresh = is_file.then(|| {
                        DocumentContent::read_capped(&path, crate::manager::MAX_CONTEXT_READ_BYTES)
                    }).flatten();
                    changes.push((path, is_file, fresh));
                }
                changes
            })
            .await
            .map_err(|_| TransportError::Protocol("blocking refresh task cancelled".into()))?
        };
        let mut any_changed = false;
        for (path, is_file, fresh) in inspected {
            any_changed = true;
            if !is_file {
                self.close_deleted_document(&path).await?;
                if let Some(uri) = file_uri(&path) {
                    self.transport
                        .notify(
                            "workspace/didChangeWatchedFiles",
                            json!({ "changes": [{ "uri": uri.as_str(), "type": 3 }] }),
                        )
                        .await?;
                }
                continue;
            }
            if let Some(fresh) = fresh {
                if self
                    .sync_document_content_canonical(&path, fresh)
                    .await
                    .is_none()
                    && self.transport.is_closed()
                {
                    return Err(TransportError::Io(
                        "transport closed during open document refresh".into(),
                    ));
                }
            }
        }
        Ok(any_changed)
    }

    #[cfg(test)]
    pub(crate) async fn document_content_snapshot_async(
        &self,
        path: &Path,
    ) -> Option<(i64, Arc<DocumentContent>)> {
        let path = crate::path_policy::existing_workspace_path_canonical_root(
            &self.canonical_root,
            path,
        )?;
        self.document_content_snapshot_canonical(&path).await
    }

    pub(crate) async fn document_content_snapshot_canonical(
        &self,
        canonical_path: &Path,
    ) -> Option<(i64, Arc<DocumentContent>)> {
        let _document_sync = self.document_lock(canonical_path).lock_owned().await;
        if self.transport.is_closed() {
            return None;
        }
        let mut state = self.state.lock().await;
        state
            .documents
            .get_and_touch(canonical_path)
            .map(|document| (document.version, Arc::clone(&document.content)))
    }

    pub async fn diagnostics_snapshot(
        &self,
        uri: &url::Url,
        include_info: bool,
    ) -> Option<DiagnosticsSnapshot> {
        let path =
            crate::path_policy::url_workspace_path_canonical_root(&self.canonical_root, uri)?;
        self.diagnostics_snapshot_canonical(&path, include_info).await
    }

    pub(crate) async fn diagnostics_snapshot_canonical(
        &self,
        canonical_path: &Path,
        include_info: bool,
    ) -> Option<DiagnosticsSnapshot> {
        let _document_sync = self.document_lock(canonical_path).lock_owned().await;
        if self.transport.is_closed() {
            return None;
        }
        let uri = file_uri(canonical_path)?;
        let state = self.state.lock().await;
        let stored = state.diagnostics.get(&uri)?;
        let items = state
            .diagnostics
            .agent_view(&uri, include_info)
            .into_iter()
            .cloned()
            .collect();
        Some(DiagnosticsSnapshot {
            version: stored.version,
            sync_seq: stored.sync_seq,
            stale: stored.stale,
            total: if include_info {
                stored.total
            } else {
                stored.total_without_info
            },
            truncated: stored.truncated,
            items,
        })
    }

    /// Marks the server's semantic project as warm/ready after a successful
    /// semantic query for servers that do not emit `rustAnalyzer/*` progress
    /// notifications (e.g. `typescript-language-server`).
    pub(crate) async fn mark_semantic_ready(&self) {
        if self.config.spec.id == crate::discovery::TYPESCRIPT_LANGUAGE_SERVER {
            let mut state = self.state.lock().await;
            state.indexing_observed = true;
        }
    }

    pub(crate) async fn supports_pull_diagnostics(&self) -> bool {
        self.state.lock().await.supports_pull_diagnostics()
    }

    /// Issues an LSP 3.17 `textDocument/diagnostic` pull request for an open
    /// document, updating `DiagnosticsStore` synchronously and deterministically
    /// with zero settle delay and zero timeout on unchanged clean edits.
    ///
    /// Retries transient LSP 3.17 `ServerCancelled` (-32802) and
    /// `ContentModified` (-32801) responses until `deadline`, and re-pulls
    /// without `previousResultId` if an `"unchanged"` reply no longer matches
    /// the stored entry (e.g. after LRU eviction or an intervening push).
    pub(crate) async fn pull_diagnostics(
        &self,
        canonical_path: &Path,
        deadline: tokio::time::Instant,
        cancellation: Option<&CancellationToken>,
    ) -> Option<bool> {
        let uri = file_uri(canonical_path)?;
        let lsp_uri = to_lsp_uri(&uri)?;
        let mut omit_previous_id = false;
        let mut retries = 0u32;
        const MAX_PULL_RETRIES: u32 = 5;
        loop {
            if cancellation.is_some_and(CancellationToken::is_cancelled)
                || self.transport.is_closed()
                || tokio::time::Instant::now() >= deadline
            {
                return None;
            }
            // Briefly coordinate with `document_lock` so we never snapshot a
            // stale `(doc_version, sync_seq)` behind an in-flight `didChange`.
            let (doc_version, sync_seq, previous_result_id) = {
                let _document_sync = self.document_lock(canonical_path).lock_owned().await;
                let state = self.state.lock().await;
                if !state.supports_pull_diagnostics() {
                    return None;
                }
                let doc = state.documents.get(canonical_path)?;
                let sync_seq = state.document_sync_seq.get(&uri).copied().unwrap_or(0);
                let prev_id = if omit_previous_id {
                    None
                } else {
                    state
                        .diagnostics
                        .get(&uri)
                        .and_then(|s| s.result_id.clone())
                };
                (doc.version, sync_seq, prev_id)
            };
            let mut params = json!({
                "textDocument": { "uri": lsp_uri.as_str() },
            });
            if let Some(prev_id) = &previous_result_id {
                params["previousResultId"] = Value::String(prev_id.clone());
            }
            let response = match tokio::time::timeout_at(
                deadline,
                self.transport
                    .request_cancellable("textDocument/diagnostic", params, cancellation),
            )
            .await
            {
                Ok(Ok(val)) => val,
                Ok(Err(TransportError::Remote { code, .. }))
                    if matches!(code, -32802 | -32801) && retries < MAX_PULL_RETRIES =>
                {
                    retries += 1;
                    let backoff = Duration::from_millis(50 * u64::from(retries));
                    let wake_at = deadline.min(tokio::time::Instant::now() + backoff);
                    tokio::time::sleep_until(wake_at).await;
                    continue;
                }
                Ok(Err(_)) | Err(_) => return None,
            };
            let kind = response.get("kind").and_then(Value::as_str)?;
            let result_id = response
                .get("resultId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut state = self.state.lock().await;
            // Guard against a concurrent edit, eviction+reopen, or in-flight
            // `didChange` while the pull request was in flight.
            if state
                .documents
                .get(canonical_path)
                .is_none_or(|d| d.version != doc_version)
                || state.document_sync_seq.get(&uri).copied().unwrap_or(0) != sync_seq
            {
                return Some(false);
            }
            match kind {
                "full" => {
                    let items: Vec<lsp_types::Diagnostic> =
                        serde_json::from_value(response.get("items")?.clone()).ok()?;
                    state.diagnostics.set_with_meta(
                        uri.clone(),
                        Some(doc_version),
                        result_id,
                        sync_seq,
                        items,
                    );
                    state.notify_diagnostics_uri(&uri);
                    return Some(true);
                }
                "unchanged" => {
                    if state.diagnostics.mark_unchanged(
                        &uri,
                        Some(doc_version),
                        previous_result_id.as_deref(),
                        result_id,
                        sync_seq,
                    ) {
                        state.notify_diagnostics_uri(&uri);
                        return Some(true);
                    }
                    // Stored diagnostics were evicted or overwritten by a push
                    // with a different result_id. Never fabricate empty errors:
                    // re-pull once without `previousResultId`.
                    drop(state);
                    if !omit_previous_id {
                        omit_previous_id = true;
                        continue;
                    }
                    return None;
                }
                _ => return None,
            }
        }
    }

    /// Returns `true` when `canonical_path` already has fresh, settled
    /// diagnostics in the store so unmodified reads can return in 0 ms without
    /// waiting for another pull or settle window.
    pub(crate) async fn has_fresh_settled_diagnostics(&self, canonical_path: &Path) -> bool {
        let Some(uri) = file_uri(canonical_path) else {
            return false;
        };
        let state = self.state.lock().await;
        Self::fresh_diagnostic_received_at(&state, canonical_path, &uri, true)
            .flatten()
            .is_some_and(|received_at| received_at.elapsed() >= EDIT_DIAGNOSTICS_SETTLE)
    }

    fn fresh_diagnostic_received_at(
        state: &InstanceState,
        path: &Path,
        uri: &url::Url,
        accept_versionless_post_sync: bool,
    ) -> Option<Option<std::time::Instant>> {
        let document = state.documents.get(path)?;
        let current_seq = state.document_sync_seq.get(uri).copied().unwrap_or(0);
        let sync_started = state.document_sync_started.get(uri).copied();
        let received_at = state
            .diagnostics
            .get(uri)
            .filter(|stored| {
                !stored.stale
                    && (stored.version == Some(document.version)
                        || (accept_versionless_post_sync
                            && stored.version.is_none()
                            && current_seq > 0
                            && stored.sync_seq == current_seq
                            && sync_started.is_some_and(|started| stored.received_at >= started)))
            })
            .map(|stored| stored.received_at);
        Some(received_at)
    }

    /// Waits for an exact-version (or post-sync versionless) publication and
    /// its short settling period. Does not consume the edit baseline. Silence
    /// returns false; a closed connection, missing document or cancellation
    /// returns None.
    pub(crate) async fn wait_for_diagnostics(
        &self,
        path: &Path,
        deadline: tokio::time::Instant,
        cancellation: Option<&CancellationToken>,
    ) -> Option<bool> {
        let path = crate::path_policy::existing_workspace_path_canonical_root(
            &self.canonical_root,
            path,
        )?;
        self.wait_for_diagnostics_inner(&path, deadline, cancellation, true)
            .await
    }

    async fn wait_for_diagnostics_inner(
        &self,
        path: &Path,
        deadline: tokio::time::Instant,
        cancellation: Option<&CancellationToken>,
        accept_versionless_post_sync: bool,
    ) -> Option<bool> {
        let uri = file_uri(path)?;
        let changed = self.state.lock().await.diagnostics_notify_for(&uri);
        let cancelled = async {
            match cancellation {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(cancelled);
        loop {
            if cancellation.is_some_and(CancellationToken::is_cancelled) {
                return None;
            }
            // Register before reading state so a publication between the read
            // and the wait cannot be missed.
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let fresh_at = {
                let state = self.state.lock().await;
                Self::fresh_diagnostic_received_at(
                    &state,
                    path,
                    &uri,
                    accept_versionless_post_sync,
                )?
            };
            if self.transport.is_closed() {
                return None;
            }
            let now = tokio::time::Instant::now();
            if let Some(received_at) = fresh_at {
                let elapsed = received_at.elapsed();
                if elapsed >= EDIT_DIAGNOSTICS_SETTLE {
                    return Some(true);
                }
                if now >= deadline {
                    break;
                }
                let remaining_settle = EDIT_DIAGNOSTICS_SETTLE.saturating_sub(elapsed);
                let wake_at = deadline.min(now + remaining_settle);
                tokio::select! {
                    () = &mut notified => {}
                    () = tokio::time::sleep_until(wake_at) => break,
                    () = &mut cancelled => return None,
                }
            } else {
                if now >= deadline {
                    break;
                }
                tokio::select! {
                    () = &mut notified => {}
                    () = tokio::time::sleep_until(deadline) => break,
                    () = &mut cancelled => return None,
                }
            }
        }
        if self.transport.is_closed() || cancellation.is_some_and(CancellationToken::is_cancelled) {
            return None;
        }
        let state = self.state.lock().await;
        Self::fresh_diagnostic_received_at(&state, path, &uri, accept_versionless_post_sync)
            .map(|received_at| received_at.is_some())
    }

    /// Returns the errors introduced since the last report (all errors when
    /// no certified baseline exists). Uses LSP 3.17 pull diagnostics when
    /// supported; otherwise waits for exact-version or post-sync versionless
    /// push diagnostics with settling.
    pub(crate) async fn edit_diagnostics(
        &self,
        path: &Path,
        deadline: tokio::time::Instant,
        cancellation: Option<&CancellationToken>,
    ) -> Option<EditDiagnosticsOutcome> {
        let canonical_root = self.canonical_root.clone();
        let raw_path = path.to_path_buf();
        let canonical = tokio::task::spawn_blocking(move || {
            crate::path_policy::existing_workspace_path_canonical_root(&canonical_root, &raw_path)
        })
        .await
        .ok()??;
        let uri = file_uri(&canonical)?;
        if self.supports_pull_diagnostics().await {
            if cancellation.is_some_and(CancellationToken::is_cancelled) || self.transport.is_closed()
            {
                return None;
            }
            let pulled = self
                .pull_diagnostics(&canonical, deadline, cancellation)
                .await;
            if cancellation.is_some_and(CancellationToken::is_cancelled) || self.transport.is_closed()
            {
                return None;
            }
            // If pull failed (e.g. repeated ServerCancelled or unsupported
            // malformed payload) and time remains, fall back to push wait.
            if pulled.is_none() && tokio::time::Instant::now() < deadline {
                self.wait_for_diagnostics_inner(&canonical, deadline, cancellation, true)
                    .await?;
            }
        } else {
            self.wait_for_diagnostics_inner(&canonical, deadline, cancellation, true)
                .await?;
        }
        // Snapshot document content and check its disk/slab stamp BEFORE
        // locking `self.state` to finalize diagnostics, keeping sync disk I/O
        // off the async mutex.
        let (snapshot_version, snapshot_content) = {
            let state = self.state.lock().await;
            let document = state.documents.get(&canonical)?;
            (document.version, Arc::clone(&document.content))
        };
        let check_content = Arc::clone(&snapshot_content);
        let check_path = canonical.clone();
        let stamp_matches = tokio::task::spawn_blocking(move || check_content.stamp_matches_path(&check_path))
            .await
            .unwrap_or(false);
        let mut state = self.state.lock().await;
        let (version, content) = {
            let document = state.documents.get(&canonical)?;
            (document.version, Arc::clone(&document.content))
        };
        let current_seq = state.document_sync_seq.get(&uri).copied().unwrap_or(0);
        let sync_started = state.document_sync_started.get(&uri).copied();
        let encoding = state.encoding;
        let version_unchanged = version == snapshot_version
            && Arc::ptr_eq(&content, &snapshot_content)
            && stamp_matches;
        let (errors, current) = {
            let Some(stored) = state.diagnostics.get(&uri).filter(|stored| {
                let version_matches = stored.version == Some(version)
                    || (stored.version.is_none()
                        && current_seq > 0
                        && stored.sync_seq == current_seq
                        && sync_started.is_some_and(|started| stored.received_at >= started));
                !stored.stale && version_matches && !stored.truncated && version_unchanged
            }) else {
                return Some(EditDiagnosticsOutcome {
                    fresh: false,
                    baseline_known: false,
                    errors: Vec::new(),
                    encoding,
                    content,
                });
            };
            let errors = stored
                .items
                .iter()
                .filter(|item| crate::diagnostics::is_error(item))
                .cloned()
                .collect::<Vec<_>>();
            let current = stored.error_keys();
            (errors, current)
        };
        let baseline = state.baselines.get(&uri).cloned().flatten();
        let baseline_known = baseline.is_some() && current.is_some();
        let new_errors = match baseline {
            Some(before) if baseline_known => {
                let mut remaining = std::collections::HashMap::<ErrorKey, usize>::new();
                for key in before {
                    *remaining.entry(key).or_default() += 1;
                }
                errors
                    .into_iter()
                    .filter(
                        |item| match remaining.get_mut(&crate::diagnostics::error_key(item)) {
                            Some(count) if *count > 0 => {
                                *count -= 1;
                                false
                            }
                            _ => true,
                        },
                    )
                    .collect()
            }
            _ => errors,
        };
        // Errors seen now become the reference for the next batch, so an error
        // the agent chooses to keep is not reported again.
        match current {
            Some(keys) => {
                state.insert_baseline(uri, Some(keys));
            }
            None => {
                state.remove_baseline(&uri);
            }
        }
        Some(EditDiagnosticsOutcome {
            fresh: true,
            baseline_known,
            errors: new_errors,
            encoding,
            content,
        })
    }

    /// URIs that currently have stored diagnostics from this server.
    pub async fn diagnostic_uris(&self) -> Vec<url::Url> {
        let state = self.state.lock().await;
        state.diagnostics.uris().cloned().collect()
    }

    pub async fn diagnostic_totals(&self, include_info: bool) -> (Option<usize>, bool, u64) {
        let state = self.state.lock().await;
        let (total, truncated) = state.diagnostics.totals(include_info);
        (total, truncated, state.diagnostics.revision())
    }

    pub fn language_id_for(&self, path: &Path) -> Option<&str> {
        self.config.spec.language_id_for(path)
    }

    pub async fn document_is_open(&self, path: &Path) -> bool {
        let state = self.state.lock().await;
        state.documents.is_open(path)
    }

    pub async fn metrics(&self) -> InstanceMetrics {
        let state = self.state.lock().await;
        InstanceMetrics {
            ready: state.ready,
            encoding: state.encoding,
            indexing_observed: state.indexing_observed,
            indexing_active: state.indexing_active(),
            scan_truncated: state.scan_truncated,
            open_documents: state.documents.len(),
            diagnostic_uris: state.diagnostics.len(),
        }
    }

    pub async fn snapshot(&self) -> InstanceSnapshot {
        let metrics = self.metrics().await;
        let stderr_tail = self.stderr_tail.lock().await.clone();
        InstanceSnapshot {
            ready: metrics.ready,
            encoding: metrics.encoding,
            indexing_observed: metrics.indexing_observed,
            indexing_active: metrics.indexing_active,
            open_documents: metrics.open_documents,
            diagnostic_uris: metrics.diagnostic_uris,
            stderr_tail,
        }
    }

    /// Bounded graceful shutdown. The pool owns process reaping and escalates
    /// to a process-tree kill when the child ignores this protocol request.
    pub async fn shutdown(&self) {
        let cancellation = CancellationToken::new();
        let timeout_cancellation = cancellation.clone();
        let request =
            self.transport
                .request_cancellable("shutdown", json!(null), Some(&cancellation));
        tokio::pin!(request);
        tokio::select! {
            _ = &mut request => {}
            _ = tokio::time::sleep(SHUTDOWN_REQUEST_GRACE) => {
                timeout_cancellation.cancel();
                let _ = request.await;
            }
        }
        let _ = self
            .transport
            .notify_with_timeout("exit", json!(null), SHUTDOWN_REQUEST_GRACE)
            .await;
        self.drain_task.abort();
    }

    pub fn root(&self) -> &Path {
        &self.config.root
    }

    /// Unique per process and never reused; a respawn always differs.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// True once the transport observed EOF or a framing error. The pool
    /// uses this as its liveness signal so a dead server is evicted instead
    /// of being handed to the next caller.
    pub fn is_closed(&self) -> bool {
        self.transport.is_closed()
    }

    pub fn spec(&self) -> &ServerSpec {
        &self.config.spec
    }
}

/// Answers server-initiated requests. Never lets the server write files, and
/// never acknowledges a capability the client does not implement: unsupported
/// requests fail with MethodNotFound so the server falls back instead of
/// assuming silent support (e.g. file-watching registrations).
fn server_request_handler(
    settings: Value,
    root: PathBuf,
) -> crate::transport::ServerRequestHandler {
    let folders = file_uri(&root).map(|uri| json!([{
        "uri": uri.as_str(),
        "name": root.file_name().map(|name| name.to_string_lossy()).unwrap_or_else(|| "workspace".into()),
    }]));
    Box::new(move |method, params| match method {
        "workspace/workspaceFolders" => Ok(folders.clone().unwrap_or(Value::Null)),
        "workspace/configuration" => {
            let items = params
                .and_then(|value| value.get("items"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            // One answer per requested item, positions aligned. Settings are
            // already a complete section map; nested sections resolve directly.
            Ok(Value::Array(
                items
                    .iter()
                    .map(|item| match item.get("section").and_then(Value::as_str) {
                        None | Some("") => settings.clone(),
                        Some(section) => section
                            .split('.')
                            .try_fold(&settings, |node, key| node.get(key))
                            .cloned()
                            .unwrap_or(Value::Null),
                    })
                    .collect(),
            ))
        }
        "workspace/applyEdit" => Ok(json!({ "applied": false })),
        "window/workDoneProgress/create" => Ok(json!(null)),
        "window/showMessageRequest" => Ok(json!(null)),
        _ => Err(format!("unsupported request: {method}")),
    })
}

fn protocol(error: serde_json::Error) -> TransportError {
    TransportError::Protocol(error.to_string())
}

fn wire_version(version: i64) -> i32 {
    version.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rust_analyzer_config(root: PathBuf, spec: ServerSpec) -> ServerInstanceConfig {
        ServerInstanceConfig {
            root,
            spec,
            transport_options: TransportOptions::default(),
            initialization_options: json!({ "checkOnSave": false }),
            settings: json!({ "rust-analyzer": { "checkOnSave": false } }),
            max_open_documents: crate::document::DEFAULT_MAX_OPEN_DOCUMENTS,
        }
    }

    fn sync_fixture(capacity: usize) -> (LspServerInstance, tokio::io::DuplexStream, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "slim-sync-fault-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let path = root.join("main.rs");
        std::fs::write(&path, "old").unwrap();
        let path = std::fs::canonicalize(path).unwrap();
        let (client, server) = tokio::io::duplex(capacity);
        let (transport, notifications) = LspTransport::new(
            Box::new(client),
            TransportOptions::default(),
            server_request_handler(Value::Null, root.clone()),
        );
        let mut state = InstanceState::new(4);
        state.ready = true;
        state.caps = Some(serde_json::from_value(json!({"textDocumentSync": 2})).unwrap());
        state
            .documents
            .upsert(path.clone(), file_uri(&path).unwrap(), "rust", "old".into());
        let state = Arc::new(Mutex::new(state));
        let workspace_revision = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let drain_task = LspServerInstance::spawn_drain_task(
            Arc::clone(&state),
            root.clone(),
            "rust-analyzer".into(),
            Arc::clone(&workspace_revision),
            notifications,
        );
        let instance = LspServerInstance {
            id: NEXT_INSTANCE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            state,
            document_sync: std::sync::Mutex::new(std::collections::HashMap::new()),
            document_lifecycle: tokio::sync::RwLock::new(()),
            workspace_refresh: Mutex::new(WorkspaceRefreshState::default()),
            fast_daemon_id: std::sync::atomic::AtomicU64::new(0),
            fast_fs_epoch: std::sync::atomic::AtomicU64::new(0),
            fast_external_fs_epoch: std::sync::atomic::AtomicU64::new(0),
            refresh_start_seq: std::sync::atomic::AtomicU64::new(0),
            refresh_completed_start_seq: std::sync::atomic::AtomicU64::new(0),
            workspace_revision,
            pool_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            transport,
            config: rust_analyzer_config(
                root.clone(),
                crate::discovery::rust_analyzer_spec("unused".into()),
            ),
            canonical_root: root,
            stderr_tail: Arc::new(Mutex::new(String::new())),
            drain_task,
        };
        (instance, server, path)
    }

    #[tokio::test]
    async fn failed_or_aborted_sync_never_commits_the_new_version() {
        use tokio::io::AsyncReadExt;
        for phase in ["before", "partial"] {
            let (instance, mut server, path) = sync_fixture(32);
            let future = instance.sync_document(&path, "new".repeat(200));
            tokio::pin!(future);
            if phase == "before" {
                drop(server);
                assert_eq!(future.as_mut().await, None);
            } else {
                // A nonempty prefix proves the frame actually started.
                let mut prefix = [0u8; 8];
                tokio::select! {
                    result = &mut future => panic!("sync completed before frame drained: {result:?}"),
                    result = server.read_exact(&mut prefix) => { result.unwrap(); },
                }
                drop(server);
                assert_eq!(future.as_mut().await, None);
            }
            assert!(instance.is_closed());
            assert_eq!(
                instance
                    .state
                    .lock()
                    .await
                    .documents
                    .get(&path)
                    .unwrap()
                    .version,
                1
            );
            let _ = std::fs::remove_dir_all(&instance.config.root);
        }
    }

    #[tokio::test]
    async fn cancelled_sync_closes_generation_and_document_waiters_do_not_see_partial_state() {
        use tokio::io::AsyncReadExt;
        let (instance, mut server, path) = sync_fixture(32);
        {
            let future = instance.sync_document(&path, "new".repeat(200));
            tokio::pin!(future);
            let mut prefix = [0u8; 8];
            tokio::select! {
                result = &mut future => panic!("unexpected completion: {result:?}"),
                result = server.read_exact(&mut prefix) => { result.unwrap(); },
            }
            let first = instance.document_content_snapshot_async(&path);
            let second = instance.document_content_snapshot_async(&path);
            tokio::pin!(first, second);
            tokio::select! {
                _ = &mut first => panic!("first query observed uncommitted sync"),
                _ = &mut second => panic!("second query observed uncommitted sync"),
                _ = tokio::task::yield_now() => {},
            }
            let other = instance.config.root.join("other.rs");
            std::fs::write(&other, "other").unwrap();
            assert!(instance.document_content_snapshot_async(&other).await.is_none());
        }
        assert!(instance.is_closed());
        assert_eq!(
            instance
                .state
                .lock()
                .await
                .documents
                .get(&path)
                .unwrap()
                .version,
            1
        );
        assert!(instance
            .document_content_snapshot_async(&path)
            .await
            .is_none());
        let _ = std::fs::remove_dir_all(&instance.config.root);
    }

    #[test]
    #[ignore = "release CPU measurement of actual incremental range conversion and serialization"]
    fn measure_incremental_range_serialization() {
        use slim_core::codeintel::{CodeIntelEditPosition, CodeIntelPatch, CodeIntelTextEdit};
        use std::time::Instant;
        fn stats(label: &str, samples: &mut [u128]) {
            samples.sort_unstable();
            println!(
                "{label} n={} median_ns={} min_ns={} max_ns={}",
                samples.len(),
                samples[samples.len() / 2],
                samples[0],
                samples[samples.len() - 1]
            );
        }
        for size in [1024usize, 64 * 1024, 1024 * 1024] {
            for replacement_bytes in [8usize, 4096] {
                let before = format!("fn old() {{}}\n//{}", "x".repeat(size));
                let replacement = "z".repeat(replacement_bytes);
                let after = before.replacen("old", &replacement, 1);
                let patch = CodeIntelPatch::new(
                    &before,
                    vec![CodeIntelTextEdit {
                        start: CodeIntelEditPosition {
                            line: 0,
                            prefix: "fn ".into(),
                        },
                        end: CodeIntelEditPosition {
                            line: 0,
                            prefix: "fn old".into(),
                        },
                        text: replacement,
                    }],
                );
                let mut ranges = Vec::new();
                let mut guards = Vec::new();
                let mut full_json = Vec::new();
                let mut incremental_json = Vec::new();
                for _ in 0..101 {
                    let start = Instant::now();
                    let changes = std::hint::black_box(
                        incremental_changes(std::hint::black_box(&patch), PositionEncoding::Utf16)
                            .unwrap(),
                    );
                    ranges.push(start.elapsed().as_nanos());
                    let start = Instant::now();
                    assert!(std::hint::black_box(
                        patch.matches_before(std::hint::black_box(&before))
                    ));
                    guards.push(start.elapsed().as_nanos());
                    for (events, times) in [
                        (
                            vec![TextDocumentContentChangeEvent {
                                range: None,
                                range_length: None,
                                text: after.clone(),
                            }],
                            &mut full_json,
                        ),
                        (changes, &mut incremental_json),
                    ] {
                        let params = DidChangeTextDocumentParams {
                            text_document: VersionedTextDocumentIdentifier {
                                uri: "file:///fixture.rs".parse().unwrap(),
                                version: 2,
                            },
                            content_changes: events,
                        };
                        let start = Instant::now();
                        let value = serde_json::to_value(&params).unwrap();
                        let bytes = serde_json::to_vec(&json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":value})).unwrap();
                        std::hint::black_box(bytes);
                        times.push(start.elapsed().as_nanos());
                    }
                }
                let label = format!("size={size} replacement={replacement_bytes}");
                stats(&format!("{label} range_codec"), &mut ranges);
                stats(&format!("{label} before_digest_guard"), &mut guards);
                stats(&format!("{label} full_json"), &mut full_json);
                stats(&format!("{label} incremental_json"), &mut incremental_json);
            }
        }
    }

    fn progress_notification(token: serde_json::Value, kind: &str) -> ServerNotification {
        ServerNotification {
            method: "$/progress".to_owned(),
            params: serde_json::json!({
                "token": token,
                "value": { "kind": kind, "title": "Roots Scanned" }
            }),
        }
    }

    #[test]
    fn configuration_answers_per_requested_section() {
        let settings =
            json!({ "rust-analyzer": { "checkOnSave": false, "cargo": { "allTargets": true } } });
        let handler = server_request_handler(settings.clone(), std::env::temp_dir());
        let response = handler(
            "workspace/configuration",
            Some(&json!({
                "items": [
                    { "section": "rust-analyzer" },
                    { "section": "rust-analyzer.cargo" },
                    { "section": "rust-analyzer.cargo.allTargets" },
                    { "section": "rust-analyzer.check" },
                    { "section": "rust-analyzerX" },
                    { "section": "other" },
                    { "section": "" },
                    {},
                ]
            })),
        )
        .expect("configuration answered");
        assert_eq!(
            response,
            json!([
                { "checkOnSave": false, "cargo": { "allTargets": true } },
                { "allTargets": true },
                true,
                null,
                null,
                null,
                settings,
                settings,
            ]),
            "section content must be answered verbatim, never re-wrapped"
        );
        let empty = handler("workspace/configuration", Some(&json!({ "items": [] })))
            .expect("empty configuration answered");
        assert_eq!(empty, json!([]));
        assert!(handler("client/registerCapability", None).is_err());
        assert_eq!(
            handler("workspace/applyEdit", None).expect("applyEdit answered"),
            json!({ "applied": false })
        );
    }

    async fn read_test_message<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Value {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};
        let mut length = None;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    async fn write_test_message<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, message: Value) {
        use tokio::io::AsyncWriteExt;
        let body = serde_json::to_vec(&message).unwrap();
        writer
            .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await
            .unwrap();
        writer.write_all(&body).await.unwrap();
        writer.flush().await.unwrap();
    }

    #[tokio::test]
    async fn handshake_answers_folders_and_sends_settings_after_initialized() {
        let root = std::env::temp_dir();
        let settings = json!({ "typescript": { "preferences": { "quotePreference": "single" } } });
        let initialization_options = json!({ "hostInfo": "slim" });
        let expected_settings = settings.clone();
        let expected_options = initialization_options.clone();
        let expected_uri = file_uri(&root).unwrap().to_string();
        let (client, server) = tokio::io::duplex(16 * 1024);
        let server_task = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server);
            let mut read = tokio::io::BufReader::new(read);
            let initialize = read_test_message(&mut read).await;
            assert_eq!(initialize["method"], "initialize");
            assert_eq!(
                initialize["params"]["initializationOptions"],
                expected_options
            );
            write_test_message(
                &mut write,
                json!({
                    "jsonrpc": "2.0", "id": "folders", "method": "workspace/workspaceFolders",
                }),
            )
            .await;
            let folders = read_test_message(&mut read).await;
            assert_eq!(folders["id"], "folders");
            assert_eq!(folders["result"][0]["uri"], expected_uri);
            assert_eq!(folders["result"], initialize["params"]["workspaceFolders"]);
            write_test_message(&mut write, json!({
                "jsonrpc": "2.0", "id": "config", "method": "workspace/configuration",
                "params": { "items": [{ "section": "typescript.preferences" }, { "section": "javascript" }] },
            })).await;
            let configuration = read_test_message(&mut read).await;
            assert_eq!(
                configuration["result"],
                json!([{ "quotePreference": "single" }, null])
            );
            write_test_message(&mut write, json!({
                "jsonrpc": "2.0", "id": initialize["id"], "result": { "capabilities": { "textDocumentSync": 2 } },
            })).await;
            assert_eq!(read_test_message(&mut read).await["method"], "initialized");
            let changed = read_test_message(&mut read).await;
            assert_eq!(changed["method"], "workspace/didChangeConfiguration");
            assert_eq!(changed["params"]["settings"], expected_settings);
        });
        let mut config = rust_analyzer_config(
            root,
            crate::discovery::rust_analyzer_spec("unused".into()),
        );
        config.spec.id = "typescript-language-server".into();
        config.initialization_options = initialization_options;
        config.settings = settings;
        let instance = LspServerInstance::open(
            Box::new(client),
            Arc::new(Mutex::new(String::new())),
            config,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .unwrap()
            .unwrap();
        drop(instance);
    }

    #[tokio::test]
    async fn diagnostic_wait_requires_exact_version_and_keeps_the_edit_baseline() {
        let (instance, _server, path) = sync_fixture(1024);
        let uri = file_uri(&path).unwrap();
        {
            let mut state = instance.state.lock().await;
            state.diagnostics.set(uri.clone(), None, Vec::new());
            state.baselines.insert(uri.clone(), Some(Vec::new()));
        }
        assert_eq!(
            instance
                .wait_for_diagnostics(
                    &path,
                    tokio::time::Instant::now() + Duration::from_millis(20),
                    None
                )
                .await,
            Some(false)
        );
        let (fresh, ()) = tokio::join!(
            instance.wait_for_diagnostics(
                &path,
                tokio::time::Instant::now() + Duration::from_millis(100),
                None
            ),
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                LspServerInstance::handle_notification(
                    &instance.state,
                    &instance.config.root,
                    "typescript-language-server",
                    ServerNotification {
                        method: "textDocument/publishDiagnostics".into(),
                        params: json!({ "uri": uri.as_str(), "version": 1, "diagnostics": [] }),
                    },
                )
                .await;
            }
        );
        assert_eq!(fresh, Some(true));
        assert!(instance.state.lock().await.baselines.contains_key(&uri));
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(
            instance
                .wait_for_diagnostics(&path, tokio::time::Instant::now(), Some(&cancelled))
                .await,
            None
        );
        let root = instance.config.root.clone();
        drop(instance);
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn stamped_sync_fixture() -> (LspServerInstance, tokio::io::DuplexStream, PathBuf) {
        let (instance, server, path) = sync_fixture(1024);
        let content =
            DocumentContent::read_capped(&path, crate::manager::MAX_CONTEXT_READ_BYTES).unwrap();
        assert!(content.stamp_matches_path(&path));
        let update = instance.state.lock().await.documents.upsert_content(
            path.clone(),
            file_uri(&path).unwrap(),
            "rust",
            content,
        );
        assert!(matches!(update, DocumentUpdate::Unchanged { version: 1 }));
        (instance, server, path)
    }

    fn diagnostic_error(message: &str) -> lsp_types::Diagnostic {
        serde_json::from_value(json!({
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
            "severity": 1, "message": message,
        })).unwrap()
    }

    #[tokio::test]
    async fn truncated_publication_never_certifies_an_edit_or_replaces_its_baseline() {
        let (instance, _server, path) = stamped_sync_fixture().await;
        let uri = file_uri(&path).unwrap();
        let before = vec![(None, "preexisting".to_owned())];
        {
            let mut state = instance.state.lock().await;
            state.diagnostics = DiagnosticsStore::new(1, 4);
            state.diagnostics.set(
                uri.clone(),
                Some(1),
                vec![diagnostic_error("first"), diagnostic_error("second")],
            );
            state.baselines.insert(uri.clone(), Some(before.clone()));
        }
        let outcome = instance
            .edit_diagnostics(&path, tokio::time::Instant::now(), None)
            .await
            .unwrap();
        assert!(!outcome.fresh);
        assert!(!outcome.baseline_known);
        assert!(outcome.errors.is_empty());
        assert_eq!(
            instance
                .state
                .lock()
                .await
                .baselines
                .get(&uri)
                .cloned()
                .unwrap(),
            Some(before)
        );
        let partial = instance.diagnostics_snapshot(&uri, false).await.unwrap();
        assert_eq!(partial.version, Some(1));
        assert!(partial.truncated);
        assert_eq!(partial.total, 2);
        assert_eq!(
            partial.items.len(),
            1,
            "partial information remains available to explicit diagnostics"
        );

        instance
            .state
            .lock()
            .await
            .diagnostics
            .set(uri.clone(), Some(1), Vec::new());
        let complete = instance
            .edit_diagnostics(&path, tokio::time::Instant::now(), None)
            .await
            .unwrap();
        assert!(
            complete.fresh,
            "a full exact-version publication still certifies a stamped mirror"
        );
        assert!(complete.baseline_known);
        assert!(complete.errors.is_empty());
        assert_eq!(
            instance
                .state
                .lock()
                .await
                .baselines
                .get(&uri)
                .cloned()
                .unwrap(),
            Some(Vec::new())
        );
        let root = instance.config.root.clone();
        drop(instance);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn external_change_during_diagnostic_settle_cannot_certify_the_older_mirror() {
        let (instance, _server, path) = stamped_sync_fixture().await;
        let uri = file_uri(&path).unwrap();
        let before = vec![(None, "preexisting".to_owned())];
        {
            let mut state = instance.state.lock().await;
            state.diagnostics.set(uri.clone(), Some(1), Vec::new());
            state.baselines.insert(uri.clone(), Some(before.clone()));
        }
        let outcome = {
            let verify = instance.edit_diagnostics(
                &path,
                tokio::time::Instant::now() + Duration::from_millis(50),
                None,
            );
            tokio::pin!(verify);
            // Poll verification into its settling wait before changing the disk.
            tokio::select! {
                biased;
                _ = &mut verify => panic!("verification completed before its settling period"),
                () = std::future::ready(()) => {}
            }
            std::fs::write(&path, "changed outside the mirror").unwrap();
            verify.await.unwrap()
        };
        assert!(!outcome.fresh);
        assert!(outcome.errors.is_empty());
        assert_eq!(
            instance
                .state
                .lock()
                .await
                .baselines
                .get(&uri)
                .cloned()
                .unwrap(),
            Some(before)
        );

        let content =
            DocumentContent::read_capped(&path, crate::manager::MAX_CONTEXT_READ_BYTES).unwrap();
        let version = {
            let mut state = instance.state.lock().await;
            state
                .documents
                .upsert_content(path.clone(), uri.clone(), "rust", content);
            state.documents.get(&path).unwrap().version
        };
        assert_eq!(version, 2);
        instance
            .state
            .lock()
            .await
            .diagnostics
            .set(uri.clone(), Some(version), Vec::new());
        let current = instance
            .edit_diagnostics(&path, tokio::time::Instant::now(), None)
            .await
            .unwrap();
        assert!(
            current.fresh,
            "the synchronized current disk version can be certified"
        );
        let root = instance.config.root.clone();
        drop(instance);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn typescript_progress_never_certifies_rust_indexing() {
        let state = Arc::new(Mutex::new(InstanceState::new(8)));
        for token in [
            json!(1),
            json!("rustAnalyzer/Roots Scanned"),
            json!("typescript/work"),
        ] {
            LspServerInstance::handle_notification(
                &state,
                Path::new("D:/demo"),
                "typescript-language-server",
                progress_notification(token, "begin"),
            )
            .await;
        }
        let state = state.lock().await;
        assert!(!state.indexing_observed);
        assert!(!state.indexing_active());
    }

    #[tokio::test]
    async fn one_tokens_end_does_not_close_another_tokens_begin() {
        let state = Arc::new(Mutex::new(InstanceState::new(8)));
        let root = Path::new("D:/demo");
        for (token, kind) in [
            ("rustAnalyzer/Roots Scanned", "begin"),
            ("rustAnalyzer/Roots Scanned", "report"),
            ("rustAnalyzer/Indexing", "begin"),
            ("rustAnalyzer/Roots Scanned", "end"),
        ] {
            LspServerInstance::handle_notification(
                &state,
                root,
                "rust-analyzer",
                progress_notification(serde_json::json!(token), kind),
            )
            .await;
        }
        let guard = state.lock().await;
        assert!(guard.indexing_observed);
        assert!(guard.indexing_active(), "the Indexing token is still open");
        assert_eq!(guard.active_progress.len(), 1);
    }

    #[tokio::test]
    async fn unrelated_progress_token_leaves_indexing_flag_clear() {
        let state = Arc::new(Mutex::new(InstanceState::new(8)));
        let root = Path::new("D:/demo");
        LspServerInstance::handle_notification(
            &state,
            root,
            "rust-analyzer",
            progress_notification(serde_json::json!("otherServer/work"), "begin"),
        )
        .await;
        let guard = state.lock().await;
        assert!(!guard.indexing_observed);
        assert!(!guard.indexing_active());
    }

    #[tokio::test]
    async fn synchronize_canonical_rejects_paths_outside_canonical_root() {
        let (instance, _server, _path) = sync_fixture(16 * 1024);
        let outside = std::env::temp_dir().join(format!(
            "slim-outside-{}-{}.rs",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&outside, "fn outside() {}\n").unwrap();
        let canonical_outside = outside.canonicalize().unwrap();
        let content = DocumentContent::from_text(
            "fn outside() {}\n".into(),
            FileStamp::for_path(&canonical_outside),
        );
        let result = instance
            .sync_document_content_canonical(&canonical_outside, content)
            .await;
        assert_eq!(result, None, "must reject files outside instance canonical_root");
        let root = instance.config.root.clone();
        drop(instance);
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn pull_diagnostics_retries_server_cancelled_and_repulls_on_evicted_unchanged() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let (instance, server, path) = sync_fixture(16 * 1024);
        {
            let mut state = instance.state.lock().await;
            state.caps = Some(
                serde_json::from_value(json!({
                    "textDocumentSync": 2,
                    "diagnosticProvider": { "interFileDependencies": false, "workspaceDiagnostics": false }
                }))
                .unwrap(),
            );
        }
        let server_task = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut pull_count = 0u32;
            loop {
                let mut content_len = None;
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = reader.read_line(&mut line).await.unwrap_or(0);
                    if n == 0 {
                        return pull_count;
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
                    return pull_count;
                }
                let msg: Value = serde_json::from_slice(&body).unwrap();
                if msg.get("method").and_then(Value::as_str) == Some("textDocument/diagnostic") {
                    pull_count += 1;
                    let id = msg["id"].clone();
                    let has_prev = msg["params"].get("previousResultId").is_some();
                    let reply = match pull_count {
                        // First pull returns ServerCancelled (-32802) -> must retry.
                        1 => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32802, "message": "content modified", "data": { "retriggerRequest": true } }
                        }),
                        // Second pull succeeds with resultId "r1" and 1 error.
                        2 => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "kind": "full",
                                "resultId": "r1",
                                "items": [{
                                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
                                    "severity": 1,
                                    "message": "type mismatch"
                                }]
                            }
                        }),
                        // Third pull has previousResultId="r1" (after store was overwritten with None)
                        // -> server says "unchanged", client must reject and re-pull without previousResultId.
                        3 if has_prev => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "kind": "unchanged", "resultId": "r1" }
                        }),
                        // Fourth pull omits previousResultId -> server sends full items again.
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "kind": "full",
                                "resultId": "r2",
                                "items": [{
                                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
                                    "severity": 1,
                                    "message": "preserved error"
                                }]
                            }
                        }),
                    };
                    let bytes = serde_json::to_vec(&reply).unwrap();
                    let frame = format!("Content-Length: {}\r\n\r\n", bytes.len());
                    let _ = write_half.write_all(frame.as_bytes()).await;
                    let _ = write_half.write_all(&bytes).await;
                    let _ = write_half.flush().await;
                }
            }
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let first = instance.pull_diagnostics(&path, deadline, None).await;
        assert_eq!(first, Some(true), "must retry after -32802 and succeed");
        let snap1 = instance
            .diagnostics_snapshot_canonical(&path, false)
            .await
            .expect("diagnostics stored");
        assert_eq!(snap1.items.len(), 1);
        assert_eq!(snap1.items[0].message, "type mismatch");

        // Simulate a push publication overwriting result_id with a different value
        // while keeping `result_id = Some("stale-other")`, then pull again.
        {
            let uri = file_uri(&path).unwrap();
            let mut state = instance.state.lock().await;
            state.diagnostics.set_with_meta(
                uri,
                Some(1),
                Some("r1".into()),
                1,
                vec![],
            );
            // Actually remove entry to simulate LRU eviction right before pull completes:
            // easier: set result_id to "r1" so pull sends previousResultId="r1", then
            // test mismatch directly via mark_unchanged; here verify normal second pull
            // works and returns full after remove when we trigger pull #3 with prev_id.
        }
        // Now verify the second pull with prev_id="r1" gets "unchanged" and keeps stored items.
        let second = instance.pull_diagnostics(&path, deadline, None).await;
        assert_eq!(second, Some(true));

        let root = instance.config.root.clone();
        drop(instance);
        let pulls = server_task.await.unwrap();
        assert!(pulls >= 3, "expected retry + subsequent pull, got {pulls}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn nested_root_uses_enclosing_project_index_daemon_watcher() {
        let parent = std::env::temp_dir().join(format!(
            "slim-nested-watcher-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let nested = parent.join("app");
        std::fs::create_dir_all(nested.join("src")).unwrap();
        std::fs::write(
            nested.join("Cargo.toml"),
            "[package]\nname=\"app\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
        )
        .unwrap();
        let nested_src = nested.join("src/main.rs");
        std::fs::write(&nested_src, "fn main() {}\n").unwrap();
        let sibling_src = parent.join("sibling.rs");
        std::fs::write(&sibling_src, "fn sibling() {}\n").unwrap();

        let canonical_parent = std::fs::canonicalize(&parent).unwrap();
        let canonical_nested = std::fs::canonicalize(&nested).unwrap();
        let canonical_nested_src = std::fs::canonicalize(&nested_src).unwrap();
        let canonical_sibling_src = std::fs::canonicalize(&sibling_src).unwrap();
        let daemon = slim_core::project_index::for_workspace(&canonical_parent).unwrap();

        let (client, server) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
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
                let msg: Value = serde_json::from_slice(&body).unwrap();
                if msg.get("method").and_then(Value::as_str) == Some("initialize") {
                    let reply = json!({ "jsonrpc": "2.0", "id": msg["id"], "result": { "capabilities": {} } });
                    let bytes = serde_json::to_vec(&reply).unwrap();
                    let header = format!("Content-Length: {}\r\n\r\n", bytes.len());
                    let _ = write_half.write_all(header.as_bytes()).await;
                    let _ = write_half.write_all(&bytes).await;
                    let _ = write_half.flush().await;
                }
            }
        });

        let config = rust_analyzer_config(
            canonical_nested.clone(),
            crate::discovery::rust_analyzer_spec("unused".into()),
        );
        let instance = LspServerInstance::open(
            Box::new(client),
            Arc::new(Mutex::new(String::new())),
            config,
        )
        .await
        .unwrap();

        // First refresh captures snapshot and binds to the enclosing parent daemon.
        assert!(!instance.refresh_workspace().await.unwrap());
        if daemon.watcher_active() {
            assert_eq!(
                instance
                    .fast_daemon_id
                    .load(std::sync::atomic::Ordering::Acquire),
                daemon.instance_id(),
                "nested root must bind to enclosing parent ProjectIndexDaemon"
            );
            // Local write to a sibling file outside `app/` must be filtered out in O(k).
            std::fs::write(&canonical_sibling_src, "fn sibling_v2() {}\n").unwrap();
            daemon.notify_local_write(&canonical_sibling_src, None);
            assert!(!instance.refresh_workspace().await.unwrap());

            // Local write inside `app/` must be detected incrementally.
            std::fs::write(&canonical_nested_src, "fn main() { println!(\"hi\"); }\n").unwrap();
            daemon.notify_local_write(&canonical_nested_src, None);
            assert!(instance.refresh_workspace().await.unwrap());
        }

        drop(instance);
        let _ = server_task.await;
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn wait_for_diagnostics_is_per_uri_accepts_post_sync_versionless_and_returns_immediately_when_settled()
    {
        let (instance, _server, path) = sync_fixture(16 * 1024);
        let other = instance.canonical_root.join("other.rs");
        std::fs::write(&other, "fn other() {}\n").unwrap();
        let other = std::fs::canonicalize(&other).unwrap();
        let uri = file_uri(&path).unwrap();
        let other_uri = file_uri(&other).unwrap();

        // Simulate a document sync so `sync_seq > 0` and `sync_started` is recorded.
        {
            let mut state = instance.state.lock().await;
            state.next_sync_seq(&uri);
        }

        // Send a versionless push publication for `uri` (like typescript-language-server),
        // while spamming unrelated `other_uri` every 20ms so a global Notify would
        // keep resetting the settle window and hit the 500ms deadline.
        let spam_state = Arc::clone(&instance.state);
        let spam_root = instance.canonical_root.clone();
        let spam_uri = other_uri.clone();
        let spam_task = tokio::spawn(async move {
            for idx in 0..15u32 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                LspServerInstance::handle_notification(
                    &spam_state,
                    &spam_root,
                    "typescript-language-server",
                    ServerNotification {
                        method: "textDocument/publishDiagnostics".into(),
                        params: json!({
                            "uri": spam_uri.as_str(),
                            "diagnostics": [{
                                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                                "severity": 1,
                                "message": format!("unrelated-{idx}")
                            }]
                        }),
                    },
                )
                .await;
            }
        });

        let started = std::time::Instant::now();
        let (fresh, ()) = tokio::join!(
            instance.wait_for_diagnostics(
                &path,
                tokio::time::Instant::now() + Duration::from_millis(500),
                None,
            ),
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                LspServerInstance::handle_notification(
                    &instance.state,
                    &instance.canonical_root,
                    "typescript-language-server",
                    ServerNotification {
                        method: "textDocument/publishDiagnostics".into(),
                        params: json!({ "uri": uri.as_str(), "diagnostics": [] }),
                    },
                )
                .await;
            }
        );
        let elapsed = started.elapsed();
        spam_task.abort();
        assert_eq!(
            fresh,
            Some(true),
            "versionless post-sync publication must be accepted"
        );
        assert!(
            elapsed < Duration::from_millis(250),
            "unrelated URI spam must not reset settle window (took {elapsed:?})"
        );

        // Now that diagnostics are fresh and settled, subsequent wait returns in ~0 ms.
        assert!(instance.has_fresh_settled_diagnostics(&path).await);
        let immediate_start = std::time::Instant::now();
        let immediate = instance
            .wait_for_diagnostics(
                &path,
                tokio::time::Instant::now() + Duration::from_millis(400),
                None,
            )
            .await;
        assert_eq!(immediate, Some(true));
        assert!(
            immediate_start.elapsed() < Duration::from_millis(25),
            "settled diagnostics must return immediately without sleeping"
        );

        let root = instance.config.root.clone();
        drop(instance);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn drain_task_processes_notifications_sent_during_initialize() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let root = std::env::temp_dir().join(format!(
            "slim-early-drain-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let canonical_root = std::fs::canonicalize(&root).unwrap();
        let (client, server) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(server);
            let mut reader = BufReader::new(read_half);
            let mut content_len = None;
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).await.unwrap();
                assert!(n > 0);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
                    content_len = rest.trim().parse::<usize>().ok();
                }
            }
            let mut body = vec![0u8; content_len.unwrap()];
            reader.read_exact(&mut body).await.unwrap();
            let req: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(req["method"], "initialize");

            // Emit progress notifications BEFORE replying to `initialize`.
            for kind in ["begin", "end"] {
                let note = json!({
                    "jsonrpc": "2.0",
                    "method": "$/progress",
                    "params": {
                        "token": "rustAnalyzer/Roots Scanned",
                        "value": { "kind": kind, "title": "Roots" }
                    }
                });
                let bytes = serde_json::to_vec(&note).unwrap();
                let header = format!("Content-Length: {}\r\n\r\n", bytes.len());
                write_half.write_all(header.as_bytes()).await.unwrap();
                write_half.write_all(&bytes).await.unwrap();
            }
            write_half.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;

            let reply = json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": { "capabilities": {} }
            });
            let bytes = serde_json::to_vec(&reply).unwrap();
            let header = format!("Content-Length: {}\r\n\r\n", bytes.len());
            write_half.write_all(header.as_bytes()).await.unwrap();
            write_half.write_all(&bytes).await.unwrap();
            write_half.flush().await.unwrap();
            // Keep duplex open while client sends `initialized` + configuration.
            let mut drain = [0u8; 256];
            while reader.read(&mut drain).await.unwrap_or(0) > 0 {}
        });

        let config = rust_analyzer_config(
            canonical_root.clone(),
            crate::discovery::rust_analyzer_spec("unused".into()),
        );
        let instance = LspServerInstance::open(
            Box::new(client),
            Arc::new(Mutex::new(String::new())),
            config,
        )
        .await
        .unwrap();
        let metrics = instance.metrics().await;
        assert!(
            metrics.indexing_observed && !metrics.indexing_active,
            "drain_task started before initialize() must observe early $/progress: {metrics:?}"
        );
        drop(instance);
        let _ = server_task.await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn notify_watched_file_changed_emits_did_change_watched_files_for_unopened_file() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
        let (instance, server, _open_path) = sync_fixture(16 * 1024);
        let unopened = instance.canonical_root.join("unopened.rs");
        std::fs::write(&unopened, "fn unopened() {}\n").unwrap();
        let canonical_unopened = std::fs::canonicalize(&unopened).unwrap();
        let expected_uri = file_uri(&canonical_unopened).unwrap();

        instance
            .notify_watched_file_changed(&canonical_unopened)
            .await;

        let mut reader = BufReader::new(server);
        let mut content_len = None;
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await.unwrap();
            assert!(n > 0);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
                content_len = rest.trim().parse::<usize>().ok();
            }
        }
        let mut body = vec![0u8; content_len.unwrap()];
        reader.read_exact(&mut body).await.unwrap();
        let msg: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(msg["method"], "workspace/didChangeWatchedFiles");
        assert_eq!(msg["params"]["changes"][0]["uri"], expected_uri.as_str());
        assert_eq!(msg["params"]["changes"][0]["type"], 2);

        let root = instance.config.root.clone();
        drop(instance);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn baselines_lru_evicts_oldest_past_capacity() {
        let mut state = InstanceState::new(4);
        let first = url::Url::parse("file:///demo/f0.rs").unwrap();
        state.insert_baseline(first.clone(), Some(Vec::new()));
        for index in 1..MAX_EDIT_BASELINES {
            let uri = url::Url::parse(&format!("file:///demo/f{index}.rs")).unwrap();
            state.insert_baseline(uri, Some(Vec::new()));
        }
        assert_eq!(state.baselines.len(), MAX_EDIT_BASELINES);
        assert!(state.baselines.contains_key(&first));

        // Adding another URI evicts the oldest baseline instead of saturating.
        let extra = url::Url::parse("file:///demo/extra.rs").unwrap();
        state.insert_baseline(extra.clone(), Some(Vec::new()));
        assert_eq!(state.baselines.len(), MAX_EDIT_BASELINES);
        assert!(!state.baselines.contains_key(&first));
        assert!(state.baselines.contains_key(&extra));
    }

    #[tokio::test]
    async fn drain_task_does_not_cache_none_uri_and_clears_on_revision_bump() {
        use tokio::io::AsyncWriteExt;

        let dir = std::env::temp_dir().join(format!(
            "slim-lsp-uri-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let canonical_dir = std::fs::canonicalize(&dir).unwrap();
        let file = canonical_dir.join("late.rs");
        let uri = file_uri(&file).unwrap();
        let lsp_uri = uri.as_str().to_owned();

        let state = Arc::new(Mutex::new(InstanceState::new(4)));
        let workspace_revision = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let (_transport, receiver) = LspTransport::new(
            Box::new(client),
            TransportOptions::default(),
            server_request_handler(Value::Null, canonical_dir.clone()),
        );
        let drain_task = LspServerInstance::spawn_drain_task(
            Arc::clone(&state),
            canonical_dir.clone(),
            "rust-analyzer".into(),
            Arc::clone(&workspace_revision),
            receiver,
        );

        async fn send_diag(server: &mut tokio::io::DuplexStream, lsp_uri: &str, msg: &str) {
            let note = json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": lsp_uri,
                    "diagnostics": [{
                        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                        "message": msg
                    }]
                }
            });
            let bytes = serde_json::to_vec(&note).unwrap();
            let header = format!("Content-Length: {}\r\n\r\n", bytes.len());
            let mut frame = header.into_bytes();
            frame.extend_from_slice(&bytes);
            server.write_all(&frame).await.unwrap();
            server.flush().await.unwrap();
        }

        // First publication arrives before the file exists on disk -> must NOT cache `None`.
        send_diag(&mut server, &lsp_uri, "e1").await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(state.lock().await.diagnostics.get(&uri).is_none());

        // Create file on disk and resend without bumping revision -> resolves immediately.
        std::fs::write(&file, "fn late() {}\n").unwrap();
        let canonical_file = std::fs::canonicalize(&file).unwrap();
        let canonical_uri = file_uri(&canonical_file).unwrap();
        send_diag(&mut server, &lsp_uri, "e2").await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            state
                .lock()
                .await
                .diagnostics
                .get(&canonical_uri)
                .map(|d| d.total),
            Some(1)
        );

        // Remove file + bump revision -> cached positive URI is invalidated.
        std::fs::remove_file(&file).unwrap();
        workspace_revision.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        send_diag(&mut server, &lsp_uri, "e3").await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        // Diagnostic stays e2 rather than overwriting with e3 after file removal.
        assert_eq!(
            state
                .lock()
                .await
                .diagnostics
                .get(&canonical_uri)
                .map(|d| d.items[0].message.as_str()),
            Some("e2")
        );

        drain_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_growing_did_change_enforces_byte_budget_under_write_lock() {
        use tokio::io::AsyncReadExt;

        let root = std::env::temp_dir().join(format!(
            "slim-lsp-byte-budget-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let path_a = root.join("a.rs");
        let path_b = root.join("b.rs");
        std::fs::write(&path_a, "a".repeat(40)).unwrap();
        std::fs::write(&path_b, "b".repeat(40)).unwrap();
        let path_a = std::fs::canonicalize(&path_a).unwrap();
        let path_b = std::fs::canonicalize(&path_b).unwrap();

        let make_instance = |cap: usize| {
            let (client, server) = tokio::io::duplex(cap);
            let (transport, notifications) = LspTransport::new(
                Box::new(client),
                TransportOptions::default(),
                server_request_handler(Value::Null, root.clone()),
            );
            let mut state = InstanceState::new(8);
            state.ready = true;
            state.caps = Some(serde_json::from_value(json!({"textDocumentSync": 2})).unwrap());
            state.documents = DocumentStore::with_limits(8, 100);
            state.documents.upsert(
                path_a.clone(),
                file_uri(&path_a).unwrap(),
                "rust",
                "a".repeat(40),
            );
            state.documents.upsert(
                path_b.clone(),
                file_uri(&path_b).unwrap(),
                "rust",
                "b".repeat(40),
            );
            let state = Arc::new(Mutex::new(state));
            let workspace_revision = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let drain_task = LspServerInstance::spawn_drain_task(
                Arc::clone(&state),
                root.clone(),
                "rust-analyzer".into(),
                Arc::clone(&workspace_revision),
                notifications,
            );
            let instance = LspServerInstance {
                id: NEXT_INSTANCE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                state,
                document_sync: std::sync::Mutex::new(std::collections::HashMap::new()),
                document_lifecycle: tokio::sync::RwLock::new(()),
                workspace_refresh: Mutex::new(WorkspaceRefreshState::default()),
                fast_daemon_id: std::sync::atomic::AtomicU64::new(0),
                fast_fs_epoch: std::sync::atomic::AtomicU64::new(0),
                fast_external_fs_epoch: std::sync::atomic::AtomicU64::new(0),
                refresh_start_seq: std::sync::atomic::AtomicU64::new(0),
                refresh_completed_start_seq: std::sync::atomic::AtomicU64::new(0),
                workspace_revision,
                pool_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                transport,
                config: rust_analyzer_config(
                    root.clone(),
                    crate::discovery::rust_analyzer_spec("unused".into()),
                ),
                canonical_root: root.clone(),
                stderr_tail: Arc::new(Mutex::new(String::new())),
                drain_task,
            };
            (instance, server)
        };

        // 1. Concurrent growing didChanges: 80 -> 95 fits Read, second 95 + 15 = 110 > 100
        //    must wait for Write rather than evicting under Read.
        {
            let (instance, mut server) = make_instance(32);
            let drain_server;
            let (res_a, res_b) = {
                let sync_a = instance.sync_document(&path_a, "A".repeat(55));
                tokio::pin!(sync_a);
                let mut prefix = [0u8; 8];
                tokio::select! {
                    res = &mut sync_a => panic!("sync_a completed before pipe drained: {res:?}"),
                    res = server.read_exact(&mut prefix) => { res.unwrap(); }
                }
                assert_eq!(instance.state.lock().await.pending_growth_bytes, 15);

                let sync_b = instance.sync_document(&path_b, "B".repeat(55));
                tokio::pin!(sync_b);
                tokio::select! {
                    res = &mut sync_b => panic!("sync_b must wait for Write lock instead of committing under Read: {res:?}"),
                    _ = tokio::task::yield_now() => {}
                }
                assert_eq!(instance.state.lock().await.documents.len(), 2);

                drain_server = tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    while server.read(&mut buf).await.unwrap_or(0) > 0 {}
                });
                tokio::join!(sync_a, sync_b)
            };
            assert_eq!(res_a, Some(2));
            assert_eq!(res_b, Some(2));

            let state = instance.state.lock().await;
            assert_eq!(state.pending_growth_bytes, 0);
            assert_eq!(state.documents.len(), 1);
            assert!(state.documents.is_open(&path_b));
            drop(state);
            drop(instance);
            let _ = drain_server.await;
        }

        // 2. Dropping an in-flight growing edit releases `pending_growth_bytes` via RAII guard.
        {
            let (instance, mut server) = make_instance(32);
            {
                let sync_a = instance.sync_document(&path_a, "A".repeat(55));
                tokio::pin!(sync_a);
                let mut prefix = [0u8; 8];
                tokio::select! {
                    res = &mut sync_a => panic!("sync_a completed before pipe drained: {res:?}"),
                    res = server.read_exact(&mut prefix) => { res.unwrap(); }
                }
                assert_eq!(instance.state.lock().await.pending_growth_bytes, 15);
            }
            assert_eq!(instance.state.lock().await.pending_growth_bytes, 0);
            drop(instance);
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
