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
    # Rails `ActiveSupport::Concern`-style mixin helper for `Rgr::Agent::Base`.
    #
    #   module StockWatch
    #     extend Rgr::Agent::Concern
    #
    #     included do
    #       cron "*/10 9-14 * * 1-5", name: "stock_tick" do on_stock_tick end
    #       command "/xf", desc: "Stock quote" do |args| format_stock(args) end
    #     end
    #
    #     private
    #     def on_stock_tick; ...; end
    #   end
    #
    #   class Agent < Rgr::Agent::Base
    #     include StockWatch
    #   end
    module Concern
      def included(base = nil, &block)
        if base.nil?
          raise ArgumentError, "included requires a block" unless block
          @_rgr_included_blocks ||= []
          @_rgr_included_blocks << block
        else
          super
          (@_rgr_included_blocks || []).each { |blk| base.class_eval(&blk) }
          if const_defined?(:ClassMethods, false)
            base.extend(const_get(:ClassMethods))
          end
        end
      end

      def class_methods(&block)
        raise ArgumentError, "class_methods requires a block" unless block
        mod = const_defined?(:ClassMethods, false) ? const_get(:ClassMethods) : const_set(:ClassMethods, Module.new)
        mod.module_eval(&block)
      end
    end

    class Base
      include Rgr::UI::Helper
      include Rgr::Agent::DefaultUI

      attr_reader :config, :llm, :memory, :acp_agent, :ui, :sessions

      # ---------- Rails-style Class-Level Metaprogramming DSL ----------

      @registered_commands = {}
      @registered_actions = {}
      @registered_slots = []
      @registered_apps = []
      @registered_timers = []
      @registered_crons = []
      @registered_watchers = []
      @registered_subscriptions = []
      @before_turn_hooks = []
      @after_turn_hooks = []
      @before_tool_hooks = []
      @after_tool_hooks = []
      @registered_eval_helpers = {}
      @registered_prompt_sections = []
      @memory_spec = { class: Memory, mixins: [], options: {} }

      class << self
        def inherited(subclass)
          super
          subclass.instance_variable_set(:@registered_commands, registered_commands.dup)
          subclass.instance_variable_set(:@registered_actions, registered_actions.dup)
          subclass.instance_variable_set(:@registered_slots, registered_slots.dup)
          subclass.instance_variable_set(:@registered_apps, registered_apps.dup)
          subclass.instance_variable_set(:@registered_timers, registered_timers.dup)
          subclass.instance_variable_set(:@registered_crons, registered_crons.dup)
          subclass.instance_variable_set(:@registered_watchers, registered_watchers.dup)
          subclass.instance_variable_set(:@registered_subscriptions, registered_subscriptions.dup)
          subclass.instance_variable_set(:@before_turn_hooks, before_turn_hooks.dup)
          subclass.instance_variable_set(:@after_turn_hooks, after_turn_hooks.dup)
          subclass.instance_variable_set(:@before_tool_hooks, before_tool_hooks.dup)
          subclass.instance_variable_set(:@after_tool_hooks, after_tool_hooks.dup)
          subclass.instance_variable_set(:@registered_eval_helpers, registered_eval_helpers.dup)
          subclass.instance_variable_set(:@registered_prompt_sections, registered_prompt_sections.dup)
          cur_mem = memory_spec
          subclass.instance_variable_set(
            :@memory_spec,
            {
              class: cur_mem[:class],
              mixins: cur_mem[:mixins].dup,
              options: cur_mem[:options].dup
            }
          )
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

        def registered_apps
          @registered_apps ||= []
        end

        def registered_timers
          @registered_timers ||= []
        end

        def registered_crons
          @registered_crons ||= []
        end

        def registered_watchers
          @registered_watchers ||= []
        end

        def registered_subscriptions
          @registered_subscriptions ||= []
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

        def memory_spec
          @memory_spec ||= { class: Memory, mixins: [], options: {} }
        end

        # Configure the Memory class (subclass of `Rgr::Agent::Memory`), optional mixin module,
        # and/or pi-style compaction options (`reserve_tokens:`, `keep_recent_tokens:`,
        # `auto_compact:`, `retention_days:`).
        #
        #   class ProjectMemory < Rgr::Agent::Memory
        #     def compaction_prompt
        #       super + "\nPreserve all key file paths and architectural decisions."
        #     end
        #   end
        #
        #   class Agent < Rgr::Agent::Base
        #     memory ProjectMemory, reserve_tokens: 150_000, keep_recent_tokens: 20_000
        #   end
        MEMORY_BUILTIN_OPTIONS = [:auto_compact, :reserve_tokens, :keep_recent_tokens, :retention_days].freeze

        def memory(impl = nil, **opts)
          spec = memory_spec
          if impl.is_a?(Class)
            unless impl <= Memory
              raise ArgumentError, "memory class must inherit from Rgr::Agent::Memory (got #{impl})"
            end
            spec[:class] = impl
          elsif impl.is_a?(Module)
            spec[:mixins] << impl unless spec[:mixins].include?(impl)
          elsif !impl.nil?
            raise ArgumentError, "memory expects a Rgr::Agent::Memory subclass, Module mixin, or nil"
          end
          unless opts.empty?
            if spec[:class] == Memory
              unknown = opts.keys.reject { |k| MEMORY_BUILTIN_OPTIONS.include?(k.to_sym) }
              unless unknown.empty?
                raise ArgumentError, "unknown memory option(s): #{unknown.join(', ')} (supported: #{MEMORY_BUILTIN_OPTIONS.join(', ')})"
              end
            end
            spec[:options].merge!(opts)
          end
          spec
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

        # Declare an RSI Mini-App rendered in the collapsible / fullscreen Right Workbench
        # with a compact 1-line launcher entry (title + live badge) in the left sidebar.
        #
        #   app :stock_tech, title: "科大讯飞 002230", subtitle: "日线技术面",
        #       icon: :chart, badge: ->(_s) { ["-1.60%", :danger] } do |session|
        #     card { ... }
        #   end
        def app(id, title:, subtitle: nil, icon: :grid, order: 50, badge: nil, badge_tone: :neutral, &block)
          raise ArgumentError, "app requires a block" unless block
          spec = {
            id: id.to_s,
            title: title.to_s,
            subtitle: subtitle ? subtitle.to_s : nil,
            icon: icon ? icon.to_sym : :grid,
            order: order.to_i,
            badge: badge,
            badge_tone: badge_tone ? badge_tone.to_sym : :neutral,
            block: block
          }
          idx = registered_apps.index { |a| a[:id] == spec[:id] }
          if idx
            registered_apps[idx] = spec
          else
            registered_apps << spec
          end
          spec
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

        # Declare a 5-field wall-clock cron job (`min hour dom month dow` or `@hourly`/`@daily`/`@weekly`/`@monthly`).
        def cron(expression, name: nil, &block)
          raise ArgumentError, "cron requires a block" unless block
          spec = { expression: expression.to_s, name: name ? name.to_s : nil, block: block }
          if spec[:name]
            idx = registered_crons.index { |c| c[:name] == spec[:name] }
            if idx
              registered_crons[idx] = spec
              return spec
            end
          end
          registered_crons << spec
        end

        # Declare an OS-native filesystem watcher (`inotify`/`FSEvents`/`ReadDirectoryChangesW`)
        # auto-started on boot with zero idle polling.
        #   watch ".rgr/data", recursive: true, debounce_ms: 150, name: "data_watch" do |ev|
        #     publish("data:changed", ev[:paths])
        #   end
        def watch(path, recursive: false, debounce_ms: 120, name: nil, &block)
          raise ArgumentError, "watch requires a block" unless block
          spec = {
            path: path.to_s,
            recursive: !!recursive,
            debounce_ms: debounce_ms.to_i,
            name: name ? name.to_s : nil,
            block: block
          }
          if spec[:name]
            idx = registered_watchers.index { |w| w[:name] == spec[:name] }
            if idx
              registered_watchers[idx] = spec
              return spec
            end
          end
          registered_watchers << spec
        end

        # Declare a Pub/Sub subscription on `Rgr::Bus` auto-wired on boot.
        def on(pattern, name: nil, once: false, &block)
          raise ArgumentError, "on requires a block" unless block
          spec = { pattern: pattern, name: name ? name.to_s : nil, once: !!once, block: block }
          if spec[:name]
            idx = registered_subscriptions.index { |s| s[:name] == spec[:name] }
            if idx
              registered_subscriptions[idx] = spec
              return spec
            end
          end
          registered_subscriptions << spec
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
        @open_app_id = nil
        @pending_reboot = nil
        @bg_cancels = {}
        @oauth_watchers = {}
        @pending_tool_state = {}
        @last_boot_error = Rgr::Host.last_boot_error

        init_store
        load_persisted_sessions
        restore_from_snapshot(Rgr::Host.restored_state)
        setup_ui
        setup_oauth_hook
        wire_acp
      end

      def build_config
        Config.new
      end

      def logger
        Rgr.logger
      end

      def build_llm(config)
        ResponsesClient.new(config)
      end

      def build_memory(config:, llm:)
        spec = self.class.memory_spec
        mem_cls = spec[:class] || Memory
        opts = spec[:options] || {}
        mem = opts.empty? ? mem_cls.new(config: config, llm: llm) : mem_cls.new(config: config, llm: llm, **opts)
        (spec[:mixins] || []).each { |mod| mem.extend(mod) }
        mem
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

      # Override in subclass with `super` to register Pub/Sub subscriptions on boot.
      def setup_subscriptions
        self.class.registered_subscriptions.each do |spec|
          Rgr::Bus.subscribe(spec[:pattern], name: spec[:name], once: spec[:once]) do |event|
            instance_exec(event, &spec[:block])
          end
        end
      end

      # Override in subclass with `super` to start additional non-blocking timers/crons on boot.
      def setup_timers
        self.class.registered_timers.each do |spec|
          Rgr::Loop.set_interval(spec[:interval_ms], name: spec[:name], immediate: spec[:immediate]) do |timer|
            instance_exec(timer, &spec[:block])
          end
        end
        self.class.registered_crons.each do |spec|
          Rgr::Loop.cron(spec[:expression], name: spec[:name]) do |timer|
            instance_exec(timer, &spec[:block])
          end
        end
      end

      # Override in subclass with `super` to start additional OS-native file watchers on boot.
      def setup_watchers
        self.class.registered_watchers.each do |spec|
          begin
            Rgr::Loop.watch(
              spec[:path],
              recursive: spec[:recursive],
              debounce_ms: spec[:debounce_ms],
              name: spec[:name]
            ) do |event, handle|
              if spec[:block].arity == 1
                instance_exec(event, &spec[:block])
              else
                instance_exec(event, handle, &spec[:block])
              end
            end
          rescue StandardError => e
            Rgr.log("watch (#{spec[:name] || spec[:path]}) start error: #{e.message}")
          end
        end
      end

      def serve
        setup_subscriptions
        setup_timers
        setup_watchers
        publish(
          "agent:booted",
          {
            boot_count: Rgr::Host.boot_count,
            agent_class: self.class.name,
            model: @config.model
          },
          source: "Rgr::Agent::Base"
        )
        if Rgr::Host.boot_count > 1
          sess = current_session
          refresh_workspace_slot(sess, notify: false)
          @ui.sync_ui!(
            apps: apps_manifest(sess),
            status: build_status_hash(sess),
            rebooted: true
          )
          @agent.notify("rgr/sessions/updated", {})
        end
        @agent.serve
      end

      # ---------- Pub/Sub & Background Turn Helpers ----------

      def publish(topic, payload = nil, source: self.class.name)
        Rgr::Bus.publish(topic, payload, source: source)
      end

      def publish_sync(topic, payload = nil, source: self.class.name)
        Rgr::Bus.publish_sync(topic, payload, source: source)
      end

      def subscribe(pattern, name: nil, once: false, replace: true, &block)
        Rgr::Bus.subscribe(pattern, name: name, once: once, replace: replace) do |event|
          instance_exec(event, &block)
        end
      end

      def unsubscribe(id_or_name)
        Rgr::Bus.unsubscribe(id_or_name)
      end

      # Enqueue a proactive LLM (or slash-command) turn from any background timer,
      # cron job, or Pub/Sub subscriber. Runs on a detached Fiber, serializes cleanly
      # against user turns via per-session `with_turn_lock`, and respects Web UI Stop.
      def trigger_turn(prompt_text, session_id: nil, new_session: false, title: nil, source: "background")
        text = prompt_text.to_s
        raise ArgumentError, "trigger_turn requires non-empty prompt text" if text.strip.empty?

        sess =
          if new_session
            sid = "sess-#{SecureRandom.hex(4)}"
            s = ensure_session(sid, Dir.pwd)
            s.title = title.to_s unless title.nil? || title.to_s.strip.empty?
            publish("session:created", { session_id: sid, cwd: s.cwd, source: source }, source: "Rgr::Agent::Base")
            s
          elsif session_id && !session_id.to_s.empty?
            ensure_session(session_id.to_s)
          else
            existing = current_session
            if existing
              existing
            else
              sid = "sess-#{SecureRandom.hex(4)}"
              s = ensure_session(sid, Dir.pwd)
              s.title = title.to_s unless title.nil? || title.to_s.strip.empty?
              publish("session:created", { session_id: sid, cwd: s.cwd, source: source }, source: "Rgr::Agent::Base")
              s
            end
          end

        sid = sess.id
        bg_cancel = Rgr::CancelToken.new
        (@bg_cancels[sid] ||= []) << bg_cancel

        Rgr::Loop.spawn(cancel: bg_cancel) do
          begin
            sess.with_turn_lock(bg_cancel) do
              break if bg_cancel.cancelled?
              if sess.title == "New Chat" && !text.strip.empty?
                clean = text.strip.gsub(/\s+/, " ")
                sess.title = clean.length > 44 ? "#{clean[0, 44]}..." : clean
              end
              sess.record_event("user_message", text: text)
              @agent.notify("rgr/sessions/updated", {})

              stop_reason =
                if text.start_with?("/")
                  handle_slash_command(sid, sess, text, bg_cancel)
                else
                  handle_llm_turn(sid, sess, text, bg_cancel)
                end

              sess.record_event("turn_end", stopReason: stop_reason, usage: sess.last_usage)
              @agent.send_update(sid, { sessionUpdate: "turn_end", stopReason: stop_reason })
              refresh_workspace_slot(sess)
              @agent.notify("rgr/status/update", build_status_hash(sess, busy: false))
              trigger_deferred_reboot_if_pending
            end
            @agent.notify("rgr/sessions/updated", {})
          rescue Rgr::Loop::CancelledError
            # Cancelled cleanly by user Stop button.
            sess.record_event("turn_end", stopReason: "cancelled", usage: sess.last_usage)
            @agent.send_update(sid, { sessionUpdate: "turn_end", stopReason: "cancelled" })
            @agent.notify("rgr/status/update", build_status_hash(sess, busy: false))
            @agent.notify("rgr/sessions/updated", {})
          rescue StandardError, ScriptError => e
            Rgr.log("trigger_turn (#{source}) failed: #{e.class}: #{e.message}")
            sess.record_event("turn_end", stopReason: "error", usage: sess.last_usage)
            @agent.send_update(sid, { sessionUpdate: "turn_end", stopReason: "error" })
            @agent.notify("rgr/status/update", build_status_hash(sess, busy: false))
            @agent.notify("rgr/sessions/updated", {})
            publish("turn:error", { session_id: sid, source: source, error: "#{e.class}: #{e.message}" }, source: "Rgr::Agent::Base")
          ensure
            list = @bg_cancels[sid]
            if list
              list.delete(bg_cancel)
              @bg_cancels.delete(sid) if list.empty?
            end
          end
        end

        { session_id: sid, queued: true, source: source }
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

      def config_for(session = nil)
        sess = session || current_session
        @config.for_session(model_key: sess&.model_key, effort: sess&.effort)
      end

      def build_status_hash(session = nil, busy: nil)
        sess = session || current_session
        cfg = config_for(sess)
        msgs = sess ? sess.messages : []
        usage = sess ? sess.last_usage : nil
        mem = @memory.status(msgs, last_usage: usage, config: cfg)
        env = ShellEnv.snapshot(sess ? sess.cwd : Dir.pwd)
        is_busy = busy.nil? ? (sess ? sess.busy? : false) : !!busy
        {
          "sessionId" => sess ? sess.id : nil,
          "model" => cfg.model,
          "modelAlias" => cfg.model_alias,
          "modelDisplay" => cfg.display_name,
          "provider" => cfg.provider,
          "activeModelKey" => cfg.active_model_key,
          "baseUrl" => cfg.base_url,
          "models" => @config.available_models(active_key: cfg.active_model_key),
          "thinking" => cfg.thinking || "enabled",
          "supportsThinking" => cfg.supports_thinking?,
          "vision" => cfg.vision?,
          "filesApi" => cfg.files_api?,
          "reasoningEffort" => cfg.effective_effort,
          "bootCount" => Rgr::Host.boot_count,
          "version" => Rgr::VERSION,
          "configured" => cfg.configured?,
          "busy" => is_busy,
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
        elsif cmd_name == "/model" || cmd_name == "/models"
          handle_model_command(sid, session, cmd_args)
        elsif cmd_name == "/effort" || cmd_name == "/thinking"
          handle_effort_command(sid, session, cmd_args)
        elsif cmd_name == "/logs"
          handle_logs_command(sid, session, cmd_args)
        elsif cmd_name == "/oauth"
          handle_oauth_command(sid, session, cmd_args)
        elsif cmd_name == "/timers"
          handle_timers_command(sid, session)
        elsif cmd_name == "/bus"
          handle_bus_command(sid, session)
        elsif cmd_name == "/patches"
          handle_patches_command(sid, session)
        elsif cmd_name == "/search"
          handle_search_command(sid, session, cmd_args)
        elsif cmd_name == "/delete-session"
          target_sid = cmd_args.empty? ? sid : cmd_args
          if delete_session!(target_sid)
            emit_text(sid, session, "Deleted session `#{target_sid}`.") if target_sid != sid
          else
            emit_text(sid, session, "Session `#{target_sid}` not found.")
          end
        elsif cmd_name == "/rename"
          if cmd_args.strip.empty?
            emit_text(sid, session, "Usage: `/rename <new title>`")
          else
            summary = rename_session!(sid, cmd_args)
            emit_text(sid, session, summary ? "Session renamed to `#{summary['title']}`." : "Session `#{sid}` not found.")
          end
        elsif cmd_name == "/reset-eval"
          Rgr::Sandbox.restart!(sid) if defined?(Rgr::Sandbox)
          emit_text(sid, session, "Isolated `code_eval` Ruby VM restarted (fresh Binding & globals).")
        elsif cmd_name == "/reset"
          session.clear_history!
          Rgr::Sandbox.restart!(sid) if defined?(Rgr::Sandbox)
          emit_text(sid, session, "Session history cleared and `code_eval` VM restarted.")
        elsif cmd_name == "/reboot"
          emit_text(sid, session, schedule_reboot(note: "user /reboot"))
        else
          handle_help_command(sid, session)
        end
        "end_turn"
      end

      MAX_INLINE_TEXT_ATTACHMENT_BYTES = 32 * 1024
      MAX_VISION_IMAGE_BYTES = 15 * 1024 * 1024
      MAX_VISION_TOTAL_BYTES = 24 * 1024 * 1024
      MAX_RETAINED_IMAGE_TURNS = 2
      VISION_IMAGE_MIMES = %w[image/png image/jpeg image/webp image/gif].freeze

      def handle_llm_turn(sid, session, text, cancel, attachments: [])
        # Freeze this turn's resolved model & effort so concurrent sessions or mid-turn
        # manual switches never cross-contaminate an in-flight tool-calling loop.
        turn_cfg = config_for(session)
        unless turn_cfg.configured?
          key_name = turn_cfg.api_key_env.to_s.empty? ? "API key" : turn_cfg.api_key_env
          emit_text(
            sid,
            session,
            "#{key_name} is not configured for `#{turn_cfg.active_model_key}` (`#{turn_cfg.base_url}`).\n" \
            "Open **Models** in the Web UI (or run `/model` to switch providers, or `rgr secrets --global set #{key_name} sk-...`)."
          )
          return "end_turn"
        end

        run_hooks(self.class.before_turn_hooks, sid, session, text)
        publish("turn:started", { session_id: sid, text: text[0, 200], attachments: attachments.length }, source: "Rgr::Agent::Base")

        llm_content = build_user_llm_content(text, attachments, cancel: cancel, config: turn_cfg)
        session.messages << { "role" => "user", "content" => llm_content }
        prune_old_inline_images!(session, keep: MAX_RETAINED_IMAGE_TURNS)
        system_prompt = build_system_prompt(session: session)
        begin
          system_prompt = maybe_auto_compact(sid, session, system_prompt, cancel, reason: "auto context threshold", config: turn_cfg)
        rescue Rgr::Loop::CancelledError
          return "cancelled"
        end

        round = 0
        total_tools = 0
        final_text = +""
        max_rounds = turn_cfg.max_tool_rounds # 0 = unlimited

        loop do
          break if cancel.cancelled?
          break if max_rounds > 0 && round >= max_rounds
          round += 1

          if round > 1
            begin
              system_prompt = maybe_auto_compact(sid, session, system_prompt, cancel, reason: "mid-turn auto context threshold", config: turn_cfg)
            rescue Rgr::Loop::CancelledError
              return "cancelled"
            end
          end

          overflow_retried = false
          begin
            turn = @llm.stream_turn(
              system_prompt: system_prompt,
              messages: session.messages,
              cancel: cancel,
              config: turn_cfg,
              on_text: ->(chunk) { emit_text(sid, session, chunk) },
              on_thought: ->(chunk) { emit_thought(sid, session, chunk) }
            )
          rescue Rgr::Loop::CancelledError
            return "cancelled"
          rescue StandardError => e
            if !overflow_retried && @memory.context_overflow_error?(e)
              overflow_retried = true
              begin
                recovered = recover_from_overflow(sid, session, cancel, config: turn_cfg)
              rescue Rgr::Loop::CancelledError
                return "cancelled"
              end
              if recovered
                system_prompt = recovered
                retry
              end
            end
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

          if turn[:tool_calls].empty?
            if turn[:finish_reason] == "length"
              note =
                if turn[:text].empty?
                  "\n[Output stopped at max_tokens=#{turn_cfg.max_tokens} during reasoning before replying. Raise or remove DEEPSEEK_MAX_TOKENS/LLM_MAX_TOKENS in `.rgr/.env` (default 65536), or send \"继续\".]"
                else
                  "\n\n[Output truncated at max_tokens=#{turn_cfg.max_tokens}]"
                end
              emit_text(sid, session, note)
            elsif turn[:text].empty? && final_text.empty?
              emit_text(sid, session, "\n[Model returned no text (finish_reason=#{turn[:finish_reason] || 'unknown'})]")
            end
            break
          end

          round_budget = { image_bytes: 0 }
          recorded_tool_ids = {}
          begin
            turn[:tool_calls].each do |tc|
              if cancel.cancelled?
                session.messages << {
                  "role" => "tool",
                  "tool_call_id" => tc[:id],
                  "content" => "Cancelled by user (skipped before execution)"
                }
                recorded_tool_ids[tc[:id]] = true
                next
              end
              total_tools += 1
              @pending_tool_state[sid] = { attachments: [], budget: round_budget, config: turn_cfg }
              tool_atts = []
              begin
                output = execute_tool_call(sid, session, tc, cancel: cancel)
              ensure
                state = @pending_tool_state.delete(sid)
                tool_atts = state ? state[:attachments] : []
              end
              tool_msg = {
                "role" => "tool",
                "tool_call_id" => tc[:id],
                "content" => output
              }
              tool_msg["_attachments"] = tool_atts unless tool_atts.empty?
              session.messages << tool_msg
              recorded_tool_ids[tc[:id]] = true
              prune_old_inline_images!(session, keep: MAX_RETAINED_IMAGE_TURNS) unless tool_atts.empty?
            end
          ensure
            # Never leave an assistant `tool_calls` entry without matching `role: "tool"` outputs
            # (otherwise Responses API permanently rejects every future turn with HTTP 400).
            turn[:tool_calls].each do |tc|
              next if recorded_tool_ids[tc[:id]]
              session.messages << {
                "role" => "tool",
                "tool_call_id" => tc[:id],
                "content" => "Cancelled or interrupted before producing output"
              }
              recorded_tool_ids[tc[:id]] = true
            end
          end
        end

        if max_rounds > 0 && round >= max_rounds
          emit_text(sid, session, "\n[Stopped after reaching max tool rounds (#{max_rounds})]")
        end

        stop_reason = cancel.cancelled? ? "cancelled" : "end_turn"
        @memory.record_turn!(user_text: text, assistant_text: final_text, tool_count: total_tools) unless cancel.cancelled?
        run_hooks(self.class.after_turn_hooks, sid, session, text, stop_reason)
        publish(
          "turn:completed",
          { session_id: sid, stop_reason: stop_reason, tool_count: total_tools },
          source: "Rgr::Agent::Base"
        )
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
        publish("tool:started", { session_id: sid, call_id: call_id, preview: code.lines.first.to_s.strip[0, 80] }, source: "Rgr::Agent::Base")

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
          if defined?(Rgr::Sandbox)
            res = Rgr::Sandbox.eval_async(
              session_id: sid,
              cwd: session.cwd,
              rgr_dir: Rgr::Agent.rgr_dir,
              entry_file: Rgr::Agent.entry_file,
              code: code,
              timeout_ms: timeout_ms,
              helper_names: self.class.registered_eval_helpers.keys,
              cancel: eval_cancel
            ) do |op, args|
              handle_sandbox_proxy(sid, session, op, args, eval_cancel)
            end
            rendered = Rgr::Agent.truncate_output(res[:output].to_s)
            ok = !!res[:ok]
            status_str = ok ? "completed" : "failed"
            session.record_event("tool_call_update", toolCallId: call_id, status: status_str, rawOutput: rendered)
            @agent.send_tool_call_update(sid, tool_call_id: call_id, status: status_str, raw_output: rendered)
            run_hooks(self.class.after_tool_hooks, sid, session, code, rendered, ok)
            publish(
              "tool:completed",
              ok ? { session_id: sid, call_id: call_id, ok: true } : { session_id: sid, call_id: call_id, ok: false, error: rendered[0, 200] },
              source: "Rgr::Agent::Base"
            )
            return [rendered, ok]
          end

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
          publish("tool:completed", { session_id: sid, call_id: call_id, ok: true }, source: "Rgr::Agent::Base")
          [rendered, true]
        rescue Rgr::Loop::CancelledError, Rgr::EvalCancelledError
          msg = "Cancelled by user"
          session.record_event("tool_call_update", toolCallId: call_id, status: "failed", rawOutput: msg)
          @agent.send_tool_call_update(sid, tool_call_id: call_id, status: "failed", raw_output: msg)
          run_hooks(self.class.after_tool_hooks, sid, session, code, msg, false)
          publish("tool:completed", { session_id: sid, call_id: call_id, ok: false, error: msg }, source: "Rgr::Agent::Base")
          [msg, false]
        rescue Rgr::Loop::TimeoutError, Rgr::EvalTimeoutError
          msg = "Timed out after #{timeout_ms}ms (pass a higher `timeout_ms` or split into smaller batches)"
          session.record_event("tool_call_update", toolCallId: call_id, status: "failed", rawOutput: msg)
          @agent.send_tool_call_update(sid, tool_call_id: call_id, status: "failed", raw_output: msg)
          run_hooks(self.class.after_tool_hooks, sid, session, code, msg, false)
          publish("tool:completed", { session_id: sid, call_id: call_id, ok: false, error: msg }, source: "Rgr::Agent::Base")
          [msg, false]
        rescue StandardError, ScriptError => e
          bt = e.backtrace ? e.backtrace.first(5).join("\n  ") : ""
          err_text = bt.empty? ? "#{e.class}: #{e.message}" : "#{e.class}: #{e.message}\n  #{bt}"
          err_text = Rgr::Agent.truncate_output(err_text)
          session.record_event("tool_call_update", toolCallId: call_id, status: "failed", rawOutput: err_text)
          @agent.send_tool_call_update(sid, tool_call_id: call_id, status: "failed", raw_output: err_text)
          run_hooks(self.class.after_tool_hooks, sid, session, code, err_text, false)
          publish("tool:completed", { session_id: sid, call_id: call_id, ok: false, error: e.message }, source: "Rgr::Agent::Base")
          [err_text, false]
        ensure
          eval_cancel.cancel!
        end
      end

      def handle_sandbox_proxy(sid, session, op, args, cancel)
        p = args.is_a?(Hash) ? args : {}
        case op
        when "ui_emit_card"
          target_sid = p["session_id"] && !p["session_id"].to_s.empty? ? p["session_id"].to_s : sid
          @ui.emit_card(target_sid, Rgr::UI::SafeHtml.new(p["html"].to_s), title: p["title"])
          nil
        when "ui_toast"
          @ui.toast(p["message"].to_s, level: (p["level"] || "info").to_sym)
          nil
        when "ui_open_inspector"
          @ui.open_inspector(title: p["title"].to_s, html: Rgr::UI::SafeHtml.new(p["html"].to_s))
          nil
        when "ui_close_inspector"
          @ui.close_inspector
          nil
        when "ui_render_slot"
          @ui.render_slot(
            (p["area"] || "sidebar").to_sym,
            id: p["id"].to_s,
            title: p["title"],
            order: (p["order"] || 50).to_i,
            notify: p["notify"] != false,
            html: Rgr::UI::SafeHtml.new(p["html"].to_s)
          )
          nil
        when "ui_clear_slot"
          @ui.clear_slot((p["area"] || "sidebar").to_sym, id: p["id"].to_s)
          nil
        when "ui_open_app"
          open_app(p["id"].to_s, session_id: p["session_id"] || sid)
          nil
        when "ui_refresh_app"
          refresh_app(p["id"].to_s, session_id: p["session_id"] || sid, open: !!p["open"])
          nil
        when "ui_stream"
          act = p["action"].to_s
          if act == "remove"
            @ui.stream(:remove, target: p["target"].to_s)
          else
            @ui.stream(act, target: p["target"].to_s, html: Rgr::UI::SafeHtml.new(p["html"].to_s))
          end
          nil
        when "ui_reload_plugins"
          @ui.reload_plugins!(force: !!p["force"])
          nil
        when "bus_publish"
          publish(p["topic"].to_s, p["payload"], source: p["source"] || "code_eval")
          nil
        when "bus_publish_sync"
          publish_sync(p["topic"].to_s, p["payload"], source: p["source"] || "code_eval").to_h
        when "trigger_turn"
          trigger_turn(
            p["prompt"].to_s,
            session_id: p["session_id"],
            new_session: !!p["new_session"],
            title: p["title"],
            source: p["source"] || "code_eval"
          )
        when "remember"
          @memory.remember!(p["fact"].to_s)
        when "memory_status"
          @memory.status(session.messages, last_usage: session.last_usage)
        when "compact_memory"
          res = @memory.compact!(session.messages, reason: p["reason"], instruction: p["instruction"], async: true, cancel: cancel)
          session.last_usage = nil if res[:compacted]
          res
        when "self_reboot"
          schedule_reboot(note: p["note"], entry: p["entry"])
        when "oauth_watch"
          start_oauth_watcher(
            provider: p["provider"].to_s,
            state: p["state"].to_s,
            timeout: (p["timeout"] || 600).to_i,
            auto_resume: p.key?("auto_resume") ? !!p["auto_resume"] : true,
            resume_prompt: p["resume_prompt"],
            session_id: p["session_id"] || sid
          )
          true
        when "inspect_image"
          inspect_image_for_session(
            sid,
            session,
            p["path"].to_s,
            label: p["label"],
            cancel: cancel
          )
        when "inspect_file"
          inspect_file_for_session(
            sid,
            session,
            p["path"].to_s,
            purpose: p["purpose"] || :auto,
            label: p["label"],
            cancel: cancel
          )
        when "eval_helper"
          h_name = p["name"].to_s.to_sym
          blk = self.class.registered_eval_helpers[h_name]
          raise NoMethodError, "unknown eval_helper `#{h_name}`" unless blk
          instance_exec(*(p["args"].is_a?(Array) ? p["args"] : []), &blk)
        else
          raise ArgumentError, "unknown sandbox proxy op `#{op}`"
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

      def maybe_auto_compact(sid, session, system_prompt, cancel, reason:, config: nil)
        cfg = config || config_for(session)
        return system_prompt unless @memory.should_compact?(
          session.messages,
          system_prompt: system_prompt,
          last_prompt_tokens: session.last_prompt_tokens,
          config: cfg
        )

        res = @memory.compact!(session.messages, reason: reason, async: true, cancel: cancel, config: cfg)
        if res[:compacted]
          session.last_usage = nil
          summary = "Auto-compacted #{res[:before_messages]} -> #{res[:after_messages]} messages (~#{res[:before_tokens]} -> ~#{res[:after_tokens]} tokens)"
          session.record_event("compaction", summary: summary)
          @agent.send_update(sid, { sessionUpdate: "compaction", summary: summary })
          @agent.notify("rgr/status/update", build_status_hash(session))
          publish("memory:compacted", res.merge(session_id: sid, reason: reason), source: "Rgr::Agent::Memory")
          return build_system_prompt(session: session)
        end
        system_prompt
      rescue Rgr::Loop::CancelledError => e
        raise e
      rescue StandardError => e
        Rgr.log("auto compaction failed: #{e.message}")
        system_prompt
      end

      def recover_from_overflow(sid, session, cancel, config: nil)
        cfg = config || config_for(session)
        res = @memory.compact!(session.messages, reason: "context overflow recovery", async: true, cancel: cancel, config: cfg)
        return nil unless res[:compacted]
        session.last_usage = nil
        summary = "Overflow recovery compacted #{res[:before_messages]} -> #{res[:after_messages]} messages (~#{res[:before_tokens]} -> ~#{res[:after_tokens]} tokens)"
        session.record_event("compaction", summary: summary)
        @agent.send_update(sid, { sessionUpdate: "compaction", summary: summary })
        @agent.notify("rgr/status/update", build_status_hash(session))
        publish("memory:compacted", res.merge(session_id: sid, reason: "context overflow recovery"), source: "Rgr::Agent::Memory")
        build_system_prompt(session: session)
      rescue Rgr::Loop::CancelledError => e
        raise e
      rescue StandardError => e
        Rgr.log("overflow recovery compaction failed: #{e.message}")
        nil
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
        st = @memory.status(session.messages, last_usage: session.last_usage, config: config_for(session))
        ltm = @memory.read_long_term
        reported = st[:last_prompt_tokens] ? " (last API prompt_tokens: #{st[:last_prompt_tokens]}, cache_hit: #{st[:cache_hit_tokens] || 0})" : ""
        auto_label = st[:auto_compact] ? "#{st[:compact_threshold]} tok (reserve #{st[:reserve_tokens]}, keep #{st[:keep_recent_tokens]})" : "disabled (manual /compact only)"
        body = <<~MD
          ### Memory Status (`#{st[:memory_class]}`)
          - **Tokens**: ~#{st[:estimated_tokens]} / #{st[:compact_threshold]} compact (#{st[:usage_percent]}% of #{st[:context_window]} ctx)#{reported}
          - **Auto-Compact**: #{auto_label}
          - **Messages**: #{st[:messages_count]}
          - **Daily chunks (#{st[:retention_days]}-day TTL)**: #{st[:daily_files].empty? ? '(none)' : st[:daily_files].join(', ')}
          - **MEMORY.md**: #{st[:long_term_exists] ? "`#{st[:long_term_file]}`" : '(not yet created)'}
        MD
        body += "\n#{ltm}" unless ltm.empty?
        emit_text(sid, session, body.strip)
      end

      def handle_compact_command(sid, session, instruction_arg, cancel)
        instruction = instruction_arg.to_s.strip
        reason = instruction.empty? ? "manual /compact" : "manual /compact: #{instruction}"
        begin
          res = @memory.compact!(
            session.messages,
            reason: reason,
            instruction: instruction.empty? ? nil : instruction,
            async: true,
            cancel: cancel,
            config: config_for(session)
          )
          if res[:compacted]
            session.last_usage = nil
            summary = "Memory compacted: #{res[:before_messages]} -> #{res[:after_messages]} messages (~#{res[:before_tokens]} -> ~#{res[:after_tokens]} tokens)"
            session.record_event("compaction", summary: summary)
            @agent.send_update(sid, { sessionUpdate: "compaction", summary: summary })
            publish("memory:compacted", res.merge(session_id: sid, reason: reason), source: "Rgr::Agent::Memory")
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
        cfg = config_for(session)
        mem = @memory.status(session.messages, last_usage: session.last_usage, config: cfg)
        lines = [
          "- agent: `#{self.class.name}` (< `Rgr::Agent::Base`) | memory: `#{mem[:memory_class]}`",
          "- provider: `#{cfg.provider}` | model: `#{cfg.model}` | base_url: `#{cfg.base_url}` | effort: `#{cfg.effective_effort}` | vision: #{cfg.vision?} | files_api: #{cfg.files_api?}",
          "- configured: #{cfg.configured?} | boot_count: #{Rgr::Host.boot_count}",
          "- messages: #{session.messages.length} | tokens: ~#{mem[:estimated_tokens]}/#{mem[:compact_threshold]} tokens (#{mem[:usage_percent]}% of #{mem[:context_window]} ctx, reserve #{mem[:reserve_tokens]}, keep #{mem[:keep_recent_tokens]})",
          "- patches: #{Rgr::Agent.loaded_patches.length} loaded, #{Rgr::Agent.patch_errors.length} failed | timers: #{Rgr::Loop.timers.length} | watchers: #{Rgr::Loop.watchers.length} | subs: #{Rgr::Bus.subscriptions.length}",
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
            spec = t.cron_expr ? "cron `#{t.cron_expr}`, next=#{t.next_run_at}" : "#{t.kind}, #{t.interval_ms}ms"
            err = t.last_error ? " | last_error: `#{t.last_error}`" : ""
            "- **##{t.id}** `#{t.name || '(unnamed)'}` (#{spec}, runs=#{t.run_count}#{err})"
          end
          emit_text(sid, session, "### Active Background Timers\n#{rows.join("\n")}")
        end
      end

      def handle_bus_command(sid, session)
        subs = Rgr::Bus.subscriptions
        hist = Rgr::Bus.history(nil, limit: 10)
        lines = ["### Event Bus (`Rgr::Bus`)"]
        lines << "#### Active Subscriptions (#{subs.length})"
        if subs.empty?
          lines << "- (none)"
        else
          subs.each do |s|
            err = s.last_error ? " | last_error: `#{s.last_error}`" : ""
            once_tag = s.once ? ", once" : ""
            lines << "- **##{s.id}** `#{s.name || '(unnamed)'}` on `#{s.pattern}` (calls=#{s.call_count}#{once_tag}#{err})"
          end
        end
        lines << ""
        lines << "#### Recent Events (#{hist.length})"
        if hist.empty?
          lines << "- (none)"
        else
          hist.reverse.each do |ev|
            lines << "- `##{ev.id}` **#{ev.topic}** (#{ev.timestamp}) #{ev.payload.nil? ? '' : "`#{ev.payload.inspect[0, 100]}`"}"
          end
        end
        emit_text(sid, session, lines.join("\n"))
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

      def handle_model_command(sid, session, arg)
        raw = arg.to_s.strip
        cfg = config_for(session)
        if raw.empty? || raw == "list"
          lines = ["### Models (Active: `#{cfg.active_model_key}` · `#{cfg.base_url}`)"]
          @config.available_models(active_key: cfg.active_model_key).each do |m|
            mark = m["active"] ? " **(active)**" : ""
            alias_tag = m["alias"].to_s.empty? ? "" : " (alias: `#{m['alias']}`)"
            auth = m["configured"] ? "ready" : "missing #{m['api_key_env']}"
            caps = []
            caps << "vision" if m["vision"]
            caps << "thinking" if m["thinking"]
            caps << "files" if m["files_api"]
            caps_str = caps.empty? ? "text" : caps.join(", ")
            lines << "- `#{m['key']}`#{alias_tag}#{mark} — ctx `#{m['context_window']}` · max `#{m['max_tokens']}` · #{caps_str} · #{auth}"
          end
          lines << "\nUsage: `/model <provider/model_id>` (or click the model pill in Web UI to configure providers)"
          emit_text(sid, session, lines.join("\n"))
          return
        end

        selected = @config.select_model!(raw, persist_scope: :auto)
        session.model_key = selected
        session.save_meta!
        new_cfg = config_for(session)
        @agent.notify("rgr/status/update", build_status_hash(session))
        @agent.notify("rgr/sessions/updated", {})
        refresh_workspace_slot(session, notify: true)
        emit_text(
          sid,
          session,
          "Switched this session's model to `#{selected}` (`#{new_cfg.base_url}`, ctx `#{new_cfg.context_window}`, max_tokens `#{new_cfg.max_tokens}`)."
        )
      rescue ArgumentError => e
        emit_text(sid, session, "#{e.message}\nUsage: `/model` to list, `/model <provider/model_id>` to switch")
      end

      def handle_effort_command(sid, session, arg)
        raw = arg.to_s.strip.downcase
        cfg = config_for(session)
        if raw.empty?
          emit_text(
            sid,
            session,
            "Current thinking effort: `#{cfg.effective_effort}` (thinking: `#{cfg.thinking || 'default'}`).\n" \
            "Usage: `/effort low|high|max|off|default`"
          )
          return
        end
        eff = @config.set_effort!(raw)
        session.effort = (raw == "default" || raw == "auto") ? nil : eff
        session.save_meta!
        @agent.notify("rgr/status/update", build_status_hash(session))
        @agent.notify("rgr/sessions/updated", {})
        emit_text(sid, session, "Thinking effort set to `#{config_for(session).effective_effort}` for this session.")
      rescue ArgumentError => e
        emit_text(sid, session, "#{e.message}\nUsage: `/effort low|high|max|off|default`")
      end

      def handle_logs_command(sid, session, arg)
        parts = arg.to_s.strip.split(/\s+/)
        limit = 30
        tag = nil
        parts.each do |tok|
          if tok =~ /\A\d+\z/
            limit = tok.to_i
          elsif !tok.empty?
            tag = tok
          end
        end
        lines = Rgr.logger.tail(limit, tag: tag)
        header = "### Logs (`#{Rgr.logger.path}`, level=`#{Rgr.logger.level}`#{tag ? ", tag=`#{tag}`" : ''})"
        if lines.empty?
          emit_text(sid, session, "#{header}\n(no log entries)")
        else
          emit_text(sid, session, "#{header}\n```text\n#{lines.join("\n")}\n```")
        end
      end

      def handle_oauth_command(sid, session, arg)
        parts = arg.to_s.strip.split(/\s+/)
        sub = parts[0].to_s.downcase
        if (sub == "revoke" || sub == "delete") && parts[1]
          target = parts[1]
          cancel_oauth_watcher(target)
          ok = sub == "delete" ? Rgr::OAuth.delete(target) : Rgr::OAuth.revoke(target)
          msg = ok ? "OAuth `#{sub}` completed for `#{target}`." : "No OAuth entry/tokens found for `#{target}`."
          emit_text(sid, session, msg)
          return
        end

        providers = Rgr::OAuth.list
        cb = Rgr::OAuth.callback_url || "(starts automatically on loopback)"
        lines = ["### OAuth Connections", "- callback_url: `#{cb}`"]
        if providers.empty?
          lines << "- (no OAuth providers configured yet)"
        else
          providers.each do |p|
            state =
              if !p[:authorized]
                "unauthorized"
              elsif p[:expired]
                p[:has_refresh_token] ? "expired (refreshable)" : "expired"
              elsif p[:expires_in]
                "authorized (#{p[:expires_in]}s left)"
              else
                "authorized"
              end
            lines << "- **`#{p[:name]}`**: #{state} | scopes: `#{p[:scopes].join(' ')}`"
          end
        end
        emit_text(sid, session, lines.join("\n"))
      rescue StandardError => e
        emit_text(sid, session, "OAuth error: #{e.message}")
      end

      def setup_oauth_hook
        return unless defined?(Rgr::OAuth)
        Rgr::OAuth.on_watch_callback do |opts|
          start_oauth_watcher(
            provider: opts[:provider].to_s,
            state: opts[:state].to_s,
            timeout: (opts[:timeout] || 600).to_i,
            auto_resume: opts.key?(:auto_resume) ? !!opts[:auto_resume] : true,
            resume_prompt: opts[:resume_prompt],
            session_id: @active_sid
          )
        end
      end

      def cancel_oauth_watcher(provider)
        key = provider.to_s.strip.downcase
        old = @oauth_watchers.delete(key)
        old.cancel! if old
      end

      def start_oauth_watcher(provider:, state:, timeout: 600, auto_resume: true, resume_prompt: nil, session_id: nil)
        return unless Rgr::Loop.running?
        key = provider.to_s.strip.downcase
        cancel_oauth_watcher(key)
        tok = Rgr::CancelToken.new
        @oauth_watchers[key] = tok
        target_sid = session_id || @active_sid
        Rgr::Loop.spawn(cancel: tok) do
          begin
            status = Rgr::OAuth.await_callback(key, state: state, timeout: timeout, cancel: tok)
            logger.with_tag("oauth").info("authorization completed", provider: key)
            @ui.toast("OAuth authorized: #{key}", level: :success) if @ui
            publish("oauth:authorized", { provider: key, status: status }, source: "Rgr::OAuth")
            if auto_resume && target_sid
              prompt = resume_prompt && !resume_prompt.to_s.strip.empty? ? resume_prompt.to_s :
                "OAuth authorization for `#{key}` succeeded and tokens are encrypted in `.rgr/oauth_tokens.enc`. Continue the user's task using `Rgr::OAuth.http(:#{key})`."
              trigger_turn(prompt, session_id: target_sid, source: "Rgr::OAuth")
            end
          rescue Rgr::Loop::CancelledError
            # Replaced by a newer auth flow or cancelled explicitly.
          rescue StandardError => e
            logger.with_tag("oauth").warn("authorization failed", provider: key, error: e.message)
            publish("oauth:failed", { provider: key, error: e.message }, source: "Rgr::OAuth")
          ensure
            @oauth_watchers.delete(key) if @oauth_watchers[key].equal?(tok)
          end
        end
      end

      def handle_help_command(sid, session)
        custom = self.class.registered_commands.values.map do |c|
          c[:desc] ? "`#{c[:name]}` (#{c[:desc]})" : "`#{c[:name]}`"
        end
        base = "Built-in commands: `/status`, `/model [list|<provider/id>]`, `/effort [low|high|max|off|default]`, `/logs [n] [tag]`, `/oauth [revoke|delete <name>]`, `/rename <title>`, `/env`, `/memory`, `/compact [instruction]`, `/search <q>`, `/timers`, `/bus`, `/patches`, `/source [name|Class#method]`, `/docs [name|search:<q>]`, `/eval <ruby>`, `/reset-eval`, `/reset`, `/delete-session [id]`, `/reboot`"
        msg = custom.empty? ? base : "#{base}\nCustom commands: #{custom.join(', ')}"
        emit_text(sid, session, msg)
      end

      def handle_search_command(sid, session, query)
        q = query.to_s.strip
        if q.empty?
          emit_text(sid, session, "Usage: `/search <query>` (full-text search across all sessions via SQLite FTS5)")
          return
        end
        unless Session.store_ready?
          emit_text(sid, session, "SQLite store is not open.")
          return
        end
        hits = Rgr::Store.search_events(q, limit: 15)
        if hits.empty?
          emit_text(sid, session, "No matches for `#{q}`.")
        else
          lines = ["### Search Results for `#{q}` (#{hits.length})"]
          hits.each do |h|
            title = h["session_title"].to_s.empty? ? h["session_id"] : h["session_title"]
            lines << "- **#{title}** (`#{h['session_id']}` ##{h['seq']}, #{h['event_type']}): #{h['snippet']}"
          end
          emit_text(sid, session, lines.join("\n"))
        end
      rescue StandardError => e
        emit_text(sid, session, "Search error: #{e.message}")
      end

      def init_store
        return unless defined?(Rgr::Store)
        Rgr::Store.open(Rgr::Agent.db_file) unless Rgr::Store.open?
      rescue StandardError => e
        Rgr.log("failed to open SQLite store (#{Rgr::Agent.db_file}): #{e.message}")
      end

      def load_persisted_sessions
        if Session.store_ready?
          Session.load_all_from_store(
            reboot_callback: method(:schedule_reboot),
            memory: @memory,
            ui: @ui,
            agent_runtime: self
          ).each { |sess| @sessions[sess.id] = sess }
          return
        end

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

      def delete_session!(sid)
        sid_str = sid.to_s.strip
        return false if sid_str.empty?

        existed = @sessions.key?(sid_str)
        @agent.cancel_session(sid_str) if @agent.respond_to?(:cancel_session)
        cancel_background_turns(sid_str)
        Rgr::Sandbox.restart!(sid_str) if defined?(Rgr::Sandbox)

        @sessions.delete(sid_str)
        @active_sid = @sessions.keys.first if @active_sid == sid_str
        Session.delete_from_store!(sid_str)

        publish("session:deleted", { session_id: sid_str }, source: "Rgr::Agent::Base")
        @agent.notify("rgr/sessions/updated", { deletedSessionId: sid_str })
        existed
      end

      def rename_session!(sid, title)
        sid_str = sid.to_s.strip
        clean = title.to_s.gsub(/\s+/, " ").strip
        raise ArgumentError, "session title cannot be empty" if clean.empty?
        clean = clean[0, 120] if clean.length > 120

        sess = @sessions[sid_str]
        return nil unless sess

        sess.title = clean
        sess.updated_at ||= Time.now.utc.iso8601
        sess.save_meta!

        publish("session:renamed", { session_id: sid_str, title: clean }, source: "Rgr::Agent::Base")
        @agent.notify("rgr/sessions/updated", { renamedSessionId: sid_str, title: clean })
        sess.summary_hash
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
            model_key: data["model_key"] || existing&.model_key,
            effort: data["effort"] || existing&.effort,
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

      def ensure_session(sid, cwd = nil, activate: true)
        if activate
          @active_sid = sid
        else
          @active_sid ||= sid
        end
        @sessions[sid] ||= Session.new(
          id: sid,
          cwd: cwd || Dir.pwd,
          model_key: @config.active_model_key,
          effort: (@config.thinking == "disabled" ? "off" : @config.reasoning_effort),
          reboot_callback: method(:schedule_reboot),
          memory: @memory,
          ui: @ui,
          agent_runtime: self
        )
      end

      def extract_prompt_text(prompt)
        text, _attachments = extract_prompt_parts(prompt)
        text
      end

      def extract_prompt_parts(prompt)
        return [prompt.to_s, []] unless prompt.is_a?(Array)
        texts = []
        attachments = []
        prompt.each do |p|
          next unless p.is_a?(Hash)
          kind = p["type"].to_s
          case kind
          when "text"
            texts << p["text"].to_s
          when "image", "file", "resource"
            mime = (p["mimeType"] || p["mime_type"] || "application/octet-stream").to_s
            is_img = p.key?("isImage") ? !!p["isImage"] : (kind == "image" || VISION_IMAGE_MIMES.include?(mime.downcase))
            attachments << {
              "id" => p["id"],
              "name" => (p["name"] || (is_img ? "image" : "attachment")).to_s,
              "mimeType" => mime,
              "size" => p["size"].to_i,
              "isImage" => is_img,
              "url" => p["url"],
              "path" => p["path"],
              "data" => p["data"]
            }
          end
        end
        [texts.join("\n"), attachments]
      end

      def safe_upload_url(url)
        return nil unless url.is_a?(String)
        return nil unless url.start_with?("/uploads/")
        return nil if url.include?("?") || url.include?("#") || url.include?("\\") || url.include?("..")
        return nil unless url.index("/", 9).nil?
        url.length > 9 ? url : nil
      end

      def safe_upload_path(raw_path)
        return nil if raw_path.nil? || raw_path.to_s.empty?
        uploads_dir = File.join(Rgr::Agent.rgr_dir, "uploads")
        return nil unless File.directory?(uploads_dir)
        uploads_root = File.realpath(uploads_dir)
        candidate = raw_path.to_s
        return nil unless File.file?(candidate)
        real = File.realpath(candidate)
        return nil unless File.dirname(real) == uploads_root && File.file?(real)
        real
      rescue SystemCallError
        nil
      end

      def valid_utf8_text?(raw)
        return false if raw.include?("\0")
        bytes = raw.bytes
        i = 0
        len = bytes.length
        ctrl = 0
        while i < len
          b = bytes[i]
          if b < 0x80
            ctrl += 1 if b < 0x20 && b != 9 && b != 10 && b != 12 && b != 13 && b != 27
            i += 1
          elsif b >= 0xC2 && b <= 0xDF
            return false if i + 1 >= len
            return false unless (bytes[i + 1] & 0xC0) == 0x80
            i += 2
          elsif b >= 0xE0 && b <= 0xEF
            return false if i + 2 >= len
            b1 = bytes[i + 1]
            b2 = bytes[i + 2]
            return false unless (b1 & 0xC0) == 0x80 && (b2 & 0xC0) == 0x80
            return false if b == 0xE0 && b1 < 0xA0
            return false if b == 0xED && b1 >= 0xA0
            i += 3
          elsif b >= 0xF0 && b <= 0xF4
            return false if i + 3 >= len
            b1 = bytes[i + 1]
            b2 = bytes[i + 2]
            b3 = bytes[i + 3]
            return false unless (b1 & 0xC0) == 0x80 && (b2 & 0xC0) == 0x80 && (b3 & 0xC0) == 0x80
            return false if b == 0xF0 && b1 < 0x90
            return false if b == 0xF4 && b1 >= 0x90
            i += 4
          else
            return false
          end
        end
        len == 0 || (ctrl * 100) <= (len * 2)
      end

      def fenced_attachment_block(text)
        max_run = 0
        cur = 0
        text.each_byte do |b|
          if b == 96 # '`'
            cur += 1
            max_run = cur if cur > max_run
          else
            cur = 0
          end
        end
        fence = "`" * (max_run >= 3 ? max_run + 1 : 3)
        "#{fence}\n#{text}\n#{fence}"
      end

      def sniff_image_mime(path)
        return nil unless path && File.file?(path)
        hdr = File.open(path, "rb") { |f| f.read(12) }.to_s
        b = hdr.bytes
        return "image/png" if b.length >= 8 && b[0, 8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        return "image/jpeg" if b.length >= 3 && b[0, 3] == [0xFF, 0xD8, 0xFF]
        return "image/gif" if hdr.bytesize >= 6 && (hdr.byteslice(0, 6) == "GIF87a" || hdr.byteslice(0, 6) == "GIF89a")
        return "image/webp" if hdr.bytesize >= 12 && hdr.byteslice(0, 4) == "RIFF" && hdr.byteslice(8, 4) == "WEBP"
        nil
      rescue SystemCallError
        nil
      end

      def llm_supports_files_api?(config: nil)
        return false unless @llm.respond_to?(:supports_files_api?)
        config ? @llm.supports_files_api?(config: config) : @llm.supports_files_api?
      end

      def resolve_local_tool_path(session, raw_path)
        p = raw_path.to_s.strip
        return [:missing, nil] if p.empty?
        expanded = File.expand_path(p, session.cwd)
        return [:directory, expanded] if File.directory?(expanded)
        return [:missing, nil] unless File.file?(expanded)
        [:ok, File.realpath(expanded)]
      rescue SystemCallError
        [:missing, nil]
      end

      def trim_incomplete_utf8_tail(raw)
        bytes = raw.bytes
        len = bytes.length
        return raw if len == 0
        idx = len - 1
        steps = 0
        while idx >= 0 && steps < 3 && (bytes[idx] & 0xC0) == 0x80
          idx -= 1
          steps += 1
        end
        return raw if idx < 0
        lead = bytes[idx]
        expected =
          if lead < 0x80
            1
          elsif lead >= 0xC2 && lead <= 0xDF
            2
          elsif lead >= 0xE0 && lead <= 0xEF
            3
          elsif lead >= 0xF0 && lead <= 0xF4
            4
          else
            return raw
          end
        (len - idx) < expected ? raw.byteslice(0, idx) : raw
      end

      def resolve_image_part(path:, name:, mime:, size:, data: nil, budget:, cancel: nil, config: nil)
        detected = path ? sniff_image_mime(path) : nil
        effective_mime = detected || (VISION_IMAGE_MIMES.include?(mime.to_s.downcase) ? mime.to_s.downcase : nil)
        return { mode: :invalid, error: "not a supported raster image (PNG/JPEG/WebP/GIF)" } unless effective_mime

        if path && llm_supports_files_api?(config: config)
          fid = @llm.upload_file(path, purpose: "user_data", filename: name, mime: effective_mime, cancel: cancel, config: config)
          if fid && !fid.empty?
            disk_size = (File.size(path) rescue size).to_i
            return {
              mode: :file_id,
              file_id: fid,
              mime: effective_mime,
              size: disk_size,
              block: {
                "type" => "file",
                "file_id" => fid,
                "_meta" => { "name" => name, "path" => path, "mime" => effective_mime }
              }
            }
          end
        end

        b64 = nil
        actual_size = size.to_i
        if data.is_a?(String) && !data.empty?
          approx_bytes = (data.bytesize * 3) / 4
          if approx_bytes <= MAX_VISION_IMAGE_BYTES && (budget[:image_bytes] + approx_bytes) <= MAX_VISION_TOTAL_BYTES
            b64 = data
            budget[:image_bytes] += approx_bytes
            actual_size = approx_bytes if actual_size <= 0
          end
        elsif path && File.file?(path)
          begin
            disk_size = File.size(path)
            actual_size = disk_size if actual_size <= 0
            if disk_size > 0 && disk_size <= MAX_VISION_IMAGE_BYTES && (budget[:image_bytes] + disk_size) <= MAX_VISION_TOTAL_BYTES
              raw = File.open(path, "rb") { |f| f.read }.to_s
              if raw.bytesize <= MAX_VISION_IMAGE_BYTES && (budget[:image_bytes] + raw.bytesize) <= MAX_VISION_TOTAL_BYTES
                b64 = Base64.strict_encode64(raw)
                budget[:image_bytes] += raw.bytesize
              end
            end
          rescue SystemCallError
            b64 = nil
          end
        end

        return { mode: :too_large, mime: effective_mime, size: actual_size } unless b64

        {
          mode: :inline_base64,
          mime: effective_mime,
          size: actual_size,
          block: {
            "type" => "image_url",
            "image_url" => { "url" => "data:#{effective_mime};base64,#{b64}" },
            "_meta" => { "name" => name, "path" => path, "mime" => effective_mime }
          }
        }
      end

      def resolve_file_part(path:, name:, mime:, size:, purpose: :auto, inline_small_text: true, allow_text_preview: false, budget:, cancel: nil, config: nil)
        return { mode: :missing, size: size.to_i } unless path && File.file?(path)

        auto_purpose = purpose.nil? || purpose.to_sym == :auto
        if auto_purpose && (img_mime = sniff_image_mime(path))
          return resolve_image_part(
            path: path,
            name: name,
            mime: img_mime,
            size: size,
            budget: budget,
            cancel: cancel,
            config: config
          )
        end

        disk_size = File.size(path)
        actual_size = size.to_i > 0 ? size.to_i : disk_size
        is_structured_doc = DeepSeekClient.structured_document?(path, mime)

        if inline_small_text && auto_purpose && !is_structured_doc && disk_size > 0 && disk_size <= MAX_INLINE_TEXT_ATTACHMENT_BYTES
          raw = File.open(path, "rb") { |f| f.read }.to_s
          if raw.bytesize <= MAX_INLINE_TEXT_ATTACHMENT_BYTES && valid_utf8_text?(raw)
            return { mode: :inline_text, text: raw, size: raw.bytesize }
          end
        end

        if llm_supports_files_api?(config: config)
          fid = @llm.upload_file(path, purpose: purpose, filename: name, mime: mime, cancel: cancel, config: config)
          if fid && !fid.empty?
            return {
              mode: :file_id,
              file_id: fid,
              mime: mime,
              size: actual_size,
              block: {
                "type" => "file",
                "file_id" => fid,
                "_meta" => { "name" => name, "path" => path, "mime" => mime }
              }
            }
          end
        end

        if allow_text_preview && !is_structured_doc && disk_size > 0
          head = File.open(path, "rb") { |f| f.read(MAX_INLINE_TEXT_ATTACHMENT_BYTES) }.to_s
          head = trim_incomplete_utf8_tail(head) if disk_size > head.bytesize
          if !head.empty? && valid_utf8_text?(head)
            return {
              mode: :text_preview,
              text: head,
              truncated: disk_size > head.bytesize,
              size: disk_size
            }
          end
        end

        { mode: :path_only, size: actual_size }
      rescue SystemCallError => e
        { mode: :error, error: e.message, size: size.to_i }
      end

      def active_tool_budget(sid)
        state = @pending_tool_state[sid]
        state ? state[:budget] : { image_bytes: 0 }
      end

      def active_tool_config(sid, session)
        state = @pending_tool_state[sid]
        (state && state[:config]) || config_for(session)
      end

      def queue_tool_attachment(sid, block)
        state = @pending_tool_state[sid]
        return false unless state && state[:attachments].is_a?(Array) && block.is_a?(Hash)
        state[:attachments] << block
        true
      end

      def inspect_image_for_session(sid, session, raw_path, label: nil, cancel: nil)
        status, abs = resolve_local_tool_path(session, raw_path)
        if status == :directory
          return { "ok" => false, "error" => "path is a directory, not an image file: #{raw_path}" }
        elsif status != :ok
          return { "ok" => false, "error" => "image file not found: #{raw_path}" }
        end

        name = (label && !label.to_s.strip.empty?) ? label.to_s.strip : File.basename(abs)
        budget = active_tool_budget(sid)
        cfg = active_tool_config(sid, session)
        res = resolve_image_part(path: abs, name: name, mime: nil, size: 0, budget: budget, cancel: cancel, config: cfg)
        case res[:mode]
        when :file_id, :inline_base64
          attached = queue_tool_attachment(sid, res[:block])
          out = {
            "ok" => true,
            "mode" => res[:mode].to_s,
            "path" => abs,
            "name" => name,
            "mime" => res[:mime],
            "size" => res[:size],
            "attached" => attached
          }
          out["file_id"] = res[:file_id] if res[:file_id]
          out
        when :invalid
          { "ok" => false, "path" => abs, "error" => res[:error] }
        else
          {
            "ok" => false,
            "mode" => res[:mode].to_s,
            "path" => abs,
            "size" => res[:size],
            "error" => "image exceeds inline vision budget (#{MAX_VISION_TOTAL_BYTES / (1024 * 1024)} MiB/turn) and Files API is unavailable"
          }
        end
      end

      def inspect_file_for_session(sid, session, raw_path, purpose: :auto, label: nil, cancel: nil)
        p_str = purpose.nil? ? "auto" : purpose.to_s
        if p_str != "auto" && !DeepSeekClient::VALID_FILE_PURPOSES.include?(p_str)
          return {
            "ok" => false,
            "error" => "invalid purpose `#{p_str}` (expected: auto, #{DeepSeekClient::VALID_FILE_PURPOSES.join(', ')})"
          }
        end

        status, abs = resolve_local_tool_path(session, raw_path)
        if status == :directory
          return { "ok" => false, "error" => "path is a directory, not a file: #{raw_path}" }
        elsif status != :ok
          return { "ok" => false, "error" => "file not found: #{raw_path}" }
        end

        name = (label && !label.to_s.strip.empty?) ? label.to_s.strip : File.basename(abs)
        budget = active_tool_budget(sid)
        cfg = active_tool_config(sid, session)
        res = resolve_file_part(
          path: abs,
          name: name,
          mime: nil,
          size: 0,
          purpose: p_str,
          inline_small_text: true,
          allow_text_preview: true,
          budget: budget,
          cancel: cancel,
          config: cfg
        )
        case res[:mode]
        when :file_id, :inline_base64
          attached = queue_tool_attachment(sid, res[:block])
          out = {
            "ok" => true,
            "mode" => res[:mode].to_s,
            "path" => abs,
            "name" => name,
            "size" => res[:size],
            "attached" => attached
          }
          out["file_id"] = res[:file_id] if res[:file_id]
          out["mime"] = res[:mime] if res[:mime]
          out
        when :inline_text, :text_preview
          {
            "ok" => true,
            "mode" => res[:mode].to_s,
            "path" => abs,
            "name" => name,
            "size" => res[:size],
            "truncated" => !!res[:truncated],
            "attached" => false,
            "content" => res[:text]
          }
        when :path_only
          {
            "ok" => true,
            "mode" => "path_only",
            "path" => abs,
            "name" => name,
            "size" => res[:size],
            "attached" => false,
            "note" => "Files API unavailable or format unsupported; inspect/parse directly in code_eval."
          }
        else
          { "ok" => false, "path" => abs, "error" => res[:error] || "failed to inspect file" }
        end
      end

      def prune_old_inline_images!(session, keep: MAX_RETAINED_IMAGE_TURNS)
        img_indices = []
        session.messages.each_with_index do |m, idx|
          c = m["content"]
          has_img = c.is_a?(Array) && c.any? { |p| p.is_a?(Hash) && p["type"].to_s == "image_url" }
          if !has_img && m["_attachments"].is_a?(Array)
            has_img = m["_attachments"].any? { |p| p.is_a?(Hash) && p["type"].to_s == "image_url" }
          end
          img_indices << idx if has_img
        end
        return if img_indices.length <= keep

        drop_count = img_indices.length - keep
        img_indices.first(drop_count).each do |idx|
          msg = session.messages[idx]
          if msg["content"].is_a?(Array)
            msg["content"] = msg["content"].map do |part|
              if part.is_a?(Hash) && part["type"].to_s == "image_url"
                meta = part["_meta"].is_a?(Hash) ? part["_meta"] : {}
                label = meta["name"] || "image"
                path_hint = meta["path"] ? " (#{meta['path']})" : ""
                { "type" => "text", "text" => "[earlier image omitted from payload: #{label}#{path_hint}]" }
              else
                part
              end
            end
          end
          if msg["_attachments"].is_a?(Array)
            kept = []
            omitted = []
            msg["_attachments"].each do |part|
              if part.is_a?(Hash) && part["type"].to_s == "image_url"
                meta = part["_meta"].is_a?(Hash) ? part["_meta"] : {}
                label = meta["name"] || "image"
                path_hint = meta["path"] ? " (#{meta['path']})" : ""
                omitted << "[earlier image omitted from payload: #{label}#{path_hint}]"
              else
                kept << part
              end
            end
            if kept.empty?
              msg.delete("_attachments")
            else
              msg["_attachments"] = kept
            end
            unless omitted.empty?
              note = omitted.join("\n")
              msg["content"] = msg["content"].to_s.empty? ? note : "#{msg['content']}\n#{note}"
            end
          end
        end
      end

      def ui_attachments_summary(attachments)
        attachments.map do |att|
          {
            "id" => att["id"],
            "name" => att["name"],
            "mimeType" => att["mimeType"],
            "size" => att["size"],
            "isImage" => !!att["isImage"],
            "url" => safe_upload_url(att["url"])
          }
        end
      end

      def build_user_llm_content(text, attachments, cancel: nil, config: nil)
        return text if attachments.nil? || attachments.empty?

        notes = []
        media_blocks = []
        budget = { image_bytes: 0 }
        attachments.each do |att|
          name = att["name"].to_s
          mime = att["mimeType"].to_s.downcase
          path = safe_upload_path(att["path"])
          size = att["size"].to_i
          is_img = !!att["isImage"] && VISION_IMAGE_MIMES.include?(mime)

          if is_img
            res = resolve_image_part(
              path: path,
              name: name,
              mime: mime,
              size: size,
              data: att["data"],
              budget: budget,
              cancel: cancel,
              config: config
            )
            if res[:block]
              media_blocks << res[:block]
              path_info = path ? " (saved at `#{path}`)" : ""
              notes << "[Attached image: `#{name}` (#{res[:mime]}, #{res[:size]} bytes)#{path_info}]"
            elsif path
              notes << "[Attached image `#{name}` exceeds inline vision budget or unreadable; saved at `#{path}`]"
            else
              notes << "[Attached image `#{name}` unavailable]"
            end
          elsif path
            res = resolve_file_part(
              path: path,
              name: name,
              mime: mime,
              size: size,
              purpose: :auto,
              inline_small_text: true,
              allow_text_preview: false,
              budget: budget,
              cancel: cancel,
              config: config
            )
            case res[:mode]
            when :inline_text
              notes << "[Attached file: `#{name}` (#{mime}, #{res[:size]} bytes, path: `#{path}`)]\n#{fenced_attachment_block(res[:text])}"
            when :file_id, :inline_base64
              media_blocks << res[:block]
              notes << "[Attached file: `#{name}` (#{mime}, #{res[:size]} bytes, saved at `#{path}`)]"
            when :path_only
              notes << "[Attached file: `#{name}` (#{mime}, #{res[:size]} bytes) saved at `#{path}` — inspect via `code_eval`]"
            else
              notes << "[Attached file: `#{name}` (#{mime}, #{res[:size]} bytes) unreadable]"
            end
          else
            notes << "[Attached file: `#{name}` (#{mime}, #{size} bytes)]"
          end
        end

        base_text = text.to_s.strip
        base_text = "Please inspect the attached item(s)." if base_text.empty?
        combined = notes.empty? ? base_text : "#{base_text}\n\n#{notes.join("\n\n")}"

        return combined if media_blocks.empty?

        [{ "type" => "text", "text" => combined }] + media_blocks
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

      def cancel_background_turns(sid)
        list = @bg_cancels[sid.to_s]
        return unless list
        list.dup.each(&:cancel!)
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
          sess.save_meta!
          refresh_workspace_slot(sess)
          publish("session:created", { session_id: sid, cwd: cwd, source: "client" }, source: "Rgr::Agent::Base")
          @agent.notify("rgr/sessions/updated", {})
          { sessionId: sid }
        end

        @agent.on_cancel do |sid|
          cancel_background_turns(sid)
        end

        @agent.on_custom_notification do |method, _params|
          @open_app_id = nil if method == "rgr/ui/inspector_closed"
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
              busy: sess.busy?,
              events: sess.replay_since(after_seq),
              slots: @ui.snapshot,
              apps: apps_manifest(sess),
              status: build_status_hash(sess)
            }
          when "rgr/session/delete"
            sid = params["sessionId"].to_s
            deleted = delete_session!(sid)
            { ok: true, deleted: deleted, sessionId: sid }
          when "rgr/session/rename"
            sid = params["sessionId"].to_s
            title = params["title"].to_s
            summary = rename_session!(sid, title)
            { ok: !summary.nil?, session: summary }
          when "rgr/session/search"
            q = params["query"].to_s
            sid_filter = params["sessionId"]
            limit = (params["limit"] || 20).to_i
            hits = Session.store_ready? ? Rgr::Store.search_events(q, session_id: sid_filter, limit: limit) : []
            { hits: hits }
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
          session = ensure_session(sid, nil, activate: false)
          text, attachments = extract_prompt_parts(params["prompt"])

          stop_reason =
            begin
              reason_out =
                session.with_turn_lock(cancel) do
                  if session.title == "New Chat"
                    title_src = text.strip
                    title_src = "📎 #{attachments.first['name']}" if title_src.empty? && !attachments.empty?
                    unless title_src.empty?
                      clean = title_src.gsub(/\s+/, " ")
                      session.title = clean.length > 44 ? "#{clean[0, 44]}..." : clean
                    end
                  end
                  event_fields = { text: text }
                  event_fields[:attachments] = ui_attachments_summary(attachments) unless attachments.empty?
                  session.record_event("user_message", event_fields)
                  @agent.notify("rgr/sessions/updated", {})

                  reason =
                    if attachments.empty? && text.start_with?("/")
                      handle_slash_command(sid, session, text, cancel)
                    else
                      handle_llm_turn(sid, session, text, cancel, attachments: attachments)
                    end

                  session.record_event("turn_end", stopReason: reason, usage: session.last_usage)
                  @agent.send_update(sid, { sessionUpdate: "turn_end", stopReason: reason })
                  refresh_workspace_slot(session)
                  @agent.notify("rgr/status/update", build_status_hash(session, busy: false))

                  trigger_deferred_reboot_if_pending
                  reason
                end
              @agent.notify("rgr/sessions/updated", {})
              reason_out
            rescue Rgr::Loop::CancelledError
              session.record_event("turn_end", stopReason: "cancelled", usage: session.last_usage)
              @agent.send_update(sid, { sessionUpdate: "turn_end", stopReason: "cancelled" })
              @agent.notify("rgr/status/update", build_status_hash(session, busy: false))
              @agent.notify("rgr/sessions/updated", {})
              "cancelled"
            rescue StandardError, ScriptError => e
              session.record_event("turn_end", stopReason: "error", usage: session.last_usage)
              @agent.send_update(sid, { sessionUpdate: "turn_end", stopReason: "error" })
              @agent.notify("rgr/status/update", build_status_hash(session, busy: false))
              @agent.notify("rgr/sessions/updated", {})
              raise e
            end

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
