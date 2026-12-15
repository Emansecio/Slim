//! Incremental in-memory trigram inverted index with atomic disk snapshot
//! (`.slim/cache/trigram.v1.idx`).
//!
//! Trigrams are normalized to ASCII lowercase so the same index accelerates
//! both case-sensitive literal searches and case-insensitive variant lookups.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const MAGIC: &[u8; 8] = b"SLIMTRI1";
pub(crate) const MAX_INDEXED_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_UNIQUE_TRIGRAMS_PER_FILE: usize = 65_536;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 128 * 1024 * 1024;
const MAX_SNAPSHOT_DOCS: usize = 2_000_000;

pub(crate) fn is_binary_bytes(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(BINARY_SNIFF_BYTES)].contains(&0)
}

pub(crate) fn is_binary_file_head(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return true;
    };
    let mut buf = [0u8; BINARY_SNIFF_BYTES];
    let mut read_len = 0usize;
    let mut limited = file.take(BINARY_SNIFF_BYTES as u64);
    while read_len < buf.len() {
        match limited.read(&mut buf[read_len..]) {
            Ok(0) => break,
            Ok(n) => read_len += n,
            Err(_) => return true,
        }
    }
    buf[..read_len].contains(&0)
}

#[derive(Clone, Debug)]
struct DocMeta {
    rel_path: String,
    abs_path: PathBuf,
    len: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    alive: bool,
}

/// Candidate document returned by [`TrigramIndex::query_candidates_multi`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrigramCandidate {
    pub rel_path: String,
    pub abs_path: PathBuf,
    /// Bitmask where bit `i` is set when `queries[i]` matched this document's trigrams.
    pub query_mask: u64,
}

/// Inverted trigram index over UTF-8 workspace files.
#[derive(Debug, Default)]
pub(crate) struct TrigramIndex {
    docs: Vec<DocMeta>,
    path_to_id: HashMap<PathBuf, u32>,
    postings: HashMap<[u8; 3], Vec<u32>>,
    /// Non-binary files that could not be trigram-indexed (e.g. >2 MiB,
    /// minified >=65k unique trigrams, or past `TRIGRAM_WARM_MAX_FILES`) mapped
    /// to their workspace-relative path so fast-path & multi-query searches scan them.
    fallback_scan_paths: HashMap<PathBuf, String>,
    binary_paths: HashMap<PathBuf, String>,
    live_docs: usize,
    tombstones: usize,
    ready: bool,
    dirty_since_save: usize,
}

impl TrigramIndex {
    pub(crate) fn is_ready(&self) -> bool {
        self.ready
    }

    pub(crate) fn mark_ready(&mut self) {
        self.ready = true;
    }

    pub(crate) fn mark_unready(&mut self) {
        self.ready = false;
    }

    pub(crate) fn doc_count(&self) -> usize {
        self.live_docs
    }

    pub(crate) fn dirty_count(&self) -> usize {
        self.dirty_since_save
    }

    /// Indexes or re-indexes a single UTF-8 file from already-loaded bytes.
    pub(crate) fn upsert_bytes(
        &mut self,
        rel_path: String,
        abs_path: PathBuf,
        len: u64,
        mtime_secs: u64,
        mtime_nanos: u32,
        bytes: &[u8],
    ) {
        if bytes.len() > MAX_INDEXED_FILE_BYTES {
            self.remove_path(&abs_path);
            if is_binary_bytes(bytes) {
                self.binary_paths.insert(abs_path, rel_path);
            } else {
                self.fallback_scan_paths.insert(abs_path, rel_path);
            }
            return;
        }
        if is_binary_bytes(bytes) {
            self.remove_path(&abs_path);
            self.binary_paths.insert(abs_path, rel_path);
            return;
        }
        let Some(trigrams) = extract_unique_trigrams(bytes) else {
            // File exceeds MAX_UNIQUE_TRIGRAMS_PER_FILE (e.g. minified JS/JSON):
            // do not keep a partial document in the index or searches would suffer
            // silent false negatives; track it in fallback_scan_paths so disk fallback scans it.
            self.remove_path(&abs_path);
            self.fallback_scan_paths.insert(abs_path, rel_path);
            return;
        };
        self.upsert_precomputed(rel_path, abs_path, len, mtime_secs, mtime_nanos, trigrams);
    }

