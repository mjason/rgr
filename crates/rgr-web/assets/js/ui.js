// Ruby-to-Browser UI bridge (`window.RgrUI`), `data-rgr-action` delegation,
// DOM-morphed slot renderer, toast manager, and isolated optional JS plugin loader.

import { acp } from "rgr/acp";
import { h, morphHtml, sanitizeHtmlToFragment } from "rgr/element";
import { store } from "rgr/store";

const customToolRenderers = new Map();
const loadedPlugins = new Map(); // file -> { version, mod, controller, cleanups }
let loadedCustomCssVersion = null;
let initialPluginsLoaded = false;
let pluginLoadChain = Promise.resolve();
const localSlotItems = {
  header: new Map(),
  sidebar: new Map(),
  sidebar_footer: new Map(),
  composer_top: new Map(),
};

function sortItems(items) {
  return [...items].sort((a, b) => (a.order ?? 100) - (b.order ?? 100) || String(a.id).localeCompare(String(b.id)));
}

export function applySlotSnapshot(snapshot) {
  if (!snapshot || typeof snapshot !== "object") return;
  const next = { header: [], sidebar: [], sidebar_footer: [], composer_top: [] };
  for (const area of ["header", "sidebar", "sidebar_footer", "composer_top"]) {
    const serverItems = Array.isArray(snapshot[area]) ? snapshot[area] : [];
    const merged = new Map();
    for (const item of serverItems) merged.set(String(item.id), item);
    for (const [id, item] of localSlotItems[area]) merged.set(id, item);
    next[area] = sortItems(merged.values());
  }
  store.slots.value = next;
}

export function upsertSlotItem(item) {
  if (!item || !item.area || !item.id) return;
  const area = String(item.area);
  const current = store.slots.peek();
  const list = Array.isArray(current[area]) ? [...current[area]] : [];
  const idx = list.findIndex((x) => String(x.id) === String(item.id));
  if (idx >= 0) {
    list[idx] = item;
  } else {
    list.push(item);
  }
  store.slots.value = { ...current, [area]: sortItems(list) };
}

export function removeSlotItem(area, id) {
  const current = store.slots.peek();
  const list = Array.isArray(current[area]) ? current[area] : [];
  store.slots.value = {
    ...current,
    [area]: list.filter((x) => String(x.id) !== String(id)),
  };
}

export function showToast(message, level = "info", durationMs = 3600) {
  const layer = document.getElementById("rgr-toast-layer");
  if (!layer) return;
  const el = h("div", { class: "rgr-toast", "data-level": level }, String(message));
  layer.appendChild(el);
  window.setTimeout(() => {
    el.style.opacity = "0";
    el.style.transition = "opacity 160ms ease";
    window.setTimeout(() => el.remove(), 180);
  }, durationMs);
}

export function applyAppsManifest(apps) {
  if (!Array.isArray(apps)) return;
  store.apps.value = apps;
}

export function openInspector(title, html, opts = {}) {
  const cur = store.inspector.peek();
  store.inspector.value = {
    open: true,
    expanded: opts.expanded !== undefined ? Boolean(opts.expanded) : Boolean(cur.expanded),
    title: String(title || "Inspector"),
    subtitle: String(opts.subtitle || ""),
    appId: opts.appId ? String(opts.appId) : null,
    html: String(html || ""),
  };
}

export function toggleInspectorExpanded() {
  const cur = store.inspector.peek();
  if (!cur.open) return;
  store.inspector.value = { ...cur, expanded: !cur.expanded };
}

export function closeInspector() {
  const cur = store.inspector.peek();
  if (!cur.open) return;
  store.inspector.value = { ...cur, open: false, expanded: false, appId: null };
  try {
    acp.notify("rgr/ui/inspector_closed", {});
  } catch (_) {}
}

