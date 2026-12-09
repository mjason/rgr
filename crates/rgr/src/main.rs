//! `rgr` Rust host binary with outer Supervisor reboot loops (including
//! in-place rollback), project initialization (`rgr init`), Ruby script/code
//! execution (`-e`, `-`, `-I`, `-r`, `ARGV`), interactive `irb`-style REPL
//! (`irb` / `repl`), ACP stdio server mode (`--acp`), and 2-thread dual-VM
//! interactive TUI mode (`--tui`).

mod init;
mod repl;

use std::env;
use std::ffi::CString;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;

use rgr_acp::{ACP_RBS, AcpEndpoint, AcpModule};
use rgr_core::RuntimeConfig;
use rgr_exec::{EXEC_RBS, ExecModule};
use rgr_http::{HTTP_RBS, HttpModule};
use rgr_mruby::{RuntimeError, Vm};
use rgr_rt::{LOOP_RBS, RtModule};
use rgr_std::{
    BootFailure, HostBridge, StdModule, prepend_load_paths, register_doc, require_feature,
    run_entry_file,
};
use rgr_tui::{TUI_RBS, TuiModule, TuiSession};

#[derive(Debug, Clone, Default)]
struct RubyOpts {
    load_paths: Vec<String>,
    requires: Vec<String>,
    script_args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntrySource {
    File(PathBuf),
    Embedded {
        name: &'static str,
        source: &'static str,
    },
}

impl EntrySource {
    fn display_name(&self) -> String {
        match self {
            Self::File(path) => path.display().to_string(),
            Self::Embedded { name, .. } => (*name).to_owned(),
        }
    }
}

enum Mode {
    Init {
        dir: PathBuf,
        force: bool,
    },
    File {
        path: PathBuf,
        acp_stdio: bool,
        opts: RubyOpts,
    },
    Tui {
        tui_entry: EntrySource,
        agent_script: PathBuf,
    },
    Eval {
        snippets: Vec<String>,
        opts: RubyOpts,
    },
    Stdin {
        opts: RubyOpts,
    },
    Repl {
        opts: RubyOpts,
    },
    Version,
    Help,
}

fn default_agent_script() -> PathBuf {
    let rsi_agent = PathBuf::from(".rgr/agent.rb");
    if rsi_agent.exists() {
        return rsi_agent;
    }
    PathBuf::from("scripts/agent.rb")
}

fn default_tui_entry() -> EntrySource {
    let rsi_tui = PathBuf::from(".rgr/tui.rb");
    if rsi_tui.exists() {
        return EntrySource::File(rsi_tui);
    }
    let repo_tui = PathBuf::from("scripts/tui.rb");
    if repo_tui.exists() {
        return EntrySource::File(repo_tui);
    }
    EntrySource::Embedded {
        name: "<rgr-default>/tui.rb",
        source: init::DEFAULT_TUI_SCRIPT,
    }
}

fn take_opt_value(
    flag: &str,
    attached: &str,
    args: &mut impl Iterator<Item = String>,
) -> Result<String, String> {
    if !attached.is_empty() {
        return Ok(attached.to_owned());
    }
    args.next()
        .ok_or_else(|| format!("missing argument after `{flag}`"))
}

fn parse_init_args(args: &mut impl Iterator<Item = String>) -> Result<Mode, String> {
    let mut dir = PathBuf::from(".");
    let mut dir_set = false;
    let mut force = false;

    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "-f" | "--force" => force = true,
            s if s.starts_with('-') => {
                return Err(format!("unknown option `{s}` for `init`"));
            }
            path => {
                if dir_set {
                    return Err(format!("unexpected extra argument `{path}` for `init`"));
                }
                dir = PathBuf::from(path);
                dir_set = true;
            }
        }
    }

    Ok(Mode::Init { dir, force })
}

