# frozen_string_literal: true
#
# Host-side Fiber-cooperative driver for isolated per-session `code_eval` Sandbox VMs.

module Rgr
  module Sandbox
    class << self
      # Evaluate `code` inside the isolated persistent Worker VM for `session_id`.
      #
      # Runs non-blockingly on `Rgr::Loop`, streams real-time Host Proxy calls
      # (`ui.emit_card`, `ui.toast`, `publish`, `remember!`, `self_reboot!`,
      # `eval_helper`, etc.) to `on_proxy`, and supports instant hard cancellation
      # via `cancel:` (including interrupting pure-Ruby infinite loops).
      #
      # Returns `{ status: String, ok: bool, output: String }`.
      def eval_async(session_id:, cwd:, rgr_dir:, entry_file:, code:, timeout_ms: 30_000, helper_names: [], cancel: nil, &on_proxy)
        raise Rgr::Loop::Error, "Rgr::Sandbox.eval_async requires Rgr::Loop.run" unless Rgr::Loop.running?
        return { status: "cancelled", ok: false, output: "Cancelled by user" } if cancel && cancel.cancelled?

        task_id = Native.start_eval(
          session_id.to_s,
          cwd.to_s,
          rgr_dir.to_s,
          entry_file.to_s,
          JSON.generate(helper_names.map(&:to_s)),
          code.to_s,
          timeout_ms.to_i
        )
        cancel.watch(task_id) if cancel

        begin
          loop do
            ev = Rgr::Loop.next_event(task_id)
            break unless ev

            case ev[:kind]
            when "sandbox_proxy"
              msg = JSON.parse(ev[:payload].to_s)
              call_id = msg["call_id"].to_i
              op = msg["op"].to_s
              args = msg["args"]
              needs_reply = !!msg["needs_reply"]

              if needs_reply
                begin
                  res = on_proxy ? on_proxy.call(op, args) : nil
                  Native.reply_proxy(call_id, true, JSON.generate(res))
                rescue StandardError, ScriptError => e
                  Native.reply_proxy(call_id, false, "#{e.class}: #{e.message}")
                end
              else
                begin
                  on_proxy.call(op, args) if on_proxy
                rescue StandardError, ScriptError => e
                  Rgr.log("sandbox proxy error (#{op}): #{e.class}: #{e.message}")
                end
              end
            when "sandbox_done"
              res = JSON.parse(ev[:payload].to_s)
              return {
                status: res["status"].to_s,
                ok: !!res["ok"],
                output: res["output"].to_s
              }
            when :cancelled
              return { status: "cancelled", ok: false, output: "Cancelled by user" }
            end
          end

          { status: "cancelled", ok: false, output: "Cancelled by user" }
        ensure
          cancel.unwatch(task_id) if cancel
        end
      end

      # Reset/restart the isolated Eval VM for `session_id` (next eval boots fresh).
      def restart!(session_id)
        Native.restart(session_id.to_s)
      end

      # Shut down all active sandbox Eval VMs.
      def close_all!
        Native.close_all
      end
    end
  end
end
