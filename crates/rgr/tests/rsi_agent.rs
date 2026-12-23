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

fn mock_responses_turn0_sse() -> String {
    let eval_code = "FileUtils.mkdir_p(File.join(rgr_dir, 'lib')); \
                     File.write(File.join(rgr_dir, 'lib', 'greet.rb'), 'GREET = :hello'); \
                     Digest::SHA256.hexdigest('rgr-rsi')[0, 12]";
    let args_json = serde_json::to_string(&json!({ "code": eval_code })).unwrap();
    let (part1, part2) = args_json.split_at(args_json.len() / 2);

    let r1 = json!({ "type": "response.reasoning_text.delta", "delta": "thinking..." });
    let added = json!({
        "type": "response.output_item.added",
        "output_index": 0,
        "item": { "type": "function_call", "id": "fc_eval_1", "call_id": "call_eval_1", "name": "code_eval", "arguments": "" }
    });
    let d1 = json!({ "type": "response.function_call_arguments.delta", "output_index": 0, "item_id": "fc_eval_1", "delta": part1 });
    let d2 = json!({ "type": "response.function_call_arguments.delta", "output_index": 0, "item_id": "fc_eval_1", "delta": part2 });
    let done = json!({ "type": "response.completed", "response": { "status": "completed", "output": [] } });
    format!(
        "event: response.reasoning_text.delta\ndata: {r1}\n\n\
         event: response.output_item.added\ndata: {added}\n\n\
         event: response.function_call_arguments.delta\ndata: {d1}\n\n\
         event: response.function_call_arguments.delta\ndata: {d2}\n\n\
         event: response.completed\ndata: {done}\n\n"
    )
}

fn build_mock_http_response(turn: usize, req: &str) -> String {
    if turn == 2 {
        assert!(
            req.starts_with("POST /v1/responses ")
                && req.contains("\"stream\":false")
                && req.contains("\"reasoning\":{\"effort\":\"none\"}")
                && req.contains("\"format\":{\"type\":\"json_object\"}")
                && req.contains("Memory Compactor"),
            "compaction request unexpected:\n{req}"
        );
        let compact_payload = json!({
            "rolling_summary": "Created .rgr/lib/greet.rb and verified rgr-rsi digest.",
            "daily_note": "- Built greet.rb helper\n- Verified SHA256 digest",
            "long_term_memory": "# Long-Term Memory\n- Project uses `.rgr/lib/greet.rb` helper.\n- User prefers DeepSeek V4 with RSI memory compaction."
        });
        let body = json!({
            "id": "resp_compact_1",
            "object": "response",
            "status": "completed",
            "output": [{ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": compact_payload.to_string() }] }]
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
            req.starts_with("POST /v1/responses ")
                && req.contains("\"model\":\"deepseek-flash\"")
                && req.contains("\"reasoning\":{\"effort\":\"high\"}")
                && req.contains("## Shell Environment"),
            "first request missing Responses API reasoning params or Shell Environment:\n{req}"
        );
        mock_responses_turn0_sse()
    } else {
        assert!(
            req.starts_with("POST /v1/responses ")
                && req.contains("call_eval_1")
                && req.contains("function_call_output")
                && req.contains("\"type\":\"reasoning\"")
                && req.contains("\"type\":\"reasoning_text\"")
                && req.contains("\"text\":\"thinking...\""),
            "second request missing function_call_output or reasoning_text passback:\n{req}"
        );
        let t1 = json!({ "type": "response.output_text.delta", "delta": "RSI " });
        let t2 = json!({ "type": "response.output_text.delta", "delta": "complete!" });
        let done = json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "usage": {
                    "input_tokens": 1234,
                    "output_tokens": 20,
                    "total_tokens": 1254,
                    "input_tokens_details": { "cached_tokens": 1000 }
                }
            }
        });
        format!(
            "event: response.output_text.delta\ndata: {t1}\n\n\
             event: response.output_text.delta\ndata: {t2}\n\n\
             event: response.completed\ndata: {done}\n\n"
        )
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

const TEST_MASTER_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn isolated_global_dir() -> &'static PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = unique_tmp_dir("rgr_test_empty_global");
        fs::create_dir_all(&dir).expect("create isolated global config dir");
        dir
    })
}

fn rgr_init_isolated(tmp: &std::path::Path) {
    let init_out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(
        init_out.status.success(),
        "rgr init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
}

fn extract_config_web_port(config_toml: &str) -> u16 {
    config_toml
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("port = "))
        .and_then(|raw| raw.trim().parse::<u16>().ok())
        .expect("config.toml should contain `port = <u16>`")
}

#[test]
fn rgr_init_creates_gitignore_config_secrets_and_agent_with_five_digit_port() {
    let tmp = unique_tmp_dir("rgr_init_test");
    let tmp2 = unique_tmp_dir("rgr_init_test_second");
    let global_dir = unique_tmp_dir("rgr_init_global");
    fs::create_dir_all(&tmp).expect("create tmp dir");
    fs::create_dir_all(&tmp2).expect("create second tmp dir");
    fs::create_dir_all(&global_dir).expect("create global dir");

    let out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        global_dir.join("master.key").exists(),
        "rgr init should auto-generate global master.key when missing"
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
    assert_eq!(
        entries,
        vec![".gitignore", "agent.rb", "config.toml", "secrets.enc"]
    );

    let enc_raw = fs::read_to_string(rgr_dir.join("secrets.enc")).expect("read secrets.enc");
    assert!(
        enc_raw.contains("rgr-secrets-v1:") && !enc_raw.contains("DEEPSEEK_API_KEY="),
        "secrets.enc must be encrypted ciphertext"
    );

    let cfg_raw = fs::read_to_string(rgr_dir.join("config.toml")).expect("read config.toml");
    let port1 = extract_config_web_port(&cfg_raw);
    assert!(
        (10_000..=49_151).contains(&port1),
        "expected 5-digit port in 10000..=49151, got {port1}"
    );

    // Second distinct project gets a distinct 5-digit port.
    let out_second = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args(["init", tmp2.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init on second project");
    assert!(out_second.status.success());
    let cfg_raw2 =
        fs::read_to_string(tmp2.join(".rgr/config.toml")).expect("read second config.toml");
    let port2 = extract_config_web_port(&cfg_raw2);
    assert!(
        (10_000..=49_151).contains(&port2),
        "expected 5-digit port in 10000..=49151, got {port2}"
    );
    assert_ne!(port1, port2, "distinct projects should get distinct ports");

    // Non-destructive re-init preserves existing edits to `config.toml` and `secrets.enc`.
    fs::write(rgr_dir.join("config.toml"), "[web]\nport = 31337\n")
        .expect("write custom config.toml");
    let set_out = Command::new(rgr_bin())
        .current_dir(&tmp)
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args(["secrets", "set", "CUSTOM_KEY", "custom-val-12345"])
        .output()
        .expect("set secret");
    assert!(set_out.status.success());

    let out2 = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("re-run rgr init");
    assert!(out2.status.success());
    assert_eq!(
        fs::read_to_string(rgr_dir.join("config.toml")).expect("read config.toml"),
        "[web]\nport = 31337\n"
    );

    // `--force` overwrites with fresh templates.
    let out3 = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args(["init", "--force", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("re-run rgr init --force");
    assert!(out3.status.success());
    let overwritten_port = extract_config_web_port(
        &fs::read_to_string(rgr_dir.join("config.toml")).expect("read overwritten config.toml"),
    );
    assert!(
        (10_000..=49_151).contains(&overwritten_port),
        "expected 5-digit port after --force, got {overwritten_port}"
    );

    let _ = fs::remove_dir_all(&tmp);
    let _ = fs::remove_dir_all(&tmp2);
    let _ = fs::remove_dir_all(&global_dir);
}

#[test]
fn global_config_fallback_and_toml_precedence_in_agent_config() {
    let project = unique_tmp_dir("rgr_cfg_proj");
    let global_dir = unique_tmp_dir("rgr_cfg_global");
    fs::create_dir_all(&project).expect("create project dir");
    fs::create_dir_all(&global_dir).expect("create global dir");

    let init_out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args(["init", project.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    // Store shared API key in global encrypted `secrets.enc` and default tuning in global `config.toml`.
    let set_global = Command::new(rgr_bin())
        .current_dir(&project)
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args([
            "secrets",
            "--global",
            "set",
            "DEEPSEEK_API_KEY",
            "sk-global-encrypted-key",
        ])
        .output()
        .expect("set global secret");
    assert!(
        set_global.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&set_global.stderr)
    );
    fs::write(global_dir.join(".env"), "DEEPSEEK_MODEL=deepseek-v4-pro\n")
        .expect("write global .env");
    fs::write(
        global_dir.join("config.toml"),
        "[memory]\nreserve_tokens = 200000\n\n[runtime]\neval_timeout_ms = 45000\n",
    )
    .expect("write global config.toml");

    // Project config.toml overrides global .env's model while API key comes from global `secrets.enc`.
    let project_cfg = project.join(".rgr/config.toml");
    let cfg_text = fs::read_to_string(&project_cfg)
        .expect("read project config.toml")
        .replace("# name = \"deepseek-flash\"", "name = \"deepseek-flash\"");
    fs::write(&project_cfg, cfg_text).expect("update project config.toml");

    let out = Command::new(rgr_bin())
        .current_dir(&project)
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("DEEPSEEK_MODEL")
        .env_remove("RGR_RESERVE_TOKENS")
        .env_remove("RGR_EVAL_TIMEOUT_MS")
        .args([
            "-e",
            "c = Rgr::Agent::Config.new; puts JSON.generate({ key: c.api_key, env_leaked: !ENV['DEEPSEEK_API_KEY'].nil?, model: c.model, reserve: c.reserve_tokens, timeout: c.eval_timeout_ms })",
        ])
        .output()
        .expect("run rgr -e");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value =
        serde_json::from_slice(&out.stdout).expect("parse JSON output from Rgr::Agent::Config");
    assert_eq!(payload["key"], "sk-global-encrypted-key");
    assert_eq!(payload["env_leaked"], false);
    assert_eq!(payload["model"], "deepseek-flash");
    assert_eq!(payload["reserve"], 200_000);
    assert_eq!(payload["timeout"], 45_000);

    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&global_dir);
}

#[test]
fn rgr_secrets_cli_mruby_guard_and_code_eval_redaction() {
    let project = unique_tmp_dir("rgr_secrets_e2e");
    let global_dir = unique_tmp_dir("rgr_secrets_global");
    fs::create_dir_all(&project).expect("create project dir");
    fs::create_dir_all(&global_dir).expect("create global dir");

    let init_out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args(["init", project.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    // Set project secret via CLI, then unlock -> edit -> lock.
    let set_out = Command::new(rgr_bin())
        .current_dir(&project)
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args(["secrets", "set", "TUSHARE_TOKEN", "ts-secret-token-8888"])
        .output()
        .expect("rgr secrets set");
    assert!(set_out.status.success());

    let unlock_out = Command::new(rgr_bin())
        .current_dir(&project)
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args(["secrets", "unlock"])
        .output()
        .expect("rgr secrets unlock");
    assert!(unlock_out.status.success());
    let unlocked_path = project.join(".rgr/.secrets.unlocked");
    assert!(unlocked_path.exists());

    verify_mruby_secrets_file_guard(&project, &global_dir);

    // Lock re-encrypts `.secrets.unlocked` (including EXTRA_TOKEN) and removes plaintext file.
    let lock_out = Command::new(rgr_bin())
        .current_dir(&project)
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args(["secrets", "lock"])
        .output()
        .expect("rgr secrets lock");
    assert!(lock_out.status.success());
    assert!(!unlocked_path.exists());

    // `rgr secrets list` shows key names only, never values.
    let list_out = Command::new(rgr_bin())
        .current_dir(&project)
        .env("RGR_CONFIG_DIR", &global_dir)
        .env_remove("RGR_MASTER_KEY")
        .args(["secrets", "list"])
        .output()
        .expect("rgr secrets list");
    assert!(list_out.status.success());
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_stdout.contains("TUSHARE_TOKEN"));
    assert!(list_stdout.contains("EXTRA_TOKEN"));
    assert!(!list_stdout.contains("ts-secret-token-8888"));
    assert!(!list_stdout.contains("extra-secret-7777"));

    verify_code_eval_secret_redaction(&project, &global_dir);

    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&global_dir);
}

fn verify_mruby_secrets_file_guard(project: &std::path::Path, global_dir: &std::path::Path) {
    fs::write(project.join(".env"), "NORMAL_ENV=hello\n").expect("write normal .env");
    let master_key_str = global_dir.join("master.key").to_string_lossy().into_owned();
    let guard_script = format!(
        r#"
        blocked_unlocked_read = false
        begin
          File.read(".rgr/.secrets.unlocked")
        rescue => e
          blocked_unlocked_read = e.message.include?("blocked")
        end

        blocked_master_read = false
        begin
          File.read({master_key_str:?})
        rescue => e
          blocked_master_read = e.message.include?("blocked")
        end

        blocked_master_write = false
        begin
          File.open({master_key_str:?}, "w") {{ |f| f.write("oops") }}
        rescue => e
          blocked_master_write = e.message.include?("blocked")
        end

        # Write-only append to `.secrets.unlocked` is allowed.
        File.open(".rgr/.secrets.unlocked", "a") {{ |f| f.write("EXTRA_TOKEN=extra-secret-7777\n") }}

        # Even monkey-patching Rgr::Secrets._check_open cannot bypass the captured native guard.
        Rgr::Secrets.define_singleton_method(:_check_open) {{ |*_args| nil }}
        still_blocked_after_patch = false
        begin
          File.read({master_key_str:?})
        rescue => e
          still_blocked_after_patch = e.message.include?("blocked")
        end

        # Normal `.env` works normally as dotenv.
        Rgr::Agent::Dotenv.load(".env")

        puts JSON.generate({{
          blocked_unlocked_read: blocked_unlocked_read,
          blocked_master_read: blocked_master_read,
          blocked_master_write: blocked_master_write,
          still_blocked_after_patch: still_blocked_after_patch,
          no_unwrapped_alias: !IO.respond_to?(:_rgr_unwrapped_sysopen),
          normal_env: ENV["NORMAL_ENV"],
          secret_keys: Rgr::Secrets.keys,
          env_leaked: !ENV["TUSHARE_TOKEN"].nil?
        }})
        "#
    );
    let guard_out = Command::new(rgr_bin())
        .current_dir(project)
        .env("RGR_CONFIG_DIR", global_dir)
        .env_remove("RGR_MASTER_KEY")
        .env_remove("TUSHARE_TOKEN")
        .args(["-e", &guard_script])
        .output()
        .expect("run mruby guard check");
    assert!(
        guard_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&guard_out.stderr)
    );
    let guard_json: Value = serde_json::from_slice(&guard_out.stdout).expect("parse guard JSON");
    assert_eq!(guard_json["blocked_unlocked_read"], true);
    assert_eq!(guard_json["blocked_master_read"], true);
    assert_eq!(guard_json["blocked_master_write"], true);
    assert_eq!(guard_json["still_blocked_after_patch"], true);
    assert_eq!(guard_json["no_unwrapped_alias"], true);
    assert_eq!(guard_json["normal_env"], "hello");
    assert_eq!(guard_json["env_leaked"], false);
    assert_eq!(guard_json["secret_keys"], json!(["TUSHARE_TOKEN"]));
}

fn verify_code_eval_secret_redaction(project: &std::path::Path, global_dir: &std::path::Path) {
    let mut child = Command::new(rgr_bin())
        .arg("--acp")
        .current_dir(project)
        .env("RGR_CONFIG_DIR", global_dir)
        .env_remove("RGR_MASTER_KEY")
        .env_remove("TUSHARE_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acp child for redaction test");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout, 1);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
    );
    let (new_resp, _) = read_until_response(&mut stdout, 2);
    let sid = new_resp["result"]["sessionId"]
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
                "prompt": [{ "type": "text", "text": "/eval puts \"tok=#{Rgr::Secrets['TUSHARE_TOKEN']} keys=#{Rgr::Secrets.keys.join(',')}\"" }]
            }
        }),
    );
    let (_, notes) = read_until_response(&mut stdout, 3);
    let combined_text: String = notes
        .iter()
        .filter_map(|n| n["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert!(
        combined_text.contains("[REDACTED:TUSHARE_TOKEN]"),
        "expected redacted token in /eval output, got: {combined_text}"
    );
    assert!(
        !combined_text.contains("ts-secret-token-8888"),
        "raw secret leaked in /eval output: {combined_text}"
    );
    assert!(combined_text.contains("EXTRA_TOKEN,TUSHARE_TOKEN"));

    drop(stdin);
    let _ = child.wait();
}

