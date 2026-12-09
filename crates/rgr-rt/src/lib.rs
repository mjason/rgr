//! Shared Tokio runtime + `Rgr::Loop` event loop & Fiber scheduler for `rgr`.
//!
//! Mount [`RtModule`] onto an [`rgr_mruby::Vm`] before async capability crates
//! (such as `rgr-http`, future `rgr-exec`, `rgr-tui`) so all background IO
//! tasks share one Tokio executor and deliver events to one unified mruby loop.

mod event;
mod loop_state;

use std::sync::Arc;
use std::time::Duration;

use rgr_mruby::{Context, HostModule, RuntimeError, Value, args, drop_boxed_data, sys};

pub use crate::event::{HostEvent, TaskId};
pub use crate::loop_state::{CancelSignal, EventLoop, TaskHandle, shared_tokio};

const LOOP_RB_SOURCE: &str = include_str!("../mrblib/loop.rb");

/// RBS signature text for `rgr-rt`.
pub const LOOP_RBS: &str = include_str!("../sig/loop.rbs");

struct LoopHolder {
    event_loop: Arc<EventLoop>,
}

static LOOP_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrRtEventLoop".as_ptr(),
    dfree: Some(drop_boxed_data::<LoopHolder>),
};

/// Retrieve the [`EventLoop`] mounted on the given mruby [`Context`].
///
/// Returns `None` if [`RtModule`] has not been mounted onto this VM.
pub fn event_loop(ctx: Context) -> Option<Arc<EventLoop>> {
    let rgr = ctx.module_get(c"Rgr");
    let loop_mod = rgr.module_get(c"Loop");
    let native = loop_mod.module_get(c"Native");
    let instance = native.const_get(c"INSTANCE")?;
    unsafe {
        ctx.data_mut::<LoopHolder>(instance, &LOOP_DATA_TYPE)
            .map(|holder| Arc::clone(&holder.event_loop))
    }
}

/// Rust host module mounting `Rgr::Loop`, `Rgr::CancelToken`, and the Fiber scheduler.
pub struct RtModule;

impl HostModule for RtModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        let loop_mod = rgr.define_module(c"Loop");
        let native = loop_mod.define_module(c"Native");
        let handle_cls = native.define_data_class(c"Handle", None);

        let holder = LoopHolder {
            event_loop: EventLoop::new(),
        };
        let instance = ctx.wrap_data(handle_cls, holder, &LOOP_DATA_TYPE);
        native.define_const(c"INSTANCE", instance);

        native.define_module_function(c"poll", native_poll, args::opt(1));
        native.define_module_function(c"cancel", native_cancel, args::req(1));
        native.define_module_function(c"timer", native_timer, args::req(1));
        native.define_module_function(c"active_tasks", native_active_tasks, args::none());

        ctx.eval_named(LOOP_RB_SOURCE.as_bytes(), c"<rgr-rt>/loop.rb")?;
        Ok(())
    }
}

unsafe extern "C" fn native_poll(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let timeout = match call_args.first().copied() {
        None => None,
        Some(v) if v.is_nil() => None,
        Some(v) => {
            let ms = v
                .as_i64()
                .map(|i| i.max(0) as u64)
                .or_else(|| v.as_f64().map(|f| f.max(0.0) as u64));
            ms.map(Duration::from_millis)
        }
    };

    let Some(el) = event_loop(ctx) else {
        return Value::nil().into_raw();
    };

    match el.poll(timeout) {
        Some(ev) => event::event_to_mrb(ctx, ev).into_raw(),
        None => Value::nil().into_raw(),
    }
}

unsafe extern "C" fn native_cancel(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let Some(task_id) = call_args
        .first()
        .and_then(|v| v.as_i64())
        .filter(|&id| id > 0)
        .map(|id| id as u64)
    else {
        return Value::bool(false).into_raw();
    };

    let cancelled = event_loop(ctx).map(|el| el.cancel(task_id)).unwrap_or(false);
    Value::bool(cancelled).into_raw()
}

unsafe extern "C" fn native_timer(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let ms = call_args
        .first()
        .and_then(|v| {
            v.as_i64()
                .map(|i| i.max(0) as u64)
                .or_else(|| v.as_f64().map(|f| f.max(0.0) as u64))
        })
        .unwrap_or(0);

    let Some(el) = event_loop(ctx) else {
        return Value::nil().into_raw();
    };
    let task_id = el.spawn_timer(Duration::from_millis(ms));
    ctx.int(task_id as i64).into_raw()
}

unsafe extern "C" fn native_active_tasks(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    let ctx = unsafe { Context::from_raw(mrb) };
    let count = event_loop(ctx).map(|el| el.active_count()).unwrap_or(0);
    ctx.int(count as i64).into_raw()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgr_mruby::Vm;

    #[test]
    fn runs_concurrent_timers_and_with_timeout() {
        let vm = Vm::new().expect("open mruby VM");
        vm.mount(&RtModule).expect("mount RtModule");

        let out = vm
            .eval(
                r#"
                Rgr::Loop.run do
                  order = []
                  t1 = Rgr::Loop.spawn do
                    Rgr::Loop.sleep(40)
                    order << :slow
                    "slow"
                  end
                  t2 = Rgr::Loop.spawn do
                    Rgr::Loop.sleep(10)
                    order << :fast
                    "fast"
                  end
                  results = Rgr::Loop.await_all([t1, t2])
                  raise "bad results: #{results.inspect}" unless results == ["slow", "fast"]
                  raise "bad order: #{order.inspect}" unless order == [:fast, :slow]

                  timed_out = false
                  begin
                    Rgr::Loop.with_timeout(20) do |cancel|
                      tid = Rgr::Loop::Native.timer(200)
                      cancel.watch(tid)
                      Rgr::Loop.next_event(tid)
                    end
                  rescue Rgr::Loop::TimeoutError
                    timed_out = true
                  end
                  raise "expected TimeoutError" unless timed_out
                  "rt_ok"
                end
                "#,
            )
            .unwrap_or_else(|e| panic!("mruby rt test failed:\n{}", e.format_with_backtrace()));

        assert_eq!(out.to_string_lossy().as_deref(), Some("rt_ok"));
    }
}
