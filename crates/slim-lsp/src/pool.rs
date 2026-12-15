//! LspProcessPool: deduplicates language-server processes across sessions and
//! queries. Keyed by (workspace root, server id, config hash), so different
//! worktrees or different configurations naturally get different processes
//! while identical requests share one warm server.
//!
//! A session or query holds a Lease. The pool only tears a server down when
//! the last lease for that key is released and the idle window elapses.
//! Boot failures are remembered with exponential backoff so a broken server is
//! not respawned in a hot loop. Startup is singleflight per PoolKey and never
//! holds the pool-state mutex while a process initializes.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;

use crate::discovery::ServerSpec;
use crate::instance::{LspServerInstance, ServerInstanceConfig};
use crate::transport::{IoBox, ReadBox, TransportError, WriteBox};

const PROCESS_EXIT_GRACE: Duration = Duration::from_secs(2);

/// Owns the direct child until it has been reaped. Every asynchronous exit
/// path takes the Child out of the Option before waiting, so Drop cannot kill a
/// PID that has already exited and potentially been reused by the OS.
struct ServerProcess {
    child: Option<tokio::process::Child>,
    pid: Option<u32>,
}

impl ServerProcess {
    fn new(child: tokio::process::Child) -> Self {
        let pid = child.id();
        Self {
            child: Some(child),
            pid,
        }
    }

    async fn wait_or_force_kill(mut self, grace: Duration) {
        if self.child.is_none() {
            return;
        }
        // Keep `self.child` populated while awaiting exit so if this future is
        // cancelled mid-wait (e.g. shutdown timeout), `Drop` still kills the
        // detached process group instead of only the direct child PID.
        let exited = {
            let child = self.child.as_mut().expect("checked is_some");
            matches!(tokio::time::timeout(grace, child.wait()).await, Ok(Ok(_)))
        };
        if exited {
            self.child = None;
            return;
        }
        terminate_process_tree(self.pid).await;
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        self.child = None;
    }

    async fn force_kill_and_wait(mut self) {
        if self.child.is_none() {
            return;
        }
        terminate_process_tree(self.pid).await;
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        self.child = None;
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        if self.child.is_none() {
            return;
        }
        if let Some(pid) = self.pid.filter(|pid| *pid != 0) {
            crate::process::kill_process_tree(pid);
        }
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
    }
}

/// Asks the server to shut down, then reaps its process, force-killing it
/// after the grace period.
async fn stop_server(instance: &LspServerInstance, process: Option<ServerProcess>) {
    instance.shutdown().await;
    if let Some(process) = process {
        process.wait_or_force_kill(PROCESS_EXIT_GRACE).await;
    }
}

async fn terminate_process_tree(pid: Option<u32>) {
    let Some(pid) = pid.filter(|pid| *pid != 0) else {
        return;
    };
    #[cfg(unix)]
    {
        crate::process::kill_process_tree(pid);
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::task::spawn_blocking(move || crate::process::kill_process_tree(pid)).await;
    }
}

pub(crate) enum SpawnedIo {
    Combined(IoBox),
    Split(ReadBox, WriteBox),
}

/// Result of a process spawn: the io pair, a shared bounded stderr tail and
/// the direct child handle used for graceful shutdown and final reaping.
pub struct SpawnedServer {
    pub(crate) io: SpawnedIo,
    pub stderr_tail: Arc<Mutex<String>>,
    pub process: Option<tokio::process::Child>,
    /// Stdio reader retained so failed startup can drain stderr after reaping.
    pub stderr_capture: Option<JoinHandle<()>>,
}

/// Combined transport parts returned by [`SpawnedServer::into_combined_parts`]
/// for test-only byte-level wire wrappers.
pub type SpawnedTransportParts = (
    IoBox,
    Arc<Mutex<String>>,
    Option<tokio::process::Child>,
    Option<JoinHandle<()>>,
);

impl SpawnedServer {
    pub fn new(
        io: IoBox,
        stderr_tail: Arc<Mutex<String>>,
        process: Option<tokio::process::Child>,
    ) -> Self {
        Self {
            io: SpawnedIo::Combined(io),
            stderr_tail,
            process,
            stderr_capture: None,
        }
    }

    /// Constructs a spawned server from independent reader/writer halves so
    /// production stdio pipes avoid `tokio::io::split` BiLock overhead.
    pub fn from_split(
        reader: ReadBox,
        writer: WriteBox,
        stderr_tail: Arc<Mutex<String>>,
        process: Option<tokio::process::Child>,
    ) -> Self {
        Self {
            io: SpawnedIo::Split(reader, writer),
            stderr_tail,
            process,
            stderr_capture: None,
        }
    }

    /// Combines the underlying transport into a single [`IoBox`] for test-only
    /// wire wrappers (such as byte-level tracing factories).
    pub fn into_combined_parts(self) -> SpawnedTransportParts {
        struct SplitBoxPair {
            reader: ReadBox,
            writer: WriteBox,
        }
        impl tokio::io::AsyncRead for SplitBoxPair {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::pin::Pin::new(&mut self.reader).poll_read(cx, buf)
            }
        }
        impl tokio::io::AsyncWrite for SplitBoxPair {
            fn poll_write(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                buf: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                std::pin::Pin::new(&mut self.writer).poll_write(cx, buf)
            }
            fn poll_flush(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::pin::Pin::new(&mut self.writer).poll_flush(cx)
            }
            fn poll_shutdown(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::pin::Pin::new(&mut self.writer).poll_shutdown(cx)
            }
        }
        let io: IoBox = match self.io {
            SpawnedIo::Combined(io) => io,
            SpawnedIo::Split(reader, writer) => Box::new(SplitBoxPair { reader, writer }),
        };
        (io, self.stderr_tail, self.process, self.stderr_capture)
    }
}

