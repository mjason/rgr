//! Native `reqwest::Client` wrapper supporting both synchronous streaming
//! requests and non-blocking `rgr-rt` event-loop requests.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, Proxy, RequestBuilder, Version, redirect};
use rgr_mruby::{Context, ModuleHandle, Value, args, drop_boxed_data, sys};
use rgr_rt::{HostEvent, shared_tokio};
use rgr_std::mrb_to_json;

use crate::error::{HttpErrorKind, format_reqwest_error, raise_http_error};
use crate::stream::{NativeStream, STREAM_DATA_TYPE};

static DEFAULT_CLIENT: OnceLock<Client> = OnceLock::new();

fn default_reqwest_client() -> Result<Client, (HttpErrorKind, String)> {
    if let Some(client) = DEFAULT_CLIENT.get() {
        return Ok(client.clone());
    }
    let _guard = shared_tokio().enter();
    let client = Client::builder()
        .redirect(redirect::Policy::none())
        .pool_idle_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(30))
        .http2_adaptive_window(true)
        .http2_keep_alive_interval(Duration::from_secs(20))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| (HttpErrorKind::from_reqwest(&e), format_reqwest_error(&e)))?;
    let _ = DEFAULT_CLIENT.set(client.clone());
    Ok(client)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedirectMode {
    None,
    Limited(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TlsVerification {
    Strict,
    Insecure,
}

#[derive(Debug, Default)]
struct ProxyConfig {
    url: String,
    user: Option<String>,
    pass: Option<String>,
}

#[derive(Debug)]
struct ClientConfig {
    connect_timeout: Option<Duration>,
    read_timeout: Option<Duration>,
    timeout: Option<Duration>,
    redirect: RedirectMode,
    proxy: Option<ProxyConfig>,
    tls: TlsVerification,
    auto_decompress: bool,
    cookie_store: bool,
    nodelay: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: None,
            read_timeout: None,
            timeout: None,
            redirect: RedirectMode::None,
            proxy: None,
            tls: TlsVerification::Strict,
            auto_decompress: true,
            cookie_store: false,
            nodelay: false,
        }
    }
}

impl ClientConfig {
    const fn is_default(&self) -> bool {
        self.connect_timeout.is_none()
            && self.read_timeout.is_none()
            && self.timeout.is_none()
            && matches!(self.redirect, RedirectMode::None)
            && self.proxy.is_none()
            && matches!(self.tls, TlsVerification::Strict)
            && self.auto_decompress
            && !self.cookie_store
            && !self.nodelay
    }

    fn build_client(&self) -> Result<Client, (HttpErrorKind, String)> {
        if self.is_default() {
            return default_reqwest_client();
        }

        let mut builder = Client::builder()
            .pool_idle_timeout(Duration::from_secs(30))
            .tcp_keepalive(Duration::from_secs(30))
            .http2_adaptive_window(true)
            .http2_keep_alive_interval(Duration::from_secs(20))
            .http2_keep_alive_timeout(Duration::from_secs(10));

        builder = match self.redirect {
            RedirectMode::Limited(max_hops) => {
                builder.redirect(redirect::Policy::limited(max_hops))
            }
            RedirectMode::None => builder.redirect(redirect::Policy::none()),
        };

        if let Some(d) = self.timeout {
            builder = builder.timeout(d);
        }
        if let Some(d) = self.connect_timeout {
            builder = builder.connect_timeout(d);
        }
        if let Some(d) = self.read_timeout {
            builder = builder.read_timeout(d);
        }
        if self.tls == TlsVerification::Insecure {
            builder = builder.danger_accept_invalid_certs(true);
        }
        if !self.auto_decompress {
            builder = builder.no_gzip().no_deflate().no_brotli().no_zstd();
        }
        if self.cookie_store {
            builder = builder.cookie_store(true);
        }
        if self.nodelay {
            builder = builder.tcp_nodelay(true);
        }

        if let Some(ref p) = self.proxy {
            let mut proxy = Proxy::all(&p.url).map_err(|e| {
                (
                    HttpErrorKind::Request,
                    format!("invalid proxy `{}`: {e}", p.url),
                )
            })?;
            if let (Some(user), Some(pass)) = (p.user.as_deref(), p.pass.as_deref()) {
                proxy = proxy.basic_auth(user, pass);
            }
            builder = builder.proxy(proxy);
        }

        let _guard = shared_tokio().enter();
        builder
            .build()
            .map_err(|e| (HttpErrorKind::from_reqwest(&e), format_reqwest_error(&e)))
    }
}

