use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;

use crate::mcp::client::{parse_progress, ClientContext, McpProgress, McpProgressSink};
use crate::mcp::spec::{
    McpCancellation, McpCleanupStatus, McpConnection, McpError, McpInterruption, McpRequestOutcome,
    MAX_MESSAGE_BYTES,
};
use crate::process::ExecutableResolver;
use crate::sync::lock_mutex;

const STDERR_TAIL_BYTES: usize = 16 * 1024;
const OUTBOUND_QUEUE_CAPACITY: usize = 256;
/// How long a cancellation waits for `notifications/cancelled` to reach the
/// server's stdin before the transport is torn down regardless.
const CANCEL_FLUSH_WAIT: Duration = Duration::from_millis(200);
/// Pause after the notice is written so the server can read it before the
/// transport is torn down; teardown kills the process right after.
const CANCEL_READ_GRACE: Duration = Duration::from_millis(100);
const CLOSE_WAIT_LIMIT: Duration = Duration::from_millis(900);
const REAPER_WAIT_LIMIT: Duration = Duration::from_millis(800);
/// How long a crashed server's stderr may take to reach the diagnostics.
const DIAGNOSTIC_GRACE: Duration = Duration::from_millis(250);
/// Stdout read size: a 1 MiB response takes 16 reads instead of 128.
const READ_CHUNK_BYTES: usize = 64 * 1024;
/// The writer keeps its frame buffer between messages up to this size.
const MAX_RETAINED_FRAME: usize = 1024 * 1024;

/// One framed stdout line: a protocol message or a non-JSON line. Real-world
/// servers sometimes pollute stdout with log lines; those become `Noise`
/// instead of tearing down the transport.
#[derive(Debug)]
pub enum FramedLine {
    Message(Value),
    Noise(String),
}

#[derive(Default)]
pub struct JsonLineFramer {
    buffer: Vec<u8>,
    /// Bytes at the front of `buffer` already confirmed newline-free; the
    /// scan resumes here so a long unterminated line is not re-scanned on
    /// every chunk.
    scanned: usize,
}

impl JsonLineFramer {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<FramedLine> {
        self.buffer.extend_from_slice(chunk);
        let mut lines = Vec::new();
        let mut consumed = 0;
        while let Some(relative) = self.buffer[self.scanned..]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            let newline = self.scanned + relative;
            let line = &self.buffer[consumed..newline];
            consumed = newline + 1;
            self.scanned = consumed;
            if line.is_empty() {
                continue;
            }
            match serde_json::from_slice(line) {
                Ok(message) => lines.push(FramedLine::Message(message)),
                Err(_) => {
                    let noise = String::from_utf8_lossy(line);
                    // One bounded walk: the line may be megabytes of noise.
                    let noise = match noise.char_indices().nth(160) {
                        Some((cut, _)) => format!("{}…", &noise[..cut]),
                        None => noise.into_owned(),
                    };
                    lines.push(FramedLine::Noise(noise));
                }
            }
        }
        self.buffer.drain(..consumed);
        self.scanned = self.buffer.len();
        lines
    }

    /// Bytes buffered without a terminating newline yet; used to enforce the
    /// per-message size bound before more data is accepted.
    pub fn pending_bytes(&self) -> usize {
        self.buffer.len()
    }
}

type PendingMap = Arc<Mutex<HashMap<u64, Arc<RequestState>>>>;

enum OutboundMessage {
    Request(RequestEnvelope),
    Notification(Value),
    /// A message the sender waits to see written (cancellation notices that
    /// must reach the server before the transport is closed).
    Flushed(Value, tokio::sync::oneshot::Sender<()>),
    /// Sent by `close_once` so the writer, blocked on `recv`, exits promptly.
    Close,
}

struct RequestEnvelope {
    id: u64,
    deadline: Instant,
    timeout: Duration,
    message: Value,
    state: Arc<RequestState>,
    cancellation: McpCancellation,
}

struct RequestState {
    phase: Mutex<RequestPhase>,
    notify: Notify,
    /// Moves forward on every progress notification of a progress-tracked
    /// request, so a long-running tool call is not cut at its first timeout.
    deadline: Mutex<Instant>,
    timeout: Duration,
    cancellation: McpCancellation,
    progress: Option<McpProgressSink>,
}

enum RequestPhase {
    Queued,
    Sending,
    Awaiting,
    Completed(Option<Result<Value, McpError>>),
    InterruptedBeforeSend(McpInterruption),
    OutcomeUncertain(McpInterruption),
    Taken,
}

enum InterruptedRequest {
    Completed(Result<Value, McpError>),
    BeforeSend(McpInterruption),
    Uncertain(McpInterruption),
    AlreadyTerminal,
}

impl RequestState {
    fn new(deadline: Instant, timeout: Duration, cancellation: McpCancellation) -> Self {
        Self {
            phase: Mutex::new(RequestPhase::Queued),
            notify: Notify::new(),
            deadline: Mutex::new(deadline),
            timeout,
            cancellation,
            progress: None,
        }
    }

    fn with_progress(mut self, progress: Option<McpProgressSink>) -> Self {
        self.progress = progress;
        self
    }

    fn deadline(&self) -> Instant {
        *lock_mutex(&self.deadline)
    }

    /// A progress notification for this request: renews the timeout while the
    /// request is in flight and hands the update to the sink.
    fn on_progress(&self, progress: McpProgress) {
        let Some(sink) = self.progress.as_ref() else {
            return;
        };
        let in_flight = matches!(
            *lock_mutex(&self.phase),
            RequestPhase::Sending | RequestPhase::Awaiting
        );
        if !in_flight {
            return;
        }
        *lock_mutex(&self.deadline) = Instant::now() + self.timeout;
        // Wake the waiter so it re-reads the moved deadline.
        self.notify.notify_one();
        sink(progress);
    }

    fn admit_send(
        &self,
        deadline: Instant,
        timeout: Duration,
        cancellation: &McpCancellation,
        closed: &AtomicBool,
    ) -> bool {
        let _admission = cancellation.lock_admission();
        let mut phase = lock_mutex(&self.phase);
        if !matches!(*phase, RequestPhase::Queued) {
            return false;
        }
        if cancellation.is_cancelled() {
            *phase = RequestPhase::InterruptedBeforeSend(McpInterruption::Cancelled);
            drop(phase);
            self.notify.notify_one();
            return false;
        }
        if closed.load(Ordering::Acquire) {
            *phase = RequestPhase::InterruptedBeforeSend(McpInterruption::ConnectionClosed);
            drop(phase);
            self.notify.notify_one();
            return false;
        }
        if Instant::now() >= deadline {
            *phase = RequestPhase::InterruptedBeforeSend(McpInterruption::TimedOut(timeout));
            drop(phase);
            self.notify.notify_one();
            return false;
        }
        *phase = RequestPhase::Sending;
        true
    }

    fn mark_awaiting(&self) {
        let mut phase = lock_mutex(&self.phase);
        if matches!(*phase, RequestPhase::Sending) {
            *phase = RequestPhase::Awaiting;
        }
    }

    fn complete(&self, result: Result<Value, McpError>) -> bool {
        let _admission = self.cancellation.lock_admission();
        let mut phase = lock_mutex(&self.phase);
        if !matches!(*phase, RequestPhase::Sending | RequestPhase::Awaiting) {
            return false;
        }
        *phase = if self.cancellation.is_cancelled() {
            RequestPhase::OutcomeUncertain(McpInterruption::Cancelled)
        } else if Instant::now() >= self.deadline() {
            RequestPhase::OutcomeUncertain(McpInterruption::TimedOut(self.timeout))
        } else {
            RequestPhase::Completed(Some(result))
        };
        drop(phase);
        self.notify.notify_one();
        true
    }

    fn interrupt(&self, interruption: McpInterruption) -> InterruptedRequest {
        let mut phase = lock_mutex(&self.phase);
        match &mut *phase {
            RequestPhase::Queued => {
                *phase = RequestPhase::InterruptedBeforeSend(interruption.clone());
                drop(phase);
                self.notify.notify_one();
                InterruptedRequest::BeforeSend(interruption)
            }
            RequestPhase::Sending | RequestPhase::Awaiting => {
                *phase = RequestPhase::OutcomeUncertain(interruption.clone());
                drop(phase);
                self.notify.notify_one();
                InterruptedRequest::Uncertain(interruption)
            }
            RequestPhase::Completed(result) => {
                let result = result.take().unwrap_or(Err(McpError::Closed));
                *phase = RequestPhase::Taken;
                InterruptedRequest::Completed(result)
            }
            RequestPhase::InterruptedBeforeSend(reason) => {
                InterruptedRequest::BeforeSend(reason.clone())
            }
            RequestPhase::OutcomeUncertain(reason) => InterruptedRequest::Uncertain(reason.clone()),
            RequestPhase::Taken => InterruptedRequest::AlreadyTerminal,
        }
    }

