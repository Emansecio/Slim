//! Session management beside the durable journals: the `/rename` title
//! sidecar, the `/resume` listing and the `/rewind` fork. Journals are only
//! read (headers, heads); the sidecar and the rewind child are the only files
//! written, both inside the directory of the session they belong to.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use slim_core::session::{
    list_turns, peek_session, preflight_session, DurableRecord, DurableSessionHeader,
    SessionPreflight, TurnError, TurnInfo,
};
use slim_tui::api::{SessionListItem, TurnListItem, UiCommand, UiEvent};

use super::{
    read_session_header, read_session_header_and_metadata, selected_from_preflight, switch_session,
    system_time_nanos, tui_session_id, workspace_sessions_dir, EventSink, SkillNameMemo,
    TuiStartup, UserShellContext,
};

/// Terminal cells a session title may take (the rail and picker show it on one line).
const TITLE_CELLS: usize = 80;
/// A sidecar is a few dozen bytes; anything larger is not ours.
const META_MAX_BYTES: u64 = 8 * 1024;
/// Most recent sessions offered by `/resume`.
const LIST_LIMIT: usize = 50;
/// Head of each journal read for the first prompt; never the whole file.
const PEEK_HEAD_BYTES: usize = 64 * 1024;
/// Disk index cache filename inside `<workspace>/.slim/sessions`. Does not end
/// in `.jsonl`, so session scanners never mistake it for a journal.
const INDEX_CACHE_FILE: &str = ".tui-index.json";
const INDEX_CACHE_VERSION: u32 = 1;
const INDEX_CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize, Default)]
struct SessionIndexCache {
    version: u32,
    entries: HashMap<String, CachedSessionRow>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedSessionRow {
    bytes: u64,
    modified_ns: u128,
    id: String,
    cwd: String,
    created: u128,
    first_prompt: String,
}

fn index_cache_path(sessions_dir: &Path) -> PathBuf {
    sessions_dir.join(INDEX_CACHE_FILE)
}

fn load_index_cache(sessions_dir: &Path) -> SessionIndexCache {
    let path = index_cache_path(sessions_dir);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return SessionIndexCache {
            version: INDEX_CACHE_VERSION,
            entries: HashMap::new(),
        };
    };
    if !meta.is_file() || meta.len() > INDEX_CACHE_MAX_BYTES {
        return SessionIndexCache {
            version: INDEX_CACHE_VERSION,
            entries: HashMap::new(),
        };
    }
    let Ok(bytes) = fs::read(&path) else {
        return SessionIndexCache {
            version: INDEX_CACHE_VERSION,
            entries: HashMap::new(),
        };
    };
    match serde_json::from_slice::<SessionIndexCache>(&bytes) {
        Ok(cache) if cache.version == INDEX_CACHE_VERSION => cache,
        _ => SessionIndexCache {
            version: INDEX_CACHE_VERSION,
            entries: HashMap::new(),
        },
    }
}

