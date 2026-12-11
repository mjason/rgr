// Root `<rgr-app>` shell: mounts dsh-styled responsive layout, connects ACP WS,
// replays persisted session logs, and bridges Ruby `Rgr::UI` slots & actions.

import { acp } from "rgr/acp";
import { registerComponents } from "rgr/components";
import { RgrElement, h, morphHtml } from "rgr/element";
import { store } from "rgr/store";
import {
  applySlotSnapshot,
  closeInspector,
  initUiBridge,
  loadOptionalPlugins,
  renderSlotArea,
  showToast,
} from "rgr/ui";

function iconSvg(paths) {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  for (const d of Array.isArray(paths) ? paths : [paths]) {
    const p = document.createElementNS(ns, "path");
    p.setAttribute("d", d);
    svg.appendChild(p);
  }
  return svg;
}

const ICON_GEM = () => iconSvg(["M6 4h12l4 5-10 11L2 9l4-5z", "M2 9h20", "M12 20L8 9l4-5 4 5-4 11"]);
const ICON_SIDEBAR = () => iconSvg(["M4 5h16a1 1 0 0 1 1 1v12a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V6a1 1 0 0 1 1-1z", "M9 5v14"]);
const ICON_PLUS = () => iconSvg(["M12 5v14", "M5 12h14"]);
const ICON_CHAT = () => iconSvg("M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z");
const ICON_MOON = () => iconSvg("M21 12.8A9 9 0 1 1 11.2 3a7 7 0 0 0 9.8 9.8z");
const ICON_SUN = () =>
  iconSvg([
    "M12 7a5 5 0 1 0 0 10 5 5 0 0 0 0-10z",
    "M12 2v2",
    "M12 20v2",
    "M4.93 4.93l1.41 1.41",
    "M17.66 17.66l1.41 1.41",
    "M2 12h2",
    "M20 12h2",
    "M6.34 17.66l-1.41 1.41",
    "M19.07 4.93l-1.41 1.41",
  ]);
const ICON_CLOSE = () => iconSvg(["M18 6L6 18", "M6 6l12 12"]);
const ICON_TRASH = () => iconSvg(["M3 6h18", "M8 6V4a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v2", "M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6", "M10 11v6", "M14 11v6"]);
const ICON_TERMINAL = () => iconSvg(["M4 17l6-5-6-5", "M12 19h8"]);
const ICON_LAYERS = () => iconSvg(["M12 2L2 7l10 5 10-5-10-5z", "M2 17l10 5 10-5", "M2 12l10 5 10-5"]);
const ICON_BOX = () =>
  iconSvg([
    "M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z",
    "M3.27 6.96L12 12.01l8.73-5.05",
    "M12 22.08V12",
  ]);
const ICON_SPARK = () => iconSvg("M12 3l1.9 5.3L19 10l-5.1 1.7L12 17l-1.9-5.3L5 10l5.1-1.7L12 3z");

const HERO_CARDS = [
  {
    icon: ICON_BOX,
    title: "Explore workspace & RSI libs",
    desc: "Inspect project layout, git branch, and .rgr/lib/ tools",
    prompt: "Inspect the current workspace, git status, and .rgr/ directory structure.",
  },
  {
    icon: ICON_SPARK,
    title: "Build a live Ruby UI card",
    desc: "Render a custom table & status card via Rgr::UI::Helper",
    prompt: "Use code_eval and ui.emit_card(session_id) with Rgr::UI::Helper to render a concise Workspace Health card showing git branch, Rust crates count, and .rgr/lib files.",
  },
  {
    icon: ICON_TERMINAL,
    title: "Audit shell environment",
    desc: "Inspect OS, CLI toolchain, and git status",
    prompt: "/env",
  },
  {
    icon: ICON_LAYERS,
    title: "Inspect RSI memory",
    desc: "Check context budget, daily logs, and MEMORY.md",
    prompt: "/memory",
  },
];