/// Persistent `reqwest::Client` handle exposed to Ruby (`Rgr::Http::Native::Client`).
pub(crate) struct NativeClient {
    client: Option<Client>,
}

pub(crate) static CLIENT_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrHttpNativeClient".as_ptr(),
    dfree: Some(drop_boxed_data::<NativeClient>),
};

pub(crate) fn define_client_class(native_mod: ModuleHandle) -> ModuleHandle {
    let cls = native_mod.define_data_class(c"Client", None);
    cls.define_class_method(c"open", client_open, args::opt(1));
    cls.define_method(c"request", client_request, args::req(1));
    cls.define_method(c"request_async", client_request_async, args::req(1));
    cls.define_method(c"close", client_close, args::none());
    cls.define_method(c"closed?", client_is_closed, args::none());
    cls
}

/* ---------- Spec hash extraction helpers ---------- */

fn hash_get_str(ctx: Context, hash: Value, key: &str) -> Option<Value> {
    let k = ctx.str(key);
    let v = ctx.hash_get(hash, k);
    if v.is_nil() { None } else { Some(v) }
}

fn value_as_f64(val: Value) -> Option<f64> {
    if let Some(f) = val.as_f64() {
        return Some(f);
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "Ruby timeout seconds represented as Integer convert to f64 seconds"
    )]
    val.as_i64().map(|i| i as f64)
}

fn parse_duration(val: Value, field: &str) -> Result<Duration, (HttpErrorKind, String)> {
    let secs = value_as_f64(val).ok_or_else(|| {
        (
            HttpErrorKind::Request,
            format!("{field} must be a numeric number of seconds"),
        )
    })?;
    if !secs.is_finite() || secs < 0.0 {
        return Err((
            HttpErrorKind::Request,
            format!("{field} must be a non-negative finite number"),
        ));
    }
    Ok(Duration::from_secs_f64(secs))
}

fn parse_client_config(ctx: Context, hash: Value) -> Result<ClientConfig, (HttpErrorKind, String)> {
    let mut cfg = ClientConfig::default();

    if hash.is_nil() || !hash.is_hash() {
        return Ok(cfg);
    }

    if let Some(v) = hash_get_str(ctx, hash, "timeout") {
        cfg.timeout = Some(parse_duration(v, "timeout")?);
    }
    if let Some(v) = hash_get_str(ctx, hash, "connect_timeout") {
        cfg.connect_timeout = Some(parse_duration(v, "connect_timeout")?);
    }
    if let Some(v) = hash_get_str(ctx, hash, "read_timeout") {
        cfg.read_timeout = Some(parse_duration(v, "read_timeout")?);
    }
    if hash_get_str(ctx, hash, "follow").is_some_and(Value::is_truthy) {
        let max_hops = hash_get_str(ctx, hash, "max_hops")
            .and_then(Value::as_i64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(5);
        cfg.redirect = RedirectMode::Limited(max_hops);
    }
    if let Some(v) = hash_get_str(ctx, hash, "verify_ssl") {
        cfg.tls = if v.is_truthy() {
            TlsVerification::Strict
        } else {
            TlsVerification::Insecure
        };
    }
    if let Some(v) = hash_get_str(ctx, hash, "auto_decompress") {
        cfg.auto_decompress = v.is_truthy();
    }
    if let Some(v) = hash_get_str(ctx, hash, "cookie_store") {
        cfg.cookie_store = v.is_truthy();
    }
    if let Some(v) = hash_get_str(ctx, hash, "nodelay") {
        cfg.nodelay = v.is_truthy();
    }
    if let Some(url) = hash_get_str(ctx, hash, "proxy_url").and_then(Value::to_string_lossy) {
        cfg.proxy = Some(ProxyConfig {
            url,
            user: hash_get_str(ctx, hash, "proxy_user").and_then(Value::to_string_lossy),
            pass: hash_get_str(ctx, hash, "proxy_pass").and_then(Value::to_string_lossy),
        });
    }

    Ok(cfg)
}

fn parse_pairs(ctx: Context, val: Value) -> Vec<(String, String)> {
    if !val.is_array() {
        return Vec::new();
    }
    let len = ctx.array_len(val);
    let mut pairs = Vec::with_capacity(len);
    for i in 0..len {
        let pair = ctx.array_get(val, i);
        if pair.is_array() && ctx.array_len(pair) >= 2 {
            let k = ctx.value_to_string(ctx.array_get(pair, 0));
            let v = ctx.value_to_string(ctx.array_get(pair, 1));
            pairs.push((k, v));
        }
    }
    pairs
}

const fn version_str(v: Version) -> &'static str {
    match v {
        Version::HTTP_09 => "0.9",
        Version::HTTP_10 => "1.0",
        Version::HTTP_2 => "2.0",
        Version::HTTP_3 => "3.0",
        _ => "1.1",
    }
}

