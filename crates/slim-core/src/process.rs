use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(any(not(unix), test))]
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::runtime::CancellationToken;
use crate::sync::lock_mutex;
use serde::{Deserialize, Serialize};

#[cfg(all(test, windows))]
mod performance;
#[cfg(windows)]
pub(crate) mod windows_job;

const EXECUTABLE_CACHE_CAPACITY: usize = 128;
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(5);
/// How long output is still read after the command itself exited while a
/// process it left behind keeps the pipes open.
const POST_EXIT_DRAIN: Duration = Duration::from_secs(2);
const INTERRUPTED_PIPE_DRAIN_LIMIT: Duration = Duration::from_millis(25);

#[derive(Clone, Debug)]
pub struct ExecutableResolver {
    inner: Arc<Mutex<ResolverState>>,
    environment: ResolverEnvironment,
}

#[derive(Clone, Debug)]
enum ResolverEnvironment {
    Process,
    Fixed { path: OsString, path_ext: OsString },
}

#[derive(Debug, Default)]
struct ResolverState {
    generation: u64,
    cache: HashMap<ResolverKey, Option<PathBuf>>,
    order: VecDeque<ResolverKey>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ResolverKey {
    generation: u64,
    program: OsString,
    path: OsString,
    path_ext: OsString,
}

impl Default for ExecutableResolver {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ResolverState::default())),
            environment: ResolverEnvironment::Process,
        }
    }
}

impl ExecutableResolver {
    /// Fixed environment for deterministic tests without process PATH changes.
    pub fn with_environment(path: OsString, path_ext: OsString) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ResolverState::default())),
            environment: ResolverEnvironment::Fixed { path, path_ext },
        }
    }

    pub fn resolve(&self, program: impl AsRef<Path>) -> io::Result<Option<PathBuf>> {
        let program = program.as_ref();
        if has_path_component(program) {
            let path_ext = self.environment_values().1;
            return Ok(resolve_explicit_path(program, &path_ext));
        }

        let (path, path_ext) = self.environment_values();
        let generation = lock_mutex(&self.inner).generation;
        let key = ResolverKey {
            generation,
            program: program.as_os_str().to_os_string(),
            path: path.clone(),
            path_ext: path_ext.clone(),
        };
        {
            let mut state = lock_mutex(&self.inner);
            if let Some(cached) = state.cache.get(&key).cloned() {
                if cached
                    .as_ref()
                    .is_none_or(|candidate| is_executable_file(candidate))
                {
                    touch_cache_key(&mut state.order, &key);
                    return Ok(cached);
                }
                state.cache.remove(&key);
                state.order.retain(|candidate| candidate != &key);
            }
        }

        let resolved = search_path(program.as_os_str(), &path, &path_ext);
        let mut state = lock_mutex(&self.inner);
        insert_bounded(&mut state, key, resolved.clone());
        Ok(resolved)
    }

    /// Clears positive and negative entries while retaining this shared instance.
    pub fn bump_generation(&self) {
        let mut state = lock_mutex(&self.inner);
        state.generation = state.generation.wrapping_add(1);
        state.cache.clear();
        state.order.clear();
    }

    fn environment_values(&self) -> (OsString, OsString) {
        match &self.environment {
            ResolverEnvironment::Process => (
                std::env::var_os("PATH").unwrap_or_default(),
                std::env::var_os("PATHEXT").unwrap_or_default(),
            ),
            ResolverEnvironment::Fixed { path, path_ext } => (path.clone(), path_ext.clone()),
        }
    }
}

fn has_path_component(program: &Path) -> bool {
    program.is_absolute() || program.components().count() > 1
}

