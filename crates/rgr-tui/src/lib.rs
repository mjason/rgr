//! Declarative `ratatui` TUI host module (`Rgr::Tui`) for embedded mruby.
//!
//! Mount [`TuiModule`] onto a TUI mruby VM so `scripts/tui.rb` can render
//! declarative Hash trees at 60fps and receive keyboard/paste/resize/mouse
//! events on its `Rgr::Loop`.

mod render;
mod session;
mod tree;

use rgr_mruby::{Context, HostModule, RuntimeError, Value, args, drop_boxed_data, sys};
use unicode_width::UnicodeWidthStr;

pub use crate::session::{HeadlessInput, TuiSession};
pub use crate::tree::UiNode;

const TUI_RB_SOURCE: &str = include_str!("../mrblib/tui.rb");

/// RBS signature text for `rgr-tui`.
pub const TUI_RBS: &str = include_str!("../sig/tui.rbs");

struct SessionHolder {
    session: TuiSession,
}

static SESSION_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrTuiSession".as_ptr(),
    dfree: Some(drop_boxed_data::<SessionHolder>),
};

/// Rust host module mounting `Rgr::Tui` onto an embedded mruby VM.
#[derive(Debug, Clone)]
pub struct TuiModule {
    session: TuiSession,
}

impl TuiModule {
    #[must_use]
    pub const fn new(session: TuiSession) -> Self {
        Self { session }
    }
}

fn get_session(ctx: Context) -> Option<TuiSession> {
    let rgr = ctx.module_get(c"Rgr");
    let tui = rgr.module_get(c"Tui");
    let native = tui.module_get(c"Native");
    let inst = native.const_get(c"SESSION")?;
    // SAFETY: `SESSION` is always allocated with `SessionHolder` and `SESSION_DATA_TYPE`.
    unsafe {
        ctx.data_mut::<SessionHolder>(inst, &SESSION_DATA_TYPE)
            .map(|h| h.session.clone())
    }
}

fn raise_tui_error(ctx: Context, msg: String) -> ! {
    let rgr = ctx.module_get(c"Rgr");
    let tui = rgr.module_get(c"Tui");
    let err_cls = tui.class_get(c"Error");
    ctx.raise_owned(err_cls, msg)
}

fn render_impl(ctx: Context) -> Result<(), String> {
    let session = get_session(ctx).ok_or_else(|| "TuiModule is not mounted".to_owned())?;
    let call_args = ctx.args();
    let tree_val = *call_args
        .first()
        .ok_or_else(|| "Rgr::Tui.render expects a node Hash".to_owned())?;
    let node = tree::parse_node(ctx, tree_val)?;
    session.render(&node)
}

unsafe extern "C" fn native_render(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match render_impl(ctx) {
        Ok(()) => Value::nil().into_raw(),
        Err(msg) => raise_tui_error(ctx, msg),
    }
}

unsafe extern "C" fn native_size(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let (cols, rows) = get_session(ctx).map_or((0, 0), |s| s.size());
    let ary = ctx.new_array(2);
    ctx.array_push(ary, ctx.int(i64::from(cols)));
    ctx.array_push(ary, ctx.int(i64::from(rows)));
    ary.into_raw()
}

unsafe extern "C" fn native_display_width(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let width = call_args
        .first()
        .and_then(|v| v.to_string_lossy())
        .map_or(0, |s| s.width());
    ctx.int(i64::try_from(width).unwrap_or(i64::MAX)).into_raw()
}

fn start_events_impl(ctx: Context) -> Result<Value, String> {
    let session = get_session(ctx).ok_or_else(|| "TuiModule is not mounted".to_owned())?;
    let event_loop = rgr_rt::event_loop(ctx)
        .ok_or_else(|| "RtModule is not mounted; mount rgr_rt::RtModule first".to_owned())?;
    let tid = session.start_event_reader(&event_loop);
    Ok(ctx.int(i64::try_from(tid).unwrap_or(i64::MAX)))
}

unsafe extern "C" fn native_start_events(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match start_events_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err(msg) => raise_tui_error(ctx, msg),
    }
}

unsafe extern "C" fn native_close(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    if let Some(session) = get_session(ctx) {
        session.close();
    }
    Value::nil().into_raw()
}

impl HostModule for TuiModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        let tui = rgr.define_module(c"Tui");
        let std_err = ctx.standard_error_class();
        let _ = tui.define_class(c"Error", Some(std_err));

        let native = tui.define_module(c"Native");
        let session_cls = native.define_data_class(c"Session", None);
        let session_val = ctx.wrap_data(
            session_cls,
            SessionHolder {
                session: self.session.clone(),
            },
            &SESSION_DATA_TYPE,
        );
        native.define_const(c"SESSION", session_val);

        native.define_module_function(c"render", native_render, args::req(1));
        native.define_module_function(c"size", native_size, args::none());
        native.define_module_function(c"display_width", native_display_width, args::req(1));
        native.define_module_function(c"start_events", native_start_events, args::none());
        native.define_module_function(c"close", native_close, args::none());

        ctx.eval_named(TUI_RB_SOURCE.as_bytes(), c"<rgr-tui>/tui.rb")?;
        Ok(())
    }
}