fn parse_tui_args(args: &mut impl Iterator<Item = String>) -> Result<Mode, String> {
    let mut tui_entry: Option<EntrySource> = None;
    let mut agent_script: Option<PathBuf> = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "--tui-script" => {
                let p = args
                    .next()
                    .ok_or_else(|| "missing path after `--tui-script`".to_owned())?;
                tui_entry = Some(EntrySource::File(PathBuf::from(p)));
            }
            "--agent-script" => {
                let p = args
                    .next()
                    .ok_or_else(|| "missing path after `--agent-script`".to_owned())?;
                agent_script = Some(PathBuf::from(p));
            }
            other => {
                return Err(format!("unknown option `{other}` for `--tui`"));
            }
        }
    }
    Ok(Mode::Tui {
        tui_entry: tui_entry.unwrap_or_else(default_tui_entry),
        agent_script: agent_script.unwrap_or_else(default_agent_script),
    })
}

fn parse_args_from<I>(config: &RuntimeConfig, iter: I) -> Result<Mode, String>
where
    I: IntoIterator<Item = String>,
{
    let mut args = iter.into_iter();
    let mut opts = RubyOpts::default();
    let mut snippets: Vec<String> = Vec::new();
    let mut repl_mode = false;
    let mut acp_stdio = false;
    let mut read_stdin = false;
    let mut script_path: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "-v" | "--version" => return Ok(Mode::Version),
            "init"
                if script_path.is_none()
                    && snippets.is_empty()
                    && !acp_stdio
                    && !repl_mode
                    && opts.load_paths.is_empty()
                    && opts.requires.is_empty() =>
            {
                return parse_init_args(&mut args);
            }
            "--tui" => return parse_tui_args(&mut args),
            "--acp" => {
                acp_stdio = true;
            }
            "irb" | "repl" | "--irb" | "--repl" if script_path.is_none() && snippets.is_empty() => {
                repl_mode = true;
            }
            "--" => {
                opts.script_args.extend(args);
                break;
            }
            "-" => {
                read_stdin = true;
                opts.script_args.extend(args);
                break;
            }
            s if s.starts_with("-e") => {
                let code = take_opt_value("-e", &s[2..], &mut args)?;
                snippets.push(code);
            }
            s if s.starts_with("-I") => {
                let dir = take_opt_value("-I", &s[2..], &mut args)?;
                opts.load_paths.push(dir);
            }
            s if s.starts_with("-r") => {
                let feat = take_opt_value("-r", &s[2..], &mut args)?;
                opts.requires.push(feat);
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown option `{s}` (try `rgr --help`)"));
            }
            other => {
                if snippets.is_empty() && !repl_mode {
                    script_path = Some(PathBuf::from(other));
                    opts.script_args.extend(args);
                    break;
                }
                opts.script_args.push(other.to_owned());
                opts.script_args.extend(args);
                break;
            }
        }
    }

    if acp_stdio && (repl_mode || !snippets.is_empty() || read_stdin) {
        return Err("`--acp` cannot be combined with `-e`, `-`, or `irb`".to_owned());
    }
    if repl_mode {
        return Ok(Mode::Repl { opts });
    }
    if !snippets.is_empty() {
        return Ok(Mode::Eval { snippets, opts });
    }
    if read_stdin {
        return Ok(Mode::Stdin { opts });
    }
    if acp_stdio {
        let path = script_path.unwrap_or_else(default_agent_script);
        return Ok(Mode::File {
            path,
            acp_stdio: true,
            opts,
        });
    }

    Ok(Mode::File {
        path: script_path.unwrap_or_else(|| config.entry_script.clone()),
        acp_stdio: false,
        opts,
    })
}

fn print_usage() {
    println!(
        "rgr {} (Rust host + embedded C mruby 4.1.0)",
        rgr_core::VERSION
    );
    println!();
    println!("Usage:");
    println!("  rgr init [dir] [--force]          Initialize `.rgr/` with `.env` and `agent.rb`");
    println!("  rgr --tui [--tui-script P] [--agent-script P]");
    println!("                                    Run 2-thread dual-VM TUI + ACP Agent");
    println!("  rgr --acp [agent.rb]              Run as an ACP JSON-RPC 2.0 server over stdio");
    println!("  rgr [opts] <script.rb> [args...]  Run a Ruby script with ARGV");
    println!("  rgr [opts] -e <code> [-e ...]     Evaluate one or more inline Ruby snippets");
    println!("  rgr [opts] - [args...]            Read and evaluate Ruby code from stdin");
    println!("  rgr [opts] irb | repl             Start interactive irb-style Ruby REPL");
    println!();
    println!("Options:");
    println!("  -e <code>         Evaluate inline Ruby code (repeatable)");
    println!("  -I <dir>          Prepend directory to $LOAD_PATH (repeatable)");
    println!("  -r <library>      Require library before execution (repeatable)");
    println!("  -v, --version     Show version info");
    println!("  -h, --help        Show this help message");
}

