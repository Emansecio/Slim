use super::*;

pub(super) fn code_intel_action_name(request: &CodeIntelRequest) -> &'static str {
    match request {
        CodeIntelRequest::Status { .. } => "status",
        CodeIntelRequest::Definition(_) => "definition",
        CodeIntelRequest::References(_) => "references",
        CodeIntelRequest::Hover(_) => "hover",
        CodeIntelRequest::Symbols(_) => "symbol",
        CodeIntelRequest::Diagnostics(_) => "diagnostics",
    }
}

/// Files the agent wrote or patched since the last post-edit diagnostics note,
/// reset when a loop run starts.
#[derive(Default)]
pub(super) struct EditedFiles {
    paths: Vec<PathBuf>,
    /// Post-edit checks in a row that used their whole deadline.
    slow_checks: u8,
}

impl EditedFiles {
    fn record(&mut self, targets: &[PathBuf]) {
        for path in targets {
            if !self.paths.contains(path) {
                self.paths.push(path.clone());
            }
        }
    }

    pub(super) fn remove_paths(&mut self, targets: &[PathBuf]) {
        self.paths.retain(|existing| !targets.contains(existing));
    }
}

pub(super) async fn run_code_intel_request(
    code_intel: Option<Arc<dyn CodeIntelligence>>,
    request: Result<CodeIntelRequest, String>,
    cancellation: Option<CancellationToken>,
) -> (ToolResult, Option<crate::tools::CodeIntelPresentation>) {
    let Some(code_intel) = code_intel else {
        return (
            ToolResult::fail(
                "code_intel",
                "code_intel unavailable: no language-server manager configured",
            ),
            None,
        );
    };
    let request = match request {
        Ok(request) => request,
        Err(message) => {
            return (
                ToolResult::fail("code_intel", format!("code_intel: {message}")),
                None,
            );
        }
    };
    let action = code_intel_action_name(&request);
    let cache_scope = code_intel.cache_scope();
    let lsp_generation_before = code_intel.cache_generation();
    let cache_slot = if let Some((ws, key)) = code_intel_cache_key(&request, cache_scope) {
        let daemon = tokio::task::spawn_blocking(move || crate::project_index::for_workspace(&ws).ok())
            .await
            .ok()
            .flatten();
        daemon.map(|daemon| {
            let epoch = daemon.fs_epoch();
            (daemon, key, epoch)
        })
    } else {
        None
    };
    if let Some((daemon, key, _)) = &cache_slot {
        if let Some(hit) = daemon.lookup_code_intel(key, lsp_generation_before) {
            return (hit.result, hit.presentation);
        }
    }
    let result = match request {
        CodeIntelRequest::Status { workspace } => code_intel.status(&workspace).await,
        CodeIntelRequest::Definition(mut query) => {
            query.cancellation = cancellation;
            code_intel.definition(&query).await
        }
        CodeIntelRequest::References(mut query) => {
            query.cancellation = cancellation;
            code_intel.references(&query).await
        }
        CodeIntelRequest::Hover(mut query) => {
            query.cancellation = cancellation;
            code_intel.hover(&query).await
        }
        CodeIntelRequest::Symbols(mut query) => {
            query.cancellation = cancellation;
            code_intel.symbols(&query).await
        }
        CodeIntelRequest::Diagnostics(mut query) => {
            query.cancellation = cancellation;
            code_intel.diagnostics(&query).await
        }
    };
    // Error payloads ("error" key) are failures: governors and turn
    // accounting must not observe them as successful tool calls.
    let success = result.payload.get("error").is_none();
    let lsp_generation_after = code_intel.cache_generation();
    // Only cache when the backend generation stayed constant across the entire
    // query: if a server spawned, crashed, evicted, or bumped workspace
    // revision during or immediately after the call (after the pool Lease was
    // dropped), we never store a potentially stale `revision` token under the
    // new generation.
    let cacheable = success
        && lsp_generation_before == lsp_generation_after
        && !result.meta.stale
        && result.meta.state == crate::codeintel::CodeIntelServerState::Ready
        && result.meta.completeness == crate::codeintel::CodeIntelCompleteness::Complete;
    let presentation = crate::tools::presentation_for_code_intel(action, &result);
    let tool_result = ToolResult::new("code_intel", success, presentation.full.clone());
    if cacheable {
        if let Some((daemon, key, epoch)) = cache_slot {
            daemon.store_code_intel(
                key,
                epoch,
                lsp_generation_before,
                crate::project_index::CachedCodeIntelOutcome {
                    result: tool_result.clone(),
                    presentation: Some(presentation.clone()),
                },
            );
        }
    }
    (tool_result, Some(presentation))
}