fn save_index_cache(sessions_dir: &Path, cache: &SessionIndexCache) {
    let path = index_cache_path(sessions_dir);
    let Ok(encoded) = serde_json::to_vec(cache) else {
        return;
    };
    if encoded.len() as u64 > INDEX_CACHE_MAX_BYTES {
        return;
    }
    let temp = sessions_dir.join(format!(
        ".tui-index.tmp-{}-{}",
        std::process::id(),
        NEXT_META_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&encoded)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
}

struct SessionFileStat {
    path: PathBuf,
    file_name: String,
    stem: String,
    modified_ns: u128,
    bytes: u64,
}

fn list_sorted_session_files(sessions_dir: &Path) -> Result<Vec<SessionFileStat>, String> {
    let mut files = Vec::new();
    for entry in fs::read_dir(sessions_dir).map_err(|error| format!("read sessions: {error}"))? {
        let entry = entry.map_err(|error| format!("read session entry: {error}"))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("session entry type: {error}"))?;
        if !file_type.is_file() || file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if !stem.starts_with("tui-") {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let modified_ns = meta.modified().ok().map(system_time_nanos).unwrap_or(0);
        files.push(SessionFileStat {
            stem: stem.to_owned(),
            file_name: file_name.to_owned(),
            path,
            modified_ns,
            bytes: meta.len(),
        });
    }
    files.sort_by(|left, right| {
        right
            .modified_ns
            .cmp(&left.modified_ns)
            .then_with(|| right.file_name.cmp(&left.file_name))
    });
    Ok(files)
}

static NEXT_META_TEMP: AtomicU64 = AtomicU64::new(1);

/// A durable session of this workspace that automatic and explicit resume may
/// consider. Only the header was decoded, not the records.
pub(super) struct SessionCandidate {
    /// Canonical path inside the canonical sessions directory.
    pub(super) path: PathBuf,
    pub(super) header: DurableSessionHeader,
    /// Last modification, Unix epoch nanoseconds (falls back to `created`).
    pub(super) modified: u128,
    pub(super) created: u128,
}

impl SessionCandidate {
    /// Oldest-first ordering key; ties resolve by creation, id and path.
    pub(super) fn order_key(&self) -> (u128, u128, &str, &Path) {
        (
            self.modified,
            self.created,
            self.header.id.as_str(),
            self.path.as_path(),
        )
    }
}

/// Scans `<workspace>/.slim/sessions` for resumable-looking sessions: regular,
/// non-symlink `.jsonl` files inside the canonical sessions directory whose
/// header decodes, whose id starts with `tui-` and equals the file stem, and
/// whose header cwd is this workspace.
///
/// Header-only: a full preflight parses every record line, which would make
/// the scan O(all session bytes) as sessions accumulate. The strict header
/// decode already rejects non-v2 schema versions.
pub(super) fn scan_tui_sessions(workspace_root: &Path) -> Result<Vec<SessionCandidate>, String> {
    let canonical_workspace =
        fs::canonicalize(workspace_root).map_err(|error| format!("workspace path: {error}"))?;
    let Some(sessions) = workspace_sessions_dir(&canonical_workspace, false)? else {
        return Ok(Vec::new());
    };
    let files = list_sorted_session_files(&sessions)?;
    let mut candidates = Vec::with_capacity(files.len());
    let mut cwd_cache: HashMap<String, Option<PathBuf>> = HashMap::new();

    for file in files {
        let canonical_path = file.path;
        let Some((header, metadata)) = read_session_header_and_metadata(&canonical_path) else {
            continue;
        };
        if !header.id.starts_with("tui-") || file.stem != header.id {
            continue;
        }
        let header_cwd = cwd_cache
            .entry(header.cwd.clone())
            .or_insert_with(|| fs::canonicalize(&header.cwd).ok());
        if header_cwd.as_ref() != Some(&canonical_workspace) {
            continue;
        }
        let created = header.timestamp.parse::<u128>().unwrap_or(0);
        let modified = metadata
            .as_ref()
            .and_then(|metadata| metadata.modified().ok())
            .map(system_time_nanos)
            .unwrap_or(created);
        candidates.push(SessionCandidate {
            path: canonical_path,
            header,
            modified,
            created,
        });
    }
    Ok(candidates)
}

/// `tui-` followed by a non-empty run of `[A-Za-z0-9_-]`: what
/// `create_tui_session` generates, and nothing that could name another path.
pub(super) fn valid_tui_session_id(id: &str) -> bool {
    id.len() <= 128
        && id.strip_prefix("tui-").is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
}

fn session_lock_path(path: &Path) -> PathBuf {
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    PathBuf::from(lock_os)
}

/// True when another process holds the session's write lock. Probes the
/// existing `<file>.lock` without creating it, and releases at once, so
/// nothing is stolen, kept or left behind. Concurrent probes do not exclude
/// each other (shared lock, shared access), unlike the writer's exclusive one.
pub(super) fn session_in_use(path: &Path) -> bool {
    let lock_path = session_lock_path(path);
    match fs::symlink_metadata(&lock_path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.file_type().is_file() => {
            return true;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    }
    let mut options = fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0x1 | 0x2);
    match options.open(&lock_path) {
        Ok(file) => !matches!(file.try_lock_shared(), Ok(())),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Single line without control or invisible formatting characters (an escape
/// sequence in a saved prompt must not reach the terminal).
fn collapse_line(raw: &str) -> String {
    raw.chars()
        .filter(|character| {
            !matches!(
                character,
                '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2064}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}'
            )
        })
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Title as stored and shown: one line, at most [`TITLE_CELLS`] cells.
/// Empty means "no title".
pub(super) fn clean_session_title(raw: &str) -> String {
    slim_tui::picker::truncate_cells(&collapse_line(raw), TITLE_CELLS)
}

/// `<stem>.meta.json` beside the journal. It never ends in `.jsonl`, so the
/// session scan cannot mistake it for a session.
fn meta_path(session_path: &Path) -> Option<PathBuf> {
    let mut name = session_path.file_stem()?.to_os_string();
    name.push(".meta.json");
    Some(session_path.with_file_name(name))
}

#[derive(Serialize, Deserialize)]
struct SessionMeta {
    title: Option<String>,
    updated_ns: u64,
}

/// The session's title, or `None` when there is none, the sidecar is missing,
/// corrupt, oversized or not a regular file. Never an error.
pub(super) fn read_session_title(session_path: &Path) -> Option<String> {
    let path = meta_path(session_path)?;
    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > META_MAX_BYTES {
        return None;
    }
    let meta: SessionMeta = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
    let title = clean_session_title(&meta.title?);
    (!title.is_empty()).then_some(title)
}

/// Stores `title` (already cleaned) for the session; empty removes the sidecar.
/// The write goes through a temp file in the same directory and a rename, so a
/// reader sees the old or the new sidecar, never a partial one.
pub(super) fn write_session_title(session_path: &Path, title: &str) -> Result<(), String> {
    let path = meta_path(session_path).ok_or("caminho da sessão inválido")?;
    if title.is_empty() {
        return match fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(format!(
                "não foi possível remover o nome da sessão: {error}"
            )),
            _ => Ok(()),
        };
    }
    let updated_ns = u64::try_from(system_time_nanos(SystemTime::now())).unwrap_or(u64::MAX);
    let encoded = serde_json::to_vec(&SessionMeta {
        title: Some(title.to_owned()),
        updated_ns,
    })
    .map_err(|error| error.to_string())?;
    let temp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        NEXT_META_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&encoded)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &path)
    })();
    written.map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("não foi possível salvar o nome da sessão: {error}")
    })
}

