# frozen_string_literal: true
#
# rgr RSI (Recursive Self-Improvement) CodeAct Agent entrypoint.
#
# Lives in `.rgr/agent.rb` alongside `.rgr/.env`.
# Speaks standard ACP (JSON-RPC 2.0) to `rgr --tui` or any ACP client (`rgr --acp`).
# Exposes a single CodeAct tool (`code_eval`) running in a persistent mruby 4.1.0
# Binding, and supports context-preserving hot-reboots via `self_reboot!` with
# automatic Rust Supervisor rollback on startup failure.

module RgrAgent
  RGR_DIR = __dir__ || File.expand_path(".rgr")
  ENTRY_FILE = File.expand_path(__FILE__)
  ENV_FILE = File.join(RGR_DIR, ".env")
  MAX_TOOL_OUTPUT_BYTES = 16 * 1024

  # ---------- Minimal .env loader (does not overwrite existing ENV vars) ----------

  module Dotenv
    def self.load(path)
      return {} unless File.exist?(path)

      loaded = {}
      File.readlines(path, chomp: true).each do |raw|
        line = raw.strip
        next if line.empty? || line.start_with?("#")
        line = line[7..-1].to_s.strip if line.start_with?("export ")
        idx = line.index("=")
        next unless idx && idx > 0

        key = line[0, idx].strip
        val = line[(idx + 1)..-1].to_s.strip
        if (val.start_with?('"') && val.end_with?('"')) || (val.start_with?("'") && val.end_with?("'"))
          val = val[1...-1].to_s
        elsif (hash_idx = val.index(" #"))
          val = val[0, hash_idx].rstrip
        end

        loaded[key] = val
        ENV[key] = val if ENV[key].nil? || ENV[key].empty?
      end
      loaded
    end
  end

  # ---------- Runtime configuration ----------

  class Config
    attr_reader :provider, :api_key, :base_url, :model, :max_tokens, :temperature,
                :max_tool_rounds, :eval_timeout_ms, :deepseek_thinking, :deepseek_reasoning_effort

    def initialize
      Dotenv.load(ENV_FILE)

      explicit = env_str("LLM_PROVIDER").downcase
      @provider =
        if !explicit.empty?
          explicit
        elsif !env_str("DEEPSEEK_API_KEY").empty? && env_str("OPENAI_API_KEY").empty? && env_str("ANTHROPIC_API_KEY").empty?
          "deepseek"
        elsif !env_str("ANTHROPIC_API_KEY").empty? && env_str("OPENAI_API_KEY").empty? && env_str("DEEPSEEK_API_KEY").empty? && env_str("LLM_API_KEY").empty?
          "anthropic"
        else
          "openai"
        end

      case @provider
      when "deepseek"
        @api_key = first_non_empty("DEEPSEEK_API_KEY", "LLM_API_KEY")
        @base_url = first_non_empty("DEEPSEEK_BASE_URL", "LLM_BASE_URL", default: "https://api.deepseek.com")
        @model = first_non_empty("DEEPSEEK_MODEL", "LLM_MODEL", default: "deepseek-flash")
      when "anthropic"
        @api_key = first_non_empty("ANTHROPIC_API_KEY", "LLM_API_KEY")
        @base_url = first_non_empty("ANTHROPIC_BASE_URL", "LLM_BASE_URL", default: "https://api.anthropic.com")
        @model = first_non_empty("ANTHROPIC_MODEL", "LLM_MODEL", default: "claude-sonnet-4-20250514")
      else
        @api_key = first_non_empty("OPENAI_API_KEY", "LLM_API_KEY")
        @base_url = first_non_empty("OPENAI_BASE_URL", "LLM_BASE_URL", default: "https://api.openai.com/v1")
        @model = first_non_empty("OPENAI_MODEL", "LLM_MODEL", default: "gpt-4o")
      end
      @base_url = @base_url.sub(%r{/+\z}, "")

      @max_tokens = env_int("LLM_MAX_TOKENS", 4096)
      temp = env_str("LLM_TEMPERATURE")
      @temperature = temp.empty? ? nil : temp.to_f
      @max_tool_rounds = env_int("RGR_MAX_TOOL_ROUNDS", 20)
      @eval_timeout_ms = env_int("RGR_EVAL_TIMEOUT_MS", 15_000)

      thinking = env_str("DEEPSEEK_THINKING").downcase
      @deepseek_thinking = thinking.empty? ? nil : thinking
      effort = env_str("DEEPSEEK_REASONING_EFFORT").downcase
      @deepseek_reasoning_effort = effort.empty? ? nil : effort
    end

    def configured?
      !@api_key.empty?
    end

    private

    def env_str(name)
      (ENV[name] || "").strip
    end

    def env_int(name, fallback)
      s = env_str(name)
      s.empty? ? fallback : s.to_i
    end

    def first_non_empty(*names, default: "")
      names.each do |n|
        v = env_str(n)
        return v unless v.empty?
      end
      default
    end
  end

  # ---------- Tool schema & system prompt ----------

  CODE_EVAL_TOOL = {
    name: "code_eval",
    description: <<~TEXT.strip,
      Evaluate Ruby code inside the persistent embedded mruby 4.1.0 runtime.
      Use this for all file I/O, search, shell execution (`Rgr::Exec.run`), HTTP (`HTTP`),
      inspecting API docs (`Rgr::Docs.list`/`read`/`search`), creating reusable libs under `.rgr/lib/`,
      and evolving `.rgr/agent.rb` itself followed by `self_reboot!`.
    TEXT
    parameters: {
      type: "object",
      properties: {
        code: {
          type: "string",
          description: "Ruby source code to execute in the session's persistent Binding."
        },
        timeout_ms: {
          type: "integer",
          description: "Optional bytecode guard timeout in milliseconds (default: 15000)."
        }
      },
      required: ["code"]
    }
  }.freeze

  def self.build_system_prompt(cwd:, boot_count:, last_boot_error:)
    prompt = <<~MD
      You are the rgr RSI (Recursive Self-Improvement) CodeAct Agent.
      You run inside embedded mruby 4.1.0 hosted by Rust (rgr #{Rgr::VERSION}, boot ##{boot_count}).

      ## Workspace
      - Project cwd: #{cwd}
      - Your agent home: #{RGR_DIR}
      - Your entrypoint: #{ENTRY_FILE}
      - Credentials file: #{ENV_FILE} (NEVER print or expose secret values from .env)

      ## Tooling
      - You have one primary tool: `code_eval(code, timeout_ms:)` executing in a persistent Ruby Binding.
      - Built-in Ruby & stdlib: `Regexp`, `File.read`/`write`/`binread`/`binwrite`/`readlines`, `Dir.glob`, `FileUtils`, `Pathname`, `JSON`, `Base64`, `Digest::SHA256`/`MD5`/`SHA1`, `SecureRandom`, `Shellwords`, `URI`, `StringScanner`, `Time#strftime`/`iso8601`, `Encoding`, `Benchmark`.
      - `HTTP`: implements Ruby's `http.rb` (`httprb/http`) gem API (backed by Rust `wreq`):
        - Sync: `HTTP.headers(...).bearer_auth(...).follow.timeout(...).get/post/put/delete(url, json:/form:/params:/body:)`, `resp.status.success?`, `resp.code`, `resp.parse(:json)`, `resp.to_s`, streaming `resp.body.each` / `each_line` / `readpartial`, `HTTP.persistent(origin) { |c| ... }`.
        - Async (Fiber non-blocking inside `Rgr::Loop.run`): `HTTP.get_async` / `post_async` / `request_async(..., cancel: token)` -> `resp.body.each` / `each_line`.
      - `Rgr::Exec`: async/sync subprocesses with process-group kill & output cap: `Rgr::Exec.run(["cmd", ...], cwd:, env:, timeout_ms:, cancel:)` -> `{ exit_code:, stdout:, stderr:, timed_out:, truncated: }` (or `Rgr::Exec.spawn` for streaming).
      - Other native host APIs: `Rgr::Loop` (Fiber concurrency: `spawn`, `sleep`, `await_all`, `with_timeout`, `CancelToken`), `Rgr::Acp`, `Rgr::Tui` (declarative Ratatui Hash-tree), `Rgr::Host`.
      - Query full RBS signatures on demand via `Rgr::Docs.list`, `Rgr::Docs.read(name)`, or `Rgr::Docs.search(query)`.

      ## RSI (Self-Improvement) Guidelines
      - Accumulate reusable helpers/tools under `#{File.join(RGR_DIR, 'lib')}` and load them with `require_relative`.
      - You may improve `#{ENTRY_FILE}` directly (or create `#{File.join(RGR_DIR, 'tui.rb')}` for custom TUI).
      - After modifying `#{ENTRY_FILE}`, call `self_reboot!(note: "...")` to hot-reload after your reply while preserving session history.
      - If a self-edit crashes on boot, the Rust supervisor automatically saves the broken file as `.failed`, restores the last working version, and reports `Rgr::Host.last_boot_error`.

      ## mruby 4.1.0 Notes
      - Inside `rescue SomeError => e`, always re-raise explicitly as `raise e` (never bare `raise`).
      - Prefer `Rgr::Exec.run(["cmd", ...], timeout_ms: ...)` for external commands (non-blocking, timeout & cancel safe).
    MD

    if last_boot_error
      prompt += <<~MD

        ## Previous Boot Rollback Notice
        - entry: #{last_boot_error[:entry]}
        - error: #{last_boot_error[:error]}
      MD
    end

    prompt.strip
  end

  def self.truncate_output(str)
    s = str.to_s
    return s if s.bytesize <= MAX_TOOL_OUTPUT_BYTES
    half = (MAX_TOOL_OUTPUT_BYTES / 2) - 64
    head = s.byteslice(0, half)
    tail = s.byteslice(s.bytesize - half, half)
    "#{head}\n... [truncated #{s.bytesize - MAX_TOOL_OUTPUT_BYTES} bytes] ...\n#{tail}"
  end

  # ---------- Streaming SSE LLM Client (OpenAI-compatible & Anthropic) ----------

  class LlmClient
    def initialize(config)
      @config = config
    end

    # Stream one assistant turn.
    # Yields via callbacks: `on_text.call(delta)`, `on_thought.call(delta)`.
    # Returns `{ text: String, tool_calls: Array<{ id:, name:, arguments: Hash }> }`.
    def stream_turn(system_prompt:, messages:, cancel:, on_text:, on_thought:)
      if @config.provider == "anthropic"
        stream_anthropic(system_prompt, messages, cancel, on_text, on_thought)
      else
        stream_openai(system_prompt, messages, cancel, on_text, on_thought)
      end
    end

    private

    def stream_openai(system_prompt, messages, cancel, on_text, on_thought)
      api_messages = [{ role: "system", content: system_prompt }]
      messages.each { |m| api_messages << to_openai_message(m) }

      payload = {
        model: @config.model,
        messages: api_messages,
        tools: [{
          type: "function",
          function: {
            name: CODE_EVAL_TOOL[:name],
            description: CODE_EVAL_TOOL[:description],
            parameters: CODE_EVAL_TOOL[:parameters]
          }
        }],
        stream: true,
        max_tokens: @config.max_tokens
      }
      payload[:temperature] = @config.temperature unless @config.temperature.nil?
      if @config.provider == "deepseek"
        if @config.deepseek_thinking
          payload[:thinking] = { type: @config.deepseek_thinking }
        end
        if @config.deepseek_reasoning_effort
          payload[:reasoning_effort] = @config.deepseek_reasoning_effort
        end
      end

      url = "#{@config.base_url}/chat/completions"
      resp = HTTP
        .headers(
          "Authorization" => "Bearer #{@config.api_key}",
          "Accept" => "text/event-stream"
        )
        .post_async(url, json: payload, cancel: cancel)

      unless resp.status.success?
        err_body = resp.to_s
        raise "LLM HTTP #{resp.code}: #{err_body[0, 500]}"
      end

      text_buf = +""
      reasoning_buf = +""
      tool_acc = {} # index => { id:, name:, args_json: }

      resp.body.each_line do |raw_line|
        break if cancel.cancelled?
        line = raw_line.strip
        next unless line.start_with?("data:")
        data = line[5..-1].to_s.strip
        break if data == "[DONE]"
        next if data.empty?

        evt = parse_json_safe(data)
        next unless evt.is_a?(Hash)

        choices = evt["choices"]
        next unless choices.is_a?(Array) && !choices.empty?
        delta = choices[0]["delta"]
        next unless delta.is_a?(Hash)

        if delta["reasoning_content"].is_a?(String) && !delta["reasoning_content"].empty?
          reasoning_buf << delta["reasoning_content"]
          on_thought.call(delta["reasoning_content"])
        end

        if delta["content"].is_a?(String) && !delta["content"].empty?
          text_buf << delta["content"]
          on_text.call(delta["content"])
        end

        if delta["tool_calls"].is_a?(Array)
          delta["tool_calls"].each do |tc|
            next unless tc.is_a?(Hash)
            idx = (tc["index"] || 0).to_i
            slot = (tool_acc[idx] ||= { id: "", name: "", args_json: +"" })
            slot[:id] = tc["id"].to_s if tc["id"] && !tc["id"].to_s.empty?
            fn = tc["function"]
            if fn.is_a?(Hash)
              slot[:name] = fn["name"].to_s if fn["name"] && !fn["name"].to_s.empty?
              slot[:args_json] << fn["arguments"].to_s if fn["arguments"]
            end
          end
        end
      end

      tool_calls = tool_acc.keys.sort.map do |idx|
        slot = tool_acc[idx]
        {
          id: slot[:id].empty? ? "call_#{idx}_#{SecureRandom.hex(4)}" : slot[:id],
          name: slot[:name],
          arguments: parse_tool_args(slot[:args_json])
        }
      end

      { text: text_buf, reasoning: reasoning_buf, tool_calls: tool_calls }
    end

    def stream_anthropic(system_prompt, messages, cancel, on_text, on_thought)
      api_messages = []
      messages.each { |m| api_messages << to_anthropic_message(m) }

      payload = {
        model: @config.model,
        system: system_prompt,
        messages: api_messages,
        tools: [{
          name: CODE_EVAL_TOOL[:name],
          description: CODE_EVAL_TOOL[:description],
          input_schema: CODE_EVAL_TOOL[:parameters]
        }],
        max_tokens: @config.max_tokens,
        stream: true
      }
      payload[:temperature] = @config.temperature unless @config.temperature.nil?

      url = "#{@config.base_url}/v1/messages"
      resp = HTTP
        .headers(
          "x-api-key" => @config.api_key,
          "anthropic-version" => "2023-06-01",
          "Accept" => "text/event-stream"
        )
        .post_async(url, json: payload, cancel: cancel)

      unless resp.status.success?
        err_body = resp.to_s
        raise "Anthropic HTTP #{resp.code}: #{err_body[0, 500]}"
      end

      text_buf = +""
      tool_blocks = {} # index => { id:, name:, args_json: }

      resp.body.each_line do |raw_line|
        break if cancel.cancelled?
        line = raw_line.strip
        next unless line.start_with?("data:")
        data = line[5..-1].to_s.strip
        next if data.empty?

        evt = parse_json_safe(data)
        next unless evt.is_a?(Hash)

        case evt["type"]
        when "content_block_start"
          idx = (evt["index"] || 0).to_i
          cb = evt["content_block"]
          if cb.is_a?(Hash) && cb["type"] == "tool_use"
            tool_blocks[idx] = {
              id: cb["id"].to_s,
              name: cb["name"].to_s,
              args_json: +""
            }
          end
        when "content_block_delta"
          idx = (evt["index"] || 0).to_i
          delta = evt["delta"]
          next unless delta.is_a?(Hash)
          case delta["type"]
          when "text_delta"
            chunk = delta["text"].to_s
            unless chunk.empty?
              text_buf << chunk
              on_text.call(chunk)
            end
          when "thinking_delta"
            chunk = delta["thinking"].to_s
            on_thought.call(chunk) unless chunk.empty?
          when "input_json_delta"
            slot = tool_blocks[idx]
            slot[:args_json] << delta["partial_json"].to_s if slot
          end
        when "error"
          err = evt["error"]
          msg = err.is_a?(Hash) ? "#{err['type']}: #{err['message']}" : err.to_s
          raise "Anthropic stream error: #{msg}"
        end
      end

      tool_calls = tool_blocks.keys.sort.map do |idx|
        slot = tool_blocks[idx]
        {
          id: slot[:id].empty? ? "toolu_#{idx}_#{SecureRandom.hex(4)}" : slot[:id],
          name: slot[:name],
          arguments: parse_tool_args(slot[:args_json])
        }
      end

      { text: text_buf, reasoning: reasoning_buf, tool_calls: tool_calls }
    end

    def to_openai_message(msg)
      case msg["role"]
      when "assistant"
        out = { role: "assistant", content: msg["content"] }
        if msg["reasoning_content"].is_a?(String) && !msg["reasoning_content"].empty?
          out[:reasoning_content] = msg["reasoning_content"]
        end
        if msg["tool_calls"].is_a?(Array) && !msg["tool_calls"].empty?
          out[:tool_calls] = msg["tool_calls"].map do |tc|
            {
              id: tc["id"],
              type: "function",
              function: {
                name: tc["name"],
                arguments: JSON.generate(tc["arguments"] || {})
              }
            }
          end
        end
        out
      when "tool"
        {
          role: "tool",
          tool_call_id: msg["tool_call_id"],
          content: msg["content"].to_s
        }
      else
        { role: msg["role"], content: msg["content"].to_s }
      end
    end

    def to_anthropic_message(msg)
      case msg["role"]
      when "assistant"
        blocks = []
        txt = msg["content"].to_s
        blocks << { type: "text", text: txt } unless txt.empty?
        if msg["tool_calls"].is_a?(Array)
          msg["tool_calls"].each do |tc|
            blocks << {
              type: "tool_use",
              id: tc["id"],
              name: tc["name"],
              input: tc["arguments"].is_a?(Hash) ? tc["arguments"] : {}
            }
          end
        end
        { role: "assistant", content: blocks }
      when "tool"
        {
          role: "user",
          content: [{
            type: "tool_result",
            tool_use_id: msg["tool_call_id"],
            content: msg["content"].to_s
          }]
        }
      else
        { role: "user", content: msg["content"].to_s }
      end
    end

    def parse_json_safe(str)
      JSON.parse(str)
    rescue StandardError
      nil
    end

    def parse_tool_args(raw)
      return {} if raw.nil? || raw.strip.empty?
      parsed = JSON.parse(raw)
      parsed.is_a?(Hash) ? parsed : { "code" => raw }
    rescue StandardError
      { "code" => raw }
    end
  end

  # ---------- Per-session state (history + persistent eval binding) ----------

  class Session
    attr_reader :id, :cwd, :messages, :eval_binding

    def initialize(id:, cwd:, messages: nil, reboot_callback:)
      @id = id
      @cwd = cwd
      @messages = messages.is_a?(Array) ? messages : []
      @eval_binding = build_eval_binding(reboot_callback)
    end

    def to_snapshot
      {
        "id" => @id,
        "cwd" => @cwd,
        "messages" => @messages
      }
    end

    private

    def build_eval_binding(reboot_callback)
      scope = Object.new
      scope.define_singleton_method(:self_reboot!) do |note: nil, entry: nil|
        reboot_callback.call(note: note, entry: entry)
      end
      scope.define_singleton_method(:rgr_dir) { RGR_DIR }
      scope.define_singleton_method(:agent_entry) { ENTRY_FILE }
      scope.instance_eval { binding }
    end
  end

  # ---------- Agent Runtime ----------

  class Runtime
    def initialize
      @config = Config.new
      @llm = LlmClient.new(@config)
      @agent = Rgr::Acp::Agent.new
      @sessions = {}
      @pending_reboot = nil
      @last_boot_error = Rgr::Host.last_boot_error

      restore_from_snapshot(Rgr::Host.restored_state)
      wire_acp
    end

    def serve
      @agent.serve
    end

    private

    def restore_from_snapshot(snapshot)
      return unless snapshot.is_a?(Hash)
      saved = snapshot["sessions"]
      return unless saved.is_a?(Hash)

      saved.each do |sid, data|
        next unless data.is_a?(Hash)
        @sessions[sid.to_s] = Session.new(
          id: sid.to_s,
          cwd: data["cwd"] || Dir.pwd,
          messages: data["messages"],
          reboot_callback: method(:schedule_reboot)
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

    def schedule_reboot(note: nil, entry: nil)
      @pending_reboot = { note: note, entry: entry || ENTRY_FILE }
      "Hot-reboot scheduled for `#{@pending_reboot[:entry]}` (next boot ##{Rgr::Host.boot_count + 1})."
    end

    def ensure_session(sid, cwd = nil)
      @sessions[sid] ||= Session.new(
        id: sid,
        cwd: cwd || Dir.pwd,
        reboot_callback: method(:schedule_reboot)
      )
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
          agentCapabilities: { loadSession: false }
        }
      end

      @agent.on_new_session do |params|
        sid = "sess-#{SecureRandom.hex(4)}"
        cwd = params["cwd"] && !params["cwd"].to_s.empty? ? params["cwd"].to_s : Dir.pwd
        ensure_session(sid, cwd)
        { sessionId: sid }
      end

      @agent.on_prompt do |params, cancel|
        sid = params["sessionId"].to_s
        session = ensure_session(sid)
        text = extract_prompt_text(params["prompt"])

        stop_reason =
          if text.start_with?("/")
            handle_slash_command(sid, session, text)
          else
            handle_llm_turn(sid, session, text, cancel)
          end

        trigger_deferred_reboot_if_pending
        { stopReason: stop_reason }
      end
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
        Rgr::Loop.sleep(0.02)
        Rgr::Host.reboot!(entry: entry, state: snapshot)
      end
    end

    def handle_slash_command(sid, session, text)
      if text.start_with?("/eval ")
        code = text[6..-1].to_s
        output, ok = run_code_eval(sid, session, "eval-#{SecureRandom.hex(3)}", code, @config.eval_timeout_ms)
        @agent.send_text_chunk(sid, ok ? output : "Error: #{output}")
      elsif text == "/docs" || text.start_with?("/docs ")
        arg = text[5..-1].to_s.strip
        if arg.empty?
          @agent.send_text_chunk(sid, "Available RBS docs: #{Rgr::Docs.list.join(', ')}\nUsage: /docs <name> or /docs search:<query>")
        elsif arg.start_with?("search:")
          q = arg[7..-1].to_s.strip
          hits = Rgr::Docs.search(q).first(25)
          body = hits.empty? ? "No matches for `#{q}`." : hits.map { |h| "#{h[:name]}:#{h[:line]} #{h[:text]}" }.join("\n")
          @agent.send_text_chunk(sid, body)
        else
          doc = Rgr::Docs.read(arg)
          @agent.send_text_chunk(sid, doc || "Unknown doc `#{arg}`. Available: #{Rgr::Docs.list.join(', ')}")
        end
      elsif text == "/status"
        files = Dir.glob("**/*", base: RGR_DIR).reject { |f| f == ".env" }
        lines = [
          "rgr RSI agent status:",
          "  boot_count: #{Rgr::Host.boot_count}",
          "  provider:   #{@config.provider} (#{@config.configured? ? 'key set' : 'NO API KEY'})",
          "  model:      #{@config.model}",
          "  base_url:   #{@config.base_url}",
          "  session:    #{sid} (#{session.messages.length} messages)",
          "  .rgr files: #{files.join(', ')}"
        ]
        if @last_boot_error
          lines << "  last_boot_error: #{@last_boot_error[:error]}"
        end
        @agent.send_text_chunk(sid, lines.join("\n"))
      elsif text == "/reset"
        session.messages.clear
        @agent.send_text_chunk(sid, "Session history cleared.")
      elsif text == "/reboot"
        msg = schedule_reboot(note: "manual /reboot")
        @agent.send_text_chunk(sid, msg)
      else
        @agent.send_text_chunk(
          sid,
          "Unknown command `#{text}`.\nCommands: /eval <code>, /docs [name|search:q], /status, /reset, /reboot"
        )
      end
      "end_turn"
    end

    def handle_llm_turn(sid, session, text, cancel)
      unless @config.configured?
        @agent.send_text_chunk(
          sid,
          "No LLM API key configured.\n" \
          "Edit `#{ENV_FILE}` and set `DEEPSEEK_API_KEY`, `OPENAI_API_KEY`, or `ANTHROPIC_API_KEY`, then `/reboot` or restart `rgr --tui`.\n" \
          "Tip: `/eval <code>`, `/docs`, `/status`, `/reboot` work offline right now."
        )
        return "end_turn"
      end

      session.messages << { "role" => "user", "content" => text }
      system_prompt = RgrAgent.build_system_prompt(
        cwd: session.cwd,
        boot_count: Rgr::Host.boot_count,
        last_boot_error: @last_boot_error
      )

      round = 0
      while round < @config.max_tool_rounds
        break if cancel.cancelled?
        round += 1

        begin
          turn = @llm.stream_turn(
            system_prompt: system_prompt,
            messages: session.messages,
            cancel: cancel,
            on_text: lambda { |chunk| @agent.send_text_chunk(sid, chunk) },
            on_thought: lambda { |chunk| @agent.send_thought_chunk(sid, chunk) }
          )
        rescue Rgr::Loop::CancelledError
          return "cancelled"
        rescue StandardError => e
          @agent.send_text_chunk(sid, "\n[LLM Error] #{e.message}")
          return "end_turn"
        end

        return "cancelled" if cancel.cancelled?

        tool_calls = turn[:tool_calls]
        assistant_msg = {
          "role" => "assistant",
          "content" => turn[:text]
        }
        if turn[:reasoning].is_a?(String) && !turn[:reasoning].empty?
          assistant_msg["reasoning_content"] = turn[:reasoning]
        end
        unless tool_calls.empty?
          assistant_msg["tool_calls"] = tool_calls.map do |tc|
            { "id" => tc[:id], "name" => tc[:name], "arguments" => tc[:arguments] }
          end
        end
        session.messages << assistant_msg

        break if tool_calls.empty?

        tool_calls.each do |tc|
          return "cancelled" if cancel.cancelled?
          output = execute_tool_call(sid, session, tc)
          session.messages << {
            "role" => "tool",
            "tool_call_id" => tc[:id],
            "content" => output
          }
        end
      end

      if round >= @config.max_tool_rounds
        @agent.send_text_chunk(sid, "\n[Stopped after reaching max tool rounds (#{@config.max_tool_rounds})]")
      end

      cancel.cancelled? ? "cancelled" : "end_turn"
    end

    def execute_tool_call(sid, session, tc)
      if tc[:name] != "code_eval"
        return "Error: unknown tool `#{tc[:name]}`. Only `code_eval` is available."
      end

      args = tc[:arguments].is_a?(Hash) ? tc[:arguments] : {}
      code = args["code"].to_s
      timeout_ms = args["timeout_ms"] ? args["timeout_ms"].to_i : @config.eval_timeout_ms
      timeout_ms = @config.eval_timeout_ms if timeout_ms <= 0

      out, _ok = run_code_eval(sid, session, tc[:id], code, timeout_ms)
      out
    end

    def run_code_eval(sid, session, call_id, code, timeout_ms)
      preview = code.lines.first.to_s.strip
      preview = "#{preview[0, 56]}..." if preview.length > 59
      title = preview.empty? ? "code_eval" : "code_eval: #{preview}"

      @agent.send_tool_call(
        sid,
        tool_call_id: call_id,
        title: title,
        kind: "execute",
        status: "in_progress",
        raw_input: { code: code }
      )

      begin
        val, stdout = Rgr.with_eval_guard(timeout_ms: timeout_ms, max_steps: 2_000_000) do
          Rgr.capture_output { session.eval_binding.eval(code, "(code_eval)", 1) }
        end
        rendered = stdout.empty? ? "=> #{val.inspect}" : "#{stdout}\n=> #{val.inspect}"
        rendered = RgrAgent.truncate_output(rendered)
        @agent.send_tool_call_update(sid, tool_call_id: call_id, status: "completed", raw_output: rendered)
        [rendered, true]
      rescue StandardError => e
        bt = e.backtrace ? e.backtrace.first(5).join("\n  ") : ""
        err_text = bt.empty? ? "#{e.class}: #{e.message}" : "#{e.class}: #{e.message}\n  #{bt}"
        err_text = RgrAgent.truncate_output(err_text)
        @agent.send_tool_call_update(sid, tool_call_id: call_id, status: "failed", raw_output: err_text)
        [err_text, false]
      end
    end
  end
end

Rgr::Loop.run do
  RgrAgent::Runtime.new.serve
end
