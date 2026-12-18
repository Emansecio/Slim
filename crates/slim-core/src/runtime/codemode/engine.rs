//! One disposable interpreter per cell. Only JSON crosses the host boundary.
//!
//! `tools.call` is a real promise: the worker sends the call with a ticket
//! and keeps running the program; the host answers on the completion channel,
//! in whatever order the calls finish. The worker is its own event loop: it
//! runs the pending jobs, and while the cell's promise is pending it waits for
//! the next completion. Once the program returns, calls it did not await
//! still run to the end. Helpers (`searchTools`, `describeTool`,
//! `listServers`, `store`, `load`) stay synchronous and block until the host
//! replies. Time spent waiting for the host does not count against the
//! JavaScript CPU limit; the wall deadline covers everything.
use std::borrow::Cow;
use std::cell::{Cell as Counter, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    mpsc, Arc, Condvar, LazyLock, Mutex, OnceLock,
};
use std::thread;
use std::time::{Duration, Instant};

use rquickjs::atom::PredefinedAtom;
use rquickjs::function::This;
use rquickjs::object::{AsProperty, Property, PropertyFlags};
use rquickjs::{
    Array, Atom, CaughtError, Context, Ctx, Exception, Function, Module, Object, Persistent,
    Promise, Type as JsType, WriteOptions, WriteOptionsEndianness,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc::{channel, Receiver};
use tokio::sync::oneshot;

use crate::runtime::CancellationToken;

pub(super) const MAX_JSON_BYTES: usize = 1024 * 1024;
pub(super) const MAX_CODE_BYTES: usize = 64 * 1024;
/// Console output kept per cell, the bound of a returned value; the rest is
/// counted, not stored. What exceeds the result budget is not lost: the cell
/// output becomes an artifact like any long tool output.
pub(super) const MAX_CONSOLE_BYTES: usize = MAX_JSON_BYTES;
const INTERRUPTED: &str = "cell cancelled or deadline exceeded";
const HOST_DISCONNECTED: &str = "CodeMode host disconnected";
const DEADLOCK: &str =
    "deadlock: the program awaits a promise that can never settle (no tool call is in flight)";
const MAX_UNHANDLED_REJECTIONS: usize = 16;
const REQUEST_CHANNEL_CAPACITY: usize = 64;
const OUTBOUND_CALL_BATCH_FLUSH: usize = 32;
const GC_MALLOC_THRESHOLD_BYTES: i64 = 4 * 1024 * 1024;

struct ActiveRuntimeHooks {
    stop_flag: Arc<AtomicBool>,
    run: CancellationToken,
    stop: CancellationToken,
    deadline: Instant,
    clock: Rc<CpuClock>,
    ticks: u32,
    unhandled_rejections: Vec<(Persistent<rquickjs::Value<'static>>, String)>,
}

struct WorkerRuntime {
    runtime: rquickjs::Runtime,
    hooks: Rc<RefCell<Option<ActiveRuntimeHooks>>>,
}

impl WorkerRuntime {
    fn new() -> Result<Self, String> {
        let runtime = rquickjs::Runtime::new().map_err(|e| e.to_string())?;
        configure_runtime(&runtime);
        let hooks: Rc<RefCell<Option<ActiveRuntimeHooks>>> = Rc::new(RefCell::new(None));
        {
            let hooks_int = Rc::clone(&hooks);
            runtime.set_interrupt_handler(Some(Box::new(move || {
                let Ok(mut guard) = hooks_int.try_borrow_mut() else {
                    return false;
                };
                let Some(active) = guard.as_mut() else {
                    return false;
                };
                if active.stop_flag.load(Ordering::Relaxed) {
                    return true;
                }
                let t = active.ticks.wrapping_add(1);
                active.ticks = t;
                if t & 63 != 0 {
                    return false;
                }
                if active.run.is_cancelled() || active.stop.is_cancelled() {
                    active.stop_flag.store(true, Ordering::Relaxed);
                    return true;
                }
                let now = Instant::now();
                now >= active.deadline || active.clock.exceeded_at(now)
            })));
        }
        {
            let hooks_rej = Rc::clone(&hooks);
            runtime.set_host_promise_rejection_tracker(Some(Box::new(
                move |ctx, promise, reason, is_handled| {
                    let Ok(mut guard) = hooks_rej.try_borrow_mut() else {
                        return;
                    };
                    let Some(active) = guard.as_mut() else {
                        return;
                    };
                    let key = Persistent::save(&ctx, promise);
                    let list = &mut active.unhandled_rejections;
                    if is_handled {
                        list.retain(|(existing, _)| existing != &key);
                    } else if list.len() < MAX_UNHANDLED_REJECTIONS
                        && !list.iter().any(|(existing, _)| existing == &key)
                    {
                        list.push((key, format_js_rejection(&ctx, reason)));
                    }
                },
            )));
        }
        Ok(Self { runtime, hooks })
    }
}

/// Safely drops a `WorkerRuntime` after clearing all `WarmCell` contexts and
/// active `Persistent` hooks (prevents `JS_FreeRuntime` SIGABRT).
fn drop_worker_runtime(warm_cells: &mut Vec<WarmCell>, warm_rt: &mut Option<WorkerRuntime>) {
    warm_cells.clear();
    if let Some(rt) = warm_rt.take() {
        *rt.hooks.borrow_mut() = None;
        rt.runtime.set_host_promise_rejection_tracker(None);
        rt.runtime.set_interrupt_handler(None);
        drop(rt);
    }
}

thread_local! {
    static WARM_RUNTIME: RefCell<Option<WorkerRuntime>> = const { RefCell::new(None) };
}

static PRELUDE_BYTECODE: OnceLock<Vec<u8>> = OnceLock::new();

fn compile_prelude_bytecode_in_ctx<'js>(
    ctx: &Ctx<'js>,
) -> Option<rquickjs::Module<'js, rquickjs::module::Declared>> {
    let src = format!("export default {PRELUDE};");
    let module = Module::declare(ctx.clone(), "slim_prelude", src).ok()?;
    if PRELUDE_BYTECODE.get().is_none() {
        if let Ok(compiled) = module.write(WriteOptions {
            endianness: WriteOptionsEndianness::Native,
            strip_source: true,
            strip_debug: true,
            ..Default::default()
        }) {
            let _ = PRELUDE_BYTECODE.set(compiled);
        }
    }
    Some(module)
}

const DEFAULT_PREWARM_NATIVES: &[&str] = &[
    "read", "list", "search", "write", "patch", "shell", "glob", "git",
];

struct SharedGetter<'js>(Function<'js>);

impl<'js> AsProperty<'js, ()> for SharedGetter<'js> {
    fn config(
        self,
        ctx: &Ctx<'js>,
    ) -> rquickjs::Result<(
        PropertyFlags,
        rquickjs::Value<'js>,
        rquickjs::Value<'js>,
        rquickjs::Value<'js>,
    )> {
        let flags = (rquickjs::qjs::JS_PROP_HAS_GET
            | rquickjs::qjs::JS_PROP_ENUMERABLE
            | rquickjs::qjs::JS_PROP_HAS_ENUMERABLE
            | rquickjs::qjs::JS_PROP_CONFIGURABLE
            | rquickjs::qjs::JS_PROP_HAS_CONFIGURABLE) as PropertyFlags;
        Ok((
            flags,
            rquickjs::Value::new_undefined(ctx.clone()),
            self.0.into_value(),
            rquickjs::Value::new_undefined(ctx.clone()),
        ))
    }
}

struct WarmAtoms {
    path: Persistent<Atom<'static>>,
    content: Persistent<Atom<'static>>,
    lines: Persistent<Atom<'static>>,
    first_line: Persistent<Atom<'static>>,
    total_lines: Persistent<Atom<'static>>,
    next_offset: Persistent<Atom<'static>>,
    complete: Persistent<Atom<'static>>,
    files: Persistent<Atom<'static>>,
    truncated: Persistent<Atom<'static>>,
    timed_out: Persistent<Atom<'static>>,
    matches: Persistent<Atom<'static>>,
    query: Persistent<Atom<'static>>,
    line: Persistent<Atom<'static>>,
    text: Persistent<Atom<'static>>,
    context: Persistent<Atom<'static>>,
    kind: Persistent<Atom<'static>>,
    name: Persistent<Atom<'static>>,
    start_line: Persistent<Atom<'static>>,
    end_line: Persistent<Atom<'static>>,
    signature: Persistent<Atom<'static>>,
    hits: Persistent<Atom<'static>>,
    total: Persistent<Atom<'static>>,
    next_cursor: Persistent<Atom<'static>>,
    capped: Persistent<Atom<'static>>,
    entries: Persistent<Atom<'static>>,
    branch: Persistent<Atom<'static>>,
    clean: Persistent<Atom<'static>>,
    status: Persistent<Atom<'static>>,
    diff: Persistent<Atom<'static>>,
    staged: Persistent<Atom<'static>>,
    commits: Persistent<Atom<'static>>,
    hash: Persistent<Atom<'static>>,
    short_hash: Persistent<Atom<'static>>,
    author: Persistent<Atom<'static>>,
    date: Persistent<Atom<'static>>,
    subject: Persistent<Atom<'static>>,
    current: Persistent<Atom<'static>>,
    branches: Persistent<Atom<'static>>,
    rev: Persistent<Atom<'static>>,
    output: Persistent<Atom<'static>>,
    definitions: Persistent<Atom<'static>>,
    callers: Persistent<Atom<'static>>,
    callees: Persistent<Atom<'static>>,
    imports: Persistent<Atom<'static>>,
    importers: Persistent<Atom<'static>>,
    tests: Persistent<Atom<'static>>,
    symbols: Persistent<Atom<'static>>,
    target: Persistent<Atom<'static>>,
    tests_covering: Persistent<Atom<'static>>,
    rel_path: Persistent<Atom<'static>>,
    symbol: Persistent<Atom<'static>>,
    qualified: Persistent<Atom<'static>>,
    exported: Persistent<Atom<'static>>,
    is_test: Persistent<Atom<'static>>,
    exists: Persistent<Atom<'static>>,
    is_file: Persistent<Atom<'static>>,
    is_dir: Persistent<Atom<'static>>,
    bytes: Persistent<Atom<'static>>,
    modified_ms: Persistent<Atom<'static>>,
}

impl WarmAtoms {
    fn new<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Self> {
        let mk = |s: &str| -> rquickjs::Result<Persistent<Atom<'static>>> {
            Ok(Persistent::save(ctx, Atom::from_str(ctx.clone(), s)?))
        };
        Ok(Self {
            path: mk("path")?,
            content: mk("content")?,
            lines: mk("lines")?,
            first_line: mk("first_line")?,
            total_lines: mk("total_lines")?,
            next_offset: mk("next_offset")?,
            complete: mk("complete")?,
            files: mk("files")?,
            truncated: mk("truncated")?,
            timed_out: mk("timed_out")?,
            matches: mk("matches")?,
            query: mk("query")?,
            line: mk("line")?,
            text: mk("text")?,
            context: mk("context")?,
            kind: mk("kind")?,
            name: mk("name")?,
            start_line: mk("start_line")?,
            end_line: mk("end_line")?,
            signature: mk("signature")?,
            hits: mk("hits")?,
            total: mk("total")?,
            next_cursor: mk("next_cursor")?,
            capped: mk("capped")?,
            entries: mk("entries")?,
            branch: mk("branch")?,
            clean: mk("clean")?,
            status: mk("status")?,
            diff: mk("diff")?,
            staged: mk("staged")?,
            commits: mk("commits")?,
            hash: mk("hash")?,
            short_hash: mk("short_hash")?,
            author: mk("author")?,
            date: mk("date")?,
            subject: mk("subject")?,
            current: mk("current")?,
            branches: mk("branches")?,
            rev: mk("rev")?,
            output: mk("output")?,
            definitions: mk("definitions")?,
            callers: mk("callers")?,
            callees: mk("callees")?,
            imports: mk("imports")?,
            importers: mk("importers")?,
            tests: mk("tests")?,
            symbols: mk("symbols")?,
            target: mk("target")?,
            tests_covering: mk("tests_covering")?,
            rel_path: mk("rel_path")?,
            symbol: mk("symbol")?,
            qualified: mk("qualified")?,
            exported: mk("exported")?,
            is_test: mk("is_test")?,
            exists: mk("exists")?,
            is_file: mk("is_file")?,
            is_dir: mk("is_dir")?,
            bytes: mk("bytes")?,
            modified_ms: mk("modified_ms")?,
        })
    }

    fn restore<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<RestoredAtoms<'js>> {
        let r = |p: &Persistent<Atom<'static>>| p.clone().restore(ctx);
        Ok(RestoredAtoms {
            path: r(&self.path)?,
            content: r(&self.content)?,
            lines: r(&self.lines)?,
            first_line: r(&self.first_line)?,
            total_lines: r(&self.total_lines)?,
            next_offset: r(&self.next_offset)?,
            complete: r(&self.complete)?,
            files: r(&self.files)?,
            truncated: r(&self.truncated)?,
            timed_out: r(&self.timed_out)?,
            matches: r(&self.matches)?,
            query: r(&self.query)?,
            line: r(&self.line)?,
            text: r(&self.text)?,
            context: r(&self.context)?,
            kind: r(&self.kind)?,
            name: r(&self.name)?,
            start_line: r(&self.start_line)?,
            end_line: r(&self.end_line)?,
            signature: r(&self.signature)?,
            hits: r(&self.hits)?,
            total: r(&self.total)?,
            next_cursor: r(&self.next_cursor)?,
            capped: r(&self.capped)?,
            entries: r(&self.entries)?,
            branch: r(&self.branch)?,
            clean: r(&self.clean)?,
            status: r(&self.status)?,
            diff: r(&self.diff)?,
            staged: r(&self.staged)?,
            commits: r(&self.commits)?,
            hash: r(&self.hash)?,
            short_hash: r(&self.short_hash)?,
            author: r(&self.author)?,
            date: r(&self.date)?,
            subject: r(&self.subject)?,
            current: r(&self.current)?,
            branches: r(&self.branches)?,
            rev: r(&self.rev)?,
            output: r(&self.output)?,
            definitions: r(&self.definitions)?,
            callers: r(&self.callers)?,
            callees: r(&self.callees)?,
            imports: r(&self.imports)?,
            importers: r(&self.importers)?,
            tests: r(&self.tests)?,
            symbols: r(&self.symbols)?,
            target: r(&self.target)?,
            tests_covering: r(&self.tests_covering)?,
            rel_path: r(&self.rel_path)?,
            symbol: r(&self.symbol)?,
            qualified: r(&self.qualified)?,
            exported: r(&self.exported)?,
            is_test: r(&self.is_test)?,
            exists: r(&self.exists)?,
            is_file: r(&self.is_file)?,
            is_dir: r(&self.is_dir)?,
            bytes: r(&self.bytes)?,
            modified_ms: r(&self.modified_ms)?,
        })
    }
}

struct RestoredAtoms<'js> {
    path: Atom<'js>,
    content: Atom<'js>,
    lines: Atom<'js>,
    first_line: Atom<'js>,
    total_lines: Atom<'js>,
    next_offset: Atom<'js>,
    complete: Atom<'js>,
    files: Atom<'js>,
    truncated: Atom<'js>,
    timed_out: Atom<'js>,
    matches: Atom<'js>,
    query: Atom<'js>,
    line: Atom<'js>,
    text: Atom<'js>,
    context: Atom<'js>,
    kind: Atom<'js>,
    name: Atom<'js>,
    start_line: Atom<'js>,
    end_line: Atom<'js>,
    signature: Atom<'js>,
    hits: Atom<'js>,
    total: Atom<'js>,
    next_cursor: Atom<'js>,
    capped: Atom<'js>,
    entries: Atom<'js>,
    branch: Atom<'js>,
    clean: Atom<'js>,
    status: Atom<'js>,
    diff: Atom<'js>,
    staged: Atom<'js>,
    commits: Atom<'js>,
    hash: Atom<'js>,
    short_hash: Atom<'js>,
    author: Atom<'js>,
    date: Atom<'js>,
    subject: Atom<'js>,
    current: Atom<'js>,
    branches: Atom<'js>,
    rev: Atom<'js>,
    output: Atom<'js>,
    definitions: Atom<'js>,
    callers: Atom<'js>,
    callees: Atom<'js>,
    imports: Atom<'js>,
    importers: Atom<'js>,
    tests: Atom<'js>,
    symbols: Atom<'js>,
    target: Atom<'js>,
    tests_covering: Atom<'js>,
    rel_path: Atom<'js>,
    symbol: Atom<'js>,
    qualified: Atom<'js>,
    exported: Atom<'js>,
    is_test: Atom<'js>,
    exists: Atom<'js>,
    is_file: Atom<'js>,
    is_dir: Atom<'js>,
    bytes: Atom<'js>,
    modified_ms: Atom<'js>,
}

struct ActiveCellState {
    sender: tokio::sync::mpsc::Sender<Request>,
    bridge: Rc<Bridge>,
    clock: Rc<CpuClock>,
    console: Rc<RefCell<Console>>,
    wake_rx: Rc<mpsc::Receiver<WorkerWake>>,
    interrupted: Rc<dyn Fn() -> bool>,
    natives: &'static [&'static str],
    object_proto: Persistent<Object<'static>>,
    store_cache: RefCell<HashMap<String, Value>>,
    initial_store_empty: bool,
    initial_store_bytes: usize,
    buffered_store_added_bytes: Counter<usize>,
    outbound_store_count: Counter<usize>,
    can_cache_store: bool,
}

type ActiveCellSlot = Rc<RefCell<Option<ActiveCellState>>>;

struct WarmCell {
    context: Context,
    slot: ActiveCellSlot,
    natives: &'static [&'static str],
    reset_fast: Persistent<Function<'static>>,
    reset_full: Persistent<Function<'static>>,
    lazy_lines_getter: Persistent<Function<'static>>,
    object_proto: Persistent<Object<'static>>,
    array_proto: Persistent<Object<'static>>,
    base_global_atoms: Vec<rquickjs::qjs::JSAtom>,
    base_obj_proto_count: u32,
    base_arr_proto_count: u32,
    atoms: WarmAtoms,
    reuses: usize,
}

struct CellJob {
    code: String,
    run: CancellationToken,
    stop: CancellationToken,
    stop_flag: Arc<AtomicBool>,
    deadline: Instant,
    cpu: Duration,
    sender: tokio::sync::mpsc::Sender<Request>,
    natives: &'static [&'static str],
    wake_rx: mpsc::Receiver<WorkerWake>,
    reply: oneshot::Sender<Output>,
    initial_store_empty: bool,
    initial_store_bytes: usize,
    can_cache_store: bool,
}

enum WorkerMsg {
    Run(Box<CellJob>),
    Prewarm(&'static [&'static str]),
}

struct WorkerSlot {
    pending: Mutex<Option<WorkerMsg>>,
    cvar: Condvar,
    has_warm_runtime: AtomicBool,
}

struct PoolState {
    workers: Vec<Arc<WorkerSlot>>,
    /// LIFO stack of idle worker indices so the most recently used warm worker
    /// is always picked before a cold one.
    idle: Vec<usize>,
}

struct WorkerShared {
    state: Mutex<PoolState>,
    max_workers: usize,
    busy: AtomicUsize,
    prewarm_pending: AtomicBool,
    prewarmed_natives_hash: AtomicU64,
}

fn hash_natives_list(natives: &[&str]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    natives.hash(&mut hasher);
    hasher.finish().max(1)
}

fn spawn_pool_worker(
    shared: &Arc<WorkerShared>,
    idx: usize,
    initial: Option<WorkerMsg>,
) -> Arc<WorkerSlot> {
    let slot = Arc::new(WorkerSlot {
        pending: Mutex::new(initial),
        cvar: Condvar::new(),
        has_warm_runtime: AtomicBool::new(false),
    });
    let pool = Arc::clone(shared);
    let slot_worker = Arc::clone(&slot);
    let _ = thread::Builder::new()
        .name(format!("slim-codemode-js-{idx}"))
        .stack_size(4 * 1024 * 1024)
        .spawn(move || js_worker_loop(pool, idx, slot_worker));
    slot
}

static WORKER_POOL: LazyLock<Arc<WorkerShared>> = LazyLock::new(|| {
    let max_workers = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 8);
    let shared = Arc::new(WorkerShared {
        state: Mutex::new(PoolState {
            workers: Vec::with_capacity(max_workers),
            idle: Vec::with_capacity(max_workers),
        }),
        max_workers,
        busy: AtomicUsize::new(0),
        prewarm_pending: AtomicBool::new(false),
        prewarmed_natives_hash: AtomicU64::new(0),
    });
    // Start with a single worker on demand; grow lazily up to `max_workers`.
    let slot0 = spawn_pool_worker(&shared, 0, None);
    {
        let mut st = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.workers.push(slot0);
        st.idle.push(0);
    }
    shared
});

