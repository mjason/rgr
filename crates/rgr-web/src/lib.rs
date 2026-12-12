//! Zero-build embedded Web UI host (`rgr web`) and Rails-style Ruby UI DSL
//! (`Rgr::UI` / `Rgr::UI::Helper`) for `rgr`.
//!
//! `rgr-web` serves a built-in native JS + Web Components interface over local
//! HTTP/WebSocket, multiplexes browser tabs onto a single persistent
//! [`rgr_acp::AcpEndpoint`], and mounts [`WebModule`] onto the Agent mruby VM so
//! Ruby scripts can declaratively build and update UI slots, drawers, rich cards,
//! and interactive actions without writing JavaScript.

mod assets;
mod auth;
mod hub;
mod oauth;
mod server;
mod uploads;

use std::net::SocketAddr;

use rgr_mruby::{Context, HostModule, RuntimeError};
use thiserror::Error;

pub use crate::auth::{AuthToken, SESSION_COOKIE_NAME};
pub use crate::hub::{AcpHub, HubClient, HubError};
pub use crate::oauth::{OAuthCallbackBroker, OAuthCallbackPayload};
pub use crate::server::{
    BrowserOpen, RunningWebServer, WebServerConfig, detect_lan_ipv4, is_ssh_session,
    maybe_open_browser, start_oauth_loopback_broker, start_web_server,
};

/// Embedded Ruby source for `Rgr::UI` and `Rgr::UI::Helper`.
pub const UI_HELPER_RB_SOURCE: &str = include_str!("../mrblib/ui_helper.rb");

/// RBS signature documentation for `Rgr::UI` and `Rgr::UI::Helper`.
pub const WEB_RBS: &str = include_str!("../sig/ui.rbs");

/// Errors produced while starting or running the embedded `rgr-web` server.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WebError {
    /// Generating the cryptographically random session token failed.
    #[error("failed to generate web auth token: {0}")]
    Token(#[source] getrandom::Error),
    /// Binding the TCP listener failed.
    #[error("failed to bind web server on {addr}: {source}")]
    Bind {
        /// Address that could not be bound.
        addr: SocketAddr,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The HTTP/WebSocket server exited with an I/O error.
    #[error("web server I/O error: {0}")]
    Io(#[source] std::io::Error),
    /// The background HTTP server task panicked or was cancelled.
    #[error("web server task error: {0}")]
    TaskJoin(#[source] tokio::task::JoinError),
}

/// Rust host module mounting `Rgr::UI` and `Rgr::UI::Helper` onto an mruby VM.
#[derive(Debug, Default, Clone, Copy)]
pub struct WebModule;

impl HostModule for WebModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        ctx.eval_named(UI_HELPER_RB_SOURCE.as_bytes(), c"<rgr-web>/ui_helper.rb")?;
        Ok(())
    }
}
