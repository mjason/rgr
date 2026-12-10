// Reconnecting WebSocket JSON-RPC 2.0 client for ACP + custom `rgr/*` methods.

import { store } from "rgr/store";

export class AcpClient {
  constructor() {
    this.ws = null;
    this.nextId = 1;
    this.pending = new Map();
    this.notificationHandlers = new Map();
    this.connectHandlers = new Set();
    this.reconnectDelayMs = 600;
    this.closedManually = false;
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

  connect() {
    this.closedManually = false;
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    const url = `${proto}//${window.location.host}/ws`;
    store.connState.value = this.ws ? "reconnecting" : "connecting";

    const ws = new WebSocket(url);
    this.ws = ws;

    ws.addEventListener("open", () => {
      this.reconnectDelayMs = 600;
      store.connState.value = "open";
      for (const fn of this.connectHandlers) {
        try {
          fn();
        } catch (err) {
          console.error("[rgr/acp] onConnect error:", err);
        }
      }
    });

    ws.addEventListener("message", (ev) => {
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
      for (const [, entry] of this.pending) {
        entry.reject(new Error("WebSocket disconnected"));
      }
      this.pending.clear();

      if (this.closedManually) return;
      store.connState.value = "reconnecting";
      const delay = this.reconnectDelayMs;
      this.reconnectDelayMs = Math.min(this.reconnectDelayMs * 1.6, 8000);
      window.setTimeout(() => this.connect(), delay);
    });

    ws.addEventListener("error", () => {
      store.connState.value = "error";
    });
  }

  call(method, params = {}) {
    return new Promise((resolve, reject) => {
      if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
        reject(new Error("Not connected to rgr agent"));
        return;
      }
      const id = this.nextId++;
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ jsonrpc: "2.0", id, method, params }));
    });
  }

  notify(method, params = {}) {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) return false;
    this.ws.send(JSON.stringify({ jsonrpc: "2.0", method, params }));
    return true;
  }
}

export const acp = new AcpClient();
