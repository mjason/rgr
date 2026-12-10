//! End-to-end tests for `rgr init`, `.rgr/agent.rb` streaming `OpenAI` SSE +
//! `code_eval` tool loop over ACP stdio, and in-place self-edit rollback.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

fn rgr_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rgr")
}

fn unique_tmp_dir(prefix: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "{prefix}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ))
}

fn read_http_request(stream: &mut impl Read) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut content_length: Option<usize> = None;
    let mut header_end: Option<usize> = None;

    while let Ok(n) = stream.read(&mut tmp) {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);

        if header_end.is_none()
            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let end = pos + 4;
            header_end = Some(end);
            let headers = String::from_utf8_lossy(&buf[..pos]);
            for line in headers.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse::<usize>().ok();
                }
            }
        }

        if let Some(end) = header_end {
            let need = content_length.unwrap_or(0);
            if buf.len() >= end + need {
                break;
            }
        }
    }

    String::from_utf8_lossy(&buf).into_owned()
}

fn build_mock_http_response(turn: usize, req: &str) -> String {
    if turn == 2 {
        assert!(
            req.contains("\"stream\":false")
                && req.contains("\"thinking\":{\"type\":\"disabled\"}")
                && req.contains("\"response_format\":{\"type\":\"json_object\"}")
                && req.contains("Memory Compactor"),
            "compaction request unexpected:\n{req}"
        );
        let compact_payload = json!({
            "rolling_summary": "Created .rgr/lib/greet.rb and verified rgr-rsi digest.",
            "daily_note": "- Built greet.rb helper\n- Verified SHA256 digest",
            "long_term_memory": "# Long-Term Memory\n- Project uses `.rgr/lib/greet.rb` helper.\n- User prefers DeepSeek V4 with RSI memory compaction."
        });
        let body = json!({
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": compact_payload.to_string()
                }
            }]
        })
        .to_string();
        return format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
    }

    let sse_body = if turn == 0 {
        assert!(
            req.contains("\"model\":\"deepseek-flash\"")
                && req.contains("\"thinking\":{\"type\":\"enabled\"}")
                && req.contains("\"reasoning_effort\":\"high\"")
                && req.contains("## Shell Environment"),
            "first request missing DeepSeek V4 thinking params or Shell Environment:\n{req}"
        );
        let eval_code = "FileUtils.mkdir_p(File.join(rgr_dir, 'lib')); \
                         File.write(File.join(rgr_dir, 'lib', 'greet.rb'), 'GREET = :hello'); \
                         Digest::SHA256.hexdigest('rgr-rsi')[0, 12]";
        let args_json = serde_json::to_string(&json!({ "code": eval_code })).unwrap();
        let (part1, part2) = args_json.split_at(args_json.len() / 2);

        let c1 = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "reasoning_content": "thinking...",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_eval_1",
                        "type": "function",
                        "function": { "name": "code_eval", "arguments": part1 }
                    }]
                }
            }]
        });
        let c2 = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": { "arguments": part2 }
                    }]
                }
            }]
        });
        format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
    } else {
        assert!(
            req.contains("call_eval_1") && req.contains("tool") && req.contains("thinking..."),
            "second request missing tool result or reasoning_content:\n{req}"
        );
        let c1 = json!({ "choices": [{ "index": 0, "delta": { "content": "RSI " } }] });
        let c2 = json!({
            "choices": [{ "index": 0, "delta": { "content": "complete!" } }],
            "usage": { "prompt_tokens": 1234, "completion_tokens": 20, "prompt_cache_hit_tokens": 1000 }
        });
        format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
    };

    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        sse_body.len(),
        sse_body
    )
}

