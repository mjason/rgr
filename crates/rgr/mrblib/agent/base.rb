# frozen_string_literal: true
#
# Rails-style `Rgr::Agent::Base` superclass with declarative Ruby metaprogramming
# DSL (`command`, `slot`, `action`, `every`, `before_turn`, `after_turn`,
# `before_tool_eval`, `after_tool_eval`, `eval_helper`, `prompt_section`).
#
# Project `.rgr/agent.rb` simply inherits from `Rgr::Agent::Base`:
#   class Agent < Rgr::Agent::Base
#     ...
#   end
#   Rgr::Agent.load_patches!
#   Agent.run!

module Rgr
  module Agent
    class Base
      include Rgr::UI::Helper
      include Rgr::Agent::DefaultUI

      attr_reader :config, :llm, :memory, :acp_agent, :ui, :sessions

      # ---------- Rails-style Class-Level Metaprogramming DSL ----------

      @registered_commands = {}
      @registered_actions = {}
      @registered_slots = []
      @registered_timers = []
      @before_turn_hooks = []
      @after_turn_hooks = []
      @before_tool_hooks = []
      @after_tool_hooks = []
      @registered_eval_helpers = {}
      @registered_prompt_sections = []

      class << self
        def inherited(subclass)
          super
          subclass.instance_variable_set(:@registered_commands, registered_commands.dup)
          subclass.instance_variable_set(:@registered_actions, registered_actions.dup)
          subclass.instance_variable_set(:@registered_slots, registered_slots.dup)
          subclass.instance_variable_set(:@registered_timers, registered_timers.dup)
          subclass.instance_variable_set(:@before_turn_hooks, before_turn_hooks.dup)
          subclass.instance_variable_set(:@after_turn_hooks, after_turn_hooks.dup)
          subclass.instance_variable_set(:@before_tool_hooks, before_tool_hooks.dup)
          subclass.instance_variable_set(:@after_tool_hooks, after_tool_hooks.dup)
          subclass.instance_variable_set(:@registered_eval_helpers, registered_eval_helpers.dup)
          subclass.instance_variable_set(:@registered_prompt_sections, registered_prompt_sections.dup)
        end

        def registered_commands
          @registered_commands ||= {}
        end

        def registered_actions
          @registered_actions ||= {}
        end

        def registered_slots
          @registered_slots ||= []
        end

        def registered_timers
          @registered_timers ||= []
        end

        def before_turn_hooks
          @before_turn_hooks ||= []
        end

        def after_turn_hooks
          @after_turn_hooks ||= []
        end

        def before_tool_hooks
          @before_tool_hooks ||= []
        end

        def after_tool_hooks
          @after_tool_hooks ||= []
        end

        def registered_eval_helpers
          @registered_eval_helpers ||= {}
        end

        def registered_prompt_sections
          @registered_prompt_sections ||= []
        end

        # Declare a custom `/slash` command on this agent class.
        #   command "/hello", desc: "Greet user" do |args, sid, session|
        #     "Hello #{args}!"
        #   end
        def command(name, desc: nil, &block)
          raise ArgumentError, "command requires a block" unless block
          cmd = name.to_s.strip
          cmd = "/#{cmd}" unless cmd.start_with?("/")
          registered_commands[cmd] = { name: cmd, desc: desc, block: block }
        end

        # Declare a Web UI `ui.on_action` handler on this agent class.
        def action(name, &block)
          raise ArgumentError, "action requires a block" unless block
          registered_actions[name.to_s] = block
        end

        # Declare a reactive Web UI slot rendered on boot and every workspace refresh.
        def slot(slot_name, id:, title: nil, order: 50, &block)
          raise ArgumentError, "slot requires a block" unless block
          spec = { slot: slot_name, id: id.to_s, title: title, order: order, block: block }
          idx = registered_slots.index { |s| s[:slot] == slot_name && s[:id] == spec[:id] }
          if idx
            registered_slots[idx] = spec
          else
            registered_slots << spec
          end
        end

        # Declare a non-blocking repeating background timer auto-started inside `Rgr::Loop.run`.
        def every(interval_ms, name: nil, immediate: false, &block)
          raise ArgumentError, "every requires a block" unless block
          spec = { interval_ms: interval_ms.to_i, name: name ? name.to_s : nil, immediate: immediate, block: block }
          if spec[:name]
            idx = registered_timers.index { |t| t[:name] == spec[:name] }
            if idx
              registered_timers[idx] = spec
              return spec
            end
          end
          registered_timers << spec
        end

        # Declare a Rails-style callback before each LLM turn.
        def before_turn(method_name = nil, &block)
          hook = method_name ? method_name.to_sym : block
          raise ArgumentError, "before_turn requires a method name or block" unless hook
          before_turn_hooks << hook
        end

        # Declare a Rails-style callback after each LLM turn.
        def after_turn(method_name = nil, &block)
          hook = method_name ? method_name.to_sym : block
          raise ArgumentError, "after_turn requires a method name or block" unless hook
          after_turn_hooks << hook
        end

        # Declare a Rails-style callback before each `code_eval` invocation.
        def before_tool_eval(method_name = nil, &block)
          hook = method_name ? method_name.to_sym : block
          raise ArgumentError, "before_tool_eval requires a method name or block" unless hook
          before_tool_hooks << hook
        end

        # Declare a Rails-style callback after each `code_eval` invocation.
        def after_tool_eval(method_name = nil, &block)
          hook = method_name ? method_name.to_sym : block
          raise ArgumentError, "after_tool_eval requires a method name or block" unless hook
          after_tool_hooks << hook
        end

        # Expose a custom helper method inside every session's `code_eval` Binding.
        def eval_helper(name, &block)
          raise ArgumentError, "eval_helper requires a block" unless block
          registered_eval_helpers[name.to_sym] = block
        end

        # Append a dynamic Markdown section to the system prompt.
        def prompt_section(title = nil, &block)
          raise ArgumentError, "prompt_section requires a block" unless block
          registered_prompt_sections << { title: title, block: block }
        end

        # Boot this agent class inside `Rgr::Loop.run`.
        def run!
          Rgr::Loop.run do
            new.serve
          end
        end
      end

      # ---------- Lifecycle & Overridable Hooks ----------

      def initialize
        @config = build_config
        @llm = build_llm(@config)
        @memory = build_memory(config: @config, llm: @llm)
        @agent = Rgr::Acp::Agent.new
        @acp_agent = @agent
        @ui = Rgr::UI::Surface.new(@agent)
        @sessions = {}
        @active_sid = nil
        @pending_reboot = nil
        @last_boot_error = Rgr::Host.last_boot_error

        load_persisted_sessions
        restore_from_snapshot(Rgr::Host.restored_state)
        setup_ui
        wire_acp
      end

      def build_config
        Config.new
      end

      def build_llm(config)
        DeepSeekClient.new(config)
      end

      def build_memory(config:, llm:)
        Memory.new(config: config, llm: llm)
      end

      # Override in subclass with `super` to inject additional methods into `code_eval`.
      def setup_eval_scope(scope, _session)
        rt = self
        self.class.registered_eval_helpers.each do |helper_name, blk|
          scope.define_singleton_method(helper_name) do |*args, &call_blk|
            if call_blk
              rt.instance_exec(*args, call_blk, &blk)
            else
              rt.instance_exec(*args, &blk)
            end
          end
        end
      end

      # Override in subclass to append static/dynamic text to the system prompt.
      def extra_system_prompt(session:)
        nil
      end

      def build_system_prompt(session:)
        base = Rgr::Agent.build_system_prompt(
          cwd: session.cwd,
          boot_count: Rgr::Host.boot_count,
          last_boot_error: @last_boot_error,
          memory: @memory
        )

        extras = []
        self.class.registered_prompt_sections.each do |sec|
          body = instance_exec(session, &sec[:block]).to_s.strip
          next if body.empty?
          if sec[:title] && !sec[:title].to_s.empty?
            extras << "## #{sec[:title]}\n#{body}"
          else
            extras << body
          end
        end

        custom = extra_system_prompt(session: session)
        extras << custom.to_s.strip if custom && !custom.to_s.strip.empty?

        return base if extras.empty?
        "#{base}\n\n#{extras.join("\n\n")}"
      end

      # Override in subclass with `super` to start additional non-blocking timers on boot.
      def setup_timers
        self.class.registered_timers.each do |spec|
          Rgr::Loop.set_interval(spec[:interval_ms], name: spec[:name], immediate: spec[:immediate]) do |timer|
            instance_exec(timer, &spec[:block])
          end
        end
      end

      def serve
        setup_timers
        @agent.serve
      end

      # ---------- Helpers usable from subclasses & DSL blocks ----------

      def emit_text(sid, session, chunk)
        session.record_event("text_chunk", text: chunk)
        @agent.send_text_chunk(sid, chunk)
        nil
      end

      def emit_thought(sid, session, chunk)
        session.record_event("thought_chunk", text: chunk)
        @agent.send_thought_chunk(sid, chunk)
        nil
      end

      def current_session(sid = nil)
        target = sid && !sid.to_s.empty? ? sid.to_s : @active_sid
        return @sessions[target] if target && @sessions[target]
        @sessions.values.max_by { |s| s.updated_at.to_s }
      end

      def build_status_hash(session = nil)
        sess = session || current_session
        msgs = sess ? sess.messages : []
        usage = sess ? sess.last_usage : nil
        mem = @memory.status(msgs, last_usage: usage)
        env = ShellEnv.snapshot(sess ? sess.cwd : Dir.pwd)
        {
          "model" => @config.model,
          "provider" => @config.provider,
          "bootCount" => Rgr::Host.boot_count,
          "configured" => @config.configured?,
          "cwd" => sess ? sess.cwd : Dir.pwd,
          "promptTokens" => mem[:last_prompt_tokens] || 0,
          "estimatedTokens" => mem[:estimated_tokens],
          "contextWindow" => mem[:context_window],
          "usagePercent" => mem[:usage_percent],
          "cacheHitTokens" => mem[:cache_hit_tokens] || 0,
          "gitBranch" => env[:git] ? env[:git][:branch] : nil
        }
      end

      def schedule_reboot(note: nil, entry: nil)
        @pending_reboot = { note: note, entry: entry || Rgr::Agent.entry_file }
        "Hot-reboot scheduled for `#{@pending_reboot[:entry]}` (next boot ##{Rgr::Host.boot_count + 1})."
      end

      def handle_slash_command(sid, session, text, cancel)
        cmd_name, cmd_args = split_slash_command(text)

        # 1. Custom commands registered via `command "/name" { ... }`
        if (custom = self.class.registered_commands[cmd_name])
          res = instance_exec(cmd_args, sid, session, &custom[:block])
          emit_text(sid, session, res) if res.is_a?(String) && !res.empty?
          return "end_turn"
        end

        # 2. Built-in commands
        if text.start_with?("/eval ")
          code = text[6..-1].to_s
          output, ok = run_code_eval(sid, session, "eval-#{SecureRandom.hex(3)}", code, @config.eval_timeout_ms, cancel: cancel)
          return "cancelled" if cancel && cancel.cancelled?
          emit_text(sid, session, ok ? output : "Error: #{output}")
        elsif cmd_name == "/docs"
          handle_docs_command(sid, session, cmd_args)
        elsif cmd_name == "/source"
          handle_source_command(sid, session, cmd_args)
        elsif cmd_name == "/env"
          emit_text(sid, session, ShellEnv.to_markdown(session.cwd, refresh: true))
        elsif cmd_name == "/memory"
          handle_memory_command(sid, session)
        elsif cmd_name == "/compact"
          handle_compact_command(sid, session, cmd_args, cancel)
        elsif cmd_name == "/status"
          handle_status_command(sid, session)
        elsif cmd_name == "/timers"
          handle_timers_command(sid, session)
        elsif cmd_name == "/patches"
          handle_patches_command(sid, session)
        elsif cmd_name == "/reset"
          session.clear_history!
          emit_text(sid, session, "Session history cleared.")
        elsif cmd_name == "/reboot"
          emit_text(sid, session, schedule_reboot(note: "user /reboot"))
        else
          handle_help_command(sid, session)
        end
        "end_turn"
      end

      def handle_llm_turn(sid, session, text, cancel)
        unless @config.configured?
          emit_text(
            sid,
            session,
            "DEEPSEEK_API_KEY is not configured in `#{Rgr::Agent.env_file}`.\n" \
            "Set `DEEPSEEK_API_KEY=...` in `.rgr/.env` and restart (or run `/eval 1 + 1` or `/status`)."
          )
          return "end_turn"
        end

        run_hooks(self.class.before_turn_hooks, sid, session, text)

        session.messages << { "role" => "user", "content" => text }
        system_prompt = build_system_prompt(session: session)
        system_prompt = maybe_auto_compact(sid, session, system_prompt, cancel, reason: "auto context threshold")

        round = 0
        total_tools = 0
        final_text = +""
        max_rounds = @config.max_tool_rounds # 0 = unlimited

        loop do
          break if cancel.cancelled?
          break if max_rounds > 0 && round >= max_rounds
          round += 1

          if round > 1
            system_prompt = maybe_auto_compact(sid, session, system_prompt, cancel, reason: "mid-turn auto context threshold")
          end

          begin
            turn = @llm.stream_turn(
              system_prompt: system_prompt,
              messages: session.messages,
              cancel: cancel,
              on_text: ->(chunk) { emit_text(sid, session, chunk) },
              on_thought: ->(chunk) { emit_thought(sid, session, chunk) }
            )
          rescue Rgr::Loop::CancelledError
            return "cancelled"
          rescue StandardError => e
            emit_text(sid, session, "\n[LLM Error: #{e.message}]")
            return "end_turn"
          end

          session.last_usage = turn[:usage] if turn[:usage].is_a?(Hash)
          final_text = turn[:text] unless turn[:text].empty?
          break if cancel.cancelled?

          assistant_msg = {
            "role" => "assistant",
            "content" => turn[:text]
          }
          assistant_msg["reasoning_content"] = turn[:reasoning] unless turn[:reasoning].empty?
          unless turn[:tool_calls].empty?
            assistant_msg["tool_calls"] = turn[:tool_calls].map do |tc|
              { "id" => tc[:id], "name" => tc[:name], "arguments" => tc[:arguments] }
            end
          end
          session.messages << assistant_msg

          break if turn[:tool_calls].empty?

          turn[:tool_calls].each do |tc|
            break if cancel.cancelled?
            total_tools += 1
            output = execute_tool_call(sid, session, tc, cancel: cancel)
            session.messages << {
              "role" => "tool",
              "tool_call_id" => tc[:id],
              "content" => output
            }
          end
        end

        if max_rounds > 0 && round >= max_rounds
          emit_text(sid, session, "\n[Stopped after reaching max tool rounds (#{max_rounds})]")
        end

        stop_reason = cancel.cancelled? ? "cancelled" : "end_turn"
        @memory.record_turn!(user_text: text, assistant_text: final_text, tool_count: total_tools) unless cancel.cancelled?
        run_hooks(self.class.after_turn_hooks, sid, session, text, stop_reason)
        stop_reason
      end

      def execute_tool_call(sid, session, tc, cancel: nil)
        if tc[:name] != "code_eval"
          return "Error: unknown tool `#{tc[:name]}`. Only `code_eval` is available."
        end

        args = tc[:arguments].is_a?(Hash) ? tc[:arguments] : {}
        code = args["code"].to_s
        timeout_ms = args["timeout_ms"] ? args["timeout_ms"].to_i : @config.eval_timeout_ms
        timeout_ms = @config.eval_timeout_ms if timeout_ms <= 0

        out, _ok = run_code_eval(sid, session, tc[:id], code, timeout_ms, cancel: cancel)
        out
      end

      def run_code_eval(sid, session, call_id, code, timeout_ms, cancel: nil)
        run_hooks(self.class.before_tool_hooks, sid, session, code)

        preview = code.lines.first.to_s.strip
        preview = "#{preview[0, 56]}..." if preview.length > 59
        title = preview.empty? ? "code_eval" : "code_eval: #{preview}"

        session.record_event(
          "tool_call",
          toolCallId: call_id,
          title: title,
          kind: "execute",
          status: "in_progress",
          rawInput: { "code" => code }
        )
        @agent.send_tool_call(
          sid,
          tool_call_id: call_id,
          title: title,
          kind: "execute",
          status: "in_progress",
          raw_input: { code: code }
        )

        eval_cancel = Rgr::CancelToken.new
        if cancel
          eval_cancel.cancel! if cancel.cancelled?
          cancel.on_cancel { eval_cancel.cancel! }
        end

        begin
          val, stdout = Rgr::Loop.with_timeout(timeout_ms, cancel: eval_cancel) do |_tok|
            Rgr.with_eval_guard(timeout_ms: timeout_ms, max_steps: 2_000_000) do
              Rgr.capture_output { session.eval_binding.eval(code, "(code_eval)", 1) }
            end
          end
          rendered = stdout.empty? ? "=> #{val.inspect}" : "#{stdout}\n=> #{val.inspect}"
          rendered = Rgr::Agent.truncate_output(rendered)
          session.record_event("tool_call_update", toolCallId: call_id, status: "completed", rawOutput: rendered)
          @agent.send_tool_call_update(sid, tool_call_id: call_id, status: "completed", raw_output: rendered)
          run_hooks(self.class.after_tool_hooks, sid, session, code, rendered, true)
          [rendered, true]
        rescue Rgr::Loop::CancelledError
          msg = "Cancelled by user"
          session.record_event("tool_call_update", toolCallId: call_id, status: "failed", rawOutput: msg)
          @agent.send_tool_call_update(sid, tool_call_id: call_id, status: "failed", raw_output: msg)
          run_hooks(self.class.after_tool_hooks, sid, session, code, msg, false)
          [msg, false]
        rescue Rgr::Loop::TimeoutError, Rgr::EvalTimeoutError
          msg = "Timed out after #{timeout_ms}ms (pass a higher `timeout_ms` or split into smaller batches)"
          session.record_event("tool_call_update", toolCallId: call_id, status: "failed", rawOutput: msg)
          @agent.send_tool_call_update(sid, tool_call_id: call_id, status: "failed", raw_output: msg)
          run_hooks(self.class.after_tool_hooks, sid, session, code, msg, false)
          [msg, false]
        rescue StandardError => e
          bt = e.backtrace ? e.backtrace.first(5).join("\n  ") : ""
          err_text = bt.empty? ? "#{e.class}: #{e.message}" : "#{e.class}: #{e.message}\n  #{bt}"
          err_text = Rgr::Agent.truncate_output(err_text)
          session.record_event("tool_call_update", toolCallId: call_id, status: "failed", rawOutput: err_text)
          @agent.send_tool_call_update(sid, tool_call_id: call_id, status: "failed", raw_output: err_text)
          run_hooks(self.class.after_tool_hooks, sid, session, code, err_text, false)
          [err_text, false]
        ensure
          eval_cancel.cancel!
        end
      end

      private

      def run_hooks(hooks, *args)
        hooks.each do |hook|
          if hook.is_a?(Symbol)
            send(hook, *args)
          else
            instance_exec(*args, &hook)
          end
        end
      end

      def maybe_auto_compact(sid, session, system_prompt, cancel, reason:)
        return system_prompt unless @memory.needs_compaction?(
          session.messages,
          system_prompt: system_prompt,
          last_prompt_tokens: session.last_prompt_tokens
        )

        pruned_bytes = @memory.prune_old_tool_outputs!(session.messages)
        if pruned_bytes > 0
          session.last_usage = nil
          emit_thought(sid, session, "[pruned #{pruned_bytes} bytes from older tool outputs]\n")
        end

        return system_prompt unless @memory.needs_compaction?(
          session.messages,
          system_prompt: system_prompt,
          last_prompt_tokens: session.last_prompt_tokens
        )

        res = @memory.compact!(session.messages, reason: reason, async: true, cancel: cancel)
        if res[:compacted]
          session.last_usage = nil
          summary = "Auto-compacted #{res[:before_messages]} -> #{res[:after_messages]} messages (~#{res[:before_tokens]} -> ~#{res[:after_tokens]} tokens)"
          session.record_event("compaction", summary: summary)
          @agent.send_update(sid, { sessionUpdate: "compaction", summary: summary })
          return build_system_prompt(session: session)
        end
        system_prompt
      rescue StandardError => e
        Rgr.log("auto compaction failed: #{e.message}")
        system_prompt
      end

      def split_slash_command(text)
        s = text.to_s.strip
        idx = s.index(" ")
        return [s, ""] unless idx
        [s[0, idx], s[(idx + 1)..-1].to_s.strip]
      end

      def handle_docs_command(sid, session, arg)
        if arg.empty?
          emit_text(sid, session, "Available RBS docs: #{Rgr::Docs.list.join(', ')}\nUsage: `/docs <name>` or `/docs search:<query>`")
        elsif arg.start_with?("search:")
          q = arg[7..-1].to_s.strip
          hits = Rgr::Docs.search(q).first(25)
          body = hits.empty? ? "No matches for `#{q}`." : hits.map { |h| "#{h[:name]}:#{h[:line]} #{h[:text]}" }.join("\n")
          emit_text(sid, session, body)
        else
          doc = Rgr::Docs.read(arg)
          emit_text(sid, session, doc ? "```rbs\n#{doc}\n```" : "Unknown doc `#{arg}`. Available: #{Rgr::Docs.list.join(', ')}")
        end
      end

      def handle_source_command(sid, session, arg)
        if arg.empty?
          rows = Rgr::Source.summary.map { |m| "- `#{m[:name]}` (#{m[:lines]} lines)" }
          emit_text(sid, session, "### Built-in Kernel Modules\n#{rows.join("\n")}\n\nUsage: `/source <name>`, `/source search:<query>`, or `/source <Class#method>`")
        elsif arg.start_with?("search:")
          q = arg[7..-1].to_s.strip
          hits = Rgr::Source.search(q).first(30)
          body = hits.empty? ? "No matches for `#{q}`." : hits.map { |h| "`#{h[:name]}:#{h[:line]}` #{h[:text]}" }.join("\n")
          emit_text(sid, session, body)
        elsif arg.include?("#") || arg.include?(".") || arg =~ /\A[A-Z]/
          hit = Rgr::Source.method_source(arg)
          if hit
            emit_text(sid, session, "**#{hit[:name]}:#{hit[:start_line]}-#{hit[:end_line]}**\n```ruby\n#{hit[:source]}\n```")
          else
            emit_text(sid, session, "Symbol `#{arg}` not found in built-in sources.")
          end
        else
          src = Rgr::Source.read(arg, numbered: true)
          emit_text(sid, session, src ? "```ruby\n#{src}\n```" : "Unknown module `#{arg}`. Available: #{Rgr::Source.list.join(', ')}")
        end
      end

      def handle_memory_command(sid, session)
        st = @memory.status(session.messages, last_usage: session.last_usage)
        ltm = @memory.read_long_term
        reported = st[:last_prompt_tokens] ? " (last API prompt_tokens: #{st[:last_prompt_tokens]}, cache_hit: #{st[:cache_hit_tokens] || 0})" : ""
        body = <<~MD
          ### Memory Status
          - **Tokens**: ~#{st[:estimated_tokens]} / #{st[:compact_threshold]} (#{st[:usage_percent]}% of #{st[:context_window]} ctx, compact at #{(st[:compact_ratio] * 100).round}%)#{reported}
          - **Messages**: #{st[:messages_count]}
          - **Daily chunks (#{st[:retention_days]}-day TTL)**: #{st[:daily_files].empty? ? '(none)' : st[:daily_files].join(', ')}
          - **MEMORY.md**: #{st[:long_term_exists] ? "`#{st[:long_term_file]}`" : '(not yet created)'}
        MD
        body += "\n#{ltm}" unless ltm.empty?
        emit_text(sid, session, body.strip)
      end

      def handle_compact_command(sid, session, reason_arg, cancel)
        reason = reason_arg.empty? ? "manual /compact" : reason_arg
        begin
          res = @memory.compact!(session.messages, reason: reason, async: true, cancel: cancel)
          if res[:compacted]
            session.last_usage = nil
            summary = "Memory compacted: #{res[:before_messages]} -> #{res[:after_messages]} messages (~#{res[:before_tokens]} -> ~#{res[:after_tokens]} tokens)"
            session.record_event("compaction", summary: summary)
            @agent.send_update(sid, { sessionUpdate: "compaction", summary: summary })
            emit_text(
              sid,
              session,
              "#{summary}\n- daily chunk: `#{res[:daily_path]}`\n- MEMORY.md updated: #{res[:long_term_updated]}"
            )
          else
            emit_text(sid, session, "Compaction skipped: #{res[:reason]}")
          end
        rescue StandardError => e
          emit_text(sid, session, "Compaction failed: #{e.message}")
        end
      end

      def handle_status_command(sid, session)
        mem = @memory.status(session.messages, last_usage: session.last_usage)
        lines = [
          "- agent: `#{self.class.name}` (< `Rgr::Agent::Base`)",
          "- provider: `#{@config.provider}` | model: `#{@config.model}` | thinking: `#{@config.thinking || 'default'}` | effort: `#{@config.reasoning_effort || 'default'}`",
          "- configured: #{@config.configured?} | boot_count: #{Rgr::Host.boot_count}",
          "- messages: #{session.messages.length} | tokens: ~#{mem[:estimated_tokens]}/#{mem[:compact_threshold]} tokens (#{mem[:usage_percent]}% of #{mem[:context_window]} ctx)",
          "- patches: #{Rgr::Agent.loaded_patches.length} loaded, #{Rgr::Agent.patch_errors.length} failed | timers: #{Rgr::Loop.timers.length}",
          "- entry: `#{Rgr::Agent.entry_file}`"
        ]
        if mem[:last_prompt_tokens]
          lines << "- last API prompt_tokens: #{mem[:last_prompt_tokens]} (cache_hit: #{mem[:cache_hit_tokens] || 0})"
        end
        if @last_boot_error
          lines << "- last_boot_error: #{@last_boot_error[:error]}"
        end
        emit_text(sid, session, lines.join("\n"))
      end

      def handle_timers_command(sid, session)
        list = Rgr::Loop.timers
        if list.empty?
          emit_text(sid, session, "No active background timers.")
        else
          rows = list.map do |t|
            err = t.last_error ? " | last_error: `#{t.last_error}`" : ""
            "- **##{t.id}** `#{t.name || '(unnamed)'}` (#{t.kind}, #{t.interval_ms}ms, runs=#{t.run_count}#{err})"
          end
          emit_text(sid, session, "### Active Background Timers\n#{rows.join("\n")}")
        end
      end

      def handle_patches_command(sid, session)
        loaded = Rgr::Agent.loaded_patches
        errors = Rgr::Agent.patch_errors
        lines = ["### RSI Patches (`#{Rgr::Agent.patches_dir}`)"]
        if loaded.empty? && errors.empty?
          lines << "No patch files found."
        else
          loaded.each { |p| lines << "- [ok] `#{p[:file]}`" }
          errors.each { |e| lines << "- [error] `#{e[:file]}`: #{e[:error]}" }
        end
        emit_text(sid, session, lines.join("\n"))
      end

      def handle_help_command(sid, session)
        custom = self.class.registered_commands.values.map do |c|
          c[:desc] ? "`#{c[:name]}` (#{c[:desc]})" : "`#{c[:name]}`"
        end
        base = "Built-in commands: `/status`, `/env`, `/memory`, `/compact [reason]`, `/timers`, `/patches`, `/source [name|Class#method]`, `/docs [name|search:<q>]`, `/eval <ruby>`, `/reset`, `/reboot`"
        msg = custom.empty? ? base : "#{base}\nCustom commands: #{custom.join(', ')}"
        emit_text(sid, session, msg)
      end

      def load_persisted_sessions
        dir = Rgr::Agent.sessions_dir
        return unless File.directory?(dir)
        Dir.glob("*.jsonl", base: dir).sort.each do |name|
          path = File.join(dir, name)
          sess = Session.load_from_disk(
            path,
            reboot_callback: method(:schedule_reboot),
            memory: @memory,
            ui: @ui,
            agent_runtime: self
          )
          @sessions[sess.id] = sess if sess
        end
      end

      def restore_from_snapshot(snapshot)
        return unless snapshot.is_a?(Hash)
        saved = snapshot["sessions"]
        return unless saved.is_a?(Hash)

        saved.each do |sid, data|
          next unless data.is_a?(Hash)
          existing = @sessions[sid.to_s]
          @sessions[sid.to_s] = Session.new(
            id: sid.to_s,
            cwd: data["cwd"] || Dir.pwd,
            messages: data["messages"],
            last_usage: data["last_usage"],
            title: data["title"] || existing&.title,
            updated_at: data["updated_at"] || existing&.updated_at,
            events: existing&.events,
            reboot_callback: method(:schedule_reboot),
            memory: @memory,
            ui: @ui,
            agent_runtime: self
          )
        end
      end

      def build_snapshot(note: nil)
        sessions_hash = {}
        @sessions.each { |sid, s| sessions_hash[sid] = s.to_snapshot }
        {
          "sessions" => sessions_hash,
          "note" => note,
          "rebooted_at" => Time.now.utc.iso8601
        }
      end

      def ensure_session(sid, cwd = nil)
        @active_sid = sid
        @sessions[sid] ||= Session.new(
          id: sid,
          cwd: cwd || Dir.pwd,
          reboot_callback: method(:schedule_reboot),
          memory: @memory,
          ui: @ui,
          agent_runtime: self
        )
      end

      def extract_prompt_text(prompt)
        return prompt.to_s unless prompt.is_a?(Array)
        prompt
          .select { |p| p.is_a?(Hash) && p["type"] == "text" }
          .map { |p| p["text"].to_s }
          .join("\n")
      end

      def trigger_deferred_reboot_if_pending
        return unless @pending_reboot
        req = @pending_reboot
        @pending_reboot = nil
        snapshot = build_snapshot(note: req[:note])
        entry = req[:entry]
        Rgr::Loop.spawn do
          Rgr::Loop.sleep(20)
          Rgr::Host.reboot!(entry: entry, state: snapshot)
        end
      end

      def wire_acp
        @agent.on_initialize do |_params|
          {
            protocolVersion: Rgr::Acp::PROTOCOL_VERSION,
            agentInfo: {
              name: "rgr-rsi-agent",
              version: Rgr::VERSION,
              bootCount: Rgr::Host.boot_count,
              provider: @config.provider,
              model: @config.model
            },
            agentCapabilities: { loadSession: true }
          }
        end

        @agent.on_new_session do |params|
          sid = "sess-#{SecureRandom.hex(4)}"
          cwd = params["cwd"] && !params["cwd"].to_s.empty? ? params["cwd"].to_s : Dir.pwd
          sess = ensure_session(sid, cwd)
          refresh_workspace_slot(sess)
          { sessionId: sid }
        end

        @agent.on_custom_request do |method, params|
          case method
          when "rgr/status"
            sess = current_session(params["sessionId"])
            build_status_hash(sess)
          when "rgr/session/list"
            list = @sessions.values
              .sort_by { |s| s.updated_at.to_s }
              .reverse
              .map(&:summary_hash)
            { sessions: list }
          when "rgr/session/replay"
            sid = params["sessionId"].to_s
            sess = ensure_session(sid)
            after_seq = params["afterSeq"].to_i
            refresh_workspace_slot(sess, notify: false)
            {
              sessionId: sess.id,
              events: sess.replay_since(after_seq),
              slots: @ui.snapshot,
              status: build_status_hash(sess)
            }
          when "rgr/ui/action"
            action = params["action"].to_s
            act_params = params["params"].is_a?(Hash) ? params["params"] : {}
            sid = params["sessionId"]
            @ui.dispatch_action(action, act_params, session_id: sid)
          else
            raise Rgr::Acp::RpcError.new(Rgr::Acp::METHOD_NOT_FOUND, "Method not found: #{method}")
          end
        end

        @agent.on_prompt do |params, cancel|
          sid = params["sessionId"].to_s
          session = ensure_session(sid)
          text = extract_prompt_text(params["prompt"])

          if session.title == "New Chat" && !text.strip.empty?
            clean = text.strip.gsub(/\s+/, " ")
            session.title = clean.length > 44 ? "#{clean[0, 44]}..." : clean
          end
          session.record_event("user_message", text: text)

          stop_reason =
            if text.start_with?("/")
              handle_slash_command(sid, session, text, cancel)
            else
              handle_llm_turn(sid, session, text, cancel)
            end

          session.record_event("turn_end", stopReason: stop_reason, usage: session.last_usage)
          refresh_workspace_slot(session)
          @agent.notify("rgr/status/update", build_status_hash(session))
          @agent.notify("rgr/sessions/updated", {})

          trigger_deferred_reboot_if_pending
          { stopReason: stop_reason }
        end
      end
    end

    # Convenience alias
    Runtime = Base
  end
end

# Backwards-compatible top-level alias
RgrAgent = Rgr::Agent
