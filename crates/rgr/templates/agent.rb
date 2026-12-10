# frozen_string_literal: true
#
# rgr RSI (Recursive Self-Improvement) CodeAct Agent entrypoint (DeepSeek V4).
#
# Lives in `.rgr/agent.rb` alongside `.rgr/.env`.
# Speaks standard ACP (JSON-RPC 2.0) to `rgr --tui` or any ACP client (`rgr --acp`).
# Includes two self-evolvable RSI modules right in Ruby:
# - `RgrAgent::ShellEnv`: detects OS, shell, available CLI tools, git & project context
# - `RgrAgent::Memory`: chunked daily text logs (3-day TTL), durable `MEMORY.md`,
#   and DeepSeek JSON-mode context compaction (editable prompt + normal HTTP request)

module RgrAgent
  RGR_DIR = __dir__ || File.expand_path(".rgr")
  ENTRY_FILE = File.expand_path(__FILE__)
  ENV_FILE = File.join(RGR_DIR, ".env")
  MEMORY_DIR = File.join(RGR_DIR, "memory")
  DAILY_DIR = File.join(MEMORY_DIR, "daily")
  LONG_TERM_MEMORY_FILE = File.join(MEMORY_DIR, "MEMORY.md")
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

  # ---------- DeepSeek Runtime Configuration ----------

  class Config
    DEFAULT_BASE_URL = "https://api.deepseek.com"
    DEFAULT_MODEL = "deepseek-flash"
    DEFAULT_CONTEXT_WINDOW = 1_000_000 # DeepSeek-V4 Flash & Pro both have 1M context

    attr_reader :api_key, :base_url, :model, :max_tokens, :temperature,
                :thinking, :reasoning_effort,
                :context_window, :compact_ratio, :compact_tokens,
                :max_tool_rounds, :eval_timeout_ms,
                :keep_recent_messages, :memory_retention_days

    def initialize
      Dotenv.load(ENV_FILE)

      @api_key = env_str("DEEPSEEK_API_KEY")
      @base_url = env_str("DEEPSEEK_BASE_URL", DEFAULT_BASE_URL).sub(%r{/+\z}, "")
      @model = env_str("DEEPSEEK_MODEL", DEFAULT_MODEL)

      thinking = env_str("DEEPSEEK_THINKING").downcase
      @thinking = thinking.empty? ? nil : thinking
      effort = env_str("DEEPSEEK_REASONING_EFFORT").downcase
      @reasoning_effort = effort.empty? ? nil : effort

      @max_tokens = env_int("DEEPSEEK_MAX_TOKENS", env_int("LLM_MAX_TOKENS", 16_384))
      temp = env_str("DEEPSEEK_TEMPERATURE", env_str("LLM_TEMPERATURE"))
      @temperature = temp.empty? ? nil : temp.to_f

      @context_window = env_int("DEEPSEEK_CONTEXT_WINDOW", env_int("LLM_CONTEXT_WINDOW", DEFAULT_CONTEXT_WINDOW))
      ratio_str = env_str("RGR_COMPACT_RATIO")
      @compact_ratio = ratio_str.empty? ? 0.65 : [[ratio_str.to_f, 0.1].max, 0.95].min
      @compact_tokens = env_int("RGR_COMPACT_TOKENS", (@context_window * @compact_ratio).to_i)

      @max_tool_rounds = env_int("RGR_MAX_TOOL_ROUNDS", 20)
      @eval_timeout_ms = env_int("RGR_EVAL_TIMEOUT_MS", 15_000)
      @keep_recent_messages = env_int("RGR_KEEP_RECENT_MESSAGES", 6)
      @memory_retention_days = env_int("RGR_MEMORY_RETENTION_DAYS", 3)
    end

    def provider
      "deepseek"
    end

    def configured?
      !@api_key.empty?
    end

    private

    def env_str(name, fallback = "")
      v = (ENV[name] || "").strip
      v.empty? ? fallback : v
    end

    def env_int(name, fallback)
      s = env_str(name)
      s.empty? ? fallback : s.to_i
    end
  end

  # ---------- Shell Environment Module (RSI-editable) ----------

  module ShellEnv
    PROBED_TOOLS = %w[
      git rg fd cargo rustc ruby python3 node npm pnpm go docker jq curl make cmake
    ].freeze

    PROJECT_MARKERS = %w[
      Cargo.toml package.json pyproject.toml go.mod Gemfile Makefile CMakeLists.txt
    ].freeze

    @cache = {}

    class << self
      def snapshot(cwd, refresh: false)
        key = cwd.to_s
        return @cache[key] if !refresh && @cache[key]

        uname = run_quick(["uname", "-srm"], cwd) || "unknown"
        shell = ENV["SHELL"] || "unknown"
        user = ENV["USER"] || ENV["USERNAME"] || "unknown"
        term = ENV["TERM"] || "unknown"
        lang = ENV["LANG"] || ENV["LC_ALL"] || "unknown"

        tools = detect_tools
        markers = PROJECT_MARKERS.select { |m| File.exist?(File.join(key, m)) }
        git_info = detect_git(key, tools.include?("git"))

        @cache[key] = {
          os: uname,
          shell: shell,
          user: user,
          term: term,
          lang: lang,
          cwd: key,
          tools: tools,
          project_markers: markers,
          git: git_info
        }
      end

      def to_markdown(cwd, refresh: false)
        info = snapshot(cwd, refresh: refresh)
        lines = [
          "- OS / Arch: `#{info[:os]}` | Shell: `#{info[:shell]}` | User: `#{info[:user]}` | TERM: `#{info[:term]}`",
          "- Available CLI tools: #{info[:tools].empty? ? '(none detected)' : info[:tools].map { |t| "`#{t}`" }.join(', ')}"
        ]
        unless info[:project_markers].empty?
          lines << "- Project markers: #{info[:project_markers].map { |m| "`#{m}`" }.join(', ')}"
        end
        if info[:git]
          g = info[:git]
          lines << "- Git: branch `#{g[:branch]}` (#{g[:dirty_count]} changed files)"
        end
        lines.join("\n")
      end

      private

      def detect_tools
        dirs = (ENV["PATH"] || "").split(":").reject(&:empty?)
        PROBED_TOOLS.select do |tool|
          dirs.any? { |d| File.file?(File.join(d, tool)) }
        end
      end

      def detect_git(cwd, has_git)
        return nil unless has_git
        branch = run_quick(["git", "rev-parse", "--abbrev-ref", "HEAD"], cwd)
        return nil unless branch && !branch.empty?
        porcelain = run_quick(["git", "status", "--porcelain=v1"], cwd) || ""
        dirty = porcelain.lines.count { |l| !l.strip.empty? }
        { branch: branch, dirty_count: dirty }
      end

      def run_quick(cmd, cwd)
        prog = cmd.first.to_s
        args = cmd[1..-1] || []
        res = Rgr::Exec.run(prog, args: args, cwd: cwd, timeout_ms: 1500)
        return nil unless res.success?
        res.stdout.to_s.strip
      rescue StandardError
        nil
      end
    end
  end

  # ---------- RSI Memory Module (pure Ruby, DeepSeek JSON compaction, 3-day temp TTL) ----------
  #
  # - Temporary chunked logs: `.rgr/memory/daily/YYYY-MM-DD.md` (auto-pruned after `retention_days`, default 3)
  # - Durable important memory: `.rgr/memory/MEMORY.md` (distilled project/user facts, tools, active plans)
  # - Context compaction: makes a normal HTTP request to DeepSeek (`response_format: json_object`,
  #   `thinking: disabled`) using `COMPACTION_PROMPT` below; the agent can freely evolve this module.

  class Memory
    COMPACTION_PROMPT = <<~MD
      You are the Memory Compactor for the rgr RSI Agent.
      Given the existing durable `MEMORY.md` and an older chunk of conversation history,
      output a valid JSON object with exactly three string keys:

      1. "rolling_summary": A concise, high-signal continuation summary of the compacted conversation
         so the agent can keep working seamlessly. Preserve: current plan/goals, completed steps,
         exact file paths, symbols, commands, errors, and open TODOs.
      2. "daily_note": 2-6 terse Markdown bullet points summarizing this chunk for today's temporary
         daily log (`.rgr/memory/daily/YYYY-MM-DD.md`).
      3. "long_term_memory": The updated, deduplicated Markdown content for `.rgr/memory/MEMORY.md`.
         Keep ONLY durable, high-value information:
         - User preferences & working style
         - Project architecture conventions & gotchas
         - Reusable tools/libs accumulated in `.rgr/lib/`
         - Active multi-session plans or milestones
         Preserve still-valid items from the existing `MEMORY.md`, remove obsolete noise,
         and keep it concise (< 120 lines).
    MD

    MAX_MEMORY_PROMPT_BYTES = 8 * 1024

    def initialize(config:, llm:)
      @config = config
      @llm = llm
      ensure_dirs
      prune_expired_daily!
    end

    def ensure_dirs
      FileUtils.mkdir_p(DAILY_DIR)
    end

    def today_daily_path(now = Time.now)
      File.join(DAILY_DIR, "#{now.strftime('%Y-%m-%d')}.md")
    end

    # Delete temporary daily memory chunks older than `@config.memory_retention_days` (default 3 days).
    def prune_expired_daily!(now = Time.now)
      return [] unless File.directory?(DAILY_DIR)

      cutoff_epoch = now.to_i - (@config.memory_retention_days * 86_400)
      removed = []
      Dir.glob("*.md", base: DAILY_DIR).each do |name|
        m = /\A(\d{4})-(\d{2})-(\d{2})\.md\z/.match(name)
        next unless m
        begin
          file_time = Time.local(m[1].to_i, m[2].to_i, m[3].to_i, 23, 59, 59)
        rescue ArgumentError
          next
        end
        if file_time.to_i < cutoff_epoch
          FileUtils.rm_f(File.join(DAILY_DIR, name))
          removed << name
        end
      end
      removed
    end

    def read_long_term
      return "" unless File.exist?(LONG_TERM_MEMORY_FILE)
      content = File.read(LONG_TERM_MEMORY_FILE).to_s.strip
      return content if content.bytesize <= MAX_MEMORY_PROMPT_BYTES
      "#{content.byteslice(0, MAX_MEMORY_PROMPT_BYTES)}\n... [truncated MEMORY.md]"
    end

    def write_long_term(markdown)
      ensure_dirs
      File.write(LONG_TERM_MEMORY_FILE, "#{markdown.to_s.strip}\n")
    end

    def remember!(fact)
      ensure_dirs
      stamp = Time.now.strftime("%Y-%m-%d")
      existing = File.exist?(LONG_TERM_MEMORY_FILE) ? File.read(LONG_TERM_MEMORY_FILE).to_s.rstrip : "# Long-Term Memory"
      updated = "#{existing}\n- [#{stamp}] #{fact.to_s.strip}\n"
      File.write(LONG_TERM_MEMORY_FILE, updated)
      LONG_TERM_MEMORY_FILE
    end

    def append_daily!(heading:, body:)
      ensure_dirs
      path = today_daily_path
      stamp = Time.now.strftime("%H:%M:%S")
      entry = "\n## [#{stamp}] #{heading}\n#{body.to_s.strip}\n"
      if File.exist?(path)
        File.write(path, entry, mode: "a")
      else
        header = "# Daily Memory — #{Time.now.strftime('%Y-%m-%d')} (TTL: #{@config.memory_retention_days} days)\n"
        File.write(path, "#{header}#{entry}")
      end
      path
    end

    def record_turn!(user_text:, assistant_text:, tool_count:)
      u = user_text.to_s.strip.gsub(/\s+/, " ")[0, 240]
      a = assistant_text.to_s.strip.gsub(/\s+/, " ")[0, 320]
      body = "- User: #{u}\n- Tools executed: #{tool_count}\n- Outcome: #{a.empty? ? '(no text)' : a}"
      append_daily!(heading: "Turn", body: body)
    rescue StandardError => e
      Rgr.log("memory record_turn! failed: #{e.message}")
    end

    def list_daily_files
      return [] unless File.directory?(DAILY_DIR)
      Dir.glob("*.md", base: DAILY_DIR).sort
    end

    def estimate_tokens(messages, extra_text: nil)
      bytes = extra_text ? extra_text.to_s.bytesize : 0
      messages.each do |m|
        next unless m.is_a?(Hash)
        bytes += m["content"].to_s.bytesize
        bytes += m["reasoning_content"].to_s.bytesize
        if m["tool_calls"].is_a?(Array)
          m["tool_calls"].each do |tc|
            bytes += tc["name"].to_s.bytesize
            bytes += JSON.generate(tc["arguments"] || {}).bytesize
          end
        end
      end
      (bytes / 3) + (messages.length * 6)
    end

    def effective_tokens(messages, system_prompt: nil, last_prompt_tokens: nil)
      est = estimate_tokens(messages, extra_text: system_prompt)
      reported = last_prompt_tokens.to_i
      reported > est ? reported : est
    end

    def needs_compaction?(messages, system_prompt: nil, last_prompt_tokens: nil)
      return false if messages.length <= @config.keep_recent_messages + 1
      effective_tokens(messages, system_prompt: system_prompt, last_prompt_tokens: last_prompt_tokens) >= @config.compact_tokens
    end

    def status(messages, last_usage: nil)
      est = estimate_tokens(messages)
      reported = last_usage.is_a?(Hash) ? last_usage["prompt_tokens"].to_i : 0
      used = reported > est ? reported : est
      pct = @config.context_window > 0 ? ((used.to_f / @config.context_window) * 100.0).round(2) : 0.0
      {
        estimated_tokens: est,
        last_prompt_tokens: reported > 0 ? reported : nil,
        cache_hit_tokens: last_usage.is_a?(Hash) ? last_usage["prompt_cache_hit_tokens"] : nil,
        context_window: @config.context_window,
        usage_percent: pct,
        compact_ratio: @config.compact_ratio,
        compact_threshold: @config.compact_tokens,
        messages_count: messages.length,
        retention_days: @config.memory_retention_days,
        long_term_file: LONG_TERM_MEMORY_FILE,
        long_term_exists: File.exist?(LONG_TERM_MEMORY_FILE),
        daily_files: list_daily_files
      }
    end

    # Compact older messages via a normal HTTP request to DeepSeek using `COMPACTION_PROMPT`.
    def compact!(messages, reason: nil, async: true, cancel: nil)
      return { compacted: false, reason: "DEEPSEEK_API_KEY is not configured" } unless @config.configured?
      return { compacted: false, reason: "not enough messages to compact (#{messages.length})" } if messages.length < 2

      before_msgs = messages.length
      before_tokens = estimate_tokens(messages)

      split_idx = choose_split_index(messages)
      to_compact = messages[0, split_idx]
      recent_tail = messages[split_idx..-1] || []
      return { compacted: false, reason: "nothing to compact" } if to_compact.empty?

      existing_ltm = read_long_term
      transcript = format_transcript(to_compact)

      user_payload = <<~MD
        ## Compaction Reason
        #{reason || 'context approaching threshold'}

        ## Existing MEMORY.md
        #{existing_ltm.empty? ? '(empty)' : existing_ltm}

        ## Conversation Chunk to Compact (#{to_compact.length} messages)
        #{transcript}
      MD

      raw_reply = @llm.complete_json(
        system_prompt: COMPACTION_PROMPT,
        user_prompt: user_payload,
        async: async,
        cancel: cancel
      )

      parsed = parse_compaction_json(raw_reply)
      rolling_summary = parsed["rolling_summary"].to_s.strip
      rolling_summary = raw_reply.to_s.strip[0, 3000] if rolling_summary.empty?

      daily_note = parsed["daily_note"].to_s.strip
      daily_note = rolling_summary if daily_note.empty?
      daily_path = append_daily!(heading: "Compacted #{to_compact.length} messages", body: daily_note)

      long_term = parsed["long_term_memory"].to_s.strip
      write_long_term(long_term) unless long_term.empty?

      pruned = prune_expired_daily!

      summary_msg = {
        "role" => "user",
        "content" => "[Compacted Conversation Summary (#{Time.now.strftime('%Y-%m-%d %H:%M')})]\n#{rolling_summary}"
      }
      messages.replace([summary_msg] + recent_tail)

      {
        compacted: true,
        before_messages: before_msgs,
        after_messages: messages.length,
        before_tokens: before_tokens,
        after_tokens: estimate_tokens(messages),
        daily_path: daily_path,
        long_term_updated: !long_term.empty?,
        pruned_daily: pruned,
        rolling_summary: rolling_summary
      }
    end

    def prompt_section
      ltm = read_long_term
      daily = list_daily_files
      lines = [
        "## RSI Memory System (`RgrAgent::Memory`)",
        "- Long-term memory file: `#{LONG_TERM_MEMORY_FILE}` (durable facts, user preferences, project conventions, accumulated tools).",
        "- Temporary daily chunks: `#{DAILY_DIR}/YYYY-MM-DD.md` (auto-pruned after #{@config.memory_retention_days} days; current: #{daily.empty? ? 'none' : daily.join(', ')}).",
        "- Context compaction runs automatically at #{(@config.compact_ratio * 100).round}% of the #{@config.context_window}-token context window (~#{@config.compact_tokens} tokens), or anytime via `compact_memory!(reason:)` / `/compact`.",
        "- You can call `remember!(fact)` to persist durable insights, or edit `RgrAgent::Memory` / `COMPACTION_PROMPT` directly to adapt memory behavior."
      ]
      unless ltm.empty?
        lines << ""
        lines << "### Loaded Long-Term Memory (`MEMORY.md`)"
        lines << ltm
      end
      lines.join("\n")
    end

    private

    def choose_split_index(messages)
      keep = @config.keep_recent_messages
      if messages.length <= keep
        return messages.length if messages.length <= 2
        idx = messages.length - 1
      else
        idx = messages.length - keep
      end

      while idx < messages.length && messages[idx]["role"] == "tool"
        idx += 1
      end
      idx = messages.length if idx <= 0
      idx
    end

    def format_transcript(msgs)
      out = []
      msgs.each_with_index do |m, i|
        role = m["role"].to_s.upcase
        body = m["content"].to_s
        body = "#{body[0, 1500]}...[truncated]" if body.length > 1500
        line = "[#{i + 1}] #{role}: #{body}"
        if m["tool_calls"].is_a?(Array) && !m["tool_calls"].empty?
          calls = m["tool_calls"].map { |tc| "#{tc['name']}(#{JSON.generate(tc['arguments'] || {})[0, 300]})" }.join("; ")
          line = "#{line}\n  tool_calls: #{calls}"
        end
        out << line
      end
      out.join("\n\n")
    end

    def parse_compaction_json(raw)
      s = raw.to_s.strip
      if (m = /\A```(?:json)?\s*\n(.*?)\n```\z/m.match(s))
        s = m[1].strip
      elsif (first = s.index("{")) && (last = s.rindex("}")) && last > first
        s = s[first..last]
      end
      parsed = JSON.parse(s)
      parsed.is_a?(Hash) ? parsed : {}
    rescue StandardError
      {}
    end
  end

  # ---------- Tool schema & system prompt ----------

  CODE_EVAL_TOOL = {
    name: "code_eval",
    description: <<~TEXT.strip,
      Evaluate Ruby code inside the persistent embedded mruby 4.1.0 runtime.
      Use this for all file I/O, search, shell execution (`Rgr::Exec.run`), HTTP (`HTTP`),
      inspecting API docs (`Rgr::Docs.list`/`read`/`search`), memory helpers (`remember!`, `compact_memory!`),
      creating reusable libs under `.rgr/lib/`, and evolving `.rgr/agent.rb` itself followed by `self_reboot!`.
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

  def self.build_system_prompt(cwd:, boot_count:, last_boot_error:, memory:)
    prompt = <<~MD
      You are the rgr RSI (Recursive Self-Improvement) CodeAct Agent.
      You run inside embedded mruby 4.1.0 hosted by Rust (rgr #{Rgr::VERSION}, boot ##{boot_count}).

      ## Workspace
      - Project cwd: #{cwd}
      - Your agent home: #{RGR_DIR}
      - Your entrypoint: #{ENTRY_FILE}
      - Credentials file: #{ENV_FILE} (NEVER print or expose secret values from .env)

      ## Shell Environment
      #{ShellEnv.to_markdown(cwd)}

      ## Tooling
      - You have one primary tool: `code_eval(code, timeout_ms:)` executing in a persistent Ruby Binding.
      - Built-in Ruby & stdlib: `Regexp`, `File.read`/`write`/`binread`/`binwrite`/`readlines`, `Dir.glob`, `FileUtils`, `Pathname`, `JSON`, `Base64`, `Digest::SHA256`/`MD5`/`SHA1`, `SecureRandom`, `Shellwords`, `URI`, `StringScanner`, `Time#strftime`/`iso8601`, `Encoding`, `Benchmark`.
      - `HTTP`: implements Ruby's `http.rb` (`httprb/http`) gem API (backed by Rust `wreq`):
        - Sync: `HTTP.headers(...).bearer_auth(...).follow.timeout(...).get/post/put/delete(url, json:/form:/params:/body:)`, `resp.status.success?`, `resp.code`, `resp.parse(:json)`, `resp.to_s`, streaming `resp.body.each` / `each_line` / `readpartial`, `HTTP.persistent(origin) { |c| ... }`.
        - Async (Fiber non-blocking inside `Rgr::Loop.run`): `HTTP.get_async` / `post_async` / `request_async(..., cancel: token)` -> `resp.body.each` / `each_line`.
      - `Rgr::Exec`: async/sync subprocesses with process-group kill & output cap: `Rgr::Exec.run("cmd", args: [...], cwd:, env:, timeout_ms:, cancel:)` -> `Rgr::Exec::Result` (`res.success?`, `res.exit_code`, `res.stdout`, `res.stderr`, `res.timed_out?`, `res.truncated?`; omit `args:` to run via `/bin/sh -c`; use `Rgr::Exec.spawn` for streaming).
      - Built-in Binding helpers: `shell_env`, `remember!(fact)`, `compact_memory!(reason:)`, `memory_status`, `self_reboot!(note:)`, `rgr_dir`, `agent_entry`.
      - Other native host APIs: `Rgr::Loop` (Fiber concurrency: `spawn`, `sleep`, `await_all`, `with_timeout`, `CancelToken`), `Rgr::Acp`, `Rgr::Tui` (declarative Ratatui Hash-tree), `Rgr::Host`.
      - Query full RBS signatures on demand via `Rgr::Docs.list`, `Rgr::Docs.read(name)`, or `Rgr::Docs.search(query)`.

      #{memory.prompt_section}

      ## RSI (Self-Improvement) Guidelines
      - Accumulate reusable helpers/tools under `#{File.join(RGR_DIR, 'lib')}` and load them with `require_relative`.
      - You may improve `#{ENTRY_FILE}` directly (including `RgrAgent::ShellEnv`, `RgrAgent::Memory`, and `COMPACTION_PROMPT`) or create `#{File.join(RGR_DIR, 'tui.rb')}` for custom TUI.
      - After modifying `#{ENTRY_FILE}`, call `self_reboot!(note: "...")` to hot-reload after your reply while preserving session history.
      - If a self-edit crashes on boot, the Rust supervisor automatically saves the broken file as `.failed`, restores the last working version, and reports `Rgr::Host.last_boot_error`.

      ## mruby 4.1.0 Notes
      - Inside `rescue SomeError => e`, always re-raise explicitly as `raise e` (never bare `raise`).
      - Prefer `Rgr::Exec.run("cmd", args: [...], timeout_ms: ...)` (or `Rgr::Exec.run("shell cmd", timeout_ms: ...)`) for external commands (non-blocking, timeout & cancel safe).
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

  # ---------- DeepSeek V4 HTTP Client (Streaming SSE + JSON Mode) ----------

  class DeepSeekClient
    def initialize(config)
      @config = config
    end

    # Single non-streaming JSON-mode completion (used by `RgrAgent::Memory.compact!`).
    # Supports both async Fiber execution (`async: true`) and sync execution (`async: false`,
    # safe to call from inside `code_eval` without yielding across a C frame).
    def complete_json(system_prompt:, user_prompt:, async: true, cancel: nil)
      payload = {
        model: @config.model,
        messages: [
          { role: "system", content: system_prompt },
          { role: "user", content: user_prompt }
        ],
        stream: false,
        thinking: { type: "disabled" },
        response_format: { type: "json_object" },
        max_tokens: [@config.max_tokens, 8192].min
      }

      url = "#{@config.base_url}/chat/completions"
      client = HTTP.headers("Authorization" => "Bearer #{@config.api_key}")
      resp =
        if async
          client.post_async(url, json: payload, cancel: cancel)
        else
          client.post(url, json: payload)
        end

      unless resp.status.success?
        raise "DeepSeek compaction HTTP #{resp.code}: #{resp.to_s[0, 400]}"
      end

      data = JSON.parse(resp.to_s)
      choices = data["choices"]
      return "" unless choices.is_a?(Array) && !choices.empty?
      msg = choices[0]["message"]
      msg.is_a?(Hash) ? msg["content"].to_s : ""
    end

    # Stream one DeepSeek V4 turn (supports thinking `reasoning_content`, tool_calls, and SSE usage).
    # Returns `{ text:, reasoning:, tool_calls:, usage: }`.
    def stream_turn(system_prompt:, messages:, cancel:, on_text:, on_thought:)
      api_messages = [{ role: "system", content: system_prompt }]
      messages.each { |m| api_messages << to_deepseek_message(m) }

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
        stream_options: { include_usage: true },
        max_tokens: @config.max_tokens
      }

      if @config.thinking
        payload[:thinking] = { type: @config.thinking }
      end
      if @config.reasoning_effort
        payload[:reasoning_effort] = @config.reasoning_effort
      end
      if @config.thinking == "disabled" && !@config.temperature.nil?
        payload[:temperature] = @config.temperature
      end

      url = "#{@config.base_url}/chat/completions"
      resp = HTTP
        .headers(
          "Authorization" => "Bearer #{@config.api_key}",
          "Accept" => "text/event-stream"
        )
        .post_async(url, json: payload, cancel: cancel)

      unless resp.status.success?
        raise "DeepSeek HTTP #{resp.code}: #{resp.to_s[0, 500]}"
      end

      text_buf = +""
      reasoning_buf = +""
      tool_acc = {} # index => { id:, name:, args_json: }
      usage = nil

      resp.body.each_line do |raw_line|
        break if cancel.cancelled?
        line = raw_line.strip
        next unless line.start_with?("data:")
        data = line[5..-1].to_s.strip
        break if data == "[DONE]"
        next if data.empty?

        evt = parse_json_safe(data)
        next unless evt.is_a?(Hash)

        usage = evt["usage"] if evt["usage"].is_a?(Hash)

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

      { text: text_buf, reasoning: reasoning_buf, tool_calls: tool_calls, usage: usage }
    end

    private

    def to_deepseek_message(msg)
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

  # ---------- Per-session state (history + persistent eval binding + usage) ----------

  class Session
    attr_reader :id, :cwd, :messages, :eval_binding
    attr_accessor :last_usage

    def initialize(id:, cwd:, messages: nil, last_usage: nil, reboot_callback:, memory:)
      @id = id
      @cwd = cwd
      @messages = messages.is_a?(Array) ? messages : []
      @last_usage = last_usage.is_a?(Hash) ? last_usage : nil
      @memory = memory
      @eval_binding = build_eval_binding(reboot_callback)
    end

    def last_prompt_tokens
      @last_usage ? @last_usage["prompt_tokens"] : nil
    end

    def to_snapshot
      {
        "id" => @id,
        "cwd" => @cwd,
        "messages" => @messages,
        "last_usage" => @last_usage
      }
    end

    private

    def build_eval_binding(reboot_callback)
      scope = Object.new
      mem = @memory
      sess = self

      scope.define_singleton_method(:self_reboot!) do |note: nil, entry: nil|
        reboot_callback.call(note: note, entry: entry)
      end
      scope.define_singleton_method(:shell_env) do |refresh: false|
        ShellEnv.snapshot(sess.cwd, refresh: refresh)
      end
      scope.define_singleton_method(:remember!) { |fact| mem.remember!(fact) }
      scope.define_singleton_method(:memory_status) { mem.status(sess.messages, last_usage: sess.last_usage) }
      scope.define_singleton_method(:compact_memory!) do |reason: nil|
        # Sync HTTP inside code_eval avoids yielding a Fiber across mruby's C eval frame.
        res = mem.compact!(sess.messages, reason: reason, async: false)
        sess.last_usage = nil if res[:compacted]
        res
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
      @llm = DeepSeekClient.new(@config)
      @memory = Memory.new(config: @config, llm: @llm)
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
          last_usage: data["last_usage"],
          reboot_callback: method(:schedule_reboot),
          memory: @memory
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
        reboot_callback: method(:schedule_reboot),
        memory: @memory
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
            handle_slash_command(sid, session, text, cancel)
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
        Rgr::Loop.sleep(20)
        Rgr::Host.reboot!(entry: entry, state: snapshot)
      end
    end

    def handle_slash_command(sid, session, text, cancel)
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
      elsif text == "/env"
        @agent.send_text_chunk(sid, ShellEnv.to_markdown(session.cwd, refresh: true))
      elsif text == "/memory"
        st = @memory.status(session.messages, last_usage: session.last_usage)
        ltm = @memory.read_long_term
        reported = st[:last_prompt_tokens] ? " (last API prompt_tokens: #{st[:last_prompt_tokens]}, cache_hit: #{st[:cache_hit_tokens] || 0})" : ""
        body = <<~MD
          Memory status:
          - tokens: ~#{st[:estimated_tokens]} / #{st[:compact_threshold]} (#{st[:usage_percent]}% of #{st[:context_window]} ctx, compact at #{(st[:compact_ratio] * 100).round}%)#{reported}
          - messages: #{st[:messages_count]}
          - daily chunks (#{st[:retention_days]}-day TTL): #{st[:daily_files].empty? ? '(none)' : st[:daily_files].join(', ')}
          - MEMORY.md: #{st[:long_term_exists] ? st[:long_term_file] : '(not yet created)'}
          #{ltm.empty? ? '' : "\n---\n#{ltm}"}
        MD
        @agent.send_text_chunk(sid, body.strip)
      elsif text == "/compact"
        begin
          res = @memory.compact!(session.messages, reason: "manual /compact", async: true, cancel: cancel)
          if res[:compacted]
            session.last_usage = nil
            @agent.send_text_chunk(
              sid,
              "Memory compacted: #{res[:before_messages]} -> #{res[:after_messages]} messages " \
              "(~#{res[:before_tokens]} -> ~#{res[:after_tokens]} tokens).\n" \
              "Daily log: #{res[:daily_path]}\n" \
              "MEMORY.md updated: #{res[:long_term_updated]}\n" \
              "Summary:\n#{res[:rolling_summary]}"
            )
          else
            @agent.send_text_chunk(sid, "Skipped compaction: #{res[:reason]}")
          end
        rescue StandardError => e
          @agent.send_text_chunk(sid, "Compaction failed: #{e.message}")
        end
      elsif text == "/status"
        files = Dir.glob("**/*", base: RGR_DIR).reject { |f| f == ".env" }
        mem = @memory.status(session.messages, last_usage: session.last_usage)
        cache_note = mem[:last_prompt_tokens] ? ", last_prompt=#{mem[:last_prompt_tokens]} (cache_hit=#{mem[:cache_hit_tokens] || 0})" : ""
        lines = [
          "rgr RSI agent status:",
          "  boot_count: #{Rgr::Host.boot_count}",
          "  provider:   #{@config.provider} (#{@config.configured? ? 'key set' : 'NO API KEY'})",
          "  model:      #{@config.model}",
          "  base_url:   #{@config.base_url}",
          "  session:    #{sid} (#{mem[:messages_count]} messages, ~#{mem[:estimated_tokens]}/#{mem[:compact_threshold]} tokens, #{mem[:usage_percent]}% of #{mem[:context_window]} ctx#{cache_note})",
          "  memory:     daily=#{mem[:daily_files].length} (#{mem[:retention_days]}d TTL), MEMORY.md=#{mem[:long_term_exists]}",
          "  .rgr files: #{files.join(', ')}"
        ]
        if @last_boot_error
          lines << "  last_boot_error: #{@last_boot_error[:error]}"
        end
        @agent.send_text_chunk(sid, lines.join("\n"))
      elsif text == "/reset"
        session.messages.clear
        session.last_usage = nil
        @agent.send_text_chunk(sid, "Session history cleared.")
      elsif text == "/reboot"
        msg = schedule_reboot(note: "manual /reboot")
        @agent.send_text_chunk(sid, msg)
      else
        @agent.send_text_chunk(
          sid,
          "Unknown command `#{text}`.\nCommands: /eval <code>, /docs [name|search:q], /env, /memory, /compact, /status, /reset, /reboot"
        )
      end
      "end_turn"
    end

    def handle_llm_turn(sid, session, text, cancel)
      unless @config.configured?
        @agent.send_text_chunk(
          sid,
          "DEEPSEEK_API_KEY is not configured.\n" \
          "Edit `#{ENV_FILE}` and set `DEEPSEEK_API_KEY`, then `/reboot` or restart `rgr --tui`.\n" \
          "Tip: `/eval <code>`, `/env`, `/memory`, `/docs`, `/status`, `/reboot` work offline right now."
        )
        return "end_turn"
      end

      session.messages << { "role" => "user", "content" => text }

      system_prompt = RgrAgent.build_system_prompt(
        cwd: session.cwd,
        boot_count: Rgr::Host.boot_count,
        last_boot_error: @last_boot_error,
        memory: @memory
      )

      # Auto-compact context via `RgrAgent::Memory` when approaching context ratio threshold.
      if @memory.needs_compaction?(
           session.messages,
           system_prompt: system_prompt,
           last_prompt_tokens: session.last_prompt_tokens
         )
        begin
          res = @memory.compact!(session.messages, reason: "auto context threshold", async: true, cancel: cancel)
          if res[:compacted]
            session.last_usage = nil
            @agent.send_thought_chunk(
              sid,
              "[memory auto-compacted #{res[:before_messages]} -> #{res[:after_messages]} messages, ~#{res[:before_tokens]} -> ~#{res[:after_tokens]} tokens]\n"
            )
            system_prompt = RgrAgent.build_system_prompt(
              cwd: session.cwd,
              boot_count: Rgr::Host.boot_count,
              last_boot_error: @last_boot_error,
              memory: @memory
            )
          end
        rescue StandardError => e
          Rgr.log("auto compaction failed: #{e.message}")
        end
      end

      round = 0
      total_tools = 0
      final_text = +""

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
          @agent.send_text_chunk(sid, "\n[DeepSeek Error] #{e.message}")
          return "end_turn"
        end

        return "cancelled" if cancel.cancelled?

        session.last_usage = turn[:usage] if turn[:usage].is_a?(Hash)
        final_text = turn[:text]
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
          total_tools += 1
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

      @memory.record_turn!(user_text: text, assistant_text: final_text, tool_count: total_tools) unless cancel.cancelled?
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