    fn abandon(&self) -> bool {
        let mut phase = lock_mutex(&self.phase);
        let close_transport = match *phase {
            RequestPhase::Queued => {
                *phase = RequestPhase::InterruptedBeforeSend(McpInterruption::Cancelled);
                false
            }
            RequestPhase::Sending | RequestPhase::Awaiting => {
                *phase = RequestPhase::OutcomeUncertain(McpInterruption::Cancelled);
                true
            }
            RequestPhase::Completed(_)
            | RequestPhase::InterruptedBeforeSend(_)
            | RequestPhase::OutcomeUncertain(_)
            | RequestPhase::Taken => false,
        };
        drop(phase);
        self.notify.notify_one();
        close_transport
    }

    fn take_terminal(&self) -> Option<McpRequestOutcome<Value>> {
        let mut phase = lock_mutex(&self.phase);
        match &mut *phase {
            RequestPhase::Completed(result) => {
                let result = result.take().unwrap_or(Err(McpError::Closed));
                *phase = RequestPhase::Taken;
                Some(McpRequestOutcome::Completed(result))
            }
            RequestPhase::InterruptedBeforeSend(interruption) => {
                let interruption = interruption.clone();
                *phase = RequestPhase::Taken;
                Some(McpRequestOutcome::InterruptedBeforeSend {
                    interruption,
                    cleanup: McpCleanupStatus::NotRequired,
                })
            }
            RequestPhase::OutcomeUncertain(interruption) => {
                Some(McpRequestOutcome::OutcomeUncertain {
                    interruption: interruption.clone(),
                    cleanup: McpCleanupStatus::Unconfirmed,
                })
            }
            RequestPhase::Queued
            | RequestPhase::Sending
            | RequestPhase::Awaiting
            | RequestPhase::Taken => None,
        }
    }
}

struct ProcessResources {
    #[cfg(not(windows))]
    child: tokio::process::Child,
    #[cfg(unix)]
    pid: u32,
    #[cfg(windows)]
    child: std::process::Child,
    #[cfg(windows)]
    job: crate::process::windows_job::Job,
}

struct CloseControl {
    closed: AtomicBool,
    admission_gate: Mutex<()>,
    pending: PendingMap,
    resources: Mutex<Option<ProcessResources>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    cleanup: Mutex<Option<McpCleanupStatus>>,
    cleanup_started_at: Mutex<Option<Instant>>,
    cleanup_notify: Notify,
    /// Wakes the writer on close; taken (and dropped) by the first `close_once`.
    writer_wake: Mutex<Option<mpsc::Sender<OutboundMessage>>>,
    runtime: Option<tokio::runtime::Handle>,
}

struct RequestGuard {
    id: u64,
    state: Arc<RequestState>,
    close: Arc<CloseControl>,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let close_transport = self.state.abandon();
        remove_pending(&self.close.pending, self.id, &self.state);
        if close_transport {
            self.close.close_once();
        }
    }
}

impl CloseControl {
    fn close_once(self: &Arc<Self>) {
        let changed = {
            let _admission = lock_mutex(&self.admission_gate);
            if self.closed.swap(true, Ordering::AcqRel) {
                false
            } else {
                *lock_mutex(&self.cleanup) = None;
                *lock_mutex(&self.cleanup_started_at) = Some(Instant::now());
                true
            }
        };
        if !changed {
            return;
        }
        if let Some(wake) = lock_mutex(&self.writer_wake).take() {
            // A full queue still wakes the writer: it checks `closed` after
            // every message it takes.
            let _ = wake.try_send(OutboundMessage::Close);
        }
        fail_pending(&self.pending);
        let resources = lock_mutex(&self.resources).take();
        let tasks = std::mem::take(&mut *lock_mutex(&self.tasks));
        let close = Arc::clone(self);
        let runtime = self
            .runtime
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(handle) = runtime {
            drop(handle.spawn(async move {
                let confirmed = reap_transport_async(resources, tasks).await;
                *lock_mutex(&close.cleanup) = Some(if confirmed {
                    McpCleanupStatus::Confirmed
                } else {
                    McpCleanupStatus::Unconfirmed
                });
                close.cleanup_notify.notify_waiters();
            }));
        } else {
            // Fallback when dropped after the Tokio runtime has already shut down:
            // still terminate and reap the child process tree synchronously off-caller.
            std::thread::spawn(move || {
                let confirmed = reap_transport_sync_fallback(resources, tasks);
                *lock_mutex(&close.cleanup) = Some(if confirmed {
                    McpCleanupStatus::Confirmed
                } else {
                    McpCleanupStatus::Unconfirmed
                });
                close.cleanup_notify.notify_waiters();
            });
        }
    }

    async fn wait_cleanup(&self) -> McpCleanupStatus {
        if let Some(status) = *lock_mutex(&self.cleanup) {
            return status;
        }
        let remaining = lock_mutex(&self.cleanup_started_at)
            .map(|started| CLOSE_WAIT_LIMIT.saturating_sub(started.elapsed()));
        let Some(remaining) = remaining else {
            return McpCleanupStatus::NotRequired;
        };
        if remaining.is_zero() {
            return McpCleanupStatus::Unconfirmed;
        }
        let completed = tokio::time::timeout(remaining, async {
            loop {
                let notified = self.cleanup_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(status) = *lock_mutex(&self.cleanup) {
                    return status;
                }
                notified.await;
            }
        })
        .await;
        completed.unwrap_or(McpCleanupStatus::Unconfirmed)
    }
}

async fn reap_transport_async(
    resources: Option<ProcessResources>,
    mut tasks: Vec<JoinHandle<()>>,
) -> bool {
    let mut confirmed = true;
    if let Some(mut resources) = resources {
        #[cfg(windows)]
        if resources.job.terminate().is_err() {
            confirmed = false;
        }
        #[cfg(unix)]
        if crate::process::terminate_process_tree(resources.pid).is_err() {
            confirmed = false;
        }

        #[cfg(not(windows))]
        let mut exited = match tokio::time::timeout(REAPER_WAIT_LIMIT, resources.child.wait()).await
        {
            Ok(Ok(_)) => true,
            Ok(Err(_)) => {
                confirmed = false;
                false
            }
            Err(_) => false,
        };

        #[cfg(windows)]
        let mut exited = {
            let deadline = Instant::now() + REAPER_WAIT_LIMIT;
            let mut done = false;
            while Instant::now() < deadline {
                match resources.child.try_wait() {
                    Ok(Some(_)) => {
                        done = true;
                        break;
                    }
                    Ok(None) => tokio::time::sleep(Duration::from_millis(10)).await,
                    Err(_) => {
                        confirmed = false;
                        break;
                    }
                }
            }
            done
        };

        #[cfg(unix)]
        if exited {
            crate::process::live_groups::unregister(resources.pid as i32);
        }

        if !exited {
            #[cfg(not(windows))]
            {
                let _ = resources.child.start_kill();
                if matches!(
                    tokio::time::timeout(REAPER_WAIT_LIMIT, resources.child.wait()).await,
                    Ok(Ok(_))
                ) {
                    exited = true;
                    #[cfg(unix)]
                    crate::process::live_groups::unregister(resources.pid as i32);
                }
            }
            #[cfg(windows)]
            {
                let _ = resources.child.kill();
                let kill_deadline = Instant::now() + REAPER_WAIT_LIMIT;
                while Instant::now() < kill_deadline {
                    match resources.child.try_wait() {
                        Ok(Some(_)) => {
                            exited = true;
                            break;
                        }
                        Ok(None) => tokio::time::sleep(Duration::from_millis(10)).await,
                        Err(_) => break,
                    }
                }
            }
            if !exited {
                confirmed = false;
            }
        }
    } else {
        confirmed = false;
    }

    let deadline = tokio::time::Instant::now() + REAPER_WAIT_LIMIT;
    for mut task in tasks.drain(..) {
        if task.is_finished() {
            if task.await.is_err() {
                confirmed = false;
            }
            continue;
        }
        match tokio::time::timeout_at(deadline, &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => confirmed = false,
            Err(_) => {
                task.abort();
                confirmed = false;
            }
        }
    }
    confirmed
}

