//! Shared Tokio runtime + `Rgr::Loop` event loop & Fiber scheduler for `rgr`.
//!
//! Mount [`RtModule`] onto an [`rgr_mruby::Vm`] before async capability crates
//! (such as `rgr-http`, `rgr-exec`, `rgr-acp`) so all background IO tasks share
//! one Tokio executor and deliver events to one unified mruby loop.

mod event;
mod loop_state;
mod watch;

use std::sync::Arc;
use std::time::Duration;

use rgr_mruby::{Context, HostModule, RuntimeError, Value, args, drop_boxed_data, sys};

pub use crate::event::{HostEvent, TaskId};
pub use crate::loop_state::{CancelSignal, EventLoop, TaskHandle, shared_tokio};
pub use crate::watch::{
    DEFAULT_DEBOUNCE, FsEventKind, FsWatchConfig, FsWatchEvent, FsWatcher, WatchError,
    start_fs_watcher,
};

/// Embedded Ruby source for `Rgr::Loop`.
pub const LOOP_RB_SOURCE: &str = include_str!("../mrblib/loop.rb");

/// Embedded Ruby source for `Rgr::Bus` (async Pub/Sub event bus).
pub const BUS_RB_SOURCE: &str = include_str!("../mrblib/bus.rb");

/// RBS signature text for `rgr-rt` (`Rgr::Loop`).
pub const LOOP_RBS: &str = include_str!("../sig/loop.rbs");

/// RBS signature text for `Rgr::Bus`.
pub const BUS_RBS: &str = include_str!("../sig/bus.rbs");

struct LoopHolder {
    event_loop: Arc<EventLoop>,
}

impl Drop for LoopHolder {
    fn drop(&mut self) {
        self.event_loop.cancel_all();
    }
}

static LOOP_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrRtEventLoop".as_ptr(),
    dfree: Some(drop_boxed_data::<LoopHolder>),
};

/// Retrieve the [`EventLoop`] mounted on the given mruby [`Context`].
///
/// Returns `None` if [`RtModule`] has not been mounted onto this VM.
#[must_use]
pub fn event_loop(ctx: Context) -> Option<Arc<EventLoop>> {
    let native = ctx
        .module_get(c"Rgr")?
        .module_get(c"Loop")?
        .module_get(c"Native")?;
    let instance = native.const_get(c"INSTANCE")?;
    // SAFETY: `INSTANCE` is always created with `LoopHolder` and `LOOP_DATA_TYPE`.
    unsafe {
        ctx.data_mut::<LoopHolder>(instance, &LOOP_DATA_TYPE)
            .map(|holder| Arc::clone(&holder.event_loop))
    }
}

/// Rust host module mounting `Rgr::Loop`, `Rgr::CancelToken`, and the Fiber scheduler.
#[derive(Debug, Default, Clone, Copy)]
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
        native.define_module_function(c"watch", native_watch, args::arg(1, 2));
        native.define_module_function(c"active_tasks", native_active_tasks, args::none());

        ctx.eval_named(LOOP_RB_SOURCE.as_bytes(), c"<rgr-rt>/loop.rb")?;
        ctx.eval_named(BUS_RB_SOURCE.as_bytes(), c"<rgr-rt>/bus.rb")?;
        Ok(())
    }
}

fn value_as_nonneg_u64(v: Value) -> Option<u64> {
    if let Some(i) = v.as_i64() {
        return Some(u64::try_from(i).unwrap_or(0));
    }
    if let Some(f) = v.as_f64() {
        if !f.is_finite() || f <= 0.0 {
            return Some(0);
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "f is checked finite and > 0.0; clamped to u64 range"
        )]
        return Some(f.min(1.0e15) as u64);
    }
    None
}

