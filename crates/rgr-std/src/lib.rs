//! Minimal starter Rust host module bound into the embedded mruby VM.
//!
//! Use this crate as the template for future native capability crates
//! (e.g. `rgr-http`, `rgr-tui`, `rgr-fs`). Each crate implements
//! [`rgr_mruby::HostModule`] and is mounted by the Rust host in `crates/rgr`.

use rgr_mruby::{Context, HostModule, RuntimeError, Value, args, sys};

/// Standard `Rgr` host module exposed to embedded mruby scripts.
pub struct StdModule;

unsafe extern "C" fn kernel_version(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    let ctx = unsafe { Context::from_raw(mrb) };
    ctx.str(rgr_core::VERSION).into_raw()
}

unsafe extern "C" fn log_info(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    let ctx = unsafe { Context::from_raw(mrb) };
    let args = ctx.args();
    if let Some(&msg_val) = args.first() {
        let msg = ctx.value_to_string(msg_val);
        eprintln!("[rgr] {msg}");
    }
    Value::nil().into_raw()
}

impl HostModule for StdModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        rgr.define_const(c"VERSION", ctx.str(rgr_core::VERSION));
        rgr.define_module_function(c"version", kernel_version, args::none());
        rgr.define_module_function(c"log", log_info, args::req(1));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgr_mruby::Vm;

    #[test]
    fn mounts_rgr_host_module() {
        let vm = Vm::new().expect("open mruby VM");
        vm.mount(&StdModule).expect("mount StdModule");

        let version = vm.eval("Rgr::VERSION").expect("read Rgr::VERSION");
        assert_eq!(version.to_string_lossy().as_deref(), Some(rgr_core::VERSION));

        let fn_version = vm.eval("Rgr.version").expect("call Rgr.version");
        assert_eq!(
            fn_version.to_string_lossy().as_deref(),
            Some(rgr_core::VERSION)
        );
    }
}