fn spawn_mock_openai_sse_server() -> (String, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock SSE server");
    let addr = listener.local_addr().expect("local addr");
    let turn_counter = Arc::new(AtomicUsize::new(0));
    let counter_bg = Arc::clone(&turn_counter);

    let handle = thread::spawn(move || {
        for _ in 0..3 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let req = read_http_request(&mut stream);
            let turn = counter_bg.fetch_add(1, Ordering::SeqCst);
            let resp = build_mock_http_response(turn, &req);
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    (format!("http://{addr}/v1"), turn_counter, handle)
}

fn send_rpc(stdin: &mut impl Write, msg: &Value) {
    let line = serde_json::to_string(msg).expect("serialize JSON-RPC");
    writeln!(stdin, "{line}").expect("write JSON-RPC line");
    stdin.flush().expect("flush JSON-RPC stdin");
}

fn read_until_response(reader: &mut BufReader<impl Read>, expected_id: u64) -> (Value, Vec<Value>) {
    let mut notifications = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read ACP stdout line");
        assert!(
            n > 0,
            "EOF before receiving JSON-RPC response id={expected_id}"
        );
        let msg: Value = serde_json::from_str(line.trim()).expect("parse JSON-RPC line");
        if msg.get("id").and_then(Value::as_u64) == Some(expected_id) {
            return (msg, notifications);
        }
        notifications.push(msg);
    }
}

#[test]
fn rgr_init_creates_exactly_env_and_agent_and_respects_force() {
    let tmp = unique_tmp_dir("rgr_init_test");
    fs::create_dir_all(&tmp).expect("create tmp dir");

    let out = Command::new(rgr_bin())
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let rgr_dir = tmp.join(".rgr");
    let mut entries: Vec<String> = fs::read_dir(&rgr_dir)
        .expect("read .rgr dir")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort();
    assert_eq!(entries, vec![".env", "agent.rb"]);

    // Non-destructive re-init preserves existing edits.
    fs::write(rgr_dir.join(".env"), "CUSTOM=1\n").expect("write custom .env");
    let out2 = Command::new(rgr_bin())
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("re-run rgr init");
    assert!(out2.status.success());
    assert_eq!(
        fs::read_to_string(rgr_dir.join(".env")).expect("read .env"),
        "CUSTOM=1\n"
    );

    // `--force` overwrites with fresh template.
    let out3 = Command::new(rgr_bin())
        .args(["init", "--force", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("re-run rgr init --force");
    assert!(out3.status.success());
    assert!(
        fs::read_to_string(rgr_dir.join(".env"))
            .expect("read overwritten .env")
            .contains("DEEPSEEK_API_KEY=")
    );

    let _ = fs::remove_dir_all(&tmp);
}

fn verify_shell_env_and_memory_compaction(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    sid: &str,
    tmp: &std::path::Path,
) {
    // Expired daily chunk from 2020 must have been pruned automatically on boot.
    assert!(
        !tmp.join(".rgr/memory/daily/2020-01-01.md").exists(),
        "expired >3-day daily memory file should have been pruned on startup"
    );

    // `/env` reports shell environment snapshot.
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "/env" }]
            }
        }),
    );
    let (env_resp, env_notifs) = read_until_response(stdout, 10);
    assert_eq!(env_resp["result"]["stopReason"], "end_turn");
    let env_text: String = env_notifs
        .iter()
        .filter_map(|n| {
            n.pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .collect();
    assert!(
        env_text.contains("OS / Arch:") && env_text.contains("Shell:"),
        "expected ShellEnv output from /env, got:\n{env_text}"
    );

    // `/compact` triggers an HTTP LLM compaction call and writes MEMORY.md + today's daily chunk.
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "/compact" }]
            }
        }),
    );
    let (compact_resp, compact_notifs) = read_until_response(stdout, 11);
    assert_eq!(compact_resp["result"]["stopReason"], "end_turn");
    let compact_text: String = compact_notifs
        .iter()
        .filter_map(|n| {
            n.pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .collect();
    assert!(
        compact_text.contains("Memory compacted:")
            && compact_text.contains("MEMORY.md updated: true"),
        "expected compaction summary, got:\n{compact_text}"
    );
    let ltm = fs::read_to_string(tmp.join(".rgr/memory/MEMORY.md")).expect("read MEMORY.md");
    assert!(ltm.contains("greet.rb"), "unexpected MEMORY.md:\n{ltm}");
}

fn verify_rollback_after_broken_self_edit(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    sid: &str,
    tmp: &std::path::Path,
) {
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{
                    "type": "text",
                    "text": "/eval File.write(agent_entry, \"def broken(\\n\"); self_reboot!(note: 'bad edit')"
                }]
            }
        }),
    );
    let (reboot_resp, _) = read_until_response(stdout, 4);
    assert_eq!(reboot_resp["result"]["stopReason"], "end_turn");

    // Wait briefly for the 20ms deferred reboot + broken Boot #2 + rollback Boot #3.
    thread::sleep(Duration::from_millis(250));

    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "/status" }]
            }
        }),
    );
    let (status_resp, status_notifs) = read_until_response(stdout, 5);
    assert_eq!(status_resp["result"]["stopReason"], "end_turn");

    let status_text: String = status_notifs
        .iter()
        .filter_map(|n| {
            n.pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .collect();
    assert!(
        status_text.contains("boot_count: 3"),
        "expected boot_count: 3 after rollback, got:\n{status_text}"
    );
    assert!(
        status_text.contains("/650000 tokens") && status_text.contains("1000000 ctx"),
        "expected DeepSeek 1M context window with 65% (650000) compact threshold, got:\n{status_text}"
    );
    assert!(
        status_text.contains("last_boot_error:"),
        "expected last_boot_error after rollback, got:\n{status_text}"
    );
    assert_eq!(
        fs::read_to_string(tmp.join(".rgr/agent.rb.failed")).expect("saved broken edit"),
        "def broken(\n"
    );
}

fn spawn_acp_child(tmp: &std::path::Path) -> std::process::Child {
    let mut cmd = Command::new(rgr_bin());
    cmd.arg("--acp")
        .current_dir(tmp)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for var in [
        "DEEPSEEK_API_KEY",
        "DEEPSEEK_BASE_URL",
        "DEEPSEEK_MODEL",
        "DEEPSEEK_THINKING",
        "DEEPSEEK_REASONING_EFFORT",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "LLM_API_KEY",
        "LLM_PROVIDER",
        "OPENAI_BASE_URL",
        "OPENAI_MODEL",
    ] {
        cmd.env_remove(var);
    }
    cmd.spawn().expect("spawn rgr --acp")
}

#[test]
fn rsi_agent_streams_deepseek_sse_runs_code_eval_and_rolls_back_broken_self_edit() {
    let tmp = unique_tmp_dir("rgr_rsi_e2e");
    fs::create_dir_all(&tmp).expect("create tmp dir");

    let init_out = Command::new(rgr_bin())
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    let (base_url, turn_counter, server_handle) = spawn_mock_openai_sse_server();
    // Plant an expired >3-day daily log to verify automatic 3-day TTL pruning on startup.
    let daily_dir = tmp.join(".rgr/memory/daily");
    fs::create_dir_all(&daily_dir).expect("create daily dir");
    fs::write(daily_dir.join("2020-01-01.md"), "# expired temp log\n").expect("write expired log");

    fs::write(
        tmp.join(".rgr/.env"),
        format!(
            "DEEPSEEK_API_KEY=test-deepseek-key\nDEEPSEEK_BASE_URL={base_url}\nDEEPSEEK_MODEL=deepseek-flash\nDEEPSEEK_THINKING=enabled\nDEEPSEEK_REASONING_EFFORT=high\n"
        ),
    )
    .expect("write mock .env");

    // Launch `rgr --acp` in `tmp` — auto-discovers `.rgr/agent.rb` and DeepSeek provider!
    let mut child = spawn_acp_child(&tmp);

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let (init_resp, _) = read_until_response(&mut stdout, 1);
    assert_eq!(init_resp["result"]["agentInfo"]["name"], "rgr-rsi-agent");
    assert_eq!(init_resp["result"]["agentInfo"]["provider"], "deepseek");
    assert_eq!(init_resp["result"]["agentInfo"]["model"], "deepseek-flash");

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": { "cwd": tmp.to_str().unwrap() } }),
    );
    let (sess_resp, _) = read_until_response(&mut stdout, 2);
    let sid = sess_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    send_rpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "Create greet lib and hash rgr-rsi" }]
            }
        }),
    );
    let (prompt_resp, notifs) = read_until_response(&mut stdout, 3);
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    assert_eq!(turn_counter.load(Ordering::SeqCst), 2);

    let streamed_text: String = notifs
        .iter()
        .filter_map(|n| {
            let upd = n.get("params")?.get("update")?;
            if upd.get("sessionUpdate")?.as_str()? == "agent_message_chunk" {
                upd.get("content")?.get("text")?.as_str()
            } else {
                None
            }
        })
        .collect();
    assert_eq!(streamed_text, "RSI complete!");

    let saw_thought = notifs.iter().any(|n| {
        n.pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
            == Some("agent_thought_chunk")
            && n.pointer("/params/update/content/text")
                .and_then(Value::as_str)
                == Some("thinking...")
    });
    assert!(
        saw_thought,
        "expected streamed reasoning_content thought chunk"
    );

    let saw_tool_done = notifs.iter().any(|n| {
        n.pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
            == Some("tool_call_update")
            && n.pointer("/params/update/status").and_then(Value::as_str) == Some("completed")
    });
    assert!(
        saw_tool_done,
        "expected completed tool_call_update notification"
    );
    assert_eq!(
        fs::read_to_string(tmp.join(".rgr/lib/greet.rb")).expect("greet.rb created by code_eval"),
        "GREET = :hello"
    );

    verify_shell_env_and_memory_compaction(&mut stdin, &mut stdout, &sid, &tmp);
    assert_eq!(turn_counter.load(Ordering::SeqCst), 3);

    verify_rollback_after_broken_self_edit(&mut stdin, &mut stdout, &sid, &tmp);

    drop(stdin);
    let exit_status = child.wait().expect("wait for child");
    assert!(exit_status.success());

    let _ = server_handle.join();
    let _ = fs::remove_dir_all(&tmp);
}

