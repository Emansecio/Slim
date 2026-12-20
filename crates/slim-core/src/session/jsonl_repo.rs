use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
use std::cell::Cell;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, RawHandle};

use serde_json::Value;

use super::event_log::{
    acquire_lock, configure_data_writer_sharing, data_path_from_handle, open_checked,
    open_data_handle, resolve_session_path,
};
use super::recovery::quarantine_torn_tail;
use super::repository::{validate_next, DurableAppendValidator, DurableRepo};
use super::schema_v2::{DurableRecord, DurableSessionHeader, MAX_DURABLE_SESSION_BYTES};

#[cfg(test)]
thread_local! {
    static APPEND_SYNC_CALLS: Cell<u64> = const { Cell::new(0) };
    static APPEND_FULL_SYNC_CALLS: Cell<u64> = const { Cell::new(0) };
    static FULL_REOPEN_PARSES: Cell<u64> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_full_reopen_parses() -> u64 {
    FULL_REOPEN_PARSES.with(|count| count.replace(0))
}

/// How hard an append is pushed to storage. `Barrier` orders the write ahead
/// of later ones (`F_BARRIERFSYNC` on macOS, `sync_data` elsewhere) and is
/// enough for records replay can lose or rebuild. `Full` forces stable storage
/// (`F_FULLFSYNC` on macOS) for a record that must survive power loss because
/// a non-idempotent external effect follows it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AppendSync {
    None,
    Barrier,
    Full,
}

pub struct JsonlRepo {
    path: PathBuf,
    file: File,
    /// Bytes in the data file. The session lock makes this handle the only
    /// writer, so it is tracked here instead of a `metadata()` call per append.
    len: u64,
    _lock: File,
    header: DurableSessionHeader,
    records: Vec<DurableRecord>,
    validator: DurableAppendValidator,
    poisoned: bool,
}

/// What this process's repository handle had written when it was handed back
/// as a preflight ([`JsonlRepo::resident`]). A later reopen of the session
/// compares it with the pinned file and, when nothing else touched the file,
/// reuses the known records and append validator instead of parsing and
/// revalidating the whole journal. Any difference falls back to the full parse.
#[derive(Clone)]
pub struct ResidentSession {
    stamp: FileStamp,
    header: DurableSessionHeader,
    record_count: usize,
    last_record: Option<DurableRecord>,
    /// Taken by the first reopen that matches; clones of the preflight share
    /// it, and a reopen that finds it empty rebuilds the validator from the
    /// already-known records (still without a parse).
    validator: Arc<Mutex<Option<DurableAppendValidator>>>,
}

impl std::fmt::Debug for ResidentSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResidentSession")
            .field("stamp", &self.stamp)
            .field("record_count", &self.record_count)
            .finish_non_exhaustive()
    }
}

/// Equality covers what identifies the written state; the cached validator is
/// derived from it.
impl PartialEq for ResidentSession {
    fn eq(&self, other: &Self) -> bool {
        self.stamp == other.stamp
            && self.record_count == other.record_count
            && self.header == other.header
            && self.last_record == other.last_record
    }
}

impl Eq for ResidentSession {}

/// File identity plus size and timestamps. An append changes the size, an
/// in-place rewrite changes the modification time and (on Unix) the status
/// change time, which `utimes` cannot restore, and a replacement changes the
/// identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileStamp {
    identity: FileIdentity,
    len: u64,
    modified: Option<SystemTime>,
    changed: Option<(i64, i64)>,
}

impl FileStamp {
    pub(crate) fn of(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        #[cfg(unix)]
        let changed = Some((metadata.ctime(), metadata.ctime_nsec()));
        #[cfg(not(unix))]
        let changed = None;
        Ok(Self {
            identity: file_identity(file)?,
            len: metadata.len(),
            modified: metadata.modified().ok(),
            changed,
        })
    }
}

/// A prefix the caller already holds for the file being opened.
struct KnownPrefix<'a> {
    header: &'a DurableSessionHeader,
    records: &'a [DurableRecord],
    resident: Option<&'a ResidentSession>,
    /// The file must still hold exactly this prefix; otherwise the prefix is
    /// only a hint and any other healthy content is accepted.
    required: bool,
}

impl ResidentSession {
    /// Resident state for a prefix read without the session lock, when the
    /// file stamp was the same before and after the read, so the read saw one
    /// complete state. Reuses the already-built validator when the file is
    /// unchanged.
    pub(crate) fn observed(
        before: FileStamp,
        after: FileStamp,
        header: &DurableSessionHeader,
        records: &[DurableRecord],
        validator: DurableAppendValidator,
    ) -> Option<Self> {
        (before == after).then(|| Self {
            stamp: after,
            header: header.clone(),
            record_count: records.len(),
            last_record: records.last().cloned(),
            validator: Arc::new(Mutex::new(Some(validator))),
        })
    }

    /// The validator for `known` when the pinned file is still exactly what
    /// this resident state recorded, or `None` when it must be parsed.
    fn reuse(
        &self,
        file: &File,
        known: &KnownPrefix<'_>,
    ) -> io::Result<Option<DurableAppendValidator>> {
        let unchanged = FileStamp::of(file)? == self.stamp
            && known.records.len() == self.record_count
            && known.records.last() == self.last_record.as_ref()
            && *known.header == self.header;
        if !unchanged {
            return Ok(None);
        }
        let taken = self
            .validator
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match taken {
            Some(validator) => Ok(Some(validator)),
            None => DurableAppendValidator::from_records(known.records).map(Some),
        }
    }
}

impl JsonlRepo {
    /// The state this handle wrote, for a later same-process reopen to skip the
    /// full parse. `None` when the handle cannot vouch for the file: it is
    /// poisoned by a failed write or the file size differs from what it wrote.
    pub fn resident(&self) -> Option<ResidentSession> {
        if self.poisoned {
            return None;
        }
        let stamp = FileStamp::of(&self.file).ok()?;
        if stamp.len != self.len {
            return None;
        }
        Some(ResidentSession {
            stamp,
            header: self.header.clone(),
            record_count: self.records.len(),
            last_record: self.records.last().cloned(),
            validator: Arc::new(Mutex::new(Some(self.validator.clone()))),
        })
    }

