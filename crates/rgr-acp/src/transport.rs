//! Symmetric NDJSON transport for Agent Client Protocol (ACP, JSON-RPC 2.0).
//!
//! Supports both:
//! - **In-process duplex channels** (`AcpEndpoint::in_process_pair`) for the
//!   embedded Web server (`rgr web` Axum Hub <-> Agent VM) and tests
//! - **Stdio NDJSON** (`AcpEndpoint::stdio`) for headless `rgr --acp` servers
//!   consumed by external editors (Zed, Neovim, `JetBrains`, etc.)
//!
//! Holding `rx` behind a `tokio::sync::Mutex` ensures that when an mruby VM
//! hot-reboots (`Rgr::Host.reboot!`), the old VM's reader task cleanly releases
//! `rx` and the freshly booted VM resumes reading without dropping messages.

use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use rgr_rt::{EventLoop, HostEvent, TaskId, shared_tokio};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

enum OutgoingSink {
    Channel(mpsc::UnboundedSender<String>),
    Stdout,
}

struct EndpointInner {
    tx: StdMutex<Option<OutgoingSink>>,
    rx: Arc<AsyncMutex<mpsc::UnboundedReceiver<String>>>,
    cancel_flag: Arc<AtomicBool>,
}

/// Cloneable handle to one side of an ACP JSON-RPC 2.0 connection.
#[derive(Clone)]
pub struct AcpEndpoint {
    inner: Arc<EndpointInner>,
}

impl fmt::Debug for AcpEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcpEndpoint")
            .field("cancel_requested", &self.is_cancel_requested())
            .finish_non_exhaustive()
    }
}

impl AcpEndpoint {
    /// Create a pair of connected in-process ACP endpoints: `(client, agent)`.
    #[must_use]
    pub fn in_process_pair() -> (Self, Self) {
        let (c2a_tx, c2a_rx) = mpsc::unbounded_channel();
        let (a2c_tx, a2c_rx) = mpsc::unbounded_channel();

        let client = Self {
            inner: Arc::new(EndpointInner {
                tx: StdMutex::new(Some(OutgoingSink::Channel(c2a_tx))),
                rx: Arc::new(AsyncMutex::new(a2c_rx)),
                cancel_flag: Arc::new(AtomicBool::new(false)),
            }),
        };

        let agent = Self {
            inner: Arc::new(EndpointInner {
                tx: StdMutex::new(Some(OutgoingSink::Channel(a2c_tx))),
                rx: Arc::new(AsyncMutex::new(c2a_rx)),
                cancel_flag: Arc::new(AtomicBool::new(false)),
            }),
        };

        (client, agent)
    }

    /// Create an ACP endpoint wired to OS `stdin` / `stdout` (NDJSON lines).
    #[must_use]
    pub fn stdio() -> Self {
        let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();
        let rt = shared_tokio();

        // Dedicated reader task for stdin NDJSON lines.
        rt.spawn(async move {
            let stdin = tokio::io::stdin();
            let mut lines = BufReader::new(stdin).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if in_tx.send(trimmed.to_owned()).is_err() {
                    break;
                }
            }
        });

        Self {
            inner: Arc::new(EndpointInner {
                tx: StdMutex::new(Some(OutgoingSink::Stdout)),
                rx: Arc::new(AsyncMutex::new(in_rx)),
                cancel_flag: Arc::new(AtomicBool::new(false)),
            }),
        }
    }

    /// Send one compact JSON-RPC line to the peer.
    #[must_use]
    pub fn send_line(&self, line: &str) -> bool {
        let clean = if line.contains('\n') || line.contains('\r') {
            line.replace(['\r', '\n'], " ")
        } else {
            line.to_owned()
        };
        let Ok(guard) = self.inner.tx.lock() else {
            return false;
        };
        match guard.as_ref() {
            Some(OutgoingSink::Channel(tx)) => tx.send(clean).is_ok(),
            Some(OutgoingSink::Stdout) => {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(clean.as_bytes()).is_ok()
                    && stdout.write_all(b"\n").is_ok()
                    && stdout.flush().is_ok()
            }
            None => false,
        }
    }

    /// Receive the next raw JSON-RPC line asynchronously from the peer.
    ///
    /// Returns `None` once the peer closes its outgoing channel.
    pub async fn recv_line(&self) -> Option<String> {
        let mut rx = self.inner.rx.lock().await;
        rx.recv().await
    }

    /// Close the outgoing side of this endpoint (signals EOF to the peer).
    pub fn close(&self) {
        if let Ok(mut guard) = self.inner.tx.lock() {
            *guard = None;
        }
    }

    /// Shared atomic flag tripped immediately on the Tokio IO thread when a
    /// `session/cancel` notification arrives from the peer.
    #[must_use]
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.inner.cancel_flag)
    }

    #[must_use]
    pub fn is_cancel_requested(&self) -> bool {
        self.inner.cancel_flag.load(Ordering::Acquire)
    }

    pub fn clear_cancel_flag(&self) {
        self.inner.cancel_flag.store(false, Ordering::Release);
    }

    /// Start pumping incoming JSON-RPC lines into the given `rgr-rt` [`EventLoop`].
    #[must_use]
    pub fn start_reader(&self, event_loop: &Arc<EventLoop>) -> TaskId {
        let rx_mutex = Arc::clone(&self.inner.rx);
        let cancel_flag = Arc::clone(&self.inner.cancel_flag);

        event_loop.spawn_cancellable(move |handle, mut cancel| async move {
            let tid = handle.task_id();
            let mut rx = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                guard = rx_mutex.lock() => guard,
            };

            loop {
                let maybe_line = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    msg = rx.recv() => msg,
                };

                if let Some(line) = maybe_line {
                    if looks_like_cancel_notification(&line) {
                        cancel_flag.store(true, Ordering::Release);
                    }
                    if !handle.emit(HostEvent::AcpMessage {
                        task_id: tid,
                        message: line,
                    }) {
                        return;
                    }
                } else {
                    handle.finish_with(HostEvent::AcpClosed { task_id: tid });
                    return;
                }
            }
        })
    }
}

fn looks_like_cancel_notification(line: &str) -> bool {
    line.contains("\"session/cancel\"") || line.contains("\"_rgr/interrupt\"")
}
