//! Isolated per-session mruby Sandbox Worker VMs (`Rgr::Sandbox`) for `code_eval`.
//!
//! Each session's `code_eval` runs in its own dedicated OS thread and independent
//! [`rgr_mruby::Vm`] with a persistent `Binding`. This gives physical isolation
//! between untrusted/exploratory agent code and the main Agent VM:
//! - Syntax errors, monkey-patching core classes, or pure-Ruby infinite loops
//!   cannot crash or freeze the main Agent VM, Web UI, Cron timers, or Stop button.
//! - Clicking Stop flips an [`EvalCancelHandle`] checked every 1024 bytecode ops
//!   AND cancels the worker's `EventLoop` (killing in-flight HTTP / Exec tasks).
//! - Host side-effects (`ui.emit_card`, `ui.toast`, `publish`, `remember!`,
//!   `compact_memory!`, `self_reboot!`, and custom `eval_helper`s) proxy safely
//!   over a typed channel to the main Agent VM without blocking the event loop.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::thread;
use std::time::Duration;

use rgr_exec::ExecModule;
use rgr_http::HttpModule;
use rgr_mruby::{
    Context, EvalCancelHandle, HostModule, RuntimeError, Value, Vm, args, drop_boxed_data, sys,
};
use rgr_rt::{EventLoop, HostEvent, RtModule};
use rgr_std::{HostBridge, StdModule, register_doc, register_source};
use rgr_store::{StoreHandle, StoreModule};
use rgr_web::WebModule;
use serde_json::{Value as JsonValue, json};
use tokio::sync::mpsc as tokio_mpsc;

use crate::{agent_kernel, logger, oauth, secrets};

/// Embedded Ruby source for the host-side `Rgr::Sandbox` client API.
pub(crate) const SANDBOX_RB_SOURCE: &str = include_str!("../mrblib/sandbox.rb");

/// RBS signature documentation for `Rgr::Sandbox`.
pub(crate) const SANDBOX_RBS: &str = include_str!("../sig/sandbox.rbs");

const SHELL_ENV_RB_SOURCE: &str = include_str!("../mrblib/agent/shell_env.rb");
const WORKER_BOOTSTRAP_RB: &str = include_str!("../mrblib/sandbox_worker.rb");

type ProxyReplySender = std_mpsc::Sender<Result<JsonValue, String>>;
type PendingReplies = Arc<Mutex<HashMap<u64, ProxyReplySender>>>;

enum WorkerMsg {
    ProxyCall {
        call_id: u64,
        op: String,
        args_json: String,
        reply_tx: Option<ProxyReplySender>,
    },
    EvalDone {
        payload_json: String,
    },
}

enum WorkerCommand {
    Eval {
        code: String,
        timeout_ms: u64,
        helper_names: Vec<String>,
        cancel: EvalCancelHandle,
        out_tx: tokio_mpsc::UnboundedSender<WorkerMsg>,
    },
    Shutdown,
}

struct WorkerHandle {
    cmd_tx: std_mpsc::Sender<WorkerCommand>,
    event_loop: Arc<Mutex<Option<Arc<EventLoop>>>>,
    in_flight: Arc<AtomicBool>,
    tainted: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
}

impl WorkerHandle {
    /// Atomically claim this worker for a new eval if it is alive, untainted,
    /// and not currently executing or unwinding a previous eval.
    fn try_claim(&self) -> bool {
        self.alive.load(Ordering::Acquire)
            && !self.tainted.load(Ordering::Acquire)
            && self
                .in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    fn cancel_active_io(&self) {
        if let Ok(guard) = self.event_loop.lock()
            && let Some(el) = guard.as_ref()
        {
            el.cancel_all();
        }
    }

    fn shutdown(&self) {
        self.tainted.store(true, Ordering::Release);
        self.cancel_active_io();
        let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
    }
}

/// Active per-eval shared state mounted inside a Worker VM so native Ruby
/// callbacks (`proxy_notify`, `proxy_call`, `arm_worker_guard`) reach the
/// current request's channel and cancellation handle.
struct ActiveEvalState {
    next_call_id: Arc<AtomicU64>,
    cancel: Mutex<Option<EvalCancelHandle>>,
    out_tx: Mutex<Option<tokio_mpsc::UnboundedSender<WorkerMsg>>>,
}

static WORKER_STATE_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrSandboxWorkerState".as_ptr(),
    dfree: Some(drop_boxed_data::<Arc<ActiveEvalState>>),
};