fn reap_transport_sync_fallback(
    resources: Option<ProcessResources>,
    tasks: Vec<JoinHandle<()>>,
) -> bool {
    let mut confirmed = true;
    for task in &tasks {
        task.abort();
    }
    if let Some(mut resources) = resources {
        #[cfg(windows)]
        if resources.job.terminate().is_err() {
            confirmed = false;
        }
        #[cfg(unix)]
        if crate::process::terminate_process_tree(resources.pid).is_err() {
            confirmed = false;
        }

        let deadline = Instant::now() + REAPER_WAIT_LIMIT;
        let mut exited = false;
        while Instant::now() < deadline {
            match resources.child.try_wait() {
                Ok(Some(_)) => {
                    exited = true;
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => {
                    confirmed = false;
                    break;
                }
            }
        }
        #[cfg(unix)]
        if exited {
            crate::process::live_groups::unregister(resources.pid as i32);
        }
        if !exited {
            #[cfg(not(windows))]
            let _ = resources.child.start_kill();
            #[cfg(windows)]
            let _ = resources.child.kill();
            let kill_deadline = Instant::now() + REAPER_WAIT_LIMIT;
            while Instant::now() < kill_deadline {
                match resources.child.try_wait() {
                    Ok(Some(_)) => {
                        exited = true;
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
            #[cfg(unix)]
            if exited {
                crate::process::live_groups::unregister(resources.pid as i32);
            }
            if !exited {
                confirmed = false;
            }
        }
    } else {
        confirmed = false;
    }
    confirmed
}

/// Newline-delimited JSON-RPC over a child process' stdio pipes. One async
/// writer task owns stdin (FIFO ordering), one async reader task demultiplexes
/// by id, one async task keeps a bounded stderr tail for diagnostics. Dropping
/// the connection terminates the whole process tree (Job Object on Windows,
/// process group kill elsewhere).
pub(crate) struct StdioConnection {
    outbound: mpsc::Sender<OutboundMessage>,
    close: Arc<CloseControl>,
    next_id: AtomicU64,
    context: Arc<ClientContext>,
    stderr_tail: Arc<Mutex<VecDeque<u8>>>,
    stdout_noise: Arc<Mutex<String>>,
    timeout: Duration,
}

/// Shared dedicated async I/O runtime for all stdio MCP child processes.
/// Using one long-lived runtime avoids spawning 3 OS threads + a 4-thread
/// `Barrier` per MCP server while ensuring warm connections outlive ephemeral
/// caller runtimes (e.g. `Runtime::new().block_on(...)` across turns).
fn mcp_io_runtime() -> Result<&'static tokio::runtime::Runtime, McpError> {
    static RUNTIME: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    match RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("slim-mcp-io")
            .enable_all()
            .build()
            .map_err(|error| error.to_string())
    }) {
        Ok(rt) => Ok(rt),
        Err(message) => Err(McpError::Protocol(format!(
            "failed to start MCP stdio async runtime: {message}"
        ))),
    }
}

impl StdioConnection {
    pub(crate) fn spawn(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: &Path,
        timeout: Duration,
        resolver: &ExecutableResolver,
        context: Arc<ClientContext>,
    ) -> Result<Arc<Self>, McpError> {
        let runtime = mcp_io_runtime()?.handle().clone();
        // `./server` and `bin/server` are relative to the server's working
        // directory, where the child runs, not to wherever Slim was started.
        let relative = Path::new(command);
        let lookup = if relative.is_relative() && relative.components().count() > 1 {
            cwd.join(relative)
        } else {
            relative.to_path_buf()
        };
        let program = resolver.resolve(&lookup)?.ok_or_else(|| {
            McpError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("executable not found: {command}"),
            ))
        })?;

        #[cfg(not(windows))]
        let (resources, stdin, stdout, stderr) = {
            let _reactor_guard = runtime.enter();
            let mut process = tokio::process::Command::new(program);
            process
                .args(args)
                .current_dir(cwd)
                .envs(env)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(unix)]
            process.process_group(0);
            let mut child = process.spawn()?;
            #[cfg(unix)]
            let pid = child.id().ok_or_else(|| {
                McpError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "mcp stdio child pid unavailable",
                ))
            })?;
            let stdin = child.stdin.take().ok_or_else(|| {
                McpError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "mcp stdio stdin unavailable",
                ))
            })?;
            let stdout = child.stdout.take().ok_or_else(|| {
                McpError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "mcp stdio stdout unavailable",
                ))
            })?;
            let stderr = child.stderr.take().ok_or_else(|| {
                McpError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "mcp stdio stderr unavailable",
                ))
            })?;
            // Like tool children, the server's group must not outlive Slim when a
            // terminating signal skips destructors; the reaper unregisters it.
            #[cfg(unix)]
            crate::process::live_groups::register(pid as i32);
            (
                ProcessResources {
                    child,
                    #[cfg(unix)]
                    pid,
                },
                stdin,
                stdout,
                stderr,
            )
        };

        #[cfg(windows)]
        let (resources, stdin, stdout, stderr) = {
            let mut process = std::process::Command::new(program);
            process
                .args(args)
                .current_dir(cwd)
                .envs(env)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let (mut child, job) = crate::process::windows_job::Job::spawn(&mut process)?;
            let stdin = child.stdin.take().ok_or_else(|| {
                McpError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "mcp stdio stdin unavailable",
                ))
            })?;
            let stdout = child.stdout.take().ok_or_else(|| {
                McpError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "mcp stdio stdout unavailable",
                ))
            })?;
            let stderr = child.stderr.take().ok_or_else(|| {
                McpError::Io(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "mcp stdio stderr unavailable",
                ))
            })?;
            (ProcessResources { child, job }, stdin, stdout, stderr)
        };

        let (outbound_tx, outbound_rx) = mpsc::channel::<OutboundMessage>(OUTBOUND_QUEUE_CAPACITY);
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let close = Arc::new(CloseControl {
            closed: AtomicBool::new(false),
            admission_gate: Mutex::new(()),
            pending,
            resources: Mutex::new(Some(resources)),
            tasks: Mutex::new(Vec::new()),
            cleanup: Mutex::new(Some(McpCleanupStatus::NotRequired)),
            cleanup_started_at: Mutex::new(None),
            cleanup_notify: Notify::new(),
            writer_wake: Mutex::new(Some(outbound_tx.clone())),
            runtime: Some(runtime.clone()),
        });
        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        let stdout_noise = Arc::new(Mutex::new(String::new()));

        #[cfg(not(windows))]
        let tasks = vec![
            spawn_writer(&runtime, stdin, outbound_rx, Arc::clone(&close)),
            spawn_reader(
                &runtime,
                stdout,
                Arc::clone(&close),
                Arc::clone(&context),
                Arc::clone(&stdout_noise),
                outbound_tx.clone(),
            ),
            spawn_stderr_reader(&runtime, stderr, Arc::clone(&stderr_tail)),
        ];

        #[cfg(windows)]
        let tasks = vec![
            spawn_blocking_writer(&runtime, stdin, outbound_rx, Arc::clone(&close)),
            spawn_blocking_reader(
                &runtime,
                stdout,
                Arc::clone(&close),
                Arc::clone(&context),
                Arc::clone(&stdout_noise),
                outbound_tx.clone(),
            ),
            spawn_blocking_stderr_reader(&runtime, stderr, Arc::clone(&stderr_tail)),
        ];

        let abandoned = {
            let mut slot = lock_mutex(&close.tasks);
            if close.closed.load(Ordering::Acquire) {
                tasks
            } else {
                *slot = tasks;
                Vec::new()
            }
        };
        for task in abandoned {
            task.abort();
        }

        Ok(Arc::new(Self {
            outbound: outbound_tx,
            close,
            next_id: AtomicU64::new(1),
            context,
            stderr_tail,
            stdout_noise,
            timeout,
        }))
    }

    /// Last bytes the child wrote to stderr; attached to transport errors so
    /// a server crash surfaces its own diagnostic instead of a bare "closed".
    fn stderr_tail_text(&self) -> String {
        let tail = lock_mutex(&self.stderr_tail);
        String::from_utf8_lossy(&tail.iter().copied().collect::<Vec<_>>())
            .trim()
            .to_owned()
    }

    fn closed_error(&self) -> McpError {
        let tail = self.stderr_tail_text();
        if !tail.is_empty() {
            return McpError::Protocol(format!("connection closed; stderr: {tail}"));
        }
        let noise = lock_mutex(&self.stdout_noise).clone();
        if noise.is_empty() {
            McpError::Closed
        } else {
            McpError::Protocol(format!("connection closed; stdout noise: {noise}"))
        }
    }

    async fn request_inner(
        &self,
        method: &str,
        mut params: Value,
        cancellation: McpCancellation,
        progress: Option<McpProgressSink>,
    ) -> McpRequestOutcome<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let deadline = Instant::now() + self.timeout;
        if progress.is_some() {
            // The request id doubles as the progress token: it is unique per
            // connection and lets the reader find the pending request.
            attach_progress_token(&mut params, id);
        }
        let state = Arc::new(
            RequestState::new(deadline, self.timeout, cancellation.clone()).with_progress(progress),
        );
        {
            let mut pending = lock_mutex(&self.close.pending);
            if self.close.closed.load(Ordering::Acquire) {
                return McpRequestOutcome::Completed(Err(self.closed_error()));
            }
            pending.insert(id, Arc::clone(&state));
        }
        let guard = RequestGuard {
            id,
            state: Arc::clone(&state),
            close: Arc::clone(&self.close),
        };
        let envelope = RequestEnvelope {
            id,
            deadline,
            timeout: self.timeout,
            message: json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
            state: Arc::clone(&state),
            cancellation: cancellation.clone(),
        };
        if let Err(error) = self.outbound.try_send(OutboundMessage::Request(envelope)) {
            let interruption = state.interrupt(McpInterruption::ConnectionClosed);
            remove_pending(&self.close.pending, id, &state);
            drop(guard);
            return match error {
                mpsc::error::TrySendError::Full(_) => McpRequestOutcome::Completed(Err(
                    McpError::Protocol("outbound queue full".into()),
                )),
                mpsc::error::TrySendError::Closed(_) => match interruption {
                    InterruptedRequest::BeforeSend(_) | InterruptedRequest::AlreadyTerminal => {
                        McpRequestOutcome::Completed(Err(self.closed_error()))
                    }
                    InterruptedRequest::Completed(result) => McpRequestOutcome::Completed(result),
                    InterruptedRequest::Uncertain(reason) => McpRequestOutcome::OutcomeUncertain {
                        interruption: reason,
                        cleanup: McpCleanupStatus::Unconfirmed,
                    },
                },
            };
        }

        loop {
            let notified = state.notify.notified();
            if let Some(outcome) = state.take_terminal() {
                let outcome = match outcome {
                    McpRequestOutcome::OutcomeUncertain { interruption, .. } => {
                        self.close.close_once();
                        McpRequestOutcome::OutcomeUncertain {
                            interruption,
                            cleanup: self.close.wait_cleanup().await,
                        }
                    }
                    outcome => outcome,
                };
                drop(guard);
                return outcome;
            }
            if cancellation.is_cancelled() {
                let outcome = self
                    .interrupt_request(&state, id, method, McpInterruption::Cancelled)
                    .await;
                drop(guard);
                return outcome;
            }
            // Progress notifications move the deadline forward.
            let deadline = state.deadline();
            if Instant::now() >= deadline {
                let outcome = self
                    .interrupt_request(&state, id, method, McpInterruption::TimedOut(self.timeout))
                    .await;
                drop(guard);
                return outcome;
            }
            tokio::select! {
                _ = cancellation.cancelled() => {},
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {},
                _ = notified => {},
            }
        }
    }

    /// Best-effort `notifications/cancelled` for a request the server may
    /// already be executing. It is written before the transport is closed so
    /// a well-behaved server can stop the work; the wait is bounded because
    /// the server may not be reading its stdin at all.
    async fn send_cancelled(&self, id: u64, interruption: &McpInterruption) {
        if self.close.closed.load(Ordering::Acquire) {
            return;
        }
        let reason = match interruption {
            McpInterruption::Cancelled => "Request cancelled by client",
            McpInterruption::TimedOut(_) => "Request timed out",
            McpInterruption::ConnectionClosed => return,
        };
        let (written_tx, written_rx) = tokio::sync::oneshot::channel();
        let message = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": id, "reason": reason},
        });
        if self
            .outbound
            .try_send(OutboundMessage::Flushed(message, written_tx))
            .is_err()
        {
            return;
        }
        if matches!(
            tokio::time::timeout(CANCEL_FLUSH_WAIT, written_rx).await,
            Ok(Ok(()))
        ) {
            tokio::time::sleep(CANCEL_READ_GRACE).await;
        }
    }

    async fn interrupt_request(
        &self,
        state: &Arc<RequestState>,
        id: u64,
        method: &str,
        interruption: McpInterruption,
    ) -> McpRequestOutcome<Value> {
        match state.interrupt(interruption) {
            InterruptedRequest::Completed(result) => McpRequestOutcome::Completed(result),
            InterruptedRequest::BeforeSend(interruption) => {
                remove_pending(&self.close.pending, id, state);
                McpRequestOutcome::InterruptedBeforeSend {
                    interruption,
                    cleanup: McpCleanupStatus::NotRequired,
                }
            }
            InterruptedRequest::Uncertain(interruption) => {
                remove_pending(&self.close.pending, id, state);
                // The spec forbids cancelling `initialize`.
                if method != "initialize" {
                    self.send_cancelled(id, &interruption).await;
                }
                self.close.close_once();
                McpRequestOutcome::OutcomeUncertain {
                    interruption,
                    cleanup: self.close.wait_cleanup().await,
                }
            }
            InterruptedRequest::AlreadyTerminal => {
                McpRequestOutcome::Completed(Err(McpError::Closed))
            }
        }
    }
}

