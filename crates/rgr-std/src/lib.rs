//! Standard host module for `rgr`:
//! - `Rgr::VERSION`, `Rgr.version`, `Rgr.log`
//! - Top-level `JSON` (`JSON.parse`, `JSON.generate`, `JSON.pretty_generate`)
//! - `Kernel#require`, `Kernel#require_relative`, `Kernel#load` (`$LOAD_PATH`, `$LOADED_FEATURES`)
//! - `Rgr::Docs` in-memory RBS documentation registry (`list`, `read`, `search`, `export_to`)
//! - `Rgr.capture_output { ... }` for safe `code_eval` stdout capture
//! - `Rgr.with_eval_guard(timeout_ms:, max_steps:) { ... }` bytecode infinite-loop protection
//! - `Rgr::Host` (`reboot!`, `restored_state`, `boot_count`, `last_boot_error`)

mod host;
mod json;
mod stdlib;

use std::ffi::CString;
use std::fs;
use std::path::Path;

use rgr_mruby::{
    Context, EvalRawError, HostModule, RuntimeError, Value, args, drop_boxed_data, sys,
};

pub use crate::host::{BootFailure, HostBridge, RebootRequest};
pub use crate::json::{json_to_mrb, mrb_to_json};

const STD_RB_SOURCE: &str = include_str!("../mrblib/std.rb");
const STDLIB_COMPAT_RB_SOURCE: &str = include_str!("../mrblib/stdlib_compat.rb");

/// RBS signature text for `rgr-std`.
pub const STD_RBS: &str = include_str!("../sig/std.rbs");
/// RBS signature text for standard Ruby compatibility libraries in `rgr-std`.
pub const STDLIB_RBS: &str = include_str!("../sig/stdlib.rbs");

struct BridgeHolder {
    bridge: HostBridge,
}

static BRIDGE_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrStdHostBridge".as_ptr(),
    dfree: Some(drop_boxed_data::<BridgeHolder>),
};

/// Evaluate an entry script through `Rgr::Loader` so `require_relative`
/// resolves relative to the entry script and Ruby exceptions preserve their
/// original class and backtrace.
///
/// # Errors
/// Returns [`RuntimeError`] if loading or executing the script raises an exception.
pub fn run_entry_file(ctx: Context, path: &Path) -> Result<Value, RuntimeError> {
    let display = path.display().to_string();
    let escaped = serde_json::to_string(&display).unwrap_or_else(|_| "\"\"".to_owned());
    let code = format!("Rgr::Loader.load_file({escaped})");
    ctx.eval_named(code.as_bytes(), c"<rgr-host>")
}

/// Load a feature through `Rgr::Loader.require_file` (used for CLI `-r`).
///
/// # Errors
/// Returns [`RuntimeError`] if the feature cannot be found or raises while loading.
pub fn require_feature(ctx: Context, feature: &str) -> Result<Value, RuntimeError> {
    let escaped = serde_json::to_string(feature).unwrap_or_else(|_| "\"\"".to_owned());
    let code = format!("Rgr::Loader.require_file({escaped})");
    ctx.eval_named(code.as_bytes(), c"<rgr-host>")
}

/// Prepend directories onto Ruby's `$LOAD_PATH` without clobbering existing entries.
///
/// # Errors
/// Returns [`RuntimeError`] if updating `$LOAD_PATH` fails.
pub fn prepend_load_paths(ctx: Context, dirs: &[String]) -> Result<(), RuntimeError> {
    if dirs.is_empty() {
        return Ok(());
    }
    let escaped = serde_json::to_string(dirs).unwrap_or_else(|_| "[]".to_owned());
    let code = format!("$LOAD_PATH.unshift(*{escaped})");
    ctx.eval_named(code.as_bytes(), c"<rgr-host>")?;
    Ok(())
}

/// Register an `.rbs` signature document into `Rgr::Docs` on the given VM.
///
/// # Errors
/// Returns [`RuntimeError`] if `StdModule` has not been mounted on this VM.
pub fn register_doc(ctx: Context, name: &str, rbs: &str) -> Result<(), RuntimeError> {
    let map = ctx
        .module_get(c"Rgr")
        .and_then(|rgr| rgr.module_get(c"Docs"))
        .and_then(|docs| docs.const_get(c"REGISTRY"))
        .ok_or_else(|| RuntimeError::Ruby {
            message: "Rgr::Docs::REGISTRY not initialized (mount StdModule first)".to_owned(),
            backtrace: Vec::new(),
        })?;
    ctx.hash_set(map, ctx.str(name), ctx.str(rbs));
    Ok(())
}