/// The `/resume` list: the most recent sessions of the workspace with what a
/// picker needs, read from headers, file heads and sidecars only. Sessions with
/// neither a prompt nor a title (empty ones) are left out.
pub(super) fn list_workspace_sessions(
    workspace_root: &Path,
    current: Option<&Path>,
) -> Result<Vec<SessionListItem>, String> {
    let canonical_workspace =
        fs::canonicalize(workspace_root).map_err(|error| format!("workspace path: {error}"))?;
    let Some(sessions_dir) = workspace_sessions_dir(&canonical_workspace, false)? else {
        return Ok(Vec::new());
    };
    let files = list_sorted_session_files(&sessions_dir)?;
    let present_names: std::collections::HashSet<&str> =
        files.iter().map(|f| f.file_name.as_str()).collect();
    let mut cache = load_index_cache(&sessions_dir);
    let mut dirty = false;
    let mut cwd_cache: HashMap<String, Option<PathBuf>> = HashMap::new();
    let current = current.and_then(|path| fs::canonicalize(path).ok());

    let mut ranked: Vec<(u128, u128, SessionListItem)> = Vec::new();
    for file in &files {
        if ranked.len() == LIST_LIMIT {
            break;
        }
        let row = if let Some(cached) = cache
            .entries
            .get(&file.file_name)
            .filter(|row| {
                row.bytes == file.bytes
                    && row.modified_ns == file.modified_ns
                    && row.id == file.stem
            }) {
            cached.clone()
        } else {
            let Some((header, metadata)) = read_session_header_and_metadata(&file.path) else {
                continue;
            };
            if !header.id.starts_with("tui-") || file.stem != header.id {
                continue;
            }
            let created = header.timestamp.parse::<u128>().unwrap_or(0);
            let modified_ns = metadata
                .as_ref()
                .and_then(|m| m.modified().ok())
                .map(system_time_nanos)
                .unwrap_or(file.modified_ns);
            let bytes = metadata.map_or(file.bytes, |m| m.len());
            let first_prompt = peek_session(&file.path, PEEK_HEAD_BYTES)
                .ok()
                .and_then(|peek| peek.first_prompt)
                .map(|prompt| collapse_line(&prompt))
                .unwrap_or_default();
            let built = CachedSessionRow {
                bytes,
                modified_ns,
                id: header.id,
                cwd: header.cwd,
                created,
                first_prompt,
            };
            cache.entries.insert(file.file_name.clone(), built.clone());
            dirty = true;
            built
        };
        let header_cwd = cwd_cache
            .entry(row.cwd.clone())
            .or_insert_with(|| fs::canonicalize(&row.cwd).ok());
        if header_cwd.as_ref() != Some(&canonical_workspace) {
            continue;
        }
        let title = read_session_title(&file.path);
        if row.first_prompt.is_empty() && title.is_none() {
            continue;
        }
        let is_current = current.as_deref() == Some(file.path.as_path());
        let updated_ms = u64::try_from(row.modified_ns.max(row.created) / 1_000_000)
            .unwrap_or(u64::MAX);
        ranked.push((
            row.modified_ns.max(row.created),
            row.created,
            SessionListItem {
                // Always probe lock state live; never cache `in_use`.
                in_use: !is_current && session_in_use(&file.path),
                current: is_current,
                id: row.id,
                title,
                first_prompt: row.first_prompt,
                updated_ms,
                bytes: row.bytes,
            },
        ));
    }
    let before = cache.entries.len();
    cache
        .entries
        .retain(|name, _| present_names.contains(name.as_str()));
    if dirty || cache.entries.len() != before {
        save_index_cache(&sessions_dir, &cache);
    }
    ranked.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| right.1.cmp(&left.1))
            .then_with(|| right.2.id.cmp(&left.2.id))
    });
    Ok(ranked.into_iter().map(|(_, _, item)| item).collect())
}