    pub fn create(path: impl AsRef<Path>, header: DurableSessionHeader) -> io::Result<Self> {
        Self::create_with_records(path, header, Vec::new())
    }

    pub(crate) fn create_with_records(
        path: impl AsRef<Path>,
        header: DurableSessionHeader,
        records: Vec<DurableRecord>,
    ) -> io::Result<Self> {
        let path = resolve_session_path(path.as_ref())?;
        Self::create_impl(path, header, records, |_| Ok(()))
    }

    fn create_impl(
        path: PathBuf,
        header: DurableSessionHeader,
        records: Vec<DurableRecord>,
        before_publish: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<Self> {
        let validator = if records.is_empty() {
            DurableAppendValidator::empty()
        } else {
            DurableAppendValidator::from_records(&records)?
        };
        let lock = acquire_lock(&path)?;
        if path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "durable session data file already exists",
            ));
        }

        let (temp_path, mut file) = create_temp_file(&path)?;
        let result = (|| -> io::Result<u64> {
            let encoded = encode_line(&header)?;
            ensure_line_fits(0, encoded.len())?;
            write_line(&mut file, &encoded)?;
            let mut length = encoded.len() as u64 + 1;
            for record in &records {
                let encoded = encode_line(record)?;
                ensure_line_fits(length, encoded.len())?;
                write_line(&mut file, &encoded)?;
                length += encoded.len() as u64 + 1;
            }
            if records.is_empty() {
                barrier_sync(&file)?;
            } else {
                file.sync_data()?;
            }
            before_publish(&temp_path)?;
            let temp_identity = file_identity(&file)?;
            publish_temp_file(&file, &temp_path, &path)?;
            if file_identity(&file)? != temp_identity {
                return Err(invalid_data("durable session file identity changed"));
            }
            file.seek(SeekFrom::End(0))
        })();
        let len = match result {
            Ok(len) => len,
            Err(error) => {
                drop(file);
                let _ = fs::remove_file(&temp_path);
                return Err(error);
            }
        };

        Ok(Self {
            path,
            file,
            len,
            _lock: lock,
            header,
            records,
            validator,
            poisoned: false,
        })
    }

    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_impl(path, |_, _| Ok(()))
    }

    /// Open a v2 repository without repairing a torn tail or inserting a
    /// missing separator. This is the safe handoff for resume callers after a
    /// read-only preflight: a changed or incomplete file fails closed and its
    /// bytes remain untouched.
    pub fn open_no_repair(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_impl_mode(path, |_, _| Ok(()), false, None)
    }

    /// Open a healthy v2 prefix without repair and require that the pinned
    /// handle still contains the exact header and records observed by a prior
    /// read-only preflight. This closes the preflight-to-open replacement
    /// window for resume callers.
    pub fn open_no_repair_expected(
        path: impl AsRef<Path>,
        expected_header: &DurableSessionHeader,
        expected_records: &[DurableRecord],
    ) -> io::Result<Self> {
        Self::open_impl_mode(
            path,
            |_, _| Ok(()),
            false,
            Some(KnownPrefix {
                header: expected_header,
                records: expected_records,
                resident: None,
                required: true,
            }),
        )
    }

    /// [`Self::open_no_repair_expected`] for a prefix carried with the
    /// resident state of the handle that wrote it: when the pinned file is
    /// unchanged since then, the known records and validator are reused and the
    /// journal is not parsed again. Any change takes the full expected check.
    pub(crate) fn open_no_repair_expected_resident(
        path: impl AsRef<Path>,
        expected_header: &DurableSessionHeader,
        expected_records: &[DurableRecord],
        resident: Option<&ResidentSession>,
    ) -> io::Result<Self> {
        Self::open_impl_mode(
            path,
            |_, _| Ok(()),
            false,
            Some(KnownPrefix {
                header: expected_header,
                records: expected_records,
                resident,
                required: true,
            }),
        )
    }

    /// [`Self::open_no_repair`] that reuses a known prefix and its resident
    /// state when the pinned file is unchanged since that state was taken. A
    /// changed file is parsed and accepted exactly as `open_no_repair` would.
    pub(crate) fn open_no_repair_hinted(
        path: impl AsRef<Path>,
        known_header: &DurableSessionHeader,
        known_records: &[DurableRecord],
        resident: Option<&ResidentSession>,
    ) -> io::Result<Self> {
        Self::open_impl_mode(
            path,
            |_, _| Ok(()),
            false,
            Some(KnownPrefix {
                header: known_header,
                records: known_records,
                resident,
                required: false,
            }),
        )
    }

    fn open_impl<F>(path: impl AsRef<Path>, before_path: F) -> io::Result<Self>
    where
        F: FnOnce(&File, &Path) -> io::Result<()>,
    {
        Self::open_impl_mode(path, before_path, true, None)
    }

    fn open_impl_mode<F>(
        path: impl AsRef<Path>,
        before_path: F,
        repair: bool,
        known: Option<KnownPrefix<'_>>,
    ) -> io::Result<Self>
    where
        F: FnOnce(&File, &Path) -> io::Result<()>,
    {
        let requested_path = path.as_ref();
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        configure_data_writer_sharing(&mut options);
        let mut file = open_data_handle(options, requested_path)?;
        before_path(&file, requested_path)?;
        let path = data_path_from_handle(&file, requested_path)?;
        let lock = acquire_lock(&path)?;
        // The stamp is read under the session lock, so no cooperating writer
        // can change the file between this check and the handoff.
        if let Some(known) = known.as_ref() {
            if let Some(resident) = known.resident {
                if let Some(validator) = resident.reuse(&file, known)? {
                    let len = file.seek(SeekFrom::End(0))?;
                    return Ok(Self {
                        path,
                        file,
                        len,
                        _lock: lock,
                        header: known.header.clone(),
                        records: known.records.to_vec(),
                        validator,
                        poisoned: false,
                    });
                }
            }
        }
        #[cfg(test)]
        FULL_REOPEN_PARSES.with(|count| count.set(count.get() + 1));
        let parsed = parse(&mut file)?;
        let header = parsed
            .header
            .ok_or_else(|| invalid_data("missing session header"))?;
        let validator = DurableAppendValidator::from_records(&parsed.records)?;
        if let Some(known) = known.as_ref().filter(|known| known.required) {
            if &header != known.header || parsed.records != known.records {
                return Err(invalid_data(
                    "durable session changed after read-only preflight",
                ));
            }
        }

        if let Some(tail) = parsed.torn_tail.as_deref() {
            if !repair {
                return Err(invalid_data(
                    "durable session has a torn tail; explicit recovery is required",
                ));
            }
            quarantine_torn_tail(&path, tail)?;
            file.set_len(parsed.valid_offset as u64)?;
            file.sync_data()?;
        } else if parsed.needs_separator {
            if !repair {
                return Err(invalid_data(
                    "durable session is missing a separator; explicit recovery is required",
                ));
            }
            file.seek(SeekFrom::End(0))?;
            file.write_all(b"\n")?;
            file.sync_data()?;
        }
        let len = file.seek(SeekFrom::End(0))?;

        Ok(Self {
            path,
            file,
            len,
            _lock: lock,
            header,
            records: parsed.records,
            validator,
            poisoned: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the only sequence accepted for the next append without
    /// mutating the repository. A maxed-out prefix has no representable
    /// successor and therefore fails closed.
    pub fn next_seq(&self) -> io::Result<u64> {
        self.records
            .last()
            .map(|record| {
                record.seq().checked_add(1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "durable session sequence overflowed",
                    )
                })
            })
            .unwrap_or(Ok(0))
    }
}

