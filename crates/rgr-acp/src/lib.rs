//! Agent Client Protocol (ACP, JSON-RPC 2.0) transport and protocol bindings
//! for `rgr`.
//!
//! Mount [`AcpModule`] onto either:
//! - an Agent VM (backed by [`AcpEndpoint::stdio`] for `rgr --acp`, or the
//!   agent side of [`AcpEndpoint::in_process_pair`] for `rgr web`), or
//! - an in-process ACP client (backed by the client side of [`AcpEndpoint::in_process_pair`]).

mod transport;

use rgr_mruby::{Context, HostModule, RuntimeError, Value, args, drop_boxed_data, sys};

pub use crate::transport::AcpEndpoint;

/// Embedded Ruby source for `Rgr::Acp`.
pub const ACP_RB_SOURCE: &str = include_str!("../mrblib/acp.rb");

/// RBS signature text for `rgr-acp`.
pub const ACP_RBS: &str = include_str!("../sig/acp.rbs");

struct EndpointHolder {
    endpoint: AcpEndpoint,
}

static ENDPOINT_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrAcpEndpoint".as_ptr(),
    dfree: Some(drop_boxed_data::<EndpointHolder>),
};

/// Rust host module mounting `Rgr::Acp` onto an embedded mruby VM.
#[derive(Debug, Clone)]
pub struct AcpModule {
    endpoint: AcpEndpoint,
}

impl AcpModule {
    #[must_use]
    pub const fn new(endpoint: AcpEndpoint) -> Self {
        Self { endpoint }
    }
}

fn get_endpoint(ctx: Context) -> Option<AcpEndpoint> {
    let native = ctx
        .module_get(c"Rgr")?
        .module_get(c"Acp")?
        .module_get(c"Native")?;
    let inst = native.const_get(c"ENDPOINT")?;
    // SAFETY: `ENDPOINT` is always allocated with `EndpointHolder` and `ENDPOINT_DATA_TYPE`.
    unsafe {
        ctx.data_mut::<EndpointHolder>(inst, &ENDPOINT_DATA_TYPE)
            .map(|h| h.endpoint.clone())
    }
}

fn raise_acp_error(ctx: Context, msg: String) -> ! {
    let err_cls = ctx
        .module_get(c"Rgr")
        .and_then(|rgr| rgr.module_get(c"Acp"))
        .and_then(|acp| acp.class_get(c"Error"))
        .unwrap_or_else(|| ctx.standard_error_class());
    ctx.raise_owned(err_cls, msg)
}

fn start_reader_impl(ctx: Context) -> Result<Value, String> {
    let endpoint = get_endpoint(ctx).ok_or_else(|| "AcpModule is not mounted".to_owned())?;
    let event_loop = rgr_rt::event_loop(ctx)
        .ok_or_else(|| "RtModule is not mounted; mount rgr_rt::RtModule first".to_owned())?;
    let tid = endpoint.start_reader(&event_loop);
    Ok(ctx.int(i64::try_from(tid).unwrap_or(i64::MAX)))
}

unsafe extern "C" fn native_start_reader(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match start_reader_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err(msg) => raise_acp_error(ctx, msg),
    }
}

unsafe extern "C" fn native_send_line(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let Some(line) = call_args.first().and_then(|v| v.to_string_lossy()) else {
        return Value::bool(false).into_raw();
    };
    let ok = get_endpoint(ctx).is_some_and(|ep| ep.send_line(&line));
    Value::bool(ok).into_raw()
}

unsafe extern "C" fn native_close(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    if let Some(ep) = get_endpoint(ctx) {
        ep.close();
    }
    Value::nil().into_raw()
}

unsafe extern "C" fn native_cancel_requested(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let flag = get_endpoint(ctx).is_some_and(|ep| ep.is_cancel_requested());
    Value::bool(flag).into_raw()
}

unsafe extern "C" fn native_clear_cancel_flag(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    if let Some(ep) = get_endpoint(ctx) {
        ep.clear_cancel_flag();
    }
    Value::nil().into_raw()
}

impl HostModule for AcpModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        let acp = rgr.define_module(c"Acp");
        let std_err = ctx.standard_error_class();
        let _ = acp.define_class(c"Error", Some(std_err));

        let native = acp.define_module(c"Native");
        let ep_cls = native.define_data_class(c"Endpoint", None);
        let ep_val = ctx.wrap_data(
            ep_cls,
            EndpointHolder {
                endpoint: self.endpoint.clone(),
            },
            &ENDPOINT_DATA_TYPE,
        );
        native.define_const(c"ENDPOINT", ep_val);

        native.define_module_function(c"start_reader", native_start_reader, args::none());
        native.define_module_function(c"send_line", native_send_line, args::req(1));
        native.define_module_function(c"close", native_close, args::none());
        native.define_module_function(c"cancel_requested?", native_cancel_requested, args::none());
        native.define_module_function(c"clear_cancel_flag", native_clear_cancel_flag, args::none());

        ctx.eval_named(ACP_RB_SOURCE.as_bytes(), c"<rgr-acp>/acp.rb")?;
        Ok(())
    }
}
