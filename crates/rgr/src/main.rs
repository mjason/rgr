//! `rgr` Rust host binary.
//!
//! Embeds the official C mruby VM, mounts Rust capability crates via
//! `HostModule`, and delegates application logic to mruby scripts.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use rgr_core::RuntimeConfig;
use rgr_http::HttpModule;
use rgr_mruby::Vm;
use rgr_rt::RtModule;
use rgr_std::StdModule;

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

fn run() -> Result<(), String> {
    let config = RuntimeConfig::default();
    let mode = parse_args(&config)?;

    if matches!(mode, Mode::Help) {
        print_usage();
        return Ok(());
    }

    let vm = Vm::new().map_err(|e| e.format_with_backtrace())?;

    // Mount Rust host capability crates into the embedded mruby VM.
    vm.mount(&StdModule)
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&RtModule)
        .map_err(|e| e.format_with_backtrace())?;
    vm.mount(&HttpModule)
        .map_err(|e| e.format_with_backtrace())?;

    match mode {
        Mode::File(path) => {
            vm.eval_file(path)
                .map_err(|e| e.format_with_backtrace())?;
        }
        Mode::Eval(code) => {
            vm.eval(&code).map_err(|e| e.format_with_backtrace())?;
        }
        Mode::Help => unreachable!(),
    }

    Ok(())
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
