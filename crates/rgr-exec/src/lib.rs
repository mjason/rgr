//! Async subprocess & command execution module for `rgr` (`Rgr::Exec`).
//!
//! Mount [`ExecModule`] after `rgr_rt::RtModule` to give mruby scripts
//! cancellable, process-group-isolated `Rgr::Exec.run` and streaming
//! `Rgr::Exec.spawn`.

mod process;

use rgr_mruby::{Context, HostModule, RuntimeError, args};

use crate::process::{define_stdin_class, native_run_sync, native_spawn_async};

/// Embedded Ruby source for `Rgr::Exec`.
pub const EXEC_RB_SOURCE: &str = include_str!("../mrblib/exec.rb");

/// RBS signature text for `rgr-exec`.
pub const EXEC_RBS: &str = include_str!("../sig/exec.rbs");

/// Rust host module mounting `Rgr::Exec` into an embedded mruby VM.
#[derive(Debug, Default, Clone, Copy)]
pub struct ExecModule;

impl HostModule for ExecModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        let exec_mod = rgr.define_module(c"Exec");
        let std_err = ctx.standard_error_class();
        let _ = exec_mod.define_class(c"Error", Some(std_err));

        let native = exec_mod.define_module(c"Native");
        native.define_module_function(c"spawn_async", native_spawn_async, args::arg(1, 1));
        native.define_module_function(c"run_sync", native_run_sync, args::req(1));
        let _ = define_stdin_class(native);

        ctx.eval_named(EXEC_RB_SOURCE.as_bytes(), c"<rgr-exec>/exec.rb")?;
        Ok(())
    }
}
