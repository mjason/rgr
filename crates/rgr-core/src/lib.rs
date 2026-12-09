//! Core kernel types and shared contracts for `rgr`.
//!
//! Keep this crate free of mruby FFI bindings so pure-Rust host capabilities
//! and domain logic stay decoupled from the scripting runtime.

use std::fmt;
use std::path::PathBuf;

/// Workspace kernel version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Runtime configuration passed from the CLI / embedder into the host kernel.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Default script entry path when no file or inline code is passed.
    pub entry_script: PathBuf,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            entry_script: PathBuf::from("scripts/main.rb"),
        }
    }
}

/// Top-level kernel error type.
#[derive(Debug)]
#[non_exhaustive]
pub enum CoreError {
    Io(std::io::Error),
    Runtime(String),
}

impl From<std::io::Error> for CoreError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Runtime(msg) => write!(f, "runtime error: {msg}"),
        }
    }
}

impl std::error::Error for CoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Runtime(_) => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, CoreError>;