class RgrApp extends RgrElement {
  constructor() {
    super();
    this._transcriptWrap = null;
    this._transcript = null;
    this._composer = null;
    this._jumpBtn = null;
    this._currentAssistantMsg = null;
    this._autoScroll = true;
    this._lastSeq = 0;
  }

  mount() {
    // 1. Left Sidebar
    const sidebarCollapseBtn = h(
      "button",
      { type: "button", class: "rgr-icon-btn", title: "Collapse sidebar", "aria-label": "Collapse sidebar" },
      ICON_SIDEBAR(),
    );
    const newChatBtn = h(
      "button",
      { type: "button", class: "rgr-new-chat-btn" },
      h("span", { class: "rgr-new-chat-left" }, h("span", { class: "rgr-row-icon", style: "margin:0" }, ICON_PLUS()), "New Chat"),
      h("span", { class: "rgr-kbd" }, "Alt+N"),
    );
    const sessionListEl = h("div", { class: "rgr-session-list" });
    const sidebarSlotsEl = h("div", { class: "rgr-sidebar-slots" });
    const sidebarFooterEl = h("div", { class: "rgr-sidebar-footer" });

    const sidebar = h(
      "aside",
      { class: "rgr-sidebar", "aria-label": "Sidebar" },
      h(
        "div",
        { class: "rgr-sidebar-head" },
        h(
          "div",
          { class: "rgr-brand" },
          h("span", { class: "rgr-brand-mark" }, ICON_GEM()),
          h("span", null, "rgr"),
          h("span", { class: "rgr-brand-sub" }, "RSI"),
        ),
        sidebarCollapseBtn,
      ),
      h("div", { class: "rgr-sidebar-actions" }, newChatBtn),
      h(
        "div",
        { class: "rgr-sidebar-scroll" },
        h("div", null, h("div", { class: "rgr-sidebar-section-title" }, "Sessions"), sessionListEl),
        sidebarSlotsEl,
      ),
      sidebarFooterEl,
    );

    // 2. Main Header
    const headerSidebarBtn = h(
      "button",
      {
        type: "button",
        class: "rgr-icon-btn rgr-header-sidebar-btn",
        title: "Open sidebar",
        "aria-label": "Toggle sidebar",
      },
      ICON_SIDEBAR(),
    );
    const headerTitleEl = h("span", { class: "rgr-header-title" }, "New Chat");
    const headerBranchEl = h("span", { class: "rgr-header-branch", hidden: true }, "");
    const connDotEl = h("span", { class: "rgr-conn-dot", "data-state": "connecting" });
    const connLabelEl = h("span", { class: "rgr-conn-label" }, "Connecting");
    const connPill = h("span", { class: "rgr-conn-pill" }, connDotEl, connLabelEl);
    const headerSlotsEl = h("div", { class: "rgr-header-slots" });

    // Quick 1-click Inspector triggers in Header (useful when sidebar is collapsed)
    const headerQuickActions = h(
      "div",
      { class: "rgr-header-quick-actions" },
      h(
        "button",
        { type: "button", class: "rgr-icon-btn", title: "Inspect Memory", "data-rgr-action": "memory:inspect" },
        ICON_LAYERS(),
      ),
      h(
        "button",
        { type: "button", class: "rgr-icon-btn", title: "Inspect Shell Env", "data-rgr-action": "env:inspect" },
        ICON_TERMINAL(),
      ),
      h(
        "button",
        { type: "button", class: "rgr-icon-btn", title: "Inspect RSI Libraries", "data-rgr-action": "libs:inspect" },
        ICON_BOX(),
      ),
    );

    const isDarkNow = () => document.documentElement.getAttribute("data-theme") === "dark";
    const themeBtn = h(
      "button",
      { type: "button", class: "rgr-icon-btn", title: "Toggle light / dark theme", "aria-label": "Toggle theme" },
      isDarkNow() ? ICON_SUN() : ICON_MOON(),
    );

    const header = h(
      "header",
      { class: "rgr-header" },
      h("div", { class: "rgr-header-left" }, headerSidebarBtn, headerTitleEl, headerBranchEl),
      h(
        "div",
        { class: "rgr-header-right" },
        headerSlotsEl,
        headerQuickActions,
        h("span", { class: "rgr-header-sep" }),
        connPill,
        themeBtn,
      ),
    );

    // 3. Plugin / runtime alert banner layer
    const bannerLayer = h("div", { class: "rgr-banner-layer" });

    // 4. Hero Welcome + Transcript + Composer
    const heroModelSpan = h("span", null, "deepseek-flash");
    const heroRuntimeSpan = h("span", null, "mruby 4.1.0");
    const heroBranchSpan = h("span", null, "boot #1");
    const heroSub = h(
      "p",
      { class: "rgr-hero-sub" },
      heroModelSpan,
      h("span", { class: "rgr-hero-dot" }),
      heroRuntimeSpan,
      h("span", { class: "rgr-hero-dot" }),
      heroBranchSpan,
    );

    const heroGrid = h(
      "div",
      { class: "rgr-hero-grid" },
      ...HERO_CARDS.map((item) =>
        h(
          "button",
          {
            type: "button",
            class: "rgr-hero-card",
            onClick: () => this.sendPrompt(item.prompt),
          },
          h("span", { class: "rgr-hero-card-icon" }, item.icon()),
          h(
            "span",
            { class: "rgr-hero-card-text" },
            h("span", { class: "rgr-hero-card-title" }, item.title),
            h("span", { class: "rgr-hero-card-desc" }, item.desc),
          ),
        ),
      ),
    );

    const hero = h(
      "section",
      { class: "rgr-hero" },
      h("div", { class: "rgr-hero-emblem" }, ICON_GEM()),
      h("h1", null, "What shall we build today?"),
      heroSub,
      heroGrid,
    );

    this._transcript = h("div", { class: "rgr-transcript" });
    this._transcriptWrap = h("div", { class: "rgr-transcript-wrap" }, this._transcript);
    this._jumpBtn = h(
      "button",
      { type: "button", class: "rgr-jump-bottom", hidden: true },
      "↓ Jump to bottom",
    );
    const transcriptStage = h("div", { class: "rgr-transcript-stage" }, this._transcriptWrap, this._jumpBtn);

    const composerSlotsEl = h("div", { class: "rgr-composer-slots" });
    this._composer = document.createElement("rgr-composer");
    const composerDock = h(
      "div",
      { class: "rgr-composer-dock" },
      h("div", { class: "rgr-composer-inner" }, composerSlotsEl, this._composer),
    );

    const workspaceBody = h(
      "div",
      { class: "rgr-workspace-body", "data-empty": "true" },
      hero,
      transcriptStage,
      composerDock,
    );

    const main = h("main", { class: "rgr-main" }, header, bannerLayer, workspaceBody);

    // 5. Right Inspector Drawer
    const inspectorTitleEl = h("span", { class: "rgr-inspector-title" }, "Inspector");
    const inspectorCloseBtn = h(
      "button",
      { type: "button", class: "rgr-icon-btn", title: "Close inspector", "aria-label": "Close inspector" },
      ICON_CLOSE(),
    );
    const inspectorBodyEl = h("div", { class: "rgr-inspector-body" });
    const inspector = h(
      "aside",
      { class: "rgr-inspector", "aria-label": "Inspector" },
      h("div", { class: "rgr-inspector-head" }, inspectorTitleEl, inspectorCloseBtn),
      inspectorBodyEl,
    );

    const scrim = h("div", { class: "rgr-scrim" });

    this.replaceChildren(sidebar, main, inspector, scrim);

    // ---------- Interactions & Shortcuts ----------
    const toggleSidebar = () => {
      if (window.innerWidth < 1024) {
        const isOpen = this.dataset.mobileSidebar === "open";
        this.dataset.mobileSidebar = isOpen ? "closed" : "open";
      } else {
        const isCollapsed = this.dataset.sidebar === "collapsed";
        this.dataset.sidebar = isCollapsed ? "open" : "collapsed";
      }
    };

    const createNewChat = async () => {
      this.dataset.mobileSidebar = "closed";
      try {
        const res = await acp.call("session/new", { cwd: store.status.peek().cwd || "." });
        if (res && res.sessionId) {
          await this.loadSession(res.sessionId);
          await this.refreshSessions();
          this._composer.focusInput();
        }
      } catch (err) {
        showToast(err?.message || "Failed to create session", "danger");
      }
    };

    this.listen(sidebarCollapseBtn, "click", toggleSidebar);
    this.listen(headerSidebarBtn, "click", toggleSidebar);
    this.listen(newChatBtn, "click", createNewChat);
    this.listen(inspectorCloseBtn, "click", () => closeInspector());
    this.listen(scrim, "click", () => {
      this.dataset.mobileSidebar = "closed";
      closeInspector();
    });

    this.listen(document, "keydown", (ev) => {
      if (ev.key === "Escape") {
        this.dataset.mobileSidebar = "closed";
        closeInspector();
      } else if (ev.altKey && ev.key.toLowerCase() === "n") {
        ev.preventDefault();
        createNewChat();
      }
    });

    this.listen(themeBtn, "click", () => {
      const root = document.documentElement;
      const next = root.getAttribute("data-theme") === "dark" ? "light" : "dark";
      if (next === "dark") {
        root.setAttribute("data-theme", "dark");
      } else {
        root.removeAttribute("data-theme");
      }
      themeBtn.replaceChildren(next === "dark" ? ICON_SUN() : ICON_MOON());
      try {
        localStorage.setItem("rgr-theme", next);
      } catch (_) {}
    });

    // Smart Sticky-Bottom Scroll
    this.listen(this._transcriptWrap, "scroll", () => {
      const el = this._transcriptWrap;
      const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
      this._autoScroll = dist < 48;
      this._jumpBtn.hidden = this._autoScroll;
    });

    this.listen(this._jumpBtn, "click", () => {
      this._autoScroll = true;
      this._jumpBtn.hidden = true;
      this.scrollToBottom();
    });

    this.listen(this, "rgr-send", (ev) => this.sendPrompt(ev.detail.text));
    this.listen(this, "rgr-cancel", () => {
      const sid = store.activeSessionId.peek();
      if (sid) {
        acp.notify("session/cancel", { sessionId: sid });
        showToast("Stopping turn...", "warn", 1600);
      }
    });

    // ---------- Reactive Watchers ----------
    this.watch(() => {
      workspaceBody.dataset.empty = store.hasMessages.value ? "false" : "true";
    });

    this.watch(() => {
      const st = store.connState.value;
      connDotEl.dataset.state = st;
      connLabelEl.textContent =
        st === "open" ? "Connected" : st === "reconnecting" ? "Reconnecting" : st === "error" ? "Offline" : "Connecting";
    });

    this.watch(() => {
      const st = store.status.value;
      heroModelSpan.textContent = st.model || "deepseek-flash";
      heroRuntimeSpan.textContent = `mruby 4.1.0 · boot #${st.bootCount || 1}`;
      heroBranchSpan.textContent = st.gitBranch ? `git:${st.gitBranch}` : "local";
      if (st.gitBranch) {
        headerBranchEl.textContent = st.gitBranch;
        headerBranchEl.hidden = false;
      } else {
        headerBranchEl.hidden = true;
      }
    });

    this.watch(() => {
      const list = store.sessions.value;
      const activeId = store.activeSessionId.value;
      const active = list.find((s) => s.id === activeId);
      headerTitleEl.textContent = active?.title || "New Chat";

      sessionListEl.replaceChildren(
        ...list.map((sess) => {
          const isConfirming = this._confirmDeleteSid === sess.id;
          return h(
            "div",
            {
              class: "rgr-session-row",
              "data-active": String(sess.id === activeId),
              "data-confirming": String(isConfirming),
            },
            h(
              "button",
              {
                type: "button",
                class: "rgr-session-item",
                "data-active": String(sess.id === activeId),
                onClick: () => {
                  this._clearDeleteConfirm();
                  this.dataset.mobileSidebar = "closed";
                  this.loadSession(sess.id);
                },
              },
              h("span", { class: "rgr-session-icon" }, ICON_CHAT()),
              h("span", { class: "rgr-session-title" }, sess.title || sess.id),
              sess.messageCount && !isConfirming
                ? h("span", { class: "rgr-session-meta" }, `${sess.messageCount}`)
                : null,
            ),
            h(
              "button",
              {
                type: "button",
                class: "rgr-session-delete",
                "data-confirm": String(isConfirming),
                title: isConfirming ? "Click again to confirm delete" : "Delete session",
                "aria-label": isConfirming ? "Confirm delete session" : "Delete session",
                onClick: (e) => {
                  e.stopPropagation();
                  if (this._confirmDeleteSid === sess.id) {
                    this._clearDeleteConfirm();
                    this.deleteSession(sess.id);
                  } else {
                    this._armDeleteConfirm(sess.id);
                  }
                },
              },
              isConfirming ? h("span", { class: "rgr-session-delete-label" }, "Delete?") : ICON_TRASH(),
            ),
          );
        }),
      );
    });

    this.watch(() => {
      const slots = store.slots.value;
      renderSlotArea(headerSlotsEl, slots.header);
      renderSlotArea(sidebarSlotsEl, slots.sidebar);
      renderSlotArea(sidebarFooterEl, slots.sidebar_footer);
      renderSlotArea(composerSlotsEl, slots.composer_top);
    });

    this.watch(() => {
      const insp = store.inspector.value;
      this.dataset.inspector = insp.open ? "open" : "closed";
      inspectorTitleEl.textContent = insp.title || "Inspector";
      if (insp.open) {
        morphHtml(inspectorBodyEl, insp.html || "");
      }
    });

    this.watch(() => {
      const errs = store.pluginErrors.value;
      bannerLayer.replaceChildren(
        ...errs.map((e) =>
          h(
            "div",
            { class: "rgr-alert" },
            h("span", null, `Plugin ${e.file} failed: ${e.message}`),
            h(
              "button",
              {
                type: "button",
                class: "rgr-btn rgr-btn--xs",
                onClick: () =>
                  this.sendPrompt(`Fix the error in .rgr/web/plugins/${e.file}: ${e.message}`),
              },
              "Ask Agent to Fix",
            ),
          ),
        ),
      );
    });

    // ---------- Wire ACP & UI Bridge ----------
    initUiBridge((text) => this.sendPrompt(text));

    acp.on("session/update", (params) => {
      if (params.sessionId && params.sessionId !== store.activeSessionId.peek()) return;
      this.applyUpdate(params.update || {});
    });

    acp.on("rgr/status/update", (st) => {
      if (st && typeof st === "object") {
        store.status.value = { ...store.status.peek(), ...st };
      }
    });

    acp.on("rgr/sessions/updated", async (params) => {
      const list = await this.refreshSessions();
      const deletedSid = params?.deletedSessionId;
      const activeId = store.activeSessionId.peek();
      if (deletedSid && deletedSid === activeId && !this._deletingSid) {
        await this._switchAfterDelete(list);
      }
    });

    acp.onConnect(() => this.bootstrapConnection());
    acp.connect();
    loadOptionalPlugins();
  }