fn code_intel_cache_key(request: &CodeIntelRequest, cache_scope: u64) -> Option<(PathBuf, String)> {
    match request {
        // Status is live health; diagnostics can receive asynchronous
        // publishDiagnostics updates without any filesystem change.
        CodeIntelRequest::Status { .. } | CodeIntelRequest::Diagnostics(_) => None,
        CodeIntelRequest::Definition(q) => Some((
            q.workspace.clone(),
            format!(
                "{cache_scope:x}|def|{}|{}:{}|{}|{}|{:?}|{:?}",
                q.path.display(),
                q.line,
                q.column,
                q.max_results,
                q.offset,
                q.symbol,
                q.revision
            ),
        )),
        CodeIntelRequest::References(q) => Some((
            q.workspace.clone(),
            format!(
                "{cache_scope:x}|ref|{}|{}:{}|{}|{}|{:?}|{:?}",
                q.path.display(),
                q.line,
                q.column,
                q.max_results,
                q.offset,
                q.symbol,
                q.revision
            ),
        )),
        CodeIntelRequest::Hover(q) => Some((
            q.workspace.clone(),
            format!(
                "{cache_scope:x}|hov|{}|{}:{}|{:?}",
                q.path.display(),
                q.line,
                q.column,
                q.symbol
            ),
        )),
        CodeIntelRequest::Symbols(q) => Some((
            q.workspace.clone(),
            format!(
                "{cache_scope:x}|sym|{:?}|{:?}|{:?}|{}|{}|{:?}",
                q.path, q.server, q.query, q.max_results, q.offset, q.revision
            ),
        )),
    }
}

pub(super) fn prepared_code_intel_request(
    prepared: &PreparedToolInvocation,
) -> Result<CodeIntelRequest, String> {
    if let Some(error) = &prepared.error {
        return Err(error.clone());
    }
    match &prepared.arguments {
        PreparedToolArguments::CodeIntel(request) => Ok(request.clone()),
        _ => Err("prepared code_intel arguments are unavailable".into()),
    }
}

/// Puts the admission feedback in front of a code_intel result, as native
/// tools get it, and returns the presentation source that carries the same
/// prefix.
pub(super) fn admit_code_intel_output(
    result: &mut ToolResult,
    prepared: &PreparedToolInvocation,
    presentation: Option<crate::tools::CodeIntelPresentation>,
) -> Option<ToolPresentationSource> {
    let prefix = crate::tools::admission_output_prefix(&prepared.admission_notes);
    if let Some(prefix) = &prefix {
        result.output.insert_str(0, prefix);
    }
    presentation.map(|presentation| ToolPresentationSource::CodeIntel {
        prefix: prefix.unwrap_or_default(),
        presentation,
    })
}

/// How long the next request waits for the language server to validate a batch
/// of edits. Bounded so a silent server costs one short pause, not a stall,
/// while leaving enough headroom above `EDIT_DIAGNOSTICS_SETTLE` (75 ms) so
/// normal push diagnostics finish without triggering `slow_checks` cascades.
pub(super) const POST_EDIT_DIAGNOSTICS_DEADLINE: std::time::Duration =
    std::time::Duration::from_millis(300);
/// The wait once the server used two whole deadlines in a row.
const POST_EDIT_DIAGNOSTICS_SHORT_DEADLINE: std::time::Duration =
    std::time::Duration::from_millis(100);

/// Short opportunistic deadline when the cell already validated green and called `finish()`.
const POST_EDIT_DIAGNOSTICS_CONCLUDED_DEADLINE: std::time::Duration =
    std::time::Duration::from_millis(100);

