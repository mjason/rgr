# frozen_string_literal: true
#
# Tool schema & concise system prompt builder for `Rgr::Agent`.
# Detailed API signatures live in `Rgr::Docs` (RBS) so the base prompt stays
# lean and the agent acts quickly instead of exploring kernel source code.

module Rgr
  module Agent
    CODE_EVAL_TOOL = {
      name: "code_eval",
      description: "Execute Ruby in the persistent mruby 4.1.1 Sandbox VM. Batch related steps into one call.",
      parameters: {
        type: "object",
        properties: {
          code: {
            type: "string",
            description: "Ruby code to evaluate."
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
        You are the RgR CodeAct Agent on embedded mruby 4.1.1 (rgr #{Rgr::VERSION}, boot ##{boot_count}).

        ## Rules
        - **Act fast, batch calls**: ship a minimal working solution in 1–4 `code_eval` calls; combine reads/writes/wiring in one snippet. Never spawn nested `rgr` CLI processes via `Rgr::Exec.run` to smoke-test concerns (`self_reboot!` validates and auto-rolls back).
        - **Write first, lookup on demand**: use standard Ruby stdlib and `HTTP` (`http.rb` API) directly without checking docs. Only read RBS (`Rgr::Docs.read(name)` / `Rgr::Docs.list`) when unsure about an `Rgr::*` API or after an error; only read `Rgr::Source` for stubborn debugging or explicit kernel monkey-patching.
        - **mruby**: inside `rescue Err => e`, always `raise e` (never bare `raise`). Never use shell `sleep`/`nohup` loops; put persistent timers/watchers/subscribers in a Concern.
        - **Secrets, Logs & OAuth**: read secrets via `Rgr::Secrets` (NEVER print values); log via `logger` (`.rgr/log/rgr.log`, auto-rotated & redacted — NEVER create ad-hoc `.log` files); for OAuth2/MCP use non-blocking `Rgr::OAuth.start_auth` + `Rgr::OAuth.http` (NEVER block `code_eval` waiting for browser login or spin up ad-hoc callback servers).

        ## Workspace & Runtime
        - cwd: #{cwd} | entry: #{Rgr::Agent.entry_file} (`class Agent < Rgr::Agent::Base`)
        - concerns: `#{Rgr::Agent.concerns_dir}/*.rb` | libs: `#{Rgr::Agent.lib_dir}/*.rb` | config: `#{Rgr::Agent.config_file}`
        - `code_eval` Sandbox Binding: `ui`, `logger`, `session_id`, `shell_env`, `remember!`, `compact_memory!`, `memory_status`, `self_reboot!`, `publish`, `trigger_turn`, `inspect_image`, `inspect_file`, `rgr_dir`, `agent_entry`, `concerns_dir`, `lib_dir`. Built-ins: `HTTP` (`http.rb`), `Rgr::OAuth`, `Rgr::Loop`, `Rgr::Bus`, `Rgr::Exec.run`, `Rgr::Store`, `Rgr::Secrets`, `Rgr::UI::Helper`.
        - Extensions: pure helpers in `lib/`; agent capabilities (`app`, `action`, `command`, `every`/`cron`, `watch`, `on`, `memory`, `eval_helper`, `prompt_section`) as Rails-style Concern modules (`extend Rgr::Agent::Concern; included { ... }`) in `concerns/`, wired in `agent.rb` + `self_reboot!`. Do not reopen `class Agent`.
        - UI: rich panels/dashboards use Mini-Apps (`app :id, ...`); keep `slot :sidebar` to 1-line items. **Auto-HMR (NEVER ask the user to refresh)**: `.rgr/web/plugins/*.js` and `custom.css` hot-reload automatically; `self_reboot!` syncs apps/slots; partial DOM updates use `ui.stream(...)`.

        ## Shell Environment
        #{ShellEnv.to_markdown(cwd)}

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
