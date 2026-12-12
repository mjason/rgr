//! Multiplexing bridge between browser WebSocket connections and a single
//! persistent in-process [`AcpEndpoint`].
//!
//! Multiple browser tabs and page refreshes (`F5`) attach to the same running
//! Agent VM without restarting it:
//! - Server notifications (`session/update`, `rgr/ui/patch`, etc.) are broadcast
//!   to all connected WebSocket clients.
//! - Client JSON-RPC requests have their `id` remapped to a unique Hub ID so
//!   responses route strictly back to the originating WebSocket client.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rgr_acp::AcpEndpoint;
use serde_json::Value as JsonValue;
use thiserror::Error;
use tokio::sync::{broadcast, mpsc};

const BROADCAST_CAPACITY: usize = 2048;

type ClientId = u64;

/// Errors returned while forwarding client JSON-RPC frames through [`AcpHub`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum HubError {
    /// The client sent a frame that could not be parsed or re-serialized as JSON.
    #[error("invalid JSON-RPC frame: {0}")]
    InvalidJson(#[from] serde_json::Error),
    /// Top-level JSON-RPC value was not a JSON object.
    #[error("JSON-RPC frame must be a JSON object")]
    NotAnObject,
    /// The underlying Agent ACP channel is already closed.
    #[error("agent ACP channel is closed")]
    AgentClosed,
}

struct PendingCall {
    client_id: ClientId,
    original_id: JsonValue,
}

struct HubInner {
    agent: AcpEndpoint,
    next_client_id: AtomicU64,
    next_rpc_id: AtomicU64,
    clients: Mutex<HashMap<ClientId, mpsc::UnboundedSender<String>>>,
    pending: Mutex<HashMap<u64, PendingCall>>,
    broadcast_tx: broadcast::Sender<String>,
}

/// Shared handle to a connected WebSocket client attached to [`AcpHub`].
///
/// Automatically detaches from the hub and cleans up any in-flight request
/// routes when dropped (including on task cancellation).
#[derive(Debug)]
pub struct HubClient {
    id: ClientId,
    hub: AcpHub,
    direct_rx: mpsc::UnboundedReceiver<String>,
    broadcast_rx: broadcast::Receiver<String>,
}

impl Drop for HubClient {
    fn drop(&mut self) {
        self.hub.detach_client(self.id);
    }
}

impl HubClient {
    /// Receive the next outbound JSON-RPC line destined for this browser client.
    pub async fn next_outbound(&mut self) -> Option<String> {
        loop {
            tokio::select! {
                biased;
                direct = self.direct_rx.recv() => {
                    return direct;
                }
                bcast = self.broadcast_rx.recv() => {
                    match bcast {
                        Ok(line) => return Some(line),
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            }
        }
    }

    /// Forward an incoming JSON-RPC text message from this browser client to the Agent VM.
    ///
    /// # Errors
    /// Returns [`HubError`] if `raw` is not a valid JSON-RPC object or if the
    /// underlying Agent ACP channel has closed.
    pub fn forward_inbound(&self, raw: &str) -> Result<(), HubError> {
        let mut msg: JsonValue = serde_json::from_str(raw)?;
        let Some(obj) = msg.as_object_mut() else {
            return Err(HubError::NotAnObject);
        };

        let has_method = obj.contains_key("method");
        let original_id = obj.get("id").cloned();
        let mut inserted_hub_id: Option<u64> = None;

        if has_method && let Some(orig_id) = original_id {
            let hub_id = self.hub.inner.next_rpc_id.fetch_add(1, Ordering::Relaxed);
            obj.insert("id".to_owned(), JsonValue::from(hub_id));
            let serialized = serde_json::to_string(&msg)?;
            if let Ok(mut pending) = self.hub.inner.pending.lock() {
                pending.insert(
                    hub_id,
                    PendingCall {
                        client_id: self.id,
                        original_id: orig_id,
                    },
                );
                inserted_hub_id = Some(hub_id);
            }
            if !self.hub.inner.agent.send_line(&serialized) {
                if let Some(id) = inserted_hub_id
                    && let Ok(mut pending) = self.hub.inner.pending.lock()
                {
                    pending.remove(&id);
                }
                return Err(HubError::AgentClosed);
            }
            return Ok(());
        }

        let serialized = serde_json::to_string(&msg)?;
        if !self.hub.inner.agent.send_line(&serialized) {
            return Err(HubError::AgentClosed);
        }
        Ok(())
    }
}

/// Cloneable handle to the persistent WS-to-ACP multiplexing hub.
#[derive(Clone)]
pub struct AcpHub {
    inner: Arc<HubInner>,
}

impl std::fmt::Debug for AcpHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpHub").finish_non_exhaustive()
    }
}

