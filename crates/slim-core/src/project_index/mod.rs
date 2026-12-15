//! Unified per-project index daemon (`L1` / `L3` local cache layer).
//!
//! One [`ProjectIndexDaemon`] exists per canonical workspace root in the
//! process and is shared across all interactive sessions, subagents, swarm
//! workers, headless invocations, and the Desktop UI sidebar.
//!
//! Responsibilities:
//! - Native macOS FSEvents watcher (zero external crates) driving monotonic
//!   `fs_epoch` and `git_dirty_epoch` counters.
//! - Shared UTF-8 file slab (128 MiB LRU) with line-start offsets, SHA-256
//!   digests, and lazily cached [`crate::tools::outline::OutlineSymbol`] lists.
//! - Incremental trigram inverted index with atomic `.slim/cache/trigram.v1.idx`
//!   snapshots for sub-millisecond literal/case-variant search candidate pruning.
//! - Epoch-validated LRU cache for read-only `code_intel` responses.
//! - Fast O(1)-cached `workspace_tree_digest` used by `ValidationReceiptCache`.

mod code_intel_cache;
mod fsevents;
pub mod graph;
pub mod slab;
mod trigram;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, OnceLock, RwLock, Weak,
};
use std::thread;
use std::time::{Duration, Instant};

use ignore::WalkBuilder;
use sha2::{Digest, Sha256};

use crate::tools::{is_macos_metadata_file, SKIP_DIR_NAMES};

pub(crate) use code_intel_cache::CachedCodeIntelOutcome;
pub use graph::{GraphEdgeHit, GraphSymbol, ImpactReport};
pub use slab::{CachedFile, CachedFileVersion, MAX_SLAB_BYTES, MAX_SLAB_FILE_BYTES};
pub use trigram::TrigramCandidate;

const TREE_WALK_MAX_FILES: usize = 50_000;
const TRIGRAM_WARM_MAX_FILES: usize = 12_000;
const MAX_DAEMONS_PER_PROCESS: usize = 6;
const FALLBACK_TREE_TTL: Duration = Duration::from_secs(2);
const WARM_SLAB_SEED_MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const WARM_SLAB_SEED_MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_RAW_DIR_CACHE_ENTRIES: usize = 256;
const MAX_RAW_DIR_ENTRIES: usize = 10_000;

/// Direct child entry inside a workspace directory, ready for UI/tool listing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirChild {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
}

/// Raw directory entry preserving exact `tools/list.rs` `read_dir` semantics
/// (includes hidden/gitignored entries and follows symlinks for `is_dir`,
/// sorted lexicographically by full entry path).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawDirEntry {
    pub path: PathBuf,
    pub is_dir: bool,
}

/// Cached raw directory scan for FSEvents-backed `slim.list` inline serving.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawDirListing {
    pub entries: Vec<RawDirEntry>,
    pub modified_nanos: Option<u128>,
    pub bytes_read: u64,
}

/// Metadata snapshot returned by [`ProjectIndexDaemon::stat_file_cached`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CachedFileStat {
    pub exists: bool,
    pub is_file: bool,
    pub is_dir: bool,
    pub bytes: Option<u64>,
    pub lines: Option<usize>,
    pub modified_ms: Option<u64>,
    pub from_cache: bool,
}

#[derive(Clone, Debug, Default)]
pub struct IndexedFileTree {
    /// Workspace-relative forward-slash paths sorted shallower-first then lexicographic.
    pub files: Vec<String>,
    /// O(1) membership lookup so in-place edits of existing files skip full tree walks.
    file_set: HashSet<String>,
    /// True if the initial scan hit `TREE_WALK_MAX_FILES`.
    pub truncated: bool,
    /// Immediate children per canonical directory (populated lazily or on scan).
    dirs: HashMap<PathBuf, Arc<[DirChild]>>,
    built_at: Option<Instant>,
    built_epoch: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ProjectIndexStats {
    pub fs_epoch: u64,
    pub git_dirty_epoch: u64,
    pub indexed_files: usize,
    pub trigram_docs: usize,
    pub trigram_ready: bool,
    pub graph_files: usize,
    pub graph_symbols: usize,
    pub graph_ready: bool,
    pub slab_files: usize,
    pub slab_bytes: usize,
    pub slab_hits: u64,
    pub slab_misses: u64,
    pub code_intel_entries: usize,
    pub code_intel_hits: u64,
    pub code_intel_misses: u64,
    pub watcher_active: bool,
}

struct WakeHookEntry {
    id: u64,
    hook: Arc<dyn Fn() + Send + Sync>,
}

/// Drops a registered wake hook when the owner (e.g. UI sidebar) switches projects.
pub struct WakeHookGuard {
    daemon: Weak<ProjectIndexDaemon>,
    id: u64,
}

impl Drop for WakeHookGuard {
    fn drop(&mut self) {
        if let Some(daemon) = self.daemon.upgrade() {
            let mut hooks = lock_or_recover(&daemon.wake_hooks);
            hooks.retain(|entry| entry.id != self.id);
        }
    }
}

const MAX_LOCAL_WRITE_LOG: usize = 4096;

/// Bounded log of locally written paths, one generation per path.
#[derive(Default)]
struct LocalWriteLog {
    next: u64,
    /// Oldest generation still held; earlier ones were dropped.
    floor: u64,
    entries: std::collections::VecDeque<(u64, PathBuf)>,
}

impl LocalWriteLog {
    fn record(&mut self, paths: &[PathBuf]) {
        for path in paths {
            self.entries.push_back((self.next, path.clone()));
            self.next += 1;
        }
        while self.entries.len() > MAX_LOCAL_WRITE_LOG {
            if let Some((generation, _)) = self.entries.pop_front() {
                self.floor = generation + 1;
            }
        }
    }

    fn since(&self, generation: u64) -> Option<Vec<PathBuf>> {
        if generation < self.floor || generation > self.next {
            return None;
        }
        Some(
            self.entries
                .iter()
                .filter(|(g, _)| *g >= generation)
                .map(|(_, path)| path.clone())
                .collect(),
        )
    }
}

static NEXT_DAEMON_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(unix)]
fn meta_inode_and_ctime(meta: &fs::Metadata) -> (u64, i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (meta.ino(), meta.ctime(), meta.ctime_nsec())
}

#[cfg(not(unix))]
fn meta_inode_and_ctime(_meta: &fs::Metadata) -> (u64, i64, i64) {
    (0, 0, 0)
}

#[derive(Clone, Debug)]
struct IncrementalTreeDigest {
    file_hashes: HashMap<String, [u64; 4]>,
    acc: [u64; 4],
    same_tick_nonce: u64,
}

impl IncrementalTreeDigest {
    fn new(cap: usize) -> Self {
        Self {
            file_hashes: HashMap::with_capacity(cap),
            acc: [0; 4],
            same_tick_nonce: 0,
        }
    }

    fn leaf_hash(
        rel: &str,
        len: u64,
        secs: u64,
        nanos: u32,
        ino: u64,
        ctime_secs: i64,
        ctime_nanos: i64,
    ) -> [u64; 4] {
        let mut h = Sha256::new();
        h.update(b"slim-tree-leaf-v3\n");
        h.update(rel.as_bytes());
        h.update([0u8]);
        h.update(len.to_le_bytes());
        h.update(secs.to_le_bytes());
        h.update(nanos.to_le_bytes());
        h.update(ino.to_le_bytes());
        h.update(ctime_secs.to_le_bytes());
        h.update(ctime_nanos.to_le_bytes());
        let out = h.finalize();
        [
            u64::from_le_bytes(out[0..8].try_into().unwrap()),
            u64::from_le_bytes(out[8..16].try_into().unwrap()),
            u64::from_le_bytes(out[16..24].try_into().unwrap()),
            u64::from_le_bytes(out[24..32].try_into().unwrap()),
        ]
    }

    fn upsert_meta(&mut self, rel: String, meta: &fs::Metadata, detect_same_tick: bool) -> bool {
        let (secs, nanos) = trigram::extract_mtime_parts(meta);
        let (ino, ctime_secs, ctime_nanos) = meta_inode_and_ctime(meta);
        let next = Self::leaf_hash(&rel, meta.len(), secs, nanos, ino, ctime_secs, ctime_nanos);
        if let Some(prev) = self.file_hashes.insert(rel, next) {
            if prev == next {
                if detect_same_tick {
                    self.same_tick_nonce = self.same_tick_nonce.wrapping_add(1);
                }
                return true;
            }
            for ((acc, &p), &n) in self.acc.iter_mut().zip(&prev).zip(&next) {
                *acc = acc.wrapping_sub(p).wrapping_add(n);
            }
        } else {
            for (acc, &n) in self.acc.iter_mut().zip(&next) {
                *acc = acc.wrapping_add(n);
            }
        }
        false
    }

    fn remove(&mut self, rel: &str) {
        if let Some(prev) = self.file_hashes.remove(rel) {
            for (acc, &p) in self.acc.iter_mut().zip(&prev) {
                *acc = acc.wrapping_sub(p);
            }
        }
    }

    fn finalize_with_git(&self, canonical_root: &Path, write_epoch: u64) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(b"slim-tree-digest-v3\n");
        hasher.update(write_epoch.to_le_bytes());
        hasher.update(self.same_tick_nonce.to_le_bytes());
        for git_rel in [".git/HEAD", ".git/index"] {
            let p = canonical_root.join(git_rel);
            if let Ok(meta) = fs::metadata(&p) {
                let (secs, nanos) = trigram::extract_mtime_parts(&meta);
                hasher.update(git_rel.as_bytes());
                hasher.update(b":");
                hasher.update(meta.len().to_le_bytes());
                hasher.update(secs.to_le_bytes());
                hasher.update(nanos.to_le_bytes());
            }
        }
        hasher.update((self.file_hashes.len() as u64).to_le_bytes());
        for lane in self.acc {
            hasher.update(lane.to_le_bytes());
        }
        hasher.finalize().into()
    }
}

/// Process-wide singleton index for a single canonical workspace root.
pub struct ProjectIndexDaemon {
    instance_id: u64,
    self_weak: OnceLock<Weak<Self>>,
    canonical_root: PathBuf,
    fs_epoch: AtomicU64,
    any_fsevent_epoch: AtomicU64,
    external_fs_epoch: AtomicU64,
    same_tick_write_epoch: AtomicU64,
    raw_dir_epoch: AtomicU64,
    /// Paths written locally through the tool layer, so path-keyed caches
    /// (Code Mode's session read cache) can drop just those entries.
    local_writes: Mutex<LocalWriteLog>,
    git_dirty_epoch: AtomicU64,
    tree_dirty: AtomicBool,
    watcher_active: AtomicBool,
    trigram_warming: AtomicBool,
    trigram_warm_requested: AtomicBool,
    tree: RwLock<Arc<IndexedFileTree>>,
    lazy_dirs_cache: Mutex<HashMap<PathBuf, Arc<[DirChild]>>>,
    raw_dir_cache: Mutex<HashMap<PathBuf, Arc<RawDirListing>>>,
    slab: Mutex<slab::FileSlab>,
    trigrams: RwLock<trigram::TrigramIndex>,
    graph: RwLock<graph::SemanticGraph>,
    code_intel_cache: Mutex<code_intel_cache::CodeIntelLru>,
    tree_digest_cache: Mutex<Option<IncrementalTreeDigest>>,
    wake_hooks: Mutex<Vec<WakeHookEntry>>,
    next_hook_id: AtomicU64,
    _watcher: Mutex<Option<fsevents::WatcherGuard>>,
    #[cfg(test)]
    warm_test_hook: Mutex<Option<Arc<dyn Fn(&Self) + Send + Sync>>>,
}

impl std::fmt::Debug for ProjectIndexDaemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectIndexDaemon")
            .field("canonical_root", &self.canonical_root)
            .field("fs_epoch", &self.fs_epoch.load(Ordering::Relaxed))
            .field("watcher_active", &self.watcher_active.load(Ordering::Relaxed))
            .finish()
    }
}

