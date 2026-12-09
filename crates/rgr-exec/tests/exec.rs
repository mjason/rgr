use std::time::{Duration, Instant};

use rgr_exec::ExecModule;
use rgr_mruby::Vm;
use rgr_rt::RtModule;

fn new_vm() -> Vm {
    let vm = Vm::new().expect("open mruby VM");
    vm.mount(&RtModule).expect("mount RtModule");
    vm.mount(&ExecModule).expect("mount ExecModule");
    vm
}

#[test]
fn supports_sync_exec_features() {
    let vm = new_vm();

    let out = vm
        .eval(
            r#"
            # 1. Basic shell command + env + stdin
            r1 = Rgr::Exec.run("echo $GREETING; cat", env: { GREETING: "hi_rgr" }, stdin: "from_stdin\n")
            raise "expected success: #{r1.inspect}" unless r1.success?
            raise "bad stdout: #{r1.stdout.inspect}" unless r1.stdout == "hi_rgr\nfrom_stdin\n"

            # 2. Direct args (no shell) + non-zero exit
            r2 = Rgr::Exec.run("/bin/sh", args: ["-c", "echo err >&2; exit 7"])
            raise "expected failure" if r2.success?
            raise "bad exit_code: #{r2.exit_code}" unless r2.exit_code == 7
            raise "bad stderr: #{r2.stderr.inspect}" unless r2.stderr == "err\n"

            # 3. Output truncation cap
            r3 = Rgr::Exec.run("printf '%0200d' 0", max_output_bytes: 32)
            raise "expected truncated" unless r3.truncated?
            raise "expected <= 32 bytes, got #{r3.stdout.bytesize}" unless r3.stdout.bytesize == 32

            # 4. Sync timeout kills process group
            r4 = Rgr::Exec.run("sleep 5", timeout_ms: 80)
            raise "expected timed_out" unless r4.timed_out?
            raise "expected not success" if r4.success?

            "sync_exec_ok"
            "#,
        )
        .unwrap_or_else(|e| panic!("sync exec test failed:\n{}", e.format_with_backtrace()));

    assert_eq!(out.to_string_lossy().as_deref(), Some("sync_exec_ok"));
}

#[test]
fn supports_async_parallel_streaming_and_cancel_exec() {
    let vm = new_vm();
    let start = Instant::now();

    let out = vm
        .eval(
            r#"
            Rgr::Loop.run do
              # 1. Parallel commands via await_all
              tasks = [1, 2, 3].map do |i|
                Rgr::Loop.spawn do
                  res = Rgr::Exec.run("sleep 0.08; echo done-#{i}")
                  raise "cmd failed" unless res.success?
                  res.stdout.strip
                end
              end
              results = Rgr::Loop.await_all(tasks)
              raise "bad parallel results: #{results.inspect}" unless results == ["done-1", "done-2", "done-3"]

              # 2. Streaming spawn + interactive write_stdin / close_stdin + stdout/stderr
              proc_h = Rgr::Exec.spawn("/bin/sh", args: ["-c", "read line; echo out:$line; echo err:$line >&2"])
              proc_h.write_stdin("hello_pipe\n")
              proc_h.close_stdin

              seen = []
              res = proc_h.each_output do |stream, chunk|
                seen << [stream, chunk.strip]
              end
              raise "expected success" unless res.success?
              raise "bad stdout: #{res.stdout.inspect}" unless res.stdout.strip == "out:hello_pipe"
              raise "bad stderr: #{res.stderr.inspect}" unless res.stderr.strip == "err:hello_pipe"
              raise "expected streamed chunks" if seen.empty?

              # 3. CancelToken kills long-running child process group mid-flight
              cancel = Rgr::CancelToken.new
              Rgr::Loop.spawn do
                Rgr::Loop.sleep(60)
                cancel.cancel!
              end
              r_cancel = Rgr::Exec.run("sleep 10", cancel: cancel)
              raise "expected cancelled" unless r_cancel.cancelled?
              raise "expected not success" if r_cancel.success?

              "async_exec_ok"
            end
            "#,
        )
        .unwrap_or_else(|e| panic!("async exec test failed:\n{}", e.format_with_backtrace()));

    assert_eq!(out.to_string_lossy().as_deref(), Some("async_exec_ok"));
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "async exec test took too long: {:?}",
        start.elapsed()
    );
}