/// The `/rewind` list: the finished turns of the session at `path`.
pub(super) fn list_finished_turns(path: &Path) -> Result<Vec<TurnListItem>, String> {
    let turns =
        list_turns(path).map_err(|error| format!("Não foi possível ler a sessão: {error}"))?;
    let items: Vec<TurnListItem> = turns
        .into_iter()
        .filter(|turn| turn.terminal)
        .map(
            |TurnInfo {
                 index,
                 first_seq,
                 prompt,
                 checkpoint,
                 ..
             }| TurnListItem {
                index,
                first_seq,
                prompt,
                has_checkpoint: checkpoint.is_some(),
            },
        )
        .collect();
    if items.is_empty() {
        return Err("Nenhuma conversa salva nesta sessão".into());
    }
    Ok(items)
}

/// A child session cut just before a turn.
pub(super) struct RewoundSession {
    pub(super) child: PathBuf,
    pub(super) preflight: SessionPreflight,
    /// Turns the child no longer has (the chosen one and every later one).
    pub(super) removed: usize,
    /// Full text of the chosen turn's prompt, to hand back to the composer.
    pub(super) draft: String,
    /// Disk checkpoint captured right before the chosen turn ran, if any.
    pub(super) checkpoint: Option<slim_core::checkpoint::TurnCheckpoint>,
}

/// Forks the session at `current` before the finished turn whose user entry
/// has sequence `first_seq`. The original file is left untouched. Reuses
/// `cached_preflight` when already loaded so rewind parses the JSONL at most once.
pub(super) fn fork_rewind_child(
    current: &Path,
    cached_preflight: Option<&SessionPreflight>,
    first_seq: u64,
) -> Result<RewoundSession, String> {
    let owned_preflight;
    let preflight = match cached_preflight {
        Some(cached) if cached.path == current => cached,
        _ => {
            owned_preflight = preflight_session(current)
                .map_err(|error| format!("Não foi possível ler a sessão: {error}"))?;
            &owned_preflight
        }
    };
    let turns = slim_core::session::list_turns_from_preflight(preflight)
        .map_err(|error| format!("Não foi possível ler a sessão: {error}"))?;
    let turn = turns
        .iter()
        .find(|turn| turn.first_seq == first_seq)
        .ok_or("Turno não encontrado nesta sessão")?;
    if !turn.terminal {
        return Err("Este turno ainda não terminou".into());
    }
    let draft = preflight
        .records
        .iter()
        .find_map(|record| match record {
            DurableRecord::Entry { seq, entry } if *seq == first_seq => Some(entry.content.clone()),
            _ => None,
        })
        .unwrap_or_else(|| turn.prompt.clone());
    let timestamp = system_time_nanos(SystemTime::now());
    for _ in 0..16 {
        let child_id = tui_session_id(timestamp);
        match slim_core::session::fork_session_before_turn_from_preflight(
            preflight, turn.index, &child_id,
        ) {
            Ok((child, child_preflight)) => {
                return Ok(RewoundSession {
                    child,
                    preflight: child_preflight,
                    removed: turns.len() - turn.index,
                    draft,
                    checkpoint: turn.checkpoint.clone(),
                });
            }
            Err(TurnError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                continue;
            }
            Err(error) => return Err(format!("Não foi possível voltar nesta sessão: {error}")),
        }
    }
    Err("Não foi possível alocar um arquivo de sessão".into())
}

/// Unix epoch milliseconds now, for the host clock the TUI renders ages from.
pub(super) fn now_ms() -> u64 {
    crate::oauth::now_ms()
}