fn configure_runtime(runtime: &rquickjs::Runtime) {
    runtime.set_memory_limit(32 * 1024 * 1024);
    runtime.set_max_stack_size(512 * 1024);
}

fn collect_own_prop_atoms(ctx: &Ctx<'_>, obj: &Object<'_>) -> Option<Vec<rquickjs::qjs::JSAtom>> {
    unsafe {
        let mut tab: *mut rquickjs::qjs::JSPropertyEnum = std::ptr::null_mut();
        let mut len: u32 = 0;
        let flags = (rquickjs::qjs::JS_GPN_STRING_MASK | rquickjs::qjs::JS_GPN_SYMBOL_MASK) as i32;
        let ret = rquickjs::qjs::JS_GetOwnPropertyNames(
            ctx.as_raw().as_ptr(),
            &mut tab,
            &mut len,
            obj.as_value().as_raw(),
            flags,
        );
        if ret < 0 {
            return None;
        }
        let mut atoms = Vec::with_capacity(len as usize);
        if !tab.is_null() {
            for i in 0..len as usize {
                atoms.push((*tab.add(i)).atom);
            }
            rquickjs::qjs::JS_FreePropertyEnum(ctx.as_raw().as_ptr(), tab, len);
        }
        Some(atoms)
    }
}

fn own_prop_count(ctx: &Ctx<'_>, obj: &Object<'_>) -> Option<u32> {
    unsafe {
        let mut tab: *mut rquickjs::qjs::JSPropertyEnum = std::ptr::null_mut();
        let mut len: u32 = 0;
        let flags = (rquickjs::qjs::JS_GPN_STRING_MASK | rquickjs::qjs::JS_GPN_SYMBOL_MASK) as i32;
        let ret = rquickjs::qjs::JS_GetOwnPropertyNames(
            ctx.as_raw().as_ptr(),
            &mut tab,
            &mut len,
            obj.as_value().as_raw(),
            flags,
        );
        if ret < 0 {
            return None;
        }
        if !tab.is_null() {
            rquickjs::qjs::JS_FreePropertyEnum(ctx.as_raw().as_ptr(), tab, len);
        }
        Some(len)
    }
}

fn native_lazy_lines_getter<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx.clone(),
        |ctx: Ctx<'js>, This(this): This<Object<'js>>| -> rquickjs::Result<Array<'js>> {
            let total_lines: i32 = this.get("total_lines").unwrap_or(-1);
            let content: String = this.get("content").unwrap_or_default();
            let arr = Array::new(ctx.clone())?;
            if total_lines != 0 && !content.is_empty() {
                let trimmed = content
                    .strip_suffix("\r\n")
                    .or_else(|| content.strip_suffix('\n'))
                    .or_else(|| content.strip_suffix('\r'))
                    .unwrap_or(&content);
                for (idx, line) in trimmed.split('\n').enumerate() {
                    arr.set(idx, line.strip_suffix('\r').unwrap_or(line))?;
                }
            }
            let _ = this.prop(
                "lines",
                Property::from(arr.clone())
                    .enumerable()
                    .configurable()
                    .writable(),
            );
            Ok(arr)
        },
    )
}

fn build_warm_cell(
    runtime: &rquickjs::Runtime,
    natives: &'static [&'static str],
) -> Result<WarmCell, String> {
    let context = Context::full(runtime).map_err(|e| e.to_string())?;
    let slot: ActiveCellSlot = Rc::new(RefCell::new(None));
    let built = context.with(|ctx| {
        let caught = |error: rquickjs::Error| CaughtError::from_error(&ctx, error).to_string();
        (|| -> rquickjs::Result<_> {
            let call_fn = slot_call_function(&ctx, Rc::clone(&slot))?;
            let helper_fn = slot_helper_function(&ctx, Rc::clone(&slot))?;
            let log_slot = Rc::clone(&slot);
            let log_fn = Function::new(ctx.clone(), move |line: String| {
                if let Some(active) = log_slot.borrow().as_ref() {
                    active.console.borrow_mut().push(&line);
                }
            })?;
            let grep_fn = native_grep_text_fn(&ctx)?;
            let diff_fn = native_diff_text_fn(&ctx)?;
            let natives_js = Array::new(ctx.clone())?;
            for (idx, &name) in natives.iter().enumerate() {
                natives_js.set(idx, name)?;
            }
            let init = instantiate_prelude(&ctx)?;
            let pair: Array =
                init.call((call_fn, helper_fn, log_fn, natives_js, grep_fn, diff_fn))?;
            let reset_fast: Function = pair.get(0)?;
            let reset_full: Function = pair.get(1)?;
            let lazy_lines_getter = native_lazy_lines_getter(&ctx)?;
            let object_proto: Object = ctx.eval("Object.prototype")?;
            let array_proto: Object = ctx.eval("Array.prototype")?;
            let base_global_atoms =
                collect_own_prop_atoms(&ctx, &ctx.globals()).unwrap_or_default();
            let base_obj_proto_count = own_prop_count(&ctx, &object_proto).unwrap_or(0);
            let base_arr_proto_count = own_prop_count(&ctx, &array_proto).unwrap_or(0);
            let atoms = WarmAtoms::new(&ctx)?;
            Ok((
                Persistent::save(&ctx, reset_fast),
                Persistent::save(&ctx, reset_full),
                Persistent::save(&ctx, lazy_lines_getter),
                Persistent::save(&ctx, object_proto),
                Persistent::save(&ctx, array_proto),
                base_global_atoms,
                base_obj_proto_count,
                base_arr_proto_count,
                atoms,
            ))
        })()
        .map_err(caught)
    });
    match built {
        Ok((
            reset_fast,
            reset_full,
            lazy_lines_getter,
            object_proto,
            array_proto,
            base_global_atoms,
            base_obj_proto_count,
            base_arr_proto_count,
            atoms,
        )) => Ok(WarmCell {
            context,
            slot,
            natives,
            reset_fast,
            reset_full,
            lazy_lines_getter,
            object_proto,
            array_proto,
            base_global_atoms,
            base_obj_proto_count,
            base_arr_proto_count,
            atoms,
            reuses: 0,
        }),
        Err(err) => Err(err),
    }
}

const MAX_WARM_CELLS_PER_WORKER: usize = 2;

fn take_matching_warm_cell(
    warm_cells: &mut Vec<WarmCell>,
    natives: &'static [&'static str],
) -> Option<WarmCell> {
    warm_cells
        .iter()
        .position(|c| c.natives == natives)
        .map(|idx| warm_cells.remove(idx))
}

fn store_warm_cell(warm_cells: &mut Vec<WarmCell>, cell: WarmCell) {
    warm_cells.retain(|c| c.natives != cell.natives);
    while warm_cells.len() >= MAX_WARM_CELLS_PER_WORKER {
        warm_cells.remove(0);
    }
    warm_cells.push(cell);
}

fn js_worker_loop(shared: Arc<WorkerShared>, idx: usize, slot: Arc<WorkerSlot>) {
    let mut warm_runtime: Option<WorkerRuntime> = None;
    let mut warm_cells: Vec<WarmCell> = Vec::with_capacity(MAX_WARM_CELLS_PER_WORKER);
    let mut last_natives: &'static [&'static str] = DEFAULT_PREWARM_NATIVES;

    struct SlotRelease<'a>(&'a AtomicUsize);
    impl Drop for SlotRelease<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    loop {
        let msg = {
            let mut guard = slot
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some(m) = guard.take() {
                    break m;
                }
                guard = slot
                    .cvar
                    .wait(guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };

        let msg_release = SlotRelease(&shared.busy);
        match msg {
            WorkerMsg::Prewarm(natives) => {
                if warm_runtime.is_none() {
                    if let Ok(rt) = WorkerRuntime::new() {
                        warm_runtime = Some(rt);
                    }
                }
                if !natives.is_empty() {
                    last_natives = natives;
                }
                let has_match = warm_cells.iter().any(|c| c.natives == last_natives);
                if !has_match {
                    if let Some(rt) = warm_runtime.as_ref() {
                        if let Ok(fresh) = build_warm_cell(&rt.runtime, last_natives) {
                            store_warm_cell(&mut warm_cells, fresh);
                        }
                    }
                }
                shared.prewarm_pending.store(false, Ordering::Release);
            }
            WorkerMsg::Run(job) => {
                let CellJob {
                    code,
                    run,
                    stop,
                    stop_flag,
                    deadline,
                    cpu,
                    sender,
                    natives,
                    wake_rx,
                    reply,
                    initial_store_empty,
                    initial_store_bytes,
                    can_cache_store,
                } = *job;
                last_natives = natives;
                let _work = run.track_native_work();
                let console = Rc::new(RefCell::new(Console::default()));
                let mut reply_slot = Some(reply);
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    interpret_with_slot(
                        &mut warm_runtime,
                        &mut warm_cells,
                        &code,
                        &run,
                        &stop,
                        &stop_flag,
                        deadline,
                        cpu,
                        sender,
                        natives,
                        &console,
                        wake_rx,
                        &mut reply_slot,
                        initial_store_empty,
                        initial_store_bytes,
                        can_cache_store,
                    )
                }));
                match outcome {
                    Ok(Some(out)) => {
                        if let Some(tx) = reply_slot.take() {
                            let _ = tx.send(out);
                        }
                    }
                    Ok(None) => {}
                    Err(payload) => {
                        drop_worker_runtime(&mut warm_cells, &mut warm_runtime);
                        let detail = if let Some(s) = payload.downcast_ref::<&str>() {
                            (*s).to_owned()
                        } else if let Some(s) = payload.downcast_ref::<String>() {
                            s.clone()
                        } else {
                            "unknown panic".to_owned()
                        };
                        if let Some(tx) = reply_slot.take() {
                            let _ = tx
                                .send(Output::failed(format!("QuickJS worker panicked: {detail}")));
                        }
                    }
                }
                if warm_cells.iter().all(|c| c.natives != last_natives) {
                    if let Some(rt) = warm_runtime.as_ref() {
                        if let Ok(fresh) = build_warm_cell(&rt.runtime, last_natives) {
                            store_warm_cell(&mut warm_cells, fresh);
                        }
                    }
                }
            }
        }
        slot.has_warm_runtime
            .store(warm_runtime.is_some(), Ordering::Release);
        {
            let mut st = shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Return `idx` to `st.idle` BEFORE releasing `shared.busy` so any
            // subsequent caller observing `busy < max_workers` always sees this
            // worker safely in `idle`.
            st.idle.push(idx);
        }
        drop(msg_release);
    }
}

/// Hints the dedicated QuickJS worker pool to initialize warm `Runtime` +
/// pre-bootstrapped `WarmCell`s + `PRELUDE` bytecode ahead of tool dispatch (non-blocking).
pub(crate) fn prewarm_worker_cell() {
    prewarm_worker_cell_with_natives(DEFAULT_PREWARM_NATIVES);
}

pub(crate) fn prewarm_worker_cell_with_natives(natives: &'static [&'static str]) {
    let shared = &*WORKER_POOL;
    let hash = hash_natives_list(natives);
    if shared.prewarmed_natives_hash.load(Ordering::Acquire) == hash {
        return;
    }
    if shared.prewarm_pending.swap(true, Ordering::AcqRel) {
        return;
    }
    if shared
        .busy
        .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            (cur < shared.max_workers).then_some(cur + 1)
        })
        .is_err()
    {
        shared.prewarm_pending.store(false, Ordering::Release);
        return;
    }
    if let Ok(mut st) = shared.state.try_lock() {
        // Prefer an already-warm idle worker, else any idle worker; never
        // spawn extra workers just for prewarming.
        let picked = st
            .idle
            .iter()
            .rposition(|&i| st.workers[i].has_warm_runtime.load(Ordering::Acquire))
            .or_else(|| st.idle.len().checked_sub(1))
            .map(|pos| st.idle.remove(pos));
        if let Some(worker_idx) = picked {
            let slot = Arc::clone(&st.workers[worker_idx]);
            drop(st);
            shared.prewarmed_natives_hash.store(hash, Ordering::Release);
            let mut pending = slot
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *pending = Some(WorkerMsg::Prewarm(natives));
            slot.cvar.notify_one();
            return;
        }
    }
    shared.busy.fetch_sub(1, Ordering::AcqRel);
    shared.prewarm_pending.store(false, Ordering::Release);
}

#[cfg(test)]
pub(crate) fn prelude_bytecode_len() -> Option<usize> {
    if let Some(bytes) = PRELUDE_BYTECODE.get() {
        return Some(bytes.len());
    }
    let runtime = rquickjs::Runtime::new().ok()?;
    let context = Context::full(&runtime).ok()?;
    context.with(|ctx| {
        let _ = compile_prelude_bytecode_in_ctx(&ctx);
    });
    PRELUDE_BYTECODE.get().map(Vec::len)
}

/// A synchronous helper request.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Store { key: String, value: Value },
    Load { key: String },
    SearchTools(SearchArgs),
    DescribeTool { name: String },
    ListServers,
    Finish { answer: String },
    ReadArtifact { args: Value },
    BeginAtomic,
    CommitAtomic,
    RollbackAtomic,
}

/// Arguments of `searchTools(query, {limit, server})`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SearchArgs {
    pub query: String,
    pub limit: Option<usize>,
    pub server: Option<String>,
}

pub(super) struct CallRequest {
    pub ticket: u32,
    pub name: String,
    pub arguments: Value,
    pub raw_arguments: Option<String>,
}

pub(super) enum Request {
    /// Single `tools.call`: the outcome comes back as the completion of `ticket`.
    Call(CallRequest),
    /// Batched `tools.call` wave emitted in one JS tick (e.g. `Promise.all`).
    CallBatch(Vec<CallRequest>),
    /// A synchronous helper; the worker blocks on `WorkerWake::HelperReply`.
    Helper { command: Command },
    /// Buffered safe `store(k, v)` mutations flushed asynchronously before
    /// calls/helpers/cell exit.
    StoreAsync(Vec<(String, Value)>),
    /// The program's promise settled; calls still in flight were not
    /// awaited.
    Returned,
}

/// Wall and JavaScript CPU limits of a cell.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub wall: Duration,
    pub cpu: Duration,
}

/// What a cell produced: its result, captured console and unhandled JS rejections.
pub(super) struct Output {
    pub result: Result<String, String>,
    console: Console,
    unhandled_rejections: Vec<String>,
}

impl Output {
    pub fn failed(error: String) -> Self {
        Self {
            result: Err(error),
            console: Console::default(),
            unhandled_rejections: Vec::new(),
        }
    }

    pub fn has_unhandled_rejections(&self) -> bool {
        !self.unhandled_rejections.is_empty()
    }

    /// The result followed by `note`, unhandled rejections and the console, when there are any.
    pub fn finish(self, note: Option<&str>) -> Result<String, String> {
        let rejections = (!self.unhandled_rejections.is_empty()).then(|| {
            format!(
                "unhandled promise rejection(s): {}",
                self.unhandled_rejections.join("; ")
            )
        });
        let attach = |mut text: String| {
            if let Some(note) = note {
                text.push('\n');
                text.push_str(note);
            }
            if let Some(rejections) = &rejections {
                text.push('\n');
                text.push_str(rejections);
            }
            self.console.attach(text)
        };
        match self.result {
            Ok(output) => Ok(attach(output)),
            Err(error) => Err(attach(error)),
        }
    }
}

/// Zero-copy slice of a cached file delivered straight into QuickJS.
#[derive(Clone, Debug)]
pub(super) struct StructuredReadSlice {
    pub path: String,
    pub text: Arc<str>,
    pub start: usize,
    pub end: usize,
    pub first_line: usize,
    pub total_lines: usize,
    pub next_offset: Option<usize>,
    pub complete: bool,
}

/// Entry in a zero-copy `slim.readMany` batch payload.
#[derive(Clone, Debug)]
pub(super) enum ReadManyItem {
    Text(String),
    SlabSlice {
        text: Arc<str>,
        start: usize,
        end: usize,
        suffix: Option<String>,
    },
    Structured(StructuredReadSlice),
}

/// Typed grep match built directly into QuickJS without `serde_json::Value`.
#[derive(Clone, Debug)]
pub(super) struct GrepHit {
    pub query: String,
    pub path: String,
    pub line: usize,
    pub text: String,
    pub context: Option<Vec<(usize, String)>>,
}

#[derive(Clone, Debug)]
pub(super) struct GrepIndexPayload {
    pub matches: Vec<GrepHit>,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub(super) struct StructuredSearchHit {
    pub path: String,
    pub line: usize,
    pub text: String,
    pub context: Vec<(usize, String)>,
}

#[derive(Clone, Debug)]
pub(super) struct StructuredSearchPayload {
    pub hits: Vec<StructuredSearchHit>,
    pub total: usize,
    pub next_cursor: Option<String>,
    pub capped: bool,
}

#[derive(Clone, Debug)]
pub(super) struct StructuredListPayload {
    pub entries: Vec<String>,
    pub total: usize,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct GitStatusEntry {
    pub status: String,
    pub path: String,
}

#[derive(Clone, Debug)]
pub(super) struct GitCommitEntry {
    pub hash: String,
    pub short_hash: String,
    pub author: String,
    pub date: String,
    pub subject: String,
}

#[derive(Clone, Debug)]
pub(super) enum GitPayload {
    Status {
        branch: String,
        clean: bool,
        entries: Vec<GitStatusEntry>,
    },
    Diff {
        diff: String,
        staged: bool,
        truncated: bool,
    },
    Log {
        commits: Vec<GitCommitEntry>,
    },
    Branch {
        current: String,
        branches: Vec<String>,
    },
    Show {
        rev: String,
        output: String,
        truncated: bool,
    },
}

#[derive(Clone, Debug)]
pub(super) enum GraphPayload {
    Definitions(Vec<crate::project_index::GraphEdgeHit>),
    Callers(Vec<crate::project_index::GraphEdgeHit>),
    Callees(Vec<crate::project_index::GraphEdgeHit>),
    Imports {
        path: String,
        imports: Vec<String>,
        importers: Vec<String>,
    },
    Tests {
        path: String,
        tests: Vec<String>,
    },
    Impact(crate::project_index::ImpactReport),
    Symbols {
        path: String,
        symbols: Vec<crate::project_index::GraphSymbol>,
    },
}

/// Typed outcome delivered across the JS bridge.
#[derive(Clone, Debug)]
pub(super) enum Payload {
    /// Raw string resolved directly into JS without `JSON.parse` (`slim.*` text outputs).
    Text(String),
    /// Zero-copy slice of a RAM-slab file delivered straight into QuickJS.
    TextSlice {
        text: Arc<str>,
        start: usize,
        end: usize,
        suffix: Option<String>,
    },
    /// Pre-parsed MCP envelope value (`isError` rejects, `structuredContent ?? result` resolves directly).
    McpValue(Arc<Value>),
    /// Serialized JSON value resolved via `JSON.parse` (`slim.glob`, `structured: true`).
    #[cfg(test)]
    Json(String),
    /// Raw JSON string parsed directly by QuickJS once (fallback to string on non-JSON, e.g. `readArtifact`).
    JsonRaw(String),
    /// Pre-parsed JSON value converted directly into native JS values without stringify/parse.
    JsonValue(Arc<Value>),
    /// Zero-copy structured read payload built directly from RAM slab into QuickJS.
    ReadStructured(Arc<StructuredReadSlice>),
    /// Zero-copy `slim.readMany` map built directly from RAM slab into QuickJS.
    ReadMany(Arc<Vec<(String, ReadManyItem)>>),
    /// Typed `slim.glob` listing built directly into QuickJS without JSON serialization.
    Glob(Arc<crate::workspace_files::GlobListing>),
    /// Typed `slim.grepIndex` result built directly into QuickJS with cached Atoms.
    GrepIndex(Arc<GrepIndexPayload>),
    /// Typed `slim.outlineMany` result built directly from cached `OutlineSymbol` slices.
    OutlineMany(Arc<Vec<(String, Arc<[crate::tools::outline::OutlineSymbol]>, usize)>>),
    /// Typed `slim.search({ structured: true })` result built directly into QuickJS.
    SearchStructured(Arc<StructuredSearchPayload>),
    /// Typed `slim.list({ structured: true })` result built directly into QuickJS.
    ListStructured(Arc<StructuredListPayload>),
    /// Typed `slim.git` result built directly into QuickJS.
    Git(Arc<GitPayload>),
    /// Typed `slim.graph` result built directly into QuickJS.
    Graph(Arc<GraphPayload>),
    /// Typed `slim.stat` map built directly from RAM slab into QuickJS.
    Stat(Arc<Vec<(String, crate::project_index::CachedFileStat)>>),
}

impl From<Value> for Payload {
    fn from(value: Value) -> Self {
        Self::McpValue(Arc::new(value))
    }
}

/// Event delivered to the worker thread without polling.
enum WorkerWake {
    Completion {
        ticket: u32,
        result: Result<Payload, String>,
    },
    CompletionBatch(Vec<(u32, Result<Payload, String>)>),
    HelperReply(Result<Value, String>),
    Interrupt,
}

pub(super) enum WorkerHandle {
    Pool {
        rx: oneshot::Receiver<Output>,
        _work: super::super::cancellation::NativeWorkGuard,
    },
    Blocking(tokio::task::JoinHandle<Output>),
}

impl std::future::Future for WorkerHandle {
    type Output = Result<Output, tokio::task::JoinError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        match self.get_mut() {
            Self::Pool { rx, .. } => std::pin::Pin::new(rx).poll(cx).map(|res| {
                Ok(res.unwrap_or_else(|_| {
                    Output::failed("QuickJS worker terminated unexpectedly".into())
                }))
            }),
            Self::Blocking(handle) => std::pin::Pin::new(handle).poll(cx),
        }
    }
}

pub(super) struct Cell {
    pub requests: Receiver<Request>,
    pub worker: WorkerHandle,
    /// Cancelled by the run, by the deadline, by the host or on drop. Native
    /// calls observe it directly and MCP calls through its MCP handle.
    pub cancellation: CancellationToken,
    pub stop_flag: Arc<AtomicBool>,
    pub deadline: Instant,
    wake: mpsc::Sender<WorkerWake>,
}

impl Cell {
    /// Marks the worker stop flag and wakes it immediately (zero extra watch task).
    pub fn interrupt(&self) {
        self.cancellation.cancel();
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.wake.send(WorkerWake::Interrupt);
    }

