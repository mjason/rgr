# frozen_string_literal: true
#
# Per-session state (chat history, append-only JSONL event log, persistent eval Binding).

module Rgr
  module Agent
    class Session
      attr_reader :id, :cwd, :messages, :events, :eval_binding
      attr_accessor :last_usage, :title, :updated_at

      def initialize(id:, cwd:, messages: nil, last_usage: nil, title: nil, updated_at: nil, events: nil, reboot_callback:, memory:, ui:, agent_runtime: nil)
        @id = id
        @cwd = cwd
        @messages = messages.is_a?(Array) ? messages : []
        @last_usage = last_usage.is_a?(Hash) ? last_usage : nil
        @title = title || "New Chat"
        @updated_at = updated_at || Time.now.utc.iso8601
        @events = events.is_a?(Array) ? events : []
        @seq = @events.empty? ? 0 : @events.last["seq"].to_i
        @pending_stream_type = nil
        @pending_stream_buf = +""
        @memory = memory
        @ui = ui
        @agent_runtime = agent_runtime
        @eval_binding = build_eval_binding(reboot_callback)
      end

      def last_prompt_tokens
        @last_usage ? @last_usage["prompt_tokens"] : nil
      end

      def log_path
        File.join(Rgr::Agent.sessions_dir, "#{@id}.jsonl")
      end

      # Append a structured UI/replay event and persist it to `.rgr/sessions/<id>.jsonl`.
      # Consecutive `thought_chunk` / `text_chunk` tokens are coalesced in memory and
      # flushed as a single JSONL record on block boundaries to keep logs compact & fast.
      def record_event(type, fields = {})
        type_str = type.to_s
        if type_str == "thought_chunk" || type_str == "text_chunk"
          chunk = fields[:text] || fields["text"]
          if @pending_stream_type == type_str
            @pending_stream_buf << chunk.to_s
            @updated_at = Time.now.utc.iso8601
            return nil
          end
          flush_stream_buffer!
          @pending_stream_type = type_str
          @pending_stream_buf = +chunk.to_s
          @updated_at = Time.now.utc.iso8601
          return nil
        end

        flush_stream_buffer!
        append_persisted_event(type_str, fields)
      end

      def flush_stream_buffer!
        return unless @pending_stream_type
        t = @pending_stream_type
        buf = @pending_stream_buf
        @pending_stream_type = nil
        @pending_stream_buf = +""
        append_persisted_event(t, { text: buf }) unless buf.empty?
      end

      def replay_since(after_seq)
        flush_stream_buffer!
        cutoff = after_seq.to_i
        return @events if cutoff <= 0
        @events.select { |e| e["seq"].to_i > cutoff }
      end

      def clear_history!
        @pending_stream_type = nil
        @pending_stream_buf = +""
        @messages.clear
        @events.clear
        @seq = 0
        @last_usage = nil
        @title = "New Chat"
        @updated_at = Time.now.utc.iso8601
        FileUtils.rm_f(log_path) if File.exist?(log_path)
      end

      def summary_hash
        {
          "id" => @id,
          "title" => @title,
          "updatedAt" => @updated_at,
          "messageCount" => @messages.length
        }
      end

      def to_snapshot
        {
          "id" => @id,
          "cwd" => @cwd,
          "title" => @title,
          "updated_at" => @updated_at,
          "messages" => @messages,
          "last_usage" => @last_usage
        }
      end

      def self.load_from_disk(path, reboot_callback:, memory:, ui:, agent_runtime: nil)
        sid = File.basename(path, ".jsonl")
        events = []
        File.readlines(path, chomp: true).each do |line|
          next if line.strip.empty?
          begin
            ev = JSON.parse(line)
            events << ev if ev.is_a?(Hash)
          rescue StandardError
            # Skip partial/corrupt trailing line
          end
        end

        messages = []
        title = "New Chat"
        updated_at = nil
        last_usage = nil
        cur_text = +""
        cur_thought = +""

        flush_assistant = lambda do
          unless cur_text.empty? && cur_thought.empty?
            m = { "role" => "assistant", "content" => cur_text.dup }
            m["reasoning_content"] = cur_thought.dup unless cur_thought.empty?
            messages << m
            cur_text = +""
            cur_thought = +""
          end
        end

        events.each do |ev|
          updated_at = ev["ts"] if ev["ts"]
          case ev["type"]
          when "user_message"
            flush_assistant.call
            txt = ev["text"].to_s
            if title == "New Chat" && !txt.strip.empty?
              clean = txt.strip.gsub(/\s+/, " ")
              title = clean.length > 44 ? "#{clean[0, 44]}..." : clean
            end
            messages << { "role" => "user", "content" => txt }
          when "thought_chunk"
            cur_thought << ev["text"].to_s
          when "text_chunk"
            cur_text << ev["text"].to_s
          when "turn_end"
            last_usage = ev["usage"] if ev["usage"].is_a?(Hash)
            flush_assistant.call
          end
        end
        flush_assistant.call

        new(
          id: sid,
          cwd: Dir.pwd,
          messages: messages,
          last_usage: last_usage,
          title: title,
          updated_at: updated_at,
          events: events,
          reboot_callback: reboot_callback,
          memory: memory,
          ui: ui,
          agent_runtime: agent_runtime
        )
      rescue StandardError => e
        Rgr.log("failed to load session #{path}: #{e.message}")
        nil
      end

      private

      def append_persisted_event(type_str, fields)
        @seq += 1
        @updated_at = Time.now.utc.iso8601
        ev = { "seq" => @seq, "type" => type_str, "ts" => @updated_at }
        fields.each { |k, v| ev[k.to_s] = v unless v.nil? }
        @events << ev
        persist_event(ev)
        ev
      end

      def persist_event(ev)
        FileUtils.mkdir_p(Rgr::Agent.sessions_dir)
        File.write(log_path, "#{JSON.generate(ev)}\n", mode: "a")
      rescue StandardError => e
        Rgr.log("failed to persist session event: #{e.message}")
      end

      def build_eval_binding(reboot_callback)
        scope = Object.new
        scope.extend(Rgr::UI::Helper)
        mem = @memory
        sess = self
        ui_surface = @ui
        rt = @agent_runtime

        scope.define_singleton_method(:self_reboot!) do |note: nil, entry: nil|
          reboot_callback.call(note: note, entry: entry)
        end
        scope.define_singleton_method(:shell_env) do |refresh: false|
          ShellEnv.snapshot(sess.cwd, refresh: refresh)
        end
        scope.define_singleton_method(:remember!) { |fact| mem.remember!(fact) }
        scope.define_singleton_method(:memory_status) { mem.status(sess.messages, last_usage: sess.last_usage) }
        scope.define_singleton_method(:compact_memory!) do |reason: nil|
          res = mem.compact!(sess.messages, reason: reason, async: true, cancel: Rgr::Loop.current_cancel)
          sess.last_usage = nil if res[:compacted]
          res
        end
        scope.define_singleton_method(:agent) { rt }
        scope.define_singleton_method(:ui) { ui_surface }
        scope.define_singleton_method(:session_id) { sess.id }
        scope.define_singleton_method(:rgr_dir) { Rgr::Agent.rgr_dir }
        scope.define_singleton_method(:agent_entry) { Rgr::Agent.entry_file }
        scope.define_singleton_method(:patches_dir) { Rgr::Agent.patches_dir }
        scope.define_singleton_method(:lib_dir) { Rgr::Agent.lib_dir }
        scope.define_singleton_method(:set_timeout) do |ms, name: nil, replace: true, &blk|
          Rgr::Loop.set_timeout(ms, name: name, replace: replace, &blk)
        end
        scope.define_singleton_method(:set_interval) do |ms, name: nil, immediate: false, replace: true, &blk|
          Rgr::Loop.set_interval(ms, name: name, immediate: immediate, replace: replace, &blk)
        end
        scope.define_singleton_method(:clear_timer) { |id_or_name| Rgr::Loop.clear_timer(id_or_name) }
        scope.define_singleton_method(:clear_timeout) { |id_or_name| Rgr::Loop.clear_timeout(id_or_name) }
        scope.define_singleton_method(:clear_interval) { |id_or_name| Rgr::Loop.clear_interval(id_or_name) }

        rt.setup_eval_scope(scope, sess) if rt && rt.respond_to?(:setup_eval_scope)
        scope.instance_eval { binding }
      end
    end
  end
end
