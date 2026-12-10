//! Native `wreq::Client` wrapper supporting both synchronous streaming
//! requests and non-blocking `rgr-rt` event-loop requests.

use std::sync::OnceLock;
use std::time::Duration;

use futures_util::StreamExt;
use rgr_mruby::{Context, ModuleHandle, Value, args, drop_boxed_data, sys};
use rgr_rt::{HostEvent, shared_tokio};
use rgr_std::mrb_to_json;
use wreq::header::{HeaderMap, HeaderName, HeaderValue};
use wreq::{Client, Method, Proxy, RequestBuilder, Version, multipart, redirect};

use crate::error::{HttpErrorKind, raise_http_error};
use crate::stream::{NativeStream, STREAM_DATA_TYPE};

static DEFAULT_CLIENT: OnceLock<Client> = OnceLock::new();

fn default_wreq_client() -> Result<Client, (HttpErrorKind, String)> {
    if let Some(client) = DEFAULT_CLIENT.get() {
        return Ok(client.clone());
    }
    let client = Client::builder()
        .redirect(redirect::Policy::none())
        .build()
        .map_err(|e| (HttpErrorKind::from_wreq(&e), e.to_string()))?;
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
            return default_wreq_client();
        }

        let mut builder = Client::builder();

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
            builder = builder.tls_cert_verification(false);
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

        builder
            .build()
            .map_err(|e| (HttpErrorKind::from_wreq(&e), e.to_string()))
    }
}

/// Persistent `wreq::Client` handle exposed to Ruby (`Rgr::Http::Native::Client`).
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
                req = req.multipart(build_multipart_form(ctx, parts_val)?);
            }
        }
        other => {
            return Err((
                HttpErrorKind::Request,
                format!("unsupported body_kind `{other}`"),
            ));
        }
    }

    Ok(req)
}

fn build_multipart_form(
    ctx: Context,
    parts_val: Value,
) -> Result<multipart::Form, (HttpErrorKind, String)> {
    if !parts_val.is_array() {
        return Err((
            HttpErrorKind::Request,
            "multipart body must be an Array of parts".to_owned(),
        ));
    }
    let mut form = multipart::Form::new();
    let len = ctx.array_len(parts_val);
    for i in 0..len {
        let part_hash = ctx.array_get(parts_val, i);
        let name = hash_get_str(ctx, part_hash, "name")
            .and_then(Value::to_string_lossy)
            .unwrap_or_default();
        let filename = hash_get_str(ctx, part_hash, "filename").and_then(Value::to_string_lossy);
        let content_type =
            hash_get_str(ctx, part_hash, "content_type").and_then(Value::to_string_lossy);
        let data = hash_get_str(ctx, part_hash, "data")
            .map(|v| {
                v.as_bytes()
                    .unwrap_or_else(|| ctx.value_to_string(v).into_bytes())
            })
            .unwrap_or_default();

        let mut part = multipart::Part::bytes(data);
        if let Some(fname) = filename {
            part = part.file_name(fname);
        }
        if let Some(ct) = content_type {
            part = part.mime_str(&ct).map_err(|e| {
                (
                    HttpErrorKind::Request,
                    format!("invalid multipart content_type `{ct}`: {e}"),
                )
            })?;
        }
        form = form.part(name, part);
    }
    Ok(form)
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

    if let Some(headers_val) = hash_get_str(ctx, spec, "headers") {
        let pairs = parse_pairs(ctx, headers_val);
        let mut header_map = HeaderMap::new();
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
        req = req.headers(header_map);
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
    if let Some(v) = hash_get_str(ctx, spec, "read_timeout") {
        req = req.read_timeout(parse_duration(v, "read_timeout")?);
    }

    apply_body(ctx, req, spec)
}

pub(crate) fn execute_request_with_client(
    ctx: Context,
    client: &Client,
    spec: Value,
) -> Result<Value, (HttpErrorKind, String)> {
    let req = build_request(ctx, client, spec)?;

    let response = shared_tokio()
        .block_on(req.send())
        .map_err(|e| (HttpErrorKind::from_wreq(&e), e.to_string()))?;

    let status = response.status();
    let status_code = i64::from(status.as_u16());
    let reason = status.canonical_reason().unwrap_or("");
    let version = version_str(response.version());
    let final_uri = response.uri().to_string();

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
                    error_kind: HttpErrorKind::from_wreq(&err).as_str(),
                    message: err.to_string(),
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
            uri: response.uri().to_string(),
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
                        error_kind: HttpErrorKind::from_wreq(&err).as_str(),
                        message: err.to_string(),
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
    let cfg = parse_client_config(ctx, spec)?;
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
    let cfg = parse_client_config(ctx, spec)?;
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