  async bootstrapConnection() {
    try {
      await acp.call("initialize", {
        protocolVersion: 1,
        clientInfo: { name: "rgr-web", version: "0.1.0" },
        clientCapabilities: {},
      });
      await this.refreshStatus();
      const sessions = await this.refreshSessions();
      let targetSid = store.activeSessionId.peek();
      if (!targetSid) {
        try {
          targetSid = localStorage.getItem("rgr-active-session");
        } catch (_) {}
      }
      if (!targetSid || !sessions.some((s) => s.id === targetSid)) {
        if (sessions.length > 0) {
          targetSid = sessions[0].id;
        } else {
          const created = await acp.call("session/new", { cwd: "." });
          targetSid = created.sessionId;
          await this.refreshSessions();
        }
      }
      await this.loadSession(targetSid);
    } catch (err) {
      console.error("[rgr/app] bootstrap failed:", err);
      showToast(err?.message || "Failed to initialize agent", "danger");
    }
  }

  async refreshStatus() {
    try {
      const st = await acp.call("rgr/status", { sessionId: store.activeSessionId.peek() });
      if (st && typeof st === "object") {
        store.status.value = { ...store.status.peek(), ...st };
      }
    } catch (_) {}
  }

  async refreshSessions() {
    try {
      const res = await acp.call("rgr/session/list", {});
      const list = Array.isArray(res?.sessions) ? res.sessions : [];
      store.sessions.value = list;
      return list;
    } catch {
      return [];
    }
  }