fn prompt_text_output(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    req_id: u64,
    sid: &str,
    text: &str,
) -> String {
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/prompt",
            "params": { "sessionId": sid, "prompt": [{ "type": "text", "text": text }] }
        }),
    );
    let (_, notifs) = read_until_response(stdout, req_id);
    notifs
        .iter()
        .filter_map(|n| {
            n.pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .collect()
}

fn verify_dsl_patches_and_source(tmp: &std::path::Path) {
    let mut child = spawn_acp_child(tmp);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let (init_resp, _) = read_until_response(&mut stdout, 1);
    assert_eq!(init_resp["result"]["agentInfo"]["name"], "rgr-rsi-agent");

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": { "cwd": tmp.to_str().unwrap() } }),
    );
    let (sess_resp, _) = read_until_response(&mut stdout, 2);
    let sid = sess_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    // 1. Custom `command "/hello"` works even though 02_broken.rb failed!
    assert_eq!(
        prompt_text_output(&mut stdin, &mut stdout, 3, &sid, "/hello Ruby"),
        "Hello, Ruby!"
    );

    // 2. `/patches` reports both the loaded patch and the isolated error.
    let patches_text = prompt_text_output(&mut stdin, &mut stdout, 4, &sid, "/patches");
    assert!(
        patches_text.contains("[ok] `01_custom.rb`")
            && patches_text.contains("[error] `02_broken.rb`")
            && patches_text.contains("boom_from_patch"),
        "unexpected /patches output:\n{patches_text}"
    );

    // 3. `eval_helper`, `Rgr::Source.method_source`, and declarative `every` timer all work!
    let eval_text = prompt_text_output(
        &mut stdin,
        &mut stdout,
        5,
        &sid,
        "/eval [double_it(21), Rgr::Source.method_source('Rgr::Agent::Base#setup_timers')[:name], Rgr::Loop.timers.map(&:name)]",
    );
    assert!(
        eval_text.contains("42")
            && eval_text.contains("agent/base")
            && eval_text.contains("patch_heartbeat"),
        "unexpected /eval output:\n{eval_text}"
    );

    // 4. Declarative `action` and `slot` work over custom RPC.
    send_rpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "rgr/ui/action",
            "params": { "action": "custom:ping", "params": { "v": 99 }, "sessionId": sid }
        }),
    );
    let (act_resp, _) = read_until_response(&mut stdout, 6);
    assert_eq!(act_resp["result"]["ok"], true);
    assert_eq!(act_resp["result"]["result"]["pong"], 99);

    send_rpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "rgr/session/replay",
            "params": { "sessionId": sid, "afterSeq": 0 }
        }),
    );
    let (rep_resp, _) = read_until_response(&mut stdout, 7);
    let slots_json = rep_resp["result"]["slots"].to_string();
    assert!(
        slots_json.contains("custom_badge") && slots_json.contains("patched"),
        "expected declarative slot in snapshot: {slots_json}"
    );

    drop(stdin);
    let exit_status = child.wait().expect("wait for first child");
    assert!(exit_status.success());
}

