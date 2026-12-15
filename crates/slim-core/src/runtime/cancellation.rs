use super::*;

#[derive(Clone)]
pub struct CancellationToken(pub(super) Arc<CancellationState>);

#[cfg(unix)]
type CancelWakeSlot = std::sync::Arc<std::sync::Mutex<Option<std::os::fd::OwnedFd>>>;

pub(super) struct CancellationState {
    cancelled: AtomicBool,
    notify: Notify,
    mcp: McpCancellation,
    pub(super) native_work: AtomicUsize,
    background_work: AtomicUsize,
    native_idle: Notify,
    children: std::sync::Mutex<Vec<std::sync::Weak<CancellationState>>>,
    #[cfg(unix)]
    wake_pipes: std::sync::Mutex<Vec<std::sync::Weak<std::sync::Mutex<Option<std::os::fd::OwnedFd>>>>>,
}

#[cfg(unix)]
pub(crate) struct CancelWakePipe {
    read_fd: std::os::fd::OwnedFd,
    write_slot: CancelWakeSlot,
}

#[cfg(unix)]
impl CancelWakePipe {
    pub(crate) fn raw_fd(&self) -> libc::c_int {
        use std::os::fd::AsRawFd;
        self.read_fd.as_raw_fd()
    }
}

#[cfg(unix)]
impl Drop for CancelWakePipe {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.write_slot.lock() {
            *guard = None;
        }
    }
}

pub(super) struct NativeWorkGuard {
    token: CancellationToken,
    background: bool,
}

impl Drop for NativeWorkGuard {
    fn drop(&mut self) {
        let state = &self.token.0;
        let count = if self.background {
            &state.background_work
        } else {
            &state.native_work
        };
        if count.fetch_sub(1, Ordering::AcqRel) == 1 {
            state.native_idle.notify_waiters();
        }
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        Self(Arc::new(CancellationState {
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
            mcp: McpCancellation::new(),
            native_work: AtomicUsize::new(0),
            background_work: AtomicUsize::new(0),
            native_idle: Notify::new(),
            children: std::sync::Mutex::new(Vec::new()),
            #[cfg(unix)]
            wake_pipes: std::sync::Mutex::new(Vec::new()),
        }))
    }

    #[cfg(unix)]
    pub(crate) fn wake_pipe(&self) -> Option<CancelWakePipe> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` points to valid 2-element stack buffer.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        for fd in fds {
            // SAFETY: freshly created valid pipe fds.
            unsafe {
                let fd_flags = libc::fcntl(fd, libc::F_GETFD);
                if fd_flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                }
                let fl = libc::fcntl(fd, libc::F_GETFL);
                if fl >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
            }
        }
        // SAFETY: pipe fds are newly created and owned uniquely here.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: write end owned uniquely here.
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        if self.is_cancelled() {
            // SAFETY: write_fd is valid non-blocking pipe write end.
            let _ = unsafe { libc::write(write_fd.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
        }
        let write_slot = Arc::new(std::sync::Mutex::new(Some(write_fd)));
        {
            let mut guard = self
                .0
                .wake_pipes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.retain(|weak| weak.strong_count() > 0);
            guard.push(Arc::downgrade(&write_slot));
        }
        if self.is_cancelled() {
            if let Ok(guard) = write_slot.lock() {
                if let Some(fd) = guard.as_ref() {
                    let _ = unsafe { libc::write(fd.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
                }
            }
        }
        Some(CancelWakePipe {
            read_fd,
            write_slot,
        })
    }

    pub(super) fn child(&self) -> Self {
        let child = Self::new();
        if self.is_cancelled() {
            child.cancel();
            return child;
        }
        {
            let mut guard = self
                .0
                .children
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.retain(|weak| weak.strong_count() > 0);
            guard.push(Arc::downgrade(&child.0));
        }
        if self.is_cancelled() {
            child.cancel();
        }
        child
    }

    pub fn cancel(&self) {
        if !self.0.cancelled.swap(true, Ordering::AcqRel) {
            self.0.notify.notify_waiters();
            self.0.mcp.cancel();
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                let pipes = {
                    let mut guard = self
                        .0
                        .wake_pipes
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    std::mem::take(&mut *guard)
                };
                for weak in pipes {
                    if let Some(slot) = weak.upgrade() {
                        if let Ok(guard) = slot.lock() {
                            if let Some(fd) = guard.as_ref() {
                                // SAFETY: non-blocking write end still open inside slot mutex.
                                let _ = unsafe {
                                    libc::write(fd.as_raw_fd(), [1u8].as_ptr().cast(), 1)
                                };
                            }
                        }
                    }
                }
            }
            let children = {
                let mut guard = self
                    .0
                    .children
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                std::mem::take(&mut *guard)
            };
            for weak in children {
                if let Some(child_state) = weak.upgrade() {
                    CancellationToken(child_state).cancel();
                }
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    pub(super) fn mcp_cancellation(&self) -> McpCancellation {
        self.0.mcp.clone()
    }

    pub async fn cancelled(&self) {
        let notified = self.0.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }

    /// Resolves on cancellation; without a token it never resolves. For
    /// `select!` arms that race an operation against an optional token.
    pub(crate) async fn cancelled_or_pending(token: Option<Self>) {
        match token {
            Some(token) => token.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    }

    pub(super) fn track_native_work(&self) -> NativeWorkGuard {
        self.0.native_work.fetch_add(1, Ordering::AcqRel);
        NativeWorkGuard {
            token: self.clone(),
            background: false,
        }
    }

    pub(super) fn track_background_work(&self) -> NativeWorkGuard {
        self.0.background_work.fetch_add(1, Ordering::AcqRel);
        NativeWorkGuard {
            token: self.clone(),
            background: true,
        }
    }

    pub(super) async fn wait_for_foreground_work(&self) {
        loop {
            let notified = self.0.native_idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.0.native_work.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Aborting an async task does not stop its blocking native worker.
    /// Hosts must wait for these workers before acknowledging cancellation.
    pub async fn wait_for_native_work(&self) {
        loop {
            let notified = self.0.native_idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.0.native_work.load(Ordering::Acquire) == 0
                && self.0.background_work.load(Ordering::Acquire) == 0
            {
                return;
            }
            notified.await;
        }
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for CancellationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CancellationToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl PartialEq for CancellationToken {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for CancellationToken {}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_child_propagates_and_waiters_never_miss_wakeups() {
        for _ in 0..64 {
            let parent = CancellationToken::new();
            let child = parent.child();
            let guard = parent.track_native_work();

            let cancel_handle = tokio::spawn({
                let child = child.clone();
                async move { child.cancelled().await }
            });
            let work_handle = tokio::spawn({
                let parent = parent.clone();
                async move { parent.wait_for_native_work().await }
            });
            tokio::task::yield_now().await;
            parent.cancel();
            drop(guard);

            tokio::time::timeout(std::time::Duration::from_secs(2), cancel_handle)
                .await
                .expect("child cancelled without lost wakeup")
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(2), work_handle)
                .await
                .expect("native work drain without lost wakeup")
                .unwrap();
            assert!(child.is_cancelled());
        }
    }
}