static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<ProjectIndexDaemon>>>> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<ProjectIndexDaemon>>> {
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_or_recover<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn read_or_recover<T>(rw: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    match rw.read() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn write_or_recover<T>(rw: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    match rw.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Returns (or lazily spawns) the unique [`ProjectIndexDaemon`] for `root`.
pub fn for_workspace(root: &Path) -> io::Result<Arc<ProjectIndexDaemon>> {
    let canonical = fs::canonicalize(root)?;
    {
        let map = lock_or_recover(registry());
        if let Some(existing) = map.get(&canonical) {
            return Ok(Arc::clone(existing));
        }
    }

    let daemon = ProjectIndexDaemon::create(canonical.clone());
    let evicted = {
        let mut map = lock_or_recover(registry());
        if let Some(existing) = map.get(&canonical) {
            return Ok(Arc::clone(existing));
        }
        let evicted = if map.len() >= MAX_DAEMONS_PER_PROCESS {
            // Evict one entry whose Arc is only referenced by the registry, if any.
            let evict_key = map
                .iter()
                .find(|(_, v)| Arc::strong_count(v) == 1)
                .map(|(k, _)| k.clone());
            evict_key.and_then(|key| map.remove(&key))
        } else {
            None
        };
        map.insert(canonical, Arc::clone(&daemon));
        evicted
    };
    // Drop any evicted daemon (and join its watcher) outside `REGISTRY` (`PI-2`).
    drop(evicted);
    Ok(daemon)
}

/// Returns an already-registered daemon for `canonical_root` without spawning one.
pub fn existing_for_workspace(canonical_root: &Path) -> Option<Arc<ProjectIndexDaemon>> {
    let map = lock_or_recover(registry());
    map.get(canonical_root).cloned()
}

/// Every already-registered daemon whose canonical root encloses `abs_path`
/// (a workspace daemon and any nested ones), so local writes reach all of them.
pub fn existing_all_for_path(abs_path: &Path) -> Vec<Arc<ProjectIndexDaemon>> {
    let map = lock_or_recover(registry());
    map.iter()
        .filter(|(root, _)| abs_path.starts_with(root))
        .map(|(_, daemon)| Arc::clone(daemon))
        .collect()
}

/// Finds an already-registered daemon whose canonical root encloses `abs_path`.
pub fn existing_for_path(abs_path: &Path) -> Option<Arc<ProjectIndexDaemon>> {
    let map = lock_or_recover(registry());
    map.iter()
        .filter(|(root, _)| abs_path.starts_with(root))
        .max_by_key(|(root, _)| root.as_os_str().len())
        .map(|(_, daemon)| Arc::clone(daemon))
}

/// Fast path to read a cached UTF-8 file if any registered project daemon owns `abs_path`.
pub fn read_cached_for_path(abs_path: &Path) -> Option<Arc<CachedFile>> {
    let daemon = existing_for_path(abs_path)?;
    daemon.read_file_cached(abs_path).ok().flatten()
}

/// Aggregated statistics across all active project daemons (for X-Ray UI).
pub fn aggregate_stats() -> ProjectIndexStats {
    let daemons: Vec<Arc<ProjectIndexDaemon>> = {
        let map = lock_or_recover(registry());
        map.values().cloned().collect()
    };
    let mut total = ProjectIndexStats::default();
    for daemon in daemons {
        let s = daemon.stats();
        total.indexed_files = total.indexed_files.saturating_add(s.indexed_files);
        total.trigram_docs = total.trigram_docs.saturating_add(s.trigram_docs);
        total.trigram_ready |= s.trigram_ready;
        total.graph_files = total.graph_files.saturating_add(s.graph_files);
        total.graph_symbols = total.graph_symbols.saturating_add(s.graph_symbols);
        total.graph_ready |= s.graph_ready;
        total.slab_files = total.slab_files.saturating_add(s.slab_files);
        total.slab_bytes = total.slab_bytes.saturating_add(s.slab_bytes);
        total.slab_hits = total.slab_hits.saturating_add(s.slab_hits);
        total.slab_misses = total.slab_misses.saturating_add(s.slab_misses);
        total.code_intel_entries = total.code_intel_entries.saturating_add(s.code_intel_entries);
        total.code_intel_hits = total.code_intel_hits.saturating_add(s.code_intel_hits);
        total.code_intel_misses = total.code_intel_misses.saturating_add(s.code_intel_misses);
        total.watcher_active |= s.watcher_active;
    }
    total
}

impl ProjectIndexDaemon {
    fn create(canonical_root: PathBuf) -> Arc<Self> {
        let daemon = Arc::new(Self {
            instance_id: NEXT_DAEMON_ID.fetch_add(1, Ordering::Relaxed),
            self_weak: OnceLock::new(),
            canonical_root: canonical_root.clone(),
            fs_epoch: AtomicU64::new(1),
            any_fsevent_epoch: AtomicU64::new(1),
            external_fs_epoch: AtomicU64::new(1),
            same_tick_write_epoch: AtomicU64::new(0),
            raw_dir_epoch: AtomicU64::new(1),
            local_writes: Mutex::new(LocalWriteLog::default()),
            git_dirty_epoch: AtomicU64::new(1),
            tree_dirty: AtomicBool::new(true),
            watcher_active: AtomicBool::new(false),
            trigram_warming: AtomicBool::new(false),
            trigram_warm_requested: AtomicBool::new(false),
            tree: RwLock::new(Arc::new(IndexedFileTree::default())),
            lazy_dirs_cache: Mutex::new(HashMap::new()),
            raw_dir_cache: Mutex::new(HashMap::new()),
            slab: Mutex::new(slab::FileSlab::new(MAX_SLAB_BYTES)),
            trigrams: RwLock::new(trigram::TrigramIndex::default()),
            graph: RwLock::new(graph::SemanticGraph::default()),
            code_intel_cache: Mutex::new(code_intel_cache::CodeIntelLru::default()),
            tree_digest_cache: Mutex::new(None),
            wake_hooks: Mutex::new(Vec::new()),
            next_hook_id: AtomicU64::new(1),
            _watcher: Mutex::new(None),
            #[cfg(test)]
            warm_test_hook: Mutex::new(None),
        });
        let _ = daemon.self_weak.set(Arc::downgrade(&daemon));

        let weak_for_fs = Arc::downgrade(&daemon);
        let cb: fsevents::FsChangeCallback = Arc::new(move |paths: &[PathBuf], rescan_needed: bool| {
            if let Some(d) = weak_for_fs.upgrade() {
                d.handle_fs_events(paths, rescan_needed);
            }
        });
        if let Some(guard) = fsevents::start_watcher(&canonical_root, cb) {
            daemon.watcher_active.store(true, Ordering::Release);
            *lock_or_recover(&daemon._watcher) = Some(guard);
        }

        // Kick off background trigram warm-up so searches become sub-ms
        // without blocking session creation.
        daemon.trigger_background_warm();

        daemon
    }

    fn trigger_background_warm(&self) {
        self.trigram_warm_requested.store(true, Ordering::Release);
        if self
            .trigram_warming
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Some(weak) = self.self_weak.get().cloned() else {
            self.trigram_warming.store(false, Ordering::Release);
            return;
        };
        if thread::Builder::new()
            .name("slim-trigram-warm".to_owned())
            .spawn(move || {
                while let Some(d) = weak.upgrade() {
                    d.run_warm_loop();
                    if !d.trigram_warm_requested.load(Ordering::Acquire)
                        || d.trigram_warming
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_err()
                    {
                        break;
                    }
                }
            })
            .is_err()
        {
            self.trigram_warming.store(false, Ordering::Release);
        }
    }

    fn run_warm_loop(&self) {
        struct ClearOnDrop<'a>(&'a AtomicBool);
        impl Drop for ClearOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = ClearOnDrop(&self.trigram_warming);
        while self.trigram_warm_requested.swap(false, Ordering::AcqRel) {
            self.warm_trigram_index();
        }
    }

    fn invalidate_indexes_for_rescan(&self) {
        // Lock trigrams before graph to keep lock ordering consistent.
        write_or_recover(&self.trigrams).mark_unready();
        write_or_recover(&self.graph).mark_unready();
        lock_or_recover(&self.code_intel_cache).clear();
        self.trigger_background_warm();
    }

    /// Process-unique monotonic identifier for this daemon instance so callers
    /// caching epoch cursors can detect daemon eviction + recreation even when
    /// a newly created daemon starts back at `fs_epoch == 1`.
    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }

    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    pub fn fs_epoch(&self) -> u64 {
        self.fs_epoch.load(Ordering::Acquire)
    }

    /// Monotonic epoch bumped on any non-`.slim` FSEvent under `canonical_root`
    /// (including ignored build/cache directories) so shadow-tree caches never
    /// miss changes in ignored/force-tracked paths.
    pub fn any_fsevent_epoch(&self) -> u64 {
        self.any_fsevent_epoch.load(Ordering::Acquire)
    }

    pub fn git_dirty_epoch(&self) -> u64 {
        self.git_dirty_epoch.load(Ordering::Acquire)
    }

    pub fn watcher_active(&self) -> bool {
        self.watcher_active.load(Ordering::Acquire)
    }

    pub fn is_tree_clean(&self) -> bool {
        self.watcher_active() && !self.tree_dirty.load(Ordering::Acquire)
    }

    /// True when `abs_path` is already present in the FSEvents-validated RAM slab
    /// (verified against `unstat_gen` and enclosed by `self.canonical_root`).
    pub fn has_cached_canonical_file(&self, abs_path: &Path) -> bool {
        self.watcher_active()
            && abs_path.starts_with(&self.canonical_root)
            && lock_or_recover(&self.slab).contains_verified(abs_path)
    }

    /// True when the watcher is active, the indexed tree is clean, and `abs_dir`
    /// is a known canonical workspace directory in `tree.dirs` (or the workspace root).
    pub fn has_clean_dir(&self, abs_dir: &Path) -> bool {
        if !self.is_tree_clean() || !abs_dir.starts_with(&self.canonical_root) {
            return false;
        }
        let tree = read_or_recover(&self.tree);
        tree.built_at.is_some()
            && (abs_dir == self.canonical_root || tree.dirs.contains_key(abs_dir))
    }

    pub fn stats(&self) -> ProjectIndexStats {
        let indexed_files = read_or_recover(&self.tree).files.len();
        let (slab_files, slab_bytes, slab_hits, slab_misses) =
            lock_or_recover(&self.slab).stats();
        let (trigram_docs, trigram_ready) = {
            let tri = read_or_recover(&self.trigrams);
            (tri.doc_count(), tri.is_ready())
        };
        let (graph_files, graph_symbols, graph_ready) = {
            let g = read_or_recover(&self.graph);
            (g.file_count(), g.symbol_count(), g.is_ready())
        };
        let (ci_entries, ci_hits, ci_misses) =
            lock_or_recover(&self.code_intel_cache).stats();
        ProjectIndexStats {
            fs_epoch: self.fs_epoch(),
            git_dirty_epoch: self.git_dirty_epoch(),
            indexed_files,
            trigram_docs,
            trigram_ready,
            graph_files,
            graph_symbols,
            graph_ready,
            slab_files,
            slab_bytes,
            slab_hits,
            slab_misses,
            code_intel_entries: ci_entries,
            code_intel_hits: ci_hits,
            code_intel_misses: ci_misses,
            watcher_active: self.watcher_active(),
        }
    }

    /// Registers a lightweight callback invoked when FSEvents or local writes
    /// advance `fs_epoch` / `git_dirty_epoch`.
    pub fn register_wake_hook(
        self: &Arc<Self>,
        hook: Arc<dyn Fn() + Send + Sync>,
    ) -> WakeHookGuard {
        let id = self.next_hook_id.fetch_add(1, Ordering::Relaxed);
        lock_or_recover(&self.wake_hooks).push(WakeHookEntry { id, hook });
        WakeHookGuard {
            daemon: Arc::downgrade(self),
            id,
        }
    }

    fn fire_wake_hooks(&self) {
        let hooks: Vec<Arc<dyn Fn() + Send + Sync>> = {
            let guard = lock_or_recover(&self.wake_hooks);
            guard.iter().map(|e| Arc::clone(&e.hook)).collect()
        };
        for hook in hooks {
            hook();
        }
    }

    /// Returns a fresh snapshot of workspace-relative forward-slash file paths
    /// sorted shallower-first then lexicographic.
    pub fn snapshot_files(&self, limit: usize) -> (Vec<String>, bool) {
        let tree = self.ensure_tree();
        if limit == 0 {
            return (Vec::new(), !tree.files.is_empty());
        }
        let truncated = tree.truncated || tree.files.len() > limit;
        let out = tree.files.iter().take(limit).cloned().collect();
        (out, truncated)
    }

    /// Returns all indexed workspace-relative paths without copying when
    /// callers only need to iterate/filter.
    pub fn all_files_arc(&self) -> (Arc<IndexedFileTree>, usize) {
        let tree = self.ensure_tree();
        let len = tree.files.len();
        (tree, len)
    }

    /// Returns direct children of `abs_dir` from the cached tree (or scans that
    /// single directory once if not yet materialized).
    pub fn list_dir(&self, abs_dir: &Path) -> io::Result<Arc<[DirChild]>> {
        let canonical_dir = fs::canonicalize(abs_dir).unwrap_or_else(|_| abs_dir.to_path_buf());
        let needs_refresh = self.tree_needs_refresh();
        let watcher_active = self.watcher_active();
        if !needs_refresh {
            let tree = read_or_recover(&self.tree);
            if let Some(children) = tree.dirs.get(&canonical_dir) {
                return Ok(Arc::clone(children));
            }
        }
        if watcher_active && canonical_dir.starts_with(&self.canonical_root) {
            if let Some(children) = lock_or_recover(&self.lazy_dirs_cache).get(&canonical_dir).cloned() {
                return Ok(children);
            }
        }
        let raw_epoch_before = self.raw_dir_epoch.load(Ordering::Acquire);
        let children = scan_single_dir(&canonical_dir)?;
        let arc: Arc<[DirChild]> = Arc::from(children);
        if watcher_active && canonical_dir.starts_with(&self.canonical_root) {
            let mut lazy = lock_or_recover(&self.lazy_dirs_cache);
            if self.raw_dir_epoch.load(Ordering::Acquire) == raw_epoch_before {
                if lazy.len() >= MAX_RAW_DIR_CACHE_ENTRIES {
                    lazy.clear();
                }
                lazy.insert(canonical_dir, Arc::clone(&arc));
            }
        }
        Ok(arc)
    }

    /// Non-blocking RAM-only peek of a raw directory listing when FSEvents is active.
    pub fn peek_dir_raw_cached(&self, canonical_dir: &Path) -> Option<Arc<RawDirListing>> {
        if !self.watcher_active() {
            return None;
        }
        lock_or_recover(&self.raw_dir_cache)
            .get(canonical_dir)
            .cloned()
    }

    /// FSEvents-invalidated raw directory listing preserving exact `tools/list.rs`
    /// `read_dir` semantics (hidden/gitignored/symlink entries included, symlink
    /// targets followed for `is_dir`, lexicographically sorted by full entry path).
    /// Stored separately from gitignored `tree.dirs`.
    pub fn list_dir_raw_cached(&self, abs_dir: &Path) -> io::Result<Arc<RawDirListing>> {
        let watcher_active = self.watcher_active();
        if watcher_active {
            if let Some(hit) = lock_or_recover(&self.raw_dir_cache).get(abs_dir).cloned() {
                return Ok(hit);
            }
        }
        let canonical_dir = fs::canonicalize(abs_dir)?;
        if watcher_active && canonical_dir != abs_dir {
            if let Some(hit) = lock_or_recover(&self.raw_dir_cache)
                .get(&canonical_dir)
                .cloned()
            {
                return Ok(hit);
            }
        }
        let raw_epoch_before = self.raw_dir_epoch.load(Ordering::Acquire);
        let listing = Arc::new(scan_raw_dir(&canonical_dir)?);
        if watcher_active && canonical_dir.starts_with(&self.canonical_root) {
            let mut cache = lock_or_recover(&self.raw_dir_cache);
            if self.raw_dir_epoch.load(Ordering::Acquire) == raw_epoch_before {
                if cache.len() >= MAX_RAW_DIR_CACHE_ENTRIES {
                    cache.clear();
                }
                cache.insert(canonical_dir, Arc::clone(&listing));
            }
        }
        Ok(listing)
    }

    /// Strictly non-blocking RAM-only metadata helper for `slim.stat`.
    /// Returns `None` on miss without touching disk (`fs::metadata`).
    pub fn peek_stat_cached(&self, canonical_root: &Path, abs_path: &Path) -> Option<CachedFileStat> {
        let in_root = abs_path.starts_with(canonical_root)
            && abs_path.starts_with(&self.canonical_root);
        if !in_root {
            return None;
        }
        if let Some(cached) = self.peek_file_cached(abs_path) {
            return Some(CachedFileStat {
                exists: true,
                is_file: true,
                is_dir: false,
                bytes: Some(cached.version.len),
                lines: Some(cached.line_count()),
                modified_ms: system_time_to_ms(cached.version.modified),
                from_cache: true,
            });
        }
        if self.has_clean_dir(abs_path) {
            return Some(CachedFileStat {
                exists: true,
                is_file: false,
                is_dir: true,
                bytes: None,
                lines: None,
                modified_ms: None,
                from_cache: true,
            });
        }
        None
    }

    /// RAM-slab-first metadata helper for `slim.stat`. Serves hits from the
    /// FSEvents-validated slab (including O(1) `lines`) or clean `tree.dirs`
    /// with zero syscalls, falling back to `fs::metadata` on miss.
    pub fn stat_file_cached(&self, canonical_root: &Path, abs_path: &Path) -> CachedFileStat {
        let in_root = abs_path.starts_with(canonical_root)
            && abs_path.starts_with(&self.canonical_root);
        if in_root {
            if let Some(cached) = self.peek_file_cached(abs_path) {
                return CachedFileStat {
                    exists: true,
                    is_file: true,
                    is_dir: false,
                    bytes: Some(cached.version.len),
                    lines: Some(cached.line_count()),
                    modified_ms: system_time_to_ms(cached.version.modified),
                    from_cache: true,
                };
            }
            if self.has_clean_dir(abs_path) {
                return CachedFileStat {
                    exists: true,
                    is_file: false,
                    is_dir: true,
                    bytes: None,
                    lines: None,
                    modified_ms: None,
                    from_cache: true,
                };
            }
        }
        match fs::metadata(abs_path) {
            Ok(meta) => {
                let is_file = meta.is_file();
                let is_dir = meta.is_dir();
                let lines = if is_file && in_root {
                    lock_or_recover(&self.slab)
                        .get_matching_meta(abs_path, &meta)
                        .map(|cached| cached.line_count())
                } else {
                    None
                };
                CachedFileStat {
                    exists: true,
                    is_file,
                    is_dir,
                    bytes: is_file.then_some(meta.len()),
                    lines,
                    modified_ms: system_time_to_ms(meta.modified().ok()),
                    from_cache: false,
                }
            }
            Err(_) => CachedFileStat::default(),
        }
    }

    /// Reads a UTF-8 file from the shared RAM slab, verifying against `meta`
    /// and populating on miss. Used by [`crate::tools::read`] to avoid extra
    /// `open`/`read`/`Sha256` calls while remaining immune to sub-ms FSEvents lag.
    pub fn read_file_cached_with_meta(
        &self,
        abs_path: &Path,
        meta: &fs::Metadata,
    ) -> io::Result<Option<Arc<CachedFile>>> {
        if !meta.is_file() || meta.len() as usize > MAX_SLAB_FILE_BYTES {
            return Ok(None);
        }
        let epoch_before = self.fs_epoch();
        {
            let mut slab = lock_or_recover(&self.slab);
            if let Some(hit) = slab.get_matching_meta(abs_path, meta) {
                return Ok(Some(hit));
            }
            slab.record_miss();
        }
        let loaded = slab::load_utf8_for_slab(abs_path)?;
        if let Some(file) = loaded {
            let arc = Arc::new(file);
            let mut slab = lock_or_recover(&self.slab);
            if self.fs_epoch() == epoch_before {
                slab.insert(Arc::clone(&arc));
            }
            return Ok(Some(arc));
        }
        Ok(None)
    }

    /// Non-blocking RAM-only slab peek when the file watcher is active.
    /// Returns `None` on miss without touching disk so async callers can serve
    /// warm reads inline without spawning a blocking task.
    pub fn peek_file_cached(&self, abs_path: &Path) -> Option<Arc<CachedFile>> {
        if !self.watcher_active() {
            return None;
        }
        lock_or_recover(&self.slab).get_if_valid(abs_path, true)
    }

    /// Batch RAM-only slab peek acquiring the slab mutex once for all `paths`.
    /// Returns `None` if the watcher is inactive or any path misses the slab.
    pub fn peek_files_cached(&self, paths: &[PathBuf]) -> Option<Vec<Arc<CachedFile>>> {
        if !self.watcher_active() {
            return None;
        }
        let mut slab = lock_or_recover(&self.slab);
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            out.push(slab.get_if_valid(path, true)?);
        }
        Some(out)
    }

    /// Reads a UTF-8 file from the shared RAM slab, populating on miss.
    /// Returns `Ok(None)` for binary files or files exceeding [`MAX_SLAB_FILE_BYTES`].
    pub fn read_file_cached(&self, abs_path: &Path) -> io::Result<Option<Arc<CachedFile>>> {
        let epoch_before = self.fs_epoch();
        let trust = self.watcher_active();
        let need_stat = {
            let mut slab = lock_or_recover(&self.slab);
            if trust {
                if let Some(hit) = slab.get_if_valid(abs_path, true) {
                    return Ok(Some(hit));
                }
            }
            slab.contains_key(abs_path)
        };
        if need_stat {
            match fs::metadata(abs_path) {
                Ok(meta) => {
                    let mut slab = lock_or_recover(&self.slab);
                    if self.fs_epoch() == epoch_before {
                        if let Some(hit) = slab.get_matching_meta(abs_path, &meta) {
                            return Ok(Some(hit));
                        }
                    }
                    slab.record_miss();
                }
                Err(_) => {
                    let mut slab = lock_or_recover(&self.slab);
                    slab.remove(abs_path);
                    slab.record_miss();
                }
            }
        } else {
            lock_or_recover(&self.slab).record_miss();
        }
        let loaded = slab::load_utf8_for_slab(abs_path)?;
        if let Some(file) = loaded {
            let arc = Arc::new(file);
            let mut slab = lock_or_recover(&self.slab);
            if self.fs_epoch() == epoch_before {
                slab.insert(Arc::clone(&arc));
            }
            return Ok(Some(arc));
        }
        Ok(None)
    }

    /// Returns candidate file paths for a literal or case-insensitive search
    /// needle using the in-memory trigram index. Returns `None` if the index is
    /// still warming up or `needle.len() < 3`.
    pub fn search_candidates(&self, needle: &str) -> Option<Vec<PathBuf>> {
        let tri = read_or_recover(&self.trigrams);
        tri.query_candidates(needle)
    }

    /// Multi-query trigram candidate lookup under one `RwLock`, deduplicated by
    /// `u32` doc_id with optional workspace-relative `scope_prefix` applied
    /// before any caller cap.
    pub fn search_candidates_multi(
        &self,
        queries: &[&str],
        scope_prefix: Option<&str>,
    ) -> Option<Vec<TrigramCandidate>> {
        let tri = read_or_recover(&self.trigrams);
        tri.query_candidates_multi(queries, scope_prefix)
    }

    /// Fast-path candidate set for `search` and `find_case_variants` when the
    /// watcher is active, the file tree is clean & non-truncated, and the
    /// trigram index is ready. Returns the union of trigram candidates for all
    /// `patterns` plus any unindexed fallback text files (e.g. >2 MiB or
    /// minified files), restricted to `canonical_subtree`, eliminating a full
    /// filesystem walk.
    pub fn search_candidates_fast(
        &self,
        canonical_subtree: &Path,
        patterns: &[String],
    ) -> Option<Vec<PathBuf>> {
        if !self.watcher_active()
            || self.tree_dirty.load(Ordering::Acquire)
            || patterns.is_empty()
            || patterns.iter().any(|p| p.len() < 3)
        {
            return None;
        }
        {
            let tree = read_or_recover(&self.tree);
            if tree.built_at.is_none() || tree.truncated {
                return None;
            }
        }
        let tri = read_or_recover(&self.trigrams);
        if !tri.is_ready() {
            return None;
        }
        let mut union: HashSet<PathBuf> = HashSet::new();
        for pattern in patterns {
            let paths = tri.query_candidates(pattern)?;
            for path in paths {
                if path.starts_with(canonical_subtree) {
                    union.insert(path);
                }
            }
        }
        for path in tri.fallback_scan_paths() {
            if path.starts_with(canonical_subtree) {
                union.insert(path.clone());
            }
        }
        let mut out: Vec<PathBuf> = union.into_iter().collect();
        out.sort();
        Some(out)
    }

    pub fn binary_paths_under(&self, canonical_subtree: &Path) -> Vec<PathBuf> {
        read_or_recover(&self.trigrams)
            .binary_paths()
            .filter(|path| path.starts_with(canonical_subtree))
            .cloned()
            .collect()
    }

    /// Returns `true` when `abs_path` is already tracked in the ready trigram
    /// index as a live clean UTF-8 document (so absence from `search_candidates`
    /// proves the file cannot contain the needle).
    pub fn trigram_tracks_clean_file(&self, abs_path: &Path) -> bool {
        read_or_recover(&self.trigrams).tracks_clean_file(abs_path)
    }

    pub fn graph_definitions(&self, symbol: &str, limit: usize) -> Vec<GraphEdgeHit> {
        read_or_recover(&self.graph).definitions(symbol, limit)
    }

    pub fn graph_callers(&self, symbol: &str, limit: usize) -> Vec<GraphEdgeHit> {
        read_or_recover(&self.graph).callers(symbol, limit)
    }

    pub fn graph_callees(&self, rel_path: &str, symbol: &str, limit: usize) -> Vec<GraphEdgeHit> {
        read_or_recover(&self.graph).callees(rel_path, symbol, limit)
    }

    pub fn graph_imports(&self, rel_path: &str) -> (Vec<String>, Vec<String>) {
        read_or_recover(&self.graph).imports_and_importers(rel_path)
    }

    pub fn graph_tests_covering(&self, rel_path: &str, limit: usize) -> Vec<String> {
        read_or_recover(&self.graph).tests_covering(rel_path, limit)
    }

    pub fn graph_impact(&self, target: &str, depth: usize, limit: usize) -> ImpactReport {
        read_or_recover(&self.graph).impact(target, depth, limit)
    }

    pub fn graph_file_symbols(&self, rel_path: &str) -> Vec<GraphSymbol> {
        read_or_recover(&self.graph).file_symbols(rel_path)
    }

    pub fn query_context_hint(&self, prompt: &str, max_bytes: usize) -> Option<String> {
        let terms = graph::extract_query_terms(prompt);
        let tri_candidates: Vec<(String, Option<Vec<PathBuf>>)> = {
            let tri = read_or_recover(&self.trigrams);
            if !tri.is_ready() {
                Vec::new()
            } else {
                // Collect trigram candidate lists first so `self.trigrams` is released
                // before acquiring `self.graph` (`PI-B5`).
                terms
                    .iter()
                    .filter(|t| t.len() >= 4)
                    .map(|t| (t.clone(), tri.query_candidates(t)))
                    .collect()
            }
        };
        let graph = read_or_recover(&self.graph);
        graph.query_context_hint(
            prompt,
            |needle| {
                tri_candidates
                    .iter()
                    .find(|(k, _)| k == needle)
                    .and_then(|(_, v)| v.clone())
            },
            &self.canonical_root,
            max_bytes,
        )
    }

    /// Looks up a cached `code_intel` outcome valid for the current `fs_epoch`
    /// and backend `lsp_generation`. Returns `None` when the native filesystem
    /// watcher is inactive so external disk edits can never be hidden behind a
    /// stale cache entry.
    pub(crate) fn lookup_code_intel(
        &self,
        key: &str,
        lsp_generation: u64,
    ) -> Option<CachedCodeIntelOutcome> {
        if !self.watcher_active() {
            return None;
        }
        let epoch = self.fs_epoch();
        lock_or_recover(&self.code_intel_cache).get(key, epoch, lsp_generation)
    }

    /// Stores a clean, read-only `code_intel` outcome tagged with `epoch` and
    /// `lsp_generation`. Skips caching when the native filesystem watcher is
    /// inactive or `fs_epoch` advanced while the query ran.
    pub(crate) fn store_code_intel(
        &self,
        key: String,
        epoch: u64,
        lsp_generation: u64,
        outcome: CachedCodeIntelOutcome,
    ) {
        if !self.watcher_active() || self.fs_epoch() != epoch {
            return;
        }
        lock_or_recover(&self.code_intel_cache).insert(key, epoch, lsp_generation, outcome);
    }

    /// Synchronous invalidation/update invoked by `ToolRegistry` immediately
    /// after `write`, `patch`, or rollback — avoids any race with async FSEvents.
    ///
    /// `new_bytes`, when given, must be the exact bytes now on disk; a length
    /// mismatch with the file's metadata falls back to reading the file. With
    /// `None` the file is read once. Either way the slab keeps a warm entry
    /// stamped with the post-write metadata, so the next read is served from
    /// RAM and the watcher recognizes this write's FSEvents echo instead of
    /// re-indexing the file as an external change.
    pub fn notify_local_write(&self, abs_path: &Path, new_bytes: Option<&[u8]>) {
        self.notify_local_write_with_digest(abs_path, new_bytes, None);
    }

    /// Like [`Self::notify_local_write`], accepting an optional precomputed raw
    /// SHA-256 digest of `new_bytes` to avoid hashing the same buffer again when
    /// seeding the RAM slab.
    pub fn notify_local_write_with_digest(
        &self,
        abs_path: &Path,
        new_bytes: Option<&[u8]>,
        precomputed_sha256: Option<[u8; 32]>,
    ) {
        // Record the path in `local_writes` BEFORE advancing `fs_epoch` so
        // incremental consumers (such as `slim-lsp`'s O(k) refresh path) never
        // observe the new `fs_epoch` without seeing this path in
        // `local_writes_since(...)`.
        self.record_local_writes(&[abs_path.to_path_buf()]);
        self.fs_epoch.fetch_add(1, Ordering::AcqRel);
        self.git_dirty_epoch.fetch_add(1, Ordering::AcqRel);
        self.invalidate_raw_dir_for_path(abs_path);

        let mut full_meta = None;
        let mut disk_bytes: Option<Vec<u8>> = None;
        let max_read_bytes = MAX_SLAB_FILE_BYTES.max(trigram::MAX_INDEXED_FILE_BYTES);
        if let Some(supplied) = new_bytes {
            full_meta = fs::metadata(abs_path).ok().filter(|meta| meta.is_file());
            if let Some(meta) = full_meta.as_ref() {
                if supplied.len() as u64 != meta.len() {
                    if let Some((opened_meta, opened_bytes)) =
                        read_meta_and_bounded_bytes(abs_path, max_read_bytes)
                    {
                        full_meta = Some(opened_meta);
                        disk_bytes = opened_bytes;
                    }
                }
            }
        } else if let Some((opened_meta, opened_bytes)) =
            read_meta_and_bounded_bytes(abs_path, max_read_bytes)
        {
            full_meta = Some(opened_meta);
            disk_bytes = opened_bytes;
        }
        let meta = full_meta
            .as_ref()
            .filter(|meta| meta.len() <= trigram::MAX_INDEXED_FILE_BYTES as u64)
            .cloned();
        let rel_str_opt = abs_path
            .strip_prefix(&self.canonical_root)
            .ok()
            .map(|rel| rel.to_string_lossy().replace('\\', "/"));
        // Only mark the directory tree dirty when a file is created or deleted;
        // in-place edits of an already-indexed regular file keep the tree valid
        // and avoid an O(workspace) WalkBuilder rescan on every patch.
        let existing_in_tree = full_meta.is_some()
            && rel_str_opt.as_deref().is_some_and(|rel| {
                let tree = read_or_recover(&self.tree);
                tree.built_at.is_some() && tree.file_set.contains(rel)
            });
        if !existing_in_tree {
            self.tree_dirty.store(true, Ordering::Release);
            *lock_or_recover(&self.tree_digest_cache) = None;
        } else if let (Some(m), Some(rel)) = (&full_meta, &rel_str_opt) {
            let mut guard = lock_or_recover(&self.tree_digest_cache);
            if let Some(inc) = guard.as_mut() {
                if inc.upsert_meta(rel.clone(), m, true) {
                    self.same_tick_write_epoch.fetch_add(1, Ordering::AcqRel);
                }
            } else {
                self.same_tick_write_epoch.fetch_add(1, Ordering::AcqRel);
            }
        }
        let mut trusted_precomputed_sha256 = None;
        let bytes: Option<&[u8]> = match (&meta, new_bytes) {
            (None, _) => None,
            (Some(meta), Some(bytes)) if bytes.len() as u64 == meta.len() && disk_bytes.is_none() => {
                trusted_precomputed_sha256 = precomputed_sha256;
                Some(bytes)
            }
            (Some(_), _) => disk_bytes.as_deref(),
        };

        // Update or evict the slab entry immediately.
        let slab_text = bytes
            .filter(|bytes| {
                bytes.len() <= MAX_SLAB_FILE_BYTES && !bytes[..bytes.len().min(8192)].contains(&0)
            })
            .and_then(|bytes| std::str::from_utf8(bytes).ok());
        match (&meta, slab_text) {
            (Some(meta), Some(text)) => {
                let version = CachedFileVersion::from_metadata(meta);
                let cached = Arc::new(match trusted_precomputed_sha256 {
                    Some(sha256) => CachedFile::from_utf8_with_sha256(
                        abs_path.to_path_buf(),
                        version,
                        text.to_owned(),
                        sha256,
                    ),
                    None => CachedFile::from_utf8(
                        abs_path.to_path_buf(),
                        version,
                        text.to_owned(),
                    ),
                });
                lock_or_recover(&self.slab).insert_local_write(cached);
            }
            _ => lock_or_recover(&self.slab).remove(abs_path),
        }

        // Incrementally update trigram and graph indexes if ready.
        if let Ok(rel) = abs_path.strip_prefix(&self.canonical_root) {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let indexed = meta.as_ref().zip(bytes).map(|(meta, bytes)| {
                let (secs, nanos) = trigram::extract_mtime_parts(meta);
                (bytes, meta.len(), secs, nanos)
            });
            let head_binary = if indexed.is_none() && full_meta.is_some() {
                sniff_file_head_is_binary(abs_path)
            } else {
                None
            };
            {
                let mut tri = write_or_recover(&self.trigrams);
                if tri.is_ready() {
                    if let Some((bytes, len, secs, nanos)) = indexed {
                        tri.upsert_bytes(rel_str.clone(), abs_path.to_path_buf(), len, secs, nanos, bytes);
                    } else if full_meta.is_some() {
                        match head_binary {
                            Some(false) => tri.record_fallback_scan_path(
                                abs_path.to_path_buf(),
                                rel_str.clone(),
                            ),
                            Some(true) => tri.record_binary_path(
                                abs_path.to_path_buf(),
                                rel_str.clone(),
                            ),
                            None => tri.remove_path(abs_path),
                        }
                    } else {
                        tri.remove_path(abs_path);
                    }
                }
            }
            {
                let mut g = write_or_recover(&self.graph);
                if g.is_ready() {
                    if let Some((bytes, len, secs, nanos)) = indexed {
                        g.upsert_bytes(&rel_str, len, secs, nanos, bytes);
                    } else {
                        g.remove_rel(&rel_str);
                    }
                }
            }
        }

        self.fire_wake_hooks();
    }

    pub fn notify_local_delete(&self, abs_path: &Path) {
        self.fs_epoch.fetch_add(1, Ordering::AcqRel);
        self.external_fs_epoch.fetch_add(1, Ordering::AcqRel);
        self.git_dirty_epoch.fetch_add(1, Ordering::AcqRel);
        self.tree_dirty.store(true, Ordering::Release);
        self.invalidate_raw_dir_for_path(abs_path);
        if let Ok(rel) = abs_path.strip_prefix(&self.canonical_root) {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if let Some(inc) = lock_or_recover(&self.tree_digest_cache).as_mut() {
                inc.remove(&rel_str);
            }
            write_or_recover(&self.graph).remove_rel(&rel_str);
        } else {
            *lock_or_recover(&self.tree_digest_cache) = None;
        }
        lock_or_recover(&self.slab).remove(abs_path);
        write_or_recover(&self.trigrams).remove_path(abs_path);
        self.fire_wake_hooks();
    }

    /// Epoch bumped on external FSEvents, deletes, opaque workspace
    /// invalidations and [`Self::advance_external_epoch`], never by
    /// `notify_local_write` itself.
    pub fn external_fs_epoch(&self) -> u64 {
        self.external_fs_epoch.load(Ordering::Acquire)
    }

    /// Advances only `external_fs_epoch`, keeping the slab, code-intel cache and
    /// indexes: invalidates every consumer keyed on this epoch when the
    /// written paths are not known.
    pub fn advance_external_epoch(&self) {
        self.external_fs_epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// Records paths written locally (tool `write`/`patch`, rollbacks), already
    /// applied through [`Self::notify_local_write`]. Path-keyed consumers read
    /// them with [`Self::local_writes_since`] instead of a whole-epoch bump.
    pub fn record_local_writes(&self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        lock_or_recover(&self.local_writes).record(paths);
    }

    /// Cursor for [`Self::local_writes_since`]: the generation the next
    /// recorded write will get.
    pub fn local_write_generation(&self) -> u64 {
        lock_or_recover(&self.local_writes).next
    }

    /// Paths recorded at or after `generation` (`None` when older entries were
    /// dropped from the bounded log: the caller must then invalidate everything
    /// it keyed on paths) and the new cursor, read under one lock.
    pub fn local_writes_since(&self, generation: u64) -> (Option<Vec<PathBuf>>, u64) {
        let log = lock_or_recover(&self.local_writes);
        (log.since(generation), log.next)
    }

    fn invalidate_raw_dir_for_path(&self, abs_path: &Path) {
        self.raw_dir_epoch.fetch_add(1, Ordering::AcqRel);
        let mut lazy = lock_or_recover(&self.lazy_dirs_cache);
        if !lazy.is_empty() {
            lazy.remove(abs_path);
            if let Some(parent) = abs_path.parent() {
                lazy.remove(parent);
            }
        }
        drop(lazy);
        let mut cache = lock_or_recover(&self.raw_dir_cache);
        if cache.is_empty() {
            return;
        }
        cache.remove(abs_path);
        if let Some(parent) = abs_path.parent() {
            cache.remove(parent);
        }
    }

    /// Marks the whole workspace index dirty (e.g. after an opaque shell mutation).
    pub fn invalidate_workspace(&self) {
        self.fs_epoch.fetch_add(1, Ordering::AcqRel);
        self.any_fsevent_epoch.fetch_add(1, Ordering::AcqRel);
        self.external_fs_epoch.fetch_add(1, Ordering::AcqRel);
        self.git_dirty_epoch.fetch_add(1, Ordering::AcqRel);
        self.raw_dir_epoch.fetch_add(1, Ordering::AcqRel);
        self.tree_dirty.store(true, Ordering::Release);
        *lock_or_recover(&self.tree_digest_cache) = None;
        lock_or_recover(&self.lazy_dirs_cache).clear();
        lock_or_recover(&self.raw_dir_cache).clear();
        lock_or_recover(&self.slab).invalidate_unstat();
        self.invalidate_indexes_for_rescan();
        self.fire_wake_hooks();
    }

    /// Computes (and incrementally maintains when the watcher is active) a
    /// deterministic SHA-256 digest of the workspace tree (all tracked/untracked
    /// non-ignored files' relative path + length + mtime + `.git/HEAD` /
    /// `.git/index` metadata).
    ///
    /// Returns `None` if the workspace is truncated (`> TREE_WALK_MAX_FILES`).
    pub fn workspace_tree_digest(&self) -> Option<[u8; 32]> {
        if self.watcher_active() {
            let guard = lock_or_recover(&self.tree_digest_cache);
            if !self.tree_dirty.load(Ordering::Acquire) {
                if let Some(inc) = guard.as_ref() {
                    let write_epoch = self.same_tick_write_epoch.load(Ordering::Acquire);
                    return Some(inc.finalize_with_git(&self.canonical_root, write_epoch));
                }
            }
        }

        let epoch = self.fs_epoch();
        let write_epoch = self.same_tick_write_epoch.load(Ordering::Acquire);
        let tree = self.ensure_tree();
        if tree.truncated {
            return None;
        }
        let mut inc = IncrementalTreeDigest::new(tree.files.len());
        for rel in &tree.files {
            let abs = self.canonical_root.join(rel);
            let Ok(meta) = fs::metadata(&abs) else {
                continue;
            };
            inc.upsert_meta(rel.clone(), &meta, false);
        }
        let digest = inc.finalize_with_git(&self.canonical_root, write_epoch);
        let mut guard = lock_or_recover(&self.tree_digest_cache);
        if self.fs_epoch() == epoch && !self.tree_dirty.load(Ordering::Acquire) {
            *guard = Some(inc);
        }
        Some(digest)
    }

    fn tree_needs_refresh(&self) -> bool {
        if self.tree_dirty.load(Ordering::Acquire) {
            return true;
        }
        if !self.watcher_active() {
            let tree = read_or_recover(&self.tree);
            return tree
                .built_at
                .is_none_or(|t| t.elapsed() >= FALLBACK_TREE_TTL);
        }
        let tree = read_or_recover(&self.tree);
        tree.built_at.is_none()
    }

    fn ensure_tree(&self) -> Arc<IndexedFileTree> {
        if !self.tree_needs_refresh() {
            return Arc::clone(&read_or_recover(&self.tree));
        }
        let epoch_before = self.fs_epoch();
        let mut raw_tree = build_indexed_tree(&self.canonical_root);
        raw_tree.built_epoch = epoch_before;
        let rebuilt = Arc::new(raw_tree);
        let mut guard = write_or_recover(&self.tree);
        if guard.built_at.is_some() && guard.built_epoch > epoch_before {
            return Arc::clone(&*guard);
        }
        *guard = Arc::clone(&rebuilt);
        lock_or_recover(&self.lazy_dirs_cache).clear();
        if self.fs_epoch() == epoch_before {
            self.tree_dirty.store(false, Ordering::Release);
        }
        rebuilt
    }

    fn handle_fs_events(&self, paths: &[PathBuf], rescan_needed: bool) {
        if rescan_needed {
            // Kernel/user event drop or root change: drop all cached file bytes
            // so we never serve stale RAM content, and mark tree/digests/indexes dirty.
            self.raw_dir_epoch.fetch_add(1, Ordering::AcqRel);
            lock_or_recover(&self.lazy_dirs_cache).clear();
            lock_or_recover(&self.raw_dir_cache).clear();
            lock_or_recover(&self.slab).clear();
            self.fs_epoch.fetch_add(1, Ordering::AcqRel);
            self.any_fsevent_epoch.fetch_add(1, Ordering::AcqRel);
            self.external_fs_epoch.fetch_add(1, Ordering::AcqRel);
            self.git_dirty_epoch.fetch_add(1, Ordering::AcqRel);
            self.tree_dirty.store(true, Ordering::Release);
            *lock_or_recover(&self.tree_digest_cache) = None;
            self.invalidate_indexes_for_rescan();
            self.fire_wake_hooks();
        }
        // Invalidate raw directory listings BEFORE `is_ignored_fsevent_rel`
        // filters out `.git`, `.slim`, `SKIP_DIR_NAMES`, or macOS metadata files,
        // because `list_dir_raw_cached` preserves raw `read_dir` semantics.
        if !paths.is_empty() {
            self.raw_dir_epoch.fetch_add(1, Ordering::AcqRel);
            {
                let mut lazy = lock_or_recover(&self.lazy_dirs_cache);
                if !lazy.is_empty() {
                    lazy.retain(|k, _| {
                        !paths.iter().any(|raw| {
                            raw.starts_with(&self.canonical_root)
                                && (k == raw || k.starts_with(raw) || raw.parent() == Some(k.as_path()))
                        })
                    });
                }
            }
            let mut raw_dirs = lock_or_recover(&self.raw_dir_cache);
            if !raw_dirs.is_empty() {
                raw_dirs.retain(|k, _| {
                    !paths.iter().any(|raw| {
                        raw.starts_with(&self.canonical_root)
                            && (k == raw || k.starts_with(raw) || raw.parent() == Some(k.as_path()))
                    })
                });
            }
        }
        let mut ignored_paths = Vec::new();
        let mut relevant_paths = Vec::new();
        let mut git_touched = false;
        let mut saw_non_slim = false;
        for raw in paths {
            let rel = match raw.strip_prefix(&self.canonical_root) {
                Ok(r) => r,
                Err(_) => continue,
            };
            if !rel.components().any(|c| c.as_os_str() == ".slim") {
                saw_non_slim = true;
            }
            if is_ignored_fsevent_rel(rel, &mut git_touched) {
                ignored_paths.push(raw.clone());
                continue;
            }
            relevant_paths.push((raw.clone(), rel.to_path_buf()));
        }
        if saw_non_slim {
            self.any_fsevent_epoch.fetch_add(1, Ordering::AcqRel);
        }
        if !ignored_paths.is_empty() {
            // Evict matching paths/prefixes from `self.slab` (respecting the
            // `matches_local_write_meta` echo check) BEFORE skipping ignored folders
            // (`node_modules`, `dist`, `target`, `.git`, `.slim`) (`GAP-A3-2`).
            let candidate_ignored: Vec<PathBuf> = {
                let slab = lock_or_recover(&self.slab);
                if slab.stats().0 == 0 {
                    Vec::new()
                } else {
                    ignored_paths
                        .into_iter()
                        .filter(|p| !slab.keys_with_prefix(p).is_empty())
                        .collect()
                }
            };
            if !candidate_ignored.is_empty() {
                let ignored_metas: Vec<(PathBuf, Option<fs::Metadata>)> = candidate_ignored
                    .into_iter()
                    .map(|p| {
                        let meta = fs::metadata(&p).ok();
                        (p, meta)
                    })
                    .collect();
                let mut ignored_dir_candidates: Vec<PathBuf> = Vec::new();
                {
                    let mut slab = lock_or_recover(&self.slab);
                    for (path, meta) in &ignored_metas {
                        let echoed_local = meta
                            .as_ref()
                            .is_some_and(|m| slab.matches_local_write_meta(path, m));
                        if echoed_local {
                            continue;
                        }
                        match meta {
                            Some(m) if m.is_file() => {
                                if slab.get_matching_meta(path, m).is_none() {
                                    slab.remove(path);
                                }
                            }
                            Some(m) if m.is_dir() => {
                                ignored_dir_candidates.extend(slab.keys_with_prefix(path));
                            }
                            _ => {
                                slab.remove_path_or_prefix(path);
                            }
                        }
                    }
                }
                if !ignored_dir_candidates.is_empty() {
                    ignored_dir_candidates.sort();
                    ignored_dir_candidates.dedup();
                    let dir_child_metas: Vec<(PathBuf, Option<fs::Metadata>)> =
                        ignored_dir_candidates
                            .into_iter()
                            .map(|p| {
                                let m = fs::metadata(&p).ok();
                                (p, m)
                            })
                            .collect();
                    let mut slab = lock_or_recover(&self.slab);
                    for (child_path, child_meta) in dir_child_metas {
                        let echoed_local = child_meta
                            .as_ref()
                            .is_some_and(|m| slab.matches_local_write_meta(&child_path, m));
                        if echoed_local {
                            continue;
                        }
                        let still_fresh = child_meta.as_ref().is_some_and(|m| {
                            m.is_file() && slab.get_matching_meta(&child_path, m).is_some()
                        });
                        if !still_fresh {
                            slab.remove(&child_path);
                        }
                    }
                }
            }
        }
        if relevant_paths.is_empty() && !git_touched {
            return;
        }
        if !relevant_paths.is_empty() {
            // Collect metadata outside all locks (`PI-B1`).
            let path_metas: Vec<(PathBuf, PathBuf, Option<fs::Metadata>)> = relevant_paths
                .into_iter()
                .map(|(p, rel)| {
                    let meta = fs::metadata(&p).ok();
                    (p, rel, meta)
                })
                .collect();
            let mut external_paths: Vec<(PathBuf, PathBuf, Option<fs::Metadata>)> =
                Vec::with_capacity(path_metas.len());
            let mut live_dir_candidates: Vec<PathBuf> = Vec::new();
            let mut slab_removed_descendant = false;
            {
                let mut slab = lock_or_recover(&self.slab);
                for (path, rel, meta) in &path_metas {
                    let echoed_local = meta
                        .as_ref()
                        .is_some_and(|meta| slab.matches_local_write_meta(path, meta));
                    if !echoed_local {
                        external_paths.push((path.clone(), rel.clone(), meta.clone()));
                    }
                }
                if !external_paths.is_empty() {
                    self.fs_epoch.fetch_add(1, Ordering::AcqRel);
                    self.external_fs_epoch.fetch_add(1, Ordering::AcqRel);
                    self.git_dirty_epoch.fetch_add(1, Ordering::AcqRel);
                    for (path, _, meta) in &external_paths {
                        match meta {
                            Some(m) if m.is_file() => {
                                if slab.get_matching_meta(path, m).is_none() {
                                    slab.remove(path);
                                }
                            }
                            Some(m) if m.is_dir() => {
                                live_dir_candidates.extend(slab.keys_with_prefix(path));
                            }
                            _ => {
                                if slab.remove_path_or_prefix(path) {
                                    slab_removed_descendant = true;
                                }
                            }
                        }
                    }
                }
            }
            if !live_dir_candidates.is_empty() {
                live_dir_candidates.sort();
                live_dir_candidates.dedup();
                let dir_child_metas: Vec<(PathBuf, Option<fs::Metadata>)> = live_dir_candidates
                    .into_iter()
                    .map(|p| {
                        let m = fs::metadata(&p).ok();
                        (p, m)
                    })
                    .collect();
                let mut slab = lock_or_recover(&self.slab);
                for (child_path, child_meta) in dir_child_metas {
                    let still_fresh = child_meta
                        .as_ref()
                        .is_some_and(|m| m.is_file() && slab.get_matching_meta(&child_path, m).is_some());
                    if !still_fresh {
                        slab.remove(&child_path);
                        slab_removed_descendant = true;
                    }
                }
            }
            if external_paths.is_empty() {
                if git_touched {
                    self.git_dirty_epoch.fetch_add(1, Ordering::AcqRel);
                    self.fire_wake_hooks();
                }
                return;
            }
            // Snapshot tracked membership from `self.tree` briefly, then release `self.tree`
            // BEFORE performing any disk reads, `.gitignore` checks, or parsing (`PI-B1`, `PI-7`).
            let (tree_ready, membership_hits, dir_hits): (bool, Vec<bool>, bool) = {
                let tree = read_or_recover(&self.tree);
                let tree_ready = tree.built_at.is_some();
                let hits = external_paths
                    .iter()
                    .map(|(_, rel, _)| {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        tree_ready && tree.file_set.contains(&rel_str)
                    })
                    .collect();
                let known_dir_touched = external_paths.iter().any(|(path, _, meta)| {
                    meta.as_ref().is_some_and(|m| m.is_dir()) || tree.dirs.contains_key(path)
                });
                (tree_ready, hits, known_dir_touched)
            };

            let mut tree_membership_changed = !tree_ready || dir_hits || slab_removed_descendant;
            let mut dir_rescan_needed = dir_hits || slab_removed_descendant;

            struct FsFileSnapshot {
                len: u64,
                secs: u64,
                nanos: u32,
                trigrams: Option<Vec<[u8; 3]>>,
                is_binary: bool,
                graph_node: Option<graph::FileGraphNode>,
            }
            struct FsEventPayload {
                rel_str: String,
                path: PathBuf,
                live_meta: Option<fs::Metadata>,
                oversized_text: bool,
                oversized_binary: bool,
                snapshot: Option<FsFileSnapshot>,
            }
            let mut fs_payloads: Vec<FsEventPayload> = Vec::with_capacity(external_paths.len());
            for ((path, rel, cached_meta), already_tracked) in
                external_paths.into_iter().zip(membership_hits)
            {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                let is_dir = cached_meta.as_ref().is_some_and(|m| m.is_dir());
                let is_live_file = cached_meta.as_ref().is_some_and(|m| m.is_file());
                if !already_tracked && is_gitignored_rel(&self.canonical_root, &rel, is_dir) {
                    continue;
                }
                if is_dir {
                    dir_rescan_needed = true;
                }
                if !already_tracked || !is_live_file {
                    tree_membership_changed = true;
                }
                let live_meta = cached_meta.filter(|m| m.is_file());
                let mut oversized_text = false;
                let mut oversized_binary = false;
                let snapshot = live_meta.as_ref().and_then(|meta| {
                    if meta.len() > trigram::MAX_INDEXED_FILE_BYTES as u64 {
                        match sniff_file_head_is_binary(&path) {
                            Some(true) => oversized_binary = true,
                            Some(false) => oversized_text = true,
                            None => {}
                        }
                        return None;
                    }
                    let (secs, nanos) = trigram::extract_mtime_parts(meta);
                    let bytes = fs::read(&path).ok()?;
                    let is_binary = trigram::is_binary_bytes(&bytes);
                    let trigrams = if is_binary {
                        None
                    } else {
                        trigram::extract_unique_trigrams(&bytes)
                    };
                    let graph_node = graph::SemanticGraph::parse_bytes(
                        &rel_str,
                        meta.len(),
                        secs,
                        nanos,
                        &bytes,
                    );
                    Some(FsFileSnapshot {
                        len: meta.len(),
                        secs,
                        nanos,
                        trigrams,
                        is_binary,
                        graph_node,
                    })
                });
                fs_payloads.push(FsEventPayload {
                    rel_str,
                    path,
                    live_meta,
                    oversized_text,
                    oversized_binary,
                    snapshot,
                });
            }
            if tree_membership_changed {
                self.tree_dirty.store(true, Ordering::Release);
                *lock_or_recover(&self.tree_digest_cache) = None;
            } else if !fs_payloads.is_empty() {
                let mut guard = lock_or_recover(&self.tree_digest_cache);
                if let Some(inc) = guard.as_mut() {
                    for item in &fs_payloads {
                        if let Some(m) = &item.live_meta {
                            if inc.upsert_meta(item.rel_str.clone(), m, true) {
                                self.same_tick_write_epoch.fetch_add(1, Ordering::AcqRel);
                            }
                        } else {
                            inc.remove(&item.rel_str);
                        }
                    }
                } else {
                    self.same_tick_write_epoch.fetch_add(1, Ordering::AcqRel);
                }
            }
            let tri_snapshot_bytes = {
                let mut tri = write_or_recover(&self.trigrams);
                if tri.is_ready() {
                    for item in &fs_payloads {
                        if let Some(snap) = &item.snapshot {
                            if snap.is_binary {
                                tri.record_binary_path(item.path.clone(), item.rel_str.clone());
                            } else {
                                match &snap.trigrams {
                                    Some(tris) => tri.upsert_precomputed(
                                        item.rel_str.clone(),
                                        item.path.clone(),
                                        snap.len,
                                        snap.secs,
                                        snap.nanos,
                                        tris.clone(),
                                    ),
                                    None => tri.record_fallback_scan_path(
                                        item.path.clone(),
                                        item.rel_str.clone(),
                                    ),
                                }
                            }
                        } else if item.live_meta.is_some() {
                            if item.oversized_text {
                                tri.record_fallback_scan_path(
                                    item.path.clone(),
                                    item.rel_str.clone(),
                                );
                            } else if item.oversized_binary {
                                tri.record_binary_path(
                                    item.path.clone(),
                                    item.rel_str.clone(),
                                );
                            } else {
                                tri.remove_path(&item.path);
                            }
                        } else if tri.remove_path_or_prefix(&item.path) {
                            dir_rescan_needed = true;
                        }
                    }
                    (tri.dirty_count() >= 64).then(|| tri.encode_snapshot())
                } else {
                    None
                }
            };
            let graph_snapshot_nodes = {
                let mut g = write_or_recover(&self.graph);
                if g.is_ready() {
                    for item in &fs_payloads {
                        if let Some(snap) = &item.snapshot {
                            g.upsert_precomputed_node_deferred(
                                &item.rel_str,
                                snap.graph_node.clone(),
                            );
                        } else if g.remove_rel_or_prefix_deferred(&item.rel_str) {
                            dir_rescan_needed = true;
                        }
                    }
                    g.finish_batch_if_ready();
                    (g.dirty_count() >= 64).then(|| g.take_snapshot_nodes())
                } else {
                    None
                }
            };
            if dir_rescan_needed && !rescan_needed {
                self.invalidate_indexes_for_rescan();
            }
            // JSON serialization and disk snapshot writes run completely outside write guards (`PI-B1`).
            if let Some(buf) = tri_snapshot_bytes {
                let _ = trigram::TrigramIndex::write_snapshot_bytes(&self.canonical_root, &buf);
            }
            if let Some(nodes) = graph_snapshot_nodes {
                if let Ok(buf) = graph::SemanticGraph::serialize_snapshot_nodes(nodes) {
                    let _ = graph::SemanticGraph::write_snapshot_bytes(&self.canonical_root, &buf);
                }
            }
        } else if git_touched {
            self.git_dirty_epoch.fetch_add(1, Ordering::AcqRel);
        }
        self.fire_wake_hooks();
    }

    fn warm_trigram_index(&self) {
        let mut idx = trigram::TrigramIndex::load_snapshot(&self.canonical_root)
            .unwrap_or_default();
        let mut sem_graph = graph::SemanticGraph::load_snapshot(&self.canonical_root)
            .unwrap_or_default();
        let epoch_before = self.fs_epoch();
        let tree = self.ensure_tree();
        if self.fs_epoch() != epoch_before || self.trigram_warm_requested.load(Ordering::Acquire) {
            self.trigram_warm_requested.store(true, Ordering::Release);
            return;
        }
        let capped_len = tree.files.len().min(TRIGRAM_WARM_MAX_FILES);
        let mut live_set = HashSet::with_capacity(tree.files.len());
        let mut live_rels = HashSet::with_capacity(capped_len);
        let mut tri_changed = false;
        let mut graph_changed = false;

        // Track any non-binary files past TRIGRAM_WARM_MAX_FILES as fallback scan paths so
        // fast-path search never skips them, and record readable binary files too.
        for rel in tree.files.iter().skip(TRIGRAM_WARM_MAX_FILES) {
            let abs = self.canonical_root.join(rel);
            live_set.insert(abs.clone());
            match sniff_file_head_is_binary(&abs) {
                Some(false) => idx.record_fallback_scan_path(abs, rel.clone()),
                Some(true) => idx.record_binary_path(abs, rel.clone()),
                None => {}
            }
        }

        // Parallelize file stat + read + trigram extraction + semantic graph parsing,
        // and opportunistically seed `FileSlab` from bytes already read from disk.
        enum WarmItem {
            Indexed {
                rel: String,
                abs: PathBuf,
                len: u64,
                secs: u64,
                nanos: u32,
                trigrams: Option<Option<Vec<[u8; 3]>>>, // None = fresh/skip, Some(None) = binary/minified
                is_binary: bool,
                graph_node: Option<Option<graph::FileGraphNode>>, // None = fresh/skip
                slab_seed: Option<Arc<CachedFile>>,
            },
            OversizedFallback {
                rel: String,
                abs: PathBuf,
            },
            OversizedBinary {
                rel: String,
                abs: PathBuf,
            },
        }

        let files_slice = &tree.files[..capped_len];
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 8);
        let chunk_size = files_slice.len().div_ceil(workers).max(1);
        let root_ref = &self.canonical_root;
        let idx_ref = &idx;
        let graph_ref = &sem_graph;
        let seed_budget_used = std::sync::atomic::AtomicUsize::new(0);
        let seed_budget_ref = &seed_budget_used;

        let process_chunk = move |chunk: &[String]| {
            let mut local_live = Vec::with_capacity(chunk.len());
            let mut local_rels = Vec::with_capacity(chunk.len());
            let mut items = Vec::new();
            for rel in chunk {
                let abs = root_ref.join(rel);
                let Ok(meta) = fs::metadata(&abs) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                if meta.len() > trigram::MAX_INDEXED_FILE_BYTES as u64 {
                    local_live.push(abs.clone());
                    match sniff_file_head_is_binary(&abs) {
                        Some(false) => items.push(WarmItem::OversizedFallback {
                            rel: rel.clone(),
                            abs,
                        }),
                        Some(true) => items.push(WarmItem::OversizedBinary {
                            rel: rel.clone(),
                            abs,
                        }),
                        None => {}
                    }
                    continue;
                }
                local_live.push(abs.clone());
                local_rels.push(rel.clone());
                let (secs, nanos) = trigram::extract_mtime_parts(&meta);
                let tri_fresh = idx_ref.is_fresh(&abs, meta.len(), secs, nanos);
                let graph_fresh = graph_ref.is_fresh(rel, meta.len(), secs, nanos);
                if tri_fresh && graph_fresh {
                    continue;
                }
                let Ok(bytes) = fs::read(&abs) else {
                    continue;
                };
                let is_binary = trigram::is_binary_bytes(&bytes);
                let trigrams = if tri_fresh {
                    None
                } else if is_binary {
                    Some(None)
                } else {
                    Some(trigram::extract_unique_trigrams(&bytes))
                };
                let graph_node = if graph_fresh {
                    None
                } else {
                    Some(graph::SemanticGraph::parse_bytes(
                        rel,
                        meta.len(),
                        secs,
                        nanos,
                        &bytes,
                    ))
                };
                let slab_seed = if !is_binary
                    && bytes.len() <= WARM_SLAB_SEED_MAX_FILE_BYTES
                    && bytes.len() as u64 == meta.len()
                    && reserve_seed_budget(seed_budget_ref, bytes.len())
                {
                    match String::from_utf8(bytes) {
                        Ok(text) => Some(Arc::new(CachedFile::from_utf8(
                            abs.clone(),
                            CachedFileVersion::from_metadata(&meta),
                            text,
                        ))),
                        Err(err) => {
                            seed_budget_ref.fetch_sub(err.into_bytes().len(), Ordering::Relaxed);
                            None
                        }
                    }
                } else {
                    None
                };
                items.push(WarmItem::Indexed {
                    rel: rel.clone(),
                    abs,
                    len: meta.len(),
                    secs,
                    nanos,
                    trigrams,
                    is_binary,
                    graph_node,
                    slab_seed,
                });
            }
            (local_live, local_rels, items)
        };

        let worker_results: Vec<(Vec<PathBuf>, Vec<String>, Vec<WarmItem>)> =
            if files_slice.len() >= 32 && workers > 1 {
                std::thread::scope(|scope| {
                    let mut handles = Vec::new();
                    for chunk in files_slice.chunks(chunk_size) {
                        handles.push(scope.spawn(move || process_chunk(chunk)));
                    }
                    handles
                        .into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect()
                })
            } else {
                vec![process_chunk(files_slice)]
            };

        let mut slab_seeds: Vec<Arc<CachedFile>> = Vec::new();
        for (local_live, local_rels, items) in worker_results {
            live_set.extend(local_live);
            live_rels.extend(local_rels);
            for item in items {
                match item {
                    WarmItem::OversizedFallback { rel, abs } => {
                        idx.record_fallback_scan_path(abs, rel);
                    }
                    WarmItem::OversizedBinary { rel, abs } => {
                        idx.record_binary_path(abs, rel);
                    }
                    WarmItem::Indexed {
                        rel,
                        abs,
                        len,
                        secs,
                        nanos,
                        trigrams,
                        is_binary,
                        graph_node,
                        slab_seed,
                    } => {
                        if let Some(seed) = slab_seed {
                            slab_seeds.push(seed);
                        }
                        if let Some(tris) = trigrams {
                            match tris {
                                Some(t) => {
                                    idx.upsert_precomputed(
                                        rel.clone(),
                                        abs,
                                        len,
                                        secs,
                                        nanos,
                                        t,
                                    );
                                }
                                None if !is_binary => {
                                    idx.record_fallback_scan_path(abs, rel.clone());
                                }
                                None => {
                                    idx.record_binary_path(abs, rel.clone());
                                }
                            }
                            tri_changed = true;
                        }
                        if let Some(node) = graph_node {
                            sem_graph.upsert_precomputed_node(&rel, node);
                            graph_changed = true;
                        }
                    }
                }
            }
        }

        // Prune stale paths loaded from older disk snapshots.
        if idx.retain_live(&live_set) {
            tri_changed = true;
        }
        if sem_graph.retain_live_rel(&live_rels) {
            graph_changed = true;
        }

        #[cfg(test)]
        if let Some(hook) = lock_or_recover(&self.warm_test_hook).clone() {
            hook(self);
        }

        if self.trigram_warm_requested.load(Ordering::Acquire)
            || self.fs_epoch() != epoch_before
        {
            self.trigram_warm_requested.store(true, Ordering::Release);
            return;
        }
        if !slab_seeds.is_empty() {
            let mut slab = lock_or_recover(&self.slab);
            if self.fs_epoch() == epoch_before {
                for file in slab_seeds {
                    slab.seed_if_absent(file);
                }
            }
        }
        idx.mark_ready();
        sem_graph.mark_ready();
        // Encode snapshots before publishing, then re-verify epoch inside write locks
        // so concurrent mutations never leave stale `ready = true` indexes (`PI-6`).
        let tri_buf = (tri_changed && idx.doc_count() > 0).then(|| idx.encode_snapshot());
        let graph_buf = (graph_changed && sem_graph.file_count() > 0)
            .then(|| sem_graph.encode_snapshot().ok())
            .flatten();
        // Always lock trigrams before graph to keep lock ordering consistent.
        {
            let mut tri_guard = write_or_recover(&self.trigrams);
            let mut graph_guard = write_or_recover(&self.graph);
            if self.fs_epoch() != epoch_before
                || self.trigram_warm_requested.load(Ordering::Acquire)
            {
                self.trigram_warm_requested.store(true, Ordering::Release);
                return;
            }
            *tri_guard = idx;
            *graph_guard = sem_graph;
        }
        if let Some(buf) = tri_buf {
            let _ = trigram::TrigramIndex::write_snapshot_bytes(&self.canonical_root, &buf);
        }
        if let Some(buf) = graph_buf {
            let _ = graph::SemanticGraph::write_snapshot_bytes(&self.canonical_root, &buf);
        }
    }
}

