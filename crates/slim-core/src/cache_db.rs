//! Unified persistent L4 cache backed by SQLite WAL (`~/.slim/cache/l4-cache.sqlite`).
//!
//! Stores three strictly bounded, TTL-governed tables:
//! 1. `provider_responses`: deterministic non-tool LLM responses (titles, commit
//!    drafts, reviews, single-turn completions) keyed by SHA-256 v5 keys with
//!    stable tenant fingerprints (never raw credentials, never persisted under ZDR).
//! 2. `validation_receipts`: verified green build/test receipts keyed by
//!    `(canonical_cwd, normalized_cmd, workspace_tree_digest, env_digest)` so
//!    `@verifier` or repeat checks skip redundant runs when zero files changed.
//! 3. `http_catalogs`: remote model catalogs with `ETag` / `If-None-Match`
//!    revalidation (`304 Not Modified`).
//!
//! Kill-switch: `SLIM_L4_CACHE=0` disables disk persistence globally.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, LazyLock, Mutex,
};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS provider_responses (
    cache_key TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    last_hit_at INTEGER NOT NULL,
    ttl_secs INTEGER NOT NULL,
    expires_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_provider_responses_hit ON provider_responses(last_hit_at);
CREATE INDEX IF NOT EXISTS idx_provider_responses_created ON provider_responses(created_at);

CREATE TABLE IF NOT EXISTS validation_receipts (
    receipt_key TEXT PRIMARY KEY,
    canonical_cwd TEXT NOT NULL,
    command_norm TEXT NOT NULL,
    tree_digest BLOB NOT NULL,
    env_digest BLOB NOT NULL,
    exit_code INTEGER NOT NULL,
    stdout TEXT NOT NULL,
    stderr TEXT NOT NULL,
    duration_ms INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    ttl_secs INTEGER NOT NULL,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    expires_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_validation_receipts_created ON validation_receipts(created_at);

CREATE TABLE IF NOT EXISTS http_catalogs (
    url TEXT NOT NULL,
    scope_key TEXT NOT NULL,
    etag TEXT,
    body BLOB NOT NULL,
    fetched_at INTEGER NOT NULL,
    PRIMARY KEY (url, scope_key)
);
CREATE INDEX IF NOT EXISTS idx_http_catalogs_fetched ON http_catalogs(fetched_at);
"#;

const MAX_PROVIDER_CACHE_BYTES: i64 = 64 * 1024 * 1024;
const MAX_VALIDATION_CACHE_BYTES: i64 = 32 * 1024 * 1024;
const MAX_HTTP_CATALOG_BYTES: usize = 16 * 1024 * 1024;
const MAX_HTTP_CATALOG_ROWS: usize = 128;
const HTTP_CATALOG_MAX_AGE_SECS: i64 = 30 * 86_400;
const LAST_HIT_REFRESH_SECS: i64 = 3600;
pub const DEFAULT_PROVIDER_TTL_SECS: u64 = 24 * 3600;
pub const DEFAULT_VALIDATION_TTL_SECS: u64 = 600;

static PROVIDER_L4_HITS: AtomicU64 = AtomicU64::new(0);
static PROVIDER_L4_MISSES: AtomicU64 = AtomicU64::new(0);
static VALIDATION_HITS: AtomicU64 = AtomicU64::new(0);
static VALIDATION_MISSES: AtomicU64 = AtomicU64::new(0);
static CATALOG_304_HITS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CacheDbStats {
    pub provider_l4_hits: u64,
    pub provider_l4_misses: u64,
    pub validation_hits: u64,
    pub validation_misses: u64,
    pub catalog_304_hits: u64,
}

pub fn global_stats() -> CacheDbStats {
    CacheDbStats {
        provider_l4_hits: PROVIDER_L4_HITS.load(Ordering::Relaxed),
        provider_l4_misses: PROVIDER_L4_MISSES.load(Ordering::Relaxed),
        validation_hits: VALIDATION_HITS.load(Ordering::Relaxed),
        validation_misses: VALIDATION_MISSES.load(Ordering::Relaxed),
        catalog_304_hits: CATALOG_304_HITS.load(Ordering::Relaxed),
    }
}

pub fn record_validation_hit() {
    VALIDATION_HITS.fetch_add(1, Ordering::Relaxed);
}

pub fn record_validation_miss() {
    VALIDATION_MISSES.fetch_add(1, Ordering::Relaxed);
}

pub fn record_catalog_304_hit() {
    CATALOG_304_HITS.fetch_add(1, Ordering::Relaxed);
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredValidationReceipt {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub created_at: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredCatalog {
    pub etag: Option<String>,
    pub body: Vec<u8>,
    pub fetched_at: u64,
}

/// Thread-safe handle to the SQLite WAL L4 cache database.
pub struct CacheDb {
    conn: Mutex<Connection>,
    /// Provider-response writes so far; pruning is amortized over them.
    provider_puts: AtomicU64,
    /// Payload bytes written since the last provider-table prune.
    provider_bytes_since_prune: AtomicU64,
    /// Validation-receipt writes so far; pruning is amortized over them.
    validation_puts: AtomicU64,
}

/// The provider table is pruned on the first write, then once every this many
/// writes...
const PROVIDER_PRUNE_EVERY: u64 = 16;
/// ...or as soon as this many payload bytes arrived since the last prune, so
/// the table never exceeds its byte budget by more than this (plus one entry).
const PROVIDER_PRUNE_BYTES: u64 = 8 * 1024 * 1024;

impl std::fmt::Debug for CacheDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheDb").finish_non_exhaustive()
    }
}

static DEFAULT_DB: LazyLock<Mutex<Option<(PathBuf, Arc<CacheDb>)>>> =
    LazyLock::new(|| Mutex::new(None));

fn env_disabled() -> bool {
    std::env::var("SLIM_L4_CACHE")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "0" | "false" | "FALSE" | "off" | "OFF"))
}

