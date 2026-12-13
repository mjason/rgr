//! Axum HTTP and WebSocket server hosting the zero-build Web Components shell
//! and bridging browser clients to the in-process ACP Agent VM.

use std::collections::HashMap;
use std::env;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use rgr_acp::AcpEndpoint;
use rgr_rt::{FsWatchConfig, start_fs_watcher};
use tokio::net::TcpListener;
use tokio::sync::watch;

const PLUGIN_WATCH_DEBOUNCE: Duration = Duration::from_millis(120);
const WS_PING_INTERVAL: Duration = Duration::from_secs(20);
const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(65);
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(15);
const PLUGIN_RELOAD_NOTIFICATION: &str =
    r#"{"jsonrpc":"2.0","method":"rgr/ui/reload_plugins","params":{"source":"watcher"}}"#;

use crate::assets::{
    OverlayLookup, embedded_asset, mime_for_path, read_plugin_manifest_async,
    resolve_overlay_file_async,
};
use crate::auth::{AuthToken, is_valid_origin};
use crate::hub::AcpHub;
use crate::oauth::{OAuthCallbackBroker, OAuthCallbackPayload, escape_html};
use crate::uploads::{
    MAX_UPLOAD_BYTES, UploadError, is_safe_inline_image_mime, mime_for_stored_upload,
    percent_decode, resolve_upload_path, save_upload,
};

/// Controls whether `rgr web` opens the local system browser on startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrowserOpen {
    /// Open the browser automatically unless running inside an SSH session.
    #[default]
    Auto,
    /// Never launch a browser automatically (always print the launch URL only).
    Never,
}

/// Configuration for the embedded `rgr-web` server.
#[derive(Debug, Clone)]
pub struct WebServerConfig {
    /// IP address to bind (`127.0.0.1` for local-only, `0.0.0.0` for LAN access).
    pub host: IpAddr,
    /// TCP port to bind (`0` selects an ephemeral OS port).
    pub port: u16,
    /// Optional `.rgr/web` directory for user/agent CSS and plugin ESM overrides.
    pub web_dir: PathBuf,
    /// Optional file path (e.g. `.rgr/.web_token`) used to persist the auth token
    /// across server restarts so open browser tabs reconnect seamlessly.
    pub token_file: Option<PathBuf>,
    /// When `true` and `token_file` is set, rotate the stored token on startup.
    pub rotate_token: bool,
    /// Browser auto-launch policy.
    pub browser_open: BrowserOpen,
}

impl Default for WebServerConfig {
    fn default() -> Self {
        Self {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 7878,
            web_dir: PathBuf::from(".rgr/web"),
            token_file: None,
            rotate_token: false,
            browser_open: BrowserOpen::Auto,
        }
    }
}

/// Best-effort detection of the primary outbound LAN IPv4 address using the OS
/// routing table (sends no network packets).
#[must_use]
pub fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    sock.connect((Ipv4Addr::new(192, 0, 2, 1), 80)).ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// Handle to a running web server created by [`start_web_server`], providing its
/// bound address, one-time authenticated launch URL, and graceful shutdown trigger.
#[derive(Debug)]
pub struct RunningWebServer {
    addr: SocketAddr,
    token: AuthToken,
    hub: AcpHub,
    oauth_broker: OAuthCallbackBroker,
    shutdown_tx: Option<watch::Sender<bool>>,
    join_handle: Option<tokio::task::JoinHandle<Result<(), std::io::Error>>>,
    watcher_handle: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for RunningWebServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        self.hub.close_agent();
    }
}

impl RunningWebServer {
    /// Local socket address the server is listening on.
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Authentication token for programmatic clients / tests.
    #[must_use]
    pub const fn token(&self) -> &AuthToken {
        &self.token
    }