/// Abstraction over process spawning so focused tests can still inject a
/// duplex transport while integration tests and production use real stdio.
/// The workspace root is passed through so the server starts with its
/// working directory inside the project it serves.
pub trait ProcessFactory: Send + Sync {
    fn spawn(&self, spec: &ServerSpec, root: &Path) -> Result<SpawnedServer, String>;
}

/// Spawns real language-server binaries with stdio piped.
pub struct StdioProcessFactory;

fn reap_failed_spawn(child: tokio::process::Child) {
    drop(tokio::spawn(async move {
        ServerProcess::new(child).force_kill_and_wait().await;
    }));
}

impl ProcessFactory for StdioProcessFactory {
    fn spawn(&self, spec: &ServerSpec, root: &Path) -> Result<SpawnedServer, String> {
        let mut command = tokio::process::Command::new(&spec.command);
        // Detach the server into its own process group so the Unix kill path
        // below reaches cargo/build-script grandchildren too (and a terminal
        // SIGINT no longer takes the server down with the parent).
        #[cfg(unix)]
        command.process_group(0);
        command
            .args(&spec.args)
            .current_dir(root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|error| format!("failed to spawn {}: {error}", spec.command))?;
        let stdin = match child.stdin.take() {
            Some(stdin) => stdin,
            None => {
                reap_failed_spawn(child);
                return Err("child stdin unavailable".to_owned());
            }
        };
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                reap_failed_spawn(child);
                return Err("child stdout unavailable".to_owned());
            }
        };
        let stderr = match child.stderr.take() {
            Some(stderr) => stderr,
            None => {
                reap_failed_spawn(child);
                return Err("child stderr unavailable".to_owned());
            }
        };
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let tail = stderr_tail.clone();
        let stderr_capture = tokio::spawn(async move {
            crate::process::capture_stderr_tail(stderr, tail).await;
        });
        let mut spawned =
            SpawnedServer::from_split(Box::new(stdout), Box::new(stdin), stderr_tail, Some(child));
        spawned.stderr_capture = Some(stderr_capture);
        Ok(spawned)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct PoolKey {
    pub root: PathBuf,
    pub server_id: String,
    pub config_hash: u64,
}

static CANONICAL_COMMAND_CACHE: LazyLock<StdMutex<HashMap<String, String>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

fn cached_canonical_command(raw: &str) -> String {
    if let Some(hit) = CANONICAL_COMMAND_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(raw)
        .cloned()
    {
        return hit;
    }
    let resolved = Path::new(raw)
        .canonicalize()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| raw.to_owned());
    let mut cache = CANONICAL_COMMAND_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 64 {
        cache.clear();
    }
    cache.insert(raw.to_owned(), resolved.clone());
    resolved
}

fn hash_pool_config(
    command: &str,
    args: &[String],
    initialization_options: &Value,
    settings: &Value,
) -> u64 {
    #[derive(Serialize)]
    struct KeyPayload<'a> {
        command: &'a str,
        args: &'a [String],
        initialization_options: &'a Value,
        settings: &'a Value,
    }
    struct HashWriter<'a, H>(&'a mut H);
    impl<H: Hasher> std::io::Write for HashWriter<'_, H> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let payload = KeyPayload {
        command,
        args,
        initialization_options,
        settings,
    };
    if serde_json::to_writer(HashWriter(&mut hasher), &payload).is_err() {
        command.hash(&mut hasher);
        args.hash(&mut hasher);
    }
    hasher.finish()
}

impl PoolKey {
    /// One effective identity shared by normal and warm-only acquisition.
    pub fn new(
        root: &Path,
        spec: &ServerSpec,
        initialization_options: &Value,
        settings: &Value,
    ) -> Self {
        let command = cached_canonical_command(&spec.command);
        Self {
            root: root.to_path_buf(),
            server_id: spec.id.clone(),
            config_hash: hash_pool_config(&command, &spec.args, initialization_options, settings),
        }
    }
}

#[derive(Clone)]
pub struct PoolConfig {
    /// Time a zero-lease server stays alive before shutdown. None keeps it
    /// alive until close_all or pool drop.
    pub idle_shutdown: Option<Duration>,
    /// Base backoff window for consecutive boot failures.
    pub circuit_window: Duration,
    /// Maximum simultaneous running or initializing language servers.
    pub max_servers: usize,
    /// Injectable spawner.
    pub factory: Arc<dyn ProcessFactory>,
}

impl std::fmt::Debug for PoolConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PoolConfig")
            .field("idle_shutdown", &self.idle_shutdown)
            .field("circuit_window", &self.circuit_window)
            .field("max_servers", &self.max_servers)
            .field("factory", &"boxed")
            .finish()
    }
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            idle_shutdown: Some(Duration::from_secs(15 * 60)),
            circuit_window: Duration::from_secs(10),
            max_servers: 4,
            factory: Arc::new(StdioProcessFactory),
        }
    }
}

struct PoolEntry {
    instance: Arc<LspServerInstance>,
    process: Option<ServerProcess>,
    leases: Arc<AtomicUsize>,
    idle_task: Option<JoinHandle<()>>,
    /// Monotonic recency counter updated on insert, acquire, warm-acquire, and
    /// final-lease release so eviction always picks the true LRU idle server.
    last_used: u64,
}

