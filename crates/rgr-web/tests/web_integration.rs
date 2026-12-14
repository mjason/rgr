//! Integration tests for `rgr-web`: Ruby `Rgr::UI::Helper` DSL, token-to-cookie
//! auth, `Origin` enforcement, and multi-client WebSocket <-> ACP multiplexing.

use std::net::{IpAddr, Ipv4Addr};
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::OnceLock;

use futures_util::{SinkExt, StreamExt};
use rgr_acp::{AcpEndpoint, AcpModule};
use rgr_mruby::Vm;
use rgr_rt::RtModule;
use rgr_std::{HostBridge, StdModule};
use rgr_web::{
    BrowserOpen, RunningWebServer, WebError, WebModule, WebServerConfig, start_web_server,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// On macOS (`FSEvents`), `watch`/`unwatch` on the process-wide `FsWatchHub`
/// restarts `FSEventStream` from `kFSEventStreamEventIdSinceNow`, which can
/// drop in-flight filesystem notifications for concurrent tests. Non-HMR tests
/// hold a shared read lock (remaining parallel with each other) while the HMR
/// test holds an exclusive write lock.
fn watcher_test_lock() -> &'static RwLock<()> {
    static LOCK: OnceLock<RwLock<()>> = OnceLock::new();
    LOCK.get_or_init(|| RwLock::new(()))
}

/// Pairs a [`RunningWebServer`] with its `watcher_test_lock()` guard.
/// Field declaration order ensures `server` drops before `guard` even on panic.
struct GuardedWebServer<G> {
    server: RunningWebServer,
    guard: G,
}

impl<G> Deref for GuardedWebServer<G> {
    type Target = RunningWebServer;

    fn deref(&self) -> &Self::Target {
        &self.server
    }
}

impl<G> GuardedWebServer<G> {
    async fn shutdown(self) -> Result<(), WebError> {
        let Self { server, guard } = self;
        let res = server.shutdown().await;
        drop(guard);
        res
    }
}

async fn start_shared_test_server(
    config: WebServerConfig,
    agent_client_endpoint: AcpEndpoint,
) -> Result<GuardedWebServer<RwLockReadGuard<'static, ()>>, WebError> {
    let guard = watcher_test_lock().read().await;
    let server = start_web_server(config, agent_client_endpoint).await?;
    Ok(GuardedWebServer { server, guard })
}

async fn start_exclusive_test_server(
    config: WebServerConfig,
    agent_client_endpoint: AcpEndpoint,
) -> Result<GuardedWebServer<RwLockWriteGuard<'static, ()>>, WebError> {
    let guard = watcher_test_lock().write().await;
    let server = start_web_server(config, agent_client_endpoint).await?;
    Ok(GuardedWebServer { server, guard })
}

