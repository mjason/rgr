//! Async subprocess execution engine with Unix process-group isolation,
//! live stdout/stderr streaming, timeout, cancellation, and output caps.

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rgr_mruby::{Context, ModuleHandle, Value, args, drop_boxed_data, sys};
use rgr_rt::{HostEvent, TaskHandle, shared_tokio};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const DEFAULT_MAX_OUTPUT_BYTES: usize = 1_048_576; // 1 MiB
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Debug)]
enum StdinMsg {
    Data(Vec<u8>),
    Close,
}

pub(crate) struct NativeStdin {
    tx: Option<mpsc::UnboundedSender<StdinMsg>>,
}

pub(crate) static STDIN_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrExecNativeStdin".as_ptr(),
    dfree: Some(drop_boxed_data::<NativeStdin>),
};

pub(crate) fn define_stdin_class(native_mod: ModuleHandle) -> ModuleHandle {
    let cls = native_mod.define_data_class(c"Stdin", None);
    cls.define_method(c"write", stdin_write, args::req(1));
    cls.define_method(c"close", stdin_close, args::none());
    cls.define_method(c"closed?", stdin_is_closed, args::none());
    cls
}

#[derive(Debug)]
struct ExecSpec {
    cmd: String,
    args: Option<Vec<String>>,
    shell: bool,
    cwd: Option<String>,
    env: Vec<(String, String)>,
    stdin: Option<Vec<u8>>,
    timeout_ms: Option<u64>,
    max_output_bytes: usize,
    interactive_stdin: bool,
}

#[derive(Clone)]
struct OutputBudget {
    max_bytes: usize,
    total_bytes: Arc<AtomicUsize>,
    truncated: Arc<AtomicBool>,
}

impl OutputBudget {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            total_bytes: Arc::new(AtomicUsize::new(0)),
            truncated: Arc::new(AtomicBool::new(false)),
        }
    }

    fn take_allowance(&self, chunk_len: usize) -> usize {
        let prev = self.total_bytes.fetch_add(chunk_len, Ordering::Relaxed);
        if prev >= self.max_bytes {
            self.truncated.store(true, Ordering::Relaxed);
            return 0;
        }
        let keep = (self.max_bytes - prev).min(chunk_len);
        if keep < chunk_len {
            self.truncated.store(true, Ordering::Relaxed);
        }
        keep
    }

    fn is_truncated(&self) -> bool {
        self.truncated.load(Ordering::Relaxed)
    }
}

fn spawn_event_pipe_reader<R>(
    mut reader: R,
    stream: &'static str,
    handle: TaskHandle,
    budget: OutputBudget,
) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        while let Ok(n) = reader.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let keep = budget.take_allowance(n);
            if keep == 0 {
                continue;
            }
            if !handle.emit(HostEvent::ExecOutput {
                task_id: handle.task_id(),
                stream,
                data: buf[..keep].to_vec(),
            }) {
                break;
            }
        }
    })
}

fn spawn_collect_pipe_reader<R>(mut reader: R, budget: OutputBudget) -> JoinHandle<Vec<u8>>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut acc = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n) = reader.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let keep = budget.take_allowance(n);
            if keep > 0 {
                acc.extend_from_slice(&buf[..keep]);
            }
        }
        acc
    })
}

fn hash_get_str(ctx: Context, hash: Value, key: &str) -> Option<Value> {
    let v = ctx.hash_get(hash, ctx.str(key));
    if v.is_nil() { None } else { Some(v) }
}

