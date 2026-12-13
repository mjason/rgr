# frozen_string_literal: true
#
# RSI Memory subsystem for `Rgr::Agent` inspired by `earendil-works/pi`:
# - Append-only history (no mid-history pruning) to preserve DeepSeek prefix KV Cache
# - Proactive compaction only when `context_tokens > context_window - reserve_tokens` (default 85% / 850K on 1M ctx)
# - Token-budget verbatim tail (`keep_recent_tokens`, default 20K) snapped to valid turn boundaries
# - Reactive overflow recovery + manual `/compact [instruction]`
# - Subclass `Rgr::Agent::Memory` and register via `memory MyMemory, reserve_tokens: ..., keep_recent_tokens: ...`

module Rgr
  module Agent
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
           - Reusable tools/libs in `.rgr/lib/` and RSI extensions in `.rgr/concerns/`
           - Active multi-session plans or milestones
           Preserve still-valid items from the existing `MEMORY.md`, remove obsolete noise,
           and keep it concise (< 120 lines).
      MD

      MAX_MEMORY_PROMPT_BYTES = 8 * 1024

      OVERFLOW_PATTERNS = [
        "context length",
        "context_length_exceeded",
        "maximum context",
        "too many tokens",
        "token limit",
        "exceeds the limit",
        "prompt is too long",
        "input is too long"
      ].freeze

      attr_reader :config, :llm, :auto_compact, :keep_recent_tokens, :retention_days

      def initialize(config:, llm:, auto_compact: nil, reserve_tokens: nil, keep_recent_tokens: nil, retention_days: nil)
        @config = config
        @llm = llm
        @auto_compact = auto_compact.nil? ? @config.auto_compact : !!auto_compact
        @reserve_tokens_override = reserve_tokens.nil? ? nil : reserve_tokens.to_i
        raw_keep = keep_recent_tokens.nil? ? @config.keep_recent_tokens : keep_recent_tokens.to_i
        @keep_recent_tokens = [raw_keep, 512].max
        @retention_days = retention_days.nil? ? @config.memory_retention_days : [retention_days.to_i, 1].max

        ensure_dirs
        prune_expired_daily!
      end

      def reserve_tokens(config: nil)
        cfg = config || @config
        raw = @reserve_tokens_override.nil? ? cfg.reserve_tokens : @reserve_tokens_override
        Config.clamp_reserve_tokens(raw, cfg.context_window)
      end

      # Override in a subclass of `Rgr::Agent::Memory` to customize the compaction prompt.
      def compaction_prompt
        COMPACTION_PROMPT
      end

      def compact_threshold(config: nil)
        cfg = config || @config
        [cfg.context_window - reserve_tokens(config: cfg), 1024].max
      end

      def ensure_dirs
        FileUtils.mkdir_p(Rgr::Agent.daily_dir)
      end

      def today_daily_path(now = Time.now)
        File.join(Rgr::Agent.daily_dir, "#{now.strftime('%Y-%m-%d')}.md")
      end

      def prune_expired_daily!(now = Time.now)
        daily = Rgr::Agent.daily_dir
        return [] unless File.directory?(daily)

        cutoff_epoch = now.to_i - (@retention_days * 86_400)
        removed = []
        Dir.glob("*.md", base: daily).each do |name|
          m = /\A(\d{4})-(\d{2})-(\d{2})\.md\z/.match(name)
          next unless m
          begin
            file_time = Time.local(m[1].to_i, m[2].to_i, m[3].to_i, 23, 59, 59)
          rescue ArgumentError
            next
          end
          if file_time.to_i < cutoff_epoch
            FileUtils.rm_f(File.join(daily, name))
            removed << name
          end
        end
        removed
      end

      def read_long_term
        path = Rgr::Agent.long_term_memory_file
        return "" unless File.exist?(path)
        content = File.read(path).to_s.strip
        return content if content.bytesize <= MAX_MEMORY_PROMPT_BYTES
        "#{truncate_utf8_bytes(content, MAX_MEMORY_PROMPT_BYTES)}\n... [truncated MEMORY.md]"
      end

      def write_long_term(markdown)
        ensure_dirs
        File.write(Rgr::Agent.long_term_memory_file, "#{markdown.to_s.strip}\n")
      end

      def remember!(fact)
        ensure_dirs
        path = Rgr::Agent.long_term_memory_file
        stamp = Time.now.strftime("%Y-%m-%d")
        existing = File.exist?(path) ? File.read(path).to_s.rstrip : "# Long-Term Memory"
        updated = "#{existing}\n- [#{stamp}] #{fact.to_s.strip}\n"
        File.write(path, updated)
        path
      end

      def append_daily!(heading:, body:)
        ensure_dirs
        path = today_daily_path
        stamp = Time.now.strftime("%H:%M:%S")
        entry = "\n## [#{stamp}] #{heading}\n#{body.to_s.strip}\n"
        if File.exist?(path)
          File.write(path, entry, mode: "a")
        else
          header = "# Daily Memory — #{Time.now.strftime('%Y-%m-%d')} (TTL: #{@retention_days} days)\n"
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
        daily = Rgr::Agent.daily_dir
        return [] unless File.directory?(daily)
        Dir.glob("*.md", base: daily).sort
      end

      def estimate_message_tokens(msg)
        return 0 unless msg.is_a?(Hash)
        bytes = 0
        media_tokens = 0
        content = msg["content"]
        if content.is_a?(Array)
          content.each do |part|
            next unless part.is_a?(Hash)
            case part["type"].to_s
            when "text"
              bytes += part["text"].to_s.bytesize
            when "image_url"
              media_tokens += 1_000
            when "file"
              media_tokens += 2_000
            end
          end
        else
          bytes += content.to_s.bytesize
        end
        if msg["_attachments"].is_a?(Array)
          msg["_attachments"].each do |part|
            next unless part.is_a?(Hash)
            case part["type"].to_s
            when "image_url"
              media_tokens += 1_000
            when "file"
              media_tokens += 2_000
            end
          end
        end
        if msg["tool_calls"].is_a?(Array)
          msg["tool_calls"].each do |tc|
            bytes += tc["name"].to_s.bytesize
            bytes += JSON.generate(tc["arguments"] || {}).bytesize
          end
        end
        (bytes / 3) + media_tokens + 6
      end

      def estimate_tokens(messages, extra_text: nil)
        total = extra_text ? (extra_text.to_s.bytesize / 3) : 0
        messages.each { |m| total += estimate_message_tokens(m) }
        total
      end

      def effective_tokens(messages, system_prompt: nil, last_prompt_tokens: nil)
        est = estimate_tokens(messages, extra_text: system_prompt)
        reported = last_prompt_tokens.to_i
        reported > est ? reported : est
      end

      # pi-style proactive compaction check: `context_tokens > context_window - reserve_tokens`.
      # Override in a `Memory` subclass to customize when auto-compaction fires.
      def should_compact?(messages, system_prompt: nil, last_prompt_tokens: nil, config: nil)
        return false unless @auto_compact
        return false if messages.length < 2
        effective_tokens(messages, system_prompt: system_prompt, last_prompt_tokens: last_prompt_tokens) > compact_threshold(config: config)
      end
      alias needs_compaction? should_compact?

      # Detect provider context-overflow errors for reactive overflow compaction + retry.
      def context_overflow_error?(err)
        msg = err.is_a?(Exception) ? err.message.to_s : err.to_s
        lower = msg.downcase
        OVERFLOW_PATTERNS.any? { |pat| lower.include?(pat) }
      end

      # pi-style cut point: walk backward from the latest message accumulating tokens
      # up to `@keep_recent_tokens`, snapping cleanly so a `tool` result is never orphaned
      # from its preceding assistant `tool_calls` message.
      def choose_cut_index(messages)
        return messages.length if messages.length < 2

        kept_tokens = 0
        idx = messages.length
        reached_budget = false
        i = messages.length - 1
        while i >= 1
          kept_tokens += estimate_message_tokens(messages[i])
          idx = i
          if kept_tokens >= @keep_recent_tokens
            reached_budget = true
            break
          end
          i -= 1
        end

        # If the entire history fits inside keep_recent_tokens (e.g. manual /compact on a
        # short session), keep only the latest turn and compact everything before it.
        unless reached_budget
          idx = messages.length - 1
        end

        # Never leave orphaned `tool` messages at the start of `recent_tail`.
        while idx < messages.length && messages[idx].is_a?(Hash) && messages[idx]["role"] == "tool"
          idx += 1
        end

        # If snapping forward consumed everything (e.g. only 1 assistant+tool turn exists),
        # step backward to the start of that turn so we don't compact nothing unless impossible.
        if idx >= messages.length
          j = messages.length - 1
          j -= 1 while j > 0 && messages[j].is_a?(Hash) && messages[j]["role"] == "tool"
          idx = j > 0 ? j : messages.length
        end

        idx
      end

      def status(messages, last_usage: nil, config: nil)
        cfg = config || @config
        est = estimate_tokens(messages)
        reported = last_usage.is_a?(Hash) ? last_usage["prompt_tokens"].to_i : 0
        used = reported > 0 ? reported : est
        pct = cfg.context_window > 0 ? ((used.to_f / cfg.context_window) * 100.0).round(1) : 0.0
        ltm_path = Rgr::Agent.long_term_memory_file
        {
          memory_class: self.class.name,
          auto_compact: @auto_compact,
          estimated_tokens: est,
          last_prompt_tokens: reported > 0 ? reported : nil,
          cache_hit_tokens: last_usage.is_a?(Hash) ? last_usage["prompt_cache_hit_tokens"] : nil,
          context_window: cfg.context_window,
          usage_percent: pct,
          reserve_tokens: reserve_tokens(config: cfg),
          keep_recent_tokens: @keep_recent_tokens,
          compact_threshold: compact_threshold(config: cfg),
          messages_count: messages.length,
          retention_days: @retention_days,
          long_term_file: ltm_path,
          long_term_exists: File.exist?(ltm_path),
          daily_files: list_daily_files
        }
      end

      def compact!(messages, reason: nil, instruction: nil, async: true, cancel: nil, config: nil)
        cfg = config || @config
        return { compacted: false, reason: "API key is not configured" } unless cfg.configured?
        return { compacted: false, reason: "not enough messages to compact (#{messages.length})" } if messages.length < 2

        before_msgs = messages.length
        before_tokens = estimate_tokens(messages)

        split_idx = choose_cut_index(messages)
        to_compact = messages[0, split_idx]
        recent_tail = messages[split_idx..-1] || []
        return { compacted: false, reason: "nothing to compact" } if to_compact.empty?

        existing_ltm = read_long_term
        transcript = format_transcript(to_compact)

        focus_block =
          if instruction && !instruction.to_s.strip.empty?
            "\n## User Focus Instruction\n#{instruction.to_s.strip}\n"
          else
            ""
          end

        user_payload = <<~MD
          ## Compaction Reason
          #{reason || 'context approaching threshold'}
          #{focus_block}
          ## Existing MEMORY.md
          #{existing_ltm.empty? ? '(empty)' : existing_ltm}

          ## Conversation Chunk to Compact (#{to_compact.length} messages)
          #{transcript}
        MD

        raw_reply = @llm.complete_json(
          system_prompt: compaction_prompt,
          user_prompt: user_payload,
          async: async,
          cancel: cancel,
          config: cfg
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
        mode = @auto_compact ? "#{compact_threshold / 1000}K (reserve #{reserve_tokens / 1000}K, keep #{@keep_recent_tokens / 1000}K)" : "manual only"
        lines = [
          "## Memory",
          "- Long-term: `#{Rgr::Agent.long_term_memory_file}` (`remember!(fact)`) | Daily (#{@retention_days}d TTL): #{daily.empty? ? 'none' : daily.join(', ')} | Compaction: #{mode} (`compact_memory!`)."
        ]
        unless ltm.empty?
          lines << ""
          lines << ltm
        end
        lines.join("\n")
      end

      private

      def truncate_utf8_bytes(str, max_bytes)
        return str if str.bytesize <= max_bytes
        out = +""
        bytes = 0
        str.each_char do |ch|
          ch_bytes = ch.bytesize
          break if bytes + ch_bytes > max_bytes
          out << ch
          bytes += ch_bytes
        end
        out
      end

      def format_message_content(content)
        return content.to_s unless content.is_a?(Array)
        parts = []
        content.each do |part|
          next unless part.is_a?(Hash)
          case part["type"].to_s
          when "text"
            t = part["text"].to_s
            parts << t unless t.empty?
          when "image_url"
            meta = part["_meta"].is_a?(Hash) ? part["_meta"] : {}
            label = meta["name"] || "image"
            path_hint = meta["path"] ? " (#{meta['path']})" : ""
            parts << "[image: #{label}#{path_hint}]"
          when "file"
            meta = part["_meta"].is_a?(Hash) ? part["_meta"] : {}
            label = meta["name"] || part["file_id"] || "file"
            path_hint = meta["path"] ? " (#{meta['path']})" : ""
            parts << "[file: #{label}#{path_hint}]"
          end
        end
        parts.join("\n")
      end

      def format_transcript(msgs)
        out = []
        msgs.each_with_index do |m, i|
          role = m["role"].to_s.upcase
          body = format_message_content(m["content"])
          if m["_attachments"].is_a?(Array) && !m["_attachments"].empty?
            att_summary = format_message_content(m["_attachments"])
            body = body.empty? ? att_summary : "#{body}\n#{att_summary}" unless att_summary.empty?
          end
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
  end
end