fn notify(sink: &EventSink, message: impl Into<String>) {
    let _ = sink.send(UiEvent::Notification {
        message: message.into(),
    });
}

/// Runs `work` on its own thread and sends the event it returns; if the
/// thread cannot start, sends `unavailable` instead, so a request is always
/// answered (disk work stays off the worker loop, like `serve_workspace_files`).
fn answer_off_loop(
    name: &str,
    sink: &EventSink,
    work: impl FnOnce() -> UiEvent + Send + 'static,
    unavailable: UiEvent,
) {
    let answer = sink.clone();
    let fallback = sink.clone();
    let spawned = thread::Builder::new().name(name.into()).spawn(move || {
        let _ = answer.send(work());
    });
    if spawned.is_err() {
        let _ = fallback.send(unavailable);
    }
}

/// True for the commands that manage the session itself; the worker refuses
/// them whenever it is not idle.
pub(super) fn is_readonly_session_command(command: &UiCommand) -> bool {
    matches!(
        command,
        UiCommand::ListSessions { .. } | UiCommand::ListTurns { .. }
    )
}

pub(super) fn is_session_command(command: &UiCommand) -> bool {
    matches!(
        command,
        UiCommand::RenameSession { .. }
            | UiCommand::ListSessions { .. }
            | UiCommand::ResumeSession { .. }
            | UiCommand::NewSession
            | UiCommand::ListTurns { .. }
            | UiCommand::RewindSession { .. }
            | UiCommand::UndoLastRewind
    )
}

/// Answers a session command the worker cannot serve now. `wait` says why
/// ("Aguarde ou cancele a execução"); lists answer with an error, the rest
/// with a notification, so the TUI never waits on a request that will not
/// come back.
pub(super) fn refuse_session_command(sink: &EventSink, command: &UiCommand, wait: &str) {
    match command {
        UiCommand::ListSessions { request_id } => {
            let _ = sink.send(UiEvent::SessionsListed {
                request_id: *request_id,
                now_ms: now_ms(),
                items: Vec::new(),
                error: Some(format!("{wait} antes de listar as sessões")),
            });
        }
        UiCommand::ListTurns { request_id } => {
            let _ = sink.send(UiEvent::TurnsListed {
                request_id: *request_id,
                items: Vec::new(),
                error: Some(format!("{wait} antes de listar os turnos")),
            });
        }
        UiCommand::RenameSession { .. } => {
            notify(sink, format!("{wait} antes de renomear a sessão"));
        }
        UiCommand::ResumeSession { .. } => {
            notify(sink, format!("{wait} antes de retomar outra sessão"));
        }
        UiCommand::RewindSession { .. } => {
            notify(sink, format!("{wait} antes de voltar a um turno"));
        }
        UiCommand::UndoLastRewind => {
            notify(sink, format!("{wait} antes de desfazer o rewind"));
        }
        UiCommand::NewSession => {
            notify(sink, format!("{wait} antes de iniciar uma nova sessão"));
        }
        _ => {}
    }
}

/// `/rename`: stores the title beside the session, or keeps it until the
/// session exists. Empty clears the name.
pub(super) fn rename_session(startup: &mut TuiStartup, sink: &EventSink, raw_title: &str) {
    let title = clean_session_title(raw_title);
    if let Some(path) = startup.resume_path.as_deref() {
        if let Err(message) = write_session_title(path, &title) {
            notify(sink, message);
            return;
        }
    } else {
        startup.pending_session_title = (!title.is_empty()).then(|| title.clone());
    }
    if title.is_empty() {
        let _ = sink.send(UiEvent::SessionTitleChanged { title: None });
        notify(sink, "Nome da sessão removido");
    } else {
        notify(sink, format!("Sessão renomeada: {title}"));
        let _ = sink.send(UiEvent::SessionTitleChanged { title: Some(title) });
    }
}

/// `/resume` list, built off the worker loop.
pub(super) fn serve_session_list(startup: &TuiStartup, sink: &EventSink, request_id: u64) {
    let root = startup.options.workspace_root.clone();
    let current = startup.resume_path.clone();
    let listed = move || {
        let (items, error) = match root {
            Some(root) => match list_workspace_sessions(&root, current.as_deref()) {
                Ok(items) => (items, None),
                Err(message) => (
                    Vec::new(),
                    Some(format!("Não foi possível listar as sessões: {message}")),
                ),
            },
            None => (
                Vec::new(),
                Some("Diretório de trabalho indisponível".to_owned()),
            ),
        };
        UiEvent::SessionsListed {
            request_id,
            now_ms: now_ms(),
            items,
            error,
        }
    };
    answer_off_loop(
        "slim-session-list",
        sink,
        listed,
        UiEvent::SessionsListed {
            request_id,
            now_ms: now_ms(),
            items: Vec::new(),
            error: Some("Não foi possível listar as sessões".into()),
        },
    );
}