fn worker_state(ctx: Context) -> Option<Arc<ActiveEvalState>> {
    let native = ctx
        .module_get(c"Rgr")?
        .module_get(c"Sandbox")?
        .module_get(c"WorkerNative")?;
    let inst = native.const_get(c"STATE")?;
    // SAFETY: `STATE` is always allocated with `Arc<ActiveEvalState>` and `WORKER_STATE_DATA_TYPE`.
    unsafe {
        ctx.data_mut::<Arc<ActiveEvalState>>(inst, &WORKER_STATE_DATA_TYPE)
            .map(|s| Arc::clone(s))
    }
}

unsafe extern "C" fn worker_proxy_notify(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let Some(op) = call_args.first().and_then(|v| v.to_string_lossy()) else {
        return Value::bool(false).into_raw();
    };
    let Some(args_json) = call_args.get(1).and_then(|v| v.to_string_lossy()) else {
        return Value::bool(false).into_raw();
    };

    let Some(state) = worker_state(ctx) else {
        return Value::bool(false).into_raw();
    };
    let sent = state
        .out_tx
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .is_some_and(|tx| {
            tx.send(WorkerMsg::ProxyCall {
                call_id: 0,
                op,
                args_json,
                reply_tx: None,
            })
            .is_ok()
        });
    Value::bool(sent).into_raw()
}

fn worker_proxy_call_impl(ctx: Context) -> Result<String, String> {
    let call_args = ctx.args();
    let op = call_args
        .first()
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "proxy_call expects op string".to_owned())?;
    let args_json = call_args
        .get(1)
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "proxy_call expects args_json string".to_owned())?;

    let state = worker_state(ctx).ok_or_else(|| "sandbox worker state missing".to_owned())?;
    let cancel = state.cancel.lock().ok().and_then(|g| g.clone());
    if cancel.as_ref().is_some_and(EvalCancelHandle::is_cancelled) {
        return Ok(json!({ "ok": false, "error": "cancelled" }).to_string());
    }

    let out_tx = state
        .out_tx
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| "no active eval channel".to_owned())?;

    let call_id = state.next_call_id.fetch_add(1, Ordering::Relaxed);
    let (reply_tx, reply_rx) = std_mpsc::channel();
    out_tx
        .send(WorkerMsg::ProxyCall {
            call_id,
            op,
            args_json,
            reply_tx: Some(reply_tx),
        })
        .map_err(|_| "host eval channel closed".to_owned())?;

    // Normally wakes immediately via `reply_tx` (or channel disconnect on cancel);
    // the 200ms timeout is only a defensive fallback if cancellation races before registration.
    loop {
        if cancel.as_ref().is_some_and(EvalCancelHandle::is_cancelled) {
            return Ok(json!({ "ok": false, "error": "cancelled" }).to_string());
        }
        match reply_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Ok(val)) => return Ok(json!({ "ok": true, "result": val }).to_string()),
            Ok(Err(err)) => return Ok(json!({ "ok": false, "error": err }).to_string()),
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                return Ok(json!({ "ok": false, "error": "cancelled" }).to_string());
            }
        }
    }
}

unsafe extern "C" fn worker_proxy_call(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let paused = ctx.pause_eval_guard();
    let res = worker_proxy_call_impl(ctx);
    if paused {
        ctx.resume_eval_guard();
    }
    match res {
        Ok(json_str) => ctx.str(&json_str).into_raw(),
        Err(msg) => ctx.raise_runtime_owned(msg),
    }
}