struct StartingEntry {
    signal: Arc<Notify>,
    abort: Option<tokio::task::AbortHandle>,
    cancelled: Arc<AtomicBool>,
}

struct StartingCleanupGuard {
    pool: Arc<LspProcessPool>,
    key: PoolKey,
    signal: Arc<Notify>,
    armed: bool,
}

impl Drop for StartingCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Panic/abort safety: guarantee `state.starting` never leaks a dead key and
        // waiters + `close_all` always wake (`LSP-6`).
        if let Ok(mut state) = self.pool.state.try_lock() {
            if state
                .starting
                .get(&self.key)
                .is_some_and(|entry| Arc::ptr_eq(&entry.signal, &self.signal))
            {
                state.starting.remove(&self.key);
            }
            drop(state);
            self.signal.notify_waiters();
            self.pool.lifecycle.notify_waiters();
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let pool = self.pool.clone();
            let key = self.key.clone();
            let signal = self.signal.clone();
            handle.spawn(async move {
                let mut state = pool.state.lock().await;
                if state
                    .starting
                    .get(&key)
                    .is_some_and(|entry| Arc::ptr_eq(&entry.signal, &signal))
                {
                    state.starting.remove(&key);
                }
                drop(state);
                signal.notify_waiters();
                pool.lifecycle.notify_waiters();
            });
        } else {
            self.signal.notify_waiters();
            self.pool.lifecycle.notify_waiters();
        }
    }
}

#[derive(Default)]
struct PoolState {
    entries: HashMap<PoolKey, PoolEntry>,
    starting: HashMap<PoolKey, StartingEntry>,
    access_seq: u64,
    shutdowns_in_flight: usize,
    closed: bool,
}

impl PoolState {
    fn next_access_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.saturating_add(1);
        self.access_seq
    }
}

struct FailureRecord {
    failures: u32,
    failed_until: Instant,
}

/// A final-lease release that happened outside any Tokio runtime, where the
/// idle-shutdown arming could not be spawned. Consumed by the next acquire.
struct OrphanedRelease {
    key: PoolKey,
    instance: Arc<LspServerInstance>,
    leases: Arc<AtomicUsize>,
}

#[derive(Debug)]
pub enum PoolError {
    Unavailable { server: String, reason: String },
    ServerLimit { limit: usize },
    Transport(TransportError),
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PoolError::Unavailable { server, reason } => {
                write!(formatter, "server {server} unavailable: {reason}")
            }
            PoolError::ServerLimit { limit } => {
                write!(formatter, "language-server process limit reached ({limit})")
            }
            PoolError::Transport(error) => write!(formatter, "transport: {error}"),
        }
    }
}

impl From<TransportError> for PoolError {
    fn from(error: TransportError) -> Self {
        PoolError::Transport(error)
    }
}

/// Lease token. Its instance is valid for the complete lifetime of the token;
/// releasing the final lease arms the idle-shutdown timer.
pub struct Lease {
    pool: Arc<LspProcessPool>,
    key: PoolKey,
    instance: Arc<LspServerInstance>,
    leases: Arc<AtomicUsize>,
}

impl Lease {
    pub fn instance(&self) -> &Arc<LspServerInstance> {
        &self.instance
    }

    pub fn key(&self) -> &PoolKey {
        &self.key
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if decrement_atomic_once(&self.leases).is_none() {
            return;
        }
        decrement_atomic(&self.pool.leases_total, 1);
        if self.leases.load(Ordering::Acquire) != 0 {
            return;
        }
        let pool = self.pool.clone();
        let key = self.key.clone();
        let leases = self.leases.clone();
        let expected = self.instance.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                pool.release_if_zero(&key, &expected, &leases).await;
            });
        } else {
            // No runtime to spawn the idle arming on: register the release
            // so the next acquire (or close_all via the entries map)
            // consumes it instead of leaking the server until shutdown.
            pool.orphaned_releases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(OrphanedRelease {
                    key,
                    instance: expected,
                    leases,
                });
        }
    }
}

/// Shared pool of language-server processes (see the module docs).
///
/// Ownership contract: the pool has no graceful `Drop` — async shutdown
/// cannot run in a destructor — so every owner must call [`close_all`](Self::close_all)
/// before dropping the last `Arc`. An un-shut pool falls back to
/// `kill_on_drop` plus the `ServerProcess` tree-kill on drop, which skips
/// the `shutdown`/`exit` handshake and abandons in-flight requests.
pub struct LspProcessPool {
    state: Mutex<PoolState>,
    failures: Mutex<HashMap<PoolKey, FailureRecord>>,
    orphaned_releases: std::sync::Mutex<Vec<OrphanedRelease>>,
    leases_total: AtomicUsize,
    max_servers: AtomicUsize,
    generation: Arc<AtomicU64>,
    lifecycle: Notify,
    config: PoolConfig,
}

impl LspProcessPool {
    pub fn new(config: PoolConfig) -> Arc<Self> {
        let max_servers = config.max_servers.max(1);
        Arc::new(Self {
            state: Mutex::new(PoolState::default()),
            failures: Mutex::new(HashMap::new()),
            orphaned_releases: std::sync::Mutex::new(Vec::new()),
            leases_total: AtomicUsize::new(0),
            max_servers: AtomicUsize::new(max_servers),
            generation: Arc::new(AtomicU64::new(1)),
            lifecycle: Notify::new(),
            config,
        })
    }

    pub fn max_servers(&self) -> usize {
        self.max_servers.load(Ordering::Acquire)
    }

    pub fn idle_shutdown(&self) -> Option<Duration> {
        self.config.idle_shutdown
    }

