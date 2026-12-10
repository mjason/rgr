// Base Light DOM Web Component (`RgrElement`), XSS-safe DOM helper `h()`,
// HTML sanitizer, and lightweight DOM Morpher preserving focus & <details open>.

import { effect } from "rgr/store";

export function h(tag, attrs = null, ...children) {
  const el = document.createElement(tag);
  if (attrs) {
    for (const [key, val] of Object.entries(attrs)) {
      if (val == null || val === false) continue;
      if (key.startsWith("on") && typeof val === "function") {
        el.addEventListener(key.slice(2).toLowerCase(), val);
      } else if (key === "class") {
        el.className = String(val);
      } else if (key === "dataset" && typeof val === "object") {
        for (const [dk, dv] of Object.entries(val)) {
          if (dv != null) el.dataset[dk] = String(dv);
        }
      } else if (val === true) {
        el.setAttribute(key, "");
      } else {
        el.setAttribute(key, String(val));
      }
    }
  }
  appendChildren(el, children);
  return el;
}

function appendChildren(parent, list) {
  for (const child of list) {
    if (child == null || child === false || child === true) continue;
    if (Array.isArray(child)) {
      appendChildren(parent, child);
    } else if (child instanceof Node) {
      parent.appendChild(child);
    } else {
      parent.appendChild(document.createTextNode(String(child)));
    }
  }
}

export class RgrElement extends HTMLElement {
  constructor() {
    super();
    this._cleanups = [];
    this._mounted = false;
  }

  connectedCallback() {
    if (this._mounted) return;
    this._mounted = true;
    try {
      this.mount();
    } catch (err) {
      this.renderBoundaryError(err);
    }
  }

  disconnectedCallback() {
    this._mounted = false;
    for (const fn of this._cleanups) {
      try {
        fn();
      } catch (_) {}
    }
    this._cleanups.length = 0;
  }

  mount() {}

  watch(fn) {
    const dispose = effect(() => {
      try {
        fn();
      } catch (err) {
        this.renderBoundaryError(err);
      }
    });
    this._cleanups.push(dispose);
    return dispose;
  }

  listen(target, eventName, handler, options) {
    target.addEventListener(eventName, handler, options);
    const off = () => target.removeEventListener(eventName, handler, options);
    this._cleanups.push(off);
    return off;
  }

  renderBoundaryError(err) {
    console.error(`[rgr] component error in <${this.tagName.toLowerCase()}>:`, err);
    this.replaceChildren(
      h("div", { class: "rgr-alert" }, `Component error: ${err?.message || String(err)}`),
    );
  }
}

// Defense-in-depth sanitizer for HTML fragments pushed from Ruby (`Rgr::UI::Helper`).
const FORBIDDEN_TAGS = new Set([
  "script",
  "iframe",
  "object",
  "embed",
  "link",
  "meta",
  "style",
  "base",
  "applet",
]);

function sanitizeNode(node) {
  if (node.nodeType === Node.ELEMENT_NODE) {
    const tag = node.tagName.toLowerCase();
    if (FORBIDDEN_TAGS.has(tag)) {
      node.remove();
      return;
    }
    for (const attr of Array.from(node.attributes)) {
      const name = attr.name.toLowerCase();
      const val = attr.value.trim().toLowerCase();
      if (name.startsWith("on")) {
        node.removeAttribute(attr.name);
        continue;
      }
      if ((name === "href" || name === "src" || name === "action") && (val.startsWith("javascript:") || val.startsWith("vbscript:") || val.startsWith("data:text/html"))) {
        node.removeAttribute(attr.name);
      }
    }
  }
  for (const child of Array.from(node.childNodes)) {
    sanitizeNode(child);
  }
}

export function sanitizeHtmlToFragment(html) {
  const tpl = document.createElement("template");
  tpl.innerHTML = String(html || "");
  for (const child of Array.from(tpl.content.childNodes)) {
    sanitizeNode(child);
  }
  return tpl.content;
}

// Lightweight DOM morpher preserving user focus and `<details open>` state.
function nodeKey(node) {
  if (node.nodeType !== Node.ELEMENT_NODE) return null;
  return node.getAttribute("data-key") || node.getAttribute("id") || null;
}

function morphAttributes(oldEl, newEl) {
  const isDetails = oldEl.tagName === "DETAILS";
  for (const attr of Array.from(oldEl.attributes)) {
    if (isDetails && attr.name === "open") continue;
    if (!newEl.hasAttribute(attr.name)) {
      oldEl.removeAttribute(attr.name);
    }
  }
  for (const attr of Array.from(newEl.attributes)) {
    if (isDetails && attr.name === "open") continue;
    if (oldEl.getAttribute(attr.name) !== attr.value) {
      oldEl.setAttribute(attr.name, attr.value);
    }
  }
  if (oldEl.tagName === "INPUT" && document.activeElement !== oldEl) {
    if (oldEl.type === "checkbox" || oldEl.type === "radio") {
      oldEl.checked = newEl.hasAttribute("checked");
    } else if (newEl.hasAttribute("value")) {
      oldEl.value = newEl.getAttribute("value") || "";
    }
  }
}

function morphElement(oldEl, newEl) {
  morphAttributes(oldEl, newEl);
  // Don't clobber live input/textarea values while focused
  if (oldEl.tagName === "TEXTAREA" && document.activeElement === oldEl) return;
  morphChildren(oldEl, newEl);
}

function morphChildren(oldParent, newParent) {
  const oldKeyed = new Map();
  for (const child of Array.from(oldParent.childNodes)) {
    const k = nodeKey(child);
    if (k) oldKeyed.set(k, child);
  }

  const newChildren = Array.from(newParent.childNodes);
  let oldCursor = oldParent.firstChild;

  for (const newChild of newChildren) {
    const k = nodeKey(newChild);
    let matched = null;

    if (k && oldKeyed.has(k)) {
      matched = oldKeyed.get(k);
    } else if (
      oldCursor &&
      oldCursor.nodeType === newChild.nodeType &&
      (oldCursor.nodeType !== Node.ELEMENT_NODE ||
        (oldCursor.tagName === newChild.tagName && !nodeKey(oldCursor)))
    ) {
      matched = oldCursor;
    }

    if (matched) {
      if (matched === oldCursor) {
        oldCursor = oldCursor.nextSibling;
      } else {
        oldParent.insertBefore(matched, oldCursor);
      }
      if (matched.nodeType === Node.TEXT_NODE) {
        if (matched.nodeValue !== newChild.nodeValue) {
          matched.nodeValue = newChild.nodeValue;
        }
      } else if (matched.nodeType === Node.ELEMENT_NODE) {
        morphElement(matched, newChild);
      }
    } else {
      oldParent.insertBefore(newChild, oldCursor);
    }
  }

  while (oldCursor) {
    const next = oldCursor.nextSibling;
    oldParent.removeChild(oldCursor);
    oldCursor = next;
  }
}

export function morphHtml(container, html) {
  const frag = sanitizeHtmlToFragment(html);
  const wrapper = document.createElement("div");
  wrapper.appendChild(frag);
  morphChildren(container, wrapper);
}
