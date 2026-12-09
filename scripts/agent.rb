# frozen_string_literal: true
#
# Starter ACP Agent entrypoint (Thread 2 in `rgr --tui`, or standalone `rgr --acp`).
# AI / user can freely evolve this script and hot-reboot via `Rgr::Host.reboot!`.

Rgr::Loop.run do
  agent = Rgr::Acp::Agent.new
  eval_binding = binding

  agent.on_prompt do |params, cancel|
    sid = params["sessionId"]
    prompt = params["prompt"]
    text = prompt.is_a?(Array) && prompt[0].is_a?(Hash) ? prompt[0]["text"].to_s : ""

    if text.start_with?("/eval ")
      code = text[6..-1].to_s
      agent.send_tool_call(sid, tool_call_id: "eval-1", title: "mruby code_eval", kind: "execute", status: "in_progress")
      begin
        val, stdout = Rgr.with_eval_guard(timeout_ms: 5000) do
          Rgr.capture_output { eval_binding.eval(code) }
        end
        out = stdout.empty? ? "=> #{val.inspect}" : "#{stdout}\n=> #{val.inspect}"
        agent.send_tool_call_update(sid, tool_call_id: "eval-1", status: "completed", raw_output: out)
        agent.send_text_chunk(sid, out)
      rescue => e
        err_text = "#{e.class}: #{e.message}"
        agent.send_tool_call_update(sid, tool_call_id: "eval-1", status: "failed", raw_output: err_text)
        agent.send_text_chunk(sid, "Error: #{err_text}")
      end
    elsif text == "/docs"
      agent.send_text_chunk(sid, "Available RBS docs: #{Rgr::Docs.list.join(', ')}")
    else
      agent.send_text_chunk(sid, "rgr agent (boot ##{Rgr::Host.boot_count}) received: #{text}\nTip: try `/eval 1 + 2` or `/docs`")
    end

    { stopReason: cancel.cancelled? ? "cancelled" : "end_turn" }
  end

  agent.serve
end