/// Register an embedded Ruby source module into `Rgr::Source` on the given VM.
///
/// # Errors
/// Returns [`RuntimeError`] if `StdModule` has not been mounted on this VM.
pub fn register_source(ctx: Context, name: &str, ruby_source: &str) -> Result<(), RuntimeError> {
    let map = ctx
        .module_get(c"Rgr")
        .and_then(|rgr| rgr.module_get(c"Source"))
        .and_then(|source| source.const_get(c"REGISTRY"))
        .ok_or_else(|| RuntimeError::Ruby {
            message: "Rgr::Source::REGISTRY not initialized (mount StdModule first)".to_owned(),
            backtrace: Vec::new(),
        })?;
    ctx.hash_set(map, ctx.str(name), ctx.str(ruby_source));
    Ok(())
}

/// Standard `Rgr` host module exposed to embedded mruby scripts.
#[derive(Debug, Clone, Default)]
pub struct StdModule {
    bridge: HostBridge,
}

impl StdModule {
    #[must_use]
    pub const fn new(bridge: HostBridge) -> Self {
        Self { bridge }
    }
}

fn get_bridge(ctx: Context) -> Option<HostBridge> {
    let native = ctx.module_get(c"Rgr")?.module_get(c"Native")?;
    let inst = native.const_get(c"HOST_BRIDGE")?;
    // SAFETY: `HOST_BRIDGE` is always allocated with `BridgeHolder` and `BRIDGE_DATA_TYPE`.
    unsafe {
        ctx.data_mut::<BridgeHolder>(inst, &BRIDGE_DATA_TYPE)
            .map(|h| h.bridge.clone())
    }
}

unsafe extern "C" fn kernel_version(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    ctx.str(rgr_core::VERSION).into_raw()
}

unsafe extern "C" fn log_info(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    if let Some(&msg_val) = call_args.first() {
        let msg = ctx.value_to_string(msg_val);
        eprintln!("[rgr] {msg}");
    }
    Value::nil().into_raw()
}

unsafe extern "C" fn native_canonical_path(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let Some(path_str) = call_args.first().and_then(|v| v.to_string_lossy()) else {
        return Value::nil().into_raw();
    };
    match fs::canonicalize(Path::new(&path_str)) {
        Ok(canon) => ctx.str(&canon.to_string_lossy()).into_raw(),
        Err(_) => Value::nil().into_raw(),
    }
}

enum EvalFileOutcome {
    Ok(Value),
    RubyExc(Value),
    Err(String),
}

fn eval_file_impl(ctx: Context) -> EvalFileOutcome {
    let call_args = ctx.args();
    let Some(path_str) = call_args.first().and_then(|v| v.to_string_lossy()) else {
        return EvalFileOutcome::Err("eval_file expects a path String".to_owned());
    };
    let source = match fs::read(&path_str) {
        Ok(b) => b,
        Err(e) => return EvalFileOutcome::Err(format!("cannot load `{path_str}`: {e}")),
    };
    let Ok(c_name) = CString::new(path_str.as_str()) else {
        return EvalFileOutcome::Err(format!("invalid filename `{path_str}`"));
    };

    match ctx.eval_named_raw_exc(&source, &c_name) {
        Ok(val) => EvalFileOutcome::Ok(val),
        Err(EvalRawError::RubyException(exc)) => EvalFileOutcome::RubyExc(exc),
        Err(EvalRawError::Runtime(err)) => EvalFileOutcome::Err(err.to_string()),
        Err(_) => EvalFileOutcome::Err("unexpected mruby eval error".to_owned()),
    }
}

unsafe extern "C" fn native_eval_file(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match eval_file_impl(ctx) {
        EvalFileOutcome::Ok(val) => val.into_raw(),
        EvalFileOutcome::RubyExc(exc) => ctx.raise_value(exc),
        EvalFileOutcome::Err(msg) => ctx.raise_runtime_owned(msg),
    }
}

unsafe extern "C" fn native_mkdir_p(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let Some(path_str) = call_args.first().and_then(|v| v.to_string_lossy()) else {
        return Value::bool(false).into_raw();
    };
    let ok = fs::create_dir_all(&path_str).is_ok();
    Value::bool(ok).into_raw()
}