/// `/rewind` list: the current session's finished turns, built off the worker loop.
pub(super) fn serve_turn_list(startup: &TuiStartup, sink: &EventSink, request_id: u64) {
    let current = startup.resume_path.clone();
    let listed = move || {
        let (items, error) = match current {
            Some(path) => match list_finished_turns(&path) {
                Ok(items) => (items, None),
                Err(message) => (Vec::new(), Some(message)),
            },
            None => (
                Vec::new(),
                Some("Nenhuma conversa salva nesta sessão".to_owned()),
            ),
        };
        UiEvent::TurnsListed {
            request_id,
            items,
            error,
        }
    };
    answer_off_loop(
        "slim-turn-list",
        sink,
        listed,
        UiEvent::TurnsListed {
            request_id,
            items: Vec::new(),
            error: Some("Não foi possível listar os turnos".into()),
        },
    );
}

fn resolve_session_by_id(workspace_root: &Path, id: &str) -> Result<Option<PathBuf>, String> {
    if !valid_tui_session_id(id) {
        return Ok(None);
    }
    let canonical_workspace =
        fs::canonicalize(workspace_root).map_err(|error| format!("workspace path: {error}"))?;
    let Some(sessions) = workspace_sessions_dir(&canonical_workspace, false)? else {
        return Ok(None);
    };
    let path = sessions.join(format!("{id}.jsonl"));
    let Ok(metadata) = fs::symlink_metadata(&path) else {
        return Ok(None);
    };
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Ok(None);
    }
    let Ok(canonical_path) = fs::canonicalize(&path) else {
        return Ok(None);
    };
    if !canonical_path.starts_with(&sessions) {
        return Ok(None);
    }
    let Some(header) = read_session_header(&canonical_path) else {
        return Ok(None);
    };
    if header.id != id {
        return Ok(None);
    }
    let Ok(header_cwd) = fs::canonicalize(&header.cwd) else {
        return Ok(None);
    };
    if header_cwd != canonical_workspace {
        return Ok(None);
    }
    Ok(Some(canonical_path))
}

/// `ResumeSession`: switches to the workspace session named `id`. The id is
/// checked before it can name a path and resolved directly to
/// `<sessions>/<id>.jsonl` while enforcing the same symlink, containment,
/// header, and workspace checks as the scanner.
pub(super) async fn resume_session_by_id(
    startup: &mut TuiStartup,
    sink: &EventSink,
    skill_memo: &mut SkillNameMemo,
    shell_context: &UserShellContext,
    id: &str,
) {
    if !valid_tui_session_id(id) {
        notify(sink, "Identificador de sessão inválido");
        return;
    }
    let workspace = startup
        .options
        .workspace_root
        .clone()
        .expect("workspace root initialized");
    let candidate_path = match resolve_session_by_id(&workspace, id) {
        Ok(Some(path)) => path,
        Ok(None) => {
            notify(sink, "Sessão não encontrada neste diretório");
            return;
        }
        Err(message) => {
            notify(sink, message);
            return;
        }
    };
    let current = startup
        .resume_path
        .as_deref()
        .and_then(|path| fs::canonicalize(path).ok());
    if current.as_deref() == Some(candidate_path.as_path()) {
        notify(sink, "Esta já é a sessão atual");
        return;
    }
    if session_in_use(&candidate_path) {
        notify(sink, "A sessão está em uso por outro processo");
        return;
    }
    let path_for_preflight = candidate_path.clone();
    let selected = match tokio::task::spawn_blocking(move || {
        preflight_session(&path_for_preflight)
            .map_err(|error| format!("{REFUSED}: {error}"))
            .and_then(|preflight| selected_from_preflight(preflight, REFUSED))
    })
    .await
    .map_err(|error| format!("{REFUSED}: {error}"))
    .and_then(|result| result)
    {
        Ok(selected) => selected,
        Err(message) => {
            notify(sink, message);
            return;
        }
    };
    if selected.preflight.summary.terminal_operation_ids.is_empty() {
        notify(sink, "A sessão não tem conversa concluída para retomar");
        return;
    }
    switch_session(
        startup,
        sink,
        skill_memo,
        shell_context,
        selected,
        "Sessão retomada. Envie um prompt para continuar.",
    )
    .await;
}