    /// Settles the promise of `ticket`. A worker that already stopped no
    /// longer listens, which is not an error.
    pub fn settle(&self, ticket: u32, result: Result<impl Into<Payload>, String>) {
        let _ = self.wake.send(WorkerWake::Completion {
            ticket,
            result: result.map(Into::into),
        });
    }

    /// Settles a batch of completed calls in a single worker wakeup.
    pub fn settle_batch(&self, mut batch: Vec<(u32, Result<Payload, String>)>) {
        match batch.len() {
            0 => {}
            1 => {
                let (ticket, result) = batch.pop().unwrap();
                let _ = self.wake.send(WorkerWake::Completion { ticket, result });
            }
            _ => {
                let _ = self.wake.send(WorkerWake::CompletionBatch(batch));
            }
        }
    }

    /// Rejects the promise of `ticket` with an error message.
    pub fn reject(&self, ticket: u32, error: impl Into<String>) {
        let _ = self.wake.send(WorkerWake::Completion {
            ticket,
            result: Err(error.into()),
        });
    }

    /// Delivers the reply to a synchronous `Request::Helper`.
    pub fn reply_helper(&self, result: Result<Value, String>) {
        let _ = self.wake.send(WorkerWake::HelperReply(result));
    }
}

impl Drop for Cell {
    fn drop(&mut self) {
        self.interrupt();
    }
}

/// Returns an initializer `(callHost, helper, log, natives, nativeGrep, nativeDiff) => [resetFast, resetFull]`.
/// `natives` names the `slim.<name>` functions (Code mode only).
const PRELUDE: &str = r#"
((callHost, helper, log, natives, nativeGrep, nativeDiff) => {
    const { stringify, parse } = JSON;
    const call = (name, arguments_) => callHost(name, arguments_ ?? {});
    const withShorthand = (key, first, opts) => {
        if (typeof first === 'string') {
            return opts && typeof opts === 'object' ? Object.assign({}, opts, { [key]: first }) : { [key]: first };
        }
        return first ?? {};
    };
    globalThis.tools = Object.freeze({call});
    if (natives.length > 0) {
        const shorthandKeys = {
            read: 'path',
            list: 'path',
            glob: 'pattern',
            search: 'query',
            shell: 'command',
            git: 'op',
        };
        const slimObj = Object.fromEntries(
            natives.map(name => {
                const key = shorthandKeys[name];
                const fullName = 'slim.' + name;
                return [
                    name,
                    key
                        ? (first, opts) => call(fullName, withShorthand(key, first, opts))
                        : args => call(fullName, args ?? {}),
                ];
            }));
        const finishFn = answer => {
            if (typeof answer !== 'string' || answer.trim().length === 0) {
                throw new TypeError('finish() expects a non-empty string answer');
            }
            helper('finish', answer, null);
        };
        Object.defineProperty(slimObj, 'readMany', {value: async (paths, opts) => {
            if (!Array.isArray(paths)) throw new TypeError('slim.readMany() expects an array of paths');
            if (paths.length === 0) return {};
            if (natives.includes('read')) {
                return call('slim.readMany', { paths, opts: opts ?? {} });
            }
            const base = opts ?? {};
            const settled = await Promise.all(paths.map(async entry => {
                const arg = typeof entry === 'string'
                    ? Object.assign({}, base, { path: entry })
                    : Object.assign({}, base, entry);
                return [arg.path, await slimObj.read(arg)];
            }));
            return Object.fromEntries(settled);
        }});
        if (natives.includes('read')) {
            Object.defineProperty(slimObj, 'outlineMany', {value: async (pathsOrReq, opts) => {
                const payload = Array.isArray(pathsOrReq)
                    ? Object.assign({}, opts ?? {}, { paths: pathsOrReq })
                    : (pathsOrReq ?? {});
                return call('slim.outlineMany', payload);
            }});
            Object.defineProperty(slimObj, 'grepIndex', {value: async (queriesOrReq, opts) => {
                const payload = typeof queriesOrReq === 'string'
                    ? Object.assign({}, opts ?? {}, { queries: [queriesOrReq] })
                    : Array.isArray(queriesOrReq)
                        ? Object.assign({}, opts ?? {}, { queries: queriesOrReq })
                        : (queriesOrReq ?? {});
                return call('slim.grepIndex', payload);
            }});
            Object.defineProperty(slimObj, 'graph', {value: async req => {
                return call('slim.graph', req ?? {});
            }});
            Object.defineProperty(slimObj, 'readArtifact', {value: async args => {
                return call('slim.readArtifact', args ?? {});
            }});
            Object.defineProperty(slimObj, 'stat', {value: async paths => {
                const list = typeof paths === 'string' ? [paths] : paths;
                if (!Array.isArray(list)) throw new TypeError('slim.stat() expects an array of paths');
                if (list.length === 0) return {};
                return call('slim.stat', { paths: list });
            }});
        }
        Object.defineProperty(slimObj, 'patchMany', {value: async (specs, opts) => {
            if (!Array.isArray(specs)) throw new TypeError('slim.patchMany() expects an array of patch specs');
            if (specs.length === 0) return [];
            const wantAtomic = opts?.atomic !== false;
            const canBatch = wantAtomic
                && specs.length > 1
                && natives.includes('patch')
                && specs.every(s => s && typeof s === 'object' && typeof s.path === 'string' && Array.isArray(s.edits) && !s.files && !s.then_run);
            if (canBatch) {
                const res = await call('slim.patch', { files: specs.map(s => ({ path: s.path, edits: s.edits })) });
                const parts = typeof res === 'string' ? res.split('\n').filter(Boolean) : [];
                return parts.length === specs.length ? parts : specs.map(() => res);
            }
            return Promise.all(specs.map(spec => slimObj.patch(spec)));
        }});
        Object.defineProperty(slimObj, 'atomic', {value: async fn => {
            if (typeof fn !== 'function') throw new TypeError('slim.atomic() expects a function');
            helper('begin_atomic', null, null);
            try {
                const value = await fn();
                helper('commit_atomic', null, null);
                return value;
            } catch (err) {
                try { helper('rollback_atomic', null, null); } catch {}
                throw err;
            }
        }});
        globalThis.finish = finishFn;
        Object.defineProperty(slimObj, 'finish', {value: finishFn});
        globalThis.slim = Object.freeze(slimObj);
    }
    const lines = text => {
        const s = String(text ?? '');
        return s.length === 0 ? [] : s.split(/\r?\n/);
    };
    const grepText = (text, pattern, opts) => {
        const cfg = opts ?? {};
        const ctx = Math.max(0, (cfg.context ?? 0) | 0);
        if (pattern instanceof RegExp) {
            const raw = lines(text);
            const flags = pattern.flags.replace(/g/g, '') + (cfg.ignoreCase && !pattern.flags.includes('i') ? 'i' : '');
            const re = new RegExp(pattern.source, flags);
            const out = [];
            for (let i = 0; i < raw.length; i++) {
                if (re.test(raw[i])) {
                    const start = Math.max(0, i - ctx);
                    const end = Math.min(raw.length - 1, i + ctx);
                    const context = [];
                    for (let j = start; j <= end; j++) {
                        if (j !== i) context.push({ line: j + 1, text: raw[j] });
                    }
                    out.push({ line: i + 1, text: raw[i], context });
                }
            }
            return out;
        }
        return nativeGrep(String(text ?? ''), String(pattern), Boolean(cfg.ignoreCase), ctx);
    };
    const diffText = (before, after, opts) =>
        nativeDiff(String(before ?? ''), String(after ?? ''), Math.max(0, (opts?.context ?? 2) | 0));
    const parseJsonSafe = (s, fallback = null) => {
        if (typeof s !== 'string') return fallback;
        try { return parse(s); } catch { return fallback; }
    };
    const chunk = (arr, size) => {
        if (!Array.isArray(arr)) throw new TypeError('chunk() expects an array');
        const step = Math.max(1, (size | 0) || 1);
        const out = [];
        for (let i = 0; i < arr.length; i += step) out.push(arr.slice(i, i + step));
        return out;
    };
    const unique = (arr, keyFn) => {
        if (!Array.isArray(arr)) throw new TypeError('unique() expects an array');
        const seen = new Set();
        const out = [];
        for (const item of arr) {
            const key = keyFn ? keyFn(item) : item;
            if (!seen.has(key)) { seen.add(key); out.push(item); }
        }
        return out;
    };
    globalThis.lines = lines;
    globalThis.grepText = grepText;
    globalThis.diffText = diffText;
    globalThis.parseJsonSafe = parseJsonSafe;
    globalThis.chunk = chunk;
    globalThis.unique = unique;
    const text = value => {
        if (typeof value === 'string') return value;
        try {
            const json = stringify(value);
            return json === undefined ? String(value) : json;
        } catch {
            return String(value);
        }
    };
    const write = prefix => (...values) => log(prefix + values.map(text).join(' '));
    globalThis.console = Object.freeze({
        log: write(''), info: write(''), warn: write('warn: '), error: write('error: '),
    });
    globalThis.searchTools = (query, options) => {
        if (typeof query !== 'string') throw new TypeError('searchTools() expects a query string');
        const {limit, server} = options ?? {};
        if (limit !== undefined && (!Number.isInteger(limit) || limit <= 0)) {
            throw new TypeError('searchTools() limit must be a positive integer');
        }
        if (server !== undefined && typeof server !== 'string') {
            throw new TypeError('searchTools() server must be a string');
        }
        return helper('search_tools', query, {limit, server});
    };
    globalThis.describeTool = name => {
        if (typeof name !== 'string') throw new TypeError('describeTool() expects a tool name');
        return helper('describe_tool', name, null);
    };
    globalThis.listServers = () => helper('list_servers', null, null);
    globalThis.store = (key, value) => {
        if (value === undefined) throw new TypeError('store() requires a JSON value (use null to delete)');
        return helper('store', key, value);
    };
    globalThis.load = key => helper('load', key, null);
    const baseGlobals = new Set(Object.getOwnPropertyNames(globalThis));
    const baseSymbols = new Set(Object.getOwnPropertySymbols(globalThis));
    const baseProto = Object.getPrototypeOf(globalThis);
    const baseHelpers = [
        ['slim', globalThis.slim],
        ['tools', globalThis.tools],
        ['console', globalThis.console],
        ['store', globalThis.store],
        ['load', globalThis.load],
        ['lines', globalThis.lines],
        ['grepText', globalThis.grepText],
        ['diffText', globalThis.diffText],
        ['parseJsonSafe', globalThis.parseJsonSafe],
        ['chunk', globalThis.chunk],
        ['unique', globalThis.unique],
        ['searchTools', globalThis.searchTools],
        ['describeTool', globalThis.describeTool],
        ['listServers', globalThis.listServers],
        ['finish', globalThis.finish],
    ];
    const builtinTargets = [
        Object.prototype, Array.prototype, String.prototype, Number.prototype,
        Boolean.prototype, Function.prototype, Promise.prototype, RegExp.prototype,
        Date.prototype, Map.prototype, Set.prototype, Error.prototype,
        JSON, Math, Reflect, Object, Array, String, Number, Promise,
    ].filter(Boolean).map(target => {
        const names = Object.getOwnPropertyNames(target);
        const descs = names.map(k => [k, Object.getOwnPropertyDescriptor(target, k)]);
        return [target, names.length, descs, Object.getOwnPropertySymbols(target).length];
    });
    const builtinsIntact = () => {
        if (Object.getPrototypeOf(globalThis) !== baseProto) return false;
        for (let i = 0; i < baseHelpers.length; i++) {
            const [name, val] = baseHelpers[i];
            if (globalThis[name] !== val) return false;
        }
        for (let i = 0; i < builtinTargets.length; i++) {
            const [target, len, descs, symLen] = builtinTargets[i];
            if (Object.getOwnPropertyNames(target).length !== len) return false;
            if (Object.getOwnPropertySymbols(target).length !== symLen) return false;
            for (let j = 0; j < descs.length; j++) {
                const [k, orig] = descs[j];
                const cur = Object.getOwnPropertyDescriptor(target, k);
                if (!cur || !orig) return false;
                if (!Object.is(cur.value, orig.value) || cur.get !== orig.get || cur.set !== orig.set
                    || cur.writable !== orig.writable || cur.configurable !== orig.configurable) {
                    return false;
                }
            }
        }
        return true;
    };
    const resetFast = () =>
        Object.getOwnPropertySymbols(globalThis).length === baseSymbols.size
        && builtinsIntact();
    const resetFull = () => {
        if (!builtinsIntact()) return false;
        for (const k of Object.getOwnPropertyNames(globalThis)) {
            if (!baseGlobals.has(k)) {
                try {
                    if (!delete globalThis[k]) return false;
                } catch {
                    return false;
                }
            }
        }
        for (const sym of Object.getOwnPropertySymbols(globalThis)) {
            if (!baseSymbols.has(sym)) {
                try {
                    if (!Reflect.deleteProperty(globalThis, sym)) return false;
                } catch {
                    return false;
                }
            }
        }
        return true;
    };
    return [resetFast, resetFull];
})
"#;

/// Console lines of one cell, bounded by [`MAX_CONSOLE_BYTES`].
#[derive(Default)]
struct Console {
    text: String,
    dropped: usize,
}

impl Console {
    fn push(&mut self, line: &str) {
        if self.dropped > 0 {
            self.dropped += line.len();
            return;
        }
        let separator = usize::from(!self.text.is_empty());
        let room = MAX_CONSOLE_BYTES.saturating_sub(self.text.len() + separator);
        let mut keep = room.min(line.len());
        while !line.is_char_boundary(keep) {
            keep -= 1;
        }
        if keep > 0 {
            if separator == 1 {
                self.text.push('\n');
            }
            self.text.push_str(&line[..keep]);
        }
        self.dropped = line.len() - keep;
    }

    /// `output` followed by the captured console, when there is any.
    /// Appends in-place to avoid copying large payloads and suppresses exact
    /// console/return duplicates (`console.log(res); return res;`).
    fn attach(&self, mut output: String) -> String {
        if self.text.is_empty() && self.dropped == 0 {
            return output;
        }
        if self.dropped == 0 && console_duplicates_output(&output, &self.text) {
            return output;
        }
        output.reserve(self.text.len() + 48);
        output.push_str("\nconsole:\n");
        output.push_str(&self.text);
        if self.dropped > 0 {
            use std::fmt::Write as _;
            let _ = write!(output, "\n… console truncated: {} more bytes", self.dropped);
        }
        output
    }
}

fn console_duplicates_output(output: &str, console_text: &str) -> bool {
    let trimmed_console = console_text.trim();
    if trimmed_console.len() < 32 {
        return false;
    }
    let trimmed_output = output.trim();
    if trimmed_console == trimmed_output {
        return true;
    }
    if trimmed_output.starts_with('"')
        && trimmed_output.ends_with('"')
        && serde_json::from_str::<String>(trimmed_output)
            .ok()
            .is_some_and(|decoded| decoded.trim() == trimmed_console)
    {
        return true;
    }
    false
}

/// Tickets issued, calls in flight, pending Rust promises, outbound batches,
/// and completions buffered during a sync helper.
#[derive(Default)]
struct Bridge {
    next_ticket: Counter<u32>,
    in_flight: Counter<usize>,
    pending_promises:
        RefCell<HashMap<u32, (Persistent<Function<'static>>, Persistent<Function<'static>>)>>,
    outbound_calls: RefCell<Vec<CallRequest>>,
    outbound_stores: RefCell<Vec<(String, Value)>>,
    queued_completions: RefCell<VecDeque<(u32, Result<Payload, String>)>>,
}

impl Bridge {
    fn send_req(
        sender: &tokio::sync::mpsc::Sender<Request>,
        clock: &CpuClock,
        req: Request,
    ) -> Result<(), String> {
        match sender.try_send(req) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(req)) => clock
                .paused(|| sender.blocking_send(req))
                .map_err(|_| HOST_DISCONNECTED.to_owned()),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                Err(HOST_DISCONNECTED.to_owned())
            }
        }
    }

    fn flush_outbound_stores(
        &self,
        sender: &tokio::sync::mpsc::Sender<Request>,
        clock: &CpuClock,
    ) -> Result<(), String> {
        let stores = {
            let mut buf = self.outbound_stores.borrow_mut();
            if buf.is_empty() {
                return Ok(());
            }
            std::mem::take(&mut *buf)
        };
        Self::send_req(sender, clock, Request::StoreAsync(stores))
    }

    fn flush_outbound_calls(
        &self,
        sender: &tokio::sync::mpsc::Sender<Request>,
        clock: &CpuClock,
    ) -> Result<(), String> {
        self.flush_outbound_stores(sender, clock)?;
        let mut calls = {
            let mut buf = self.outbound_calls.borrow_mut();
            if buf.is_empty() {
                return Ok(());
            }
            std::mem::take(&mut *buf)
        };
        let req = if calls.len() == 1 {
            Request::Call(calls.pop().unwrap())
        } else {
            Request::CallBatch(calls)
        };
        Self::send_req(sender, clock, req)
    }
}

/// JavaScript execution time, without the waits for the host.
struct CpuClock {
    limit: Duration,
    spent: Counter<Duration>,
    since: Counter<Option<Instant>>,
}

impl CpuClock {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            spent: Counter::new(Duration::ZERO),
            since: Counter::new(Some(Instant::now())),
        }
    }

    fn exceeded(&self) -> bool {
        self.exceeded_at(Instant::now())
    }

    fn exceeded_at(&self, now: Instant) -> bool {
        let running = self
            .since
            .get()
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
        self.spent.get() + running >= self.limit
    }

    /// Runs `wait` with the clock stopped.
    fn paused<T>(&self, wait: impl FnOnce() -> T) -> T {
        if let Some(since) = self.since.take() {
            self.spent.set(self.spent.get() + since.elapsed());
        }
        let result = wait();
        self.since.set(Some(Instant::now()));
        result
    }
}

