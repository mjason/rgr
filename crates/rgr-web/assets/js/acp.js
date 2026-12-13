// Reconnecting WebSocket JSON-RPC 2.0 client for ACP + custom `rgr/*` methods.
// Includes application-level heartbeats (`rgr/ping`), zombie-socket detection,
// stale-event guarding, and browser visibility / online wake-up recovery.

import { store } from "rgr/store";

const HEARTBEAT_INTERVAL_MS = 15_000;
const HEARTBEAT_TIMEOUT_MS = 8_000;
const CONNECT_TIMEOUT_MS = 10_000;
const INITIAL_RECONNECT_MS = 600;
const MAX_RECONNECT_MS = 8_000;

function makeDisconnectError(message = "WebSocket disconnected") {
  const err = new Error(message);
  err.code = "WS_DISCONNECTED";
  return err;
}

export class AcpClient {
  constructor() {
    this.ws = null;
    this.nextId = 1;
    this.pending = new Map();
    this.notificationHandlers = new Map();
    this.connectHandlers = new Set();
    this.reconnectDelayMs = INITIAL_RECONNECT_MS;
    this.closedManually = false;
    this._reconnectTimer = 0;
    this._connectTimer = 0;
    this._heartbeatTimer = 0;
    this._pingInFlight = false;
    this._lastActivityAt = 0;
    this._lifecycleBound = false;
    this._hasConnectedOnce = false;
  }

  on(method, fn) {
    let set = this.notificationHandlers.get(method);
    if (!set) {
      set = new Set();
      this.notificationHandlers.set(method, set);
    }
    set.add(fn);
    return () => set.delete(fn);
  }

  onConnect(fn) {
    this.connectHandlers.add(fn);
    return () => this.connectHandlers.delete(fn);
  }

