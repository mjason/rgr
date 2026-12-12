//! `rgr` Rust host binary with outer Supervisor reboot loops (including
//! in-place rollback), project initialization (`rgr init`), zero-build embedded
//! Web UI (`rgr web`), Ruby script/code execution (`-e`, `-`, `-I`, `-r`, `ARGV`),
//! interactive `irb`-style REPL (`irb` / `repl`), and ACP stdio server mode (`--acp`).

mod agent_kernel;
mod config;
mod init;
mod logger;
mod oauth;
mod repl;
mod sandbox;
mod secrets;

use std::env;
use std::ffi::CString;
use std::fs;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;

use rgr_acp::{ACP_RB_SOURCE, ACP_RBS, AcpEndpoint, AcpModule};
use rgr_core::RuntimeConfig;
use rgr_exec::{EXEC_RB_SOURCE, EXEC_RBS, ExecModule};
use rgr_http::{HTTP_RB_SOURCE, HTTP_RBS, HttpModule};
use rgr_mruby::{Context, RuntimeError, Vm};
use rgr_rt::{BUS_RB_SOURCE, BUS_RBS, LOOP_RB_SOURCE, LOOP_RBS, RtModule, shared_tokio};
use rgr_std::{
    BootFailure, HostBridge, StdModule, prepend_load_paths, register_doc, register_source,
    require_feature, run_entry_file,
};
use rgr_store::{STORE_RB_SOURCE, STORE_RBS, StoreHandle, StoreModule};
use rgr_web::{
    BrowserOpen, UI_HELPER_RB_SOURCE, WEB_RBS, WebError, WebModule, WebServerConfig,
    is_ssh_session, maybe_open_browser, start_web_server,
};

use crate::agent_kernel::AgentKernelModule;
use crate::logger::LoggerModule;
use crate::oauth::OAuthModule;
use crate::sandbox::SandboxModule;
use crate::secrets::{SecretsCommand, SecretsModule, VaultScope};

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
    Secrets(SecretsCommand),
    Web {
        agent_script: PathBuf,
        host: IpAddr,
        port: u16,
        rotate_token: bool,
        browser_open: BrowserOpen,
    },
    File {
        path: PathBuf,
        acp_stdio: bool,
        opts: RubyOpts,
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

fn parse_secrets_args(args: &mut impl Iterator<Item = String>) -> Result<Mode, String> {
    let mut scope: Option<VaultScope> = None;
    let mut force = false;
    let mut positional: Vec<String> = Vec::new();
    let mut end_of_opts = false;

    for arg in args {
        let expecting_set_value =
            positional.first().map(String::as_str) == Some("set") && positional.len() == 2;
        if end_of_opts || expecting_set_value {
            positional.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => end_of_opts = true,
            "-h" | "--help" => return Ok(Mode::Help),
            "-g" | "--global" => scope = Some(VaultScope::Global),
            "--project" => scope = Some(VaultScope::Project),
            "-f" | "--force" => force = true,
            s if s.starts_with('-') => {
                return Err(format!("unknown option `{s}` for `secrets`"));
            }
            other => positional.push(other.to_owned()),
        }
    }

    let Some(subcmd) = positional.first().map(String::as_str) else {
        return Ok(Mode::Secrets(SecretsCommand::List { scope }));
    };

    match subcmd {
        "list" | "ls" => {
            if positional.len() > 1 {
                return Err(format!(
                    "unexpected extra argument `{}` for `rgr secrets list`",
                    positional[1]
                ));
            }
            Ok(Mode::Secrets(SecretsCommand::List { scope }))
        }
        "set" => {
            let key = positional
                .get(1)
                .cloned()
                .ok_or_else(|| "usage: rgr secrets [--global] set <KEY> [VALUE]".to_owned())?;
            let value = positional.get(2).cloned();
            if positional.len() > 3 {
                return Err("too many arguments for `rgr secrets set`".to_owned());
            }
            Ok(Mode::Secrets(SecretsCommand::Set {
                scope: scope.unwrap_or(VaultScope::Project),
                key,
                value,
            }))
        }
        "unset" | "rm" | "delete" => {
            let key = positional
                .get(1)
                .cloned()
                .ok_or_else(|| "usage: rgr secrets [--global] unset <KEY>".to_owned())?;
            if positional.len() > 2 {
                return Err("too many arguments for `rgr secrets unset`".to_owned());
            }
            Ok(Mode::Secrets(SecretsCommand::Unset {
                scope: scope.unwrap_or(VaultScope::Project),
                key,
            }))
        }
        "unlock" => {
            if positional.len() > 1 {
                return Err(format!(
                    "unexpected extra argument `{}` for `rgr secrets unlock`",
                    positional[1]
                ));
            }
            Ok(Mode::Secrets(SecretsCommand::Unlock {
                scope: scope.unwrap_or(VaultScope::Project),
                force,
            }))
        }
        "lock" => {
            if positional.len() > 1 {
                return Err(format!(
                    "unexpected extra argument `{}` for `rgr secrets lock`",
                    positional[1]
                ));
            }
            Ok(Mode::Secrets(SecretsCommand::Lock {
                scope: scope.unwrap_or(VaultScope::Project),
            }))
        }
        "key" => {
            if positional.len() > 1 {
                return Err(format!(
                    "unexpected extra argument `{}` for `rgr secrets key`",
                    positional[1]
                ));
            }
            Ok(Mode::Secrets(SecretsCommand::Key))
        }
        other => Err(format!(
            "unknown `secrets` subcommand `{other}` (expected: list, set, unset, unlock, lock, key)"
        )),
    }
}

fn rgr_dir_for_agent_script(agent_script: &Path) -> PathBuf {
    agent_script
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from(".rgr"), Path::to_path_buf)
}