#[test]
fn ruby_ui_helper_builds_safe_semantic_web_components_and_dispatches_actions() {
    let (_client_ep, agent_ep) = AcpEndpoint::in_process_pair();
    let vm = Vm::new().expect("open mruby VM");
    vm.mount(&StdModule::new(HostBridge::new()))
        .expect("mount StdModule");
    vm.mount(&RtModule).expect("mount RtModule");
    vm.mount(&AcpModule::new(agent_ep))
        .expect("mount AcpModule");
    vm.mount(&WebModule).expect("mount WebModule");

    let out = vm
        .eval(
            r#"
            class DemoView
              include Rgr::UI::Helper

              def render
                card(title: "Memory <Safe>", badge: "3d") do
                  stack(gap: :sm) do
                    progress(value: 25, max: 100, label: "Ctx")
                    row(btn("Compact", action: "mem:compact", params: { force: true }, variant: :primary),
                        btn("Inspect", action: "mem:open", variant: :ghost))
                    kv_list("Model" => "deepseek-flash", "XSS" => "<script>alert(1)</script>")
                    safe_join([
                      link("News", "https://example.com/a?x=1&y=2"),
                      link_to("Bad", "javascript:alert(1)"),
                      "<b>plain</b>"
                    ], " | ")
                    raw('<div class="rgr-kline" data-kline="{}"></div>')
                    nav_item("Chart", action: "chart:open", icon: :chart)
                  end
                end.to_s
              end
            end

            html = DemoView.new.render
            raise "missing escaped title: #{html}" unless html.include?("Memory &lt;Safe&gt;")
            raise "unescaped script tag: #{html}" if html.include?("<script>")
            raise "missing escaped xss: #{html}" unless html.include?("&lt;script&gt;alert(1)&lt;/script&gt;")
            raise "missing action attr: #{html}" unless html.include?('data-rgr-action="mem:compact"')
            # Ensure positional children inside row(...) were not duplicated into stack
            raise "duplicate Compact button: #{html}" unless html.scan("Compact").length == 1
            raise "missing safe link: #{html}" unless html.include?('<a href="https://example.com/a?x=1&amp;y=2" class="rgr-link" target="_blank" rel="noopener noreferrer">News</a>')
            raise "javascript url leaked: #{html}" if html.include?("javascript:")
            raise "safe_join failed to escape plain string: #{html}" unless html.include?("&lt;b&gt;plain&lt;/b&gt;")
            raise "duplicate News link: #{html}" unless html.scan(">News</a>").length == 1
            raise "raw() inside stack block was dropped: #{html}" unless html.include?('<div class="rgr-kline" data-kline="{}"></div>')
            raise "nav_item icon svg duplicated: #{html}" unless html.scan("<svg").length == 1

            agent = Rgr::Acp::Agent.new
            surface = Rgr::UI::Surface.new(agent)
            called = nil
            surface.on_action("mem:compact") do |params, sid|
              called = [params["force"], sid]
              "done"
            end
            surface.render_slot(:sidebar, id: "memory", title: "Memory", order: 10) do |u|
              u.badge("ready", tone: :success)
            end
            snap = surface.snapshot
            raise "missing sidebar slot: #{snap.inspect}" unless snap["sidebar"].length == 1
            res = surface.dispatch_action("mem:compact", { "force" => true }, session_id: "s1")
            raise "bad dispatch: #{res.inspect}" unless res[:ok] && called == [true, "s1"]
            surface.stream(:morph, target: "live-price") { |u| u.badge("128.40", tone: :success) }
            surface.stream(:remove, target: "old-banner")
            surface.reload_plugins!
            bad_stream = begin
              surface.stream(:bogus, target: "x") { |u| u.text("nope") }
              false
            rescue ArgumentError
              true
            end
            raise "expected ArgumentError on bogus stream action" unless bad_stream
            "ui_dsl_ok"
            "#,
        )
        .unwrap_or_else(|e| panic!("ui_helper test failed:\n{}", e.format_with_backtrace()));

    assert_eq!(out.to_string_lossy().as_deref(), Some("ui_dsl_ok"));
}

async fn raw_http_request(port: u16, request: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect to local server");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write HTTP request");
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .await
        .expect("read HTTP response");
    String::from_utf8_lossy(&buf).into_owned()
}

fn spawn_fake_agent(agent_ep: AcpEndpoint) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(line) = agent_ep.recv_line().await {
            let msg: serde_json::Value = serde_json::from_str(&line).expect("valid json");
            if let Some(id) = msg.get("id") {
                let method = msg
                    .get("method")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "echoMethod": method, "params": msg.get("params") }
                });
                let _ = agent_ep.send_line(&resp.to_string());
                if method == "broadcast/test" {
                    let notif = serde_json::json!({
                        "jsonrpc": "2.0",
                        "method": "rgr/ui/toast",
                        "params": { "message": "hello-all" }
                    });
                    let _ = agent_ep.send_line(&notif.to_string());
                }
            }
        }
    })
}

fn ws_request(
    port: u16,
    token: &str,
    origin: &str,
) -> tokio_tungstenite::tungstenite::http::Request<()> {
    let mut req = format!("ws://127.0.0.1:{port}/ws")
        .into_client_request()
        .expect("ws req");
    req.headers_mut().insert(
        "Cookie",
        format!("rgr_session={token}").parse().expect("header"),
    );
    req.headers_mut()
        .insert("Origin", origin.parse().expect("header"));
    req
}