unsafe extern "C" fn native_arm_eval_guard(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let call_args = ctx.args();
    let timeout_ms = call_args
        .first()
        .and_then(|v| v.as_i64())
        .and_then(|n| (n > 0).then(|| u64::try_from(n).ok()).flatten());
    let max_steps = call_args
        .get(1)
        .and_then(|v| v.as_i64())
        .and_then(|n| (n > 0).then(|| u64::try_from(n).ok()).flatten());
    ctx.arm_eval_guard(timeout_ms, max_steps);
    Value::nil().into_raw()
}

unsafe extern "C" fn native_disarm_eval_guard(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    ctx.disarm_eval_guard();
    Value::nil().into_raw()
}

unsafe extern "C" fn native_pause_eval_guard(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    Value::bool(ctx.pause_eval_guard()).into_raw()
}

unsafe extern "C" fn native_resume_eval_guard(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    ctx.resume_eval_guard();
    Value::nil().into_raw()
}

fn host_request_reboot_impl(ctx: Context) -> Result<(), String> {
    let bridge = get_bridge(ctx).ok_or_else(|| "host bridge not initialized".to_owned())?;
    let call_args = ctx.args();
    let entry = call_args
        .first()
        .and_then(|v| v.to_string_lossy())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from);
    let state_val = call_args.get(1).copied().unwrap_or_else(Value::nil);
    let state_json = mrb_to_json(ctx, state_val)?;
    bridge.request_reboot(RebootRequest {
        entry,
        state: state_json,
    });
    Ok(())
}

unsafe extern "C" fn native_host_request_reboot(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match host_request_reboot_impl(ctx) {
        Ok(()) => Value::bool(true).into_raw(),
        Err(msg) => ctx.raise_runtime_owned(msg),
    }
}

unsafe extern "C" fn native_host_restored_state(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match get_bridge(ctx).and_then(|b| b.restored_state()) {
        Some(json_val) => json_to_mrb(ctx, &json_val).into_raw(),
        None => Value::nil().into_raw(),
    }
}

unsafe extern "C" fn native_host_boot_count(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let count = get_bridge(ctx).map_or(1, |b| b.boot_count());
    ctx.int(i64::try_from(count).unwrap_or(i64::MAX)).into_raw()
}

unsafe extern "C" fn native_host_last_boot_error(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let Some(failure) = get_bridge(ctx).and_then(|b| b.last_boot_error()) else {
        return Value::nil().into_raw();
    };
    let h = ctx.new_hash(3);
    ctx.hash_set(h, ctx.symbol(c"entry"), ctx.str(&failure.entry));
    ctx.hash_set(h, ctx.symbol(c"error"), ctx.str(&failure.error));
    let bt = ctx.new_array(failure.backtrace.len());
    for frame in &failure.backtrace {
        ctx.array_push(bt, ctx.str(frame));
    }
    ctx.hash_set(h, ctx.symbol(c"backtrace"), bt);
    h.into_raw()
}

