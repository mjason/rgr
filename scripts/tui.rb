# frozen_string_literal: true
#
# Starter declarative Ratatui TUI entrypoint (Thread 1 in `rgr --tui`).
# Communicates with Thread 2 Agent VM strictly over ACP JSON-RPC 2.0.
# Supports multi-line prompts (Shift+Enter / Alt+Enter / Ctrl+J for newline, Enter to send).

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
  session_id = nil
  max_input_lines = 6

  redraw = lambda do
    input_lines = input_buf.split("\n", -1)
    line_count = input_lines.size
    visible_lines = [[line_count, 1].max, max_input_lines].min
    input_scroll = line_count > visible_lines ? (line_count - visible_lines) : 0
    cursor_row = line_count - 1
    cursor_col = Rgr::Tui.display_width(input_lines.last.to_s)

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
          placeholder: "Ask the agent or run `/eval ...`",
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
      chunk.split("\n", -1).each_with_index do |part, idx|
        if idx == 0
          messages << [{ text: "Agent: ", style: { fg: :green, bold: true } }, part]
        else
          messages << part
        end
      end
      redraw.call
    when "tool_call"
      messages << [{ text: "[tool] ", style: { fg: :yellow, bold: true } }, "#{upd['title']} (#{upd['status']})"]
      redraw.call
    when "tool_call_update"
      messages << [{ text: "[tool] ", style: { fg: :yellow } }, "#{upd['toolCallId']} -> #{upd['status']}"]
      redraw.call
    end
  end

  client.start
  redraw.call

  client.initialize_agent
  sess = client.new_session(cwd: ".")
  session_id = sess["sessionId"]
  status_text = "Connected (session: #{session_id})"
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
              status_text = "Done (#{res['stopReason']})"
            rescue => e
              messages << [{ text: "Error: ", style: { fg: :red, bold: true } }, e.message]
              status_text = "Error"
            ensure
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
