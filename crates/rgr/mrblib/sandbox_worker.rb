# frozen_string_literal: true
#
# Worker-side bootstrap loaded into each isolated per-session `code_eval` mruby VM.

module Rgr
  module Sandbox
    class UiProxy
      include Rgr::UI::Helper

      def initialize(session_id)
        @session_id = session_id.to_s
      end

      def emit_card(session_id = @session_id, html = nil, title: nil, &block)
        html_str = render_html(html, &block)
        Rgr::Sandbox::WorkerNative.proxy_notify(
          "ui_emit_card",
          JSON.generate({
            "session_id" => session_id.to_s,
            "html" => html_str,
            "title" => title ? title.to_s : nil
          })
        )
        nil
      end

      def toast(message, level: :info)
        Rgr::Sandbox::WorkerNative.proxy_notify(
          "ui_toast",
          JSON.generate({ "message" => message.to_s, "level" => level.to_s })
        )
        nil
      end

      def open_inspector(title:, html: nil, &block)
        html_str = render_html(html, &block)
        Rgr::Sandbox::WorkerNative.proxy_notify(
          "ui_open_inspector",
          JSON.generate({ "title" => title.to_s, "html" => html_str })
        )
        nil
      end

      def close_inspector
        Rgr::Sandbox::WorkerNative.proxy_notify("ui_close_inspector", "{}")
        nil
      end

      def open_app(id, session_id: @session_id)
        Rgr::Sandbox::WorkerNative.proxy_notify(
          "ui_open_app",
          JSON.generate({ "id" => id.to_s, "session_id" => session_id.to_s })
        )
        nil
      end

      def refresh_app(id, session_id: @session_id, open: false)
        Rgr::Sandbox::WorkerNative.proxy_notify(
          "ui_refresh_app",
          JSON.generate({ "id" => id.to_s, "session_id" => session_id.to_s, "open" => !!open })
        )
        nil
      end

      def stream(action, target:, html: nil, &block)
        act = action.to_s.downcase
        payload = { "action" => act, "target" => target.to_s }
        payload["html"] = render_html(html, &block) if act != "remove"
        Rgr::Sandbox::WorkerNative.proxy_notify("ui_stream", JSON.generate(payload))
        nil
      end

      def reload_plugins!(force: false)
        Rgr::Sandbox::WorkerNative.proxy_notify(
          "ui_reload_plugins",
          JSON.generate({ "force" => !!force })
        )
        nil
      end

      def render_slot(area, id:, title: nil, order: 50, notify: true, &block)
        html_str = render_html(nil, &block)
        Rgr::Sandbox::WorkerNative.proxy_notify(
          "ui_render_slot",
          JSON.generate({
            "area" => area.to_s,
            "id" => id.to_s,
            "title" => title ? title.to_s : nil,
            "order" => order.to_i,
            "notify" => !!notify,
            "html" => html_str
          })
        )
        nil
      end

      def clear_slot(area, id:)
        Rgr::Sandbox::WorkerNative.proxy_notify(
          "ui_clear_slot",
          JSON.generate({ "area" => area.to_s, "id" => id.to_s })
        )
        nil
      end

      private

      def render_html(html, &block)
        rendered = block ? Rgr::UI::BufferStack.capture(self, &block) : html
        rendered.is_a?(Rgr::UI::SafeHtml) ? rendered.raw : Rgr::UI.escape_html(rendered)
      end
    end

    module EvalScope
      def __rgr_fresh_binding
        binding
      end
    end

    class WorkerSession
      def initialize(session_id:, cwd:, rgr_dir:, entry_file:)
        @session_id = session_id.to_s
        @cwd = cwd.to_s
        @rgr_dir = rgr_dir.to_s
        @entry_file = entry_file.to_s
        if defined?(Rgr::OAuth)
          Rgr::OAuth.rgr_dir = @rgr_dir
          sid_for_oauth = @session_id
          Rgr::OAuth.on_watch_callback do |opts|
            WorkerSession.host_call(
              "oauth_watch",
              {
                "provider" => opts[:provider].to_s,
                "state" => opts[:state].to_s,
                "timeout" => opts[:timeout].to_i,
                "auto_resume" => !!opts[:auto_resume],
                "resume_prompt" => opts[:resume_prompt],
                "session_id" => sid_for_oauth
              }
            )
          end
        end
        @scope = Object.new
        @scope.extend(Rgr::UI::Helper)
        @scope.extend(EvalScope)
        @ui = UiProxy.new(@session_id)
        @wired_helpers = {}
        wire_base_helpers
        # Capture binding from a zero-local module method so `@binding` has NO
        # outer locals (avoiding mruby 4.1's `mrc_presym.c` `**` kwarg collision).
        @binding = @scope.__rgr_fresh_binding
      end

      def sync_eval_helpers(names)
        return unless names.is_a?(Array)
        names.each do |raw_name|
          sym = raw_name.to_sym
          next if @wired_helpers[sym]
          @wired_helpers[sym] = true
          name_str = sym.to_s
          @scope.define_singleton_method(sym) do |*call_args|
            Rgr::Sandbox::WorkerSession.host_call("eval_helper", { "name" => name_str, "args" => call_args })
          end
        end
      end

      def eval_code(code, timeout_ms, helper_names)
        sync_eval_helpers(helper_names)
        out = nil
        Rgr::Loop.run do
          eval_cancel = Rgr::CancelToken.new
          begin
            val, stdout = Rgr::Loop.with_timeout(timeout_ms, cancel: eval_cancel) do |_tok|
              Rgr::Sandbox::WorkerNative.arm_worker_guard(timeout_ms, 0)
              begin
                Rgr.capture_output { @binding.eval(code, "(code_eval)", 1) }
              ensure
                Rgr::Native.disarm_eval_guard
              end
            end
            rendered = stdout.empty? ? "=> #{val.inspect}" : "#{stdout}\n=> #{val.inspect}"
            out = { "status" => "completed", "ok" => true, "output" => rendered }
          rescue Rgr::Loop::CancelledError, Rgr::EvalCancelledError
            out = { "status" => "cancelled", "ok" => false, "output" => "Cancelled by user" }
          rescue Rgr::Loop::TimeoutError, Rgr::EvalTimeoutError
            out = {
              "status" => "timeout",
              "ok" => false,
              "output" => "Timed out after #{timeout_ms}ms (pass a higher `timeout_ms` or split into smaller batches)"
            }
          rescue Rgr::EvalStepLimitError
            out = {
              "status" => "step_limit",
              "ok" => false,
              "output" => "Eval exceeded maximum bytecode steps (possible infinite loop)"
            }
          rescue StandardError, ScriptError => e
            bt = e.backtrace ? e.backtrace.first(5).join("\n  ") : ""
            err_text = bt.empty? ? "#{e.class}: #{e.message}" : "#{e.class}: #{e.message}\n  #{bt}"
            out = { "status" => "error", "ok" => false, "output" => err_text }
          ensure
            eval_cancel.cancel!
          end
        end
        JSON.generate(out || { "status" => "error", "ok" => false, "output" => "empty eval result" })
      end

      def self.host_call(op, payload)
        raw = Rgr::Sandbox::WorkerNative.proxy_call(op.to_s, JSON.generate(payload))
        parsed = JSON.parse(raw)
        if parsed["ok"]
          parsed["result"]
        else
          err = parsed["error"].to_s
          raise Rgr::Loop::CancelledError, err if err == "cancelled"
          raise RuntimeError, err
        end
      end

      private

      def wire_base_helpers
        sid = @session_id
        cwd = @cwd
        rgr_dir = @rgr_dir
        entry = @entry_file
        ui_proxy = @ui

        @scope.define_singleton_method(:ui) { ui_proxy }
        @scope.define_singleton_method(:logger) { Rgr.logger }
        @scope.define_singleton_method(:session_id) { sid }
        @scope.define_singleton_method(:rgr_dir) { rgr_dir }
        @scope.define_singleton_method(:agent_entry) { entry }
        @scope.define_singleton_method(:concerns_dir) { File.join(rgr_dir, "concerns") }
        @scope.define_singleton_method(:patches_dir) { File.join(rgr_dir, "patches") }
        @scope.define_singleton_method(:lib_dir) { File.join(rgr_dir, "lib") }
        @scope.define_singleton_method(:shell_env) do |refresh: false|
          Rgr::Agent::ShellEnv.snapshot(cwd, refresh: refresh)
        end
        @scope.define_singleton_method(:self_reboot!) do |note: nil, entry: nil|
          WorkerSession.host_call("self_reboot", { "note" => note, "entry" => entry })
        end
        @scope.define_singleton_method(:remember!) do |fact|
          WorkerSession.host_call("remember", { "fact" => fact.to_s })
        end
        @scope.define_singleton_method(:memory_status) do
          WorkerSession.host_call("memory_status", { "session_id" => sid })
        end
        @scope.define_singleton_method(:compact_memory!) do |reason: nil, instruction: nil|
          WorkerSession.host_call("compact_memory", { "session_id" => sid, "reason" => reason, "instruction" => instruction })
        end
        @scope.define_singleton_method(:publish) do |topic, payload = nil, source: "code_eval"|
          Rgr::Sandbox::WorkerNative.proxy_notify(
            "bus_publish",
            JSON.generate({ "topic" => topic.to_s, "payload" => payload, "source" => source.to_s })
          )
          nil
        end
        @scope.define_singleton_method(:publish_sync) do |topic, payload = nil, source: "code_eval"|
          WorkerSession.host_call(
            "bus_publish_sync",
            { "topic" => topic.to_s, "payload" => payload, "source" => source.to_s }
          )
        end
        @scope.define_singleton_method(:trigger_turn) do |prompt_text, session_id: nil, new_session: false, title: nil, source: "code_eval"|
          WorkerSession.host_call(
            "trigger_turn",
            {
              "prompt" => prompt_text.to_s,
              "session_id" => session_id,
              "new_session" => !!new_session,
              "title" => title,
              "source" => source.to_s
            }
          )
        end
        @scope.define_singleton_method(:inspect_image) do |path, label: nil|
          WorkerSession.host_call(
            "inspect_image",
            { "path" => path.to_s, "label" => label }
          )
        end
        @scope.define_singleton_method(:inspect_file) do |path, purpose: :auto, label: nil|
          WorkerSession.host_call(
            "inspect_file",
            { "path" => path.to_s, "purpose" => purpose ? purpose.to_s : "auto", "label" => label }
          )
        end
      end
    end
  end
end