    fn local_host(&self) -> String {
        match self.addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_owned(),
            IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_owned(),
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        }
    }

    /// One-time authenticated launch URL for local access (`http://127.0.0.1:<port>/?token=...`,
    /// or the bound host IP when bound to a specific non-wildcard address).
    #[must_use]
    pub fn launch_url(&self) -> String {
        format!(
            "http://{}:{}/?token={}",
            self.local_host(),
            self.addr.port(),
            self.token.as_str()
        )
    }

    /// One-time authenticated LAN launch URL when bound to a non-loopback interface.
    #[must_use]
    pub fn lan_launch_url(&self) -> Option<String> {
        let ip = self.addr.ip();
        if ip.is_loopback() {
            return None;
        }
        let lan_host = if ip.is_unspecified() {
            detect_lan_ipv4()?.to_string()
        } else {
            match ip {
                IpAddr::V4(v4) => v4.to_string(),
                IpAddr::V6(v6) => format!("[{v6}]"),
            }
        };
        Some(format!(
            "http://{lan_host}:{}/?token={}",
            self.addr.port(),
            self.token.as_str()
        ))
    }

    /// Plain base URL matching [`Self::launch_url`] without query parameters.
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}:{}/", self.local_host(), self.addr.port())
    }

    /// Access the underlying WS-to-ACP hub.
    #[must_use]
    pub const fn hub(&self) -> &AcpHub {
        &self.hub
    }

    /// Access the built-in `OAuth2` callback broker mounted at `/oauth/callback`.
    #[must_use]
    pub fn oauth_broker(&self) -> OAuthCallbackBroker {
        self.oauth_broker.clone()
    }

    /// Request graceful shutdown and wait for the HTTP server task to finish.
    ///
    /// # Errors
    /// Returns an error if the underlying TCP server exited with an I/O error.
    pub async fn shutdown(mut self) -> Result<(), crate::WebError> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        self.hub.close_agent();
        if let Some(watcher_handle) = self.watcher_handle.take() {
            let _ = watcher_handle.await;
        }
        if let Some(handle) = self.join_handle.take() {
            handle
                .await
                .map_err(crate::WebError::TaskJoin)?
                .map_err(crate::WebError::Io)?;
        }
        Ok(())
    }

    /// Wait until either the server stops on its own or a Ctrl-C signal arrives.
    ///
    /// # Errors
    /// Returns an error if waiting for shutdown or serving fails.
    pub async fn wait_until_ctrl_c(mut self) -> Result<(), crate::WebError> {
        let mut shutdown_tx = self.shutdown_tx.take();
        let watcher_handle = self.watcher_handle.take();
        let Some(mut join_handle) = self.join_handle.take() else {
            return Ok(());
        };

        let result = tokio::select! {
            ctrl = tokio::signal::ctrl_c() => {
                let _ = ctrl;
                if let Some(tx) = shutdown_tx.take() {
                    let _ = tx.send(true);
                }
                self.hub.close_agent();
                join_handle
                    .await
                    .map_err(crate::WebError::TaskJoin)?
                    .map_err(crate::WebError::Io)
            }
            served = &mut join_handle => {
                if let Some(tx) = shutdown_tx.take() {
                    let _ = tx.send(true);
                }
                self.hub.close_agent();
                served
                    .map_err(crate::WebError::TaskJoin)?
                    .map_err(crate::WebError::Io)
            }
        };
        if let Some(wh) = watcher_handle {
            let _ = wh.await;
        }
        result
    }
}

#[derive(Clone)]
struct AppState {
    token: AuthToken,
    port: u16,
    allow_lan: bool,
    web_dir: PathBuf,
    uploads_dir: PathBuf,
    hub: AcpHub,
    oauth_broker: OAuthCallbackBroker,
}

fn default_uploads_dir(web_dir: &Path) -> PathBuf {
    if web_dir.file_name().is_some_and(|n| n == "web")
        && let Some(parent) = web_dir.parent()
        && !parent.as_os_str().is_empty()
    {
        return parent.join("uploads");
    }
    web_dir.join("uploads")
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(handle_root))
        .route("/favicon.svg", get(handle_favicon))
        .route("/favicon.ico", get(handle_favicon))
        .route("/ws", get(handle_ws))
        .route("/oauth/callback", get(handle_oauth_callback))
        .route("/custom.css", get(handle_custom_css))
        .route("/api/plugins", get(handle_plugins_manifest))
        .route(
            "/api/uploads",
            post(handle_upload_create).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route("/uploads/{id}", get(handle_upload_get))
        .route("/plugins/{*path}", get(handle_plugin_file))
        .route("/assets/{*path}", get(handle_asset))
        .with_state(state)
}

