//! Unified host event types pushed from Tokio tasks into an embedded mruby VM.

use rgr_mruby::{Context, Value};

/// Monotonic identifier for an async host task.
pub type TaskId = u64;

/// Terminal input event delivered from `rgr-tui` into an mruby VM's [`crate::EventLoop`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum TuiInput {
    Key {
        code: String,
        modifiers: Vec<&'static str>,
    },
    Paste(String),
    Resize {
        cols: u16,
        rows: u16,
    },
    Mouse {
        kind: String,
        col: u16,
        row: u16,
    },
}

/// Events delivered from background Tokio tasks to the single-threaded mruby loop.
#[derive(Debug)]
#[non_exhaustive]
pub enum HostEvent {
    Timer {
        task_id: TaskId,
    },
    Cancelled {
        task_id: TaskId,
    },
    HttpHeaders {
        task_id: TaskId,
        status: i64,
        reason: String,
        version: String,
        uri: String,
        headers: Vec<(String, Vec<u8>)>,
    },
    HttpChunk {
        task_id: TaskId,
        data: Vec<u8>,
    },
    HttpEnd {
        task_id: TaskId,
    },
    HttpError {
        task_id: TaskId,
        error_kind: &'static str,
        message: String,
    },
    ExecOutput {
        task_id: TaskId,
        stream: &'static str,
        data: Vec<u8>,
    },
    ExecExit {
        task_id: TaskId,
        exit_code: Option<i32>,
        timed_out: bool,
        cancelled: bool,
        truncated: bool,
        duration_ms: u64,
    },
    ExecError {
        task_id: TaskId,
        message: String,
    },
    AcpMessage {
        task_id: TaskId,
        message: String,
    },
    AcpClosed {
        task_id: TaskId,
    },
    TuiEvent {
        task_id: TaskId,
        input: TuiInput,
    },
    TuiClosed {
        task_id: TaskId,
    },
    Custom {
        kind: String,
        task_id: TaskId,
        payload: String,
    },
}

fn task_id_val(ctx: Context, task_id: TaskId) -> Value {
    ctx.int(i64::try_from(task_id).unwrap_or(i64::MAX))
}

/// Convert a [`HostEvent`] into an mruby `Hash` with symbol keys.
#[must_use]
pub fn event_to_mrb(ctx: Context, event: HostEvent) -> Value {
    match event {
        HostEvent::Timer { task_id } => simple_event(ctx, c"timer", task_id),
        HostEvent::Cancelled { task_id } => simple_event(ctx, c"cancelled", task_id),
        HostEvent::HttpEnd { task_id } => simple_event(ctx, c"http_end", task_id),
        HostEvent::AcpClosed { task_id } => simple_event(ctx, c"acp_closed", task_id),
        HostEvent::TuiClosed { task_id } => simple_event(ctx, c"tui_closed", task_id),
        HostEvent::TuiEvent { task_id, input } => tui_input_event(ctx, task_id, input),
        HostEvent::HttpHeaders {
            task_id,
            status,
            reason,
            version,
            uri,
            headers,
        } => http_headers_event(ctx, task_id, status, &reason, &version, &uri, &headers),
        HostEvent::HttpChunk { task_id, data } => {
            let h = ctx.new_hash(3);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"http_chunk"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
            ctx.hash_set(h, ctx.symbol(c"data"), ctx.bytes(&data));
            h
        }
        HostEvent::HttpError {
            task_id,
            error_kind,
            message,
        } => {
            let h = ctx.new_hash(4);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"http_error"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
            ctx.hash_set(h, ctx.symbol(c"error_kind"), ctx.str(error_kind));
            ctx.hash_set(h, ctx.symbol(c"message"), ctx.str(&message));
            h
        }
        HostEvent::ExecOutput {
            task_id,
            stream,
            data,
        } => {
            let h = ctx.new_hash(4);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"exec_output"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
            let stream_sym = if stream == "stderr" {
                ctx.symbol(c"stderr")
            } else {
                ctx.symbol(c"stdout")
            };
            ctx.hash_set(h, ctx.symbol(c"stream"), stream_sym);
            ctx.hash_set(h, ctx.symbol(c"data"), ctx.bytes(&data));
            h
        }
        HostEvent::ExecExit {
            task_id,
            exit_code,
            timed_out,
            cancelled,
            truncated,
            duration_ms,
        } => exec_exit_event(
            ctx,
            task_id,
            exit_code,
            timed_out,
            cancelled,
            truncated,
            duration_ms,
        ),
        HostEvent::ExecError { task_id, message } => {
            let h = ctx.new_hash(3);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"exec_error"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
            ctx.hash_set(h, ctx.symbol(c"message"), ctx.str(&message));
            h
        }
        HostEvent::AcpMessage { task_id, message } => {
            let h = ctx.new_hash(3);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"acp_message"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
            ctx.hash_set(h, ctx.symbol(c"message"), ctx.str(&message));
            h
        }
        HostEvent::Custom {
            kind,
            task_id,
            payload,
        } => {
            let h = ctx.new_hash(3);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.str(&kind));
            ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
            ctx.hash_set(h, ctx.symbol(c"payload"), ctx.str(&payload));
            h
        }
    }
}