#[cfg(test)]
pub(super) fn spawn(
    code: String,
    run: CancellationToken,
    limits: Limits,
    natives: &'static [&'static str],
) -> Cell {
    let cell = spawn_with_store_hints(code, run.clone(), limits, natives, false, 2, false);
    watch(
        run,
        cell.cancellation.clone(),
        Arc::clone(&cell.stop_flag),
        cell.deadline,
        cell.wake.clone(),
    );
    cell
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_with_store_hints(
    code: String,
    run: CancellationToken,
    limits: Limits,
    natives: &'static [&'static str],
    initial_store_empty: bool,
    initial_store_bytes: usize,
    can_cache_store: bool,
) -> Cell {
    let (sender, requests) = channel::<Request>(REQUEST_CHANNEL_CAPACITY);
    let (wake, wake_rx) = mpsc::channel::<WorkerWake>();
    let cancellation = CancellationToken::new();
    let deadline = Instant::now() + limits.wall;
    let stop_flag = Arc::new(AtomicBool::new(run.is_cancelled()));
    let stop = cancellation.clone();
    let pool = Arc::clone(&WORKER_POOL);
    let reserved = pool
        .busy
        .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            (cur < pool.max_workers).then_some(cur + 1)
        })
        .is_ok();
    let pool_dispatch = if reserved {
        let (reply_tx, reply_rx) = oneshot::channel::<Output>();
        let job = Box::new(CellJob {
            code: code.clone(),
            run: run.clone(),
            stop: stop.clone(),
            stop_flag: Arc::clone(&stop_flag),
            deadline,
            cpu: limits.cpu,
            sender: sender.clone(),
            natives,
            wake_rx,
            reply: reply_tx,
            initial_store_empty,
            initial_store_bytes,
            can_cache_store,
        });
        let dispatched_slot = {
            let mut st = pool
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // LIFO warm-worker preference: pick the most recently used warm
            // worker from the back, else any idle worker, else grow pool lazily.
            let picked = st
                .idle
                .iter()
                .rposition(|&i| st.workers[i].has_warm_runtime.load(Ordering::Acquire))
                .or_else(|| st.idle.len().checked_sub(1))
                .map(|pos| st.idle.remove(pos));
            if let Some(worker_idx) = picked {
                Ok(Some((Arc::clone(&st.workers[worker_idx]), job)))
            } else if st.workers.len() < pool.max_workers {
                let new_idx = st.workers.len();
                let new_slot = spawn_pool_worker(&pool, new_idx, Some(WorkerMsg::Run(job)));
                st.workers.push(new_slot);
                Ok(None)
            } else {
                // Pool already at max_workers and no idle slot available without
                // blocking; hand back the busy token and run in isolated spawn_blocking.
                pool.busy.fetch_sub(1, Ordering::AcqRel);
                Err(job.wake_rx)
            }
        };
        match dispatched_slot {
            Ok(Some((slot, job))) => {
                let mut pending = slot
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *pending = Some(WorkerMsg::Run(job));
                slot.cvar.notify_one();
                Ok(WorkerHandle::Pool {
                    rx: reply_rx,
                    _work: run.track_native_work(),
                })
            }
            Ok(None) => Ok(WorkerHandle::Pool {
                rx: reply_rx,
                _work: run.track_native_work(),
            }),
            Err(returned_wake_rx) => Err(returned_wake_rx),
        }
    } else {
        Err(wake_rx)
    };
    let worker = match pool_dispatch {
        Ok(handle) => handle,
        Err(wake_rx) => {
            let work = run.track_native_work();
            let stop_flag_worker = Arc::clone(&stop_flag);
            WorkerHandle::Blocking(tokio::task::spawn_blocking(move || {
                let _work = work;
                let console = Rc::new(RefCell::new(Console::default()));
                let mut slot_rt = WARM_RUNTIME.with(|slot| slot.borrow_mut().take());
                let mut slot_cells = Vec::new();
                let output = interpret_with_slot(
                    &mut slot_rt,
                    &mut slot_cells,
                    &code,
                    &run,
                    &stop,
                    &stop_flag_worker,
                    deadline,
                    limits.cpu,
                    sender,
                    natives,
                    &console,
                    wake_rx,
                    &mut None,
                    initial_store_empty,
                    initial_store_bytes,
                    can_cache_store,
                )
                .expect("interpret_with_slot returns output when no reply sender");
                slot_cells.clear();
                if let Some(rt) = slot_rt {
                    WARM_RUNTIME.with(|slot| {
                        let mut s = slot.borrow_mut();
                        if s.is_none() {
                            *s = Some(rt);
                        } else {
                            let mut dummy_cells = Vec::new();
                            let mut dummy_rt = Some(rt);
                            drop_worker_runtime(&mut dummy_cells, &mut dummy_rt);
                        }
                    });
                }
                output
            }))
        }
    };
    Cell {
        requests,
        worker,
        cancellation,
        stop_flag,
        deadline,
        wake,
    }
}

fn instantiate_prelude<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
    if let Some(bytecode) = PRELUDE_BYTECODE.get() {
        if let Ok(module) = unsafe { Module::load(ctx.clone(), bytecode.as_slice()) } {
            if let Ok((evaluated, _promise)) = module.eval() {
                if let Ok(func) = evaluated.get::<_, Function>("default") {
                    return Ok(func);
                }
            }
        }
    } else if let Some(module) = compile_prelude_bytecode_in_ctx(ctx) {
        if let Ok((evaluated, _promise)) = module.eval() {
            if let Ok(func) = evaluated.get::<_, Function>("default") {
                return Ok(func);
            }
        }
    }
    ctx.eval(PRELUDE)
}

fn send_or_return(reply: &mut Option<oneshot::Sender<Output>>, out: Output) -> Option<Output> {
    if let Some(tx) = reply.take() {
        let _ = tx.send(out);
        None
    } else {
        Some(out)
    }
}

fn check_and_reset_warm_cell(cell: &WarmCell) -> bool {
    cell.context.with(|ctx| {
        let globals = ctx.globals();
        let same_globals = collect_own_prop_atoms(&ctx, &globals)
            .is_some_and(|atoms| atoms == cell.base_global_atoms);
        let obj_proto = match cell.object_proto.clone().restore(&ctx) {
            Ok(p) => p,
            Err(_) => return false,
        };
        let arr_proto = match cell.array_proto.clone().restore(&ctx) {
            Ok(p) => p,
            Err(_) => return false,
        };
        if own_prop_count(&ctx, &obj_proto) != Some(cell.base_obj_proto_count)
            || own_prop_count(&ctx, &arr_proto) != Some(cell.base_arr_proto_count)
        {
            return false;
        }
        if same_globals {
            cell.reset_fast
                .clone()
                .restore(&ctx)
                .and_then(|f| f.call::<_, bool>(()))
                .unwrap_or(false)
        } else {
            cell.reset_full
                .clone()
                .restore(&ctx)
                .and_then(|f| f.call::<_, bool>(()))
                .unwrap_or(false)
        }
    })
}

/// Runs one program to its end, with every call it started settled.
#[allow(clippy::too_many_arguments)]
fn interpret_with_slot(
    warm_rt: &mut Option<WorkerRuntime>,
    warm_cells: &mut Vec<WarmCell>,
    code: &str,
    run: &CancellationToken,
    stop: &CancellationToken,
    stop_flag: &Arc<AtomicBool>,
    deadline: Instant,
    cpu: Duration,
    sender: tokio::sync::mpsc::Sender<Request>,
    natives: &'static [&'static str],
    console: &Rc<RefCell<Console>>,
    wake_rx: mpsc::Receiver<WorkerWake>,
    reply: &mut Option<oneshot::Sender<Output>>,
    initial_store_empty: bool,
    initial_store_bytes: usize,
    can_cache_store: bool,
) -> Option<Output> {
    if code.len() > MAX_CODE_BYTES {
        return send_or_return(
            reply,
            Output {
                result: Err("code exceeds 64 KiB".into()),
                console: console.take(),
                unhandled_rejections: Vec::new(),
            },
        );
    }
    let worker_rt = match warm_rt.take().map_or_else(WorkerRuntime::new, Ok) {
        Ok(rt) => rt,
        Err(error) => {
            warm_cells.clear();
            return send_or_return(
                reply,
                Output {
                    result: Err(error),
                    console: console.take(),
                    unhandled_rejections: Vec::new(),
                },
            );
        }
    };
    let clock = Rc::new(CpuClock::new(cpu));
    let interrupted: Rc<dyn Fn() -> bool> = {
        let (run, stop, stop_flag, clock) = (
            run.clone(),
            stop.clone(),
            Arc::clone(stop_flag),
            Rc::clone(&clock),
        );
        Rc::new(move || {
            if stop_flag.load(Ordering::Relaxed) || run.is_cancelled() || stop.is_cancelled() {
                return true;
            }
            let now = Instant::now();
            now >= deadline || clock.exceeded_at(now)
        })
    };
    *worker_rt.hooks.borrow_mut() = Some(ActiveRuntimeHooks {
        stop_flag: Arc::clone(stop_flag),
        run: run.clone(),
        stop: stop.clone(),
        deadline,
        clock: Rc::clone(&clock),
        ticks: 0,
        unhandled_rejections: Vec::new(),
    });
    let mut cell = match take_matching_warm_cell(warm_cells, natives) {
        Some(existing) => existing,
        None => match build_warm_cell(&worker_rt.runtime, natives) {
            Ok(fresh) => fresh,
            Err(error) => {
                let mut rt_opt = Some(worker_rt);
                drop_worker_runtime(warm_cells, &mut rt_opt);
                return send_or_return(
                    reply,
                    Output {
                        result: Err(error),
                        console: console.take(),
                        unhandled_rejections: Vec::new(),
                    },
                );
            }
        },
    };
    let bridge = Rc::new(Bridge::default());
    let wake_rx = Rc::new(wake_rx);
    let returned = sender.clone();
    *cell.slot.borrow_mut() = Some(ActiveCellState {
        sender: sender.clone(),
        bridge: Rc::clone(&bridge),
        clock: Rc::clone(&clock),
        console: Rc::clone(console),
        wake_rx: Rc::clone(&wake_rx),
        interrupted: Rc::clone(&interrupted),
        natives,
        object_proto: cell.object_proto.clone(),
        store_cache: RefCell::new(HashMap::new()),
        initial_store_empty,
        initial_store_bytes,
        buffered_store_added_bytes: Counter::new(0),
        outbound_store_count: Counter::new(0),
        can_cache_store,
    });
    let (result, rejections) = cell.context.with(|ctx| {
        let caught = |error: rquickjs::Error| CaughtError::from_error(&ctx, error).to_string();
        let restored_atoms = match cell.atoms.restore(&ctx) {
            Ok(a) => a,
            Err(error) => {
                if let Some(active) = worker_rt.hooks.borrow_mut().as_mut() {
                    active.unhandled_rejections.clear();
                }
                return (Err(caught(error)), Vec::new());
            }
        };
        let lazy_lines = match cell.lazy_lines_getter.clone().restore(&ctx) {
            Ok(f) => f,
            Err(error) => {
                if let Some(active) = worker_rt.hooks.borrow_mut().as_mut() {
                    active.unhandled_rejections.clear();
                }
                return (Err(caught(error)), Vec::new());
            }
        };
        let loop_ = EventLoop {
            ctx: &ctx,
            bridge: &bridge,
            sender: &sender,
            clock: &clock,
            wake_rx: &wake_rx,
            interrupted: interrupted.as_ref(),
            atoms: &restored_atoms,
            lazy_lines: &lazy_lines,
        };
        let prepared_code = maybe_strip_typescript(code);
        let eval_fn = match ctx.eval::<Function, _>(format!(
            "(async () => {{\"use strict\";\n{prepared_code}\n}})"
        )) {
            Ok(func) => Ok(func),
            Err(err) => {
                let first_error = caught(err);
                match prepared_code {
                    Cow::Owned(_) => {
                        // If TS pre-stripping accidentally touched valid JS, retry raw source.
                        ctx.eval::<Function, _>(format!(
                            "(async () => {{\"use strict\";\n{code}\n}})"
                        ))
                        .map_err(|_| first_error)
                    }
                    Cow::Borrowed(_) => {
                        let stripped = strip_typescript_annotations(code);
                        if stripped != code {
                            ctx.eval::<Function, _>(format!(
                                "(async () => {{\"use strict\";\n{stripped}\n}})"
                            ))
                            .map_err(&caught)
                        } else {
                            Err(first_error)
                        }
                    }
                }
            }
        };
        let eval_promise = eval_fn.and_then(|func| func.call::<_, Promise>(()).map_err(&caught));
        let eval_promise_val = eval_promise
            .as_ref()
            .ok()
            .map(|promise| promise.clone().into_value());
        let mut settled = eval_promise
            .and_then(|promise| loop_.settle_promise(&promise).map_err(&caught))
            .and_then(|value| result_json(&ctx, value).map_err(&caught));
        // Flush any buffered outbound calls or stores before draining/returning.
        if !interrupted() {
            let _ = bridge.flush_outbound_calls(&sender, &clock);
        }
        // The program ended; the calls it did not await still run to the end.
        if loop_.bridge.in_flight.get() > 0 && !interrupted() {
            if returned.try_send(Request::Returned).is_err() {
                let _ = clock.paused(|| returned.blocking_send(Request::Returned));
            }
            if let Err(error) = loop_.drain().map_err(caught) {
                if settled.is_ok() {
                    settled = Err(error);
                }
            }
        }
        while !interrupted() && ctx.execute_pending_job() {}
        // Final store flush (even if program threw after store()) before sending Output.
        let _ = bridge.flush_outbound_stores(&sender, &clock);
        bridge.pending_promises.borrow_mut().clear();
        let mut raw_rejections = worker_rt
            .hooks
            .borrow_mut()
            .as_mut()
            .map(|active| std::mem::take(&mut active.unhandled_rejections))
            .unwrap_or_default();
        if !raw_rejections.is_empty() {
            if let Some(root_val) = eval_promise_val {
                let root = Persistent::save(&ctx, root_val);
                raw_rejections.retain(|(existing, _)| existing != &root);
                drop(root);
            }
        }
        let rejections = raw_rejections
            .into_iter()
            .map(|(_, text)| text)
            .collect::<Vec<_>>();
        (settled, rejections)
    });
    let was_interrupted = interrupted();
    let cpu_exceeded = clock.exceeded();
    let final_result = if cpu_exceeded {
        Err(format!(
            "JavaScript CPU time limit of {} s exceeded (waits for tool calls do not count)",
            cpu.as_secs()
        ))
    } else {
        result
    };
    let is_pool_worker = reply.is_some();
    // Send Output BEFORE dropping `sender`/`cell.slot` so `drive_cell` wakes
    // directly on `Event::Worker` in a single Tokio wakeup (instead of waking
    // on `Event::Request(None)` first).
    let reply_out = send_or_return(
        reply,
        Output {
            result: final_result,
            console: console.take(),
            unhandled_rejections: rejections,
        },
    );
    *cell.slot.borrow_mut() = None;
    *worker_rt.hooks.borrow_mut() = None;
    drop(returned);
    drop(sender);
    const MAX_CONTEXT_REUSES: usize = 64;
    let can_keep_runtime = !was_interrupted && !cpu_exceeded && !worker_rt.runtime.is_job_pending();
    if can_keep_runtime {
        let context_clean =
            is_pool_worker && cell.reuses < MAX_CONTEXT_REUSES && check_and_reset_warm_cell(&cell);
        if context_clean {
            cell.reuses += 1;
            if worker_rt.runtime.memory_usage().malloc_size > GC_MALLOC_THRESHOLD_BYTES {
                worker_rt.runtime.run_gc();
            }
            store_warm_cell(warm_cells, cell);
        } else {
            drop(cell);
            if worker_rt.runtime.memory_usage().malloc_size > GC_MALLOC_THRESHOLD_BYTES {
                worker_rt.runtime.run_gc();
            }
            if is_pool_worker {
                if let Ok(fresh) = build_warm_cell(&worker_rt.runtime, natives) {
                    store_warm_cell(warm_cells, fresh);
                }
            }
        }
        *warm_rt = Some(worker_rt);
    } else {
        drop(cell);
        // Must drop all QuickJS Context/Persistent handles bound to `runtime`
        // BEFORE `runtime` itself drops, otherwise `JS_FreeRuntime` aborts.
        let mut rt_opt = Some(worker_rt);
        drop_worker_runtime(warm_cells, &mut rt_opt);
    }
    reply_out
}

fn split_js_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect()
    }
}

fn grep_text_impl<'js>(
    ctx: Ctx<'js>,
    text: String,
    pattern: String,
    ignore_case: bool,
    context: i32,
) -> rquickjs::Result<Array<'js>> {
    let raw = split_js_lines(&text);
    let ctx_lines = usize::try_from(context.max(0)).unwrap_or(0);
    let ascii_ci = ignore_case && pattern.is_ascii();
    let needle_lower = ignore_case.then(|| {
        if ascii_ci {
            pattern.to_ascii_lowercase()
        } else {
            pattern.to_lowercase()
        }
    });
    let out = Array::new(ctx.clone())?;
    let mut out_idx = 0usize;
    for (i, &line) in raw.iter().enumerate() {
        let matched = match (&needle_lower, ascii_ci) {
            (Some(lower), true) => {
                super::dispatch::contains_ascii_ci(line.as_bytes(), lower.as_bytes())
            }
            (Some(lower), false) => line.to_lowercase().contains(lower.as_str()),
            (None, _) => line.contains(pattern.as_str()),
        };
        if !matched {
            continue;
        }
        let entry = Object::new(ctx.clone())?;
        entry.set("line", i + 1)?;
        entry.set("text", line)?;
        let context_arr = Array::new(ctx.clone())?;
        if ctx_lines > 0 {
            let start = i.saturating_sub(ctx_lines);
            let end = (i + ctx_lines).min(raw.len().saturating_sub(1));
            let mut cidx = 0usize;
            for (j, &cline) in raw.iter().enumerate().take(end + 1).skip(start) {
                if j != i {
                    let cobj = Object::new(ctx.clone())?;
                    cobj.set("line", j + 1)?;
                    cobj.set("text", cline)?;
                    context_arr.set(cidx, cobj)?;
                    cidx += 1;
                }
            }
        }
        entry.set("context", context_arr)?;
        out.set(out_idx, entry)?;
        out_idx += 1;
    }
    Ok(out)
}

fn native_grep_text_fn<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
    Function::new(ctx.clone(), grep_text_impl)
}

fn native_diff_text_fn<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
    use std::fmt::Write as _;
    Function::new(
        ctx.clone(),
        |before: String, after: String, context: i32| -> String {
            let a = split_js_lines(&before);
            let b = split_js_lines(&after);
            let mut p = 0usize;
            while p < a.len() && p < b.len() && a[p] == b[p] {
                p += 1;
            }
            let mut s = 0usize;
            while s < a.len() - p && s < b.len() - p && a[a.len() - 1 - s] == b[b.len() - 1 - s] {
                s += 1;
            }
            let a_mid = &a[p..a.len() - s];
            let b_mid = &b[p..b.len() - s];
            if a_mid.is_empty() && b_mid.is_empty() {
                return String::new();
            }
            let ctx_n = usize::try_from(context.max(0)).unwrap_or(0);
            let mut out = String::new();
            if a_mid.len().saturating_mul(b_mid.len()) > 40_000 {
                let _ = write!(
                    out,
                    "@@ -{},{} +{},{} @@",
                    p + 1,
                    a_mid.len(),
                    p + 1,
                    b_mid.len()
                );
                for &ln in &a[p.saturating_sub(ctx_n)..p] {
                    let _ = write!(out, "\n {ln}");
                }
                for &ln in a_mid {
                    let _ = write!(out, "\n-{ln}");
                }
                for &ln in b_mid {
                    let _ = write!(out, "\n+{ln}");
                }
                let s_end = (a.len() - s + ctx_n).min(a.len());
                for &ln in &a[a.len() - s..s_end] {
                    let _ = write!(out, "\n {ln}");
                }
                return out;
            }
            let (m, n) = (a_mid.len(), b_mid.len());
            let stride = n + 1;
            let mut dp = vec![0u32; (m + 1) * stride];
            for i in (0..m).rev() {
                for j in (0..n).rev() {
                    dp[i * stride + j] = if a_mid[i] == b_mid[j] {
                        dp[(i + 1) * stride + (j + 1)] + 1
                    } else {
                        dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
                    };
                }
            }
            let mut ops: Vec<(char, &str)> = Vec::with_capacity(m + n);
            let (mut i, mut j) = (0usize, 0usize);
            while i < m && j < n {
                if a_mid[i] == b_mid[j] {
                    ops.push((' ', a_mid[i]));
                    i += 1;
                    j += 1;
                } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
                    ops.push(('-', a_mid[i]));
                    i += 1;
                } else {
                    ops.push(('+', b_mid[j]));
                    j += 1;
                }
            }
            while i < m {
                ops.push(('-', a_mid[i]));
                i += 1;
            }
            while j < n {
                ops.push(('+', b_mid[j]));
                j += 1;
            }
            let pre_start = p.saturating_sub(ctx_n);
            let pre_len = p - pre_start;
            let suf_len = s.min(ctx_n);
            let _ = write!(
                out,
                "@@ -{},{} +{},{} @@",
                pre_start + 1,
                a_mid.len() + pre_len + suf_len,
                pre_start + 1,
                b_mid.len() + pre_len + suf_len
            );
            for &ln in &a[pre_start..p] {
                let _ = write!(out, "\n {ln}");
            }
            for (tag, ln) in ops {
                let _ = write!(out, "\n{tag}{ln}");
            }
            for &ln in &a[a.len() - s..a.len() - s + suf_len] {
                let _ = write!(out, "\n {ln}");
            }
            out
        },
    )
}