/// Start the embedded Axum web server connected to `agent_client_endpoint`.
///
/// # Errors
/// Returns [`crate::WebError`] if generating the auth token or binding the socket fails.
pub async fn start_web_server(
    config: WebServerConfig,
    agent_client_endpoint: AcpEndpoint,
) -> Result<RunningWebServer, crate::WebError> {
    let token = match (&config.token_file, config.rotate_token) {
        (Some(path), true) => AuthToken::rotate_at(path),
        (Some(path), false) => AuthToken::load_or_create(path),
        (None, _) => AuthToken::generate(),
    }
    .map_err(crate::WebError::Token)?;
    let bind_addr = SocketAddr::new(config.host, config.port);
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| crate::WebError::Bind {
            addr: bind_addr,
            source: e,
        })?;
    let addr = listener.local_addr().map_err(|e| crate::WebError::Bind {
        addr: bind_addr,
        source: e,
    })?;

    let hub = AcpHub::spawn(agent_client_endpoint);
    let callback_host = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_owned(),
        IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_owned(),
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    let oauth_broker = OAuthCallbackBroker::new(format!(
        "http://{callback_host}:{}/oauth/callback",
        addr.port()
    ));
    let watch_web_dir = config.web_dir.clone();
    let uploads_dir = default_uploads_dir(&config.web_dir);
    let state = AppState {
        token: token.clone(),
        port: addr.port(),
        allow_lan: !addr.ip().is_loopback(),
        web_dir: config.web_dir,
        uploads_dir,
        hub: hub.clone(),
        oauth_broker: oauth_broker.clone(),
    };

    let app = build_router(state);

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let watcher_shutdown_rx = shutdown_rx.clone();
    let watcher_hub = hub.clone();
    let watcher_handle = match start_fs_watcher(
        &FsWatchConfig::new(&watch_web_dir)
            .recursive(true)
            .debounce(PLUGIN_WATCH_DEBOUNCE),
    ) {
        Ok(watcher) => {
            let initial_manifest = read_plugin_manifest_async(watch_web_dir.clone()).await;
            tokio::spawn(async move {
                watch_web_plugins(
                    watch_web_dir,
                    watcher,
                    initial_manifest,
                    watcher_hub,
                    watcher_shutdown_rx,
                )
                .await;
            })
        }
        Err(err) => {
            eprintln!("[rgr-web] plugin watcher disabled: {err}");
            tokio::spawn(async {})
        }
    };

    let join_handle = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                while !*shutdown_rx.borrow() {
                    if shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
    });

    Ok(RunningWebServer {
        addr,
        token,
        hub,
        oauth_broker,
        shutdown_tx: Some(shutdown_tx),
        join_handle: Some(join_handle),
        watcher_handle: Some(watcher_handle),
    })
}

/// Watch `<web_dir>` using the OS-native filesystem watcher (`inotify` / `FSEvents` /
/// `ReadDirectoryChangesW`) with zero idle polling and broadcast `rgr/ui/reload_plugins`
/// whenever `<web_dir>/plugins/*.js` or `<web_dir>/custom.css` changes.
async fn watch_web_plugins(
    web_dir: PathBuf,
    mut watcher: rgr_rt::FsWatcher,
    mut last_manifest: crate::assets::PluginManifest,
    hub: AcpHub,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    watcher.stop();
                    break;
                }
            }
            item = watcher.recv() => {
                let Some(res) = item else {
                    break;
                };
                if let Err(err) = res {
                    eprintln!("[rgr-web] plugin watcher warning: {err}");
                }
                let current = read_plugin_manifest_async(web_dir.clone()).await;
                if current != last_manifest {
                    last_manifest = current;
                    if hub.client_count() > 0 {
                        hub.broadcast_raw(PLUGIN_RELOAD_NOTIFICATION.to_owned());
                    }
                }
            }
        }
    }
}