fn parse_spec(ctx: Context, hash: Value, interactive_stdin: bool) -> Result<ExecSpec, String> {
    if !hash.is_hash() {
        return Err("exec spec must be a Hash".to_owned());
    }

    let cmd = hash_get_str(ctx, hash, "cmd")
        .and_then(Value::to_string_lossy)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "exec requires a non-empty `cmd` String".to_owned())?;

    let args = if let Some(args_val) = hash_get_str(ctx, hash, "args") {
        if !args_val.is_array() {
            return Err("`args` must be an Array of Strings".to_owned());
        }
        let len = ctx.array_len(args_val);
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            out.push(ctx.value_to_string(ctx.array_get(args_val, i)));
        }
        Some(out)
    } else {
        None
    };

    let shell = hash_get_str(ctx, hash, "shell").map_or(args.is_none(), Value::is_truthy);
    let cwd = hash_get_str(ctx, hash, "cwd").and_then(Value::to_string_lossy);

    let mut env = Vec::new();
    if let Some(env_val) = hash_get_str(ctx, hash, "env")
        && env_val.is_hash()
    {
        for (k, v) in ctx.hash_entries(env_val) {
            let ks = if let Some(s) = k.to_string_lossy() {
                s
            } else if let Some(sym) = ctx.symbol_name(k) {
                sym
            } else {
                ctx.value_to_string(k)
            };
            env.push((ks, ctx.value_to_string(v)));
        }
    }

    let stdin = hash_get_str(ctx, hash, "stdin").map(|v| {
        v.as_bytes()
            .unwrap_or_else(|| ctx.value_to_string(v).into_bytes())
    });

    let timeout_ms = hash_get_str(ctx, hash, "timeout_ms")
        .and_then(Value::as_i64)
        .and_then(|n| (n > 0).then(|| u64::try_from(n).ok()).flatten());

    let max_output_bytes = hash_get_str(ctx, hash, "max_output_bytes")
        .and_then(Value::as_i64)
        .and_then(|n| (n > 0).then(|| usize::try_from(n).ok()).flatten())
        .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES);

    Ok(ExecSpec {
        cmd,
        args,
        shell,
        cwd,
        env,
        stdin,
        timeout_ms,
        max_output_bytes,
        interactive_stdin,
    })
}

fn build_command(spec: &ExecSpec) -> Command {
    let mut command = if spec.shell {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(&spec.cmd);
        c
    } else {
        let mut c = Command::new(&spec.cmd);
        if let Some(ref arg_list) = spec.args {
            c.args(arg_list);
        }
        c
    };

    if let Some(ref dir) = spec.cwd {
        command.current_dir(dir);
    }
    for (k, v) in &spec.env {
        command.env(k, v);
    }

    if spec.stdin.is_some() || spec.interactive_stdin {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());

    #[cfg(unix)]
    command.process_group(0);

    command
}

