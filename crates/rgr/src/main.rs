//! `rgr` Rust host binary with outer Supervisor reboot loops, ACP stdio server
//! mode (`--acp`), and 2-thread dual-VM interactive TUI mode (`--tui`).

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;

use rgr_acp::{ACP_RBS, AcpEndpoint, AcpModule};
use rgr_core::RuntimeConfig;
use rgr_exec::{EXEC_RBS, ExecModule};
use rgr_http::{HTTP_RBS, HttpModule};
use rgr_mruby::{RuntimeError, Vm};
use rgr_rt::{LOOP_RBS, RtModule};
use rgr_std::{BootFailure, HostBridge, StdModule, register_doc, run_entry_file};
use rgr_tui::{TUI_RBS, TuiModule, TuiSession};

enum Mode {
    File {
        path: PathBuf,
        acp_stdio: bool,
    },
    Tui {
        tui_script: PathBuf,
        agent_script: PathBuf,
    },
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
                .map_or_else(|| PathBuf::from("scripts/agent.rb"), PathBuf::from);
            Ok(Mode::File {
                path,
                acp_stdio: true,
            })
        }
        Some("--tui") => {
            let mut tui_script = PathBuf::from("scripts/tui.rb");
            let mut agent_script = PathBuf::from("scripts/agent.rb");
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--tui-script" => {
                        let p = args
                            .next()
                            .ok_or_else(|| "missing path after `--tui-script`".to_owned())?;
                        tui_script = PathBuf::from(p);
                    }
                    "--agent-script" => {
                        let p = args
                            .next()
                            .ok_or_else(|| "missing path after `--agent-script`".to_owned())?;
                        agent_script = PathBuf::from(p);
                    }
                    other => {
                        return Err(format!("unknown option `{other}` for `--tui`"));
                    }
                }
            }
            Ok(Mode::Tui {
                tui_script,
                agent_script,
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
    println!("  rgr                               Run default entrypoint (scripts/main.rb)");
    println!("  rgr <script.rb>                   Run a specific mruby script");
    println!("  rgr --tui [--tui-script P] [--agent-script P]");
    println!("                                    Run 2-thread dual-VM TUI + ACP Agent");
    println!("  rgr --acp [scripts/agent.rb]      Run as an ACP JSON-RPC 2.0 server over stdio");
    println!("  rgr -e <code>                     Evaluate inline mruby code");
    println!("  rgr -h, --help                    Show this help message");
}

fn boot_vm(
    bridge: &HostBridge,
    acp_endpoint: Option<&AcpEndpoint>,
    tui_session: Option<&TuiSession>,
) -> Result<Vm, String> {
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
    if let Some(session) = tui_session {
        vm.mount(&TuiModule::new(session.clone()))
            .map_err(|e| e.format_with_backtrace())?;
    }

    let ctx = vm.ctx();
    register_doc(ctx, "loop", LOOP_RBS).map_err(|e| e.format_with_backtrace())?;
    register_doc(ctx, "http", HTTP_RBS).map_err(|e| e.format_with_backtrace())?;
    register_doc(ctx, "exec", EXEC_RBS).map_err(|e| e.format_with_backtrace())?;
    register_doc(ctx, "acp", ACP_RBS).map_err(|e| e.format_with_backtrace())?;
    register_doc(ctx, "tui", TUI_RBS).map_err(|e| e.format_with_backtrace())?;

    Ok(vm)
}

fn run_supervised(
    initial_entry: PathBuf,
    acp_endpoint: Option<&AcpEndpoint>,
    tui_session: Option<&TuiSession>,
) -> Result<(), String> {
    let bridge = HostBridge::new();
    let mut current_entry = initial_entry.clone();
    let mut last_good_entry = initial_entry;

    loop {
        let vm = boot_vm(&bridge, acp_endpoint, tui_session)?;
        let eval_res = run_entry_file(vm.ctx(), &current_entry);

        // Drop old VM before reboot/rollback so EventLoop readers release shared channels cleanly.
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

fn run_tui_mode(tui_script: PathBuf, agent_script: PathBuf) -> Result<(), String> {
    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();
    let tui_session = TuiSession::enter_live()?;

    // Thread 2: Agent VM Supervisor (ACP Server, runs independently of TUI).
    let agent_ep_for_thread = agent_ep.clone();
    let agent_handle = thread::Builder::new()
        .name("rgr-agent".to_owned())
        .spawn(move || run_supervised(agent_script, Some(&agent_ep_for_thread), None))
        .map_err(|e| format!("failed to spawn agent thread: {e}"))?;

    // Thread 1: TUI VM Supervisor (ACP Client + Ratatui renderer).
    let tui_res = run_supervised(tui_script, Some(&client_ep), Some(&tui_session));

    // Clean shutdown: close client ACP channel so Agent thread exits `serve`, restore TTY.
    client_ep.close();
    agent_ep.close();
    tui_session.close();

    let agent_res = agent_handle
        .join()
        .unwrap_or_else(|_| Err("agent thread panicked".to_owned()));

    tui_res?;
    agent_res
}

fn run() -> Result<(), String> {
    let config = RuntimeConfig::default();
    let mode = parse_args(&config)?;

    match mode {
        Mode::Help => {
            print_usage();
            Ok(())
        }
        Mode::File { path, acp_stdio } => {
            let ep = acp_stdio.then(AcpEndpoint::stdio);
            run_supervised(path, ep.as_ref(), None)
        }
        Mode::Tui {
            tui_script,
            agent_script,
        } => run_tui_mode(tui_script, agent_script),
        Mode::Eval(code) => {
            let bridge = HostBridge::new();
            let vm = boot_vm(&bridge, None, None)?;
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