/// `RewindSession`: forks the current session before the chosen turn, switches
/// to the fork and hands the turn's prompt back as a draft. When `restore_files`
/// is true and the turn has a recorded disk checkpoint, restores workspace files
/// and keeps an undo checkpoint so `/rewind --undo` can revert the disk step.
pub(super) async fn rewind_current_session(
    startup: &mut TuiStartup,
    sink: &EventSink,
    skill_memo: &mut SkillNameMemo,
    shell_context: &UserShellContext,
    first_seq: u64,
    restore_files: bool,
    last_undo_checkpoint: &mut Option<slim_core::checkpoint::TurnCheckpoint>,
) {
    let Some(current) = startup.resume_path.clone() else {
        notify(sink, "Nenhuma conversa salva nesta sessão");
        return;
    };
    let rewound = match fork_rewind_child(&current, startup.resume_preflight.as_ref(), first_seq) {
        Ok(rewound) => rewound,
        Err(message) => {
            notify(sink, message);
            return;
        }
    };
    // The fork is a new file: keep the name the user gave the conversation.
    if let Some(title) = read_session_title(&current) {
        if let Err(message) = write_session_title(&rewound.child, &title) {
            notify(sink, message);
        }
    }
    // Unlike automatic selection, an empty child (rewound to the first turn) is valid.
    // Reuse the child's preflight directly instead of re-reading the new JSONL from byte 0.
    let selected = match selected_from_preflight(rewound.preflight, REFUSED) {
        Ok(selected) => selected,
        Err(message) => {
            notify(sink, message);
            return;
        }
    };
    let undo_summary = if restore_files {
        if let Some(cp) = rewound.checkpoint.as_ref() {
            let Some(workspace) = startup.options.workspace_root.as_deref() else {
                let _ = fs::remove_file(&rewound.child);
                notify(sink, "Workspace indisponível para restaurar arquivos");
                return;
            };
            let session_id = selected
                .preflight
                .session_id
                .as_deref()
                .unwrap_or("rewind")
                .to_owned();
            let workspace_owned = workspace.to_path_buf();
            let cp_owned = cp.clone();
            let restore_res = tokio::task::spawn_blocking(move || {
                let res = slim_core::checkpoint::restore_turn_checkpoint(
                    &workspace_owned,
                    &session_id,
                    &cp_owned,
                );
                if res.is_ok() {
                    slim_core::checkpoint::prune_old_checkpoints(&workspace_owned, 40, 14);
                }
                res
            })
            .await
            .map_err(|e| format!("checkpoint restore task failed: {e}"))
            .and_then(|r| r);
            match restore_res {
                Ok(summary) => {
                    *last_undo_checkpoint = summary.undo_checkpoint.clone();
                    Some(summary)
                }
                Err(error) => {
                    let _ = fs::remove_file(&rewound.child);
                    notify(sink, format!("Falha ao restaurar arquivos: {error}"));
                    return;
                }
            }
        } else {
            None
        }
    } else {
        None
    };
    let notice = if let Some(summary) = undo_summary {
        format!(
            "Voltou {} turno(s) e restaurou {} arquivo(s) ({} removido(s)). Use /rewind --undo para desfazer no disco.",
            rewound.removed,
            summary.restored_files.len(),
            summary.removed_files.len()
        )
    } else {
        format!(
            "Voltou {} turno(s). Arquivos alterados não foram restaurados; veja Ctrl+D.",
            rewound.removed
        )
    };
    // After `SessionRestored`, which resets the composer.
    if switch_session(startup, sink, skill_memo, shell_context, selected, &notice).await {
        let _ = sink.send(UiEvent::RestoreDraft {
            text: rewound.draft,
        });
    }
}

