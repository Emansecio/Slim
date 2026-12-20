mod anthropic;
mod antigravity_cli;
pub mod browser;
pub mod callback;
mod codex;
mod devin;
pub mod pkce;
#[cfg(test)]
pub(crate) mod store;
#[cfg(not(test))]
mod store;
mod token;
mod types;
mod xai;


use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

use store::{AuthEntrySnapshot, RefreshGuard};

pub use browser::{BrowserLauncher, SystemBrowser};
pub use codex::account_id as codex_account_id;
pub use store::OAuthStore;
pub use types::{OAuthCredential, OAuthEndpoints, OAuthError, OAuthProgress, OAuthProvider};

const MAX_OAUTH_RESPONSE_BYTES: usize = 64 * 1024;
const OAUTH_BLOCKING_REFRESH_MS: u64 = 30_000;
const OAUTH_BACKGROUND_REFRESH_MS: u64 = 10 * 60 * 1000;
const OAUTH_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(35);
const SHUTTING_DOWN_BIT: usize = 1usize << (usize::BITS - 1);
const OWNER_COUNT_MASK: usize = !SHUTTING_DOWN_BIT;
const REFRESH_WAITING: u8 = 0;
const REFRESH_DISPATCHED: u8 = 1;
const REFRESH_COMPLETE: u8 = 2;
const REFRESH_CANCELLED: u8 = 3;
const REFRESH_BACKGROUND: u8 = 4;

type RefreshWindow = Option<(OAuthCredential, u64)>;

pub struct FreshCredential {
    pub credential: OAuthCredential,
    pub persistence_warning: Option<String>,
}

impl fmt::Debug for FreshCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FreshCredential")
            .field("credential", &self.credential)
            .field("persistence_warning", &self.persistence_warning)
            .finish()
    }
}

/// A supervised OAuth preparation. Dropping it cancels before HTTP
/// A supervised OAuth preparation. Dropping it cancels work before HTTP
/// dispatch; once dispatch starts, the service keeps the transaction alive.
pub struct OAuthCredentialRequest {
    control: Arc<RefreshControl>,
    receiver: Option<oneshot::Receiver<Result<FreshCredential, OAuthError>>>,
    cancel_on_drop: bool,
}

impl OAuthCredentialRequest {
    pub async fn wait(mut self) -> Result<FreshCredential, OAuthError> {
        let receiver = self
            .receiver
            .take()
            .expect("OAuth credential request can only be awaited once");
        let result = receiver.await.unwrap_or_else(|_| {
            Err(OAuthError::Store(
                "OAuth supervisor ended unexpectedly".into(),
            ))
        });
        if result.is_ok() {
            self.cancel_on_drop = false;
        }
        result
    }

    pub fn cancel(&self) {
        self.control.cancel_before_dispatch();
    }
}

impl Drop for OAuthCredentialRequest {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            self.control.cancel_before_dispatch();
        }
    }
}

#[derive(Clone)]
struct OAuthWorker {
    endpoints: OAuthEndpoints,
    browser: Arc<dyn BrowserLauncher>,
    store: OAuthStore,
    refresh_gate: Arc<[AsyncMutex<()>; 4]>,
    shared: Arc<Mutex<OAuthSharedState>>,
    warning_notify: Arc<tokio::sync::Notify>,
    background_inflight: Arc<[AtomicBool; 4]>,
    lifecycle: Arc<OAuthLifecycle>,
}

fn oauth_http_client() -> Result<reqwest::Client, OAuthError> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .pool_idle_timeout(Duration::from_secs(600))
        .http2_keep_alive_interval(Duration::from_secs(30))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(true)
        .build()
        .map_err(|_| OAuthError::Transport("OAuth HTTP client creation failed".into()))?;
    Ok(CLIENT.get_or_init(|| client).clone())
}

type SharedWorkerCell = Mutex<Option<(std::path::PathBuf, OAuthWorker)>>;

pub struct OAuthService {
    worker: OAuthWorker,
    lifecycle: Arc<OAuthLifecycle>,
}

impl Clone for OAuthService {
    fn clone(&self) -> Self {
        self.lifecycle.acquire_owner();
        Self {
            worker: self.worker.clone(),
            lifecycle: Arc::clone(&self.lifecycle),
        }
    }
}

impl Drop for OAuthService {
    fn drop(&mut self) {
        if self.lifecycle.release_owner() {
            self.lifecycle.request_shutdown();
        }
    }
}

impl OAuthService {
    pub fn production() -> Result<Self, OAuthError> {
        // Share one production OAuthService across embedded engines so
        // `last_verified` stat caches and refresh gates are shared process-wide
        // without artificially pinning owner count (`OA-2`).
        static SHARED: std::sync::OnceLock<SharedWorkerCell> = std::sync::OnceLock::new();
        let store = OAuthStore::default_path()?;
        let cell = SHARED.get_or_init(|| Mutex::new(None));
        Self::acquire_shared_production(cell, store)
    }

    fn acquire_shared_production(
        cell: &SharedWorkerCell,
        store: OAuthStore,
    ) -> Result<Self, OAuthError> {
        let path = store.path().to_path_buf();
        {
            let guard = lock_mutex(cell);
            if let Some((cached_path, worker)) = guard.as_ref() {
                if *cached_path == path && worker.lifecycle.try_acquire_owner() {
                    return Ok(Self {
                        worker: worker.clone(),
                        lifecycle: Arc::clone(&worker.lifecycle),
                    });
                }
            }
        }
        let service = Self::new(
            OAuthEndpoints::default(),
            Arc::new(SystemBrowser),
            store,
        )?;
        let mut guard = lock_mutex(cell);
        if let Some((cached_path, existing)) = guard.as_ref() {
            if *cached_path == path && existing.lifecycle.try_acquire_owner() {
                return Ok(Self {
                    worker: existing.clone(),
                    lifecycle: Arc::clone(&existing.lifecycle),
                });
            }
        }
        *guard = Some((path, service.worker.clone()));
        Ok(service)
    }

    pub fn new(
        endpoints: OAuthEndpoints,
        browser: Arc<dyn BrowserLauncher>,
        store: OAuthStore,
    ) -> Result<Self, OAuthError> {
        let lifecycle = Arc::new(OAuthLifecycle::new());
        let worker = OAuthWorker {
            endpoints,
            browser,
            store,
            refresh_gate: Arc::new([
                AsyncMutex::new(()),
                AsyncMutex::new(()),
                AsyncMutex::new(()),
                AsyncMutex::new(()),
            ]),
            shared: Arc::new(Mutex::new(OAuthSharedState::new())),
            warning_notify: Arc::new(tokio::sync::Notify::new()),
            background_inflight: Arc::new([
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
            ]),
            lifecycle: Arc::clone(&lifecycle),
        };
        Ok(Self { worker, lifecycle })
    }

    pub fn active(&self) -> Result<Option<(OAuthProvider, OAuthCredential)>, OAuthError> {
        let active = self.worker.store.active()?;
        if let Some((provider, _)) = active.as_ref() {
            self.worker.note_store_credential_seen(*provider);
        }
        Ok(active)
    }

    pub fn credential(
        &self,
        provider: OAuthProvider,
    ) -> Result<Option<OAuthCredential>, OAuthError> {
        let credential = self.worker.store.credential(provider)?;
        if credential.is_some() {
            self.worker.note_store_credential_seen(provider);
        }
        Ok(credential)
    }

    pub fn activate(
        &self,
        provider: OAuthProvider,
        credential: &OAuthCredential,
    ) -> Result<(), OAuthError> {
        let _store_guard = self.worker.store.lock_exclusive()?;
        self.worker.store.save_locked(provider, credential)?;
        self.worker.invalidate_local_locked(provider);
        Ok(())
    }

    async fn activate_async(
        &self,
        provider: OAuthProvider,
        credential: OAuthCredential,
    ) -> Result<(), OAuthError> {
        let service = self.clone();
        tokio::task::spawn_blocking(move || service.activate(provider, &credential))
            .await
            .map_err(|_| OAuthError::Store("OAuth activation task failed".into()))?
    }

    pub fn save_api_key(&self, provider: &str, key: &str) -> Result<(), OAuthError> {
        self.worker.store.save_api_key(provider, key)?;
        if let Some(oauth_provider) = store::parse_provider(provider) {
            self.worker.invalidate_local(oauth_provider);
        }
        Ok(())
    }