fn sniff_file_head_is_binary(path: &Path) -> Option<bool> {
    use std::io::Read;
    let file = fs::File::open(path).ok()?;
    let mut buf = [0u8; 8 * 1024];
    let mut read_len = 0usize;
    let mut limited = file.take(buf.len() as u64);
    while read_len < buf.len() {
        match limited.read(&mut buf[read_len..]) {
            Ok(0) => break,
            Ok(n) => read_len += n,
            Err(_) => return None,
        }
    }
    Some(buf[..read_len].contains(&0))
}

fn read_meta_and_bounded_bytes(
    abs_path: &Path,
    max_bytes: usize,
) -> Option<(fs::Metadata, Option<Vec<u8>>)> {
    use std::io::Read;
    let mut file = fs::File::open(abs_path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() > max_bytes as u64 {
        return Some((meta, None));
    }
    let mut raw = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    file.by_ref()
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > max_bytes {
        return Some((meta, None));
    }
    let meta_after = file.metadata().ok()?;
    if !meta_after.is_file()
        || raw.len() as u64 != meta_after.len()
        || CachedFileVersion::from_metadata(&meta) != CachedFileVersion::from_metadata(&meta_after)
    {
        return None;
    }
    Some((meta_after, Some(raw)))
}

fn is_gitignored_rel(canonical_root: &Path, rel: &Path, is_dir: bool) -> bool {
    let mut builder = ignore::gitignore::GitignoreBuilder::new(canonical_root);
    let _ = builder.add(canonical_root.join(".gitignore"));
    let _ = builder.add(canonical_root.join(".git/info/exclude"));
    let mut cur = canonical_root.to_path_buf();
    if let Some(parent) = rel.parent() {
        for comp in parent.components() {
            cur.push(comp);
            let gi = cur.join(".gitignore");
            if gi.is_file() {
                let _ = builder.add(gi);
            }
        }
    }
    let Ok(matcher) = builder.build() else {
        return false;
    };
    matcher
        .matched_path_or_any_parents(canonical_root.join(rel), is_dir)
        .is_ignore()
}

fn is_ignored_fsevent_rel(rel: &Path, git_touched: &mut bool) -> bool {
    let mut saw_normal = false;
    let mut prev_was_git = false;
    for comp in rel.components() {
        let Some(name) = comp.as_os_str().to_str() else {
            continue;
        };
        saw_normal = true;
        if prev_was_git {
            if matches!(name, "HEAD" | "index" | "refs" | "packed-refs" | "MERGE_HEAD") {
                *git_touched = true;
            }
            return true;
        }
        if name == ".git" {
            prev_was_git = true;
            continue;
        }
        if name == ".slim" || SKIP_DIR_NAMES.contains(&name) {
            return true;
        }
    }
    if !saw_normal || prev_was_git {
        return true;
    }
    if rel
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_macos_metadata_file)
    {
        return true;
    }
    false
}

