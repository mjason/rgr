// Ruby-to-Browser UI bridge (`window.RgrUI`), `data-rgr-action` delegation,
// DOM-morphed slot renderer, toast manager, and isolated optional JS plugin loader.

import { acp } from "rgr/acp";
import { h, morphHtml } from "rgr/element";
import { store } from "rgr/store";

const customToolRenderers = new Map();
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

export function openInspector(title, html) {
  store.inspector.value = {
    open: true,
    title: String(title || "Inspector"),
    html: String(html || ""),
  };
}

export function closeInspector() {
  const cur = store.inspector.peek();
  if (!cur.open) return;
  store.inspector.value = { ...cur, open: false };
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
  acp.on("rgr/ui/toast", (p) => showToast(p.message, p.level || "info"));
  acp.on("rgr/ui/inspector", (p) => {
    if (p.open === false) {
      closeInspector();
    } else {
      openInspector(p.title || "Inspector", p.html || "");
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
    const action = form.getAttribute("data-rgr-action");
    const data = {};
    for (const [k, v] of new FormData(form).entries()) {
      data[k] = typeof v === "string" ? v : v.name;
    }
    const submitBtn = form.querySelector('button[type="submit"], input[type="submit"]');
    dispatchRubyAction(action, data, submitBtn);
  });

  // Global escape hatch for optional `.rgr/web/plugins/*.js` modules
  window.RgrUI = {
    store,
    acp,
    toast: showToast,
    openInspector,
    closeInspector,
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

export async function loadOptionalPlugins() {
  try {
    const resp = await fetch("/api/plugins", { cache: "no-store" });
    if (!resp.ok) return;
    const data = await resp.json();
    const files = Array.isArray(data?.plugins) ? data.plugins : [];
    for (const file of files) {
      try {
        const mod = await import(`/plugins/${encodeURIComponent(file)}`);
        if (typeof mod.register === "function") {
          await mod.register(window.RgrUI);
        }
      } catch (err) {
        console.error(`[rgr/plugin] failed to load ${file}:`, err);
        store.pluginErrors.value = [
          ...store.pluginErrors.peek(),
          { file, message: err?.message || String(err) },
        ];
      }
    }
  } catch (_) {
    // Non-fatal: optional plugins manifest unavailable
  }
}