unsafe extern "C" fn worker_arm_guard(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let timeout_ms = call_args
        .first()
        .and_then(|v| v.as_i64())
        .and_then(|n| (n > 0).then(|| u64::try_from(n).ok()).flatten());
    let max_steps = call_args
        .get(1)
        .and_then(|v| v.as_i64())
        .and_then(|n| (n > 0).then(|| u64::try_from(n).ok()).flatten());
    if let Some(cancel) =
        worker_state(ctx).and_then(|s| s.cancel.lock().ok().and_then(|g| g.clone()))
    {
        ctx.arm_eval_guard_with_cancel(timeout_ms, max_steps, cancel);
    } else {
        ctx.arm_eval_guard(timeout_ms, max_steps);
    }
    Value::nil().into_raw()
}

fn boot_worker_vm(
    session_id: &str,
    cwd: &str,
    rgr_dir: &str,
    entry_file: &str,
    sandbox_bridge: HostBridge,
    store: StoreHandle,
    active_state: &Arc<ActiveEvalState>,
) -> Result<(Vm, Arc<EventLoop>), RuntimeError> {
    let vm = Vm::new()?;
    vm.mount(&StdModule::new(sandbox_bridge))?;
    vm.mount(&RtModule)?;
    vm.mount(&HttpModule)?;
    vm.mount(&ExecModule)?;
    vm.mount(&StoreModule::new(store))?;
    vm.mount(&WebModule)?;
    vm.mount(&secrets::SecretsModule)?;
    vm.mount(&logger::LoggerModule)?;
    vm.mount(&oauth::OAuthModule)?;

    let ctx = vm.ctx();
    let event_loop = rgr_rt::event_loop(ctx).ok_or_else(|| RuntimeError::Ruby {
        message: "sandbox RtModule event_loop missing".to_owned(),
        backtrace: Vec::new(),
    })?;

    crate::register_builtin_docs_and_sources(ctx)?;
    register_doc(ctx, "agent", agent_kernel::AGENT_RBS)?;
    register_doc(ctx, "sandbox", SANDBOX_RBS)?;
    register_source(ctx, "sandbox", SANDBOX_RB_SOURCE)?;
    agent_kernel::register_agent_sources(ctx)?;

    // Mount lightweight ShellEnv helper locally inside the sandbox VM.
    ctx.eval_named(
        SHELL_ENV_RB_SOURCE.as_bytes(),
        c"<rgr-sandbox>/shell_env.rb",
    )?;

    let rgr = ctx.define_module(c"Rgr");
    let sandbox = rgr.define_module(c"Sandbox");
    let native = sandbox.define_module(c"WorkerNative");
    let state_cls = native.define_data_class(c"State", None);
    let state_val = ctx.wrap_data(state_cls, Arc::clone(active_state), &WORKER_STATE_DATA_TYPE);
    native.define_const(c"STATE", state_val);
    native.define_module_function(c"proxy_notify", worker_proxy_notify, args::req(2));
    native.define_module_function(c"proxy_call", worker_proxy_call, args::req(2));
    native.define_module_function(c"arm_worker_guard", worker_arm_guard, args::arg(0, 2));

    ctx.eval_named(
        WORKER_BOOTSTRAP_RB.as_bytes(),
        c"<rgr-sandbox>/worker_bootstrap.rb",
    )?;

    ctx.set_global(c"$__rgr_init_sid", ctx.str(session_id));
    ctx.set_global(c"$__rgr_init_cwd", ctx.str(cwd));
    ctx.set_global(c"$__rgr_init_rgr_dir", ctx.str(rgr_dir));
    ctx.set_global(c"$__rgr_init_entry", ctx.str(entry_file));
    ctx.eval_named(
        b"$__rgr_worker_session = Rgr::Sandbox::WorkerSession.new(session_id: $__rgr_init_sid, cwd: $__rgr_init_cwd, rgr_dir: $__rgr_init_rgr_dir, entry_file: $__rgr_init_entry)",
        c"<rgr-sandbox>/init.rb",
    )?;
    ctx.set_global(c"$__rgr_init_sid", Value::nil());
    ctx.set_global(c"$__rgr_init_cwd", Value::nil());
    ctx.set_global(c"$__rgr_init_rgr_dir", Value::nil());
    ctx.set_global(c"$__rgr_init_entry", Value::nil());

    Ok((vm, event_loop))
}