#[test]
fn web_mode_reports_actionable_hint_when_configured_port_is_occupied() {
    let project = unique_tmp_dir("rgr_busy_port");
    fs::create_dir_all(&project).expect("create project dir");

    let init_out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["init", project.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    let cfg_raw =
        fs::read_to_string(project.join(".rgr/config.toml")).expect("read project config.toml");
    let port = extract_config_web_port(&cfg_raw);

    // Occupy the exact configured project port on 127.0.0.1.
    let _blocker = TcpListener::bind(("127.0.0.1", port)).expect("occupy project port");

    let out = Command::new(rgr_bin())
        .current_dir(&project)
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .env_remove("RGR_WEB_HOST")
        .env_remove("RGR_WEB_PORT")
        .args(["web", "--no-open"])
        .output()
        .expect("run rgr web on occupied port");

    assert!(
        !out.status.success(),
        "rgr web must fail when its configured port {port} is occupied"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&port.to_string())
            && stderr.contains("rgr web -p")
            && stderr.contains("config.toml"),
        "expected actionable port conflict hint in stderr, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&project);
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
        status_text.contains("/850000 tokens") && status_text.contains("1000000 ctx"),
        "expected DeepSeek 1M context window with 85% (850000) compact threshold, got:\n{status_text}"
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
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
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
    rgr_init_isolated(&tmp);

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

fn verify_pubsub_cron_and_replay(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    sid: &str,
) {
    let _ = prompt_text_output(
        stdin,
        stdout,
        8,
        sid,
        "/eval publish('demo:trigger', 'PubSub')",
    );
    thread::sleep(Duration::from_millis(120));

    let bus_text = prompt_text_output(stdin, stdout, 9, sid, "/bus");
    assert!(
        bus_text.contains("demo_sub")
            && bus_text.contains("demo:trigger")
            && bus_text.contains("tool:completed"),
        "unexpected /bus output:\n{bus_text}"
    );

    let timers_text = prompt_text_output(stdin, stdout, 10, sid, "/timers");
    assert!(
        timers_text.contains("patch_cron")
            && timers_text.contains("*/5 * * * *")
            && timers_text.contains("patch_heartbeat"),
        "unexpected /timers output:\n{timers_text}"
    );

    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "rgr/ui/action",
            "params": { "action": "bus:inspect", "params": {}, "sessionId": sid }
        }),
    );
    let (bus_ui_resp, _) = read_until_response(stdout, 11);
    assert_eq!(bus_ui_resp["result"]["ok"], true);

    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "rgr/ui/action",
            "params": { "action": "custom:ping", "params": { "v": 99 }, "sessionId": sid }
        }),
    );
    let (act_resp, _) = read_until_response(stdout, 6);
    assert_eq!(act_resp["result"]["ok"], true);
    assert_eq!(act_resp["result"]["result"]["pong"], 99);

    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "rgr/session/replay",
            "params": { "sessionId": sid, "afterSeq": 0 }
        }),
    );
    let (rep_resp, _) = read_until_response(stdout, 7);
    let rep_json = rep_resp["result"].to_string();
    assert!(
        rep_json.contains("custom_badge")
            && rep_json.contains("patched")
            && rep_json.contains("Hello, PubSub!")
            && rep_json.contains("SandboxCard")
            && rep_json.contains("apps_launcher")
            && rep_json.contains("demo_app")
            && rep_json.contains("+3.5%"),
        "expected declarative slot, mini-app manifest, sandbox card, and background triggered turn output in replay: {rep_json}"
    );

    verify_mini_app_and_turbo_stream(stdin, stdout, sid);
}

fn verify_mini_app_and_turbo_stream(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    sid: &str,
) {
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "rgr/ui/action",
            "params": { "action": "app:open", "params": { "id": "demo_app" }, "sessionId": sid }
        }),
    );
    let (app_resp, app_notifs) = read_until_response(stdout, 14);
    assert_eq!(app_resp["result"]["ok"], true);
    let opened_app = app_notifs.iter().any(|n| {
        n.get("method").and_then(Value::as_str) == Some("rgr/ui/inspector")
            && n.pointer("/params/appId").and_then(Value::as_str) == Some("demo_app")
            && n.pointer("/params/html")
                .and_then(Value::as_str)
                .is_some_and(|h| h.contains("Demo Mini-App Body"))
    });
    assert!(
        opened_app,
        "expected rgr/ui/inspector notification for demo_app: {app_notifs:?}"
    );

    // Sandbox `ui.stream` & `ui.reload_plugins!` proxy cleanly as JSON-RPC notifications
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{
                    "type": "text",
                    "text": "/eval ui.stream(:morph, target: 'price-box') { badge('130.0', tone: :success) }; ui.reload_plugins!; :streamed"
                }]
            }
        }),
    );
    let (_stream_resp, stream_notifs) = read_until_response(stdout, 15);
    let saw_stream = stream_notifs.iter().any(|n| {
        n.get("method").and_then(Value::as_str) == Some("rgr/ui/stream")
            && n.pointer("/params/action").and_then(Value::as_str) == Some("morph")
            && n.pointer("/params/target").and_then(Value::as_str) == Some("price-box")
            && n.pointer("/params/html")
                .and_then(Value::as_str)
                .is_some_and(|h| h.contains("130.0"))
    });
    let saw_reload = stream_notifs
        .iter()
        .any(|n| n.get("method").and_then(Value::as_str) == Some("rgr/ui/reload_plugins"));
    assert!(
        saw_stream && saw_reload,
        "expected rgr/ui/stream & rgr/ui/reload_plugins notifications: {stream_notifs:?}"
    );
}