impl DurableRepo for JsonlRepo {
    fn header(&self) -> &DurableSessionHeader {
        &self.header
    }

    fn records(&self) -> &[DurableRecord] {
        &self.records
    }

    fn append(&mut self, record: DurableRecord) -> io::Result<()> {
        self.append_batch(vec![record])
    }

    fn append_batch(&mut self, records: Vec<DurableRecord>) -> io::Result<()> {
        self.append_records(records, AppendSync::Barrier)
    }
}

impl JsonlRepo {
    /// Appends a record without forcing a data sync. The bytes are written and
    /// visible to readers on this handle, and the next synced append flushes
    /// them to storage. Intended for observability-only records where losing a
    /// trailing line on crash is acceptable; torn-tail recovery bounds a
    /// partially flushed tail.
    pub(crate) fn append_unsynced(&mut self, record: DurableRecord) -> io::Result<()> {
        self.append_unsynced_batch(vec![record])
    }

    pub(crate) fn append_unsynced_batch(&mut self, records: Vec<DurableRecord>) -> io::Result<()> {
        self.append_records(records, AppendSync::None)
    }

    /// Issues a single ordering barrier sync for previously appended unsynced
    /// records (e.g., batching multiple CodeMode `store()` calls into 1 sync).
    pub(crate) fn sync_barrier(&mut self) -> io::Result<()> {
        if self.poisoned {
            return Err(io::Error::other("durable session repository is poisoned"));
        }
        sync_append_data(&self.file, AppendSync::Barrier)
    }

    /// Appends records and forces them to stable storage even where ordinary
    /// appends only order them (see [`AppendSync`]). For records written before
    /// a non-idempotent external effect.
    pub(crate) fn append_full_sync_batch(&mut self, records: Vec<DurableRecord>) -> io::Result<()> {
        self.append_records(records, AppendSync::Full)
    }

    fn append_records(&mut self, records: Vec<DurableRecord>, sync: AppendSync) -> io::Result<()> {
        if self.poisoned {
            return Err(io::Error::other("durable session repository is poisoned"));
        }
        if records.is_empty() {
            return Ok(());
        }
        // One buffer for the whole batch: a single write instead of one per record.
        // Serialize and check line limits before mutating the validator so size
        // overflow errors never touch validator state.
        let mut buffer = Vec::new();
        let mut line_lens = Vec::with_capacity(records.len());
        for record in &records {
            let start = buffer.len();
            if let Err(error) = serde_json::to_writer(&mut buffer, record) {
                self.poisoned = true;
                return Err(io::Error::other(error));
            }
            line_lens.push(buffer.len() - start);
            buffer.push(b'\n');
        }
        let mut final_len = self.len;
        for line_len in &line_lens {
            ensure_line_fits(final_len, *line_len)?;
            final_len = final_len
                .checked_add(*line_len as u64)
                .and_then(|length| length.checked_add(1))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "durable session size overflowed",
                    )
                })?;
        }
        self.validator
            .apply_batch_in_place(&self.records, &records)?;
        let write_result = self.file.write_all(&buffer).and_then(|_| match sync {
            AppendSync::None => Ok(()),
            mode => sync_append_data(&self.file, mode),
        });
        if let Err(error) = write_result {
            self.poisoned = true;
            return Err(error);
        }
        self.len = final_len;
        self.records.extend(records);
        Ok(())
    }
}

pub(crate) struct ParsedJsonl {
    pub(crate) header: Option<DurableSessionHeader>,
    pub(crate) records: Vec<DurableRecord>,
    pub(crate) valid_offset: usize,
    pub(crate) torn_tail: Option<Vec<u8>>,
    pub(crate) needs_separator: bool,
}

/// A record line decoded without an intermediate `Value`, or `None` when it
/// is anything else (a header, malformed or unusual JSON).
fn decode_record_line(line: &[u8]) -> Option<DurableRecord> {
    serde_json::from_slice::<DurableRecord>(line).ok()
}

