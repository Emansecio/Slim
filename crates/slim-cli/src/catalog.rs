//! Shared disk-cache, memoization, and bounded HTTP fetch engine for provider
//! model catalogs. Enforces symlink refusal (`O_NOFOLLOW`), bounded reads,
//! cross-platform atomic replacement (`MoveFileExW` on Windows), and lazy HTTP
//! client initialization so offline paths never initialize TLS.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogSource {
    Live,
    Cache,
    Fallback,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DiskError {
    Missing,
    Unsafe,
    Oversized,
    Io,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FetchError {
    Unauthorized,
    Network,
    Oversized,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileStamp(SystemTime, u64);

pub(crate) struct MemoCache<T> {
    inner: OnceLock<Mutex<HashMap<PathBuf, (FileStamp, T)>>>,
}

impl<T: Clone> MemoCache<T> {
    pub(crate) const fn new() -> Self {
        Self {
            inner: OnceLock::new(),
        }
    }

    pub(crate) fn get(&self, path: &Path, stamp: Option<FileStamp>) -> Option<T> {
        let stamp = stamp?;
        let guard = self.inner.get()?.lock().ok()?;
        guard
            .get(path)
            .filter(|(s, _)| *s == stamp)
            .map(|(_, v)| v.clone())
    }

    pub(crate) fn insert(&self, path: &Path, stamp: Option<FileStamp>, value: T) {
        let Some(stamp) = stamp else { return };
        if let Ok(mut guard) = self.inner.get_or_init(|| Mutex::new(HashMap::new())).lock() {
            if guard.len() >= 8 {
                guard.clear();
            }
            guard.insert(path.to_path_buf(), (stamp, value));
        }
    }

    pub(crate) fn invalidate(&self, path: &Path) {
        if let Some(mutex) = self.inner.get() {
            if let Ok(mut guard) = mutex.lock() {
                guard.remove(path);
            }
        }
    }
}

pub(crate) fn resolve_cache_path(env_var: &str, filename: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(env_var) {
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    let home = crate::auth::user_home_var()?;
    (!home.is_empty()).then(|| PathBuf::from(home).join(".slim").join(filename))
}

pub(crate) fn inspect_cache_file(
    path: &Path,
    max_bytes: usize,
) -> Result<Option<FileStamp>, DiskError> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            DiskError::Missing
        } else {
            DiskError::Io
        }
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(DiskError::Unsafe);
    }
    if meta.len() > max_bytes as u64 {
        return Err(DiskError::Oversized);
    }
    Ok(meta.modified().ok().map(|m| FileStamp(m, meta.len())))
}

pub(crate) fn read_bounded(
    path: &Path,
    max_bytes: usize,
) -> Result<(Vec<u8>, Option<FileStamp>), DiskError> {
    let stamp = inspect_cache_file(path, max_bytes)?;
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => DiskError::Missing,
        _ if e.raw_os_error() == Some(libc_eloop()) => DiskError::Unsafe,
        _ => DiskError::Io,
    })?;
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| DiskError::Io)?;
    if bytes.len() > max_bytes {
        return Err(DiskError::Oversized);
    }
    Ok((bytes, stamp))
}

#[cfg(unix)]
const fn libc_eloop() -> i32 {
    libc::ELOOP
}

#[cfg(not(unix))]
const fn libc_eloop() -> i32 {
    -1
}

pub(crate) fn cache_is_fresh(path: &Path, ttl: Duration) -> bool {
    fs::symlink_metadata(path)
        .ok()
        .filter(|m| !m.file_type().is_symlink() && m.is_file() && m.len() > 0)
        .and_then(|m| m.modified().ok())
        .and_then(|m| m.elapsed().ok())
        .is_some_and(|age| age <= ttl)
}

pub(crate) fn write_atomic(
    path: &Path,
    temp_prefix: &str,
    bytes: &[u8],
    max_bytes: usize,
) -> Result<(), DiskError> {
    if bytes.len() > max_bytes {
        return Err(DiskError::Oversized);
    }
    if fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_symlink() || meta.is_dir())
    {
        return Err(DiskError::Unsafe);
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => Path::new("."),
        None => return Err(DiskError::Unsafe),
    };
    fs::create_dir_all(parent).map_err(|_| DiskError::Io)?;
    let tmp = parent.join(format!(
        "{temp_prefix}{}-{}.tmp",
        std::process::id(),
        TEMP_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|_| DiskError::Io)?;
        f.write_all(bytes)
            .and_then(|_| f.sync_all())
            .map_err(|_| DiskError::Io)?;
        drop(f);
        replace_file(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(windows)]
pub(crate) fn replace_file(source: &Path, destination: &Path) -> Result<(), DiskError> {
    use std::os::windows::ffi::OsStrExt;
    use std::time::Instant;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let src: Vec<u16> = source.as_os_str().encode_wide().chain([0]).collect();
    let dst: Vec<u16> = destination.as_os_str().encode_wide().chain([0]).collect();
    let deadline = Instant::now() + Duration::from_millis(250);
    let mut backoff_ms = 2u64;
    loop {
        let ok = unsafe {
            MoveFileExW(
                src.as_ptr(),
                dst.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(5 | 32 | 33)) || Instant::now() >= deadline {
            return Err(DiskError::Io);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(Duration::from_millis(backoff_ms).min(remaining));
        backoff_ms = (backoff_ms * 2).min(20);
    }
}

#[cfg(not(windows))]
pub(crate) fn replace_file(source: &Path, destination: &Path) -> Result<(), DiskError> {
    fs::rename(source, destination).map_err(|_| DiskError::Io)
}

pub(crate) fn http_client(timeout: Duration) -> Result<reqwest::Client, ()> {
    slim_core::provider::shared_http_client(timeout).map_err(|_| ())
}

pub(crate) async fn fetch_bounded(
    request: reqwest::RequestBuilder,
    max_bytes: usize,
) -> Result<Vec<u8>, FetchError> {
    let mut response = request.send().await.map_err(|_| FetchError::Network)?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(FetchError::Unauthorized);
    }
    if !status.is_success()
        || response
            .content_length()
            .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(FetchError::Network);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| FetchError::Network)? {
        let next = bytes
            .len()
            .checked_add(chunk.len())
            .ok_or(FetchError::Oversized)?;
        if next > max_bytes {
            return Err(FetchError::Oversized);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(crate) fn validate_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}