  _armDeleteConfirm(sid) {
    this._clearDeleteConfirm();
    this._confirmDeleteSid = sid;
    store.sessions.value = [...store.sessions.peek()];
    this._confirmDeleteTimer = setTimeout(() => {
      this._clearDeleteConfirm();
    }, 3000);
  }

  _clearDeleteConfirm() {
    if (this._confirmDeleteTimer) {
      clearTimeout(this._confirmDeleteTimer);
      this._confirmDeleteTimer = 0;
    }
    if (this._confirmDeleteSid) {
      this._confirmDeleteSid = null;
      store.sessions.value = [...store.sessions.peek()];
    }
  }

  async _switchAfterDelete(remainingList) {
    const list = Array.isArray(remainingList) ? remainingList : await this.refreshSessions();
    if (list.length > 0) {
      await this.loadSession(list[0].id);
    } else {
      const created = await acp.call("session/new", { cwd: "." });
      await this.refreshSessions();
      await this.loadSession(created.sessionId);
    }
  }

  async deleteSession(sessionId) {
    if (!sessionId || this._deletingSid === sessionId) return;
    const wasActive = store.activeSessionId.peek() === sessionId;
    this._deletingSid = sessionId;
    try {
      await acp.call("rgr/session/delete", { sessionId });
      const list = await this.refreshSessions();
      if (wasActive) {
        store.streaming.value = false;
        await this._switchAfterDelete(list);
      }
      showToast("Session deleted", "info");
    } catch (err) {
      showToast(err?.message || "Failed to delete session", "danger");
    } finally {
      this._deletingSid = null;
    }
  }