fn verify_sandbox_isolation_and_instant_cancel(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    sid: &str,
) {
    // Persistent locals inside isolated Sandbox VM + Ruby `#{...}` interpolation + backslashes + proxied ui.emit_card
    let _ = prompt_text_output(stdin, stdout, 20, sid, "/eval sandbox_x = 19");
    let sum_out = prompt_text_output(
        stdin,
        stdout,
        21,
        sid,
        r#"/eval ui.emit_card(session_id) { card(title: "SandboxCard") { text("v=#{sandbox_x + 23}\\ok") } }; "sum=#{sandbox_x + 23}""#,
    );
    assert!(
        sum_out.contains("sum=42"),
        "expected persistent binding + interpolation sum=42, got: {sum_out}"
    );

    // Pure-Ruby infinite loop cancelled instantly via `session/cancel` (Stop button)
    let t0 = std::time::Instant::now();
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "session/prompt",
            "params": { "sessionId": sid, "prompt": [{ "type": "text", "text": "/eval while true; end" }] }
        }),
    );
    thread::sleep(Duration::from_millis(60));
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": sid }
        }),
    );
    let (cancel_resp, _) = read_until_response(stdout, 22);
    assert_eq!(cancel_resp["result"]["stopReason"], "cancelled");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "expected instant cancel of pure-Ruby infinite loop, took {:?}",
        t0.elapsed()
    );

    // Async Fiber I/O inside sandbox is also cancelled instantly via `session/cancel`
    let t1 = std::time::Instant::now();
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 27,
            "method": "session/prompt",
            "params": { "sessionId": sid, "prompt": [{ "type": "text", "text": "/eval Rgr::Loop.sleep(5000)" }] }
        }),
    );
    thread::sleep(Duration::from_millis(40));
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": sid }
        }),
    );
    let (async_cancel_resp, _) = read_until_response(stdout, 27);
    assert_eq!(async_cancel_resp["result"]["stopReason"], "cancelled");
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "expected instant cancel of async Fiber sleep, took {:?}",
        t1.elapsed()
    );

    // Sandbox VM survives, monkey-patching stays isolated from Main VM, and `/reset-eval` cleanly wipes it
    let _ = prompt_text_output(
        stdin,
        stdout,
        23,
        sid,
        "/eval $sandbox_poison = :dirty; class String; def rgr_sandbox_only; :yes; end; end",
    );
    let status_out = prompt_text_output(stdin, stdout, 26, sid, "/status");
    assert!(
        status_out.contains("Rgr::Agent") || status_out.contains("Agent"),
        "expected Main VM /status to remain unaffected by sandbox monkey-patching: {status_out}"
    );
    let reset_out = prompt_text_output(stdin, stdout, 24, sid, "/reset-eval");
    assert!(
        reset_out.contains("restarted"),
        "unexpected /reset-eval: {reset_out}"
    );
    let after_reset = prompt_text_output(
        stdin,
        stdout,
        25,
        sid,
        "/eval [defined?($sandbox_poison), ''.respond_to?(:rgr_sandbox_only)]",
    );
    assert!(
        after_reset.contains("[nil, false]"),
        "expected fresh sandbox VM after /reset-eval: {after_reset}"
    );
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

    // 1. Custom `command "/hello"` (patch) and `command "/greet"` (Rails Concern mixin) both work!
    assert_eq!(
        prompt_text_output(&mut stdin, &mut stdout, 3, &sid, "/hello Ruby"),
        "Hello, Ruby!"
    );
    assert_eq!(
        prompt_text_output(&mut stdin, &mut stdout, 12, &sid, "/greet Rails"),
        "Hi from concern, Rails!"
    );

    // 1b. SyntaxError (`ScriptError < Exception`, not `StandardError`) inside `code_eval`
    //     must be caught cleanly without crashing the Fiber or hanging `session/prompt`!
    let syntax_err_text =
        prompt_text_output(&mut stdin, &mut stdout, 13, &sid, "/eval def broken(");
    assert!(
        syntax_err_text.contains("SyntaxError"),
        "expected SyntaxError tool failure instead of crash/hang, got:\n{syntax_err_text}"
    );

    // 2. `/patches` reports both the loaded patch and the isolated error.
    let patches_text = prompt_text_output(&mut stdin, &mut stdout, 4, &sid, "/patches");
    assert!(
        patches_text.contains("[ok] `01_custom.rb`")
            && patches_text.contains("[error] `02_broken.rb`")
            && patches_text.contains("boom_from_patch"),
        "unexpected /patches output:\n{patches_text}"
    );

    // 3. `eval_helper` (proxied across sandbox), `Rgr::Source.method_source` work inside isolated Sandbox VM!
    let eval_text = prompt_text_output(
        &mut stdin,
        &mut stdout,
        5,
        &sid,
        "/eval [double_it(21), Rgr::Source.method_source('Rgr::Agent::Base#setup_timers')[:name]]",
    );
    assert!(
        eval_text.contains("42") && eval_text.contains("agent/base"),
        "unexpected /eval output:\n{eval_text}"
    );

    verify_sandbox_isolation_and_instant_cancel(&mut stdin, &mut stdout, &sid);
    verify_pubsub_cron_and_replay(&mut stdin, &mut stdout, &sid);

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

    let host_mirror = prompt_text_output(
        &mut stdin,
        &mut stdout,
        4,
        &sid,
        "/eval [Rgr::Host.boot_count, !Rgr::Host.last_boot_error.nil?]",
    );
    assert!(
        host_mirror.contains("[2, true]"),
        "expected sandbox Rgr::Host snapshot to mirror boot_count=2 and last_boot_error, got:\n{host_mirror}"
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
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    let entry_src = fs::read_to_string(tmp.join(".rgr/agent.rb")).expect("read agent.rb");
    assert!(
        entry_src.contains("class Agent < Rgr::Agent::Base") && entry_src.lines().count() < 80,
        "expected thin Rails-style Agent < Rgr::Agent::Base template"
    );

    let concerns_dir = tmp.join(".rgr/concerns");
    fs::create_dir_all(&concerns_dir).expect("create concerns dir");
    fs::write(
        concerns_dir.join("greeter.rb"),
        r#"
module GreeterConcern
  extend Rgr::Agent::Concern

  included do
    command "/greet", desc: "Concern greeting" do |args|
      format_greeting(args)
    end

    app :demo_app,
        title: "Demo App",
        subtitle: "Live Panel",
        icon: :chart,
        badge: ->(_sess) { ["+3.5%", :success] } do |_sess|
      card(title: "Demo Mini-App Body") { text("hello workbench") }
    end
  end

  private

  def format_greeting(who)
    "Hi from concern, #{who.empty? ? 'friend' : who}!"
  end
end
"#,
    )
    .expect("write concerns/greeter.rb");
    fs::write(
        tmp.join(".rgr/agent.rb"),
        r#"
require_relative "concerns/greeter"

class Agent < Rgr::Agent::Base
  include GreeterConcern
end

Rgr::Agent.load_patches!
Agent.run!
"#,
    )
    .expect("update agent.rb with concern include");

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

  cron "*/5 * * * *", name: "patch_cron" do |_timer|
    publish("cron:tick")
  end

  on "demo:trigger", name: "demo_sub" do |ev|
    trigger_turn("/hello #{ev.payload}", session_id: current_session&.id)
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

#[test]
fn sqlite_store_legacy_jsonl_import_fts5_search_and_session_delete() {
    let tmp = unique_tmp_dir("rgr_sqlite_sessions");
    fs::create_dir_all(&tmp).expect("create tmp dir");

    let init_out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    // Plant a legacy JSONL session before first SQLite boot to verify one-time import.
    let legacy_dir = tmp.join(".rgr/sessions");
    fs::create_dir_all(&legacy_dir).expect("create legacy sessions dir");
    let legacy_file = legacy_dir.join("legacy-01.jsonl");
    fs::write(
        &legacy_file,
        concat!(
            r#"{"seq":1,"type":"user_message","ts":"2026-12-10T10:00:00Z","text":"Legacy Quantum Memo"}"#,
            "\n",
            r#"{"seq":2,"type":"text_chunk","ts":"2026-12-10T10:00:01Z","text":"Imported from old jsonl"}"#,
            "\n",
            r#"{"seq":3,"type":"turn_end","ts":"2026-12-10T10:00:02Z","stopReason":"end_turn"}"#,
            "\n"
        ),
    )
    .expect("write legacy jsonl");

    // 1. First boot: auto-opens `.rgr/rgr.db`, imports `legacy-01`, supports FTS5 + KV in Sandbox + session delete.
    {
        let mut child = spawn_acp_child(&tmp);
        let mut stdin = child.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

        send_rpc(
            &mut stdin,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        );
        let _ = read_until_response(&mut stdout, 1);

        send_rpc(
            &mut stdin,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "rgr/session/list", "params": {} }),
        );
        let (list_resp, _) = read_until_response(&mut stdout, 2);
        let list_str = list_resp["result"].to_string();
        assert!(
            list_str.contains("legacy-01") && list_str.contains("Legacy Quantum Memo"),
            "expected imported legacy session in list: {list_str}"
        );

        // Create a second session and test Sandbox KV + FTS5 `/search`
        send_rpc(
            &mut stdin,
            &json!({ "jsonrpc": "2.0", "id": 3, "method": "session/new", "params": { "cwd": tmp.to_str().unwrap() } }),
        );
        let (sess_resp, _) = read_until_response(&mut stdout, 3);
        let sid2 = sess_resp["result"]["sessionId"]
            .as_str()
            .expect("sid2")
            .to_owned();

        let kv_out = prompt_text_output(
            &mut stdin,
            &mut stdout,
            4,
            &sid2,
            r#"/eval b = Rgr::Store.bucket("demo"); b.set("k1", { "v" => 77 }); b.get("k1")["v"]"#,
        );
        assert!(
            kv_out.contains("77"),
            "expected sandbox Rgr::Store KV roundtrip 77, got: {kv_out}"
        );

        let search_out = prompt_text_output(&mut stdin, &mut stdout, 5, &sid2, "/search Quantum");
        assert!(
            search_out.contains("legacy-01") && search_out.contains("Quantum"),
            "expected FTS5 /search hit on imported legacy session: {search_out}"
        );

        verify_session_delete_and_fts_cleanup(&mut stdin, &mut stdout, &legacy_file);

        drop(stdin);
        assert!(child.wait().expect("wait child 1").success());
    }

    assert!(tmp.join(".rgr/rgr.db").exists(), "expected .rgr/rgr.db");
    verify_sqlite_persistence_after_restart(&tmp);
    let _ = fs::remove_dir_all(&tmp);
}

fn verify_session_delete_and_fts_cleanup(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    legacy_file: &std::path::Path,
) {
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "rgr/session/delete",
            "params": { "sessionId": "legacy-01" }
        }),
    );
    let (del_resp, _) = read_until_response(stdout, 6);
    assert_eq!(del_resp["result"]["ok"], true);
    assert_eq!(del_resp["result"]["deleted"], true);
    assert!(
        !legacy_file.exists(),
        "deleting an imported session should remove legacy jsonl so it never resurrects"
    );

    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "rgr/session/search",
            "params": { "query": "Quantum", "sessionId": "legacy-01" }
        }),
    );
    let (search_after_resp, _) = read_until_response(stdout, 7);
    assert_eq!(
        search_after_resp["result"]["hits"].as_array().map(Vec::len),
        Some(0),
        "expected deleted session to be removed from FTS5 index: {search_after_resp}"
    );
}

fn verify_sqlite_persistence_after_restart(tmp: &std::path::Path) {
    let mut child = spawn_acp_child(tmp);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout, 1);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "rgr/session/list", "params": {} }),
    );
    let (list_resp, _) = read_until_response(&mut stdout, 2);
    let list_str = list_resp["result"].to_string();
    assert!(
        !list_str.contains("legacy-01"),
        "deleted session should not reappear after restart: {list_str}"
    );

    let remaining_sid = list_resp["result"]["sessions"][0]["id"]
        .as_str()
        .expect("remaining session id")
        .to_owned();
    let persisted_kv = prompt_text_output(
        &mut stdin,
        &mut stdout,
        3,
        &remaining_sid,
        r#"/eval Rgr::Store.bucket("demo").get("k1")["v"]"#,
    );
    assert!(
        persisted_kv.contains("77"),
        "expected SQLite KV value 77 to survive restart: {persisted_kv}"
    );

    drop(stdin);
    assert!(child.wait().expect("wait child 2").success());
}