fn redact_eval_payload(raw_json: &str, rgr_dir: &Path) -> String {
    let pairs = secrets::collect_redaction_pairs(rgr_dir);
    if pairs.is_empty() {
        return raw_json.to_owned();
    }
    if let Ok(mut val) = serde_json::from_str::<JsonValue>(raw_json)
        && let Some(output) = val.get("output").and_then(JsonValue::as_str)
    {
        let redacted = secrets::redact_secrets(output, &pairs);
        if redacted != output {
            val["output"] = JsonValue::String(redacted);
            if let Ok(encoded) = serde_json::to_string(&val) {
                return encoded;
            }
        }
        return raw_json.to_owned();
    }
    secrets::redact_secrets(raw_json, &pairs)
}

fn execute_worker_eval(
    vm: &Vm,
    code: &str,
    timeout_ms: u64,
    helper_names: &[String],
    tainted_bg: &AtomicBool,
) -> String {
    let ctx = vm.ctx();
    let _arena = ctx.arena_guard();
    let helpers_arr = ctx.new_array(helper_names.len());
    for h in helper_names {
        ctx.array_push(helpers_arr, ctx.str(h));
    }
    ctx.set_global(c"$__rgr_eval_code", ctx.str(code));
    ctx.set_global(
        c"$__rgr_eval_timeout_ms",
        ctx.int(i64::try_from(timeout_ms).unwrap_or(i64::MAX)),
    );
    ctx.set_global(c"$__rgr_eval_helpers", helpers_arr);
    let eval_res = ctx.eval_named(
        b"$__rgr_worker_session.eval_code($__rgr_eval_code, $__rgr_eval_timeout_ms, $__rgr_eval_helpers)",
        c"<rgr-sandbox>/eval.rb",
    );
    ctx.set_global(c"$__rgr_eval_code", Value::nil());
    ctx.set_global(c"$__rgr_eval_helpers", Value::nil());
    match eval_res {
        Ok(val) => val.to_string_lossy().unwrap_or_else(|| {
            json!({ "status": "completed", "ok": true, "output": "=> nil" }).to_string()
        }),
        Err(err) => {
            // Fatal VM corruption (e.g. user overwrote core Ruby classes);
            // mark worker tainted so next eval gets a pristine VM.
            tainted_bg.store(true, Ordering::Release);
            json!({
                "status": "error",
                "ok": false,
                "output": format!("Sandbox VM error (kernel will auto-restart): {}", err.format_with_backtrace())
            })
            .to_string()
        }
    }
}

struct WorkerThreadConfig {
    session_id: String,
    cwd: String,
    rgr_dir: String,
    entry_file: String,
    sandbox_bridge: HostBridge,
    store: StoreHandle,
    next_call_id: Arc<AtomicU64>,
}