fn format_js_rejection<'js>(ctx: &Ctx<'js>, reason: rquickjs::Value<'js>) -> String {
    let text = if let Some(exc) = reason.as_exception() {
        exc.to_string()
    } else if let Some(text) = reason.as_string().and_then(|s| s.to_string().ok()) {
        text
    } else if let Ok(Some(json)) = ctx.json_stringify(reason.clone()) {
        json.to_string().unwrap_or_else(|_| "rejected".into())
    } else {
        format!("{:?}", reason.type_of())
    };
    text.lines()
        .next()
        .unwrap_or("rejected")
        .chars()
        .take(200)
        .collect()
}

fn result_json<'js>(ctx: &Ctx<'js>, value: rquickjs::Value<'js>) -> rquickjs::Result<String> {
    match value.type_of() {
        JsType::Null | JsType::Undefined => return Ok("null".to_owned()),
        JsType::Bool => {
            return Ok(if value.as_bool().unwrap_or(false) {
                "true".to_owned()
            } else {
                "false".to_owned()
            });
        }
        JsType::Int => {
            return Ok(value.as_int().unwrap_or(0).to_string());
        }
        _ => {}
    }
    let output = ctx
        .json_stringify(value)?
        .map(|text| text.to_string())
        .transpose()?
        .unwrap_or_else(|| "null".into());
    if output.len() > MAX_JSON_BYTES {
        return Err(Exception::throw_message(
            ctx,
            "cell result exceeds 1 MiB; return a smaller summary",
        ));
    }
    Ok(output)
}

/// Cancels the cell when the run is cancelled or the deadline passes, and wakes
/// the blocked worker thread immediately.
#[cfg(test)]
fn watch(
    run: CancellationToken,
    cell: CancellationToken,
    stop_flag: Arc<AtomicBool>,
    deadline: Instant,
    wake: mpsc::Sender<WorkerWake>,
) {
    tokio::spawn(async move {
        tokio::select! {
            () = cell.cancelled() => {}
            () = run.cancelled() => cell.cancel(),
            () = tokio::time::sleep_until(deadline.into()) => cell.cancel(),
        }
        stop_flag.store(true, Ordering::Relaxed);
        let _ = wake.send(WorkerWake::Interrupt);
    });
}

fn js_value_to_json<'js>(
    ctx: &Ctx<'js>,
    val: rquickjs::Value<'js>,
    depth: usize,
    budget: &mut usize,
    object_proto: Option<&Object<'js>>,
) -> Result<Value, String> {
    if depth > 64 {
        return Err("tool arguments must be JSON-serializable".into());
    }
    match val.type_of() {
        JsType::Null | JsType::Undefined => {
            *budget = budget.saturating_add(4);
            if *budget > MAX_JSON_BYTES {
                return Err("host request exceeds 1 MiB".into());
            }
            Ok(Value::Null)
        }
        JsType::Bool => {
            *budget = budget.saturating_add(5);
            if *budget > MAX_JSON_BYTES {
                return Err("host request exceeds 1 MiB".into());
            }
            Ok(Value::Bool(val.as_bool().unwrap_or(false)))
        }
        JsType::Int => {
            *budget = budget.saturating_add(12);
            if *budget > MAX_JSON_BYTES {
                return Err("host request exceeds 1 MiB".into());
            }
            Ok(Value::from(val.as_int().unwrap_or(0)))
        }
        JsType::Float => {
            *budget = budget.saturating_add(24);
            if *budget > MAX_JSON_BYTES {
                return Err("host request exceeds 1 MiB".into());
            }
            let f = val.as_float().unwrap_or(0.0);
            if !f.is_finite() {
                return Ok(Value::Null);
            }
            if f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
                Ok(Value::from(f as i64))
            } else {
                Ok(serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or(Value::Null))
            }
        }
        JsType::String => {
            let s = val
                .as_string()
                .ok_or_else(|| "tool arguments must be JSON-serializable".to_owned())?
                .to_string()
                .map_err(|e| e.to_string())?;
            *budget = budget.saturating_add(s.len().saturating_add(2));
            if *budget > MAX_JSON_BYTES {
                return Err("host request exceeds 1 MiB".into());
            }
            Ok(Value::String(s))
        }
        JsType::Array => {
            let arr = val
                .as_array()
                .ok_or_else(|| "tool arguments must be JSON-serializable".to_owned())?;
            let len = arr.len();
            *budget = budget.saturating_add(2);
            if *budget > MAX_JSON_BYTES {
                return Err("host request exceeds 1 MiB".into());
            }
            let mut items = Vec::with_capacity(len);
            for i in 0..len {
                let item: rquickjs::Value = arr.get(i).map_err(|e| e.to_string())?;
                if matches!(
                    item.type_of(),
                    JsType::Undefined | JsType::Function | JsType::Symbol
                ) {
                    *budget = budget.saturating_add(5);
                    if *budget > MAX_JSON_BYTES {
                        return Err("host request exceeds 1 MiB".into());
                    }
                    items.push(Value::Null);
                } else {
                    items.push(js_value_to_json(
                        ctx,
                        item,
                        depth + 1,
                        budget,
                        object_proto,
                    )?);
                }
            }
            Ok(Value::Array(items))
        }
        JsType::Object => {
            let obj = val
                .as_object()
                .ok_or_else(|| "tool arguments must be JSON-serializable".to_owned())?;
            // Fast path: plain objects inheriting directly from `Object.prototype`
            // skip prototype-chain `toJSON` lookup unless an own `toJSON` exists
            // (checked via `PredefinedAtom::ToJSON` with zero string hashing).
            let check_to_json = match object_proto {
                Some(proto) if obj.get_prototype().as_ref() == Some(proto) => {
                    obj.contains_key(PredefinedAtom::ToJSON).unwrap_or(false)
                }
                _ => true,
            };
            if check_to_json {
                if let Ok(prop) = obj.get::<_, rquickjs::Value>(PredefinedAtom::ToJSON) {
                    if let Some(to_json) = prop.as_function() {
                        let converted: rquickjs::Value = to_json
                            .call((This(obj.clone()),))
                            .map_err(|e| CaughtError::from_error(ctx, e).to_string())?;
                        return js_value_to_json(ctx, converted, depth + 1, budget, object_proto);
                    }
                }
            }
            *budget = budget.saturating_add(2);
            if *budget > MAX_JSON_BYTES {
                return Err("host request exceeds 1 MiB".into());
            }
            let mut map = serde_json::Map::new();
            for entry in obj.props::<String, rquickjs::Value>() {
                let (k, v) = entry.map_err(|e| e.to_string())?;
                if matches!(
                    v.type_of(),
                    JsType::Undefined | JsType::Function | JsType::Symbol
                ) {
                    continue;
                }
                *budget = budget.saturating_add(k.len().saturating_add(4));
                if *budget > MAX_JSON_BYTES {
                    return Err("host request exceeds 1 MiB".into());
                }
                map.insert(
                    k,
                    js_value_to_json(ctx, v, depth + 1, budget, object_proto)?,
                );
            }
            Ok(Value::Object(map))
        }
        JsType::BigInt | JsType::Function | JsType::Symbol | _ => {
            Err("tool arguments must be JSON-serializable".into())
        }
    }
}

/// Starts an async `tools.call` on the host, creating the Promise directly in
/// Rust (`ctx.promise()`) and buffering outbound calls for the current JS tick
/// into `Request::CallBatch`.
fn slot_call_function<'js>(
    ctx: &Ctx<'js>,
    slot: ActiveCellSlot,
) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>,
              name: String,
              args_val: rquickjs::Value<'js>|
              -> rquickjs::Result<Promise<'js>> {
            let slot_ref = slot.borrow();
            let active = slot_ref
                .as_ref()
                .ok_or_else(|| Exception::throw_message(&ctx, HOST_DISCONNECTED))?;
            let mut budget = name.len();
            if budget > MAX_JSON_BYTES {
                return Err(Exception::throw_message(&ctx, "host request exceeds 1 MiB"));
            }
            if (active.interrupted)() {
                return Err(Exception::throw_message(&ctx, INTERRUPTED));
            }
            let object_proto = active.object_proto.clone().restore(&ctx).ok();
            let arguments = js_value_to_json(&ctx, args_val, 0, &mut budget, object_proto.as_ref())
                .map_err(|error| Exception::throw_message(&ctx, &error))?;
            let (promise, resolve, reject) = ctx.promise()?;
            let ticket = active.bridge.next_ticket.get();
            active.bridge.next_ticket.set(ticket.wrapping_add(1));
            active.bridge.pending_promises.borrow_mut().insert(
                ticket,
                (
                    Persistent::save(&ctx, resolve),
                    Persistent::save(&ctx, reject),
                ),
            );
            active
                .bridge
                .in_flight
                .set(active.bridge.in_flight.get() + 1);
            let should_flush = {
                let mut outbound = active.bridge.outbound_calls.borrow_mut();
                outbound.push(CallRequest {
                    ticket,
                    name,
                    arguments,
                    raw_arguments: None,
                });
                outbound.len() >= OUTBOUND_CALL_BATCH_FLUSH
            };
            if should_flush {
                active
                    .bridge
                    .flush_outbound_calls(&active.sender, &active.clock)
                    .map_err(|error| Exception::throw_message(&ctx, &error))?;
            }
            Ok(promise)
        },
    )
}

/// Runs a synchronous helper without `JSON.stringify`/`serde_json::from_str`
/// overhead, serving `describeTool('slim.*')` and `load()` locally with zero
/// clone/IPC and buffering safe `store()` writes asynchronously.
fn slot_helper_function<'js>(
    ctx: &Ctx<'js>,
    slot: ActiveCellSlot,
) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>,
              op: String,
              arg1: rquickjs::Value<'js>,
              arg2: rquickjs::Value<'js>|
              -> rquickjs::Result<rquickjs::Value<'js>> {
            let slot_ref = slot.borrow();
            let active = slot_ref
                .as_ref()
                .ok_or_else(|| Exception::throw_message(&ctx, HOST_DISCONNECTED))?;
            if (active.interrupted)() {
                return Err(Exception::throw_message(&ctx, INTERRUPTED));
            }
            // Fast zero-IPC, zero-clone worker-local paths before building Command.
            if op == "load" && active.can_cache_store {
                let key = arg1
                    .as_string()
                    .ok_or_else(|| Exception::throw_message(&ctx, "load() expects a string key"))?
                    .to_string()?;
                if let Some(hit) = active.store_cache.borrow().get(&key) {
                    return json_value_to_js(&ctx, hit, 0);
                }
                if active.initial_store_empty {
                    return Ok(rquickjs::Value::new_null(ctx.clone()));
                }
            } else if op == "describe_tool" && active.can_cache_store {
                let name = arg1
                    .as_string()
                    .ok_or_else(|| {
                        Exception::throw_message(&ctx, "describeTool() expects a tool name")
                    })?
                    .to_string()?;
                if let Some(local) =
                    super::discovery::describe_native_for_worker(&name, active.natives)
                {
                    return match local {
                        Some(arc_val) => json_value_to_js(&ctx, &arc_val, 0),
                        None => Ok(rquickjs::Value::new_null(ctx.clone())),
                    };
                }
            }
            let object_proto = active.object_proto.clone().restore(&ctx).ok();
            let mut budget = op.len();
            let mut store_mirror_update: Option<(String, Value)> = None;
            let command = match op.as_str() {
                "load" => {
                    let key = arg1
                        .as_string()
                        .ok_or_else(|| {
                            Exception::throw_message(&ctx, "load() expects a string key")
                        })?
                        .to_string()?;
                    Command::Load { key }
                }
                "store" => {
                    let key = arg1
                        .as_string()
                        .ok_or_else(|| {
                            Exception::throw_message(&ctx, "store() expects a string key")
                        })?
                        .to_string()?;
                    budget = budget.saturating_add(key.len());
                    let value = js_value_to_json(&ctx, arg2, 0, &mut budget, object_proto.as_ref())
                            .map_err(|e| Exception::throw_message(&ctx, &e))?;
                    if active.can_cache_store {
                        if key.is_empty() || key.len() > 128 {
                            return Err(Exception::throw_message(
                                &ctx,
                                "store key must contain 1-128 bytes",
                            ));
                        }
                        if value.is_null() {
                            let count = active.outbound_store_count.get();
                            if count >= super::MAX_HOST_REQUESTS {
                                return Err(Exception::throw_message(
                                    &ctx,
                                    "cell host-request limit exceeded",
                                ));
                            }
                            active.outbound_store_count.set(count.saturating_add(1));
                            active
                                .store_cache
                                .borrow_mut()
                                .insert(key.clone(), Value::Null);
                            let flush_now = {
                                let mut out = active.bridge.outbound_stores.borrow_mut();
                                out.push((key, Value::Null));
                                out.len() >= 128
                            };
                            if flush_now {
                                active
                                    .bridge
                                    .flush_outbound_stores(&active.sender, &active.clock)
                                    .map_err(|e| Exception::throw_message(&ctx, &e))?;
                            }
                            return Ok(rquickjs::Value::new_null(ctx.clone()));
                        }
                        if let (Some(key_bytes), Some(val_bytes)) = (
                            super::calls::json_serialized_len_bounded(
                                &Value::String(key.clone()),
                                512,
                            ),
                            super::calls::json_serialized_len_bounded(
                                &value,
                                super::MAX_STATE_BYTES,
                            ),
                        ) {
                            let entry_bytes = key_bytes.saturating_add(2).saturating_add(val_bytes);
                            let projected = active
                                .initial_store_bytes
                                .saturating_add(active.buffered_store_added_bytes.get())
                                .saturating_add(entry_bytes)
                                .saturating_add(64);
                            let count = active.outbound_store_count.get();
                            if projected <= super::MAX_STATE_BYTES
                                && count < super::MAX_HOST_REQUESTS
                            {
                                active.outbound_store_count.set(count.saturating_add(1));
                                active.buffered_store_added_bytes.set(
                                    active
                                        .buffered_store_added_bytes
                                        .get()
                                        .saturating_add(entry_bytes),
                                );
                                active
                                    .store_cache
                                    .borrow_mut()
                                    .insert(key.clone(), value.clone());
                                let flush_now = {
                                    let mut out = active.bridge.outbound_stores.borrow_mut();
                                    out.push((key, value));
                                    out.len() >= 128
                                };
                                if flush_now {
                                    active
                                        .bridge
                                        .flush_outbound_stores(&active.sender, &active.clock)
                                        .map_err(|e| Exception::throw_message(&ctx, &e))?;
                                }
                                return Ok(rquickjs::Value::new_null(ctx.clone()));
                            }
                        }
                        store_mirror_update = Some((key.clone(), value.clone()));
                    }
                    Command::Store { key, value }
                }
                "search_tools" => {
                    let query = arg1
                        .as_string()
                        .ok_or_else(|| {
                            Exception::throw_message(&ctx, "searchTools() expects a query string")
                        })?
                        .to_string()?;
                    let mut limit = None;
                    let mut server = None;
                    if let Some(obj) = arg2.as_object() {
                        if let Ok(v) = obj.get::<_, rquickjs::Value>("limit") {
                            if !v.is_undefined() && !v.is_null() {
                                if let Some(i) = v.as_int() {
                                    limit = usize::try_from(i).ok();
                                } else if let Some(f) = v.as_float() {
                                    if f >= 0.0 && f.fract() == 0.0 {
                                        limit = Some(f as usize);
                                    }
                                }
                            }
                        }
                        if let Ok(v) = obj.get::<_, rquickjs::Value>("server") {
                            if let Some(s) = v.as_string() {
                                server = Some(s.to_string()?);
                            }
                        }
                    }
                    Command::SearchTools(SearchArgs {
                        query,
                        limit,
                        server,
                    })
                }
                "describe_tool" => {
                    let name = arg1
                        .as_string()
                        .ok_or_else(|| {
                            Exception::throw_message(&ctx, "describeTool() expects a tool name")
                        })?
                        .to_string()?;
                    Command::DescribeTool { name }
                }
                "list_servers" => Command::ListServers,
                "finish" => {
                    let answer = arg1
                        .as_string()
                        .ok_or_else(|| {
                            Exception::throw_message(
                                &ctx,
                                "finish() expects a non-empty string answer",
                            )
                        })?
                        .to_string()?;
                    if answer.len() > MAX_JSON_BYTES {
                        return Err(Exception::throw_message(&ctx, "host request exceeds 1 MiB"));
                    }
                    Command::Finish { answer }
                }
                "read_artifact" => {
                    let args = js_value_to_json(&ctx, arg1, 0, &mut budget, object_proto.as_ref())
                        .map_err(|e| Exception::throw_message(&ctx, &e))?;
                    Command::ReadArtifact { args }
                }
                "begin_atomic" => Command::BeginAtomic,
                "commit_atomic" => Command::CommitAtomic,
                "rollback_atomic" => Command::RollbackAtomic,
                other => {
                    return Err(Exception::throw_message(
                        &ctx,
                        &format!("unknown helper op `{other}`"),
                    ));
                }
            };
            // Flush any buffered outbound calls and stores before synchronous helper
            // so host ordering (e.g. store -> load/commit_atomic/rollback_atomic) is exact.
            active
                .bridge
                .flush_outbound_calls(&active.sender, &active.clock)
                .map_err(|e| Exception::throw_message(&ctx, &e))?;
            let load_key = match &command {
                Command::Load { key } if active.can_cache_store => Some(key.clone()),
                _ => None,
            };
            let reply = active
                .clock
                .paused(|| {
                    match active.sender.try_send(Request::Helper { command }) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Full(req)) => {
                            active
                                .sender
                                .blocking_send(req)
                                .map_err(|_| HOST_DISCONNECTED.to_owned())?;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            return Err(HOST_DISCONNECTED.to_owned());
                        }
                    }
                    loop {
                        if (active.interrupted)() {
                            return Err(INTERRUPTED.into());
                        }
                        match active.wake_rx.recv() {
                            Ok(WorkerWake::HelperReply(result)) => return result,
                            Ok(WorkerWake::Completion { ticket, result }) => {
                                active
                                    .bridge
                                    .queued_completions
                                    .borrow_mut()
                                    .push_back((ticket, result));
                            }
                            Ok(WorkerWake::CompletionBatch(batch)) => {
                                active.bridge.queued_completions.borrow_mut().extend(batch);
                            }
                            Ok(WorkerWake::Interrupt) => {}
                            Err(_) => return Err(HOST_DISCONNECTED.into()),
                        }
                    }
                })
                .map_err(|e| Exception::throw_message(&ctx, &e))?;
            if let Some((k, v)) = store_mirror_update {
                active.store_cache.borrow_mut().insert(k, v);
            } else if let Some(k) = load_key {
                active.store_cache.borrow_mut().insert(k, reply.clone());
            }
            json_value_to_js(&ctx, &reply, 0)
        },
    )
}

/// The worker's event loop over the program's promises.
struct EventLoop<'a, 'js> {
    ctx: &'a Ctx<'js>,
    bridge: &'a Bridge,
    sender: &'a tokio::sync::mpsc::Sender<Request>,
    clock: &'a CpuClock,
    wake_rx: &'a mpsc::Receiver<WorkerWake>,
    interrupted: &'a dyn Fn() -> bool,
    atoms: &'a RestoredAtoms<'js>,
    lazy_lines: &'a Function<'js>,
}