    pub(crate) fn upsert_precomputed(
        &mut self,
        rel_path: String,
        abs_path: PathBuf,
        len: u64,
        mtime_secs: u64,
        mtime_nanos: u32,
        trigrams: Vec<[u8; 3]>,
    ) {
        self.fallback_scan_paths.remove(&abs_path);
        self.binary_paths.remove(&abs_path);
        if let Some(&old_id) = self.path_to_id.get(&abs_path) {
            if let Some(doc) = self.docs.get_mut(old_id as usize) {
                if doc.alive {
                    doc.alive = false;
                    self.live_docs = self.live_docs.saturating_sub(1);
                    self.tombstones = self.tombstones.saturating_add(1);
                }
            }
        }

        let Ok(doc_id) = u32::try_from(self.docs.len()) else {
            return;
        };
        self.docs.push(DocMeta {
            rel_path,
            abs_path: abs_path.clone(),
            len,
            mtime_secs,
            mtime_nanos,
            alive: true,
        });
        self.path_to_id.insert(abs_path, doc_id);
        self.live_docs = self.live_docs.saturating_add(1);
        self.dirty_since_save = self.dirty_since_save.saturating_add(1);

        for tri in trigrams {
            let list = self.postings.entry(tri).or_default();
            if list.last().copied() != Some(doc_id) {
                list.push(doc_id);
            }
        }

        if self.tombstones > 128 && self.tombstones * 4 > self.docs.len() {
            self.compact();
        }
    }

    pub(crate) fn record_fallback_scan_path(&mut self, abs_path: PathBuf, rel_path: String) {
        self.remove_path(&abs_path);
        self.fallback_scan_paths.insert(abs_path, rel_path);
    }

    pub(crate) fn record_binary_path(&mut self, abs_path: PathBuf, rel_path: String) {
        self.remove_path(&abs_path);
        self.binary_paths.insert(abs_path, rel_path);
    }