#[tokio::test]
async fn web_server_enforces_token_cookie_and_origin() {
    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();
    let agent_task = spawn_fake_agent(agent_ep);
    let server = start_shared_test_server(
        WebServerConfig {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            web_dir: PathBuf::from("/nonexistent-rgr-web-test-dir"),
            token_file: None,
            rotate_token: false,
            browser_open: BrowserOpen::Never,
        },
        client_ep,
    )
    .await
    .expect("start web server");
    let port = server.addr().port();
    let token = server.token().as_str().to_owned();

    let unauth = raw_http_request(
        port,
        &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(unauth.starts_with("HTTP/1.1 401"), "expected 401: {unauth}");

    let favicon = raw_http_request(
        port,
        &format!(
            "GET /favicon.svg HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        favicon.starts_with("HTTP/1.1 200")
            && favicon.contains("image/svg+xml")
            && favicon.contains("<svg"),
        "expected public SVG favicon: {favicon}"
    );
    let favicon_ico = raw_http_request(
        port,
        &format!(
            "GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        favicon_ico.starts_with("HTTP/1.1 200") && favicon_ico.contains("<svg"),
        "expected /favicon.ico fallback: {favicon_ico}"
    );

    let exchange = raw_http_request(
        port,
        &format!(
            "GET /?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        exchange.starts_with("HTTP/1.1 303"),
        "expected 303: {exchange}"
    );
    assert!(exchange.contains("rgr_session=") && exchange.contains("HttpOnly"));

    let page = raw_http_request(
        port,
        &format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: rgr_session={token}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(page.starts_with("HTTP/1.1 200") && page.contains("<rgr-app"));

    assert!(
        tokio_tungstenite::connect_async(ws_request(port, &token, "https://evil.example"))
            .await
            .is_err(),
        "cross-origin WS should be rejected"
    );

    server.shutdown().await.expect("clean shutdown");
    agent_task.await.expect("agent task exited");
}

#[tokio::test]
async fn web_server_multiplexes_concurrent_ws_clients_and_broadcasts() {
    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();
    let agent_task = spawn_fake_agent(agent_ep);
    let server = start_shared_test_server(
        WebServerConfig {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            web_dir: PathBuf::from("/nonexistent-rgr-web-test-dir"),
            token_file: None,
            rotate_token: false,
            browser_open: BrowserOpen::Never,
        },
        client_ep,
    )
    .await
    .expect("start web server");
    let port = server.addr().port();
    let token = server.token().as_str().to_owned();
    let origin = format!("http://127.0.0.1:{port}");

    let (mut ws1, _) = tokio_tungstenite::connect_async(ws_request(port, &token, &origin))
        .await
        .expect("connect ws1");
    let (mut ws2, _) = tokio_tungstenite::connect_async(ws_request(port, &token, &origin))
        .await
        .expect("connect ws2");

    ws1.send(Message::Text(
        r#"{"jsonrpc":"2.0","id":1,"method":"client/one","params":{"n":1}}"#.into(),
    ))
    .await
    .expect("send ws1");
    ws2.send(Message::Text(
        r#"{"jsonrpc":"2.0","id":1,"method":"broadcast/test","params":{"n":2}}"#.into(),
    ))
    .await
    .expect("send ws2");

    let mut ws1_frames = Vec::new();
    let mut ws2_frames = Vec::new();
    for _ in 0..2 {
        let t1 = ws1
            .next()
            .await
            .expect("ws1")
            .expect("ok")
            .into_text()
            .expect("txt");
        ws1_frames.push(serde_json::from_str::<serde_json::Value>(&t1).expect("json"));

        let t2 = ws2
            .next()
            .await
            .expect("ws2")
            .expect("ok")
            .into_text()
            .expect("txt");
        ws2_frames.push(serde_json::from_str::<serde_json::Value>(&t2).expect("json"));
    }

    assert!(
        ws1_frames
            .iter()
            .any(|m| m["id"] == 1 && m["result"]["echoMethod"] == "client/one"),
        "ws1 frames: {ws1_frames:?}"
    );
    assert!(
        ws1_frames
            .iter()
            .any(|m| m["method"] == "rgr/ui/toast" && m["params"]["message"] == "hello-all"),
        "ws1 frames: {ws1_frames:?}"
    );
    assert!(
        ws2_frames
            .iter()
            .any(|m| m["id"] == 1 && m["result"]["echoMethod"] == "broadcast/test"),
        "ws2 frames: {ws2_frames:?}"
    );
    assert!(
        ws2_frames
            .iter()
            .any(|m| m["method"] == "rgr/ui/toast" && m["params"]["message"] == "hello-all"),
        "ws2 frames: {ws2_frames:?}"
    );

    // Direct Rust fast-path `rgr/ping` returns `{ "ok": true }` without hitting the Agent VM.
    ws1.send(Message::Text(
        r#"{"jsonrpc":"2.0","id":99,"method":"rgr/ping","params":{}}"#.into(),
    ))
    .await
    .expect("send rgr/ping");
    let pong_txt = ws1
        .next()
        .await
        .expect("ws1 pong")
        .expect("ok")
        .into_text()
        .expect("txt");
    let pong: serde_json::Value = serde_json::from_str(&pong_txt).expect("valid pong json");
    assert_eq!(pong["id"], 99);
    assert_eq!(pong["result"]["ok"], true);

    server.shutdown().await.expect("clean shutdown");
    agent_task.await.expect("agent task exited");
}

#[tokio::test]
async fn web_server_lan_mode_allows_same_host_origin_and_blocks_cross_site() {
    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();
    let agent_task = spawn_fake_agent(agent_ep);
    let server = start_shared_test_server(
        WebServerConfig {
            host: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 0,
            web_dir: PathBuf::from("/nonexistent-rgr-web-test-dir"),
            token_file: None,
            rotate_token: false,
            browser_open: BrowserOpen::Never,
        },
        client_ep,
    )
    .await
    .expect("start LAN web server");
    let port = server.addr().port();
    let token = server.token().as_str().to_owned();

    // Same-host LAN Origin (matching Host header) must succeed
    let mut lan_req = format!("ws://127.0.0.1:{port}/ws")
        .into_client_request()
        .expect("ws req");
    lan_req.headers_mut().insert(
        "Host",
        format!("192.168.1.50:{port}").parse().expect("host"),
    );
    lan_req.headers_mut().insert(
        "Origin",
        format!("http://192.168.1.50:{port}")
            .parse()
            .expect("origin"),
    );
    lan_req.headers_mut().insert(
        "Cookie",
        format!("rgr_session={token}").parse().expect("cookie"),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(lan_req)
        .await
        .expect("same-host LAN WS should succeed");
    ws.send(Message::Text(
        r#"{"jsonrpc":"2.0","id":7,"method":"lan/ping","params":{}}"#.into(),
    ))
    .await
    .expect("send ping");
    let reply = ws
        .next()
        .await
        .expect("reply")
        .expect("ok")
        .into_text()
        .expect("text");
    assert!(reply.contains("lan/ping"), "unexpected reply: {reply}");

    // Cross-site Origin must still be rejected even in LAN mode
    assert!(
        tokio_tungstenite::connect_async(ws_request(port, &token, "https://evil.example"))
            .await
            .is_err(),
        "cross-site WS must remain blocked in LAN mode"
    );

    server.shutdown().await.expect("clean shutdown");
    agent_task.await.expect("agent task exited");
}

async fn recv_ws_json(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    label: &str,
) -> serde_json::Value {
    let text = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
        .await
        .unwrap_or_else(|_| panic!("{label}: timeout waiting for WS frame"))
        .unwrap_or_else(|| panic!("{label}: WS stream ended"))
        .unwrap_or_else(|e| panic!("{label}: WS error: {e}"))
        .into_text()
        .unwrap_or_else(|e| panic!("{label}: non-text frame: {e}"));
    serde_json::from_str(&text).expect("valid JSON")
}

async fn fetch_plugin_manifest(port: u16, token: &str) -> serde_json::Value {
    let raw = raw_http_request(
        port,
        &format!(
            "GET /api/plugins HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: rgr_session={token}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let body = raw.split("\r\n\r\n").nth(1).expect("http body");
    serde_json::from_str(body).expect("manifest json")
}

#[tokio::test]
async fn web_server_serves_fresh_plugin_manifest_and_broadcasts_explicit_reload() {
    let base_tmp = std::env::temp_dir().join(format!(
        "rgr_web_hmr_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&base_tmp).expect("create base temp dir");
    let web_dir = base_tmp.join("web");
    let plugins_dir = web_dir.join("plugins");

    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();
    let agent_task = spawn_fake_agent(agent_ep);
    let server = start_exclusive_test_server(
        WebServerConfig {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            web_dir: web_dir.clone(),
            token_file: None,
            rotate_token: false,
            browser_open: BrowserOpen::Never,
        },
        client_ep,
    )
    .await
    .expect("start web server");
    let port = server.addr().port();
    let token = server.token().as_str().to_owned();
    let origin = format!("http://127.0.0.1:{port}");

    let (mut ws, _) = tokio_tungstenite::connect_async(ws_request(port, &token, &origin))
        .await
        .expect("connect WS");

    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#.into(),
    ))
    .await
    .expect("send initialize over WS");
    let _init_ack = recv_ws_json(&mut ws, "initialize ack").await;

    // 1. Creating `<web_dir>/plugins/demo_chart.js` and `custom.css` + explicit `rgr/ui/reload_plugins`
    std::fs::create_dir_all(&plugins_dir).expect("create web/plugins dir on the fly");
    let plugin_file = plugins_dir.join("demo_chart.js");
    let custom_css = web_dir.join("custom.css");
    std::fs::write(&plugin_file, "export function register() {}\n").expect("write plugin v1");
    std::fs::write(&custom_css, ":root { --demo: 1; }\n").expect("write custom.css v1");

    server.hub().broadcast_raw(
        r#"{"jsonrpc":"2.0","method":"rgr/ui/reload_plugins","params":{"force":false}}"#.to_owned(),
    );
    let msg = recv_ws_json(&mut ws, "explicit reload broadcast v1").await;
    assert_eq!(msg["method"], "rgr/ui/reload_plugins");

    let manifest_v1 = fetch_plugin_manifest(port, &token).await;
    assert_eq!(manifest_v1["entries"][0]["file"], "demo_chart.js");
    let ver1 = manifest_v1["entries"][0]["version"]
        .as_str()
        .expect("version v1")
        .to_owned();
    let css_ver1 = manifest_v1["customCssVersion"]
        .as_str()
        .expect("customCssVersion v1")
        .to_owned();

    // 2. Modifying both files bumps their version stamps on `/api/plugins`
    std::fs::write(
        &plugin_file,
        "export function register(ui) { ui.onCleanup(() => {}); }\n",
    )
    .expect("write plugin v2");
    std::fs::write(&custom_css, ":root { --demo: 2; color: red; }\n").expect("write custom.css v2");

    server.hub().broadcast_raw(
        r#"{"jsonrpc":"2.0","method":"rgr/ui/reload_plugins","params":{"force":true}}"#.to_owned(),
    );
    let msg2 = recv_ws_json(&mut ws, "explicit reload broadcast v2").await;
    assert_eq!(msg2["method"], "rgr/ui/reload_plugins");

    let manifest_v2 = fetch_plugin_manifest(port, &token).await;
    let ver2 = manifest_v2["entries"][0]["version"]
        .as_str()
        .expect("version v2");
    let css_ver2 = manifest_v2["customCssVersion"]
        .as_str()
        .expect("customCssVersion v2");
    assert_ne!(
        ver1, ver2,
        "edited plugin must receive a fresh version stamp"
    );
    assert_ne!(
        css_ver1, css_ver2,
        "edited custom.css must receive a fresh version stamp"
    );

    server.shutdown().await.expect("clean shutdown");
    agent_task.await.expect("agent task exited");
    let _ = std::fs::remove_dir_all(&base_tmp);
}

#[tokio::test]
async fn web_server_oauth_callback_validates_state_and_delivers_code() {
    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();
    let agent_task = spawn_fake_agent(agent_ep);
    let server = start_shared_test_server(
        WebServerConfig {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            web_dir: PathBuf::from(".rgr/nonexistent_oauth_test"),
            token_file: None,
            rotate_token: false,
            browser_open: BrowserOpen::Never,
        },
        client_ep,
    )
    .await
    .expect("start oauth web server");
    let port = server.addr().port();
    let broker = server.oauth_broker();
    assert_eq!(
        broker.callback_url(),
        format!("http://127.0.0.1:{port}/oauth/callback")
    );

    // 1. Unknown state is rejected with 400 Bad Request.
    let bad_resp = raw_http_request(
        port,
        &format!(
            "GET /oauth/callback?code=abc&state=forged HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(bad_resp.starts_with("HTTP/1.1 400"), "got: {bad_resp}");

    // 2. Registered state succeeds (without requiring Web UI session cookie) and delivers code.
    broker.register("st-ok-123");
    let ok_resp = raw_http_request(
        port,
        &format!(
            "GET /oauth/callback?code=authcode-777&state=st-ok-123 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(ok_resp.starts_with("HTTP/1.1 200"), "got: {ok_resp}");
    assert!(
        ok_resp
            .to_ascii_lowercase()
            .contains("referrer-policy: no-referrer")
    );
    assert!(ok_resp.contains("Authorization Complete"));

    let payload = broker.take_result("st-ok-123").expect("delivered payload");
    assert_eq!(payload.code.as_deref(), Some("authcode-777"));

    // 3. Replaying the same state is rejected with 400.
    let replay_resp = raw_http_request(
        port,
        &format!(
            "GET /oauth/callback?code=authcode-777&state=st-ok-123 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        replay_resp.starts_with("HTTP/1.1 400"),
        "got: {replay_resp}"
    );

    server.shutdown().await.expect("clean shutdown");
    agent_task.await.expect("agent task exited");
}

async fn raw_upload_post(
    port: u16,
    token: &str,
    origin: &str,
    filename: &str,
    content_type: &str,
    body: &[u8],
) -> String {
    let mut req = format!(
        "POST /api/uploads HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: rgr_session={token}\r\nOrigin: {origin}\r\nX-File-Name: {filename}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    req.extend_from_slice(body);
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    tokio::io::AsyncWriteExt::write_all(&mut stream, &req)
        .await
        .expect("write upload");
    let mut resp = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut resp)
        .await
        .expect("read upload resp");
    String::from_utf8_lossy(&resp).into_owned()
}

async fn get_authed_path(port: u16, token: &str, path: &str) -> String {
    raw_http_request(
        port,
        &format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: rgr_session={token}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await
}

async fn assert_upload_xss_and_edge_cases(port: u16, token: &str, origin: &str) {
    // 3. HTML spoofed as `image/png` must NOT be treated as image and must serve as `attachment`.
    let html_resp = raw_upload_post(
        port,
        token,
        origin,
        "evil.html",
        "image/png",
        b"<script>alert(1)</script>",
    )
    .await;
    assert!(html_resp.starts_with("HTTP/1.1 201"), "got: {html_resp}");
    let html_meta: serde_json::Value =
        serde_json::from_str(html_resp.split("\r\n\r\n").nth(1).expect("html json"))
            .expect("parse html meta");
    assert_eq!(html_meta["isImage"], false);

    let get_html = get_authed_path(port, token, html_meta["url"].as_str().expect("html url")).await;
    let lower_html = get_html.to_ascii_lowercase();
    assert!(lower_html.contains("content-disposition: attachment"));
    assert!(lower_html.contains("x-content-type-options: nosniff"));

    // 4. Empty upload -> 400 Bad Request; long filename keeps `.csv` extension.
    let empty_resp = raw_upload_post(port, token, origin, "empty.txt", "text/plain", b"").await;
    assert!(empty_resp.starts_with("HTTP/1.1 400"), "got: {empty_resp}");

    let long_csv = format!("{}.csv", "metrics_".repeat(20));
    let csv_resp = raw_upload_post(port, token, origin, &long_csv, "text/csv", b"a,b\n1,2\n").await;
    assert!(csv_resp.starts_with("HTTP/1.1 201"), "got: {csv_resp}");
    let csv_meta: serde_json::Value =
        serde_json::from_str(csv_resp.split("\r\n\r\n").nth(1).expect("csv json"))
            .expect("parse csv meta");
    let csv_url = csv_meta["url"].as_str().expect("csv url");
    assert!(
        std::path::Path::new(csv_url)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("csv")),
        "expected .csv preserved: {csv_url}"
    );
    let get_csv = get_authed_path(port, token, csv_url).await;
    assert!(
        get_csv
            .to_ascii_lowercase()
            .contains("content-type: text/csv"),
        "got: {get_csv}"
    );
}

#[tokio::test]
async fn web_server_upload_endpoint_enforces_auth_origin_sniffs_images_and_blocks_xss() {
    let base_tmp = std::env::temp_dir().join(format!(
        "rgr_web_upload_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let web_dir = base_tmp.join("web");
    std::fs::create_dir_all(&web_dir).expect("create web dir");

    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();
    let agent_task = spawn_fake_agent(agent_ep);
    let server = start_shared_test_server(
        WebServerConfig {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            web_dir,
            token_file: None,
            rotate_token: false,
            browser_open: BrowserOpen::Never,
        },
        client_ep,
    )
    .await
    .expect("start upload web server");
    let port = server.addr().port();
    let token = server.token().as_str().to_owned();
    let origin = format!("http://127.0.0.1:{port}");

    // 1. Unauthenticated -> 401; cross-origin -> 403.
    let unauth = raw_http_request(
        port,
        &format!(
            "POST /api/uploads HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest"
        ),
    )
    .await;
    assert!(unauth.starts_with("HTTP/1.1 401"), "got: {unauth}");

    let cross = raw_upload_post(
        port,
        &token,
        "https://evil.example",
        "x.txt",
        "text/plain",
        b"test",
    )
    .await;
    assert!(cross.starts_with("HTTP/1.1 403"), "got: {cross}");

    // 2. Valid PNG upload -> 201 Created + inline safe raster serving.
    let png_resp = raw_upload_post(
        port,
        &token,
        &origin,
        "shot.png",
        "application/octet-stream",
        b"\x89PNG\r\n\x1a\nfake-png-bytes",
    )
    .await;
    assert!(png_resp.starts_with("HTTP/1.1 201"), "got: {png_resp}");
    let png_meta: serde_json::Value =
        serde_json::from_str(png_resp.split("\r\n\r\n").nth(1).expect("json body"))
            .expect("parse upload JSON");
    assert_eq!(png_meta["isImage"], true);
    assert_eq!(png_meta["mimeType"], "image/png");

    let get_png = get_authed_path(port, &token, png_meta["url"].as_str().expect("url")).await;
    let lower_png = get_png.to_ascii_lowercase();
    assert!(get_png.starts_with("HTTP/1.1 200"), "got: {get_png}");
    assert!(lower_png.contains("content-type: image/png"));
    assert!(lower_png.contains("content-disposition: inline"));
    assert!(lower_png.contains("x-content-type-options: nosniff"));
    assert!(lower_png.contains("immutable"));

    assert_upload_xss_and_edge_cases(port, &token, &origin).await;

    server.shutdown().await.expect("clean shutdown");
    agent_task.await.expect("agent task exited");
    let _ = std::fs::remove_dir_all(&base_tmp);
}