impl<'js> EventLoop<'_, 'js> {
    fn flush_outbound(&self) -> rquickjs::Result<()> {
        self.bridge
            .flush_outbound_calls(self.sender, self.clock)
            .map_err(|error| Exception::throw_message(self.ctx, &error))
    }

    /// Runs pending jobs until `promise` settles, waiting for call
    /// completions in between. A pending promise with no call in flight can
    /// never settle and fails as a deadlock.
    fn settle_promise(&self, promise: &Promise<'js>) -> rquickjs::Result<rquickjs::Value<'js>> {
        loop {
            match promise.finish::<rquickjs::Value>() {
                Err(rquickjs::Error::WouldBlock) => {}
                settled => return settled,
            }
            self.flush_outbound()?;
            if self.bridge.in_flight.get() == 0 {
                return Err(Exception::throw_message(self.ctx, DEADLOCK));
            }
            self.next_completions()?;
        }
    }

    /// Settles every call still in flight after the program returned, and
    /// whatever those settlements start.
    fn drain(&self) -> rquickjs::Result<()> {
        while self.bridge.in_flight.get() > 0 {
            if (self.interrupted)() {
                return Err(Exception::throw_message(self.ctx, INTERRUPTED));
            }
            self.flush_outbound()?;
            self.next_completions()?;
            while !(self.interrupted)() && self.ctx.execute_pending_job() {}
            self.flush_outbound()?;
        }
        Ok(())
    }

    /// Waits for the next completion(s) and settles every one available.
    fn next_completions(&self) -> rquickjs::Result<()> {
        if (self.interrupted)() {
            return Err(Exception::throw_message(self.ctx, INTERRUPTED));
        }
        let first_queued = self.bridge.queued_completions.borrow_mut().pop_front();
        if let Some((ticket, result)) = first_queued {
            self.settle_one(ticket, result)?;
            loop {
                let next_queued = self.bridge.queued_completions.borrow_mut().pop_front();
                let Some((ticket, result)) = next_queued else {
                    break;
                };
                if (self.interrupted)() {
                    return Err(Exception::throw_message(self.ctx, INTERRUPTED));
                }
                self.settle_one(ticket, result)?;
            }
            return self.drain_ready_wakes();
        }
        let wake = self.clock.paused(|| loop {
            if (self.interrupted)() {
                return Err(INTERRUPTED);
            }
            match self.wake_rx.recv() {
                Ok(w @ (WorkerWake::Completion { .. } | WorkerWake::CompletionBatch(_))) => {
                    return Ok(w);
                }
                Ok(WorkerWake::HelperReply(_) | WorkerWake::Interrupt) => {}
                Err(_) => return Err(HOST_DISCONNECTED),
            }
        });
        let wake = wake.map_err(|error| Exception::throw_message(self.ctx, error))?;
        self.apply_wake(wake)?;
        self.drain_ready_wakes()
    }

    fn apply_wake(&self, wake: WorkerWake) -> rquickjs::Result<()> {
        match wake {
            WorkerWake::Completion { ticket, result } => self.settle_one(ticket, result),
            WorkerWake::CompletionBatch(batch) => {
                for (ticket, result) in batch {
                    if (self.interrupted)() {
                        return Err(Exception::throw_message(self.ctx, INTERRUPTED));
                    }
                    self.settle_one(ticket, result)?;
                }
                Ok(())
            }
            WorkerWake::Interrupt => {
                if (self.interrupted)() {
                    return Err(Exception::throw_message(self.ctx, INTERRUPTED));
                }
                Ok(())
            }
            WorkerWake::HelperReply(_) => Ok(()),
        }
    }

    fn drain_ready_wakes(&self) -> rquickjs::Result<()> {
        while let Ok(wake) = self.wake_rx.try_recv() {
            if (self.interrupted)() {
                return Err(Exception::throw_message(self.ctx, INTERRUPTED));
            }
            self.apply_wake(wake)?;
        }
        Ok(())
    }

    fn settle_one(&self, ticket: u32, result: Result<Payload, String>) -> rquickjs::Result<()> {
        settle_completion(
            self.ctx,
            self.bridge,
            self.atoms,
            self.lazy_lines,
            ticket,
            result,
        )
    }
}

fn json_value_to_js<'js>(
    ctx: &Ctx<'js>,
    val: &Value,
    depth: usize,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    if depth > 256 {
        return Err(Exception::throw_message(
            ctx,
            "structured JSON nesting exceeds max depth",
        ));
    }
    match val {
        Value::Null => Ok(rquickjs::Value::new_null(ctx.clone())),
        Value::Bool(b) => Ok(rquickjs::Value::new_bool(ctx.clone(), *b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64().and_then(|v| i32::try_from(v).ok()) {
                Ok(rquickjs::Value::new_int(ctx.clone(), i))
            } else if let Some(f) = n.as_f64() {
                Ok(rquickjs::Value::new_float(ctx.clone(), f))
            } else {
                Ok(rquickjs::Value::new_null(ctx.clone()))
            }
        }
        Value::String(s) => rquickjs::String::from_str(ctx.clone(), s).map(|js| js.into_value()),
        Value::Array(items) => {
            let arr = Array::new(ctx.clone())?;
            for (idx, item) in items.iter().enumerate() {
                arr.set(idx, json_value_to_js(ctx, item, depth + 1)?)?;
            }
            Ok(arr.into_value())
        }
        Value::Object(map) => {
            let obj = Object::new(ctx.clone())?;
            for (k, v) in map {
                obj.set(k.as_str(), json_value_to_js(ctx, v, depth + 1)?)?;
            }
            Ok(obj.into_value())
        }
    }
}

fn u64_to_js<'js>(ctx: &Ctx<'js>, n: u64) -> rquickjs::Value<'js> {
    if let Ok(i) = i32::try_from(n) {
        rquickjs::Value::new_int(ctx.clone(), i)
    } else {
        rquickjs::Value::new_float(ctx.clone(), n as f64)
    }
}

fn structured_read_to_js<'js>(
    ctx: &Ctx<'js>,
    slice: &StructuredReadSlice,
    atoms: &RestoredAtoms<'js>,
    lazy_lines: &Function<'js>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let obj = Object::new(ctx.clone())?;
    let content = slice.text.get(slice.start..slice.end).unwrap_or("");
    let next_val = match slice.next_offset {
        Some(n) => rquickjs::Value::new_int(ctx.clone(), i32::try_from(n).unwrap_or(i32::MAX)),
        None => rquickjs::Value::new_null(ctx.clone()),
    };
    obj.set(atoms.path.clone(), slice.path.as_str())?;
    obj.set(atoms.content.clone(), content)?;
    obj.set(
        atoms.first_line.clone(),
        i32::try_from(slice.first_line).unwrap_or(i32::MAX),
    )?;
    obj.set(
        atoms.total_lines.clone(),
        i32::try_from(slice.total_lines).unwrap_or(i32::MAX),
    )?;
    obj.set(atoms.next_offset.clone(), next_val)?;
    obj.set(atoms.complete.clone(), slice.complete)?;
    obj.prop(atoms.lines.clone(), SharedGetter(lazy_lines.clone()))?;
    Ok(obj.into_value())
}

fn read_many_to_js<'js>(
    ctx: &Ctx<'js>,
    entries: &[(String, ReadManyItem)],
    atoms: &RestoredAtoms<'js>,
    lazy_lines: &Function<'js>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let map = Object::new(ctx.clone())?;
    for (key, item) in entries {
        let js_val = match item {
            ReadManyItem::Text(s) => rquickjs::String::from_str(ctx.clone(), s)?.into_value(),
            ReadManyItem::SlabSlice {
                text,
                start,
                end,
                suffix,
            } => {
                let slice = text.get(*start..*end).unwrap_or("");
                if let Some(suf) = suffix {
                    let mut combined = String::with_capacity(slice.len() + suf.len());
                    combined.push_str(slice);
                    combined.push_str(suf);
                    rquickjs::String::from_str(ctx.clone(), &combined)?.into_value()
                } else {
                    rquickjs::String::from_str(ctx.clone(), slice)?.into_value()
                }
            }
            ReadManyItem::Structured(s) => structured_read_to_js(ctx, s, atoms, lazy_lines)?,
        };
        map.set(key.as_str(), js_val)?;
    }
    Ok(map.into_value())
}

fn glob_to_js<'js>(
    ctx: &Ctx<'js>,
    listing: &crate::workspace_files::GlobListing,
    atoms: &RestoredAtoms<'js>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let obj = Object::new(ctx.clone())?;
    let files = Array::new(ctx.clone())?;
    for (idx, path) in listing.files.iter().enumerate() {
        files.set(idx, path.as_str())?;
    }
    obj.set(atoms.files.clone(), files)?;
    obj.set(atoms.truncated.clone(), listing.truncated)?;
    obj.set(atoms.timed_out.clone(), listing.timed_out)?;
    Ok(obj.into_value())
}

fn grep_index_to_js<'js>(
    ctx: &Ctx<'js>,
    payload: &GrepIndexPayload,
    atoms: &RestoredAtoms<'js>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let root = Object::new(ctx.clone())?;
    let arr = Array::new(ctx.clone())?;
    for (idx, hit) in payload.matches.iter().enumerate() {
        let item = Object::new(ctx.clone())?;
        item.set(atoms.query.clone(), hit.query.as_str())?;
        item.set(atoms.path.clone(), hit.path.as_str())?;
        item.set(
            atoms.line.clone(),
            i32::try_from(hit.line).unwrap_or(i32::MAX),
        )?;
        item.set(atoms.text.clone(), hit.text.as_str())?;
        if let Some(ctx_lines) = hit.context.as_ref() {
            let carr = Array::new(ctx.clone())?;
            for (cidx, (ln, txt)) in ctx_lines.iter().enumerate() {
                let cobj = Object::new(ctx.clone())?;
                cobj.set(atoms.line.clone(), i32::try_from(*ln).unwrap_or(i32::MAX))?;
                cobj.set(atoms.text.clone(), txt.as_str())?;
                carr.set(cidx, cobj)?;
            }
            item.set(atoms.context.clone(), carr)?;
        }
        arr.set(idx, item)?;
    }
    root.set(atoms.matches.clone(), arr)?;
    root.set(atoms.truncated.clone(), payload.truncated)?;
    Ok(root.into_value())
}

fn outline_many_to_js<'js>(
    ctx: &Ctx<'js>,
    entries: &[(String, Arc<[crate::tools::outline::OutlineSymbol]>, usize)],
    atoms: &RestoredAtoms<'js>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let map = Object::new(ctx.clone())?;
    for (rel, syms, max_symbols) in entries {
        let arr = Array::new(ctx.clone())?;
        for (idx, s) in syms.iter().take(*max_symbols).enumerate() {
            let item = Object::new(ctx.clone())?;
            item.set(atoms.kind.clone(), s.kind)?;
            item.set(atoms.name.clone(), s.name.as_str())?;
            item.set(
                atoms.start_line.clone(),
                i32::try_from(s.start_line).unwrap_or(i32::MAX),
            )?;
            item.set(
                atoms.end_line.clone(),
                i32::try_from(s.end_line).unwrap_or(i32::MAX),
            )?;
            item.set(atoms.signature.clone(), s.signature.as_str())?;
            arr.set(idx, item)?;
        }
        map.set(rel.as_str(), arr)?;
    }
    Ok(map.into_value())
}

fn search_structured_to_js<'js>(
    ctx: &Ctx<'js>,
    payload: &StructuredSearchPayload,
    atoms: &RestoredAtoms<'js>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let root = Object::new(ctx.clone())?;
    let hits = Array::new(ctx.clone())?;
    for (idx, h) in payload.hits.iter().enumerate() {
        let item = Object::new(ctx.clone())?;
        item.set(atoms.path.clone(), h.path.as_str())?;
        item.set(
            atoms.line.clone(),
            i32::try_from(h.line).unwrap_or(i32::MAX),
        )?;
        item.set(atoms.text.clone(), h.text.as_str())?;
        let carr = Array::new(ctx.clone())?;
        for (cidx, (ln, txt)) in h.context.iter().enumerate() {
            let cobj = Object::new(ctx.clone())?;
            cobj.set(atoms.line.clone(), i32::try_from(*ln).unwrap_or(i32::MAX))?;
            cobj.set(atoms.text.clone(), txt.as_str())?;
            carr.set(cidx, cobj)?;
        }
        item.set(atoms.context.clone(), carr)?;
        hits.set(idx, item)?;
    }
    root.set(atoms.hits.clone(), hits)?;
    root.set(
        atoms.total.clone(),
        i32::try_from(payload.total).unwrap_or(i32::MAX),
    )?;
    match &payload.next_cursor {
        Some(c) => root.set(atoms.next_cursor.clone(), c.as_str())?,
        None => root.set(
            atoms.next_cursor.clone(),
            rquickjs::Value::new_null(ctx.clone()),
        )?,
    }
    root.set(atoms.capped.clone(), payload.capped)?;
    Ok(root.into_value())
}

fn list_structured_to_js<'js>(
    ctx: &Ctx<'js>,
    payload: &StructuredListPayload,
    atoms: &RestoredAtoms<'js>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let root = Object::new(ctx.clone())?;
    let entries = Array::new(ctx.clone())?;
    for (idx, e) in payload.entries.iter().enumerate() {
        entries.set(idx, e.as_str())?;
    }
    root.set(atoms.entries.clone(), entries)?;
    root.set(
        atoms.total.clone(),
        i32::try_from(payload.total).unwrap_or(i32::MAX),
    )?;
    match &payload.next_cursor {
        Some(c) => root.set(atoms.next_cursor.clone(), c.as_str())?,
        None => root.set(
            atoms.next_cursor.clone(),
            rquickjs::Value::new_null(ctx.clone()),
        )?,
    }
    Ok(root.into_value())
}

fn git_to_js<'js>(
    ctx: &Ctx<'js>,
    payload: &GitPayload,
    atoms: &RestoredAtoms<'js>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let root = Object::new(ctx.clone())?;
    match payload {
        GitPayload::Status {
            branch,
            clean,
            entries,
        } => {
            root.set(atoms.branch.clone(), branch.as_str())?;
            root.set(atoms.clean.clone(), *clean)?;
            let arr = Array::new(ctx.clone())?;
            for (idx, e) in entries.iter().enumerate() {
                let item = Object::new(ctx.clone())?;
                item.set(atoms.status.clone(), e.status.as_str())?;
                item.set(atoms.path.clone(), e.path.as_str())?;
                arr.set(idx, item)?;
            }
            root.set(atoms.entries.clone(), arr)?;
        }
        GitPayload::Diff {
            diff,
            staged,
            truncated,
        } => {
            root.set(atoms.diff.clone(), diff.as_str())?;
            root.set(atoms.staged.clone(), *staged)?;
            root.set(atoms.truncated.clone(), *truncated)?;
        }
        GitPayload::Log { commits } => {
            let arr = Array::new(ctx.clone())?;
            for (idx, c) in commits.iter().enumerate() {
                let item = Object::new(ctx.clone())?;
                item.set(atoms.hash.clone(), c.hash.as_str())?;
                item.set(atoms.short_hash.clone(), c.short_hash.as_str())?;
                item.set(atoms.author.clone(), c.author.as_str())?;
                item.set(atoms.date.clone(), c.date.as_str())?;
                item.set(atoms.subject.clone(), c.subject.as_str())?;
                arr.set(idx, item)?;
            }
            root.set(atoms.commits.clone(), arr)?;
        }
        GitPayload::Branch { current, branches } => {
            root.set(atoms.current.clone(), current.as_str())?;
            let arr = Array::new(ctx.clone())?;
            for (idx, b) in branches.iter().enumerate() {
                arr.set(idx, b.as_str())?;
            }
            root.set(atoms.branches.clone(), arr)?;
        }
        GitPayload::Show {
            rev,
            output,
            truncated,
        } => {
            root.set(atoms.rev.clone(), rev.as_str())?;
            root.set(atoms.output.clone(), output.as_str())?;
            root.set(atoms.truncated.clone(), *truncated)?;
        }
    }
    Ok(root.into_value())
}

fn graph_edge_hits_to_js<'js>(
    ctx: &Ctx<'js>,
    hits: &[crate::project_index::GraphEdgeHit],
    atoms: &RestoredAtoms<'js>,
) -> rquickjs::Result<Array<'js>> {
    let arr = Array::new(ctx.clone())?;
    for (idx, h) in hits.iter().enumerate() {
        let item = Object::new(ctx.clone())?;
        item.set(atoms.rel_path.clone(), h.rel_path.as_str())?;
        item.set(atoms.symbol.clone(), h.symbol.as_str())?;
        item.set(atoms.kind.clone(), h.kind.as_str())?;
        item.set(
            atoms.start_line.clone(),
            i32::try_from(h.start_line).unwrap_or(i32::MAX),
        )?;
        item.set(
            atoms.end_line.clone(),
            i32::try_from(h.end_line).unwrap_or(i32::MAX),
        )?;
        item.set(atoms.exported.clone(), h.exported)?;
        item.set(atoms.is_test.clone(), h.is_test)?;
        arr.set(idx, item)?;
    }
    Ok(arr)
}

fn graph_to_js<'js>(
    ctx: &Ctx<'js>,
    payload: &GraphPayload,
    atoms: &RestoredAtoms<'js>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let root = Object::new(ctx.clone())?;
    match payload {
        GraphPayload::Definitions(hits) => {
            root.set(
                atoms.definitions.clone(),
                graph_edge_hits_to_js(ctx, hits, atoms)?,
            )?;
        }
        GraphPayload::Callers(hits) => {
            root.set(
                atoms.callers.clone(),
                graph_edge_hits_to_js(ctx, hits, atoms)?,
            )?;
        }
        GraphPayload::Callees(hits) => {
            root.set(
                atoms.callees.clone(),
                graph_edge_hits_to_js(ctx, hits, atoms)?,
            )?;
        }
        GraphPayload::Imports {
            path,
            imports,
            importers,
        } => {
            root.set(atoms.path.clone(), path.as_str())?;
            let a_imp = Array::new(ctx.clone())?;
            for (idx, s) in imports.iter().enumerate() {
                a_imp.set(idx, s.as_str())?;
            }
            let a_imprs = Array::new(ctx.clone())?;
            for (idx, s) in importers.iter().enumerate() {
                a_imprs.set(idx, s.as_str())?;
            }
            root.set(atoms.imports.clone(), a_imp)?;
            root.set(atoms.importers.clone(), a_imprs)?;
        }
        GraphPayload::Tests { path, tests } => {
            root.set(atoms.path.clone(), path.as_str())?;
            let arr = Array::new(ctx.clone())?;
            for (idx, s) in tests.iter().enumerate() {
                arr.set(idx, s.as_str())?;
            }
            root.set(atoms.tests.clone(), arr)?;
        }
        GraphPayload::Impact(report) => {
            root.set(atoms.target.clone(), report.target.as_str())?;
            root.set(
                atoms.definitions.clone(),
                graph_edge_hits_to_js(ctx, &report.definitions, atoms)?,
            )?;
            let a_imprs = Array::new(ctx.clone())?;
            for (idx, s) in report.importers.iter().enumerate() {
                a_imprs.set(idx, s.as_str())?;
            }
            root.set(atoms.importers.clone(), a_imprs)?;
            root.set(
                atoms.callers.clone(),
                graph_edge_hits_to_js(ctx, &report.callers, atoms)?,
            )?;
            let a_tests = Array::new(ctx.clone())?;
            for (idx, s) in report.tests_covering.iter().enumerate() {
                a_tests.set(idx, s.as_str())?;
            }
            root.set(atoms.tests_covering.clone(), a_tests)?;
        }
        GraphPayload::Symbols { path, symbols } => {
            root.set(atoms.path.clone(), path.as_str())?;
            let arr = Array::new(ctx.clone())?;
            for (idx, s) in symbols.iter().enumerate() {
                let item = Object::new(ctx.clone())?;
                item.set(atoms.kind.clone(), s.kind.as_str())?;
                item.set(atoms.name.clone(), s.name.as_str())?;
                item.set(atoms.qualified.clone(), s.qualified.as_str())?;
                item.set(
                    atoms.start_line.clone(),
                    i32::try_from(s.start_line).unwrap_or(i32::MAX),
                )?;
                item.set(
                    atoms.end_line.clone(),
                    i32::try_from(s.end_line).unwrap_or(i32::MAX),
                )?;
                item.set(atoms.exported.clone(), s.exported)?;
                item.set(atoms.is_test.clone(), s.is_test)?;
                arr.set(idx, item)?;
            }
            root.set(atoms.symbols.clone(), arr)?;
        }
    }
    Ok(root.into_value())
}

fn stat_to_js<'js>(
    ctx: &Ctx<'js>,
    entries: &[(String, crate::project_index::CachedFileStat)],
    atoms: &RestoredAtoms<'js>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let map = Object::new(ctx.clone())?;
    for (raw_path, st) in entries {
        let obj = Object::new(ctx.clone())?;
        obj.set(atoms.exists.clone(), st.exists)?;
        obj.set(atoms.is_file.clone(), st.is_file)?;
        obj.set(atoms.is_dir.clone(), st.is_dir)?;
        match st.bytes {
            Some(b) => obj.set(atoms.bytes.clone(), u64_to_js(ctx, b))?,
            None => obj.set(atoms.bytes.clone(), rquickjs::Value::new_null(ctx.clone()))?,
        }
        match st.lines {
            Some(l) => obj.set(atoms.lines.clone(), i32::try_from(l).unwrap_or(i32::MAX))?,
            None => obj.set(atoms.lines.clone(), rquickjs::Value::new_null(ctx.clone()))?,
        }
        match st.modified_ms {
            Some(ms) => obj.set(atoms.modified_ms.clone(), u64_to_js(ctx, ms))?,
            None => obj.set(
                atoms.modified_ms.clone(),
                rquickjs::Value::new_null(ctx.clone()),
            )?,
        }
        map.set(raw_path.as_str(), obj)?;
    }
    Ok(map.into_value())
}