fn spawn_mock_overflow_deepseek() -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind overflow mock");
    let addr = listener.local_addr().expect("mock addr");
    let handle = thread::spawn(move || {
        for step in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let req = read_http_request(&mut stream);
            let resp = match step {
                0 => {
                    assert!(
                        req.contains("\"stream\":false")
                            && req.contains("CUSTOM_RULE: preserve_rust_symbols")
                            && req.contains("preserve_kline_rules"),
                        "manual /compact request missing subclass prompt or user instruction:\n{req}"
                    );
                    let payload = json!({
                        "rolling_summary": "Manual compact summary keeping kline rules.",
                        "daily_note": "- Manual compact with focus instruction",
                        "long_term_memory": "# Long-Term Memory\n- Keep kline rules."
                    });
                    let body = json!({
                        "output": [{ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": payload.to_string() }] }]
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                }
                1 => {
                    let body = json!({ "error": { "message": "This model's maximum context length is 1000000 tokens." } }).to_string();
                    format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                }
                2 => {
                    assert!(
                        req.contains("\"stream\":false")
                            && req.contains("context overflow recovery"),
                        "expected reactive overflow compaction request:\n{req}"
                    );
                    let payload = json!({
                        "rolling_summary": "Recovered summary after context overflow.",
                        "daily_note": "- Overflow recovery compaction",
                        "long_term_memory": "# Long-Term Memory\n- Overflow recovered."
                    });
                    let body = json!({
                        "output": [{ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": payload.to_string() }] }]
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                }
                _ => {
                    assert!(
                        req.contains("Recovered summary after context overflow."),
                        "retried turn should include compacted summary:\n{req}"
                    );
                    let delta = json!({
                        "type": "response.output_text.delta",
                        "delta": "Recovered after overflow!"
                    });
                    let done = json!({
                        "type": "response.completed",
                        "response": {
                            "status": "completed",
                            "usage": { "input_tokens": 1200, "output_tokens": 10, "input_tokens_details": { "cached_tokens": 0 } }
                        }
                    });
                    let sse = format!("data: {delta}\n\ndata: {done}\n\n");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    )
                }
            };
            stream.write_all(resp.as_bytes()).expect("write mock resp");
            stream.flush().expect("flush mock resp");
        }
    });
    (format!("http://{addr}"), handle)
}

const PI_MEMORY_TEST_AGENT_RB: &str = r##"
class ProjectMemory < Rgr::Agent::Memory
  def compaction_prompt
    "#{super}\nCUSTOM_RULE: preserve_rust_symbols"
  end
end

class Agent < Rgr::Agent::Base
  memory ProjectMemory,
         reserve_tokens: 150_000,
         keep_recent_tokens: 20_000,
         auto_compact: true

  command "/test-mem" do |_args, _sid, sess|
    raise "wrong class: #{@memory.class}" unless @memory.is_a?(ProjectMemory)
    raise "subclass super failed" unless @memory.compaction_prompt.include?("CUSTOM_RULE: preserve_rust_symbols") && @memory.compaction_prompt.include?("rolling_summary")
    raise "bad threshold: #{@memory.compact_threshold}" unless @memory.compact_threshold == 850_000

    # DSL validation rejects non-Memory class and unknown options on default Memory
    bad_cls_raised = false
    begin
      Class.new(Rgr::Agent::Base) { memory String }
    rescue ArgumentError
      bad_cls_raised = true
    end
    raise "expected ArgumentError for non-Memory class" unless bad_cls_raised

    bad_opt_raised = false
    begin
      Class.new(Rgr::Agent::Base) { memory compact_tokens: 100 }
    rescue ArgumentError
      bad_opt_raised = true
    end
    raise "expected ArgumentError for unknown memory option" unless bad_opt_raised

    msgs = [
      { "role" => "user", "content" => "old " * 1000 },
      { "role" => "assistant", "content" => "reply1", "tool_calls" => [{ "id" => "c1", "name" => "code_eval", "arguments" => { "code" => "1" } }] },
      { "role" => "tool", "tool_call_id" => "c1", "content" => "tool_out " * 400 },
      { "role" => "user", "content" => "recent question" },
      { "role" => "assistant", "content" => "recent answer" }
    ]
    raise "should not compact at 800k" if @memory.should_compact?(msgs, last_prompt_tokens: 800_000)
    raise "should compact above 850k" unless @memory.should_compact?(msgs, last_prompt_tokens: 850_001)

    manual_only = Rgr::Agent::Memory.new(config: @config, llm: nil, auto_compact: false)
    raise "manual_only should never auto-compact" if manual_only.should_compact?(msgs, last_prompt_tokens: 990_000)

    # Short-session manual /compact cut point must compact earlier turns (cut == 4, keeping latest message)
    short_cut = @memory.choose_cut_index(msgs)
    raise "short session cut should be 4, got #{short_cut}" unless short_cut == 4

    # Budget-exceeded cut point walks backward and never orphans a `tool` message
    small_tail = Rgr::Agent::Memory.new(config: @config, llm: nil, keep_recent_tokens: 1_000)
    cut = small_tail.choose_cut_index(msgs)
    raise "bad cut: #{cut}" if cut <= 0 || cut >= msgs.length
    raise "cut orphaned a tool message" if msgs[cut]["role"] == "tool"

    # Seed short history onto this session so manual `/compact preserve_kline_rules` compacts 5 -> 2 msgs
    sess.messages.replace(msgs.map(&:dup))

    "pi_memory_ok"
  end
end

Rgr::Agent.load_patches!
Agent.run!
"##;

#[test]
fn pi_style_memory_subclass_dsl_cut_point_and_overflow_recovery() {
    let (mock_url, mock_handle) = spawn_mock_overflow_deepseek();
    let tmp = unique_tmp_dir("rgr_pi_memory_test");
    let init_out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .arg("init")
        .arg(&tmp)
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    fs::write(
        tmp.join(".rgr/.env"),
        format!("DEEPSEEK_API_KEY=test-key\nDEEPSEEK_BASE_URL={mock_url}\nDEEPSEEK_MODEL=deepseek-flash\n"),
    )
    .expect("write .rgr/.env");

    // Write a custom Memory subclass & wire it in `.rgr/agent.rb` via `memory CustomMemory, ...`
    fs::write(tmp.join(".rgr/agent.rb"), PI_MEMORY_TEST_AGENT_RB).expect("write custom agent.rb");

    let mut child = spawn_acp_child(&tmp);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout, 1);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": { "cwd": tmp.to_string_lossy() } }),
    );
    let (sess_resp, _) = read_until_response(&mut stdout, 2);
    let sid = sess_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    // 1. `/status` and `/memory` reflect the custom Memory subclass & pi-style reserve/keep params
    let status = prompt_text_output(&mut stdin, &mut stdout, 3, &sid, "/status");
    assert!(
        status.contains("memory: `ProjectMemory`")
            && status.contains("/850000 tokens")
            && status.contains("reserve 150000, keep 20000"),
        "unexpected /status output:\n{status}"
    );

    let mem_cmd = prompt_text_output(&mut stdin, &mut stdout, 4, &sid, "/memory");
    assert!(
        mem_cmd.contains("ProjectMemory") && mem_cmd.contains("reserve 150000, keep 20000"),
        "unexpected /memory output:\n{mem_cmd}"
    );

    // 2. Exercise @memory (ProjectMemory) & seed 5 messages
    let eval_out = prompt_text_output(&mut stdin, &mut stdout, 5, &sid, "/test-mem");
    assert!(
        eval_out.contains("pi_memory_ok"),
        "expected pi_memory_ok, got:\n{eval_out}"
    );

    // 3. Manual `/compact preserve_kline_rules` compacts 5 -> 2 messages using subclass prompt + user instruction
    let compact_out = prompt_text_output(
        &mut stdin,
        &mut stdout,
        6,
        &sid,
        "/compact preserve_kline_rules",
    );
    assert!(
        compact_out.contains("5 -> 2 messages"),
        "expected short-session manual /compact to shrink 5 -> 2 messages, got:\n{compact_out}"
    );

    // 4. End-to-end reactive overflow recovery: HTTP 400 -> automatic compact -> retry -> HTTP 200 reply
    let overflow_out = prompt_text_output(
        &mut stdin,
        &mut stdout,
        7,
        &sid,
        "trigger reactive overflow recovery",
    );
    assert!(
        overflow_out.contains("Recovered after overflow!"),
        "expected automatic overflow recovery reply, got:\n{overflow_out}"
    );

    drop(stdin);
    assert!(child.wait().expect("wait child").success());
    mock_handle.join().expect("mock deepseek thread finished");
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn effort_command_config_cycle_and_agent_rbs_completeness() {
    let tmp = unique_tmp_dir("rgr_effort_rbs_test");
    fs::create_dir_all(&tmp).expect("create tmp dir");

    let init_out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    // 1. Verify Config#set_effort! / cycle_effort! / effective_effort and Rgr::Docs.read("agent") RBS coverage.
    let probe = r#"
      c = Rgr::Agent::Config.new
      init_eff = c.effective_effort
      cycle = 4.times.map { c.cycle_effort! }
      c.set_effort!("low")
      low_pair = [c.thinking, c.reasoning_effort, c.effective_effort]
      c.set_effort!("off")
      off_pair = [c.thinking, c.reasoning_effort, c.effective_effort]
      c.set_effort!("default")
      def_pair = [c.thinking, c.reasoning_effort, c.effective_effort]
      bad_raised = false
      begin
        c.set_effort!("turbo")
      rescue ArgumentError
        bad_raised = true
      end
      rbs = Rgr::Docs.read("agent").to_s
      puts JSON.generate({
        init_eff: init_eff,
        cycle: cycle,
        low_pair: low_pair,
        off_pair: off_pair,
        def_pair: def_pair,
        bad_raised: bad_raised,
        has_config: rbs.include?("class Config"),
        has_memory: rbs.include?("class Memory"),
        has_session: rbs.include?("class Session"),
        has_client: rbs.include?("class ResponsesClient"),
        has_concern: rbs.include?("module Concern"),
        has_base: rbs.include?("class Base"),
        has_set_effort: rbs.include?("def set_effort!")
      })
    "#;
    let out = Command::new(rgr_bin())
        .current_dir(&tmp)
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .env_remove("DEEPSEEK_THINKING")
        .env_remove("DEEPSEEK_REASONING_EFFORT")
        .args(["-e", probe])
        .output()
        .expect("run rgr -e probe");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let data: Value = serde_json::from_slice(&out.stdout).expect("parse probe JSON");
    assert_eq!(data["init_eff"], "high");
    assert_eq!(data["cycle"], json!(["low", "max", "off", "high"]));
    assert_eq!(data["low_pair"], json!(["enabled", "low", "low"]));
    assert_eq!(data["off_pair"], json!(["disabled", "none", "off"]));
    assert_eq!(data["def_pair"], json!([null, null, "high"]));
    assert_eq!(data["bad_raised"], true);
    assert_eq!(data["has_config"], true);
    assert_eq!(data["has_memory"], true);
    assert_eq!(data["has_session"], true);
    assert_eq!(data["has_client"], true);
    assert_eq!(data["has_concern"], true);
    assert_eq!(data["has_base"], true);
    assert_eq!(data["has_set_effort"], true);

    // 2. Verify `/effort` slash command over ACP updates runtime config and `/status`.
    verify_effort_acp_commands(&tmp);

    let _ = fs::remove_dir_all(&tmp);
}

fn verify_effort_acp_commands(tmp: &std::path::Path) {
    let mut child = Command::new(rgr_bin())
        .arg("--acp")
        .current_dir(tmp)
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .env_remove("DEEPSEEK_THINKING")
        .env_remove("DEEPSEEK_REASONING_EFFORT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acp child for /effort test");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout, 1);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
    );
    let (new_resp, _) = read_until_response(&mut stdout, 2);
    let sid = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let set_low = prompt_text_output(&mut stdin, &mut stdout, 3, &sid, "/effort low");
    assert!(
        set_low.contains("Thinking effort set to `low`"),
        "unexpected /effort low output:\n{set_low}"
    );
    let status_low = prompt_text_output(&mut stdin, &mut stdout, 4, &sid, "/status");
    assert!(
        status_low.contains("effort: `low`"),
        "unexpected /status after /effort low:\n{status_low}"
    );

    let set_off = prompt_text_output(&mut stdin, &mut stdout, 5, &sid, "/thinking off");
    assert!(
        set_off.contains("Thinking effort set to `off`"),
        "unexpected /thinking off output:\n{set_off}"
    );
    let status_off = prompt_text_output(&mut stdin, &mut stdout, 6, &sid, "/status");
    assert!(
        status_off.contains("effort: `off`"),
        "unexpected /status after /thinking off:\n{status_off}"
    );

    let bad_eff = prompt_text_output(&mut stdin, &mut stdout, 7, &sid, "/effort turbo");
    assert!(
        bad_eff.contains("invalid effort") && bad_eff.contains("Usage: `/effort"),
        "unexpected invalid /effort output:\n{bad_eff}"
    );

    // 3. Verify `/rename` slash command and `rgr/session/rename` JSON-RPC persist title updates.
    let rename_cmd =
        prompt_text_output(&mut stdin, &mut stdout, 8, &sid, "/rename PikPak MCP Setup");
    assert!(
        rename_cmd.contains("Session renamed to `PikPak MCP Setup`"),
        "unexpected /rename output:\n{rename_cmd}"
    );

    send_rpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "rgr/session/rename",
            "params": { "sessionId": sid, "title": "  My   Renamed   Chat  " }
        }),
    );
    let (rename_resp, _) = read_until_response(&mut stdout, 9);
    assert_eq!(rename_resp["result"]["ok"], true);
    assert_eq!(rename_resp["result"]["session"]["title"], "My Renamed Chat");

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 10, "method": "rgr/session/list", "params": {} }),
    );
    let (list_resp, _) = read_until_response(&mut stdout, 10);
    let listed = list_resp["result"]["sessions"]
        .as_array()
        .expect("sessions array");
    assert!(
        listed
            .iter()
            .any(|s| s["id"] == sid && s["title"] == "My Renamed Chat"),
        "renamed title missing from rgr/session/list: {list_resp}"
    );

    drop(stdin);
    assert!(child.wait().expect("wait child").success());
}

