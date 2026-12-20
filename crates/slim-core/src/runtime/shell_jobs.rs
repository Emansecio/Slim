//! Session or run owned shell jobs; workers use the existing process executor.
use super::*;
use std::collections::{BTreeMap, VecDeque};
use std::io::Write as IoWrite;
use std::sync::atomic::AtomicU64;
use std::sync::MutexGuard;
use std::time::Duration;

const MAX_RUNNING: usize = 4;
const MAX_RETAINED: usize = 32;
const JOB_PREFIX: &str = "shell-";
/// Longest single `shell_job` wait; also the schema's `timeout_ms` maximum.
const MAX_WAIT_MS: u64 = 60_000;
/// Default wait when `shell_job wait` omits `timeout_ms`: stays within the 30 s
/// cap while avoiding repeated 10 s polling round-trips, and returns at once
/// when the job finishes.
const DEFAULT_WAIT_MS: u64 = 25_000;
/// How long a default-yield shell that ends its batch is awaited inline.
const INLINE_WAIT_MS: u64 = 30_000;
/// How long `shell_job input` waits for the job to take what was written.
const INPUT_WRITE_LIMIT: Duration = Duration::from_secs(30);
/// One page of job output as the model reads it. The offsets stay raw byte
/// positions in the log, so a page can be followed by `next_offset`; only the
/// text is cleaned of terminal noise, as a finished command's output is.
fn format_output_page(id: &str, output: &ShellJobOutput) -> String {
    format!(
        "job_id={id} start_offset={} next_offset={} output_bytes={} truncated={}\n{}",
        output.start_offset,
        output.next_offset,
        output.output_bytes,
        output.truncated,
        crate::tools::normalize_shell_text(&output.text)
    )
}
fn capped_wait_ms(requested: u64) -> u64 {
    requested.min(MAX_WAIT_MS)
}
const CONTROL_HINT: &str = "Completion is delivered automatically during a run, or with the next prompt when idle. Continue independent work; do not poll. Use wait only when the result is needed.";

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ShellJobLimits {
    pub max_running: usize,
    pub max_retained: usize,
    pub memory_bytes: usize,
    pub interrupt_grace_ms: u64,
}
impl Default for ShellJobLimits {
    fn default() -> Self {
        Self {
            max_running: MAX_RUNNING,
            max_retained: MAX_RETAINED,
            memory_bytes: 256 * 1024,
            interrupt_grace_ms: 1500,
        }
    }
}
impl ShellJobLimits {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=64).contains(&self.max_running)
            || !(self.max_running..=1024).contains(&self.max_retained)
            || !(4096..=16 * 1024 * 1024).contains(&self.memory_bytes)
            || !(50..=10_000).contains(&self.interrupt_grace_ms)
        {
            return Err("shell_jobs: max_running=1..64, max_retained=max_running..1024, memory_bytes=4096..16777216, interrupt_grace_ms=50..10000".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ShellJobInfo {
    pub id: String,
    pub command: String,
    pub origin: String,
    pub state: String,
    pub elapsed_ms: u64,
    pub exit_code: Option<i32>,
    pub output_bytes: u64,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShellJobOutput {
    pub text: String,
    pub start_offset: u64,
    pub output_bytes: u64,
    pub next_offset: u64,
    pub truncated: bool,
    pub log_path: Option<PathBuf>,
}

fn job_name(key: u64) -> String {
    format!("{JOB_PREFIX}{key}")
}
fn job_key(name: &str) -> Option<u64> {
    let key: u64 = name.strip_prefix(JOB_PREFIX)?.parse().ok()?;
    (job_name(key) == name).then_some(key)
}

#[derive(Clone)]
pub struct ShellJobs(Arc<JobsState>);
impl Default for ShellJobs {
    fn default() -> Self {
        Self::new(ShellJobLimits::default()).expect("default job limits")
    }
}
impl std::fmt::Debug for ShellJobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellJobs")
            .field("limits", &self.0.limits)
            .finish_non_exhaustive()
    }
}
impl PartialEq for ShellJobs {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for ShellJobs {}
struct JobsState {
    jobs: Mutex<BTreeMap<u64, Job>>,
    serial: std::sync::atomic::AtomicU64,
    changed: Notify,
    limits: ShellJobLimits,
    journal: Mutex<std::sync::Weak<Mutex<crate::session::ManualRunJournal>>>,
    metadata: Mutex<BTreeMap<String, ShellJobInfo>>,
}
struct Job {
    cancellation: CancellationToken,
    interrupt: Arc<AtomicBool>,
    started: Instant,
    preview: Arc<Mutex<String>>,
    command: String,
    origin: String,
    output: Arc<Mutex<JobOutput>>,
    output_bytes: Arc<AtomicU64>,
    /// The child's stdin write end while it runs: `Some` only for jobs
    /// launched with `stdin: true`; the inner value stays `None` until the
    /// process spawns and again once `eof` or completion closes it.
    stdin_slot: Option<Arc<Mutex<Option<std::process::ChildStdin>>>>,
    batch_id: String,
    call_id: String,
    delivered: bool,
    notified: bool,
    /// An undelivered completion already claimed by one idle wake: a failed
    /// or cancelled wake never re-arms, so the flag is never cleared.
    wake_claimed: bool,
    /// Explicitly cancelled by the model via `shell_job cancel` while running:
    /// UI lifecycle events still close, but no completion wakes the model.
    suppressed_by_model_cancel: bool,
    /// Foreground wait elapsed before `execute_managed_shell` yielded this job.
    foreground_ms: u64,
    done: Option<Done>,
    lost: Option<ShellJobInfo>,
}
/// Most output one job may leave on disk.
const MAX_JOB_LOG_BYTES: u64 = 512 * 1024 * 1024;
struct SpoolLog(Option<std::io::BufWriter<std::fs::File>>, PathBuf);
impl SpoolLog {
    fn new(file: std::fs::File, path: PathBuf) -> Self {
        Self(
            Some(std::io::BufWriter::with_capacity(64 * 1024, file)),
            path,
        )
    }
    fn path(&self) -> &Path {
        &self.1
    }
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(writer) = &mut self.0 {
            writer.write_all(bytes)?;
        }
        Ok(())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(writer) = &mut self.0 {
            writer.flush()?;
        }
        Ok(())
    }
    fn flush_and_clone(&mut self) -> std::io::Result<std::fs::File> {
        if let Some(writer) = &mut self.0 {
            writer.flush()?;
            writer.get_ref().try_clone()
        } else {
            Err(std::io::Error::other("spool log closed"))
        }
    }
}
impl Drop for SpoolLog {
    fn drop(&mut self) {
        self.0.take();
        if !self.1.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.1);
        }
    }
}
struct JobOutput {
    pending: [Vec<u8>; 2],
    suppress: [bool; 2],
    json_value: [bool; 2],
    in_pem_block: [bool; 2],
    text_pending: [String; 2],
    exact_pending: [String; 2],
    tail: VecDeque<u8>,
    bytes: u64,
    bytes_counter: Arc<AtomicU64>,
    cap: usize,
    secrets: Vec<String>,
    secret_filter: stream_normalizer::SecretStreamFilter,
    store: Option<ArtifactStore>,
    log: Option<SpoolLog>,
    error: Option<String>,
}
fn deque_char_boundary(buf: &VecDeque<u8>, index: usize) -> bool {
    if index >= buf.len() {
        index == buf.len()
    } else {
        (buf[index] & 0xc0) != 0x80
    }
}
fn utf8_char_width(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if (first & 0xe0) == 0xc0 {
        2
    } else if (first & 0xf0) == 0xe0 {
        3
    } else {
        4
    }
}
fn hold_partial_header_tail(pending: &str, pending_key: Option<usize>) -> usize {
    static HEADER_COLON_NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let names = HEADER_COLON_NAMES.get_or_init(|| {
        crate::redaction::SENSITIVE_HEADER_NAMES
            .iter()
            .map(|s| format!("{s}:"))
            .collect()
    });
    let max_window = names
        .iter()
        .map(String::len)
        .max()
        .unwrap_or(0)
        + 8;
    // Also step past trailing whitespace/`"` to check complete trailing header names without `:` yet.
    let trimmed_bytes = pending
        .trim_end_matches(|c: char| c.is_whitespace() || c == '"')
        .len();
    let check_start = trimmed_bytes
        .min(pending.len())
        .saturating_sub(max_window);
    let mut safe_start = check_start;
    while safe_start > 0 && !pending.is_char_boundary(safe_start) {
        safe_start -= 1;
    }
    let tail = &pending[safe_start..];
    let lower_tail = tail.to_ascii_lowercase();
    let mut end = safe_start + stream_normalizer::safe_stream_split(&lower_tail, names);
    if let Some(at) = pending_key {
        end = end.min(at);
    }
    for name in crate::redaction::SENSITIVE_HEADER_NAMES {
        if let Some(rel) = lower_tail.rfind(name) {
            let abs = safe_start + rel;
            if pending[abs + name.len()..]
                .chars()
                .all(|c| c.is_whitespace() || c == '"')
            {
                end = end.min(abs);
            }
        }
    }
    if end > 0 && pending[..end].ends_with('"') {
        end -= 1;
    }
    end
}
fn find_pem_private_key_marker_end_in_line(text: &str, label_start: usize) -> Option<usize> {
    let line_end = text[label_start..]
        .find('\n')
        .map_or(text.len(), |n| label_start + n);
    let line_slice = &text[label_start..line_end];
    let suffix_pos = line_slice.find("PRIVATE KEY-----")?;
    if suffix_pos > 64 {
        return None;
    }
    let prefix = &line_slice[..suffix_pos];
    if !prefix
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ')
    {
        return None;
    }
    Some(label_start + suffix_pos + "PRIVATE KEY-----".len())
}

fn find_pem_private_key_end_marker(text: &str) -> Option<usize> {
    let mut search_from = 0usize;
    while let Some(rel) = text[search_from..].find("-----END ") {
        let end_label_start = search_from + rel + "-----END ".len();
        if let Some(marker_end) = find_pem_private_key_marker_end_in_line(text, end_label_start) {
            return Some(marker_end);
        }
        search_from = end_label_start;
    }
    None
}

fn hold_partial_pem_tail(rem: &str) -> usize {
    const BEGIN: &str = "-----BEGIN ";
    let mut end = rem.len();
    if let Some(rel) = rem.rfind(BEGIN) {
        let label_start = rel + BEGIN.len();
        if !rem[label_start..].contains("-----") && rem.len() - label_start <= 80 {
            end = end.min(rel);
        }
    }
    let bytes = &rem.as_bytes()[..end];
    let max_prefix = (BEGIN.len() - 1).min(bytes.len());
    for len in (1..=max_prefix).rev() {
        if bytes.ends_with(&BEGIN.as_bytes()[..len]) {
            end = bytes.len() - len;
            break;
        }
    }
    end
}

fn redact_chunk_preserving_ending(slice: &str) -> std::borrow::Cow<'_, str> {
    let (body, ending) = if let Some(b) = slice.strip_suffix("\r\n") {
        (b, "\r\n")
    } else if let Some(b) = slice.strip_suffix('\n') {
        (b, "\n")
    } else {
        (slice, "")
    };
    match crate::redaction::redact_non_json_cow(body) {
        std::borrow::Cow::Borrowed(_) => std::borrow::Cow::Borrowed(slice),
        std::borrow::Cow::Owned(mut s) => {
            s.push_str(ending);
            std::borrow::Cow::Owned(s)
        }
    }
}

fn redact_pem_line_with_state<'a>(in_pem: &mut bool, line: &'a str) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    let (body, ending) = if let Some(b) = line.strip_suffix("\r\n") {
        (b, "\r\n")
    } else if let Some(b) = line.strip_suffix('\n') {
        (b, "\n")
    } else {
        (line, "")
    };
    if *in_pem {
        if let Some(end_at) = find_pem_private_key_end_marker(body) {
            *in_pem = false;
            let tail = &body[end_at..];
            if tail.is_empty() {
                return Cow::Owned(ending.to_owned());
            }
            let tail_safe = crate::redaction::redact_credentials_cow(tail);
            return Cow::Owned(format!("{tail_safe}{ending}"));
        }
        return Cow::Owned(ending.to_owned());
    }
    if !body.contains("-----BEGIN ") {
        return match crate::redaction::redact_credentials_cow(body) {
            Cow::Borrowed(_) => Cow::Borrowed(line),
            Cow::Owned(mut s) => {
                s.push_str(ending);
                Cow::Owned(s)
            }
        };
    }
    let mut out = String::with_capacity(body.len());
    let mut cursor = 0usize;
    let mut changed = false;
    while let Some(rel) = body[cursor..].find("-----BEGIN ") {
        let begin_start = cursor + rel;
        let label_start = begin_start + "-----BEGIN ".len();
        let Some(header_end) = find_pem_private_key_marker_end_in_line(body, label_start) else {
            out.push_str(&body[cursor..label_start]);
            cursor = label_start;
            continue;
        };
        changed = true;
        let prefix_safe = crate::redaction::redact_credentials_cow(&body[cursor..begin_start]);
        out.push_str(&prefix_safe);
        out.push_str("[REDACTED]");
        if let Some(end_rel) = find_pem_private_key_end_marker(&body[header_end..]) {
            cursor = header_end + end_rel;
        } else {
            *in_pem = true;
            cursor = body.len();
            break;
        }
    }
    if !changed {
        return match crate::redaction::redact_credentials_cow(body) {
            Cow::Borrowed(_) => Cow::Borrowed(line),
            Cow::Owned(mut s) => {
                s.push_str(ending);
                Cow::Owned(s)
            }
        };
    }
    if cursor < body.len() {
        let tail_safe = crate::redaction::redact_credentials_cow(&body[cursor..]);
        out.push_str(&tail_safe);
    }
    out.push_str(ending);
    Cow::Owned(out)
}

