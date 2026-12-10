// Zero-dependency lightweight syntax highlighter for common languages
// (Ruby, Rust, JS/TS, JSON, Bash/Shell, Diff, CSS, HTML).
// Input is always HTML-escaped first; output contains only safe <span class="tok-*"> tags.

import { escapeHtml } from "rgr/markdown";

const KEYWORDS = {
  ruby: new Set([
    "def", "end", "class", "module", "if", "elsif", "else", "unless", "case", "when",
    "while", "until", "for", "do", "begin", "rescue", "ensure", "raise", "return",
    "yield", "super", "self", "nil", "true", "false", "and", "or", "not", "in",
    "require", "require_relative", "include", "extend", "attr_reader", "attr_accessor",
    "attr_writer", "private", "protected", "public", "next", "break", "lambda", "proc",
  ]),
  rust: new Set([
    "fn", "let", "mut", "const", "static", "pub", "use", "mod", "struct", "enum",
    "impl", "trait", "for", "in", "while", "loop", "if", "else", "match", "return",
    "break", "continue", "async", "await", "move", "ref", "where", "type", "as",
    "unsafe", "extern", "crate", "self", "Self", "super", "true", "false",
  ]),
  js: new Set([
    "function", "const", "let", "var", "return", "if", "else", "for", "while", "do",
    "switch", "case", "break", "continue", "class", "extends", "new", "this", "super",
    "import", "export", "from", "default", "async", "await", "try", "catch", "finally",
    "throw", "typeof", "instanceof", "true", "false", "null", "undefined", "void",
  ]),
  sh: new Set([
    "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "while", "case",
    "esac", "export", "local", "return", "exit", "echo", "cd", "set", "unset", "true", "false",
  ]),
};

function normalizeLang(lang) {
  const l = String(lang || "").toLowerCase().trim();
  if (["rb", "ruby", "rbs"].includes(l)) return "ruby";
  if (["rs", "rust"].includes(l)) return "rust";
  if (["js", "mjs", "cjs", "ts", "tsx", "jsx", "javascript", "typescript"].includes(l)) return "js";
  if (["json", "jsonl"].includes(l)) return "json";
  if (["sh", "bash", "zsh", "shell"].includes(l)) return "sh";
  if (["diff", "patch"].includes(l)) return "diff";
  return "plain";
}

function highlightDiff(code) {
  return code
    .split("\n")
    .map((line) => {
      const esc = escapeHtml(line);
      if (line.startsWith("+++") || line.startsWith("---")) return `<span class="tok-meta">${esc}</span>`;
      if (line.startsWith("@@")) return `<span class="tok-kw">${esc}</span>`;
      if (line.startsWith("+")) return `<span class="tok-add">${esc}</span>`;
      if (line.startsWith("-")) return `<span class="tok-del">${esc}</span>`;
      return esc;
    })
    .join("\n");
}

function highlightJson(code) {
  const re = /("(?:\\.|[^"\\])*")(\s*:)?|\b(true|false|null)\b|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/g;
  let out = "";
  let last = 0;
  let m;
  while ((m = re.exec(code)) !== null) {
    if (m.index > last) out += escapeHtml(code.slice(last, m.index));
    if (m[1]) {
      const cls = m[2] ? "tok-prop" : "tok-str";
      out += `<span class="${cls}">${escapeHtml(m[1])}</span>${m[2] ? escapeHtml(m[2]) : ""}`;
    } else if (m[3]) {
      out += `<span class="tok-kw">${escapeHtml(m[3])}</span>`;
    } else {
      out += `<span class="tok-num">${escapeHtml(m[0])}</span>`;
    }
    last = re.lastIndex;
  }
  if (last < code.length) out += escapeHtml(code.slice(last));
  return out;
}

export function highlightCode(source, lang) {
  const code = String(source || "");
  const kind = normalizeLang(lang);
  if (kind === "plain") return escapeHtml(code);
  if (kind === "diff") return highlightDiff(code);
  if (kind === "json") return highlightJson(code);

  const kwSet = KEYWORDS[kind];
  const tokenRe =
    kind === "ruby" || kind === "sh"
      ? /(#[^\n]*)|("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*')|(:[A-Za-z_]\w*[!?]?|@[A-Za-z_]\w*|\$[A-Za-z_]\w*)|(\b\d+(?:_\d+)*(?:\.\d+)?\b)|(\b[A-Z][A-Za-z0-9_]*\b)|(\b[a-z_][A-Za-z0-9_]*[!?]?\b)/g
      : /(\/\/[^\n]*|\/\*[\s\S]*?\*\/)|("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`)|(\b\d+(?:_\d+)*(?:\.\d+)?\b)|(\b[A-Z][A-Za-z0-9_]*\b)|(\b[a-z_][A-Za-z0-9_]*\b)/g;

  let out = "";
  let last = 0;
  let m;
  while ((m = tokenRe.exec(code)) !== null) {
    if (m.index > last) out += escapeHtml(code.slice(last, m.index));
    const tok = m[0];
    if (m[1]) {
      out += `<span class="tok-comment">${escapeHtml(tok)}</span>`;
    } else if (m[2]) {
      out += `<span class="tok-str">${escapeHtml(tok)}</span>`;
    } else if ((kind === "ruby" || kind === "sh") && m[3]) {
      out += `<span class="tok-sym">${escapeHtml(tok)}</span>`;
    } else if (((kind === "ruby" || kind === "sh") && m[4]) || (kind !== "ruby" && kind !== "sh" && m[3])) {
      out += `<span class="tok-num">${escapeHtml(tok)}</span>`;
    } else if (((kind === "ruby" || kind === "sh") && m[5]) || (kind !== "ruby" && kind !== "sh" && m[4])) {
      out += `<span class="tok-type">${escapeHtml(tok)}</span>`;
    } else if (kwSet && kwSet.has(tok)) {
      out += `<span class="tok-kw">${escapeHtml(tok)}</span>`;
    } else {
      out += escapeHtml(tok);
    }
    last = tokenRe.lastIndex;
  }
  if (last < code.length) out += escapeHtml(code.slice(last));
  return out;
}