export function applyTurboStream(op) {
  if (!op || typeof op !== "object") return false;
  const action = String(op.action || "morph").toLowerCase();
  const rawTarget = String(op.target || "").trim();
  if (!rawTarget) return false;

  const targetId = rawTarget.startsWith("#") ? rawTarget.slice(1) : rawTarget;
  const el = document.getElementById(targetId);
  if (!el) return false;

  const html = String(op.html || "");
  switch (action) {
    case "morph":
      morphHtml(el, html);
      return true;
    case "update":
      el.replaceChildren(sanitizeHtmlToFragment(html));
      return true;
    case "replace": {
      const frag = sanitizeHtmlToFragment(html);
      el.replaceWith(frag);
      return true;
    }
    case "append":
      el.appendChild(sanitizeHtmlToFragment(html));
      return true;
    case "prepend":
      el.prepend(sanitizeHtmlToFragment(html));
      return true;
    case "before":
      el.before(sanitizeHtmlToFragment(html));
      return true;
    case "after":
      el.after(sanitizeHtmlToFragment(html));
      return true;
    case "remove":
      el.remove();
      return true;
    default:
      return false;
  }
}

export function renderSlotArea(container, items) {
  const html = (items || [])
    .map((item) => `<div class="rgr-slot-entry" data-key="slot-${item.area}-${item.id}">${item.html || ""}</div>`)
    .join("");
  morphHtml(container, html);
}

export function getCustomToolRenderer(toolName) {
  return customToolRenderers.get(toolName) || null;
}

async function dispatchRubyAction(actionName, params, busyEl) {
  if (busyEl) {
    busyEl.setAttribute("aria-busy", "true");
    if ("disabled" in busyEl) busyEl.disabled = true;
  }
  try {
    const res = await acp.call("rgr/ui/action", {
      action: actionName,
      params: params || {},
      sessionId: store.activeSessionId.peek(),
    });
    if (res && res.ok === false && res.error) {
      showToast(res.error, "danger");
    }
    return res;
  } catch (err) {
    showToast(err?.message || "UI action failed", "danger");
    return { ok: false, error: String(err) };
  } finally {
    if (busyEl) {
      busyEl.removeAttribute("aria-busy");
      if ("disabled" in busyEl) busyEl.disabled = false;
    }
  }
}