fn apply_body(
    ctx: Context,
    mut req: RequestBuilder,
    spec: Value,
    header_map: &mut HeaderMap,
) -> Result<RequestBuilder, (HttpErrorKind, String)> {
    let body_kind = hash_get_str(ctx, spec, "body_kind")
        .and_then(Value::to_string_lossy)
        .unwrap_or_else(|| "none".to_owned());

    match body_kind.as_str() {
        "none" => {}
        "raw" => {
            if let Some(body_val) = hash_get_str(ctx, spec, "body") {
                let bytes = body_val
                    .as_bytes()
                    .unwrap_or_else(|| ctx.value_to_string(body_val).into_bytes());
                req = req.body(bytes);
            }
        }
        "form" => {
            if let Some(form_val) = hash_get_str(ctx, spec, "body") {
                let pairs = parse_pairs(ctx, form_val);
                req = req.form(&pairs);
            }
        }
        "json" => {
            if let Some(json_val) = hash_get_str(ctx, spec, "body") {
                let parsed = mrb_to_json(ctx, json_val)
                    .map_err(|e| (HttpErrorKind::Request, format!("JSON encode error: {e}")))?;
                req = req.json(&parsed);
            }
        }
        "multipart" => {
            if let Some(parts_val) = hash_get_str(ctx, spec, "body") {
                let (content_type, body_bytes) = build_multipart_body(ctx, parts_val)?;
                // Replace any caller-supplied Content-Type so we never emit duplicate headers.
                header_map.insert(CONTENT_TYPE, content_type);
                req = req.body(body_bytes);
            }
        }
        other => {
            return Err((
                HttpErrorKind::Request,
                format!("unsupported body_kind `{other}`"),
            ));
        }
    }

    Ok(req.headers(std::mem::take(header_map)))
}

static MULTIPART_SEQ: AtomicU64 = AtomicU64::new(1);

struct MultipartPart {
    name: String,
    filename: Option<String>,
    content_type: Option<HeaderValue>,
    data: Vec<u8>,
}

fn escape_multipart_param(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("%22"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            _ => out.push(ch),
        }
    }
    out
}

fn pick_non_colliding_boundary(parts: &[MultipartPart]) -> String {
    loop {
        let seq = MULTIPART_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let candidate = format!("----RgrFormBoundary{nanos:016x}{seq:04x}");
        let needle = candidate.as_bytes();
        let collides = parts
            .iter()
            .any(|p| p.data.windows(needle.len()).any(|w| w == needle));
        if !collides {
            return candidate;
        }
    }
}