fn build_indexed_tree(canonical_root: &Path) -> IndexedFileTree {
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8);
    let mut builder = WalkBuilder::new(canonical_root);
    builder
        .hidden(false)
        .follow_links(false)
        .parents(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .threads(workers)
        .filter_entry(|entry| {
            let name = entry.file_name().to_str().unwrap_or("");
            if entry.depth() > 0 {
                if name == ".slim" || SKIP_DIR_NAMES.contains(&name) {
                    return false;
                }
                if is_macos_metadata_file(name) {
                    return false;
                }
            }
            true
        });

    type TreeWalkShard = (Vec<(usize, String)>, Vec<(PathBuf, DirChild)>);
    let file_counter = std::sync::atomic::AtomicUsize::new(0);
    let truncated_flag = AtomicBool::new(false);
    let shards: Mutex<Vec<TreeWalkShard>> = Mutex::new(Vec::new());

    struct ThreadShard<'a> {
        ranked: Vec<(usize, String)>,
        dirs: Vec<(PathBuf, DirChild)>,
        sink: &'a Mutex<Vec<TreeWalkShard>>,
    }

    impl Drop for ThreadShard<'_> {
        fn drop(&mut self) {
            if !self.ranked.is_empty() || !self.dirs.is_empty() {
                lock_or_recover(self.sink).push((
                    std::mem::take(&mut self.ranked),
                    std::mem::take(&mut self.dirs),
                ));
            }
        }
    }

    builder.build_parallel().run(|| {
        let mut shard = ThreadShard {
            ranked: Vec::new(),
            dirs: Vec::new(),
            sink: &shards,
        };
        let file_counter = &file_counter;
        let truncated_flag = &truncated_flag;
        Box::new(move |entry| {
            let Ok(entry) = entry else {
                return ignore::WalkState::Continue;
            };
            if entry.depth() == 0 {
                return ignore::WalkState::Continue;
            }
            let path = entry.path();
            let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
            let is_file = entry.file_type().is_some_and(|ft| ft.is_file());
            if !is_dir && !is_file {
                return ignore::WalkState::Continue;
            }
            if let (Some(parent), Some(name)) =
                (path.parent(), path.file_name().and_then(|n| n.to_str()))
            {
                shard.dirs.push((
                    parent.to_path_buf(),
                    DirChild {
                        name: name.to_owned(),
                        path: path.to_path_buf(),
                        is_dir,
                    },
                ));
            }
            if is_file {
                if file_counter.fetch_add(1, Ordering::Relaxed) >= TREE_WALK_MAX_FILES {
                    truncated_flag.store(true, Ordering::Relaxed);
                    return ignore::WalkState::Quit;
                }
                if let Ok(rel) = path.strip_prefix(canonical_root) {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    let depth = rel_str.bytes().filter(|&b| b == b'/').count();
                    shard.ranked.push((depth, rel_str));
                }
            }
            ignore::WalkState::Continue
        })
    });

    let mut ranked: Vec<(usize, String)> = Vec::new();
    let mut dirs_map: HashMap<PathBuf, BTreeMap<String, DirChild>> = HashMap::new();
    for (local_ranked, local_dirs) in lock_or_recover(&shards).drain(..) {
        ranked.extend(local_ranked);
        for (parent, child) in local_dirs {
            dirs_map
                .entry(parent)
                .or_default()
                .insert(child.name.clone(), child);
        }
    }
    let truncated = truncated_flag.load(Ordering::Relaxed);
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if ranked.len() > TREE_WALK_MAX_FILES {
        ranked.truncate(TREE_WALK_MAX_FILES);
    }
    let files: Vec<String> = ranked.into_iter().map(|(_, p)| p).collect();
    let file_set: HashSet<String> = files.iter().cloned().collect();
    let dirs = dirs_map
        .into_iter()
        .map(|(dir, entries)| {
            let mut list: Vec<DirChild> = entries.into_values().collect();
            list.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
            (dir, Arc::from(list))
        })
        .collect();

    IndexedFileTree {
        files,
        file_set,
        truncated,
        dirs,
        built_at: Some(Instant::now()),
        built_epoch: 0,
    }
}

