use std::net::SocketAddr;
use std::time::Duration;

use rgr_http::HttpModule;
use rgr_mruby::Vm;
use rgr_rt::RtModule;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn handle_mock_connection(mut socket: tokio::net::TcpStream) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut filled = 0usize;

    let header_end = loop {
        let Ok(n) = socket.read(&mut buf[filled..]).await else {
            return;
        };
        if n == 0 {
            return;
        }
        filled += n;
        if let Some(pos) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if filled == buf.len() {
            return;
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();

    let mut content_length = 0usize;
    let mut headers_json = serde_json::Map::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim().to_string();
            if kl == "content-length" {
                content_length = vt.parse().unwrap_or(0);
            }
            headers_json.insert(kl, serde_json::Value::String(vt));
        }
    }

    while filled < header_end + content_length {
        let Ok(n) = socket.read(&mut buf[filled..]).await else {
            return;
        };
        if n == 0 {
            break;
        }
        filled += n;
    }

    let body_bytes = &buf[header_end..(header_end + content_length).min(filled)];
    let body_str = String::from_utf8_lossy(body_bytes).to_string();

    dispatch_mock_route(&mut socket, &method, &target, headers_json, &body_str).await;
}

async fn dispatch_mock_route(
    socket: &mut tokio::net::TcpStream,
    method: &str,
    target: &str,
    headers_json: serde_json::Map<String, serde_json::Value>,
    body_str: &str,
) {
    if target == "/redirect" {
        let resp = "HTTP/1.1 302 Found\r\nLocation: /echo\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = socket.write_all(resp.as_bytes()).await;
        return;
    }
    if target == "/redirect-loop" {
        let resp = "HTTP/1.1 302 Found\r\nLocation: /redirect-loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = socket.write_all(resp.as_bytes()).await;
        return;
    }
    if target == "/slow" {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let resp = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow";
        let _ = socket.write_all(resp.as_bytes()).await;
        return;
    }
    if target == "/sse" {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        let _ = socket.write_all(head.as_bytes()).await;
        for chunk in ["data: hello\n\n", "data: world\n\n", "data: [DONE]\n\n"] {
            let frame = format!("{:x}\r\n{}\r\n", chunk.len(), chunk);
            let _ = socket.write_all(frame.as_bytes()).await;
            let _ = socket.flush().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let _ = socket.write_all(b"0\r\n\r\n").await;
        return;
    }
    if target == "/sse-long" {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        let _ = socket.write_all(head.as_bytes()).await;
        for i in 1..=20 {
            let chunk = format!("data: token-{i}\n\n");
            let frame = format!("{:x}\r\n{}\r\n", chunk.len(), chunk);
            if socket.write_all(frame.as_bytes()).await.is_err() {
                return;
            }
            let _ = socket.flush().await;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let _ = socket.write_all(b"0\r\n\r\n").await;
        return;
    }
    if let Some(raw_ms) = target.strip_prefix("/delay/") {
        let ms: u64 = raw_ms.parse().unwrap_or(50);
        tokio::time::sleep(Duration::from_millis(ms)).await;
        let payload = serde_json::json!({ "delayed_ms": ms }).to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            payload
        );
        let _ = socket.write_all(resp.as_bytes()).await;
        return;
    }

    let payload = serde_json::json!({
        "method": method,
        "target": target,
        "headers": headers_json,
        "body": body_str,
    })
    .to_string();

    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nSet-Cookie: sid=abc123; Path=/\r\nX-Multi: one\r\nX-Multi: two\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    let _ = socket.write_all(resp.as_bytes()).await;
}

/// Spawn a lightweight local HTTP/1.1 test server covering echo, JSON, redirects,
/// cookies, chunked SSE streaming, and slow endpoints.
fn start_mock_server() -> (SocketAddr, tokio::runtime::Runtime) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build test tokio runtime");

    let addr = rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(handle_mock_connection(socket));
            }
        });

        addr
    });

    (addr, rt)
}

fn new_vm_with_http() -> Vm {
    let vm = Vm::new().expect("open mruby VM");
    vm.mount(&RtModule).expect("mount RtModule");
    vm.mount(&HttpModule).expect("mount HttpModule");
    vm
}

