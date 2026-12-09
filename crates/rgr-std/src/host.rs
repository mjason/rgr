//! Host supervisor bridge enabling context-preserving VM hot-reboots.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::Value as JsonValue;

/// Request issued from mruby (`Rgr::Host.reboot!`) asking the outer Rust
/// supervisor to tear down the current `mrb_state` and boot a fresh VM with
/// preserved state.
#[derive(Debug, Clone)]
pub struct RebootRequest {
    /// Optional new entry script path; keeps current entry script if `None`.
    pub entry: Option<PathBuf>,
    /// Arbitrary JSON-serializable context snapshot preserved across reboot.
    pub state: JsonValue,
}

/// Information recorded when a rebooted script crashes on startup so the
/// fallback/rollback boot can surface the failure back to the Agent.
#[derive(Debug, Clone)]
pub struct BootFailure {
    pub entry: String,
    pub error: String,
    pub backtrace: Vec<String>,
}

#[derive(Debug, Default)]
struct BridgeInner {
    boot_count: u64,
    restored_state: Option<JsonValue>,
    pending_reboot: Option<RebootRequest>,
    last_boot_error: Option<BootFailure>,
}

/// Shared host bridge owned by the outer Rust supervisor and mounted into each
/// `Vm` via [`crate::StdModule`].
#[derive(Debug, Clone, Default)]
pub struct HostBridge {
    inner: Arc<Mutex<BridgeInner>>,
}

impl HostBridge {
    pub fn new() -> Self {
        Self::default()
    }

    /// Increment boot counter before starting a new VM generation.
    pub fn begin_boot(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap();
        inner.boot_count += 1;
        inner.pending_reboot = None;
        inner.boot_count
    }

    pub fn boot_count(&self) -> u64 {
        self.inner.lock().unwrap().boot_count
    }

    pub fn set_restored_state(&self, state: Option<JsonValue>) {
        self.inner.lock().unwrap().restored_state = state;
    }

    pub fn restored_state(&self) -> Option<JsonValue> {
        self.inner.lock().unwrap().restored_state.clone()
    }

    pub fn request_reboot(&self, req: RebootRequest) {
        self.inner.lock().unwrap().pending_reboot = Some(req);
    }

    pub fn take_reboot_request(&self) -> Option<RebootRequest> {
        self.inner.lock().unwrap().pending_reboot.take()
    }

    pub fn set_last_boot_error(&self, failure: Option<BootFailure>) {
        self.inner.lock().unwrap().last_boot_error = failure;
    }

    pub fn last_boot_error(&self) -> Option<BootFailure> {
        self.inner.lock().unwrap().last_boot_error.clone()
    }
}