    pub(crate) fn fallback_scan_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.fallback_scan_paths.keys()
    }

    pub(crate) fn binary_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.binary_paths.keys()
    }

    pub(crate) fn remove_path(&mut self, abs_path: &Path) {
        self.fallback_scan_paths.remove(abs_path);
        self.binary_paths.remove(abs_path);
        if let Some(old_id) = self.path_to_id.remove(abs_path) {
            if let Some(doc) = self.docs.get_mut(old_id as usize) {
                if doc.alive {
                    doc.alive = false;
                    self.live_docs = self.live_docs.saturating_sub(1);
                    self.tombstones = self.tombstones.saturating_add(1);
                    self.dirty_since_save = self.dirty_since_save.saturating_add(1);
                }
            }
        }
    }

    /// Removes `abs_path` and any indexed or fallback descendants when a directory
    /// is deleted or moved (`PI-3`). Returns `true` if any strict descendant was removed.
    pub(crate) fn remove_path_or_prefix(&mut self, abs_path: &Path) -> bool {
        let mut to_remove: Vec<PathBuf> = self
            .path_to_id
            .keys()
            .filter(|p| *p == abs_path || p.starts_with(abs_path))
            .cloned()
            .collect();
        for p in self.fallback_scan_paths.keys() {
            if p == abs_path || p.starts_with(abs_path) {
                to_remove.push(p.clone());
            }
        }
        for p in self.binary_paths.keys() {
            if p == abs_path || p.starts_with(abs_path) {
                to_remove.push(p.clone());
            }
        }
        let mut removed_descendant = false;
        for p in to_remove {
            if p != abs_path {
                removed_descendant = true;
            }
            self.remove_path(&p);
        }
        removed_descendant
    }

    pub(crate) fn retain_live(&mut self, live: &HashSet<PathBuf>) -> bool {
        self.fallback_scan_paths.retain(|p, _| live.contains(p));
        self.binary_paths.retain(|p, _| live.contains(p));
        let stale: Vec<PathBuf> = self
            .path_to_id
            .keys()
            .filter(|p| !live.contains(*p))
            .cloned()
            .collect();
        if stale.is_empty() {
            return false;
        }
        for path in stale {
            self.remove_path(&path);
        }
        true
    }

    /// Returns true if the index already holds an up-to-date live entry for `abs_path`.
    pub(crate) fn is_fresh(&self, abs_path: &Path, len: u64, mtime_secs: u64, mtime_nanos: u32) -> bool {
        self.path_to_id
            .get(abs_path)
            .and_then(|&id| self.docs.get(id as usize))
            .is_some_and(|d| {
                d.alive && d.len == len && d.mtime_secs == mtime_secs && d.mtime_nanos == mtime_nanos
            })
    }

    fn query_doc_ids(&self, needle: &str) -> Option<Vec<u32>> {
        if !self.ready || needle.len() < 3 {
            return None;
        }
        let query_tris = extract_unique_trigrams(needle.as_bytes())?;
        if query_tris.is_empty() {
            return None;
        }
        let mut lists: Vec<&[u32]> = Vec::with_capacity(query_tris.len());
        for tri in &query_tris {
            match self.postings.get(tri) {
                Some(list) if !list.is_empty() => lists.push(list.as_slice()),
                _ => return Some(Vec::new()),
            }
        }
        lists.sort_by_key(|list| list.len());

        let mut acc: Vec<u32> = lists[0]
            .iter()
            .copied()
            .filter(|&id| self.docs.get(id as usize).is_some_and(|d| d.alive))
            .collect();
        for list in &lists[1..] {
            if acc.is_empty() {
                break;
            }
            acc = intersect_sorted(&acc, list);
        }
        Some(acc)
    }

    /// Returns candidate file paths that contain every trigram in `needle`.
    /// Returns `None` if the index is not ready or `needle` has fewer than 3 bytes.
    pub(crate) fn query_candidates(&self, needle: &str) -> Option<Vec<PathBuf>> {
        let acc = self.query_doc_ids(needle)?;
        let mut paths: Vec<PathBuf> = acc
            .into_iter()
            .filter_map(|id| self.docs.get(id as usize).filter(|d| d.alive).map(|d| d.abs_path.clone()))
            .collect();
        paths.sort();
        Some(paths)
    }

    /// Multi-query candidate lookup under a single lock, deduplicated by `u32`
    /// doc_id and filtered by optional workspace-relative `scope_prefix` before
    /// returning (so callers can apply caps strictly to in-scope files).
    /// Returns `None` if the index is not ready, `queries` is empty or exceeds 64,
    /// or any query has fewer than 3 bytes.
    pub(crate) fn query_candidates_multi(
        &self,
        queries: &[&str],
        scope_prefix: Option<&str>,
    ) -> Option<Vec<TrigramCandidate>> {
        if !self.ready || queries.is_empty() || queries.len() > 64 {
            return None;
        }
        let normalized_scope = scope_prefix
            .map(|p| p.trim_start_matches("./").trim_end_matches('/'))
            .filter(|p| !p.is_empty() && *p != ".");
        let in_scope = |rel: &str| match normalized_scope {
            None => true,
            Some(prefix) => {
                rel == prefix
                    || (rel.len() > prefix.len()
                        && rel.starts_with(prefix)
                        && rel.as_bytes()[prefix.len()] == b'/')
            }
        };

        let all_query_mask = if queries.len() == 64 {
            u64::MAX
        } else {
            (1u64 << queries.len()) - 1
        };

        if queries.len() == 1 {
            let ids = self.query_doc_ids(queries[0])?;
            let mut out: Vec<TrigramCandidate> = ids
                .into_iter()
                .filter_map(|id| {
                    let doc = self.docs.get(id as usize)?;
                    (doc.alive && in_scope(&doc.rel_path)).then(|| TrigramCandidate {
                        rel_path: doc.rel_path.clone(),
                        abs_path: doc.abs_path.clone(),
                        query_mask: 1u64,
                    })
                })
                .collect();
            for (abs_path, rel_path) in &self.fallback_scan_paths {
                if in_scope(rel_path) {
                    out.push(TrigramCandidate {
                        rel_path: rel_path.clone(),
                        abs_path: abs_path.clone(),
                        query_mask: 1u64,
                    });
                }
            }
            out.sort_by(|a, b| a.abs_path.cmp(&b.abs_path));
            return Some(out);
        }

        let mut masks: HashMap<u32, u64> = HashMap::new();
        for (q_idx, &needle) in queries.iter().enumerate() {
            let ids = self.query_doc_ids(needle)?;
            let bit = 1u64 << q_idx;
            for id in ids {
                if let Some(doc) = self.docs.get(id as usize) {
                    if doc.alive && in_scope(&doc.rel_path) {
                        *masks.entry(id).or_insert(0) |= bit;
                    }
                }
            }
        }
        let mut out: Vec<TrigramCandidate> = masks
            .into_iter()
            .filter_map(|(id, query_mask)| {
                let doc = self.docs.get(id as usize)?;
                doc.alive.then(|| TrigramCandidate {
                    rel_path: doc.rel_path.clone(),
                    abs_path: doc.abs_path.clone(),
                    query_mask,
                })
            })
            .collect();
        for (abs_path, rel_path) in &self.fallback_scan_paths {
            if in_scope(rel_path) {
                out.push(TrigramCandidate {
                    rel_path: rel_path.clone(),
                    abs_path: abs_path.clone(),
                    query_mask: all_query_mask,
                });
            }
        }
        out.sort_by(|a, b| a.abs_path.cmp(&b.abs_path));
        Some(out)
    }

    /// True when the trigram index is ready and currently tracks `abs_path` as
    /// a live clean UTF-8 document. Any unindexed file (binary, >2 MiB, or
    /// newly created and not yet ingested) returns `false` so search falls back
    /// to scanning it on disk instead of skipping it blindly.
    pub(crate) fn tracks_clean_file(&self, abs_path: &Path) -> bool {
        self.ready
            && self
                .path_to_id
                .get(abs_path)
                .and_then(|&id| self.docs.get(id as usize))
                .is_some_and(|doc| doc.alive)
    }

    /// Compacts dead tombstones out of `docs` and rewrites `postings` IDs densely.
    pub(crate) fn compact(&mut self) {
        if self.tombstones == 0 {
            return;
        }
        let mut remap: Vec<Option<u32>> = vec![None; self.docs.len()];
        let mut new_docs = Vec::with_capacity(self.live_docs);
        self.path_to_id.clear();
        for (old_id, doc) in self.docs.drain(..).enumerate() {
            if doc.alive {
                let new_id = new_docs.len() as u32;
                remap[old_id] = Some(new_id);
                self.path_to_id.insert(doc.abs_path.clone(), new_id);
                new_docs.push(doc);
            }
        }
        self.docs = new_docs;
        self.tombstones = 0;
        self.postings.retain(|_, list| {
            let mut write = 0usize;
            let mut last = None;
            for idx in 0..list.len() {
                if let Some(Some(new_id)) = remap.get(list[idx] as usize) {
                    if last != Some(*new_id) {
                        list[write] = *new_id;
                        write += 1;
                        last = Some(*new_id);
                    }
                }
            }
            list.truncate(write);
            !list.is_empty()
        });
    }

    /// Encodes a compact snapshot in memory and resets `dirty_since_save` so
    /// callers can perform disk I/O completely outside any index lock.
    pub(crate) fn encode_snapshot(&mut self) -> Vec<u8> {
        self.compact();
        let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&(self.docs.len() as u32).to_le_bytes());
        for doc in &self.docs {
            let path_bytes = doc.rel_path.as_bytes();
            buf.extend_from_slice(&(path_bytes.len() as u32).to_le_bytes());
            buf.extend_from_slice(path_bytes);
            buf.extend_from_slice(&doc.len.to_le_bytes());
            buf.extend_from_slice(&doc.mtime_secs.to_le_bytes());
            buf.extend_from_slice(&doc.mtime_nanos.to_le_bytes());
        }
        buf.extend_from_slice(&(self.postings.len() as u32).to_le_bytes());
        for (tri, list) in &self.postings {
            buf.extend_from_slice(tri);
            write_varint(&mut buf, list.len() as u32);
            let mut prev = 0u32;
            for &doc_id in list {
                let delta = doc_id.saturating_sub(prev);
                write_varint(&mut buf, delta);
                prev = doc_id;
            }
        }
        self.dirty_since_save = 0;
        buf
    }

    pub(crate) fn write_snapshot_bytes(canonical_root: &Path, buf: &[u8]) -> io::Result<()> {
        let target = snapshot_path_for(canonical_root)?;
        Self::write_snapshot_bytes_to(&target, buf)
    }

    pub(crate) fn write_snapshot_bytes_to(target: &Path, buf: &[u8]) -> io::Result<()> {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let Some(cache_dir) = target.parent() else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "no snapshot parent"));
        };
        fs::create_dir_all(cache_dir)?;
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = target.with_extension(format!("idx.{}.{seq}.tmp", std::process::id()));
        // Rebuildable cache file: atomic temp write + rename avoids partial reads
        // without paying an APFS/ext4 `fsync` barrier.
        let mut file = fs::File::create(&tmp)?;
        file.write_all(buf)?;
        drop(file);
        fs::rename(&tmp, target)?;
        Ok(())
    }

    /// Persists a compact snapshot to `~/.slim/cache/trigrams/<root-sha256>.v1.idx`
    /// without mutating the project workspace directory itself.
    #[allow(dead_code)]
    pub(crate) fn save_snapshot(&mut self, canonical_root: &Path) -> io::Result<()> {
        let buf = self.encode_snapshot();
        Self::write_snapshot_bytes(canonical_root, &buf)
    }

    #[allow(dead_code)]
    pub(crate) fn save_snapshot_to(&mut self, target: &Path) -> io::Result<()> {
        let buf = self.encode_snapshot();
        Self::write_snapshot_bytes_to(target, &buf)
    }

    /// Loads a previously saved snapshot if intact and matching `MAGIC`.
    pub(crate) fn load_snapshot(canonical_root: &Path) -> io::Result<Self> {
        let path = snapshot_path_for(canonical_root)?;
        Self::load_snapshot_from(canonical_root, &path)
    }

    pub(crate) fn load_snapshot_from(canonical_root: &Path, path: &Path) -> io::Result<Self> {
        let mut raw = Vec::new();
        fs::File::open(path)?
            .take((MAX_SNAPSHOT_BYTES + 1) as u64)
            .read_to_end(&mut raw)?;
        if raw.len() > MAX_SNAPSHOT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trigram snapshot exceeds size cap",
            ));
        }
        let mut cur = raw.as_slice();
        if cur.len() < MAGIC.len() || &cur[..MAGIC.len()] != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid trigram magic"));
        }
        cur = &cur[MAGIC.len()..];

        let doc_count = read_u32(&mut cur)? as usize;
        if doc_count > MAX_SNAPSHOT_DOCS || doc_count > cur.len() / 24 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "corrupt trigram doc_count",
            ));
        }
        let mut docs = Vec::with_capacity(doc_count);
        let mut path_to_id = HashMap::with_capacity(doc_count);
        for id in 0..doc_count {
            let path_len = read_u32(&mut cur)? as usize;
            if cur.len() < path_len {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated path"));
            }
            let rel_path = std::str::from_utf8(&cur[..path_len])
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "utf8 path"))?
                .to_owned();
            cur = &cur[path_len..];
            let len = read_u64(&mut cur)?;
            let mtime_secs = read_u64(&mut cur)?;
            let mtime_nanos = read_u32(&mut cur)?;
            let abs_path = canonical_root.join(&rel_path);
            path_to_id.insert(abs_path.clone(), id as u32);
            docs.push(DocMeta {
                rel_path,
                abs_path,
                len,
                mtime_secs,
                mtime_nanos,
                alive: true,
            });
        }

        let posting_count = read_u32(&mut cur)? as usize;
        if posting_count > cur.len() / 5 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "corrupt trigram posting_count",
            ));
        }
        let mut postings = HashMap::with_capacity(posting_count);
        for _ in 0..posting_count {
            if cur.len() < 3 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated trigram"));
            }
            let tri = [cur[0], cur[1], cur[2]];
            cur = &cur[3..];
            let count = read_varint(&mut cur)? as usize;
            if count > cur.len() || count > docs.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "corrupt trigram posting list length",
                ));
            }
            let mut list = Vec::with_capacity(count);
            let mut acc = 0u32;
            for _ in 0..count {
                let delta = read_varint(&mut cur)?;
                acc = acc.saturating_add(delta);
                if (acc as usize) < docs.len() {
                    list.push(acc);
                }
            }
            if !list.is_empty() {
                postings.insert(tri, list);
            }
        }

        Ok(Self {
            live_docs: docs.len(),
            docs,
            path_to_id,
            postings,
            fallback_scan_paths: HashMap::new(),
            binary_paths: HashMap::new(),
            tombstones: 0,
            ready: false,
            dirty_since_save: 0,
        })
    }
}

