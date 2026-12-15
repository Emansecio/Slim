//! Shared UTF-8 file slab with line-start offsets, SHA-256 digests, and
//! lazy-cached structural [`OutlineSymbol`] extraction.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::tools::outline::{extract_outline, OutlineSymbol};

/// Total RAM budget per project for cached UTF-8 file contents (48 MiB).
pub const MAX_SLAB_BYTES: usize = 48 * 1024 * 1024;
/// Individual file size cap for caching in the slab (2 MiB).
pub const MAX_SLAB_FILE_BYTES: usize = 2 * 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

/// Lightweight file version stamp (length + mtime + ctime + platform file identity).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CachedFileVersion {
    pub len: u64,
    pub modified: Option<SystemTime>,
    pub ctime: Option<(i64, i64)>,
    pub dev_id: Option<u64>,
    pub file_id: Option<u64>,
}

impl CachedFileVersion {
    pub fn from_metadata(meta: &Metadata) -> Self {
        #[cfg(unix)]
        let (dev_id, file_id, ctime) = {
            use std::os::unix::fs::MetadataExt;
            (
                Some(meta.dev()),
                Some(meta.ino()),
                Some((meta.ctime(), meta.ctime_nsec())),
            )
        };
        #[cfg(not(unix))]
        let (dev_id, file_id, ctime) = (None, None, None);
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            ctime,
            dev_id,
            file_id,
        }
    }

    pub fn fast_stamp_file_id(&self) -> Option<String> {
        #[cfg(unix)]
        {
            return Some(format!("{}:{}", self.dev_id?, self.file_id?));
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

/// Immutable cached representation of a UTF-8 text file in RAM.
#[derive(Debug)]
pub struct CachedFile {
    pub path: PathBuf,
    pub version: CachedFileVersion,
    pub text: Arc<str>,
    pub line_starts: Arc<[u32]>,
    pub sha256: [u8; 32],
    /// Precomputed NUL-byte check so slab reads verify binary safety in O(1).
    pub has_nul: bool,
    outline: OnceLock<Arc<[OutlineSymbol]>>,
}

impl CachedFile {
    pub(crate) fn from_utf8(path: PathBuf, version: CachedFileVersion, text: String) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(text.as_bytes());
        let sha256: [u8; 32] = hasher.finalize().into();
        Self::from_utf8_with_sha256(path, version, text, sha256)
    }

    pub(crate) fn from_utf8_with_sha256(
        path: PathBuf,
        version: CachedFileVersion,
        text: String,
        sha256: [u8; 32],
    ) -> Self {
        let bytes = text.as_bytes();
        let has_nul = memchr::memchr(0, bytes).is_some();
        let line_starts = compute_line_starts(&text);
        Self {
            path,
            version,
            text: Arc::from(text),
            line_starts: Arc::from(line_starts),
            sha256,
            has_nul,
            outline: OnceLock::new(),
        }
    }

    /// Number of lines in `self.text` (0 for an empty file).
    pub fn line_count(&self) -> usize {
        if self.text.is_empty() {
            0
        } else {
            self.line_starts.len()
        }
    }

    /// Returns the cached structural outline for this file, extracting it once
    /// on first demand.
    pub fn outline(&self) -> Arc<[OutlineSymbol]> {
        Arc::clone(self.outline.get_or_init(|| {
            let symbols = extract_outline(&self.path, &self.text);
            Arc::from(symbols)
        }))
    }

    /// Returns the byte range in `self.text` covering 1-based lines `start_line..=end_line`.
    pub fn line_byte_range(&self, start_line: usize, end_line: usize) -> std::ops::Range<usize> {
        if self.text.is_empty() || start_line == 0 || end_line < start_line {
            return 0..0;
        }
        let total = self.line_starts.len();
        if start_line > total {
            return 0..0;
        }
        let start_byte = self.line_starts[start_line - 1] as usize;
        let end_byte = if end_line >= total {
            self.text.len()
        } else {
            self.line_starts[end_line] as usize
        };
        if start_byte <= end_byte && end_byte <= self.text.len() {
            start_byte..end_byte
        } else {
            0..0
        }
    }

    /// Returns a 1-based line slice (`start_line..=end_line`) if within bounds.
    pub fn line_slice(&self, start_line: usize, end_line: usize) -> &str {
        let range = self.line_byte_range(start_line, end_line);
        self.text.get(range).unwrap_or("")
    }
}

fn compute_line_starts(text: &str) -> Vec<u32> {
    if text.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut starts = Vec::with_capacity((bytes.len() / 40).max(8));
    starts.push(0);
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' && idx + 1 < bytes.len() {
            if let Ok(pos) = u32::try_from(idx + 1) {
                starts.push(pos);
            }
        }
    }
    starts
}