  _bindLifecycle() {
    if (this._lifecycleBound) return;
    this._lifecycleBound = true;
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "visible") {
        void this.checkHealth();
      }
    });
    window.addEventListener("online", () => {
      void this.checkHealth();
    });
  }

  _clearTimers() {
    if (this._reconnectTimer) {
      window.clearTimeout(this._reconnectTimer);
      this._reconnectTimer = 0;
    }
    if (this._connectTimer) {
      window.clearTimeout(this._connectTimer);
      this._connectTimer = 0;
    }
    if (this._heartbeatTimer) {
      window.clearInterval(this._heartbeatTimer);
      this._heartbeatTimer = 0;
    }
    this._pingInFlight = false;
  }

  _rejectPending(reason) {
    for (const [, entry] of this.pending) {
      if (entry.timer) window.clearTimeout(entry.timer);
      entry.reject(makeDisconnectError(reason));
    }
    this.pending.clear();
  }

  _startHeartbeat(ws) {
    if (this._heartbeatTimer) window.clearInterval(this._heartbeatTimer);
    this._heartbeatTimer = window.setInterval(() => {
      if (this.ws !== ws || ws.readyState !== WebSocket.OPEN) return;
      void this._probeHeartbeat(ws);
    }, HEARTBEAT_INTERVAL_MS);
  }

  async _probeHeartbeat(ws) {
    if (this._pingInFlight || this.ws !== ws || ws.readyState !== WebSocket.OPEN) return;
    this._pingInFlight = true;
    try {
      await this.call("rgr/ping", {}, { timeoutMs: HEARTBEAT_TIMEOUT_MS });
    } catch {
      if (this.ws === ws) {
        this._forceReconnect("heartbeat timeout");
      }
    } finally {
      this._pingInFlight = false;
    }
  }

  async checkHealth() {
    if (this.closedManually) return;
    const ws = this.ws;
    if (!ws || ws.readyState === WebSocket.CLOSED || ws.readyState === WebSocket.CLOSING) {
      this.reconnectDelayMs = INITIAL_RECONNECT_MS;
      this.connect();
      return;
    }
    if (ws.readyState === WebSocket.OPEN) {
      await this._probeHeartbeat(ws);
    }
  }

  reconnectNow() {
    this.reconnectDelayMs = INITIAL_RECONNECT_MS;
    if (this.ws && this.ws.readyState === WebSocket.OPEN) {
      void this._probeHeartbeat(this.ws);
      return;
    }
    this._forceReconnect("manual");
  }

  _forceReconnect(reason) {
    if (this.closedManually) return;
    console.warn(`[rgr/acp] forcing WebSocket reconnect (${reason})`);
    const oldWs = this.ws;
    this.ws = null;
    this._clearTimers();
    this._rejectPending(`WebSocket reconnecting (${reason})`);
    if (oldWs) {
      try {
        oldWs.close();
      } catch {}
    }
    store.connState.value = "reconnecting";
    this.reconnectDelayMs = INITIAL_RECONNECT_MS;
    this.connect();
  }

  _scheduleReconnect() {
    if (this.closedManually || this._reconnectTimer) return;
    store.connState.value = "reconnecting";
    const delay = this.reconnectDelayMs;
    this.reconnectDelayMs = Math.min(this.reconnectDelayMs * 1.6, MAX_RECONNECT_MS);
    this._reconnectTimer = window.setTimeout(() => {
      this._reconnectTimer = 0;
      this.connect();
    }, delay);
  }

  connect() {
    this._bindLifecycle();
    this.closedManually = false;
    this._clearTimers();

    const prevWs = this.ws;
    this.ws = null;
    if (prevWs) {
      try {
        prevWs.close();
      } catch {}
    }

    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    const url = `${proto}//${window.location.host}/ws`;
    store.connState.value = this._hasConnectedOnce || prevWs ? "reconnecting" : "connecting";

    const ws = new WebSocket(url);
    this.ws = ws;

    this._connectTimer = window.setTimeout(() => {
      this._connectTimer = 0;
      if (this.ws === ws && ws.readyState === WebSocket.CONNECTING) {
        console.warn("[rgr/acp] WebSocket connect timeout; backing off");
        this.ws = null;
        this._clearTimers();
        this._rejectPending("WebSocket connect timeout");
        try {
          ws.close();
        } catch {}
        this._scheduleReconnect();
      }
    }, CONNECT_TIMEOUT_MS);

    ws.addEventListener("open", () => {
      if (this.ws !== ws) return;
      if (this._connectTimer) {
        window.clearTimeout(this._connectTimer);
        this._connectTimer = 0;
      }
      this._hasConnectedOnce = true;
      this.reconnectDelayMs = INITIAL_RECONNECT_MS;
      this._lastActivityAt = Date.now();
      store.connState.value = "open";
      this._startHeartbeat(ws);
      for (const fn of this.connectHandlers) {
        try {
          fn();
        } catch (err) {
          console.error("[rgr/acp] onConnect error:", err);
        }
      }
    });

    ws.addEventListener("message", (ev) => {
      if (this.ws !== ws) return;
      this._lastActivityAt = Date.now();
      let msg;
      try {
        msg = JSON.parse(ev.data);
      } catch {
        return;
      }
      if (!msg || typeof msg !== "object") return;

      if (Object.prototype.hasOwnProperty.call(msg, "id") && !msg.method) {
        const entry = this.pending.get(msg.id);
        if (!entry) return;
        this.pending.delete(msg.id);
        if (entry.timer) window.clearTimeout(entry.timer);
        if (msg.error) {
          entry.reject(new Error(msg.error.message || "RPC error"));
        } else {
          entry.resolve(msg.result);
        }
        return;
      }

      if (msg.method) {
        const handlers = this.notificationHandlers.get(msg.method);
        if (handlers) {
          for (const fn of handlers) {
            try {
              fn(msg.params || {});
            } catch (err) {
              console.error(`[rgr/acp] handler error for ${msg.method}:`, err);
            }
          }
        }
      }
    });

    ws.addEventListener("close", () => {
      if (this.ws !== ws) return;
      this.ws = null;
      this._clearTimers();
      this._rejectPending("WebSocket disconnected");
      this._scheduleReconnect();
    });

    ws.addEventListener("error", () => {
      if (this.ws !== ws) return;
      store.connState.value = "error";
    });
  }

  call(method, params = {}, opts = {}) {
    return new Promise((resolve, reject) => {
      if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
        reject(makeDisconnectError("Not connected to rgr agent"));
        return;
      }
      const id = this.nextId++;
      const entry = { resolve, reject, timer: 0 };
      const timeoutMs = Number(opts?.timeoutMs) || 0;
      if (timeoutMs > 0) {
        entry.timer = window.setTimeout(() => {
          if (this.pending.delete(id)) {
            const err = new Error(`RPC timeout (${method})`);
            err.code = "RPC_TIMEOUT";
            reject(err);
          }
        }, timeoutMs);
      }
      this.pending.set(id, entry);
      try {
        this.ws.send(JSON.stringify({ jsonrpc: "2.0", id, method, params }));
      } catch (sendErr) {
        if (entry.timer) window.clearTimeout(entry.timer);
        this.pending.delete(id);
        reject(makeDisconnectError(sendErr?.message || "WebSocket send failed"));
      }
    });
  }

  notify(method, params = {}) {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) return false;
    try {
      this.ws.send(JSON.stringify({ jsonrpc: "2.0", method, params }));
      return true;
    } catch {
      return false;
    }
  }
}

export const acp = new AcpClient();
