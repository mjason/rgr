# frozen_string_literal: true
#
# RSI Memory subsystem for `Rgr::Agent`:
# - Stage 1: zero-cost pruner trimming older oversized tool outputs
# - Stage 2: DeepSeek JSON-mode compaction updating daily logs (3-day TTL) + `MEMORY.md`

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
           - Reusable tools/libs in `.rgr/lib/` and RSI extensions in `.rgr/patches/`
           - Active multi-session plans or milestones
           Preserve still-valid items from the existing `MEMORY.md`, remove obsolete noise,
           and keep it concise (< 120 lines).
      MD

      MAX_MEMORY_PROMPT_BYTES = 8 * 1024
      PRUNED_TOOL_KEEP_BYTES = 600

      def initialize(config:, llm:)
        @config = config
        @llm = llm
        ensure_dirs
        prune_expired_daily!
      end

      def compaction_prompt
        COMPACTION_PROMPT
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

        cutoff_epoch = now.to_i - (@config.memory_retention_days * 86_400)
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
        "#{content.byteslice(0, MAX_MEMORY_PROMPT_BYTES)}\n... [truncated MEMORY.md]"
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
        daily = Rgr::Agent.daily_dir
        return [] unless File.directory?(daily)
        Dir.glob("*.md", base: daily).sort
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

      # Stage-1 zero-LLM-cost pruner: trim oversized tool outputs from older turns.
      def prune_old_tool_outputs!(messages)
        limit_idx = messages.length - @config.keep_recent_messages
        return 0 if limit_idx <= 0

        saved_bytes = 0
        limit_idx.times do |i|
          msg = messages[i]
          next unless msg.is_a?(Hash) && msg["role"] == "tool"
          content = msg["content"].to_s
          next if content.bytesize <= PRUNED_TOOL_KEEP_BYTES + 128

          head = content.byteslice(0, PRUNED_TOOL_KEEP_BYTES)
          trimmed = "#{head}\n... [pruned #{content.bytesize - PRUNED_TOOL_KEEP_BYTES} bytes of older tool output]"
          saved_bytes += content.bytesize - trimmed.bytesize
          msg["content"] = trimmed
        end
        saved_bytes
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
        ltm_path = Rgr::Agent.long_term_memory_file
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
          long_term_file: ltm_path,
          long_term_exists: File.exist?(ltm_path),
          daily_files: list_daily_files
        }
      end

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
          system_prompt: compaction_prompt,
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
          "## RSI Memory System (`Rgr::Agent::Memory`)",
          "- Long-term memory file: `#{Rgr::Agent.long_term_memory_file}` (durable facts, user preferences, project conventions, accumulated tools).",
          "- Temporary daily chunks: `#{Rgr::Agent.daily_dir}/YYYY-MM-DD.md` (auto-pruned after #{@config.memory_retention_days} days; current: #{daily.empty? ? 'none' : daily.join(', ')}).",
          "- Two-stage compaction: Stage 1 trims old oversized tool outputs for free; Stage 2 compacts via DeepSeek JSON mode at #{(@config.compact_ratio * 100).round}% of the #{@config.context_window}-token context window (~#{@config.compact_tokens} tokens), or anytime via `compact_memory!(reason:)` / `/compact`.",
          "- Call `remember!(fact)` to persist durable insights, or customize `Rgr::Agent::Memory#compaction_prompt` via subclassing / `.rgr/patches/*.rb`."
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
  end
end