export function initUiBridge(sendPromptFn) {
  // ACP push notifications from Ruby `Rgr::UI::Surface`
  acp.on("rgr/ui/slot", (item) => upsertSlotItem(item));
  acp.on("rgr/ui/slot_remove", (p) => removeSlotItem(p.area, p.id));
  acp.on("rgr/ui/apps", (p) => applyAppsManifest(p?.apps));
  acp.on("rgr/ui/toast", (p) => showToast(p.message, p.level || "info"));
  acp.on("rgr/ui/stream", (p) => {
    if (Array.isArray(p?.ops)) {
      for (const op of p.ops) applyTurboStream(op);
    } else {
      applyTurboStream(p);
    }
  });
  acp.on("rgr/ui/reload_plugins", async (p) => {
    const { reloaded } = await loadOptionalPlugins({ forceReload: Boolean(p?.force) });
    if (reloaded.length === 0) return;
    const hasJsReload = reloaded.some((name) => name !== "custom.css");
    if (hasJsReload) {
      const openAppId = store.inspector.peek().open ? store.inspector.peek().appId : null;
      if (openAppId) {
        dispatchRubyAction("app:open", { id: openAppId }, null);
      }
    }
    showToast(`Hot-reloaded ${reloaded.join(", ")}`, "info", 2400);
  });
  acp.on("rgr/ui/sync", async (p) => {
    if (p?.slots) applySlotSnapshot(p.slots);
    if (p?.apps) applyAppsManifest(p.apps);
    if (p?.status && typeof p.status === "object") {
      store.status.value = { ...store.status.peek(), ...p.status };
    }
    const { reloaded } = await loadOptionalPlugins();
    const openAppId = store.inspector.peek().open ? store.inspector.peek().appId : null;
    if (openAppId && Array.isArray(p?.apps) && p.apps.some((a) => a.id === openAppId)) {
      dispatchRubyAction("app:open", { id: openAppId }, null);
    }
    if (p?.rebooted) {
      const bootLabel = p?.status?.bootCount ? `boot #${p.status.bootCount}` : "reloaded";
      const extra = reloaded.length > 0 ? ` · hot-reloaded ${reloaded.join(", ")}` : "";
      showToast(`Agent ${bootLabel}${extra}`, "info");
    }
  });
  acp.on("rgr/ui/inspector", (p) => {
    if (p.open === false) {
      closeInspector();
    } else {
      openInspector(p.title || "Inspector", p.html || "", {
        appId: p.appId || null,
        subtitle: p.subtitle || "",
      });
    }
  });

  // Delegated click handler for Ruby-generated `[data-rgr-action]` buttons
  document.addEventListener("click", (ev) => {
    const trigger = ev.target?.closest?.("[data-rgr-action]");
    if (!trigger || trigger.tagName === "FORM") return;
    if (trigger.getAttribute("type") === "submit" && trigger.closest("form[data-rgr-action]")) return;
    ev.preventDefault();
    const action = trigger.getAttribute("data-rgr-action");
    let params = {};
    const rawParams = trigger.getAttribute("data-rgr-params");
    if (rawParams) {
      try {
        params = JSON.parse(rawParams);
      } catch {
        params = { raw: rawParams };
      }
    }
    dispatchRubyAction(action, params, trigger);
  });

  // Delegated form submit handler for Ruby-generated `<form data-rgr-action="...">`
  document.addEventListener("submit", (ev) => {
    const form = ev.target?.closest?.("form[data-rgr-action]");
    if (!form) return;
    ev.preventDefault();
    const submitter = ev.submitter || form.querySelector('button[type="submit"], input[type="submit"]');
    const action = submitter?.getAttribute?.("data-rgr-action") || form.getAttribute("data-rgr-action");
    const data = {};
    for (const [k, v] of new FormData(form).entries()) {
      data[k] = typeof v === "string" ? v : v.name;
    }
    dispatchRubyAction(action, data, submitter);
  });

  // Global escape hatch for optional `.rgr/web/plugins/*.js` modules
  window.RgrUI = {
    store,
    acp,
    toast: showToast,
    openInspector,
    closeInspector,
    toggleInspectorExpanded,
    applyStream: applyTurboStream,
    reloadPlugins: loadOptionalPlugins,
    sendPrompt: sendPromptFn,
    registerSlot(area, { id, title, order = 100, html }) {
      const item = { id: String(id), area: String(area), title: title || id, order, html: String(html || "") };
      if (localSlotItems[area]) localSlotItems[area].set(item.id, item);
      upsertSlotItem(item);
    },
    registerToolRenderer(toolName, renderFn) {
      customToolRenderers.set(String(toolName), renderFn);
    },
  };
}

function reloadCustomCss(version) {
  if (!version) return false;
  if (loadedCustomCssVersion === version) return false;
  const hadPrev = loadedCustomCssVersion !== null;
  loadedCustomCssVersion = version;
  if (!hadPrev) return false;

  const existing = document.querySelector('link[rel="stylesheet"][href^="/custom.css"]');
  const nextLink = document.createElement("link");
  nextLink.rel = "stylesheet";
  nextLink.href = `/custom.css?v=${encodeURIComponent(version)}`;
  nextLink.onload = () => {
    if (existing && existing.parentNode) existing.remove();
  };
  document.head.appendChild(nextLink);
  return true;
}

function createPluginContext(controller, cleanups) {
  const base = window.RgrUI || {};
  const ctx = Object.create(base);
  ctx.signal = controller.signal;
  ctx.onCleanup = (fn) => {
    if (typeof fn === "function") cleanups.push(fn);
  };
  ctx.observe = (target, options, callback) => {
    const obs = new MutationObserver(callback);
    obs.observe(target, options);
    cleanups.push(() => obs.disconnect());
    return obs;
  };
  ctx.listen = (target, type, handler, options) => {
    const opts = typeof options === "boolean" ? { capture: options } : { ...(options || {}) };
    opts.signal = controller.signal;
    target.addEventListener(type, handler, opts);
  };
  return ctx;
}

