//! Mapping Rust / `wreq` errors to `http.rb` Ruby exception classes safely
//! across the mruby `longjmp` boundary.

use rgr_mruby::{Context, ModuleHandle};

#[derive(Debug, Clone, Copy)]
pub(crate) enum HttpErrorKind {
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
    pub(crate) const fn as_str(self) -> &'static str {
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

    pub(crate) fn from_wreq(err: &wreq::Error) -> Self {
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
    let resolved = ctx.module_get(c"HTTP").and_then(|http_mod| match kind {
        HttpErrorKind::Error => http_mod.class_get(c"Error"),
        HttpErrorKind::Request => http_mod.class_get(c"RequestError"),
        HttpErrorKind::Response => http_mod.class_get(c"ResponseError"),
        HttpErrorKind::Connection => http_mod.class_get(c"ConnectionError"),
        HttpErrorKind::Timeout => http_mod.class_get(c"TimeoutError"),
        HttpErrorKind::ConnectTimeout => http_mod.class_get(c"ConnectTimeoutError"),
        HttpErrorKind::ReadTimeout => http_mod.class_get(c"ReadTimeoutError"),
        HttpErrorKind::TooManyRedirects => http_mod
            .class_get(c"Redirector")
            .and_then(|redirector| redirector.class_get(c"TooManyRedirectsError")),
        HttpErrorKind::State => http_mod.class_get(c"StateError"),
    });
    resolved.unwrap_or_else(|| ctx.standard_error_class())
}

/// Drop `msg` before invoking `mrb_raise` (`longjmp`), preventing Rust heap leaks.
pub(crate) fn raise_http_error(ctx: Context, kind: HttpErrorKind, msg: String) -> ! {
    let cls = resolve_error_class(ctx, kind);
    ctx.raise_owned(cls, msg)
}