/// Detect whether the current process is running inside an SSH session.
#[must_use]
pub fn is_ssh_session() -> bool {
    env::var_os("SSH_CONNECTION").is_some()
        || env::var_os("SSH_TTY").is_some()
        || env::var_os("SSH_CLIENT").is_some()
}

/// Best-effort open a URL in the user's default browser when appropriate.
pub fn maybe_open_browser(url: &str, mode: BrowserOpen) {
    if mode == BrowserOpen::Never || is_ssh_session() {
        return;
    }

    #[cfg(target_os = "macos")]
    let spawned = Command::new("open").arg(url).spawn();

    #[cfg(target_os = "linux")]
    let spawned = Command::new("xdg-open").arg(url).spawn();

    #[cfg(target_os = "windows")]
    let spawned = Command::new("cmd").args(["/C", "start", "", url]).spawn();

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    if let Ok(mut child) = spawned {
        let _ = std::thread::Builder::new()
            .name("rgr-open-browser".to_owned())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

async fn handle_root(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    // Exchange `?token=...` into an `HttpOnly; SameSite=Strict` cookie and redirect to `/`.
    if let Some(candidate) = params.get("token") {
        if state.token.matches(candidate) {
            let mut resp = Redirect::to("/").into_response();
            if let Ok(cookie) = HeaderValue::from_str(&state.token.set_cookie_header()) {
                resp.headers_mut().insert(header::SET_COOKIE, cookie);
            }
            return resp;
        }
        return unauthorized_page();
    }

    if !state.token.is_authorized(&headers) {
        return unauthorized_page();
    }

    serve_overlay_or_embedded(state.web_dir, "index.html").await
}

async fn handle_favicon(State(state): State<AppState>) -> Response {
    serve_overlay_or_embedded(state.web_dir, "favicon.svg").await
}

async fn handle_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(path): AxumPath<String>,
) -> Response {
    if !state.token.is_authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let rel = format!("assets/{path}");
    serve_overlay_or_embedded(state.web_dir, &rel).await
}

async fn handle_custom_css(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.token.is_authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match resolve_overlay_file_async(state.web_dir, "custom.css".to_owned()).await {
        OverlayLookup::Found(file_path) => match tokio::fs::read(&file_path).await {
            Ok(bytes) => text_response(StatusCode::OK, "text/css; charset=utf-8", bytes),
            Err(_) => text_response(StatusCode::OK, "text/css; charset=utf-8", Vec::new()),
        },
        OverlayLookup::Missing => text_response(
            StatusCode::OK,
            "text/css; charset=utf-8",
            b"/* Optional overrides: place CSS in .rgr/web/custom.css */\n".to_vec(),
        ),
        OverlayLookup::Forbidden => StatusCode::FORBIDDEN.into_response(),
    }
}

async fn handle_plugins_manifest(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.token.is_authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let manifest = read_plugin_manifest_async(state.web_dir).await;
    let plugins: Vec<&str> = manifest.entries.iter().map(|e| e.file.as_str()).collect();
    let entries: Vec<_> = manifest
        .entries
        .iter()
        .map(|e| serde_json::json!({ "file": e.file, "version": e.version }))
        .collect();
    let body = serde_json::json!({
        "plugins": plugins,
        "entries": entries,
        "customCssVersion": manifest.custom_css_version,
    })
    .to_string();
    text_response(
        StatusCode::OK,
        "application/json; charset=utf-8",
        body.into_bytes(),
    )
}

async fn handle_plugin_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(path): AxumPath<String>,
) -> Response {
    if !state.token.is_authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let rel = format!("plugins/{path}");
    match resolve_overlay_file_async(state.web_dir, rel).await {
        OverlayLookup::Found(file_path) => match tokio::fs::read(&file_path).await {
            Ok(bytes) => text_response(StatusCode::OK, mime_for_path(&file_path), bytes),
            Err(_) => StatusCode::NOT_FOUND.into_response(),
        },
        OverlayLookup::Missing => StatusCode::NOT_FOUND.into_response(),
        OverlayLookup::Forbidden => StatusCode::FORBIDDEN.into_response(),
    }
}