impl AcpHub {
    /// Start an [`AcpHub`] pumping messages from the client side of an in-process
    /// [`AcpEndpoint`] pair.
    #[must_use]
    pub fn spawn(agent_client_endpoint: AcpEndpoint) -> Self {
        let (broadcast_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let hub = Self {
            inner: Arc::new(HubInner {
                agent: agent_client_endpoint,
                next_client_id: AtomicU64::new(1),
                next_rpc_id: AtomicU64::new(1),
                clients: Mutex::new(HashMap::new()),
                pending: Mutex::new(HashMap::new()),
                broadcast_tx,
            }),
        };

        let pump_hub = hub.clone();
        tokio::spawn(async move {
            pump_hub.pump_agent_outbound().await;
        });

        hub
    }

    /// Attach a new browser WebSocket client to this hub.
    #[must_use]
    pub fn attach(&self) -> HubClient {
        let id = self.inner.next_client_id.fetch_add(1, Ordering::Relaxed);
        let (direct_tx, direct_rx) = mpsc::unbounded_channel();
        if let Ok(mut clients) = self.inner.clients.lock() {
            clients.insert(id, direct_tx);
        }
        let broadcast_rx = self.inner.broadcast_tx.subscribe();
        HubClient {
            id,
            hub: self.clone(),
            direct_rx,
            broadcast_rx,
        }
    }

    /// Broadcast a synthetic host notification (e.g. `rgr/web/reload`) to all connected tabs.
    pub fn broadcast_raw(&self, json_line: String) {
        let _ = self.inner.broadcast_tx.send(json_line);
    }

    /// Number of currently connected browser WebSocket clients.
    #[must_use]
    pub fn client_count(&self) -> usize {
        self.inner.clients.lock().map_or(0, |clients| clients.len())
    }

    /// Close the underlying ACP endpoint so the Agent VM exits cleanly.
    pub fn close_agent(&self) {
        self.inner.agent.close();
    }

    fn detach_client(&self, client_id: ClientId) {
        if let Ok(mut clients) = self.inner.clients.lock() {
            clients.remove(&client_id);
        }
        if let Ok(mut pending) = self.inner.pending.lock() {
            pending.retain(|_, call| call.client_id != client_id);
        }
    }

    async fn pump_agent_outbound(&self) {
        while let Some(line) = self.inner.agent.recv_line().await {
            self.route_agent_line(line);
        }
        // Agent channel closed: drop all direct client senders so WebSockets terminate cleanly.
        if let Ok(mut clients) = self.inner.clients.lock() {
            clients.clear();
        }
    }

    fn route_agent_line(&self, line: String) {
        let Ok(mut msg) = serde_json::from_str::<JsonValue>(&line) else {
            let _ = self.inner.broadcast_tx.send(line);
            return;
        };

        let is_response = msg
            .as_object()
            .is_some_and(|obj| !obj.contains_key("method") && obj.contains_key("id"));

        if is_response
            && let Some(hub_id) = msg.get("id").and_then(JsonValue::as_u64)
            && let Some(call) = self
                .inner
                .pending
                .lock()
                .ok()
                .and_then(|mut p| p.remove(&hub_id))
        {
            if let Some(obj) = msg.as_object_mut() {
                obj.insert("id".to_owned(), call.original_id);
            }
            if let Ok(rewritten) = serde_json::to_string(&msg)
                && let Ok(clients) = self.inner.clients.lock()
                && let Some(tx) = clients.get(&call.client_id)
            {
                let _ = tx.send(rewritten);
            }
            return;
        }

        let _ = self.inner.broadcast_tx.send(line);
    }
}