fn make_js_error<'js>(ctx: &Ctx<'js>, msg: &str) -> rquickjs::Result<rquickjs::Value<'js>> {
    let err_ctor: Function = ctx.globals().get("Error")?;
    err_ctor.call((msg,))
}

fn settle_completion<'js>(
    ctx: &Ctx<'js>,
    bridge: &Bridge,
    atoms: &RestoredAtoms<'js>,
    lazy_lines: &Function<'js>,
    ticket: u32,
    result: Result<Payload, String>,
) -> rquickjs::Result<()> {
    bridge
        .in_flight
        .set(bridge.in_flight.get().saturating_sub(1));
    let Some((resolve_p, reject_p)) = bridge.pending_promises.borrow_mut().remove(&ticket) else {
        return Ok(());
    };
    let resolve = resolve_p.restore(ctx)?;
    let reject = reject_p.restore(ctx)?;
    match result {
        Ok(Payload::Text(text)) => {
            let js_str = rquickjs::String::from_str(ctx.clone(), &text)?.into_value();
            resolve.call::<_, ()>((js_str,))
        }
        Ok(Payload::TextSlice {
            text,
            start,
            end,
            suffix,
        }) => {
            let slice = text.get(start..end).unwrap_or("");
            let js_str = if let Some(suf) = suffix {
                let mut combined = String::with_capacity(slice.len() + suf.len());
                combined.push_str(slice);
                combined.push_str(&suf);
                rquickjs::String::from_str(ctx.clone(), &combined)?
            } else {
                rquickjs::String::from_str(ctx.clone(), slice)?
            };
            resolve.call::<_, ()>((js_str.into_value(),))
        }
        Ok(Payload::McpValue(value)) => {
            if value.get("isError").and_then(Value::as_bool) == Some(true) {
                let err_str = value.to_string();
                let err = make_js_error(ctx, &err_str)?;
                reject.call::<_, ()>((err,))
            } else {
                let target = value.get("structuredContent").unwrap_or(&*value);
                let js_val = json_value_to_js(ctx, target, 0)?;
                resolve.call::<_, ()>((js_val,))
            }
        }
        #[cfg(test)]
        Ok(Payload::Json(json)) => {
            let js_val = ctx.json_parse(json.as_bytes())?;
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::JsonRaw(raw)) => {
            let js_val = if raw.starts_with('{') || raw.starts_with('[') {
                ctx.json_parse(raw.as_bytes()).unwrap_or_else(|_| {
                    rquickjs::String::from_str(ctx.clone(), &raw)
                        .map(|s| s.into_value())
                        .unwrap_or_else(|_| rquickjs::Value::new_null(ctx.clone()))
                })
            } else {
                rquickjs::String::from_str(ctx.clone(), &raw)?.into_value()
            };
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::JsonValue(value)) => {
            let js_val = json_value_to_js(ctx, &value, 0)?;
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::ReadStructured(slice)) => {
            let js_val = structured_read_to_js(ctx, &slice, atoms, lazy_lines)?;
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::ReadMany(entries)) => {
            let js_val = read_many_to_js(ctx, &entries, atoms, lazy_lines)?;
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::Glob(listing)) => {
            let js_val = glob_to_js(ctx, &listing, atoms)?;
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::GrepIndex(grep)) => {
            let js_val = grep_index_to_js(ctx, &grep, atoms)?;
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::OutlineMany(entries)) => {
            let js_val = outline_many_to_js(ctx, &entries, atoms)?;
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::SearchStructured(payload)) => {
            let js_val = search_structured_to_js(ctx, &payload, atoms)?;
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::ListStructured(payload)) => {
            let js_val = list_structured_to_js(ctx, &payload, atoms)?;
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::Git(payload)) => {
            let js_val = git_to_js(ctx, &payload, atoms)?;
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::Graph(payload)) => {
            let js_val = graph_to_js(ctx, &payload, atoms)?;
            resolve.call::<_, ()>((js_val,))
        }
        Ok(Payload::Stat(entries)) => {
            let js_val = stat_to_js(ctx, &entries, atoms)?;
            resolve.call::<_, ()>((js_val,))
        }
        Err(error) => {
            let err = make_js_error(ctx, &error)?;
            reject.call::<_, ()>((err,))
        }
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || matches!(b, b'_' | b'$')
}

fn is_ident_cont(b: u8) -> bool {
    is_ident_start(b) || b.is_ascii_digit()
}

fn skip_ws_inline(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t') {
        i += 1;
    }
    i
}

fn skip_ws_and_comments(b: &[u8], mut i: usize) -> usize {
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
        } else if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
        } else {
            break;
        }
    }
    i
}

fn scan_string_or_comment(b: &[u8], i: usize) -> Option<usize> {
    if i >= b.len() {
        return None;
    }
    if matches!(b[i], b'\'' | b'"' | b'`') {
        let quote = b[i];
        let mut j = i + 1;
        while j < b.len() {
            if b[j] == b'\\' {
                j = (j + 2).min(b.len());
                continue;
            }
            if quote == b'`' && j + 1 < b.len() && b[j] == b'$' && b[j + 1] == b'{' {
                j = scan_balanced(b, j + 1, b'{', b'}');
                continue;
            }
            if b[j] == quote {
                return Some(j + 1);
            }
            j += 1;
        }
        return Some(b.len());
    }
    if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' {
        let mut j = i + 2;
        while j < b.len() && b[j] != b'\n' {
            j += 1;
        }
        return Some(j);
    }
    if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
        let mut j = i + 2;
        while j + 1 < b.len() && !(b[j] == b'*' && b[j + 1] == b'/') {
            j += 1;
        }
        return Some((j + 2).min(b.len()));
    }
    None
}

fn scan_balanced(b: &[u8], start: usize, open: u8, close: u8) -> usize {
    if start >= b.len() || b[start] != open {
        return start;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < b.len() {
        if let Some(next) = scan_string_or_comment(b, i) {
            i = next;
            continue;
        }
        if b[i] == open {
            depth += 1;
        } else if b[i] == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return i + 1;
            }
        }
        i += 1;
    }
    b.len()
}

fn read_ident(b: &[u8], start: usize) -> Option<(&str, usize)> {
    if start >= b.len() || !is_ident_start(b[start]) {
        return None;
    }
    let mut end = start + 1;
    while end < b.len() && is_ident_cont(b[end]) {
        end += 1;
    }
    std::str::from_utf8(&b[start..end]).ok().map(|s| (s, end))
}

