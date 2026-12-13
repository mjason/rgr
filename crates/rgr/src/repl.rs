//! Interactive `irb`-like REPL (`rgr irb` / `rgr repl`) powered by `rustyline`
//! and `rgr_mruby::ReplSession`.

use std::env;
use std::io::{self, BufRead, IsTerminal};
use std::path::PathBuf;

use rgr_mruby::{ReplOutcome, ReplSession, Vm};
use rustyline::DefaultEditor;
use rustyline::error::ReadlineError;

fn history_path() -> Option<PathBuf> {
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".rgr_history"))
}

enum LineAction {
    /// Blank line or incomplete multi-line construct; keep reading.
    Continue,
    /// Complete snippet was evaluated (successfully or with an error).
    Evaluated(String),
    /// User typed `exit` or `quit` at a fresh prompt.
    Exit,
}

fn process_line(repl: &mut ReplSession<'_>, buffer: &mut String, line: &str) -> LineAction {
    if buffer.is_empty() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return LineAction::Continue;
        }
        if matches!(trimmed, "exit" | "quit") {
            return LineAction::Exit;
        }
    }

    if !buffer.is_empty() {
        buffer.push('\n');
    }
    buffer.push_str(line);

    match repl.eval(buffer) {
        ReplOutcome::Incomplete => LineAction::Continue,
        ReplOutcome::Value(inspected) => {
            println!("=> {inspected}");
            LineAction::Evaluated(std::mem::take(buffer))
        }
        ReplOutcome::SyntaxError {
            line: err_line,
            column,
            message,
        } => {
            eprintln!("SyntaxError (line {err_line}:{column}): {message}");
            LineAction::Evaluated(std::mem::take(buffer))
        }
        ReplOutcome::Exception(err) => {
            eprintln!("{}", err.format_with_backtrace());
            LineAction::Evaluated(std::mem::take(buffer))
        }
        _ => LineAction::Evaluated(std::mem::take(buffer)),
    }
}

/// Run an interactive (or piped non-TTY) `irb`-style REPL on the given booted VM.
///
/// # Errors
/// Returns an error string if initializing the REPL compile context or line
/// editor fails.
pub(crate) fn run_repl(vm: &mut Vm) -> Result<(), String> {
    if io::stdin().is_terminal() {
        run_interactive(vm)
    } else {
        run_piped(vm)
    }
}

fn run_interactive(vm: &mut Vm) -> Result<(), String> {
    let mut repl = vm
        .repl_session(c"(rgr-irb)")
        .map_err(|e| e.format_with_backtrace())?;
    let mut editor =
        DefaultEditor::new().map_err(|e| format!("failed to initialize line editor: {e}"))?;

    let hist_file = history_path();
    if let Some(ref path) = hist_file {
        let _ = editor.load_history(path);
    }

    println!(
        "rgr {} (embedded mruby 4.1.1) — type `exit`, `quit`, or Ctrl-D to exit; `Rgr::Docs.list` for API docs.",
        rgr_core::VERSION
    );

    let mut buffer = String::new();
    let mut line_no: usize = 1;

    loop {
        let prompt = if buffer.is_empty() {
            format!("rgr(main):{line_no:03}> ")
        } else {
            format!("rgr(main):{line_no:03}* ")
        };

        match editor.readline(&prompt) {
            Ok(line) => match process_line(&mut repl, &mut buffer, &line) {
                LineAction::Continue => {}
                LineAction::Evaluated(entry) => {
                    let _ = editor.add_history_entry(entry);
                    line_no += 1;
                }
                LineAction::Exit => break,
            },
            Err(ReadlineError::Interrupted) => {
                if buffer.is_empty() {
                    eprintln!("^C");
                } else {
                    buffer.clear();
                    eprintln!("^C (cleared multi-line input)");
                }
            }
            Err(ReadlineError::Eof) => {
                println!();
                break;
            }
            Err(err) => {
                return Err(format!("REPL read error: {err}"));
            }
        }
    }

    if let Some(ref path) = hist_file {
        let _ = editor.save_history(path);
    }

    Ok(())
}

fn run_piped(vm: &mut Vm) -> Result<(), String> {
    let mut repl = vm
        .repl_session(c"(rgr-irb)")
        .map_err(|e| e.format_with_backtrace())?;
    let stdin = io::stdin();
    let mut buffer = String::new();

    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("failed to read stdin: {e}"))?;
        if matches!(
            process_line(&mut repl, &mut buffer, &line),
            LineAction::Exit
        ) {
            break;
        }
    }

    if !buffer.trim().is_empty() {
        eprintln!("SyntaxError: unexpected end of input");
    }

    Ok(())
}