unsafe extern "C" fn native_poll(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let timeout = match call_args.first().copied() {
        None => None,
        Some(v) if v.is_nil() => None,
        Some(v) => value_as_nonneg_u64(v).map(Duration::from_millis),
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
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let Some(task_id) = call_args
        .first()
        .and_then(|v| v.as_i64())
        .and_then(|id| (id > 0).then(|| u64::try_from(id).ok()).flatten())
    else {
        return Value::bool(false).into_raw();
    };

    let cancelled = event_loop(ctx).is_some_and(|el| el.cancel(task_id));
    Value::bool(cancelled).into_raw()
}

unsafe extern "C" fn native_timer(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let ms = call_args
        .first()
        .copied()
        .and_then(value_as_nonneg_u64)
        .unwrap_or(0);

    let Some(el) = event_loop(ctx) else {
        return Value::nil().into_raw();
    };
    let task_id = el.spawn_timer(Duration::from_millis(ms));
    ctx.int(i64::try_from(task_id).unwrap_or(i64::MAX))
        .into_raw()
}

unsafe extern "C" fn native_watch(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let Some(path_str) = call_args.first().and_then(|v| v.to_string_lossy()) else {
        ctx.raise_runtime_error(c"Rgr::Loop::Native.watch requires a String path");
    };
    let recursive = call_args.get(1).is_some_and(|v| v.is_truthy());
    let debounce = match call_args.get(2).copied() {
        None => DEFAULT_DEBOUNCE,
        Some(v) if v.is_nil() => DEFAULT_DEBOUNCE,
        Some(v) => value_as_nonneg_u64(v).map_or(DEFAULT_DEBOUNCE, Duration::from_millis),
    };

    let Some(el) = event_loop(ctx) else {
        ctx.raise_runtime_error(c"Rgr::Loop is not mounted");
    };
    let cfg = FsWatchConfig::new(path_str)
        .recursive(recursive)
        .debounce(debounce);
    match el.spawn_fs_watch(&cfg) {
        Ok(task_id) => ctx
            .int(i64::try_from(task_id).unwrap_or(i64::MAX))
            .into_raw(),
        Err(err) => ctx.raise_runtime_owned(err.to_string()),
    }
}

unsafe extern "C" fn native_active_tasks(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let count = event_loop(ctx).map_or(0, |el| el.active_count());
    ctx.int(i64::try_from(count).unwrap_or(i64::MAX)).into_raw()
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

    #[test]
    fn supports_js_style_set_timeout_set_interval_and_survives_parent_cancel() {
        let vm = Vm::new().expect("open mruby VM");
        vm.mount(&RtModule).expect("mount RtModule");

        let out = vm
            .eval(
                r#"
                Rgr::Loop.run do
                  ticks = []
                  fired_once = false

                  # Create a background interval INSIDE a short-lived cancel scope (like code_eval).
                  eval_tok = Rgr::CancelToken.new
                  Rgr::Loop.with_cancel(eval_tok) do
                    Rgr::Loop.set_interval(25, name: "bg_poll", immediate: true) do |t|
                      ticks << t.run_count
                      t.cancel! if t.run_count >= 3
                    end
                    Rgr::Loop.set_timeout(20, name: "once") do |_t|
                      fired_once = true
                    end
                  end
                  # Cancelling the parent eval scope must NOT kill detached background timers!
                  eval_tok.cancel!

                  raise "expected 2 active timers" unless Rgr::Loop.timers.length == 2

                  # Replacing a named interval cancels the previous one cleanly
                  replaced_runs = 0
                  h1 = Rgr::Loop.set_interval(200, name: "dup") { replaced_runs += 100 }
                  h2 = Rgr::Loop.set_interval(30, name: "dup") { replaced_runs += 1 }
                  raise "h1 should be cancelled by replace" if h1.active?

                  Rgr::Loop.sleep(120)
                  Rgr::Loop.clear_interval("dup")
                  raise "h2 should be inactive" if h2.active?
                  raise "expected fired_once" unless fired_once
                  raise "expected 3 interval ticks, got #{ticks.inspect}" unless ticks == [1, 2, 3]
                  raise "expected replaced_runs in 1..10, got #{replaced_runs}" unless replaced_runs >= 1 && replaced_runs < 100
                  raise "expected 0 remaining timers, got #{Rgr::Loop.timers.inspect}" unless Rgr::Loop.timers.empty?

                  "timers_ok"
                end
                "#,
            )
            .unwrap_or_else(|e| panic!("mruby timers test failed:\n{}", e.format_with_backtrace()));

        assert_eq!(out.to_string_lossy().as_deref(), Some("timers_ok"));
    }

    #[test]
    fn supports_pubsub_wildcards_error_isolation_and_cron_schedule() {
        let vm = Vm::new().expect("open mruby VM");
        vm.mount(&RtModule).expect("mount RtModule");

        let out = vm
            .eval(
                r#"
                Rgr::Bus.clear!(clear_history: true)

                # 1. CronSchedule parsing & next_time
                sched = Rgr::Loop::CronSchedule.new("30 9 * * 1-5")
                # 2026-12-10 is Thursday
                thu_early = Time.local(2026, 12, 10, 8, 15, 0)
                nxt = sched.next_time(thu_early)
                raise "bad next thu: #{nxt}" unless nxt.year == 2026 && nxt.month == 12 && nxt.day == 10 && nxt.hour == 9 && nxt.min == 30

                # Friday after 09:30 skips Sat/Sun to Monday 2026-12-14 09:30
                fri_late = Time.local(2026, 12, 11, 10, 0, 0)
                mon = sched.next_time(fri_late)
                raise "bad next mon: #{mon}" unless mon.year == 2026 && mon.month == 12 && mon.day == 14 && mon.hour == 9 && mon.min == 30

                step_sched = Rgr::Loop::CronSchedule.new("*/15 * * * *")
                t1 = step_sched.next_time(Time.local(2026, 12, 10, 10, 16, 0))
                raise "bad step cron: #{t1}" unless t1.hour == 10 && t1.min == 30

                # 2. Async Rgr::Bus Pub/Sub, wildcards, once, replace, error isolation & history
                Rgr::Loop.run do
                  ticks = []
                  all_nvda = []
                  deep_events = []
                  once_hits = []
                  bus_errors = []

                  Rgr::Bus.subscribe("nvda:tick", name: "t1") { |ev| ticks << ev.payload[:price] }
                  # Same name replaces cleanly
                  Rgr::Bus.subscribe("nvda:tick", name: "t1") { |ev| ticks << (ev.payload[:price] * 10) }
                  Rgr::Bus.subscribe("nvda:*", name: "wild") { |ev| all_nvda << ev.topic }
                  Rgr::Bus.subscribe("market:**", name: "deep") { |ev| deep_events << ev.topic }
                  Rgr::Bus.once("nvda:alert", name: "once_alert") { |ev| once_hits << ev.payload }
                  Rgr::Bus.subscribe("nvda:alert", name: "bad_sub") { |_ev| raise "sub_boom" }
                  Rgr::Bus.subscribe("bus:error", name: "err_watch") { |ev| bus_errors << ev.payload[:error] }

                  # Register a cron timer and verify it appears in Rgr::Loop.timers and clears cleanly
                  c = Rgr::Loop.cron("*/5 * * * *", name: "demo_cron") { |_t| }
                  raise "cron handle missing expr" unless c.kind == :cron && c.cron_expr == "*/5 * * * *" && c.next_run_at
                  raise "cron not in timers" unless Rgr::Loop.timers.any? { |x| x.name == "demo_cron" }
                  raise "clear_cron failed" unless Rgr::Loop.clear_cron("demo_cron")

                  Rgr::Bus.publish("nvda:tick", { price: 13 })
                  Rgr::Bus.publish("nvda:alert", "spike1")
                  Rgr::Bus.publish("nvda:alert", "spike2")
                  Rgr::Bus.publish("market:us:nvda", "deep_ok")

                  # Yield to let detached subscriber Fibers complete
                  Rgr::Loop.sleep(30)

                  raise "replace failed: #{ticks.inspect}" unless ticks == [130]
                  raise "wildcard failed: #{all_nvda.inspect}" unless all_nvda.sort == ["nvda:alert", "nvda:alert", "nvda:tick"]
                  raise "deep wildcard failed: #{deep_events.inspect}" unless deep_events == ["market:us:nvda"]
                  raise "once failed: #{once_hits.inspect}" unless once_hits == ["spike1"]
                  raise "error isolation failed: #{bus_errors.inspect}" unless bus_errors.length == 2 && bus_errors.first.include?("sub_boom")
                  raise "history filter failed" unless Rgr::Bus.history("nvda:*").length == 3

                  Rgr::Bus.clear!
                  "bus_and_cron_ok"
                end
                "#,
            )
            .unwrap_or_else(|e| panic!("bus/cron test failed:\n{}", e.format_with_backtrace()));

        assert_eq!(out.to_string_lossy().as_deref(), Some("bus_and_cron_ok"));
    }

    #[test]
    fn supports_os_native_file_watch_debounce_replace_and_cancel() {
        let tmp = std::env::temp_dir().join(format!(
            "rgr_rt_watch_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).expect("create temp watch dir");
        let watched_dir = tmp.join("nested_target");

        let vm = Vm::new().expect("open mruby VM");
        vm.mount(&RtModule).expect("mount RtModule");

        let writer_target = watched_dir.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            std::fs::create_dir_all(&writer_target).expect("create nested target");
            std::fs::write(writer_target.join("alpha.txt"), "v1").expect("write alpha v1");
            std::thread::sleep(Duration::from_millis(120));
            std::fs::write(writer_target.join("alpha.txt"), "v2").expect("write alpha v2");
        });

        let escaped = watched_dir
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let script = format!(
            r#"
            Rgr::Bus.clear!(clear_history: true)
            Rgr::Loop.run do
              target = "{escaped}"
              seen = []
              watch_errs = []
              Rgr::Bus.subscribe("watch:error", name: "we") {{ |ev| watch_errs << ev.payload[:error] }}

              h1 = Rgr::Loop.watch(target, recursive: true, debounce_ms: 40, name: "demo") {{ |_ev| }}
              h2 = Rgr::Loop.watch(target, recursive: true, debounce_ms: 40, name: "demo") do |ev, handle|
                seen << [ev[:kind], ev[:paths]]
                raise "watch_cb_boom" if handle.run_count == 1
              end
              raise "h1 should be replaced" if h1.active?
              raise "expected 1 watcher" unless Rgr::Loop.watchers.length == 1

              # Wait up to 2s for at least 2 debounced batches (create + modify)
              40.times do
                break if seen.length >= 2
                Rgr::Loop.sleep(50)
              end

              raise "expected >= 2 watch events, got #{{seen.inspect}}" unless seen.length >= 2
              raise "expected watch:error isolation, got #{{watch_errs.inspect}}" unless watch_errs.any? {{ |m| m.include?("watch_cb_boom") }}
              raise "expected clear_watch true" unless Rgr::Loop.clear_watch("demo")
              raise "h2 should be inactive" if h2.active?
              raise "expected 0 watchers" unless Rgr::Loop.watchers.empty?

              Rgr::Bus.clear!
              "watch_ok"
            end
            "#
        );

        let out = vm
            .eval(&script)
            .unwrap_or_else(|e| panic!("mruby watch test failed:\n{}", e.format_with_backtrace()));
        writer.join().expect("writer thread finished");
        let _ = std::fs::remove_dir_all(&tmp);

        assert_eq!(out.to_string_lossy().as_deref(), Some("watch_ok"));
    }
}