fn kill_child_tree(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id()
        && let Ok(pgid) = libc::pid_t::try_from(pid)
    {
        // SAFETY: Sending SIGKILL to the child's own process group (`process_group(0)`).
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
}

fn raise_exec_error(ctx: Context, msg: String) -> ! {
    let err_cls = ctx
        .module_get(c"Rgr")
        .and_then(|rgr| rgr.module_get(c"Exec"))
        .and_then(|exec_mod| exec_mod.class_get(c"Error"))
        .unwrap_or_else(|| ctx.standard_error_class());
    ctx.raise_owned(err_cls, msg)
}

fn spawn_stdin_feeder(
    mut child_stdin: tokio::process::ChildStdin,
    initial_stdin: Option<Vec<u8>>,
    mut stdin_rx: Option<mpsc::UnboundedReceiver<StdinMsg>>,
) {
    tokio::spawn(async move {
        if let Some(bytes) = initial_stdin {
            let _ = child_stdin.write_all(&bytes).await;
            let _ = child_stdin.flush().await;
        }
        if let Some(ref mut rx) = stdin_rx {
            while let Some(msg) = rx.recv().await {
                match msg {
                    StdinMsg::Data(bytes) => {
                        if child_stdin.write_all(&bytes).await.is_err() {
                            break;
                        }
                        let _ = child_stdin.flush().await;
                    }
                    StdinMsg::Close => break,
                }
            }
        }
        let _ = child_stdin.shutdown().await;
    });
}

enum WaitOutcome {
    Exited(std::io::Result<std::process::ExitStatus>),
    TimedOut,
    Cancelled,
}

async fn run_async_child(
    spec: ExecSpec,
    stdin_rx: Option<mpsc::UnboundedReceiver<StdinMsg>>,
    handle: TaskHandle,
    mut cancel: rgr_rt::CancelSignal,
) {
    let tid = handle.task_id();
    let started = Instant::now();

    let mut child = match build_command(&spec).spawn() {
        Ok(c) => c,
        Err(err) => {
            handle.finish_with(HostEvent::ExecError {
                task_id: tid,
                message: format!("failed to spawn `{}`: {err}", spec.cmd),
            });
            return;
        }
    };

    if let Some(child_stdin) = child.stdin.take() {
        spawn_stdin_feeder(child_stdin, spec.stdin, stdin_rx);
    }

    let budget = OutputBudget::new(spec.max_output_bytes);
    let stdout_task = child
        .stdout
        .take()
        .map(|out| spawn_event_pipe_reader(out, "stdout", handle.clone(), budget.clone()));
    let stderr_task = child
        .stderr
        .take()
        .map(|err| spawn_event_pipe_reader(err, "stderr", handle.clone(), budget.clone()));

    let wait_outcome = match spec.timeout_ms {
        Some(ms) => {
            let sleep = tokio::time::sleep(Duration::from_millis(ms));
            tokio::pin!(sleep);
            tokio::select! {
                biased;
                () = cancel.cancelled() => WaitOutcome::Cancelled,
                () = &mut sleep => WaitOutcome::TimedOut,
                res = child.wait() => WaitOutcome::Exited(res),
            }
        }
        None => {
            tokio::select! {
                biased;
                () = cancel.cancelled() => WaitOutcome::Cancelled,
                res = child.wait() => WaitOutcome::Exited(res),
            }
        }
    };

    let (exit_code, timed_out, cancelled) = match wait_outcome {
        WaitOutcome::Exited(Ok(status)) => (status.code(), false, false),
        WaitOutcome::Exited(Err(err)) => {
            handle.finish_with(HostEvent::ExecError {
                task_id: tid,
                message: format!("failed waiting for process: {err}"),
            });
            return;
        }
        WaitOutcome::TimedOut => {
            kill_child_tree(&mut child);
            let _ = child.wait().await;
            (None, true, false)
        }
        WaitOutcome::Cancelled => {
            kill_child_tree(&mut child);
            let _ = child.wait().await;
            if let Some(t) = stdout_task {
                t.abort();
            }
            if let Some(t) = stderr_task {
                t.abort();
            }
            return;
        }
    };

    if let Some(t) = stdout_task {
        let _ = tokio::time::timeout(PIPE_DRAIN_TIMEOUT, t).await;
    }
    if let Some(t) = stderr_task {
        let _ = tokio::time::timeout(PIPE_DRAIN_TIMEOUT, t).await;
    }

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    handle.finish_with(HostEvent::ExecExit {
        task_id: tid,
        exit_code,
        timed_out,
        cancelled,
        truncated: budget.is_truncated(),
        duration_ms,
    });
}

/* ---------- Async Spawn (wired into rgr-rt EventLoop) ---------- */

fn spawn_async_impl(ctx: Context) -> Result<Value, String> {
    let event_loop = rgr_rt::event_loop(ctx)
        .ok_or_else(|| "RtModule is not mounted; mount rgr_rt::RtModule first".to_owned())?;

    let call_args = ctx.args();
    let spec_val = *call_args
        .first()
        .ok_or_else(|| "spawn_async expects a spec Hash".to_owned())?;
    let interactive = call_args.get(1).is_some_and(|v| v.is_truthy());
    let spec = parse_spec(ctx, spec_val, interactive)?;

    let (stdin_tx, stdin_rx) = if interactive {
        let (tx, rx) = mpsc::unbounded_channel::<StdinMsg>();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let task_id = event_loop
        .spawn_cancellable(move |handle, cancel| run_async_child(spec, stdin_rx, handle, cancel));

    let stdin_obj = if let Some(tx) = stdin_tx {
        let stdin_cls = ctx
            .module_get(c"Rgr")
            .and_then(|rgr| rgr.module_get(c"Exec"))
            .and_then(|exec_mod| exec_mod.module_get(c"Native"))
            .and_then(|native| native.class_get(c"Stdin"))
            .ok_or_else(|| "Rgr::Exec::Native::Stdin class is not defined".to_owned())?;
        ctx.wrap_data(stdin_cls, NativeStdin { tx: Some(tx) }, &STDIN_DATA_TYPE)
    } else {
        Value::nil()
    };

    let out = ctx.new_array(2);
    ctx.array_push(out, ctx.int(i64::try_from(task_id).unwrap_or(i64::MAX)));
    ctx.array_push(out, stdin_obj);
    Ok(out)
}

/* ---------- Sync Fallback (for scripts outside `Rgr::Loop.run`) ---------- */

struct SyncExecResult {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
    truncated: bool,
    duration_ms: u64,
}

async fn run_sync_child(spec: ExecSpec) -> Result<SyncExecResult, String> {
    let started = Instant::now();
    let mut child = build_command(&spec)
        .spawn()
        .map_err(|e| format!("failed to spawn `{}`: {e}", spec.cmd))?;

    if let (Some(child_stdin), Some(bytes)) = (child.stdin.take(), spec.stdin) {
        spawn_stdin_feeder(child_stdin, Some(bytes), None);
    }

    let budget = OutputBudget::new(spec.max_output_bytes);
    let stdout_task = child
        .stdout
        .take()
        .map(|out| spawn_collect_pipe_reader(out, budget.clone()));
    let stderr_task = child
        .stderr
        .take()
        .map(|err| spawn_collect_pipe_reader(err, budget.clone()));

    let (exit_code, timed_out) = match spec.timeout_ms {
        Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), child.wait()).await {
            Ok(Ok(status)) => (status.code(), false),
            Ok(Err(e)) => return Err(format!("failed waiting for process: {e}")),
            Err(_) => {
                kill_child_tree(&mut child);
                let _ = child.wait().await;
                (None, true)
            }
        },
        None => match child.wait().await {
            Ok(status) => (status.code(), false),
            Err(e) => return Err(format!("failed waiting for process: {e}")),
        },
    };

    let stdout = match stdout_task {
        Some(t) => tokio::time::timeout(PIPE_DRAIN_TIMEOUT, t)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let stderr = match stderr_task {
        Some(t) => tokio::time::timeout(PIPE_DRAIN_TIMEOUT, t)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => Vec::new(),
    };

    Ok(SyncExecResult {
        exit_code,
        stdout,
        stderr,
        timed_out,
        truncated: budget.is_truncated(),
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

fn run_sync_impl(ctx: Context) -> Result<Value, String> {
    let call_args = ctx.args();
    let spec_val = *call_args
        .first()
        .ok_or_else(|| "run_sync expects a spec Hash".to_owned())?;
    let spec = parse_spec(ctx, spec_val, false)?;

    let res = shared_tokio().block_on(run_sync_child(spec))?;
    let h = ctx.new_hash(7);
    ctx.hash_set(
        h,
        ctx.symbol(c"exit_code"),
        res.exit_code
            .map_or_else(Value::nil, |c| ctx.int(i64::from(c))),
    );
    ctx.hash_set(h, ctx.symbol(c"stdout"), ctx.bytes(&res.stdout));
    ctx.hash_set(h, ctx.symbol(c"stderr"), ctx.bytes(&res.stderr));
    ctx.hash_set(h, ctx.symbol(c"timed_out"), Value::bool(res.timed_out));
    ctx.hash_set(h, ctx.symbol(c"cancelled"), Value::bool(false));
    ctx.hash_set(h, ctx.symbol(c"truncated"), Value::bool(res.truncated));
    ctx.hash_set(
        h,
        ctx.symbol(c"duration_ms"),
        ctx.int(i64::try_from(res.duration_ms).unwrap_or(i64::MAX)),
    );
    Ok(h)
}

/* ---------- FFI entrypoints ---------- */

pub(crate) unsafe extern "C" fn native_spawn_async(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match spawn_async_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err(msg) => raise_exec_error(ctx, msg),
    }
}

pub(crate) unsafe extern "C" fn native_run_sync(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match run_sync_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err(msg) => raise_exec_error(ctx, msg),
    }
}

unsafe extern "C" fn stdin_write(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let Some(arg) = call_args.first().copied() else {
        return Value::bool(false).into_raw();
    };
    let data = arg
        .as_bytes()
        .unwrap_or_else(|| ctx.value_to_string(arg).into_bytes());
    // SAFETY: `self_val` is an instance of `Stdin` wrapped with `STDIN_DATA_TYPE`.
    let ok = unsafe {
        ctx.data_mut::<NativeStdin>(Value::from_raw(self_val), &STDIN_DATA_TYPE)
            .and_then(|s| s.tx.as_ref())
            .is_some_and(|tx| tx.send(StdinMsg::Data(data)).is_ok())
    };
    Value::bool(ok).into_raw()
}

unsafe extern "C" fn stdin_close(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    // SAFETY: `self_val` is an instance of `Stdin` wrapped with `STDIN_DATA_TYPE`.
    if let Some(s) =
        unsafe { ctx.data_mut::<NativeStdin>(Value::from_raw(self_val), &STDIN_DATA_TYPE) }
        && let Some(tx) = s.tx.take()
    {
        let _ = tx.send(StdinMsg::Close);
    }
    Value::nil().into_raw()
}

unsafe extern "C" fn stdin_is_closed(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    // SAFETY: `self_val` is an instance of `Stdin` wrapped with `STDIN_DATA_TYPE`.
    let closed = unsafe {
        ctx.data_mut::<NativeStdin>(Value::from_raw(self_val), &STDIN_DATA_TYPE)
            .is_none_or(|s| s.tx.is_none())
    };
    Value::bool(closed).into_raw()
}
