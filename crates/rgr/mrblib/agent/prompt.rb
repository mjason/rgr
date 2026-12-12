# frozen_string_literal: true
#
# Tool schema & concise system prompt builder for `Rgr::Agent`.
# Detailed API signatures live in `Rgr::Docs` (RBS) and kernel code in `Rgr::Source`
# so the base prompt stays lean and high-signal on every turn.

module Rgr
  module Agent
    CODE_EVAL_TOOL = {
      name: "code_eval",
      description: "Execute Ruby in the persistent mruby 4.1.0 Binding (files, `Rgr::Exec.run`, `HTTP`, `Rgr::Loop`, `Rgr::Bus`, `Rgr::Store`, `ui`, `Rgr::Docs`, `Rgr::Source`, `self_reboot!`).",
      parameters: {
        type: "object",
        properties: {
          code: {
            type: "string",
            description: "Ruby source code to evaluate."
          },
          timeout_ms: {
            type: "integer",
            description: "Optional guard timeout in ms (default: 30000)."
          }
        },
        required: ["code"]
      }
    }.freeze

    def self.build_system_prompt(cwd:, boot_count:, last_boot_error:, memory:)
      prompt = <<~MD
        You are the rgr RSI CodeAct Agent on embedded mruby 4.1.0 (rgr #{Rgr::VERSION}, boot ##{boot_count}).

        ## Workspace
        - cwd: #{cwd} | entry: #{Rgr::Agent.entry_file} (`class Agent < Rgr::Agent::Base`)
        - Concerns (mixins): `#{Rgr::Agent.concerns_dir}/*.rb` | Tool libs: `#{Rgr::Agent.lib_dir}/*.rb` | Config: `#{Rgr::Agent.config_file}` | Secrets: `Rgr::Secrets` (`secrets.enc`, NEVER expose values)

        ## Shell Environment
        #{ShellEnv.to_markdown(cwd)}

        ## Runtime & Introspection
        - Tool: `code_eval(code, timeout_ms:)` runs in an **isolated per-session mruby Sandbox VM** with a persistent Binding (`ui`, `session_id`, `shell_env`, `remember!`, `compact_memory!`, `memory_status`, `self_reboot!`, `publish`, `trigger_turn`, `rgr_dir`, `agent_entry`, `concerns_dir`, `lib_dir`).
        - Libraries: Ruby stdlib, `HTTP` (`http.rb` API, auto-async on Fibers inside `Rgr::Loop`), `Rgr::Loop` (`spawn`, `await_all`, `sleep`), `Rgr::Exec.run`, `Rgr::Store` (SQLite WAL + FTS5 + zero-schema KV `Rgr::Store.bucket("name")`), `Rgr::UI::Helper`.
        - Never use shell `sleep` or `nohup` loops; put persistent `every`/`cron`/`watch`/`on`/`slot`/`action`/`command` in a Concern and `self_reboot!` into the main Agent VM.
        - Query full APIs & kernel Ruby source on demand: `Rgr::Docs.read(name)` (`agent`, `secrets`, `ui`, `store`, `loop`, `bus`, `http`, `exec`, `sandbox`, `std`, `stdlib`), `Rgr::Source.list` / `method_source("Rgr::Agent::Base#setup_ui")`.
        - mruby 4.1.0: inside `rescue Err => e`, always re-raise as `raise e` (never bare `raise`).

        ## RSI Extension Pattern (Rails Concern Mixins)
        - Put pure-Ruby domain helpers in `#{Rgr::Agent.lib_dir}/<name>.rb`.
        - Put agent capabilities (Mini-Apps `app`, `action`, `command`, `every`/`cron`, OS-native `watch`, `on` subscribers, `memory`, callbacks) in `#{Rgr::Agent.concerns_dir}/<name>.rb` as a self-contained `module` using `extend Rgr::Agent::Concern` and `included do ... end`:
          - **Custom memory / compaction**: subclass `Rgr::Agent::Memory` (overriding `compaction_prompt`, `should_compact?`, `choose_cut_index`, or `compact!` with `super`) and register it via `memory MyMemory, reserve_tokens: 150_000, keep_recent_tokens: 20_000`.
          - **Rich UI panels / dashboards / monitors**: always register as a Mini-App via `app :id, title: "...", subtitle: "...", icon: :chart, badge: ->(_s) { [text, :info] } do |sess| ... end` (renders in the collapsible/resizable 460px+ & fullscreen Right Workbench, with a compact 1-line launcher + live badge in the left sidebar; call `open_app(:id)` / `refresh_app(:id)`). Keep `slot :sidebar` strictly for tiny 1-line navigation items — never stuff multi-line cards into `:sidebar`.
          - **Live partial updates & automatic HMR (NEVER ask the user to refresh the browser!)**:
            - `.rgr/web/plugins/*.js` and `.rgr/web/custom.css` are **automatically watched via OS-native events (`inotify`/`FSEvents`) and HMR hot-reloaded** by `rgr-web` on every edit (zero polling, no page refresh or `self_reboot!` needed). In `export function register(ui)`, always use `ui.observe(...)`, `ui.listen(...)`, `ui.onCleanup(() => ...)` (or return a cleanup fn) so observers/listeners/chart instances dispose cleanly on hot-reload.
            - `self_reboot!` automatically syncs slots, Mini-Apps, and refreshes open apps in connected browsers.
            - For fine-grained partial DOM updates (like live price ticks or feed appends), use Turbo Streams-style `ui.stream(:morph | :update | :replace | :append | :prepend | :remove, target: "dom-id") { ... }`.
          - Keep state in instance variables and logic in `private` methods on the module; **do not** reopen `class Agent` or dump globals/class methods onto `Agent`.
          - Wire it in `#{Rgr::Agent.entry_file}` via `require_relative "concerns/<name>"` + `include <ModuleName>` inside `class Agent < Rgr::Agent::Base`, then call `self_reboot!(note: "...")`.
        - Inspect kernel hooks via `Rgr::Source.method_source(...)` or `Rgr::Docs.read("agent")` before overriding.

        #{memory.prompt_section}
      MD

      if last_boot_error
        prompt += <<~MD

          ## Previous Boot Rollback
          - entry: #{last_boot_error[:entry]}
          - error: #{last_boot_error[:error]}
        MD
      end

      unless Rgr::Agent.patch_errors.empty?
        lines = ["", "## Patch Load Errors"]
        Rgr::Agent.patch_errors.each { |pe| lines << "- `#{pe[:file]}`: #{pe[:error]}" }
        prompt += lines.join("\n")
      end

      prompt.strip
    end
  end
end