pub fn default_cache_db_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("SLIM_L4_CACHE_PATH") {
        if !explicit.is_empty() {
            return Some(PathBuf::from(explicit));
        }
    }
    if let Some(slim_home) = std::env::var_os("SLIM_HOME") {
        if !slim_home.is_empty() {
            return Some(PathBuf::from(slim_home).join("cache").join("l4-cache.sqlite"));
        }
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(
        PathBuf::from(home)
            .join(".slim")
            .join("cache")
            .join("l4-cache.sqlite"),
    )
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn clamp_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn is_corruption_error_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("malformed")
        || lower.contains("not a database")
        || lower.contains("corrupt")
        || lower.contains("file is encrypted")
}

fn quarantine_corrupt_db(path: &Path) {
    let ts = now_unix_secs();
    let quarantine = PathBuf::from(format!("{}.corrupt.{}.{ts}", path.display(), std::process::id()));
    let _ = fs::rename(path, &quarantine);
    let _ = fs::remove_file(PathBuf::from(format!("{}-wal", path.display())));
    let _ = fs::remove_file(PathBuf::from(format!("{}-shm", path.display())));
}

impl CacheDb {
    /// Returns the shared process-wide L4 database, or `None` when disabled by
    /// `SLIM_L4_CACHE=0` or when disk initialization fails (retryable on later calls, `CP-7`).
    pub fn default_shared() -> Option<Arc<Self>> {
        if env_disabled() {
            return None;
        }
        let path = default_cache_db_path()?;
        let mut guard = DEFAULT_DB.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_path, db)) = guard.as_ref() {
            if cached_path == &path {
                return Some(Arc::clone(db));
            }
        }
        let db = Arc::new(Self::open(&path).ok()?);
        *guard = Some((path, Arc::clone(&db)));
        Some(db)
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| format!("create cache dir: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        match Self::open_once(path) {
            Ok(db) => Ok(db),
            Err(err) if is_corruption_error_msg(&err) => {
                quarantine_corrupt_db(path);
                Self::open_once(path)
            }
            Err(err) => Err(err),
        }
    }

    fn open_once(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| format!("open cache db: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        configure_connection(&conn)?;
        Ok(Self::from_connection(conn))
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("open memory db: {e}"))?;
        configure_connection(&conn)?;
        Ok(Self::from_connection(conn))
    }

    fn from_connection(conn: Connection) -> Self {
        Self {
            conn: Mutex::new(conn),
            provider_puts: AtomicU64::new(0),
            provider_bytes_since_prune: AtomicU64::new(0),
            validation_puts: AtomicU64::new(0),
        }
    }

    /// Whether this provider-response write (of `size` bytes) runs the prune:
    /// TTL expiry plus the byte-budget eviction. Called with the connection
    /// lock held, so the counters move together.
    fn provider_prune_due(&self, size: u64) -> bool {
        let puts = self.provider_puts.fetch_add(1, Ordering::Relaxed);
        let bytes = self
            .provider_bytes_since_prune
            .fetch_add(size, Ordering::Relaxed)
            .saturating_add(size);
        if puts % PROVIDER_PRUNE_EVERY == 0 || bytes >= PROVIDER_PRUNE_BYTES {
            self.provider_bytes_since_prune.store(0, Ordering::Relaxed);
            return true;
        }
        false
    }

    fn lock_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- 1. Provider responses -------------------------------------------

    pub fn get_provider_response(&self, cache_key: &str) -> Option<String> {
        let now = clamp_i64(now_unix_secs());
        let conn = self.lock_conn();
        let row: Option<(String, i64, i64)> = conn
            .prepare_cached(
                "SELECT payload_json, expires_at, last_hit_at FROM provider_responses WHERE cache_key = ?1",
            )
            .and_then(|mut stmt| {
                stmt.query_row(params![cache_key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .optional()
            })
            .ok()
            .flatten();
        let Some((payload, expires_at, last_hit_at)) = row else {
            PROVIDER_L4_MISSES.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        if now > expires_at {
            let _ = conn
                .prepare_cached("DELETE FROM provider_responses WHERE cache_key = ?1")
                .and_then(|mut stmt| stmt.execute(params![cache_key]));
            PROVIDER_L4_MISSES.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if now.saturating_sub(last_hit_at) >= LAST_HIT_REFRESH_SECS {
            let _ = conn
                .prepare_cached(
                    "UPDATE provider_responses SET last_hit_at = ?1 WHERE cache_key = ?2",
                )
                .and_then(|mut stmt| stmt.execute(params![now, cache_key]));
        }
        PROVIDER_L4_HITS.fetch_add(1, Ordering::Relaxed);
        Some(payload)
    }

    pub fn put_provider_response(
        &self,
        cache_key: &str,
        provider: &str,
        model: &str,
        payload_json: &str,
        ttl_secs: u64,
    ) {
        let Ok(size) = i64::try_from(payload_json.len()) else {
            return;
        };
        if size <= 0 || size > 2 * 1024 * 1024 {
            return;
        }
        let now = clamp_i64(now_unix_secs());
        let ttl_clamped = clamp_i64(ttl_secs);
        let expires_at = now.saturating_add(ttl_clamped);
        let conn = self.lock_conn();
        let _ = conn
            .prepare_cached(
                "INSERT INTO provider_responses(cache_key, provider, model, payload_json, size_bytes, created_at, last_hit_at, ttl_secs, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8)
                 ON CONFLICT(cache_key) DO UPDATE SET
                   payload_json = excluded.payload_json,
                   size_bytes = excluded.size_bytes,
                   created_at = excluded.created_at,
                   last_hit_at = excluded.last_hit_at,
                   ttl_secs = excluded.ttl_secs,
                   expires_at = excluded.expires_at",
            )
            .and_then(|mut stmt| {
                stmt.execute(params![
                    cache_key,
                    provider,
                    model,
                    payload_json,
                    size,
                    now,
                    ttl_clamped,
                    expires_at
                ])
            });
        if self.provider_prune_due(size as u64) {
            prune_provider_table(&conn, now);
        }
    }

    pub fn delete_provider_response(&self, cache_key: &str) {
        let conn = self.lock_conn();
        let _ = conn.execute(
            "DELETE FROM provider_responses WHERE cache_key = ?1",
            params![cache_key],
        );
    }

    pub fn clear_provider_responses(&self) {
        let conn = self.lock_conn();
        let _ = conn.execute("DELETE FROM provider_responses", []);
    }

    // ---- 2. Validation receipts ------------------------------------------

    pub fn get_validation_receipt(
        &self,
        receipt_key: &str,
        tree_digest: &[u8; 32],
        env_digest: &[u8; 32],
    ) -> Option<StoredValidationReceipt> {
        let now = clamp_i64(now_unix_secs());
        let conn = self.lock_conn();
        let row: Option<(Vec<u8>, Vec<u8>, i32, String, String, i64, i64, i64)> = conn
            .prepare_cached(
                "SELECT tree_digest, env_digest, exit_code, stdout, stderr, duration_ms, created_at, expires_at
                 FROM validation_receipts WHERE receipt_key = ?1",
            )
            .and_then(|mut stmt| {
                stmt.query_row(params![receipt_key], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                })
                .optional()
            })
            .ok()
            .flatten();
        let (td, ed, exit_code, stdout, stderr, duration_ms, created_at, expires_at) = row?;
        if td.as_slice() != tree_digest
            || ed.as_slice() != env_digest
            || now > expires_at
        {
            return None;
        }
        Some(StoredValidationReceipt {
            exit_code,
            stdout,
            stderr,
            duration_ms: duration_ms.max(0) as u64,
            created_at: created_at.max(0) as u64,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn put_validation_receipt(
        &self,
        receipt_key: &str,
        canonical_cwd: &str,
        command_norm: &str,
        tree_digest: &[u8; 32],
        env_digest: &[u8; 32],
        exit_code: i32,
        stdout: &str,
        stderr: &str,
        duration_ms: u64,
        ttl_secs: u64,
    ) {
        let total_bytes = stdout.len().saturating_add(stderr.len());
        if total_bytes > 512 * 1024 {
            return;
        }
        let now = clamp_i64(now_unix_secs());
        let ttl_clamped = clamp_i64(ttl_secs);
        let expires_at = now.saturating_add(ttl_clamped);
        let size_bytes = clamp_i64(total_bytes as u64);
        let duration_clamped = clamp_i64(duration_ms);
        let conn = self.lock_conn();
        let _ = conn
            .prepare_cached(
                "INSERT INTO validation_receipts(receipt_key, canonical_cwd, command_norm, tree_digest, env_digest, exit_code, stdout, stderr, duration_ms, created_at, ttl_secs, size_bytes, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(receipt_key) DO UPDATE SET
                   tree_digest = excluded.tree_digest,
                   env_digest = excluded.env_digest,
                   exit_code = excluded.exit_code,
                   stdout = excluded.stdout,
                   stderr = excluded.stderr,
                   duration_ms = excluded.duration_ms,
                   created_at = excluded.created_at,
                   ttl_secs = excluded.ttl_secs,
                   size_bytes = excluded.size_bytes,
                   expires_at = excluded.expires_at",
            )
            .and_then(|mut stmt| {
                stmt.execute(params![
                    receipt_key,
                    canonical_cwd,
                    command_norm,
                    tree_digest.as_slice(),
                    env_digest.as_slice(),
                    exit_code,
                    stdout,
                    stderr,
                    duration_clamped,
                    now,
                    ttl_clamped,
                    size_bytes,
                    expires_at,
                ])
            });
        if self.validation_puts.fetch_add(1, Ordering::Relaxed) % 16 == 0 {
            prune_validation_table(&conn, now);
        }
    }

    // ---- 3. HTTP catalogs (ETag / If-None-Match) -------------------------

    pub fn get_catalog(&self, url: &str, scope_key: &str) -> Option<StoredCatalog> {
        let conn = self.lock_conn();
        conn.prepare_cached(
            "SELECT etag, body, fetched_at FROM http_catalogs WHERE url = ?1 AND scope_key = ?2",
        )
        .and_then(|mut stmt| {
            stmt.query_row(params![url, scope_key], |r| {
                Ok(StoredCatalog {
                    etag: r.get(0)?,
                    body: r.get(1)?,
                    fetched_at: r.get::<_, i64>(2)?.max(0) as u64,
                })
            })
            .optional()
        })
        .ok()
        .flatten()
    }

    pub fn put_catalog(&self, url: &str, scope_key: &str, etag: Option<&str>, body: &[u8]) {
        if body.len() > MAX_HTTP_CATALOG_BYTES {
            return;
        }
        let now = clamp_i64(now_unix_secs());
        let conn = self.lock_conn();
        let _ = conn
            .prepare_cached(
                "INSERT INTO http_catalogs(url, scope_key, etag, body, fetched_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(url, scope_key) DO UPDATE SET
                   etag = excluded.etag,
                   body = excluded.body,
                   fetched_at = excluded.fetched_at",
            )
            .and_then(|mut stmt| stmt.execute(params![url, scope_key, etag, body, now]));
        prune_http_catalogs(&conn, now);
    }

    pub fn touch_catalog(&self, url: &str, scope_key: &str, etag: Option<&str>) {
        let now = now_unix_secs() as i64;
        let conn = self.lock_conn();
        if let Some(tag) = etag {
            let _ = conn.execute(
                "UPDATE http_catalogs SET fetched_at = ?1, etag = ?2 WHERE url = ?3 AND scope_key = ?4",
                params![now, tag, url, scope_key],
            );
        } else {
            let _ = conn.execute(
                "UPDATE http_catalogs SET fetched_at = ?1 WHERE url = ?2 AND scope_key = ?3",
                params![now, url, scope_key],
            );
        }
    }

    pub fn delete_catalog(&self, url: &str, scope_key: Option<&str>) {
        let conn = self.lock_conn();
        match scope_key {
            Some(scope) => {
                let _ = conn.execute(
                    "DELETE FROM http_catalogs WHERE url = ?1 AND scope_key = ?2",
                    params![url, scope],
                );
            }
            None => {
                let _ = conn.execute("DELETE FROM http_catalogs WHERE url = ?1", params![url]);
            }
        }
    }
}

fn configure_connection(conn: &Connection) -> Result<(), String> {
    // busy_timeout MUST be set before `journal_mode = WAL` (`CP-7`), and
    // auto_vacuum = INCREMENTAL + journal_size_limit bound file growth (`CP-B3`).
    conn.execute_batch(
        "PRAGMA busy_timeout = 1000;
         PRAGMA auto_vacuum = INCREMENTAL;
         PRAGMA journal_mode = WAL;
         PRAGMA journal_size_limit = 8388608;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 16777216;
         PRAGMA cache_size = -4000;",
    )
    .map_err(|e| format!("configure cache pragmas: {e}"))?;
    conn.execute_batch(SCHEMA_SQL)
        .map_err(|e| format!("init cache schema: {e}"))?;
    migrate_cache_schema(conn)?;
    Ok(())
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, String> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn
        .prepare(&pragma)
        .map_err(|e| format!("inspect schema {table}: {e}"))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| format!("query schema {table}: {e}"))?;
    while let Some(row) = rows
        .next()
        .map_err(|e| format!("iterate schema {table}: {e}"))?
    {
        let name: String = row.get(1).unwrap_or_default();
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate_cache_schema(conn: &Connection) -> Result<(), String> {
    if !table_has_column(conn, "provider_responses", "expires_at")? {
        conn.execute_batch(
            "ALTER TABLE provider_responses ADD COLUMN expires_at INTEGER NOT NULL DEFAULT 0;
             UPDATE provider_responses SET expires_at = created_at + ttl_secs WHERE expires_at = 0;",
        )
        .map_err(|e| format!("migrate provider_responses.expires_at: {e}"))?;
    }
    if !table_has_column(conn, "validation_receipts", "size_bytes")? {
        conn.execute_batch(
            "ALTER TABLE validation_receipts ADD COLUMN size_bytes INTEGER NOT NULL DEFAULT 0;
             UPDATE validation_receipts SET size_bytes = LENGTH(CAST(stdout AS BLOB)) + LENGTH(CAST(stderr AS BLOB));",
        )
        .map_err(|e| format!("migrate validation_receipts.size_bytes: {e}"))?;
    }
    if !table_has_column(conn, "validation_receipts", "expires_at")? {
        conn.execute_batch(
            "ALTER TABLE validation_receipts ADD COLUMN expires_at INTEGER NOT NULL DEFAULT 0;
             UPDATE validation_receipts SET expires_at = created_at + ttl_secs WHERE expires_at = 0;",
        )
        .map_err(|e| format!("migrate validation_receipts.expires_at: {e}"))?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_provider_responses_expires ON provider_responses(expires_at);
         CREATE INDEX IF NOT EXISTS idx_validation_receipts_expires ON validation_receipts(expires_at);",
    )
    .map_err(|e| format!("create expiry indexes: {e}"))?;
    Ok(())
}

fn prune_provider_table(conn: &Connection, now: i64) {
    let _ = conn.execute(
        "DELETE FROM provider_responses WHERE expires_at < ?1",
        params![now],
    );
    // Prunes are amortized over several writes, so evict in rounds until the
    // byte budget holds again (bounded: one round already frees 64 entries).
    for _ in 0..16 {
        let total: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(size_bytes), 0) FROM provider_responses",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if total <= MAX_PROVIDER_CACHE_BYTES {
            break;
        }
        let deleted = conn
            .execute(
                "DELETE FROM provider_responses WHERE cache_key IN (
                    SELECT cache_key FROM provider_responses ORDER BY last_hit_at ASC LIMIT 64
                 )",
                [],
            )
            .unwrap_or(0);
        if deleted == 0 {
            break;
        }
    }
    let _ = conn.execute_batch("PRAGMA incremental_vacuum(32);");
}

fn prune_validation_table(conn: &Connection, now: i64) {
    let _ = conn.execute(
        "DELETE FROM validation_receipts WHERE expires_at < ?1",
        params![now],
    );
    for _ in 0..16 {
        let total: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(size_bytes), 0) FROM validation_receipts",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if total <= MAX_VALIDATION_CACHE_BYTES {
            break;
        }
        let deleted = conn
            .execute(
                "DELETE FROM validation_receipts WHERE receipt_key IN (
                    SELECT receipt_key FROM validation_receipts ORDER BY created_at ASC LIMIT 32
                 )",
                [],
            )
            .unwrap_or(0);
        if deleted == 0 {
            break;
        }
    }
    let _ = conn.execute_batch("PRAGMA incremental_vacuum(32);");
}