fn serialize_multipart_parts(
    parts: &[MultipartPart],
) -> Result<(HeaderValue, Vec<u8>), (HttpErrorKind, String)> {
    let boundary = pick_non_colliding_boundary(parts);
    let ct_header = HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
        .map_err(|e| {
            (
                HttpErrorKind::Request,
                format!("invalid multipart boundary header: {e}"),
            )
        })?;

    let b_bytes = boundary.as_bytes();
    let total_len: usize = parts
        .iter()
        .map(|p| {
            let fname_len = p.filename.as_ref().map_or(0, |f| 13 + f.len());
            let ct_len = p
                .content_type
                .as_ref()
                .map_or(0, |ct| 16 + ct.as_bytes().len());
            2 + b_bytes.len() + 43 + p.name.len() + fname_len + ct_len + 4 + p.data.len() + 2
        })
        .sum::<usize>()
        + 2
        + b_bytes.len()
        + 4;

    let mut buf = Vec::with_capacity(total_len);
    for p in parts {
        buf.extend_from_slice(b"--");
        buf.extend_from_slice(b_bytes);
        buf.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        buf.extend_from_slice(p.name.as_bytes());
        buf.push(b'"');
        if let Some(ref fname) = p.filename {
            buf.extend_from_slice(b"; filename=\"");
            buf.extend_from_slice(fname.as_bytes());
            buf.push(b'"');
        }
        buf.extend_from_slice(b"\r\n");
        if let Some(ref valid_ct) = p.content_type {
            buf.extend_from_slice(b"Content-Type: ");
            buf.extend_from_slice(valid_ct.as_bytes());
            buf.extend_from_slice(b"\r\n");
        }
        buf.extend_from_slice(b"\r\n");
        buf.extend_from_slice(&p.data);
        buf.extend_from_slice(b"\r\n");
    }
    buf.extend_from_slice(b"--");
    buf.extend_from_slice(b_bytes);
    buf.extend_from_slice(b"--\r\n");

    Ok((ct_header, buf))
}

/// Serialize multipart/form-data into a single replayable byte buffer with an exact
/// `Content-Length`. A buffered body allows Hyper's connection pool to cleanly retry
/// on stale idle sockets and avoids streaming-body `SendRequest` failures.
fn build_multipart_body(
    ctx: Context,
    parts_val: Value,
) -> Result<(HeaderValue, Vec<u8>), (HttpErrorKind, String)> {
    if !parts_val.is_array() {
        return Err((
            HttpErrorKind::Request,
            "multipart body must be an Array of parts".to_owned(),
        ));
    }

    let len = ctx.array_len(parts_val);
    let mut parts = Vec::with_capacity(len);
    for i in 0..len {
        let part_hash = ctx.array_get(parts_val, i);
        let name = escape_multipart_param(
            &hash_get_str(ctx, part_hash, "name")
                .and_then(Value::to_string_lossy)
                .unwrap_or_default(),
        );
        let filename = hash_get_str(ctx, part_hash, "filename")
            .and_then(Value::to_string_lossy)
            .map(|f| escape_multipart_param(&f));
        let content_type =
            match hash_get_str(ctx, part_hash, "content_type").and_then(Value::to_string_lossy) {
                Some(ct) => Some(HeaderValue::from_str(&ct).map_err(|e| {
                    (
                        HttpErrorKind::Request,
                        format!("invalid multipart content_type `{ct}`: {e}"),
                    )
                })?),
                None => None,
            };
        let data = hash_get_str(ctx, part_hash, "data").map_or_default(|v| {
            v.as_bytes()
                .unwrap_or_else(|| ctx.value_to_string(v).into_bytes())
        });
        parts.push(MultipartPart {
            name,
            filename,
            content_type,
            data,
        });
    }

    serialize_multipart_parts(&parts)
}

