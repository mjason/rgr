// Root `<rgr-app>` shell: mounts dsh-styled responsive layout, connects ACP WS,
// replays persisted session logs, and bridges Ruby `Rgr::UI` slots & actions.

import { acp } from "rgr/acp";
import { registerComponents } from "rgr/components";
import { RgrElement, h, morphHtml } from "rgr/element";
import { store } from "rgr/store";
import {
  applyAppsManifest,
  applySlotSnapshot,
  closeInspector,
  initUiBridge,
  loadOptionalPlugins,
  renderSlotArea,
  showToast,
  toggleInspectorExpanded,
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
const ICON_EDIT = () => iconSvg(["M12 20h9", "M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4L16.5 3.5z"]);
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
const ICON_GRID = () => iconSvg(["M3 3h7v7H3z", "M14 3h7v7h-7z", "M3 14h7v7H3z", "M14 14h7v7h-7z"]);
const ICON_EXPAND = () => iconSvg(["M15 3h6v6", "M9 21H3v-6", "M21 3l-7 7", "M3 21l7-7"]);
const ICON_COMPRESS = () => iconSvg(["M4 14h6v6", "M20 10h-6V4", "M14 10l7-7", "M10 14l-7 7"]);
const ICON_REFRESH = () => iconSvg(["M21 12a9 9 0 1 1-2.64-6.36", "M21 3v6h-6"]);
const ICON_CHEVRON = () => iconSvg("M6 9l6 6 6-6");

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
    this._loadingSession = false;
    this._loadGen = 0;
    this._promptGen = 0;
    this._lagResyncTimer = 0;
    this._unsentPrompt = null;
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
          h("span", null, "RgR"),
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
    const headerTitleEl = h(
      "span",
      {
        class: "rgr-header-title",
        title: "Double-click to rename session",
        onDblclick: () => {
          const activeId = store.activeSessionId.peek();
          if (activeId) this._startHeaderRename(headerTitleEl, activeId);
        },
      },
      "New Chat",
    );
    const headerBranchEl = h("span", { class: "rgr-header-branch", hidden: true }, "");
    const connDotEl = h("span", { class: "rgr-conn-dot", "data-state": "connecting" });
    const connLabelEl = h("span", { class: "rgr-conn-label" }, "Connecting");
    const connPill = h(
      "button",
      {
        type: "button",
        class: "rgr-conn-pill",
        title: "Connection status — click to verify or reconnect",
        onClick: () => acp.reconnectNow(),
      },
      connDotEl,
      connLabelEl,
    );
    const headerSlotsEl = h("div", { class: "rgr-header-slots" });

    // Quick 1-click Workbench / Mini-Apps triggers in Header (useful when sidebar is collapsed)
    const headerQuickActions = h(
      "div",
      { class: "rgr-header-quick-actions" },
      h(
        "button",
        { type: "button", class: "rgr-icon-btn", title: "Mini-Apps", "aria-label": "Mini-Apps", "data-rgr-action": "app:launcher" },
        ICON_GRID(),
      ),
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
    const heroRuntimeSpan = h("span", null, "mruby 4.1.1");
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

    // 5. Unified Right Workbench Drawer (Mini-Apps + System Inspectors, resizable + fullscreen)
    const resizerEl = h("div", {
      class: "rgr-inspector-resizer",
      title: "Drag to resize panel",
      "aria-hidden": "true",
    });

    const inspectorTitleEl = h("span", { class: "rgr-inspector-title" }, "Inspector");
    const inspectorSubtitleEl = h("span", { class: "rgr-inspector-subtitle", hidden: true }, "");
    const switcherBtn = h(
      "button",
      {
        type: "button",
        class: "rgr-switcher-btn",
        title: "Switch Mini-App or Inspector",
        "aria-haspopup": "menu",
        "aria-expanded": "false",
      },
      h("span", { class: "rgr-switcher-text" }, inspectorTitleEl, inspectorSubtitleEl),
      h("span", { class: "rgr-switcher-caret" }, ICON_CHEVRON()),
    );
    const switcherMenuEl = h("div", { class: "rgr-switcher-menu", role: "menu", hidden: true });
    const switcherWrap = h("div", { class: "rgr-switcher-wrap" }, switcherBtn, switcherMenuEl);

    const inspectorRefreshBtn = h(
      "button",
      {
        type: "button",
        class: "rgr-capsule-btn",
        title: "Refresh Mini-App",
        "aria-label": "Refresh Mini-App",
        hidden: true,
      },
      ICON_REFRESH(),
    );
    const inspectorExpandBtn = h(
      "button",
      {
        type: "button",
        class: "rgr-capsule-btn",
        title: "Expand full width",
        "aria-label": "Expand full width",
      },
      ICON_EXPAND(),
    );
    const inspectorCloseBtn = h(
      "button",
      {
        type: "button",
        class: "rgr-capsule-btn",
        title: "Close panel",
        "aria-label": "Close panel",
      },
      ICON_CLOSE(),
    );
    const capsuleEl = h(
      "div",
      { class: "rgr-capsule" },
      inspectorRefreshBtn,
      inspectorExpandBtn,
      inspectorCloseBtn,
    );

    const inspectorBodyEl = h("div", { class: "rgr-inspector-body" });
    const inspector = h(
      "aside",
      { class: "rgr-inspector", "aria-label": "Workbench" },
      resizerEl,
      h("div", { class: "rgr-inspector-head" }, switcherWrap, capsuleEl),
      inspectorBodyEl,
    );

    const scrim = h("div", { class: "rgr-scrim" });

    this.replaceChildren(sidebar, main, inspector, scrim);

    // Restore persisted workbench width
    try {
      const savedW = Number(localStorage.getItem("rgr-workbench-width"));
      if (Number.isFinite(savedW) && savedW >= 340 && savedW <= 1200) {
        this.style.setProperty("--inspector-width", `${savedW}px`);
      }
    } catch (_) {}

    // Drag-to-resize Left Edge of Right Workbench
    this.listen(resizerEl, "pointerdown", (ev) => {
      if (window.innerWidth < 1024 || store.inspector.peek().expanded) return;
      ev.preventDefault();
      resizerEl.setPointerCapture(ev.pointerId);
      this.dataset.resizing = "true";
      const onMove = (moveEv) => {
        const minW = 340;
        const maxW = Math.min(Math.floor(window.innerWidth * 0.78), 1100);
        const nextW = Math.max(minW, Math.min(maxW, Math.round(window.innerWidth - moveEv.clientX)));
        this.style.setProperty("--inspector-width", `${nextW}px`);
      };
      const onUp = () => {
        delete this.dataset.resizing;
        resizerEl.removeEventListener("pointermove", onMove);
        resizerEl.removeEventListener("pointerup", onUp);
        resizerEl.removeEventListener("pointercancel", onUp);
        const curW = parseInt(this.style.getPropertyValue("--inspector-width"), 10);
        if (Number.isFinite(curW) && curW >= 340) {
          try {
            localStorage.setItem("rgr-workbench-width", String(curW));
          } catch (_) {}
        }
      };
      resizerEl.addEventListener("pointermove", onMove);
      resizerEl.addEventListener("pointerup", onUp);
      resizerEl.addEventListener("pointercancel", onUp);
    });

    const closeSwitcherMenu = () => {
      if (!switcherMenuEl.hidden) {
        switcherMenuEl.hidden = true;
        switcherBtn.setAttribute("aria-expanded", "false");
      }
    };

    const renderSwitcherMenu = () => {
      const apps = store.apps.peek();
      const activeAppId = store.inspector.peek().appId;
      const items = [];
      if (apps.length > 0) {
        items.push(h("div", { class: "rgr-switcher-section" }, "Mini-Apps"));
        for (const app of apps) {
          items.push(
            h(
              "button",
              {
                type: "button",
                class: "rgr-switcher-item",
                role: "menuitem",
                "data-active": String(app.id === activeAppId),
                "data-rgr-action": "app:open",
                "data-rgr-params": JSON.stringify({ id: app.id }),
                onClick: () => closeSwitcherMenu(),
              },
              h("span", { class: "rgr-switcher-item-title" }, app.title || app.id),
              app.badge
                ? h(
                    "rgr-badge",
                    { "data-tone": app.badgeTone || "neutral" },
                    String(app.badge),
                  )
                : null,
            ),
          );
        }
        items.push(
          h(
            "button",
            {
              type: "button",
              class: "rgr-switcher-item rgr-switcher-item--muted",
              role: "menuitem",
              "data-rgr-action": "app:launcher",
              onClick: () => closeSwitcherMenu(),
            },
            h("span", { class: "rgr-switcher-item-title" }, "All Mini-Apps…"),
          ),
        );
      }
      items.push(h("div", { class: "rgr-switcher-section" }, "System Inspectors"));
      for (const [label, action] of [
        ["Memory", "memory:inspect"],
        ["Shell Env", "env:inspect"],
        ["RSI Extensions", "libs:inspect"],
        ["Event Bus & Schedules", "bus:inspect"],
        ["Kernel Source", "source:inspect"],
      ]) {
        items.push(
          h(
            "button",
            {
              type: "button",
              class: "rgr-switcher-item",
              role: "menuitem",
              "data-rgr-action": action,
              onClick: () => closeSwitcherMenu(),
            },
            h("span", { class: "rgr-switcher-item-title" }, label),
          ),
        );
      }
      switcherMenuEl.replaceChildren(...items);
    };

    this.listen(switcherBtn, "click", (ev) => {
      ev.stopPropagation();
      if (switcherMenuEl.hidden) {
        renderSwitcherMenu();
        switcherMenuEl.hidden = false;
        switcherBtn.setAttribute("aria-expanded", "true");
      } else {
        closeSwitcherMenu();
      }
    });
    this.listen(document, "click", (ev) => {
      if (!switcherWrap.contains(ev.target)) closeSwitcherMenu();
    });
    this.listen(inspectorExpandBtn, "click", () => toggleInspectorExpanded());
    this.listen(inspectorRefreshBtn, "click", () => {
      const appId = store.inspector.peek().appId;
      if (!appId) return;
      acp
        .call("rgr/ui/action", {
          action: "app:refresh",
          params: { id: appId },
          sessionId: store.activeSessionId.peek(),
        })
        .catch((err) => showToast(err?.message || "Refresh failed", "danger"));
    });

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

    this.listen(this, "rgr-send", (ev) => this.sendPrompt(ev.detail.text, ev.detail.attachments || []));
    this.listen(this, "rgr-upload-error", (ev) => {
      showToast(ev.detail?.message || "Attachment upload failed", "danger");
    });
    this.listen(this._transcriptWrap, "dragover", (ev) => {
      if (ev.dataTransfer?.types?.includes("Files")) {
        ev.preventDefault();
        ev.dataTransfer.dropEffect = "copy";
      }
    });
    this.listen(this._transcriptWrap, "drop", (ev) => {
      if (ev.dataTransfer?.files?.length) {
        ev.preventDefault();
        this._composer?.addFiles(ev.dataTransfer.files);
      }
    });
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
      heroModelSpan.textContent = st.modelDisplay || st.model || "deepseek-flash";
      const verPrefix = st.version ? `v${st.version} · ` : "";
      heroRuntimeSpan.textContent = `${verPrefix}mruby 4.1.1 · boot #${st.bootCount || 1}`;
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
      if (!headerTitleEl.querySelector("input")) {
        headerTitleEl.textContent = active?.title || "New Chat";
      }

      // Preserve an active inline rename input if background `rgr/sessions/updated` fires mid-edit.
      if (this._renamingSid && sessionListEl.querySelector(".rgr-session-rename-input")) {
        return;
      }

      sessionListEl.replaceChildren(
        ...list.map((sess) => {
          const isConfirming = this._confirmDeleteSid === sess.id;
          const isRenaming = this._renamingSid === sess.id;

          if (isRenaming) {
            let handled = false;
            const initialTitle = sess.title || sess.id;
            const input = h("input", {
              type: "text",
              class: "rgr-session-rename-input",
              value: initialTitle,
              maxlength: "120",
              "aria-label": "Rename session",
              onClick: (e) => e.stopPropagation(),
              onKeydown: (e) => {
                if (e.isComposing || e.keyCode === 229) return;
                if (e.key === "Enter") {
                  e.preventDefault();
                  if (handled) return;
                  handled = true;
                  this.commitRename(sess.id, input.value, initialTitle);
                } else if (e.key === "Escape") {
                  e.preventDefault();
                  if (handled) return;
                  handled = true;
                  this._cancelRename();
                }
              },
              onBlur: () => {
                if (handled) return;
                handled = true;
                this.commitRename(sess.id, input.value, initialTitle);
              },
            });
            requestAnimationFrame(() => {
              input.focus();
              input.select();
            });
            return h(
              "div",
              {
                class: "rgr-session-row",
                "data-active": String(sess.id === activeId),
                "data-renaming": "true",
              },
              h("span", { class: "rgr-session-icon rgr-session-rename-icon" }, ICON_CHAT()),
              input,
            );
          }

          const isBusy = Boolean(sess.busy);
          return h(
            "div",
            {
              class: "rgr-session-row",
              "data-active": String(sess.id === activeId),
              "data-busy": String(isBusy),
              "data-confirming": String(isConfirming),
            },
            h(
              "button",
              {
                type: "button",
                class: "rgr-session-item",
                "data-active": String(sess.id === activeId),
                title: isBusy ? `${sess.title || sess.id} (Running…)` : (sess.title || sess.id),
                onClick: () => {
                  this._clearDeleteConfirm();
                  this.dataset.mobileSidebar = "closed";
                  this.loadSession(sess.id);
                },
                onDblclick: (e) => {
                  e.preventDefault();
                  e.stopPropagation();
                  this._startRename(sess.id);
                },
              },
              h(
                "span",
                { class: "rgr-session-icon" },
                isBusy ? h("span", { class: "rgr-session-busy-dot", "aria-label": "Running" }) : ICON_CHAT(),
              ),
              h("span", { class: "rgr-session-title" }, sess.title || sess.id),
              isBusy && !isConfirming
                ? h("span", { class: "rgr-session-running-tag" }, "Running")
                : sess.messageCount && !isConfirming
                  ? h("span", { class: "rgr-session-meta" }, `${sess.messageCount}`)
                  : null,
            ),
            h(
              "div",
              { class: "rgr-session-actions" },
              !isConfirming
                ? h(
                    "button",
                    {
                      type: "button",
                      class: "rgr-session-action rgr-session-rename",
                      title: "Rename session",
                      "aria-label": "Rename session",
                      onClick: (e) => {
                        e.stopPropagation();
                        this._startRename(sess.id);
                      },
                    },
                    ICON_EDIT(),
                  )
                : null,
              h(
                "button",
                {
                  type: "button",
                  class: "rgr-session-action rgr-session-delete",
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
      this.dataset.inspectorExpanded = insp.open && insp.expanded ? "true" : "false";
      inspectorTitleEl.textContent = insp.title || "Inspector";
      inspectorSubtitleEl.textContent = insp.subtitle || "";
      inspectorSubtitleEl.hidden = !insp.subtitle;
      inspectorRefreshBtn.hidden = !insp.appId;
      inspectorExpandBtn.replaceChildren(insp.expanded ? ICON_COMPRESS() : ICON_EXPAND());
      inspectorExpandBtn.title = insp.expanded ? "Restore split view" : "Expand full width";
      inspectorExpandBtn.setAttribute(
        "aria-label",
        insp.expanded ? "Restore split view" : "Expand full width",
      );
      if (insp.open) {
        morphHtml(inspectorBodyEl, insp.html || "");
      } else {
        closeSwitcherMenu();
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
      const evSid = params.sessionId;
      const upd = params.update || {};
      if (this._unsentPrompt && evSid === this._unsentPrompt.sid) {
        this._unsentPrompt = null;
      }
      if (evSid && upd.sessionUpdate === "turn_end") {
        this._setSessionBusy(evSid, false);
      } else if (
        evSid &&
        (upd.sessionUpdate === "agent_thought_chunk" ||
          upd.sessionUpdate === "agent_message_chunk" ||
          upd.sessionUpdate === "tool_call")
      ) {
        this._setSessionBusy(evSid, true);
      }
      if (this._loadingSession) return;
      if (evSid && evSid !== store.activeSessionId.peek()) return;
      this.applyUpdate(upd);
    });

    acp.on("rgr/ws/lagged", () => {
      if (this._lagResyncTimer) return;
      this._lagResyncTimer = window.setTimeout(() => {
        this._lagResyncTimer = 0;
        const sid = store.activeSessionId.peek();
        if (sid) void this.loadSession(sid);
      }, 200);
    });

    acp.on("rgr/status/update", (st) => {
      if (st && typeof st === "object") {
        if (st.sessionId && st.sessionId !== store.activeSessionId.peek()) return;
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

  _setSessionBusy(sid, busy) {
    if (!sid) return;
    const cur = store.sessions.peek();
    const target = cur.find((s) => s.id === sid);
    if (!target || Boolean(target.busy) === Boolean(busy)) return;
    store.sessions.value = cur.map((s) => (s.id === sid ? { ...s, busy: Boolean(busy) } : s));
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

  _startRename(sid) {
    this._clearDeleteConfirm();
    this._renamingSid = sid;
    store.sessions.value = [...store.sessions.peek()];
  }

  _cancelRename() {
    if (this._renamingSid) {
      this._renamingSid = null;
      store.sessions.value = [...store.sessions.peek()];
    }
  }

  _startHeaderRename(titleEl, sessionId) {
    if (titleEl.querySelector("input")) return;
    const currentTitle = titleEl.textContent || "New Chat";
    let handled = false;
    const finish = (commit) => {
      if (handled) return;
      handled = true;
      const next = input.value;
      titleEl.textContent = commit && next.trim() ? next.trim() : currentTitle;
      if (commit) {
        this.renameSession(sessionId, next, currentTitle);
      }
    };
    const input = h("input", {
      type: "text",
      class: "rgr-header-title-input",
      value: currentTitle,
      maxlength: "120",
      "aria-label": "Rename session",
      onKeydown: (e) => {
        if (e.isComposing || e.keyCode === 229) return;
        if (e.key === "Enter") {
          e.preventDefault();
          finish(true);
        } else if (e.key === "Escape") {
          e.preventDefault();
          finish(false);
        }
      },
      onBlur: () => finish(true),
    });
    titleEl.replaceChildren(input);
    input.focus();
    input.select();
  }

  async commitRename(sessionId, rawTitle, previousTitle) {
    this._renamingSid = null;
    await this.renameSession(sessionId, rawTitle, previousTitle);
  }

  async renameSession(sessionId, rawTitle, previousTitle = "") {
    const clean = String(rawTitle || "").replace(/\s+/g, " ").trim();
    if (!sessionId || !clean || clean === String(previousTitle || "").trim()) {
      store.sessions.value = [...store.sessions.peek()];
      return;
    }
    // Optimistic update so sidebar & header respond instantly
    store.sessions.value = store.sessions.peek().map((s) =>
      s.id === sessionId ? { ...s, title: clean } : s,
    );
    try {
      await acp.call("rgr/session/rename", { sessionId, title: clean });
      await this.refreshSessions();
      showToast("Session renamed", "info");
    } catch (err) {
      await this.refreshSessions();
      showToast(err?.message || "Failed to rename session", "danger");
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
    const gen = ++this._loadGen;
    store.activeSessionId.value = sessionId;
    try {
      localStorage.setItem("rgr-active-session", sessionId);
    } catch (_) {}
    this._loadingSession = true;

    try {
      const res = await acp.call("rgr/session/replay", { sessionId, afterSeq: 0 });
      if (gen !== this._loadGen) return;

      this._currentAssistantMsg = null;
      this._transcript.replaceChildren();
      this._lastSeq = 0;

      if (res?.slots) applySlotSnapshot(res.slots);
      if (res?.apps) applyAppsManifest(res.apps);
      if (res?.status) store.status.value = { ...store.status.peek(), ...res.status };

      const events = Array.isArray(res?.events) ? res.events : [];
      for (const ev of events) {
        this.replayEvent(ev);
      }

      const isBusy = Boolean(res?.busy);
      this._setSessionBusy(sessionId, isBusy);

      if (isBusy) {
        if (this._unsentPrompt?.sid === sessionId) {
          this._unsentPrompt = null;
        }
        store.streaming.value = true;
        if (this._currentAssistantMsg) {
          this._currentAssistantMsg._isReplay = false;
        } else {
          this.ensureAssistantMessage().setPending("Resuming live turn…");
        }
      } else {
        // Detect an unclosed tail turn (e.g. server restarted mid-thinking or mid-tool).
        let lastTurnEndIdx = -1;
        for (let i = events.length - 1; i >= 0; i -= 1) {
          if (events[i]?.type === "turn_end") {
            lastTurnEndIdx = i;
            break;
          }
        }
        const tailEvents = events.slice(lastTurnEndIdx + 1);
        let lastUserIdx = -1;
        for (let i = tailEvents.length - 1; i >= 0; i -= 1) {
          if (tailEvents[i]?.type === "user_message") {
            lastUserIdx = i;
            break;
          }
        }
        const tailUserEv = lastUserIdx >= 0 ? tailEvents[lastUserIdx] : null;
        const currentTurnEvents = lastUserIdx >= 0 ? tailEvents.slice(lastUserIdx + 1) : tailEvents;
        const tailHasAssistant = currentTurnEvents.some(
          (e) =>
            e?.type === "thought_chunk" ||
            e?.type === "text_chunk" ||
            e?.type === "tool_call" ||
            e?.type === "tool_call_update",
        );
        const tailHasTools = currentTurnEvents.some((e) => e?.type === "tool_call");

        if (tailUserEv || tailHasAssistant) {
          const retryText =
            !tailHasTools && tailUserEv && (!tailUserEv.attachments || tailUserEv.attachments.length === 0)
              ? String(tailUserEv.text || "").trim()
              : "";
          const onRetry = retryText
            ? () => {
                if (store.activeSessionId.peek() !== sessionId || store.streaming.peek()) {
                  return false;
                }
                void this.sendPrompt(retryText);
                return true;
              }
            : null;
          this.ensureAssistantMessage({ replay: true }).appendInterruptedNotice(
            "Turn interrupted — agent restarted before finishing",
            onRetry,
          );
        }

        this.finalizeCurrentAssistant(true);
        store.streaming.value = false;
        if (this._unsentPrompt?.sid === sessionId) {
          const lost = this._unsentPrompt;
          this._unsentPrompt = null;
          let lastUserText = null;
          for (let i = events.length - 1; i >= 0; i -= 1) {
            if (events[i]?.type === "user_message") {
              lastUserText = String(events[i].text || "").trim();
              break;
            }
          }
          if (lost.text && lastUserText !== lost.text) {
            this._composer?.setDraft(lost.text);
            showToast("Connection dropped before message was sent — restored to input", "warn", 4500);
          }
        }
      }

      store.hasMessages.value = this._transcript.children.length > 0;
      this.scrollToBottom();
    } catch (err) {
      if (gen !== this._loadGen) return;
      showToast(err?.message || "Failed to load session", "danger");
    } finally {
      if (gen === this._loadGen) {
        this._loadingSession = false;
      }
    }
  }

  replayEvent(ev) {
    if (!ev || typeof ev !== "object") return;
    if (typeof ev.seq === "number" && ev.seq <= this._lastSeq) return;
    if (typeof ev.seq === "number") this._lastSeq = ev.seq;

    switch (ev.type) {
      case "user_message": {
        this.finalizeCurrentAssistant(true);
        const el = document.createElement("rgr-message");
        el.initUser(ev.text || "", ev.attachments || []);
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
        if (!store.streaming.peek()) store.streaming.value = true;
        this.ensureAssistantMessage().appendThought(update.content?.text || "");
        break;
      case "agent_message_chunk":
        if (!store.streaming.peek()) store.streaming.value = true;
        this.ensureAssistantMessage().appendText(update.content?.text || "");
        break;
      case "tool_call":
        if (!store.streaming.peek()) store.streaming.value = true;
        this.ensureAssistantMessage().upsertToolCall({
          toolCallId: update.toolCallId,
          title: update.title,
          kind: update.kind,
          status: update.status,
          rawInput: update.rawInput,
        });
        break;
      case "tool_call_update":
        if (!store.streaming.peek()) store.streaming.value = true;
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
      case "turn_end":
        this.finalizeCurrentAssistant();
        store.streaming.value = false;
        void this.refreshStatus();
        void this.refreshSessions();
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

  async sendPrompt(text, attachments = []) {
    const trimmed = String(text || "").trim();
    const atts = Array.isArray(attachments) ? attachments : [];
    if (!trimmed && atts.length === 0) return;
    const sid = store.activeSessionId.peek();
    if (!sid) return;

    this.finalizeCurrentAssistant();
    for (const staleRetry of this._transcript.querySelectorAll(".rgr-interrupted-retry")) {
      staleRetry.remove();
    }
    const userEl = document.createElement("rgr-message");
    userEl.initUser(trimmed, atts);
    this._transcript.appendChild(userEl);
    store.hasMessages.value = true;
    this._autoScroll = true;
    this._jumpBtn.hidden = true;
    this.scrollToBottom();

    const promptBlocks = [];
    if (trimmed) {
      promptBlocks.push({ type: "text", text: trimmed });
    }
    for (const att of atts) {
      promptBlocks.push({
        type: att.isImage ? "image" : "file",
        id: att.id,
        name: att.name,
        mimeType: att.mimeType,
        size: att.size,
        isImage: Boolean(att.isImage),
        url: att.url,
        path: att.path,
      });
    }

    const promptGen = ++this._promptGen;
    let disconnectedMidTurn = false;
    this._unsentPrompt = trimmed ? { sid, text: trimmed } : null;
    this._setSessionBusy(sid, true);
    store.streaming.value = true;
    this.ensureAssistantMessage().setPending(
      atts.length > 0 ? "Preparing attachments & thinking…" : "Thinking…",
    );
    this.scrollToBottom();
    try {
      await acp.call("session/prompt", {
        sessionId: sid,
        prompt: promptBlocks,
      });
      if (this._unsentPrompt?.sid === sid) {
        this._unsentPrompt = null;
      }
    } catch (err) {
      const isSameSession = store.activeSessionId.peek() === sid;
      if (err?.code === "WS_DISCONNECTED") {
        disconnectedMidTurn = true;
        if (isSameSession) {
          this.ensureAssistantMessage().setPending("Connection lost — reconnecting to live turn…");
          showToast("Connection interrupted — reconnecting…", "warn", 3000);
        }
      } else {
        if (this._unsentPrompt?.sid === sid) {
          this._unsentPrompt = null;
        }
        if (isSameSession) {
          this.ensureAssistantMessage().appendText(`\n\n**[Error]** ${err?.message || String(err)}`);
        }
      }
    } finally {
      if (!disconnectedMidTurn) {
        this._setSessionBusy(sid, false);
      }
      const isSameSession = store.activeSessionId.peek() === sid;
      if (!disconnectedMidTurn && promptGen === this._promptGen && isSameSession) {
        this.finalizeCurrentAssistant();
        store.streaming.value = false;
        await this.refreshStatus();
        await this.refreshSessions();
      }
    }
  }
}

registerComponents();
if (!customElements.get("rgr-app")) {
  customElements.define("rgr-app", RgrApp);
}
