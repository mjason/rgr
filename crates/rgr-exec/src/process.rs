//! Async subprocess execution engine with Unix process-group isolation,
//! live stdout/stderr streaming, timeout, cancellation, and output caps.

use std::ffi::CStr;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rgr_mruby::{Context, ModuleHandle, Value, args, drop_boxed_data, sys};
use rgr_rt::{HostEvent, shared_tokio};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;

const DEFAULT_MAX_OUTPUT_BYTES: usize = 1_048_576; // 1 MiB

#[derive(Debug)]
enum StdinMsg {
    Data(Vec<u8>),
    Close,
}

pub struct NativeStdin {
    tx: Option<mpsc::UnboundedSender<StdinMsg>>,
}

pub static STDIN_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrExecNativeStdin".as_ptr(),
    dfree: Some(drop_boxed_data::<NativeStdin>),
};

pub fn define_stdin_class(native_mod: ModuleHandle) -> ModuleHandle {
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

    let shell = match hash_get_str(ctx, hash, "shell") {
        Some(v) => v.is_truthy(),
        None => args.is_none(),
    };

    let cwd = hash_get_str(ctx, hash, "cwd").and_then(Value::to_string_lossy);

    let mut env = Vec::new();
    if let Some(env_val) = hash_get_str(ctx, hash, "env") {
        if env_val.is_hash() {
            for (k, v) in ctx.hash_entries(env_val) {
                let ks = if let Some(s) = k.to_string_lossy() {
                    s
                } else if let Some(sym) = ctx.symbol_name(k) {
                    sym
                } else {
                    ctx.value_to_string(k)
                };
                let vs = ctx.value_to_string(v);
                env.push((ks, vs));
            }
        }
    }

    let stdin = hash_get_str(ctx, hash, "stdin").map(|v| {
        v.as_bytes()
            .unwrap_or_else(|| ctx.value_to_string(v).into_bytes())
    });

    let timeout_ms = hash_get_str(ctx, hash, "timeout_ms")
        .and_then(Value::as_i64)
        .filter(|&n| n > 0)
        .map(|n| n as u64);

    let max_output_bytes = hash_get_str(ctx, hash, "max_output_bytes")
        .and_then(Value::as_i64)
        .filter(|&n| n > 0)
        .map(|n| n as usize)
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
    if let Some(pid) = child.id() {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
}

fn raise_exec_error(ctx: Context, msg: String) -> ! {
    let mut buf = [0u8; 1024];
    let bytes = msg.as_bytes();
    let mut n = 0;
    for &b in bytes.iter().take(buf.len() - 1) {
        buf[n] = if b == 0 { b' ' } else { b };
        n += 1;
    }
    buf[n] = 0;
    drop(msg);

    let rgr = ctx.module_get(c"Rgr");
    let exec_mod = rgr.module_get(c"Exec");
    let err_cls = exec_mod.class_get(c"Error");
    let cstr = unsafe { CStr::from_bytes_with_nul_unchecked(&buf[..=n]) };
    ctx.raise(err_cls, cstr)
}

/* ---------- Async Spawn (wired into rgr-rt EventLoop) ---------- */

fn spawn_async_impl(ctx: Context) -> Result<Value, String> {
    let event_loop = rgr_rt::event_loop(ctx)
        .ok_or_else(|| "RtModule is not mounted; mount rgr_rt::RtModule first".to_owned())?;

    let call_args = ctx.args();
    let spec_val = *call_args
        .first()
        .ok_or_else(|| "spawn_async expects a spec Hash".to_owned())?;
    let interactive = call_args.get(1).map(|v| v.is_truthy()).unwrap_or(false);
    let spec = parse_spec(ctx, spec_val, interactive)?;

    let (stdin_tx, mut stdin_rx) = if interactive {
        let (tx, rx) = mpsc::unbounded_channel::<StdinMsg>();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let task_id = event_loop.spawn_cancellable(move |handle, mut cancel| async move {
        let tid = handle.task_id();
        let started = Instant::now();
        let mut command = build_command(&spec);

        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(err) => {
                handle.finish_with(HostEvent::ExecError {
                    task_id: tid,
                    message: format!("failed to spawn `{}`: {err}", spec.cmd),
                });
                return;
            }
        };

        // Feed stdin (either one-shot bytes or interactive channel)
        if let Some(mut child_stdin) = child.stdin.take() {
            let initial_stdin = spec.stdin;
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

        let max_bytes = spec.max_output_bytes;
        let total_bytes = Arc::new(AtomicUsize::new(0));
        let truncated = Arc::new(AtomicBool::new(false));

        let stdout_task = child.stdout.take().map(|mut out| {
            let h = handle.clone();
            let total = Arc::clone(&total_bytes);
            let trunc = Arc::clone(&truncated);
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                while let Ok(n) = out.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let prev = total.fetch_add(n, Ordering::Relaxed);
                    if prev >= max_bytes {
                        trunc.store(true, Ordering::Relaxed);
                        continue;
                    }
                    let keep = (max_bytes - prev).min(n);
                    if keep < n {
                        trunc.store(true, Ordering::Relaxed);
                    }
                    if !h.emit(HostEvent::ExecOutput {
                        task_id: tid,
                        stream: "stdout",
                        data: buf[..keep].to_vec(),
                    }) {
                        break;
                    }
                }
            })
        });

        let stderr_task = child.stderr.take().map(|mut err_pipe| {
            let h = handle.clone();
            let total = Arc::clone(&total_bytes);
            let trunc = Arc::clone(&truncated);
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                while let Ok(n) = err_pipe.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let prev = total.fetch_add(n, Ordering::Relaxed);
                    if prev >= max_bytes {
                        trunc.store(true, Ordering::Relaxed);
                        continue;
                    }
                    let keep = (max_bytes - prev).min(n);
                    if keep < n {
                        trunc.store(true, Ordering::Relaxed);
                    }
                    if !h.emit(HostEvent::ExecOutput {
                        task_id: tid,
                        stream: "stderr",
                        data: buf[..keep].to_vec(),
                    }) {
                        break;
                    }
                }
            })
        });

        let wait_outcome = match spec.timeout_ms {
            Some(ms) => {
                let sleep = tokio::time::sleep(Duration::from_millis(ms));
                tokio::pin!(sleep);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => WaitOutcome::Cancelled,
                    _ = &mut sleep => WaitOutcome::TimedOut,
                    res = child.wait() => WaitOutcome::Exited(res),
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => WaitOutcome::Cancelled,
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

        // Drain output readers before emitting ExecExit so no trailing bytes are lost.
        if let Some(t) = stdout_task {
            let _ = tokio::time::timeout(Duration::from_millis(200), t).await;
        }
        if let Some(t) = stderr_task {
            let _ = tokio::time::timeout(Duration::from_millis(200), t).await;
        }

        handle.finish_with(HostEvent::ExecExit {
            task_id: tid,
            exit_code,
            timed_out,
            cancelled,
            truncated: truncated.load(Ordering::Relaxed),
            duration_ms: started.elapsed().as_millis() as u64,
        });
    });

    let stdin_obj = if let Some(tx) = stdin_tx {
        let rgr = ctx.module_get(c"Rgr");
        let exec_mod = rgr.module_get(c"Exec");
        let native = exec_mod.module_get(c"Native");
        let stdin_cls = native.class_get(c"Stdin");
        ctx.wrap_data(stdin_cls, NativeStdin { tx: Some(tx) }, &STDIN_DATA_TYPE)
    } else {
        Value::nil()
    };

    let out = ctx.new_array(2);
    ctx.array_push(out, ctx.int(task_id as i64));
    ctx.array_push(out, stdin_obj);
    Ok(out)
}