fn run_worker_thread(
    cfg: WorkerThreadConfig,
    cmd_rx: &std_mpsc::Receiver<WorkerCommand>,
    event_loop_slot: &Arc<Mutex<Option<Arc<EventLoop>>>>,
    in_flight_bg: &AtomicBool,
    tainted_bg: &AtomicBool,
    alive_bg: &AtomicBool,
) {
    let active_state = Arc::new(ActiveEvalState {
        next_call_id: cfg.next_call_id,
        cancel: Mutex::new(None),
        out_tx: Mutex::new(None),
    });

    let (vm, event_loop) = match boot_worker_vm(
        &cfg.session_id,
        &cfg.cwd,
        &cfg.rgr_dir,
        &cfg.entry_file,
        cfg.sandbox_bridge,
        cfg.store,
        &active_state,
    ) {
        Ok(pair) => pair,
        Err(err) => {
            alive_bg.store(false, Ordering::Release);
            tainted_bg.store(true, Ordering::Release);
            in_flight_bg.store(false, Ordering::Release);
            let boot_err = json!({
                "status": "error",
                "ok": false,
                "output": format!("Sandbox worker boot failed: {}", err.format_with_backtrace())
            })
            .to_string();
            while let Ok(cmd) = cmd_rx.try_recv() {
                if let WorkerCommand::Eval { out_tx, .. } = cmd {
                    let _ = out_tx.send(WorkerMsg::EvalDone {
                        payload_json: boot_err.clone(),
                    });
                }
            }
            return;
        }
    };

    if let Ok(mut slot) = event_loop_slot.lock() {
        *slot = Some(Arc::clone(&event_loop));
    }
    if tainted_bg.load(Ordering::Acquire) {
        alive_bg.store(false, Ordering::Release);
        in_flight_bg.store(false, Ordering::Release);
        event_loop.cancel_all();
        return;
    }

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            WorkerCommand::Shutdown => break,
            WorkerCommand::Eval {
                code,
                timeout_ms,
                helper_names,
                cancel,
                out_tx,
            } => {
                let payload_json = if cancel.is_cancelled() {
                    json!({ "status": "cancelled", "ok": false, "output": "Cancelled by user" })
                        .to_string()
                } else {
                    if let Ok(mut g) = active_state.cancel.lock() {
                        *g = Some(cancel);
                    }
                    if let Ok(mut g) = active_state.out_tx.lock() {
                        *g = Some(out_tx.clone());
                    }
                    let raw_res =
                        execute_worker_eval(&vm, &code, timeout_ms, &helper_names, tainted_bg);
                    let res = redact_eval_payload(&raw_res, Path::new(&cfg.rgr_dir));
                    if let Ok(mut g) = active_state.out_tx.lock() {
                        *g = None;
                    }
                    if let Ok(mut g) = active_state.cancel.lock() {
                        *g = None;
                    }
                    event_loop.cancel_all();
                    res
                };

                in_flight_bg.store(false, Ordering::Release);
                let _ = out_tx.send(WorkerMsg::EvalDone { payload_json });
                if tainted_bg.load(Ordering::Acquire) {
                    break;
                }
            }
        }
    }

    alive_bg.store(false, Ordering::Release);
    in_flight_bg.store(false, Ordering::Release);
    event_loop.cancel_all();
    drop(vm);
}

fn spawn_worker(cfg: WorkerThreadConfig) -> Result<Arc<WorkerHandle>, String> {
    let (cmd_tx, cmd_rx) = std_mpsc::channel::<WorkerCommand>();
    let event_loop = Arc::new(Mutex::new(None));
    let in_flight = Arc::new(AtomicBool::new(false));
    let tainted = Arc::new(AtomicBool::new(false));
    let alive = Arc::new(AtomicBool::new(true));

    let event_loop_bg = Arc::clone(&event_loop);
    let in_flight_bg = Arc::clone(&in_flight);
    let tainted_bg = Arc::clone(&tainted);
    let alive_bg = Arc::clone(&alive);
    let thread_name = format!("rgr-eval-{}", cfg.session_id);

    thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            run_worker_thread(
                cfg,
                &cmd_rx,
                &event_loop_bg,
                &in_flight_bg,
                &tainted_bg,
                &alive_bg,
            );
        })
        .map_err(|e| format!("failed to spawn sandbox worker thread: {e}"))?;

    Ok(Arc::new(WorkerHandle {
        cmd_tx,
        event_loop,
        in_flight,
        tainted,
        alive,
    }))
}

struct SandboxPool {
    host_bridge: HostBridge,
    store: StoreHandle,
    workers: Mutex<HashMap<String, Arc<WorkerHandle>>>,
    pending_replies: PendingReplies,
    next_call_id: Arc<AtomicU64>,
}

