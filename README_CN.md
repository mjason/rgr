# rgr

[English](./README.md) | **简体中文**

[![CI](https://github.com/mjason/rgr/actions/workflows/ci.yml/badge.svg)](https://github.com/mjason/rgr/actions/workflows/ci.yml)
[![Release](https://github.com/mjason/rgr/actions/workflows/release.yml/badge.svg)](https://github.com/mjason/rgr/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)

**单文件原生二进制的自演化（RSI）CodeAct AI Agent 运行时 —— Rust 宿主 + 内嵌官方 C mruby 4.1.1 虚拟机 + 零构建 Web Components 工作台 + SQLite WAL/FTS5。**

`rgr` 采用「**Rust 负责高性能安全底座，Ruby 负责活体 Agent 演化**」的架构：底层 Tokio 异步调度、HTTP/SSE、子进程、OS 原生文件监听、SQLite 存储、WebSocket/ACP 服务以及字节码级安全取消全部由 Rust 承载；而 Agent 主循环、记忆策略、定时任务、Mini-App 看板和业务能力都以清晰的 Rails 风格 Ruby 代码沉淀在项目的 `.rgr/` 目录中。Agent 可以内省自身内核源码（`Rgr::Source`）、编写 Concern 与 Mini-App、安全热重启（出错自动回滚），并在浏览器零刷新的情况下完成局部更新与插件热重载。

---

## 核心特性

- **Rails 风格 RSI 内核（`Rgr::Agent::Base`）** — 项目入口 `.rgr/agent.rb` 只需继承 `class Agent < Rgr::Agent::Base`，通过 `Rgr::Agent::Concern` 优雅混入各种能力（`app`、`slot`、`action`、`command`、`every`、`cron`、`watch`、`on`、`memory` 以及生命周期钩子）。
- **隔离的 CodeAct 沙箱 VM** — 每次 `code_eval` 运行在按会话隔离的独立 mruby Worker VM 中，保留持久 `Binding` 并挂接字节码级取消钩子（`mrb->code_fetch_hook`），点击 **Stop** 可瞬间打断死循环或在途 HTTP/子进程请求，绝不卡死主进程。
- **零构建内嵌 Web 工作台（`rgr web`）** — 原生 Web Components + Vanilla JS + 浅/深色设计令牌直接编译进二进制。内置可折叠/拖拽调宽/全屏的 **右侧 Mini-App 工作台**、类 **Turbo Streams** 局部 DOM 更新（`ui.stream`）、局域网访问（`--lan`）与 Token Cookie 鉴权。
- **OS 原生文件监听与全自动 HMR** — 基于托管在共享 Tokio 上的进程级单例 `FsWatchHub`（Linux `inotify` / macOS `FSEvents` / Windows `ReadDirectoryChangesW`，空闲零轮询、全进程最多 1 条 OS 线程）。修改 `.rgr/web/plugins/*.js` 或 `custom.css` 自动热更新浏览器，同时通过 `Rgr::Loop.watch` 与 `watch` DSL 暴露给 Ruby。
- **`pi` 风格缓存友好记忆系统** — 历史记录保持纯 append-only 以吃满 DeepSeek 99%+ 前缀 KV Cache，仅在超过 `context_window - reserve_tokens`（1M 窗口默认 85% / 850K）时自动压缩，按 `keep_recent_tokens`（默认 20K）从尾部保留原文且绝不拆散工具调用配对；支持 API 超限自动压缩重试、手工 `/compact [聚焦说明]`，并可通过继承 `Rgr::Agent::Memory` 自由定制。
- **内嵌 SQLite 引擎（`rgr-store`）** — 单文件 `.rgr/rgr.db`（WAL 模式），内置 FTS5 全文检索（`/search`）、会话持久化与删除，以及面向 Agent 工具的零建表 KV Bucket（`Rgr::Store.bucket("name")`）。
- **异步 Pub/Sub + Cron + 定时器（`rgr-rt`）** — 基于共享 Tokio 的非阻塞 Fiber 事件循环，支持 `set_timeout` / `set_interval`、5 字段 `cron`、通配符 `Rgr::Bus` 发布订阅及 `reqwest` + `rustls` 驱动的异步 `http.rb` 客户端。
- **Rails 风格加密密钥库与多项目端口隔离** — `rgr init` 自动生成 `.rgr/.gitignore`、带专属 5 位数空闲端口（`10000–49151`）的 `.rgr/config.toml` 以及 `XChaCha20-Poly1305` 加密的 `.rgr/secrets.enc`（由 `~/.config/rgr/master.key` 加密，支持多机分发）。通过 `rgr secrets unlock`/`lock`/`set`/`list`（支持 `--global`）管理密钥；Ruby 侧通过 `Rgr::Secrets` 读取且绝不污染 OS 进程 `ENV`，mruby 禁止读取 `master.key` 与 `.secrets.unlocked`，`code_eval` 输出自动将密钥脱敏为 `[REDACTED:KEY]`。
- **独立 Ruby CLI 与 `irb` REPL** — 同时可直接作为单文件 mruby 4.1.1 运行时使用（`rgr script.rb`、`rgr -e '...'`、`rgr irb`、`rgr --acp`）。

---

## 安装

### macOS & Linux（一键安装脚本）

支持 `linux-x86_64`、`linux-aarch64`、`macos-arm64`、`macos-x86_64`，自动校验 `SHA256SUMS.txt`：

```sh
curl -fsSL https://raw.githubusercontent.com/mjason/rgr/main/scripts/install.sh | sh
```

指定版本或安装路径：

```sh
RGR_VERSION=v0.2.11 RGR_INSTALL_DIR="$HOME/.local/bin" \
  curl -fsSL https://raw.githubusercontent.com/mjason/rgr/main/scripts/install.sh | sh
```

### Windows（PowerShell）

支持 `windows-x86_64`：

```powershell
irm https://raw.githubusercontent.com/mjason/rgr/main/scripts/install.ps1 | iex
```

### 手动下载预编译包

前往 [GitHub Releases](https://github.com/mjason/rgr/releases) 下载对应平台压缩包与 `SHA256SUMS.txt`。

### 从源码编译

环境依赖：**Rust（stable, Edition 2024）**、**Ruby + Rake**、**C 编译器 + Bison + CMake + Perl**。

```bash
git clone https://github.com/mjason/rgr.git
cd rgr

# 1. 拉取并编译官方 C mruby 4.1.1（仅首次或修改 build_config.rb 后需要）
make mruby

# 2. 运行全仓测试并编译 release 二进制
cargo test --workspace
cargo build --release -p rgr

# 产物位于 ./target/release/rgr
```

本地打包发布压缩包：

```bash
./scripts/build-release.sh
```

---

## 快速开始

```bash
# 1. 在项目目录初始化 `.rgr/`
#    自动生成 `.rgr/.gitignore`、`.rgr/config.toml`（专属 5 位数端口 10000-49151）、
#    `.rgr/secrets.enc`（XChaCha20-Poly1305 加密）与 `.rgr/agent.rb`
cd /path/to/your-project
rgr init

# 2. 在全局加密密钥库一次性配置 DeepSeek API Key：
rgr secrets --global set DEEPSEEK_API_KEY sk-...

#    或使用 Rails 风格 unlock -> 编辑器修改 -> lock 编辑项目密钥：
rgr secrets unlock     # 解密到 `.rgr/.secrets.unlocked`（0600，已自动 gitignore）
rgr secrets lock       # 重新加密回 `.rgr/secrets.enc` 并覆零删除明文

# 3. 启动内嵌 Web UI（自动使用该项目分配的 5 位数端口）
rgr

# 可选：局域网共享访问或临时覆盖端口
rgr web --lan
rgr web -p 24817
```

### 其他 CLI 用法

```bash
rgr secrets [list|set|unset|unlock|lock|key] [--global]  # Rails 风格加密密钥管理
rgr web [--lan] [--host IP] [-p PORT] [--no-open]        # 启动 Web UI + Agent
rgr --acp [agent.rb]                                     # 以 ACP JSON-RPC 2.0 (stdio) 模式运行
rgr script.rb [args...]                                  # 使用内嵌 mruby 4.1.1 执行 Ruby 脚本
rgr -e 'puts Rgr.version'                                # 执行单行 Ruby 代码
rgr irb                                                  # 启动支持多行的交互式 Ruby REPL
```

---

## RSI 扩展与定制示例

`.rgr/agent.rb` 保持极简，所有业务扩展以 Concern 模块形式存放在 `.rgr/concerns/*.rb`：

```ruby
# .rgr/concerns/project_monitor.rb
module ProjectMonitor
  extend Rgr::Agent::Concern

  included do
    # 1. 注册 Mini-App（在右侧可拖拽/全屏工作台渲染，左侧显示一行入口 + 实时徽章）
    app :health, title: "工作区状态", subtitle: "实时监控",
        icon: :chart, badge: ->(_s) { ["正常", :success] } do |_sess|
      card(title: "运行时", compact: true) do
        kv_list("启动次数" => "##{Rgr::Host.boot_count}", "文件监听" => Rgr::Loop.watchers.length)
      end
    end

    # 2. OS 原生文件监听（inotify / FSEvents，零轮询）
    watch "src", recursive: true, debounce_ms: 150, name: "src_watch" do |ev|
      publish("src:changed", ev[:paths])
    end

    # 3. 5 字段 Cron 定时任务
    cron "0 9 * * 1-5", name: "morning_brief" do
      trigger_turn("总结昨天的 git 提交并检查待办。", source: "cron")
    end

    # 4. 异步 Pub/Sub 事件订阅
    on "src:changed", name: "notify_src" do |ev|
      @ui.toast("文件变更: #{ev.payload.first}", level: :info)
    end
  end
end
```

```ruby
# .rgr/agent.rb
require_relative "concerns/project_monitor"

# 可选：继承 Rgr::Agent::Memory 定制压缩规则或 Prompt
class ProjectMemory < Rgr::Agent::Memory
  def compaction_prompt
    "#{super}\n请务必保留关键文件路径、架构约定与未完成事项。"
  end
end

class Agent < Rgr::Agent::Base
  include ProjectMonitor
  memory ProjectMemory, reserve_tokens: 150_000, keep_recent_tokens: 20_000
end

Rgr::Agent.load_patches!
Agent.run!
```

### 静态前端插件自动热重载（`.rgr/web/plugins/*.js`）

将任意原生 ES Module 放入 `.rgr/web/plugins/`（或将样式覆盖放入 `.rgr/web/custom.css`），`rgr-web` 通过 OS 原生监听自动推送 HMR，浏览器无需手动刷新：

```js
export function register(ui) {
  ui.observe(document.body, { childList: true, subtree: true }, () => {
    // 挂载自定义图表或交互组件
  });
  ui.onCleanup(() => {
    // 热更新时自动释放旧实例与监听器
  });
}
```

---

## 整体架构

```text
浏览器（原生 Web Components + Turbo Streams + 插件自动 HMR）
          │  HTTP + WebSocket（Token Cookie + Origin 校验）
          ▼
┌─────────────────────────────────────────────────────────────┐
│  Rust 宿主（`rgr` 热重启监管进程 + 共享 Tokio 运行时）        │
│  ├── rgr-web    Axum HTTP/WS 服务 + Ruby `Rgr::UI` DSL      │
│  ├── rgr-acp    JSON-RPC 2.0 ACP 内存双工 / stdio 桥接      │
│  ├── rgr-rt     Fiber 事件循环 + Cron + Bus + FsWatchHub    │
│  ├── rgr-store  内嵌 SQLite（WAL + FTS5 + KV Buckets）      │
│  ├── rgr-http   基于 reqwest 的异步/同步 `http.rb` 客户端   │
│  ├── rgr-exec   异步/同步子进程与进程组回收                 │
│  ├── rgr-std    JSON、require_relative、Rgr::Docs、标准库   │
│  └── rgr-mruby / rgr-mruby-sys  极简安全 FFI + C mruby 4.1  │
└──────────────┬─────────────────────────────┬────────────────┘
               ▼                             ▼
   主 Agent mruby VM               隔离沙箱 mruby Worker VMs
   (.rgr/agent.rb + Concerns)      (按会话隔离 `code_eval` + Stop 拦截)
```

---

## 配置体系与 Rails 风格加密密钥库

`rgr init` 将非敏感项目配置（`.rgr/config.toml`）与 Rails 风格加密密钥库（`.rgr/secrets.enc`）分离，自动生成 `.rgr/.gitignore`，并按项目路径稳定哈希 + 本地空闲探测自动分配一个 **5 位数专属端口（`10000–49151`）**，多项目并行互不冲突。

- **加密密钥库（`secrets.enc` + `master.key`）**：采用 `XChaCha20-Poly1305` 认证加密。`.rgr/secrets.enc` 可安全提交 Git，跨机器只需分发 `~/.config/rgr/master.key`（或配置环境变量 `RGR_MASTER_KEY`）。
- **防泄漏 Ruby API（`Rgr::Secrets`）**：密钥**绝不注入 OS 进程 `ENV`**，在 Ruby 中通过 `Rgr::Secrets.keys`、`Rgr::Secrets.key?(name)`、`Rgr::Secrets[name]`、`Rgr::Secrets.set(k, v)` 访问。mruby `IO.sysopen` 拦截读取 `master.key` 与 `.secrets.unlocked`，且 `code_eval` 返回给大模型前会自动将已加载密钥脱敏为 `[REDACTED:KEY]`。
- **普通 `.env`**：保持标准 Dotenv 语义（可选，用于常规环境变量并正常写入 `ENV`）。

**配置优先级（由高到低）：**
`CLI 参数` → `进程环境变量` → `.rgr/.env` → `.rgr/config.toml` → `~/.config/rgr/.env` → `~/.config/rgr/config.toml` → 内置默认值（可用 `RGR_CONFIG_DIR` 自定义全局目录；Windows 默认 `%APPDATA%\rgr`）。

| 配置项（`config.toml`） | 环境变量 / Secrets 覆盖 | 默认值 | 说明 |
| --- | --- | --- | --- |
| *（加密密钥库）* | `rgr secrets set DEEPSEEK_API_KEY` | *（必填）* | DeepSeek API Key（存放在全局或项目 `secrets.enc`） |
| `[web].port` | `RGR_WEB_PORT` | 自动 `10000–49151` | 项目专属 Web UI 端口（未配置时回退 `7878`） |
| `[web].host` / `[web].lan` | `RGR_WEB_HOST` | `127.0.0.1` / `false` | Web UI 监听地址（`lan = true` 监听 `0.0.0.0`） |
| `[model].name` | `DEEPSEEK_MODEL` | `deepseek-flash` | `deepseek-flash` 或 `deepseek-v4-pro`（均为 1M 上下文） |
| `[model].thinking` | `DEEPSEEK_THINKING` | `enabled` | `enabled` 或 `disabled` |
| `[model].reasoning_effort` | `DEEPSEEK_REASONING_EFFORT` | `high` | `low`、`high` 或 `max` |
| `[model].max_tokens` | `DEEPSEEK_MAX_TOKENS` | `65536` | 单轮输出上限（含思考与正文） |
| `[model].context_window` | `DEEPSEEK_CONTEXT_WINDOW` | `1000000` | 模型上下文窗口大小 |
| `[memory].auto_compact` | `RGR_AUTO_COMPACT` | `true` | 是否开启 `pi` 风格自动压缩（设为 `false` 仅保留手工 `/compact`） |
| `[memory].reserve_tokens` | `RGR_RESERVE_TOKENS` | `150000` | 触发自动压缩前预留余量（1M 窗口默认 85% / 850K 触发） |
| `[memory].keep_recent_tokens` | `RGR_KEEP_RECENT_TOKENS` | `20000` | 压缩时从尾部保留的原文 token 预算 |
| `[memory].retention_days` | `RGR_MEMORY_RETENTION_DAYS` | `3` | 每日日志 `.rgr/memory/daily/` 保留天数 |
| `[runtime].max_tool_rounds` | `RGR_MAX_TOOL_ROUNDS` | `0` | 单轮工具调用上限（`0` = 不限制） |
| `[runtime].eval_timeout_ms` | `RGR_EVAL_TIMEOUT_MS` | `30000` | `code_eval` 沙箱默认超时（毫秒） |

---

## 开源协议

MIT © [mjason](https://github.com/mjason) — 详见 [LICENSE](./LICENSE)。