async fn handle_upload_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.token.is_authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !is_valid_origin(&headers, state.port, state.allow_lan) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let raw_name = headers
        .get("x-file-name")
        .and_then(|v| v.to_str().ok())
        .map_or_default(percent_decode);
    let declared_mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    let uploads_dir = state.uploads_dir.clone();

    let saved = tokio::task::spawn_blocking(move || {
        save_upload(&uploads_dir, &raw_name, &declared_mime, &body)
    })
    .await;

    match saved {
        Ok(Ok(meta)) => {
            let payload = serde_json::json!({
                "id": meta.id,
                "name": meta.original_name,
                "mimeType": meta.mime_type,
                "size": meta.size,
                "isImage": meta.is_image,
                "url": meta.url,
                "path": meta.path.to_string_lossy(),
            })
            .to_string();
            text_response(
                StatusCode::CREATED,
                "application/json; charset=utf-8",
                payload.into_bytes(),
            )
        }
        Ok(Err(err)) => {
            let (status, client_msg) = match err {
                UploadError::Empty => (StatusCode::BAD_REQUEST, err.to_string()),
                UploadError::TooLarge { .. } => (StatusCode::PAYLOAD_TOO_LARGE, err.to_string()),
                UploadError::Io(_) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failed to store uploaded file".to_owned(),
                ),
            };
            let payload = serde_json::json!({ "error": client_msg }).to_string();
            text_response(
                status,
                "application/json; charset=utf-8",
                payload.into_bytes(),
            )
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn handle_upload_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !state.token.is_authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let uploads_dir = state.uploads_dir.clone();
    let resolved =
        tokio::task::spawn_blocking(move || resolve_upload_path(&uploads_dir, &id)).await;
    let Ok(Some(file_path)) = resolved else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(bytes) = tokio::fs::read(&file_path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let mime = mime_for_stored_upload(&file_path, &bytes);
    let disposition = if is_safe_inline_image_mime(mime) {
        "inline"
    } else {
        "attachment"
    };
    let mut resp = (StatusCode::OK, bytes).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static(disposition),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400, immutable"),
    );
    resp
}

async fn handle_ws(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !state.token.is_authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !is_valid_origin(&headers, state.port, state.allow_lan) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let hub = state.hub.clone();
    ws.on_upgrade(move |socket| drive_ws(socket, hub))
}

#[derive(Debug, PartialEq, Eq)]
enum WsPingAction {
    NotPing,
    Consumed,
    Reply(String),
}

fn try_handle_ws_ping(text: &str) -> WsPingAction {
    if !text.contains("rgr/ping") {
        return WsPingAction::NotPing;
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
        return WsPingAction::NotPing;
    };
    let Some(obj) = val.as_object() else {
        return WsPingAction::NotPing;
    };
    if obj.get("method").and_then(serde_json::Value::as_str) != Some("rgr/ping") {
        return WsPingAction::NotPing;
    }
    match obj.get("id") {
        Some(id) => WsPingAction::Reply(
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "ok": true }
            })
            .to_string(),
        ),
        None => WsPingAction::Consumed,
    }
}

async fn send_ws_frame(
    ws_tx: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    msg: Message,
) -> bool {
    matches!(
        tokio::time::timeout(WS_SEND_TIMEOUT, ws_tx.send(msg)).await,
        Ok(Ok(()))
    )
}

async fn close_ws_sink(ws_tx: &mut futures_util::stream::SplitSink<WebSocket, Message>) {
    let _ = tokio::time::timeout(WS_SEND_TIMEOUT, ws_tx.close()).await;
}