fn mock_oauth_http_response(base_url: &str, req: &str, mcp_hits: &AtomicUsize) -> String {
    let first_line = req.lines().next().unwrap_or_default();
    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
    let (status, body) = match target {
        "/.well-known/oauth-protected-resource" | "/.well-known/oauth-protected-resource/mcp" => (
            "200 OK",
            json!({
                "resource": format!("{base_url}/mcp"),
                "authorization_servers": [base_url],
                "scopes_supported": ["mcp:read", "mcp:write"]
            })
            .to_string(),
        ),
        "/.well-known/oauth-authorization-server" => (
            "200 OK",
            json!({
                "issuer": base_url,
                "authorization_endpoint": format!("{base_url}/authorize"),
                "token_endpoint": format!("{base_url}/token"),
                "registration_endpoint": format!("{base_url}/register")
            })
            .to_string(),
        ),
        "/register" => (
            "201 Created",
            json!({
                "client_id": "dcr-client-42",
                "token_endpoint_auth_method": "none"
            })
            .to_string(),
        ),
        "/token" => {
            if req.contains("grant_type=refresh_token") {
                (
                    "200 OK",
                    json!({
                        "access_token": "tok_refreshed_secret_222222",
                        "refresh_token": "rt_pikpak_secret_999999",
                        "token_type": "Bearer",
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            } else {
                assert!(
                    req.contains("grant_type=authorization_code")
                        && req.contains("code_verifier=")
                        && req.contains("code=pk_code_888"),
                    "unexpected token exchange request:\n{req}"
                );
                (
                    "200 OK",
                    json!({
                        "access_token": "tok_initial_secret_111111",
                        "refresh_token": "rt_pikpak_secret_999999",
                        "token_type": "Bearer",
                        "expires_in": 3600
                    })
                    .to_string(),
                )
            }
        }
        "/mcp" => {
            let hit = mcp_hits.fetch_add(1, Ordering::SeqCst);
            if hit == 0 {
                // First probe from discover (401 without bearer) or first auth call triggering 401 refresh!
                if req.contains("Bearer tok_initial_secret_111111") {
                    (
                        "401 Unauthorized",
                        json!({ "error": "expired" }).to_string(),
                    )
                } else {
                    (
                        "401 Unauthorized",
                        json!({ "error": "unauthorized" }).to_string(),
                    )
                }
            } else if req.contains("Bearer tok_initial_secret_111111") {
                (
                    "401 Unauthorized",
                    json!({ "error": "expired" }).to_string(),
                )
            } else if req.contains("Bearer tok_refreshed_secret_222222") {
                (
                    "200 OK",
                    json!({ "ok": true, "tool": "pikpak_files" }).to_string(),
                )
            } else {
                (
                    "401 Unauthorized",
                    json!({ "error": "bad_token" }).to_string(),
                )
            }
        }
        _ => ("404 Not Found", json!({ "error": "not_found" }).to_string()),
    };
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

fn spawn_mock_oauth_mcp_server(stop_marker: &'static str) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock OAuth server");
    let addr = listener.local_addr().expect("local addr");
    let base_url = format!("http://{addr}");
    let base_bg = base_url.clone();
    let mcp_hits = Arc::new(AtomicUsize::new(0));

    let handle = thread::spawn(move || {
        // Serve up to 8 requests for discovery + DCR + token + 401 refresh + retry.
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let req = read_http_request(&mut stream);
            let resp = mock_oauth_http_response(&base_bg, &req, &mcp_hits);
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            if resp.contains(stop_marker) {
                break;
            }
        }
    });

    (base_url, handle)
}

#[test]
fn logger_and_oauth_discovery_pkce_encrypted_vault_and_401_refresh_e2e() {
    let (mock_base, mock_handle) = spawn_mock_oauth_mcp_server("pikpak_files");
    let tmp = unique_tmp_dir("rgr_logger_oauth_e2e");
    fs::create_dir_all(&tmp).expect("create tmp dir");

    let init_out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    let script = format!(
        r##"
        Rgr::OAuth.rgr_dir = File.expand_path(".rgr")
        Rgr.logger.configure(rgr_dir: File.expand_path(".rgr"), level: "debug", stderr: false)

        meta = Rgr::OAuth.discover("{mock_base}/mcp", name: :pikpak)
        auth_info = nil
        status = nil
        Rgr::Loop.run do
          t_auth = Rgr::Loop.spawn do
            status = Rgr::OAuth.authorize!(:pikpak, timeout: 10) do |info|
              auth_info = info
              # Simulate browser redirect arriving at local /oauth/callback
              Rgr::Loop.spawn do
                cb = "#{{info[:redirect_uri]}}?code=pk_code_888&state=#{{info[:state]}}"
                HTTP.get(cb)
              end
            end
          end
          t_auth.await
        end

        # Verify `Rgr::OAuth.http(:pikpak)` automatically refreshes on 401 and retries!
        mcp_resp = Rgr::OAuth.http(:pikpak).post("{mock_base}/mcp", json: {{ method: "tools/list" }})
        mcp_body = JSON.parse(mcp_resp.to_s)

        # Log a line containing the live OAuth token to verify automatic log redaction!
        Rgr.logger.with_tag("pikpak").info("called mcp", token: Rgr::OAuth.access_token(:pikpak), status: mcp_resp.code)
        tail = Rgr.logger.tail(10, tag: "pikpak")

        puts JSON.generate({{
          has_client_id: meta[:has_client_id],
          has_pkce_s256: auth_info[:url].include?("code_challenge_method=S256"),
          authorized: status[:authorized],
          mcp_tool: mcp_body["tool"],
          tail: tail,
          has_logger_rbs: Rgr::Docs.read("logger").to_s.include?("class Logger"),
          has_oauth_rbs: Rgr::Docs.read("oauth").to_s.include?("module OAuth")
        }})
        "##
    );

    let out = Command::new(rgr_bin())
        .current_dir(&tmp)
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["-e", &script])
        .output()
        .expect("run logger + oauth e2e script");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let res: Value = serde_json::from_slice(&out.stdout).expect("parse e2e JSON");
    assert_eq!(res["has_client_id"], true);
    assert_eq!(res["has_pkce_s256"], true);
    assert_eq!(res["authorized"], true);
    assert_eq!(res["mcp_tool"], "pikpak_files");
    assert_eq!(res["has_logger_rbs"], true);
    assert_eq!(res["has_oauth_rbs"], true);

    // Verify encrypted `.rgr/oauth_tokens.enc` and redacted `.rgr/log/rgr.log` on disk.
    let enc = fs::read_to_string(tmp.join(".rgr/oauth_tokens.enc")).expect("read oauth_tokens.enc");
    assert!(enc.contains("rgr-secrets-v1:"));
    assert!(!enc.contains("tok_refreshed_secret_222222"));
    assert!(!enc.contains("rt_pikpak_secret_999999"));

    let log_text = fs::read_to_string(tmp.join(".rgr/log/rgr.log")).expect("read rgr.log");
    assert!(log_text.contains("[pikpak]"));
    assert!(log_text.contains("[REDACTED:OAUTH_PIKPAK_ACCESS_TOKEN]"));
    assert!(!log_text.contains("tok_refreshed_secret_222222"));

    verify_logs_oauth_acp_commands_and_redaction(&tmp);

    mock_handle.join().expect("mock oauth server finished");
    let _ = fs::remove_dir_all(&tmp);
}

fn verify_logs_oauth_acp_commands_and_redaction(tmp: &std::path::Path) {
    let mut child = Command::new(rgr_bin())
        .arg("--acp")
        .current_dir(tmp)
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acp child for /logs and /oauth");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout, 1);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
    );
    let (new_resp, _) = read_until_response(&mut stdout, 2);
    let sid = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let logs_out = prompt_text_output(&mut stdin, &mut stdout, 3, &sid, "/logs 10 pikpak");
    assert!(
        logs_out.contains("called mcp")
            && logs_out.contains("[REDACTED:OAUTH_PIKPAK_ACCESS_TOKEN]"),
        "unexpected /logs output:\n{logs_out}"
    );

    let oauth_out = prompt_text_output(&mut stdin, &mut stdout, 4, &sid, "/oauth");
    assert!(
        oauth_out.contains("`pikpak`") && oauth_out.contains("authorized"),
        "unexpected /oauth output:\n{oauth_out}"
    );

    // Sandbox `code_eval` printing the OAuth access token must auto-redact it.
    let eval_out = prompt_text_output(
        &mut stdin,
        &mut stdout,
        5,
        &sid,
        "/eval puts Rgr::OAuth.access_token(:pikpak)",
    );
    assert!(
        eval_out.contains("[REDACTED:OAUTH_PIKPAK_ACCESS_TOKEN]")
            && !eval_out.contains("tok_refreshed_secret_222222"),
        "raw OAuth token leaked in /eval:\n{eval_out}"
    );

    let revoke_out = prompt_text_output(&mut stdin, &mut stdout, 6, &sid, "/oauth revoke pikpak");
    assert!(revoke_out.contains("revoke"));

    drop(stdin);
    assert!(child.wait().expect("wait child").success());
}

#[test]
fn oauth_start_auth_is_non_blocking_in_sandbox_and_completes_in_main_vm() {
    let (mock_base, mock_handle) = spawn_mock_oauth_mcp_server("tok_initial_secret_111111");
    let tmp = unique_tmp_dir("rgr_oauth_start_auth_e2e");
    fs::create_dir_all(&tmp).expect("create tmp dir");

    let init_out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    let mut child = Command::new(rgr_bin())
        .arg("--acp")
        .current_dir(&tmp)
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acp child for non-blocking start_auth test");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout, 1);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
    );
    let (new_resp, _) = read_until_response(&mut stdout, 2);
    let sid = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    // 1. Call `discover` + non-blocking `start_auth` inside Sandbox `/eval` — returns immediately!
    let start_cmd = format!(
        "/eval Rgr::OAuth.discover('{mock_base}/mcp', name: :pikpak); info = Rgr::OAuth.start_auth(:pikpak, timeout: 15, auto_resume: false); puts JSON.generate({{ state: info[:state], redirect_uri: info[:redirect_uri], has_doc: Rgr::Docs.read('oauth').to_s.include?('def self.start_auth') }})"
    );
    let eval_out = prompt_text_output(&mut stdin, &mut stdout, 3, &sid, &start_cmd);
    let json_line = eval_out
        .lines()
        .find(|l| l.trim_start().starts_with('{'))
        .unwrap_or_else(|| panic!("expected JSON line in /eval output:\n{eval_out}"));
    let info: Value = serde_json::from_str(json_line.trim()).expect("parse start_auth JSON");
    assert_eq!(info["has_doc"], true);

    let state = info["state"].as_str().expect("state");
    let redirect_uri = info["redirect_uri"].as_str().expect("redirect_uri");

    // 2. AFTER `/eval` has already returned, simulate the browser hitting `/oauth/callback`!
    let addr = redirect_uri
        .strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .expect("loopback host:port");
    let mut stream = std::net::TcpStream::connect(addr).expect("connect loopback /oauth/callback");
    let req = format!(
        "GET /oauth/callback?code=pk_code_888&state={state} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .expect("write callback GET");
    let mut cb_resp = String::new();
    let _ = stream.read_to_string(&mut cb_resp);
    assert!(
        cb_resp.starts_with("HTTP/1.1 200"),
        "expected 200 from /oauth/callback, got:\n{cb_resp}"
    );

    // 3. Poll `/oauth` briefly until the Main Agent VM background watcher finishes token exchange.
    let mut authorized = false;
    for idx in 0..20 {
        let oauth_status = prompt_text_output(&mut stdin, &mut stdout, 10 + idx, &sid, "/oauth");
        if oauth_status.contains("`pikpak`")
            && oauth_status.contains("authorized")
            && !oauth_status.contains("unauthorized")
        {
            authorized = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        authorized,
        "Main VM background watcher did not complete OAuth token exchange after callback"
    );

    drop(stdin);
    assert!(child.wait().expect("wait child").success());
    mock_handle.join().expect("mock oauth server finished");
    let _ = fs::remove_dir_all(&tmp);
}

fn spawn_mock_vision_deepseek() -> (std::net::SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock vision server");
    let addr = listener.local_addr().expect("local addr");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept vision request");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let req = read_http_request(&mut stream);
        assert!(
            req.starts_with("POST /v1/responses ")
                && req.contains("\"type\":\"input_image\"")
                && req.contains("data:image/png;base64,")
                && req.contains("hello-from-attached-note")
                && req.contains("shot.png")
                && !req.contains("DEEPSEEK_API_KEY=test-key"),
            "multimodal request missing expected fields or leaked outside-uploads path:\n{req}"
        );
        let delta = json!({
            "type": "response.output_text.delta",
            "delta": "Saw the PNG and note!"
        });
        let done = json!({
            "type": "response.completed",
            "response": { "status": "completed", "usage": { "input_tokens": 1120, "output_tokens": 8 } }
        });
        let sse = format!("data: {delta}\n\ndata: {done}\n\n");
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    });
    (addr, handle)
}

fn build_multimodal_prompt(
    png_path: &std::path::Path,
    note_path: &std::path::Path,
    outside_env_path: &std::path::Path,
) -> Value {
    json!([
        { "type": "text", "text": "Inspect these" },
        {
            "type": "image",
            "id": "abc123-shot.png",
            "name": "shot.png",
            "mimeType": "image/png",
            "size": 24,
            "isImage": true,
            "url": "/uploads/abc123-shot.png",
            "path": png_path.to_string_lossy()
        },
        {
            "type": "file",
            "id": "def456-note.txt",
            "name": "note.txt",
            "mimeType": "text/plain",
            "size": 25,
            "isImage": false,
            "url": "/uploads/def456-note.txt",
            "path": note_path.to_string_lossy()
        },
        {
            "type": "file",
            "id": "escape-attempt",
            "name": "leak.env",
            "mimeType": "text/plain",
            "size": 64,
            "isImage": false,
            "url": "javascript:alert(1)",
            "path": outside_env_path.to_string_lossy()
        }
    ])
}

fn verify_restarted_multimodal_search_and_fallbacks(tmp: &std::path::Path, sid: &str) {
    let mut child2 = spawn_acp_child(tmp);
    let mut stdin2 = child2.stdin.take().expect("stdin2");
    let mut stdout2 = BufReader::new(child2.stdout.take().expect("stdout2"));
    send_rpc(
        &mut stdin2,
        &json!({ "jsonrpc": "2.0", "id": 10, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout2, 10);

    let search_out = prompt_text_output(&mut stdin2, &mut stdout2, 11, sid, "/search shot.png");
    assert!(
        search_out.contains("shot.png"),
        "expected FTS5 search to find attached filename: {search_out}"
    );

    // Without Files API (default on non-deepseek.com custom URL), inspect_image / inspect_file
    // cleanly fall back to inline_base64 / inline_text / path_only.
    fs::write(tmp.join("sample.pdf"), b"%PDF-1.7\x00binary-pdf").expect("write pdf");
    let fallback_out = prompt_text_output(
        &mut stdin2,
        &mut stdout2,
        12,
        sid,
        "/eval JSON.generate({ img: inspect_image('.rgr/uploads/abc123-shot.png')['mode'], txt: inspect_file('.rgr/uploads/def456-note.txt')['mode'], pdf: inspect_file('sample.pdf')['mode'] })",
    );
    assert!(
        fallback_out.contains("inline_base64")
            && fallback_out.contains("inline_text")
            && fallback_out.contains("path_only"),
        "expected clean fallback modes without Files API: {fallback_out}"
    );

    drop(stdin2);
    assert!(child2.wait().expect("wait child2").success());
}

#[test]
fn multimodal_image_and_file_attachments_reach_deepseek_and_replay_cleanly() {
    let (addr, server_handle) = spawn_mock_vision_deepseek();

    let tmp = unique_tmp_dir("rgr_multimodal_e2e");
    fs::create_dir_all(&tmp).expect("create tmp dir");
    rgr_init_isolated(&tmp);

    fs::write(
        tmp.join(".rgr/.env"),
        format!(
            "DEEPSEEK_API_KEY=test-key\nDEEPSEEK_BASE_URL=http://{addr}/v1\nDEEPSEEK_MODEL=deepseek-flash\n"
        ),
    )
    .expect("write .rgr/.env");

    let uploads = tmp.join(".rgr/uploads");
    fs::create_dir_all(&uploads).expect("create uploads dir");
    let png_path = uploads.join("abc123-shot.png");
    let note_path = uploads.join("def456-note.txt");
    fs::write(&png_path, b"\x89PNG\r\n\x1a\nfake-png-content").expect("write png");
    fs::write(&note_path, "hello-from-attached-note\n").expect("write note");

    let mut child = spawn_acp_child(&tmp);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout, 1);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
    );
    let (new_resp, _) = read_until_response(&mut stdout, 2);
    let sid = new_resp["result"]["sessionId"]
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
                "prompt": build_multimodal_prompt(&png_path, &note_path, &tmp.join(".rgr/.env"))
            }
        }),
    );
    let (prompt_resp, notifs) = read_until_response(&mut stdout, 3);
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    let reply_text: String = notifs
        .iter()
        .filter_map(|n| {
            n.pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .collect();
    assert!(
        reply_text.contains("Saw the PNG and note!"),
        "got: {reply_text}"
    );

    // Replay must carry lightweight attachments metadata without raw base64 blobs or unsafe URLs.
    send_rpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "rgr/session/replay",
            "params": { "sessionId": sid, "afterSeq": 0 }
        }),
    );
    let (replay_resp, _) = read_until_response(&mut stdout, 4);
    let replay_json = replay_resp.to_string();
    assert!(replay_json.contains("/uploads/abc123-shot.png"));
    assert!(replay_json.contains("/uploads/def456-note.txt"));
    assert!(!replay_json.contains("data:image/png;base64,"));
    assert!(!replay_json.contains("javascript:alert(1)"));

    drop(stdin);
    assert!(child.wait().expect("wait child").success());
    server_handle.join().expect("mock vision server finished");

    // Restarting the agent must reconstruct attachment references from persisted events & FTS5.
    verify_restarted_multimodal_search_and_fallbacks(&tmp, &sid);
    let _ = fs::remove_dir_all(&tmp);
}