    /// Raises the pool's `max_servers` budget if a project `slim.toml`
    /// requests more concurrent servers without shrinking below the host floor.
    pub fn raise_max_servers(&self, min_servers: usize) {
        self.max_servers
            .fetch_max(min_servers.max(1), Ordering::AcqRel);
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub(crate) fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn active_leases(&self) -> usize {
        self.leases_total.load(Ordering::Acquire)
    }

    /// Arms idle shutdown for final-lease releases that happened outside any
    /// runtime. Runs at most once per pending release; stale entries (already
    /// reacquired or removed) are harmless no-ops inside release_if_zero.
    async fn drain_orphaned_releases(self: &Arc<Self>) {
        let pending = std::mem::take(
            &mut *self
                .orphaned_releases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for release in pending {
            self.release_if_zero(&release.key, &release.instance, &release.leases)
                .await;
        }
    }

    /// Acquires or singleflight-starts the server for one PoolKey.
    pub async fn acquire(
        self: &Arc<Self>,
        root: PathBuf,
        spec: ServerSpec,
        initialization_options: &Value,
        settings: &Value,
        transport_options: crate::transport::TransportOptions,
        max_open_documents: usize,
    ) -> Result<Lease, PoolError> {
        let key = PoolKey::new(&root, &spec, initialization_options, settings);

        self.drain_orphaned_releases().await;
        loop {
            self.check_circuit(&key, &spec.id).await?;

            let mut leader_signal = None;
            let waiter = {
                let mut state = self.state.lock().await;
                if state.closed {
                    return Err(PoolError::Unavailable {
                        server: spec.id.clone(),
                        reason: "process pool is closed".into(),
                    });
                }
                let dead = state
                    .entries
                    .get(&key)
                    .is_some_and(|entry| entry.instance.is_closed());
                if dead {
                    // Dead server: evict and start fresh below instead of
                    // handing a closed transport to a new caller. Lease
                    // accounting needs no fixup: outstanding leases keep
                    // their Arc and decrement normally on drop, while the
                    // missing entry makes release_if_zero a no-op.
                    let mut dead = state.entries.remove(&key).expect("entry checked above");
                    if let Some(task) = dead.idle_task.take() {
                        task.abort();
                    }
                    state.shutdowns_in_flight = state.shutdowns_in_flight.saturating_add(1);
                    self.bump_generation();
                    drop(state);
                    let this = self.clone();
                    tokio::spawn(async move { this.finish_shutdown(dead).await });
                    continue;
                }
                if state.entries.contains_key(&key) {
                    let seq = state.next_access_seq();
                    let entry = state.entries.get_mut(&key).expect("checked contains_key");
                    if let Some(task) = entry.idle_task.take() {
                        task.abort();
                    }
                    entry.last_used = seq;
                    entry.leases.fetch_add(1, Ordering::AcqRel);
                    self.leases_total.fetch_add(1, Ordering::AcqRel);
                    return Ok(Lease {
                        pool: self.clone(),
                        key,
                        instance: entry.instance.clone(),
                        leases: entry.leases.clone(),
                    });
                }

                if let Some(entry) = state.starting.get(&key) {
                    let mut waiter = Box::pin(entry.signal.clone().notified_owned());
                    waiter.as_mut().enable();
                    Some(waiter)
                } else {
                    // A live process occupies a slot whether leased or not,
                    // but a zero-lease (idle or orphaned) entry is evicted
                    // least-recently-used first under pressure instead of
                    // failing the acquire.
                    let max_servers = self.max_servers();
                    let occupied = state.entries.len().saturating_add(state.starting.len());
                    if occupied >= max_servers {
                        let idle_key = state
                            .entries
                            .iter()
                            .filter(|(_, entry)| entry.leases.load(Ordering::Acquire) == 0)
                            .min_by_key(|(_, entry)| entry.last_used)
                            .map(|(key, _)| key.clone());
                        let Some(idle_key) = idle_key else {
                            return Err(PoolError::ServerLimit { limit: max_servers });
                        };
                        let mut idle = state
                            .entries
                            .remove(&idle_key)
                            .expect("idle key checked above");
                        if let Some(task) = idle.idle_task.take() {
                            task.abort();
                        }
                        state.shutdowns_in_flight = state.shutdowns_in_flight.saturating_add(1);
                        self.bump_generation();
                        drop(state);
                        let this = self.clone();
                        tokio::spawn(async move { this.finish_shutdown(idle).await });
                        continue;
                    }
                    let signal = Arc::new(Notify::new());
                    let cancelled = Arc::new(AtomicBool::new(false));
                    let this = self.clone();
                    let key_spawn = key.clone();
                    let spec_id = spec.id.clone();
                    let signal_spawn = signal.clone();
                    let cancelled_spawn = cancelled.clone();
                    let root_spawn = root.clone();
                    let spec_spawn = spec.clone();
                    let init_spawn = initialization_options.clone();
                    let settings_spawn = settings.clone();
                    let opts_spawn = transport_options.clone();
                    let join_handle = tokio::spawn(async move {
                        let mut cleanup = StartingCleanupGuard {
                            pool: this.clone(),
                            key: key_spawn.clone(),
                            signal: signal_spawn.clone(),
                            armed: true,
                        };
                        let started = this
                            .start_server(
                                root_spawn,
                                spec_spawn,
                                &init_spawn,
                                &settings_spawn,
                                opts_spawn,
                                max_open_documents,
                            )
                            .await;

                        match started {
                            Ok((instance, process)) => {
                                let aborted = cancelled_spawn.load(Ordering::Acquire);
                                this.failures.lock().await.remove(&key_spawn);
                                let mut state = this.state.lock().await;
                                let owns_flight = state
                                    .starting
                                    .get(&key_spawn)
                                    .is_some_and(|current| Arc::ptr_eq(&current.signal, &signal_spawn));
                                if !owns_flight || state.closed || aborted {
                                    let reason = if state.closed || aborted {
                                        "process pool closed during server startup"
                                    } else {
                                        "server startup was superseded"
                                    };
                                    drop(state);
                                    stop_server(&instance, process).await;
                                    if owns_flight {
                                        let mut state = this.state.lock().await;
                                        if state
                                            .starting
                                            .get(&key_spawn)
                                            .is_some_and(|current| Arc::ptr_eq(&current.signal, &signal_spawn))
                                        {
                                            state.starting.remove(&key_spawn);
                                        }
                                    }
                                    cleanup.armed = false;
                                    signal_spawn.notify_waiters();
                                    this.lifecycle.notify_waiters();
                                    return Err(PoolError::Unavailable {
                                        server: spec_id,
                                        reason: reason.into(),
                                    });
                                }
                                state.starting.remove(&key_spawn);
                                cleanup.armed = false;
                                let leases = Arc::new(AtomicUsize::new(1));
                                let seq = state.next_access_seq();
                                state.entries.insert(
                                    key_spawn.clone(),
                                    PoolEntry {
                                        instance: instance.clone(),
                                        process,
                                        leases: leases.clone(),
                                        idle_task: None,
                                        last_used: seq,
                                    },
                                );
                                this.leases_total.fetch_add(1, Ordering::AcqRel);
                                this.bump_generation();
                                drop(state);
                                signal_spawn.notify_waiters();
                                Ok(Lease {
                                    pool: this.clone(),
                                    key: key_spawn,
                                    instance,
                                    leases,
                                })
                            }
                            Err(error) => {
                                this.record_failure(&key_spawn).await;
                                let mut state = this.state.lock().await;
                                if state
                                    .starting
                                    .get(&key_spawn)
                                    .is_some_and(|current| Arc::ptr_eq(&current.signal, &signal_spawn))
                                {
                                    state.starting.remove(&key_spawn);
                                }
                                cleanup.armed = false;
                                drop(state);
                                signal_spawn.notify_waiters();
                                this.lifecycle.notify_waiters();
                                Err(PoolError::Unavailable {
                                    server: spec_id,
                                    reason: error,
                                })
                            }
                        }
                    });
                    state.starting.insert(
                        key.clone(),
                        StartingEntry {
                            signal: signal.clone(),
                            abort: Some(join_handle.abort_handle()),
                            cancelled,
                        },
                    );
                    leader_signal = Some(join_handle);
                    None
                }
            };

            if let Some(waiter) = waiter {
                waiter.await;
                continue;
            }

            let join_handle = leader_signal.expect("leader registers a singleflight handle");
            return join_handle
                .await
                .map_err(|error| PoolError::Unavailable {
                    server: spec.id.clone(),
                    reason: if error.is_cancelled() {
                        "process pool closed during server startup".into()
                    } else {
                        format!("startup task failed: {error}")
                    },
                })?;
        }
    }

    async fn start_server(
        &self,
        root: PathBuf,
        spec: ServerSpec,
        initialization_options: &Value,
        settings: &Value,
        transport_options: crate::transport::TransportOptions,
        max_open_documents: usize,
    ) -> Result<(Arc<LspServerInstance>, Option<ServerProcess>), String> {
        let spawned = self.config.factory.spawn(&spec, &root)?;
        let SpawnedServer {
            io,
            stderr_tail,
            process,
            stderr_capture,
        } = spawned;
        let mut process = process.map(ServerProcess::new);
        let instance_config = ServerInstanceConfig {
            root,
            spec,
            transport_options,
            initialization_options: initialization_options.clone(),
            settings: settings.clone(),
            max_open_documents,
        };
        let open_result = match io {
            SpawnedIo::Combined(io) => {
                LspServerInstance::open(io, stderr_tail.clone(), instance_config).await
            }
            SpawnedIo::Split(reader, writer) => {
                LspServerInstance::open_split(reader, writer, stderr_tail.clone(), instance_config)
                    .await
            }
        };
        match open_result {
            Ok(mut instance) => {
                instance.attach_pool_generation(Arc::clone(&self.generation));
                Ok((Arc::new(instance), process))
            }
            Err(error) => {
                if let Some(process) = process.take() {
                    process.force_kill_and_wait().await;
                }
                // Reaping the child does not guarantee its stderr reader has
                // drained yet. Bound this wait in case a descendant kept the
                // pipe open, then retain the same bounded tail as live status.
                if let Some(mut capture) = stderr_capture {
                    if tokio::time::timeout(PROCESS_EXIT_GRACE, &mut capture)
                        .await
                        .is_err()
                    {
                        capture.abort();
                    }
                }
                let stderr = stderr_tail.lock().await;
                let stderr = crate::process::bound_stderr_tail(stderr.trim());
                let mut reason = format!("initialization failed: {error}");
                if !stderr.is_empty() {
                    reason.push_str("\nserver stderr:\n");
                    reason.push_str(&stderr);
                }
                Err(reason)
            }
        }
    }

    async fn check_circuit(&self, key: &PoolKey, server: &str) -> Result<(), PoolError> {
        let failures = self.failures.lock().await;
        if let Some(record) = failures.get(key) {
            if record.failed_until > Instant::now() {
                return Err(PoolError::Unavailable {
                    server: server.to_owned(),
                    reason: "server recently failed to start; waiting for backoff".into(),
                });
            }
        }
        Ok(())
    }

    async fn record_failure(&self, key: &PoolKey) {
        let mut failures = self.failures.lock().await;
        let record = failures.entry(key.clone()).or_insert(FailureRecord {
            failures: 0,
            failed_until: Instant::now(),
        });
        record.failures = record.failures.saturating_add(1);
        record.failed_until = Instant::now() + backoff(self.config.circuit_window, record.failures);
    }

    /// Acquires a lease only when the keyed server is already warm. This is
    /// used by status and post-write synchronization so they never start a
    /// process yet cannot race the idle-shutdown path.
    pub async fn acquire_warm(
        self: &Arc<Self>,
        root: &std::path::Path,
        spec: &ServerSpec,
        initialization_options: &Value,
        settings: &Value,
    ) -> Option<Lease> {
        let key = PoolKey::new(root, spec, initialization_options, settings);
        self.drain_orphaned_releases().await;
        let mut state = self.state.lock().await;
        if state.closed {
            return None;
        }
        let dead = state
            .entries
            .get(&key)
            .is_some_and(|entry| entry.instance.is_closed());
        if dead {
            // Warm-only callers never start a replacement; evict the dead
            // entry so the next full acquire starts fresh.
            let mut dead = state.entries.remove(&key).expect("entry checked above");
            if let Some(task) = dead.idle_task.take() {
                task.abort();
            }
            state.shutdowns_in_flight = state.shutdowns_in_flight.saturating_add(1);
            self.bump_generation();
            drop(state);
            let this = self.clone();
            tokio::spawn(async move { this.finish_shutdown(dead).await });
            return None;
        }
        if !state.entries.contains_key(&key) {
            return None;
        }
        let seq = state.next_access_seq();
        let entry = state.entries.get_mut(&key)?;
        if let Some(task) = entry.idle_task.take() {
            task.abort();
        }
        entry.last_used = seq;
        entry.leases.fetch_add(1, Ordering::AcqRel);
        self.leases_total.fetch_add(1, Ordering::AcqRel);
        Some(Lease {
            pool: self.clone(),
            key,
            instance: entry.instance.clone(),
            leases: entry.leases.clone(),
        })
    }

    async fn release_if_zero(
        self: &Arc<Self>,
        key: &PoolKey,
        expected: &Arc<LspServerInstance>,
        leases: &Arc<AtomicUsize>,
    ) {
        let mut state = self.state.lock().await;
        let matches = state.entries.get(key).is_some_and(|entry| {
            Arc::ptr_eq(&entry.instance, expected)
                && Arc::ptr_eq(&entry.leases, leases)
                && entry.leases.load(Ordering::Acquire) == 0
        });
        if !matches {
            return;
        }
        let seq = state.next_access_seq();
        let entry = state.entries.get_mut(key).expect("checked above");
        entry.last_used = seq;
        if entry.instance.is_closed() {
            // A retired generation (e.g. a project input changed) serves no
            // caller; stop its process now instead of at idle or next acquire.
            let expected = entry.instance.clone();
            drop(state);
            let pool = self.clone();
            let key = key.clone();
            tokio::spawn(async move { pool.shutdown_if_idle(&key, &expected).await });
            return;
        }
        let Some(idle) = self.config.idle_shutdown else {
            return;
        };
        if let Some(task) = entry.idle_task.take() {
            task.abort();
        }
        let expected = entry.instance.clone();
        let pool = self.clone();
        let key = key.clone();
        entry.idle_task = Some(tokio::spawn(async move {
            // sleep() panics when `Instant::now() + idle` overflows (a huge
            // configured idle_shutdown_minutes); the saturating deadline
            // keeps "never expire" semantics without crashing the task.
            tokio::time::sleep_until(crate::transport::deadline_after(idle)).await;
            pool.shutdown_if_idle(&key, &expected).await;
        }));
    }

    async fn shutdown_if_idle(&self, key: &PoolKey, expected: &Arc<LspServerInstance>) {
        let mut state = self.state.lock().await;
        let should_remove = state.entries.get(key).is_some_and(|entry| {
            entry.leases.load(Ordering::Acquire) == 0 && Arc::ptr_eq(&entry.instance, expected)
        });
        if !should_remove {
            return;
        }
        let Some(mut entry) = state.entries.remove(key) else {
            return;
        };
        drop(entry.idle_task.take());
        state.shutdowns_in_flight = state.shutdowns_in_flight.saturating_add(1);
        self.bump_generation();
        drop(state);
        self.finish_shutdown(entry).await;
    }

    /// Completes a shutdown of an entry already removed from the pool. The
    /// caller must have incremented `shutdowns_in_flight` under the state
    /// lock before releasing it, so `close_all` never observes a removed but
    /// still-running server as finished.
    async fn finish_shutdown(&self, mut entry: PoolEntry) {
        stop_server(&entry.instance, entry.process.take()).await;
        let mut state = self.state.lock().await;
        state.shutdowns_in_flight = state.shutdowns_in_flight.saturating_sub(1);
        drop(state);
        self.lifecycle.notify_waiters();
    }

    /// Shuts down every running server and waits for in-flight startup leaders,
    /// which self-terminate instead of inserting stale entries. This is the
    /// only graceful teardown: call it before dropping the last `Arc` to this
    /// pool (see the ownership contract on [`LspProcessPool`]).
    pub async fn close_all(&self) {
        let entries = {
            let mut state = self.state.lock().await;
            state.closed = true;
            for entry in state.starting.values() {
                entry.cancelled.store(true, Ordering::Release);
                entry.signal.notify_waiters();
            }
            let entries: Vec<PoolEntry> = state.entries.drain().map(|(_, entry)| entry).collect();
            self.bump_generation();
            entries
        };
        let released_leases = entries
            .iter()
            .map(|entry| entry.leases.swap(0, Ordering::AcqRel))
            .sum();
        decrement_atomic(&self.leases_total, released_leases);
        self.failures.lock().await.clear();
        // Poll all `stop_server` futures concurrently inline (rather than in an
        // unawaited inner `JoinSet`) so cancelling `close_all` synchronously
        // drops every `ServerProcess` and runs `kill_process_tree` before the
        // caller's shutdown timeout returns.
        let mut stops: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>> =
            entries
                .into_iter()
                .map(|mut entry| {
                    Box::pin(async move {
                        if let Some(task) = entry.idle_task.take() {
                            task.abort();
                        }
                        stop_server(&entry.instance, entry.process.take()).await;
                    }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
                })
                .collect();
        std::future::poll_fn(|cx| {
            stops.retain_mut(|fut| fut.as_mut().poll(cx).is_pending());
            if stops.is_empty() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        // Allow cooperatively cancelled startups up to 120ms to finish graceful
        // `stop_server`, then abort any wedged startup tasks (`LSP-6`).
        let starting_grace = tokio::time::Instant::now() + Duration::from_millis(120);
        let mut aborted_starting = false;
        loop {
            let mut lifecycle = Box::pin(self.lifecycle.notified());
            lifecycle.as_mut().enable();
            let (starting_empty, shutdowns_zero) = {
                let state = self.state.lock().await;
                (state.starting.is_empty(), state.shutdowns_in_flight == 0)
            };
            if starting_empty && shutdowns_zero {
                break;
            }
            if aborted_starting || starting_empty {
                lifecycle.await;
            } else {
                tokio::select! {
                    _ = lifecycle.as_mut() => {}
                    _ = tokio::time::sleep_until(starting_grace) => {
                        let state = self.state.lock().await;
                        for entry in state.starting.values() {
                            if let Some(abort) = &entry.abort {
                                abort.abort();
                            }
                        }
                        aborted_starting = true;
                    }
                }
            }
        }
    }

    pub async fn running_servers(&self) -> usize {
        self.state.lock().await.entries.len()
    }
}

fn decrement_atomic(counter: &AtomicUsize, amount: usize) {
    if amount == 0 {
        return;
    }
    let _ = counter.try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
        Some(current.saturating_sub(amount))
    });
}

fn decrement_atomic_once(counter: &AtomicUsize) -> Option<usize> {
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current.checked_sub(1)
        })
        .ok()
}

fn backoff(window: Duration, failures: u32) -> Duration {
    let multiplier = 2u32.saturating_pow(failures.saturating_sub(1).min(5));
    window.saturating_mul(multiplier)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn equivalent_executable_paths_share_the_same_pool_identity() {
        let executable = std::env::current_exe().unwrap();
        let canonical = executable.canonicalize().unwrap();
        let alias = executable
            .parent()
            .unwrap()
            .join(".")
            .join(executable.file_name().unwrap());
        let canonical_spec =
            crate::discovery::rust_analyzer_spec(canonical.to_string_lossy().into_owned());
        let alias_spec = crate::discovery::rust_analyzer_spec(alias.to_string_lossy().into_owned());
        assert_ne!(canonical_spec.command, alias_spec.command);
        assert_eq!(
            PoolKey::new(
                Path::new("/workspace"),
                &canonical_spec,
                &json!({}),
                &json!({})
            ),
            PoolKey::new(Path::new("/workspace"), &alias_spec, &json!({}), &json!({})),
        );
    }

    #[test]
    fn pool_identity_includes_command_args_initialization_and_settings() {
        let root = Path::new("/workspace");
        let spec = crate::discovery::rust_analyzer_spec("/bin/rust-analyzer".into());
        let init = json!({"checkOnSave": false});
        let settings = json!({"rust-analyzer": {"checkOnSave": false}});
        let key = PoolKey::new(root, &spec, &init, &settings);
        assert_eq!(key, PoolKey::new(root, &spec, &init, &settings));
        let mut changed = spec.clone();
        changed.command = "/other/rust-analyzer".into();
        assert_ne!(key, PoolKey::new(root, &changed, &init, &settings));
        changed = spec.clone();
        changed.args.push("--other".into());
        assert_ne!(key, PoolKey::new(root, &changed, &init, &settings));
        assert_ne!(key, PoolKey::new(root, &spec, &json!({}), &settings));
        assert_ne!(key, PoolKey::new(root, &spec, &init, &json!({})));
    }

    struct InMemoryLspFactory;

    impl ProcessFactory for InMemoryLspFactory {
        fn spawn(&self, _spec: &ServerSpec, _root: &Path) -> Result<SpawnedServer, String> {
            let (client, server) = tokio::io::duplex(64 * 1024);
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
                            "initialize" => json!({ "capabilities": {} }),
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
            Ok(SpawnedServer::new(
                Box::new(client),
                Arc::new(Mutex::new(String::new())),
                None,
            ))
        }
    }

    #[tokio::test]
    async fn evicts_least_recently_used_idle_server_when_at_capacity() {
        let base = std::env::temp_dir().join(format!(
            "slim-lsp-pool-lru-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root_a = base.join("a");
        let root_b = base.join("b");
        let root_c = base.join("c");
        for dir in [&root_a, &root_b, &root_c] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let root_a = std::fs::canonicalize(&root_a).unwrap();
        let root_b = std::fs::canonicalize(&root_b).unwrap();
        let root_c = std::fs::canonicalize(&root_c).unwrap();
        let spec = crate::discovery::rust_analyzer_spec("mock-ra".into());
        let pool = LspProcessPool::new(PoolConfig {
            idle_shutdown: None,
            max_servers: 2,
            factory: Arc::new(InMemoryLspFactory),
            ..PoolConfig::default()
        });
        let opts = crate::transport::TransportOptions::default();

        // Acquire A then B and release both.
        let lease_a = pool
            .acquire(root_a.clone(), spec.clone(), &json!({}), &json!({}), opts.clone(), 4)
            .await
            .unwrap();
        drop(lease_a);
        let lease_b = pool
            .acquire(root_b.clone(), spec.clone(), &json!({}), &json!({}), opts.clone(), 4)
            .await
            .unwrap();
        drop(lease_b);
        // Re-acquire A so B becomes the least-recently-used idle entry.
        let lease_a2 = pool
            .acquire(root_a.clone(), spec.clone(), &json!({}), &json!({}), opts.clone(), 4)
            .await
            .unwrap();
        drop(lease_a2);
        // Wait briefly for drop-spawned release_if_zero tasks to update last_used.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(15)).await;

        // Acquiring C at capacity 2 must evict B (oldest last_used), keeping A warm.
        let lease_c = pool
            .acquire(root_c.clone(), spec.clone(), &json!({}), &json!({}), opts, 4)
            .await
            .unwrap();
        assert!(
            pool.acquire_warm(&root_a, &spec, &json!({}), &json!({}))
                .await
                .is_some(),
            "recently used server A must survive LRU eviction"
        );
        assert!(
            pool.acquire_warm(&root_b, &spec, &json!({}), &json!({}))
                .await
                .is_none(),
            "least recently used server B must be evicted"
        );
        drop(lease_c);

        // Raising max_servers never shrinks below current budget.
        assert_eq!(pool.max_servers(), 2);
        pool.raise_max_servers(1);
        assert_eq!(pool.max_servers(), 2);
        pool.raise_max_servers(5);
        assert_eq!(pool.max_servers(), 5);

        pool.close_all().await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn close_all_aborts_stuck_startup_promptly() {
        struct HangingFactory;
        impl ProcessFactory for HangingFactory {
            fn spawn(&self, _spec: &ServerSpec, _root: &Path) -> Result<SpawnedServer, String> {
                let (client_in, _server_out) = tokio::io::duplex(256);
                let (_server_in, client_out) = tokio::io::duplex(256);
                Ok(SpawnedServer::from_split(
                    Box::new(client_in),
                    Box::new(client_out),
                    Arc::new(Mutex::new(String::new())),
                    None,
                ))
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "slim-lsp-close-hang-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = LspProcessPool::new(PoolConfig {
            idle_shutdown: None,
            max_servers: 2,
            factory: Arc::new(HangingFactory),
            ..PoolConfig::default()
        });
        let spec = crate::discovery::rust_analyzer_spec("mock-hang".into());
        let opts = crate::transport::TransportOptions {
            request_timeout: Duration::from_secs(30),
            ..Default::default()
        };
        let pool_acq = pool.clone();
        let dir_acq = dir.clone();
        let acq = tokio::spawn(async move {
            pool_acq
                .acquire(dir_acq, spec, &serde_json::json!({}), &serde_json::json!({}), opts, 4)
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        tokio::time::timeout(Duration::from_millis(500), pool.close_all())
            .await
            .expect("close_all must abort stuck starting tasks promptly");
        assert!(acq.await.unwrap().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn starting_cleanup_guard_cleans_up_on_spawn_panic() {
        struct PanicOnceFactory {
            should_panic: AtomicBool,
        }
        impl ProcessFactory for PanicOnceFactory {
            fn spawn(&self, spec: &ServerSpec, root: &Path) -> Result<SpawnedServer, String> {
                if self.should_panic.swap(false, Ordering::AcqRel) {
                    panic!("simulated spawn panic");
                }
                InMemoryLspFactory.spawn(spec, root)
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "slim-lsp-panic-cleanup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let canonical_dir = std::fs::canonicalize(&dir).unwrap();
        let pool = LspProcessPool::new(PoolConfig {
            idle_shutdown: None,
            max_servers: 1,
            factory: Arc::new(PanicOnceFactory {
                should_panic: AtomicBool::new(true),
            }),
            ..PoolConfig::default()
        });
        let spec = crate::discovery::rust_analyzer_spec("mock-panic".into());
        let opts = crate::transport::TransportOptions::default();

        let err = pool
            .acquire(
                canonical_dir.clone(),
                spec.clone(),
                &json!({}),
                &json!({}),
                opts.clone(),
                4,
            )
            .await;
        assert!(err.is_err(), "panicking spawn must return Err");
        assert!(
            pool.state.lock().await.starting.is_empty(),
            "StartingCleanupGuard must remove key from state.starting on panic"
        );

        // Subsequent acquire at `max_servers = 1` succeeds because no starting slot leaked.
        let lease = pool
            .acquire(canonical_dir, spec, &json!({}), &json!({}), opts, 4)
            .await
            .expect("pool recovers cleanly after startup panic");
        drop(lease);
        tokio::time::timeout(Duration::from_millis(500), pool.close_all())
            .await
            .expect("close_all must not hang after startup panic");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
