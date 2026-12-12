// Built-in Light DOM Web Components styled after DeepSeek Harness (dsh).

import { RgrElement, h, morphHtml } from "rgr/element";
import { renderMarkdown } from "rgr/markdown";
import { store } from "rgr/store";
import { highlightCode } from "rgr/syntax";
import { getCustomToolRenderer } from "rgr/ui";

function svgIcon(pathD, extraAttrs = {}) {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  for (const [k, v] of Object.entries(extraAttrs)) svg.setAttribute(k, String(v));
  const paths = Array.isArray(pathD) ? pathD : [pathD];
  for (const d of paths) {
    const p = document.createElementNS(ns, "path");
    p.setAttribute("d", d);
    svg.appendChild(p);
  }
  return svg;
}

const CHEVRON_SVG = () => svgIcon("M9 6l6 6-6 6", { class: "rgr-row-chevron" });
const SPARK_SVG = () =>
  svgIcon("M12 3l1.9 5.3L19 10l-5.1 1.7L12 17l-1.9-5.3L5 10l5.1-1.7L12 3z");
const COPY_SVG = () =>
  svgIcon([
    "M9 9h10a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H9a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2z",
    "M5 15H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h8a2 2 0 0 1 2 2v1",
  ]);
const CHECK_SVG = () => svgIcon("M20 6L9 17l-5-5");
const SEND_SVG = () => svgIcon(["M12 19V5", "M5 12l7-7 7 7"]);
const STOP_SVG = () => {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  const rect = document.createElementNS(ns, "rect");
  rect.setAttribute("x", "6");
  rect.setAttribute("y", "6");
  rect.setAttribute("width", "12");
  rect.setAttribute("height", "12");
  rect.setAttribute("rx", "2");
  rect.setAttribute("fill", "currentColor");
  rect.setAttribute("stroke", "none");
  svg.appendChild(rect);
  return svg;
};