fn http_headers_event(
    ctx: Context,
    task_id: TaskId,
    status: i64,
    reason: &str,
    version: &str,
    uri: &str,
    headers: &[(String, Vec<u8>)],
) -> Value {
    let h = ctx.new_hash(7);
    ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"http_headers"));
    ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
    ctx.hash_set(h, ctx.symbol(c"status"), ctx.int(status));
    ctx.hash_set(h, ctx.symbol(c"reason"), ctx.str(reason));
    ctx.hash_set(h, ctx.symbol(c"version"), ctx.str(version));
    ctx.hash_set(h, ctx.symbol(c"uri"), ctx.str(uri));

    let headers_ary = ctx.new_array(headers.len());
    for (k, v) in headers {
        let _arena = ctx.arena_guard();
        let pair = ctx.new_array(2);
        ctx.array_push(pair, ctx.str(k));
        ctx.array_push(pair, ctx.bytes(v));
        ctx.array_push(headers_ary, pair);
    }
    ctx.hash_set(h, ctx.symbol(c"headers"), headers_ary);
    h
}

fn exec_exit_event(
    ctx: Context,
    task_id: TaskId,
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    truncated: bool,
    duration_ms: u64,
) -> Value {
    let h = ctx.new_hash(7);
    ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"exec_exit"));
    ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
    let code_val = exit_code.map_or_else(Value::nil, |c| ctx.int(i64::from(c)));
    ctx.hash_set(h, ctx.symbol(c"exit_code"), code_val);
    ctx.hash_set(h, ctx.symbol(c"timed_out"), Value::bool(timed_out));
    ctx.hash_set(h, ctx.symbol(c"cancelled"), Value::bool(cancelled));
    ctx.hash_set(h, ctx.symbol(c"truncated"), Value::bool(truncated));
    let dur_val = ctx.int(i64::try_from(duration_ms).unwrap_or(i64::MAX));
    ctx.hash_set(h, ctx.symbol(c"duration_ms"), dur_val);
    h
}

fn simple_event(ctx: Context, kind: &core::ffi::CStr, task_id: TaskId) -> Value {
    let h = ctx.new_hash(2);
    ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(kind));
    ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
    h
}

fn tui_input_event(ctx: Context, task_id: TaskId, input: TuiInput) -> Value {
    match input {
        TuiInput::Key { code, modifiers } => {
            let h = ctx.new_hash(4);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"tui_key"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
            ctx.hash_set(h, ctx.symbol(c"code"), ctx.str(&code));
            let mods = ctx.new_array(modifiers.len());
            for m in modifiers {
                let sym = match m {
                    "ctrl" => ctx.symbol(c"ctrl"),
                    "alt" => ctx.symbol(c"alt"),
                    "shift" => ctx.symbol(c"shift"),
                    "super" => ctx.symbol(c"super"),
                    other => ctx.str(other),
                };
                ctx.array_push(mods, sym);
            }
            ctx.hash_set(h, ctx.symbol(c"modifiers"), mods);
            h
        }
        TuiInput::Paste(text) => {
            let h = ctx.new_hash(3);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"tui_paste"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
            ctx.hash_set(h, ctx.symbol(c"text"), ctx.str(&text));
            h
        }
        TuiInput::Resize { cols, rows } => {
            let h = ctx.new_hash(4);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"tui_resize"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
            ctx.hash_set(h, ctx.symbol(c"cols"), ctx.int(i64::from(cols)));
            ctx.hash_set(h, ctx.symbol(c"rows"), ctx.int(i64::from(rows)));
            h
        }
        TuiInput::Mouse { kind, col, row } => {
            let h = ctx.new_hash(5);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"tui_mouse"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), task_id_val(ctx, task_id));
            ctx.hash_set(h, ctx.symbol(c"mouse_kind"), ctx.str(&kind));
            ctx.hash_set(h, ctx.symbol(c"col"), ctx.int(i64::from(col)));
            ctx.hash_set(h, ctx.symbol(c"row"), ctx.int(i64::from(row)));
            h
        }
    }
}