async fn drive_ws(socket: WebSocket, hub: AcpHub) {
    let mut client = hub.attach();
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut ping_interval = tokio::time::interval(WS_PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_interval.tick().await;
    let mut last_inbound = tokio::time::Instant::now();

    loop {
        tokio::select! {
            outbound = client.next_outbound() => {
                let Some(line) = outbound else {
                    close_ws_sink(&mut ws_tx).await;
                    break;
                };
                if !send_ws_frame(&mut ws_tx, Message::Text(line.into())).await {
                    break;
                }
            }
            inbound = ws_rx.next() => {
                match inbound {
                    Some(Ok(Message::Text(text))) => {
                        last_inbound = tokio::time::Instant::now();
                        match try_handle_ws_ping(&text) {
                            WsPingAction::Reply(reply) => {
                                if !send_ws_frame(&mut ws_tx, Message::Text(reply.into())).await {
                                    break;
                                }
                                continue;
                            }
                            WsPingAction::Consumed => continue,
                            WsPingAction::NotPing => {}
                        }
                        if client.forward_inbound(&text).is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_inbound = tokio::time::Instant::now();
                        if !send_ws_frame(&mut ws_tx, Message::Pong(payload)).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_) | Message::Binary(_))) => {
                        last_inbound = tokio::time::Instant::now();
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                }
            }
            _ = ping_interval.tick() => {
                if last_inbound.elapsed() > WS_IDLE_TIMEOUT {
                    close_ws_sink(&mut ws_tx).await;
                    break;
                }
                if !send_ws_frame(&mut ws_tx, Message::Ping(Bytes::new())).await {
                    break;
                }
            }
        }
    }
}

async fn serve_overlay_or_embedded(web_dir: PathBuf, rel_path: &str) -> Response {
    match resolve_overlay_file_async(web_dir, rel_path.to_owned()).await {
        OverlayLookup::Found(file_path) => match tokio::fs::read(&file_path).await {
            Ok(bytes) => return text_response(StatusCode::OK, mime_for_path(&file_path), bytes),
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        OverlayLookup::Missing => {}
        OverlayLookup::Forbidden => return StatusCode::FORBIDDEN.into_response(),
    }

    if let Some(asset) = embedded_asset(rel_path) {
        return text_response(
            StatusCode::OK,
            asset.content_type,
            asset.body.as_bytes().to_vec(),
        );
    }

    StatusCode::NOT_FOUND.into_response()
}

fn text_response(status: StatusCode, content_type: &'static str, body: Vec<u8>) -> Response {
    let mut resp = (status, body).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, must-revalidate"),
    );
    resp
}