fn parse_web_args(args: &mut impl Iterator<Item = String>) -> Result<Mode, String> {
    let mut agent_script: Option<PathBuf> = None;
    let mut host: Option<IpAddr> = None;
    let mut port: Option<u16> = None;
    let mut rotate_token = false;
    let mut browser_open = BrowserOpen::Auto;

    while let Some(flag) = args.next() {
        match flag.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "--no-open" => browser_open = BrowserOpen::Never,
            "--rotate-token" => rotate_token = true,
            "--lan" => host = Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
            "--host" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "missing IP address after `--host`".to_owned())?;
                host = Some(
                    raw.parse::<IpAddr>()
                        .map_err(|_| format!("invalid host IP `{raw}`"))?,
                );
            }
            s if s.starts_with("--host=") => {
                let raw = &s["--host=".len()..];
                host = Some(
                    raw.parse::<IpAddr>()
                        .map_err(|_| format!("invalid host IP `{raw}`"))?,
                );
            }
            "-p" | "--port" => {
                let raw = args
                    .next()
                    .ok_or_else(|| format!("missing port number after `{flag}`"))?;
                port = Some(
                    raw.parse::<u16>()
                        .map_err(|_| format!("invalid port `{raw}`"))?,
                );
            }
            "--agent-script" => {
                let p = args
                    .next()
                    .ok_or_else(|| "missing path after `--agent-script`".to_owned())?;
                agent_script = Some(PathBuf::from(p));
            }
            s if s.starts_with("--port=") => {
                let raw = &s["--port=".len()..];
                port = Some(
                    raw.parse::<u16>()
                        .map_err(|_| format!("invalid port `{raw}`"))?,
                );
            }
            other => {
                return Err(format!("unknown option `{other}` for `web`"));
            }
        }
    }

    let resolved_script = agent_script.unwrap_or_else(default_agent_script);
    let rgr_dir = rgr_dir_for_agent_script(&resolved_script);
    let (resolved_host, resolved_port) = config::resolve_web_bind(&rgr_dir, host, port)?;
    Ok(Mode::Web {
        agent_script: resolved_script,
        host: resolved_host,
        port: resolved_port,
        rotate_token,
        browser_open,
    })
}

