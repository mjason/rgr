//! Embedded Rails-style `Rgr::Agent::Base` RSI kernel mounted into the mruby VM
//! and registered into `Rgr::Source` + `Rgr::Docs`.

use std::ffi::CStr;
use std::path::Path;

use rgr_mruby::{Context, HostModule, RuntimeError, Value, args, sys};
use rgr_std::{register_doc, register_source};

use crate::config;

/// RBS API signatures for `Rgr::Agent` and `Rgr::Agent::Base`.
pub(crate) const AGENT_RBS: &str = include_str!("../sig/agent.rbs");

/// Minimal fallback entry used if a project's `.rgr/agent.rb` fails on cold boot
/// with no previous working backup to roll back to.
pub(crate) const FALLBACK_ENTRY: &str = "Rgr::Agent.load_patches!\nRgr::Agent::Base.run!\n";

struct EmbeddedModule {
    source_name: &'static str,
    eval_name: &'static CStr,
    source: &'static str,
}

const AGENT_MODULES: &[EmbeddedModule] = &[
    EmbeddedModule {
        source_name: "agent/config",
        eval_name: c"<rgr-agent>/config.rb",
        source: include_str!("../mrblib/agent/config.rb"),
    },
    EmbeddedModule {
        source_name: "agent/shell_env",
        eval_name: c"<rgr-agent>/shell_env.rb",
        source: include_str!("../mrblib/agent/shell_env.rb"),
    },
    EmbeddedModule {
        source_name: "agent/memory",
        eval_name: c"<rgr-agent>/memory.rb",
        source: include_str!("../mrblib/agent/memory.rb"),
    },
    EmbeddedModule {
        source_name: "agent/deepseek",
        eval_name: c"<rgr-agent>/deepseek.rb",
        source: include_str!("../mrblib/agent/deepseek.rb"),
    },
    EmbeddedModule {
        source_name: "agent/prompt",
        eval_name: c"<rgr-agent>/prompt.rb",
        source: include_str!("../mrblib/agent/prompt.rb"),
    },
    EmbeddedModule {
        source_name: "agent/session",
        eval_name: c"<rgr-agent>/session.rb",
        source: include_str!("../mrblib/agent/session.rb"),
    },
    EmbeddedModule {
        source_name: "agent/ui",
        eval_name: c"<rgr-agent>/ui.rb",
        source: include_str!("../mrblib/agent/ui.rb"),
    },
    EmbeddedModule {
        source_name: "agent/base",
        eval_name: c"<rgr-agent>/base.rb",
        source: include_str!("../mrblib/agent/base.rb"),
    },
];

/// Register all embedded `agent/*` Ruby sources into `Rgr::Source` without
/// evaluating `Rgr::Agent::Base` (used by isolated `code_eval` Sandbox VMs).
pub(crate) fn register_agent_sources(ctx: Context) -> Result<(), RuntimeError> {
    for module in AGENT_MODULES {
        register_source(ctx, module.source_name, module.source)?;
    }
    Ok(())
}

/// Rust host module mounting the built-in `Rgr::Agent` kernel into an embedded
/// mruby VM and exposing every kernel file via `Rgr::Source`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct AgentKernelModule;

unsafe extern "C" fn native_global_config_dir(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match config::global_config_dir() {
        Some(path) => ctx.str(&path.to_string_lossy()).into_raw(),
        None => Value::nil().into_raw(),
    }
}

unsafe extern "C" fn native_load_dotenv_json(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = {
        let call_args = ctx.args();
        let Some(path) = call_args.first().and_then(|v| v.to_string_lossy()) else {
            return Value::nil().into_raw();
        };
        config::load_dotenv_as_json(Path::new(&path))
    };
    match res {
        Ok(Some(json)) => ctx.str(&json).into_raw(),
        Ok(None) => Value::nil().into_raw(),
        Err(err) => ctx.raise_runtime_owned(err),
    }
}

unsafe extern "C" fn native_load_toml_json(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = {
        let call_args = ctx.args();
        let Some(path) = call_args.first().and_then(|v| v.to_string_lossy()) else {
            return Value::nil().into_raw();
        };
        config::load_toml_as_json(Path::new(&path))
    };
    match res {
        Ok(Some(json)) => ctx.str(&json).into_raw(),
        Ok(None) => Value::nil().into_raw(),
        Err(err) => ctx.raise_runtime_owned(err),
    }
}

unsafe extern "C" fn native_save_toml_sections(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = {
        let call_args = ctx.args();
        let Some(path) = call_args.first().and_then(|v| v.to_string_lossy()) else {
            ctx.raise_runtime_error(c"path must be a string");
        };
        let Some(patch_json) = call_args.get(1).and_then(|v| v.to_string_lossy()) else {
            ctx.raise_runtime_error(c"patch_json must be a string");
        };
        config::save_toml_sections_from_json(Path::new(&path), &patch_json)
    };
    match res {
        Ok(()) => Value::bool(true).into_raw(),
        Err(err) => ctx.raise_runtime_owned(err),
    }
}

impl HostModule for AgentKernelModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        let agent = rgr.define_module(c"Agent");
        agent.define_module_function(
            c"_global_config_dir",
            native_global_config_dir,
            args::none(),
        );
        agent.define_module_function(c"_load_dotenv_json", native_load_dotenv_json, args::req(1));
        agent.define_module_function(c"_load_toml_json", native_load_toml_json, args::req(1));
        agent.define_module_function(
            c"_save_toml_sections",
            native_save_toml_sections,
            args::req(2),
        );

        for module in AGENT_MODULES {
            ctx.eval_named(module.source.as_bytes(), module.eval_name)?;
            register_source(ctx, module.source_name, module.source)?;
        }
        register_doc(ctx, "agent", AGENT_RBS)?;
        Ok(())
    }
}
