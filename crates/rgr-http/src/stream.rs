//! Streaming HTTP response body backed by `reqwest::Response::bytes_stream()`.
//!
//! Wrapped in an mruby `RData` object (`Rgr::Http::Native::Stream`) so GC
//! automatically drops and cancels unread streams when no longer referenced.

use std::pin::Pin;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use rgr_mruby::{Context, ModuleHandle, Value, args, drop_boxed_data, sys};
use rgr_rt::shared_tokio;

use crate::error::{HttpErrorKind, format_reqwest_error, raise_http_error};

type BoxedByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send + 'static>>;

pub(crate) struct NativeStream {
    stream: Option<BoxedByteStream>,
    buffer: Vec<u8>,
    closed: bool,
}

impl NativeStream {
    pub(crate) fn new(stream: BoxedByteStream) -> Self {
        Self {
            stream: Some(stream),
            buffer: Vec::new(),
            closed: false,
        }
    }

    pub(crate) const fn is_closed(&self) -> bool {
        self.closed
    }

    pub(crate) fn close(&mut self) {
        self.stream = None;
        self.buffer.clear();
        self.closed = true;
    }

    /// Read at most `max_bytes` (or the next full network chunk if `None`).
    /// Returns `Ok(None)` at EOF.
    pub(crate) fn read_chunk(
        &mut self,
        max_bytes: Option<usize>,
    ) -> Result<Option<Vec<u8>>, (HttpErrorKind, String)> {
        if max_bytes == Some(0) {
            return Ok(Some(Vec::new()));
        }

        if !self.buffer.is_empty() {
            return Ok(Some(self.drain_buffer(max_bytes)));
        }

        if self.closed {
            return Ok(None);
        }

        let Some(stream) = self.stream.as_mut() else {
            self.closed = true;
            return Ok(None);
        };

        let rt = shared_tokio();
        loop {
            match rt.block_on(stream.next()) {
                Some(Ok(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    if let Some(limit) = max_bytes
                        && chunk.len() > limit
                    {
                        let head = chunk[..limit].to_vec();
                        self.buffer.extend_from_slice(&chunk[limit..]);
                        return Ok(Some(head));
                    }
                    return Ok(Some(chunk.to_vec()));
                }
                Some(Err(err)) => {
                    let kind = HttpErrorKind::from_reqwest(&err);
                    let msg = format_reqwest_error(&err);
                    self.close();
                    return Err((kind, msg));
                }
                None => {
                    self.close();
                    return Ok(None);
                }
            }
        }
    }

    /// Drain all remaining bytes from the stream into one contiguous buffer.
    pub(crate) fn read_all(&mut self) -> Result<Vec<u8>, (HttpErrorKind, String)> {
        let mut out = Vec::new();
        if !self.buffer.is_empty() {
            out.append(&mut self.buffer);
        }

        if self.closed {
            return Ok(out);
        }

        let Some(mut stream) = self.stream.take() else {
            self.closed = true;
            return Ok(out);
        };

        let rt = shared_tokio();
        let res = rt.block_on(async {
            while let Some(item) = stream.next().await {
                match item {
                    Ok(chunk) => out.extend_from_slice(&chunk),
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        });

        self.closed = true;
        match res {
            Ok(()) => Ok(out),
            Err(err) => Err((
                HttpErrorKind::from_reqwest(&err),
                format_reqwest_error(&err),
            )),
        }
    }

    fn drain_buffer(&mut self, max_bytes: Option<usize>) -> Vec<u8> {
        match max_bytes {
            Some(limit) if limit < self.buffer.len() => {
                let tail = self.buffer.split_off(limit);
                std::mem::replace(&mut self.buffer, tail)
            }
            _ => std::mem::take(&mut self.buffer),
        }
    }
}

pub(crate) static STREAM_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrHttpNativeStream".as_ptr(),
    dfree: Some(drop_boxed_data::<NativeStream>),
};

pub(crate) fn define_stream_class(native_mod: ModuleHandle) -> ModuleHandle {
    let cls = native_mod.define_data_class(c"Stream", None);
    cls.define_method(c"read_chunk", stream_read_chunk, args::opt(1));
    cls.define_method(c"read_all", stream_read_all, args::none());
    cls.define_method(c"close", stream_close, args::none());
    cls.define_method(c"closed?", stream_is_closed, args::none());
    cls
}

fn stream_read_chunk_impl(ctx: Context, self_val: Value) -> Result<Value, (HttpErrorKind, String)> {
    let call_args = ctx.args();
    let max_bytes = match call_args.first().copied() {
        None => None,
        Some(v) if v.is_nil() => None,
        Some(v) => {
            let n = v.as_i64().ok_or_else(|| {
                (
                    HttpErrorKind::Request,
                    "read_chunk size must be an Integer or nil".to_owned(),
                )
            })?;
            let size = usize::try_from(n).map_err(|_| {
                (
                    HttpErrorKind::Request,
                    "read_chunk size must be non-negative".to_owned(),
                )
            })?;
            Some(size)
        }
    };

    // SAFETY: `self_val` is an instance of `Stream` wrapped with `STREAM_DATA_TYPE`.
    let Some(stream) = (unsafe { ctx.data_mut::<NativeStream>(self_val, &STREAM_DATA_TYPE) })
    else {
        return Ok(Value::nil());
    };

    match stream.read_chunk(max_bytes)? {
        Some(bytes) => Ok(ctx.bytes(&bytes)),
        None => Ok(Value::nil()),
    }
}

unsafe extern "C" fn stream_read_chunk(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match stream_read_chunk_impl(ctx, Value::from_raw(self_val)) {
        Ok(val) => val.into_raw(),
        Err((kind, msg)) => raise_http_error(ctx, kind, msg),
    }
}

fn stream_read_all_impl(ctx: Context, self_val: Value) -> Result<Value, (HttpErrorKind, String)> {
    // SAFETY: `self_val` is an instance of `Stream` wrapped with `STREAM_DATA_TYPE`.
    let Some(stream) = (unsafe { ctx.data_mut::<NativeStream>(self_val, &STREAM_DATA_TYPE) })
    else {
        return Ok(ctx.bytes(&[]));
    };
    let bytes = stream.read_all()?;
    Ok(ctx.bytes(&bytes))
}

unsafe extern "C" fn stream_read_all(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match stream_read_all_impl(ctx, Value::from_raw(self_val)) {
        Ok(val) => val.into_raw(),
        Err((kind, msg)) => raise_http_error(ctx, kind, msg),
    }
}

unsafe extern "C" fn stream_close(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    // SAFETY: `self_val` is an instance of `Stream` wrapped with `STREAM_DATA_TYPE`.
    if let Some(stream) =
        unsafe { ctx.data_mut::<NativeStream>(Value::from_raw(self_val), &STREAM_DATA_TYPE) }
    {
        stream.close();
    }
    Value::nil().into_raw()
}

unsafe extern "C" fn stream_is_closed(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    // SAFETY: `self_val` is an instance of `Stream` wrapped with `STREAM_DATA_TYPE`.
    let closed = unsafe {
        ctx.data_mut::<NativeStream>(Value::from_raw(self_val), &STREAM_DATA_TYPE)
            .is_none_or(|s| s.is_closed())
    };
    Value::bool(closed).into_raw()
}