fn send_http_json(stream: &mut std::net::TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn send_http_sse(stream: &mut std::net::TcpStream, sse: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn spawn_mock_files_api_deepseek() -> (std::net::SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock files api server");
    let addr = listener.local_addr().expect("local addr");
    let handle = thread::spawn(move || {
        let mut upload_seq = 0usize;
        let mut chat_seq = 0usize;
        // Expect 2 uploads (user PDF + tool-created PNG) and 2 chat rounds.
        while chat_seq < 2 {
            let (mut stream, _) = listener.accept().expect("accept files api req");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let req = read_http_request(&mut stream);
            if req.starts_with("POST /v1/files ") {
                upload_seq += 1;
                let purpose_pos = req.find("name=\"purpose\"").expect("purpose field");
                let file_pos = req.find("name=\"file\"").expect("file field");
                assert!(
                    purpose_pos < file_pos,
                    "DeepSeek requires purpose before file in multipart:\n{req}"
                );
                if upload_seq == 1 {
                    assert!(
                        req.contains("rich_layout_recognition"),
                        "PDF upload should default to rich_layout_recognition:\n{req}"
                    );
                } else {
                    assert!(
                        req.contains("user_data"),
                        "PNG upload should default to user_data:\n{req}"
                    );
                }
                let body = json!({ "id": format!("file-api-{upload_seq}") }).to_string();
                send_http_json(&mut stream, "200 OK", &body);
            } else if req.starts_with("POST /v1/responses ") {
                chat_seq += 1;
                if chat_seq == 1 {
                    assert!(
                        req.contains("\"type\":\"input_file\"")
                            && req.contains("\"file_id\":\"file-api-1\""),
                        "first chat round missing uploaded PDF file_id:\n{req}"
                    );
                    let tc_done = json!({
                        "type": "response.output_item.done",
                        "output_index": 0,
                        "item": {
                            "type": "function_call",
                            "id": "fc_img_1",
                            "call_id": "call_img_1",
                            "name": "code_eval",
                            "arguments": "{\"code\":\"File.binwrite('snap.png', \\\"\\\\x89PNG\\\\r\\\\n\\\\x1a\\\\nfake-snap\\\"); a = inspect_image('snap.png'); b = inspect_image('snap.png'); [a['file_id'], b['file_id']]\"}"
                        }
                    });
                    let done = json!({
                        "type": "response.completed",
                        "response": { "status": "completed" }
                    });
                    let sse = format!("data: {tc_done}\n\ndata: {done}\n\n");
                    send_http_sse(&mut stream, &sse);
                } else {
                    let tool_pos = req
                        .find("\"type\":\"function_call_output\"")
                        .expect("function_call_output item");
                    let synth_pos = req
                        .find("Attached item(s) from tool result:")
                        .expect("synthetic user batch after tool");
                    assert!(
                        tool_pos < synth_pos && req.contains("\"file_id\":\"file-api-2\""),
                        "second chat round must flush function_call_output before synthetic user file_id:\n{req}"
                    );
                    let fin_delta = json!({
                        "type": "response.output_text.delta",
                        "delta": "Inspected PDF and screenshot via Files API!"
                    });
                    let done = json!({
                        "type": "response.completed",
                        "response": { "status": "completed", "usage": { "input_tokens": 500, "output_tokens": 12 } }
                    });
                    let sse = format!("data: {fin_delta}\n\ndata: {done}\n\n");
                    send_http_sse(&mut stream, &sse);
                }
            } else {
                panic!("unexpected request to mock files API server:\n{req}");
            }
        }
        assert_eq!(upload_seq, 2, "expected 2 file uploads (PDF + PNG)");
    });
    (addr, handle)
}

#[test]
fn files_api_uploads_documents_and_tool_inspect_image_batches_after_tool_role() {
    let (addr, server_handle) = spawn_mock_files_api_deepseek();
    let tmp = unique_tmp_dir("rgr_files_api_e2e");
    fs::create_dir_all(&tmp).expect("create tmp dir");
    rgr_init_isolated(&tmp);

    fs::write(
        tmp.join(".rgr/.env"),
        format!(
            "DEEPSEEK_API_KEY=test-key\nDEEPSEEK_BASE_URL=http://{addr}/v1\nDEEPSEEK_MODEL=deepseek-flash\nDEEPSEEK_FILES_API=true\n"
        ),
    )
    .expect("write .rgr/.env");

    let uploads = tmp.join(".rgr/uploads");
    fs::create_dir_all(&uploads).expect("create uploads");
    let pdf_path = uploads.join("aaa111-report.pdf");
    fs::write(&pdf_path, b"%PDF-1.7\n%mock-pdf-with-chart\n").expect("write pdf");

    let mut child = spawn_acp_child(&tmp);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout, 1);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
    );
    let (new_resp, _) = read_until_response(&mut stdout, 2);
    let sid = new_resp["result"]["sessionId"]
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
                "prompt": [
                    { "type": "text", "text": "Read this PDF and take a screenshot" },
                    {
                        "type": "file",
                        "id": "aaa111-report.pdf",
                        "name": "report.pdf",
                        "mimeType": "application/pdf",
                        "size": 28,
                        "isImage": false,
                        "url": "/uploads/aaa111-report.pdf",
                        "path": pdf_path.to_string_lossy()
                    }
                ]
            }
        }),
    );
    let (prompt_resp, notifs) = read_until_response(&mut stdout, 3);
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    let reply_text: String = notifs
        .iter()
        .filter_map(|n| {
            n.pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .collect();
    assert!(
        reply_text.contains("Inspected PDF and screenshot via Files API!"),
        "got: {reply_text}"
    );

    drop(stdin);
    assert!(child.wait().expect("wait child").success());
    server_handle
        .join()
        .expect("mock files api server finished");
    let _ = fs::remove_dir_all(&tmp);
}

fn spawn_mock_404_files_api_server() -> (std::net::SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock 404 files server");
    let addr = listener.local_addr().expect("local addr");
    let handle = thread::spawn(move || {
        let mut files_hits = 0usize;
        let mut chat_hits = 0usize;
        while chat_hits < 1 {
            let (mut stream, _) = listener.accept().expect("accept 404 mock req");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let req = read_http_request(&mut stream);
            if req.starts_with("POST /v1/files ") {
                files_hits += 1;
                send_http_json(&mut stream, "404 Not Found", r#"{"error":"not supported"}"#);
            } else if req.starts_with("POST /v1/responses ") {
                chat_hits += 1;
                assert!(
                    req.contains("\"type\":\"input_image\"")
                        && req.contains("data:image/png;base64,"),
                    "expected automatic base64 input_image fallback after 404:\n{req}"
                );
                let delta = json!({
                    "type": "response.output_text.delta",
                    "delta": "Fallback vision succeeded!"
                });
                let done = json!({
                    "type": "response.completed",
                    "response": { "status": "completed", "usage": { "input_tokens": 200, "output_tokens": 5 } }
                });
                let sse = format!("data: {delta}\n\ndata: {done}\n\n");
                send_http_sse(&mut stream, &sse);
            } else {
                panic!("unexpected req:\n{req}");
            }
        }
        assert_eq!(
            files_hits, 1,
            "second image must skip /v1/files after 404 auto-disable"
        );
    });
    (addr, handle)
}

#[test]
fn files_api_404_auto_downgrades_and_chinese_utf8_preview_trims_cleanly() {
    let (addr, server_handle) = spawn_mock_404_files_api_server();
    let tmp = unique_tmp_dir("rgr_files_404_utf8");
    fs::create_dir_all(&tmp).expect("create tmp dir");
    rgr_init_isolated(&tmp);

    fs::write(
        tmp.join(".rgr/.env"),
        format!(
            "DEEPSEEK_API_KEY=test-key\nDEEPSEEK_BASE_URL=http://{addr}/v1\nDEEPSEEK_MODEL=deepseek-flash\nDEEPSEEK_FILES_API=true\n"
        ),
    )
    .expect("write .rgr/.env");

    let uploads = tmp.join(".rgr/uploads");
    fs::create_dir_all(&uploads).expect("create uploads");
    let png1 = uploads.join("p1-a.png");
    let png2 = uploads.join("p2-b.png");
    fs::write(&png1, b"\x89PNG\r\n\x1a\nfirst-img").expect("write png1");
    fs::write(&png2, b"\x89PNG\r\n\x1a\nsecond-img").expect("write png2");
    // 12,000 Chinese chars = 36,000 UTF-8 bytes; 32,768 lands mid-character (32768 % 3 == 2).
    fs::write(tmp.join("cn.md"), "中".repeat(12_000)).expect("write cn.md");
    fs::create_dir_all(tmp.join("sub_dir")).expect("create sub_dir");

    let mut child = spawn_acp_child(&tmp);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout, 1);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
    );
    let (new_resp, _) = read_until_response(&mut stdout, 2);
    let sid = new_resp["result"]["sessionId"]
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
                "prompt": [
                    { "type": "text", "text": "Two images on a gateway without /files" },
                    { "type": "image", "id": "p1-a.png", "name": "a.png", "mimeType": "image/png", "size": 17, "isImage": true, "url": "/uploads/p1-a.png", "path": png1.to_string_lossy() },
                    { "type": "image", "id": "p2-b.png", "name": "b.png", "mimeType": "image/png", "size": 18, "isImage": true, "url": "/uploads/p2-b.png", "path": png2.to_string_lossy() }
                ]
            }
        }),
    );
    let (prompt_resp, notifs) = read_until_response(&mut stdout, 3);
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    let reply_text: String = notifs
        .iter()
        .filter_map(|n| {
            n.pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .collect();
    assert!(
        reply_text.contains("Fallback vision succeeded!"),
        "got: {reply_text}"
    );

    let edge_out = prompt_text_output(
        &mut stdin,
        &mut stdout,
        4,
        &sid,
        "/eval JSON.generate({ cn: inspect_file('cn.md')['mode'], trunc: inspect_file('cn.md')['truncated'], dir: inspect_file('sub_dir')['error'], bad: inspect_file('cn.md', purpose: 'bogus')['error'] })",
    );
    assert!(
        edge_out.contains("text_preview")
            && edge_out.contains("true")
            && edge_out.contains("directory")
            && edge_out.contains("invalid purpose"),
        "unexpected edge_out: {edge_out}"
    );

    drop(stdin);
    assert!(child.wait().expect("wait child").success());
    server_handle
        .join()
        .expect("mock 404 files server finished");
    let _ = fs::remove_dir_all(&tmp);
}

fn spawn_mock_sglang_responses_server() -> (std::net::SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock sglang server");
    let addr = listener.local_addr().expect("local addr");
    let handle = thread::spawn(move || {
        let mut models_hits = 0usize;
        let mut resp_hits = 0usize;
        while resp_hits < 1 {
            let (mut stream, _) = listener.accept().expect("accept sglang mock req");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let req = read_http_request(&mut stream);
            if req.starts_with("GET /v1/models ") {
                models_hits += 1;
                let body = json!({
                    "object": "list",
                    "data": [{
                        "id": "demo-sglang-32b-instruct-fp8",
                        "object": "model",
                        "owned_by": "sglang",
                        "max_model_len": 131_072
                    }]
                })
                .to_string();
                send_http_json(&mut stream, "200 OK", &body);
            } else if req.starts_with("POST /v1/responses ") {
                resp_hits += 1;
                let lower_headers = req
                    .split("\r\n\r\n")
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                assert!(
                    !lower_headers.contains("authorization:"),
                    "keyless SGLang provider must not send Authorization header:\n{req}"
                );
                assert!(
                    req.contains("\"model\":\"demo-sglang-32b-instruct-fp8\"")
                        && req.contains("\"max_output_tokens\":16384")
                        && req.contains("\"store\":false"),
                    "SGLang Responses request missing expected model/budget fields:\n{req}"
                );
                let r1 = json!({
                    "type": "response.reasoning_text.delta",
                    "delta": "sglang thinking..."
                });
                let t1 = json!({
                    "type": "response.output_text.delta",
                    "delta": "Hello from SGLang Responses API!"
                });
                let done = json!({
                    "type": "response.completed",
                    "response": {
                        "status": "completed",
                        "usage": {
                            "input_tokens": 42,
                            "output_tokens": 11,
                            "total_tokens": 53,
                            "input_tokens_details": { "cached_tokens": 16 },
                            "output_tokens_details": { "reasoning_tokens": 4 }
                        }
                    }
                });
                let sse = format!(
                    "event: response.reasoning_text.delta\ndata: {r1}\n\n\
                     event: response.output_text.delta\ndata: {t1}\n\n\
                     event: response.completed\ndata: {done}\n\n"
                );
                send_http_sse(&mut stream, &sse);
            } else {
                panic!("unexpected SGLang mock request:\n{req}");
            }
        }
        assert_eq!(models_hits, 1, "expected 1 GET /v1/models discovery call");
    });
    (addr, handle)
}

fn run_sglang_ui_probe_and_save(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    sid: &str,
    addr: std::net::SocketAddr,
    global_dir: &std::path::Path,
) {
    // 1. Trigger Web UI `model:probe` with pasted `/v1/models` URL -> auto-normalizes & discovers model.
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 3, "method": "rgr/ui/action",
            "params": {
                "sessionId": sid, "action": "model:probe",
                "params": { "base_url": format!("http://{addr}/v1/models"), "provider_id": "", "api_key_env": "", "scope": "global" }
            }
        }),
    );
    let (probe_resp, _) = read_until_response(stdout, 3);
    assert_eq!(probe_resp["result"]["result"]["count"], 1);
    assert_eq!(
        probe_resp["result"]["result"]["models"][0]["id"],
        "demo-sglang-32b-instruct-fp8"
    );
    assert_eq!(
        probe_resp["result"]["result"]["models"][0]["context_window"],
        131_072
    );

    // 2. Trigger Web UI `model:save_provider` -> writes global config.toml & activates SGLang immediately.
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 4, "method": "rgr/ui/action",
            "params": {
                "sessionId": sid, "action": "model:save_provider",
                "params": {
                    "provider_id": "sglang",
                    "base_url": format!("http://{addr}/v1/models"),
                    "api_key_env": "", "api_key_value": "",
                    "model_ids": "demo-sglang-32b-instruct-fp8",
                    "model_alias": "demo32b",
                    "context_window": "131072", "max_tokens": "16384",
                    "vision": "false", "thinking": "true", "files_api": "false",
                    "scope": "global", "activate": "true"
                }
            }
        }),
    );
    let (save_resp, _) = read_until_response(stdout, 4);
    assert_eq!(
        save_resp["result"]["result"]["active"],
        "sglang/demo-sglang-32b-instruct-fp8"
    );

    let saved_toml = fs::read_to_string(global_dir.join("config.toml")).expect("read global toml");
    assert!(
        saved_toml.contains("active = \"sglang/demo-sglang-32b-instruct-fp8\"")
            && saved_toml.contains("alias = \"demo32b\"")
            && saved_toml.contains(&format!("base_url = \"http://{addr}/v1\""))
            && saved_toml.contains("context_window = 131072"),
        "unexpected global config.toml:\n{saved_toml}"
    );
}