#[test]
fn supports_full_http_rb_features() {
    let (addr, _server_rt) = start_mock_server();
    let base = format!("http://{addr}");
    let vm = new_vm_with_http();

    let script = format!(
        r##"
        base = "{base}"

        # 1. GET + headers + params + cookies + response parsing
        res = HTTP
          .headers("X-Test" => "rgr")
          .accept(:json)
          .bearer_auth("secret-token")
          .cookies(lang: "zh")
          .get("#{{base}}/echo", params: {{ q: "hello world", page: 2 }})

        raise "expected 200, got #{{res.code}}" unless res.status == 200 && res.status.ok? && res.status.success?
        raise "expected utf-8 charset" unless res.charset == "utf-8"
        raise "expected application/json" unless res.mime_type == "application/json"
        raise "expected cookie sid" unless res.cookies["sid"].value == "abc123"
        raise "expected multi header" unless res.headers.get("x-multi") == ["one", "two"]

        data = res.parse
        raise "bad method" unless data["method"] == "GET"
        raise "bad query: #{{data['target']}}" unless data["target"].include?("q=hello+world") && data["target"].include?("page=2")
        raise "bad auth" unless data["headers"]["authorization"] == "Bearer secret-token"
        raise "bad x-test" unless data["headers"]["x-test"] == "rgr"
        raise "bad cookie header" unless data["headers"]["cookie"].include?("lang=zh")

        # 2. POST JSON + basic_auth
        res2 = HTTP
          .basic_auth(user: "alice", pass: "wonder")
          .post("#{{base}}/items", json: {{ name: "agent", count: 3, tags: ["rust", "mruby"] }})
        data2 = res2.parse
        raise "bad POST method" unless data2["method"] == "POST"
        raise "bad basic auth" unless data2["headers"]["authorization"].start_with?("Basic ")
        sent_json = Rgr::Http::Native::Json.parse(data2["body"])
        raise "bad json body" unless sent_json["name"] == "agent" && sent_json["count"] == 3

        # 3. POST form urlencoded
        res3 = HTTP.post("#{{base}}/form", form: {{ a: "1", b: "two" }})
        data3 = res3.parse
        raise "bad form body: #{{data3['body']}}" unless data3["body"] == "a=1&b=two"

        # 4. POST multipart FormData (replaces any caller Content-Type and rejects CRLF injection)
        part = HTTP::FormData::Part.new("file-bytes", filename: "note.txt", content_type: "text/plain")
        res4 = HTTP.headers("Content-Type" => "text/plain").post("#{{base}}/upload", form: {{ title: "doc", file: part }})
        data4 = res4.parse
        ct4 = data4["headers"]["content-type"]
        raise "expected single multipart ct, got #{{ct4.inspect}}" unless ct4.start_with?("multipart/form-data; boundary=") && !ct4.include?(",")
        raise "expected file content" unless data4["body"].include?("file-bytes") && data4["body"].include?("note.txt")

        bad_part = HTTP::FormData::Part.new("x", filename: "x.txt", content_type: "text/plain\r\nX-Evil: 1")
        crlf_rejected = false
        begin
          HTTP.post("#{{base}}/upload", form: {{ file: bad_part }})
        rescue HTTP::RequestError
          crlf_rejected = true
        end
        raise "expected CRLF content_type to be rejected" unless crlf_rejected

        # 5. Redirects: off by default, on with .follow, TooManyRedirectsError on loop
        r_no_follow = HTTP.get("#{{base}}/redirect")
        raise "expected 302 without follow" unless r_no_follow.code == 302

        r_follow = HTTP.follow.get("#{{base}}/redirect")
        raise "expected 200 with follow" unless r_follow.code == 200
        raise "expected final uri /echo" unless r_follow.uri.end_with?("/echo")

        loop_caught = false
        begin
          HTTP.follow(max_hops: 2).get("#{{base}}/redirect-loop")
        rescue HTTP::Redirector::TooManyRedirectsError
          loop_caught = true
        end
        raise "expected TooManyRedirectsError" unless loop_caught

        # 6. Persistent client with relative paths
        HTTP.persistent(base) do |http|
          p1 = http.get("/one").parse
          p2 = http.delete("/two").parse
          raise "bad persistent p1" unless p1["target"] == "/one"
          raise "bad persistent p2" unless p2["method"] == "DELETE" && p2["target"] == "/two"
        end

        # 7. Streaming SSE body via each_line + readpartial
        sse_res = HTTP.get("#{{base}}/sse")
        events = []
        sse_res.body.each_line do |line|
          stripped = line.strip
          events << stripped unless stripped.empty?
        end
        raise "bad sse events: #{{events.inspect}}" unless events == ["data: hello", "data: world", "data: [DONE]"]

        sse_res2 = HTTP.get("#{{base}}/sse")
        first5 = sse_res2.body.readpartial(5)
        raise "bad readpartial(5): #{{first5.inspect}}" unless first5 == "data:"
        sse_res2.flush
        raise "expected closed after flush" unless sse_res2.body.connection_closed?

        # 8. Timeout raises HTTP::TimeoutError
        timeout_caught = false
        begin
          HTTP.timeout(0.08).get("#{{base}}/slow")
        rescue HTTP::TimeoutError
          timeout_caught = true
        end
        raise "expected HTTP::TimeoutError" unless timeout_caught

        "all_ok"
        "##
    );

    let out = vm
        .eval(&script)
        .unwrap_or_else(|e| panic!("mruby test failed:\n{}", e.format_with_backtrace()));
    assert_eq!(out.to_string_lossy().as_deref(), Some("all_ok"));
}