/// Absolute or relative paths skip PATH search, but Windows still rejects
/// extensionless shell shims (`npx`, npm's bash wrapper) so the `.cmd`
/// sibling is used instead of CreateProcess error 193.
fn resolve_explicit_path(program: &Path, path_ext: &OsStr) -> Option<PathBuf> {
    if is_executable_file(program) {
        return Some(program.to_path_buf());
    }
    #[cfg(windows)]
    {
        if program.extension().is_none() {
            if let (Some(name), Some(parent)) = (program.file_name(), program.parent()) {
                return executable_names(name, path_ext)
                    .into_iter()
                    .map(|candidate| parent.join(candidate))
                    .find(|candidate| is_executable_file(candidate));
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path_ext;
    }
    None
}

fn touch_cache_key(order: &mut VecDeque<ResolverKey>, key: &ResolverKey) {
    order.retain(|candidate| candidate != key);
    order.push_back(key.clone());
}

fn insert_bounded(state: &mut ResolverState, key: ResolverKey, value: Option<PathBuf>) {
    touch_cache_key(&mut state.order, &key);
    state.cache.insert(key, value);
    while state.order.len() > EXECUTABLE_CACHE_CAPACITY {
        if let Some(oldest) = state.order.pop_front() {
            state.cache.remove(&oldest);
        }
    }
}

fn search_path(program: &OsStr, path: &OsStr, path_ext: &OsStr) -> Option<PathBuf> {
    let candidates = executable_names(program, path_ext);
    std::env::split_paths(path).find_map(|directory| {
        candidates.iter().find_map(|name| {
            let candidate = directory.join(name);
            is_executable_file(&candidate).then_some(candidate)
        })
    })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        // Windows only executes extensionless files that are real PE images;
        // shell shims such as npm's `npx` must fall through to `npx.cmd`.
        path.extension().is_some() || has_pe_header(path)
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        true
    }
}

#[cfg(windows)]
fn has_pe_header(path: &Path) -> bool {
    use std::io::Read;

    let mut magic = [0u8; 2];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok()
        && magic == *b"MZ"
}

fn executable_names(program: &OsStr, path_ext: &OsStr) -> Vec<OsString> {
    #[cfg(windows)]
    {
        if Path::new(program).extension().is_some() {
            return vec![program.to_os_string()];
        }
        let mut names = vec![program.to_os_string()];
        let extensions = path_ext.to_string_lossy();
        for extension in extensions
            .split(';')
            .filter(|extension| !extension.is_empty())
        {
            let mut name = program.to_os_string();
            name.push(extension);
            names.push(name);
        }
        names
    }
    #[cfg(not(windows))]
    {
        let _ = path_ext;
        vec![program.to_os_string()]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessOutputBudget {
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
}

impl ProcessOutputBudget {
    pub const fn per_stream(bytes: usize) -> Self {
        Self {
            stdout_bytes: bytes,
            stderr_bytes: bytes,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ProcessRequest {
    pub cwd: PathBuf,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub timeout: Duration,
    pub cancellation: Option<CancellationToken>,
    pub output_budget: ProcessOutputBudget,
}

#[derive(Debug)]
pub struct ProcessRunOutput {
    pub output: Output,
    pub timed_out: bool,
    pub cancelled: bool,
    /// A cancellation/timeout stopped readers before pipe EOF was confirmed.
    pub capture_may_be_incomplete: bool,
    pub stdout_discarded_bytes: usize,
    pub stderr_discarded_bytes: usize,
    pub interrupted: bool,
    pub interrupt_escalated: bool,
}

/// Facts observed while running one process. These describe process
/// execution only; they do not establish whether the surrounding task
/// succeeded.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProcessExecutionFacts {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    #[serde(default)]
    pub capture_may_be_incomplete: bool,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_discarded_bytes: u64,
    pub stderr_discarded_bytes: u64,
}

impl ProcessExecutionFacts {
    pub(crate) fn from_output(
        output: &Output,
        timed_out: bool,
        cancelled: bool,
        capture_may_be_incomplete: bool,
        stdout_discarded_bytes: usize,
        stderr_discarded_bytes: usize,
    ) -> Self {
        let stdout_discarded_bytes = u64::try_from(stdout_discarded_bytes).unwrap_or(u64::MAX);
        let stderr_discarded_bytes = u64::try_from(stderr_discarded_bytes).unwrap_or(u64::MAX);
        ProcessExecutionFacts {
            exit_code: output.status.code(),
            timed_out,
            cancelled,
            capture_may_be_incomplete,
            stdout_bytes: u64::try_from(output.stdout.len())
                .unwrap_or(u64::MAX)
                .saturating_add(stdout_discarded_bytes),
            stderr_bytes: u64::try_from(output.stderr.len())
                .unwrap_or(u64::MAX)
                .saturating_add(stderr_discarded_bytes),
            stdout_discarded_bytes,
            stderr_discarded_bytes,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProcessProgress {
    pub elapsed_ms: u64,
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
    pub last_line: String,
}

/// Optional managed-job hooks; pipe readers serialize chunks in arrival order.
type ProcessOutputCallback = dyn Fn(usize, &[u8], bool) + Send + Sync;

#[derive(Clone)]
pub(crate) struct ProcessObserver {
    pub output: Arc<ProcessOutputCallback>,
    pub redacted_output: Arc<dyn Fn() -> String + Send + Sync>,
    pub interrupt: Arc<AtomicBool>,
    pub grace: Duration,
    pub capture_bytes: usize,
    /// A job that asked for a piped stdin receives the child's write end
    /// here; `None` keeps the tool's stdin at /dev/null as always.
    pub stdin_slot: Option<Arc<Mutex<Option<std::process::ChildStdin>>>>,
}
impl std::fmt::Debug for ProcessObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessObserver")
            .field("grace", &self.grace)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Default)]
pub struct ProcessRunner {
    resolver: ExecutableResolver,
}

impl ProcessRunner {
    pub fn new(resolver: ExecutableResolver) -> Self {
        Self { resolver }
    }

    pub fn resolver(&self) -> &ExecutableResolver {
        &self.resolver
    }

    pub fn resolve_powershell(&self) -> io::Result<Option<PathBuf>> {
        match self.resolver.resolve("pwsh")? {
            Some(program) => Ok(Some(program)),
            None => self.resolver.resolve("powershell"),
        }
    }

    /// Interpreter for script-form shell commands outside Windows: `bash` on
    /// PATH (a newer Homebrew bash wins over macOS's 3.2), then `/bin/bash`,
    /// then `/bin/sh`. zsh is not used: its `no matches found` on an
    /// unmatched glob and its word splitting break scripts written for bash.
    #[cfg(not(windows))]
    pub fn resolve_unix_shell(&self) -> io::Result<Option<PathBuf>> {
        if let Some(program) = self.resolver.resolve("bash")? {
            return Ok(Some(program));
        }
        Ok(["/bin/bash", "/bin/sh"]
            .into_iter()
            .map(PathBuf::from)
            .find(|candidate| candidate.is_file()))
    }

    pub fn run(&self, request: ProcessRequest) -> io::Result<ProcessRunOutput> {
        self.run_with_progress(request, |_| {})
    }

    pub fn run_with_progress(
        &self,
        request: ProcessRequest,
        mut on_progress: impl FnMut(ProcessProgress),
    ) -> io::Result<ProcessRunOutput> {
        self.run_observed(request, &mut on_progress, None)
    }

    pub(crate) fn run_observed(
        &self,
        request: ProcessRequest,
        #[cfg_attr(unix, allow(unused_mut))]
        mut on_progress: impl FnMut(ProcessProgress),
        observer: Option<ProcessObserver>,
    ) -> io::Result<ProcessRunOutput> {
        #[cfg(all(test, windows))]
        performance::mark("runner_enter");
        let program = self.resolver.resolve(&request.program)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("executable not found: {}", request.program.display()),
            )
        })?;
        let mut command = std::process::Command::new(program);
        command
            .args(&request.args)
            .current_dir(&request.cwd)
            // Tools are noninteractive; runtime input must remain with the UI.
            // Only a job that declared a stdin slot gets a pipe, and its bytes
            // arrive through `shell_job input`, never through the UI.
            .stdin(
                if observer
                    .as_ref()
                    .is_some_and(|o| o.stdin_slot.is_some())
                {
                    Stdio::piped()
                } else {
                    Stdio::null()
                },
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // UTF-8 pipes for Python plus anti-noise / non-interactive CLI defaults; preserve explicit overrides.
        for (key, default) in [
            ("PYTHONIOENCODING", "utf-8"),
            ("NO_COLOR", "1"),
            ("CLICOLOR", "0"),
            ("GIT_PAGER", "cat"),
            ("PAGER", "cat"),
            ("CARGO_TERM_PROGRESS_WHEN", "never"),
            ("DEBIAN_FRONTEND", "noninteractive"),
        ] {
            if std::env::var_os(key).is_none() {
                command.env(key, default);
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        let (mut child, job) = windows_job::Job::spawn_managed(&mut command, observer.is_some())?;
        #[cfg(not(windows))]
        let mut child = command.spawn()?;
        #[cfg(all(test, windows))]
        performance::mark("spawn_complete");
        #[cfg(unix)]
        let pid = child.id();
        #[cfg(unix)]
        let tree = UnixTree::new(pid);
        if let Some(slot) = observer.as_ref().and_then(|o| o.stdin_slot.as_ref()) {
            // The write end lives in the job from here on: `shell_job input`
            // writes into it and `eof` drops it, which is the only EOF the
            // child ever sees (the slot outlives this runner).
            *lock_mutex(slot) = child.stdin.take();
        }
        let stdout = child.stdout.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "process stdout pipe unavailable")
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "process stderr pipe unavailable")
        })?;
        #[cfg(unix)]
        {
            let result = run_unix_observed(
                &mut child,
                pid,
                &tree,
                stdout,
                stderr,
                &request,
                on_progress,
                observer.as_ref(),
            );
            drop(child);
            return result;
        }
        #[cfg(not(unix))]
        {
        let progress = Arc::new(Mutex::new(PipeProgress {
            observer: observer.clone(),
            ..PipeProgress::default()
        }));
        let stop_reading = CancellationToken::new();
        let caller_thread = std::thread::current();
        let stdout_reader = spawn_pipe_reader(
            stdout,
            PipeKind::Stdout,
            request.output_budget.stdout_bytes,
            Arc::clone(&progress),
            stop_reading.clone(),
            Some(caller_thread.clone()),
        );
        let stderr_reader = spawn_pipe_reader(
            stderr,
            PipeKind::Stderr,
            request.output_budget.stderr_bytes,
            Arc::clone(&progress),
            stop_reading.clone(),
            Some(caller_thread),
        );
        #[cfg(all(test, windows))]
        performance::mark("readers_spawned");
        let started = Instant::now();
        let mut next_progress = Duration::from_secs(1);
        let mut timed_out = false;
        let mut cancelled = false;
        let mut interrupt_started = None;
        let mut interrupt_escalated = false;
        let mut capture_may_be_incomplete = false;
        let mut exited_at = None;
        let status = (|| -> io::Result<ExitStatus> {
            let mut status = None;
            loop {
                if status.is_none() {
                    status = child.try_wait()?;
                    #[cfg(windows)]
                    if status.is_some() {
                        // The process may close both pipes while their readers
                        // are parked. Recheck EOF now, without cancelling drain:
                        // descendants may still own and write to those pipes.
                        stdout_reader.thread().unpark();
                        stderr_reader.thread().unpark();
                    }
                    #[cfg(all(test, windows))]
                    if status.is_some() {
                        performance::mark_exit(&child);
                        performance::mark("exit_observed");
                    }
                }
                if let Some(status) = status {
                    if stdout_reader.is_finished() && stderr_reader.is_finished() {
                        return Ok(status);
                    }
                    // The command is over, but something it started still
                    // holds its output open (`server &`, a daemon). What is
                    // already in the pipes is drained for a moment; waiting
                    // for an end of file that never comes would turn a
                    // finished command into a timeout.
                    let exited = *exited_at.get_or_insert_with(Instant::now);
                    if exited.elapsed() >= POST_EXIT_DRAIN {
                        capture_may_be_incomplete = true;
                        return Ok(status);
                    }
                }
                cancelled = request
                    .cancellation
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled);
                timed_out = !cancelled && started.elapsed() >= request.timeout;
                if interrupt_started.is_none()
                    && observer
                        .as_ref()
                        .is_some_and(|o| o.interrupt.load(Ordering::Relaxed))
                {
                    interrupt_started = Some(Instant::now());
                    #[cfg(windows)]
                    let sent = job.interrupt(child.id());
                    #[cfg(unix)]
                    let sent = if unsafe { libc::kill(-(pid as i32), libc::SIGINT) } == 0 {
                        Ok(())
                    } else {
                        Err(io::Error::last_os_error())
                    };
                    if sent.is_err() {
                        interrupt_escalated = true;
                    }
                }
                interrupt_escalated |= interrupt_started
                    .is_some_and(|at| at.elapsed() >= observer.as_ref().unwrap().grace);
                if cancelled || timed_out || interrupt_escalated {
                    interrupt_escalated |= interrupt_started.is_some();
                    capture_may_be_incomplete =
                        !stdout_reader.is_finished() || !stderr_reader.is_finished();
                    #[cfg(windows)]
                    let tree_result = job.terminate();
                    #[cfg(unix)]
                    let tree_result = terminate_process_tree(pid);
                    if status.is_none() {
                        // Retain the child handle: even a failed tree
                        // termination must not prevent terminating the direct child.
                        let _ = child.kill();
                        status = wait_for_exit(&mut child, Duration::from_millis(500))?;
                    }
                    stop_reading.cancel();
                    tree_result.map_err(|error| io::Error::other(format!(
                        "process interrupted; descendant termination unconfirmed; side effects may still occur: {error}"
                    )))?;
                    return status.ok_or_else(|| io::Error::new(
                        io::ErrorKind::TimedOut,
                        "process interrupted but termination is unconfirmed; do not automatically repeat the operation",
                    ));
                }
                let elapsed = started.elapsed();
                if elapsed >= next_progress {
                    let snapshot = lock_mutex(&progress).snapshot(elapsed);
                    on_progress(snapshot);
                    next_progress = next_progress.saturating_add(Duration::from_secs(1));
                }
                let wait = CANCELLATION_POLL_INTERVAL.min(request.timeout.saturating_sub(elapsed));
                #[cfg(windows)]
                wait_for_process_progress(
                    &child,
                    &stdout_reader,
                    &stderr_reader,
                    status.is_some(),
                    wait,
                )?;
                #[cfg(not(windows))]
                std::thread::park_timeout(wait);
            }
        })();
        #[cfg(all(test, windows))]
        performance::mark("wait_complete");
        // Pipe readers use readiness polling, so stopping and joining them does
        // not depend on a descendant closing an inherited output handle.
        capture_may_be_incomplete |= !stdout_reader.is_finished() || !stderr_reader.is_finished();
        stop_reading.cancel();
        #[cfg(windows)]
        {
            stdout_reader.thread().unpark();
            stderr_reader.thread().unpark();
        }
        let stdout = join_pipe(stdout_reader, "stdout");
        let stderr = join_pipe(stderr_reader, "stderr");
        #[cfg(all(test, windows))]
        performance::mark("readers_joined");
        let result = finalize_observed_output(
            status,
            stdout,
            stderr,
            observer.as_ref(),
            timed_out,
            cancelled,
            capture_may_be_incomplete,
            interrupt_started.is_some(),
            interrupt_escalated,
        )?;
        #[cfg(all(test, windows))]
        performance::mark("result_ready");
        #[cfg(windows)]
        drop(job);
        #[cfg(all(test, windows))]
        performance::mark("job_closed");
        drop(child);
        #[cfg(all(test, windows))]
        performance::mark("handles_closed");
        Ok(result)
        }
    }
}

#[cfg(unix)]
struct UnixPipeState<R> {
    pipe: Option<R>,
    kind: PipeKind,
    head_budget: usize,
    tail_budget: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: usize,
    eof: bool,
    error: Option<io::Error>,
}

#[cfg(unix)]
impl<R: Read + PipeHandle> UnixPipeState<R> {
    fn new(pipe: R, kind: PipeKind, budget: usize) -> Self {
        set_nonblocking(pipe.as_raw_fd());
        let head_budget = budget / 2 + budget % 2;
        let tail_budget = budget - head_budget;
        Self {
            pipe: Some(pipe),
            kind,
            head_budget,
            tail_budget,
            head: Vec::with_capacity(head_budget.min(4 * 1024)),
            tail: VecDeque::new(),
            total_bytes: 0,
            eof: false,
            error: None,
        }
    }

    fn fd(&self) -> Option<libc::c_int> {
        if self.eof {
            None
        } else {
            self.pipe.as_ref().map(|p| p.as_raw_fd())
        }
    }

    fn drain_ready(
        &mut self,
        chunk: &mut [u8],
        progress: &mut PipeProgress,
        observer: Option<&ProcessObserver>,
    ) -> bool {
        if self.eof {
            return false;
        }
        let Some(pipe) = self.pipe.as_mut() else {
            self.eof = true;
            return false;
        };
        const MAX_DRAIN_BYTES_PER_TURN: usize = 256 * 1024;
        let mut drained = 0usize;
        loop {
            match pipe.read(chunk) {
                Ok(0) => {
                    self.eof = true;
                    self.pipe = None;
                    if let Some(obs) = observer {
                        (obs.output)(
                            match self.kind {
                                PipeKind::Stdout => 0,
                                PipeKind::Stderr => 1,
                            },
                            &[],
                            true,
                        );
                    }
                    return false;
                }
                Ok(read) => {
                    self.total_bytes = self.total_bytes.saturating_add(read);
                    let head_captured = read.min(self.head_budget.saturating_sub(self.head.len()));
                    self.head.extend_from_slice(&chunk[..head_captured]);
                    let trailing = &chunk[head_captured..read];
                    if self.tail_budget > 0 && !trailing.is_empty() {
                        if trailing.len() >= self.tail_budget {
                            self.tail.clear();
                            self.tail
                                .extend(&trailing[trailing.len() - self.tail_budget..]);
                        } else {
                            let overflow = self
                                .tail
                                .len()
                                .saturating_add(trailing.len())
                                .saturating_sub(self.tail_budget);
                            self.tail.drain(..overflow);
                            self.tail.extend(trailing);
                        }
                    }
                    if let Some(obs) = observer {
                        (obs.output)(
                            match self.kind {
                                PipeKind::Stdout => 0,
                                PipeKind::Stderr => 1,
                            },
                            &chunk[..read],
                            false,
                        );
                    }
                    let last_line = chunk[..read]
                        .rsplit(|byte| *byte == b'\n')
                        .map(String::from_utf8_lossy)
                        .find(|line| !line.trim().is_empty())
                        .map(|line| bound_last_line(&line));
                    match self.kind {
                        PipeKind::Stdout => {
                            progress.stdout_bytes = progress.stdout_bytes.saturating_add(read)
                        }
                        PipeKind::Stderr => {
                            progress.stderr_bytes = progress.stderr_bytes.saturating_add(read)
                        }
                    }
                    if let Some(line) = last_line {
                        progress.last_line = line;
                    }
                    drained = drained.saturating_add(read);
                    if drained >= MAX_DRAIN_BYTES_PER_TURN {
                        return true;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return false,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.eof = true;
                    self.pipe = None;
                    self.error = Some(error);
                    if let Some(obs) = observer {
                        (obs.output)(
                            match self.kind {
                                PipeKind::Stdout => 0,
                                PipeKind::Stderr => 1,
                            },
                            &[],
                            true,
                        );
                    }
                    return false;
                }
            }
        }
    }

    fn finish(mut self, observer: Option<&ProcessObserver>) -> io::Result<PipeCapture> {
        if !self.eof {
            self.eof = true;
            self.pipe = None;
            if let Some(obs) = observer {
                (obs.output)(
                    match self.kind {
                        PipeKind::Stdout => 0,
                        PipeKind::Stderr => 1,
                    },
                    &[],
                    true,
                );
            }
        }
        if let Some(error) = self.error {
            return Err(error);
        }
        let discarded_bytes = self
            .total_bytes
            .saturating_sub(self.head.len().saturating_add(self.tail.len()));
        self.head.extend(self.tail);
        Ok(PipeCapture {
            bytes: self.head,
            discarded_bytes,
        })
    }
}

#[cfg(unix)]
fn set_nonblocking(fd: libc::c_int) {
    // SAFETY: valid owned pipe fd; F_GETFL/F_SETFL with O_NONBLOCK.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[cfg(unix)]
fn child_exited_without_reap(pid: u32) -> io::Result<bool> {
    // SAFETY: zeroed siginfo_t; WNOWAIT inspects exit state without reaping `pid`.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            return Ok(info.si_signo != 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(unix)]
fn drain_pipes_bounded<O: Read + PipeHandle, E: Read + PipeHandle>(
    out_state: &mut UnixPipeState<O>,
    err_state: &mut UnixPipeState<E>,
    chunk: &mut [u8],
    progress: &mut PipeProgress,
    observer: Option<&ProcessObserver>,
) {
    let drain_until = Instant::now() + INTERRUPTED_PIPE_DRAIN_LIMIT;
    while (!out_state.eof || !err_state.eof) && Instant::now() < drain_until {
        let more_out = out_state.drain_ready(chunk, progress, observer);
        let more_err = err_state.drain_ready(chunk, progress, observer);
        if out_state.eof && err_state.eof {
            break;
        }
        if more_out || more_err {
            continue;
        }
        let mut pfds = [
            libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let mut nfds = 0usize;
        if let Some(fd) = out_state.fd() {
            pfds[nfds].fd = fd;
            nfds += 1;
        }
        if let Some(fd) = err_state.fd() {
            pfds[nfds].fd = fd;
            nfds += 1;
        }
        if nfds == 0 {
            break;
        }
        let ready = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, 0) };
        if ready <= 0 {
            break;
        }
    }
}

#[cfg(unix)]
fn run_unix_observed(
    child: &mut std::process::Child,
    pid: u32,
    tree: &UnixTree,
    stdout_pipe: std::process::ChildStdout,
    stderr_pipe: std::process::ChildStderr,
    request: &ProcessRequest,
    mut on_progress: impl FnMut(ProcessProgress),
    observer: Option<&ProcessObserver>,
) -> io::Result<ProcessRunOutput> {
    let mut out_state =
        UnixPipeState::new(stdout_pipe, PipeKind::Stdout, request.output_budget.stdout_bytes);
    let mut err_state =
        UnixPipeState::new(stderr_pipe, PipeKind::Stderr, request.output_budget.stderr_bytes);
    let wake_pipe = request
        .cancellation
        .as_ref()
        .and_then(|token| token.wake_pipe());
    let mut progress = PipeProgress::default();
    let mut chunk = [0_u8; 16 * 1024];

    let started = Instant::now();
    let mut next_progress = Duration::from_secs(1);
    let mut timed_out = false;
    let mut cancelled = false;
    let mut interrupt_started = None;
    let mut interrupt_escalated = false;
    let mut capture_may_be_incomplete = false;
    let mut exited_at = None;
    let mut post_eof_yields: u8 = 0;
    let mut post_eof_wait_us: u64 = 100;
    let mut pending_drain = false;

    let status_res = (|| -> io::Result<ExitStatus> {
        let mut child_exited = false;
        loop {
            if !child_exited {
                child_exited = child_exited_without_reap(pid)?;
            }
            if child_exited {
                let done_by_eof = out_state.eof && err_state.eof;
                let exited = *exited_at.get_or_insert_with(Instant::now);
                let done_by_drain = exited.elapsed() >= POST_EXIT_DRAIN;
                if done_by_eof || done_by_drain {
                    if !done_by_eof {
                        capture_may_be_incomplete = true;
                    }
                    // Disarm PGID BEFORE reaping `pid` so the kernel cannot recycle `pid`,
                    // without killing background daemons (`nohup ... &`) spawned by a normally
                    // completed command.
                    tree.disarm_without_kill();
                    return wait_for_exit(child, Duration::from_millis(500))?.ok_or_else(|| {
                        io::Error::other("child exited without wait status")
                    });
                }
            }

            cancelled = request
                .cancellation
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled);
            timed_out = !cancelled && started.elapsed() >= request.timeout;
            if interrupt_started.is_none()
                && observer.is_some_and(|o| o.interrupt.load(Ordering::Relaxed))
            {
                interrupt_started = Some(Instant::now());
                let sent = if unsafe { libc::kill(-(pid as i32), libc::SIGINT) } == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                };
                if sent.is_err() {
                    interrupt_escalated = true;
                }
            }
            interrupt_escalated |=
                interrupt_started.is_some_and(|at| at.elapsed() >= observer.unwrap().grace);

            if cancelled || timed_out || interrupt_escalated {
                interrupt_escalated |= interrupt_started.is_some();
                capture_may_be_incomplete = !out_state.eof || !err_state.eof;
                // Explicit cancel/interrupt kills the entire process group; timeout stops only
                // foreground processes so `nohup ... &` background services survive.
                let tree_result = if cancelled || interrupt_escalated {
                    tree.terminate_and_disarm()
                } else {
                    tree.stop_foreground_and_disarm(child)
                };
                if let Some(status) = child.try_wait()? {
                    let _ = status;
                    // Status reaped after PGID termination.
                    drain_pipes_bounded(&mut out_state, &mut err_state, &mut chunk, &mut progress, observer);
                    tree_result.map_err(|error| io::Error::other(format!(
                        "process interrupted; descendant termination unconfirmed; side effects may still occur: {error}"
                    )))?;
                    return Ok(status);
                }
                let _ = child.kill();
                let status = wait_for_exit(child, Duration::from_millis(500))?;
                // Brief non-blocking drain after interruption, bounded to INTERRUPTED_PIPE_DRAIN_LIMIT.
                drain_pipes_bounded(&mut out_state, &mut err_state, &mut chunk, &mut progress, observer);
                tree_result.map_err(|error| io::Error::other(format!(
                    "process interrupted; descendant termination unconfirmed; side effects may still occur: {error}"
                )))?;
                return status.ok_or_else(|| io::Error::new(
                    io::ErrorKind::TimedOut,
                    "process interrupted but termination is unconfirmed; do not automatically repeat the operation",
                ));
            }

            let elapsed = started.elapsed();
            if elapsed >= next_progress {
                on_progress(progress.snapshot(elapsed));
                next_progress = next_progress.saturating_add(Duration::from_secs(1));
            }

            if pending_drain {
                pending_drain = false;
                let more_out = out_state.drain_ready(&mut chunk, &mut progress, observer);
                let more_err = err_state.drain_ready(&mut chunk, &mut progress, observer);
                pending_drain = more_out || more_err;
                continue;
            }

            let mut pfds = [
                libc::pollfd { fd: -1, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: -1, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: -1, events: libc::POLLIN, revents: 0 },
            ];
            let mut pipe_nfds = 0usize;
            let mut out_slot = None;
            let mut err_slot = None;
            if let Some(fd) = out_state.fd() {
                out_slot = Some(pipe_nfds);
                pfds[pipe_nfds].fd = fd;
                pipe_nfds += 1;
            }
            if let Some(fd) = err_state.fd() {
                err_slot = Some(pipe_nfds);
                pfds[pipe_nfds].fd = fd;
                pipe_nfds += 1;
            }

            if pipe_nfds > 0 {
                let mut nfds = pipe_nfds;
                let mut wake_slot = None;
                if let Some(wake) = wake_pipe.as_ref() {
                    wake_slot = Some(nfds);
                    pfds[nfds].fd = wake.raw_fd();
                    nfds += 1;
                }
                let base_wait = if let Some(exited) = exited_at {
                    POST_EXIT_DRAIN.saturating_sub(exited.elapsed()).min(Duration::from_millis(50))
                } else if let Some(int_at) = interrupt_started {
                    observer
                        .map_or(Duration::from_millis(50), |o| o.grace.saturating_sub(int_at.elapsed()))
                        .min(Duration::from_millis(25))
                } else if observer.is_some() {
                    Duration::from_millis(25)
                } else {
                    Duration::from_millis(200)
                };
                let timeout_rem = request.timeout.saturating_sub(elapsed);
                let poll_wait = timeout_rem.min(base_wait);
                let poll_ms = poll_wait
                    .as_millis()
                    .clamp(1, libc::c_int::MAX as u128) as libc::c_int;
                // SAFETY: pfds[..nfds] holds valid owned pipe fds.
                let ready =
                    unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, poll_ms) };
                if ready > 0 {
                    if let Some(i) = out_slot {
                        if pfds[i].revents != 0 {
                            pending_drain |=
                                out_state.drain_ready(&mut chunk, &mut progress, observer);
                        }
                    }
                    if let Some(i) = err_slot {
                        if pfds[i].revents != 0 {
                            pending_drain |=
                                err_state.drain_ready(&mut chunk, &mut progress, observer);
                        }
                    }
                    if let Some(i) = wake_slot {
                        if pfds[i].revents != 0 {
                            let mut discard = [0_u8; 32];
                            let _ = unsafe {
                                libc::read(pfds[i].fd, discard.as_mut_ptr().cast(), discard.len())
                            };
                        }
                    }
                }
            } else if post_eof_yields < 3 {
                // Both pipes hit EOF; child exit status is typically ready
                // within microseconds without incurring a timer sleep.
                post_eof_yields += 1;
                std::thread::yield_now();
            } else {
                // Child kept running after closing pipes; back off up to 25 ms.
                let wait = Duration::from_micros(post_eof_wait_us)
                    .min(request.timeout.saturating_sub(elapsed));
                if !wait.is_zero() {
                    if let Some(wake) = wake_pipe.as_ref() {
                        let mut pfd = libc::pollfd {
                            fd: wake.raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        let wait_ms = wait
                            .as_millis()
                            .clamp(1, libc::c_int::MAX as u128) as libc::c_int;
                        unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                    } else {
                        std::thread::sleep(wait);
                    }
                }
                post_eof_wait_us = (post_eof_wait_us * 2).min(25_000);
            }
        }
    })();

    capture_may_be_incomplete |= !out_state.eof || !err_state.eof;
    let stdout = out_state.finish(observer);
    let stderr = err_state.finish(observer);
    finalize_observed_output(
        status_res,
        stdout,
        stderr,
        observer,
        timed_out,
        cancelled,
        capture_may_be_incomplete,
        interrupt_started.is_some(),
        interrupt_escalated,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_observed_output(
    status: io::Result<std::process::ExitStatus>,
    stdout: io::Result<PipeCapture>,
    stderr: io::Result<PipeCapture>,
    observer: Option<&ProcessObserver>,
    timed_out: bool,
    cancelled: bool,
    capture_may_be_incomplete: bool,
    interrupted: bool,
    interrupt_escalated: bool,
) -> io::Result<ProcessRunOutput> {
    let status = status.map_err(|error| {
        let error = process_error_with_output(error, &stdout, &stderr, observer);
        if capture_may_be_incomplete {
            io::Error::new(
                error.kind(),
                format!("{error}\n[pipe capture may be incomplete after interruption]"),
            )
        } else {
            error
        }
    })?;
    let stdout = stdout?;
    let stderr = stderr?;
    Ok(ProcessRunOutput {
        output: Output {
            status,
            stdout: stdout.bytes,
            stderr: stderr.bytes,
        },
        timed_out,
        cancelled,
        capture_may_be_incomplete,
        stdout_discarded_bytes: stdout.discarded_bytes,
        stderr_discarded_bytes: stderr.discarded_bytes,
        interrupted,
        interrupt_escalated,
    })
}

#[cfg(unix)]
struct UnixTree {
    pid: u32,
    disarmed: AtomicBool,
}
#[cfg(unix)]
impl UnixTree {
    fn new(pid: u32) -> Self {
        live_groups::register(pid as i32);
        Self {
            pid,
            disarmed: AtomicBool::new(false),
        }
    }

    fn disarm_without_kill(&self) {
        if !self.disarmed.swap(true, Ordering::AcqRel) {
            live_groups::unregister(self.pid as i32);
        }
    }

    fn terminate_and_disarm(&self) -> io::Result<()> {
        if !self.disarmed.swap(true, Ordering::AcqRel) {
            let res = terminate_process_tree(self.pid);
            // Unregistered only after the kill: a fatal signal arriving between
            // the two must still find the group in the table.
            live_groups::unregister(self.pid as i32);
            res
        } else {
            Ok(())
        }
    }

    fn stop_foreground_and_disarm(&self, child: &mut std::process::Child) -> io::Result<()> {
        if !self.disarmed.swap(true, Ordering::AcqRel) {
            let res = stop_foreground_process_tree(self.pid, child);
            live_groups::unregister(self.pid as i32);
            res
        } else {
            Ok(())
        }
    }
}
#[cfg(unix)]
impl Drop for UnixTree {
    fn drop(&mut self) {
        let _ = self.terminate_and_disarm();
    }
}

/// Process groups of running tool children, so a terminating signal can take
/// them down before Slim exits: `UnixTree`'s `Drop` does not run when SIGINT,
/// SIGTERM or SIGHUP kill the process, and a child in its own group never
/// receives the terminal's Ctrl+C. (Windows gets this from the job object's
/// `KILL_ON_JOB_CLOSE`.) Lock-free slots, because the signal handler may only
/// use async-signal-safe operations.
#[cfg(unix)]
pub(crate) mod live_groups {
    use std::sync::atomic::{AtomicI32, Ordering};

    const SLOTS: usize = 256;
    static GROUPS: [AtomicI32; SLOTS] = [const { AtomicI32::new(0) }; SLOTS];

    pub(crate) fn register(group: i32) {
        // A full table only loses the cleanup on signal, never the child.
        let _ = GROUPS.iter().any(|slot| {
            slot.compare_exchange(0, group, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        });
    }

    pub(crate) fn unregister(group: i32) {
        let _ = GROUPS.iter().any(|slot| {
            slot.compare_exchange(group, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        });
    }

    pub(super) fn kill_all() {
        for slot in &GROUPS {
            let group = slot.load(Ordering::Acquire);
            if group > 0 {
                // SAFETY: only groups created for tool children are registered.
                unsafe {
                    libc::kill(-group, libc::SIGKILL);
                }
            }
        }
    }

    extern "C" fn on_termination(signal: libc::c_int) {
        for slot in &GROUPS {
            let group = slot.load(Ordering::Acquire);
            if group > 0 {
                // SAFETY: kill is async-signal-safe; the group was created
                // for a tool child and is still registered.
                unsafe {
                    libc::kill(-group, libc::SIGKILL);
                }
            }
        }
        // SAFETY: signal and raise are async-signal-safe. Restoring the
        // default disposition and re-raising keeps the conventional exit
        // status (128 + signal) for the parent shell.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }

    pub(super) fn install() {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only performs async-signal-safe calls; a
            // zeroed sigaction with an empty mask is a valid initial value.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_termination as extern "C" fn(libc::c_int) as usize;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(signal, &action, std::ptr::null_mut());
            }
        }
    }
}

/// Makes SIGINT, SIGTERM and SIGHUP kill running tool process groups before
/// Slim exits. Call once at startup; a no-op on Windows, where the job object
/// already ties children to the process.
pub fn install_termination_cleanup() {
    #[cfg(unix)]
    live_groups::install();
}

/// Kills every running tool process group now. For a host that embeds Slim
/// and exits while its workers are still shutting down, so their children
/// (background jobs, commands in flight) do not outlive it. A no-op on
/// Windows, where the job object already ties children to the process.
pub fn kill_live_process_groups() {
    #[cfg(unix)]
    live_groups::kill_all();
}

#[cfg(windows)]
fn wait_for_process_progress(
    child: &std::process::Child,
    stdout: &JoinHandle<io::Result<PipeCapture>>,
    stderr: &JoinHandle<io::Result<PipeCapture>>,
    process_exited: bool,
    timeout: Duration,
) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_FAILED;
    use windows_sys::Win32::System::Threading::{WaitForMultipleObjects, WaitForSingleObject};

    // Windows waits take whole milliseconds. Round up like a timed sleep,
    // rather than busy-polling during the final fractional millisecond.
    let millis = u32::try_from(timeout.as_nanos().div_ceil(1_000_000)).unwrap_or(u32::MAX - 1);
    // SAFETY: all handles are borrowed from live owners and cannot be closed
    // during the wait. Process/thread handles stay signaled after termination.
    // Wait for BOTH readers after exit: waiting for either would spin on the
    // first finished reader while a descendant still holds the other pipe.
    let result = unsafe {
        if process_exited {
            let readers = [stdout.as_raw_handle(), stderr.as_raw_handle()];
            WaitForMultipleObjects(readers.len() as u32, readers.as_ptr(), 1, millis)
        } else {
            WaitForSingleObject(child.as_raw_handle(), millis)
        }
    };
    if result == WAIT_FAILED {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn process_error_with_output(
    error: io::Error,
    stdout: &io::Result<PipeCapture>,
    stderr: &io::Result<PipeCapture>,
    observer: Option<&ProcessObserver>,
) -> io::Error {
    if let Some(observer) = observer {
        return io::Error::new(
            error.kind(),
            format!(
                "{error}\nredacted output:\n{}",
                (observer.redacted_output)()
            ),
        );
    }
    let describe = |capture: &io::Result<PipeCapture>| match capture {
        Ok(capture) => format!(
            "{}{}",
            String::from_utf8_lossy(&capture.bytes),
            if capture.discarded_bytes == 0 {
                String::new()
            } else {
                format!(
                    "\n[{} bytes omitted by capture limit]",
                    capture.discarded_bytes
                )
            }
        ),
        Err(error) => format!("[capture failed: {error}]"),
    };
    io::Error::new(
        error.kind(),
        format!(
            "{error}\nstdout:\n{}\nstderr:\n{}",
            describe(stdout),
            describe(stderr)
        ),
    )
}

fn wait_for_exit(
    child: &mut std::process::Child,
    timeout: Duration,
) -> io::Result<Option<ExitStatus>> {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if started.elapsed() >= timeout {
            return Ok(None);
        }
        std::thread::sleep(CANCELLATION_POLL_INTERVAL);
    }
}

#[cfg(unix)]
use std::os::fd::AsRawFd as PipeHandle;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle as PipeHandle;

// Each pipe has a single reader. Read only bytes reported ready, never wait
// inside Read for a writer that may outlive its parent.
#[cfg(windows)]
fn ready_bytes(pipe: &impl PipeHandle) -> io::Result<usize> {
    #[link(name = "kernel32")]
    extern "system" {
        fn PeekNamedPipe(
            handle: *mut std::ffi::c_void,
            buffer: *mut std::ffi::c_void,
            size: u32,
            read: *mut u32,
            available: *mut u32,
            remaining: *mut u32,
        ) -> i32;
    }
    let mut available = 0;
    // SAFETY: the owned pipe remains alive throughout the call; available is
    // writable, and the API permits null pointers for unused outputs/buffer.
    let success = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if success != 0 {
        Ok(available as usize)
    } else {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(109) {
            Ok(usize::MAX)
        } else {
            Err(error)
        }
    }
}

#[cfg(all(unix, test))]
fn ready_bytes(pipe: &impl PipeHandle, timeout_ms: libc::c_int) -> io::Result<usize> {
    let mut descriptor = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: descriptor points to one initialized pollfd and timeout_ms is a valid c_int.
    let result = unsafe { libc::poll(&mut descriptor, 1, timeout_ms) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    if descriptor.revents & libc::POLLNVAL != 0 {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "invalid process pipe",
        ));
    }
    Ok(if result == 0 { 0 } else { 16 * 1024 })
}

struct PipeCapture {
    bytes: Vec<u8>,
    discarded_bytes: usize,
}

#[derive(Clone, Copy)]
enum PipeKind {
    Stdout,
    Stderr,
}

#[derive(Default)]
struct PipeProgress {
    stdout_bytes: usize,
    stderr_bytes: usize,
    last_line: String,
    #[cfg(any(not(unix), test))]
    observer: Option<ProcessObserver>,
}

impl PipeProgress {
    fn snapshot(&self, elapsed: Duration) -> ProcessProgress {
        ProcessProgress {
            elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            stdout_bytes: self.stdout_bytes,
            stderr_bytes: self.stderr_bytes,
            last_line: self.last_line.clone(),
        }
    }
}

#[cfg(any(not(unix), test))]
struct UnparkOnDrop(Option<std::thread::Thread>);

#[cfg(any(not(unix), test))]
impl Drop for UnparkOnDrop {
    fn drop(&mut self) {
        if let Some(thread) = self.0.take() {
            thread.unpark();
        }
    }
}

#[cfg(any(not(unix), test))]
fn spawn_pipe_reader(
    pipe: impl Read + PipeHandle + Send + 'static,
    kind: PipeKind,
    budget: usize,
    progress: Arc<Mutex<PipeProgress>>,
    stop_reading: CancellationToken,
    notify: Option<std::thread::Thread>,
) -> JoinHandle<io::Result<PipeCapture>> {
    std::thread::spawn(move || read_pipe(pipe, kind, budget, progress, stop_reading, notify))
}

#[cfg(any(not(unix), test))]
fn read_pipe(
    mut pipe: impl Read + PipeHandle,
    kind: PipeKind,
    budget: usize,
    progress: Arc<Mutex<PipeProgress>>,
    stop_reading: CancellationToken,
    notify: Option<std::thread::Thread>,
) -> io::Result<PipeCapture> {
    let _unpark_on_exit = UnparkOnDrop(notify);
    #[cfg(all(test, windows))]
    performance::mark(match kind {
        PipeKind::Stdout => "stdout_start",
        PipeKind::Stderr => "stderr_start",
    });
    let head_budget = budget / 2 + budget % 2;
    let tail_budget = budget - head_budget;
    let mut head = Vec::with_capacity(head_budget.min(16 * 1024));
    let mut tail = VecDeque::<u8>::with_capacity(tail_budget.min(16 * 1024));
    let mut total_bytes = 0usize;
    let mut chunk = [0_u8; 16 * 1024];
    let mut drain_deadline = None;
    loop {
        if stop_reading.is_cancelled() {
            let deadline = *drain_deadline
                .get_or_insert_with(|| Instant::now() + INTERRUPTED_PIPE_DRAIN_LIMIT);
            if Instant::now() >= deadline {
                break;
            }
        }
        #[cfg(unix)]
        let available = {
            let timeout_ms = if drain_deadline.is_some() {
                0
            } else {
                CANCELLATION_POLL_INTERVAL.as_millis() as libc::c_int
            };
            match ready_bytes(&pipe, timeout_ms) {
                Ok(available) => available,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        };
        #[cfg(not(unix))]
        let available = match ready_bytes(&pipe) {
            Ok(available) => available,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available == 0 {
            if drain_deadline.is_some() {
                break;
            }
            #[cfg(windows)]
            std::thread::park_timeout(CANCELLATION_POLL_INTERVAL);
            #[cfg(all(not(windows), not(unix)))]
            std::thread::sleep(CANCELLATION_POLL_INTERVAL);
            continue;
        }
        #[cfg(windows)]
        if available == usize::MAX {
            break;
        }
        let capacity = available.min(chunk.len());
        let read = match pipe.read(&mut chunk[..capacity]) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        total_bytes = total_bytes.saturating_add(read);
        let head_captured = read.min(head_budget.saturating_sub(head.len()));
        head.extend_from_slice(&chunk[..head_captured]);
        let trailing = &chunk[head_captured..read];
        if tail_budget > 0 && !trailing.is_empty() {
            if trailing.len() >= tail_budget {
                tail.clear();
                tail.extend(&trailing[trailing.len() - tail_budget..]);
            } else {
                let overflow = tail
                    .len()
                    .saturating_add(trailing.len())
                    .saturating_sub(tail_budget);
                tail.drain(..overflow);
                tail.extend(trailing);
            }
        }
        // The observer redacts and writes the job log; it runs outside the
        // progress lock so the other pipe and the progress snapshot do not
        // wait behind that work.
        let output = lock_mutex(&progress)
            .observer
            .as_ref()
            .map(|observer| Arc::clone(&observer.output));
        if let Some(output) = output {
            output(
                match kind {
                    PipeKind::Stdout => 0,
                    PipeKind::Stderr => 1,
                },
                &chunk[..read],
                false,
            );
        }
        // Only the last non-blank line is shown: decode that line, not the
        // whole chunk.
        let last_line = chunk[..read]
            .rsplit(|byte| *byte == b'\n')
            .map(String::from_utf8_lossy)
            .find(|line| !line.trim().is_empty())
            .map(|line| bound_last_line(&line));
        let mut progress = lock_mutex(&progress);
        match kind {
            PipeKind::Stdout => progress.stdout_bytes = progress.stdout_bytes.saturating_add(read),
            PipeKind::Stderr => progress.stderr_bytes = progress.stderr_bytes.saturating_add(read),
        }
        if let Some(line) = last_line {
            progress.last_line = line;
        }
    }
    {
        let progress = progress.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(observer) = &progress.observer {
            (observer.output)(
                match kind {
                    PipeKind::Stdout => 0,
                    PipeKind::Stderr => 1,
                },
                &[],
                true,
            );
        }
    }
    let discarded_bytes = total_bytes.saturating_sub(head.len().saturating_add(tail.len()));
    head.extend(tail);
    drop(pipe);
    #[cfg(all(test, windows))]
    performance::mark(match kind {
        PipeKind::Stdout => "stdout_closed",
        PipeKind::Stderr => "stderr_closed",
    });
    Ok(PipeCapture {
        bytes: head,
        discarded_bytes,
    })
}

fn bound_last_line(line: &str) -> String {
    const LIMIT: usize = 160;
    let trimmed = line.trim();
    let mut chars = trimmed.chars();
    let mut bounded = chars.by_ref().take(LIMIT).collect::<String>();
    if chars.next().is_some() {
        bounded.pop();
        bounded.push('…');
    }
    bounded
}

#[cfg(not(unix))]
fn join_pipe(reader: JoinHandle<io::Result<PipeCapture>>, stream: &str) -> io::Result<PipeCapture> {
    reader
        .join()
        .map_err(|_| io::Error::other(format!("process {stream} reader panicked")))?
}

/// Kills the process group `pid` created by `process_group(0)`.
///
/// A group that no longer exists (ESRCH) is already terminated. macOS reports
/// EPERM instead when the group holds only zombies (leader exited but not yet
/// reaped), so it is also not a failure; callers still prove the death of the
/// direct child with `try_wait`.
#[cfg(unix)]
pub(crate) fn terminate_process_tree(pid: u32) -> io::Result<()> {
    // SAFETY: only the group created for this child is targeted.
    if unsafe { libc::kill(-(pid as i32), libc::SIGKILL) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH | libc::EPERM) => Ok(()),
        _ => Err(error),
    }
}

/// Stops foreground members of process group `pgid` on timeout while preserving
/// background jobs (`nohup ... &` or `&` in non-interactive shells, which ignore
/// `SIGINT` across exec).
#[cfg(unix)]
fn stop_foreground_process_tree(pgid: u32, child: &mut std::process::Child) -> io::Result<()> {
    // Send SIGINT to the group first: foreground processes exit, while
    // asynchronous background jobs (`&` / `nohup`) ignore SIGINT.
    let _ = unsafe { libc::kill(-(pgid as i32), libc::SIGINT) };
    let deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < deadline {
        if child_exited_without_reap(pgid).unwrap_or(false) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let members = unix_group_members(pgid);
    if members.is_empty() {
        // Fallback when group enumeration is unavailable: kill the direct child
        // and try group SIGKILL only if no background detection is supported.
        let _ = child.kill();
        return Ok(());
    }
    for member in members {
        if member == pgid || !unix_ignores_sigint(member) {
            let _ = unsafe { libc::kill(member as i32, libc::SIGKILL) };
        }
    }
    let _ = unsafe { libc::kill(pgid as i32, libc::SIGKILL) };
    Ok(())
}

#[cfg(target_os = "linux")]
fn unix_group_members(pgid: u32) -> Vec<u32> {
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(after_comm) = stat.rfind(')').and_then(|idx| stat.get(idx + 2..)) else {
            continue;
        };
        let mut fields = after_comm.split_whitespace();
        // Fields after comm: state (0), ppid (1), pgrp (2)
        if fields.nth(2).and_then(|s| s.parse::<u32>().ok()) == Some(pgid) {
            pids.push(pid);
        }
    }
    pids
}

#[cfg(target_os = "linux")]
fn unix_ignores_sigint(pid: u32) -> bool {
    let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return false;
    };
    for line in status.lines() {
        if let Some(hex) = line.strip_prefix("SigIgn:") {
            if let Ok(mask) = u64::from_str_radix(hex.trim(), 16) {
                return (mask & (1u64 << 1)) != 0;
            }
        }
    }
    false
}

#[cfg(all(unix, not(target_os = "linux")))]
fn unix_group_members(pgid: u32) -> Vec<u32> {
    let out = std::process::Command::new("/bin/ps")
        .args(["-A", "-o", "pid=,pgid="])
        .output()
        .or_else(|_| {
            std::process::Command::new("ps")
                .args(["-A", "-o", "pid=,pgid="])
                .output()
        });
    let Ok(out) = out else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid = parts.next()?.parse::<u32>().ok()?;
            let group = parts.next()?.parse::<u32>().ok()?;
            (group == pgid && pid > 0).then_some(pid)
        })
        .collect()
}