async function copyText(text) {
  try {
    if (navigator.clipboard && window.isSecureContext) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {}
  try {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    const ok = document.execCommand("copy");
    ta.remove();
    return ok;
  } catch {
    return false;
  }
}

// <rgr-code data-lang="ruby"><pre><code>...</code></pre></rgr-code>
export class RgrCode extends RgrElement {
  mount() {
    if (this.querySelector(".rgr-code-banner")) return;
    let pre = this.querySelector("pre");
    let codeEl = this.querySelector("code");
    const rawText = codeEl ? codeEl.textContent || "" : pre ? pre.textContent || "" : this.textContent || "";
    const lang = this.getAttribute("data-lang") || "text";
    const lineCount = rawText ? rawText.split("\n").length : 0;

    if (!pre) {
      codeEl = h("code");
      pre = h("pre", null, codeEl);
      this.replaceChildren(pre);
    } else if (!codeEl) {
      codeEl = h("code");
      pre.replaceChildren(codeEl);
    }

    codeEl.innerHTML = highlightCode(rawText, lang);

    const copyLabel = h("span", null, "Copy");
    const copyBtn = h("button", { type: "button", class: "rgr-code-copy" }, COPY_SVG(), copyLabel);
    copyBtn.addEventListener("click", async () => {
      const ok = await copyText(rawText);
      copyBtn.dataset.copied = String(ok);
      copyBtn.replaceChildren(ok ? CHECK_SVG() : COPY_SVG(), h("span", null, ok ? "Copied" : "Failed"));
      window.setTimeout(() => {
        delete copyBtn.dataset.copied;
        copyBtn.replaceChildren(COPY_SVG(), h("span", null, "Copy"));
      }, 1400);
    });

    const banner = h(
      "div",
      { class: "rgr-code-banner" },
      h(
        "span",
        { class: "rgr-code-lang-wrap" },
        h("span", { class: "rgr-code-lang" }, lang),
        lineCount > 1 ? h("span", { class: "rgr-code-lines" }, `${lineCount} lines`) : null,
      ),
      copyBtn,
    );
    this.insertBefore(banner, pre);
  }
}

// <rgr-markdown>: rAF-throttled Markdown renderer (O(1) active block updates)
export class RgrMarkdown extends RgrElement {
  constructor() {
    super();
    this._source = "";
    this._raf = 0;
  }

  mount() {
    if (this.getAttribute("data-source") === "text") {
      this._source = this.textContent || "";
      this.renderNow();
    } else if (this._source) {
      this.renderNow();
    }
  }

  getMarkdown() {
    return this._source;
  }

  setMarkdown(md, immediate = false) {
    this._source = String(md || "");
    if (immediate) {
      if (this._raf) {
        cancelAnimationFrame(this._raf);
        this._raf = 0;
      }
      this.renderNow();
      return;
    }
    if (!this._raf) {
      this._raf = requestAnimationFrame(() => {
        this._raf = 0;
        this.renderNow();
      });
    }
  }

  appendMarkdown(chunk) {
    this.setMarkdown(this._source + String(chunk || ""), false);
  }

  renderNow() {
    this.innerHTML = renderMarkdown(this._source);
  }
}

// <rgr-thought-block>: dsh 26px quiet disclosure row with shimmer + preserved <details open>
export class RgrThoughtBlock extends RgrElement {
  constructor() {
    super();
    this._text = "";
    this._streaming = false;
    this._startedAt = Date.now();
    this._detailsEl = null;
    this._titleEl = null;
    this._summaryEl = null;
    this._bodyEl = null;
  }

  mount() {
    if (this._detailsEl) return;
    this._titleEl = h("span", { class: "rgr-row-title" }, "Thinking");
    this._summaryEl = h("span", { class: "rgr-row-summary" }, "");
    this._bodyEl = h("div", { class: "rgr-thought-body" }, "");

    const summary = h(
      "summary",
      null,
      h("span", { class: "rgr-row-icon" }, SPARK_SVG()),
      this._titleEl,
      h("span", { class: "rgr-row-dot" }),
      this._summaryEl,
      CHEVRON_SVG(),
    );

    this._detailsEl = h("details", { class: "rgr-disclosure" }, summary, this._bodyEl);
    this.replaceChildren(this._detailsEl);
    this._sync();
  }

  setState({ text = "", streaming = false, durationSec = null }) {
    this._text = String(text);
    this._streaming = Boolean(streaming);
    this._durationSec = durationSec;
    this._sync();
  }

  appendChunk(chunk) {
    this._text += String(chunk || "");
    this._streaming = true;
    this._sync();
  }

  getPreview(maxLen = 96) {
    const clean = this._text.trim().replace(/\s+/g, " ");
    if (!clean) return "";
    return clean.length > maxLen ? `…${clean.slice(-(maxLen - 1)).trimStart()}` : clean;
  }

  finish(isReplay = false) {
    if (!this._streaming) return;
    this._streaming = false;
    const elapsedMs = Date.now() - this._startedAt;
    this._durationSec = isReplay || elapsedMs < 400 ? null : Math.max(1, Math.round(elapsedMs / 1000));
    this._sync();
  }

  _sync() {
    if (!this._detailsEl) return;
    const title = this._streaming
      ? "Thinking"
      : this._durationSec
        ? `Thought for ${this._durationSec}s`
        : "Thought";
    this._titleEl.textContent = title;
    this._titleEl.dataset.streaming = String(this._streaming);

    this._summaryEl.textContent = this.getPreview(120);
    this._summaryEl.dataset.streaming = String(this._streaming);
    this._bodyEl.textContent = this._text;
  }
}

// <rgr-tool-card>: dsh 26px disclosure row with pill, mono preview, status tag & syntax-highlighted input
export class RgrToolCard extends RgrElement {
  constructor() {
    super();
    this._data = {
      id: "",
      title: "code_eval",
      kind: "execute",
      status: "in_progress",
      rawInput: null,
      rawOutput: null,
    };
    this._dotEl = null;
    this._titleEl = null;
    this._summaryEl = null;
    this._statusEl = null;
    this._bodyEl = null;
  }

  mount() {
    if (this._dotEl) return;
    this._dotEl = h("span", { class: "rgr-tool-status-dot", "data-status": this._data.status });
    this._titleEl = h("span", { class: "rgr-tool-name-pill" }, "code_eval");
    this._summaryEl = h("span", { class: "rgr-row-summary rgr-row-summary--mono" }, "");
    this._statusEl = h("span", { class: "rgr-tool-status-tag", "data-status": this._data.status }, "Running");
    this._bodyEl = h("div", { class: "rgr-tool-body" });

    const summary = h(
      "summary",
      null,
      h("span", { class: "rgr-row-icon" }, this._dotEl),
      this._titleEl,
      h("span", { class: "rgr-row-dot" }),
      this._summaryEl,
      this._statusEl,
      CHEVRON_SVG(),
    );

    const details = h("details", { class: "rgr-disclosure" }, summary, this._bodyEl);
    this.replaceChildren(details);
    this._sync();
  }

  updateTool(patch) {
    this._data = { ...this._data, ...patch };
    this._sync();
  }

  _sync() {
    if (!this._dotEl) return;
    const { title, status, rawInput, rawOutput } = this._data;
    const st = status || "completed";
    this._dotEl.dataset.status = st;
    this._statusEl.dataset.status = st;
    this._statusEl.textContent = st === "in_progress" ? "Running" : st === "failed" ? "Failed" : "Done";

    const fullTitle = String(title || "code_eval");
    const colonIdx = fullTitle.indexOf(":");
    const name = colonIdx > 0 ? fullTitle.slice(0, colonIdx).trim() : fullTitle;
    const preview = colonIdx > 0 ? fullTitle.slice(colonIdx + 1).trim() : "";

    this._titleEl.textContent = name;
    this._summaryEl.textContent = preview || (st === "in_progress" ? "Evaluating Ruby..." : "Completed");

    const customRenderer = getCustomToolRenderer(name);
    if (customRenderer) {
      this._bodyEl.replaceChildren();
      try {
        customRenderer(this._bodyEl, this._data);
        return;
      } catch (err) {
        console.error("[rgr/tool-card] custom renderer error:", err);
      }
    }

    const children = [];
    if (rawInput && typeof rawInput === "object" && rawInput.code) {
      children.push(
        h("rgr-code", { "data-lang": "ruby" }, h("pre", null, h("code", null, String(rawInput.code)))),
      );
    } else if (rawInput != null) {
      children.push(
        h("rgr-code", { "data-lang": "json" }, h("pre", null, h("code", null, JSON.stringify(rawInput, null, 2)))),
      );
    }

    if (rawOutput != null && String(rawOutput).length > 0) {
      children.push(
        h(
          "div",
          { class: "rgr-tool-output-wrap", "data-status": st },
          h("div", { class: "rgr-tool-output-head" }, st === "failed" ? "error" : "output"),
          h("pre", { class: "rgr-tool-output" }, String(rawOutput)),
        ),
      );
    }
    this._bodyEl.replaceChildren(...children);
  }
}

export class RgrCompactionRow extends RgrElement {
  mount() {
    if (!this.textContent.trim()) {
      this.textContent = "Context compacted";
    }
  }
}

export class RgrUiCard extends RgrElement {
  setHtml(html) {
    morphHtml(this, html);
  }
}

// <rgr-message>: Keyed turn container with collapsible work trace + incremental O(1) append
export class RgrMessage extends RgrElement {
  constructor() {
    super();
    this._blocksEl = null;
    this._actionsEl = null;
    this._activeThought = null;
    this._activeText = null;
    this._toolMap = new Map();
    this._toolStatuses = new Map();
    this._textBlocks = [];
    this._finalTextBlocks = [];
    this._firstThought = null;
    this._thoughtCount = 0;
    this._toolCount = 0;
    this._traceActive = false;
    this._traceStartedAt = null;
    this._traceDurationSec = null;
    this._traceDetailsEl = null;
    this._traceDotEl = null;
    this._traceTitleEl = null;
    this._traceSummaryEl = null;
    this._traceStatusEl = null;
    this._traceBodyEl = null;
    this._lastStepPreview = "";
    this._finalized = false;
    this._isReplay = false;
  }

  initUser(text) {
    this.dataset.role = "user";
    const s = String(text || "");
    this.replaceChildren(
      h("div", { class: "rgr-user-bubble", "data-slash": String(s.trim().startsWith("/")) }, s),
    );
  }

  initAssistant(opts = {}) {
    this.dataset.role = "assistant";
    if (opts.replay) this._isReplay = true;
    if (!this._blocksEl) {
      this._blocksEl = h("div", { class: "rgr-assistant-blocks" });
      this._actionsEl = h("div", { class: "rgr-msg-actions" });
      this.replaceChildren(this._blocksEl, this._actionsEl);
    }
  }

  _ensureTraceGroup() {
    if (this._traceActive) return;
    this._traceActive = true;
    if (!this._traceStartedAt) this._traceStartedAt = Date.now();

    this._traceDotEl = h("span", { class: "rgr-trace-dot", "data-status": "in_progress" });
    this._traceTitleEl = h("span", { class: "rgr-row-title" }, "Working");
    this._traceSummaryEl = h("span", { class: "rgr-row-summary" }, "");
    this._traceStatusEl = h("span", { class: "rgr-tool-status-tag", "data-status": "in_progress" }, "");
    this._traceBodyEl = h("div", { class: "rgr-trace-body" });

    const summary = h(
      "summary",
      null,
      h("span", { class: "rgr-row-icon" }, this._traceDotEl),
      this._traceTitleEl,
      h("span", { class: "rgr-row-dot" }),
      this._traceSummaryEl,
      this._traceStatusEl,
      CHEVRON_SVG(),
    );

    this._traceDetailsEl = h(
      "details",
      { class: "rgr-disclosure rgr-trace-group" },
      summary,
      this._traceBodyEl,
    );

    this._blocksEl.prepend(this._traceDetailsEl);

    // Move the initial standalone thought (if any) into the trace container
    if (this._firstThought && this._firstThought.parentNode === this._blocksEl) {
      this._traceBodyEl.appendChild(this._firstThought);
    }
  }

  _demoteIntermediateTextIntoTrace() {
    if (this._finalTextBlocks.length === 0) return;
    this._ensureTraceGroup();
    for (const el of this._finalTextBlocks) {
      el.renderNow();
      el.classList.add("rgr-trace-note");
      this._traceBodyEl.appendChild(el);
    }
    this._finalTextBlocks = [];
    this._activeText = null;
  }

  _syncTraceSummary() {
    if (!this._traceDetailsEl) return;

    let running = 0;
    for (const st of this._toolStatuses.values()) {
      if (st === "in_progress" || st === "pending") running += 1;
    }

    const active = !this._finalized && (Boolean(this._activeThought) || running > 0);
    const status = active ? "in_progress" : "completed";

    this._traceDotEl.dataset.status = status;
    this._traceDetailsEl.dataset.status = status;

    const parts = [];
    if (this._toolCount > 0) {
      parts.push(this._toolCount === 1 ? "1 tool call" : `${this._toolCount} tool calls`);
    }
    if (this._thoughtCount > 0) {
      parts.push(this._thoughtCount === 1 ? "1 thought" : `${this._thoughtCount} thoughts`);
    }
    if (!active && this._traceDurationSec) {
      parts.push(`${this._traceDurationSec}s`);
    }

    if (active) {
      this._traceTitleEl.textContent = this._activeThought ? "Thinking" : "Working";
      this._traceTitleEl.dataset.streaming = "true";
      const countText = parts.length > 0 ? `${parts.join(" · ")} · ` : "";
      this._traceSummaryEl.textContent = `${countText}${this._lastStepPreview || "Running steps..."}`;
      this._traceSummaryEl.dataset.streaming = "true";
      this._traceStatusEl.dataset.status = "in_progress";
      this._traceStatusEl.textContent = "Running";
    } else {
      this._traceTitleEl.textContent = parts.length > 0 ? parts.join(" · ") : "Steps";
      this._traceTitleEl.dataset.streaming = "false";
      this._traceSummaryEl.textContent = this._lastStepPreview || "Show thinking & execution";
      this._traceSummaryEl.dataset.streaming = "false";
      this._traceStatusEl.dataset.status = "completed";
      this._traceStatusEl.textContent = "";
    }
  }

  appendThought(chunk) {
    this.initAssistant();
    if (!this._traceStartedAt) this._traceStartedAt = Date.now();
    this._activeText = null;

    if (!this._activeThought) {
      this._demoteIntermediateTextIntoTrace();
      this._thoughtCount += 1;
      const el = document.createElement("rgr-thought-block");
      if (this._thoughtCount === 1 && this._toolCount === 0 && !this._traceActive) {
        this._firstThought = el;
        this._blocksEl.appendChild(el);
      } else {
        this._ensureTraceGroup();
        this._traceBodyEl.appendChild(el);
      }
      this._activeThought = el;
    }

    this._activeThought.appendChunk(chunk);
    const preview = this._activeThought.getPreview(96);
    if (preview) {
      this._lastStepPreview = preview;
    }
    this._syncTraceSummary();
  }

  appendText(chunk) {
    this.initAssistant();
    if (this._activeThought) {
      this._activeThought.finish(this._isReplay);
      this._activeThought = null;
      this._syncTraceSummary();
    }
    if (!this._activeText) {
      const el = document.createElement("rgr-markdown");
      this._blocksEl.appendChild(el);
      this._activeText = el;
      this._textBlocks.push(el);
      this._finalTextBlocks.push(el);
    }
    this._activeText.appendMarkdown(chunk);
  }

  upsertToolCall({ toolCallId, title, kind, status, rawInput, rawOutput }) {
    this.initAssistant();
    if (!this._traceStartedAt) this._traceStartedAt = Date.now();
    if (this._activeThought) {
      this._activeThought.finish(this._isReplay);
      this._activeThought = null;
    }
    this._demoteIntermediateTextIntoTrace();
    this._ensureTraceGroup();

    let card = this._toolMap.get(toolCallId);
    if (!card) {
      this._toolCount += 1;
      card = document.createElement("rgr-tool-card");
      this._toolMap.set(toolCallId, card);
      this._traceBodyEl.appendChild(card);
    }
    const patch = { id: toolCallId };
    if (title !== undefined) {
      patch.title = title;
      const clean = String(title).trim();
      if (clean) this._lastStepPreview = clean;
    }
    if (kind !== undefined) patch.kind = kind;
    if (status !== undefined) {
      patch.status = status;
      this._toolStatuses.set(toolCallId, status);
    } else if (!this._toolStatuses.has(toolCallId)) {
      this._toolStatuses.set(toolCallId, "in_progress");
    }
    if (rawInput !== undefined) patch.rawInput = rawInput;
    if (rawOutput !== undefined) patch.rawOutput = rawOutput;
    card.updateTool(patch);
    this._syncTraceSummary();
  }

  appendUiCard(html) {
    this.initAssistant();
    this._activeText = null;
    const card = document.createElement("rgr-ui-card");
    this._blocksEl.appendChild(card);
    card.setHtml(html);
  }

  appendCompaction(summary) {
    this.initAssistant();
    this._activeText = null;
    const row = document.createElement("rgr-compaction-row");
    row.textContent = summary || "Context compacted";
    this._blocksEl.appendChild(row);
  }

  finalize(isReplay = false) {
    const replay = isReplay || this._isReplay;
    this._finalized = true;
    if (this._activeThought) {
      this._activeThought.finish(replay);
      this._activeThought = null;
    }
    if (this._activeText) {
      this._activeText.renderNow();
      this._activeText = null;
    }
    if (this._traceStartedAt && !replay) {
      const elapsedMs = Date.now() - this._traceStartedAt;
      if (elapsedMs >= 500) {
        this._traceDurationSec = Math.max(1, Math.round(elapsedMs / 1000));
      }
    }
    this._syncTraceSummary();

    const copyTargets = this._finalTextBlocks.length > 0 ? this._finalTextBlocks : this._textBlocks;
    if (this._actionsEl && !this._actionsEl.hasChildNodes() && copyTargets.length > 0) {
      const copyBtn = h(
        "button",
        { type: "button", class: "rgr-msg-action-btn", title: "Copy response" },
        COPY_SVG(),
        h("span", null, "Copy"),
      );
      copyBtn.addEventListener("click", async () => {
        const full = copyTargets.map((b) => b.getMarkdown()).join("\n\n");
        const ok = await copyText(full);
        copyBtn.dataset.copied = String(ok);
        copyBtn.replaceChildren(ok ? CHECK_SVG() : COPY_SVG(), h("span", null, ok ? "Copied" : "Failed"));
        window.setTimeout(() => {
          delete copyBtn.dataset.copied;
          copyBtn.replaceChildren(COPY_SVG(), h("span", null, "Copy"));
        }, 1400);
      });
      this._actionsEl.replaceChildren(copyBtn);
    }
  }
}

// <rgr-composer>: dsh-style floating rounded input card with circular SVG ContextMeter
export class RgrComposer extends RgrElement {
  mount() {
    const textarea = h("textarea", {
      class: "rgr-composer-input",
      rows: "1",
      placeholder: "Ask RgR anything, or run /status, /effort, /memory, /compact, /eval ...",
      "aria-label": "Message input",
    });

    const modelNameEl = h("span", null, "deepseek-flash");
    const modelPill = h("span", { class: "rgr-model-pill" }, SPARK_SVG(), modelNameEl);

    const effortLabelEl = h("span", null, "effort: high");
    const effortBtn = h(
      "button",
      {
        type: "button",
        class: "rgr-effort-pill",
        title: "Click to cycle thinking effort (high → low → max → off)",
        "data-rgr-action": "model:cycle_effort",
      },
      effortLabelEl,
    );

    // 15px SVG ContextMeter ring
    const ns = "http://www.w3.org/2000/svg";
    const ringSvg = document.createElementNS(ns, "svg");
    ringSvg.setAttribute("viewBox", "0 0 20 20");
    ringSvg.setAttribute("class", "rgr-ctx-ring");
    const r = 7;
    const circ = 2 * Math.PI * r;
    const bgCircle = document.createElementNS(ns, "circle");
    bgCircle.setAttribute("cx", "10");
    bgCircle.setAttribute("cy", "10");
    bgCircle.setAttribute("r", String(r));
    bgCircle.setAttribute("class", "rgr-ctx-ring-bg");
    const fgCircle = document.createElementNS(ns, "circle");
    fgCircle.setAttribute("cx", "10");
    fgCircle.setAttribute("cy", "10");
    fgCircle.setAttribute("r", String(r));
    fgCircle.setAttribute("class", "rgr-ctx-ring-fg");
    fgCircle.setAttribute("stroke-dasharray", circ.toFixed(2));
    fgCircle.setAttribute("stroke-dashoffset", circ.toFixed(2));
    ringSvg.append(bgCircle, fgCircle);

    const ctxTextEl = h("span", null, "0%");
    const ctxMeterBtn = h(
      "button",
      {
        type: "button",
        class: "rgr-ctx-meter",
        title: "Open RSI Memory & Context Inspector",
        "data-rgr-action": "memory:inspect",
      },
      ringSvg,
      ctxTextEl,
    );

    const sendBtn = h(
      "button",
      { type: "button", class: "rgr-send-btn", "aria-label": "Send message" },
      SEND_SVG(),
    );

    const autoResize = () => {
      textarea.style.height = "auto";
      textarea.style.height = `${Math.min(textarea.scrollHeight, Math.round(window.innerHeight * 0.34))}px`;
    };

    const syncSendState = () => {
      const streaming = store.streaming.peek();
      const connected = store.connState.peek() === "open";
      const hasText = textarea.value.trim().length > 0;
      if (streaming) {
        sendBtn.dataset.mode = "stop";
        sendBtn.disabled = false;
        sendBtn.setAttribute("aria-label", "Stop generation");
        sendBtn.replaceChildren(STOP_SVG());
      } else {
        sendBtn.dataset.mode = "send";
        sendBtn.disabled = !connected || !hasText;
        sendBtn.setAttribute("aria-label", "Send message");
        sendBtn.replaceChildren(SEND_SVG());
      }
    };

    const submit = () => {
      if (store.streaming.peek()) {
        this.dispatchEvent(new CustomEvent("rgr-cancel", { bubbles: true }));
        return;
      }
      const text = textarea.value.trim();
      if (!text || store.connState.peek() !== "open") return;
      textarea.value = "";
      autoResize();
      syncSendState();
      this.dispatchEvent(new CustomEvent("rgr-send", { bubbles: true, detail: { text } }));
    };

    this.listen(textarea, "input", () => {
      autoResize();
      syncSendState();
    });

    this.listen(textarea, "keydown", (ev) => {
      if (ev.key === "Enter" && !ev.shiftKey && !ev.isComposing && ev.keyCode !== 229) {
        ev.preventDefault();
        submit();
      }
    });

    this.listen(sendBtn, "click", submit);

    this.watch(() => {
      const st = store.status.value;
      const streaming = store.streaming.value;
      const conn = store.connState.value;
      void streaming;
      void conn;
      modelNameEl.textContent = st.model || "deepseek-flash";
      const eff = st.reasoningEffort || "high";
      effortLabelEl.textContent = eff === "off" ? "thinking: off" : `effort: ${eff}`;
      effortBtn.dataset.effort = eff;
      const used = st.promptTokens || st.estimatedTokens || 0;
      const pct = Math.min(100, Math.max(0, Number(st.usagePercent) || 0));
      const visualPct = used > 0 ? Math.max(pct, 3) : 0;
      fgCircle.setAttribute("stroke-dashoffset", (circ * (1 - visualPct / 100)).toFixed(2));
      ctxMeterBtn.dataset.warn = String(pct >= 80);
      const cache = st.cacheHitTokens ? ` · ${fmtCompact(st.cacheHitTokens)} cached` : "";
      ctxTextEl.textContent = `${fmtCompact(used)} / ${fmtCompact(st.contextWindow || 1_000_000)} (${pct}%)${cache}`;
      syncSendState();
    });

    const card = h(
      "div",
      { class: "rgr-composer-card" },
      textarea,
      h(
        "div",
        { class: "rgr-composer-bar" },
        h("div", { class: "rgr-composer-meta" }, modelPill, effortBtn, ctxMeterBtn),
        h(
          "div",
          { class: "rgr-composer-right" },
          h("span", { class: "rgr-composer-hint" }, "⏎ Send · ⇧⏎ Newline"),
          sendBtn,
        ),
      ),
    );

    this.replaceChildren(card);
    this._textarea = textarea;
  }

  focusInput() {
    this._textarea?.focus();
  }

  setDraft(text) {
    if (!this._textarea) return;
    this._textarea.value = text;
    this._textarea.dispatchEvent(new Event("input"));
    this._textarea.focus();
  }
}

export function fmtCompact(n) {
  const num = Number(n) || 0;
  if (num >= 1_000_000) return `${(num / 1_000_000).toFixed(num % 1_000_000 === 0 ? 0 : 1)}M`;
  if (num >= 1_000) return `${(num / 1_000).toFixed(1)}K`;
  return String(num);
}

export function registerComponents() {
  const defs = [
    ["rgr-code", RgrCode],
    ["rgr-markdown", RgrMarkdown],
    ["rgr-thought-block", RgrThoughtBlock],
    ["rgr-tool-card", RgrToolCard],
    ["rgr-compaction-row", RgrCompactionRow],
    ["rgr-ui-card", RgrUiCard],
    ["rgr-message", RgrMessage],
    ["rgr-composer", RgrComposer],
  ];
  for (const [name, ctor] of defs) {
    if (!customElements.get(name)) {
      customElements.define(name, ctor);
    }
  }
}