enum WaitOutcome {
    Exited(std::io::Result<std::process::ExitStatus>),
    TimedOut,
    Cancelled,
}

/* ---------- Sync Fallback (for scripts outside `Rgr::Loop.run`) ---------- */

fn run_sync_impl(ctx: Context) -> Result<Value, String> {
    let call_args = ctx.args();
    let spec_val = *call_args
        .first()
        .ok_or_else(|| "run_sync expects a spec Hash".to_owned())?;
    let spec = parse_spec(ctx, spec_val, false)?;

    let res = shared_tokio().block_on(async move {
        let started = Instant::now();
        let mut command = build_command(&spec);
        let mut child = command
            .spawn()
            .map_err(|e| format!("failed to spawn `{}`: {e}", spec.cmd))?;

        if let (Some(mut child_stdin), Some(bytes)) = (child.stdin.take(), spec.stdin) {
            tokio::spawn(async move {
                let _ = child_stdin.write_all(&bytes).await;
                let _ = child_stdin.shutdown().await;
            });
        }

        let max_bytes = spec.max_output_bytes;
        let total_bytes = Arc::new(AtomicUsize::new(0));
        let truncated = Arc::new(AtomicBool::new(false));

        let stdout_task = child.stdout.take().map(|mut out| {
            let total = Arc::clone(&total_bytes);
            let trunc = Arc::clone(&truncated);
            tokio::spawn(async move {
                let mut acc = Vec::new();
                let mut buf = [0u8; 8192];
                while let Ok(n) = out.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let prev = total.fetch_add(n, Ordering::Relaxed);
                    if prev >= max_bytes {
                        trunc.store(true, Ordering::Relaxed);
                        continue;
                    }
                    let keep = (max_bytes - prev).min(n);
                    if keep < n {
                        trunc.store(true, Ordering::Relaxed);
                    }
                    acc.extend_from_slice(&buf[..keep]);
                }
                acc
            })
        });

        let stderr_task = child.stderr.take().map(|mut err_pipe| {
            let total = Arc::clone(&total_bytes);
            let trunc = Arc::clone(&truncated);
            tokio::spawn(async move {
                let mut acc = Vec::new();
                let mut buf = [0u8; 8192];
                while let Ok(n) = err_pipe.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let prev = total.fetch_add(n, Ordering::Relaxed);
                    if prev >= max_bytes {
                        trunc.store(true, Ordering::Relaxed);
                        continue;
                    }
                    let keep = (max_bytes - prev).min(n);
                    if keep < n {
                        trunc.store(true, Ordering::Relaxed);
                    }
                    acc.extend_from_slice(&buf[..keep]);
                }
                acc
            })
        });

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
            Some(t) => tokio::time::timeout(Duration::from_millis(200), t)
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let stderr = match stderr_task {
            Some(t) => tokio::time::timeout(Duration::from_millis(200), t)
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default(),
            None => Vec::new(),
        };

        Ok::<_, String>((
            exit_code,
            stdout,
            stderr,
            timed_out,
            truncated.load(Ordering::Relaxed),
            started.elapsed().as_millis() as u64,
        ))
    })?;

    let (exit_code, stdout, stderr, timed_out, truncated, duration_ms) = res;
    let h = ctx.new_hash(7);
    ctx.hash_set(
        h,
        ctx.symbol(c"exit_code"),
        exit_code.map(|c| ctx.int(c as i64)).unwrap_or_else(Value::nil),
    );
    ctx.hash_set(h, ctx.symbol(c"stdout"), ctx.bytes(&stdout));
    ctx.hash_set(h, ctx.symbol(c"stderr"), ctx.bytes(&stderr));
    ctx.hash_set(h, ctx.symbol(c"timed_out"), Value::bool(timed_out));
    ctx.hash_set(h, ctx.symbol(c"cancelled"), Value::bool(false));
    ctx.hash_set(h, ctx.symbol(c"truncated"), Value::bool(truncated));
    ctx.hash_set(h, ctx.symbol(c"duration_ms"), ctx.int(duration_ms as i64));
    Ok(h)
}