fn reserve_seed_budget(counter: &std::sync::atomic::AtomicUsize, bytes: usize) -> bool {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let Some(next) = current.checked_add(bytes) else {
            return false;
        };
        if next > WARM_SLAB_SEED_MAX_TOTAL_BYTES {
            return false;
        }
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
}

fn system_time_to_ms(time: Option<std::time::SystemTime>) -> Option<u64> {
    time.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| u64::try_from(d.as_millis()).ok())
}

fn scan_raw_dir(canonical_dir: &Path) -> io::Result<RawDirListing> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(canonical_dir)? {
        if entries.len() >= MAX_RAW_DIR_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "directory exceeds the {MAX_RAW_DIR_ENTRIES} entry safety limit; pass a narrower path"
                ),
            ));
        }
        let entry = entry?;
        let entry_path = entry.path();
        let is_dir = match entry.file_type() {
            Ok(kind) if !kind.is_symlink() => kind.is_dir(),
            _ => entry_path.is_dir(),
        };
        entries.push(RawDirEntry {
            path: entry_path,
            is_dir,
        });
    }
    entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    let modified_nanos = fs::metadata(canonical_dir).ok().and_then(|meta| {
        meta.modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
    });
    let bytes_read = entries.iter().fold(0u64, |total, entry| {
        total.saturating_add(
            u64::try_from(entry.path.file_name().map(|name| name.len()).unwrap_or(0))
                .unwrap_or(u64::MAX),
        )
    });
    Ok(RawDirListing {
        entries,
        modified_nanos,
        bytes_read,
    })
}