  async loadSession(sessionId) {
    store.activeSessionId.value = sessionId;
    try {
      localStorage.setItem("rgr-active-session", sessionId);
    } catch (_) {}
    this._currentAssistantMsg = null;
    this._transcript.replaceChildren();
    this._lastSeq = 0;

    try {
      const res = await acp.call("rgr/session/replay", { sessionId, afterSeq: 0 });
      if (res?.slots) applySlotSnapshot(res.slots);
      if (res?.status) store.status.value = { ...store.status.peek(), ...res.status };

      const events = Array.isArray(res?.events) ? res.events : [];
      for (const ev of events) {
        this.replayEvent(ev);
      }
      store.hasMessages.value = this._transcript.children.length > 0;
      this.scrollToBottom();
    } catch (err) {
      showToast(err?.message || "Failed to load session", "danger");
    }
  }

  replayEvent(ev) {
    if (!ev || typeof ev !== "object") return;
    if (typeof ev.seq === "number" && ev.seq <= this._lastSeq) return;
    if (typeof ev.seq === "number") this._lastSeq = ev.seq;

    switch (ev.type) {
      case "user_message": {
        this.finalizeCurrentAssistant();
        const el = document.createElement("rgr-message");
        el.initUser(ev.text || "");
        this._transcript.appendChild(el);
        store.hasMessages.value = true;
        break;
      }
      case "thought_chunk":
        this.ensureAssistantMessage({ replay: true }).appendThought(ev.text || "");
        break;
      case "text_chunk":
        this.ensureAssistantMessage({ replay: true }).appendText(ev.text || "");
        break;
      case "tool_call":
        this.ensureAssistantMessage({ replay: true }).upsertToolCall({
          toolCallId: ev.toolCallId,
          title: ev.title,
          kind: ev.kind,
          status: ev.status,
          rawInput: ev.rawInput,
        });
        break;
      case "tool_call_update":
        this.ensureAssistantMessage({ replay: true }).upsertToolCall({
          toolCallId: ev.toolCallId,
          status: ev.status,
          rawOutput: ev.rawOutput,
        });
        break;
      case "ui_card":
        this.ensureAssistantMessage({ replay: true }).appendUiCard(ev.html || "");
        break;
      case "compaction":
        this.ensureAssistantMessage({ replay: true }).appendCompaction(ev.summary || "Context compacted");
        break;
      case "turn_end":
        this.finalizeCurrentAssistant(true);
        break;
      default:
        break;
    }
  }

