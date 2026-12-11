//! Host supervisor bridge enabling context-preserving VM hot-reboots.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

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
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, BridgeInner> {
        self.inner.lock().expect("host bridge lock poisoned")
    }

    /// Increment boot counter before starting a new VM generation.
    ///
    /// # Panics
    /// Panics if the internal mutex is poisoned.
    pub fn begin_boot(&self) {
        let mut inner = self.lock();
        inner.boot_count += 1;
        inner.pending_reboot = None;
    }

    /// Current boot generation counter (starts at 1 after the first `begin_boot`).
    ///
    /// # Panics
    /// Panics if the internal mutex is poisoned.
    #[must_use]
    pub fn boot_count(&self) -> u64 {
        self.lock().boot_count
    }

    /// Store a state snapshot to expose as `Rgr::Host.restored_state` on the next boot.
    ///
    /// # Panics
    /// Panics if the internal mutex is poisoned.
    pub fn set_restored_state(&self, state: Option<JsonValue>) {
        self.lock().restored_state = state;
    }

    /// Clone the currently restored state snapshot, if any.
    ///
    /// # Panics
    /// Panics if the internal mutex is poisoned.
    #[must_use]
    pub fn restored_state(&self) -> Option<JsonValue> {
        self.lock().restored_state.clone()
    }

    /// Record a pending hot-reboot request issued from mruby.
    ///
    /// # Panics
    /// Panics if the internal mutex is poisoned.
    pub fn request_reboot(&self, req: RebootRequest) {
        self.lock().pending_reboot = Some(req);
    }

    /// Consume any pending hot-reboot request recorded during the last VM run.
    ///
    /// # Panics
    /// Panics if the internal mutex is poisoned.
    #[must_use]
    pub fn take_reboot_request(&self) -> Option<RebootRequest> {
        self.lock().pending_reboot.take()
    }

    /// Record or clear a startup failure from a rolled-back reboot attempt.
    ///
    /// # Panics
    /// Panics if the internal mutex is poisoned.
    pub fn set_last_boot_error(&self, failure: Option<BootFailure>) {
        self.lock().last_boot_error = failure;
    }

    /// Return details of the previous crashed reboot attempt, if any.
    ///
    /// # Panics
    /// Panics if the internal mutex is poisoned.
    #[must_use]
    pub fn last_boot_error(&self) -> Option<BootFailure> {
        self.lock().last_boot_error.clone()
    }

    /// Create a detached snapshot of `boot_count` and `last_boot_error` for an
    /// isolated child VM (such as a `code_eval` sandbox), so read-only queries
    /// like `Rgr::Host.boot_count` match the main host without sharing mutable
    /// reboot state.
    ///
    /// # Panics
    /// Panics if the internal mutex is poisoned.
    #[must_use]
    pub fn snapshot_for_sandbox(&self) -> Self {
        let inner = self.lock();
        Self {
            inner: Arc::new(Mutex::new(BridgeInner {
                boot_count: inner.boot_count,
                restored_state: None,
                pending_reboot: None,
                last_boot_error: inner.last_boot_error.clone(),
            })),
        }
    }
}