fn skip_ts_type(b: &[u8], start: usize) -> usize {
    let mut i = skip_ws_and_comments(b, start);
    let mut saw_fn_params = false;
    while i < b.len() {
        if let Some(next) = scan_string_or_comment(b, i) {
            if matches!(b[i], b'\'' | b'"' | b'`') {
                saw_fn_params = false;
                i = next;
                continue;
            }
            break;
        }
        match b[i] {
            b'<' | b'(' | b'[' | b'{' => {
                let open = b[i];
                let close = match open {
                    b'<' => b'>',
                    b'(' => b')',
                    b'[' => b']',
                    _ => b'}',
                };
                saw_fn_params = open == b'(';
                i = scan_balanced(b, i, open, close);
            }
            b'|' | b'&' | b'.' | b'?' => {
                saw_fn_params = false;
                i = skip_ws_and_comments(b, i + 1);
            }
            b'=' if saw_fn_params && i + 1 < b.len() && b[i + 1] == b'>' => {
                saw_fn_params = false;
                i = skip_ws_and_comments(b, i + 2);
            }
            _ if is_ident_start(b[i]) => {
                saw_fn_params = false;
                let (word, end) = read_ident(b, i).unwrap_or(("", i + 1));
                let after = skip_ws_inline(b, end);
                if matches!(
                    word,
                    "readonly" | "keyof" | "typeof" | "infer" | "is" | "asserts"
                ) {
                    i = after;
                    continue;
                }
                if after < b.len() && b[after] == b'<' {
                    i = scan_balanced(b, after, b'<', b'>');
                } else {
                    i = end;
                }
            }
            _ if b[i].is_ascii_digit() => {
                saw_fn_params = false;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                    i += 1;
                }
            }
            b' ' | b'\t' => {
                let next = skip_ws_inline(b, i);
                if next < b.len() && matches!(b[next], b'|' | b'&' | b'[' | b'<' | b'.') {
                    i = next;
                } else if saw_fn_params
                    && next + 1 < b.len()
                    && b[next] == b'='
                    && b[next + 1] == b'>'
                {
                    i = next;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    i
}

fn at_statement_start(out: &str) -> bool {
    let trimmed = out.trim_end_matches([' ', '\t']);
    trimmed.is_empty()
        || trimmed.ends_with('\n')
        || trimmed.ends_with(';')
        || trimmed.ends_with('{')
        || trimmed.ends_with('}')
}

fn prev_word_start(trimmed: &str) -> usize {
    trimmed
        .rmatch_indices(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
        .next()
        .map_or(0, |(idx, matched)| idx + matched.len())
}

fn prev_word(out: &str) -> &str {
    let trimmed = out.trim_end();
    &trimmed[prev_word_start(trimmed)..]
}

fn prev_non_ws_byte(out: &str) -> Option<u8> {
    out.bytes().rev().find(|b| !b.is_ascii_whitespace())
}

fn strip_param_list(inner: &str) -> String {
    let b = inner.as_bytes();
    let mut out = String::with_capacity(inner.len());
    let mut i = 0usize;
    let mut param_start = true;
    while i < b.len() {
        if let Some(next) = scan_string_or_comment(b, i) {
            out.push_str(&inner[i..next]);
            i = next;
            param_start = false;
            continue;
        }
        if b[i] == b',' {
            out.push(',');
            i += 1;
            param_start = true;
            continue;
        }
        if param_start {
            let ws_end = skip_ws_and_comments(b, i);
            if ws_end > i {
                out.push_str(&inner[i..ws_end]);
                i = ws_end;
                continue;
            }
            if let Some((word, end)) = read_ident(b, i) {
                if matches!(word, "readonly" | "public" | "private" | "protected")
                    && end < b.len()
                    && b[end].is_ascii_whitespace()
                {
                    i = skip_ws_inline(b, end);
                    continue;
                }
            }
            param_start = false;
        }
        if b[i] == b'?' {
            let after = skip_ws_and_comments(b, i + 1);
            if after < b.len() && (b[after] == b':' || b[after] == b',' || b[after] == b'=') {
                i = after;
                continue;
            }
        }
        if b[i] == b':' {
            i = skip_ts_type(b, i + 1);
            continue;
        }
        if matches!(b[i], b'{' | b'[' | b'(') {
            let close = match b[i] {
                b'{' => b'}',
                b'[' => b']',
                _ => b')',
            };
            let end = scan_balanced(b, i, b[i], close);
            out.push_str(&inner[i..end]);
            i = end;
            continue;
        }
        let ch = inner[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Fast zero-allocation pre-check + single-pass TypeScript stripper run BEFORE
/// the first QuickJS parse so TS-annotated scripts never pay a double-eval penalty.
pub(super) fn maybe_strip_typescript(code: &str) -> Cow<'_, str> {
    if !has_likely_ts_syntax(code) {
        return Cow::Borrowed(code);
    }
    let stripped = strip_typescript_annotations(code);
    if stripped == code {
        Cow::Borrowed(code)
    } else {
        Cow::Owned(stripped)
    }
}

fn params_have_ts_annotation(b: &[u8], open_paren: usize, close_paren: usize) -> bool {
    if close_paren <= open_paren + 1 || close_paren > b.len() {
        return false;
    }
    let mut i = open_paren + 1;
    let end = close_paren - 1;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    while i < end {
        if let Some(next) = scan_string_or_comment(b, i) {
            i = next.min(end);
            continue;
        }
        match b[i] {
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b':' if brace_depth == 0 && bracket_depth == 0 && paren_depth == 0 => {
                return true;
            }
            b'?' if brace_depth == 0 && bracket_depth == 0 && paren_depth == 0 => {
                let after = skip_ws_and_comments(b, i + 1);
                if after < end && matches!(b[after], b':' | b',' | b'=') {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

pub(super) fn has_likely_ts_syntax(code: &str) -> bool {
    let b = code.as_bytes();
    let mut i = 0usize;
    let mut prev_non_ws: u8 = b';';
    while i < b.len() {
        if let Some(next) = scan_string_or_comment(b, i) {
            prev_non_ws = b'"';
            i = next;
            continue;
        }
        if b[i] == b'/' && regex_can_follow(prev_non_ws) {
            if let Some(next) = scan_regex_literal(b, i) {
                prev_non_ws = b'/';
                i = next;
                continue;
            }
        }
        if let Some((word, end)) = read_ident(b, i) {
            match word {
                "interface" | "type" => {
                    if matches!(prev_non_ws, b';' | b'{' | b'}' | b'\n')
                        && end < b.len()
                        && b[end].is_ascii_whitespace()
                    {
                        return true;
                    }
                }
                "as" | "satisfies" => {
                    if end < b.len()
                        && matches!(b[end], b' ' | b'\t')
                        && (is_ident_cont(prev_non_ws)
                            || matches!(prev_non_ws, b')' | b']' | b'}' | b'"'))
                    {
                        return true;
                    }
                }
                "const" | "let" | "var" => {
                    if end < b.len() && b[end].is_ascii_whitespace() {
                        let scan = skip_ws_and_comments(b, end);
                        let after = if let Some((_, after_name)) = read_ident(b, scan) {
                            Some(after_name)
                        } else if scan < b.len() && matches!(b[scan], b'{' | b'[') {
                            let close = if b[scan] == b'{' { b'}' } else { b']' };
                            Some(scan_balanced(b, scan, b[scan], close))
                        } else {
                            None
                        };
                        if let Some(after_binding) = after {
                            let mut c = skip_ws_inline(b, after_binding);
                            if c < b.len() && b[c] == b'!' {
                                c = skip_ws_inline(b, c + 1);
                            }
                            if c < b.len() && b[c] == b':' {
                                return true;
                            }
                        }
                    }
                }
                "function" => {
                    let after = skip_ws_and_comments(b, end);
                    let after = if let Some((_, after_name)) = read_ident(b, after) {
                        skip_ws_and_comments(b, after_name)
                    } else {
                        after
                    };
                    if after < b.len() && b[after] == b'<' {
                        return true;
                    }
                    if after < b.len() && b[after] == b'(' {
                        let close = scan_balanced(b, after, b'(', b')');
                        if params_have_ts_annotation(b, after, close) {
                            return true;
                        }
                    }
                }
                "catch" => {
                    let after = skip_ws_and_comments(b, end);
                    if after < b.len() && b[after] == b'(' {
                        let close = scan_balanced(b, after, b'(', b')');
                        if params_have_ts_annotation(b, after, close) {
                            return true;
                        }
                    }
                }
                _ => {}
            }
            prev_non_ws = b[end - 1];
            i = end;
            continue;
        }
        match b[i] {
            b'!' if b.get(i + 1) != Some(&b'=')
                && (is_ident_cont(prev_non_ws) || matches!(prev_non_ws, b')' | b']'))
                && matches!(
                    b.get(i + 1),
                    Some(b'.' | b'[' | b'(' | b',' | b';' | b')' | b']' | b'}')
                ) =>
            {
                return true;
            }
            b')' => {
                let after = skip_ws_and_comments(b, i + 1);
                if after < b.len() && b[after] == b':' {
                    // Confirm return-type syntax `): Type =>` or `): Type {`
                    // so ternaries like `cond ? (a) : b` do not false-positive.
                    let end_t = skip_ts_type(b, after + 1);
                    let after_t = skip_ws_and_comments(b, end_t);
                    if (after_t + 1 < b.len() && b[after_t] == b'=' && b[after_t + 1] == b'>')
                        || (after_t < b.len() && b[after_t] == b'{')
                    {
                        return true;
                    }
                }
                if after + 1 < b.len() && b[after] == b'=' && b[after + 1] == b'>' {
                    // Arrow function: find matching `(` and check top-level params
                    // (ignoring `:` inside destructuring `{ a: x }`).
                    let mut back = i;
                    let mut paren_depth = 1usize;
                    let mut brace_depth = 0usize;
                    let mut bracket_depth = 0usize;
                    while back > 0 {
                        back -= 1;
                        match b[back] {
                            b')' => paren_depth += 1,
                            b'(' => {
                                paren_depth -= 1;
                                if paren_depth == 0 {
                                    if params_have_ts_annotation(b, back, i + 1) {
                                        return true;
                                    }
                                    break;
                                }
                            }
                            b'}' => brace_depth += 1,
                            b'{' => brace_depth = brace_depth.saturating_sub(1),
                            b']' => bracket_depth += 1,
                            b'[' => bracket_depth = bracket_depth.saturating_sub(1),
                            _ => {
                                let _ = (brace_depth, bracket_depth);
                            }
                        }
                    }
                }
                prev_non_ws = b')';
            }
            b'<' if matches!(prev_non_ws, b'=' | b'(' | b',' | b':' | b';' | b'{') => {
                let close = scan_balanced(b, i, b'<', b'>');
                let after = skip_ws_and_comments(b, close);
                if close < b.len() && after < b.len() && b[after] == b'(' {
                    return true;
                }
                prev_non_ws = b'<';
            }
            b'\n' => {
                if matches!(prev_non_ws, b';' | b'{' | b'}' | b'\n') {
                    prev_non_ws = b'\n';
                }
            }
            c if c.is_ascii_whitespace() => {}
            c => prev_non_ws = c,
        }
        i += 1;
    }
    false
}

fn regex_can_follow(prev: u8) -> bool {
    matches!(
        prev,
        b'(' | b','
            | b'='
            | b':'
            | b'['
            | b'!'
            | b'&'
            | b'|'
            | b'?'
            | b'{'
            | b'}'
            | b';'
            | b'\n'
            | b'+'
            | b'-'
            | b'*'
    )
}

fn scan_regex_literal(b: &[u8], start: usize) -> Option<usize> {
    if start + 1 >= b.len() || b[start] != b'/' || matches!(b[start + 1], b'/' | b'*') {
        return None;
    }
    let mut j = start + 1;
    let mut in_class = false;
    while j < b.len() {
        match b[j] {
            b'\n' | b'\r' => return None,
            b'\\' => j = (j + 2).min(b.len()),
            b'[' => {
                in_class = true;
                j += 1;
            }
            b']' => {
                in_class = false;
                j += 1;
            }
            b'/' if !in_class => {
                j += 1;
                while j < b.len() && b[j].is_ascii_alphabetic() {
                    j += 1;
                }
                return Some(j);
            }
            _ => j += 1,
        }
    }
    None
}

pub(super) fn strip_typescript_annotations(code: &str) -> String {
    let b = code.as_bytes();
    let mut out = String::with_capacity(code.len());
    let mut i = 0usize;
    while i < b.len() {
        if let Some(next) = scan_string_or_comment(b, i) {
            out.push_str(&code[i..next]);
            i = next;
            continue;
        }
        if b[i] == b'/' && prev_non_ws_byte(&out).is_none_or(regex_can_follow) {
            if let Some(next) = scan_regex_literal(b, i) {
                out.push_str(&code[i..next]);
                i = next;
                continue;
            }
        }
        if at_statement_start(&out) {
            let mut scan = i;
            if let Some(("export", after_exp)) = read_ident(b, scan) {
                if after_exp < b.len() && b[after_exp].is_ascii_whitespace() {
                    scan = skip_ws_inline(b, after_exp);
                }
            }
            if let Some((kw, after_kw)) = read_ident(b, scan) {
                if kw == "interface" && after_kw < b.len() && b[after_kw].is_ascii_whitespace() {
                    let mut j = skip_ws_and_comments(b, after_kw);
                    while j < b.len() && b[j] != b'{' {
                        j += 1;
                    }
                    if j < b.len() && b[j] == b'{' {
                        j = scan_balanced(b, j, b'{', b'}');
                        let tail = skip_ws_inline(b, j);
                        i = if tail < b.len() && b[tail] == b';' {
                            tail + 1
                        } else {
                            j
                        };
                        continue;
                    }
                } else if kw == "type" && after_kw < b.len() && b[after_kw].is_ascii_whitespace() {
                    let mut j = skip_ws_and_comments(b, after_kw);
                    if let Some((_, after_name)) = read_ident(b, j) {
                        j = skip_ws_and_comments(b, after_name);
                        if j < b.len() && b[j] == b'<' {
                            j = scan_balanced(b, j, b'<', b'>');
                            j = skip_ws_and_comments(b, j);
                        }
                        if j < b.len() && b[j] == b'=' && !(j + 1 < b.len() && b[j + 1] == b'=') {
                            j += 1;
                            let mut depth = 0usize;
                            while j < b.len() {
                                if let Some(next) = scan_string_or_comment(b, j) {
                                    j = next;
                                    continue;
                                }
                                match b[j] {
                                    b'(' | b'[' | b'{' | b'<' => depth += 1,
                                    b')' | b']' | b'}' | b'>' => depth = depth.saturating_sub(1),
                                    b';' if depth == 0 => {
                                        j += 1;
                                        break;
                                    }
                                    b'\n' if depth == 0 => {
                                        let next_tok = skip_ws_and_comments(b, j + 1);
                                        if next_tok < b.len() && matches!(b[next_tok], b'|' | b'&')
                                        {
                                            j = next_tok;
                                            continue;
                                        }
                                        break;
                                    }
                                    _ => {}
                                }
                                j += 1;
                            }
                            i = j;
                            continue;
                        }
                    }
                }
            }
        }
        if b[i] == b'<' {
            let without_name = out.trim_end();
            let name_start = prev_word_start(without_name);
            let is_fn_generic = prev_word(&out) == "function"
                || (name_start < without_name.len()
                    && prev_word(&without_name[..name_start]) == "function")
                || prev_non_ws_byte(&out)
                    .is_some_and(|pb| matches!(pb, b'=' | b'(' | b',' | b':' | b';' | b'{'));
            if is_fn_generic {
                let close = scan_balanced(b, i, b'<', b'>');
                let after = skip_ws_and_comments(b, close);
                if after < b.len() && b[after] == b'(' {
                    // For non-`function` generic `<T>(...)`, confirm it is an arrow function.
                    let is_decl_fn = prev_word(&out) == "function"
                        || (name_start < without_name.len()
                            && prev_word(&without_name[..name_start]) == "function");
                    let is_generic_arrow = if is_decl_fn {
                        true
                    } else {
                        let pclose = scan_balanced(b, after, b'(', b')');
                        let after_p = skip_ws_and_comments(b, pclose);
                        let after_ret = if after_p < b.len() && b[after_p] == b':' {
                            skip_ws_and_comments(b, skip_ts_type(b, after_p + 1))
                        } else {
                            after_p
                        };
                        after_ret + 1 < b.len() && b[after_ret] == b'=' && b[after_ret + 1] == b'>'
                    };
                    if is_generic_arrow {
                        i = close;
                        continue;
                    }
                }
            }
        }
        if b[i] == b'!'
            && b.get(i + 1) != Some(&b'=')
            && prev_non_ws_byte(&out)
                .is_some_and(|pb| is_ident_cont(pb) || matches!(pb, b')' | b']'))
            && matches!(
                b.get(i + 1),
                Some(
                    b'.' | b'['
                        | b'('
                        | b','
                        | b';'
                        | b')'
                        | b']'
                        | b'}'
                        | b' '
                        | b'\t'
                        | b'\r'
                        | b'\n'
                ) | None
            )
        {
            i += 1;
            continue;
        }
        if b[i] == b'(' {
            let close = scan_balanced(b, i, b'(', b')');
            let after_close = skip_ws_and_comments(b, close);
            let fn_context = prev_word(&out) == "function"
                || (after_close + 1 < b.len()
                    && b[after_close] == b'='
                    && b[after_close + 1] == b'>')
                || (after_close < b.len() && b[after_close] == b':');
            let return_type_end = if fn_context && after_close < b.len() && b[after_close] == b':' {
                let end_t = skip_ts_type(b, after_close + 1);
                let after_t = skip_ws_and_comments(b, end_t);
                let valid_ret =
                    (after_t + 1 < b.len() && b[after_t] == b'=' && b[after_t + 1] == b'>')
                    || (after_t < b.len() && b[after_t] == b'{');
                valid_ret.then_some(end_t)
            } else {
                None
            };
            let is_arrow =
                after_close + 1 < b.len() && b[after_close] == b'=' && b[after_close + 1] == b'>';
            let is_fn_before = matches!(prev_word(&out), "function" | "async" | "catch") || {
                    let without_name = out.trim_end();
                    let name_start = prev_word_start(without_name);
                    prev_word(&without_name[..name_start]) == "function"
                };
            if is_fn_before || is_arrow || return_type_end.is_some() {
                let closed = close > i + 1 && b.get(close - 1) == Some(&b')');
                out.push('(');
                if closed {
                    out.push_str(&strip_param_list(&code[i + 1..close - 1]));
                    out.push(')');
                } else if close > i + 1 {
                    out.push_str(&strip_param_list(&code[i + 1..close]));
                }
                if let Some(ret_end) = return_type_end {
                    i = ret_end;
                } else {
                    i = close;
                }
                continue;
            }
        }
        if let Some((word, end)) = read_ident(b, i) {
            if matches!(word, "const" | "let" | "var")
                && end < b.len()
                && b[end].is_ascii_whitespace()
            {
                let scan = skip_ws_and_comments(b, end);
                let after_binding = if let Some((_, after_name)) = read_ident(b, scan) {
                    Some(after_name)
                } else if scan < b.len() && matches!(b[scan], b'{' | b'[') {
                    let close = if b[scan] == b'{' { b'}' } else { b']' };
                    Some(scan_balanced(b, scan, b[scan], close))
                } else {
                    None
                };
                if let Some(after_binding) = after_binding {
                    let mut colon_pos = skip_ws_inline(b, after_binding);
                    if colon_pos < b.len() && b[colon_pos] == b'!' {
                        colon_pos = skip_ws_inline(b, colon_pos + 1);
                    }
                    if colon_pos < b.len() && b[colon_pos] == b':' {
                        out.push_str(&code[i..after_binding]);
                        i = skip_ts_type(b, colon_pos + 1);
                        continue;
                    }
                }
            } else if matches!(word, "as" | "satisfies")
                && end < b.len()
                && matches!(b[end], b' ' | b'\t')
                && prev_non_ws_byte(&out).is_some_and(|pb| {
                    is_ident_cont(pb) || matches!(pb, b')' | b']' | b'}' | b'\'' | b'"' | b'`')
                })
                && !out.trim_end().ends_with('.')
            {
                let after = skip_ws_inline(b, end);
                if after < b.len()
                    && (is_ident_start(b[after]) || matches!(b[after], b'{' | b'(' | b'['))
                {
                    let trimmed_len = out.trim_end_matches([' ', '\t']).len();
                    out.truncate(trimmed_len);
                    out.push(' ');
                    i = skip_ts_type(b, after);
                    continue;
                }
            }
            out.push_str(word);
            i = end;
            continue;
        }
    let ch = code[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_readonly_slim_method(prop: &str) -> bool {
    matches!(
        prop,
        "read"
            | "readMany"
            | "list"
            | "search"
            | "glob"
            | "git"
            | "outlineMany"
            | "grepIndex"
            | "graph"
            | "readArtifact"
            | "stat"
    )
}

fn parse_js_quoted_string(b: &[u8], start: usize) -> Option<(String, usize)> {
    if start >= b.len() || !matches!(b[start], b'\'' | b'"') {
        return None;
    }
    let quote = b[start];
    let mut i = start + 1;
    let mut out = String::new();
    while i < b.len() {
        if b[i] == b'\\' {
            if i + 1 >= b.len() {
                return None;
            }
            let esc = match b[i + 1] {
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'\\' => '\\',
                b'\'' => '\'',
                b'"' => '"',
                other => other as char,
            };
            out.push(esc);
            i += 2;
            continue;
        }
        if b[i] == quote {
            return Some((out, i + 1));
        }
        let ch = std::str::from_utf8(&b[i..]).ok()?.chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    None
}

fn validate_slim_destructuring(inner: &[u8]) -> bool {
    let mut i = 0usize;
    let mut saw_any = false;
    while i < inner.len() {
        i = skip_ws_and_comments(inner, i);
        if i >= inner.len() {
            break;
        }
        if inner[i] == b',' {
            i += 1;
            continue;
        }
        // Reject rest `...rest`, computed `[key]`, or nested patterns.
        let Some((prop, after_prop)) = read_ident(inner, i) else {
            return false;
        };
        if !is_readonly_slim_method(prop) {
            return false;
        }
        saw_any = true;
        i = skip_ws_and_comments(inner, after_prop);
        if i < inner.len() && inner[i] == b':' {
            i = skip_ws_and_comments(inner, i + 1);
            let Some((_, after_alias)) = read_ident(inner, i) else {
                return false;
            };
            i = skip_ws_and_comments(inner, after_alias);
        }
        if i < inner.len() && inner[i] != b',' {
            return false;
        }
    }
    saw_any
}

fn check_allowlisted_readonly_shell_call(
    b: &[u8],
    open_paren: usize,
    saw_readonly_call: &mut bool,
    depth: usize,
) -> Option<usize> {
    if open_paren >= b.len() || b[open_paren] != b'(' {
        return None;
    }
    let close_paren = scan_balanced(b, open_paren, b'(', b')');
    if close_paren <= open_paren + 1 || close_paren > b.len() || b[close_paren - 1] != b')' {
        return None;
    }
    let inner = &b[open_paren + 1..close_paren - 1];
    let i = skip_ws_and_comments(inner, 0);
    if i >= inner.len() {
        return None;
    }
    // Shorthand: `slim.shell('git status', { readonly: true })`
    if let Some((cmd, after_str)) = parse_js_quoted_string(inner, i) {
        let rest = skip_ws_and_comments(inner, after_str);
        if rest < inner.len() {
            if inner[rest] != b',' {
                return None;
            }
            let opt_start = skip_ws_and_comments(inner, rest + 1);
            if opt_start < inner.len() {
                if !is_strictly_readonly_slice(&inner[opt_start..], saw_readonly_call, depth + 1) {
                    return None;
                }
                let opt_str = std::str::from_utf8(&inner[opt_start..]).ok()?;
                if opt_str.contains("background")
                    || opt_str.contains("yield_ms")
                    || opt_str.contains("stdin")
                {
                    return None;
                }
            }
        }
        let val = serde_json::json!({ "command": cmd });
        return super::super::speculative::is_allowlisted_readonly_shell_value(&val)
            .then_some(close_paren);
    }
    // Object form: `slim.shell({ command: 'git status', args: [...], readonly: true })`
    if inner[i] != b'{' {
        return None;
    }
    let close_brace = scan_balanced(inner, i, b'{', b'}');
    if close_brace <= i + 1 || close_brace > inner.len() || inner[close_brace - 1] != b'}' {
        return None;
    }
    let after_obj = skip_ws_and_comments(inner, close_brace);
    if after_obj < inner.len() && inner[after_obj] != b',' {
        return None;
    }
    let body = &inner[i + 1..close_brace - 1];
    let mut pos = 0usize;
    let mut map = serde_json::Map::new();
    while pos < body.len() {
        pos = skip_ws_and_comments(body, pos);
        if pos >= body.len() {
            break;
        }
        if body[pos] == b',' {
            pos += 1;
            continue;
        }
        let (key, after_key) = if let Some((k, e)) = read_ident(body, pos) {
            (k.to_owned(), e)
        } else if let Some((k, e)) = parse_js_quoted_string(body, pos) {
            (k, e)
        } else {
            return None;
        };
        pos = skip_ws_and_comments(body, after_key);
        if pos >= body.len() || body[pos] != b':' {
            return None;
        }
        pos = skip_ws_and_comments(body, pos + 1);
        match key.as_str() {
            "command" => {
                let (s, e) = parse_js_quoted_string(body, pos)?;
                map.insert("command".into(), Value::String(s));
                pos = e;
            }
            "args" => {
                if pos < body.len() && body[pos] == b'[' {
                    let close_arr = scan_balanced(body, pos, b'[', b']');
                    if close_arr <= pos + 1 || body[close_arr - 1] != b']' {
                        return None;
                    }
                    let arr_inner = &body[pos + 1..close_arr - 1];
                    let mut ap = 0usize;
                    let mut items = Vec::new();
                    while ap < arr_inner.len() {
                        ap = skip_ws_and_comments(arr_inner, ap);
                        if ap >= arr_inner.len() {
                            break;
                        }
                        if arr_inner[ap] == b',' {
                            ap += 1;
                            continue;
                        }
                        let (s, ae) = parse_js_quoted_string(arr_inner, ap)?;
                        items.push(Value::String(s));
                        ap = skip_ws_and_comments(arr_inner, ae);
                        if ap < arr_inner.len() && arr_inner[ap] != b',' {
                            return None;
                        }
                    }
                    map.insert("args".into(), Value::Array(items));
                    pos = close_arr;
                } else if let Some(("null", e)) = read_ident(body, pos) {
                    map.insert("args".into(), Value::Null);
                    pos = e;
                } else {
                    return None;
                }
            }
            "readonly" | "allow_non_zero" | "no_cache" => {
                let (kw, e) = read_ident(body, pos)?;
                match kw {
                    "true" => {
                        map.insert(key, Value::Bool(true));
                    }
                    "false" => {
                        map.insert(key, Value::Bool(false));
                    }
                    _ => return None,
                }
                pos = e;
            }
            "timeout_ms" => {
                let start_num = pos;
                while pos < body.len() && body[pos].is_ascii_digit() {
                    pos += 1;
                }
                if pos == start_num {
                    return None;
                }
            }
            _ => return None,
        }
    }
    super::super::speculative::is_allowlisted_readonly_shell_value(&Value::Object(map))
        .then_some(close_paren)
}

/// Fail-closed lexical check confirming a CodeMode program can only perform
/// read-only workspace inspection with zero mutations, MCP calls, store writes,
/// subagents, `finish()`, or dynamic property dispatch (`slim[...]`).
pub(crate) fn is_strictly_readonly_program(code: &str) -> bool {
    let trimmed = code.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_CODE_BYTES {
        return false;
    }
    let mut saw_readonly_call = false;
    is_strictly_readonly_slice(code.as_bytes(), &mut saw_readonly_call, 0) && saw_readonly_call
}

fn is_strictly_readonly_slice(b: &[u8], saw_readonly_call: &mut bool, depth: usize) -> bool {
    if depth > 8 {
        return false;
    }
    let mut i = 0usize;
    let mut prev_non_ws: u8 = b';';
    let mut prev_kw_allows_regex = true;
    while i < b.len() {
        if b[i] == b'`' {
            let mut j = i + 1;
            let mut closed = false;
            while j < b.len() {
                if b[j] == b'\\' {
                    j = (j + 2).min(b.len());
                    continue;
                }
                if j + 1 < b.len() && b[j] == b'$' && b[j + 1] == b'{' {
                    let expr_start = j + 2;
                    let expr_end = scan_balanced(b, j + 1, b'{', b'}');
                    if expr_end <= expr_start || expr_end > b.len() || b[expr_end - 1] != b'}' {
                        return false;
                    }
                    if !is_strictly_readonly_slice(
                        &b[expr_start..expr_end - 1],
                        saw_readonly_call,
                        depth + 1,
                    ) {
                        return false;
                    }
                    j = expr_end;
                    continue;
                }
                if b[j] == b'`' {
                    j += 1;
                    closed = true;
                    break;
                }
                j += 1;
            }
            if !closed {
                return false;
            }
            prev_non_ws = b'"';
            prev_kw_allows_regex = false;
            i = j;
            continue;
        }
        if let Some(next) = scan_string_or_comment(b, i) {
            if matches!(b[i], b'\'' | b'"') {
                prev_non_ws = b'"';
                prev_kw_allows_regex = false;
            }
            i = next;
            continue;
        }
        if b[i] == b'/' && (prev_kw_allows_regex || regex_can_follow(prev_non_ws)) {
            if let Some(next) = scan_regex_literal(b, i) {
                prev_non_ws = b'/';
                prev_kw_allows_regex = false;
                i = next;
                continue;
            }
        }
        if let Some((word, end)) = read_ident(b, i) {
            let after_dot = prev_non_ws == b'.';
            if !after_dot && matches!(word, "const" | "let" | "var") {
                let scan = skip_ws_and_comments(b, end);
                if scan < b.len() && b[scan] == b'{' {
                    let close_brace = scan_balanced(b, scan, b'{', b'}');
                    let after_brace = skip_ws_and_comments(b, close_brace);
                    if after_brace < b.len()
                        && b[after_brace] == b'='
                        && b.get(after_brace + 1) != Some(&b'=')
                    {
                        let rhs = skip_ws_and_comments(b, after_brace + 1);
                        if let Some(("slim", after_slim)) = read_ident(b, rhs) {
                            let tail = skip_ws_and_comments(b, after_slim);
                            if !matches!(b.get(tail), Some(b'.' | b'[')) {
                                if !validate_slim_destructuring(&b[scan + 1..close_brace - 1]) {
                                    return false;
                                }
                                *saw_readonly_call = true;
                                prev_non_ws = b'm';
                                prev_kw_allows_regex = false;
                                i = after_slim;
                                continue;
                            }
                        }
                    }
                }
            }
            if !after_dot {
                let next = skip_ws_and_comments(b, end);
                let next_is_call = b.get(next) == Some(&b'(')
                    || (b.get(next) == Some(&b'?')
                        && b.get(next + 1) == Some(&b'.')
                        && b.get(next + 2) == Some(&b'('));
                let next_is_member = b.get(next) == Some(&b'.')
                    || b.get(next) == Some(&b'[')
                    || (b.get(next) == Some(&b'?') && b.get(next + 1) == Some(&b'.'));
                match word {
                    "globalThis" => return false,
                    "eval" | "Function" if next_is_call || b.get(next) != Some(&b':') => {
                        return false;
                    }
                    "store" | "finish" if next_is_call => return false,
                    "tools" if next_is_member => {
                        if b.get(next) == Some(&b'[') {
                            return false;
                        }
                        let dot_after = if b.get(next) == Some(&b'?') {
                            next + 2
                        } else {
                            next + 1
                        };
                        let prop_start = skip_ws_and_comments(b, dot_after);
                        match read_ident(b, prop_start) {
                            Some(("call", _)) | None => return false,
                            Some(_) => {}
                        }
                    }
                    "slim" => {
                        if b.get(next) == Some(&b'[') {
                            return false;
                        }
                        let dot_pos = if b.get(next) == Some(&b'.') {
                            Some(next + 1)
                        } else if b.get(next) == Some(&b'?') && b.get(next + 1) == Some(&b'.') {
                            Some(next + 2)
                        } else {
                            None
                        };
                        let Some(after_dot_pos) = dot_pos else {
                            return false;
                        };
                        let prop_start = skip_ws_and_comments(b, after_dot_pos);
                        let Some((prop, prop_end)) = read_ident(b, prop_start) else {
                            return false;
                        };
                        if is_readonly_slim_method(prop) {
                            *saw_readonly_call = true;
                            prev_non_ws = b[prop_end - 1];
                            prev_kw_allows_regex = false;
                            i = prop_end;
                            continue;
                        } else if prop == "shell" {
                            let paren = skip_ws_and_comments(b, prop_end);
                            let Some(call_end) = check_allowlisted_readonly_shell_call(
                                b,
                                paren,
                                saw_readonly_call,
                                depth,
                            ) else {
                                return false;
                            };
                            *saw_readonly_call = true;
                            prev_non_ws = b')';
                            prev_kw_allows_regex = false;
                            i = call_end;
                            continue;
                        } else {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
            prev_kw_allows_regex = !after_dot
                && matches!(
                    word,
                    "return"
                        | "case"
                        | "throw"
                        | "typeof"
                        | "void"
                        | "delete"
                        | "in"
                        | "of"
                        | "await"
                        | "yield"
                        | "new"
                );
            prev_non_ws = b[end - 1];
            i = end;
            continue;
        }
        if !b[i].is_ascii_whitespace() {
            prev_non_ws = b[i];
            prev_kw_allows_regex = false;
        } else if b[i] == b'\n' && matches!(prev_non_ws, b';' | b'{' | b'}' | b'\n') {
            prev_non_ws = b'\n';
        }
        i += 1;
    }
    true
}

#[cfg(test)]
mod ts_strip_regression_tests {
    use super::*;

    #[test]
    fn strip_typescript_annotations_handles_unclosed_param_list_ending_with_multibyte_char() {
        assert_eq!(
            strip_typescript_annotations("function f(x: é"),
            "function f(xé"
        );
        assert_eq!(
            strip_typescript_annotations("function f(x: number // é"),
            "function f(x // é"
        );
    }
}