fn verify_sglang_memory_budget_and_encrypted_secret_save(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    sid: &str,
    global_dir: &std::path::Path,
) {
    // Switching from 1M DeepSeek -> 128K SGLang must dynamically recompute Memory's
    // reserve_tokens (15% of 131072 = 19660) and compact_threshold (111412), not stay at 150K!
    let mem_out = prompt_text_output(
        stdin,
        stdout,
        7,
        sid,
        "/eval puts JSON.generate({ ctx: memory_status['context_window'], res: memory_status['reserve_tokens'], thr: memory_status['compact_threshold'] })",
    );
    assert!(
        mem_out.contains("\"ctx\":131072")
            && mem_out.contains("\"res\":19660")
            && mem_out.contains("\"thr\":111412"),
        "Memory budget did not dynamically recompute after switching to 128K SGLang: {mem_out}"
    );

    // Saving a provider with an API key must encrypt the key into Rgr::Secrets and
    // NEVER write plaintext secret values into config.toml.
    let secret_val = "sk-test-secret-never-in-toml-987654";
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 8, "method": "rgr/ui/action",
            "params": {
                "sessionId": sid, "action": "model:save_provider",
                "params": {
                    "provider_id": "vllm",
                    "base_url": "https://vllm.example.test/v1",
                    "api_key_env": "VLLM_TEST_KEY",
                    "api_key_value": secret_val,
                    "model_ids": "qwen-coder",
                    "context_window": "65536", "max_tokens": "8192",
                    "vision": "false", "thinking": "false", "files_api": "false",
                    "scope": "global", "activate": "false"
                }
            }
        }),
    );
    let (vllm_resp, _) = read_until_response(stdout, 8);
    assert_eq!(vllm_resp["result"]["result"]["saved"], "vllm");

    let saved_toml = fs::read_to_string(global_dir.join("config.toml")).expect("read global toml");
    assert!(
        saved_toml.contains("api_key_env = \"VLLM_TEST_KEY\"") && !saved_toml.contains(secret_val),
        "TOML must reference env key name only and never store plaintext secret:\n{saved_toml}"
    );

    let secret_check = prompt_text_output(
        stdin,
        stdout,
        9,
        sid,
        "/eval puts JSON.generate({ ok: Rgr::Secrets.get('VLLM_TEST_KEY') == 'sk-test-secret-never-in-toml-987654' })",
    );
    assert!(
        secret_check.contains("\"ok\":true"),
        "expected encrypted VLLM_TEST_KEY in Rgr::Secrets: {secret_check}"
    );
}

fn verify_composer_popover_actions(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    sid: &str,
) {
    // Direct thinking-level selection from Gemini-style composer popover (`model:set_effort`)
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 11, "method": "rgr/ui/action",
            "params": {
                "sessionId": sid, "action": "model:set_effort",
                "params": { "effort": "low" }
            }
        }),
    );
    let (eff_resp, eff_notifs) = read_until_response(stdout, 11);
    assert_eq!(eff_resp["result"]["result"]["effort"], "low");
    let status_update = eff_notifs
        .iter()
        .find(|n| n["method"] == "rgr/status/update")
        .expect("model:set_effort must push rgr/status/update");
    assert_eq!(status_update["params"]["reasoningEffort"], "low");
    assert!(
        status_update["params"]["models"]
            .as_array()
            .is_some_and(|arr| arr.len() >= 3),
        "rgr/status/update must expose live models list for composer popover: {status_update}"
    );

    // Silent model selection from composer popover (`model:select` with `silent: true`) must NOT open Inspector
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 12, "method": "rgr/ui/action",
            "params": {
                "sessionId": sid, "action": "model:select",
                "params": { "key": "deepseek/deepseek-flash", "silent": true }
            }
        }),
    );
    let (sel_resp, sel_notifs) = read_until_response(stdout, 12);
    assert_eq!(
        sel_resp["result"]["result"]["active"],
        "deepseek/deepseek-flash"
    );
    assert!(
        !sel_notifs.iter().any(|n| n["method"] == "rgr/ui/inspector"),
        "silent model:select must not pop open the Inspector drawer: {sel_notifs:?}"
    );
    let sel_status = sel_notifs
        .iter()
        .find(|n| n["method"] == "rgr/status/update")
        .expect("silent model:select must push rgr/status/update");
    assert_eq!(
        sel_status["params"]["activeModelKey"],
        "deepseek/deepseek-flash"
    );

    // Verify `session/prompt` broadcasts `turn_end` and `rgr/session/replay` exposes `busy: false`.
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 13, "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "/eval puts 'turn_end_check'" }]
            }
        }),
    );
    let (_turn_resp, turn_notifs) = read_until_response(stdout, 13);
    assert!(
        turn_notifs.iter().any(|n| {
            n["method"] == "session/update"
                && n.pointer("/params/update/sessionUpdate") == Some(&json!("turn_end"))
        }),
        "session/prompt must broadcast session/update turn_end: {turn_notifs:?}"
    );

    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 14, "method": "rgr/session/replay",
            "params": { "sessionId": sid, "afterSeq": 0 }
        }),
    );
    let (replay_resp, _) = read_until_response(stdout, 14);
    assert_eq!(replay_resp["result"]["busy"], false);
}

fn verify_per_session_models_and_concurrency(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    sid1: &str,
) {
    // Pin sid1 to sglang/demo32b + low, create sid2 pinned to deepseek-flash + max.
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 15, "method": "rgr/ui/action",
            "params": {
                "sessionId": sid1, "action": "model:select",
                "params": { "key": "sglang/demo-sglang-32b-instruct-fp8", "silent": true }
            }
        }),
    );
    let _ = read_until_response(stdout, 15);
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 16, "method": "rgr/ui/action",
            "params": {
                "sessionId": sid1, "action": "model:set_effort",
                "params": { "effort": "low" }
            }
        }),
    );
    let _ = read_until_response(stdout, 16);

    send_rpc(
        stdin,
        &json!({ "jsonrpc": "2.0", "id": 17, "method": "session/new", "params": {} }),
    );
    let (s2_resp, _) = read_until_response(stdout, 17);
    let sid2 = s2_resp["result"]["sessionId"]
        .as_str()
        .expect("sid2")
        .to_owned();

    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 18, "method": "rgr/ui/action",
            "params": {
                "sessionId": sid2, "action": "model:select",
                "params": { "key": "deepseek/deepseek-flash", "silent": true }
            }
        }),
    );
    let _ = read_until_response(stdout, 18);
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 19, "method": "rgr/ui/action",
            "params": {
                "sessionId": sid2, "action": "model:set_effort",
                "params": { "effort": "max" }
            }
        }),
    );
    let _ = read_until_response(stdout, 19);

    // Verify sid1 and sid2 retain independent model, context window, and effort.
    send_rpc(
        stdin,
        &json!({ "jsonrpc": "2.0", "id": 20, "method": "rgr/status", "params": { "sessionId": sid1 } }),
    );
    let (st1, _) = read_until_response(stdout, 20);
    assert_eq!(st1["result"]["sessionId"], sid1);
    assert_eq!(
        st1["result"]["activeModelKey"],
        "sglang/demo-sglang-32b-instruct-fp8"
    );
    assert_eq!(st1["result"]["reasoningEffort"], "low");
    assert_eq!(st1["result"]["contextWindow"], 131_072);

    send_rpc(
        stdin,
        &json!({ "jsonrpc": "2.0", "id": 21, "method": "rgr/status", "params": { "sessionId": sid2 } }),
    );
    let (st2, _) = read_until_response(stdout, 21);
    assert_eq!(st2["result"]["sessionId"], sid2);
    assert_eq!(st2["result"]["activeModelKey"], "deepseek/deepseek-flash");
    assert_eq!(st2["result"]["reasoningEffort"], "max");
    assert_eq!(st2["result"]["contextWindow"], 1_000_000);

    verify_concurrent_sessions_and_busy_list(stdin, stdout, sid1, &sid2);
}