fn build_request(
    ctx: Context,
    client: &Client,
    spec: Value,
) -> Result<RequestBuilder, (HttpErrorKind, String)> {
    if !spec.is_hash() {
        return Err((
            HttpErrorKind::Request,
            "request spec must be a Hash".to_owned(),
        ));
    }

    let method_str = hash_get_str(ctx, spec, "method")
        .and_then(Value::to_string_lossy)
        .unwrap_or_else(|| "GET".to_owned());
    let method = Method::from_bytes(method_str.to_ascii_uppercase().as_bytes()).map_err(|e| {
        (
            HttpErrorKind::Request,
            format!("invalid HTTP method `{method_str}`: {e}"),
        )
    })?;

    let uri = hash_get_str(ctx, spec, "uri")
        .and_then(Value::to_string_lossy)
        .ok_or_else(|| (HttpErrorKind::Request, "missing request `uri`".to_owned()))?;

    let mut req = client.request(method, &uri);

    let mut header_map = HeaderMap::new();
    if let Some(headers_val) = hash_get_str(ctx, spec, "headers") {
        let pairs = parse_pairs(ctx, headers_val);
        for (k, v) in pairs {
            let name = HeaderName::from_bytes(k.as_bytes()).map_err(|e| {
                (
                    HttpErrorKind::Request,
                    format!("invalid header name `{k}`: {e}"),
                )
            })?;
            let value = HeaderValue::from_str(&v).map_err(|e| {
                (
                    HttpErrorKind::Request,
                    format!("invalid header value for `{k}`: {e}"),
                )
            })?;
            header_map.append(name, value);
        }
    }

    if let Some(query_val) = hash_get_str(ctx, spec, "query") {
        let pairs = parse_pairs(ctx, query_val);
        if !pairs.is_empty() {
            req = req.query(&pairs);
        }
    }

    if let Some(v) = hash_get_str(ctx, spec, "timeout") {
        req = req.timeout(parse_duration(v, "timeout")?);
    }

    apply_body(ctx, req, spec, &mut header_map)
}

pub(crate) fn execute_request_with_client(
    ctx: Context,
    client: &Client,
    spec: Value,
) -> Result<Value, (HttpErrorKind, String)> {
    let req = build_request(ctx, client, spec)?;

    let response = shared_tokio()
        .block_on(async move { req.send().await })
        .map_err(|e| (HttpErrorKind::from_reqwest(&e), format_reqwest_error(&e)))?;

    let status = response.status();
    let status_code = i64::from(status.as_u16());
    let reason = status.canonical_reason().unwrap_or("");
    let version = version_str(response.version());
    let final_uri = response.url().as_str().to_owned();

    let headers_ary = ctx.new_array(response.headers().len());
    for (k, v) in response.headers() {
        let _arena = ctx.arena_guard();
        let pair = ctx.new_array(2);
        ctx.array_push(pair, ctx.str(k.as_str()));
        ctx.array_push(pair, ctx.bytes(v.as_bytes()));
        ctx.array_push(headers_ary, pair);
    }

    let stream = NativeStream::new(Box::pin(response.bytes_stream()));
    let stream_cls = ctx
        .module_get(c"Rgr")
        .and_then(|rgr| rgr.module_get(c"Http"))
        .and_then(|http| http.module_get(c"Native"))
        .and_then(|native| native.class_get(c"Stream"))
        .ok_or_else(|| {
            (
                HttpErrorKind::State,
                "Rgr::Http::Native::Stream class is not defined".to_owned(),
            )
        })?;
    let stream_obj = ctx.wrap_data(stream_cls, stream, &STREAM_DATA_TYPE);

    let out = ctx.new_array(6);
    ctx.array_push(out, ctx.int(status_code));
    ctx.array_push(out, ctx.str(reason));
    ctx.array_push(out, ctx.str(version));
    ctx.array_push(out, ctx.str(&final_uri));
    ctx.array_push(out, headers_ary);
    ctx.array_push(out, stream_obj);
    Ok(out)
}