impl HostModule for StdModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let _ = json::define_json_module(ctx);

        let rgr = ctx.define_module(c"Rgr");
        rgr.define_const(c"VERSION", ctx.str(rgr_core::VERSION));
        rgr.define_module_function(c"version", kernel_version, args::none());
        rgr.define_module_function(c"log", log_info, args::req(1));

        let native = rgr.define_module(c"Native");
        let bridge_cls = native.define_data_class(c"HostBridge", None);
        let bridge_val = ctx.wrap_data(
            bridge_cls,
            BridgeHolder {
                bridge: self.bridge.clone(),
            },
            &BRIDGE_DATA_TYPE,
        );
        native.define_const(c"HOST_BRIDGE", bridge_val);

        native.define_module_function(c"canonical_path", native_canonical_path, args::req(1));
        native.define_module_function(c"eval_file", native_eval_file, args::req(1));
        native.define_module_function(c"mkdir_p", native_mkdir_p, args::req(1));
        native.define_module_function(c"arm_eval_guard", native_arm_eval_guard, args::arg(0, 2));
        native.define_module_function(c"disarm_eval_guard", native_disarm_eval_guard, args::none());
        native.define_module_function(c"pause_eval_guard", native_pause_eval_guard, args::none());
        native.define_module_function(c"resume_eval_guard", native_resume_eval_guard, args::none());
        native.define_module_function(
            c"host_request_reboot",
            native_host_request_reboot,
            args::arg(0, 2),
        );
        native.define_module_function(
            c"host_restored_state",
            native_host_restored_state,
            args::none(),
        );
        native.define_module_function(c"host_boot_count", native_host_boot_count, args::none());
        native.define_module_function(
            c"host_last_boot_error",
            native_host_last_boot_error,
            args::none(),
        );
        stdlib::mount_native_helpers(native);

        let docs = rgr.define_module(c"Docs");
        let registry = ctx.new_hash(8);
        docs.define_const(c"REGISTRY", registry);

        let source = rgr.define_module(c"Source");
        let source_registry = ctx.new_hash(16);
        source.define_const(c"REGISTRY", source_registry);

        ctx.eval_named(STD_RB_SOURCE.as_bytes(), c"<rgr-std>/std.rb")?;
        ctx.eval_named(
            STDLIB_COMPAT_RB_SOURCE.as_bytes(),
            c"<rgr-std>/stdlib_compat.rb",
        )?;
        register_doc(ctx, "std", STD_RBS)?;
        register_doc(ctx, "stdlib", STDLIB_RBS)?;
        register_source(ctx, "std", STD_RB_SOURCE)?;
        register_source(ctx, "stdlib_compat", STDLIB_COMPAT_RB_SOURCE)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgr_mruby::Vm;

    #[test]
    fn mounts_std_json_docs_capture_and_eval_guard() {
        let bridge = HostBridge::new();
        bridge.begin_boot();
        bridge.set_restored_state(Some(serde_json::json!({ "turn": 3, "topic": "mruby" })));

        let vm = Vm::new().expect("open mruby VM");
        vm.mount(&StdModule::new(bridge.clone()))
            .expect("mount StdModule");

        let out = vm
            .eval(
                r#"
                raise "bad version" unless Rgr::VERSION == Rgr.version

                # JSON roundtrip
                s = JSON.generate({ a: 1, b: ["x", true, nil] })
                parsed = JSON.parse(s)
                raise "bad json" unless parsed["a"] == 1 && parsed["b"] == ["x", true, nil]

                # Rgr::Docs
                raise "missing std rbs" unless Rgr::Docs.list.include?("std")
                hits = Rgr::Docs.search("capture_output")
                raise "docs search failed" if hits.empty?

                # Rgr::Source
                raise "missing std source" unless Rgr::Source.list.include?("std")
                src_hits = Rgr::Source.search("def self.with_eval_guard")
                raise "source search failed" if src_hits.empty?
                ms = Rgr::Source.method_source("Rgr.with_eval_guard")
                raise "method_source failed: #{ms.inspect}" unless ms && ms[:name] == "std" && ms[:source].include?("arm_eval_guard")
                ms2 = Rgr::Source.method_source("Rgr::Docs.search")
                raise "singleton method_source failed: #{ms2.inspect}" unless ms2 && ms2[:source].include?("def search")
                slice = Rgr::Source.read("std", start_line: 1, end_line: 3, numbered: true)
                raise "numbered read failed: #{slice.inspect}" unless slice && slice.include?("1:")

                # Rgr.capture_output
                res, stdout = Rgr.capture_output do
                  puts "hello"
                  print "world"
                  42
                end
                raise "bad capture: #{res.inspect} / #{stdout.inspect}" unless res == 42 && stdout == "hello\nworld"

                # Rgr.with_eval_guard stops infinite loop!
                stopped = false
                begin
                  Rgr.with_eval_guard(max_steps: 5000) do
                    while true
                    end
                  end
                rescue Rgr::EvalStepLimitError
                  stopped = true
                end
                raise "eval guard failed to stop loop" unless stopped

                # Rgr::Host restored state + reboot signal
                st = Rgr::Host.restored_state
                raise "bad restored_state" unless st["turn"] == 3 && st["topic"] == "mruby"
                raise "bad boot_count" unless Rgr::Host.boot_count == 1

                reboot_caught = false
                begin
                  Rgr::Host.reboot!(entry: "scripts/next.rb", state: { turn: 4 })
                rescue Rgr::Host::RebootSignal
                  reboot_caught = true
                end
                raise "expected RebootSignal" unless reboot_caught

                "std_ok"
                "#,
            )
            .unwrap_or_else(|e| panic!("std test failed:\n{}", e.format_with_backtrace()));

        assert_eq!(out.to_string_lossy().as_deref(), Some("std_ok"));
        let req = bridge
            .take_reboot_request()
            .expect("reboot request recorded");
        assert_eq!(
            req.entry.as_deref(),
            Some(std::path::Path::new("scripts/next.rb"))
        );
        assert_eq!(req.state, serde_json::json!({ "turn": 4 }));
    }
}
