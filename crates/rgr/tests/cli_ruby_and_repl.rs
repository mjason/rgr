//! End-to-end CLI tests for Ruby code execution (`-e`, `-`, `-I`, `-r`, `ARGV`,
//! `$0`) and the `irb`-like REPL (`rgr irb` / `rgr repl`).

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

fn rgr_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rgr")
}

#[test]
fn cli_supports_multiple_eval_flags_and_argv() {
    let output = Command::new(rgr_bin())
        .args([
            "-e",
            "x = 20",
            "-e",
            "puts [x + 22, $0, ARGV].inspect",
            "--",
            "alpha",
            "beta",
        ])
        .output()
        .expect("run rgr -e");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), r#"[42, "-e", ["alpha", "beta"]]"#);
}

#[test]
fn cli_reads_ruby_from_stdin_with_dash() {
    let mut child = Command::new(rgr_bin())
        .args(["-", "hello"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rgr -");

    {
        let stdin = child.stdin.as_mut().expect("stdin handle");
        stdin
            .write_all(b"puts \"#{$0}:#{ARGV.first}:#{Digest::SHA256.hexdigest('abc')[0, 8]}\"\n")
            .expect("write ruby to stdin");
    }

    let output = child.wait_with_output().expect("wait for rgr -");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "-:hello:ba7816bf"
    );
}

#[test]
fn cli_supports_load_path_and_pre_require() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "rgr_cli_load_path_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    fs::create_dir_all(&tmp_dir).expect("create temp dir");
    let lib_file = tmp_dir.join("greeter.rb");
    fs::write(
        &lib_file,
        "module Greeter\n  def self.hi(name)\n    \"hi #{name}\"\n  end\nend\n",
    )
    .expect("write greeter.rb");

    let output = Command::new(rgr_bin())
        .args([
            "-I",
            tmp_dir.to_str().expect("utf8 path"),
            "-r",
            "greeter",
            "-e",
            "puts Greeter.hi('rgr')",
        ])
        .output()
        .expect("run rgr -I -r -e");

    let _ = fs::remove_dir_all(&tmp_dir);

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hi rgr");
}

#[test]
fn cli_irb_repl_evaluates_multiline_persists_locals_and_underscore() {
    let mut child = Command::new(rgr_bin())
        .arg("irb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rgr irb");

    {
        let stdin = child.stdin.as_mut().expect("stdin handle");
        stdin
            .write_all(
                b"a = 10\n\
                  def add(x, y)\n\
                    x + y\n\
                  end\n\
                  add(a, 32)\n\
                  _ * 2\n\
                  Time.utc(2026, 12, 9).strftime('%Y-%m-%d')\n\
                  exit\n",
            )
            .expect("write repl input");
    }

    let output = child.wait_with_output().expect("wait for rgr irb");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        lines,
        vec!["=> 10", "=> :add", "=> 42", "=> 84", r#"=> "2026-12-09""#,]
    );
}

#[test]
fn cli_rejects_conflicting_acp_eval_and_supports_tui_help() {
    let conflict = Command::new(rgr_bin())
        .args(["--acp", "-e", "puts 1"])
        .output()
        .expect("run rgr --acp -e");
    assert!(!conflict.status.success());
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("cannot be combined"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&conflict.stderr)
    );

    let help = Command::new(rgr_bin())
        .args(["--tui", "--help"])
        .output()
        .expect("run rgr --tui --help");
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage:"));
}