#[async_trait::async_trait]
impl McpConnection for StdioConnection {
    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        self.request_inner(method, params, McpCancellation::new(), None)
            .await
            .into_result()
    }

    async fn request_cancellable(
        &self,
        method: &str,
        params: Value,
        cancellation: McpCancellation,
    ) -> McpRequestOutcome<Value> {
        self.request_inner(method, params, cancellation, None).await
    }

    async fn request_with_progress(
        &self,
        method: &str,
        params: Value,
        cancellation: McpCancellation,
        progress: Option<McpProgressSink>,
    ) -> McpRequestOutcome<Value> {
        self.request_inner(method, params, cancellation, progress)
            .await
    }

    async fn notify(&self, method: &str, params: Value) {
        if self.close.closed.load(Ordering::Acquire) {
            return;
        }
        let _ = self.outbound.try_send(OutboundMessage::Notification(
            json!({"jsonrpc": "2.0", "method": method, "params": params}),
        ));
    }

    fn is_closed(&self) -> bool {
        self.close.closed.load(Ordering::Acquire)
    }

    async fn close_for_cleanup(&self) -> McpCleanupStatus {
        self.close.close_once();
        self.close.wait_cleanup().await
    }

    async fn closed_reason(&self) -> Option<McpError> {
        // stderr is drained on its own thread: give it a moment to catch up
        // with a process that has just exited (it is what explains a crash;
        // stdout noise is a fallback and is already read in order).
        let deadline = Instant::now() + DIAGNOSTIC_GRACE;
        while self.stderr_tail_text().is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Some(self.closed_error())
    }

    fn take_tools_stale(&self) -> bool {
        self.context.take_tools_stale()
    }

    fn mark_tools_stale(&self) {
        self.context.mark_tools_stale();
    }

    fn take_resources_stale(&self) -> bool {
        self.context.take_resources_stale()
    }
}

impl Drop for StdioConnection {
    fn drop(&mut self) {
        self.close.close_once();
    }
}

fn spawn_writer<W: AsyncWrite + Unpin + Send + 'static>(
    runtime: &tokio::runtime::Handle,
    mut stdin: W,
    mut outbound_rx: mpsc::Receiver<OutboundMessage>,
    close: Arc<CloseControl>,
) -> JoinHandle<()> {
    runtime.spawn(async move {
        // One buffer per writer: message plus newline go out in a single write.
        let mut frame = Vec::with_capacity(4096);
        loop {
            // Suspends without polling: `close_once` sends `Close`, and dropping
            // every sender disconnects.
            let message = match outbound_rx.recv().await {
                Some(OutboundMessage::Close) | None => break,
                Some(message) => message,
            };
            if close.closed.load(Ordering::Acquire) {
                break;
            }
            let mut written_ack = None;
            let (message, request) = match message {
                OutboundMessage::Request(envelope) => {
                    let admitted = {
                        let _admission = lock_mutex(&close.admission_gate);
                        envelope.state.admit_send(
                            envelope.deadline,
                            envelope.timeout,
                            &envelope.cancellation,
                            &close.closed,
                        )
                    };
                    if !admitted {
                        remove_pending(&close.pending, envelope.id, &envelope.state);
                        continue;
                    }
                    (envelope.message, Some(envelope.state))
                }
                OutboundMessage::Notification(message) => (message, None),
                OutboundMessage::Flushed(message, ack) => {
                    written_ack = Some(ack);
                    (message, None)
                }
                OutboundMessage::Close => break,
            };
            frame.clear();
            if serde_json::to_writer(&mut frame, &message).is_err() {
                close.close_once();
                break;
            }
            frame.push(b'\n');
            let failed = stdin.write_all(&frame).await.is_err() || stdin.flush().await.is_err();
            if frame.capacity() > MAX_RETAINED_FRAME {
                frame = Vec::with_capacity(4096);
            }
            if failed {
                close.close_once();
                break;
            }
            if let Some(request) = request {
                request.mark_awaiting();
            }
            if let Some(ack) = written_ack {
                let _ = ack.send(());
            }
        }
        close.close_once();
    })
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(
    runtime: &tokio::runtime::Handle,
    mut stdout: R,
    close: Arc<CloseControl>,
    context: Arc<ClientContext>,
    stdout_noise: Arc<Mutex<String>>,
    outbound: mpsc::Sender<OutboundMessage>,
) -> JoinHandle<()> {
    runtime.spawn(async move {
        let mut framer = JsonLineFramer::default();
        let mut chunk = vec![0u8; READ_CHUNK_BYTES];
        loop {
            let read = match stdout.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            // Only the bytes that extend the pending line count against the
            // cap; what follows its newline starts another message.
            let extends = chunk[..read]
                .iter()
                .position(|byte| *byte == b'\n')
                .unwrap_or(read);
            if framer.pending_bytes() + extends > MAX_MESSAGE_BYTES {
                break;
            }
            for line in framer.push(&chunk[..read]) {
                match line {
                    FramedLine::Message(message) => {
                        dispatch_inbound(message, &close.pending, &context, &outbound);
                    }
                    FramedLine::Noise(noise) => {
                        *lock_mutex(&stdout_noise) = noise;
                    }
                }
            }
        }
        close.close_once();
    })
}

#[cfg(windows)]
fn spawn_blocking_writer(
    runtime: &tokio::runtime::Handle,
    mut stdin: std::process::ChildStdin,
    mut outbound_rx: mpsc::Receiver<OutboundMessage>,
    close: Arc<CloseControl>,
) -> JoinHandle<()> {
    use std::io::Write;
    runtime.spawn_blocking(move || {
        let mut frame = Vec::with_capacity(4096);
        loop {
            let message = match outbound_rx.blocking_recv() {
                Some(OutboundMessage::Close) | None => break,
                Some(message) => message,
            };
            if close.closed.load(Ordering::Acquire) {
                break;
            }
            let mut written_ack = None;
            let (message, request) = match message {
                OutboundMessage::Request(envelope) => {
                    let admitted = {
                        let _admission = lock_mutex(&close.admission_gate);
                        envelope.state.admit_send(
                            envelope.deadline,
                            envelope.timeout,
                            &envelope.cancellation,
                            &close.closed,
                        )
                    };
                    if !admitted {
                        remove_pending(&close.pending, envelope.id, &envelope.state);
                        continue;
                    }
                    (envelope.message, Some(envelope.state))
                }
                OutboundMessage::Notification(message) => (message, None),
                OutboundMessage::Flushed(message, ack) => {
                    written_ack = Some(ack);
                    (message, None)
                }
                OutboundMessage::Close => break,
            };
            frame.clear();
            if serde_json::to_writer(&mut frame, &message).is_err() {
                close.close_once();
                break;
            }
            frame.push(b'\n');
            let failed = stdin.write_all(&frame).and_then(|_| stdin.flush()).is_err();
            if frame.capacity() > MAX_RETAINED_FRAME {
                frame = Vec::with_capacity(4096);
            }
            if failed {
                close.close_once();
                break;
            }
            if let Some(request) = request {
                request.mark_awaiting();
            }
            if let Some(ack) = written_ack {
                let _ = ack.send(());
            }
        }
        close.close_once();
    })
}

#[cfg(windows)]
fn spawn_blocking_reader(
    runtime: &tokio::runtime::Handle,
    mut stdout: std::process::ChildStdout,
    close: Arc<CloseControl>,
    context: Arc<ClientContext>,
    stdout_noise: Arc<Mutex<String>>,
    outbound: mpsc::Sender<OutboundMessage>,
) -> JoinHandle<()> {
    use std::io::Read;
    runtime.spawn_blocking(move || {
        let mut framer = JsonLineFramer::default();
        let mut chunk = vec![0u8; READ_CHUNK_BYTES];
        loop {
            let read = match stdout.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            let extends = chunk[..read]
                .iter()
                .position(|byte| *byte == b'\n')
                .unwrap_or(read);
            if framer.pending_bytes() + extends > MAX_MESSAGE_BYTES {
                break;
            }
            for line in framer.push(&chunk[..read]) {
                match line {
                    FramedLine::Message(message) => {
                        dispatch_inbound(message, &close.pending, &context, &outbound);
                    }
                    FramedLine::Noise(noise) => {
                        *lock_mutex(&stdout_noise) = noise;
                    }
                }
            }
        }
        close.close_once();
    })
}

#[cfg(windows)]
fn spawn_blocking_stderr_reader(
    runtime: &tokio::runtime::Handle,
    mut stderr: std::process::ChildStderr,
    tail: Arc<Mutex<VecDeque<u8>>>,
) -> JoinHandle<()> {
    use std::io::Read;
    runtime.spawn_blocking(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(read) = stderr.read(&mut chunk) {
            if read == 0 {
                break;
            }
            let mut tail = lock_mutex(&tail);
            tail.extend(&chunk[..read]);
            let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
            if excess > 0 {
                tail.drain(..excess);
            }
        }
    })
}