impl SandboxPool {
    fn new(host_bridge: HostBridge, store: StoreHandle) -> Self {
        Self {
            host_bridge,
            store,
            workers: Mutex::new(HashMap::new()),
            pending_replies: Arc::new(Mutex::new(HashMap::new())),
            next_call_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Acquire a worker exclusively for an eval without blocking the caller on VM boot.
    fn acquire_for_eval(
        &self,
        session_id: &str,
        cwd: &str,
        rgr_dir: &str,
        entry_file: &str,
    ) -> Result<Arc<WorkerHandle>, String> {
        let mut workers = self
            .workers
            .lock()
            .map_err(|_| "sandbox worker pool lock poisoned".to_owned())?;
        if let Some(existing) = workers.get(session_id)
            && existing.try_claim()
        {
            return Ok(Arc::clone(existing));
        }

        let fresh = spawn_worker(WorkerThreadConfig {
            session_id: session_id.to_owned(),
            cwd: cwd.to_owned(),
            rgr_dir: rgr_dir.to_owned(),
            entry_file: entry_file.to_owned(),
            sandbox_bridge: self.host_bridge.snapshot_for_sandbox(),
            store: self.store.clone(),
            next_call_id: Arc::clone(&self.next_call_id),
        })?;
        fresh.in_flight.store(true, Ordering::Release);
        if let Some(old) = workers.insert(session_id.to_owned(), Arc::clone(&fresh)) {
            old.shutdown();
        }
        Ok(fresh)
    }

    fn restart(&self, session_id: &str) -> bool {
        let removed = self
            .workers
            .lock()
            .ok()
            .and_then(|mut w| w.remove(session_id));
        if let Some(worker) = removed {
            worker.shutdown();
            true
        } else {
            false
        }
    }

    fn close_all(&self) {
        if let Ok(mut workers) = self.workers.lock() {
            for (_, w) in workers.drain() {
                w.shutdown();
            }
        }
        if let Ok(mut replies) = self.pending_replies.lock() {
            for (_, tx) in replies.drain() {
                let _ = tx.send(Err("cancelled".to_owned()));
            }
        }
    }

    fn reply_proxy(&self, call_id: u64, ok: bool, result_json: &str) -> bool {
        let tx = self
            .pending_replies
            .lock()
            .ok()
            .and_then(|mut m| m.remove(&call_id));
        let Some(tx) = tx else {
            return false;
        };
        let msg = if ok {
            serde_json::from_str::<JsonValue>(result_json)
                .map_err(|e| format!("invalid proxy reply json: {e}"))
        } else {
            Err(result_json.to_owned())
        };
        tx.send(msg).is_ok()
    }
}

struct PoolHolder {
    pool: Arc<SandboxPool>,
}

impl Drop for PoolHolder {
    fn drop(&mut self) {
        self.pool.close_all();
    }
}

static POOL_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrSandboxPool".as_ptr(),
    dfree: Some(drop_boxed_data::<PoolHolder>),
};

fn sandbox_pool(ctx: Context) -> Option<Arc<SandboxPool>> {
    let native = ctx
        .module_get(c"Rgr")?
        .module_get(c"Sandbox")?
        .module_get(c"Native")?;
    let inst = native.const_get(c"POOL")?;
    // SAFETY: `POOL` is always allocated with `PoolHolder` and `POOL_DATA_TYPE`.
    unsafe {
        ctx.data_mut::<PoolHolder>(inst, &POOL_DATA_TYPE)
            .map(|h| Arc::clone(&h.pool))
    }
}

fn drain_pending_replies(pending_replies: &PendingReplies, active_call_ids: &mut Vec<u64>) {
    if active_call_ids.is_empty() {
        return;
    }
    if let Ok(mut map) = pending_replies.lock() {
        for cid in active_call_ids.drain(..) {
            if let Some(tx) = map.remove(&cid) {
                let _ = tx.send(Err("cancelled".to_owned()));
            }
        }
    }
}

async fn cancel_worker_eval(
    worker: &WorkerHandle,
    cancel: &EvalCancelHandle,
    pending_replies: &PendingReplies,
    active_call_ids: &mut Vec<u64>,
    out_rx: &mut tokio_mpsc::UnboundedReceiver<WorkerMsg>,
) {
    cancel.cancel();
    worker.cancel_active_io();
    drain_pending_replies(pending_replies, active_call_ids);

    // Give the worker up to 350ms to unwind cleanly; if it stays stuck
    // (e.g. blocked C syscall), shut it down so it can never be reused or leaked.
    let unwound = tokio::time::timeout(Duration::from_millis(350), async {
        while let Some(msg) = out_rx.recv().await {
            match msg {
                WorkerMsg::ProxyCall {
                    reply_tx: Some(tx), ..
                } => {
                    let _ = tx.send(Err("cancelled".to_owned()));
                }
                WorkerMsg::ProxyCall { reply_tx: None, .. } => {}
                WorkerMsg::EvalDone { .. } => return true,
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    if !unwound {
        worker.shutdown();
    }
}

fn forward_proxy_call(
    call_id: u64,
    op: &str,
    args_json: &str,
    reply_tx: Option<ProxyReplySender>,
    pending_replies: &PendingReplies,
    active_call_ids: &mut Vec<u64>,
    handle: &rgr_rt::TaskHandle,
) {
    let args_val = match serde_json::from_str::<JsonValue>(args_json) {
        Ok(val) => val,
        Err(err) => {
            if let Some(tx) = reply_tx {
                let _ = tx.send(Err(format!(
                    "invalid sandbox proxy args json ({op}): {err}"
                )));
            }
            return;
        }
    };

    let needs_reply = reply_tx.is_some();
    if let Some(tx) = reply_tx {
        if let Ok(mut map) = pending_replies.lock() {
            map.insert(call_id, tx);
        }
        active_call_ids.push(call_id);
    }

    let envelope = json!({
        "call_id": call_id,
        "op": op,
        "args": args_val,
        "needs_reply": needs_reply
    })
    .to_string();

    if !handle.emit(HostEvent::Custom {
        task_id: handle.task_id(),
        kind: "sandbox_proxy".to_owned(),
        payload: envelope,
    }) && needs_reply
    {
        if let Ok(mut map) = pending_replies.lock()
            && let Some(tx) = map.remove(&call_id)
        {
            let _ = tx.send(Err("cancelled".to_owned()));
        }
        active_call_ids.retain(|&id| id != call_id);
    }
}

async fn relay_eval_messages(
    worker: Arc<WorkerHandle>,
    eval_cancel: EvalCancelHandle,
    pending_replies: PendingReplies,
    mut out_rx: tokio_mpsc::UnboundedReceiver<WorkerMsg>,
    handle: rgr_rt::TaskHandle,
    mut cancel: rgr_rt::CancelSignal,
) {
    let mut active_call_ids: Vec<u64> = Vec::new();
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                cancel_worker_eval(&worker, &eval_cancel, &pending_replies, &mut active_call_ids, &mut out_rx).await;
                break;
            }
            msg = out_rx.recv() => {
                match msg {
                    Some(WorkerMsg::ProxyCall { call_id, op, args_json, reply_tx }) => {
                        forward_proxy_call(
                            call_id,
                            &op,
                            &args_json,
                            reply_tx,
                            &pending_replies,
                            &mut active_call_ids,
                            &handle,
                        );
                    }
                    Some(WorkerMsg::EvalDone { payload_json }) => {
                        drain_pending_replies(&pending_replies, &mut active_call_ids);
                        handle.finish_with(HostEvent::Custom {
                            task_id: handle.task_id(),
                            kind: "sandbox_done".to_owned(),
                            payload: payload_json,
                        });
                        break;
                    }
                    None => {
                        drain_pending_replies(&pending_replies, &mut active_call_ids);
                        worker.shutdown();
                        handle.finish_with(HostEvent::Custom {
                            task_id: handle.task_id(),
                            kind: "sandbox_done".to_owned(),
                            payload: json!({
                                "status": "error",
                                "ok": false,
                                "output": "Sandbox worker exited unexpectedly (a fresh kernel will start on next eval)"
                            })
                            .to_string(),
                        });
                        break;
                    }
                }
            }
        }
    }
}

fn start_eval_impl(ctx: Context) -> Result<Value, String> {
    let call_args = ctx.args();
    let session_id = call_args
        .first()
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "start_eval expects session_id".to_owned())?;
    let cwd = call_args
        .get(1)
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "start_eval expects cwd string".to_owned())?;
    let rgr_dir = call_args
        .get(2)
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "start_eval expects rgr_dir string".to_owned())?;
    let entry_file = call_args
        .get(3)
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "start_eval expects entry_file string".to_owned())?;
    let helpers_json = call_args
        .get(4)
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "start_eval expects helper_names json string".to_owned())?;
    let code = call_args
        .get(5)
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "start_eval expects code string".to_owned())?;
    let timeout_ms = call_args
        .get(6)
        .and_then(|v| v.as_i64())
        .and_then(|n| u64::try_from(n).ok())
        .filter(|&n| n > 0)
        .unwrap_or(30_000);

    let helper_names: Vec<String> = serde_json::from_str(&helpers_json)
        .map_err(|e| format!("invalid helper_names json: {e}"))?;

    let pool = sandbox_pool(ctx).ok_or_else(|| "SandboxModule is not mounted".to_owned())?;
    let main_loop = rgr_rt::event_loop(ctx)
        .ok_or_else(|| "RtModule must be mounted before SandboxModule".to_owned())?;
    let worker = pool.acquire_for_eval(&session_id, &cwd, &rgr_dir, &entry_file)?;

    let eval_cancel = EvalCancelHandle::new();
    let (out_tx, out_rx) = tokio_mpsc::unbounded_channel::<WorkerMsg>();

    if worker
        .cmd_tx
        .send(WorkerCommand::Eval {
            code,
            timeout_ms,
            helper_names,
            cancel: eval_cancel.clone(),
            out_tx,
        })
        .is_err()
    {
        worker.in_flight.store(false, Ordering::Release);
        worker.shutdown();
        return Err("sandbox worker channel closed".to_owned());
    }

    let pending_replies = Arc::clone(&pool.pending_replies);
    let task_id = main_loop.spawn_cancellable(move |handle, cancel| {
        relay_eval_messages(worker, eval_cancel, pending_replies, out_rx, handle, cancel)
    });

    Ok(ctx.int(i64::try_from(task_id).unwrap_or(i64::MAX)))
}