#[test]
fn supports_async_parallel_http_and_sse_cancellation() {
    let (addr, _server_rt) = start_mock_server();
    let base = format!("http://{addr}");
    let vm = new_vm_with_http();

    let start = std::time::Instant::now();
    let script = format!(
        r##"
        base = "{base}"

        Rgr::Loop.run do
          # 1. Parallel HTTP fan-out (3 x 80ms requests run concurrently!)
          tasks = [80, 80, 80].map do |ms|
            Rgr::Loop.spawn do
              res = HTTP.get_async("#{{base}}/delay/#{{ms}}")
              raise "bad status" unless res.status.ok?
              res.parse["delayed_ms"]
            end
          end
          results = Rgr::Loop.await_all(tasks)
          raise "bad parallel results: #{{results.inspect}}" unless results == [80, 80, 80]

          # 2. Live SSE streaming + mid-stream cancellation via CancelToken
          cancel = Rgr::CancelToken.new
          Rgr::Loop.spawn do
            Rgr::Loop.sleep(70)
            cancel.cancel!
          end

          sse = HTTP.get_async("#{{base}}/sse-long", cancel: cancel)
          tokens = []
          sse.body.each_line do |line|
            s = line.strip
            tokens << s unless s.empty?
          end
          raise "expected sse to be cancelled" unless sse.cancelled?
          raise "expected partial tokens, got #{{tokens.size}}" unless tokens.size >= 1 && tokens.size < 12

          # 3. with_timeout automatically cancels slow async HTTP
          timed_out = false
          begin
            Rgr::Loop.with_timeout(60) do |tok|
              HTTP.get_async("#{{base}}/slow", cancel: tok).to_s
            end
          rescue Rgr::Loop::TimeoutError
            timed_out = true
          end
          raise "expected Rgr::Loop::TimeoutError" unless timed_out

          # 4. Async persistent client with relative path
          HTTP.persistent(base) do |http|
            res = http.post_async("/async-check", json: {{ ok: true }})
            parsed = res.parse
            raise "bad async persistent" unless parsed["method"] == "POST" && parsed["target"] == "/async-check"
          end

          "async_ok"
        end
        "##
    );

    let out = vm
        .eval(&script)
        .unwrap_or_else(|e| panic!("mruby async test failed:\n{}", e.format_with_backtrace()));
    assert_eq!(out.to_string_lossy().as_deref(), Some("async_ok"));

    // Verify parallelism + early cancellation actually completed quickly
    assert!(
        start.elapsed() < Duration::from_millis(900),
        "async test took unexpectedly long: {:?}",
        start.elapsed()
    );
}

#[test]
fn plain_http_get_inside_loop_runs_concurrently_and_obeys_ambient_cancel() {
    let (addr, _server_rt) = start_mock_server();
    let base = format!("http://{addr}");
    let vm = new_vm_with_http();

    let start = std::time::Instant::now();
    let script = format!(
        r##"
        base = "{base}"

        Rgr::Loop.run do
          # Plain `HTTP.get` (without `_async`) inside `Rgr::Loop.spawn` runs in true parallel!
          tasks = [90, 90, 90, 90].map do |ms|
            Rgr::Loop.spawn do
              res = HTTP.timeout(5).get("#{{base}}/delay/#{{ms}}")
              res.parse["delayed_ms"]
            end
          end
          results = Rgr::Loop.await_all(tasks)
          raise "bad parallel results: #{{results.inspect}}" unless results == [90, 90, 90, 90]

          # Ambient cancel via `with_timeout` immediately aborts spawned `HTTP.get` even with `rescue nil`
          timed_out = false
          begin
            Rgr::Loop.with_timeout(70) do |_tok|
              futs = 5.times.map do
                Rgr::Loop.spawn {{ HTTP.timeout(15).get("#{{base}}/slow").to_s rescue nil }}
              end
              Rgr::Loop.await_all(futs)
            end
          rescue Rgr::Loop::TimeoutError
            timed_out = true
          end
          raise "expected ambient timeout on spawned HTTP.get" unless timed_out

          "auto_async_ok"
        end
        "##
    );

    let out = vm.eval(&script).unwrap_or_else(|e| {
        panic!(
            "auto-async HTTP test failed:\n{}",
            e.format_with_backtrace()
        )
    });
    assert_eq!(out.to_string_lossy().as_deref(), Some("auto_async_ok"));

    // 4 x 90ms in parallel + 70ms timeout should finish well under 600ms (not 4*90 + 5*15000ms!)
    assert!(
        start.elapsed() < Duration::from_millis(700),
        "plain HTTP.get inside Rgr::Loop.spawn blocked synchronously! elapsed={:?}",
        start.elapsed()
    );
}