fn verify_cold_boot_fallback(tmp: &std::path::Path) {
    fs::write(tmp.join(".rgr/agent.rb"), "def broken_cold_boot(\n").expect("break agent.rb");
    let mut child = spawn_acp_child(tmp);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let (init_resp, _) = read_until_response(&mut stdout, 1);
    assert_eq!(init_resp["result"]["agentInfo"]["name"], "rgr-rsi-agent");
    assert_eq!(init_resp["result"]["agentInfo"]["bootCount"], 2);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": { "cwd": tmp.to_str().unwrap() } }),
    );
    let (sess_resp, _) = read_until_response(&mut stdout, 2);
    let sid = sess_resp["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();

    let status = prompt_text_output(&mut stdin, &mut stdout, 3, &sid, "/status");
    assert!(
        status.contains("Rgr::Agent::Base") && status.contains("last_boot_error:"),
        "expected fallback Base status with last_boot_error, got:\n{status}"
    );

    drop(stdin);
    let exit = child.wait().expect("wait for fallback child");
    assert!(exit.success());
}

#[test]
fn rails_style_subclass_dsl_source_introspection_patch_isolation_and_cold_fallback() {
    let tmp = unique_tmp_dir("rgr_rails_rsi");
    fs::create_dir_all(&tmp).expect("create tmp dir");

    let init_out = Command::new(rgr_bin())
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    let entry_src = fs::read_to_string(tmp.join(".rgr/agent.rb")).expect("read agent.rb");
    assert!(
        entry_src.contains("class Agent < Rgr::Agent::Base") && entry_src.lines().count() < 80,
        "expected thin Rails-style Agent < Rgr::Agent::Base template"
    );

    let patches_dir = tmp.join(".rgr/patches");
    fs::create_dir_all(&patches_dir).expect("create patches dir");
    fs::write(
        patches_dir.join("01_custom.rb"),
        r#"
class Agent
  command "/hello", desc: "Greet" do |args|
    "Hello, #{args.empty? ? 'world' : args}!"
  end

  eval_helper :double_it do |n|
    n.to_i * 2
  end

  action "custom:ping" do |params, _sid|
    { pong: params["v"] }
  end

  slot :sidebar, id: "custom_badge", title: "Custom", order: 90 do |_sess|
    card(compact: true) { badge("patched") }
  end

  every 60, name: "patch_heartbeat", immediate: true do |_timer|
    # no-op background tick
  end
end
"#,
    )
    .expect("write 01_custom.rb");
    fs::write(
        patches_dir.join("02_broken.rb"),
        "raise 'boom_from_patch'\n",
    )
    .expect("write 02_broken.rb");

    verify_dsl_patches_and_source(&tmp);
    verify_cold_boot_fallback(&tmp);

    let _ = fs::remove_dir_all(&tmp);
}
