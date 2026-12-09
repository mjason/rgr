# frozen_string_literal: true
#
# Starter declarative Ratatui TUI entrypoint (Thread 1 in `rgr --tui`).
# Communicates with Thread 2 Agent VM strictly over ACP JSON-RPC 2.0.
# Supports multi-line prompts (Shift+Enter / Alt+Enter / Ctrl+J for newline, Enter to send)
# and token-by-token streaming updates.

Rgr::Loop.run do
  client = Rgr::Acp::Client.new
  messages = [
    [
      { text: "rgr ", style: { fg: :cyan, bold: true } },
      { text: "TUI ready. Enter: send | Shift+Enter / Alt+Enter / Ctrl+J: newline | Esc: cancel | Ctrl-C: quit", style: { fg: :dark_gray } }
    ]
  ]
  input_buf = +""
  status_text = "Connecting..."
  busy = false
  scroll = 0
  auto_scroll = true
  streaming_role = nil # nil | :agent | :thought
  session_id = nil
  max_input_lines = 6

  append_stream_chunk = lambda do |role, chunk|
    return if chunk.empty?
    parts = chunk.split("\n", -1)
    parts.each_with_index do |part, idx|
      if idx == 0 && streaming_role == role && !messages.empty?
        last_line = messages.last
        if last_line.is_a?(Array)
          last_line << (role == :thought ? { text: part, style: { fg: :dark_gray } } : part)
        else
          messages[-1] = "#{last_line}#{part}"
        end
      elsif idx == 0
        if role == :thought
          messages << [{ text: "[thought] ", style: { fg: :dark_gray, bold: true } }, { text: part, style: { fg: :dark_gray } }]
        else
          messages << [{ text: "Agent: ", style: { fg: :green, bold: true } }, part]
        end
        streaming_role = role
      else
        if role == :thought
          messages << [{ text: part, style: { fg: :dark_gray } }]
        else
          messages << [part]
        end
      end
    end
  end

  redraw = lambda do
    input_lines = input_buf.split("\n", -1)
    line_count = input_lines.size
    visible_lines = [[line_count, 1].max, max_input_lines].min
    input_scroll = line_count > visible_lines ? (line_count - visible_lines) : 0
    cursor_row = line_count - 1
    cursor_col = Rgr::Tui.display_width(input_lines.last.to_s)

    if auto_scroll
      scroll = [messages.size - 12, 0].max
    end

    Rgr::Tui.render({
      type: :vstack,
      children: [
        {
          type: :paragraph,
          title: "rgr #{Rgr::VERSION} (TUI VM ##{Rgr::Host.boot_count})",
          border: :rounded,
          lines: messages,
          scroll: scroll,
          wrap: true,
          flex: 1
        },
        {
          type: :input,
          title: busy ? "Prompt (busy - Esc to cancel)" : "Prompt (Enter: send | Shift+Enter / Ctrl+J: newline)",
          border: :rounded,
          text: input_buf,
          placeholder: "Ask the agent, or try /status, /docs, /eval 1 + 2",
          cursor: cursor_col,
          cursor_row: cursor_row,
          scroll: input_scroll,
          height: visible_lines + 2
        },
        {
          type: :text,
          content: " #{status_text} | Ctrl-C: quit | Up/Down: scroll",
          style: { fg: :gray },
          height: 1
        }
      ]
    })
  end

  client.on_update do |params|
    upd = params["update"] || {}
    case upd["sessionUpdate"]
    when "agent_message_chunk"
      chunk = upd["content"] ? upd["content"]["text"].to_s : ""
      append_stream_chunk.call(:agent, chunk)
      redraw.call
    when "agent_thought_chunk"
      chunk = upd["content"] ? upd["content"]["text"].to_s : ""
      append_stream_chunk.call(:thought, chunk)
      redraw.call
    when "tool_call"
      streaming_role = nil
      messages << [{ text: "[tool] ", style: { fg: :yellow, bold: true } }, "#{upd['title']} (#{upd['status']})"]
      redraw.call
    when "tool_call_update"
      streaming_role = nil
      st = upd["status"].to_s
      color = st == "failed" ? :red : :yellow
      messages << [{ text: "[tool] ", style: { fg: color } }, "#{upd['toolCallId']} -> #{st}"]
      redraw.call
    end
  end

  client.start
  redraw.call

  init_res = client.initialize_agent
  agent_info = init_res.is_a?(Hash) ? (init_res["agentInfo"] || {}) : {}
  sess = client.new_session(cwd: Dir.pwd)
  session_id = sess["sessionId"]
  model_label = agent_info["model"] ? " | #{agent_info['provider']}/#{agent_info['model']}" : ""
  status_text = "Connected (#{session_id}#{model_label})"
  redraw.call

  Rgr::Tui.each_event do |ev|
    case ev[:kind]
    when :tui_key
      code = ev[:code]
      mods = ev[:modifiers] || []

      if code == "c" && mods.include?(:ctrl)
        break
      elsif code == "esc"
        client.cancel(session_id) if busy && session_id
      elsif code == "up"
        auto_scroll = false
        scroll = [scroll - 1, 0].max
      elsif code == "down"
        scroll += 1
      elsif code == "backspace"
        input_buf = input_buf[0...-1].to_s unless input_buf.empty?
      elsif (code == "enter" && (mods.include?(:shift) || mods.include?(:alt))) || (code == "j" && mods.include?(:ctrl))
        input_buf << "\n"
      elsif code == "enter"
        prompt_text = input_buf.strip
        unless prompt_text.empty? || busy
          input_buf = +""
          streaming_role = nil
          auto_scroll = true
          prompt_text.split("\n", -1).each_with_index do |line, idx|
            if idx == 0
              messages << [{ text: "You: ", style: { fg: :cyan, bold: true } }, line]
            else
              messages << [{ text: "     ", style: { fg: :dark_gray } }, line]
            end
          end
          busy = true
          status_text = "Thinking..."
          redraw.call

          Rgr::Loop.spawn do
            begin
              res = client.prompt(session_id, prompt_text)
              status_text = "Done (#{res['stopReason']}#{model_label})"
            rescue => e
              messages << [{ text: "Error: ", style: { fg: :red, bold: true } }, e.message]
              status_text = "Error"
            ensure
              streaming_role = nil
              busy = false
              redraw.call
            end
          end
        end
      elsif code.length == 1 && !mods.include?(:ctrl) && !mods.include?(:alt)
        input_buf << code
      end
      redraw.call
    when :tui_paste
      input_buf << ev[:text].to_s.gsub("\r\n", "\n").tr("\r", "\n")
      redraw.call
    when :tui_resize
      redraw.call
    end
  end

  client.close
end