/* ---------- FFI entrypoints ---------- */

pub unsafe extern "C" fn native_spawn_async(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    let ctx = unsafe { Context::from_raw(mrb) };
    match spawn_async_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err(msg) => raise_exec_error(ctx, msg),
    }
}

pub unsafe extern "C" fn native_run_sync(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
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
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let data = match call_args.first().copied() {
        Some(v) => v
            .as_bytes()
            .unwrap_or_else(|| ctx.value_to_string(v).into_bytes()),
        None => return Value::bool(false).into_raw(),
    };
    let ok = unsafe {
        ctx.data_mut::<NativeStdin>(Value::from_raw(self_val), &STDIN_DATA_TYPE)
            .and_then(|s| s.tx.as_ref())
            .map(|tx| tx.send(StdinMsg::Data(data)).is_ok())
            .unwrap_or(false)
    };
    Value::bool(ok).into_raw()
}

unsafe extern "C" fn stdin_close(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    let ctx = unsafe { Context::from_raw(mrb) };
    if let Some(s) =
        unsafe { ctx.data_mut::<NativeStdin>(Value::from_raw(self_val), &STDIN_DATA_TYPE) }
    {
        if let Some(tx) = s.tx.take() {
            let _ = tx.send(StdinMsg::Close);
        }
    }
    Value::nil().into_raw()
}

unsafe extern "C" fn stdin_is_closed(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    let ctx = unsafe { Context::from_raw(mrb) };
    let closed = unsafe {
        ctx.data_mut::<NativeStdin>(Value::from_raw(self_val), &STDIN_DATA_TYPE)
            .map(|s| s.tx.is_none())
            .unwrap_or(true)
    };
    Value::bool(closed).into_raw()
}