  applyUpdate(update) {
    switch (update.sessionUpdate) {
      case "agent_thought_chunk":
        this.ensureAssistantMessage().appendThought(update.content?.text || "");
        break;
      case "agent_message_chunk":
        this.ensureAssistantMessage().appendText(update.content?.text || "");
        break;
      case "tool_call":
        this.ensureAssistantMessage().upsertToolCall({
          toolCallId: update.toolCallId,
          title: update.title,
          kind: update.kind,
          status: update.status,
          rawInput: update.rawInput,
        });
        break;
      case "tool_call_update":
        this.ensureAssistantMessage().upsertToolCall({
          toolCallId: update.toolCallId,
          status: update.status,
          rawOutput: update.rawOutput,
        });
        break;
      case "ui_card":
        this.ensureAssistantMessage().appendUiCard(update.html || "");
        break;
      case "compaction":
        this.ensureAssistantMessage().appendCompaction(update.summary || "Context compacted");
        break;
      default:
        break;
    }
    if (this._autoScroll) this.scrollToBottom();
  }

  ensureAssistantMessage(opts = {}) {
    if (!this._currentAssistantMsg) {
      const el = document.createElement("rgr-message");
      el.initAssistant(opts);
      this._transcript.appendChild(el);
      this._currentAssistantMsg = el;
      store.hasMessages.value = true;
    }
    return this._currentAssistantMsg;
  }