fn scan_single_dir(dir: &Path) -> io::Result<Vec<DirChild>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".slim" || SKIP_DIR_NAMES.contains(&name.as_str()) || is_macos_metadata_file(&name) {
            continue;
        }
        let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
        out.push(DirChild {
            name,
            path: entry.path(),
            is_dir,
        });
    }
    out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "slim-project-index-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn slab_caches_utf8_outline_and_respects_local_writes() {
        let dir = make_temp_dir("slab");
        let file = dir.join("lib.rs");
        fs::write(&file, "pub fn alpha() -> u32 {\n    1\n}\n").unwrap();

        let daemon = for_workspace(&dir).expect("daemon");
        let canon_file = fs::canonicalize(&file).unwrap();
        let first = daemon.read_file_cached(&canon_file).unwrap().expect("cached");
        assert_eq!(first.line_count(), 3);
        assert_eq!(first.outline().len(), 1);
        assert_eq!(first.outline()[0].name, "alpha");

        // Second read must hit the RAM slab.
        let second = daemon.read_file_cached(&canon_file).unwrap().expect("hit");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(daemon.stats().slab_hits >= 1);

        // Local write advances fs_epoch and updates slab synchronously.
        let epoch_before = daemon.fs_epoch();
        let new_src = "pub fn beta() -> u32 {\n    2\n}\n";
        fs::write(&canon_file, new_src).unwrap();
        daemon.notify_local_write(&canon_file, Some(new_src.as_bytes()));
        assert!(daemon.fs_epoch() > epoch_before);
        let third = daemon.read_file_cached(&canon_file).unwrap().expect("updated");
        assert_eq!(third.outline()[0].name, "beta");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_write_without_bytes_keeps_slab_warm_and_suppresses_its_echo() {
        let dir = make_temp_dir("echo");
        let file = dir.join("lib.rs");
        fs::write(&file, "pub fn alpha() {}\n").unwrap();
        let daemon = for_workspace(&dir).expect("daemon");
        let canon_file = fs::canonicalize(&file).unwrap();
        daemon.read_file_cached(&canon_file).unwrap().expect("cached");

        fs::write(&canon_file, "pub fn gamma_echo() {}\n").unwrap();
        let external_before = daemon.external_fs_epoch();
        let fs_before = daemon.fs_epoch();
        daemon.notify_local_write(&canon_file, None);
        assert!(daemon.fs_epoch() > fs_before);
        assert_eq!(daemon.external_fs_epoch(), external_before);
        let misses_before = daemon.stats().slab_misses;
        let meta = fs::metadata(&canon_file).unwrap();
        let warm = daemon
            .read_file_cached_with_meta(&canon_file, &meta)
            .unwrap()
            .expect("warm");
        assert_eq!(&*warm.text, "pub fn gamma_echo() {}\n");
        assert_eq!(daemon.stats().slab_misses, misses_before, "served from RAM");

        // The watcher's echo of that write is recognized as local.
        let fs_after_write = daemon.fs_epoch();
        daemon.handle_fs_events(std::slice::from_ref(&canon_file), false);
        assert_eq!(daemon.external_fs_epoch(), external_before);
        assert_eq!(daemon.fs_epoch(), fs_after_write);

        // Bytes that do not match the file on disk are not trusted.
        daemon.notify_local_write(&canon_file, Some(b"short"));
        let meta = fs::metadata(&canon_file).unwrap();
        let reread = daemon
            .read_file_cached_with_meta(&canon_file, &meta)
            .unwrap()
            .expect("reread");
        assert_eq!(&*reread.text, "pub fn gamma_echo() {}\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trigram_index_filters_candidates_and_roundtrips_snapshot() {
        let dir = make_temp_dir("trigram");
        let a = dir.join("alpha.rs");
        let b = dir.join("beta.rs");
        fs::write(&a, "fn unique_needle_xyz() {}\n").unwrap();
        fs::write(&b, "fn other_symbol() {}\n").unwrap();

        let canon = fs::canonicalize(&dir).unwrap();
        let canon_a = fs::canonicalize(&a).unwrap();
        let canon_b = fs::canonicalize(&b).unwrap();

        let mut idx = trigram::TrigramIndex::default();
        idx.upsert_bytes("alpha.rs".into(), canon_a.clone(), 26, 1, 0, b"fn unique_needle_xyz() {}\n");
        idx.upsert_bytes("beta.rs".into(), canon_b.clone(), 21, 1, 0, b"fn other_symbol() {}\n");
        idx.mark_ready();

        let hits = idx.query_candidates("unique_needle").expect("candidates");
        assert_eq!(hits, vec![canon_a.clone()]);
        // Case-insensitive match uses the same lowercase trigram postings.
        let ci_hits = idx.query_candidates("UNIQUE_NEEDLE").expect("ci candidates");
        assert_eq!(ci_hits, vec![canon_a.clone()]);

        let snapshot_path = canon.join(".trigram-test.idx");
        idx.save_snapshot_to(&snapshot_path).expect("save snapshot");
        let mut reloaded =
            trigram::TrigramIndex::load_snapshot_from(&canon, &snapshot_path).expect("load snapshot");
        reloaded.mark_ready();
        assert_eq!(reloaded.query_candidates("other_symbol"), Some(vec![canon_b]));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_tree_digest_changes_on_file_edit() {
        let dir = make_temp_dir("digest");
        let f = dir.join("a.txt");
        fs::write(&f, "hello").unwrap();

        let daemon = for_workspace(&dir).expect("daemon");
        let d1 = daemon.workspace_tree_digest().expect("digest 1");
        let canon_f = fs::canonicalize(&f).unwrap();
        fs::write(&canon_f, "hello world!").unwrap();
        daemon.notify_local_write(&canon_f, Some(b"hello world!"));
        let d2 = daemon.workspace_tree_digest().expect("digest 2");
        assert_ne!(d1, d2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_fsevents_detects_external_write() {
        let dir = make_temp_dir("fsevents");
        let daemon = for_workspace(&dir).expect("daemon");
        assert!(daemon.watcher_active(), "FSEvents watcher should start on macOS");

        let epoch_before = daemon.fs_epoch();
        let target = dir.join("external.rs");
        fs::write(&target, "pub fn from_outside() {}\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && daemon.fs_epoch() == epoch_before {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            daemon.fs_epoch() > epoch_before,
            "FSEvents should advance fs_epoch after external write"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn warm_trigram_index_opportunistically_seeds_slab_within_caps() {
        let dir = make_temp_dir("warm-seed");
        let small_a = dir.join("a.rs");
        let small_b = dir.join("b.rs");
        let oversized = dir.join("big.txt");
        let binary = dir.join("bin.dat");
        fs::write(&small_a, "pub fn seeded_alpha() {}\n").unwrap();
        fs::write(&small_b, "pub fn seeded_beta() {}\n").unwrap();
        fs::write(&oversized, "x".repeat(WARM_SLAB_SEED_MAX_FILE_BYTES + 16)).unwrap();
        fs::write(&binary, b"\x00\x01\x02binary").unwrap();

        let daemon = for_workspace(&dir).expect("daemon");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !daemon.stats().trigram_ready {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(daemon.stats().trigram_ready);

        let canon_a = fs::canonicalize(&small_a).unwrap();
        let canon_b = fs::canonicalize(&small_b).unwrap();
        let canon_big = fs::canonicalize(&oversized).unwrap();
        let canon_bin = fs::canonicalize(&binary).unwrap();

        let misses_before = daemon.stats().slab_misses;
        let hit_a = daemon.read_file_cached(&canon_a).unwrap().expect("seeded a");
        let hit_b = daemon.read_file_cached(&canon_b).unwrap().expect("seeded b");
        assert_eq!(&*hit_a.text, "pub fn seeded_alpha() {}\n");
        assert_eq!(&*hit_b.text, "pub fn seeded_beta() {}\n");
        assert_eq!(
            daemon.stats().slab_misses,
            misses_before,
            "small UTF-8 files read during warm_trigram_index should be served from slab"
        );
        assert!(!lock_or_recover(&daemon.slab).contains_key(&canon_big));
        assert!(!lock_or_recover(&daemon.slab).contains_key(&canon_bin));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_candidates_multi_dedups_and_scopes_before_returning() {
        let dir = make_temp_dir("multi-tri");
        let canon = fs::canonicalize(&dir).unwrap();
        let mut idx = trigram::TrigramIndex::default();
        idx.upsert_bytes(
            "src/tools/a.rs".into(),
            canon.join("src/tools/a.rs"),
            32,
            1,
            0,
            b"fn alpha_token() { beta_token() }\n",
        );
        idx.upsert_bytes(
            "src/tools/b.rs".into(),
            canon.join("src/tools/b.rs"),
            20,
            1,
            0,
            b"fn beta_token() {}\n",
        );
        idx.upsert_bytes(
            "src/tools_extra/c.rs".into(),
            canon.join("src/tools_extra/c.rs"),
            20,
            1,
            0,
            b"fn alpha_token() {}\n",
        );
        idx.mark_ready();

        let all = idx
            .query_candidates_multi(&["alpha_token", "beta_token"], None)
            .expect("unscoped");
        assert_eq!(all.len(), 3);

        // Scope "src/tools" must include src/tools/{a,b}.rs and exclude src/tools_extra/c.rs.
        let scoped = idx
            .query_candidates_multi(&["alpha_token", "beta_token"], Some("./src/tools/"))
            .expect("scoped");
        assert_eq!(scoped.len(), 2);
        assert_eq!(scoped[0].rel_path, "src/tools/a.rs");
        assert_eq!(scoped[0].query_mask, 0b11);
        assert_eq!(scoped[1].rel_path, "src/tools/b.rs");
        assert_eq!(scoped[1].query_mask, 0b10);

        // Short query (<3 bytes) returns None.
        assert!(idx.query_candidates_multi(&["ab"], None).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_dir_raw_cached_preserves_hidden_ignored_symlinks_and_invalidates() {
        let dir = make_temp_dir("raw-dir");
        fs::write(dir.join(".gitignore"), "ignored.log\n").unwrap();
        fs::write(dir.join(".env"), "SECRET=1\n").unwrap();
        fs::write(dir.join("ignored.log"), "log\n").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("sub"), dir.join("sub_link")).unwrap();

        let daemon = for_workspace(&dir).expect("daemon");
        let canon = daemon.canonical_root().to_path_buf();
        let first = daemon.list_dir_raw_cached(&canon).expect("raw list 1");
        let names: Vec<String> = first
            .entries
            .iter()
            .map(|e| e.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&".gitignore".to_owned()));
        assert!(names.contains(&".env".to_owned()));
        assert!(names.contains(&"ignored.log".to_owned()));
        assert!(names.contains(&"sub".to_owned()));
        let sub_entry = first.entries.iter().find(|e| e.path.ends_with("sub")).unwrap();
        assert!(sub_entry.is_dir);
        #[cfg(unix)]
        {
            let link_entry = first
                .entries
                .iter()
                .find(|e| e.path.ends_with("sub_link"))
                .expect("symlink present");
            assert!(link_entry.is_dir, "symlink to dir must report is_dir=true");
        }
        // Strictly lexicographical path order (matching tools/list.rs).
        let mut sorted_paths: Vec<_> = first.entries.iter().map(|e| e.path.clone()).collect();
        sorted_paths.sort();
        assert_eq!(
            first.entries.iter().map(|e| e.path.clone()).collect::<Vec<_>>(),
            sorted_paths
        );

        if daemon.watcher_active() {
            let second = daemon.list_dir_raw_cached(&canon).expect("raw list 2");
            assert!(Arc::ptr_eq(&first, &second), "second call should hit raw_dir_cache");
        }

        // Local write invalidates cached parent directory immediately.
        let added = canon.join("new_file.txt");
        fs::write(&added, "hi\n").unwrap();
        daemon.notify_local_write(&added, Some(b"hi\n"));
        let third = daemon.list_dir_raw_cached(&canon).expect("raw list 3");
        assert!(!Arc::ptr_eq(&first, &third));
        assert!(third.entries.iter().any(|e| e.path.ends_with("new_file.txt")));

        // Ignored/hidden FSEvent (e.g. `.slim` or `.DS_Store`) must also invalidate raw_dir_cache.
        let ds_store = canon.join(".DS_Store");
        fs::write(&ds_store, "meta").unwrap();
        daemon.handle_fs_events(std::slice::from_ref(&ds_store), false);
        let fourth = daemon.list_dir_raw_cached(&canon).expect("raw list 4");
        assert!(fourth.entries.iter().any(|e| e.path.ends_with(".DS_Store")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stat_file_cached_serves_slab_and_clean_dir_and_falls_back() {
        let dir = make_temp_dir("stat-cached");
        fs::create_dir_all(dir.join("sub")).unwrap();
        let file = dir.join("sub/lib.rs");
        fs::write(&file, "line1\nline2\nline3\n").unwrap();

        let daemon = for_workspace(&dir).expect("daemon");
        let canon = daemon.canonical_root().to_path_buf();
        let canon_file = fs::canonicalize(&file).unwrap();
        let canon_sub = fs::canonicalize(dir.join("sub")).unwrap();

        let _ = daemon.read_file_cached(&canon_file).unwrap().expect("slab load");
        let _ = daemon.all_files_arc();

        let st_file = daemon.stat_file_cached(&canon, &canon_file);
        assert!(st_file.exists && st_file.is_file && !st_file.is_dir);
        assert_eq!(st_file.bytes, Some(18));
        assert_eq!(st_file.lines, Some(3));
        if daemon.watcher_active() {
            assert!(st_file.from_cache);
        }

        let st_dir = daemon.stat_file_cached(&canon, &canon_sub);
        assert!(st_dir.exists && st_dir.is_dir && !st_dir.is_file);
        if daemon.is_tree_clean() {
            assert!(st_dir.from_cache);
        }

        let st_missing = daemon.stat_file_cached(&canon, &canon.join("does_not_exist.rs"));
        assert!(!st_missing.exists && !st_missing.is_file && !st_missing.is_dir);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watcher_rapid_start_and_drop_does_not_deadlock() {
        let dir = make_temp_dir("watcher-drop");
        let canon = fs::canonicalize(&dir).unwrap();
        let cb: fsevents::FsChangeCallback = Arc::new(|_, _| {});
        for _ in 0..8 {
            let guard = fsevents::start_watcher(&canon, Arc::clone(&cb));
            drop(guard);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn has_cached_canonical_file_checks_containment_and_unstat_gen() {
        let dir = make_temp_dir("cached-canon-check");
        let outside = make_temp_dir("cached-canon-outside");
        let inside_file = dir.join("inside.rs");
        let outside_file = outside.join("outside.rs");
        fs::write(&inside_file, "fn inside() {}\n").unwrap();
        fs::write(&outside_file, "fn outside() {}\n").unwrap();

        let daemon = for_workspace(&dir).expect("daemon");
        let canon_inside = fs::canonicalize(&inside_file).unwrap();
        let canon_outside = fs::canonicalize(&outside_file).unwrap();
        let _ = daemon.read_file_cached(&canon_inside).unwrap();
        // Inject an external path directly to verify containment enforcement.
        if let Ok(Some(file)) = slab::load_utf8_for_slab(&canon_outside) {
            lock_or_recover(&daemon.slab).insert(Arc::new(file));
        }
        assert!(!daemon.has_cached_canonical_file(&canon_outside));
        if daemon.watcher_active() {
            assert!(daemon.has_cached_canonical_file(&canon_inside));
            lock_or_recover(&daemon.slab).invalidate_unstat();
            assert!(!daemon.has_cached_canonical_file(&canon_inside));
        }

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn query_candidates_multi_includes_fallback_and_rejects_corrupt_snapshot_len() {
        let dir = make_temp_dir("tri-fallback-corrupt");
        let canon = fs::canonicalize(&dir).unwrap();
        let mut idx = trigram::TrigramIndex::default();
        idx.record_fallback_scan_path(canon.join("docs/huge.txt"), "docs/huge.txt".into());
        idx.mark_ready();
        let cands = idx
            .query_candidates_multi(&["needle_here"], Some("docs"))
            .expect("ready");
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].rel_path, "docs/huge.txt");

        let corrupt = canon.join("bad.tri");
        let mut raw = Vec::new();
        raw.extend_from_slice(b"SLIMTRI1");
        raw.extend_from_slice(&u32::MAX.to_le_bytes());
        fs::write(&corrupt, raw).unwrap();
        let err = trigram::TrigramIndex::load_snapshot_from(&canon, &corrupt).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignored_fsevent_rel_checks_nested_components() {
        let mut git_touched = false;
        assert!(is_ignored_fsevent_rel(
            Path::new("apps/web/node_modules/pkg/index.js"),
            &mut git_touched
        ));
        assert!(is_ignored_fsevent_rel(
            Path::new("crates/core/target/debug/out.o"),
            &mut git_touched
        ));
        assert!(!is_ignored_fsevent_rel(
            Path::new("crates/core/src/lib.rs"),
            &mut git_touched
        ));
        assert!(!git_touched);
    }

    #[test]
    fn list_dir_does_not_cache_outside_workspace() {
        let dir = make_temp_dir("list-dir-ws");
        let outside = make_temp_dir("list-dir-outside");
        fs::write(outside.join("ext.txt"), "x").unwrap();
        let daemon = for_workspace(&dir).expect("daemon");
        let listing = daemon.list_dir(&outside).expect("outside dir readable");
        assert_eq!(listing.len(), 1);
        assert!(
            !lock_or_recover(&daemon.lazy_dirs_cache)
                .contains_key(&fs::canonicalize(&outside).unwrap())
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn handle_fs_events_dir_rename_evicts_descendants_and_reindexes_new_dir() {
        let dir = make_temp_dir("dir-rename");
        fs::create_dir_all(dir.join("old_pkg")).unwrap();
        fs::write(dir.join("old_pkg/mod.rs"), "pub fn renamed_token_xyz() {}\n").unwrap();
        let daemon = for_workspace(&dir).expect("daemon");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && (!daemon.stats().trigram_ready || !daemon.stats().graph_ready)
        {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(daemon.stats().trigram_ready && daemon.stats().graph_ready);

        let canon_old_dir = daemon.canonical_root().join("old_pkg");
        let canon_old_file = canon_old_dir.join("mod.rs");
        let _ = daemon.read_file_cached(&canon_old_file).unwrap();
        assert!(lock_or_recover(&daemon.slab).contains_key(&canon_old_file));

        let canon_new_dir = daemon.canonical_root().join("new_pkg");
        fs::rename(&canon_old_dir, &canon_new_dir).unwrap();
        daemon.handle_fs_events(&[canon_old_dir.clone(), canon_new_dir.clone()], false);

        assert!(!lock_or_recover(&daemon.slab).contains_key(&canon_old_file));
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let defs = daemon.graph_definitions("renamed_token_xyz", 4);
            if defs.iter().any(|d| d.rel_path == "new_pkg/mod.rs")
                && !defs.iter().any(|d| d.rel_path == "old_pkg/mod.rs")
            {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let defs = daemon.graph_definitions("renamed_token_xyz", 4);
        assert!(defs.iter().any(|d| d.rel_path == "new_pkg/mod.rs"));
        assert!(!defs.iter().any(|d| d.rel_path == "old_pkg/mod.rs"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn warm_trigram_index_aborts_on_concurrent_fs_epoch_bump() {
        let dir = make_temp_dir("warm-epoch-abort");
        let file = dir.join("a.rs");
        fs::write(&file, "pub fn warm_hook_target() {}\n").unwrap();
        let daemon = for_workspace(&dir).expect("daemon");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !daemon.stats().trigram_ready {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(daemon.stats().trigram_ready);

        // Reset trigram index and trigger a concurrent `fs_epoch` bump mid-warm.
        *write_or_recover(&daemon.trigrams) = trigram::TrigramIndex::default();
        daemon.trigram_warm_requested.store(false, Ordering::Release);
        *lock_or_recover(&daemon.warm_test_hook) = Some(Arc::new(|d| {
            d.fs_epoch.fetch_add(1, Ordering::AcqRel);
        }));

        daemon.warm_trigram_index();
        assert!(
            !daemon.stats().trigram_ready,
            "warm_trigram_index must not publish stale ready=true index after fs_epoch bump"
        );
        assert!(
            daemon.trigram_warm_requested.load(Ordering::Acquire),
            "warm_trigram_index must re-request warm when aborted by fs_epoch bump"
        );

        // Clear hook and re-run warm cleanly.
        *lock_or_recover(&daemon.warm_test_hook) = None;
        daemon.trigram_warm_requested.store(false, Ordering::Release);
        daemon.warm_trigram_index();
        assert!(daemon.stats().trigram_ready);
        let canon_file = fs::canonicalize(&file).unwrap();
        assert_eq!(
            daemon.search_candidates("warm_hook_target"),
            Some(vec![canon_file])
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handle_fs_events_evicts_ignored_dir_slab_and_tracks_any_fsevent_epoch() {
        let dir = make_temp_dir("ignored-slab-evict");
        fs::create_dir_all(dir.join("dist")).unwrap();
        fs::create_dir_all(dir.join(".slim")).unwrap();
        let dist_file = dir.join("dist/bundle.js");
        let slim_file = dir.join(".slim/session.jsonl");
        fs::write(&dist_file, "console.log('v1');").unwrap();
        fs::write(&slim_file, "s1").unwrap();

        let daemon = for_workspace(&dir).expect("daemon");
        let canon_dist = fs::canonicalize(&dist_file).unwrap();
        let canon_slim = fs::canonicalize(&slim_file).unwrap();

        let first = daemon
            .read_file_cached(&canon_dist)
            .unwrap()
            .expect("cached dist file");
        assert_eq!(&*first.text, "console.log('v1');");
        assert!(lock_or_recover(&daemon.slab).contains_key(&canon_dist));

        // `.slim` events must NOT bump `any_fsevent_epoch`.
        let any_before_slim = daemon.any_fsevent_epoch();
        daemon.handle_fs_events(std::slice::from_ref(&canon_slim), false);
        assert_eq!(daemon.any_fsevent_epoch(), any_before_slim);

        // External edit inside `dist/` evicts `self.slab` and bumps `any_fsevent_epoch`
        // without bumping `fs_epoch`.
        let fs_before = daemon.fs_epoch();
        let any_before = daemon.any_fsevent_epoch();
        fs::write(&canon_dist, "console.log('v2');").unwrap();
        daemon.handle_fs_events(std::slice::from_ref(&canon_dist), false);
        assert_eq!(daemon.fs_epoch(), fs_before);
        assert!(daemon.any_fsevent_epoch() > any_before);
        assert!(
            !lock_or_recover(&daemon.slab).contains_key(&canon_dist),
            "stale dist/ entry must be evicted from slab"
        );
        let refreshed = daemon
            .read_file_cached(&canon_dist)
            .unwrap()
            .expect("reread dist file");
        assert_eq!(&*refreshed.text, "console.log('v2');");

        // Local write echo on `dist/` preserves the warm slab entry via `matches_local_write_meta`.
        fs::write(&canon_dist, "console.log('v3');").unwrap();
        daemon.notify_local_write(&canon_dist, Some(b"console.log('v3');"));
        daemon.handle_fs_events(std::slice::from_ref(&canon_dist), false);
        assert!(lock_or_recover(&daemon.slab).contains_key(&canon_dist));
        let warm = daemon
            .read_file_cached(&canon_dist)
            .unwrap()
            .expect("warm dist file");
        assert_eq!(&*warm.text, "console.log('v3');");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trigram_records_binary_paths_for_regular_and_oversized_binaries() {
        let dir = make_temp_dir("binary-paths");
        let reg_warm = dir.join("reg_warm.bin");
        let big_warm = dir.join("big_warm.bin");
        fs::write(&reg_warm, b"\x00\x01reg_warm").unwrap();
        let mut oversized = vec![b'a'; trigram::MAX_INDEXED_FILE_BYTES + 32];
        oversized[0] = 0;
        fs::write(&big_warm, &oversized).unwrap();

        let daemon = for_workspace(&dir).expect("daemon");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !daemon.stats().trigram_ready {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(daemon.stats().trigram_ready);

        let canon_reg_warm = fs::canonicalize(&reg_warm).unwrap();
        let canon_big_warm = fs::canonicalize(&big_warm).unwrap();
        let bins = daemon.binary_paths_under(daemon.canonical_root());
        assert!(bins.contains(&canon_reg_warm), "warm regular binary missing: {bins:?}");
        assert!(bins.contains(&canon_big_warm), "warm oversized binary missing: {bins:?}");

        // External FSEvents for regular + oversized binary.
        let reg_fs = dir.join("reg_fs.bin");
        let big_fs = dir.join("big_fs.bin");
        fs::write(&reg_fs, b"\x00fs_reg").unwrap();
        fs::write(&big_fs, &oversized).unwrap();
        let canon_reg_fs = fs::canonicalize(&reg_fs).unwrap();
        let canon_big_fs = fs::canonicalize(&big_fs).unwrap();
        daemon.handle_fs_events(&[canon_reg_fs.clone(), canon_big_fs.clone()], false);
        let bins = daemon.binary_paths_under(daemon.canonical_root());
        assert!(bins.contains(&canon_reg_fs), "fsevent regular binary missing: {bins:?}");
        assert!(bins.contains(&canon_big_fs), "fsevent oversized binary missing: {bins:?}");

        // Local writes for regular + oversized binary.
        let reg_local = dir.join("reg_local.bin");
        let big_local = dir.join("big_local.bin");
        fs::write(&reg_local, b"\x00local_reg").unwrap();
        fs::write(&big_local, &oversized).unwrap();
        let canon_reg_local = fs::canonicalize(&reg_local).unwrap();
        let canon_big_local = fs::canonicalize(&big_local).unwrap();
        daemon.notify_local_write(&canon_reg_local, None);
        daemon.notify_local_write(&canon_big_local, None);
        let bins = daemon.binary_paths_under(daemon.canonical_root());
        assert!(bins.contains(&canon_reg_local), "local regular binary missing: {bins:?}");
        assert!(bins.contains(&canon_big_local), "local oversized binary missing: {bins:?}");

        let _ = fs::remove_dir_all(&dir);
    }
}