pub(crate) fn spawn_request_with_client(
    ctx: Context,
    client: &Client,
    spec: Value,
) -> Result<Value, (HttpErrorKind, String)> {
    let event_loop = rgr_rt::event_loop(ctx).ok_or_else(|| {
        (
            HttpErrorKind::State,
            "RtModule is not mounted; mount rgr_rt::RtModule before using async HTTP".to_owned(),
        )
    })?;

    let req = build_request(ctx, client, spec)?;

    let task_id = event_loop.spawn_cancellable(move |handle, mut cancel| async move {
        let tid = handle.task_id();
        let send_res = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            res = req.send() => res,
        };

        let response = match send_res {
            Ok(resp) => resp,
            Err(err) => {
                handle.finish_with(HostEvent::HttpError {
                    task_id: tid,
                    error_kind: HttpErrorKind::from_reqwest(&err).as_str(),
                    message: format_reqwest_error(&err),
                });
                return;
            }
        };

        let status = response.status();
        let headers: Vec<(String, Vec<u8>)> = response
            .headers()
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.as_bytes().to_vec()))
            .collect();

        if !handle.emit(HostEvent::HttpHeaders {
            task_id: tid,
            status: i64::from(status.as_u16()),
            reason: status.canonical_reason().unwrap_or("").to_owned(),
            version: version_str(response.version()).to_owned(),
            uri: response.url().as_str().to_owned(),
            headers,
        }) {
            return;
        }

        let mut stream = response.bytes_stream();
        loop {
            let next_item = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                item = stream.next() => item,
            };

            match next_item {
                Some(Ok(chunk)) => {
                    if !chunk.is_empty()
                        && !handle.emit(HostEvent::HttpChunk {
                            task_id: tid,
                            data: chunk.to_vec(),
                        })
                    {
                        return;
                    }
                }
                Some(Err(err)) => {
                    handle.finish_with(HostEvent::HttpError {
                        task_id: tid,
                        error_kind: HttpErrorKind::from_reqwest(&err).as_str(),
                        message: format_reqwest_error(&err),
                    });
                    return;
                }
                None => {
                    handle.finish_with(HostEvent::HttpEnd { task_id: tid });
                    return;
                }
            }
        }
    });

    Ok(ctx.int(i64::try_from(task_id).unwrap_or(i64::MAX)))
}

/* ---------- Native callbacks ---------- */

fn one_shot_request_impl(ctx: Context) -> Result<Value, (HttpErrorKind, String)> {
    let call_args = ctx.args();
    let spec = *call_args.first().ok_or_else(|| {
        (
            HttpErrorKind::Request,
            "Native.request expects a spec Hash".to_owned(),
        )
    })?;
    let mut cfg = parse_client_config(ctx, spec)?;
    // Global per-request `timeout` is applied directly on `RequestBuilder` in `build_request`,
    // so one-shot calls with only a global timeout can reuse `DEFAULT_CLIENT` and its pool.
    cfg.timeout = None;
    let client = cfg.build_client()?;
    execute_request_with_client(ctx, &client, spec)
}

pub(crate) unsafe extern "C" fn native_request(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match one_shot_request_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err((kind, msg)) => raise_http_error(ctx, kind, msg),
    }
}

fn one_shot_request_async_impl(ctx: Context) -> Result<Value, (HttpErrorKind, String)> {
    let call_args = ctx.args();
    let spec = *call_args.first().ok_or_else(|| {
        (
            HttpErrorKind::Request,
            "Native.request_async expects a spec Hash".to_owned(),
        )
    })?;
    let mut cfg = parse_client_config(ctx, spec)?;
    cfg.timeout = None;
    let client = cfg.build_client()?;
    spawn_request_with_client(ctx, &client, spec)
}

pub(crate) unsafe extern "C" fn native_request_async(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match one_shot_request_async_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err((kind, msg)) => raise_http_error(ctx, kind, msg),
    }
}

fn client_open_impl(ctx: Context) -> Result<Value, (HttpErrorKind, String)> {
    let call_args = ctx.args();
    let cfg_hash = call_args.first().copied().unwrap_or_else(Value::nil);
    let cfg = parse_client_config(ctx, cfg_hash)?;
    let client = cfg.build_client()?;

    let client_cls = ctx
        .module_get(c"Rgr")
        .and_then(|rgr| rgr.module_get(c"Http"))
        .and_then(|http| http.module_get(c"Native"))
        .and_then(|native| native.class_get(c"Client"))
        .ok_or_else(|| {
            (
                HttpErrorKind::State,
                "Rgr::Http::Native::Client class is not defined".to_owned(),
            )
        })?;

    Ok(ctx.wrap_data(
        client_cls,
        NativeClient {
            client: Some(client),
        },
        &CLIENT_DATA_TYPE,
    ))
}

unsafe extern "C" fn client_open(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match client_open_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err((kind, msg)) => raise_http_error(ctx, kind, msg),
    }
}