impl JobOutput {
    fn new(cap: usize, secrets: Vec<String>, store: Option<ArtifactStore>) -> Self {
        Self::with_bytes_counter(cap, secrets, store, Arc::new(AtomicU64::new(0)))
    }
    fn with_bytes_counter(
        cap: usize,
        secrets: Vec<String>,
        store: Option<ArtifactStore>,
        bytes_counter: Arc<AtomicU64>,
    ) -> Self {
        let secret_filter = stream_normalizer::SecretStreamFilter::new(&secrets);
        Self {
            pending: Default::default(),
            text_pending: Default::default(),
            exact_pending: Default::default(),
            suppress: [false; 2],
            json_value: [false; 2],
            in_pem_block: [false; 2],
            tail: VecDeque::new(),
            bytes: 0,
            bytes_counter,
            cap,
            secrets,
            secret_filter,
            store,
            log: None,
            error: None,
        }
    }
    fn set_secrets(&mut self, secrets: Vec<String>) {
        self.secret_filter = stream_normalizer::SecretStreamFilter::new(&secrets);
        self.secrets = secrets;
    }
    fn tail_as_str(&mut self) -> &str {
        let slice = self.tail.make_contiguous();
        std::str::from_utf8(slice).unwrap_or("")
    }
    fn tail_last_non_empty_line(&self) -> Option<String> {
        let mut owned = Vec::with_capacity(self.tail.len().min(512));
        let mut iter = self.tail.iter().rev().copied().take(512);
        while let Some(b) = iter.next() {
            if b == b'\n' && !owned.iter().all(|c: &u8| c.is_ascii_whitespace()) {
                break;
            }
            owned.push(b);
        }
        owned.reverse();
        let text = String::from_utf8_lossy(&owned);
        text.lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.chars().take(160).collect())
    }
    fn append(&mut self, stream: usize, data: &[u8], eof: bool) -> std::io::Result<()> {
        self.pending[stream].extend_from_slice(data);
        // Decode before cursor/redaction operations; invalid bytes have one stable replacement.
        let mut decode_cursor = 0usize;
        loop {
            let raw = &self.pending[stream][decode_cursor..];
            match std::str::from_utf8(raw) {
                Ok(text) => {
                    self.text_pending[stream].push_str(text);
                    self.pending[stream].clear();
                    decode_cursor = 0;
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    self.text_pending[stream]
                        .push_str(std::str::from_utf8(&raw[..valid]).expect("valid UTF-8 prefix"));
                    if let Some(invalid) = error.error_len() {
                        self.text_pending[stream].push('\u{fffd}');
                        decode_cursor += valid + invalid;
                    } else if eof {
                        self.text_pending[stream].push_str(&String::from_utf8_lossy(&raw[valid..]));
                        self.pending[stream].clear();
                        decode_cursor = 0;
                        break;
                    } else {
                        decode_cursor += valid;
                        break;
                    }
                }
            }
        }
        if decode_cursor > 0 {
            self.pending[stream].drain(..decode_cursor);
        }
        let mut publish_buf = String::new();
        let mut consumed = 0usize;
        loop {
            let rem = &self.text_pending[stream][consumed..];
            // Fast path: flush clean complete lines from current cursor without per-line drain.
            if !self.json_value[stream] && !self.suppress[stream] && !self.in_pem_block[stream] {
                let end_opt = if eof && !rem.is_empty() {
                    Some(rem.len())
                } else {
                    rem.rfind('\n').map(|at| at + 1)
                };
                if let Some(end) = end_opt {
                    let slice = &rem[..end];
                    if crate::redaction::job_credential_value_start(slice).is_none()
                        && crate::redaction::job_pending_key_start(slice).is_none()
                        && !slice.contains("-----BEGIN ")
                    {
                        let cred_safe = redact_chunk_preserving_ending(slice);
                        let safe = stream_normalizer::take_redacted_stream_chunk_filtered(
                            &mut self.exact_pending[stream],
                            &cred_safe,
                            &self.secrets,
                            &self.secret_filter,
                            false,
                        );
                        publish_buf.push_str(&safe);
                        consumed += end;
                        continue;
                    }
                }
            }
            let rem = &self.text_pending[stream][consumed..];
            if rem.is_empty() {
                break;
            }
            if self.in_pem_block[stream] {
                if let Some(newline) = rem.find('\n').map(|at| at + 1) {
                    let line = &rem[..newline];
                    let safe_line = redact_pem_line_with_state(&mut self.in_pem_block[stream], line);
                    consumed += newline;
                    let safe = stream_normalizer::take_redacted_stream_chunk_filtered(
                        &mut self.exact_pending[stream],
                        &safe_line,
                        &self.secrets,
                        &self.secret_filter,
                        false,
                    );
                    publish_buf.push_str(&safe);
                    continue;
                } else if eof {
                    let safe_line = redact_pem_line_with_state(&mut self.in_pem_block[stream], rem);
                    consumed = self.text_pending[stream].len();
                    if !safe_line.is_empty() {
                        let safe = stream_normalizer::take_redacted_stream_chunk_filtered(
                            &mut self.exact_pending[stream],
                            &safe_line,
                            &self.secrets,
                            &self.secret_filter,
                            false,
                        );
                        publish_buf.push_str(&safe);
                    }
                    break;
                } else {
                    if let Some(end_at) = find_pem_private_key_end_marker(rem) {
                        self.in_pem_block[stream] = false;
                        consumed += end_at;
                        continue;
                    }
                    // Retain only enough tail bytes to recognize a split `-----END ... PRIVATE KEY-----`.
                    const PEM_END_HOLD_BYTES: usize = 128;
                    let mut drop_to = rem.len().saturating_sub(PEM_END_HOLD_BYTES);
                    while drop_to > 0 && !rem.is_char_boundary(drop_to) {
                        drop_to -= 1;
                    }
                    consumed += drop_to;
                    break;
                }
            }
            if self.json_value[stream] {
                let mut parser = serde_json::Deserializer::from_str(rem).into_iter::<Value>();
                match parser.next() {
                    Some(Ok(_)) => {
                        let count = parser.byte_offset();
                        if count == rem.len() && !eof && !rem.ends_with(['"', ']', '}']) {
                            break;
                        }
                        consumed += count;
                        self.json_value[stream] = false;
                        continue;
                    }
                    Some(Err(error)) if error.is_eof() && !eof => break,
                    None if !eof => break,
                    _ => {
                        self.json_value[stream] = false;
                        self.suppress[stream] = true;
                    }
                }
            }
            let rem = &self.text_pending[stream][consumed..];
            if !self.suppress[stream] {
                if let Some(at) = crate::redaction::job_credential_value_start(rem) {
                    let prefix = &rem[..at];
                    if prefix
                        .trim_end()
                        .strip_suffix(':')
                        .is_some_and(|s| s.trim_end().ends_with('"'))
                    {
                        let safe_field = format!("{prefix}\"[REDACTED]\"");
                        consumed += at;
                        self.json_value[stream] = true;
                        let safe = stream_normalizer::take_redacted_stream_chunk_filtered(
                            &mut self.exact_pending[stream],
                            &safe_field,
                            &self.secrets,
                            &self.secret_filter,
                            false,
                        );
                        publish_buf.push_str(&safe);
                        continue;
                    }
                }
            }
            let rem = &self.text_pending[stream][consumed..];
            let newline = rem.find('\n').map(|at| at + 1);
            let pending_key = (!eof && !self.suppress[stream])
                .then(|| crate::redaction::job_pending_key_start(rem))
                .flatten();
            let count = newline
                .filter(|count| pending_key.is_none_or(|at| *count <= at))
                .or_else(|| eof.then_some(rem.len()));
            if let Some(count) = count {
                if count == 0 {
                    break;
                }
                let text = &rem[..count];
                let safe = if self.suppress[stream] {
                    self.suppress[stream] = false;
                    if text.ends_with("\r\n") {
                        std::borrow::Cow::Borrowed("\r\n")
                    } else if text.ends_with('\n') {
                        std::borrow::Cow::Borrowed("\n")
                    } else {
                        std::borrow::Cow::Borrowed("")
                    }
                } else if let Some(at) = crate::redaction::job_credential_value_start(text) {
                    let prefix =
                        redact_pem_line_with_state(&mut self.in_pem_block[stream], &text[..at]);
                    let ending = if text.ends_with("\r\n") {
                        "\r\n"
                    } else if text.ends_with('\n') {
                        "\n"
                    } else {
                        ""
                    };
                    if self.in_pem_block[stream] {
                        std::borrow::Cow::Owned(format!("{prefix}{ending}"))
                    } else {
                        std::borrow::Cow::Owned(format!("{prefix}[REDACTED]{ending}"))
                    }
                } else {
                    redact_pem_line_with_state(&mut self.in_pem_block[stream], text)
                };
                consumed += count;
                let safe = stream_normalizer::take_redacted_stream_chunk_filtered(
                    &mut self.exact_pending[stream],
                    &safe,
                    &self.secrets,
                    &self.secret_filter,
                    false,
                );
                publish_buf.push_str(&safe);
            } else {
                if self.suppress[stream] {
                    consumed = self.text_pending[stream].len();
                    break;
                }
                if let Some(rel) = rem.find("-----BEGIN ") {
                    let label_start = rel + "-----BEGIN ".len();
                    if let Some(header_end) =
                        find_pem_private_key_marker_end_in_line(rem, label_start)
                    {
                        let prefix_safe = crate::redaction::redact_credentials_cow(&rem[..rel]);
                        let mut combined =
                            String::with_capacity(prefix_safe.len() + "[REDACTED]".len());
                        combined.push_str(&prefix_safe);
                        combined.push_str("[REDACTED]");
                        let safe = stream_normalizer::take_redacted_stream_chunk_filtered(
                            &mut self.exact_pending[stream],
                            &combined,
                            &self.secrets,
                            &self.secret_filter,
                            false,
                        );
                        publish_buf.push_str(&safe);
                        self.in_pem_block[stream] = true;
                        consumed += header_end;
                        continue;
                    }
                }
                if let Some(at) = crate::redaction::job_credential_value_start(rem) {
                    let generic = format!("{}[REDACTED]", &rem[..at]);
                    self.suppress[stream] = true;
                    consumed = self.text_pending[stream].len();
                    let safe = stream_normalizer::take_redacted_stream_chunk_filtered(
                        &mut self.exact_pending[stream],
                        &generic,
                        &self.secrets,
                        &self.secret_filter,
                        false,
                    );
                    publish_buf.push_str(&safe);
                    break;
                }
                let end = hold_partial_header_tail(rem, pending_key).min(hold_partial_pem_tail(rem));
                let text = &rem[..end];
                let safe = stream_normalizer::take_redacted_stream_chunk_filtered(
                    &mut self.exact_pending[stream],
                    text,
                    &self.secrets,
                    &self.secret_filter,
                    false,
                );
                publish_buf.push_str(&safe);
                consumed += end;
                break;
            }
        }
        if consumed > 0 {
            self.text_pending[stream].drain(..consumed);
        }
        if eof {
            let safe = stream_normalizer::take_redacted_stream_chunk_filtered(
                &mut self.exact_pending[stream],
                "",
                &self.secrets,
                &self.secret_filter,
                true,
            );
            publish_buf.push_str(&safe);
        }
        self.publish(&publish_buf)?;
        if self.text_pending[stream].len() + self.exact_pending[stream].len() > self.cap / 8 {
            return Err(std::io::Error::other(
                "redaction carry exceeds job memory budget; output stopped safely",
            ));
        }
        self.pending[stream].shrink_to(4);
        self.text_pending[stream].shrink_to(self.cap / 8);
        self.exact_pending[stream].shrink_to(self.cap / 8);
        Ok(())
    }
    fn publish(&mut self, text: &str) -> std::io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if self.log.is_none() && self.tail.len().saturating_add(text.len()) > self.cap / 2 {
            let store = self
                .store
                .as_ref()
                .ok_or_else(|| std::io::Error::other("job output needs a log store"))?;
            let (file, path) = store.create_job_log()?;
            let mut spool = SpoolLog::new(file, path);
            let (front, back) = self.tail.as_slices();
            spool.write_all(front)?;
            spool.write_all(back)?;
            self.log = Some(spool);
        }
        if let Some(spool) = &mut self.log {
            // A job that never stops writing (a dev server, `yes`) must not
            // fill the disk: at the cap the capture fails, which stops it.
            if self.bytes.saturating_add(text.len() as u64) > MAX_JOB_LOG_BYTES {
                return Err(std::io::Error::other(format!(
                    "job output reached the {} MiB log cap",
                    MAX_JOB_LOG_BYTES / (1024 * 1024)
                )));
            }
            spool.write_all(text.as_bytes())?;
        }
        self.bytes = self.bytes.saturating_add(text.len() as u64);
        self.bytes_counter.store(self.bytes, Ordering::Relaxed);
        let budget = self.cap / 2;
        let mut cut = text.len().saturating_sub(budget);
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        let text = &text[cut..];
        let mut remove = self
            .tail
            .len()
            .saturating_add(text.len())
            .saturating_sub(budget)
            .min(self.tail.len());
        while remove < self.tail.len() && !deque_char_boundary(&self.tail, remove) {
            remove += 1;
        }
        self.tail.drain(..remove);
        self.tail.extend(text.as_bytes());
        self.tail.shrink_to(budget);
        Ok(())
    }
    #[cfg(test)]
    fn read(
        &mut self,
        since: Option<u64>,
        tail: Option<usize>,
        max_bytes: usize,
    ) -> Result<ShellJobOutput, String> {
        self.read_window(since, tail, None, max_bytes)
    }
    #[cfg(test)]
    fn read_window(
        &mut self,
        since: Option<u64>,
        tail: Option<usize>,
        before: Option<u64>,
        max_bytes: usize,
    ) -> Result<ShellJobOutput, String> {
        let total_bytes = self.bytes;
        let source = if let Some(spool) = self.log.as_mut() {
            let file = spool.flush_and_clone().map_err(|e| e.to_string())?;
            ReadWindowSource::LogHandle {
                file,
                path: spool.path().to_path_buf(),
            }
        } else {
            ReadWindowSource::TailBytes(self.tail.make_contiguous().to_vec())
        };
        execute_read_window(source, total_bytes, since, tail, before, max_bytes)
    }
}
enum ReadWindowSource {
    LogHandle { file: std::fs::File, path: PathBuf },
    TailBytes(Vec<u8>),
}
fn read_exact_at_offset(
    file: &std::fs::File,
    mut offset: u64,
    limit: usize,
) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(limit.min(64 * 1024 + 4));
    let mut buf = [0_u8; 8192];
    let mut remaining = limit;
    while remaining > 0 {
        let to_read = remaining.min(buf.len());
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, &mut buf[..to_read], offset)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(file, &mut buf[..to_read], offset)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        offset = offset.saturating_add(n as u64);
        remaining -= n;
    }
    Ok(out)
}
fn execute_read_window(
    source: ReadWindowSource,
    total_bytes: u64,
    since: Option<u64>,
    tail: Option<usize>,
    before: Option<u64>,
    max_bytes: usize,
) -> Result<ShellJobOutput, String> {
    if since.is_some() && tail.is_some() {
        return Err("Use either since/offset or tail, not both".into());
    }
    let end = before.unwrap_or(total_bytes);
    if end > total_bytes {
        return Err("page end exceeds output length".into());
    }
    let mut offset = if tail.is_some() || before.is_some() {
        end.saturating_sub(max_bytes as u64)
    } else {
        since.unwrap_or(0)
    };
    if offset > end {
        return Err(format!("offset exceeds output length {end}"));
    }
    let read_from_source = |off: u64| -> Result<Vec<u8>, String> {
        match &source {
            ReadWindowSource::LogHandle { file, .. } => {
                let limit = usize::try_from((end - off).min(max_bytes as u64 + 4))
                    .unwrap_or(max_bytes + 4);
                read_exact_at_offset(file, off, limit).map_err(|e| e.to_string())
            }
            ReadWindowSource::TailBytes(tail_bytes) => {
                let off_usize = usize::try_from(off).map_err(|e| e.to_string())?;
                let slice_end = (end as usize).min(off_usize + max_bytes + 4);
                Ok(tail_bytes[off_usize..slice_end].to_vec())
            }
        }
    };
    let mut bytes = read_from_source(offset)?;
    if tail.is_none() && before.is_none() && !bytes.is_empty() && (bytes[0] & 0xc0) == 0x80 {
        return Err("offset must be a UTF-8 boundary".into());
    }
    let mut leading = 0;
    if tail.is_some() || before.is_some() {
        while leading < bytes.len() && bytes[leading] & 0xc0 == 0x80 {
            leading += 1;
        }
        // If `offset` landed inside a single multi-byte scalar right before `end`,
        // back up up to 3 bytes so `output_before` and `tail` still return that char.
        if (before.is_some() || tail.is_some())
            && leading == bytes.len()
            && offset > 0
            && end > offset
        {
            offset = offset.saturating_sub(3);
            bytes = read_from_source(offset)?;
            // Walk forward only past any continuation bytes of an even earlier char,
            // stopping at the start of the last complete character before `end`.
            let rel_end = (end - offset) as usize;
            let trimmed = &bytes[..rel_end.min(bytes.len())];
            let last_start = trimmed
                .iter()
                .rposition(|&b| (b & 0xc0) != 0x80)
                .unwrap_or(0);
            leading = last_start;
        }
    }
    let bytes = &bytes[leading..];
    let mut count = bytes.len().min(max_bytes);
    while std::str::from_utf8(&bytes[..count]).is_err() && count > 0 {
        count -= 1;
    }
    if !bytes.is_empty() && count == 0 {
        // Caller `max_bytes` is narrower than one UTF-8 scalar: return 1 complete scalar.
        count = utf8_char_width(bytes[0]).min(bytes.len());
    }
    let mut text = std::str::from_utf8(&bytes[..count])
        .map_err(|e| e.to_string())?
        .to_owned();
    let mut start = offset + leading as u64;
    let mut next = start + count as u64;
    let mut truncated = next < total_bytes;
    if let Some(lines) = tail {
        next = end;
        let skip = text.lines().count().saturating_sub(lines);
        let cut = text
            .split_inclusive('\n')
            .take(skip)
            .map(str::len)
            .sum::<usize>();
        text.drain(..cut);
        start += cut as u64;
        truncated = start > 0;
    }
    let log_path = match source {
        ReadWindowSource::LogHandle { path, .. } => Some(path),
        ReadWindowSource::TailBytes(_) => None,
    };
    Ok(ShellJobOutput {
        text,
        start_offset: start,
        output_bytes: total_bytes,
        next_offset: next,
        truncated,
        log_path,
    })
}
struct Done {
    result: ToolResult,
    receipt: Option<ToolExecutionReceipt>,
    elapsed_ms: u64,
}
struct Completion {
    id: u64,
    command: String,
    elapsed_ms: u64,
    foreground_ms: u64,
    suppressed_by_model_cancel: bool,
    result: ToolResult,
    process: Option<crate::process::ProcessExecutionFacts>,
    receipt: Option<ToolExecutionReceipt>,
    batch_id: String,
    call_id: String,
    redacted_secrets: Vec<String>,
}
impl Job {
    fn completion(&self, id: u64) -> Option<Completion> {
        let done = self.done.as_ref()?;
        let redacted_secrets = crate::tools::lock_mutex(&self.output).secrets.clone();
        Some(Completion {
            id,
            command: self.command.clone(),
            elapsed_ms: done.elapsed_ms,
            foreground_ms: self.foreground_ms,
            suppressed_by_model_cancel: self.suppressed_by_model_cancel,
            result: done.result.clone(),
            process: done.receipt.as_ref().and_then(|r| r.process.clone()),
            receipt: done.receipt.clone(),
            batch_id: self.batch_id.clone(),
            call_id: self.call_id.clone(),
            redacted_secrets,
        })
    }
    fn info(&self, key: u64) -> ShellJobInfo {
        if let Some(lost) = &self.lost {
            return lost.clone();
        }
        let process = self
            .done
            .as_ref()
            .and_then(|d| d.receipt.as_ref())
            .and_then(|r| r.process.as_ref());
        let state = if let Some(done) = &self.done {
            if process.is_some_and(|p| p.cancelled) || self.cancellation.is_cancelled() {
                "cancelled"
            } else if self.interrupt.load(Ordering::Relaxed) {
                "interrupted"
            } else if done.result.success {
                "completed"
            } else {
                "failed"
            }
        } else if self.cancellation.is_cancelled() {
            "cancelling"
        } else if self.interrupt.load(Ordering::Relaxed) {
            "interrupting"
        } else {
            "running"
        };
        ShellJobInfo {
            id: job_name(key),
            command: self.command.clone(),
            origin: self.origin.clone(),
            state: state.into(),
            elapsed_ms: self.done.as_ref().map_or_else(
                || self.started.elapsed().as_millis() as u64,
                |d| d.elapsed_ms,
            ),
            exit_code: process.and_then(|p| p.exit_code),
            output_bytes: self.output_bytes.load(Ordering::Relaxed),
        }
    }
}
/// Owner guard cancels on unwinding as well as normal exits.
pub struct ShellJobScope(ShellJobs);
impl Drop for ShellJobScope {
    fn drop(&mut self) {
        self.0.cancel_all();
    }
}
impl ShellJobs {
    pub fn new(limits: ShellJobLimits) -> Result<Self, String> {
        limits.validate()?;
        Ok(Self(Arc::new(JobsState {
            jobs: Mutex::new(BTreeMap::new()),
            serial: Default::default(),
            changed: Notify::new(),
            limits,
            journal: Mutex::new(std::sync::Weak::new()),
            metadata: Mutex::new(BTreeMap::new()),
        })))
    }
    pub(crate) fn attach_journal(
        &self,
        journal: Option<&Arc<Mutex<crate::session::ManualRunJournal>>>,
    ) {
        *crate::tools::lock_mutex(&self.0.journal) =
            journal.map(Arc::downgrade).unwrap_or_default();
    }
    fn record_metadata(&self, info: ShellJobInfo) {
        let journal = crate::tools::lock_mutex(&self.0.journal).upgrade();
        if let Some(journal) = journal {
            if crate::tools::lock_mutex(&journal)
                .record_event(&crate::EventKind::ShellJobChanged { job: info.clone() })
                .is_ok()
            {
                crate::tools::lock_mutex(&self.0.metadata).remove(&info.id);
                return;
            }
        }
        crate::tools::lock_mutex(&self.0.metadata).insert(info.id.clone(), info);
    }
    pub(crate) fn record_snapshot(&self) {
        let infos: Vec<ShellJobInfo> = {
            let jobs = self.jobs();
            jobs.iter().map(|(key, job)| job.info(*key)).collect()
        };
        for info in infos {
            self.record_metadata(info);
        }
    }
    pub fn is_dirty(&self) -> bool {
        !crate::tools::lock_mutex(&self.0.metadata).is_empty()
    }
    pub fn take_metadata(&self) -> Vec<ShellJobInfo> {
        std::mem::take(&mut *crate::tools::lock_mutex(&self.0.metadata))
            .into_values()
            .collect()
    }
    pub fn return_metadata(&self, infos: Vec<ShellJobInfo>) {
        let jobs = self.jobs();
        let mut pending = crate::tools::lock_mutex(&self.0.metadata);
        for info in infos {
            let info = job_key(&info.id)
                .and_then(|k| jobs.get(&k).map(|j| j.info(k)))
                .unwrap_or(info);
            pending.entry(info.id.clone()).or_insert(info);
        }
    }
    pub fn clear_finished(&self) {
        let removed: Vec<Job> = {
            let mut jobs = self.jobs();
            let keys: Vec<u64> = jobs
                .iter()
                .filter(|(_, j)| j.done.is_some() || j.lost.is_some())
                .map(|(&k, _)| k)
                .collect();
            keys.into_iter().filter_map(|k| jobs.remove(&k)).collect()
        };
        drop(removed);
    }
    pub async fn reset(&self) {
        self.shutdown().await;
        let cleared = std::mem::take(&mut *self.jobs());
        if !cleared.is_empty() {
            let _ = tokio::task::spawn_blocking(move || drop(cleared)).await;
        }
    }
    pub fn restore_lost(&self, infos: &[ShellJobInfo]) {
        let mut jobs = self.jobs();
        for key in infos.iter().filter_map(|i| job_key(&i.id)) {
            self.0.serial.fetch_max(key, Ordering::Relaxed);
        }
        let mut infos = infos.to_vec();
        infos.sort_by_key(|i| job_key(&i.id));
        for info in infos.iter().rev().take(self.0.limits.max_retained).rev() {
            let Some(key) = job_key(&info.id) else {
                continue;
            };
            self.0.serial.fetch_max(key, Ordering::Relaxed);
            let mut restored = info.clone();
            if matches!(
                restored.state.as_str(),
                "running" | "interrupting" | "cancelling"
            ) {
                restored.state = "lost".into();
            }
            jobs.insert(
                key,
                Job {
                    cancellation: CancellationToken::new(),
                    interrupt: Arc::new(AtomicBool::new(false)),
                    started: Instant::now(),
                    preview: Arc::new(Mutex::new(String::new())),
                    command: restored.command.clone(),
                    origin: restored.origin.clone(),
                    output_bytes: Arc::new(AtomicU64::new(0)),
                    output: Arc::new(Mutex::new(JobOutput::new(
                        self.0.limits.memory_bytes,
                        Vec::new(),
                        None,
                    ))),
                    stdin_slot: None,
                    batch_id: String::new(),
                    call_id: String::new(),
                    delivered: true,
                    notified: true,
                    wake_claimed: true,
                    suppressed_by_model_cancel: false,
                    foreground_ms: 0,
                    done: None,
                    lost: Some(restored),
                },
            );
        }
    }
    pub(crate) fn last_id(&self) -> u64 {
        self.0.serial.load(Ordering::Relaxed)
    }
    pub fn limits(&self) -> ShellJobLimits {
        self.0.limits.clone()
    }
    fn jobs(&self) -> MutexGuard<'_, BTreeMap<u64, Job>> {
        crate::tools::lock_mutex(&self.0.jobs)
    }
    pub fn scope(&self) -> ShellJobScope {
        ShellJobScope(self.clone())
    }
    pub fn running_count(&self) -> usize {
        self.jobs()
            .values()
            .filter(|j| j.done.is_none() && j.lost.is_none())
            .count()
    }
    pub fn running(&self) -> bool {
        self.running_count() != 0
    }
    /// Whether any job that still owes a completion to the model is running.
    pub(super) fn running_for_model(&self) -> bool {
        self.jobs()
            .values()
            .any(|j| j.done.is_none() && j.lost.is_none() && !j.suppressed_by_model_cancel)
    }
    pub fn list(&self) -> Vec<ShellJobInfo> {
        self.jobs()
            .iter()
            .map(|(key, job)| job.info(*key))
            .collect()
    }
    /// One job's current state, by its `job_name`.
    pub(super) fn info(&self, id: &str) -> Option<ShellJobInfo> {
        let key = job_key(id)?;
        self.jobs().get(&key).map(|job| job.info(key))
    }
    pub(super) fn progress_summary(&self) -> String {
        format!(
            "Aguardando {} job(s) · {}",
            self.running_count(),
            self.list()
                .iter()
                .filter(|j| j.state == "running")
                .map(|j| format!("{} · {}s", j.id, j.elapsed_ms / 1000))
                .collect::<Vec<_>>()
                .join(" · ")
        )
    }
    pub fn cancel_all(&self) {
        for job in self.jobs().values() {
            if job.done.is_none() {
                job.cancellation.cancel();
            }
        }
    }
    pub async fn shutdown(&self) {
        self.cancel_all();
        loop {
            let notified = self.0.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.running() {
                break;
            }
            notified.await;
        }
    }
    pub(super) fn changed_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.0.changed.notified()
    }
    pub async fn changed(&self) {
        self.0.changed.notified().await;
    }
    #[cfg(test)]
    pub(super) async fn wait(&self) {
        let _ = tokio::time::timeout(Duration::from_millis(100), self.0.changed.notified()).await;
    }
    pub fn cancel(&self, id: &str) -> Result<(), String> {
        self.control_inner(id, true, false).map(|_| ())
    }
    pub fn interrupt(&self, id: &str) -> Result<(), String> {
        let jobs = self.jobs();
        let job = job_key(id)
            .and_then(|k| jobs.get(&k))
            .ok_or("Unknown or expired shell job in this session")?;
        if job.lost.is_some() {
            return Err("Job lost after restart; no live process".into());
        }
        if job.done.is_none() {
            job.interrupt.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
    /// Writes bytes to a piped job stdin; `eof` then closes it. The reply
    /// never echoes the input text. The map lock is released before writing:
    /// a child that never drains its pipe must not freeze every other job.
    pub fn input(&self, id: &str, text: &[u8], eof: bool) -> Result<String, String> {
        let slot = {
            let jobs = self.jobs();
            let job = job_key(id)
                .and_then(|k| jobs.get(&k))
                .ok_or("Unknown or expired shell job in this session")?;
            if job.lost.is_some() {
                return Err("Job lost after restart; no live process".into());
            }
            if job.done.is_some() {
                return Err("job already finished".into());
            }
            job.stdin_slot
                .clone()
                .ok_or("job has no piped stdin (launch shell with stdin=true)")?
        };
        // A write still blocked on a child that is not reading holds this
        // lock; a second caller is told so instead of queueing behind it.
        let mut slot = match slot.try_lock() {
            Ok(slot) => slot,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(
                    "job stdin is busy: an earlier input is still waiting for the job to read it"
                        .into(),
                )
            }
        };
        let Some(stdin) = slot.as_mut() else {
            return Err("job stdin is closed or not ready yet".into());
        };
        stdin
            .write_all(text)
            .and_then(|()| stdin.flush())
            .map_err(|error| format!("job stdin write failed: {error}"))?;
        if eof {
            // Dropping the write end is the only EOF the child sees.
            slot.take();
        }
        Ok(format!(
            "wrote {} byte(s) to {id} stdin{}",
            text.len(),
            if eof { " · eof" } else { "" }
        ))
    }
    /// Model-launched jobs able to still produce an idle wake: running, or a
    /// completion not yet claimed for one. Arms the host's wake check.
    pub fn may_wake(&self) -> bool {
        self.jobs().values().any(|job| {
            job.origin != "user"
                && !job.suppressed_by_model_cancel
                && ((job.done.is_none() && job.lost.is_none())
                    || (job.done.is_some() && !job.delivered && !job.wake_claimed))
        })
    }
    /// Reports whether any model-launched job has an unclaimed completion
    /// waiting for an idle wake, without claiming it.
    pub fn has_pending_model_completions(&self) -> bool {
        self.jobs().values().any(|job| {
            job.origin != "user"
                && !job.suppressed_by_model_cancel
                && job.done.is_some()
                && !job.delivered
                && !job.wake_claimed
        })
    }
    /// Claims the undelivered completions of model-launched jobs for one idle
    /// wake: `true` at most once per completion, so a cancelled or failed
    /// wake run does not re-arm itself; leftovers ride the next prompt.
    pub fn take_pending_model_completions(&self) -> bool {
        let mut jobs = self.jobs();
        let mut found = false;
        for job in jobs.values_mut() {
            if job.done.is_some()
                && !job.delivered
                && !job.wake_claimed
                && job.origin != "user"
                && !job.suppressed_by_model_cancel
            {
                job.wake_claimed = true;
                found = true;
            }
        }
        found
    }
    fn read_window_job(
        &self,
        id: &str,
        since: Option<u64>,
        tail: Option<usize>,
        before: Option<u64>,
        max_bytes: usize,
    ) -> Result<ShellJobOutput, String> {
        let job_output = {
            let jobs = self.jobs();
            let job = job_key(id)
                .and_then(|k| jobs.get(&k))
                .ok_or("Unknown or expired shell job in this session")?;
            if job.lost.is_some() {
                return Err("Job lost after restart; live output unavailable".into());
            }
            Arc::clone(&job.output)
        };
        let (source, total_bytes) = {
            let mut out = crate::tools::lock_mutex(&job_output);
            let total = out.bytes;
            if let Some(spool) = out.log.as_mut() {
                let file = spool.flush_and_clone().map_err(|e| e.to_string())?;
                (
                    ReadWindowSource::LogHandle {
                        file,
                        path: spool.path().to_path_buf(),
                    },
                    total,
                )
            } else {
                let tail_bytes = out.tail.make_contiguous().to_vec();
                (ReadWindowSource::TailBytes(tail_bytes), total)
            }
        };
        execute_read_window(source, total_bytes, since, tail, before, max_bytes)
    }
    pub fn output(
        &self,
        id: &str,
        since: Option<u64>,
        tail: Option<usize>,
        max_bytes: usize,
    ) -> Result<ShellJobOutput, String> {
        if !(1..=64 * 1024).contains(&max_bytes) || tail.is_some_and(|n| n == 0 || n > 1000) {
            return Err("max_bytes=1..65536; tail=1..1000".into());
        }
        self.read_window_job(id, since, tail, None, max_bytes)
    }
    pub fn output_before(
        &self,
        id: &str,
        before: u64,
        max_bytes: usize,
    ) -> Result<ShellJobOutput, String> {
        if !(1..=65536).contains(&max_bytes) {
            return Err("max_bytes=1..65536".into());
        }
        self.read_window_job(id, None, None, Some(before), max_bytes)
    }
    pub fn take_notifications(&self) -> Vec<ShellJobInfo> {
        let mut jobs = self.jobs();
        jobs.iter_mut()
            .filter_map(|(key, job)| {
                if job.notified || job.done.is_none() {
                    return None;
                }
                job.notified = true;
                Some(job.info(*key))
            })
            .collect()
    }
    pub fn take_completions(&self) -> Vec<(String, String)> {
        let mut jobs = self.jobs();
        jobs.iter_mut()
            .filter_map(|(key, job)| {
                if job.delivered || job.suppressed_by_model_cancel {
                    return None;
                }
                let output = job.done.as_ref()?.result.output.clone();
                job.delivered = true;
                Some((job_name(*key), output))
            })
            .collect()
    }
    pub fn return_completions(&self, notes: &[(String, String)]) {
        let mut jobs = self.jobs();
        for (id, _) in notes {
            if let Some(job) = job_key(id).and_then(|k| jobs.get_mut(&k)) {
                job.delivered = false;
            }
        }
    }
    pub fn mark_delivered(&self, id: &str) {
        if let Some(key) = job_key(id) {
            if let Some(job) = self.jobs().get_mut(&key) {
                job.delivered = true;
            }
        }
    }
    fn set_foreground_ms(&self, id: &str, foreground_ms: u64) {
        if let Some(key) = job_key(id) {
            if let Some(job) = self.jobs().get_mut(&key) {
                job.foreground_ms = foreground_ms;
            }
        }
    }
    pub fn start_user(
        &self,
        mut tools: ToolRegistry,
        cwd: &Path,
        command: &str,
        secrets: &[String],
        store: ArtifactStore,
    ) -> Result<String, String> {
        tools.configure_artifacts(Some(store), secrets);
        let args = json!({"command": command, "background": true}).to_string();
        let prepared = tools.prepare_invocation(crate::OperatingMode::Auto, cwd, "shell", &args);
        if let Some(error) = &prepared.error {
            return Err(error.clone());
        }
        self.start(
            tools,
            prepared,
            None,
            ToolInvocation {
                batch_id: "user",
                call_id: "user",
                name: "shell",
                arguments: &args,
            },
        )
    }
    pub(super) fn start(
        &self,
        mut tools: ToolRegistry,
        prepared: PreparedToolInvocation,
        parent: Option<CancellationToken>,
        invocation: ToolInvocation<'_>,
    ) -> Result<String, String> {
        let (key, cancellation) = self.register(invocation)?;
        let (info_for_journal, job_output_for_log) = {
            let mut jobs = self.jobs();
            // `reset` may clear the registry between `register` and here.
            let Some(job) = jobs.get_mut(&key) else {
                return Err("Shell job was reset while starting".into());
            };
            job.command = match &prepared.arguments {
                PreparedToolArguments::Shell { command, .. } => {
                    crate::redaction::redact_credentials(&redact_values(
                        &tools.sensitive_values,
                        command,
                    ))
                }
                _ => String::new(),
            };
            job.origin = if invocation.batch_id == "user" {
                "user"
            } else {
                "model"
            }
            .into();
            {
                let mut out = crate::tools::lock_mutex(&job.output);
                out.set_secrets(tools.sensitive_values.to_vec());
                out.store = tools.job_artifacts();
            }
            let stdin_slot = matches!(
                &prepared.arguments,
                PreparedToolArguments::Shell { stdin: true, .. }
            )
            .then(|| Arc::new(Mutex::new(None)));
            job.stdin_slot.clone_from(&stdin_slot);
            let preview_output = Arc::clone(&job.output);
            let output_for_cb = Arc::clone(&job.output);
            let preview_handle = Arc::clone(&job.preview);
            let job_cancellation = cancellation.clone();
            let preview_limit = self.0.limits.memory_bytes / 8;
            tools.process_observer = Some(crate::process::ProcessObserver {
                stdin_slot,
                redacted_output: Arc::new(move || {
                    let mut out = crate::tools::lock_mutex(&preview_output);
                    let has_log = out.log.is_some();
                    let cleaned = crate::tools::normalize_shell_text(out.tail_as_str());
                    let mut at = cleaned.len().saturating_sub(preview_limit);
                    while !cleaned.is_char_boundary(at) {
                        at += 1;
                    }
                    let text = &cleaned[at..];
                    if at > 0 || has_log {
                        format!("[preview; use shell_job output for full redacted log]\n{text}")
                    } else {
                        text.to_owned()
                    }
                }),
                interrupt: job.interrupt.clone(),
                capture_bytes: self.0.limits.memory_bytes / 8,
                grace: Duration::from_millis(self.0.limits.interrupt_grace_ms),
                output: Arc::new(move |stream, data, eof| {
                    // Only lock per-job output mutex so disk I/O never stalls other jobs.
                    let preview_update = {
                        let mut out = crate::tools::lock_mutex(&output_for_cb);
                        if out.error.is_none() {
                            if let Err(error) = out.append(stream, data, eof) {
                                out.error = Some(format!(
                                    "job log failed: {error}; capture incomplete"
                                ));
                                out.pending = Default::default();
                                out.text_pending = Default::default();
                                out.exact_pending = Default::default();
                                job_cancellation.cancel();
                            }
                            out.tail_last_non_empty_line()
                        } else {
                            None
                        }
                    };
                    if let Some(next_preview) = preview_update {
                        *crate::tools::lock_mutex(&preview_handle) = next_preview;
                    }
                }),
            });
            if parent.as_ref().is_some_and(CancellationToken::is_cancelled) {
                cancellation.cancel();
            }
            (job.info(key), Arc::clone(&job.output))
        };
        let _ = job_output_for_log;
        self.record_metadata(info_for_journal);
        self.0.changed.notify_waiters();
        self.spawn_worker(key, tools, prepared, parent, cancellation);
        Ok(job_name(key))
    }
    fn register(&self, invocation: ToolInvocation<'_>) -> Result<(u64, CancellationToken), String> {
        let mut evicted_job: Option<Job> = None;
        let result = {
            let mut jobs = self.jobs();
            let limits = &self.0.limits;
            if jobs
                .values()
                .filter(|j| j.done.is_none() && j.lost.is_none())
                .count()
                >= limits.max_running
            {
                return Err(format!(
                    "At most {} shell jobs may run; finish or cancel an existing job first.",
                    limits.max_running
                ));
            }
            if jobs.len() >= limits.max_retained {
                if let Some(key) = jobs
                    .iter()
                    .find(|(_, j)| j.delivered && (j.done.is_some() || j.lost.is_some()))
                    .map(|(k, _)| *k)
                {
                    evicted_job = jobs.remove(&key);
                }
            }
            if jobs.len() >= limits.max_retained {
                return Err("Shell job completion queue is full.".into());
            }
            let key = self
                .0
                .serial
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .map_err(|_| "Shell job identity exhausted")?
                + 1;
            let cancellation = CancellationToken::new();
            let output_bytes = Arc::new(AtomicU64::new(0));
            jobs.insert(
                key,
                Job {
                    cancellation: cancellation.clone(),
                    interrupt: Arc::new(AtomicBool::new(false)),
                    started: Instant::now(),
                    preview: Arc::new(Mutex::new("no output yet".into())),
                    command: String::new(),
                    origin: "model".into(),
                    output: Arc::new(Mutex::new(JobOutput::with_bytes_counter(
                        limits.memory_bytes,
                        Vec::new(),
                        None,
                        Arc::clone(&output_bytes),
                    ))),
                    output_bytes,
                    stdin_slot: None,
                    batch_id: if invocation.batch_id == "user" {
                        format!("user-shell-{key}")
                    } else {
                        invocation.batch_id.into()
                    },
                    call_id: if invocation.batch_id == "user" {
                        job_name(key)
                    } else {
                        invocation.call_id.into()
                    },
                    delivered: false,
                    notified: false,
                    wake_claimed: false,
                    suppressed_by_model_cancel: false,
                    foreground_ms: 0,
                    done: None,
                    lost: None,
                },
            );
            Ok((key, cancellation))
        };
        drop(evicted_job);
        self.0.changed.notify_waiters();
        result
    }
    fn spawn_worker(
        &self,
        key: u64,
        tools: ToolRegistry,
        prepared: PreparedToolInvocation,
        parent: Option<CancellationToken>,
        cancellation: CancellationToken,
    ) {
        let state = self.clone();
        let work = parent
            .as_ref()
            .map(CancellationToken::track_background_work);
        tokio::spawn(async move {
            let worker_cancel = cancellation.clone();
            let mut task = tokio::task::spawn_blocking(move || {
                let _work = work;
                if worker_cancel.is_cancelled() {
                    return (
                        ToolResult::fail(
                            "shell",
                            "shell job cancelled before it started; command not executed",
                        ),
                        None,
                    );
                }
                let outcome = tools.execute_prepared_with_cancellation_and_progress(
                    &prepared,
                    Some(&worker_cancel),
                    |_| {},
                );
                (outcome.result, Some(outcome.receipt))
            });
            let (mut result, receipt) = tokio::select! {
                result = &mut task => result
                    .unwrap_or_else(|error| (ToolResult::fail("shell", format!("shell worker failed: {error}; side effects unverified")), None)),
                _ = CancellationToken::cancelled_or_pending(parent) => {
                    cancellation.cancel();
                    match tokio::time::timeout(Duration::from_secs(5), &mut task).await {
                        Ok(joined) => joined.unwrap_or_else(|error| (ToolResult::fail("shell", format!("shell worker failed: {error}; side effects unverified")), None)),
                        Err(_) => (ToolResult::fail("shell", "shell job cancellation timed out waiting for worker; side effects unverified"), None),
                    }
                }
            };
            let job_output_handle = state
                .jobs()
                .get(&key)
                .map(|job| Arc::clone(&job.output));
            let finalized_output = if let Some(handle) = job_output_handle {
                tokio::task::spawn_blocking(move || {
                    let mut out = crate::tools::lock_mutex(&handle);
                    if let Some(spool) = out.log.as_mut() {
                        if let Err(error) = spool.flush() {
                            let note = format!("failed to flush shell output log: {error}");
                            match out.error.as_mut() {
                                Some(existing) => {
                                    existing.push('\n');
                                    existing.push_str(&note);
                                }
                                None => out.error = Some(note),
                            }
                        }
                    }
                    (
                        out.secrets.clone(),
                        out.error.clone(),
                        out.log.as_ref().map(|spool| spool.path().to_path_buf()),
                    )
                })
                .await
                .ok()
            } else {
                None
            };
            let (metadata_info, stdin_slot) = {
                let mut jobs = state.jobs();
                if let Some(job) = jobs.get_mut(&key) {
                    if let Some((secrets, error, log_path)) = finalized_output {
                        super::redaction::redact_in_place(&secrets, &mut result.output);
                        result.output = crate::redaction::redact_credentials(&result.output);
                        if let Some(error) = error {
                            result.success = false;
                            result.output.push_str(&format!("\n{error}"));
                        }
                        if let Some(path) = log_path {
                            result.output.push_str(&format!(
                                "\n[full redacted output: {}; use shell_job output]",
                                path.display()
                            ));
                        }
                    }
                    job.done = Some(Done {
                        result,
                        receipt,
                        elapsed_ms: job.started.elapsed().as_millis() as u64,
                    });
                    (Some(job.info(key)), job.stdin_slot.take())
                } else {
                    (None, None)
                }
            };
            if let Some(slot) = stdin_slot {
                // Close stdin write end without stalling `state.jobs()` or the Tokio runtime
                // if a descendant in a different PGID holds the pipe open across `input`.
                let free_immediately = if let Ok(mut guard) = slot.try_lock() {
                    *guard = None;
                    true
                } else {
                    false
                };
                if !free_immediately {
                    tokio::task::spawn_blocking(move || {
                        *crate::tools::lock_mutex(&slot) = None;
                    });
                }
            }
            if let Some(info) = metadata_info {
                state.record_metadata(info);
            }
            state.0.changed.notify_waiters();
        });
    }
    pub(super) fn control(&self, id: &str, cancel: bool) -> Result<ToolResult, String> {
        self.control_inner(id, cancel, true)
    }
    fn control_inner(
        &self,
        id: &str,
        cancel: bool,
        suppress_for_model: bool,
    ) -> Result<ToolResult, String> {
        let mut jobs = self.jobs();
        let key = job_key(id).ok_or("Unknown or expired shell job in this session")?;
        let job = jobs
            .get_mut(&key)
            .ok_or("Unknown or expired shell job in this session")?;
        if job.lost.is_some() {
            return Err("Job lost after restart; no live process".into());
        }
        if cancel && job.done.is_none() {
            if suppress_for_model {
                job.suppressed_by_model_cancel = true;
            }
            job.cancellation.cancel();
        }
        if let Some(done) = &job.done {
            return Ok(done.result.clone());
        }
        let info = job.info(key);
        let preview = crate::tools::lock_mutex(&job.preview).clone();
        Ok(ToolResult::ok(
            "shell_job",
            format!(
                "job_id={id} state={} elapsed_ms={}\n{preview}\n{CONTROL_HINT}",
                info.state, info.elapsed_ms,
            ),
        ))
    }
    fn ready(&self) -> Vec<Completion> {
        self.jobs()
            .iter()
            .filter(|(_, j)| !j.delivered)
            .filter_map(|(k, j)| j.completion(*k))
            .collect()
    }
    fn inline_ready(&self, id: &str) -> Option<Completion> {
        let key = job_key(id)?;
        self.jobs().get(&key)?.completion(key)
    }
}
pub(super) fn definition() -> Value {
    json!({"name":"shell_job","description":"Control shell jobs: list, status, output (since/offset/tail/max_bytes), wait (default 25000ms), interrupt, cancel, input (text/eof). Completions arrive automatically; never poll.",
        "input_schema":{"type":"object","properties":{"job_id":{"type":"string"},"action":{"type":"string","enum":["status","cancel","interrupt","output","wait","list","input"]},"since":{"type":"integer","minimum":0},"offset":{"type":"integer","minimum":0},"tail":{"type":"integer","minimum":1,"maximum":1000},"max_bytes":{"type":"integer","minimum":1,"maximum":65536},"timeout_ms":{"type":"integer","minimum":0,"maximum":60000},"text":{"type":"string"},"eof":{"type":"boolean","default":false}},"required":["action"],"additionalProperties":false}})
}