/// `/rewind --undo`: reverts disk changes from the last disk rewind using its
/// pre-rewind undo checkpoint.
pub(super) async fn undo_last_rewind(
    startup: &TuiStartup,
    sink: &EventSink,
    last_undo_checkpoint: &mut Option<slim_core::checkpoint::TurnCheckpoint>,
) {
    let Some(cp) = last_undo_checkpoint.take() else {
        notify(sink, "Nenhum rewind em disco recente para desfazer.");
        return;
    };
    let Some(workspace) = startup.options.workspace_root.as_deref() else {
        *last_undo_checkpoint = Some(cp);
        notify(sink, "Workspace indisponível para desfazer o rewind.");
        return;
    };
    let session_id = startup
        .resume_path
        .as_deref()
        .and_then(|path| path.file_stem())
        .and_then(|stem| stem.to_str())
        .unwrap_or("undo")
        .to_owned();
    let workspace_owned = workspace.to_path_buf();
    let cp_clone = cp.clone();
    let restore_res = tokio::task::spawn_blocking(move || {
        slim_core::checkpoint::restore_turn_checkpoint(&workspace_owned, &session_id, &cp_clone)
    })
    .await
    .map_err(|e| format!("checkpoint undo task failed: {e}"))
    .and_then(|r| r);
    match restore_res {
        Ok(summary) => {
            *last_undo_checkpoint = summary.undo_checkpoint;
            notify(
                sink,
                format!(
                    "Rewind em disco desfeito: {} arquivo(s) restaurado(s) ({} removido(s)).",
                    summary.restored_files.len(),
                    summary.removed_files.len()
                ),
            );
        }
        Err(error) => {
            *last_undo_checkpoint = Some(cp);
            notify(sink, format!("Falha ao desfazer rewind: {error}"));
        }
    }
}

const REFUSED: &str = "Sessão não pode ser retomada";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_session_commands_allow_listing_without_mutating() {
        assert!(is_readonly_session_command(&UiCommand::ListSessions {
            request_id: 1,
        }));
        assert!(is_readonly_session_command(&UiCommand::ListTurns {
            request_id: 2,
        }));
        for mutating in [
            UiCommand::NewSession,
            UiCommand::UndoLastRewind,
            UiCommand::RenameSession {
                title: "demo".into(),
            },
            UiCommand::ResumeSession { id: "tui-1".into() },
            UiCommand::RewindSession {
                first_seq: 1,
                restore_files: false,
            },
        ] {
            assert!(!is_readonly_session_command(&mutating));
            assert!(is_session_command(&mutating));
        }
    }

    #[test]
    fn list_workspace_sessions_uses_index_cache_recovers_corrupt_and_invalidates_on_change() {
        use slim_core::session::{
            DurableEntry, DurableEntryRole, DurableRepo, JsonlRepo,
        };
        let root = std::env::temp_dir().join(format!(
            "slim-tui-index-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(&root).expect("create root");
        let canonical = fs::canonicalize(&root).expect("canonical");
        let sessions_dir = workspace_sessions_dir(&canonical, true)
            .expect("sessions dir ok")
            .expect("sessions dir");
        let path = sessions_dir.join("tui-demo1.jsonl");
        let header = DurableSessionHeader::new(
            "tui-demo1",
            "1000",
            canonical.to_string_lossy(),
            None,
            None,
        );
        let mut repo = JsonlRepo::create(&path, header).expect("create session");
        repo.append(DurableRecord::Entry {
            seq: 0,
            entry: DurableEntry {
                entry_id: "e-0".into(),
                role: DurableEntryRole::User,
                content: "hello from cache test".into(),
                parent_entry_id: None,
                operation_id: "op-0".into(),
                tool_call_id: None,
                tool_calls: Vec::new(),
                content_blocks: Vec::new(),
            },
        })
        .expect("append");
        drop(repo);

        // Corrupt index recovers gracefully and writes a valid one.
        fs::write(index_cache_path(&sessions_dir), b"{broken").expect("write corrupt");
        let first = list_workspace_sessions(&canonical, None).expect("first list");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].first_prompt, "hello from cache test");
        assert!(index_cache_path(&sessions_dir).is_file());

        // Cached hit preserves listing and probes `in_use` live.
        let lock_path = session_lock_path(&path);
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&lock_path)
            .expect("open lock");
        lock_file.try_lock().expect("lock");
        let locked = list_workspace_sessions(&canonical, None).expect("locked list");
        assert!(locked[0].in_use);
        drop(lock_file);
        let unlocked = list_workspace_sessions(&canonical, None).expect("unlocked list");
        assert!(!unlocked[0].in_use);

        // Mutating file size invalidates cached entry cleanly.
        let mut append_raw = fs::OpenOptions::new().append(true).open(&path).expect("open");
        writeln!(append_raw, "{{}}").expect("grow");
        drop(append_raw);
        let refreshed = list_workspace_sessions(&canonical, None).expect("refreshed list");
        assert_eq!(refreshed.len(), 1);
        assert!(refreshed[0].bytes > first[0].bytes);

        let _ = fs::remove_dir_all(&root);
    }
}