unsafe extern "C" fn native_start_eval(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match start_eval_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err(msg) => ctx.raise_runtime_owned(msg),
    }
}

unsafe extern "C" fn native_reply_proxy(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let Some(call_id) = call_args
        .first()
        .and_then(|v| v.as_i64())
        .and_then(|n| u64::try_from(n).ok())
    else {
        return Value::bool(false).into_raw();
    };
    let ok = call_args.get(1).is_some_and(|v| v.is_truthy());
    let payload = call_args
        .get(2)
        .and_then(|v| v.to_string_lossy())
        .unwrap_or_else(|| "null".to_owned());

    let sent = sandbox_pool(ctx).is_some_and(|pool| pool.reply_proxy(call_id, ok, &payload));
    Value::bool(sent).into_raw()
}

unsafe extern "C" fn native_restart(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let Some(sid) = call_args.first().and_then(|v| v.to_string_lossy()) else {
        return Value::bool(false).into_raw();
    };
    let restarted = sandbox_pool(ctx).is_some_and(|pool| pool.restart(&sid));
    Value::bool(restarted).into_raw()
}

unsafe extern "C" fn native_close_all(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    if let Some(pool) = sandbox_pool(ctx) {
        pool.close_all();
    }
    Value::nil().into_raw()
}

/// Rust host module mounting `Rgr::Sandbox` onto the main Agent VM.
#[derive(Debug, Clone)]
pub(crate) struct SandboxModule {
    host_bridge: HostBridge,
    store: StoreHandle,
}