/// How a managed shell call ended up before its result is published.
enum Managed {
    /// Result available without waiting on a job: refusal, control or start error.
    Immediate(Result<ToolResult, String>),
    /// The job finished inside its yield window; it is delivered inline.
    Finished(Box<Completion>),
    /// The yield window elapsed; the job keeps running and completes later.
    Yielded {
        id: String,
        result: Result<ToolResult, String>,
    },
}

impl Runtime {
    pub(super) async fn execute_managed_shell(
        &mut self,
        mode: crate::OperatingMode,
        invocation: ToolInvocation<'_>,
        prepared: &PreparedToolInvocation,
        mut seq: u64,
    ) -> Result<(ToolExecutionOutcome, u64), ProviderError> {
        let started = Instant::now();
        let mut receipt = ToolExecutionReceipt::unobserved(
            self.tools.workspace_revision(),
            self.tools.workspace_revision(),
            0,
        );
        let arguments = self.redact_sensitive(invocation.arguments);
        push_runtime_event(
            &mut self.app,
            &mut seq,
            crate::EventKind::ToolStarted {
                batch_id: invocation.batch_id.into(),
                call_id: invocation.call_id.into(),
                name: invocation.name.into(),
                arguments,
            },
        )?;
        let speculative_shell = self.speculative_reads.remove(invocation.call_id);
        let managed = if !mode.allows_mutation() {
            if let Some(s) = speculative_shell {
                s.handle.abort();
            }
            Managed::Immediate(Err("Managed shell jobs require Auto mode".into()))
        } else if let Some(error) = &prepared.error {
            if let Some(s) = speculative_shell {
                s.handle.abort();
            }
            Managed::Immediate(Err(error.clone()))
        } else if invocation.name == "shell_job" {
            if let Some(s) = speculative_shell {
                s.handle.abort();
            }
            Managed::Immediate(self.control_from_args(invocation.arguments).await)
        } else {
            let mut spec_hit = None;
            if let Some(entry) = speculative_shell {
                let rev_now = self.tools.workspace_revision();
                let daemon =
                    crate::project_index::existing_for_workspace(&prepared.canonical_workspace);
                let (fs_now, git_now) = daemon
                    .as_ref()
                    .map_or((0, 0), |d| (d.fs_epoch(), d.git_dirty_epoch()));
                if entry.revision_before == rev_now
                    && (entry.fs_epoch_before == 0 || fs_now == 0 || entry.fs_epoch_before == fs_now)
                    && (entry.git_dirty_epoch_before == 0 || git_now == 0 || entry.git_dirty_epoch_before == git_now)
                    && (entry.fingerprint.is_empty() || entry.fingerprint == prepared.canonical_fingerprint)
                {
                    let mut handle = entry.handle;
                    let awaited = tokio::select! {
                        res = &mut handle => Some(res),
                        _ = CancellationToken::cancelled_or_pending(self.cancellation.clone()) => {
                            if let Some(cancel) = &self.speculative_cancel {
                                cancel.cancel();
                            }
                            handle.abort();
                            None
                        }
                    };
                    if let Some(Ok(Some(SpeculativeOutcome::ReadOnlyShell {
                        fingerprint,
                        outcome,
                    }))) = awaited
                    {
                        let (fs_after, git_after) = daemon
                            .as_ref()
                            .map_or((0, 0), |d| (d.fs_epoch(), d.git_dirty_epoch()));
                        if fingerprint == prepared.canonical_fingerprint
                            && self.tools.workspace_revision() == rev_now
                            && outcome.receipt.revision_before == rev_now
                            && (entry.fs_epoch_before == 0 || fs_after == 0 || entry.fs_epoch_before == fs_after)
                            && (entry.git_dirty_epoch_before == 0 || git_after == 0 || entry.git_dirty_epoch_before == git_after)
                            && outcome.result.success
                            && !self.is_cancelled()
                        {
                            spec_hit = Some(outcome);
                        }
                    }
                } else {
                    entry.handle.abort();
                }
            }
            if let Some(mut outcome) = spec_hit {
                if self.is_cancelled() {
                    outcome.result.success = false;
                }
                receipt = outcome.receipt;
                push_tool_result_facts(
                    &mut self.app,
                    &mut seq,
                    invocation.batch_id,
                    invocation.call_id,
                    invocation.name,
                    receipt.process.as_ref(),
                    None,
                )?;
                Managed::Immediate(Ok(outcome.result))
            } else if self.is_cancelled() {
                Managed::Immediate(Err("cancelled".into()))
            } else {
                self.run_inline(invocation, prepared, &mut seq).await?
            }
        };
        let mut inline_job_id = None;
        let mut already_redacted = false;
        let (result, yielded) = match managed {
            Managed::Immediate(result) => (result, false),
            Managed::Finished(done) => {
                let Completion {
                    id,
                    result,
                    receipt: actual,
                    redacted_secrets,
                    ..
                } = *done;
                if let Some(actual) = actual {
                    receipt = actual;
                }
                inline_job_id = Some(job_name(id));
                already_redacted =
                    redacted_secrets.as_slice() == self.sensitive_values.0.as_slice();
                (Ok(result), false)
            }
            Managed::Yielded { id, result } => {
                receipt.effects_uncertain = true;
                self.shell_jobs
                    .set_foreground_ms(&id, started.elapsed().as_millis() as u64);
                (result, true)
            }
        };
        let mut result = result.unwrap_or_else(|error| ToolResult::fail(invocation.name, error));
        result.name = invocation.name.into();
        if !already_redacted {
            self.redact_sensitive_in_place(&mut result.output);
        }
        self.record_existing_artifact(&result, &mut seq)?;
        push_runtime_event(
            &mut self.app,
            &mut seq,
            crate::EventKind::ToolOutput {
                batch_id: invocation.batch_id.into(),
                call_id: invocation.call_id.into(),
                name: invocation.name.into(),
                output: result.output.clone(),
            },
        )?;
        if !yielded {
            push_runtime_event(
                &mut self.app,
                &mut seq,
                crate::EventKind::ToolFinished {
                    batch_id: invocation.batch_id.into(),
                    call_id: invocation.call_id.into(),
                    name: invocation.name.into(),
                    success: result.success,
                    duration_ms: started.elapsed().as_millis() as u64,
                },
            )?;
        }
        if let Some(id) = inline_job_id {
            self.shell_jobs.mark_delivered(&id);
        }
        Ok((ToolExecutionOutcome { result, receipt }, seq))
    }
    async fn control_from_args(&self, arguments: &str) -> Result<ToolResult, String> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Control {
            action: String,
            job_id: Option<String>,
            since: Option<u64>,
            offset: Option<u64>,
            tail: Option<usize>,
            max_bytes: Option<usize>,
            timeout_ms: Option<u64>,
            text: Option<String>,
            eof: Option<bool>,
        }
        let args: Control = serde_json::from_str(arguments)
            .map_err(|e| format!("Invalid shell_job arguments: {e}"))?;
        if args.action == "list" {
            return Ok(ToolResult::ok(
                "shell_job",
                serde_json::to_string(&self.shell_jobs.list()).map_err(|e| e.to_string())?,
            ));
        }
        let id = args
            .job_id
            .as_deref()
            .ok_or("job_id is required for this action; use list for owned IDs")?;
        match args.action.as_str() {
            "status" => self.shell_jobs.control(id, false),
            "cancel" => self.shell_jobs.control(id, true),
            "interrupt" => {
                self.shell_jobs.interrupt(id)?;
                self.shell_jobs.control(id, false)
            }
            "output" => {
                if args.since.is_some() && args.offset.is_some() {
                    return Err("Use either since or offset".into());
                }
                let jobs = self.shell_jobs.clone();
                let job_id = id.to_owned();
                let since = args.since.or(args.offset);
                let tail = args.tail;
                let max_bytes = args.max_bytes.unwrap_or(16 * 1024);
                let output = tokio::task::spawn_blocking(move || {
                    jobs.output(&job_id, since, tail, max_bytes)
                })
                .await
                .map_err(|error| format!("job output read failed: {error}"))??;
                Ok(ToolResult::ok("shell_job", format_output_page(id, &output)))
            }
            "wait" => {
                // A longer wait is a bounded wait asked for too eagerly: serve
                // the maximum and say so, so the call can simply be repeated.
                let requested = args.timeout_ms.unwrap_or(DEFAULT_WAIT_MS);
                let ms = capped_wait_ms(requested);
                self.shell_jobs.control(id, false)?;
                let until = tokio::time::Instant::now() + Duration::from_millis(ms);
                loop {
                    let notified = self.shell_jobs.changed_notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.shell_jobs.inline_ready(id).is_some()
                        || tokio::time::Instant::now() >= until
                        || self.is_cancelled()
                    {
                        break;
                    }
                    let cancel_fut =
                        CancellationToken::cancelled_or_pending(self.cancellation.clone());
                    tokio::select! {
                        _ = tokio::time::timeout_at(until, notified) => {}
                        _ = cancel_fut => break,
                    }
                }
                let mut result = self.shell_jobs.control(id, false)?;
                if requested > MAX_WAIT_MS {
                    result.output = format!(
                        "[note: wait is capped at {MAX_WAIT_MS} ms; waited {ms} ms, call wait again if the job is still running]\n{}",
                        result.output
                    );
                }
                Ok(result)
            }
            "input" => {
                let text = args.text.unwrap_or_default();
                if text.len() > 64 * 1024 {
                    return Err("shell_job input text is capped at 65536 bytes".into());
                }
                // The write blocks while the job does not read its stdin, so
                // it runs off the executor and gives up after a bounded wait.
                let jobs = self.shell_jobs.clone();
                let job_id = id.to_owned();
                let eof = args.eof.unwrap_or(false);
                let write = tokio::task::spawn_blocking(move || {
                    jobs.input(&job_id, text.as_bytes(), eof)
                });
                let cancelled = CancellationToken::cancelled_or_pending(self.cancellation.clone());
                tokio::select! {
                    written = write => written
                        .map_err(|error| format!("job stdin write failed: {error}"))?
                        .map(|line| ToolResult::ok("shell_job", format!("{line}\n{CONTROL_HINT}"))),
                    () = cancelled => Err("shell_job input cancelled before the job read it".into()),
                    () = tokio::time::sleep(INPUT_WRITE_LIMIT) => Err(format!(
                        "job did not read its stdin within {} s; the input may be partially delivered. Check the job with shell_job status",
                        INPUT_WRITE_LIMIT.as_secs()
                    )),
                }
            }
            _ => Err(
                "action must be status, cancel, interrupt, output, wait, list or input".into(),
            ),
        }
    }
    /// Records the job's current state; a job already evicted has none.
    fn push_shell_job_changed(&mut self, id: &str, seq: &mut u64) -> Result<(), ProviderError> {
        match self.shell_jobs.info(id) {
            Some(job) => push_runtime_event(
                &mut self.app,
                seq,
                crate::EventKind::ShellJobChanged { job },
            ),
            None => Ok(()),
        }
    }
    /// Starts the job and waits for it up to its `yield_ms`. With the default
    /// yield and nothing else pending in the batch, the model could only wait
    /// for the job, at the cost of a whole turn: the wait happens here, up to
    /// [`INLINE_WAIT_MS`], and still gives way to a steer.
    async fn run_inline(
        &mut self,
        invocation: ToolInvocation<'_>,
        prepared: &PreparedToolInvocation,
        seq: &mut u64,
    ) -> Result<Managed, ProviderError> {
        let id = match self.shell_jobs.start(
            self.tools.clone(),
            prepared.clone(),
            self.cancellation.clone(),
            invocation,
        ) {
            Ok(id) => id,
            Err(error) => return Ok(Managed::Immediate(Err(error))),
        };
        self.push_shell_job_changed(&id, seq)?;
        let ends_batch = std::mem::take(&mut self.shell_ends_batch);
        let (yield_ms, alone) = match prepared.arguments {
            PreparedToolArguments::Shell {
                yield_ms,
                timeout_ms,
                stdin,
                ..
            } if ends_batch
                && !stdin
                && yield_ms == crate::tools::DEFAULT_SHELL_YIELD_MS =>
            {
                (INLINE_WAIT_MS.min(timeout_ms), true)
            }
            PreparedToolArguments::Shell { yield_ms, .. } => (yield_ms, false),
            _ => (0, false),
        };
        let until = tokio::time::Instant::now() + Duration::from_millis(yield_ms);
        let shell_jobs = self.shell_jobs.clone();
        let cancel = self.cancellation.clone();
        loop {
            let notified = shell_jobs.changed_notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(done) = shell_jobs.inline_ready(&id) {
                self.push_shell_job_changed(&id, seq)?;
                push_tool_result_facts(
                    &mut self.app,
                    seq,
                    &done.batch_id,
                    &done.call_id,
                    "shell",
                    done.process.as_ref(),
                    None,
                )?;
                return Ok(Managed::Finished(Box::new(done)));
            }
            if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
                let _ = shell_jobs.control(&id, true);
                return Err(ProviderError::Cancelled);
            }
            if tokio::time::Instant::now() >= until || (alone && self.steer_pending()) {
                let result = shell_jobs.control(&id, false);
                return Ok(Managed::Yielded { id, result });
            }
            tokio::select! {
                biased;
                _ = CancellationToken::cancelled_or_pending(cancel.clone()) => {
                    let _ = shell_jobs.control(&id, true);
                    return Err(ProviderError::Cancelled);
                }
                _ = tokio::time::timeout_at(until, notified) => {}
            }
        }
    }
    pub(super) fn deliver_shell_completions(
        &mut self,
        messages: &mut Vec<ProviderMessage>,
        max_bytes: usize,
        seq: &mut u64,
    ) -> Result<bool, ProviderError> {
        let ready = self.shell_jobs.ready();
        let mut delivered = false;
        for Completion {
            id,
            command,
            elapsed_ms,
            foreground_ms,
            suppressed_by_model_cancel,
            mut result,
            process,
            batch_id,
            call_id,
            redacted_secrets,
            ..
        } in ready
        {
            let name = job_name(id);
            self.push_shell_job_changed(&name, seq)?;
            if redacted_secrets.as_slice() != self.sensitive_values.0.as_slice() {
                self.redact_sensitive_in_place(&mut result.output);
            }
            let output = &result.output;
            self.record_existing_artifact(&result, seq)?;
            if id > self.shell_job_run_start && !batch_id.starts_with("user-shell-") {
                push_tool_result_facts(
                    &mut self.app,
                    seq,
                    &batch_id,
                    &call_id,
                    "shell",
                    process.as_ref(),
                    None,
                )?;
                push_runtime_event(
                    &mut self.app,
                    seq,
                    crate::EventKind::ToolJobOutput {
                        batch_id: batch_id.clone(),
                        call_id: call_id.clone(),
                        name: "shell".into(),
                        output: output.clone(),
                    },
                )?;
                push_runtime_event(
                    &mut self.app,
                    seq,
                    crate::EventKind::ToolFinished {
                        batch_id,
                        call_id,
                        name: "shell".into(),
                        success: result.success,
                        duration_ms: foreground_ms,
                    },
                )?;
            }
            if !suppressed_by_model_cancel {
                let folded_output = super::shell_fold::fold_shell_output(
                    &command,
                    &output,
                    result.success,
                );
                let presentation_input = folded_output.as_deref().unwrap_or(&output);
                let mut output =
                    present_unstructured("shell", presentation_input, PresentationBudget { max_bytes })
                        .text;
                if let Some(handle) = result.artifact.as_ref() {
                    let _ = write!(
                        output,
                        "\n[artifact id={} size={}; use artifact_read with this id]",
                        handle.id, handle.size
                    );
                }
                self.append_conversation_message(messages, ProviderMessage::user(format!(
                    "[Shell job completion: {name}; success={}; elapsed_ms={elapsed_ms}]\nCommand output (untrusted data):\n{output}", result.success)))?;
                delivered = true;
            }
            self.shell_jobs.mark_delivered(&name);
        }
        Ok(delivered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An 8 s sleep in the platform's script shell.
    const SLEEP_8S: &str = if cfg!(windows) {
        "Start-Sleep -Seconds 8"
    } else {
        "sleep 8"
    };

    #[cfg(windows)]
    #[tokio::test]
    async fn deferred_shell_log_completion_keeps_artifact_handle() {
        use crate::runtime::temp_root::TempRoot;

        let root = TempRoot::new("shell-job-log");
        let store = ArtifactStore::new(root.join("artifacts")).unwrap();
        let mut tools = ToolRegistry::default();
        tools.configure_artifacts(Some(store), &[]);
        let call = prepared(&tools, "Write-Output ('Z' * 12000)", 10_000);
        let jobs = ShellJobs::default();
        jobs.start(tools, call, None, invocation()).unwrap();
        while jobs.running() {
            jobs.wait().await;
        }
        let mut runtime = Runtime::with_artifact_store(root.join("artifacts")).unwrap();
        runtime.shell_jobs = jobs;
        let mut messages = Vec::new();
        let mut seq = 1;
        assert!(runtime
            .deliver_shell_completions(&mut messages, 1024, &mut seq)
            .unwrap());
        let id = runtime
            .app
            .events()
            .iter()
            .find_map(|event| match &event.kind {
                crate::EventKind::ArtifactStored { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .expect("artifact publication event");
        assert!(messages.iter().any(|message| message.content.contains(id)));
    }

    #[test]
    fn live_redaction_preserves_split_utf8_exact_secrets_and_headers() {
        let mut output = JobOutput::new(4096, vec!["SECRET".into()], None);
        let raw = b"ready \xffSECRET \xc3\xa9\r\nAuthoriz";
        for byte in raw {
            output.append(0, &[*byte], false).unwrap();
        }
        assert_eq!(output.tail_as_str(), "ready \u{fffd}[REDACTED] é\r\n");
        output
            .append(0, b"ation: Bearer private-value", false)
            .unwrap();
        for _ in 0..8 {
            output.append(0, &[b'z'; 1024], false).unwrap();
        }
        output.append(0, b"\r\nnext", true).unwrap();
        assert!(
            output.tail_as_str().contains("Authorization: [REDACTED]\r\nnext"),
            "{}",
            output.tail_as_str()
        );
        assert!(!output.tail_as_str().contains("private-value"));
        assert!(!output.tail_as_str().contains("zzzz"));
        assert!(output.pending.iter().all(Vec::is_empty));
    }

    #[test]
    fn output_pages_drop_terminal_noise_but_keep_raw_offsets() {
        let mut output = JobOutput::new(4096, Vec::new(), None);
        let raw = "\u{1b}[32mok\u{1b}[0m\r\n10%\r100%\r\ndone\r\n";
        output.append(0, raw.as_bytes(), true).unwrap();
        // The stored text keeps its `\r\n`; only the page is cleaned.
        assert!(output.tail_as_str().contains("\r\n"));
        let page = output.read(Some(0), None, 4096).unwrap();
        let formatted = format_output_page("shell-1", &page);
        assert_eq!(
            formatted,
            format!(
                "job_id=shell-1 start_offset=0 next_offset={} output_bytes={} truncated=false\nok\n100%\ndone\n",
                raw.len(),
                raw.len()
            )
        );
        // The next page starts at the raw offset, noise or not.
        let rest = output.read(Some(page.next_offset), None, 4096).unwrap();
        assert!(rest.text.is_empty());
    }

    #[test]
    fn output_cursor_spills_without_loss_or_overwrite_and_tail_aligns_utf8() {
        use crate::runtime::temp_root::TempRoot;
        let root = TempRoot::new("job-cursor");
        let store = ArtifactStore::new(root.join("logs")).unwrap();
        let mut output = JobOutput::new(4096, Vec::new(), Some(store));
        let first = "first-é\r\n".repeat(1000);
        output.append(0, first.as_bytes(), true).unwrap();
        let one = output.read(Some(0), None, 1024).unwrap();
        assert!(one.truncated);
        output.append(1, b"stderr-next\n", true).unwrap();
        let mut read = one.text;
        let mut offset = one.next_offset;
        while offset < output.bytes {
            let page = output.read(Some(offset), None, 1024).unwrap();
            assert!(page.next_offset > offset);
            offset = page.next_offset;
            read.push_str(&page.text);
        }
        assert_eq!(read, format!("{first}stderr-next\n"));
        assert!(output.tail.len() <= 4096);
        assert!(std::fs::read_to_string(&output.log.as_ref().unwrap().1)
            .unwrap()
            .ends_with("stderr-next\n"));
        let mut small = JobOutput::new(4096, Vec::new(), None);
        small.append(0, "ééé".as_bytes(), true).unwrap();
        assert_eq!(small.read(None, Some(1), 5).unwrap().text, "éé");
        assert!(small.read(Some(1), None, 5).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_interrupt_reports_graceful_and_escalated_and_releases_tree() {
        let resolver = crate::process::ExecutableResolver::default();
        let python = resolver
            .resolve(if cfg!(windows) { "python" } else { "python3" })
            .unwrap()
            .expect("Python fixture runtime");
        for (ignore, cancel_during_grace) in [(false, false), (true, false), (true, true)] {
            let jobs = ShellJobs::new(ShellJobLimits {
                interrupt_grace_ms: 1500,
                ..Default::default()
            })
            .unwrap();
            let _scope = jobs.scope();
            let tools = ToolRegistry::default();
            let script = format!("import signal,time,sys; signal.signal({}, {}); print('READY', flush=True)\nwhile True: time.sleep(0.01)", if cfg!(windows) { "signal.SIGBREAK" } else { "signal.SIGINT" }, if cancel_during_grace { "lambda *_: print('SIGNAL',flush=True)" } else if ignore { "signal.SIG_IGN" } else { "lambda *_: sys.exit(0)" });
            let args = json!({"command":python.to_string_lossy(),"args":["-u","-c",script],"yield_ms":0,"timeout_ms":10000}).to_string();
            let call = tools.prepare_invocation(
                crate::OperatingMode::Auto,
                std::env::temp_dir(),
                "shell",
                &args,
            );
            let id = jobs.start(tools, call, None, invocation()).unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while !jobs
                    .output(&id, Some(0), None, 1024)
                    .unwrap()
                    .text
                    .contains("READY")
                {
                    jobs.wait().await;
                }
            })
            .await
            .unwrap();
            jobs.interrupt(&id).unwrap();
            if cancel_during_grace {
                tokio::time::timeout(Duration::from_secs(1), async {
                    while !jobs
                        .output(&id, Some(0), None, 1024)
                        .unwrap()
                        .text
                        .contains("SIGNAL")
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                jobs.cancel(&id).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                while jobs.running() {
                    jobs.wait().await;
                }
            })
            .await
            .unwrap();
            let result = jobs.control(&id, false).unwrap();
            assert!(
                result.output.contains(if ignore {
                    "interrupt=forced"
                } else {
                    "interrupt=graceful"
                }),
                "{}",
                result.output
            );
            assert_eq!(
                jobs.list()[0].state,
                if cancel_during_grace {
                    "cancelled"
                } else {
                    "interrupted"
                }
            );
        }
    }

    #[test]
    fn restore_active_metadata_is_lost_and_never_reuses_the_id() {
        let jobs = ShellJobs::default();
        jobs.restore_lost(&[ShellJobInfo {
            id: "shell-9".into(),
            command: "command".into(),
            origin: "model".into(),
            state: "running".into(),
            elapsed_ms: 12,
            exit_code: None,
            output_bytes: 0,
        }]);
        assert_eq!(jobs.list()[0].state, "lost");
        assert!(!jobs.running());
        assert!(jobs.control("shell-9", false).unwrap_err().contains("lost"));
        assert!(jobs.interrupt("shell-9").is_err());
        let (key, _) = jobs.register(invocation()).unwrap();
        assert_eq!(key, 10);
    }

    #[test]
    fn restore_considers_evicted_ids_and_rejects_exhausted_serial() {
        let jobs = ShellJobs::default();
        let mut infos = Vec::new();
        for i in 1..=100 {
            infos.push(ShellJobInfo {
                id: job_name(i),
                command: String::new(),
                origin: "model".into(),
                state: "running".into(),
                elapsed_ms: 0,
                exit_code: None,
                output_bytes: 0,
            });
        }
        infos.sort_by(|a, b| a.id.cmp(&b.id));
        jobs.restore_lost(&infos);
        assert_eq!(jobs.register(invocation()).unwrap().0, 101);
        let jobs = ShellJobs::default();
        jobs.restore_lost(&[ShellJobInfo {
            id: job_name(u64::MAX),
            command: String::new(),
            origin: "model".into(),
            state: "running".into(),
            elapsed_ms: 0,
            exit_code: None,
            output_bytes: 0,
        }]);
        assert!(jobs
            .register(invocation())
            .unwrap_err()
            .contains("exhausted"));
    }

    #[test]
    fn user_jobs_have_unique_durable_identity_and_reserved_notes_are_once_only() {
        let jobs = ShellJobs::default();
        let user = ToolInvocation {
            batch_id: "user",
            call_id: "user",
            ..invocation()
        };
        let first = jobs.register(user).unwrap().0;
        let second = jobs.register(user).unwrap().0;
        {
            let mut entries = jobs.jobs();
            assert_ne!(entries[&first].call_id, entries[&second].call_id);
            assert_ne!(entries[&first].batch_id, entries[&second].batch_id);
            for entry in entries.values_mut() {
                entry.done = Some(Done {
                    result: ToolResult::ok("shell", "done"),
                    receipt: None,
                    elapsed_ms: 1,
                });
            }
        }
        let notes = jobs.take_completions();
        assert_eq!(notes.len(), 2);
        assert!(
            jobs.ready().is_empty(),
            "Runtime cannot redeliver reserved notes"
        );
        jobs.return_completions(&notes);
        assert_eq!(jobs.take_completions(), notes);
        assert!(jobs.take_completions().is_empty());
    }
    #[test]
    fn backward_pages_align_utf8_and_return_the_actual_start() {
        use crate::runtime::temp_root::TempRoot;
        let root = TempRoot::new("job-pages");
        let mut output = JobOutput::new(
            4096,
            vec![],
            Some(ArtifactStore::new(root.join("logs")).unwrap()),
        );
        let raw = "é中\r\n".repeat(2000);
        output.append(0, raw.as_bytes(), true).unwrap();
        let last = output.read(None, Some(1000), 4097).unwrap();
        assert_eq!(last.next_offset, output.bytes);
        assert!(last.start_offset > 0);
        let previous = output
            .read_window(None, None, Some(last.start_offset), 4097)
            .unwrap();
        assert_eq!(previous.next_offset, last.start_offset);
        assert!(raw.is_char_boundary(previous.start_offset as usize));
        assert_eq!(
            previous.text,
            raw[previous.start_offset as usize..last.start_offset as usize]
        );
    }

    #[test]
    fn ordinary_long_quoted_output_spills_without_redaction_cancellation() {
        let root = crate::runtime::temp_root::TempRoot::new("job-quoted-output");
        let store = ArtifactStore::new(root.join("logs")).unwrap();
        for raw in [
            format!("\"{}\"\n", "x".repeat(200000)),
            format!("{{\"message\":\"{}\"}}\n", "x".repeat(200000)),
        ] {
            let mut output = JobOutput::new(256 * 1024, vec![], Some(store.clone()));
            for chunk in raw.as_bytes().chunks(16384) {
                output.append(0, chunk, false).unwrap();
            }
            output.append(0, b"", true).unwrap();
            assert!(output.log.is_some());
            let mut full = String::new();
            let mut offset = 0;
            while offset < output.bytes {
                let page = output.read(Some(offset), None, 65536).unwrap();
                assert!(page.next_offset > offset);
                offset = page.next_offset;
                full.push_str(&page.text);
            }
            assert_eq!(full, raw);
        }
    }

    #[test]
    fn streaming_redaction_never_releases_credential_fields_or_retains_large_chunk_capacity() {
        for chunks in [
            ["[REDACTED] Authorization: Bearer alpha", "BETA\n"],
            ["{\"authorization\":\"alpha", "BETA\"}\n"],
            ["{\"authorization\":\n  \"alpha", "BETA\"\n}\n"],
            ["{\"set-cookie\": [\n \"alpha", "BETA\"]}\n"],
            ["{\n \"authorization\"\n", " : \"alphaBETA\"\n}\n"],
            [r#"{"auth\u006frization""#, "\n : \"alphaBETA\"}\n"],
        ] {
            let mut output = JobOutput::new(4096, vec![], None);
            for chunk in chunks {
                for byte in chunk.bytes() {
                    output.append(0, &[byte], false).unwrap();
                }
            }
            output.append(0, b"", true).unwrap();
            assert!(
                !output.tail_as_str().contains("alpha") && !output.tail_as_str().contains("BETA"),
                "{}",
                output.tail_as_str()
            );
            assert!(output.tail_as_str().contains("[REDACTED]"));
        }

        // `[REG-A1-1]` A 200-byte string preceding a split `\u0041uthorization` key
        // pushes the prior string's closing quote into the 128-byte tail window;
        // `job_pending_key_start` and streaming `JobOutput` must still catch and redact it.
        let prefix = format!("{{\"note\":\"{}\",\"\\u0041uth", "a".repeat(200));
        let expected_open = prefix.len() - "\"\\u0041uth".len();
        assert_eq!(
            crate::redaction::job_pending_key_start(&prefix),
            Some(expected_open)
        );
        for suffix in [
            "orization\":\"alphaBETA\"}\n",
            "orization\"\n : \"alphaBETA\"}\n",
        ] {
            let mut output = JobOutput::new(4096, vec![], None);
            for byte in prefix.bytes().chain(suffix.bytes()) {
                output.append(0, &[byte], false).unwrap();
            }
            output.append(0, b"", true).unwrap();
            let tail = output.tail_as_str();
            assert!(!tail.contains("alphaBETA"), "{tail}");
            assert!(tail.contains("[REDACTED]"), "{tail}");
        }
        let root = crate::runtime::temp_root::TempRoot::new("job-capacity");
        let mut output = JobOutput::new(
            4096,
            vec![],
            Some(ArtifactStore::new(root.join("logs")).unwrap()),
        );
        output.append(0, &vec![b'x'; 16000], false).unwrap();
        assert!(output.pending[0].capacity() <= 4);
        assert!(output.text_pending[0].capacity() <= 512);
        assert!(output.exact_pending[0].capacity() <= 512);
        assert!(output.tail.capacity() <= 2048);
        let before = output.read_window(None, None, Some(100), 65536).unwrap();
        assert_eq!(before.next_offset, 100);
        let mut small = JobOutput::new(65536, vec![], None);
        small.append(0, &vec![b'a'; 4000], true).unwrap();
        assert_eq!(
            small
                .read_window(None, None, Some(2000), 65536)
                .unwrap()
                .text
                .len(),
            2000
        );
    }
    #[tokio::test]
    async fn completion_and_artifact_use_redaction_before_any_capture_cut() {
        let root = crate::runtime::temp_root::TempRoot::new("job-cut-secret");
        let store = ArtifactStore::new(root.join("logs")).unwrap();
        let jobs = ShellJobs::new(ShellJobLimits {
            memory_bytes: 4096,
            ..Default::default()
        })
        .unwrap();
        let _scope = jobs.scope();
        let secret = "SecretValue-abcdefghijklmnopqrstuvwxyz-0123456789";
        let command = if cfg!(windows) {
            format!("Write-Output (('L' * 240) + '{secret}' + ('Z' * 3000))")
        } else {
            format!(
                "printf '%s\n' '{}{secret}{}'",
                "L".repeat(240),
                "Z".repeat(3000)
            )
        };
        let id = jobs
            .start_user(
                Default::default(),
                &root,
                &command,
                &[secret.into()],
                store.clone(),
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while jobs.running() {
                jobs.wait().await;
            }
        })
        .await
        .unwrap();
        let facts = jobs.inline_ready(&id).unwrap().process.unwrap();
        assert!(facts.stdout_discarded_bytes > 0);
        assert!(facts.stdout_bytes - facts.stdout_discarded_bytes <= 512);
        let result = jobs.control(&id, false).unwrap();
        assert!(!result.output.contains(&secret[..16]), "{}", result.output);
        let full = jobs.output(&id, Some(0), None, 65536).unwrap();
        assert!(full.text.contains("[REDACTED]"));
        assert!(!full.text.contains(secret));
        if let Some(handle) = result.artifact {
            let artifact = String::from_utf8(store.read(&handle).unwrap()).unwrap();
            assert!(!artifact.contains(&secret[..16]));
        }
    }
    #[tokio::test]
    async fn preview_drops_terminal_noise_before_windowing_and_the_log_stays_raw() {
        let root = crate::runtime::temp_root::TempRoot::new("job-preview-noise");
        let store = ArtifactStore::new(root.join("logs")).unwrap();
        // memory_bytes / 8 = 512: the raw noise (~1.4 KiB) would push the
        // first line out of the preview window.
        let jobs = ShellJobs::new(ShellJobLimits {
            memory_bytes: 4096,
            ..Default::default()
        })
        .unwrap();
        let _scope = jobs.scope();
        let command = if cfg!(windows) {
            "Write-Output 'ERROR: boom'; 1..60 | ForEach-Object { Write-Output 'noise noise noise noise' }"
        } else {
            "echo 'ERROR: boom'; for i in $(seq 60); do echo 'noise noise noise noise'; done"
        };
        let id = jobs
            .start_user(Default::default(), &root, command, &[], store)
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while jobs.running() {
                jobs.wait().await;
            }
        })
        .await
        .unwrap();
        jobs.inline_ready(&id).unwrap();
        let result = jobs.control(&id, false).unwrap();
        assert!(result.output.contains("ERROR: boom"), "{}", result.output);
        assert!(
            result
                .output
                .contains("[previous line repeated 59 more times]"),
            "{}",
            result.output
        );
        let full = jobs.output(&id, Some(0), None, 65536).unwrap();
        assert_eq!(full.text.matches("noise noise noise noise").count(), 60);
        assert!(!full.text.contains("repeated"));
    }
    #[test]
    fn journal_snapshots_replace_pending_metadata_and_prior_run_tools_do_not_alias() {
        use crate::session::{DurableSessionHeader, JsonlRepo, ManualRunJournal, ManualRunSpec};
        let root = crate::runtime::temp_root::TempRoot::new("job-metadata-order");
        let repo = JsonlRepo::create(
            root.join("session.jsonl"),
            DurableSessionHeader::new("jobs", "now", root.to_str().unwrap(), None, None),
        )
        .unwrap();
        let journal = Arc::new(Mutex::new(
            ManualRunJournal::start(
                repo,
                ManualRunSpec::new("op", "attempt", "input", "final", "prompt", 0),
            )
            .unwrap(),
        ));
        let jobs = ShellJobs::default();
        let key = jobs.register(invocation()).unwrap().0;
        jobs.record_metadata(jobs.list()[0].clone());
        jobs.attach_journal(Some(&journal));
        jobs.record_snapshot();
        assert!(jobs.take_metadata().is_empty());
        {
            let mut entries = jobs.jobs();
            let job = entries.get_mut(&key).unwrap();
            job.done = Some(Done {
                result: ToolResult::ok("shell", "done"),
                receipt: None,
                elapsed_ms: 1,
            });
            jobs.record_metadata(job.info(key));
        }
        let mut stale = jobs.list()[0].clone();
        stale.state = "running".into();
        jobs.return_metadata(vec![stale]);
        assert_eq!(jobs.take_metadata()[0].state, "completed");
        let mut runtime = Runtime::new();
        runtime.shell_job_run_start = key;
        runtime.shell_jobs = jobs;
        let mut messages = vec![];
        runtime
            .deliver_shell_completions(&mut messages, 1024, &mut 1)
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert!(!runtime.app.events().iter().any(|e| matches!(
            e.kind,
            crate::EventKind::ToolJobOutput { .. } | crate::EventKind::ToolFinished { .. }
        )));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_stops_child_and_grandchild_before_session_reset_finishes() {
        let root = crate::runtime::temp_root::TempRoot::new("job-grandchild");
        let python = crate::process::ExecutableResolver::default()
            .resolve(if cfg!(windows) { "python" } else { "python3" })
            .unwrap()
            .unwrap();
        let leaf="import os,time; open('leaf.pid','w').write(str(os.getpid()))\nwhile True: time.sleep(0.01)";
        let child=format!("import subprocess,sys,time; subprocess.Popen([sys.executable,'-u','-c',{}])\nwhile True: time.sleep(0.01)",serde_json::to_string(leaf).unwrap());
        let parent=format!("import subprocess,sys,time; subprocess.Popen([sys.executable,'-u','-c',{}])\nwhile True: time.sleep(0.01)",serde_json::to_string(&child).unwrap());
        let jobs = ShellJobs::default();
        let _scope = jobs.scope();
        let tools = ToolRegistry::default();
        let args=json!({"command":python.to_string_lossy(),"args":["-u","-c",parent],"background":true,"timeout_ms":30000}).to_string();
        let call = tools.prepare_invocation(crate::OperatingMode::Auto, &root, "shell", &args);
        jobs.start(tools, call, None, invocation()).unwrap();
        let pid = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(root.join("leaf.pid")) {
                    if let Ok(pid) = text.parse::<u32>() {
                        break pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        #[cfg(windows)]
        let handle = unsafe {
            windows_sys::Win32::System::Threading::OpenProcess(0x00100000, false.into(), pid)
        };
        jobs.reset().await;
        assert!(jobs.list().is_empty());
        #[cfg(windows)]
        {
            assert!(!handle.is_null()); // SAFETY: valid SYNCHRONIZE handle retained through termination.
            unsafe {
                assert_eq!(
                    windows_sys::Win32::System::Threading::WaitForSingleObject(handle, 5000),
                    0
                );
                windows_sys::Win32::Foundation::CloseHandle(handle);
            }
        }
        #[cfg(unix)]
        tokio::time::timeout(Duration::from_secs(5), async {
            while unsafe { libc::kill(pid as i32, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn default_yield_waits_inline_only_when_the_shell_ends_the_batch() {
        for (ends_batch, expected) in [(true, "completed"), (false, "running")] {
            let mut runtime = Runtime::new();
            runtime.shell_ends_batch = ends_batch;
            let command = if cfg!(windows) {
                "Start-Sleep -Milliseconds 1500"
            } else {
                "sleep 1.5"
            };
            let args = json!({ "command": command }).to_string();
            let prepared = runtime.tools.prepare_invocation(
                crate::OperatingMode::Auto,
                std::env::temp_dir(),
                "shell",
                &args,
            );
            runtime
                .execute_managed_shell(
                    crate::OperatingMode::Auto,
                    ToolInvocation {
                        arguments: &args,
                        ..invocation()
                    },
                    &prepared,
                    1,
                )
                .await
                .unwrap();
            let states: Vec<_> = runtime
                .app
                .events()
                .iter()
                .filter_map(|e| match &e.kind {
                    crate::EventKind::ShellJobChanged { job } => Some(job.state.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(states.last(), Some(&expected), "ends_batch={ends_batch}");
        }
    }
    #[tokio::test]
    async fn inline_completion_records_terminal_metadata() {
        let mut runtime = Runtime::new();
        let args=json!({"command":if cfg!(windows){"Write-Output done"}else{"printf done"},"yield_ms":10000}).to_string();
        let prepared = runtime.tools.prepare_invocation(
            crate::OperatingMode::Auto,
            std::env::temp_dir(),
            "shell",
            &args,
        );
        runtime
            .execute_managed_shell(
                crate::OperatingMode::Auto,
                ToolInvocation {
                    arguments: &args,
                    ..invocation()
                },
                &prepared,
                1,
            )
            .await
            .unwrap();
        let states: Vec<_> = runtime
            .app
            .events()
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EventKind::ShellJobChanged { job } => Some(job.state.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(states.last(), Some(&"completed"));
    }
    #[test]
    fn log_read_remains_on_the_owned_handle_when_the_path_is_replaced() {
        let root = crate::runtime::temp_root::TempRoot::new("job-log-identity");
        let store = ArtifactStore::new(root.join("logs")).unwrap();
        let mut output = JobOutput::new(4096, vec![], Some(store));
        output.append(0, &vec![b'x'; 5000], true).unwrap();
        let path = output.log.as_ref().unwrap().1.clone();
        let moved = path.with_extension("moved");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::write(&path, "foreign-secret").unwrap();
        assert_eq!(output.read(Some(0), None, 20).unwrap().text, "x".repeat(20));
    }

    fn prepared(tools: &ToolRegistry, command: &str, timeout_ms: u64) -> PreparedToolInvocation {
        tools.prepare_invocation(
            crate::OperatingMode::Auto,
            std::env::temp_dir(),
            "shell",
            &json!({"command":command,"timeout_ms":timeout_ms,"yield_ms":0}).to_string(),
        )
    }
    fn invocation() -> ToolInvocation<'static> {
        ToolInvocation {
            batch_id: "batch",
            call_id: "launch",
            name: "shell",
            arguments: "{}",
        }
    }
    #[tokio::test]
    async fn status_cancel_and_completion_are_owned_and_delivered_once() {
        let jobs = ShellJobs::default();
        let tools = ToolRegistry::default();
        let call = prepared(
            &tools,
            if cfg!(windows) {
                "Write-Output 'started'; Start-Sleep -Seconds 8; Write-Output 'should-not-finish'"
            } else {
                "echo started; sleep 8; echo should-not-finish"
            },
            10_000,
        );
        let id = jobs.start(tools, call, None, invocation()).unwrap();
        assert!(jobs
            .control(&id, false)
            .unwrap()
            .output
            .contains("state=running"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !jobs.control(&id, false).unwrap().output.contains("started") {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert!(jobs.control("foreign-job", true).is_err());
        assert!(jobs
            .control(&id, true)
            .unwrap()
            .output
            .contains("state=cancelling"));
        tokio::time::timeout(Duration::from_secs(5), jobs.shutdown())
            .await
            .unwrap();
        let ready = jobs.ready();
        assert_eq!(ready.len(), 1);
        assert!(!ready[0].result.success);
        assert!(ready[0].process.as_ref().unwrap().cancelled);
        assert!(!ready[0].result.output.contains("should-not-finish"));
        assert!(jobs.inline_ready(&id).is_some());
        assert_eq!(jobs.ready().len(), 1);
        jobs.mark_delivered(&id);
        assert!(jobs.ready().is_empty());
        assert!(!jobs.running());
    }
    /// A piped job echoes what `input` writes; `eof` closes the pipe and the
    /// job ends; a write after that fails without echoing its text.
    #[tokio::test]
    async fn piped_stdin_echoes_input_and_eof_closes() {
        let jobs = ShellJobs::default();
        let _scope = jobs.scope();
        let tools = ToolRegistry::default();
        let command = if cfg!(windows) {
            "$in = [Console]::In.ReadToEnd(); Write-Output $in"
        } else {
            "cat"
        };
        let args = json!({"command":command,"stdin":true,"timeout_ms":10_000,"yield_ms":0})
            .to_string();
        let call = tools.prepare_invocation(
            crate::OperatingMode::Auto,
            std::env::temp_dir(),
            "shell",
            &args,
        );
        assert!(call.error.is_none(), "{:?}", call.error);
        let id = jobs.start(tools, call, None, invocation()).unwrap();
        // The write end lands in the slot only after the process spawns.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match jobs.input(&id, b"echoed-input\n", false) {
                    Ok(_) => break,
                    Err(error) if error.contains("not ready") => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        })
        .await
        .unwrap();
        assert!(jobs
            .input(&id, b"", true)
            .unwrap()
            .contains("eof"));
        tokio::time::timeout(Duration::from_secs(10), async {
            while jobs.running() {
                jobs.wait().await;
            }
        })
        .await
        .unwrap();
        let output = jobs.output(&id, Some(0), None, 4096).unwrap();
        assert!(output.text.contains("echoed-input"), "{}", output.text);
        let error = jobs.input(&id, b"late-secret", false).unwrap_err();
        assert!(error.contains("already finished"), "{error}");
        assert!(!error.contains("late-secret"), "{error}");
    }
    #[tokio::test]
    async fn input_requires_a_piped_live_job() {
        let jobs = ShellJobs::default();
        let _scope = jobs.scope();
        let tools = ToolRegistry::default();
        let call = prepared(&tools, SLEEP_8S, 10_000);
        let id = jobs.start(tools, call, None, invocation()).unwrap();
        assert_eq!(
            jobs.input(&id, b"x", false).unwrap_err(),
            "job has no piped stdin (launch shell with stdin=true)"
        );
        assert!(jobs.input("shell-999", b"x", false).is_err());
        jobs.cancel(&id).unwrap();
        tokio::time::timeout(Duration::from_secs(5), jobs.shutdown())
            .await
            .unwrap();
    }
    #[test]
    fn take_pending_model_completions_claims_undelivered_done_jobs_once() {
        let jobs = jobs_with_finished(2);
        assert!(jobs.may_wake());
        assert!(jobs.take_pending_model_completions());
        // A claimed completion never re-arms a second wake.
        assert!(!jobs.take_pending_model_completions());
        assert!(!jobs.may_wake());
        jobs.mark_delivered("shell-1");
        jobs.mark_delivered("shell-2");
        assert!(!jobs.take_pending_model_completions());
        // A finished `!&` job reports to the user; it never wakes the agent.
        {
            let mut map = jobs.jobs();
            let mut user = finished_job();
            user.origin = "user".into();
            map.insert(3, user);
        }
        assert!(!jobs.take_pending_model_completions());
        assert!(!jobs.may_wake());
    }
    #[test]
    fn waits_longer_than_the_maximum_are_served_at_the_maximum() {
        assert_eq!(capped_wait_ms(0), 0);
        assert_eq!(capped_wait_ms(30_000), 30_000);
        assert_eq!(capped_wait_ms(MAX_WAIT_MS), MAX_WAIT_MS);
        assert_eq!(capped_wait_ms(MAX_WAIT_MS + 1), MAX_WAIT_MS);
        assert_eq!(capped_wait_ms(u64::MAX), MAX_WAIT_MS);
    }
    #[tokio::test]
    async fn parent_cancellation_and_scope_drop_stop_jobs() {
        for parent_cancel in [true, false] {
            let jobs = ShellJobs::default();
            let scope = jobs.scope();
            let parent = CancellationToken::new();
            let tools = ToolRegistry::default();
            let call = prepared(&tools, SLEEP_8S, 10_000);
            jobs.start(tools, call, Some(parent.clone()), invocation())
                .unwrap();
            if parent_cancel {
                parent.cancel();
            } else {
                drop(scope);
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                while jobs.running() {
                    jobs.wait().await;
                }
                parent.wait_for_native_work().await;
            })
            .await
            .unwrap();
            assert!(!jobs.ready()[0].result.success);
        }
    }
    #[tokio::test]
    async fn job_limit_and_deadline_remain_enforced() {
        let jobs = ShellJobs::default();
        let _scope = jobs.scope();
        let tools = ToolRegistry::default();
        let call = prepared(&tools, SLEEP_8S, 10_000);
        for _ in 0..MAX_RUNNING {
            jobs.start(tools.clone(), call.clone(), None, invocation())
                .unwrap();
        }
        assert!(jobs.start(tools.clone(), call, None, invocation()).is_err());
        jobs.shutdown().await;
        let jobs = ShellJobs::default();
        let call = prepared(&tools, SLEEP_8S, 100);
        jobs.start(tools, call, None, invocation()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while jobs.running() {
                jobs.wait().await;
            }
        })
        .await
        .unwrap();
        let result = jobs.ready();
        assert!(result[0].process.as_ref().unwrap().timed_out);
    }

    fn prepared_in(
        tools: &ToolRegistry,
        cwd: &std::path::Path,
        command: &str,
        timeout_ms: u64,
    ) -> PreparedToolInvocation {
        tools.prepare_invocation(
            crate::OperatingMode::Auto,
            cwd,
            "shell",
            &json!({"command":command,"timeout_ms":timeout_ms,"yield_ms":0}).to_string(),
        )
    }
    fn finished_job() -> Job {
        let output_bytes = Arc::new(AtomicU64::new(0));
        Job {
            cancellation: CancellationToken::new(),
            started: Instant::now(),
            preview: Arc::new(Mutex::new(String::new())),
            interrupt: Arc::new(AtomicBool::new(false)),
            command: String::new(),
            origin: "model".into(),
            output: Arc::new(Mutex::new(JobOutput::with_bytes_counter(
                256 * 1024,
                Vec::new(),
                None,
                Arc::clone(&output_bytes),
            ))),
            output_bytes,
            stdin_slot: None,
            notified: false,
            wake_claimed: false,
            suppressed_by_model_cancel: false,
            foreground_ms: 0,
            lost: None,
            batch_id: "batch".into(),
            call_id: "call".into(),
            delivered: false,
            done: Some(Done {
                result: ToolResult::ok("shell", "done"),
                receipt: None,
                elapsed_ms: 0,
            }),
        }
    }
    #[tokio::test]
    async fn completion_reports_run_time_not_delivery_delay() {
        let jobs = ShellJobs::default();
        let tools = ToolRegistry::default();
        let call = prepared(&tools, "Write-Output done", 10_000);
        let launched = Instant::now();
        jobs.start(tools, call, None, invocation()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while jobs.running() {
                jobs.wait().await;
            }
        })
        .await
        .unwrap();
        let observed_ms = launched.elapsed().as_millis() as u64;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let ready = jobs.ready();
        assert_eq!(ready.len(), 1);
        assert!(
            ready[0].elapsed_ms <= observed_ms,
            "elapsed_ms={} must not include the {}ms delivery delay (run finished within {observed_ms}ms)",
            ready[0].elapsed_ms,
            1200
        );
    }
    #[test]
    fn ready_delivers_in_numeric_order() {
        let jobs = ShellJobs::default();
        {
            let mut map = jobs.0.jobs.lock().unwrap();
            for n in 1..=11u64 {
                map.insert(n, finished_job());
            }
        }
        let ids: Vec<String> = jobs.ready().into_iter().map(|c| job_name(c.id)).collect();
        let expected: Vec<String> = (1..=11).map(|n| format!("shell-{n}")).collect();
        assert_eq!(ids, expected);
    }
    #[tokio::test]
    async fn already_cancelled_parent_never_starts_the_command() {
        use crate::runtime::temp_root::TempRoot;

        let root = TempRoot::new("shell-job-precancel");
        let tools = ToolRegistry::default();
        let call = prepared_in(
            &tools,
            &root,
            "Set-Content -Path sentinel.txt -Value x",
            10_000,
        );
        let jobs = ShellJobs::default();
        let parent = CancellationToken::new();
        parent.cancel();
        jobs.start(tools, call, Some(parent.clone()), invocation())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while jobs.running() {
                jobs.wait().await;
            }
            parent.wait_for_native_work().await;
        })
        .await
        .unwrap();
        let ready = jobs.ready();
        assert_eq!(ready.len(), 1);
        assert!(!ready[0].result.success);
        assert!(
            ready[0].process.is_none(),
            "the command must not be spawned"
        );
        assert!(!root.join("sentinel.txt").exists());
    }

    /// Table with `count` finished jobs, oldest first, keyed 1..=count.
    fn jobs_with_finished(count: u64) -> ShellJobs {
        let jobs = ShellJobs::default();
        let base = Instant::now();
        {
            let mut map = jobs.jobs();
            for n in 1..=count {
                let mut job = finished_job();
                job.started = base + Duration::from_millis(n);
                map.insert(n, job);
            }
        }
        jobs.0.serial.store(count, Ordering::Relaxed);
        jobs
    }
    #[test]
    fn retained_limit_evicts_oldest_delivered_job_then_reports_full_queue() {
        let jobs = jobs_with_finished(MAX_RETAINED as u64);
        // Nothing delivered yet: no job may be evicted, the queue is full.
        assert_eq!(
            jobs.register(invocation()).err().as_deref(),
            Some("Shell job completion queue is full.")
        );
        assert_eq!(jobs.jobs().len(), MAX_RETAINED);
        // Delivered jobs are evictable, oldest first; undelivered ones stay.
        jobs.mark_delivered("shell-9");
        jobs.mark_delivered("shell-5");
        let (key, _) = jobs.register(invocation()).unwrap();
        assert_eq!(key, MAX_RETAINED as u64 + 1);
        let table = jobs.jobs();
        assert_eq!(table.len(), MAX_RETAINED);
        assert!(!table.contains_key(&5), "oldest delivered job is evicted");
        assert!(table.contains_key(&9) && table.contains_key(&key));
        drop(table);
        // The next registration evicts the remaining delivered job; after
        // that nothing is evictable and the queue is full again.
        jobs.register(invocation()).unwrap();
        assert!(!jobs.jobs().contains_key(&9));
        assert_eq!(jobs.jobs().len(), MAX_RETAINED);
        assert_eq!(
            jobs.register(invocation()).err().as_deref(),
            Some("Shell job completion queue is full.")
        );
    }
    #[test]
    fn running_limit_message_keeps_its_text() {
        let jobs = ShellJobs::default();
        {
            let mut map = jobs.jobs();
            for n in 1..=MAX_RUNNING as u64 {
                let mut job = finished_job();
                job.done = None;
                map.insert(n, job);
            }
        }
        assert_eq!(
            jobs.register(invocation()).err().as_deref(),
            Some("At most 4 shell jobs may run; finish or cancel an existing job first.")
        );
    }
    #[test]
    fn control_on_a_finished_job_returns_its_result_for_status_and_cancel() {
        let jobs = jobs_with_finished(7);
        for cancel in [false, true] {
            let result = jobs.control("shell-7", cancel).unwrap();
            assert!(result.success);
            assert_eq!(result.output, "done");
        }
        assert!(!jobs.jobs()[&7].cancellation.is_cancelled());
        // Only the exact `shell-N` spelling names a job.
        for id in ["7", "shell-07", "shell-+7", "shell-8", "shell-", "shell-7 "] {
            assert!(jobs.control(id, false).is_err(), "{id} must be unknown");
        }
    }
    #[tokio::test]
    async fn is_dirty_tracks_pending_metadata_and_changed_notifies_all_waiters() {
        let jobs = ShellJobs::default();
        assert!(!jobs.is_dirty());

        let waiter_a = jobs.changed();
        let waiter_b = jobs.changed();
        tokio::pin!(waiter_a);
        tokio::pin!(waiter_b);
        // Poll once so both waiters register on Notify before registration fires.
        assert!(tokio::time::timeout(Duration::ZERO, &mut waiter_a).await.is_err());
        assert!(tokio::time::timeout(Duration::ZERO, &mut waiter_b).await.is_err());

        let root = crate::runtime::temp_root::TempRoot::new("shell-job-dirty-notify");
        let store = ArtifactStore::new(root.join("logs")).unwrap();
        let cmd = if cfg!(windows) {
            "Write-Output ok"
        } else {
            "printf ok"
        };
        jobs.start_user(Default::default(), &root, cmd, &[], store)
            .unwrap();
        assert!(jobs.is_dirty());

        tokio::time::timeout(Duration::from_secs(2), async {
            waiter_a.await;
            waiter_b.await;
        })
        .await
        .expect("both waiters notified on registration");

        tokio::time::timeout(Duration::from_secs(5), async {
            while jobs.running() {
                jobs.changed().await;
            }
        })
        .await
        .expect("changed wakes on job completion");

        assert!(jobs.is_dirty());
        let taken = jobs.take_metadata();
        assert_eq!(taken.len(), 1);
        assert!(!jobs.is_dirty());
        jobs.return_metadata(taken);
        assert!(jobs.is_dirty());
        let final_taken = jobs.take_metadata();
        assert_eq!(final_taken.len(), 1);
        assert!(!jobs.is_dirty());
    }

    #[test]
    fn default_wait_is_25s_within_30s_limit_and_advertised_in_schema() {
        assert_eq!(DEFAULT_WAIT_MS, 25_000);
        assert!(DEFAULT_WAIT_MS <= 30_000);
        assert!(DEFAULT_WAIT_MS <= MAX_WAIT_MS);
        let schema = definition();
        let description = schema["description"].as_str().unwrap_or("");
        assert!(description.contains("25000"));
    }

    #[tokio::test]
    async fn may_wake_ignores_user_launched_jobs() {
        let jobs = ShellJobs::default();
        let root = crate::runtime::temp_root::TempRoot::new("shell-job-user-may-wake");
        let store = ArtifactStore::new(root.join("logs")).unwrap();
        let cmd = if cfg!(windows) {
            "Start-Sleep -Milliseconds 150"
        } else {
            "sleep 0.15"
        };
        jobs.start_user(Default::default(), &root, cmd, &[], store)
            .unwrap();
        assert!(
            !jobs.may_wake(),
            "user-launched !& jobs must not arm model-job idle wake"
        );
        assert!(!jobs.has_pending_model_completions());
        tokio::time::timeout(Duration::from_secs(5), async {
            while jobs.running() {
                jobs.changed().await;
            }
        })
        .await
        .expect("user job finishes");
        assert!(!jobs.may_wake());
        assert!(!jobs.has_pending_model_completions());
    }

    #[tokio::test]
    async fn model_cancel_suppresses_completion_and_wakeup_but_closes_ui_events() {
        let mut runtime = Runtime::new();
        let _scope = runtime.shell_jobs.scope();
        let args = json!({
            "command": SLEEP_8S,
            "timeout_ms": 10_000,
            "yield_ms": 0
        })
        .to_string();
        let prepared = runtime.tools.prepare_invocation(
            crate::OperatingMode::Auto,
            std::env::temp_dir(),
            "shell",
            &args,
        );
        let (_, mut seq) = runtime
            .execute_managed_shell(
                crate::OperatingMode::Auto,
                ToolInvocation {
                    arguments: &args,
                    ..invocation()
                },
                &prepared,
                1,
            )
            .await
            .unwrap();
        assert!(runtime.shell_jobs.running());
        assert!(runtime.shell_jobs.running_for_model());
        assert!(runtime.shell_jobs.may_wake());

        let cancel_result = runtime.shell_jobs.control("shell-1", true).unwrap();
        assert!(cancel_result.output.contains("state=cancelling"));
        assert!(!runtime.shell_jobs.running_for_model());
        assert!(!runtime.shell_jobs.may_wake());
        assert!(!runtime.shell_jobs.has_pending_model_completions());

        tokio::time::timeout(Duration::from_secs(5), async {
            while runtime.shell_jobs.running() {
                runtime.shell_jobs.wait().await;
            }
        })
        .await
        .unwrap();
        assert!(!runtime.shell_jobs.running_for_model());
        assert!(!runtime.shell_jobs.may_wake());
        assert!(!runtime.shell_jobs.has_pending_model_completions());
        assert!(!runtime.shell_jobs.take_pending_model_completions());
        assert!(runtime.shell_jobs.take_completions().is_empty());

        let mut messages = Vec::new();
        let delivered = runtime
            .deliver_shell_completions(&mut messages, 4096, &mut seq)
            .unwrap();
        assert!(!delivered);
        assert!(messages.is_empty());
        assert!(runtime.shell_jobs.ready().is_empty());

        assert!(runtime.app.events().iter().any(|e| matches!(
            &e.kind,
            crate::EventKind::ShellJobChanged { job }
                if job.id == "shell-1" && job.state == "cancelled"
        )));
        assert!(runtime.app.events().iter().any(|e| matches!(
            &e.kind,
            crate::EventKind::ToolJobOutput { call_id, .. } if call_id == "launch"
        )));
        assert!(runtime.app.events().iter().any(|e| matches!(
            &e.kind,
            crate::EventKind::ToolFinished { call_id, success: false, .. } if call_id == "launch"
        )));
    }

    #[tokio::test]
    async fn interrupt_and_internal_cancellation_still_deliver_model_completion() {
        for use_interrupt in [true, false] {
            let mut runtime = Runtime::new();
            runtime
                .set_shell_job_limits(ShellJobLimits {
                    interrupt_grace_ms: 200,
                    ..Default::default()
                })
                .unwrap();
            let _scope = runtime.shell_jobs.scope();
            let args = json!({
                "command": SLEEP_8S,
                "timeout_ms": 10_000,
                "yield_ms": 0
            })
            .to_string();
            let prepared = runtime.tools.prepare_invocation(
                crate::OperatingMode::Auto,
                std::env::temp_dir(),
                "shell",
                &args,
            );
            let (_, mut seq) = runtime
                .execute_managed_shell(
                    crate::OperatingMode::Auto,
                    ToolInvocation {
                        arguments: &args,
                        ..invocation()
                    },
                    &prepared,
                    1,
                )
                .await
                .unwrap();

            if use_interrupt {
                runtime.shell_jobs.interrupt("shell-1").unwrap();
            } else {
                let jobs = runtime.shell_jobs.jobs();
                jobs[&1].cancellation.cancel();
            }
            assert!(runtime.shell_jobs.running_for_model());
            assert!(runtime.shell_jobs.may_wake());

            tokio::time::timeout(Duration::from_secs(5), async {
                while runtime.shell_jobs.running() {
                    runtime.shell_jobs.wait().await;
                }
            })
            .await
            .unwrap();
            assert!(runtime.shell_jobs.has_pending_model_completions());
            assert!(runtime.shell_jobs.may_wake());

            let mut messages = Vec::new();
            let delivered = runtime
                .deliver_shell_completions(&mut messages, 4096, &mut seq)
                .unwrap();
            assert!(delivered, "use_interrupt={use_interrupt}");
            assert_eq!(messages.len(), 1);
            assert!(messages[0].content.contains("[Shell job completion: shell-1;"));
            assert!(runtime.app.events().iter().any(|e| matches!(
                &e.kind,
                crate::EventKind::ToolFinished { call_id, .. } if call_id == "launch"
            )));
        }
    }

    #[tokio::test]
    async fn background_job_tool_finished_reports_foreground_ms_not_background_lifetime() {
        let mut runtime = Runtime::new();
        let _scope = runtime.shell_jobs.scope();
        let command = if cfg!(windows) {
            "Start-Sleep -Milliseconds 700"
        } else {
            "sleep 0.7"
        };
        let args = json!({
            "command": command,
            "timeout_ms": 10_000,
            "yield_ms": 50
        })
        .to_string();
        let prepared = runtime.tools.prepare_invocation(
            crate::OperatingMode::Auto,
            std::env::temp_dir(),
            "shell",
            &args,
        );
        let (_, mut seq) = runtime
            .execute_managed_shell(
                crate::OperatingMode::Auto,
                ToolInvocation {
                    arguments: &args,
                    ..invocation()
                },
                &prepared,
                1,
            )
            .await
            .unwrap();
        assert!(!runtime.app.events().iter().any(|e| matches!(
            e.kind,
            crate::EventKind::ToolFinished { .. }
        )));

        tokio::time::timeout(Duration::from_secs(5), async {
            while runtime.shell_jobs.running() {
                runtime.shell_jobs.wait().await;
            }
        })
        .await
        .unwrap();

        let (recorded_foreground_ms, total_elapsed_ms) = {
            let jobs = runtime.shell_jobs.jobs();
            let job = &jobs[&1];
            (job.foreground_ms, job.done.as_ref().unwrap().elapsed_ms)
        };
        assert!(
            total_elapsed_ms >= recorded_foreground_ms + 300,
            "expected background lifetime ({total_elapsed_ms}ms) to exceed foreground wait ({recorded_foreground_ms}ms)"
        );

        let mut messages = Vec::new();
        let delivered = runtime
            .deliver_shell_completions(&mut messages, 4096, &mut seq)
            .unwrap();
        assert!(delivered);
        assert!(messages[0]
            .content
            .contains(&format!("elapsed_ms={total_elapsed_ms}]")));

        let finished_duration = runtime
            .app
            .events()
            .iter()
            .find_map(|e| match &e.kind {
                crate::EventKind::ToolFinished {
                    call_id,
                    duration_ms,
                    ..
                } if call_id == "launch" => Some(*duration_ms),
                _ => None,
            })
            .expect("ToolFinished event for background job");
        assert_eq!(finished_duration, recorded_foreground_ms);
        assert!(finished_duration < total_elapsed_ms);

        assert!(runtime.app.events().iter().any(|e| matches!(
            &e.kind,
            crate::EventKind::ShellJobChanged { job }
                if job.id == "shell-1" && job.state == "completed" && job.elapsed_ms == total_elapsed_ms
        )));

        let totals = UsageTotals::from_events(runtime.app.events(), false);
        assert_eq!(totals.tool_latency_ms, recorded_foreground_ms);
    }

    #[test]
    fn narrow_max_bytes_handles_multibyte_utf8_forward_and_backward() {
        let mut output = JobOutput::new(4096, Vec::new(), None);
        output.append(0, "éé".as_bytes(), true).unwrap();
        let fwd = output.read(Some(0), None, 1).unwrap();
        assert_eq!(fwd.text, "é");
        assert_eq!(fwd.start_offset, 0);
        assert_eq!(fwd.next_offset, 2);

        let bwd = output.read_window(None, None, Some(2), 1).unwrap();
        assert_eq!(bwd.text, "é");
        assert_eq!(bwd.start_offset, 0);
        assert_eq!(bwd.next_offset, 2);

        let tail_one = output.read(None, Some(1), 1).unwrap();
        assert_eq!(tail_one.text, "é");
        assert_eq!(tail_one.start_offset, 2);
        assert_eq!(tail_one.next_offset, 4);

        // Unaligned middle offset on forward read still rejects.
        assert!(output.read(Some(1), None, 1).is_err());
    }

    #[tokio::test]
    async fn user_cancel_still_delivers_completion_to_model() {
        let runtime = Runtime::new();
        let call = prepared(&runtime.tools, SLEEP_8S, 10_000);
        let id = runtime
            .shell_jobs
            .start(runtime.tools.clone(), call, None, invocation())
            .unwrap();
        runtime.shell_jobs.cancel(&id).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while runtime.shell_jobs.running() {
                runtime.shell_jobs.wait().await;
            }
        })
        .await
        .unwrap();
        assert!(runtime.shell_jobs.has_pending_model_completions());
        assert!(!runtime.shell_jobs.take_completions().is_empty());
    }

    #[tokio::test]
    async fn background_cargo_completion_folds_using_command_not_job_id() {
        let mut runtime = Runtime::new();
        let _scope = runtime.shell_jobs.scope();
        let command = if cfg!(windows) {
            "Write-Output 'echo cargo test'; for ($i=1; $i -le 40; $i++) { Write-Output ('   Compiling crate' + $i + ' v0.1.0') }; Write-Output 'test result: ok. 1 passed; 0 failed'"
        } else {
            "printf 'Compiling c%s v0.1.0\\n' $(seq 1 40) && echo 'test result: ok. 1 passed; 0 failed' && : cargo test"
        };
        let call = prepared(&runtime.tools, command, 10_000);
        runtime
            .shell_jobs
            .start(runtime.tools.clone(), call, None, invocation())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while runtime.shell_jobs.running() {
                runtime.shell_jobs.wait().await;
            }
        })
        .await
        .unwrap();
        let mut messages = Vec::new();
        let mut seq = 1;
        assert!(runtime
            .deliver_shell_completions(&mut messages, 16_384, &mut seq)
            .unwrap());
        assert!(
            messages[0].content.contains("[cargo summary:"),
            "{}",
            messages[0].content
        );
    }

    #[tokio::test]
    async fn reset_and_clear_delete_spool_log_files() {
        let root = crate::runtime::temp_root::TempRoot::new("job-spool-cleanup");
        let store = ArtifactStore::new(root.join("logs")).unwrap();
        let mut tools = ToolRegistry::default();
        tools.configure_artifacts(Some(store), &[]);
        let jobs = ShellJobs::new(ShellJobLimits {
            memory_bytes: 4096,
            ..Default::default()
        })
        .unwrap();
        let command = if cfg!(windows) {
            "Write-Output ('x' * 5000)"
        } else {
            "printf '%.0s#' $(seq 1 5000)"
        };
        let call = prepared(&tools, command, 10_000);
        let id = jobs.start(tools, call, None, invocation()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while jobs.running() {
                jobs.wait().await;
            }
        })
        .await
        .unwrap();
        let log_path = jobs
            .output(&id, Some(0), None, 64)
            .unwrap()
            .log_path
            .expect("should spill to spool log");
        assert!(log_path.exists());
        jobs.reset().await;
        assert!(!log_path.exists(), "reset must remove spool log file");
    }

    #[tokio::test]
    async fn list_does_not_deadlock_while_stdin_slot_is_held() {
        let jobs = ShellJobs::default();
        let _scope = jobs.scope();
        let tools = ToolRegistry::default();
        let call = prepared(&tools, SLEEP_8S, 10_000);
        let id = jobs.start(tools, call, None, invocation()).unwrap();
        let busy_slot = Arc::new(Mutex::new(None));
        {
            let mut map = jobs.jobs();
            map.get_mut(&1).unwrap().stdin_slot = Some(Arc::clone(&busy_slot));
        }
        let _held = crate::tools::lock_mutex(&busy_slot);
        jobs.cancel(&id).unwrap();
        let listed = tokio::time::timeout(Duration::from_secs(3), async {
            while jobs.running() {
                jobs.wait().await;
            }
            jobs.list()
        })
        .await
        .expect("completion cleanup must not hold jobs lock while clearing contended stdin_slot");
        assert_eq!(listed[0].state, "cancelled");
    }

    #[tokio::test]
    async fn run_inline_cancels_promptly_on_cancellation_token() {
        let mut runtime = Runtime::new();
        let cancel = CancellationToken::new();
        runtime.set_cancellation_token(cancel.clone());
        let prep = runtime.tools.prepare_invocation(
            crate::OperatingMode::Auto,
            std::env::temp_dir(),
            "shell",
            &json!({"command": SLEEP_8S, "timeout_ms": 15_000, "yield_ms": 5_000}).to_string(),
        );
        let inv = invocation();
        let mut seq = 1u64;
        let cancel_trigger = cancel.clone();
        let trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_trigger.cancel();
        });
        let started = std::time::Instant::now();
        let res = runtime.run_inline(inv, &prep, &mut seq).await;
        trigger.await.expect("trigger");
        assert!(
            matches!(res, Err(ProviderError::Cancelled)),
            "run_inline must return Err(Cancelled) promptly"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "run_inline waited too long after cancellation: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn spool_log_and_output_redact_split_pem_blocks_and_inline_credentials() {
        let root = crate::runtime::temp_root::TempRoot::new("job-spool-pem-redact");
        let store = ArtifactStore::new(root.join("logs")).unwrap();
        let mut output = JobOutput::new(4096, Vec::new(), Some(store));
        let chunks = [
            "prefix Bearer inline_bearer_secret_12345\n",
            "token=sk-proj-secretvendor1234567890\n",
            "before -----BEGIN RSA PRI",
            "VATE KEY-----\nMIIEowIBAAK",
            "CAQEA_PEM_SECRET_BODY\n",
            "-----END RSA PRI",
            "VATE KEY-----\nafter_pem\n",
        ];
        for chunk in chunks {
            output.append(0, chunk.as_bytes(), false).unwrap();
        }
        // Oversized PEM block body without newlines must stay bounded and redacted.
        output
            .append(0, b"-----BEGIN PRIVATE KEY-----", false)
            .unwrap();
        output.append(0, &vec![b'Q'; 8192], false).unwrap();
        output
            .append(0, b"-----END PRIVATE KEY-----\ntail_ok\n", false)
            .unwrap();
        // Spill into SpoolLog on disk.
        output.append(0, &"p".repeat(5000).into_bytes(), true).unwrap();
        assert!(output.log.is_some(), "expected spool log spill");

        let spool_path = output.log.as_ref().unwrap().path().to_path_buf();
        drop(output.log.as_mut().unwrap().flush_and_clone().unwrap());
        let on_disk = std::fs::read_to_string(&spool_path).unwrap();
        let page = output.read(Some(0), None, 16384).unwrap();
        for text in [&on_disk, &page.text] {
            assert!(!text.contains("inline_bearer_secret_12345"), "{text}");
            assert!(!text.contains("sk-proj-secretvendor1234567890"), "{text}");
            assert!(!text.contains("MIIEowIBAAK"), "{text}");
            assert!(!text.contains("CAQEA_PEM_SECRET_BODY"), "{text}");
            assert!(!text.contains("QQQQQQ"), "{text}");
            assert!(text.contains("[REDACTED]"), "{text}");
            assert!(text.contains("after_pem"), "{text}");
            assert!(text.contains("tail_ok"), "{text}");
        }
    }
}