async function teardownPlugin(entry) {
  if (!entry) return;
  try {
    entry.controller?.abort();
  } catch (err) {
    console.warn("[rgr/plugin] abort error:", err);
  }
  const cleanups = Array.isArray(entry.cleanups) ? entry.cleanups : [];
  for (let i = cleanups.length - 1; i >= 0; i -= 1) {
    try {
      await cleanups[i]();
    } catch (err) {
      console.warn("[rgr/plugin] cleanup error:", err);
    }
  }
  try {
    if (typeof entry.mod?.teardown === "function") await entry.mod.teardown();
  } catch (err) {
    console.warn("[rgr/plugin] teardown error:", err);
  }
}

async function loadOptionalPluginsImpl({ forceReload = false } = {}) {
  const reloaded = [];
  const wasInitialized = initialPluginsLoaded;
  try {
    const resp = await fetch("/api/plugins", { cache: "no-store" });
    if (!resp.ok) return { reloaded };
    const data = await resp.json();

    if (reloadCustomCss(data?.customCssVersion || null)) {
      reloaded.push("custom.css");
    }

    const entries = Array.isArray(data?.entries)
      ? data.entries
      : (Array.isArray(data?.plugins) ? data.plugins : []).map((file) => ({ file, version: "0" }));
    const activeFiles = new Set(entries.map((e) => e.file));

    // Clean up removed plugins
    for (const [file, prev] of Array.from(loadedPlugins.entries())) {
      if (!activeFiles.has(file)) {
        await teardownPlugin(prev);
        loadedPlugins.delete(file);
        if (wasInitialized) reloaded.push(file);
      }
    }

    const prevErrs = store.pluginErrors.peek();
    const errsByFile = new Map(prevErrs.filter((e) => activeFiles.has(e.file)).map((e) => [e.file, e]));

    for (const { file, version } of entries) {
      const prev = loadedPlugins.get(file);
      if (prev && prev.version === version && !forceReload) {
        continue;
      }
      if (prev) {
        await teardownPlugin(prev);
        loadedPlugins.delete(file);
      }
      const cacheKey = forceReload ? `${version}-${Date.now()}` : version;
      const controller = new AbortController();
      const cleanups = [];
      try {
        const mod = await import(`/plugins/${encodeURIComponent(file)}?v=${encodeURIComponent(cacheKey)}`);
        if (typeof mod.register === "function") {
          const ret = await mod.register(createPluginContext(controller, cleanups));
          if (typeof ret === "function") cleanups.push(ret);
        }
        loadedPlugins.set(file, { version, mod, controller, cleanups });
        errsByFile.delete(file);
        if (prev || wasInitialized) reloaded.push(file);
      } catch (err) {
        console.error(`[rgr/plugin] failed to load ${file}:`, err);
        controller.abort();
        errsByFile.set(file, { file, message: err?.message || String(err) });
      }
    }

    const nextErrs = Array.from(errsByFile.values());
    const errsChanged =
      nextErrs.length !== prevErrs.length ||
      nextErrs.some((e, i) => prevErrs[i]?.file !== e.file || prevErrs[i]?.message !== e.message);
    if (errsChanged) {
      store.pluginErrors.value = nextErrs;
    }
    initialPluginsLoaded = true;
    if (reloaded.length > 0) {
      window.dispatchEvent(new CustomEvent("rgr:plugins-reloaded", { detail: { reloaded } }));
    }
  } catch (_) {
    // Non-fatal: optional plugins manifest unavailable
  }
  return { reloaded };
}

export function loadOptionalPlugins(opts = {}) {
  const run = pluginLoadChain.then(() => loadOptionalPluginsImpl(opts));
  pluginLoadChain = run.catch(() => {});
  return run;
}
