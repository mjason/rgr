# rgr

**English** | [简体中文](./README_CN.md)

[![CI](https://github.com/mjason/rgr/actions/workflows/ci.yml/badge.svg)](https://github.com/mjason/rgr/actions/workflows/ci.yml)
[![Release](https://github.com/mjason/rgr/actions/workflows/release.yml/badge.svg)](https://github.com/mjason/rgr/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)

**A self-evolving (RSI) CodeAct AI Agent runtime in a single native binary — Rust host + embedded C mruby 4.1.1 VM + zero-build Web Components UI + SQLite WAL/FTS5.**

`rgr` flips the usual agent architecture: **Rust owns the fast, safe OS boundary** (async Tokio runtime, HTTP/SSE, subprocesses, OS-native file watching, SQLite, WebSocket/ACP server, bytecode cancel guards), while **all agent intelligence, UI dashboards, schedules, memory policies, and extensions live in clean, live-editable Ruby** under `.rgr/`. Your agent can inspect its own kernel source (`Rgr::Source`), write Rails-style Concerns and Mini-Apps, hot-reboot itself with automatic rollback on syntax/boot errors, and live-update your browser without a single page refresh.

---

## Key Features

- **Rails-Style RSI Agent Kernel (`Rgr::Agent::Base`)** — Project `.rgr/agent.rb` simply inherits `class Agent < Rgr::Agent::Base` and mixes in self-contained `Rgr::Agent::Concern` modules (`app`, `slot`, `action`, `command`, `every`, `cron`, `watch`, `on`, `memory`, lifecycle hooks).
- **Isolated CodeAct Sandbox VM** — Every `code_eval` runs in an isolated per-session mruby worker VM with a persistent `Binding` and bytecode-level cancellation (`mrb->code_fetch_hook`), so pressing **Stop** immediately interrupts infinite loops or in-flight HTTP/exec calls without hanging the host.
- **Zero-Build Embedded Web UI (`rgr web`)** — Native Web Components + Vanilla JS + Light/Dark design tokens compiled directly into the binary. Features a collapsible/resizable & fullscreen **Right Workbench** for Mini-Apps, **Turbo Streams**-style partial DOM updates (`ui.stream`), LAN mode (`--lan`), and token-cookie auth.
- **OS-Native File Watching & Automatic HMR** — Powered by a single process-wide Tokio-managed `FsWatchHub` (`inotify` / `FSEvents` / `ReadDirectoryChangesW`, zero idle polling). Editing `.rgr/web/plugins/*.js` or `custom.css` hot-reloads connected browsers automatically, and the same OS watcher is exposed to Ruby via `Rgr::Loop.watch` & the `watch` DSL.
- **`pi`-Style KV-Cache-Friendly Memory** — Append-only history preserves DeepSeek's 99%+ prefix KV Cache until `context_window - reserve_tokens` (default 85% / 850K on 1M context), keeps a verbatim `keep_recent_tokens` (20K) tail without splitting tool call pairs, auto-recovers from API context-overflow errors, supports manual `/compact [instruction]`, and is customizable by subclassing `Rgr::Agent::Memory`.
- **Embedded SQLite Store (`rgr-store`)** — Single `.rgr/rgr.db` in WAL mode with full-text search (FTS5 `/search`), session persistence & deletion, and zero-schema KV buckets (`Rgr::Store.bucket("name")`) for your agent's tools.
- **Async Pub/Sub + Cron + Timers (`rgr-rt`)** — Non-blocking Fibers over shared Tokio with JS-style `set_timeout`/`set_interval`, 5-field `cron`, wildcard `Rgr::Bus` Pub/Sub, and `http.rb`-compatible async HTTP/SSE (`reqwest` + `rustls`).
- **Rails-Style Encrypted Secrets & Multi-Project Config** — `rgr init` generates `.rgr/.gitignore`, `.rgr/config.toml` with a deterministic 5-digit Web UI port (`10000–49151`), and `XChaCha20-Poly1305` encrypted `.rgr/secrets.enc` backed by `~/.config/rgr/master.key`. Manage keys via `rgr secrets unlock`/`lock`/`set`/`list` (`--global` supported); Ruby accesses secrets via `Rgr::Secrets` without polluting OS `ENV`, mruby blocks reading `master.key` and `.secrets.unlocked`, and `code_eval` auto-redacts loaded secrets to `[REDACTED:KEY]`.
- **Standalone Ruby CLI & `irb` REPL** — Also works as a single-binary mruby 4.1.1 runtime (`rgr script.rb`, `rgr -e '...'`, `rgr irb`, `rgr --acp`).

---

## Installation

### macOS & Linux (One-Line Installer)

Supports `linux-x86_64`, `linux-aarch64`, `macos-arm64`, and `macos-x86_64` with automatic SHA256 verification:

```sh
curl -fsSL https://raw.githubusercontent.com/mjason/rgr/main/scripts/install.sh | sh
```

Pin a specific version or install directory:

```sh
RGR_VERSION=v0.2.11 RGR_INSTALL_DIR="$HOME/.local/bin" \
  curl -fsSL https://raw.githubusercontent.com/mjason/rgr/main/scripts/install.sh | sh
```

### Windows (PowerShell)

Supports `windows-x86_64`:

```powershell
irm https://raw.githubusercontent.com/mjason/rgr/main/scripts/install.ps1 | iex
```

### Download Prebuilt Binaries

Grab archives and `SHA256SUMS.txt` directly from [GitHub Releases](https://github.com/mjason/rgr/releases).

### Build from Source

Prerequisites: **Rust (stable, Edition 2024)**, **Ruby + Rake**, **C compiler + Bison + CMake + Perl**.

```bash
git clone https://github.com/mjason/rgr.git
cd rgr

# 1. Clone and build official C mruby 4.1.1 (only needed once, or after editing build_config.rb)
make mruby

# 2. Build & test the Rust workspace
cargo test --workspace
cargo build --release -p rgr

# Binary is at ./target/release/rgr
```

Or build a distributable release tarball locally:

```bash
./scripts/build-release.sh
```

---

## Quick Start

```bash
# 1. Initialize `.rgr/` in your project directory
#    Creates `.rgr/.gitignore`, `.rgr/config.toml` (auto-assigned 5-digit port 10000-49151),
#    `.rgr/secrets.enc` (XChaCha20-Poly1305 encrypted), and `.rgr/agent.rb`
cd /path/to/your-project
rgr init

# 2. Store your DeepSeek API key ONCE globally in encrypted `~/.config/rgr/secrets.enc`:
rgr secrets --global set DEEPSEEK_API_KEY sk-...

#    Or edit project secrets in any editor via Rails-style unlock -> edit -> lock:
rgr secrets unlock     # decrypts to `.rgr/.secrets.unlocked` (0600, gitignored)
rgr secrets lock       # re-encrypts into `.rgr/secrets.enc` and shreds plaintext

# 3. Launch the embedded Web UI on this project's assigned 5-digit port
rgr

# Optional: expose on your local network (LAN) or override the port
rgr web --lan
rgr web -p 24817
```

### Other CLI Modes

```bash
rgr secrets [list|set|unset|unlock|lock|key] [--global]  # Rails-style encrypted secrets
rgr web [--lan] [--host IP] [-p PORT] [--no-open]        # Launch Web UI + Agent
rgr --acp [agent.rb]                                     # Run as ACP JSON-RPC 2.0 server over stdio
rgr script.rb [args...]                                  # Run a Ruby script on embedded mruby 4.1.1
rgr -e 'puts Rgr.version'                                # Evaluate inline Ruby
rgr irb                                                  # Interactive multiline Ruby REPL
```

---

## RSI Extension Examples

Your `.rgr/agent.rb` starts tiny and grows cleanly through Rails-style Concerns in `.rgr/concerns/*.rb`:

```ruby
# .rgr/concerns/project_monitor.rb
module ProjectMonitor
  extend Rgr::Agent::Concern

  included do
    # 1. Mini-App rendered in the collapsible / fullscreen Right Workbench
    app :health, title: "Workspace Health", subtitle: "Live status",
        icon: :chart, badge: ->(_s) { ["OK", :success] } do |_sess|
      card(title: "Runtime", compact: true) do
        kv_list("Boot" => "##{Rgr::Host.boot_count}", "Watchers" => Rgr::Loop.watchers.length)
      end
    end

    # 2. OS-native file watcher (inotify / FSEvents, zero idle polling)
    watch "src", recursive: true, debounce_ms: 150, name: "src_watch" do |ev|
      publish("src:changed", ev[:paths])
    end

    # 3. Wall-clock cron schedule
    cron "0 9 * * 1-5", name: "morning_brief" do
      trigger_turn("Summarize yesterday's git commits.", source: "cron")
    end

    # 4. Async Pub/Sub subscriber
    on "src:changed", name: "notify_src" do |ev|
      @ui.toast("Changed: #{ev.payload.first}", level: :info)
    end
  end
end
```

```ruby
# .rgr/agent.rb
require_relative "concerns/project_monitor"

# Optional: subclass Rgr::Agent::Memory to customize compaction rules or prompt
class ProjectMemory < Rgr::Agent::Memory
  def compaction_prompt
    "#{super}\nAlways preserve key file paths, invariants, and open TODOs."
  end
end

class Agent < Rgr::Agent::Base
  include ProjectMonitor
  memory ProjectMemory, reserve_tokens: 150_000, keep_recent_tokens: 20_000
end

Rgr::Agent.load_patches!
Agent.run!
```

### Zero-Refresh JS Plugins (`.rgr/web/plugins/*.js`)

Drop any ES module into `.rgr/web/plugins/` (or CSS overrides into `.rgr/web/custom.css`). `rgr-web` watches them natively via OS events and hot-reloads connected browsers automatically:

```js
export function register(ui) {
  ui.observe(document.body, { childList: true, subtree: true }, () => {
    // Mount custom charts / widgets
  });
  ui.onCleanup(() => {
    // Dispose chart instances cleanly on HMR
  });
}
```

---

## Architecture

```text
Browser (Web Components + Turbo Streams + Plugin HMR)
          │  HTTP + WebSocket (Token Cookie + Origin check)
          ▼
┌─────────────────────────────────────────────────────────────┐
│  Rust Host (`rgr` Supervisor + shared Tokio runtime)        │
│  ├── rgr-web    Axum HTTP/WS server + Ruby `Rgr::UI` DSL    │
│  ├── rgr-acp    JSON-RPC 2.0 ACP duplex / stdio bridge      │
│  ├── rgr-rt     Fiber EventLoop + Cron + Bus + FsWatchHub   │
│  ├── rgr-store  Embedded SQLite (WAL + FTS5 + KV buckets)   │
│  ├── rgr-http   reqwest-backed async/sync `http.rb` client  │
│  ├── rgr-exec   Async/sync subprocesses + process-group kill│
│  ├── rgr-std    JSON, require_relative, Rgr::Docs, stdlib   │
│  └── rgr-mruby / rgr-mruby-sys  Safe FFI + C mruby 4.1.1    │
└──────────────┬─────────────────────────────┬────────────────┘
               ▼                             ▼
   Main Agent mruby VM             Isolated Sandbox mruby VMs
   (.rgr/agent.rb + Concerns)      (per-session `code_eval` + Stop guard)
```

---

## Configuration & Encrypted Secrets

`rgr init` separates non-sensitive project configuration (`.rgr/config.toml`) from Rails-style encrypted secrets (`.rgr/secrets.enc`), writes `.rgr/.gitignore` automatically, and assigns each project a deterministic, available **5-digit Web UI port (`10000–49151`)** so multiple projects can run side by side without colliding.

- **Encrypted Secrets (`secrets.enc` + `master.key`)**: Authenticated `XChaCha20-Poly1305` encryption. Safe to commit `.rgr/secrets.enc` to Git — just distribute `~/.config/rgr/master.key` (or set `RGR_MASTER_KEY`) across machines.
- **Zero-leak Ruby API (`Rgr::Secrets`)**: Secrets are **never** injected into OS `ENV`. Access them in Ruby via `Rgr::Secrets.keys`, `Rgr::Secrets.key?(name)`, `Rgr::Secrets[name]`, `Rgr::Secrets.set(k, v)`. mruby `IO.sysopen` blocks reading `master.key` and `.secrets.unlocked`, and `code_eval` automatically redacts loaded secrets to `[REDACTED:KEY]` before returning to the LLM.
- **Plain `.env`**: Standard dotenv (optional; loads into `ENV` if you use `.env` for non-secret local overrides).

**Config precedence (highest → lowest):**
`CLI flags` → `process ENV` → `.rgr/.env` → `.rgr/config.toml` → `~/.config/rgr/.env` → `~/.config/rgr/config.toml` → built-in defaults (override global dir via `RGR_CONFIG_DIR`; on Windows defaults to `%APPDATA%\rgr`).

| Setting (`config.toml`) | ENV / Secrets Override | Default | Description |
| --- | --- | --- | --- |
| *(encrypted vault)* | `rgr secrets set DEEPSEEK_API_KEY` | *(required)* | DeepSeek API key (`secrets.enc` + `master.key`, global or project) |
| `[web].port` | `RGR_WEB_PORT` | auto `10000–49151` | Project Web UI port (fallback `7878` when unconfigured) |
| `[web].host` / `[web].lan` | `RGR_WEB_HOST` | `127.0.0.1` / `false` | Web UI bind address (`lan = true` binds `0.0.0.0`) |
| `[model].name` | `DEEPSEEK_MODEL` | `deepseek-flash` | `deepseek-flash` or `deepseek-v4-pro` (both 1M context) |
| `[model].thinking` | `DEEPSEEK_THINKING` | `enabled` | `enabled` or `disabled` |
| `[model].reasoning_effort` | `DEEPSEEK_REASONING_EFFORT` | `high` | `low`, `high`, or `max` |
| `[model].max_tokens` | `DEEPSEEK_MAX_TOKENS` | `65536` | Per-turn output token budget (thinking + content) |
| `[model].context_window` | `DEEPSEEK_CONTEXT_WINDOW` | `1000000` | Model context window size |
| `[memory].auto_compact` | `RGR_AUTO_COMPACT` | `true` | Enable proactive `pi`-style auto-compaction |
| `[memory].reserve_tokens` | `RGR_RESERVE_TOKENS` | `150000` | Headroom reserved before auto-compact (85% / 850K on 1M ctx) |
| `[memory].keep_recent_tokens` | `RGR_KEEP_RECENT_TOKENS` | `20000` | Verbatim recent tail token budget kept during compaction |
| `[memory].retention_days` | `RGR_MEMORY_RETENTION_DAYS` | `3` | Daily log retention TTL (`.rgr/memory/daily/`) |
| `[runtime].max_tool_rounds` | `RGR_MAX_TOOL_ROUNDS` | `0` | `0` = unlimited per-turn tool rounds |
| `[runtime].eval_timeout_ms` | `RGR_EVAL_TIMEOUT_MS` | `30000` | Default `code_eval` sandbox timeout (ms) |

---

## License

MIT © [mjason](https://github.com/mjason) — see [LICENSE](./LICENSE).