    pub fn activate_api_key(&self, provider: &str) -> Result<Option<String>, OAuthError> {
        let key = self.worker.store.activate_api_key(provider)?;
        if key.is_some() {
            if let Some(oauth_provider) = store::parse_provider(provider) {
                self.worker.invalidate_local(oauth_provider);
            }
        }
        Ok(key)
    }

    pub fn remove_api_key(&self, provider: &str) -> Result<(), OAuthError> {
        self.worker.store.remove_api_key(provider)?;
        if let Some(oauth_provider) = store::parse_provider(provider) {
            self.worker.invalidate_local(oauth_provider);
        }
        Ok(())
    }

    pub(crate) fn store_path(&self) -> &std::path::Path {
        self.worker.store.path()
    }

    pub(crate) fn note_store_credential_seen(&self, provider: OAuthProvider) {
        self.worker.note_store_credential_seen(provider);
    }

    pub(crate) fn warning_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.worker.warning_notify)
    }

    pub fn active_provider_key(&self) -> Result<Option<String>, OAuthError> {
        self.worker.store.active_provider_key()
    }

    pub async fn login(
        &self,
        provider: OAuthProvider,
        progress: mpsc::UnboundedSender<OAuthProgress>,
        cancel: watch::Receiver<bool>,
    ) -> Result<OAuthCredential, OAuthError> {
        let client = oauth_http_client()?;
        let credential = match provider {
            OAuthProvider::Anthropic => {
                anthropic::login(
                    &client,
                    &self.worker.endpoints,
                    self.worker.browser.clone(),
                    &progress,
                    cancel,
                )
                .await?
            }
            OAuthProvider::OpenAiCodex => {
                codex::login(
                    &client,
                    &self.worker.endpoints,
                    self.worker.browser.clone(),
                    &progress,
                    cancel,
                )
                .await?
            }
            OAuthProvider::Xai => {
                xai::login(
                    &client,
                    &self.worker.endpoints,
                    self.worker.browser.clone(),
                    &progress,
                    cancel,
                )
                .await?
            }
            OAuthProvider::AntigravityCli => {
                return Err(OAuthError::Callback(
                    "Antigravity CLI requires manual code paste; use login_antigravity_cli".into(),
                ));
            }
        };
        self.activate_async(provider, credential.clone()).await?;
        Ok(credential)
    }

    /// Interactive sign-in for Antigravity CLI (`agy acp --login`), receiving the
    /// pasted authorization code / callback URL through `manual_code_rx`.
    pub async fn login_antigravity_cli(
        &self,
        progress: mpsc::UnboundedSender<OAuthProgress>,
        cancel: watch::Receiver<bool>,
        manual_code_rx: oneshot::Receiver<String>,
    ) -> Result<OAuthCredential, OAuthError> {
        let client = oauth_http_client()?;
        let credential = antigravity_cli::login(
            &client,
            self.worker.browser.clone(),
            &progress,
            cancel,
            manual_code_rx,
        )
        .await?;
        self.activate_async(OAuthProvider::AntigravityCli, credential.clone())
            .await?;
        Ok(credential)
    }

    /// Browser sign-in for Devin. Its session token never refreshes, so the
    /// caller stores it as the provider's key instead of an OAuth credential.
    pub async fn login_devin(
        &self,
        progress: mpsc::UnboundedSender<OAuthProgress>,
        cancel: watch::Receiver<bool>,
    ) -> Result<OAuthCredential, OAuthError> {
        let client = oauth_http_client()?;
        devin::login(
            &client,
            &self.worker.endpoints,
            self.worker.browser.clone(),
            &progress,
            cancel,
        )
        .await
    }

    /// Starts a supervised credential preparation. Dropping the returned
    /// request cancels before dispatch but only detaches the waiter afterward.
    pub fn request_fresh_credential(
        &self,
        provider: OAuthProvider,
        credential: OAuthCredential,
    ) -> Result<OAuthCredentialRequest, OAuthError> {
        self.request_fresh_credential_with_options(provider, credential, true)
    }

    fn request_fresh_credential_with_options(
        &self,
        provider: OAuthProvider,
        credential: OAuthCredential,
        allow_background: bool,
    ) -> Result<OAuthCredentialRequest, OAuthError> {
        let control = Arc::new(RefreshControl::new(provider));
        let (sender, receiver) = oneshot::channel();
        let worker = self.worker.clone();
        let task_control = Arc::clone(&control);
        let task = async move {
            let _completion = JobCompletion(Arc::clone(&task_control), false);
            let result = worker
                .prepare_credential(
                    provider,
                    credential,
                    task_control,
                    OAUTH_BLOCKING_REFRESH_MS,
                    allow_background,
                )
                .await;
            let _ = sender.send(result);
        };
        self.lifecycle.spawn(Arc::clone(&control), task)?;
        Ok(OAuthCredentialRequest {
            control,
            receiver: Some(receiver),
            cancel_on_drop: true,
        })
    }

    /// Zero-allocation synchronous fast path: returns immediately without
    /// spawning a supervisor task or running `fs::symlink_metadata` when the
    /// in-memory credential is well clear of background refresh and was
    /// verified within the last 30 seconds.
    pub fn try_fast_cached_credential(
        &self,
        provider: OAuthProvider,
        fallback: &OAuthCredential,
    ) -> Option<FreshCredential> {
        if self.lifecycle.is_shutting_down() {
            return None;
        }
        let remaining = expiry_ms(fallback.expires).saturating_sub(now_ms());
        if remaining <= OAUTH_BACKGROUND_REFRESH_MS {
            return None;
        }
        let slot = background_inflight_slot(provider);
        let state = lock_mutex(&self.worker.shared);
        let hit = state.pending[slot].is_none()
            && state.volatile[slot].is_none()
            && !state.reconciling[slot]
            && state.last_verified[slot].as_ref().is_some_and(|v| {
                v.verified_at.elapsed() < Duration::from_secs(30) && v.credential == *fallback
            });
        drop(state);
        hit.then(|| self.worker.fresh_result(fallback.clone(), None))
    }

    pub async fn fresh_credential(
        &self,
        provider: OAuthProvider,
        credential: OAuthCredential,
    ) -> Result<FreshCredential, OAuthError> {
        if let Some(fresh) = self.try_fast_cached_credential(provider, &credential) {
            return Ok(fresh);
        }
        self.request_fresh_credential(provider, credential)?
            .wait()
            .await
    }

    /// Resolves a fresh credential without spawning an unawaited background
    /// refresh task. Intended for short-lived handles that may drop immediately.
    pub async fn fresh_credential_no_background_refresh(
        &self,
        provider: OAuthProvider,
        credential: OAuthCredential,
    ) -> Result<FreshCredential, OAuthError> {
        if let Some(fresh) = self.try_fast_cached_credential(provider, &credential) {
            return Ok(fresh);
        }
        self.request_fresh_credential_with_options(provider, credential, false)?
            .wait()
            .await
    }

    pub fn logout(&self, provider: OAuthProvider) -> Result<(), OAuthError> {
        let _store_guard = self.worker.store.lock_exclusive()?;
        self.worker.store.remove_locked(provider)?;
        self.worker.note_store_credential_seen(provider);
        self.worker.invalidate_local_locked(provider);
        Ok(())
    }

    /// Stops accepting new refresh jobs, lets dispatched requests finish, and
    /// makes one final persistence reconciliation before releasing pending locks.
    pub async fn shutdown(&self) -> Vec<String> {
        self.shutdown_until(tokio::time::Instant::now() + OAUTH_SHUTDOWN_TIMEOUT)
            .await
    }

    pub(crate) fn take_warnings(&self) -> Vec<String> {
        self.worker.take_warnings()
    }

    #[cfg(test)]
    pub(crate) fn start_background_refresh_for_test(
        &self,
        provider: OAuthProvider,
        credential: OAuthCredential,
    ) {
        self.worker.spawn_background_refresh(
            provider,
            credential,
            Arc::new(RefreshControl::new(provider)),
        );
    }

    async fn shutdown_until(&self, deadline: tokio::time::Instant) -> Vec<String> {
        // Never poison a shared singleton (`OAuthService::production()`) while
        // other embedded engines still hold owners.
        if !self.lifecycle.try_begin_shutdown() {
            return self.worker.take_warnings();
        }
        let mut warnings = self.lifecycle.join_tasks_until(deadline).await;
        match tokio::time::timeout_at(deadline, self.worker.finalize_pending(deadline)).await {
            Ok(final_warnings) => warnings.extend(final_warnings),
            Err(_) => {
                warnings
                    .push("OAuth persistence reconciliation exceeded its shutdown deadline".into());
                self.worker.release_unresolved_at_shutdown();
            }
        }
        warnings.extend(self.worker.take_warnings());
        warnings.sort();
        warnings.dedup();
        warnings
    }
}

