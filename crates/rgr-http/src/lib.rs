//! Full `http.rb`-compatible HTTP client for embedded mruby, powered by `reqwest`.
//!
//! Supports both synchronous streaming (`HTTP.get` / `resp.body.each`) and
//! non-blocking Fiber event-loop requests (`HTTP.get_async` / `HTTP::AsyncResponse`)
//! when `rgr_rt::RtModule` is mounted on the same VM.

mod client;
mod error;
mod stream;

use rgr_mruby::{Context, HostModule, RuntimeError, Value, args, sys};
use rgr_std::{json_to_mrb, mrb_to_json};

use crate::client::{define_client_class, native_request, native_request_async};
use crate::error::{HttpErrorKind, raise_http_error};
use crate::stream::define_stream_class;

/// Embedded Ruby source for `HTTP` (`http.rb`).
pub const HTTP_RB_SOURCE: &str = include_str!("../mrblib/http.rb");

/// RBS signature text for `rgr-http`.
pub const HTTP_RBS: &str = include_str!("../sig/http.rbs");

/// Rust host module mounting `reqwest`-backed `http.rb` into an embedded mruby VM.
#[derive(Debug, Default, Clone, Copy)]
pub struct HttpModule;

fn json_dump_impl(ctx: Context) -> Result<Value, (HttpErrorKind, String)> {
    let call_args = ctx.args();
    let val = *call_args.first().ok_or_else(|| {
        (
            HttpErrorKind::Request,
            "Json.dump expects 1 argument".to_owned(),
        )
    })?;
    let j = mrb_to_json(ctx, val)
        .map_err(|e| (HttpErrorKind::Request, format!("JSON dump error: {e}")))?;
    let s = serde_json::to_string(&j)
        .map_err(|e| (HttpErrorKind::Request, format!("JSON dump error: {e}")))?;
    Ok(ctx.str(&s))
}

unsafe extern "C" fn native_json_dump(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match json_dump_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err((kind, msg)) => raise_http_error(ctx, kind, msg),
    }
}

fn json_parse_impl(ctx: Context) -> Result<Value, (HttpErrorKind, String)> {
    let call_args = ctx.args();
    let val = *call_args.first().ok_or_else(|| {
        (
            HttpErrorKind::Response,
            "Json.parse expects 1 argument".to_owned(),
        )
    })?;
    let s = val
        .to_string_lossy()
        .unwrap_or_else(|| ctx.value_to_string(val));
    let parsed: serde_json::Value = serde_json::from_str(&s)
        .map_err(|e| (HttpErrorKind::Response, format!("JSON parse error: {e}")))?;
    Ok(json_to_mrb(ctx, &parsed))
}

unsafe extern "C" fn native_json_parse(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match json_parse_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err((kind, msg)) => raise_http_error(ctx, kind, msg),
    }
}

impl HostModule for HttpModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        let http_ns = rgr.define_module(c"Http");
        let native = http_ns.define_module(c"Native");

        native.define_module_function(c"request", native_request, args::req(1));
        native.define_module_function(c"request_async", native_request_async, args::req(1));
        let _ = define_client_class(native);
        let _ = define_stream_class(native);

        let json_mod = native.define_module(c"Json");
        json_mod.define_module_function(c"dump", native_json_dump, args::req(1));
        json_mod.define_module_function(c"parse", native_json_parse, args::req(1));

        ctx.eval_named(HTTP_RB_SOURCE.as_bytes(), c"<rgr-http>/http.rb")?;
        Ok(())
    }
}