pub(crate) fn parse(file: &mut File) -> io::Result<ParsedJsonl> {
    let file_len = file.metadata()?.len();
    if file_len > MAX_DURABLE_SESSION_BYTES {
        return Err(invalid_data(
            "durable session file exceeds the 64 MiB limit",
        ));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::with_capacity(file_len as usize);
    (&mut *file)
        .take(MAX_DURABLE_SESSION_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_DURABLE_SESSION_BYTES {
        return Err(invalid_data(
            "durable session file exceeds the 64 MiB limit",
        ));
    }
    parse_bytes(bytes)
}

pub(crate) fn parse_bytes(bytes: Vec<u8>) -> io::Result<ParsedJsonl> {
    if bytes.len() as u64 > MAX_DURABLE_SESSION_BYTES {
        return Err(invalid_data(
            "durable session file exceeds the 64 MiB limit",
        ));
    }
    let mut offset = 0usize;
    let mut header = None;
    let mut records = Vec::new();
    let mut torn_tail = None;
    let mut needs_separator = false;

    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let has_newline = line.ends_with(b"\n");
        let is_final_line = offset + line.len() == bytes.len();
        // Records after the header are decoded straight from the line. Going
        // through a `Value` first builds every record twice; that path stays
        // for the header and for any line the direct decode refuses, so
        // errors and tolerated oddities are exactly what they were.
        if header.is_some() {
            if let Some(record) = decode_record_line(line) {
                validate_next(&records, record.seq())
                    .map_err(|_| invalid_data("record sequence is not increasing"))?;
                records.push(record);
                if is_final_line && !has_newline {
                    needs_separator = true;
                }
                offset += line.len();
                continue;
            }
        }
        let value = match serde_json::from_slice::<Value>(line) {
            Ok(value) => value,
            Err(error) if !has_newline && is_final_line && is_torn_tail_error(line, &error) => {
                torn_tail = Some(bytes[offset..].to_vec());
                break;
            }
            Err(_) => return Err(invalid_data("invalid durable session JSON")),
        };

        let record_type = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("durable session record type is invalid"))?;
        if header.is_none() {
            if record_type != "session" {
                return Err(invalid_data("record before session header"));
            }
            header = Some(
                serde_json::from_value::<DurableSessionHeader>(value).map_err(invalid_data_from)?,
            );
        } else if record_type == "session" {
            return Err(invalid_data("duplicate session header"));
        } else {
            let record =
                serde_json::from_value::<DurableRecord>(value).map_err(invalid_data_from)?;
            validate_next(&records, record.seq())
                .map_err(|_| invalid_data("record sequence is not increasing"))?;
            records.push(record);
        }

        if is_final_line && !has_newline {
            needs_separator = true;
        }
        offset += line.len();
    }

    Ok(ParsedJsonl {
        header,
        records,
        valid_offset: offset,
        torn_tail,
        needs_separator,
    })
}

fn is_torn_tail_error(line: &[u8], error: &serde_json::Error) -> bool {
    if error.is_eof() || line.iter().all(|&b| b == 0) {
        return true;
    }
    let trimmed_len = line
        .iter()
        .rposition(|&b| b != 0)
        .map_or(0, |index| index + 1);
    if trimmed_len == line.len() {
        return false;
    }
    let trimmed = &line[..trimmed_len];
    trimmed.is_empty()
        || matches!(serde_json::from_slice::<Value>(trimmed), Err(err) if err.is_eof())
}

fn encode_line<T: serde::Serialize>(value: &T) -> io::Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(io::Error::other)
}

/// One write per record: the file is unbuffered, so the separator written on
/// its own would be a second system call per line.
fn write_line(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    let mut line = Vec::with_capacity(bytes.len() + 1);
    line.extend_from_slice(bytes);
    line.push(b'\n');
    file.write_all(&line)
}

fn sync_append_data(file: &File, mode: AppendSync) -> io::Result<()> {
    #[cfg(test)]
    {
        APPEND_SYNC_CALLS.with(|calls| calls.set(calls.get().saturating_add(1)));
        if mode == AppendSync::Full {
            APPEND_FULL_SYNC_CALLS.with(|calls| calls.set(calls.get().saturating_add(1)));
        }
    }
    if mode == AppendSync::Barrier {
        return barrier_sync(file);
    }
    file.sync_data()
}

/// macOS: `sync_data` is `F_FULLFSYNC` (about 8x slower than the barrier on
/// APFS). `F_BARRIERFSYNC` keeps write order, which is all replay needs; it
/// falls back to the full sync where the volume does not support it.
#[cfg(target_os = "macos")]
fn barrier_sync(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: the descriptor is valid for the duration of the borrow and
    // F_BARRIERFSYNC takes no argument.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == -1 {
        return file.sync_data();
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn barrier_sync(file: &File) -> io::Result<()> {
    file.sync_data()
}

#[cfg(test)]
pub(crate) fn take_append_full_sync_calls() -> u64 {
    APPEND_FULL_SYNC_CALLS.with(|calls| {
        let value = calls.get();
        calls.set(0);
        value
    })
}

#[cfg(test)]
pub(crate) fn take_append_sync_calls() -> u64 {
    APPEND_SYNC_CALLS.with(|calls| {
        let value = calls.get();
        calls.set(0);
        value
    })
}

fn ensure_line_fits(current_len: u64, encoded_len: usize) -> io::Result<()> {
    let encoded_len = u64::try_from(encoded_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "durable JSON line is too large",
        )
    })?;
    let final_len = current_len
        .checked_add(encoded_len)
        .and_then(|length| length.checked_add(1))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "durable session size overflowed",
            )
        })?;
    if final_len > MAX_DURABLE_SESSION_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "durable session would exceed the 64 MiB limit",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity(u64, u64);

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct WinFileTime {
    low: u32,
    high: u32,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct ByHandleFileInformation {
    file_attributes: u32,
    creation_time: WinFileTime,
    last_access_time: WinFileTime,
    last_write_time: WinFileTime,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    #[link_name = "GetFileInformationByHandle"]
    fn get_file_information_by_handle(
        file: RawHandle,
        information: *mut ByHandleFileInformation,
    ) -> i32;

    #[link_name = "SetFileInformationByHandle"]
    fn set_file_information_by_handle(
        file: RawHandle,
        information_class: u32,
        information: *mut std::ffi::c_void,
        buffer_size: u32,
    ) -> i32;
}

fn file_identity(file: &File) -> io::Result<FileIdentity> {
    #[cfg(windows)]
    {
        let mut information = ByHandleFileInformation::default();
        let result =
            unsafe { get_file_information_by_handle(file.as_raw_handle(), &mut information) };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(FileIdentity(
            u64::from(information.volume_serial_number),
            (u64::from(information.file_index_high) << 32) | u64::from(information.file_index_low),
        ))
    }
    #[cfg(unix)]
    {
        let metadata = file.metadata()?;
        Ok(FileIdentity(metadata.dev(), metadata.ino()))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let metadata = file.metadata()?;
        Ok(FileIdentity(metadata.len(), metadata.len()))
    }
}

fn create_temp_file(path: &Path) -> io::Result<(PathBuf, File)> {
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "session path has no file name")
    })?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let base = path.with_file_name(format!(
        ".{}.tmp-{}-{stamp}",
        file_name.to_string_lossy(),
        std::process::id()
    ));
    // Every name here already carries the pid and a nanosecond stamp; a run
    // of collisions this long is a hostile or broken directory, not a race.
    for index in 0..TEMP_NAME_ATTEMPTS {
        let candidate = if index == 0 {
            base.clone()
        } else {
            PathBuf::from(format!("{}.{}", base.display(), index))
        };
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        configure_temp_file_access(&mut options);
        match open_checked(options, &candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free temporary name beside the session file",
    ))
}