struct RefreshControl {
    provider: OAuthProvider,
    state: AtomicU8,
}

impl RefreshControl {
    fn new(provider: OAuthProvider) -> Self {
        Self {
            provider,
            state: AtomicU8::new(REFRESH_WAITING),
        }
    }

    fn cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == REFRESH_CANCELLED
    }

    fn begin_dispatch(&self) -> Result<(), OAuthError> {
        loop {
            let state = self.state.load(Ordering::Acquire);
            if !matches!(state, REFRESH_WAITING | REFRESH_BACKGROUND) {
                return Err(OAuthError::Cancelled);
            }
            if self
                .state
                .compare_exchange(
                    state,
                    REFRESH_DISPATCHED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Ok(());
            }
        }
    }

    fn cancel_before_dispatch(&self) {
        loop {
            let state = self.state.load(Ordering::Acquire);
            if !matches!(state, REFRESH_WAITING | REFRESH_BACKGROUND) {
                return;
            }
            if self
                .state
                .compare_exchange(
                    state,
                    REFRESH_CANCELLED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return;
            }
        }
    }

    fn transfer_to_background(&self) -> bool {
        self.state
            .compare_exchange(
                REFRESH_WAITING,
                REFRESH_BACKGROUND,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn complete_foreground(&self) {
        loop {
            let state = self.state.load(Ordering::Acquire);
            if !matches!(state, REFRESH_WAITING | REFRESH_DISPATCHED) {
                return;
            }
            if self
                .state
                .compare_exchange(state, REFRESH_COMPLETE, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
    }

    fn complete_owner(&self) {
        loop {
            let state = self.state.load(Ordering::Acquire);
            if matches!(state, REFRESH_COMPLETE | REFRESH_CANCELLED) {
                return;
            }
            if self
                .state
                .compare_exchange(state, REFRESH_COMPLETE, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
    }
}

struct JobCompletion(Arc<RefreshControl>, bool);

impl Drop for JobCompletion {
    fn drop(&mut self) {
        if self.1 {
            self.0.complete_owner();
        } else {
            self.0.complete_foreground();
        }
    }
}

struct LifecycleState {
    tasks: Vec<JoinHandle<()>>,
    controls: Vec<Weak<RefreshControl>>,
}

struct OAuthLifecycle {
    /// High bit (`SHUTTING_DOWN_BIT`) indicates shutdown has started; the
    /// remaining bits (`OWNER_COUNT_MASK`) hold the live `OAuthService` count.
    owner_and_state: AtomicUsize,
    state: Mutex<LifecycleState>,
}

impl OAuthLifecycle {
    fn new() -> Self {
        Self {
            owner_and_state: AtomicUsize::new(1),
            state: Mutex::new(LifecycleState {
                tasks: Vec::new(),
                controls: Vec::new(),
            }),
        }
    }

    fn spawn(
        self: &Arc<Self>,
        control: Arc<RefreshControl>,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), OAuthError> {
        let mut state = lock_mutex(&self.state);
        if self.is_shutting_down() {
            control.cancel_before_dispatch();
            return Err(OAuthError::Cancelled);
        }
        let runtime = crate::headless::provider_runtime_handle()
            .map_err(|_| OAuthError::Store("OAuth supervisor runtime is unavailable".into()))?;
        state.tasks.retain(|task| !task.is_finished());
        state.controls.retain(|control| control.strong_count() > 0);
        state.controls.push(Arc::downgrade(&control));
        state.tasks.push(runtime.spawn(task));
        Ok(())
    }

    fn request_shutdown(&self) {
        self.owner_and_state
            .fetch_or(SHUTTING_DOWN_BIT, Ordering::AcqRel);
        self.cancel_all_controls();
    }

    fn try_begin_shutdown(&self) -> bool {
        let mut current = self.owner_and_state.load(Ordering::Acquire);
        loop {
            let owners = current & OWNER_COUNT_MASK;
            if owners > 1 {
                return false;
            }
            if current & SHUTTING_DOWN_BIT != 0 {
                return true;
            }
            match self.owner_and_state.compare_exchange_weak(
                current,
                current | SHUTTING_DOWN_BIT,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.cancel_all_controls();
                    return true;
                }
                Err(observed) => current = observed,
            }
        }
    }

    fn cancel_all_controls(&self) {
        let state = lock_mutex(&self.state);
        for control in state.controls.iter().filter_map(Weak::upgrade) {
            control.cancel_before_dispatch();
        }
    }

    fn is_shutting_down(&self) -> bool {
        self.owner_and_state.load(Ordering::Acquire) & SHUTTING_DOWN_BIT != 0
    }

    fn acquire_owner(&self) {
        let mut current = self.owner_and_state.load(Ordering::Acquire);
        loop {
            let owners = current & OWNER_COUNT_MASK;
            assert!(
                owners < OWNER_COUNT_MASK,
                "OAuthService owner count overflow"
            );
            match self.owner_and_state.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(observed) => current = observed,
            }
        }
    }

    fn release_owner(&self) -> bool {
        let mut current = self.owner_and_state.load(Ordering::Acquire);
        loop {
            let owners = current & OWNER_COUNT_MASK;
            debug_assert!(owners > 0, "OAuthService owner count underflow");
            if owners == 0 {
                return false;
            }
            let next = if owners == 1 {
                SHUTTING_DOWN_BIT
            } else {
                current - 1
            };
            match self.owner_and_state.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return owners == 1,
                Err(observed) => current = observed,
            }
        }
    }

    fn try_acquire_owner(&self) -> bool {
        let mut current = self.owner_and_state.load(Ordering::Acquire);
        loop {
            let owners = current & OWNER_COUNT_MASK;
            if current & SHUTTING_DOWN_BIT != 0 || owners == 0 {
                return false;
            }
            assert!(
                owners < OWNER_COUNT_MASK,
                "OAuthService owner count overflow"
            );
            match self.owner_and_state.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    async fn join_tasks_until(&self, deadline: tokio::time::Instant) -> Vec<String> {
        self.request_shutdown();
        let tasks = std::mem::take(&mut lock_mutex(&self.state).tasks);
        let mut warnings = Vec::new();
        let mut tasks = tasks.into_iter();
        while let Some(mut task) = tasks.next() {
            match tokio::time::timeout_at(deadline, &mut task).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => warnings.push("OAuth supervised task ended unexpectedly".into()),
                Err(_) => {
                    warnings.push("OAuth supervision exceeded its shutdown deadline".into());
                    task.abort();
                    for task in tasks {
                        task.abort();
                    }
                    break;
                }
            }
        }
        warnings
    }
}

struct PendingRefresh {
    base_snapshot: AuthEntrySnapshot,
    successor: OAuthCredential,
    generation: u64,
    warning: Option<String>,
    _guard: RefreshGuard,
}

struct VolatileCredential {
    base_snapshot: AuthEntrySnapshot,
    credential: OAuthCredential,
    generation: u64,
    warning: String,
}

struct VerifiedCredentialStat {
    modified: std::time::SystemTime,
    len: u64,
    credential: OAuthCredential,
    verified_at: std::time::Instant,
}

struct OAuthSharedState {
    pending: [Option<PendingRefresh>; 4],
    volatile: [Option<VolatileCredential>; 4],
    last_verified: [Option<VerifiedCredentialStat>; 4],
    generations: [u64; 4],
    store_credential_seen: [bool; 4],
    refresh_windows: [RefreshWindow; 4],
    reconciling: [bool; 4],
    warnings: Vec<String>,
}

impl OAuthSharedState {
    fn new() -> Self {
        Self {
            pending: [None, None, None, None],
            volatile: [None, None, None, None],
            last_verified: [None, None, None, None],
            generations: [0; 4],
            store_credential_seen: [false; 4],
            refresh_windows: [None, None, None, None],
            reconciling: [false; 4],
            warnings: Vec::new(),
        }
    }
}

struct SelectedCredential {
    credential: OAuthCredential,
    snapshot: AuthEntrySnapshot,
    generation: u64,
    pending: bool,
    persistence_warning: Option<String>,
    file_stat: Option<(std::time::SystemTime, u64)>,
}

struct BackgroundRefreshFinish {
    inflight: Arc<[AtomicBool; 4]>,
    shared: Arc<Mutex<OAuthSharedState>>,
    warning_notify: Arc<tokio::sync::Notify>,
    slot: usize,
    succeeded: bool,
}

impl Drop for BackgroundRefreshFinish {
    fn drop(&mut self) {
        self.inflight[self.slot].store(false, Ordering::Release);
        if !self.succeeded {
            add_warning(
                &self.shared,
                &self.warning_notify,
                "OAuth background refresh task ended unexpectedly".into(),
            );
        }
    }
}

struct ReconciliationFinish {
    shared: Arc<Mutex<OAuthSharedState>>,
    slot: usize,
}

impl Drop for ReconciliationFinish {
    fn drop(&mut self) {
        lock_mutex(&self.shared).reconciling[self.slot] = false;
    }
}

impl OAuthWorker {
    async fn stat_fast_hit(&self, provider: OAuthProvider, fallback: &OAuthCredential) -> bool {
        let slot = background_inflight_slot(provider);
        let Ok(meta) = tokio::fs::symlink_metadata(self.store.path()).await else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        let Ok(modified) = meta.modified() else {
            return false;
        };
        let not_racy = modified
            .elapsed()
            .is_ok_and(|age| age >= Duration::from_millis(50));
        if !not_racy {
            return false;
        }
        let len = meta.len();
        let state = lock_mutex(&self.shared);
        state.pending[slot].is_none()
            && state.volatile[slot].is_none()
            && !state.reconciling[slot]
            && state.last_verified[slot].as_ref().is_some_and(|v| {
                v.verified_at.elapsed() <= Duration::from_secs(300)
                    && v.modified == modified
                    && v.len == len
                    && v.credential == *fallback
            })
    }

    async fn prepare_credential(
        &self,
        provider: OAuthProvider,
        fallback: OAuthCredential,
        control: Arc<RefreshControl>,
        refresh_if_remaining_ms: u64,
        allow_background: bool,
    ) -> Result<FreshCredential, OAuthError> {
        let slot = background_inflight_slot(provider);
        let fallback_remaining = expiry_ms(fallback.expires).saturating_sub(now_ms());
        if allow_background
            && fallback_remaining > refresh_if_remaining_ms
            && self.background_inflight[slot].load(Ordering::Acquire)
            && self.stat_fast_hit(provider, &fallback).await
        {
            return Ok(self.fresh_result(fallback, None));
        }
        let _gate = self.refresh_gate[slot].lock().await;
        if control.cancelled() {
            return Err(OAuthError::Cancelled);
        }
        // Stat-validated fast path: skip `spawn_blocking` + exclusive disk lock
        // when the credential is still fresh, no refresh/reconcile is pending,
        // and `auth.json` has not been modified since the last verified read.
        let fallback_remaining = expiry_ms(fallback.expires).saturating_sub(now_ms());
        if fallback_remaining > refresh_if_remaining_ms
            && self.stat_fast_hit(provider, &fallback).await
        {
            if allow_background
                && fallback_remaining < OAUTH_BACKGROUND_REFRESH_MS
                && self.background_refresh_due(provider, &fallback)
            {
                self.spawn_background_refresh(
                    provider,
                    fallback.clone(),
                    Arc::clone(&control),
                );
            }
            return Ok(self.fresh_result(fallback, None));
        }
        let mut selected = self
            .select_credential(provider, fallback.clone(), Some(Arc::clone(&control)), true)
            .await?;
        if control.cancelled() {
            return Err(OAuthError::Cancelled);
        }
        if !selected.pending && selected.credential != fallback {
            self.note_observed_credential(provider, &selected.credential);
        }
        if selected.pending {
            lock_mutex(&self.shared).last_verified[slot] = None;
            return self.return_pending(selected, refresh_if_remaining_ms);
        }
        if let Some((modified, len)) = selected.file_stat {
            lock_mutex(&self.shared).last_verified[slot] = Some(VerifiedCredentialStat {
                modified,
                len,
                credential: selected.credential.clone(),
                verified_at: std::time::Instant::now(),
            });
        }
        let remaining = expiry_ms(selected.credential.expires).saturating_sub(now_ms());
        if remaining > refresh_if_remaining_ms {
            if allow_background
                && remaining < OAUTH_BACKGROUND_REFRESH_MS
                && self.background_refresh_due(provider, &selected.credential)
            {
                self.spawn_background_refresh(
                    provider,
                    selected.credential.clone(),
                    Arc::clone(&control),
                );
            }
            return Ok(self.fresh_result(selected.credential, selected.persistence_warning));
        }
        lock_mutex(&self.shared).last_verified[slot] = None;

        let store = self.store.clone();
        let lock_control = Arc::clone(&control);
        let refresh_guard = tokio::task::spawn_blocking(move || {
            store.lock_refresh(provider, || lock_control.cancelled())
        })
        .await
        .map_err(|_| OAuthError::Store("OAuth refresh lock task failed".into()))??;
        if control.cancelled() {
            drop(refresh_guard);
            return Err(OAuthError::Cancelled);
        }

        selected = self
            .select_credential(
                provider,
                selected.credential.clone(),
                Some(Arc::clone(&control)),
                true,
            )
            .await?;
        if control.cancelled() {
            drop(refresh_guard);
            return Err(OAuthError::Cancelled);
        }
        if !selected.pending && selected.credential != fallback {
            self.note_observed_credential(provider, &selected.credential);
        }
        if selected.pending {
            drop(refresh_guard);
            return self.return_pending(selected, refresh_if_remaining_ms);
        }
        let remaining = expiry_ms(selected.credential.expires).saturating_sub(now_ms());
        if remaining > refresh_if_remaining_ms {
            drop(refresh_guard);
            if allow_background
                && remaining < OAUTH_BACKGROUND_REFRESH_MS
                && self.background_refresh_due(provider, &selected.credential)
            {
                self.spawn_background_refresh(
                    provider,
                    selected.credential.clone(),
                    Arc::clone(&control),
                );
            }
            return Ok(self.fresh_result(selected.credential, selected.persistence_warning));
        }
        if control.cancelled() {
            drop(refresh_guard);
            return Err(OAuthError::Cancelled);
        }

        let base_snapshot = selected.snapshot;
        let generation = selected.generation;
        let refreshed = self
            .send_refresh(provider, &selected.credential, Arc::clone(&control))
            .await?;
        if !base_snapshot.has_oauth() {
            let warning = self
                .validate_ephemeral_successor(
                    provider,
                    base_snapshot,
                    generation,
                    refreshed.clone(),
                    refresh_guard,
                )
                .await?;
            return Ok(self.fresh_result(refreshed, warning));
        }

        self.register_successor(
            provider,
            base_snapshot,
            generation,
            refreshed.clone(),
            refresh_guard,
        )?;
        self.spawn_reconciler(provider);
        let selected = self
            .select_credential(provider, refreshed.clone(), None, false)
            .await?;
        if selected.generation != generation || selected.credential != refreshed {
            return Err(OAuthError::CredentialsChanged);
        }
        let warning = selected.persistence_warning.or_else(|| {
            selected
                .pending
                .then(|| "OAuth refreshed in memory but is not yet persisted".into())
        });
        Ok(self.fresh_result(refreshed, warning))
    }

    fn return_pending(
        &self,
        selected: SelectedCredential,
        refresh_if_remaining_ms: u64,
    ) -> Result<FreshCredential, OAuthError> {
        let remaining = expiry_ms(selected.credential.expires).saturating_sub(now_ms());
        if remaining <= refresh_if_remaining_ms {
            return Err(OAuthError::Store(
                "OAuth successor is not persisted; refusing another refresh with it".into(),
            ));
        }
        Ok(self.fresh_result(
            selected.credential,
            selected
                .persistence_warning
                .or_else(|| Some("OAuth refreshed in memory but is not yet persisted".into())),
        ))
    }

    fn fresh_result(
        &self,
        credential: OAuthCredential,
        warning: Option<String>,
    ) -> FreshCredential {
        FreshCredential {
            credential,
            persistence_warning: warning,
        }
    }

    async fn select_credential(
        &self,
        provider: OAuthProvider,
        fallback: OAuthCredential,
        control: Option<Arc<RefreshControl>>,
        cancel_on_shutdown: bool,
    ) -> Result<SelectedCredential, OAuthError> {
        let store = self.store.clone();
        let shared = Arc::clone(&self.shared);
        let lifecycle = cancel_on_shutdown.then(|| Arc::clone(&self.lifecycle));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        tokio::task::spawn_blocking(move || {
            select_credential_sync(
                &store,
                &shared,
                provider,
                fallback,
                deadline,
                control,
                lifecycle,
            )
        })
        .await
        .map_err(|_| OAuthError::Store("auth store selection task failed".into()))?
    }

    async fn select_credential_until(
        &self,
        provider: OAuthProvider,
        fallback: OAuthCredential,
        deadline: tokio::time::Instant,
    ) -> Result<SelectedCredential, OAuthError> {
        let store = self.store.clone();
        let shared = Arc::clone(&self.shared);
        let deadline = deadline.into_std();
        tokio::task::spawn_blocking(move || {
            select_credential_sync(&store, &shared, provider, fallback, deadline, None, None)
        })
        .await
        .map_err(|_| OAuthError::Store("auth store selection task failed".into()))?
    }

    async fn validate_ephemeral_successor(
        &self,
        provider: OAuthProvider,
        expected: AuthEntrySnapshot,
        generation: u64,
        successor: OAuthCredential,
        refresh_guard: RefreshGuard,
    ) -> Result<Option<String>, OAuthError> {
        let store = self.store.clone();
        let shared = Arc::clone(&self.shared);
        tokio::task::spawn_blocking(move || {
            let _refresh_guard = refresh_guard;
            let _store_guard = store.lock_exclusive()?;
            let mut state = lock_mutex(&shared);
            if state.generations[background_inflight_slot(provider)] != generation {
                return Err(OAuthError::CredentialsChanged);
            }
            match store.credential_snapshot(provider) {
                Ok((current_credential, current)) => {
                    if current != expected {
                        return Err(OAuthError::CredentialsChanged);
                    }
                    if current_credential.is_some() {
                        return Err(OAuthError::CredentialsChanged);
                    }
                    set_refresh_window(&mut state, provider, &successor);
                    Ok(None)
                }
                Err(error) => {
                    let warning = format!(
                        "OAuth refreshed in memory but auth store could not be checked: {error}"
                    );
                    let slot = background_inflight_slot(provider);
                    state.volatile[slot] = Some(VolatileCredential {
                        base_snapshot: expected,
                        credential: successor.clone(),
                        generation,
                        warning: warning.clone(),
                    });
                    set_refresh_window(&mut state, provider, &successor);
                    Ok(Some(warning))
                }
            }
        })
        .await
        .map_err(|_| OAuthError::Store("OAuth credential validation task failed".into()))?
    }

    fn register_successor(
        &self,
        provider: OAuthProvider,
        base_snapshot: AuthEntrySnapshot,
        generation: u64,
        successor: OAuthCredential,
        refresh_guard: RefreshGuard,
    ) -> Result<(), OAuthError> {
        let slot = background_inflight_slot(provider);
        let mut state = lock_mutex(&self.shared);
        if state.generations[slot] != generation {
            return Err(OAuthError::CredentialsChanged);
        }
        set_refresh_window(&mut state, provider, &successor);
        state.pending[slot] = Some(PendingRefresh {
            base_snapshot,
            successor,
            generation,
            warning: None,
            _guard: refresh_guard,
        });
        state.volatile[slot] = None;
        Ok(())
    }

    async fn send_refresh(
        &self,
        provider: OAuthProvider,
        credential: &OAuthCredential,
        control: Arc<RefreshControl>,
    ) -> Result<OAuthCredential, OAuthError> {
        let client = oauth_http_client()?;
        match provider {
            OAuthProvider::Anthropic => {
                let control = Arc::clone(&control);
                anthropic::refresh_with_dispatch(&client, &self.endpoints, credential, move || {
                    control.begin_dispatch()
                })
                .await
            }
            OAuthProvider::OpenAiCodex => {
                let control = Arc::clone(&control);
                codex::refresh_with_dispatch(&client, &self.endpoints, credential, move || {
                    control.begin_dispatch()
                })
                .await
            }
            OAuthProvider::Xai => {
                let control = Arc::clone(&control);
                xai::refresh_with_dispatch(&client, &self.endpoints, credential, move || {
                    control.begin_dispatch()
                })
                .await
            }
            OAuthProvider::AntigravityCli => {
                let control = Arc::clone(&control);
                antigravity_cli::refresh_with_dispatch(&client, credential, move || {
                    control.begin_dispatch()
                })
                .await
            }
        }
    }

    fn spawn_background_refresh(
        &self,
        provider: OAuthProvider,
        credential: OAuthCredential,
        control: Arc<RefreshControl>,
    ) {
        let slot = background_inflight_slot(provider);
        if self.background_inflight[slot].swap(true, Ordering::AcqRel) {
            return;
        }
        if !control.transfer_to_background() {
            self.background_inflight[slot].store(false, Ordering::Release);
            return;
        }
        let worker = self.clone();
        let task_control = Arc::clone(&control);
        let task = async move {
            let _completion = JobCompletion(Arc::clone(&task_control), true);
            let mut finish = BackgroundRefreshFinish {
                inflight: Arc::clone(&worker.background_inflight),
                shared: Arc::clone(&worker.shared),
                warning_notify: Arc::clone(&worker.warning_notify),
                slot,
                succeeded: false,
            };
            let bg_credential = credential.clone();
            match worker
                .prepare_credential(
                    provider,
                    credential,
                    task_control,
                    OAUTH_BACKGROUND_REFRESH_MS,
                    false,
                )
                .await
            {
                Ok(result) => {
                    if let Some(warning) = result.persistence_warning {
                        let should_record = {
                            let state = lock_mutex(&worker.shared);
                            state.pending[slot].is_none() && state.volatile[slot].is_none()
                        };
                        if should_record {
                            add_warning(&worker.shared, &worker.warning_notify, warning);
                        }
                    }
                    finish.succeeded = true;
                }
                Err(OAuthError::Cancelled | OAuthError::CredentialsChanged) => {
                    finish.succeeded = true
                }
                Err(error) => {
                    add_warning(&worker.shared, &worker.warning_notify, error.to_string());
                    let not_before = if token::is_permanent_refresh_error(&error) {
                        u64::MAX
                    } else {
                        now_ms().saturating_add(60_000)
                    };
                    lock_mutex(&worker.shared).refresh_windows[slot] =
                        Some((bg_credential, not_before));
                    finish.succeeded = true;
                }
            }
        };
        if self.lifecycle.spawn(Arc::clone(&control), task).is_err() {
            self.background_inflight[slot].store(false, Ordering::Release);
            control.complete_owner();
        }
    }

    fn background_refresh_due(
        &self,
        provider: OAuthProvider,
        credential: &OAuthCredential,
    ) -> bool {
        lock_mutex(&self.shared).refresh_windows[background_inflight_slot(provider)]
            .as_ref()
            .is_none_or(|(refreshed, not_before)| {
                refreshed != credential || now_ms() >= *not_before
            })
    }

    fn note_observed_credential(&self, provider: OAuthProvider, credential: &OAuthCredential) {
        let mut state = lock_mutex(&self.shared);
        let slot = background_inflight_slot(provider);
        state.store_credential_seen[slot] = true;
        let already_known = state.refresh_windows[slot]
            .as_ref()
            .is_some_and(|(known, _)| known == credential);
        if !already_known {
            set_refresh_window(&mut state, provider, credential);
        }
    }

    fn note_store_credential_seen(&self, provider: OAuthProvider) {
        lock_mutex(&self.shared).store_credential_seen[background_inflight_slot(provider)] = true;
    }

    fn spawn_reconciler(&self, provider: OAuthProvider) {
        let slot = background_inflight_slot(provider);
        {
            let mut state = lock_mutex(&self.shared);
            if state.pending[slot].is_none() || state.reconciling[slot] {
                return;
            }
            state.reconciling[slot] = true;
        }
        let control = Arc::new(RefreshControl::new(provider));
        let worker = self.clone();
        let task_control = Arc::clone(&control);
        let task = async move {
            let _completion = JobCompletion(Arc::clone(&task_control), true);
            let _finish = ReconciliationFinish {
                shared: Arc::clone(&worker.shared),
                slot,
            };
            let mut delay = Duration::from_millis(250);
            loop {
                if worker.lifecycle.is_shutting_down() {
                    let _ = worker.reconcile_pending(provider).await;
                    break;
                }
                tokio::time::sleep(delay).await;
                match worker.reconcile_pending(provider).await {
                    Ok(true) => {
                        delay = (delay * 2).min(Duration::from_secs(5));
                    }
                    Ok(false) | Err(OAuthError::CredentialsChanged) => break,
                    Err(_) => {
                        delay = (delay * 2).min(Duration::from_secs(5));
                    }
                }
                if worker.lifecycle.is_shutting_down() {
                    let _ = worker.reconcile_pending(provider).await;
                    break;
                }
            }
        };
        if self.lifecycle.spawn(Arc::clone(&control), task).is_err() {
            lock_mutex(&self.shared).reconciling[slot] = false;
        }
    }

    async fn reconcile_pending(&self, provider: OAuthProvider) -> Result<bool, OAuthError> {
        let fallback = {
            let state = lock_mutex(&self.shared);
            state.pending[background_inflight_slot(provider)]
                .as_ref()
                .map(|pending| pending.successor.clone())
        };
        let Some(fallback) = fallback else {
            return Ok(false);
        };
        let _gate = self.refresh_gate[background_inflight_slot(provider)]
            .lock()
            .await;
        let selected = self
            .select_credential(provider, fallback, None, false)
            .await?;
        Ok(selected.pending)
    }

    async fn reconcile_pending_until(
        &self,
        provider: OAuthProvider,
        deadline: tokio::time::Instant,
    ) -> Result<bool, OAuthError> {
        let fallback = {
            let state = lock_mutex(&self.shared);
            state.pending[background_inflight_slot(provider)]
                .as_ref()
                .map(|pending| pending.successor.clone())
        };
        let Some(fallback) = fallback else {
            return Ok(false);
        };
        let _gate = tokio::time::timeout_at(
            deadline,
            self.refresh_gate[background_inflight_slot(provider)].lock(),
        )
        .await
        .map_err(|_| {
            OAuthError::Store("OAuth persistence reconciliation deadline exceeded".into())
        })?;
        let selected = self
            .select_credential_until(provider, fallback, deadline)
            .await?;
        Ok(selected.pending)
    }

    fn release_pending_at_shutdown(&self, provider: OAuthProvider) {
        let slot = background_inflight_slot(provider);
        let pushed = {
            let mut state = lock_mutex(&self.shared);
            let mut pushed = false;
            if let Some(pending) = state.pending[slot].take() {
                if let Some(warning) = pending.warning {
                    pushed |= push_warning(&mut state.warnings, warning);
                }
                pushed |= push_warning(
                    &mut state.warnings,
                    "OAuth successor could not be persisted before service shutdown".into(),
                );
            }
            if let Some(volatile) = state.volatile[slot].take() {
                pushed |= push_warning(&mut state.warnings, volatile.warning);
                pushed |= push_warning(
                    &mut state.warnings,
                    "OAuth successor remained process-local because the auth store was unavailable at shutdown".into(),
                );
            }
            pushed
        };
        if pushed {
            self.warning_notify.notify_one();
        }
    }

    fn release_unresolved_at_shutdown(&self) {
        for provider in [
            OAuthProvider::Anthropic,
            OAuthProvider::OpenAiCodex,
            OAuthProvider::Xai,
            OAuthProvider::AntigravityCli,
        ] {
            self.release_pending_at_shutdown(provider);
        }
    }

    async fn finalize_pending(&self, deadline: tokio::time::Instant) -> Vec<String> {
        let providers = [
            OAuthProvider::Anthropic,
            OAuthProvider::OpenAiCodex,
            OAuthProvider::Xai,
            OAuthProvider::AntigravityCli,
        ];
        let mut warnings = Vec::new();
        for (idx, provider) in providers.iter().copied().enumerate() {
            let now = tokio::time::Instant::now();
            let remaining = deadline.saturating_duration_since(now);
            let slots_left = (providers.len() - idx) as u32;
            let per_provider_deadline = now + (remaining / slots_left);
            if let Err(error) = self
                .reconcile_pending_until(provider, per_provider_deadline)
                .await
            {
                if !matches!(error, OAuthError::CredentialsChanged) {
                    warnings.push(error.to_string());
                }
            }
            self.release_pending_at_shutdown(provider);
        }
        warnings
    }

    fn invalidate_local(&self, provider: OAuthProvider) {
        let slot = background_inflight_slot(provider);
        {
            let mut state = lock_mutex(&self.shared);
            state.generations[slot] = state.generations[slot].wrapping_add(1);
            state.pending[slot].take();
            state.volatile[slot].take();
            state.refresh_windows[slot] = None;
            state.last_verified[slot] = None;
        }
        self.lifecycle.cancel_provider(provider);
    }

    fn invalidate_local_locked(&self, provider: OAuthProvider) {
        self.invalidate_local(provider);
    }

    fn take_warnings(&self) -> Vec<String> {
        std::mem::take(&mut lock_mutex(&self.shared).warnings)
    }
}

impl OAuthLifecycle {
    fn cancel_provider(&self, provider: OAuthProvider) {
        let state = lock_mutex(&self.state);
        for control in state.controls.iter().filter_map(Weak::upgrade) {
            if control.provider == provider {
                control.cancel_before_dispatch();
            }
        }
    }
}

fn select_credential_sync(
    store: &OAuthStore,
    shared: &Mutex<OAuthSharedState>,
    provider: OAuthProvider,
    fallback: OAuthCredential,
    deadline: std::time::Instant,
    cancel_control: Option<Arc<RefreshControl>>,
    cancel_on_shutdown: Option<Arc<OAuthLifecycle>>,
) -> Result<SelectedCredential, OAuthError> {
    let slot = background_inflight_slot(provider);
    let pending_hint = {
        let state = lock_mutex(shared);
        state.pending[slot].as_ref().map(|pending| {
            (
                pending.successor.clone(),
                pending.base_snapshot.clone(),
                pending.generation,
                pending.warning.clone(),
            )
        })
    };
    let _store_guard = match store.lock_exclusive_until(deadline, || {
        selection_cancelled(&cancel_control, &cancel_on_shutdown)
    }) {
        Ok(guard) => guard,
        Err(error) => {
            if selection_cancelled(&cancel_control, &cancel_on_shutdown) {
                return Err(OAuthError::Cancelled);
            }
            if std::time::Instant::now() >= deadline {
                return Err(error);
            }
            if let Some((credential, snapshot, generation, warning)) = pending_hint {
                let still_pending = {
                    let state = lock_mutex(shared);
                    state.generations[slot] == generation
                        && state.pending[slot].as_ref().is_some_and(|pending| {
                            pending.generation == generation
                                && pending.successor == credential
                                && pending.base_snapshot == snapshot
                        })
                };
                if !still_pending {
                    return Err(OAuthError::CredentialsChanged);
                }
                if let Ok((_, current)) = store.credential_snapshot(provider) {
                    if current != snapshot
                        && !(current.selection_matches(&snapshot)
                            && current.oauth_matches(&credential))
                    {
                        return Err(OAuthError::CredentialsChanged);
                    }
                }
                let message = warning.unwrap_or_else(|| {
                    format!("OAuth refreshed in memory but persistence is pending: {error}")
                });
                return Ok(SelectedCredential {
                    credential,
                    snapshot,
                    generation,
                    pending: true,
                    persistence_warning: Some(message),
                    file_stat: None,
                });
            }
            return Err(error);
        }
    };
    if selection_cancelled(&cancel_control, &cancel_on_shutdown) {
        return Err(OAuthError::Cancelled);
    }
    let locked_stat = || -> Option<(std::time::SystemTime, u64)> {
        let meta = std::fs::symlink_metadata(store.path()).ok()?;
        let modified = meta.is_file().then(|| meta.modified().ok()).flatten()?;
        // Only record a stat fingerprint once mtime is strictly outside the
        // 50ms racy-clean window so same-tick rewrites can never poison cache hits.
        modified
            .elapsed()
            .is_ok_and(|age| age >= Duration::from_millis(50))
            .then(|| (modified, meta.len()))
    };
    // Snapshot shared in-memory state under microsecond lock; keep `shared`
    // unlocked while reading/writing/fsyncing `auth.json` (`OA-B1`).
    let (generation, pending_snapshot, volatile_snapshot, store_seen_snapshot) = {
        let mut state = lock_mutex(shared);
        let generation = state.generations[slot];
        if let Some(pending) = state.pending[slot].as_ref() {
            if pending.generation != generation {
                state.pending[slot].take();
                return Err(OAuthError::CredentialsChanged);
            }
            (
                generation,
                Some((pending.base_snapshot.clone(), pending.successor.clone())),
                None,
                state.store_credential_seen[slot],
            )
        } else {
            let volatile = if let Some(volatile) = state.volatile[slot].as_ref() {
                if volatile.generation != generation {
                    state.volatile[slot].take();
                    return Err(OAuthError::CredentialsChanged);
                }
                Some((
                    volatile.base_snapshot.clone(),
                    volatile.credential.clone(),
                    volatile.warning.clone(),
                ))
            } else {
                None
            };
            (generation, None, volatile, state.store_credential_seen[slot])
        }
    };

    if let Some((base_snapshot, successor)) = pending_snapshot {
        match store.credential_snapshot(provider) {
            Ok((_, current_snapshot)) => {
                if current_snapshot == base_snapshot {
                    match store.persist_refresh_locked_if_unchanged(
                        provider,
                        &base_snapshot,
                        &successor,
                    ) {
                        Ok(true) => {
                            let file_stat = locked_stat();
                            let mut state = lock_mutex(shared);
                            if state.generations[slot] != generation {
                                return Err(OAuthError::CredentialsChanged);
                            }
                            state.pending[slot].take();
                            return Ok(SelectedCredential {
                                credential: successor.clone(),
                                snapshot: base_snapshot.with_oauth(&successor)?,
                                generation,
                                pending: false,
                                persistence_warning: None,
                                file_stat,
                            });
                        }
                        Ok(false) => {
                            let mut state = lock_mutex(shared);
                            if state.generations[slot] == generation {
                                state.pending[slot].take();
                            }
                            return Err(OAuthError::CredentialsChanged);
                        }
                        Err(error) => {
                            let warning =
                                format!("OAuth refreshed in memory but was not persisted: {error}");
                            let mut state = lock_mutex(shared);
                            if state.generations[slot] != generation {
                                return Err(OAuthError::CredentialsChanged);
                            }
                            if let Some(pending) = state.pending[slot].as_mut() {
                                pending.warning = Some(warning.clone());
                            }
                            return Ok(SelectedCredential {
                                credential: successor,
                                snapshot: base_snapshot,
                                generation,
                                pending: true,
                                persistence_warning: Some(warning),
                                file_stat: None,
                            });
                        }
                    }
                }
                if current_snapshot.selection_matches(&base_snapshot)
                    && current_snapshot.oauth_matches(&successor)
                {
                    let file_stat = locked_stat();
                    let mut state = lock_mutex(shared);
                    if state.generations[slot] != generation {
                        return Err(OAuthError::CredentialsChanged);
                    }
                    state.pending[slot].take();
                    return Ok(SelectedCredential {
                        credential: successor,
                        snapshot: current_snapshot,
                        generation,
                        pending: false,
                        persistence_warning: None,
                        file_stat,
                    });
                }
                let mut state = lock_mutex(shared);
                if state.generations[slot] == generation {
                    state.pending[slot].take();
                }
                Err(OAuthError::CredentialsChanged)
            }
            Err(error) => {
                let warning = format!(
                    "OAuth refreshed in memory but auth store could not be reconciled: {error}"
                );
                let mut state = lock_mutex(shared);
                if state.generations[slot] != generation {
                    return Err(OAuthError::CredentialsChanged);
                }
                if let Some(pending) = state.pending[slot].as_mut() {
                    pending.warning = Some(warning.clone());
                }
                Ok(SelectedCredential {
                    credential: successor,
                    snapshot: base_snapshot,
                    generation,
                    pending: true,
                    persistence_warning: Some(warning),
                    file_stat: None,
                })
            }
        }
    } else {
        match store.credential_snapshot(provider) {
            Ok((stored, snapshot)) => {
                if snapshot.prefers_api_key() || (snapshot.prefers_oauth() && stored.is_none()) {
                    return Err(OAuthError::CredentialsChanged);
                }
                if let Some((v_base, v_cred, _)) = &volatile_snapshot {
                    if snapshot == *v_base {
                        let file_stat = locked_stat();
                        return Ok(SelectedCredential {
                            credential: v_cred.clone(),
                            snapshot,
                            generation,
                            pending: false,
                            persistence_warning: None,
                            file_stat,
                        });
                    }
                }
                if volatile_snapshot.is_some() {
                    let file_stat = locked_stat();
                    let mut state = lock_mutex(shared);
                    if state.generations[slot] != generation {
                        return Err(OAuthError::CredentialsChanged);
                    }
                    state.volatile[slot].take();
                    if let Some(stored) = stored {
                        state.store_credential_seen[slot] = true;
                        return Ok(SelectedCredential {
                            credential: stored,
                            snapshot,
                            generation,
                            pending: false,
                            persistence_warning: None,
                            file_stat,
                        });
                    }
                    return Err(OAuthError::CredentialsChanged);
                }
                if stored.is_none() && store_seen_snapshot {
                    return Err(OAuthError::CredentialsChanged);
                }
                let file_stat = locked_stat();
                let mut state = lock_mutex(shared);
                if state.generations[slot] != generation {
                    return Err(OAuthError::CredentialsChanged);
                }
                if stored.is_some() {
                    state.store_credential_seen[slot] = true;
                } else if state.store_credential_seen[slot] {
                    return Err(OAuthError::CredentialsChanged);
                }
                Ok(SelectedCredential {
                    credential: stored.unwrap_or(fallback),
                    snapshot,
                    generation,
                    pending: false,
                    persistence_warning: None,
                    file_stat,
                })
            }
            Err(error) => {
                if let Some((v_base, v_cred, v_warning)) = volatile_snapshot {
                    let state = lock_mutex(shared);
                    if state.generations[slot] != generation {
                        return Err(OAuthError::CredentialsChanged);
                    }
                    return Ok(SelectedCredential {
                        credential: v_cred,
                        snapshot: v_base,
                        generation,
                        pending: false,
                        persistence_warning: Some(v_warning),
                        file_stat: None,
                    });
                }
                Err(error)
            }
        }
    }
}

fn selection_cancelled(
    control: &Option<Arc<RefreshControl>>,
    lifecycle: &Option<Arc<OAuthLifecycle>>,
) -> bool {
    control.as_ref().is_some_and(|control| control.cancelled())
        || lifecycle
            .as_ref()
            .is_some_and(|lifecycle| lifecycle.is_shutting_down())
}

fn set_refresh_window(
    state: &mut OAuthSharedState,
    provider: OAuthProvider,
    credential: &OAuthCredential,
) {
    let now = now_ms();
    let delay =
        (expiry_ms(credential.expires).saturating_sub(now) / 2).min(OAUTH_BACKGROUND_REFRESH_MS);
    state.refresh_windows[background_inflight_slot(provider)] =
        Some((credential.clone(), now.saturating_add(delay)));
}

fn add_warning(
    shared: &Mutex<OAuthSharedState>,
    notify: &tokio::sync::Notify,
    warning: String,
) {
    let pushed = push_warning(&mut lock_mutex(shared).warnings, warning);
    if pushed {
        notify.notify_one();
    }
}

fn push_warning(warnings: &mut Vec<String>, warning: String) -> bool {
    if !warning.is_empty() && !warnings.contains(&warning) {
        warnings.push(warning);
        true
    } else {
        false
    }
}

async fn parse_json_response_bounded<T: DeserializeOwned>(
    mut response: reqwest::Response,
    invalid_message: &str,
) -> Result<T, OAuthError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_OAUTH_RESPONSE_BYTES as u64)
    {
        return Err(OAuthError::InvalidResponse(invalid_message.into()));
    }
    let mut bytes = Vec::with_capacity(
        response
            .content_length()
            .unwrap_or_default()
            .min(MAX_OAUTH_RESPONSE_BYTES as u64) as usize,
    );
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| OAuthError::InvalidResponse(invalid_message.into()))?
    {
        if bytes
            .len()
            .checked_add(chunk.len())
            .is_none_or(|length| length > MAX_OAUTH_RESPONSE_BYTES)
        {
            return Err(OAuthError::InvalidResponse(invalid_message.into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| OAuthError::InvalidResponse(invalid_message.into()))
}

impl OAuthService {
    /// The launcher this service opens authorization URLs with; MCP sign-in
    /// (`/mcp login`) opens its own URLs with the same one.
    pub(crate) fn browser(&self) -> Arc<dyn BrowserLauncher> {
        Arc::clone(&self.worker.browser)
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    while !*cancel.borrow() {
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn expiry_ms(expires: u64) -> u64 {
    if expires < 1_000_000_000_000 {
        expires.saturating_mul(1_000)
    } else {
        expires
    }
}

fn background_inflight_slot(provider: OAuthProvider) -> usize {
    match provider {
        OAuthProvider::Anthropic => 0,
        OAuthProvider::OpenAiCodex => 1,
        OAuthProvider::Xai => 2,
        OAuthProvider::AntigravityCli => 3,
    }
}

fn lock_mutex<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    static TEST_DIR_NONCE: AtomicUsize = AtomicUsize::new(1);

    struct TempAuthDir {
        dir: PathBuf,
        auth_path: PathBuf,
    }

    impl TempAuthDir {
        fn new(label: &str) -> Self {
            let nonce = TEST_DIR_NONCE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "slim-oauth-test-{label}-{}-{nonce}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp auth dir");
            let auth_path = dir.join("auth.json");
            Self { dir, auth_path }
        }
    }

    impl Drop for TempAuthDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn spawn_mock_token_server(body: String) -> (String, Arc<AtomicUsize>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback token server");
        let addr = listener.local_addr().expect("loopback local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let handle = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                hits_clone.fetch_add(1, Ordering::AcqRel);
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{addr}/token"), hits, handle)
    }

    fn test_endpoints(token_url: String) -> OAuthEndpoints {
        OAuthEndpoints {
            anthropic_token: token_url,
            ..OAuthEndpoints::default()
        }
    }

    #[tokio::test]
    async fn shutdown_persists_rotated_token_after_transient_persistence_failure() {
        let temp = TempAuthDir::new("shutdown-persist");
        let store = OAuthStore::at(&temp.auth_path);
        let expired = OAuthCredential {
            access: "old-access".into(),
            refresh: "old-refresh".into(),
            expires: now_ms().saturating_sub(1_000),
            account_id: None,
        };
        store
            .save(OAuthProvider::Anthropic, &expired)
            .expect("seed auth store");

        let body = r#"{"access_token":"rotated-access","refresh_token":"rotated-refresh","expires_in":3600}"#.to_owned();
        let (token_url, _hits, server) = spawn_mock_token_server(body).await;
        let service = OAuthService::new(
            test_endpoints(token_url),
            Arc::new(SystemBrowser),
            store.clone(),
        )
        .expect("create oauth service");

        store.fail_refresh_persistence(true);
        let fresh = service
            .fresh_credential(OAuthProvider::Anthropic, expired)
            .await
            .expect("refresh succeeds in memory");
        assert_eq!(fresh.credential.access, "rotated-access");
        assert!(fresh.persistence_warning.is_some());

        store.fail_refresh_persistence(false);
        let warnings = service.shutdown().await;
        server.abort();

        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        let persisted = store
            .credential(OAuthProvider::Anthropic)
            .expect("read store")
            .expect("rotated credential must be persisted");
        assert_eq!(persisted.access, "rotated-access");
        assert_eq!(persisted.refresh, "rotated-refresh");
    }

    #[tokio::test]
    async fn ephemeral_fast_client_skips_background_refresh_and_does_not_abort_persistence() {
        let temp = TempAuthDir::new("fast-client");
        let store = OAuthStore::at(&temp.auth_path);
        let near_expiry = OAuthCredential {
            access: "near-access".into(),
            refresh: "near-refresh".into(),
            expires: now_ms().saturating_add(5 * 60 * 1000),
            account_id: None,
        };
        store
            .save(OAuthProvider::Anthropic, &near_expiry)
            .expect("seed near-expiry credential");

        let body = r#"{"access_token":"rotated-access","refresh_token":"rotated-refresh","expires_in":3600}"#.to_owned();
        let (token_url, hits, server) = spawn_mock_token_server(body).await;
        let service = OAuthService::new(
            test_endpoints(token_url),
            Arc::new(SystemBrowser),
            store.clone(),
        )
        .expect("create oauth service");

        let fresh = service
            .fresh_credential_no_background_refresh(OAuthProvider::Anthropic, near_expiry.clone())
            .await
            .expect("return near-expiry credential without background refresh");
        assert_eq!(fresh.credential.access, near_expiry.access);
        assert_eq!(hits.load(Ordering::Acquire), 0);
        assert!(!service.worker.background_inflight[0].load(Ordering::Acquire));

        let expired = OAuthCredential {
            access: "expired-access".into(),
            refresh: "expired-refresh".into(),
            expires: now_ms().saturating_sub(1_000),
            account_id: None,
        };
        store
            .save(OAuthProvider::Anthropic, &expired)
            .expect("seed expired credential");
        store.fail_refresh_persistence(true);
        let rotated = service
            .fresh_credential_no_background_refresh(OAuthProvider::Anthropic, expired)
            .await
            .expect("blocking refresh succeeds in memory");
        assert_eq!(rotated.credential.access, "rotated-access");
        assert!(rotated.persistence_warning.is_some());

        store.fail_refresh_persistence(false);
        service.lifecycle.request_shutdown();
        let pending = service
            .worker
            .reconcile_pending(OAuthProvider::Anthropic)
            .await
            .expect("reconcile_pending must not cancel on shutdown");
        assert!(!pending);

        let persisted = store
            .credential(OAuthProvider::Anthropic)
            .expect("read store")
            .expect("rotated credential must persist despite shutdown flag");
        assert_eq!(persisted.access, "rotated-access");
        assert_eq!(persisted.refresh, "rotated-refresh");
        let _ = service.shutdown().await;
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_production_acquire_and_shutdown_never_returns_shutting_down_service() {
        let lifecycle = OAuthLifecycle::new();
        assert!(!lifecycle.is_shutting_down());
        assert!(lifecycle.try_acquire_owner());
        assert!(!lifecycle.try_begin_shutdown());
        assert!(!lifecycle.is_shutting_down());
        assert!(!lifecycle.release_owner());
        assert!(lifecycle.try_begin_shutdown());
        assert!(lifecycle.is_shutting_down());
        assert!(!lifecycle.try_acquire_owner());
        assert!(lifecycle.release_owner());

        let temp = TempAuthDir::new("concurrent-prod");
        let store = OAuthStore::at(&temp.auth_path);
        let cell = Arc::new(SharedWorkerCell::new(None));
        let mut join_set = tokio::task::JoinSet::new();
        for worker_idx in 0..4usize {
            let cell = Arc::clone(&cell);
            let store = store.clone();
            let do_shutdown = worker_idx % 2 == 1;
            join_set.spawn(async move {
                for _ in 0..150 {
                    let service = OAuthService::acquire_shared_production(&cell, store.clone())
                        .expect("acquire shared production service");
                    assert!(!service.lifecycle.is_shutting_down());
                    tokio::task::yield_now().await;
                    assert!(!service.lifecycle.is_shutting_down());
                    if do_shutdown {
                        let _ = service.shutdown().await;
                    }
                    drop(service);
                }
            });
        }
        while let Some(res) = join_set.join_next().await {
            res.expect("concurrent worker must not panic");
        }
    }
}