#[cfg(all(target_os = "macos", target_pointer_width = "64"))]
fn unix_ignores_sigint(pid: u32) -> bool {
    // Stable 64-bit Darwin `struct kinfo_proc` ABI (<sys/sysctl.h>):
    // sizeof(kinfo_proc) == 648, offsetof(kp_proc.p_sigignore) == 232 (u32 sigset_t).
    const KINFO_PROC_SIZE: usize = 648;
    const P_SIGIGNORE_OFFSET: usize = 232;
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        pid as libc::c_int,
    ];
    let mut buf = [0u8; KINFO_PROC_SIZE];
    let mut size = KINFO_PROC_SIZE;
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size != KINFO_PROC_SIZE {
        return false;
    }
    let mask = u32::from_ne_bytes([
        buf[P_SIGIGNORE_OFFSET],
        buf[P_SIGIGNORE_OFFSET + 1],
        buf[P_SIGIGNORE_OFFSET + 2],
        buf[P_SIGIGNORE_OFFSET + 3],
    ]);
    let sigint_bit = 1u32 << (libc::SIGINT - 1);
    (mask & sigint_bit) != 0
}

#[cfg(all(
    unix,
    not(target_os = "linux"),
    not(all(target_os = "macos", target_pointer_width = "64"))
))]
fn unix_ignores_sigint(_pid: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    #[test]
    fn managed_interruption_error_never_includes_raw_cut_output() {
        let observer = ProcessObserver {
            output: Arc::new(|_, _, _| {}),
            redacted_output: Arc::new(|| "[REDACTED]".into()),
            interrupt: Arc::new(AtomicBool::new(false)),
            grace: Duration::from_millis(50),
            capture_bytes: 512,
            stdin_slot: None,
        };
        let capture = Ok(PipeCapture {
            bytes: b"raw-secret-fragment".to_vec(),
            discarded_bytes: 99,
        });
        let error = process_error_with_output(
            io::Error::other("termination unconfirmed"),
            &capture,
            &capture,
            Some(&observer),
        )
        .to_string();
        assert!(!error.contains("raw-secret"));
        assert!(error.contains("termination unconfirmed") && error.contains("[REDACTED]"));
    }
    #[test]
    fn interruption_error_preserves_captured_output_and_limits() {
        let stdout = Ok(PipeCapture {
            bytes: b"partial stdout".to_vec(),
            discarded_bytes: 7,
        });
        let stderr = Ok(PipeCapture {
            bytes: b"partial stderr".to_vec(),
            discarded_bytes: 0,
        });
        let error = process_error_with_output(
            io::Error::new(io::ErrorKind::TimedOut, "termination unconfirmed"),
            &stdout,
            &stderr,
            None,
        );
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let message = error.to_string();
        assert!(message.contains("termination unconfirmed"));
        assert!(message.contains("stdout:\npartial stdout"));
        assert!(message.contains("stderr:\npartial stderr"));
        assert!(message.contains("7 bytes omitted"));
    }

    #[test]
    fn interruption_error_keeps_other_stream_when_one_reader_fails() {
        let error = process_error_with_output(
            io::Error::other("termination unconfirmed"),
            &Ok(PipeCapture {
                bytes: b"completed effect receipt".to_vec(),
                discarded_bytes: 0,
            }),
            &Err(io::Error::other("broken reader")),
            None,
        );
        let message = error.to_string();
        assert!(message.contains("completed effect receipt"));
        assert!(message.contains("capture failed: broken reader"));
    }

    #[test]
    #[ignore = "subprocess fixture"]
    fn inherited_pipe_holder() {
        std::thread::sleep(Duration::from_secs(3));
    }

    #[test]
    #[ignore = "subprocess fixture"]
    fn pipe_marker_writer() {
        let signal = std::env::var_os("SLIM_TEST_PIPE_SIGNAL").unwrap();
        std::io::stdout()
            .write_all(b"pipe-marker-before-cancel\n")
            .unwrap();
        std::io::stdout().flush().unwrap();
        fs::write(signal, b"ready").unwrap();
        std::thread::sleep(Duration::from_secs(3));
    }

    #[test]
    fn cancelled_reader_drains_bytes_already_in_pipe() {
        let signal = std::env::temp_dir().join(format!(
            "slim-pipe-marker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "process::tests::pipe_marker_writer", "--ignored"])
            .env("SLIM_TEST_PIPE_SIGNAL", &signal)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !signal.exists() && started.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(signal.exists(), "fixture did not write its marker");
        let stop = CancellationToken::new();
        stop.cancel();
        let capture = read_pipe(
            child.stdout.take().unwrap(),
            PipeKind::Stdout,
            1024,
            Arc::new(Mutex::new(PipeProgress::default())),
            stop,
            None,
        );
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(signal);
        assert!(
            capture
                .unwrap()
                .bytes
                .windows(b"pipe-marker-before-cancel".len())
                .any(|window| window == b"pipe-marker-before-cancel"),
            "already-written marker was lost"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_pipe_drains_buffered_bytes_on_hup_and_unparks_caller() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "printf 'hello-hup\\n'"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn writer");
        let stdout = child.stdout.take().expect("stdout pipe");
        let status = child.wait().expect("wait writer");
        assert!(status.success());

        // Spawn reader on a separate thread after writer closed (POLLIN | POLLHUP);
        // verify it drains buffered bytes and unparks this thread via its Drop guard.
        let started = Instant::now();
        let reader = spawn_pipe_reader(
            stdout,
            PipeKind::Stdout,
            1024,
            Arc::new(Mutex::new(PipeProgress::default())),
            CancellationToken::new(),
            Some(std::thread::current()),
        );
        while !reader.is_finished() && started.elapsed() < Duration::from_secs(2) {
            std::thread::park_timeout(Duration::from_secs(1));
        }
        assert!(reader.is_finished(), "reader did not unpark/finish in time");
        let capture = reader.join().expect("join").expect("pipe capture");
        assert_eq!(capture.bytes, b"hello-hup\n");
    }

    #[cfg(unix)]
    #[test]
    fn continuous_flood_still_stops_on_timeout_and_cancellation() {
        let started = Instant::now();
        let res = ProcessRunner::default()
            .run(ProcessRequest {
                cwd: std::env::current_dir().unwrap(),
                program: OsString::from("sh").into(),
                args: vec![OsString::from("-c"), OsString::from("yes flooded_line")],
                timeout: Duration::from_millis(120),
                cancellation: None,
                output_budget: ProcessOutputBudget::per_stream(1024),
            })
            .expect("flood timeout");
        assert!(res.timed_out);
        assert!(started.elapsed() < Duration::from_secs(2), "hung: {:?}", started.elapsed());

        let token = CancellationToken::new();
        let cancel_clone = token.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            cancel_clone.cancel();
        });
        let started_cancel = Instant::now();
        let res_cancel = ProcessRunner::default()
            .run(ProcessRequest {
                cwd: std::env::current_dir().unwrap(),
                program: OsString::from("sh").into(),
                args: vec![OsString::from("-c"), OsString::from("yes flooded_line")],
                timeout: Duration::from_secs(10),
                cancellation: Some(token),
                output_budget: ProcessOutputBudget::per_stream(1024),
            })
            .expect("flood cancel");
        assert!(res_cancel.cancelled);
        assert!(
            started_cancel.elapsed() < Duration::from_secs(2),
            "cancel hung under continuous output: {:?}",
            started_cancel.elapsed()
        );
    }

    #[test]
    #[ignore = "subprocess fixture"]
    fn inherited_pipe_parent() {
        // This subprocess fixture must exit before its child to reproduce
        // inherited pipes surviving their original parent. The holder exits
        // after three seconds; waiting here would remove the regression.
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "process::tests::inherited_pipe_holder",
            "--ignored",
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        #[allow(clippy::zombie_processes)]
        let _child = command.spawn().unwrap();
    }

    #[test]
    fn timeout_includes_pipes_inherited_by_a_descendant() {
        let started = Instant::now();
        let result = ProcessRunner::default().run(ProcessRequest {
            cwd: std::env::current_dir().unwrap(),
            program: std::env::current_exe().unwrap(),
            args: [
                "--exact",
                "process::tests::inherited_pipe_parent",
                "--ignored",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
            timeout: Duration::from_millis(250),
            cancellation: None,
            output_budget: ProcessOutputBudget::per_stream(1024),
        });
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "pipe wait escaped timeout: {:?}",
            started.elapsed()
        );
        assert!(result.is_err() || result.unwrap().timed_out);
    }

    #[test]
    fn a_finished_command_does_not_wait_for_a_descendant_holding_its_pipes() {
        // The parent exits at once; its child keeps the pipes for three
        // seconds. The run ends with the parent's own status after the drain
        // window, long before the timeout, and says the capture was cut.
        let started = Instant::now();
        let result = ProcessRunner::default()
            .run(ProcessRequest {
                cwd: std::env::current_dir().unwrap(),
                program: std::env::current_exe().unwrap(),
                args: [
                    "--exact",
                    "process::tests::inherited_pipe_parent",
                    "--ignored",
                ]
                .into_iter()
                .map(OsString::from)
                .collect(),
                timeout: Duration::from_secs(60),
                cancellation: None,
                output_budget: ProcessOutputBudget::per_stream(1024),
            })
            .expect("the command itself finished");
        assert!(
            started.elapsed() < POST_EXIT_DRAIN + Duration::from_secs(1),
            "waited for the descendant: {:?}",
            started.elapsed()
        );
        assert!(!result.timed_out);
        assert!(result.output.status.success());
        assert!(result.capture_may_be_incomplete);
    }

    #[cfg(unix)]
    #[test]
    fn normal_exit_and_timeout_preserve_nohup_background_daemon() {
        // 1. Normal exit keeps `nohup ... &` daemon alive after `ProcessRunner::run` returns.
        let result = ProcessRunner::default()
            .run(ProcessRequest {
                cwd: std::env::current_dir().unwrap(),
                program: OsString::from("sh").into(),
                args: vec![
                    OsString::from("-c"),
                    OsString::from("nohup sleep 30 >/dev/null 2>&1 & echo $!"),
                ],
                timeout: Duration::from_secs(5),
                cancellation: None,
                output_budget: ProcessOutputBudget::per_stream(1024),
            })
            .expect("spawn daemon");
        assert!(result.output.status.success());
        let daemon_pid: i32 = String::from_utf8_lossy(&result.output.stdout)
            .trim()
            .parse()
            .expect("daemon pid");
        let alive_after_normal = unsafe { libc::kill(daemon_pid, 0) } == 0;
        let _ = unsafe { libc::kill(daemon_pid, libc::SIGKILL) };
        assert!(
            alive_after_normal,
            "nohup background daemon {daemon_pid} was killed on normal shell exit"
        );

        // 2. Timeout stops foreground sleep while keeping `nohup ... &` daemon alive.
        let pid_file = std::env::temp_dir().join(format!(
            "slim-daemon-timeout-{}-{}.pid",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let script = format!(
            "nohup sleep 30 >/dev/null 2>&1 & echo $! > '{}' ; sleep 30",
            pid_file.display()
        );
        let timed = ProcessRunner::default()
            .run(ProcessRequest {
                cwd: std::env::current_dir().unwrap(),
                program: OsString::from("sh").into(),
                args: vec![OsString::from("-c"), OsString::from(script)],
                timeout: Duration::from_millis(250),
                cancellation: None,
                output_budget: ProcessOutputBudget::per_stream(1024),
            })
            .expect("timeout run");
        assert!(timed.timed_out);
        let pid_text = fs::read_to_string(&pid_file).expect("pid file written");
        let _ = fs::remove_file(&pid_file);
        let bg_pid: i32 = pid_text.trim().parse().expect("bg pid");
        let alive_after_timeout = unsafe { libc::kill(bg_pid, 0) } == 0;
        let _ = unsafe { libc::kill(bg_pid, libc::SIGKILL) };
        assert!(
            alive_after_timeout,
            "nohup background daemon {bg_pid} was killed on foreground timeout"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_terminates_process_group_without_blocking() {
        let runner = ProcessRunner::new(ExecutableResolver::with_environment("".into(), "".into()));
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let started = Instant::now();
        let output = runner
            .run(ProcessRequest {
                cwd: std::env::current_dir().unwrap(),
                program: std::env::current_exe().unwrap(),
                args: [
                    "--exact",
                    "process::tests::inherited_pipe_holder",
                    "--ignored",
                ]
                .into_iter()
                .map(OsString::from)
                .collect(),
                timeout: Duration::from_secs(30),
                cancellation: Some(cancellation),
                output_budget: ProcessOutputBudget::per_stream(1024),
            })
            .expect("tree termination is a syscall and needs no external utility");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(output.cancelled);
    }

    #[cfg(unix)]
    fn spawn_in_new_group(script: &str) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("sh")
            .args(["-c", script])
            .process_group(0)
            .spawn()
            .expect("spawn")
    }

    /// Runs in its own test process (see the parent branch): killing every
    /// registered group must not reach other tests' children.
    #[cfg(unix)]
    #[test]
    fn kill_live_process_groups_kills_registered_groups() {
        use std::os::unix::process::ExitStatusExt;
        if std::env::var_os("SLIM_KILL_LIVE_GROUPS_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process::tests::kill_live_process_groups_kills_registered_groups",
                ])
                .env("SLIM_KILL_LIVE_GROUPS_CHILD", "1")
                .output()
                .expect("child test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
            return;
        }
        let mut child = spawn_in_new_group("sleep 30 & wait");
        live_groups::register(child.id() as i32);
        kill_live_process_groups();
        let status = child.wait().expect("wait");
        live_groups::unregister(child.id() as i32);
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    #[cfg(unix)]
    #[test]
    fn terminate_process_tree_kills_a_live_group() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = spawn_in_new_group("sleep 30 & wait");
        terminate_process_tree(child.id()).expect("kill live group");
        let status = child.wait().expect("wait");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    #[cfg(unix)]
    #[test]
    fn terminate_process_tree_accepts_a_zombie_only_group() {
        // The leader exits but is not reaped: macOS answers EPERM to kill(-pgid).
        let mut child = spawn_in_new_group("exit 0");
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waits for this child's exit without reaping it.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0, "{}", io::Error::last_os_error());
        terminate_process_tree(child.id()).expect("zombie-only group is already dead");
        assert!(child.wait().expect("wait").success());
    }

    #[cfg(unix)]
    #[test]
    fn terminate_process_tree_accepts_a_missing_group() {
        terminate_process_tree(i32::MAX as u32).expect("missing group is already dead");
    }
    fn temp_root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "slim-executable-resolver-{}-{name}",
            std::process::id()
        ))
    }

    #[cfg(unix)]
    #[test]
    fn resolver_skips_non_executable_unix_candidates() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("unix-executable");
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(&first).expect("first");
        fs::create_dir_all(&second).expect("second");
        let blocked = first.join("fixture");
        let executable = second.join("fixture");
        fs::write(&blocked, b"blocked").expect("blocked");
        fs::write(&executable, b"executable").expect("executable");
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o644)).expect("blocked mode");
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))
            .expect("executable mode");
        let resolver = ExecutableResolver::with_environment(
            std::env::join_paths([&first, &second]).expect("PATH"),
            OsString::new(),
        );

        assert_eq!(
            resolver.resolve("fixture").expect("resolve"),
            Some(executable)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resolver_caches_by_environment_without_where_processes() {
        let root = temp_root("cache");
        fs::create_dir_all(&root).expect("root");
        // Unix resolution requires the execute bit.
        let write_executable = |path: &Path, bytes: &[u8]| {
            fs::write(path, bytes).expect("executable");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("mode");
            }
        };
        let executable = root.join(if cfg!(windows) { "fake.EXE" } else { "fake" });
        write_executable(&executable, b"fake");
        let resolver = ExecutableResolver::with_environment(
            std::env::join_paths([&root]).expect("PATH"),
            OsString::from(if cfg!(windows) { ".EXE" } else { "" }),
        );

        assert_eq!(resolver.resolve("fake").expect("resolve"), Some(executable));
        assert_eq!(resolver.resolve("missing").expect("negative"), None);
        write_executable(
            &root.join(if cfg!(windows) {
                "missing.EXE"
            } else {
                "missing"
            }),
            b"late",
        );
        assert_eq!(resolver.resolve("missing").expect("cached negative"), None);
        resolver.bump_generation();
        assert!(resolver.resolve("missing").expect("invalidated").is_some());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn resolver_skips_extensionless_shell_shim_for_path_ext_candidate() {
        let root = temp_root("windows-shim");
        fs::create_dir_all(&root).expect("root");
        let shim = root.join("shim");
        let command = root.join("shim.CMD");
        fs::write(&shim, b"#!/bin/sh\nexec node \"$@\"\n").expect("shim");
        fs::write(&command, b"@echo off\r\n").expect("command shim");
        let resolver = ExecutableResolver::with_environment(
            std::env::join_paths([&root]).expect("PATH"),
            OsString::from(".COM;.EXE;.BAT;.CMD"),
        );

        assert_eq!(
            resolver.resolve("shim").expect("resolve"),
            Some(command.clone())
        );
        assert_eq!(
            resolver.resolve(&shim).expect("absolute shim"),
            Some(command)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn resolved_cmd_shim_spawns_without_win32_error_193() {
        use std::process::{Command, Stdio};

        let root = temp_root("cmd-shim-spawn");
        fs::create_dir_all(&root).expect("root");
        let shim = root.join("shim");
        let command = root.join("shim.CMD");
        fs::write(&shim, b"#!/bin/sh\nexit 1\n").expect("shim");
        fs::write(&command, b"@echo off\r\necho SHIM_OK\r\n").expect("command shim");
        let resolver = ExecutableResolver::with_environment(
            std::env::join_paths([&root]).expect("PATH"),
            OsString::from(".COM;.EXE;.BAT;.CMD"),
        );
        let resolved = resolver.resolve("shim").expect("resolve").expect("found");
        assert_eq!(resolved, command);

        let mut process = Command::new(&resolved);
        process
            .current_dir(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (child, _job) = super::windows_job::Job::spawn(&mut process).expect("spawn");
        let output = child.wait_with_output().expect("wait");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "shim spawn failed: {output:?} stdout={stdout}"
        );
        assert!(
            stdout.contains("SHIM_OK"),
            "expected cmd shim output, got {stdout:?}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn resolver_accepts_extensionless_pe_image() {
        let root = temp_root("windows-pe");
        fs::create_dir_all(&root).expect("root");
        let executable = root.join("bare");
        fs::write(&executable, b"MZ\x90\x00").expect("pe image");
        let resolver = ExecutableResolver::with_environment(
            std::env::join_paths([&root]).expect("PATH"),
            OsString::from(".COM;.EXE;.BAT;.CMD"),
        );

        assert_eq!(resolver.resolve("bare").expect("resolve"), Some(executable));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn process_runner_applies_anti_noise_env_defaults() {
        let runner = ProcessRunner::default();
        let (program, args): (PathBuf, Vec<OsString>) = if cfg!(windows) {
            (
                PathBuf::from("cmd.exe"),
                [
                    "/C",
                    "echo PYTHONIOENCODING=%PYTHONIOENCODING%&echo NO_COLOR=%NO_COLOR%&echo CLICOLOR=%CLICOLOR%&echo GIT_PAGER=%GIT_PAGER%&echo PAGER=%PAGER%&echo CARGO_TERM_PROGRESS_WHEN=%CARGO_TERM_PROGRESS_WHEN%",
                ]
                .into_iter()
                .map(OsString::from)
                .collect(),
            )
        } else {
            (
                PathBuf::from("/bin/sh"),
                [
                    "-c",
                    "printf 'PYTHONIOENCODING=%s\\nNO_COLOR=%s\\nCLICOLOR=%s\\nGIT_PAGER=%s\\nPAGER=%s\\nCARGO_TERM_PROGRESS_WHEN=%s\\n' \"$PYTHONIOENCODING\" \"$NO_COLOR\" \"$CLICOLOR\" \"$GIT_PAGER\" \"$PAGER\" \"$CARGO_TERM_PROGRESS_WHEN\"",
                ]
                .into_iter()
                .map(OsString::from)
                .collect(),
            )
        };
        let out = runner
            .run_observed(
                ProcessRequest {
                    cwd: std::env::temp_dir(),
                    program,
                    args,
                    timeout: Duration::from_secs(5),
                    cancellation: None,
                    output_budget: ProcessOutputBudget::per_stream(16 * 1024),
                },
                |_| {},
                None,
            )
            .expect("spawn child");
        let stdout = String::from_utf8_lossy(&out.output.stdout);
        for (key, default) in [
            ("PYTHONIOENCODING", "utf-8"),
            ("NO_COLOR", "1"),
            ("CLICOLOR", "0"),
            ("GIT_PAGER", "cat"),
            ("PAGER", "cat"),
            ("CARGO_TERM_PROGRESS_WHEN", "never"),
        ] {
            let expected = std::env::var(key).unwrap_or_else(|_| default.to_owned());
            assert!(
                stdout.contains(&format!("{key}={expected}")),
                "missing {key}={expected} in {stdout:?}"
            );
        }
    }
}