fn client_request_impl(ctx: Context, self_val: Value) -> Result<Value, (HttpErrorKind, String)> {
    let call_args = ctx.args();
    let spec = *call_args.first().ok_or_else(|| {
        (
            HttpErrorKind::Request,
            "Client#request expects a spec Hash".to_owned(),
        )
    })?;
    // SAFETY: `self_val` is an instance of `Client` wrapped with `CLIENT_DATA_TYPE`.
    let client = unsafe {
        ctx.data_mut::<NativeClient>(self_val, &CLIENT_DATA_TYPE)
            .and_then(|c| c.client.clone())
    }
    .ok_or_else(|| {
        (
            HttpErrorKind::State,
            "HTTP persistent client is closed".to_owned(),
        )
    })?;
    execute_request_with_client(ctx, &client, spec)
}

unsafe extern "C" fn client_request(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match client_request_impl(ctx, Value::from_raw(self_val)) {
        Ok(val) => val.into_raw(),
        Err((kind, msg)) => raise_http_error(ctx, kind, msg),
    }
}

fn client_request_async_impl(
    ctx: Context,
    self_val: Value,
) -> Result<Value, (HttpErrorKind, String)> {
    let call_args = ctx.args();
    let spec = *call_args.first().ok_or_else(|| {
        (
            HttpErrorKind::Request,
            "Client#request_async expects a spec Hash".to_owned(),
        )
    })?;
    // SAFETY: `self_val` is an instance of `Client` wrapped with `CLIENT_DATA_TYPE`.
    let client = unsafe {
        ctx.data_mut::<NativeClient>(self_val, &CLIENT_DATA_TYPE)
            .and_then(|c| c.client.clone())
    }
    .ok_or_else(|| {
        (
            HttpErrorKind::State,
            "HTTP persistent client is closed".to_owned(),
        )
    })?;
    spawn_request_with_client(ctx, &client, spec)
}

unsafe extern "C" fn client_request_async(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match client_request_async_impl(ctx, Value::from_raw(self_val)) {
        Ok(val) => val.into_raw(),
        Err((kind, msg)) => raise_http_error(ctx, kind, msg),
    }
}

unsafe extern "C" fn client_close(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    // SAFETY: `self_val` is an instance of `Client` wrapped with `CLIENT_DATA_TYPE`.
    if let Some(c) =
        unsafe { ctx.data_mut::<NativeClient>(Value::from_raw(self_val), &CLIENT_DATA_TYPE) }
    {
        c.client = None;
    }
    Value::nil().into_raw()
}

unsafe extern "C" fn client_is_closed(
    mrb: *mut sys::mrb_state,
    self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    // SAFETY: `self_val` is an instance of `Client` wrapped with `CLIENT_DATA_TYPE`.
    let closed = unsafe {
        ctx.data_mut::<NativeClient>(Value::from_raw(self_val), &CLIENT_DATA_TYPE)
            .is_none_or(|c| c.client.is_none())
    };
    Value::bool(closed).into_raw()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_serialization_escapes_params_and_preserves_binary_bytes() {
        assert_eq!(escape_multipart_param("a\"b\r\nc"), "a%22b%0D%0Ac");

        let parts = vec![
            MultipartPart {
                name: escape_multipart_param("purpose"),
                filename: None,
                content_type: None,
                data: b"user_data".to_vec(),
            },
            MultipartPart {
                name: escape_multipart_param("file"),
                filename: Some(escape_multipart_param("a\"b.png")),
                content_type: Some(HeaderValue::from_static("image/png")),
                data: vec![0x89, b'P', b'N', b'G', 0x00, 0xFF],
            },
        ];

        let (ct, body) = serialize_multipart_parts(&parts).expect("serialize multipart");
        let ct_str = ct.to_str().expect("ct utf-8");
        let boundary = ct_str
            .strip_prefix("multipart/form-data; boundary=")
            .expect("multipart boundary prefix");
        let body_str = String::from_utf8_lossy(&body);
        assert!(body_str.starts_with(&format!("--{boundary}\r\n")));
        assert!(body_str.ends_with(&format!("--{boundary}--\r\n")));
        assert!(body_str.contains("name=\"purpose\"\r\n\r\nuser_data\r\n"));
        assert!(
            body_str.contains(
                "name=\"file\"; filename=\"a%22b.png\"\r\nContent-Type: image/png\r\n\r\n"
            )
        );
        assert!(
            body.windows(6)
                .any(|w| w == [0x89, b'P', b'N', b'G', 0x00, 0xFF])
        );
    }
}