fn default_no_args_mode(config: &RuntimeConfig) -> Result<Mode, String> {
    let rsi_agent = PathBuf::from(".rgr/agent.rb");
    if rsi_agent.exists() {
        let rgr_dir = rgr_dir_for_agent_script(&rsi_agent);
        let (host, port) = config::resolve_web_bind(&rgr_dir, None, None)?;
        return Ok(Mode::Web {
            agent_script: rsi_agent,
            host,
            port,
            rotate_token: false,
            browser_open: BrowserOpen::Auto,
        });
    }
    Ok(Mode::File {
        path: config.entry_script.clone(),
        acp_stdio: false,
        opts: RubyOpts::default(),
    })
}

fn parse_args_from<I>(config: &RuntimeConfig, iter: I) -> Result<Mode, String>
where
    I: IntoIterator<Item = String>,
{
    let mut args = iter.into_iter().peekable();
    if args.peek().is_none() {
        return default_no_args_mode(config);
    }

    let mut opts = RubyOpts::default();
    let mut snippets: Vec<String> = Vec::new();
    let mut repl_mode = false;
    let mut acp_stdio = false;
    let mut read_stdin = false;
    let mut script_path: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        let is_first_subcmd = script_path.is_none()
            && snippets.is_empty()
            && !acp_stdio
            && !repl_mode
            && opts.load_paths.is_empty()
            && opts.requires.is_empty();
        match arg.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "-v" | "--version" => return Ok(Mode::Version),
            "init" if is_first_subcmd => return parse_init_args(&mut args),
            "secrets" if is_first_subcmd => return parse_secrets_args(&mut args),
            "web" | "--web" if is_first_subcmd => return parse_web_args(&mut args),
            "--acp" => acp_stdio = true,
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
            s if s.starts_with("-e") => snippets.push(take_opt_value("-e", &s[2..], &mut args)?),
            s if s.starts_with("-I") => {
                opts.load_paths
                    .push(take_opt_value("-I", &s[2..], &mut args)?);
            }
            s if s.starts_with("-r") => {
                opts.requires
                    .push(take_opt_value("-r", &s[2..], &mut args)?);
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown option `{s}` (try `rgr --help`)"));
            }
            other => {
                if snippets.is_empty() && !repl_mode {
                    script_path = Some(PathBuf::from(other));
                } else {
                    opts.script_args.push(other.to_owned());
                }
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
    let path = if acp_stdio {
        script_path.unwrap_or_else(default_agent_script)
    } else {
        script_path.unwrap_or_else(|| config.entry_script.clone())
    };
    Ok(Mode::File {
        path,
        acp_stdio,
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
    println!("  rgr                               Launch Web UI (when `.rgr/agent.rb` exists)");
    println!(
        "  rgr init [dir] [--force]          Initialize `.rgr/` (`config.toml`, `secrets.enc`, `agent.rb`)"
    );
    println!("  rgr secrets [list|set|unset|unlock|lock|key] [--global]");
    println!(
        "                                    Manage encrypted secrets (`secrets.enc` + `master.key`)"
    );
    println!("  rgr web [--lan] [--host IP] [-p PORT] [--no-open] [--agent-script P]");
    println!("                                    Start zero-build embedded Web UI + ACP Agent");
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

pub(crate) fn register_builtin_docs_and_sources(ctx: Context) -> Result<(), RuntimeError> {
    register_doc(ctx, "loop", LOOP_RBS)?;
    register_doc(ctx, "bus", BUS_RBS)?;
    register_doc(ctx, "http", HTTP_RBS)?;
    register_doc(ctx, "exec", EXEC_RBS)?;
    register_doc(ctx, "acp", ACP_RBS)?;
    register_doc(ctx, "store", STORE_RBS)?;
    register_doc(ctx, "ui", WEB_RBS)?;

    register_source(ctx, "loop", LOOP_RB_SOURCE)?;
    register_source(ctx, "bus", BUS_RB_SOURCE)?;
    register_source(ctx, "http", HTTP_RB_SOURCE)?;
    register_source(ctx, "exec", EXEC_RB_SOURCE)?;
    register_source(ctx, "acp", ACP_RB_SOURCE)?;
    register_source(ctx, "store", STORE_RB_SOURCE)?;
    register_source(ctx, "ui_helper", UI_HELPER_RB_SOURCE)?;
    Ok(())
}

fn boot_vm(
    bridge: &HostBridge,
    store: &StoreHandle,
    acp_endpoint: Option<&AcpEndpoint>,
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
    vm.mount(&StoreModule::new(store.clone()))
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&WebModule)
        .map_err(|e| e.format_with_backtrace())?;

    if let Some(ep) = acp_endpoint {
        vm.mount(&AcpModule::new(ep.clone()))
            .map_err(|e| e.format_with_backtrace())?;
    }

    register_builtin_docs_and_sources(vm.ctx()).map_err(|e| e.format_with_backtrace())?;

    vm.mount(&SecretsModule)
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&LoggerModule)
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&OAuthModule)
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&AgentKernelModule)
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&SandboxModule::new(bridge.clone(), store.clone()))
        .map_err(|e| e.format_with_backtrace())?;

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
    fallback_entry: Option<&EntrySource>,
    acp_endpoint: Option<&AcpEndpoint>,
    opts: &RubyOpts,
) -> Result<(), String> {
    let bridge = HostBridge::new();
    let store = StoreHandle::new();
    let mut current_entry = initial_entry.clone();
    let mut last_good_entry = initial_entry;
    let mut last_good_source: Option<(PathBuf, Vec<u8>)> = None;

    loop {
        let boot_source = match &current_entry {
            EntrySource::File(path) => fs::read(path).ok().map(|bytes| (path.clone(), bytes)),
            EntrySource::Embedded { .. } => None,
        };

        let program_name = current_entry.display_name();
        let vm = boot_vm(&bridge, &store, acp_endpoint, &program_name, opts)?;
        let eval_res = eval_entry(&vm, &current_entry);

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
                if let Some(fb) = fallback_entry
                    && !same_entry(&current_entry, fb)
                {
                    bridge.set_last_boot_error(Some(make_boot_failure(&current_entry, &err)));
                    current_entry.clone_from(fb);
                    last_good_entry.clone_from(fb);
                    continue;
                }
                return Err(err.format_with_backtrace());
            }
        }
    }
}