fn unauthorized_page() -> Response {
    let html = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width,initial-scale=1">
  <title>RgR — Authentication Required</title>
  <link rel="icon" type="image/svg+xml" href="/favicon.svg">
  <style>
    body { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; display: grid; place-items: center; min-height: 100dvh; margin: 0; background: #151517; color: #f9fafb; }
    main { max-width: 420px; padding: 28px; border-radius: 16px; background: #1b1b1c; border: 1px solid rgba(255,255,255,0.12); }
    h1 { margin: 0 0 10px; font-size: 18px; font-weight: 600; }
    p { margin: 0; font-size: 14px; line-height: 1.6; color: #cfd3d6; }
    code { padding: 2px 6px; border-radius: 6px; background: #2c2c2e; font-size: 13px; }
  </style>
</head>
<body>
  <main>
    <h1>Authentication Required</h1>
    <p>Open <code>rgr web</code> using the one-time launch URL printed in your terminal (containing <code>?token=...</code>) to establish a local session cookie.</p>
  </main>
</body>
</html>"#;
    text_response(
        StatusCode::UNAUTHORIZED,
        "text/html; charset=utf-8",
        html.as_bytes().to_vec(),
    )
}

/// Start a standalone loopback-only `/oauth/callback` HTTP listener on
/// `127.0.0.1:<port>` (`0` picks an ephemeral port) for CLI/ACP modes where the
/// full Web UI server is not running.
///
/// # Errors
/// Returns [`crate::WebError::Bind`] if binding the loopback TCP listener fails.
pub async fn start_oauth_loopback_broker(
    port: u16,
) -> Result<OAuthCallbackBroker, crate::WebError> {
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| crate::WebError::Bind {
            addr: bind_addr,
            source: e,
        })?;
    let addr = listener.local_addr().map_err(|e| crate::WebError::Bind {
        addr: bind_addr,
        source: e,
    })?;
    let broker =
        OAuthCallbackBroker::new(format!("http://127.0.0.1:{}/oauth/callback", addr.port()));
    let app = Router::new()
        .route("/oauth/callback", get(handle_standalone_oauth_callback))
        .with_state(broker.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(broker)
}

async fn handle_standalone_oauth_callback(
    State(broker): State<OAuthCallbackBroker>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    dispatch_oauth_callback(&broker, &query)
}

async fn handle_oauth_callback(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    dispatch_oauth_callback(&state.oauth_broker, &query)
}

fn dispatch_oauth_callback(
    broker: &OAuthCallbackBroker,
    query: &HashMap<String, String>,
) -> Response {
    let Some(oauth_state) = query.get("state").filter(|s| !s.trim().is_empty()).cloned() else {
        return oauth_result_page(
            StatusCode::BAD_REQUEST,
            "Invalid OAuth Callback",
            "Missing required <code>state</code> parameter. Please restart authorization from RgR.",
        );
    };

    let payload = OAuthCallbackPayload {
        state: oauth_state,
        code: query.get("code").filter(|s| !s.is_empty()).cloned(),
        error: query.get("error").filter(|s| !s.is_empty()).cloned(),
        error_description: query
            .get("error_description")
            .filter(|s| !s.is_empty())
            .cloned(),
    };

    if !broker.deliver(payload.clone()) {
        return oauth_result_page(
            StatusCode::BAD_REQUEST,
            "Authorization Session Expired",
            "This OAuth callback state is unknown, already used, or expired. Please start a fresh authorization from RgR.",
        );
    }

    if let Some(err) = payload.error {
        let desc = payload
            .error_description
            .map_or_default(|d| format!(" — {}", escape_html(&d)));
        let body = format!(
            "Authorization was not granted (<code>{}</code>{}). You can close this tab and return to RgR.",
            escape_html(&err),
            desc
        );
        return oauth_result_page(StatusCode::OK, "Authorization Cancelled", &body);
    }

    oauth_result_page(
        StatusCode::OK,
        "Authorization Complete",
        "RgR has received your OAuth authorization. You can safely close this tab and return to RgR.",
    )
}

fn oauth_result_page(status: StatusCode, title: &str, message_html: &str) -> Response {
    let safe_title = escape_html(title);
    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width,initial-scale=1">
  <title>RgR — {safe_title}</title>
  <link rel="icon" type="image/svg+xml" href="/favicon.svg">
  <style>
    body {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; display: grid; place-items: center; min-height: 100dvh; margin: 0; background: #151517; color: #f9fafb; }}
    main {{ max-width: 440px; padding: 28px; border-radius: 16px; background: #1b1b1c; border: 1px solid rgba(255,255,255,0.12); }}
    h1 {{ margin: 0 0 10px; font-size: 18px; font-weight: 600; }}
    p {{ margin: 0; font-size: 14px; line-height: 1.6; color: #cfd3d6; }}
    code {{ padding: 2px 6px; border-radius: 6px; background: #2c2c2e; font-size: 13px; }}
  </style>
</head>
<body>
  <main>
    <h1>{safe_title}</h1>
    <p>{message_html}</p>
  </main>
</body>
</html>"#
    );
    let mut resp = text_response(status, "text/html; charset=utf-8", html.into_bytes());
    resp.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::{WsPingAction, try_handle_ws_ping};

    #[test]
    fn ws_ping_fast_path_handles_requests_and_ignores_normal_rpc() {
        let WsPingAction::Reply(reply) =
            try_handle_ws_ping(r#"{"jsonrpc":"2.0","id":42,"method":"rgr/ping","params":{}}"#)
        else {
            panic!("should produce JSON-RPC response");
        };
        let parsed: serde_json::Value = serde_json::from_str(&reply).expect("valid json");
        assert_eq!(parsed["id"], 42);
        assert_eq!(parsed["result"]["ok"], true);

        assert_eq!(
            try_handle_ws_ping(r#"{"jsonrpc":"2.0","method":"rgr/ping"}"#),
            WsPingAction::Consumed
        );
        assert_eq!(
            try_handle_ws_ping(r#"{"jsonrpc":"2.0","id":1,"method":"rgr/status","params":{}}"#),
            WsPingAction::NotPing
        );
    }
}