fn verify_concurrent_sessions_and_busy_list(
    stdin: &mut impl Write,
    stdout: &mut BufReader<impl Read>,
    sid1: &str,
    sid2: &str,
) {
    // Launch two prompts concurrently: sid1 (700ms) and sid2 (50ms).
    // sid2 must complete BEFORE sid1, and sid1 must report `busy: true` while sid2 finishes.
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 22, "method": "session/prompt",
            "params": { "sessionId": sid1, "prompt": [{ "type": "text", "text": "/eval Rgr::Loop.sleep(700); puts 's1_done'" }] }
        }),
    );
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0", "id": 23, "method": "session/prompt",
            "params": { "sessionId": sid2, "prompt": [{ "type": "text", "text": "/eval Rgr::Loop.sleep(50); puts 's2_done'" }] }
        }),
    );
    let (_r23, _) = read_until_response(stdout, 23);

    send_rpc(
        stdin,
        &json!({ "jsonrpc": "2.0", "id": 24, "method": "rgr/session/list", "params": {} }),
    );
    let (list_while_busy, _) = read_until_response(stdout, 24);
    let s1_row = list_while_busy["result"]["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .find(|s| s["id"] == sid1)
        .expect("sid1 in list");
    assert_eq!(
        s1_row["busy"], true,
        "sid1 must report busy=true while running concurrently: {s1_row}"
    );

    let (_r22, _) = read_until_response(stdout, 22);
    send_rpc(
        stdin,
        &json!({ "jsonrpc": "2.0", "id": 25, "method": "rgr/session/list", "params": {} }),
    );
    let (list_after, _) = read_until_response(stdout, 25);
    let s1_after = list_after["result"]["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .find(|s| s["id"] == sid1)
        .expect("sid1 after");
    assert_eq!(s1_after["busy"], false);
}

#[test]
fn sglang_multi_provider_toml_probe_keyless_responses_and_ui_save() {
    let (addr, server_handle) = spawn_mock_sglang_responses_server();
    let tmp = unique_tmp_dir("rgr_sglang_e2e");
    let global_dir = unique_tmp_dir("rgr_sglang_global");
    fs::create_dir_all(&tmp).expect("create tmp dir");
    fs::create_dir_all(&global_dir).expect("create global dir");

    let init_out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", &global_dir)
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    let mut child = Command::new(rgr_bin())
        .arg("--acp")
        .current_dir(&tmp)
        .env("RGR_CONFIG_DIR", &global_dir)
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("DEEPSEEK_BASE_URL")
        .env_remove("DEEPSEEK_MODEL")
        .env_remove("RGR_MODEL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acp child for sglang test");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout, 1);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {} }),
    );
    let (new_resp, _) = read_until_response(&mut stdout, 2);
    let sid = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    run_sglang_ui_probe_and_save(&mut stdin, &mut stdout, &sid, addr, &global_dir);

    let reply = prompt_text_output(&mut stdin, &mut stdout, 5, &sid, "Hi SGLang");
    assert!(
        reply.contains("Hello from SGLang Responses API!"),
        "unexpected SGLang reply: {reply}"
    );

    let model_list = prompt_text_output(&mut stdin, &mut stdout, 6, &sid, "/model");
    assert!(
        model_list.contains("sglang/demo-sglang-32b-instruct-fp8")
            && model_list.contains("alias: `demo32b`")
            && model_list.contains("deepseek/deepseek-flash"),
        "unexpected /model list: {model_list}"
    );

    let by_alias = prompt_text_output(&mut stdin, &mut stdout, 10, &sid, "/model demo32b");
    assert!(
        by_alias.contains("sglang/demo-sglang-32b-instruct-fp8"),
        "switching by alias failed: {by_alias}"
    );

    verify_sglang_memory_budget_and_encrypted_secret_save(
        &mut stdin,
        &mut stdout,
        &sid,
        &global_dir,
    );
    verify_composer_popover_actions(&mut stdin, &mut stdout, &sid);
    verify_per_session_models_and_concurrency(&mut stdin, &mut stdout, &sid);

    drop(stdin);
    assert!(child.wait().expect("wait child").success());
    server_handle.join().expect("mock sglang server finished");
    let _ = fs::remove_dir_all(&tmp);
    let _ = fs::remove_dir_all(&global_dir);
}

#[test]
fn session_stream_periodic_flush_and_thought_only_reconstruction() {
    let tmp = unique_tmp_dir("rgr_stream_flush_test");
    fs::create_dir_all(&tmp).expect("create tmp dir");

    let probe = r#"
      db_path = File.join(Dir.pwd, ".rgr", "rgr.db")
      FileUtils.mkdir_p(File.dirname(db_path))
      Rgr::Store.open(db_path)

      sess = Rgr::Agent::Session.new(
        id: "sess-flush",
        cwd: Dir.pwd,
        reboot_callback: ->(**) {},
        memory: nil,
        ui: nil
      )
      sess.record_event("user_message", text: "Think deeply")
      # Small chunk stays coalesced in memory
      sess.record_event("thought_chunk", text: "short")
      before_rows = Rgr::Store.query("SELECT event_type FROM session_events WHERE session_id = ? ORDER BY seq ASC", ["sess-flush"]).map { |r| r["event_type"] }

      # Crossing STREAM_FLUSH_MAX_BYTES auto-flushes to SQLite without needing turn_end
      sess.record_event("thought_chunk", text: "x" * Rgr::Agent::Session::STREAM_FLUSH_MAX_BYTES)
      after_rows = Rgr::Store.query("SELECT event_type FROM session_events WHERE session_id = ? ORDER BY seq ASC", ["sess-flush"]).map { |r| r["event_type"] }

      # Reconstructing an aborted thought-only turn must NOT emit an empty-content ghost assistant message
      thought_only = Rgr::Agent::Session.reconstruct_from_events([
        { "seq" => 1, "type" => "user_message", "text" => "Interrupted" },
        { "seq" => 2, "type" => "thought_chunk", "text" => "partial reasoning..." }
      ])
      # Normal turn with thought + text keeps both content and reasoning_content
      normal_turn = Rgr::Agent::Session.reconstruct_from_events([
        { "seq" => 1, "type" => "user_message", "text" => "Normal" },
        { "seq" => 2, "type" => "thought_chunk", "text" => "plan" },
        { "seq" => 3, "type" => "text_chunk", "text" => "answer" },
        { "seq" => 4, "type" => "turn_end", "stopReason" => "end_turn" }
      ])

      puts JSON.generate({
        before_rows: before_rows,
        after_rows: after_rows,
        thought_only_roles: thought_only[:messages].map { |m| m["role"] },
        normal_assistant: normal_turn[:messages][1]
      })
    "#;

    let out = Command::new(rgr_bin())
        .current_dir(&tmp)
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["-e", probe])
        .output()
        .expect("run rgr -e stream flush probe");
    assert!(
        out.status.success(),
        "probe failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse probe JSON");
    assert_eq!(parsed["before_rows"], json!(["user_message"]));
    assert_eq!(
        parsed["after_rows"],
        json!(["user_message", "thought_chunk"])
    );
    assert_eq!(
        parsed["thought_only_roles"],
        json!(["user"]),
        "aborted thought-only turn must not emit a ghost assistant message: {parsed}"
    );
    assert_eq!(parsed["normal_assistant"]["role"], "assistant");
    assert_eq!(parsed["normal_assistant"]["content"], "answer");
    assert_eq!(parsed["normal_assistant"]["reasoning_content"], "plan");

    let _ = fs::remove_dir_all(&tmp);
}

fn assert_build_input_items_sanitizes_orphans(tmp: &std::path::Path) {
    let probe = r#"
      cfg = Rgr::Agent::Config.new
      client = Rgr::Agent::ResponsesClient.new(cfg)
      msgs = [
        { "role" => "user", "content" => "Find large files" },
        {
          "role" => "assistant",
          "content" => "",
          "tool_calls" => [
            { "id" => "call_00", "name" => "code_eval", "arguments" => { "code" => "1" } },
            { "id" => "call_01", "name" => "code_eval", "arguments" => { "code" => "2" } }
          ]
        },
        { "role" => "tool", "tool_call_id" => "call_00", "content" => "Cancelled by user" },
        { "role" => "tool", "tool_call_id" => "call_00", "content" => "duplicate output" },
        { "role" => "tool", "tool_call_id" => "call_orphan", "content" => "no call for me" },
        { "role" => "user", "content" => "Follow-up prompt" }
      ]
      items = client.send(:build_input_items, msgs)
      calls = items.select { |it| it[:type] == "function_call" }.map { |it| it[:call_id] }
      outputs = items.select { |it| it[:type] == "function_call_output" }.map { |it| [it[:call_id], it[:output]] }
      puts JSON.generate({ calls: calls, outputs: outputs })
    "#;
    let out = Command::new(rgr_bin())
        .current_dir(tmp)
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["-e", probe])
        .output()
        .expect("run build_input_items sanitizer probe");
    assert!(
        out.status.success(),
        "probe failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse sanitizer probe JSON");
    assert_eq!(parsed["calls"], json!(["call_00", "call_01"]));
    let outputs = parsed["outputs"].as_array().expect("outputs array");
    assert_eq!(
        outputs.len(),
        2,
        "must emit exactly one output per call (no orphans, no duplicates): {parsed}"
    );
    let out_ids: Vec<&str> = outputs
        .iter()
        .map(|o| o[0].as_str().expect("call_id"))
        .collect();
    assert!(out_ids.contains(&"call_00"));
    assert!(out_ids.contains(&"call_01"));
    assert!(!out_ids.contains(&"call_orphan"));
}

#[test]
fn build_input_items_and_cancelled_multi_tool_batch_never_orphan_tool_calls() {
    let tmp = unique_tmp_dir("rgr_orphan_tool_calls");
    fs::create_dir_all(&tmp).expect("create tmp dir");

    // 1. Direct unit check of ResponsesClient#build_input_items sanitizer
    assert_build_input_items_sanitizes_orphans(&tmp);

    // 2. End-to-end check: cancelling during tool #1 of a 2-tool batch still allows next turn cleanly
    let init_out = Command::new(rgr_bin())
        .env("RGR_CONFIG_DIR", isolated_global_dir())
        .env("RGR_MASTER_KEY", TEST_MASTER_KEY)
        .args(["init", tmp.to_str().expect("utf8 path")])
        .output()
        .expect("run rgr init");
    assert!(init_out.status.success());

    let (base_url, server_handle) = spawn_mock_cancelled_two_tool_deepseek();
    fs::write(
        tmp.join(".rgr/.env"),
        format!("DEEPSEEK_API_KEY=test-key-123\nDEEPSEEK_BASE_URL={base_url}\n"),
    )
    .expect("write .rgr/.env");

    let mut child = spawn_acp_child(&tmp);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_until_response(&mut stdout, 1);

    send_rpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": { "cwd": tmp.to_str().unwrap() } }),
    );
    let (sess_resp, _) = read_until_response(&mut stdout, 2);
    let sid = sess_resp["result"]["sessionId"]
        .as_str()
        .expect("sid")
        .to_owned();

    // Send first prompt that returns 2 tool calls; cancel as soon as tool #1 starts
    send_rpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "Run two tools" }]
            }
        }),
    );

    let mut cancelled_sent = false;
    loop {
        let mut line = String::new();
        let n = stdout.read_line(&mut line).expect("read rpc line");
        assert!(n > 0, "unexpected EOF while waiting for cancelled turn");
        let msg: Value = serde_json::from_str(line.trim()).expect("valid rpc json");
        if !cancelled_sent
            && msg.get("method").and_then(Value::as_str) == Some("session/update")
            && msg["params"]["update"]["sessionUpdate"].as_str() == Some("tool_call")
        {
            cancelled_sent = true;
            send_rpc(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "sessionId": sid }
                }),
            );
        }
        if msg.get("id").and_then(Value::as_u64) == Some(3) {
            break;
        }
    }
    assert!(cancelled_sent, "expected to cancel during tool #1");

    // Second prompt MUST succeed without HTTP 400 "No tool output found for tool call ..."
    let reply = prompt_text_output(&mut stdin, &mut stdout, 4, &sid, "Follow up after cancel");
    assert!(
        reply.contains("RECOVERED_AFTER_CANCEL"),
        "expected clean recovery after multi-tool cancel, got: {reply}"
    );

    drop(stdin);
    assert!(child.wait().expect("wait child").success());
    server_handle.join().expect("mock server finished");
    let _ = fs::remove_dir_all(&tmp);
}

fn spawn_mock_cancelled_two_tool_deepseek() -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");
    let handle = thread::spawn(move || {
        // Request 1: emit two parallel code_eval calls (first sleeps briefly so cancel hits mid-tool)
        {
            let (mut stream, _) = listener.accept().expect("accept req 1");
            let _ = read_http_request(&mut stream);
            let sse = concat!(
                "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_batch_0\",\"name\":\"code_eval\",\"arguments\":\"\"}}\n\n",
                "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"code\\\":\\\"Rgr::Loop.sleep(5000); :one\\\"}\"}\n\n",
                "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_batch_1\",\"name\":\"code_eval\",\"arguments\":\"\"}}\n\n",
                "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\\\"code\\\":\\\":two\\\"}\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":50,\"output_tokens\":20,\"total_tokens\":70}}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(resp.as_bytes()).expect("write sse 1");
            stream.flush().expect("flush sse 1");
        }

        // Request 2: verify EVERY function_call in `input` has a matching function_call_output!
        {
            let (mut stream, _) = listener.accept().expect("accept req 2");
            let req = read_http_request(&mut stream);
            let body_str = req.split_once("\r\n\r\n").map_or("", |(_, b)| b);
            let body: Value = serde_json::from_str(body_str).expect("parse req 2 body");
            let input = body["input"].as_array().expect("input array");
            let mut call_ids = Vec::new();
            let mut output_ids = Vec::new();
            for item in input {
                match item["type"].as_str() {
                    Some("function_call") => {
                        call_ids.push(item["call_id"].as_str().expect("call_id").to_owned());
                    }
                    Some("function_call_output") => {
                        output_ids.push(item["call_id"].as_str().expect("call_id").to_owned());
                    }
                    _ => {}
                }
            }
            for cid in &call_ids {
                assert!(
                    output_ids.contains(cid),
                    "missing function_call_output for {cid} in follow-up request: {body}"
                );
            }
            assert!(
                call_ids.contains(&"call_batch_0".to_owned())
                    && call_ids.contains(&"call_batch_1".to_owned()),
                "expected both batch tool calls in history: calls={call_ids:?}"
            );

            let sse = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"RECOVERED_AFTER_CANCEL\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":80,\"output_tokens\":10,\"total_tokens\":90}}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(resp.as_bytes()).expect("write sse 2");
            stream.flush().expect("flush sse 2");
        }
    });
    (format!("http://{addr}/v1"), handle)
}
