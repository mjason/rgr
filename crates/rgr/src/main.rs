//! `rgr` Rust host binary with outer Supervisor reboot loop.
//!
//! Embeds the official C mruby VM, mounts Rust capability crates (`rgr-std`,
//! `rgr-rt`, `rgr-http`, `rgr-exec`), registers their embedded `.rbs` docs into
//! `Rgr::Docs`, and supports clean context-preserving hot-reboots via
//! `Rgr::Host.reboot!(entry:, state:)` with automatic crash rollback.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use rgr_core::RuntimeConfig;
use rgr_exec::{EXEC_RBS, ExecModule};
use rgr_http::{HTTP_RBS, HttpModule};
use rgr_mruby::{RuntimeError, Vm};
use rgr_rt::{LOOP_RBS, RtModule};
use rgr_std::{BootFailure, HostBridge, StdModule, register_doc, run_entry_file};

enum Mode {
    File(PathBuf),
    Eval(String),
    Help,
}

fn parse_args(config: &RuntimeConfig) -> Result<Mode, String> {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        None => Ok(Mode::File(config.entry_script.clone())),
        Some("-h" | "--help") => Ok(Mode::Help),
        Some("-e") => {
            let code = args
                .next()
                .ok_or_else(|| "missing Ruby code after `-e`".to_owned())?;
            Ok(Mode::Eval(code))
        }
        Some(path) => Ok(Mode::File(PathBuf::from(path))),
    }
}

fn print_usage() {
    println!("rgr {} (Rust host + embedded C mruby)", rgr_core::VERSION);
    println!();
    println!("Usage:");
    println!("  rgr                Run default entrypoint (scripts/main.rb)");
    println!("  rgr <script.rb>    Run a specific mruby script");
    println!("  rgr -e <code>      Evaluate inline mruby code");
    println!("  rgr -h, --help     Show this help message");
}

fn boot_vm(bridge: &HostBridge) -> Result<Vm, String> {
    bridge.begin_boot();

    let vm = Vm::new().map_err(|e| e.format_with_backtrace())?;
    vm.mount(&StdModule::new(bridge.clone()))
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&RtModule)
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&HttpModule)
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&ExecModule)
        .map_err(|e| e.format_with_backtrace())?;

    // Register embedded RBS signatures into `Rgr::Docs` (in-memory, zero disk clutter).
    let ctx = vm.ctx();
    register_doc(ctx, "loop", LOOP_RBS).map_err(|e| e.format_with_backtrace())?;
    register_doc(ctx, "http", HTTP_RBS).map_err(|e| e.format_with_backtrace())?;
    register_doc(ctx, "exec", EXEC_RBS).map_err(|e| e.format_with_backtrace())?;

    Ok(vm)
}

fn run_file_supervised(initial_entry: PathBuf) -> Result<(), String> {
    let bridge = HostBridge::new();
    let mut current_entry = initial_entry.clone();
    let mut last_good_entry = initial_entry;

    loop {
        let vm = boot_vm(&bridge)?;
        let eval_res = run_entry_file(vm.ctx(), &current_entry);

        // Drop the old VM BEFORE inspecting reboot/rollback so all mruby objects
        // and per-VM EventLoop tasks are cleanly released.
        drop(vm);

        if let Some(req) = bridge.take_reboot_request() {
            // Current script intentionally requested a clean VM reboot.
            last_good_entry = current_entry.clone();
            bridge.set_last_boot_error(None);
            bridge.set_restored_state(Some(req.state));
            if let Some(next_entry) = req.entry {
                current_entry = next_entry;
            }
            continue;
        }

        match eval_res {
            Ok(_) => return Ok(()),
            Err(err) => {
                // If a rebooted script crashed on boot and we have a distinct
                // last-known-good entrypoint, automatically roll back and hand
                // the crash info back via `Rgr::Host.last_boot_error`.
                if current_entry != last_good_entry {
                    let (error_msg, backtrace) = match &err {
                        RuntimeError::Ruby { message, backtrace } => {
                            (message.clone(), backtrace.clone())
                        }
                        other => (other.to_string(), Vec::new()),
                    };
                    bridge.set_last_boot_error(Some(BootFailure {
                        entry: current_entry.display().to_string(),
                        error: error_msg,
                        backtrace,
                    }));
                    current_entry = last_good_entry.clone();
                    continue;
                }
                return Err(err.format_with_backtrace());
            }
        }
    }
}

fn run() -> Result<(), String> {
    let config = RuntimeConfig::default();
    let mode = parse_args(&config)?;

    match mode {
        Mode::Help => {
            print_usage();
            Ok(())
        }
        Mode::File(path) => run_file_supervised(path),
        Mode::Eval(code) => {
            let bridge = HostBridge::new();
            let vm = boot_vm(&bridge)?;
            vm.eval(&code).map_err(|e| e.format_with_backtrace())?;
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