impl Runtime {
    /// Runs one code_intel tool call against the installed CodeIntelligence
    /// facade. Only this async path can serve it: LSP queries await
    /// language-server responses.
    pub(super) async fn execute_code_intel(
        &mut self,
        invocation: ToolInvocation<'_>,
        prepared: &PreparedToolInvocation,
        next_seq: u64,
    ) -> Result<(ToolResult, u64), ProviderError> {
        self.ensure_not_cancelled()?;
        let mut seq = next_seq;
        let started_at = self.begin_tool(invocation, &mut seq)?;
        let request = prepared_code_intel_request(prepared);
        let (mut outcome, semantic_presentation) =
            run_code_intel_request(self.code_intel.clone(), request, self.cancellation.clone())
                .await;
        if self.is_cancelled() {
            outcome.success = false;
        }
        if let Some(source) = admit_code_intel_output(&mut outcome, prepared, semantic_presentation)
        {
            self.presentation_sources.insert(
                (
                    invocation.batch_id.to_owned(),
                    invocation.call_id.to_owned(),
                ),
                source,
            );
        }
        self.finish_tool(invocation, &mut outcome, started_at, &mut seq, None)?;
        Ok((outcome, seq))
    }

    /// Prepares the async LSP `didChange`/`didSave` sync future for a mutation,
    /// recording edited paths immediately. Returns `None` when no LSP sync is needed.
    /// Does not duplicate `ProjectIndexDaemon::notify_local_write`, which `ToolRegistry`
    /// already invokes on write/patch.
    pub(super) fn prepare_code_intel_sync_task(
        &mut self,
        cwd: &Path,
        invocation_name: &str,
        prepared: &PreparedToolInvocation,
        outcome: &ToolExecutionOutcome,
    ) -> Option<futures_util::future::BoxFuture<'static, ()>> {
        if (!outcome.result.success
            && outcome.receipt.mutations.is_empty()
            && !outcome.receipt.effects_uncertain)
            || !matches!(invocation_name, "write" | "patch")
        {
            return None;
        }
        let code_intel = self.code_intel.clone()?;
        if prepared.target_paths.is_empty() {
            return None;
        }
        self.edited.record(&prepared.target_paths);
        let text = if outcome.receipt.effects_uncertain || outcome.receipt.fused_shell.is_some() {
            None
        } else {
            match &prepared.arguments {
                PreparedToolArguments::Write { content, .. } => Some(
                    outcome
                        .receipt
                        .synced_text
                        .clone()
                        .unwrap_or_else(|| crate::codeintel::CodeIntelFileUpdate {
                            text: content.clone(),
                            patch: None,
                        }),
                ),
                PreparedToolArguments::Patch { .. } => outcome.receipt.synced_text.clone(),
                _ => None,
            }
        };
        let cwd = cwd.to_path_buf();
        let target_paths = prepared.target_paths.clone();
        let cancellation = self.cancellation.clone();
        let mut prev_rxs = Vec::with_capacity(target_paths.len());
        let mut next_txs = Vec::with_capacity(target_paths.len());
        let mut seen = std::collections::HashSet::with_capacity(target_paths.len());
        for absolute in &target_paths {
            if !seen.insert(absolute) {
                continue;
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            if let Some(prev) = self.pending_lsp_sync_tails.insert(absolute.clone(), rx) {
                prev_rxs.push(prev);
            }
            next_txs.push(tx);
        }
        Some(Box::pin(async move {
            struct SyncOrderGuard(Vec<tokio::sync::oneshot::Sender<()>>);
            impl Drop for SyncOrderGuard {
                fn drop(&mut self) {
                    for tx in self.0.drain(..) {
                        let _ = tx.send(());
                    }
                }
            }
            let _order_guard = SyncOrderGuard(next_txs);
            let synchronize = async move {
                for prev in prev_rxs {
                    let _ = prev.await;
                }
                for (idx, absolute) in target_paths.iter().enumerate() {
                    if idx == 0 {
                        if let Some(update) = text.clone() {
                            code_intel.notify_file_updated(&cwd, absolute, update).await;
                            continue;
                        }
                    }
                    code_intel.notify_file_changed(&cwd, absolute, None).await;
                }
            };
            if let Some(cancellation) = cancellation {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {},
                    _ = synchronize => {},
                }
            } else {
                synchronize.await;
            }
        }))
    }

    /// Best-effort didChange/didSave push after the agent wrote a file. The
    /// warm-only implementation may no-op, but when it does synchronize, the
    /// await establishes protocol order before the next tool call.
    #[allow(dead_code)]
    pub(super) async fn notify_code_intel_after_mutation(
        &mut self,
        cwd: &Path,
        invocation: ToolInvocation<'_>,
        prepared: &PreparedToolInvocation,
        outcome: &ToolExecutionOutcome,
    ) {
        if let Some(task) =
            self.prepare_code_intel_sync_task(cwd, invocation.name, prepared, outcome)
        {
            task.await;
        }
    }

    /// Errors the language server sees in the files this batch wrote or
    /// patched, with explicit coverage in the next request. When `concluded_green`
    /// is true (`finish()` after a passing build/test), uses a short opportunistic
    /// deadline and only surfaces real errors (never coverage-only notes).
    pub(super) async fn post_edit_diagnostics_note_for(
        &mut self,
        cwd: &Path,
        concluded_green: bool,
    ) -> Option<String> {
        let paths = std::mem::take(&mut self.edited.paths);
        if paths.is_empty() {
            return None;
        }
        let code_intel = self.code_intel.as_ref()?;
        // A server that keeps using the whole deadline gets a short one; every
        // fourth check tries the full one again, so a server that warmed up
        // is trusted again.
        let slow = self.edited.slow_checks;
        let deadline = if concluded_green {
            POST_EDIT_DIAGNOSTICS_CONCLUDED_DEADLINE
        } else if slow >= 2 && !slow.is_multiple_of(4) {
            POST_EDIT_DIAGNOSTICS_SHORT_DEADLINE
        } else {
            POST_EDIT_DIAGNOSTICS_DEADLINE
        };
        let started = std::time::Instant::now();
        let report = code_intel
            .diagnostics_after_edits(cwd, &paths, deadline, self.cancellation.clone())
            .await;
        if !concluded_green {
            self.edited.slow_checks = if started.elapsed() >= deadline {
                slow.wrapping_add(1)
            } else {
                0
            };
        }
        let report = report?;
        crate::codeintel::render_edit_diagnostics(&report, !concluded_green)
            .map(|note| self.redact_sensitive(&note))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codeintel::{
        CodeIntelCompleteness, CodeIntelDiagnosticsQuery, CodeIntelMeta, CodeIntelOutcome,
        CodeIntelPositionQuery, CodeIntelServerState, CodeIntelSymbolQuery, CodeIntelligence,
    };
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    struct MockCodeIntel {
        scope: u64,
        generation: AtomicU64,
        bump_during_call: bool,
        completeness: CodeIntelCompleteness,
        stale: bool,
        calls: AtomicUsize,
    }

    impl MockCodeIntel {
        fn new(scope: u64, generation: u64) -> Self {
            Self {
                scope,
                generation: AtomicU64::new(generation),
                bump_during_call: false,
                completeness: CodeIntelCompleteness::Complete,
                stale: false,
                calls: AtomicUsize::new(0),
            }
        }

        fn ready_outcome(&self, payload: serde_json::Value) -> CodeIntelOutcome {
            if self.bump_during_call {
                self.generation.fetch_add(1, Ordering::AcqRel);
            }
            self.calls.fetch_add(1, Ordering::AcqRel);
            CodeIntelOutcome {
                meta: CodeIntelMeta {
                    server: "rust-analyzer".into(),
                    state: CodeIntelServerState::Ready,
                    completeness: self.completeness,
                    document_version: Some(1),
                    stale: self.stale,
                    elapsed_ms: 1,
                },
                payload,
            }
        }
    }

    #[async_trait::async_trait]
    impl CodeIntelligence for MockCodeIntel {
        fn cache_scope(&self) -> u64 {
            self.scope
        }

        fn cache_generation(&self) -> u64 {
            self.generation.load(Ordering::Acquire)
        }

        async fn status(&self, _workspace: &Path) -> CodeIntelOutcome {
            self.ready_outcome(serde_json::json!({ "servers": [] }))
        }

        async fn definition(&self, _query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
            self.ready_outcome(serde_json::json!({ "definitions": [] }))
        }

        async fn references(&self, _query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
            let gen = self.generation.load(Ordering::Acquire);
            self.ready_outcome(serde_json::json!({ "references": [], "revision": gen }))
        }

        async fn hover(&self, _query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
            self.ready_outcome(serde_json::json!({ "hover": "fn foo()" }))
        }

        async fn symbols(&self, _query: &CodeIntelSymbolQuery) -> CodeIntelOutcome {
            self.ready_outcome(serde_json::json!({ "symbols": [] }))
        }

        async fn diagnostics(&self, _query: &CodeIntelDiagnosticsQuery) -> CodeIntelOutcome {
            self.ready_outcome(serde_json::json!({ "diagnostics": [] }))
        }

        async fn notify_file_changed(&self, _workspace: &Path, _path: &Path, _text: Option<String>) {}
    }

    #[tokio::test]
    async fn code_intel_cache_respects_scope_generation_and_never_caches_diagnostics() {
        let dir = std::env::temp_dir().join(format!(
            "slim-core-ci-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("lib.rs");
        std::fs::write(&file, "fn foo() {}\n").unwrap();

        let daemon = crate::project_index::for_workspace(&dir).unwrap();
        let watcher_active = daemon.watcher_active();

        let m1 = Arc::new(MockCodeIntel::new(101, 1));
        let m1_trait: Arc<dyn CodeIntelligence> = m1.clone();
        let hover_req = || {
            Ok(CodeIntelRequest::Hover(CodeIntelPositionQuery {
                workspace: dir.clone(),
                path: file.clone(),
                line: 1,
                column: 4,
                ..Default::default()
            }))
        };

        let _ = run_code_intel_request(Some(m1_trait.clone()), hover_req(), None).await;
        let _ = run_code_intel_request(Some(m1_trait.clone()), hover_req(), None).await;
        if watcher_active {
            assert_eq!(m1.calls.load(Ordering::Acquire), 1, "second call hits cache");
        } else {
            assert_eq!(
                m1.calls.load(Ordering::Acquire),
                2,
                "without active watcher, cache must be bypassed"
            );
        }

        // Bumping generation invalidates the cached entry at the same fs_epoch.
        m1.generation.fetch_add(1, Ordering::AcqRel);
        let _ = run_code_intel_request(Some(m1_trait.clone()), hover_req(), None).await;
        if watcher_active {
            assert_eq!(m1.calls.load(Ordering::Acquire), 2);
        }

        // Distinct manager scope on the same workspace never collides.
        let m2 = Arc::new(MockCodeIntel::new(202, 2));
        let m2_trait: Arc<dyn CodeIntelligence> = m2.clone();
        let _ = run_code_intel_request(Some(m2_trait), hover_req(), None).await;
        assert_eq!(m2.calls.load(Ordering::Acquire), 1);

        // Diagnostics are never cached even when Ready + Complete.
        let diag_req = || {
            Ok(CodeIntelRequest::Diagnostics(CodeIntelDiagnosticsQuery {
                workspace: dir.clone(),
                path: Some(file.clone()),
                ..Default::default()
            }))
        };
        let before_diag = m1.calls.load(Ordering::Acquire);
        let _ = run_code_intel_request(Some(m1_trait.clone()), diag_req(), None).await;
        let _ = run_code_intel_request(Some(m1_trait.clone()), diag_req(), None).await;
        assert_eq!(m1.calls.load(Ordering::Acquire), before_diag + 2);

        // Generation advancing mid-query (e.g. cold start or post-lease crash)
        // must never be stored in the cache.
        let mut racy = MockCodeIntel::new(303, 1);
        racy.bump_during_call = true;
        let racy = Arc::new(racy);
        let racy_trait: Arc<dyn CodeIntelligence> = racy.clone();
        let _ = run_code_intel_request(Some(racy_trait.clone()), hover_req(), None).await;
        let _ = run_code_intel_request(Some(racy_trait), hover_req(), None).await;
        assert_eq!(racy.calls.load(Ordering::Acquire), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_edit_diagnostics_deadline_has_headroom_above_settle() {
        assert!(
            POST_EDIT_DIAGNOSTICS_DEADLINE >= std::time::Duration::from_millis(250),
            "post-edit deadline must leave headroom above LSP settle window"
        );
        assert!(
            POST_EDIT_DIAGNOSTICS_DEADLINE <= std::time::Duration::from_millis(350),
            "post-edit deadline must stay bounded"
        );
        assert!(POST_EDIT_DIAGNOSTICS_DEADLINE > POST_EDIT_DIAGNOSTICS_SHORT_DEADLINE);
    }

    #[tokio::test]
    async fn lsp_sync_tasks_preserve_per_path_order_under_concurrent_joinset() {
        struct RecordingCodeIntel {
            seen: tokio::sync::Mutex<Vec<String>>,
            gate: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        }

        #[async_trait::async_trait]
        impl CodeIntelligence for RecordingCodeIntel {
            async fn status(&self, _workspace: &Path) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn definition(&self, _query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn references(&self, _query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn hover(&self, _query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn symbols(&self, _query: &CodeIntelSymbolQuery) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn diagnostics(&self, _query: &CodeIntelDiagnosticsQuery) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn notify_file_changed(&self, _ws: &Path, _path: &Path, text: Option<String>) {
                let text = text.unwrap_or_default();
                if text == "first" {
                    if let Some(tx) = self.gate.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let rx = self.release.lock().await.take();
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                }
                self.seen.lock().await.push(text);
            }
        }

        let dir = std::env::temp_dir().join(format!("slim-ci3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.rs");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mock = Arc::new(RecordingCodeIntel {
            seen: tokio::sync::Mutex::new(Vec::new()),
            gate: std::sync::Mutex::new(Some(started_tx)),
            release: tokio::sync::Mutex::new(Some(release_rx)),
        });

        let mut runtime = Runtime::new();
        runtime.set_code_intelligence(mock.clone());

        let make_prepared = |content: &str| PreparedToolInvocation {
            mode: crate::OperatingMode::Auto,
            name: "write".into(),
            arguments: PreparedToolArguments::Write {
                content: content.into(),
                expected: None,
                then_run: None,
            },
            admission_notes: Vec::new(),
            canonical_workspace: dir.clone(),
            target_paths: vec![file.clone()],
            spec: None,
            canonical_fingerprint: String::new(),
            error: None,
            structural_rejection: false,
        };
        let rev = runtime.tools.workspace_revision();
        let ok_outcome = || ToolExecutionOutcome {
            result: ToolResult::ok("write", "ok"),
            receipt: ToolExecutionReceipt::unobserved(rev.clone(), rev.clone(), 0),
        };

        let first = runtime
            .prepare_code_intel_sync_task(&dir, "write", &make_prepared("first"), &ok_outcome())
            .unwrap();
        let second = runtime
            .prepare_code_intel_sync_task(&dir, "write", &make_prepared("second"), &ok_outcome())
            .unwrap();
        runtime.pending_lsp_syncs.spawn(second);
        runtime.pending_lsp_syncs.spawn(first);

        let _ = started_rx.await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let _ = release_tx.send(());
        runtime.drain_pending_lsp_syncs().await;

        assert_eq!(*mock.seen.lock().await, vec!["first", "second"]);

        let mut normalized_outcome = ok_outcome();
        normalized_outcome.receipt.synced_text = Some(crate::codeintel::CodeIntelFileUpdate {
            text: "\u{feff}first\r\n".into(),
            patch: None,
        });
        let sync_norm = runtime
            .prepare_code_intel_sync_task(
                &dir,
                "write",
                &make_prepared("first\n"),
                &normalized_outcome,
            )
            .unwrap();
        mock.seen.lock().await.clear();
        sync_norm.await;
        assert_eq!(*mock.seen.lock().await, vec!["\u{feff}first\r\n"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concluded_green_uses_nonzero_diagnostic_budget() {
        struct BudgetRecorder(std::sync::Mutex<Option<std::time::Duration>>);

        #[async_trait::async_trait]
        impl CodeIntelligence for BudgetRecorder {
            async fn status(&self, _workspace: &Path) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn definition(&self, _query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn references(&self, _query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn hover(&self, _query: &CodeIntelPositionQuery) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn symbols(&self, _query: &CodeIntelSymbolQuery) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn diagnostics(&self, _query: &CodeIntelDiagnosticsQuery) -> CodeIntelOutcome {
                unreachable!()
            }
            async fn notify_file_changed(&self, _ws: &Path, _path: &Path, _text: Option<String>) {}
            async fn diagnostics_after_edits(
                &self,
                _workspace: &Path,
                _paths: &[PathBuf],
                deadline: std::time::Duration,
                _cancellation: Option<CancellationToken>,
            ) -> Option<crate::codeintel::EditDiagnosticsReport> {
                *self.0.lock().unwrap() = Some(deadline);
                None
            }
        }

        let recorder = Arc::new(BudgetRecorder(std::sync::Mutex::new(None)));
        let mut runtime = Runtime::new();
        runtime.set_code_intelligence(recorder.clone());
        runtime.edited.record(&[PathBuf::from("src/lib.rs")]);
        let _ = runtime
            .post_edit_diagnostics_note_for(Path::new("."), true)
            .await;
        assert_eq!(
            *recorder.0.lock().unwrap(),
            Some(POST_EDIT_DIAGNOSTICS_CONCLUDED_DEADLINE)
        );
    }
}