fn prune_http_catalogs(conn: &Connection, now: i64) {
    let cutoff = now.saturating_sub(HTTP_CATALOG_MAX_AGE_SECS);
    let _ = conn.execute(
        "DELETE FROM http_catalogs WHERE fetched_at < ?1",
        params![cutoff],
    );
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM http_catalogs", [], |r| r.get(0))
        .unwrap_or(0);
    if count as usize > MAX_HTTP_CATALOG_ROWS {
        let excess = (count as usize).saturating_sub(MAX_HTTP_CATALOG_ROWS) as i64;
        let _ = conn.execute(
            "DELETE FROM http_catalogs WHERE rowid IN (
                SELECT rowid FROM http_catalogs ORDER BY fetched_at ASC LIMIT ?1
             )",
            params![excess],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_wal_persists_across_reopen_for_responses_validations_and_catalogs() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "slim-cache-db-test-{}-{nanos}.sqlite",
            std::process::id()
        ));

        {
            let db = CacheDb::open(&path).expect("open db");
            db.put_provider_response("k1", "anthropic", "claude-haiku", r#"["ok"]"#, 3600);
            db.put_validation_receipt(
                "v1",
                "/repo",
                "cargo check",
                &[7u8; 32],
                &[3u8; 32],
                0,
                "exit 0\nstdout:\n",
                "",
                120,
                600,
            );
            db.put_catalog("https://api.anthropic.com/v1/models", "acct-1", Some("\"etag-1\""), b"{\"data\":[]}");
        }

        // Reopen simulates a fresh process restart.
        {
            let db = CacheDb::open(&path).expect("reopen db");
            assert_eq!(db.get_provider_response("k1").as_deref(), Some(r#"["ok"]"#));
            let receipt = db
                .get_validation_receipt("v1", &[7u8; 32], &[3u8; 32])
                .expect("receipt hit");
            assert_eq!(receipt.exit_code, 0);
            assert!(
                db.get_validation_receipt("v1", &[8u8; 32], &[3u8; 32]).is_none(),
                "different tree digest must miss"
            );
            let cat = db
                .get_catalog("https://api.anthropic.com/v1/models", "acct-1")
                .expect("catalog hit");
            assert_eq!(cat.etag.as_deref(), Some("\"etag-1\""));
            db.delete_catalog("https://api.anthropic.com/v1/models", Some("acct-1"));
            assert!(db.get_catalog("https://api.anthropic.com/v1/models", "acct-1").is_none());
        }

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite-shm"));
    }

    fn insert_expired_row(db: &CacheDb, key: &str) {
        let conn = db.lock_conn();
        let past = now_unix_secs() as i64 - 1000;
        conn.execute(
            "INSERT INTO provider_responses(cache_key, provider, model, payload_json, size_bytes, created_at, last_hit_at, ttl_secs, expires_at)
             VALUES (?1, 'p', 'm', '[]', 2, ?2, ?2, 1, ?3)",
            params![key, past, past + 1],
        )
        .expect("insert expired row");
    }

    fn row_exists(db: &CacheDb, key: &str) -> bool {
        db.lock_conn()
            .query_row(
                "SELECT 1 FROM provider_responses WHERE cache_key = ?1",
                params![key],
                |_| Ok(()),
            )
            .optional()
            .expect("query")
            .is_some()
    }

    #[test]
    fn provider_pruning_runs_on_the_first_write_then_once_per_batch() {
        let db = CacheDb::open_in_memory().expect("open db");
        insert_expired_row(&db, "expired-0");
        db.put_provider_response("k0", "p", "m", r#"["ok"]"#, 3600);
        assert!(!row_exists(&db, "expired-0"), "first write prunes");

        insert_expired_row(&db, "expired-1");
        for index in 1..PROVIDER_PRUNE_EVERY {
            db.put_provider_response(&format!("k{index}"), "p", "m", r#"["ok"]"#, 3600);
            assert!(row_exists(&db, "expired-1"), "write {index} does not prune");
        }
        db.put_provider_response("k-next", "p", "m", r#"["ok"]"#, 3600);
        assert!(!row_exists(&db, "expired-1"), "the next batch boundary prunes");
        assert!(row_exists(&db, "k-next"));
    }

    #[test]
    fn provider_pruning_is_forced_by_written_bytes() {
        let db = CacheDb::open_in_memory().expect("open db");
        assert!(db.provider_prune_due(10), "first write");
        assert!(!db.provider_prune_due(10));
        assert!(db.provider_prune_due(PROVIDER_PRUNE_BYTES), "byte budget reached");
        assert!(!db.provider_prune_due(PROVIDER_PRUNE_BYTES - 1));
        assert!(db.provider_prune_due(1), "accumulated bytes reach the budget");
        assert!(!db.provider_prune_due(1));
    }

    #[test]
    fn corrupt_db_recovers_and_large_ttl_does_not_wrap() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "slim-cache-corrupt-{}-{nanos}.sqlite",
            std::process::id()
        ));
        fs::write(&path, b"not a valid sqlite database payload").unwrap();

        let db = CacheDb::open(&path).expect("corrupt db should quarantine and recover");
        db.put_provider_response("max-ttl", "openai", "gpt", r#"["ok"]"#, u64::MAX);
        assert_eq!(db.get_provider_response("max-ttl").as_deref(), Some(r#"["ok"]"#));

        db.put_validation_receipt(
            "vr-1",
            "/repo",
            "cargo test",
            &[1u8; 32],
            &[2u8; 32],
            0,
            "ação ok",
            "",
            10,
            u64::MAX,
        );
        assert!(db.get_validation_receipt("vr-1", &[1u8; 32], &[2u8; 32]).is_some());

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite-shm"));
        if let Ok(entries) = fs::read_dir(std::env::temp_dir()) {
            let prefix = format!("slim-cache-corrupt-{}-{nanos}.sqlite.corrupt.", std::process::id());
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}