#[derive(Debug)]
struct SlabSlot {
    file: Arc<CachedFile>,
    last_used: u64,
    bytes: usize,
    verified_gen: u64,
    /// True only when this slot was populated synchronously by `notify_local_write`,
    /// so FSEvents echo suppression never mistakes an external write read/warmed
    /// ahead of FSEvents delivery for a local write echo.
    from_local_write: bool,
}

/// Bounded LRU cache of [`CachedFile`] entries shared by all sessions of a project.
#[derive(Debug)]
pub(crate) struct FileSlab {
    entries: HashMap<PathBuf, SlabSlot>,
    lru: BTreeSet<(u64, PathBuf)>,
    total_bytes: usize,
    max_bytes: usize,
    clock: u64,
    unstat_gen: u64,
    hits: u64,
    misses: u64,
}

impl FileSlab {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            lru: BTreeSet::new(),
            total_bytes: 0,
            max_bytes,
            clock: 0,
            unstat_gen: 0,
            hits: 0,
            misses: 0,
        }
    }

    pub(crate) fn invalidate_unstat(&mut self) {
        self.unstat_gen = self.unstat_gen.saturating_add(1);
    }

    pub(crate) fn contains_key(&self, path: &Path) -> bool {
        self.entries.contains_key(path)
    }

    pub(crate) fn contains_verified(&self, path: &Path) -> bool {
        self.entries
            .get(path)
            .is_some_and(|slot| slot.verified_gen == self.unstat_gen)
    }

    fn touch_lru(&mut self, path: &Path, old_ts: u64, new_ts: u64) {
        if old_ts != new_ts {
            self.lru.remove(&(old_ts, path.to_path_buf()));
            self.lru.insert((new_ts, path.to_path_buf()));
        }
    }

    pub(crate) fn stats(&self) -> (usize, usize, u64, u64) {
        (self.entries.len(), self.total_bytes, self.hits, self.misses)
    }

    /// Looks up `path` without calling `stat()` when `trust_watcher` is true.
    pub(crate) fn get_if_valid(
        &mut self,
        path: &Path,
        trust_watcher: bool,
    ) -> Option<Arc<CachedFile>> {
        if trust_watcher {
            if !self
                .entries
                .get(path)
                .is_some_and(|slot| slot.verified_gen == self.unstat_gen)
            {
                return None;
            }
        } else {
            if !self.entries.contains_key(path) {
                return None;
            }
            let meta = fs::metadata(path).ok()?;
            let current = CachedFileVersion::from_metadata(&meta);
            let matches = self
                .entries
                .get(path)
                .is_some_and(|slot| slot.file.version == current);
            if !matches {
                self.remove(path);
                return None;
            }
        }
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        let unstat_gen = self.unstat_gen;
        let mut touch_prev = None;
        let out = if let Some(slot) = self.entries.get_mut(path) {
            touch_prev = Some(slot.last_used);
            slot.last_used = clock;
            if !trust_watcher {
                slot.verified_gen = unstat_gen;
            }
            self.hits = self.hits.saturating_add(1);
            Some(Arc::clone(&slot.file))
        } else {
            None
        };
        if let Some(prev) = touch_prev {
            self.touch_lru(path, prev, clock);
        }
        out
    }

    /// Looks up `path` verifying against already-obtained `meta`.
    pub(crate) fn get_matching_meta(
        &mut self,
        path: &Path,
        meta: &Metadata,
    ) -> Option<Arc<CachedFile>> {
        let current = CachedFileVersion::from_metadata(meta);
        let matches = self
            .entries
            .get(path)
            .is_some_and(|slot| slot.file.version == current);
        if !matches {
            self.remove(path);
            return None;
        }
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        let unstat_gen = self.unstat_gen;
        let mut touch_prev = None;
        let out = if let Some(slot) = self.entries.get_mut(path) {
            touch_prev = Some(slot.last_used);
            slot.last_used = clock;
            slot.verified_gen = unstat_gen;
            self.hits = self.hits.saturating_add(1);
            Some(Arc::clone(&slot.file))
        } else {
            None
        };
        if let Some(prev) = touch_prev {
            self.touch_lru(path, prev, clock);
        }
        out
    }

    /// True when `path` was synchronously populated by `notify_local_write`
    /// and its cached version still matches on-disk `meta` (FSEvents echo).
    /// Consumes the single-use `from_local_write` flag once matched (`PI-15`).
    pub(crate) fn matches_local_write_meta(&mut self, path: &Path, meta: &Metadata) -> bool {
        let current = CachedFileVersion::from_metadata(meta);
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        let mut touch_prev = None;
        let matched = if let Some(slot) = self.entries.get_mut(path) {
            if slot.from_local_write && slot.file.version == current {
                slot.from_local_write = false;
                touch_prev = Some(slot.last_used);
                slot.last_used = clock;
                true
            } else {
                slot.from_local_write = false;
                false
            }
        } else {
            false
        };
        if let Some(prev) = touch_prev {
            self.touch_lru(path, prev, clock);
        }
        matched
    }

    pub(crate) fn record_miss(&mut self) {
        self.misses = self.misses.saturating_add(1);
    }

    pub(crate) fn insert(&mut self, file: Arc<CachedFile>) {
        self.insert_with_origin(file, false);
    }

    pub(crate) fn insert_local_write(&mut self, file: Arc<CachedFile>) {
        self.insert_with_origin(file, true);
    }

    fn insert_with_origin(&mut self, file: Arc<CachedFile>, from_local_write: bool) {
        let bytes = file.text.len();
        if bytes > MAX_SLAB_FILE_BYTES || bytes > self.max_bytes {
            self.remove(&file.path);
            return;
        }
        if let Some(prev) = self.entries.remove(&file.path) {
            self.lru.remove(&(prev.last_used, file.path.clone()));
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
        }
        while self.total_bytes.saturating_add(bytes) > self.max_bytes && !self.lru.is_empty() {
            let Some((_, oldest_key)) = self.lru.pop_first() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
        self.clock = self.clock.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.lru.insert((self.clock, file.path.clone()));
        self.entries.insert(
            file.path.clone(),
            SlabSlot {
                file,
                last_used: self.clock,
                bytes,
                verified_gen: self.unstat_gen,
                from_local_write,
            },
        );
    }

    /// Opportunistically seeds the slab during background warmup without
    /// overwriting existing entries or evicting user-read files.
    pub(crate) fn seed_if_absent(&mut self, file: Arc<CachedFile>) -> bool {
        let bytes = file.text.len();
        if bytes > MAX_SLAB_FILE_BYTES
            || self.entries.contains_key(&file.path)
            || self.total_bytes.saturating_add(bytes) > self.max_bytes
        {
            return false;
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.lru.insert((0, file.path.clone()));
        self.entries.insert(
            file.path.clone(),
            SlabSlot {
                file,
                // Lowest LRU priority so warm-seeded files evict before hot reads.
                last_used: 0,
                bytes,
                verified_gen: self.unstat_gen,
                from_local_write: false,
            },
        );
        true
    }

    pub(crate) fn remove(&mut self, path: &Path) {
        if let Some(removed) = self.entries.remove(path) {
            self.lru.remove(&(removed.last_used, path.to_path_buf()));
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
    }

    pub(crate) fn keys_with_prefix(&self, prefix: &Path) -> Vec<PathBuf> {
        self.entries
            .keys()
            .filter(|k| *k == prefix || k.starts_with(prefix))
            .cloned()
            .collect()
    }

    /// Removes `path` and any cached descendant under `path` (directory rename/delete).
    /// Returns `true` if any strict descendant under `path` was removed.
    pub(crate) fn remove_path_or_prefix(&mut self, path: &Path) -> bool {
        let matches: Vec<PathBuf> = self
            .entries
            .keys()
            .filter(|k| *k == path || k.starts_with(path))
            .cloned()
            .collect();
        let mut removed_descendant = false;
        for key in matches {
            if key != path {
                removed_descendant = true;
            }
            self.remove(&key);
        }
        removed_descendant
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.lru.clear();
        self.total_bytes = 0;
    }
}

/// Reads a UTF-8 file from disk if it fits [`MAX_SLAB_FILE_BYTES`] and is not binary.
/// Uses one opened FD and re-checks metadata after reading to eliminate path/in-place TOCTOU (`PI-14`).
pub(crate) fn load_utf8_for_slab(path: &Path) -> io::Result<Option<CachedFile>> {
    let mut file = fs::File::open(path)?;
    let meta_before = file.metadata()?;
    if !meta_before.is_file() || meta_before.len() as usize > MAX_SLAB_FILE_BYTES {
        return Ok(None);
    }
    let cap = (meta_before.len() as usize).min(MAX_SLAB_FILE_BYTES);
    let mut raw = Vec::with_capacity(cap);
    file.by_ref()
        .take((MAX_SLAB_FILE_BYTES + 1) as u64)
        .read_to_end(&mut raw)?;
    if raw.len() > MAX_SLAB_FILE_BYTES {
        return Ok(None);
    }
    let meta_after = file.metadata()?;
    if !meta_after.is_file() || raw.len() as u64 != meta_after.len() {
        return Ok(None);
    }
    let version_before = CachedFileVersion::from_metadata(&meta_before);
    let version = CachedFileVersion::from_metadata(&meta_after);
    if version_before != version {
        return Ok(None);
    }
    let sniff = &raw[..raw.len().min(BINARY_SNIFF_BYTES)];
    if sniff.contains(&0) {
        return Ok(None);
    }
    let Ok(text) = String::from_utf8(raw) else {
        return Ok(None);
    };
    Ok(Some(CachedFile::from_utf8(path.to_path_buf(), version, text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_version(len: u64, ino: u64) -> CachedFileVersion {
        CachedFileVersion {
            len,
            modified: Some(SystemTime::UNIX_EPOCH),
            ctime: Some((1, 0)),
            dev_id: Some(1),
            file_id: Some(ino),
        }
    }

    #[test]
    fn contains_verified_respects_invalidate_unstat_and_prefix_removal_clears_children() {
        let mut slab = FileSlab::new(4096);
        let a = Arc::new(CachedFile::from_utf8(
            PathBuf::from("/ws/dir/a.rs"),
            synthetic_version(1, 1),
            "a".into(),
        ));
        let b = Arc::new(CachedFile::from_utf8(
            PathBuf::from("/ws/dir_other/b.rs"),
            synthetic_version(1, 2),
            "b".into(),
        ));
        slab.insert(a);
        slab.insert(b);
        assert!(slab.contains_verified(Path::new("/ws/dir/a.rs")));

        slab.invalidate_unstat();
        assert!(slab.contains_key(Path::new("/ws/dir/a.rs")));
        assert!(!slab.contains_verified(Path::new("/ws/dir/a.rs")));

        assert!(slab.remove_path_or_prefix(Path::new("/ws/dir")));
        assert!(!slab.contains_key(Path::new("/ws/dir/a.rs")));
        assert!(slab.contains_key(Path::new("/ws/dir_other/b.rs")));
    }

    #[test]
    fn matches_local_write_meta_consumes_echo_flag_once() {
        let dir = std::env::temp_dir().join(format!(
            "slim-slab-echo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f.txt");
        fs::write(&file, "hello").unwrap();
        let meta = fs::metadata(&file).unwrap();

        let mut slab = FileSlab::new(4096);
        let cached = Arc::new(CachedFile::from_utf8(
            file.clone(),
            CachedFileVersion::from_metadata(&meta),
            "hello".into(),
        ));
        slab.insert_local_write(cached);
        assert!(slab.matches_local_write_meta(&file, &meta));
        assert!(!slab.matches_local_write_meta(&file, &meta));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn btree_lru_evicts_oldest_and_preserves_hot_entries() {
        let mut slab = FileSlab::new(10);
        let f1 = Arc::new(CachedFile::from_utf8(
            PathBuf::from("/ws/1.txt"),
            synthetic_version(5, 1),
            "12345".into(),
        ));
        let f2 = Arc::new(CachedFile::from_utf8(
            PathBuf::from("/ws/2.txt"),
            synthetic_version(5, 2),
            "67890".into(),
        ));
        let f3 = Arc::new(CachedFile::from_utf8(
            PathBuf::from("/ws/3.txt"),
            synthetic_version(5, 3),
            "abcde".into(),
        ));
        slab.insert(f1);
        slab.insert(f2);
        // Touch f1 so f2 becomes the LRU victim.
        assert!(slab.get_if_valid(Path::new("/ws/1.txt"), true).is_some());
        slab.insert(f3);
        assert!(slab.contains_key(Path::new("/ws/1.txt")));
        assert!(!slab.contains_key(Path::new("/ws/2.txt")));
        assert!(slab.contains_key(Path::new("/ws/3.txt")));
    }
}