pub(crate) fn cache_subdir_path(
    subdir: &str,
    domain_tag: &str,
    canonical_root: &Path,
    ext: &str,
) -> io::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let base = if let Some(slim_home) = std::env::var_os("SLIM_HOME") {
        PathBuf::from(slim_home).join("cache").join(subdir)
    } else if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        PathBuf::from(home).join(".slim").join("cache").join(subdir)
    } else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no home directory for project index cache",
        ));
    };
    let mut hasher = Sha256::new();
    hasher.update(domain_tag.as_bytes());
    hasher.update(canonical_root.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        let _ = write!(hex, "{b:02x}");
    }
    Ok(base.join(format!("{hex}.{ext}")))
}

fn snapshot_path_for(canonical_root: &Path) -> io::Result<PathBuf> {
    cache_subdir_path("trigrams", "slim-trigram-root-v1\n", canonical_root, "v1.idx")
}

pub(crate) fn extract_mtime_parts(meta: &fs::Metadata) -> (u64, u32) {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()))
}

pub(crate) fn extract_unique_trigrams(bytes: &[u8]) -> Option<Vec<[u8; 3]>> {
    if bytes.len() < 3 {
        return Some(Vec::new());
    }
    let windows_len = bytes.len() - 2;
    let mut packed: Vec<u32> = Vec::with_capacity(windows_len.min(MAX_UNIQUE_TRIGRAMS_PER_FILE * 2));
    for win in bytes.windows(3) {
        let tri = ((win[0].to_ascii_lowercase() as u32) << 16)
            | ((win[1].to_ascii_lowercase() as u32) << 8)
            | (win[2].to_ascii_lowercase() as u32);
        packed.push(tri);
        if packed.len() >= MAX_UNIQUE_TRIGRAMS_PER_FILE * 2 {
            packed.sort_unstable();
            packed.dedup();
            if packed.len() >= MAX_UNIQUE_TRIGRAMS_PER_FILE {
                return None;
            }
        }
    }
    packed.sort_unstable();
    packed.dedup();
    if packed.len() >= MAX_UNIQUE_TRIGRAMS_PER_FILE {
        return None;
    }
    Some(
        packed
            .into_iter()
            .map(|tri| [((tri >> 16) & 0xff) as u8, ((tri >> 8) & 0xff) as u8, (tri & 0xff) as u8])
            .collect(),
    )
}

fn intersect_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    out
}

fn write_varint(buf: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

fn read_varint(cur: &mut &[u8]) -> io::Result<u32> {
    let mut out = 0u32;
    let mut shift = 0u32;
    loop {
        if cur.is_empty() || shift > 28 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "bad varint"));
        }
        let b = cur[0];
        *cur = &cur[1..];
        out |= u32::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok(out);
        }
        shift += 7;
    }
}

fn read_u32(cur: &mut &[u8]) -> io::Result<u32> {
    if cur.len() < 4 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated u32"));
    }
    let bytes: [u8; 4] = [cur[0], cur[1], cur[2], cur[3]];
    *cur = &cur[4..];
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(cur: &mut &[u8]) -> io::Result<u64> {
    if cur.len() < 8 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated u64"));
    }
    let bytes: [u8; 8] = [
        cur[0], cur[1], cur[2], cur[3], cur[4], cur[5], cur[6], cur[7],
    ];
    *cur = &cur[8..];
    Ok(u64::from_le_bytes(bytes))
}