/// Adds `_meta.progressToken` to request params, keeping any existing
/// `_meta` members.
fn attach_progress_token(params: &mut Value, token: u64) {
    if params.is_null() {
        *params = json!({});
    }
    let Some(params) = params.as_object_mut() else {
        return;
    };
    let meta = params.entry("_meta").or_insert_with(|| json!({}));
    if let Some(meta) = meta.as_object_mut() {
        meta.insert("progressToken".to_owned(), json!(token));
    }
}

fn dispatch_inbound(
    mut message: Value,
    pending: &PendingMap,
    context: &Arc<ClientContext>,
    outbound: &mpsc::Sender<OutboundMessage>,
) {
    if let Some(id) = message.get("id") {
        if let Some(method) = message.get("method") {
            // Server-to-client request: `ping` and `roots/list` are served;
            // sampling, elicitation, etc. get MethodNotFound so servers fail
            // fast. `id` is echoed verbatim — JSON-RPC allows string ids too.
            let _ = outbound.try_send(OutboundMessage::Notification(
                context.answer_request(id, method.as_str().unwrap_or_default()),
            ));
            return;
        }
        let Some(id) = id.as_u64() else {
            return;
        };
        let state = lock_mutex(pending).remove(&id);
        if let Some(state) = state {
            let result = if let Some(error) = message.get("error").filter(|error| !error.is_null())
            {
                Err(McpError::Server {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: crate::mcp::spec::bounded_server_text(
                        error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown server error"),
                    ),
                })
            } else if let Some(result) = message.get_mut("result") {
                Ok(result.take())
            } else {
                Err(McpError::Protocol(
                    "response has neither result nor error".into(),
                ))
            };
            state.complete(result);
        }
        return;
    }
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return;
    };
    let params = message.get("params").unwrap_or(&Value::Null);
    if method == "notifications/progress" {
        if let Some((token, progress)) = parse_progress(params) {
            let state = lock_mutex(pending).get(&token).cloned();
            if let Some(state) = state {
                state.on_progress(progress);
            }
        }
        return;
    }
    context.on_notification(method, params);
}

fn spawn_stderr_reader<R: AsyncRead + Unpin + Send + 'static>(
    runtime: &tokio::runtime::Handle,
    mut stderr: R,
    tail: Arc<Mutex<VecDeque<u8>>>,
) -> JoinHandle<()> {
    runtime.spawn(async move {
        let mut chunk = [0u8; 4096];
        while let Ok(read) = stderr.read(&mut chunk).await {
            if read == 0 {
                break;
            }
            let mut tail = lock_mutex(&tail);
            tail.extend(&chunk[..read]);
            let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
            if excess > 0 {
                tail.drain(..excess);
            }
        }
    })
}

/// Invalidates every waiter without retaining the pending-map lock while
/// notifying request states. Sent requests become explicitly uncertain.
fn fail_pending(pending: &PendingMap) {
    let requests = std::mem::take(&mut *lock_mutex(pending));
    for request in requests.into_values() {
        request.interrupt(McpInterruption::ConnectionClosed);
    }
}