fn apply_ruby_opts(vm: &Vm, program_name: &str, opts: &RubyOpts) -> Result<(), String> {
    let ctx = vm.ctx();

    let argv = ctx.new_array(opts.script_args.len());
    for arg in &opts.script_args {
        ctx.array_push(argv, ctx.str(arg));
    }
    ctx.define_global_const(c"ARGV", argv);
    ctx.set_global(c"$0", ctx.str(program_name));

    prepend_load_paths(ctx, &opts.load_paths).map_err(|e| e.format_with_backtrace())?;

    for feat in &opts.requires {
        require_feature(ctx, feat).map_err(|e| e.format_with_backtrace())?;
    }

    Ok(())
}

fn boot_vm(
    bridge: &HostBridge,
    acp_endpoint: Option<&AcpEndpoint>,
    tui_session: Option<&TuiSession>,
    program_name: &str,
    opts: &RubyOpts,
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

    apply_ruby_opts(&vm, program_name, opts)?;

    Ok(vm)
}

fn eval_entry(vm: &Vm, entry: &EntrySource) -> Result<(), RuntimeError> {
    match entry {
        EntrySource::File(path) => {
            run_entry_file(vm.ctx(), path)?;
            Ok(())
        }
        EntrySource::Embedded { name, source } => {
            let c_name = CString::new(*name)
                .map_err(|_| RuntimeError::InvalidFilename((*name).to_owned()))?;
            vm.ctx().eval_named(source.as_bytes(), &c_name)?;
            Ok(())
        }
    }
}

fn make_boot_failure(entry: &EntrySource, err: &RuntimeError) -> BootFailure {
    let (error_msg, backtrace) = match err {
        RuntimeError::Ruby { message, backtrace } => (message.clone(), backtrace.clone()),
        other => (other.to_string(), Vec::new()),
    };
    BootFailure {
        entry: entry.display_name(),
        error: error_msg,
        backtrace,
    }
}

fn same_file_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn same_entry(a: &EntrySource, b: &EntrySource) -> bool {
    match (a, b) {
        (EntrySource::File(pa), EntrySource::File(pb)) => same_file_path(pa, pb),
        _ => a == b,
    }
}

fn restore_in_place_backup(path: &Path, good_bytes: &[u8]) -> bool {
    let Ok(broken_bytes) = fs::read(path) else {
        return false;
    };
    if broken_bytes == good_bytes {
        return false;
    }

    let mut failed_os = path.as_os_str().to_os_string();
    failed_os.push(".failed");
    let _ = fs::write(PathBuf::from(failed_os), &broken_bytes);

    fs::write(path, good_bytes).is_ok()
}