fn format_web_start_error(err: &WebError, config_path: &Path) -> String {
    if let WebError::Bind { addr, source } = err
        && source.kind() == io::ErrorKind::AddrInUse
    {
        return format!(
            "{err}\nHint: port {} is already in use. Run with `rgr web -p <port>` or update `[web].port` in `{}`.",
            addr.port(),
            config_path.display()
        );
    }
    err.to_string()
}

fn run_web_mode(
    agent_script: PathBuf,
    host: IpAddr,
    port: u16,
    rotate_token: bool,
    browser_open: BrowserOpen,
) -> Result<(), String> {
    if !agent_script.exists() {
        return Err(format!(
            "agent entrypoint `{}` not found (run `rgr init` first)",
            agent_script.display()
        ));
    }

    let rgr_dir = rgr_dir_for_agent_script(&agent_script);
    let config_path = config::project_config_file(&rgr_dir);
    let web_dir = rgr_dir.join("web");
    let token_file = Some(rgr_dir.join(".web_token"));

    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();
    let default_opts = RubyOpts::default();
    let agent_script_display = agent_script.display().to_string();

    let rt = shared_tokio();
    let server = rt
        .block_on(start_web_server(
            WebServerConfig {
                host,
                port,
                web_dir,
                token_file,
                rotate_token,
                browser_open,
            },
            client_ep.clone(),
        ))
        .map_err(|e| format_web_start_error(&e, &config_path))?;

    oauth::set_web_broker(Some(server.oauth_broker()));

    let agent_ep_for_thread = agent_ep.clone();
    let agent_handle = thread::Builder::new()
        .name("rgr-agent".to_owned())
        .spawn(move || {
            let fallback = EntrySource::Embedded {
                name: "<rgr-agent>/fallback.rb",
                source: agent_kernel::FALLBACK_ENTRY,
            };
            run_supervised(
                EntrySource::File(agent_script),
                Some(&fallback),
                Some(&agent_ep_for_thread),
                &default_opts,
            )
        })
        .map_err(|e| {
            client_ep.close();
            agent_ep.close();
            format!("failed to spawn agent thread: {e}")
        })?;

    let launch_url = server.launch_url();
    println!("rgr {} Web UI ready", rgr_core::VERSION);
    println!("  Agent:  {agent_script_display}");
    println!("  Bind:   {}", server.addr());
    println!("  Local:  {launch_url}");
    let unlocked_path = secrets::secrets_unlocked_path(&rgr_dir);
    if unlocked_path.exists() {
        eprintln!(
            "  Warn:   `{}` exists on disk; run `rgr secrets lock` when done editing",
            unlocked_path.display()
        );
    }
    if let Some(lan_url) = server.lan_launch_url() {
        println!("  LAN:    {lan_url}");
        println!("  Note:   LAN access enabled; keep the token URL private");
    } else if !server.addr().ip().is_loopback() {
        println!(
            "  LAN:    http://<your-lan-ip>:{}/?token={}",
            server.addr().port(),
            server.token().as_str()
        );
    }
    if is_ssh_session() && server.addr().ip().is_loopback() {
        println!(
            "  SSH:    detected remote session; forward port {} locally or pass `--lan`",
            server.addr().port()
        );
    }
    println!("  Stop:   Press Ctrl-C");

    maybe_open_browser(&launch_url, browser_open);
    let web_res: Result<(), String> = rt
        .block_on(server.wait_until_ctrl_c())
        .map_err(|e| e.to_string());

    oauth::set_web_broker(None);
    client_ep.close();
    agent_ep.close();

    let agent_res = agent_handle
        .join()
        .unwrap_or_else(|_| Err("agent thread panicked".to_owned()));

    web_res?;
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
        Mode::Secrets(cmd) => secrets::run_cli(cmd),
        Mode::Web {
            agent_script,
            host,
            port,
            rotate_token,
            browser_open,
        } => run_web_mode(agent_script, host, port, rotate_token, browser_open),
        Mode::File {
            path,
            acp_stdio,
            opts,
        } => {
            let ep = acp_stdio.then(AcpEndpoint::stdio);
            let fallback = acp_stdio.then_some(EntrySource::Embedded {
                name: "<rgr-agent>/fallback.rb",
                source: agent_kernel::FALLBACK_ENTRY,
            });
            run_supervised(
                EntrySource::File(path),
                fallback.as_ref(),
                ep.as_ref(),
                &opts,
            )
        }
        Mode::Eval { snippets, opts } => {
            let bridge = HostBridge::new();
            let store = StoreHandle::new();
            let vm = boot_vm(&bridge, &store, None, "-e", &opts)?;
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
            let store = StoreHandle::new();
            let vm = boot_vm(&bridge, &store, None, "-", &opts)?;
            vm.ctx()
                .eval_named(&source, c"-")
                .map_err(|e| e.format_with_backtrace())?;
            Ok(())
        }
        Mode::Repl { opts } => {
            let bridge = HostBridge::new();
            let store = StoreHandle::new();
            let mut vm = boot_vm(&bridge, &store, None, "rgr-irb", &opts)?;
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