impl SandboxModule {
    pub(crate) const fn new(host_bridge: HostBridge, store: StoreHandle) -> Self {
        Self { host_bridge, store }
    }
}

impl HostModule for SandboxModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        let sandbox = rgr.define_module(c"Sandbox");
        let native = sandbox.define_module(c"Native");
        let pool_cls = native.define_data_class(c"Pool", None);
        let pool_val = ctx.wrap_data(
            pool_cls,
            PoolHolder {
                pool: Arc::new(SandboxPool::new(
                    self.host_bridge.clone(),
                    self.store.clone(),
                )),
            },
            &POOL_DATA_TYPE,
        );
        native.define_const(c"POOL", pool_val);
        native.define_module_function(c"start_eval", native_start_eval, args::req(7));
        native.define_module_function(c"reply_proxy", native_reply_proxy, args::req(3));
        native.define_module_function(c"restart", native_restart, args::req(1));
        native.define_module_function(c"close_all", native_close_all, args::none());

        ctx.eval_named(SANDBOX_RB_SOURCE.as_bytes(), c"<rgr-sandbox>/sandbox.rb")?;
        register_doc(ctx, "sandbox", SANDBOX_RBS)?;
        register_source(ctx, "sandbox", SANDBOX_RB_SOURCE)?;
        Ok(())
    }
}
