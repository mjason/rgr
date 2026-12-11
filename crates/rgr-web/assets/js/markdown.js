// Zero-dependency GFM-flavored Markdown renderer producing safe HTML + <rgr-code> blocks.
// All raw HTML in the source is escaped before formatting so arbitrary model output cannot XSS.

export function escapeHtml(str) {
  return String(str)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function safeUrl(raw) {
  const url = String(raw || "").trim();
  if (/^(https?:|mailto:|\/|#)/i.test(url)) {
    return escapeHtml(url);
  }
  return "#";
}

function renderInline(raw) {
  // Protect inline code spans first
  const codeSpans = [];
  let text = escapeHtml(raw).replace(/`([^`\n]+)`/g, (_, code) => {
    const idx = codeSpans.length;
    codeSpans.push(`<code>${code}</code>`);
    return `\u0000CODE${idx}\u0000`;
  });

  // Links [label](url)
  text = text.replace(/\[([^\]]+)\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g, (_, label, url) => {
    const decodedUrl = url.replace(/&amp;/g, "&");
    return `<a href="${safeUrl(decodedUrl)}" target="_blank" rel="noopener noreferrer">${label}</a>`;
  });

  // Bold, italic, strikethrough
  text = text.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  text = text.replace(/__([^_]+)__/g, "<strong>$1</strong>");
  text = text.replace(/~~([^~]+)~~/g, "<del>$1</del>");
  text = text.replace(/(^|[\s(])\*([^*\n]+)\*(?=[\s).,!?:;]|$)/g, "$1<em>$2</em>");

  // Restore inline code spans
  text = text.replace(/\u0000CODE(\d+)\u0000/g, (_, idx) => codeSpans[Number(idx)] || "");
  return text;
}

function isTableSeparator(line) {
  return /^\s*\|?\s*:?-{3,}:?\s*(\|\s*:?-{3,}:?\s*)+\|?\s*$/.test(line);
}

function splitTableRow(line) {
  const trimmed = line.trim().replace(/^\|/, "").replace(/\|$/, "");
  return trimmed.split("|").map((c) => c.trim());
}

function matchFence(line) {
  const m = line.match(/^\s*(`{3,}|~{3,})\s*(.*)$/);
  if (!m) return null;
  const fenceChar = m[1][0];
  const info = m[2].trim();
  // CommonMark: backtick fence info strings cannot contain backticks (prevents treating
  // single-line ```` ```code``` ```` as an opening fence).
  if (fenceChar === "`" && info.includes("`")) return null;
  const lang = info.split(/\s+/)[0] || "";
  return { fenceChar, fenceLen: m[1].length, lang };
}

function matchHeading(line) {
  return line.match(/^(#{1,6})\s+(.+?)\s*#*$/);
}

function isHorizontalRule(line) {
  return /^\s*(?:[-*_]\s*){3,}$/.test(line);
}

function isBlockStart(lines, idx) {
  const line = lines[idx];
  if (!line || !line.trim()) return true;
  if (matchFence(line)) return true;
  if (matchHeading(line)) return true;
  if (isHorizontalRule(line)) return true;
  if (/^\s*>\s?/.test(line)) return true;
  if (/^\s*[-*+]\s+/.test(line)) return true;
  if (/^\s*\d+\.\s+/.test(line)) return true;
  if (line.includes("|") && idx + 1 < lines.length && isTableSeparator(lines[idx + 1])) {
    return true;
  }
  return false;
}

export function renderMarkdown(source) {
  const lines = String(source || "").replace(/\r\n?/g, "\n").split("\n");
  const out = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];

    // Blank line
    if (!line.trim()) {
      i += 1;
      continue;
    }

    // Fenced code block (handles unclosed fences cleanly mid-stream!)
    const fence = matchFence(line);
    if (fence) {
      const { fenceChar, fenceLen, lang } = fence;
      const codeLines = [];
      const closeRe = new RegExp(`^\\s*${fenceChar}{${fenceLen},}\\s*$`);
      i += 1;
      while (i < lines.length) {
        if (closeRe.test(lines[i])) {
          i += 1;
          break;
        }
        codeLines.push(lines[i]);
        i += 1;
      }
      out.push(
        `<rgr-code data-lang="${escapeHtml(lang)}"><pre><code>${escapeHtml(codeLines.join("\n"))}</code></pre></rgr-code>`,
      );
      continue;
    }

    // ATX Heading (clamp visual level h1..h4)
    const headingMatch = matchHeading(line);
    if (headingMatch) {
      const level = Math.min(headingMatch[1].length, 4);
      out.push(`<h${level}>${renderInline(headingMatch[2])}</h${level}>`);
      i += 1;
      continue;
    }

    // Horizontal rule
    if (isHorizontalRule(line)) {
      out.push("<hr>");
      i += 1;
      continue;
    }

    // Blockquote
    if (/^\s*>\s?/.test(line)) {
      const quoteLines = [];
      while (i < lines.length && /^\s*>\s?/.test(lines[i])) {
        quoteLines.push(lines[i].replace(/^\s*>\s?/, ""));
        i += 1;
      }
      out.push(`<blockquote>${renderMarkdown(quoteLines.join("\n"))}</blockquote>`);
      continue;
    }

    // GFM Table
    if (line.includes("|") && i + 1 < lines.length && isTableSeparator(lines[i + 1])) {
      const headers = splitTableRow(line);
      i += 2;
      const rows = [];
      while (i < lines.length && lines[i].trim() && lines[i].includes("|")) {
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      const thead = `<thead><tr>${headers.map((c) => `<th>${renderInline(c)}</th>`).join("")}</tr></thead>`;
      const tbody = `<tbody>${rows
        .map((r) => `<tr>${r.map((c) => `<td>${renderInline(c)}</td>`).join("")}</tr>`)
        .join("")}</tbody>`;
      out.push(`<div class="rgr-md-table-wrap"><table>${thead}${tbody}</table></div>`);
      continue;
    }

    // Unordered list
    if (/^\s*[-*+]\s+/.test(line)) {
      const items = [];
      while (i < lines.length && /^\s*[-*+]\s+/.test(lines[i])) {
        let itemText = lines[i].replace(/^\s*[-*+]\s+/, "");
        i += 1;
        while (i < lines.length && /^\s{2,}\S/.test(lines[i]) && !/^\s*[-*+]\s+/.test(lines[i])) {
          itemText += "\n" + lines[i].trim();
          i += 1;
        }
        items.push(`<li>${renderInline(itemText).replace(/\n/g, "<br>")}</li>`);
      }
      out.push(`<ul>${items.join("")}</ul>`);
      continue;
    }

    // Ordered list
    if (/^\s*\d+\.\s+/.test(line)) {
      const items = [];
      while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
        let itemText = lines[i].replace(/^\s*\d+\.\s+/, "");
        i += 1;
        while (i < lines.length && /^\s{2,}\S/.test(lines[i]) && !/^\s*\d+\.\s+/.test(lines[i])) {
          itemText += "\n" + lines[i].trim();
          i += 1;
        }
        items.push(`<li>${renderInline(itemText).replace(/\n/g, "<br>")}</li>`);
      }
      out.push(`<ol>${items.join("")}</ol>`);
      continue;
    }

    // Paragraph (coalesce contiguous plain lines; always advance at least one line)
    const para = [lines[i]];
    i += 1;
    while (i < lines.length && !isBlockStart(lines, i)) {
      para.push(lines[i]);
      i += 1;
    }
    out.push(`<p>${para.map(renderInline).join("<br>")}</p>`);
  }

  return out.join("\n");
}
