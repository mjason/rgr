//! Unified host event types pushed from Tokio tasks into an embedded mruby VM.

use rgr_mruby::{Context, Value};

/// Monotonic identifier for an async host task.
pub type TaskId = u64;

/// Events delivered from background Tokio tasks to the single-threaded mruby loop.
#[derive(Debug)]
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
    Custom {
        kind: String,
        task_id: TaskId,
        payload: String,
    },
}

/// Convert a [`HostEvent`] into an mruby `Hash` with symbol keys.
pub fn event_to_mrb(ctx: Context, event: HostEvent) -> Value {
    match event {
        HostEvent::Timer { task_id } => {
            let h = ctx.new_hash(2);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"timer"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), ctx.int(task_id as i64));
            h
        }
        HostEvent::Cancelled { task_id } => {
            let h = ctx.new_hash(2);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"cancelled"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), ctx.int(task_id as i64));
            h
        }
        HostEvent::HttpHeaders {
            task_id,
            status,
            reason,
            version,
            uri,
            headers,
        } => {
            let h = ctx.new_hash(7);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"http_headers"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), ctx.int(task_id as i64));
            ctx.hash_set(h, ctx.symbol(c"status"), ctx.int(status));
            ctx.hash_set(h, ctx.symbol(c"reason"), ctx.str(&reason));
            ctx.hash_set(h, ctx.symbol(c"version"), ctx.str(&version));
            ctx.hash_set(h, ctx.symbol(c"uri"), ctx.str(&uri));

            let headers_ary = ctx.new_array(headers.len());
            for (k, v) in headers {
                let _arena = ctx.arena_guard();
                let pair = ctx.new_array(2);
                ctx.array_push(pair, ctx.str(&k));
                ctx.array_push(pair, ctx.bytes(&v));
                ctx.array_push(headers_ary, pair);
            }
            ctx.hash_set(h, ctx.symbol(c"headers"), headers_ary);
            h
        }
        HostEvent::HttpChunk { task_id, data } => {
            let h = ctx.new_hash(3);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"http_chunk"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), ctx.int(task_id as i64));
            ctx.hash_set(h, ctx.symbol(c"data"), ctx.bytes(&data));
            h
        }
        HostEvent::HttpEnd { task_id } => {
            let h = ctx.new_hash(2);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"http_end"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), ctx.int(task_id as i64));
            h
        }
        HostEvent::HttpError {
            task_id,
            error_kind,
            message,
        } => {
            let h = ctx.new_hash(4);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"http_error"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), ctx.int(task_id as i64));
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
            ctx.hash_set(h, ctx.symbol(c"task_id"), ctx.int(task_id as i64));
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
        } => {
            let h = ctx.new_hash(7);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"exec_exit"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), ctx.int(task_id as i64));
            let code_val = match exit_code {
                Some(code) => ctx.int(code as i64),
                None => Value::nil(),
            };
            ctx.hash_set(h, ctx.symbol(c"exit_code"), code_val);
            ctx.hash_set(h, ctx.symbol(c"timed_out"), Value::bool(timed_out));
            ctx.hash_set(h, ctx.symbol(c"cancelled"), Value::bool(cancelled));
            ctx.hash_set(h, ctx.symbol(c"truncated"), Value::bool(truncated));
            ctx.hash_set(h, ctx.symbol(c"duration_ms"), ctx.int(duration_ms as i64));
            h
        }
        HostEvent::ExecError { task_id, message } => {
            let h = ctx.new_hash(3);
            ctx.hash_set(h, ctx.symbol(c"kind"), ctx.symbol(c"exec_error"));
            ctx.hash_set(h, ctx.symbol(c"task_id"), ctx.int(task_id as i64));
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
            ctx.hash_set(h, ctx.symbol(c"task_id"), ctx.int(task_id as i64));
            ctx.hash_set(h, ctx.symbol(c"payload"), ctx.str(&payload));
            h
        }
    }
}