fn run_supervised(
    initial_entry: EntrySource,
    acp_endpoint: Option<&AcpEndpoint>,
    tui_session: Option<&TuiSession>,
    opts: &RubyOpts,
) -> Result<(), String> {
    let bridge = HostBridge::new();
    let mut current_entry = initial_entry.clone();
    let mut last_good_entry = initial_entry;
    let mut last_good_source: Option<(PathBuf, Vec<u8>)> = None;

    loop {
        // Snapshot the entrypoint file bytes BEFORE execution so an in-place
        // self-edit followed by `reboot!` can be rolled back if the next boot crashes.
        let boot_source = match &current_entry {
            EntrySource::File(path) => fs::read(path).ok().map(|bytes| (path.clone(), bytes)),
            EntrySource::Embedded { .. } => None,
        };

        let program_name = current_entry.display_name();
        let vm = boot_vm(&bridge, acp_endpoint, tui_session, &program_name, opts)?;
        let eval_res = eval_entry(&vm, &current_entry);

        // Drop old VM before reboot/rollback so EventLoop readers release shared channels cleanly.
        drop(vm);

        if let Some(req) = bridge.take_reboot_request() {
            last_good_entry.clone_from(&current_entry);
            last_good_source = boot_source;
            bridge.set_last_boot_error(None);
            bridge.set_restored_state(Some(req.state));
            if let Some(next_entry) = req.entry {
                current_entry = EntrySource::File(next_entry);
            }
            continue;
        }

        match eval_res {
            Ok(()) => return Ok(()),
            Err(err) => {
                if !same_entry(&current_entry, &last_good_entry) {
                    bridge.set_last_boot_error(Some(make_boot_failure(&current_entry, &err)));
                    current_entry.clone_from(&last_good_entry);
                    continue;
                }
                if let EntrySource::File(ref path) = current_entry
                    && let Some((good_path, good_bytes)) = last_good_source.take()
                    && same_file_path(&good_path, path)
                    && restore_in_place_backup(path, &good_bytes)
                {
                    bridge.set_last_boot_error(Some(make_boot_failure(&current_entry, &err)));
                    continue;
                }
                return Err(err.format_with_backtrace());
            }
        }
    }
}

fn run_tui_mode(tui_entry: EntrySource, agent_script: PathBuf) -> Result<(), String> {
    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();
    let tui_session = TuiSession::enter_live()?;
    let default_opts = RubyOpts::default();

    // Thread 2: Agent VM Supervisor (ACP Server, runs independently of TUI).
    let agent_ep_for_thread = agent_ep.clone();
    let agent_opts = default_opts.clone();
    let agent_handle = thread::Builder::new()
        .name("rgr-agent".to_owned())
        .spawn(move || {
            run_supervised(
                EntrySource::File(agent_script),
                Some(&agent_ep_for_thread),
                None,
                &agent_opts,
            )
        })
        .map_err(|e| format!("failed to spawn agent thread: {e}"))?;

    // Thread 1: TUI VM Supervisor (ACP Client + Ratatui renderer).
    let tui_res = run_supervised(
        tui_entry,
        Some(&client_ep),
        Some(&tui_session),
        &default_opts,
    );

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
    let mode = parse_args_from(&config, env::args().skip(1))?;

    match mode {
        Mode::Help => {
            print_usage();
            Ok(())
        }
        Mode::Version => {
            println!("rgr {} (mruby 4.1.0)", rgr_core::VERSION);
            Ok(())
        }
        Mode::Init { dir, force } => init::run_init(&dir, force),
        Mode::File {
            path,
            acp_stdio,
            opts,
        } => {
            let ep = acp_stdio.then(AcpEndpoint::stdio);
            run_supervised(EntrySource::File(path), ep.as_ref(), None, &opts)
        }
        Mode::Tui {
            tui_entry,
            agent_script,
        } => run_tui_mode(tui_entry, agent_script),
        Mode::Eval { snippets, opts } => {
            let bridge = HostBridge::new();
            let vm = boot_vm(&bridge, None, None, "-e", &opts)?;
            let combined = snippets.join("\n");
            vm.eval(&combined).map_err(|e| e.format_with_backtrace())?;
            Ok(())
        }
        Mode::Stdin { opts } => {
            let mut source = Vec::new();
            io::stdin()
                .read_to_end(&mut source)
                .map_err(|e| format!("failed to read Ruby source from stdin: {e}"))?;
            let bridge = HostBridge::new();
            let vm = boot_vm(&bridge, None, None, "-", &opts)?;
            vm.ctx()
                .eval_named(&source, c"-")
                .map_err(|e| e.format_with_backtrace())?;
            Ok(())
        }
        Mode::Repl { opts } => {
            let bridge = HostBridge::new();
            let mut vm = boot_vm(&bridge, None, None, "rgr-irb", &opts)?;
            repl::run_repl(&mut vm)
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
