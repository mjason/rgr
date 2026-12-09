//! Mapping Rust / `wreq` errors to `http.rb` Ruby exception classes safely
//! across the mruby `longjmp` boundary.

use std::ffi::CStr;

use rgr_mruby::{Context, ModuleHandle};

#[derive(Debug, Clone, Copy)]
pub enum HttpErrorKind {
    Error,
    Request,
    Response,
    Connection,
    Timeout,
    ConnectTimeout,
    ReadTimeout,
    TooManyRedirects,
    State,
}

impl HttpErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Request => "request",
            Self::Response => "response",
            Self::Connection => "connection",
            Self::Timeout => "timeout",
            Self::ConnectTimeout => "connect_timeout",
            Self::ReadTimeout => "read_timeout",
            Self::TooManyRedirects => "too_many_redirects",
            Self::State => "state",
        }
    }

    pub fn from_wreq(err: &wreq::Error) -> Self {
        if err.is_redirect() {
            Self::TooManyRedirects
        } else if err.is_timeout() {
            if err.is_connect() {
                Self::ConnectTimeout
            } else if err.is_body() {
                Self::ReadTimeout
            } else {
                Self::Timeout
            }
        } else if err.is_connect() || err.is_dns() || err.is_tls() || err.is_connection_reset() {
            Self::Connection
        } else if err.is_builder() || err.is_request() {
            Self::Request
        } else if err.is_body() || err.is_decode() {
            Self::Response
        } else {
            Self::Error
        }
    }
}

fn resolve_error_class(ctx: Context, kind: HttpErrorKind) -> ModuleHandle {
    let http_mod = ctx.module_get(c"HTTP");
    match kind {
        HttpErrorKind::Error => http_mod.class_get(c"Error"),
        HttpErrorKind::Request => http_mod.class_get(c"RequestError"),
        HttpErrorKind::Response => http_mod.class_get(c"ResponseError"),
        HttpErrorKind::Connection => http_mod.class_get(c"ConnectionError"),
        HttpErrorKind::Timeout => http_mod.class_get(c"TimeoutError"),
        HttpErrorKind::ConnectTimeout => http_mod.class_get(c"ConnectTimeoutError"),
        HttpErrorKind::ReadTimeout => http_mod.class_get(c"ReadTimeoutError"),
        HttpErrorKind::TooManyRedirects => {
            let redirector = http_mod.class_get(c"Redirector");
            redirector.class_get(c"TooManyRedirectsError")
        }
        HttpErrorKind::State => http_mod.class_get(c"StateError"),
    }
}

/// Drop `msg` before invoking `mrb_raise` (`longjmp`), preventing Rust heap leaks.
pub fn raise_http_error(ctx: Context, kind: HttpErrorKind, msg: String) -> ! {
    let mut buf = [0u8; 2048];
    let bytes = msg.as_bytes();
    let mut n = 0;
    for &b in bytes.iter().take(buf.len() - 1) {
        buf[n] = if b == 0 { b' ' } else { b };
        n += 1;
    }
    buf[n] = 0;
    drop(msg);

    let cls = resolve_error_class(ctx, kind);
    let cstr = unsafe { CStr::from_bytes_with_nul_unchecked(&buf[..=n]) };
    ctx.raise(cls, cstr)
}
