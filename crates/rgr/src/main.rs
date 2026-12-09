//! `rgr` Rust host binary with outer Supervisor reboot loop and ACP support.
//!
//! Embeds the official C mruby VM, mounts Rust capability crates (`rgr-std`,
//! `rgr-rt`, `rgr-http`, `rgr-exec`, and optionally `rgr-acp`), registers
//! their embedded `.rbs` docs into `Rgr::Docs`, and supports clean
//! context-preserving hot-reboots via `Rgr::Host.reboot!(entry:, state:)` with
//! automatic crash rollback.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use rgr_acp::{ACP_RBS, AcpEndpoint, AcpModule};
use rgr_core::RuntimeConfig;
use rgr_exec::{EXEC_RBS, ExecModule};
use rgr_http::{HTTP_RBS, HttpModule};
use rgr_mruby::{RuntimeError, Vm};
use rgr_rt::{LOOP_RBS, RtModule};
use rgr_std::{BootFailure, HostBridge, StdModule, register_doc, run_entry_file};

enum Mode {
    File { path: PathBuf, acp_stdio: bool },
    Eval(String),
    Help,
}

fn parse_args(config: &RuntimeConfig) -> Result<Mode, String> {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        None => Ok(Mode::File {
            path: config.entry_script.clone(),
            acp_stdio: false,
        }),
        Some("-h" | "--help") => Ok(Mode::Help),
        Some("-e") => {
            let code = args
                .next()
                .ok_or_else(|| "missing Ruby code after `-e`".to_owned())?;
            Ok(Mode::Eval(code))
        }
        Some("--acp") => {
            let path = args
                .next()
                .map_or_else(|| config.entry_script.clone(), PathBuf::from);
            Ok(Mode::File {
                path,
                acp_stdio: true,
            })
        }
        Some(path) => Ok(Mode::File {
            path: PathBuf::from(path),
            acp_stdio: false,
        }),
    }
}

fn print_usage() {
    println!("rgr {} (Rust host + embedded C mruby)", rgr_core::VERSION);
    println!();
    println!("Usage:");
    println!("  rgr                    Run default entrypoint (scripts/main.rb)");
    println!("  rgr <script.rb>        Run a specific mruby script");
    println!("  rgr --acp [script.rb]  Run as an ACP JSON-RPC 2.0 server over stdio");
    println!("  rgr -e <code>          Evaluate inline mruby code");
    println!("  rgr -h, --help         Show this help message");
}

fn boot_vm(bridge: &HostBridge, acp_endpoint: Option<&AcpEndpoint>) -> Result<Vm, String> {
    bridge.begin_boot();

    let vm = Vm::new().map_err(|e| e.format_with_backtrace())?;
    vm.mount(&StdModule::new(bridge.clone()))
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&RtModule).map_err(|e| e.format_with_backtrace())?;
    vm.mount(&HttpModule)
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&ExecModule)
        .map_err(|e| e.format_with_backtrace())?;

    if let Some(ep) = acp_endpoint {
        vm.mount(&AcpModule::new(ep.clone()))
            .map_err(|e| e.format_with_backtrace())?;
    }

    // Register embedded RBS signatures into `Rgr::Docs` (in-memory, zero disk clutter).
    let ctx = vm.ctx();
    register_doc(ctx, "loop", LOOP_RBS).map_err(|e| e.format_with_backtrace())?;
    register_doc(ctx, "http", HTTP_RBS).map_err(|e| e.format_with_backtrace())?;
    register_doc(ctx, "exec", EXEC_RBS).map_err(|e| e.format_with_backtrace())?;
    register_doc(ctx, "acp", ACP_RBS).map_err(|e| e.format_with_backtrace())?;

    Ok(vm)
}

fn run_file_supervised(initial_entry: PathBuf, acp_stdio: bool) -> Result<(), String> {
    let bridge = HostBridge::new();
    // Create stdio ACP endpoint once outside the reboot loop so stdin/stdout
    // stays intact across `Rgr::Host.reboot!` VM restarts.
    let acp_endpoint = acp_stdio.then(AcpEndpoint::stdio);

    let mut current_entry = initial_entry.clone();
    let mut last_good_entry = initial_entry;

    loop {
        let vm = boot_vm(&bridge, acp_endpoint.as_ref())?;
        let eval_res = run_entry_file(vm.ctx(), &current_entry);

        // Drop the old VM BEFORE inspecting reboot/rollback so all mruby objects
        // and per-VM EventLoop reader tasks cleanly release the ACP receiver.
        drop(vm);

        if let Some(req) = bridge.take_reboot_request() {
            last_good_entry.clone_from(&current_entry);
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
                    current_entry.clone_from(&last_good_entry);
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
        Mode::File { path, acp_stdio } => run_file_supervised(path, acp_stdio),
        Mode::Eval(code) => {
            let bridge = HostBridge::new();
            let vm = boot_vm(&bridge, None)?;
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