fn remove_pending(pending: &PendingMap, id: u64, expected: &Arc<RequestState>) {
    let mut pending = lock_mutex(pending);
    if pending
        .get(&id)
        .is_some_and(|current| Arc::ptr_eq(current, expected))
    {
        pending.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    fn request_state(timeout: Duration, cancellation: McpCancellation) -> Arc<RequestState> {
        Arc::new(RequestState::new(
            Instant::now() + timeout,
            timeout,
            cancellation,
        ))
    }

    fn close_control(pending: PendingMap) -> Arc<CloseControl> {
        Arc::new(CloseControl {
            closed: AtomicBool::new(false),
            admission_gate: Mutex::new(()),
            pending,
            resources: Mutex::new(None),
            tasks: Mutex::new(Vec::new()),
            cleanup: Mutex::new(Some(McpCleanupStatus::NotRequired)),
            cleanup_started_at: Mutex::new(None),
            cleanup_notify: Notify::new(),
            writer_wake: Mutex::new(None),
            runtime: tokio::runtime::Handle::try_current().ok(),
        })
    }

    fn connection(
        outbound: mpsc::Sender<OutboundMessage>,
        close: Arc<CloseControl>,
        timeout: Duration,
    ) -> StdioConnection {
        StdioConnection {
            outbound,
            close,
            next_id: AtomicU64::new(1),
            context: ClientContext::detached(),
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            stdout_noise: Arc::new(Mutex::new(String::new())),
            timeout,
        }
    }

    #[derive(Clone, Default)]
    struct RecordingWriter(Arc<Mutex<Vec<u8>>>);

    impl AsyncWrite for RecordingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            lock_mutex(&self.0).extend_from_slice(bytes);
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    struct BlockingWriter {
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        release: Option<tokio::sync::oneshot::Receiver<()>>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl AsyncWrite for BlockingWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            if let Some(release) = self.release.as_mut() {
                match Pin::new(release).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(())) => {
                        self.release = None;
                    }
                    Poll::Ready(Err(_)) => {
                        return Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "write-release sender dropped",
                        )));
                    }
                }
            }
            lock_mutex(&self.written).extend_from_slice(bytes);
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn cancellation_while_writer_is_held_prevents_admission_and_write() {
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let close = close_control(Arc::clone(&pending));
        let cancellation = McpCancellation::new();
        let timeout = Duration::from_secs(10);
        let state = request_state(timeout, cancellation.clone());
        lock_mutex(&pending).insert(1, Arc::clone(&state));
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (outbound, receiver) = mpsc::channel(1);
        outbound
            .try_send(OutboundMessage::Request(RequestEnvelope {
                id: 1,
                deadline: Instant::now() + Duration::from_secs(10),
                timeout: Duration::from_secs(10),
                message: json!({"jsonrpc":"2.0","id":1,"method":"tools/call"}),
                state: Arc::clone(&state),
                cancellation: cancellation.clone(),
            }))
            .expect("queue request before writer polls");

        cancellation.cancel();
        let writer = spawn_writer(
            &tokio::runtime::Handle::current(),
            RecordingWriter(Arc::clone(&bytes)),
            receiver,
            Arc::clone(&close),
        );
        drop(outbound);
        writer.await.expect("writer exits after queue disconnect");

        assert!(lock_mutex(&bytes).is_empty());
        assert!(lock_mutex(&pending).is_empty());
        assert!(matches!(
            state.take_terminal(),
            Some(McpRequestOutcome::InterruptedBeforeSend {
                interruption: McpInterruption::Cancelled,
                cleanup: McpCleanupStatus::NotRequired,
            })
        ));
    }

    #[tokio::test]
    async fn queued_request_expiring_while_notification_write_is_blocked_is_discarded() {
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let close = close_control(Arc::clone(&pending));
        let timeout = Duration::from_secs(7);
        let cancellation = McpCancellation::new();
        let deadline = Instant::now() + Duration::from_millis(200);
        let state = Arc::new(RequestState::new(deadline, timeout, cancellation.clone()));
        lock_mutex(&pending).insert(2, Arc::clone(&state));
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (outbound, receiver) = mpsc::channel(2);
        let writer = spawn_writer(
            &tokio::runtime::Handle::current(),
            BlockingWriter {
                entered: Some(entered_tx),
                release: Some(release_rx),
                written: Arc::clone(&bytes),
            },
            receiver,
            Arc::clone(&close),
        );
        let notification = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        outbound
            .try_send(OutboundMessage::Notification(notification.clone()))
            .expect("queue notification before the request");
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .expect("writer entered within timeout")
            .expect("writer is blocked while writing the notification");
        outbound
            .try_send(OutboundMessage::Request(RequestEnvelope {
                id: 2,
                deadline,
                timeout,
                message: json!({"jsonrpc":"2.0","id":2,"method":"delayed"}),
                state: Arc::clone(&state),
                cancellation,
            }))
            .expect("queue request with a future absolute deadline");

        let until_deadline = deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(until_deadline + Duration::from_millis(15)).await;
        release_tx.send(()).expect("release notification write");
        drop(outbound);
        writer
            .await
            .expect("writer exits after draining the expired request");

        let mut expected = serde_json::to_vec(&notification).expect("serialize notification");
        expected.push(b'\n');
        assert_eq!(
            *lock_mutex(&bytes),
            expected,
            "only the notification should reach the writer"
        );
        assert!(lock_mutex(&pending).is_empty());
        assert!(matches!(
            state.take_terminal(),
            Some(McpRequestOutcome::InterruptedBeforeSend {
                interruption: McpInterruption::TimedOut(timeout),
                cleanup: McpCleanupStatus::NotRequired,
            }) if timeout == Duration::from_secs(7)
        ));
    }

    #[tokio::test]
    async fn queued_cancellation_batch_returns_pending_and_writer_queue_to_baseline() {
        const CANCELLED_REQUESTS: usize = 8;

        let pending = Arc::new(Mutex::new(HashMap::new()));
        let close = close_control(Arc::clone(&pending));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (outbound, receiver) = mpsc::channel(CANCELLED_REQUESTS + 1);
        let written = Arc::new(Mutex::new(Vec::new()));
        let writer = spawn_writer(
            &tokio::runtime::Handle::current(),
            BlockingWriter {
                entered: Some(entered_tx),
                release: Some(release_rx),
                written: Arc::clone(&written),
            },
            receiver,
            Arc::clone(&close),
        );
        let notification = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        outbound
            .try_send(OutboundMessage::Notification(notification.clone()))
            .expect("queue notification to hold writer");
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .expect("writer entered within timeout")
            .expect("writer is blocked in notification write");

        let mut requests = Vec::with_capacity(CANCELLED_REQUESTS);
        for offset in 0..CANCELLED_REQUESTS {
            let id = 100 + offset as u64;
            let cancellation = McpCancellation::new();
            let timeout = Duration::from_secs(10);
            let state = request_state(timeout, cancellation.clone());
            lock_mutex(&pending).insert(id, Arc::clone(&state));
            outbound
                .try_send(OutboundMessage::Request(RequestEnvelope {
                    id,
                    deadline: Instant::now() + timeout,
                    timeout,
                    message: json!({"jsonrpc":"2.0","id":id,"method":"tools/call"}),
                    state: Arc::clone(&state),
                    cancellation: cancellation.clone(),
                }))
                .expect("bounded queue has room for the fixed batch");
            requests.push((id, state, cancellation));
        }
        assert_eq!(lock_mutex(&pending).len(), CANCELLED_REQUESTS);

        for (id, state, cancellation) in &requests {
            cancellation.cancel();
            assert!(matches!(
                state.interrupt(McpInterruption::Cancelled),
                InterruptedRequest::BeforeSend(McpInterruption::Cancelled)
            ));
            remove_pending(&pending, *id, state);
        }
        assert!(lock_mutex(&pending).is_empty());

        release_tx.send(()).expect("release notification write");
        drop(outbound);
        writer
            .await
            .expect("writer task is joined after queue drains");

        let mut expected = serde_json::to_vec(&notification).expect("serialize notification");
        expected.push(b'\n');
        assert_eq!(
            *lock_mutex(&written),
            expected,
            "cancelled requests must not be written"
        );
        assert!(lock_mutex(&pending).is_empty());
        for (_, state, _) in &requests {
            assert!(matches!(
                state.take_terminal(),
                Some(McpRequestOutcome::InterruptedBeforeSend {
                    interruption: McpInterruption::Cancelled,
                    cleanup: McpCleanupStatus::NotRequired,
                })
            ));
        }
    }

    #[tokio::test]
    async fn cancellation_after_sending_admission_is_outcome_uncertain() {
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let close = close_control(Arc::clone(&pending));
        let cancellation = McpCancellation::new();
        let timeout = Duration::from_secs(10);
        let state = request_state(timeout, cancellation.clone());
        lock_mutex(&pending).insert(3, Arc::clone(&state));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (outbound, receiver) = mpsc::channel(1);
        let writer = spawn_writer(
            &tokio::runtime::Handle::current(),
            BlockingWriter {
                entered: Some(entered_tx),
                release: Some(release_rx),
                written: Arc::new(Mutex::new(Vec::new())),
            },
            receiver,
            Arc::clone(&close),
        );
        outbound
            .try_send(OutboundMessage::Request(RequestEnvelope {
                id: 3,
                deadline: Instant::now() + Duration::from_secs(10),
                timeout: Duration::from_secs(10),
                message: json!({"jsonrpc":"2.0","id":3,"method":"tools/call"}),
                state: Arc::clone(&state),
                cancellation: cancellation.clone(),
            }))
            .expect("queue request before writer admission");
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .expect("writer entered within timeout")
            .expect("writer crossed admission and entered write");

        let phase = lock_mutex(&state.phase);
        assert!(matches!(&*phase, RequestPhase::Sending));
        drop(phase);
        cancellation.cancel();
        assert!(matches!(
            state.interrupt(McpInterruption::Cancelled),
            InterruptedRequest::Uncertain(McpInterruption::Cancelled)
        ));

        release_tx.send(()).expect("release blocked writer");
        drop(outbound);
        writer.await.expect("writer exits after queue disconnect");
        assert!(matches!(
            state.take_terminal(),
            Some(McpRequestOutcome::OutcomeUncertain {
                interruption: McpInterruption::Cancelled,
                cleanup: McpCleanupStatus::Unconfirmed,
            })
        ));
    }

    #[test]
    fn cancellation_after_response_preserves_completed_result() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let cancellation = McpCancellation::new();
        let timeout = Duration::from_secs(10);
        let state = request_state(timeout, cancellation.clone());
        assert!(state.admit_send(
            Instant::now() + timeout,
            timeout,
            &cancellation,
            &AtomicBool::new(false),
        ));
        state.mark_awaiting();
        lock_mutex(&pending).insert(7, Arc::clone(&state));

        dispatch_inbound(
            json!({"jsonrpc":"2.0","id":7,"result":{"ok":true}}),
            &pending,
            &ClientContext::detached(),
            &mpsc::channel(1).0,
        );
        cancellation.cancel();

        assert!(matches!(
            state.interrupt(McpInterruption::Cancelled),
            InterruptedRequest::Completed(Ok(value)) if value == json!({"ok":true})
        ));
    }

    #[test]
    fn cancellation_before_response_wins_over_late_inbound_result() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let cancellation = McpCancellation::new();
        let timeout = Duration::from_secs(10);
        let state = request_state(timeout, cancellation.clone());
        assert!(state.admit_send(
            Instant::now() + timeout,
            timeout,
            &cancellation,
            &AtomicBool::new(false),
        ));
        state.mark_awaiting();
        lock_mutex(&pending).insert(8, Arc::clone(&state));

        cancellation.cancel();
        dispatch_inbound(
            json!({"jsonrpc":"2.0","id":8,"result":{"late":true}}),
            &pending,
            &ClientContext::detached(),
            &mpsc::channel(1).0,
        );

        assert!(lock_mutex(&pending).is_empty());
        assert!(matches!(
            state.take_terminal(),
            Some(McpRequestOutcome::OutcomeUncertain {
                interruption: McpInterruption::Cancelled,
                cleanup: McpCleanupStatus::Unconfirmed,
            })
        ));
    }

    #[test]
    fn response_for_old_id_does_not_complete_new_pending_request() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let timeout = Duration::from_secs(10);
        let new_state = request_state(timeout, McpCancellation::new());
        assert!(new_state.admit_send(
            Instant::now() + timeout,
            timeout,
            &new_state.cancellation,
            &AtomicBool::new(false),
        ));
        new_state.mark_awaiting();
        lock_mutex(&pending).insert(12, Arc::clone(&new_state));
        let context = ClientContext::detached();
        let (outbound, _receiver) = mpsc::channel(1);

        dispatch_inbound(
            json!({"jsonrpc":"2.0","id":11,"result":{"old":true}}),
            &pending,
            &context,
            &outbound,
        );

        let phase = lock_mutex(&new_state.phase);
        assert!(matches!(&*phase, RequestPhase::Awaiting));
        drop(phase);
        assert!(lock_mutex(&pending)
            .get(&12)
            .is_some_and(|state| Arc::ptr_eq(state, &new_state)));
        assert!(new_state.take_terminal().is_none());

        dispatch_inbound(
            json!({"jsonrpc":"2.0","id":12,"result":{"new":true}}),
            &pending,
            &context,
            &outbound,
        );
        assert!(matches!(
            new_state.take_terminal(),
            Some(McpRequestOutcome::Completed(Ok(value))) if value == json!({"new":true})
        ));
    }

    #[tokio::test]
    async fn close_once_invalidates_pending_request_and_cleanup_is_stable() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let timeout = Duration::from_secs(10);
        let state = request_state(timeout, McpCancellation::new());
        assert!(state.admit_send(
            Instant::now() + timeout,
            timeout,
            &state.cancellation,
            &AtomicBool::new(false),
        ));
        state.mark_awaiting();
        lock_mutex(&pending).insert(9, Arc::clone(&state));
        let close = close_control(Arc::clone(&pending));

        close.close_once();
        close.close_once();

        assert!(close.closed.load(Ordering::Acquire));
        assert!(lock_mutex(&pending).is_empty());
        assert!(matches!(
            state.take_terminal(),
            Some(McpRequestOutcome::OutcomeUncertain {
                interruption: McpInterruption::ConnectionClosed,
                cleanup: McpCleanupStatus::Unconfirmed,
            })
        ));
        let (first_waiter, second_waiter) =
            tokio::join!(close.wait_cleanup(), close.wait_cleanup());
        assert_eq!(first_waiter, McpCleanupStatus::Unconfirmed);
        assert_eq!(second_waiter, McpCleanupStatus::Unconfirmed);
    }

    #[tokio::test]
    async fn close_once_is_bounded_and_reaper_joins_blocked_writer_after_release() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let close = close_control(Arc::clone(&pending));
        let cancellation = McpCancellation::new();
        let timeout = Duration::from_secs(10);
        let state = request_state(timeout, cancellation.clone());
        lock_mutex(&pending).insert(21, Arc::clone(&state));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (outbound, receiver) = mpsc::channel(1);
        let writer = spawn_writer(
            &tokio::runtime::Handle::current(),
            BlockingWriter {
                entered: Some(entered_tx),
                release: Some(release_rx),
                written: Arc::new(Mutex::new(Vec::new())),
            },
            receiver,
            Arc::clone(&close),
        );
        outbound
            .try_send(OutboundMessage::Request(RequestEnvelope {
                id: 21,
                deadline: Instant::now() + timeout,
                timeout,
                message: json!({"jsonrpc":"2.0","id":21,"method":"tools/call"}),
                state: Arc::clone(&state),
                cancellation,
            }))
            .expect("queue request before writer admission");
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .expect("writer entered within timeout")
            .expect("writer is blocked after admitting the request");
        assert!(matches!(&*lock_mutex(&state.phase), RequestPhase::Sending));

        let (writer_joined_tx, writer_joined_rx) = tokio::sync::oneshot::channel();
        let joiner = tokio::spawn(async move {
            let joined = writer.await.is_ok();
            let _ = writer_joined_tx.send(joined);
        });
        lock_mutex(&close.tasks).push(joiner);

        let (close_returned_tx, close_returned_rx) = std::sync::mpsc::sync_channel(1);
        let close_for_thread = Arc::clone(&close);
        let close_thread = std::thread::spawn(move || {
            close_for_thread.close_once();
            let _ = close_returned_tx.send(());
        });
        let (second_close_tx, second_close_rx) = std::sync::mpsc::sync_channel(1);
        let close_for_second_thread = Arc::clone(&close);
        let second_close_thread = std::thread::spawn(move || {
            close_for_second_thread.close_once();
            let _ = second_close_tx.send(());
        });
        let bounded_close_deadline = Instant::now() + Duration::from_millis(500);
        let close_returned_before_release = close_returned_rx
            .recv_timeout(bounded_close_deadline.saturating_duration_since(Instant::now()))
            .is_ok();
        let second_close_returned_before_release = second_close_rx
            .recv_timeout(bounded_close_deadline.saturating_duration_since(Instant::now()))
            .is_ok();

        let closed_while_writer_held = close.closed.load(Ordering::Acquire);
        let pending_invalidated_while_writer_held =
            pending.try_lock().is_ok_and(|pending| pending.is_empty());
        let uncertain_while_writer_held = matches!(
            state.take_terminal(),
            Some(McpRequestOutcome::OutcomeUncertain {
                interruption: McpInterruption::ConnectionClosed,
                cleanup: McpCleanupStatus::Unconfirmed,
            })
        );
        let not_confirmed_while_writer_held = close
            .cleanup
            .try_lock()
            .is_ok_and(|cleanup| !matches!(*cleanup, Some(McpCleanupStatus::Confirmed)));
        let mut cleanup = Box::pin(close.wait_cleanup());
        let cleanup_pending_while_writer_held =
            std::future::poll_fn(|context| Poll::Ready(cleanup.as_mut().poll(context)))
                .await
                .is_pending();

        release_tx.send(()).expect("release the admitted writer");
        drop(outbound);
        assert!(tokio::time::timeout(Duration::from_secs(2), writer_joined_rx)
            .await
            .expect("joiner completed in time")
            .expect("joiner observed writer termination"));
        close_thread.join().expect("close_once caller exits");
        second_close_thread
            .join()
            .expect("repeated close_once caller exits");
        close.close_once();

        assert!(close_returned_before_release);
        assert!(second_close_returned_before_release);
        assert!(closed_while_writer_held);
        assert!(pending_invalidated_while_writer_held);
        assert!(uncertain_while_writer_held);
        assert!(not_confirmed_while_writer_held);
        assert!(cleanup_pending_while_writer_held);
        // close_control has no child resource, so status stays Unconfirmed
        // even though the writer JoinHandle was collected successfully.
        assert_eq!(cleanup.await, McpCleanupStatus::Unconfirmed);
        assert!(lock_mutex(&close.tasks).is_empty());
    }

    #[tokio::test]
    async fn aborting_enqueued_request_future_drops_guard_and_reaps_sending_writer() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let close = close_control(Arc::clone(&pending));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (outbound, receiver) = mpsc::channel(1);
        let writer = spawn_writer(
            &tokio::runtime::Handle::current(),
            BlockingWriter {
                entered: Some(entered_tx),
                release: Some(release_rx),
                written: Arc::new(Mutex::new(Vec::new())),
            },
            receiver,
            Arc::clone(&close),
        );
        let (writer_joined_tx, writer_joined_rx) = tokio::sync::oneshot::channel();
        let joiner = tokio::spawn(async move {
            let joined = writer.await.is_ok();
            let _ = writer_joined_tx.send(joined);
        });
        lock_mutex(&close.tasks).push(joiner);

        let connection = Arc::new(connection(
            outbound,
            Arc::clone(&close),
            Duration::from_secs(5),
        ));
        let request_connection = Arc::clone(&connection);
        let request = tokio::spawn(async move {
            request_connection
                .request_inner(
                    "tools/call",
                    json!({"name":"ping"}),
                    McpCancellation::new(),
                    None,
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .expect("writer entered within timeout")
            .expect("request crossed Sending and entered the blocked write");

        let state = lock_mutex(&pending)
            .get(&1)
            .cloned()
            .expect("request_inner registered its pending state");
        assert!(matches!(&*lock_mutex(&state.phase), RequestPhase::Sending));

        request.abort();
        assert!(request
            .await
            .expect_err("aborted request future")
            .is_cancelled());
        drop(connection);

        assert!(close.closed.load(Ordering::Acquire));
        assert!(lock_mutex(&pending).is_empty());
        assert!(matches!(
            state.take_terminal(),
            Some(McpRequestOutcome::OutcomeUncertain {
                interruption: McpInterruption::Cancelled,
                cleanup: McpCleanupStatus::Unconfirmed,
            })
        ));
        let mut cleanup = Box::pin(close.wait_cleanup());
        let cleanup_pending =
            std::future::poll_fn(|context| Poll::Ready(cleanup.as_mut().poll(context)))
                .await
                .is_pending();

        release_tx.send(()).expect("release the in-flight writer");
        assert!(tokio::time::timeout(Duration::from_secs(2), writer_joined_rx)
            .await
            .expect("joiner completed in time")
            .expect("RequestGuard cleanup joined the writer"));
        assert_eq!(cleanup.await, McpCleanupStatus::Unconfirmed);
        assert!(cleanup_pending);
    }

    #[tokio::test]
    async fn full_outbound_queue_returns_explicit_error_without_leaking_waiter() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let close = close_control(Arc::clone(&pending));
        let (outbound, mut receiver) = mpsc::channel(1);
        let retained = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        outbound
            .try_send(OutboundMessage::Notification(retained.clone()))
            .expect("fill outbound queue");
        let connection = connection(outbound, Arc::clone(&close), Duration::from_secs(5));

        let outcome = connection
            .request_inner("tools/list", json!({}), McpCancellation::new(), None)
            .await;

        assert!(matches!(
            outcome,
            McpRequestOutcome::Completed(Err(McpError::Protocol(message)))
                if message == "outbound queue full"
        ));
        assert!(lock_mutex(&pending).is_empty());
        assert!(!connection.is_closed());
        assert!(matches!(
            receiver.try_recv(),
            Ok(OutboundMessage::Notification(message)) if message == retained
        ));
    }

    #[test]
    fn dropping_queued_request_guard_removes_pending_without_closing_transport() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let close = close_control(Arc::clone(&pending));
        let state = request_state(Duration::from_secs(10), McpCancellation::new());
        lock_mutex(&pending).insert(14, Arc::clone(&state));

        drop(RequestGuard {
            id: 14,
            state: Arc::clone(&state),
            close: Arc::clone(&close),
        });

        assert!(lock_mutex(&pending).is_empty());
        assert!(!close.closed.load(Ordering::Acquire));
        assert!(matches!(
            state.take_terminal(),
            Some(McpRequestOutcome::InterruptedBeforeSend {
                interruption: McpInterruption::Cancelled,
                cleanup: McpCleanupStatus::NotRequired,
            })
        ));
    }

    #[tokio::test]
    async fn aborting_queued_request_inner_future_removes_pending_without_closing_transport() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let close = close_control(Arc::clone(&pending));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (outbound, receiver) = mpsc::channel(2);
        let written = Arc::new(Mutex::new(Vec::new()));
        let writer = spawn_writer(
            &tokio::runtime::Handle::current(),
            BlockingWriter {
                entered: Some(entered_tx),
                release: Some(release_rx),
                written: Arc::clone(&written),
            },
            receiver,
            Arc::clone(&close),
        );
        let connection = Arc::new(connection(
            outbound.clone(),
            Arc::clone(&close),
            Duration::from_secs(5),
        ));
        let notification = json!({
            "jsonrpc":"2.0",
            "method":"notifications/initialized",
            "params":{},
        });
        connection
            .notify("notifications/initialized", json!({}))
            .await;
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .expect("writer entered within timeout")
            .expect("writer entered the notification write");

        let request_connection = Arc::clone(&connection);
        let request = tokio::spawn(async move {
            request_connection
                .request_inner(
                    "tools/call",
                    json!({"name":"ping"}),
                    McpCancellation::new(),
                    None,
                )
                .await
        });
        let state = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(state) = pending
                    .try_lock()
                    .ok()
                    .and_then(|pending| pending.get(&1).cloned())
                {
                    let queued = state
                        .phase
                        .try_lock()
                        .is_ok_and(|phase| matches!(&*phase, RequestPhase::Queued));
                    if queued {
                        break state;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("request_inner enqueued an envelope that remains Queued");

        request.abort();
        assert!(request
            .await
            .expect_err("aborted queued request future")
            .is_cancelled());
        assert!(lock_mutex(&pending).is_empty());
        assert!(!connection.is_closed());
        assert!(!close.closed.load(Ordering::Acquire));
        assert!(matches!(
            state.take_terminal(),
            Some(McpRequestOutcome::InterruptedBeforeSend {
                interruption: McpInterruption::Cancelled,
                cleanup: McpCleanupStatus::NotRequired,
            })
        ));

        let fence = json!({
            "jsonrpc":"2.0",
            "method":"notifications/test-fence",
            "params":{"marker":"after-cancelled-request"},
        });
        outbound
            .try_send(OutboundMessage::Notification(fence.clone()))
            .expect("fence fits behind the cancelled request in the outbound queue");
        assert!(!connection.is_closed());
        release_tx.send(()).expect("release the notification write");

        let mut expected = serde_json::to_vec(&notification).expect("serialize notification");
        expected.push(b'\n');
        expected.extend(serde_json::to_vec(&fence).expect("serialize fence"));
        expected.push(b'\n');
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let written_fence = written
                    .try_lock()
                    .ok()
                    .is_some_and(|bytes| bytes.len() >= expected.len());
                if written_fence {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("writer crossed the cancelled request and wrote the FIFO fence");
        assert!(!connection.is_closed());
        assert!(!close.closed.load(Ordering::Acquire));
        assert_eq!(
            *written
                .try_lock()
                .expect("writer released byte buffer after the fence"),
            expected,
            "the cancelled request must be skipped between the initial notification and fence"
        );

        drop(connection);
        drop(outbound);
        writer.await.expect("writer exits after close");

        assert_eq!(
            *written.try_lock().expect("writer task has been joined"),
            expected,
            "aborted Queued request must not write tools/call"
        );
        assert!(lock_mutex(&pending).is_empty());
        assert!(close.closed.load(Ordering::Acquire));
    }

    #[test]
    fn progress_token_is_added_beside_existing_meta_and_to_empty_params() {
        let mut params = json!({"name": "x", "_meta": {"trace": "t"}});
        attach_progress_token(&mut params, 9);
        assert_eq!(
            params,
            json!({"name": "x", "_meta": {"trace": "t", "progressToken": 9}})
        );
        let mut empty = Value::Null;
        attach_progress_token(&mut empty, 3);
        assert_eq!(empty, json!({"_meta": {"progressToken": 3}}));
    }

    #[test]
    fn progress_renews_only_requests_in_flight_and_only_when_tracked() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink_seen = Arc::clone(&seen);
        let sink: McpProgressSink = Arc::new(move |update| {
            lock_mutex(&sink_seen).push(update.progress);
        });
        let timeout = Duration::from_secs(10);
        let cancellation = McpCancellation::new();
        let initial = Instant::now() + Duration::from_millis(50);
        let state = Arc::new(
            RequestState::new(initial, timeout, cancellation.clone()).with_progress(Some(sink)),
        );
        let update = |progress: f64| McpProgress {
            progress,
            total: None,
            message: None,
        };

        state.on_progress(update(1.0));
        assert_eq!(state.deadline(), initial, "queued requests are not renewed");
        assert!(seen.lock().unwrap().is_empty());

        assert!(state.admit_send(initial, timeout, &cancellation, &AtomicBool::new(false)));
        state.mark_awaiting();
        state.on_progress(update(2.0));
        assert!(state.deadline() > initial + Duration::from_secs(5));
        assert_eq!(*seen.lock().unwrap(), [2.0]);

        assert!(state.complete(Ok(json!({}))));
        let renewed = state.deadline();
        state.on_progress(update(3.0));
        assert_eq!(state.deadline(), renewed, "finished requests stay finished");
        assert_eq!(*seen.lock().unwrap(), [2.0]);

        let untracked = request_state(timeout, McpCancellation::new());
        assert!(untracked.admit_send(
            Instant::now() + timeout,
            timeout,
            &untracked.cancellation,
            &AtomicBool::new(false),
        ));
        let before = untracked.deadline();
        untracked.on_progress(update(1.0));
        assert_eq!(untracked.deadline(), before, "no token, no renewal");
    }

    #[tokio::test]
    async fn cancellation_notice_is_written_before_close_and_skipped_when_closed() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let close = close_control(pending);
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (outbound, receiver) = mpsc::channel(4);
        // As `connect` wires it: closing wakes the writer blocked on `recv`.
        *lock_mutex(&close.writer_wake) = Some(outbound.clone());
        let writer = spawn_writer(
            &tokio::runtime::Handle::current(),
            RecordingWriter(Arc::clone(&bytes)),
            receiver,
            Arc::clone(&close),
        );
        let connection = connection(outbound, Arc::clone(&close), Duration::from_secs(5));

        connection
            .send_cancelled(41, &McpInterruption::TimedOut(Duration::from_secs(5)))
            .await;
        let written = String::from_utf8(lock_mutex(&bytes).clone()).unwrap();
        let message: Value = serde_json::from_str(written.trim()).expect("one JSON line");
        assert_eq!(message["method"], "notifications/cancelled");
        assert_eq!(message["params"]["requestId"], 41);
        assert_eq!(message["params"]["reason"], "Request timed out");
        assert!(message.get("id").is_none(), "a notification has no id");

        // A closed transport gets nothing, and a connection-closed reason is
        // not worth a notice.
        let before = written.len();
        connection
            .send_cancelled(42, &McpInterruption::ConnectionClosed)
            .await;
        close.close_once();
        connection
            .send_cancelled(43, &McpInterruption::Cancelled)
            .await;
        writer.await.expect("writer exits once closed");
        assert_eq!(lock_mutex(&bytes).len(), before);
    }
}