const TEMP_NAME_ATTEMPTS: u32 = 1_024;

#[cfg(windows)]
fn configure_temp_file_access(options: &mut OpenOptions) {
    const DELETE: u32 = 0x0001_0000;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    options.access_mode(GENERIC_READ | GENERIC_WRITE | DELETE);
    configure_data_writer_sharing(options);
}

#[cfg(not(windows))]
fn configure_temp_file_access(_options: &mut OpenOptions) {}

#[cfg(windows)]
fn publish_temp_file(file: &File, _temp_path: &Path, final_path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[repr(C)]
    struct FileRenameInfoHeader {
        replace_if_exists: u32,
        root_directory: RawHandle,
        file_name_length: u32,
        file_name: [u16; 1],
    }

    const FILE_RENAME_INFO: u32 = 3;
    let wide_name: Vec<u16> = final_path.as_os_str().encode_wide().collect();
    let file_name_length = wide_name
        .len()
        .checked_mul(2)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "rename path is too long"))?;
    // The backing payload includes a terminator; FileNameLength below excludes it.
    let name_bytes = file_name_length
        .checked_add(std::mem::size_of::<u16>())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "rename path is too long"))?;
    let header_bytes = std::mem::offset_of!(FileRenameInfoHeader, file_name);
    let total_bytes = header_bytes
        .checked_add(name_bytes)
        .map(|bytes| bytes.max(std::mem::size_of::<FileRenameInfoHeader>()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "rename path is too long"))?;
    let word_count = total_bytes.div_ceil(std::mem::size_of::<usize>());
    let mut storage = vec![0usize; word_count];
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            storage.as_mut_ptr().cast::<u8>(),
            storage.len() * std::mem::size_of::<usize>(),
        )
    };
    let file_name_length_offset = std::mem::offset_of!(FileRenameInfoHeader, file_name_length);
    bytes[file_name_length_offset..file_name_length_offset + 4].copy_from_slice(
        &u32::try_from(file_name_length)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "rename path is too long"))?
            .to_ne_bytes(),
    );
    for (index, unit) in wide_name.iter().copied().enumerate() {
        let start = header_bytes + index * std::mem::size_of::<u16>();
        bytes[start..start + std::mem::size_of::<u16>()].copy_from_slice(&unit.to_ne_bytes());
    }
    let buffer_size = u32::try_from(total_bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "rename path is too long"))?;
    let result = unsafe {
        set_file_information_by_handle(
            file.as_raw_handle(),
            FILE_RENAME_INFO,
            bytes.as_mut_ptr().cast(),
            buffer_size,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn publish_temp_file(file: &File, temp_path: &Path, final_path: &Path) -> io::Result<()> {
    let _ = file;
    // A same-filesystem hard link publishes without replacing a raced destination;
    // unlinking the temporary name leaves the already-open inode at the final path.
    // Filesystems without hard links fall back to a guarded rename.
    crate::tools::link_or_rename_into_gap(temp_path, final_path)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn invalid_data_from(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_path() -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = root.join(format!(
            "slim-jsonl-repo-identity-{}-{stamp}-{seq}",
            std::process::id()
        ));
        assert_eq!(candidate.parent(), Some(root.as_path()));
        fs::create_dir(&candidate).expect("create unique test directory");
        let directory = fs::canonicalize(&candidate).expect("canonical test directory");
        assert_eq!(directory.parent(), Some(root.as_path()));
        directory.join("session.jsonl")
    }

    #[test]
    fn initial_records_are_complete_before_publication() {
        let path = test_path();
        let records: Vec<_> = (0..3)
            .map(|seq| DurableRecord::Fact {
                seq,
                fact: super::super::schema_v2::DurableFact {
                    namespace: "initial".into(),
                    key: format!("k-{seq}"),
                    value: Value::Null,
                },
            })
            .collect();
        let mut repo = JsonlRepo::create_impl(
            path.clone(),
            DurableSessionHeader::new("initial", "now", "D:\\Slim", None, None),
            records.clone(),
            |staged| {
                assert!(!path.exists(), "no partial session at its final path");
                let data = fs::read_to_string(staged)?;
                let actual: Vec<DurableRecord> = data
                    .lines()
                    .skip(1)
                    .map(|line| serde_json::from_str(line).expect("staged record"))
                    .collect();
                assert_eq!(actual, records);
                Ok(())
            },
        )
        .expect("publish initial records");
        assert_eq!(repo.records(), records.as_slice());
        let mut next = records[2].clone();
        if let DurableRecord::Fact { seq, .. } = &mut next {
            *seq = 3;
        }
        repo.append(next).expect("validator retains initial prefix");
        drop(repo);
        let reopened = JsonlRepo::open_no_repair(&path).expect("complete session");
        assert_eq!(reopened.records().len(), 4);
        drop(reopened);
        fs::remove_dir_all(path.parent().unwrap()).expect("cleanup");
    }

    #[test]
    fn failed_initial_publication_leaves_no_partial_session_or_overwrite() {
        for race_destination in [false, true] {
            let path = test_path();
            let mut staged_path = None;
            let result = JsonlRepo::create_impl(
                path.clone(),
                DurableSessionHeader::new("initial", "now", "D:\\Slim", None, None),
                Vec::new(),
                |staged| {
                    staged_path = Some(staged.to_owned());
                    assert!(!path.exists());
                    if race_destination {
                        fs::write(&path, b"existing destination")?;
                        Ok(())
                    } else {
                        Err(io::Error::other("injected failure before publish"))
                    }
                },
            );
            assert!(result.is_err());
            assert!(!staged_path.unwrap().exists(), "failed staging is removed");
            if race_destination {
                assert_eq!(fs::read(&path).unwrap(), b"existing destination");
            } else {
                assert!(!path.exists());
                drop(
                    JsonlRepo::create(
                        &path,
                        DurableSessionHeader::new("retry", "now", "D:\\Slim", None, None),
                    )
                    .expect("released lock permits retry"),
                );
            }
            fs::remove_dir_all(path.parent().unwrap()).expect("cleanup");
        }
    }

    #[test]
    fn publish_keeps_the_original_handle_published() {
        let requested = test_path();
        let path = resolve_session_path(&requested).expect("resolve path");
        let (temp_path, mut file) = create_temp_file(&path).expect("create temp file");
        let header = DurableSessionHeader::new("identity", "now", "D:\\Slim", None, None);
        let encoded = encode_line(&header).expect("encode header");
        write_line(&mut file, &encoded).expect("write header");
        file.sync_data().expect("sync header");
        let identity = file_identity(&file).expect("temp identity");

        publish_temp_file(&file, &temp_path, &path).expect("publish by handle");

        assert_eq!(file_identity(&file).expect("published identity"), identity);
        assert!(!temp_path.exists(), "published temp path must be gone");
        file.seek(SeekFrom::End(0)).expect("seek published handle");
        assert_eq!(fs::read(&path).expect("read published data"), {
            let mut expected = encoded;
            expected.push(b'\n');
            expected
        });
        drop(file);
        fs::remove_dir_all(path.parent().expect("test directory")).expect("remove test directory");
    }

    #[test]
    fn append_batch_syncs_once_for_multiple_records() {
        let requested = test_path();
        let mut repo = JsonlRepo::create(
            &requested,
            DurableSessionHeader::new("batch-sync", "now", "D:\\Slim", None, None),
        )
        .expect("create repo");
        take_append_sync_calls();

        repo.append_batch(
            (0..3)
                .map(|seq| DurableRecord::Fact {
                    seq,
                    fact: super::super::schema_v2::DurableFact {
                        namespace: "batch".into(),
                        key: format!("k-{seq}"),
                        value: serde_json::Value::Null,
                    },
                })
                .collect(),
        )
        .expect("append batch");

        assert_eq!(take_append_sync_calls(), 1);
        assert_eq!(repo.records().len(), 3);
        drop(repo);
        fs::remove_dir_all(requested.parent().expect("test directory")).expect("cleanup");
    }

    #[test]
    fn only_append_full_sync_requests_a_full_sync_and_len_tracks_the_file() {
        let requested = test_path();
        let mut repo = JsonlRepo::create(
            &requested,
            DurableSessionHeader::new("sync-mode", "now", "D:\\Slim", None, None),
        )
        .expect("create repo");
        let fact = |seq: u64| DurableRecord::Fact {
            seq,
            fact: super::super::schema_v2::DurableFact {
                namespace: "sync".into(),
                key: format!("k-{seq}"),
                value: serde_json::Value::Null,
            },
        };
        take_append_sync_calls();
        take_append_full_sync_calls();

        repo.append(fact(0)).expect("ordinary append");
        repo.append_unsynced(fact(1)).expect("unsynced append");
        assert_eq!(take_append_sync_calls(), 1);
        assert_eq!(take_append_full_sync_calls(), 0);

        repo.append_full_sync_batch(vec![fact(2)])
            .expect("full sync append");
        assert_eq!(take_append_sync_calls(), 1);
        assert_eq!(take_append_full_sync_calls(), 1);

        repo.append_batch(vec![fact(3), fact(4)]).expect("batch");
        assert_eq!(
            repo.len,
            repo.file.metadata().expect("metadata").len(),
            "tracked length must match the file"
        );
        drop(repo);
        let reopened = JsonlRepo::open(&requested).expect("reopen");
        assert_eq!(reopened.records().len(), 5);
        assert_eq!(
            reopened.len,
            fs::metadata(&requested).expect("metadata").len()
        );
        drop(reopened);
        fs::remove_dir_all(requested.parent().expect("test directory")).expect("cleanup");
    }

    #[test]
    fn publish_does_not_replace_an_existing_destination() {
        let requested = test_path();
        let path = resolve_session_path(&requested).expect("resolve path");
        let (temp_path, mut file) = create_temp_file(&path).expect("create temp file");
        let existing = b"existing destination";
        fs::write(&path, existing).expect("write existing destination");
        write_line(&mut file, b"temporary").expect("write temp");
        file.sync_data().expect("sync temp");

        let error = publish_temp_file(&file, &temp_path, &path)
            .expect_err("existing destination must reject publication");
        assert!(matches!(
            error.kind(),
            io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
        ));
        assert_eq!(
            fs::read(&path).expect("read existing destination"),
            existing
        );
        drop(file);
        let _ = fs::remove_file(&temp_path);
        fs::remove_dir_all(path.parent().expect("test directory")).expect("remove test directory");
    }

    #[test]
    fn append_rejects_size_overflow_without_changing_bytes_or_state() {
        let requested = test_path();
        let mut repo = JsonlRepo::create(
            &requested,
            DurableSessionHeader::new("overflow", "now", "D:\\Slim", None, None),
        )
        .expect("create repository");
        repo.file
            .set_len(MAX_DURABLE_SESSION_BYTES)
            .expect("make bounded-size file");
        repo.len = repo
            .file
            .seek(SeekFrom::End(0))
            .expect("seek bounded-size file");
        let before_len = repo.file.metadata().expect("metadata").len();
        let before_records = repo.records.clone();
        let record = DurableRecord::Fact {
            seq: 0,
            fact: super::super::schema_v2::DurableFact {
                namespace: "ns".into(),
                key: "key".into(),
                value: serde_json::Value::Null,
            },
        };
        let error = repo.append(record).expect_err("size overflow must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            repo.file.metadata().expect("metadata after").len(),
            before_len
        );
        assert_eq!(repo.records, before_records);
        drop(repo);
        fs::remove_dir_all(requested.parent().expect("test directory")).expect("cleanup");
    }

    #[test]
    fn append_does_not_rescan_prefix_and_open_validates_once() {
        use super::super::repository::take_full_prefix_validations;

        let _ = take_full_prefix_validations();
        let requested = test_path();
        let mut repo = JsonlRepo::create(
            &requested,
            DurableSessionHeader::new("incremental", "now", "D:\\Slim", None, None),
        )
        .expect("create repository");
        assert_eq!(take_full_prefix_validations(), 0);
        for seq in 0..24 {
            repo.append(DurableRecord::Fact {
                seq,
                fact: super::super::schema_v2::DurableFact {
                    namespace: "ns".into(),
                    key: format!("k-{seq}"),
                    value: serde_json::Value::Null,
                },
            })
            .expect("append fact");
        }
        assert_eq!(
            take_full_prefix_validations(),
            0,
            "jsonl append must not revalidate the whole prefix"
        );
        let before = repo.records.clone();
        let error = repo
            .append(DurableRecord::Fact {
                seq: 0,
                fact: super::super::schema_v2::DurableFact {
                    namespace: "ns".into(),
                    key: "dup".into(),
                    value: serde_json::Value::Null,
                },
            })
            .expect_err("duplicate sequence");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(repo.records, before);
        drop(repo);

        JsonlRepo::open(&requested).expect("open reconstructed prefix");
        assert_eq!(take_full_prefix_validations(), 1);
        fs::remove_dir_all(requested.parent().expect("test directory")).expect("cleanup");
    }

    #[test]
    fn create_rejects_oversized_header_before_publishing() {
        let requested = test_path();
        let header = DurableSessionHeader::new(
            "x".repeat((MAX_DURABLE_SESSION_BYTES as usize) + 1),
            "now",
            "D:\\Slim",
            None,
            None,
        );
        let error = match JsonlRepo::create(&requested, header) {
            Ok(_) => panic!("oversized header must fail before publish"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(
            !requested.exists(),
            "oversized header must not publish data"
        );
        fs::remove_dir_all(requested.parent().expect("test directory")).expect("cleanup");
    }

    #[cfg(windows)]
    #[test]
    fn open_derives_pinned_target_path_from_handle_before_alias_changes() {
        use std::os::windows::fs::symlink_file;

        let requested = test_path();
        let parent = requested.parent().expect("test directory");
        let target_a = requested.clone();
        let target_b = parent.join("other.jsonl");
        let alias = parent.join("alias.jsonl");
        let repo_a = JsonlRepo::create(
            &target_a,
            DurableSessionHeader::new("pinned-a", "now", "D:\\Slim", None, None),
        )
        .expect("create target a");
        drop(repo_a);
        let repo_b = JsonlRepo::create(
            &target_b,
            DurableSessionHeader::new("pinned-b", "now", "D:\\Slim", None, None),
        )
        .expect("create target b");
        drop(repo_b);
        match symlink_file(&target_a, &alias) {
            Ok(()) => {}
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(1314) =>
            {
                fs::remove_dir_all(parent).expect("remove test directory");
                return;
            }
            Err(error) => panic!("symlink setup failed: {error}"),
        }

        let pinned = JsonlRepo::open_impl(&alias, |_, alias_path| {
            fs::remove_file(alias_path)?;
            symlink_file(&target_b, alias_path)
        })
        .expect("open pinned target");
        let canonical_a = fs::canonicalize(&target_a).expect("canonical target a");
        assert_eq!(pinned.path(), canonical_a.as_path());
        assert!(
            JsonlRepo::open(&target_b).is_ok(),
            "lock must remain on target a"
        );
        drop(pinned);
        fs::remove_dir_all(parent).expect("remove test directory");
    }

    fn resident_fact(seq: u64) -> DurableRecord {
        DurableRecord::Fact {
            seq,
            fact: super::super::schema_v2::DurableFact {
                namespace: "resident".into(),
                key: format!("k-{seq}"),
                value: Value::from(seq),
            },
        }
    }

    /// A session written by this process's handle and handed back as a
    /// preflight, as the end of a durable run does.
    fn resident_session() -> (PathBuf, super::super::resume::SessionPreflight) {
        let path = test_path();
        let mut repo = JsonlRepo::create(
            &path,
            DurableSessionHeader::new("resident", "now", "/tmp", None, None),
        )
        .expect("create session");
        for seq in 0..4 {
            repo.append(resident_fact(seq)).expect("append fact");
        }
        let preflight = super::super::resume::SessionPreflight::from_open_repo(&repo);
        assert!(
            preflight.resident.is_some(),
            "a healthy handle vouches for its file"
        );
        drop(repo);
        take_full_reopen_parses();
        super::super::repository::take_full_prefix_validations();
        (path, preflight)
    }

    #[test]
    fn unchanged_resident_session_reopens_without_parsing() {
        let (path, preflight) = resident_session();
        let mut repo = preflight.open_expected().expect("reopen unchanged session");
        assert_eq!(
            take_full_reopen_parses(),
            0,
            "no reparse of an unchanged file"
        );
        assert_eq!(
            super::super::repository::take_full_prefix_validations(),
            0,
            "the validator is reused, not rebuilt"
        );
        assert_eq!(repo.records(), preflight.records.as_slice());
        assert_eq!(repo.header(), preflight.header.as_ref().unwrap());
        // The reused validator is the one a full parse would rebuild.
        assert_eq!(
            repo.validator,
            DurableAppendValidator::from_records(repo.records()).expect("rebuild")
        );
        assert!(
            repo.append(resident_fact(3)).is_err(),
            "repeated sequence rejected"
        );
        repo.append(resident_fact(4))
            .expect("next sequence accepted");
        drop(repo);
        let reopened = JsonlRepo::open_no_repair(&path).expect("file stays healthy");
        assert_eq!(reopened.records().len(), 5);
        drop(reopened);
        // A clone whose validator was already taken still skips the parse.
        let second =
            SessionPreflight::from_open_repo(&JsonlRepo::open_no_repair(&path).expect("open"));
        let clone = second.clone();
        drop(second.open_expected().expect("first reopen"));
        take_full_reopen_parses();
        drop(clone.open_expected().expect("clone reopen"));
        assert_eq!(take_full_reopen_parses(), 0);
        fs::remove_dir_all(path.parent().unwrap()).expect("cleanup");
    }

    use super::super::resume::SessionPreflight;

    #[test]
    fn external_append_after_resident_snapshot_takes_the_full_check() {
        let (path, preflight) = resident_session();
        {
            let mut other = JsonlRepo::open_no_repair(&path).expect("another writer");
            other.append(resident_fact(4)).expect("external append");
        }
        take_full_reopen_parses();
        let error = preflight
            .open_expected()
            .err()
            .expect("changed session is refused");
        assert!(
            error
                .to_string()
                .contains("durable session changed after read-only preflight"),
            "{error}"
        );
        assert_eq!(take_full_reopen_parses(), 1, "the change forced a parse");
        // The lenient reopen accepts the new content after parsing it.
        let repo = preflight.reopen_no_repair().expect("lenient reopen");
        assert_eq!(repo.records().len(), 5);
        assert_eq!(take_full_reopen_parses(), 1);
        drop(repo);
        fs::remove_dir_all(path.parent().unwrap()).expect("cleanup");
    }

    #[test]
    fn rewritten_or_replaced_session_is_parsed_again() {
        let (path, preflight) = resident_session();
        let bytes = fs::read(&path).expect("read session");
        // Same bytes rewritten in place: identity and size match, the times do not.
        fs::write(&path, &bytes).expect("rewrite in place");
        drop(preflight.open_expected().expect("same content is accepted"));
        assert_eq!(take_full_reopen_parses(), 1, "rewrite detected");

        fs::remove_dir_all(path.parent().unwrap()).expect("cleanup");

        // Same bytes under a new file at the path: the identity differs.
        let (path, preflight) = resident_session();
        let staged = path.with_extension("staged");
        fs::write(&staged, fs::read(&path).expect("read")).expect("stage copy");
        fs::rename(&staged, &path).expect("replace session");
        drop(preflight.open_expected().expect("same content is accepted"));
        assert_eq!(take_full_reopen_parses(), 1, "replacement detected");

        // A different header in the snapshot never takes the fast path.
        let (path2, mut preflight) = resident_session();
        preflight.header.as_mut().unwrap().id = "other".into();
        assert!(preflight.open_expected().is_err());
        assert_eq!(take_full_reopen_parses(), 1);
        fs::remove_dir_all(path2.parent().unwrap()).expect("cleanup");
        fs::remove_dir_all(path.parent().unwrap()).expect("cleanup");
    }

    #[test]
    fn read_only_preflight_of_a_quiet_file_reopens_without_parsing() {
        let (path, _) = resident_session();
        let preflight = super::super::resume::preflight_session(&path).expect("preflight");
        assert!(preflight.resident.is_some());
        take_full_reopen_parses();
        super::super::repository::take_full_prefix_validations();
        let repo = preflight.open_expected().expect("reopen");
        assert_eq!(take_full_reopen_parses(), 0);
        assert_eq!(
            super::super::repository::take_full_prefix_validations(),
            0,
            "stashed validator must be reused without rebuilding"
        );
        assert_eq!(repo.records(), preflight.records.as_slice());
        drop(repo);
        {
            let mut other = JsonlRepo::open_no_repair(&path).expect("writer");
            other.append(resident_fact(4)).expect("append");
        }
        take_full_reopen_parses();
        assert!(
            preflight.open_expected().is_err(),
            "append after preflight refused"
        );
        assert_eq!(take_full_reopen_parses(), 1);
        fs::remove_dir_all(path.parent().unwrap()).expect("cleanup");
    }

    #[test]
    fn nul_padded_torn_tail_is_classified_as_torn_tail_and_recovers() {
        for tail in [b"\0\0\0\0".as_slice(), b"{\"type\":\"ent\0\0".as_slice()] {
            let path = test_path();
            let mut repo = JsonlRepo::create(
                &path,
                DurableSessionHeader::new("nul-tail", "now", "/tmp", None, None),
            )
            .expect("create session");
            repo.append(resident_fact(0)).expect("append fact");
            drop(repo);

            let mut file = OpenOptions::new().append(true).open(&path).expect("append");
            file.write_all(tail).expect("write NUL-padded tail");
            drop(file);

            let report = super::super::resume::preflight_session(&path).expect("preflight");
            assert!(
                matches!(
                    report.status,
                    super::super::resume::PreflightStatus::TornTail { tail_bytes, .. }
                        if tail_bytes == tail.len()
                ),
                "expected TornTail, got {:?}",
                report.status
            );
            let recovered = JsonlRepo::open(&path).expect("recover torn tail");
            assert_eq!(recovered.records(), &[resident_fact(0)]);
            drop(recovered);
            fs::remove_dir_all(path.parent().unwrap()).expect("cleanup");
        }
    }

    #[test]
    fn non_nul_corrupt_tail_remains_invalid() {
        for garbage in [b"{bad-json".as_slice(), b"{bad-json\0\0".as_slice()] {
            let path = test_path();
            let mut repo = JsonlRepo::create(
                &path,
                DurableSessionHeader::new("bad-tail", "now", "/tmp", None, None),
            )
            .expect("create session");
            repo.append(resident_fact(0)).expect("append fact");
            drop(repo);

            let mut file = OpenOptions::new().append(true).open(&path).expect("append");
            file.write_all(garbage).expect("write garbage");
            drop(file);
            let before = fs::read(&path).expect("read before");

            let report = super::super::resume::preflight_session(&path).expect("preflight");
            assert!(
                matches!(
                    report.status,
                    super::super::resume::PreflightStatus::Invalid { .. }
                ),
                "expected Invalid, got {:?}",
                report.status
            );
            assert!(JsonlRepo::open(&path).is_err());
            assert_eq!(fs::read(&path).expect("bytes unchanged"), before);
            fs::remove_dir_all(path.parent().unwrap()).expect("cleanup");
        }
    }
}