  finalizeCurrentAssistant(isReplay = false) {
    if (this._currentAssistantMsg) {
      this._currentAssistantMsg.finalize(isReplay);
      this._currentAssistantMsg = null;
    }
  }

  scrollToBottom() {
    const el = this._transcriptWrap;
    if (!el) return;
    requestAnimationFrame(() => {
      el.scrollTop = el.scrollHeight;
    });
  }

  async sendPrompt(text) {
    const trimmed = String(text || "").trim();
    if (!trimmed) return;
    const sid = store.activeSessionId.peek();
    if (!sid) return;

    this.finalizeCurrentAssistant();
    const userEl = document.createElement("rgr-message");
    userEl.initUser(trimmed);
    this._transcript.appendChild(userEl);
    store.hasMessages.value = true;
    this._autoScroll = true;
    this._jumpBtn.hidden = true;
    this.scrollToBottom();

    store.streaming.value = true;
    try {
      await acp.call("session/prompt", {
        sessionId: sid,
        prompt: [{ type: "text", text: trimmed }],
      });
    } catch (err) {
      this.ensureAssistantMessage().appendText(`\n\n**[Error]** ${err?.message || String(err)}`);
    } finally {
      this.finalizeCurrentAssistant();
      store.streaming.value = false;
      await this.refreshStatus();
      await this.refreshSessions();
    }
  }
}

registerComponents();
if (!customElements.get("rgr-app")) {
  customElements.define("rgr-app", RgrApp);
}
