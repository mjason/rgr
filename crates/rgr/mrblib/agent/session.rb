# frozen_string_literal: true
#
# Per-session state backed by SQLite (`Rgr::Store` — WAL + FTS5) with automatic
# one-time import of legacy `.rgr/sessions/*.jsonl` logs.

module Rgr
  module Agent
    class Session
      STREAM_FLUSH_INTERVAL_SEC = 2.0
      STREAM_FLUSH_MAX_BYTES = 4096

      attr_reader :id, :cwd, :messages, :events, :eval_binding, :model_key, :effort
      attr_accessor :last_usage, :title, :updated_at

      def initialize(id:, cwd:, messages: nil, last_usage: nil, title: nil, updated_at: nil, events: nil, model_key: nil, effort: nil, reboot_callback:, memory:, ui:, agent_runtime: nil)
        @id = id
        @cwd = cwd
        @messages = messages.is_a?(Array) ? messages : []
        @last_usage = last_usage.is_a?(Hash) ? last_usage : nil
        @title = title || "New Chat"
        @updated_at = updated_at || Time.now.utc.iso8601
        @events = events.is_a?(Array) ? events : []
        @model_key = model_key && !model_key.to_s.strip.empty? ? model_key.to_s.strip : nil
        @effort = effort && !effort.to_s.strip.empty? ? effort.to_s.strip : nil
        @prefs_dirty = !(@model_key.nil? && @effort.nil?)
        @seq = @events.empty? ? 0 : @events.last["seq"].to_i
        @pending_stream_type = nil
        @pending_stream_buf = +""
        @pending_stream_started_at = nil
        @memory = memory
        @ui = ui
        @agent_runtime = agent_runtime
        @turn_busy = false
        @turn_waiters = []
        @eval_binding = build_eval_binding(reboot_callback)
      end

      def self.store_ready?
        defined?(Rgr::Store) && Rgr::Store.open?
      end

      def model_key=(val)
        norm = val && !val.to_s.strip.empty? ? val.to_s.strip : nil
        @prefs_dirty = true if norm != @model_key
        @model_key = norm
      end

      def effort=(val)
        norm = val && !val.to_s.strip.empty? ? val.to_s.strip : nil
        @prefs_dirty = true if norm != @effort
        @effort = norm
      end

      def busy?
        !!@turn_busy
      end

      # Acquire exclusive turn access on this session in FIFO order (Fiber-cooperative & cancel-safe).
      def with_turn_lock(cancel = nil)
        if @turn_busy
          ticket = Object.new
          @turn_waiters << ticket
          begin
            while @turn_busy || @turn_waiters.first != ticket
              raise Rgr::Loop::CancelledError, "turn cancelled while queued" if cancel && cancel.cancelled?
              Rgr::Loop.sleep(15, cancel: cancel)
            end
          rescue => e
            @turn_waiters.delete(ticket)
            raise e
          end
          @turn_waiters.shift
        end

        @turn_busy = true
        begin
          yield
        ensure
          @turn_busy = false
        end
      end

      def last_prompt_tokens
        @last_usage ? @last_usage["prompt_tokens"] : nil
      end

      def log_path
        File.join(Rgr::Agent.sessions_dir, "#{@id}.jsonl")
      end

      # Persist or update this session's metadata row in SQLite `sessions`.
      def save_meta!
        return unless self.class.store_ready?
        now = @updated_at || Time.now.utc.iso8601
        usage_json = @last_usage ? JSON.generate(@last_usage) : nil
        Rgr::Store.exec(
          "INSERT INTO sessions(id, cwd, title, updated_at, last_usage_json, created_at) " \
          "VALUES (?, ?, ?, ?, ?, ?) " \
          "ON CONFLICT(id) DO UPDATE SET " \
          "cwd = excluded.cwd, title = excluded.title, updated_at = excluded.updated_at, last_usage_json = excluded.last_usage_json",
          [@id, @cwd, @title, now, usage_json, now]
        )
        if @prefs_dirty
          Rgr::Store.bucket("session_prefs").set(@id, { "model_key" => @model_key, "effort" => @effort })
          @prefs_dirty = false
        end
      rescue StandardError => e
        Rgr.log("failed to save session meta (#{@id}): #{e.message}")
      end

      # Append a structured UI/replay event and persist it to SQLite (`session_events` + FTS5).
      # Consecutive `thought_chunk` / `text_chunk` tokens are coalesced in memory and flushed
      # on block boundaries or every `STREAM_FLUSH_INTERVAL_SEC` / `STREAM_FLUSH_MAX_BYTES`
      # so long thinking/streaming turns survive unexpected restarts.
      def record_event(type, fields = {})
        type_str = type.to_s
        if type_str == "thought_chunk" || type_str == "text_chunk"
          chunk = fields[:text] || fields["text"]
          now_f = Time.now.to_f
          if @pending_stream_type == type_str
            @pending_stream_buf << chunk.to_s
            @updated_at = Time.now.utc.iso8601
            if @pending_stream_started_at && now_f < @pending_stream_started_at
              @pending_stream_started_at = now_f
            end
            if @pending_stream_buf.bytesize >= STREAM_FLUSH_MAX_BYTES ||
               (@pending_stream_started_at && (now_f - @pending_stream_started_at) >= STREAM_FLUSH_INTERVAL_SEC)
              flush_stream_buffer!
            end
            return nil
          end
          flush_stream_buffer!
          @pending_stream_type = type_str
          @pending_stream_buf = +chunk.to_s
          @pending_stream_started_at = now_f
          @updated_at = Time.now.utc.iso8601
          flush_stream_buffer! if @pending_stream_buf.bytesize >= STREAM_FLUSH_MAX_BYTES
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
        @pending_stream_started_at = nil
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
        @pending_stream_started_at = nil
        @messages.clear
        @events.clear
        @seq = 0
        @last_usage = nil
        @title = "New Chat"
        @updated_at = Time.now.utc.iso8601
        if self.class.store_ready?
          begin
            Rgr::Store.transaction do
              Rgr::Store.exec("DELETE FROM session_events WHERE session_id = ?", [@id])
              save_meta!
            end
          rescue StandardError => e
            Rgr.log("failed to clear session history in store (#{@id}): #{e.message}")
          end
        end
        FileUtils.rm_f(log_path) if File.exist?(log_path)
      end

      def summary_hash
        {
          "id" => @id,
          "title" => @title,
          "updatedAt" => @updated_at,
          "messageCount" => @messages.length,
          "busy" => busy?,
          "modelKey" => @model_key,
          "effort" => @effort
        }
      end

      def to_snapshot
        {
          "id" => @id,
          "cwd" => @cwd,
          "title" => @title,
          "updated_at" => @updated_at,
          "messages" => @messages,
          "last_usage" => @last_usage,
          "model_key" => @model_key,
          "effort" => @effort
        }
      end

      # Permanently delete a session and all of its events/FTS index entries (plus any legacy JSONL).
      def self.delete_from_store!(sid)
        sid_str = sid.to_s
        if store_ready?
          Rgr::Store.transaction do
            Rgr::Store.exec("DELETE FROM sessions WHERE id = ?", [sid_str])
            Rgr::Store.exec("DELETE FROM session_events_fts WHERE session_id = ?", [sid_str])
          end
          Rgr::Store.bucket("session_prefs").delete(sid_str)
        end
        legacy = File.join(Rgr::Agent.sessions_dir, "#{sid_str}.jsonl")
        FileUtils.rm_f(legacy) if File.exist?(legacy)
        true
      rescue StandardError => e
        Rgr.log("failed to delete session #{sid_str}: #{e.message}")
        false
      end

      # Import any not-yet-migrated legacy `.rgr/sessions/*.jsonl` logs into SQLite once.
      def self.import_legacy_jsonl_dir!(dir)
        return 0 unless store_ready? && File.directory?(dir)

        meta_bucket = Rgr::Store.bucket("rgr_meta")
        imported = 0
        Dir.glob("*.jsonl", base: dir).sort.each do |name|
          sid = File.basename(name, ".jsonl")
          next if meta_bucket.get("jsonl_imported:#{sid}")

          existing = Rgr::Store.query("SELECT 1 AS ok FROM sessions WHERE id = ? LIMIT 1", [sid])
          if !existing.empty?
            meta_bucket.set("jsonl_imported:#{sid}", true)
            next
          end

          path = File.join(dir, name)
          events = parse_jsonl_file(path)
          rebuilt = reconstruct_from_events(events)
          now = rebuilt[:updated_at] || Time.now.utc.iso8601
          usage_json = rebuilt[:last_usage] ? JSON.generate(rebuilt[:last_usage]) : nil

          Rgr::Store.transaction do
            Rgr::Store.exec(
              "INSERT OR IGNORE INTO sessions(id, cwd, title, updated_at, last_usage_json, created_at) VALUES (?, ?, ?, ?, ?, ?)",
              [sid, Dir.pwd, rebuilt[:title], now, usage_json, now]
            )
            events.each_with_index do |ev, idx|
              seq = ev["seq"].to_i > 0 ? ev["seq"].to_i : (idx + 1)
              type_str = ev["type"].to_s
              ts = ev["ts"].to_s.empty? ? now : ev["ts"].to_s
              searchable = extract_searchable_text(type_str, ev)
              Rgr::Store.exec(
                "INSERT OR IGNORE INTO session_events(session_id, seq, event_type, ts, payload_json, searchable_text) VALUES (?, ?, ?, ?, ?, ?)",
                [sid, seq, type_str, ts, JSON.generate(ev), searchable]
              )
            end
          end
          meta_bucket.set("jsonl_imported:#{sid}", true)
          imported += 1
        rescue StandardError => e
          Rgr.log("failed to import legacy session #{name}: #{e.message}")
        end
        imported
      end

      # Load all persisted sessions from SQLite (importing legacy JSONL files first if present).
      def self.load_all_from_store(reboot_callback:, memory:, ui:, agent_runtime: nil)
        return [] unless store_ready?
        import_legacy_jsonl_dir!(Rgr::Agent.sessions_dir)

        rows = Rgr::Store.query(
          "SELECT id, cwd, title, updated_at, last_usage_json FROM sessions ORDER BY updated_at DESC"
        )
        sessions = []
        rows.each do |row|
          sid = row["id"].to_s
          ev_rows = Rgr::Store.query(
            "SELECT payload_json FROM session_events WHERE session_id = ? ORDER BY seq ASC",
            [sid]
          )
          events = []
          ev_rows.each do |er|
            begin
              parsed = JSON.parse(er["payload_json"].to_s)
              events << parsed if parsed.is_a?(Hash)
            rescue StandardError
              # Skip corrupt row
            end
          end

          rebuilt = reconstruct_from_events(events)
          last_usage =
            if row["last_usage_json"] && !row["last_usage_json"].to_s.empty?
              (JSON.parse(row["last_usage_json"].to_s) rescue rebuilt[:last_usage])
            else
              rebuilt[:last_usage]
            end
          title = row["title"].to_s.empty? ? rebuilt[:title] : row["title"].to_s
          prefs = (Rgr::Store.bucket("session_prefs").get(sid) rescue nil)
          prefs = {} unless prefs.is_a?(Hash)

          sessions << new(
            id: sid,
            cwd: row["cwd"].to_s.empty? ? Dir.pwd : row["cwd"].to_s,
            messages: rebuilt[:messages],
            last_usage: last_usage,
            title: title,
            updated_at: row["updated_at"] || rebuilt[:updated_at],
            events: events,
            model_key: prefs["model_key"],
            effort: prefs["effort"],
            reboot_callback: reboot_callback,
            memory: memory,
            ui: ui,
            agent_runtime: agent_runtime
          )
        end
        sessions
      rescue StandardError => e
        Rgr.log("failed to load sessions from SQLite: #{e.message}")
        []
      end

      def self.load_from_disk(path, reboot_callback:, memory:, ui:, agent_runtime: nil)
        sid = File.basename(path, ".jsonl")
        events = parse_jsonl_file(path)
        rebuilt = reconstruct_from_events(events)

        new(
          id: sid,
          cwd: Dir.pwd,
          messages: rebuilt[:messages],
          last_usage: rebuilt[:last_usage],
          title: rebuilt[:title],
          updated_at: rebuilt[:updated_at],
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

      def self.parse_jsonl_file(path)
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
        events
      end

      def self.reconstruct_from_events(events)
        messages = []
        title = "New Chat"
        updated_at = nil
        last_usage = nil
        cur_text = +""
        cur_thought = +""

        flush_assistant = lambda do
          unless cur_text.empty?
            m = { "role" => "assistant", "content" => cur_text.dup }
            m["reasoning_content"] = cur_thought.dup unless cur_thought.empty?
            messages << m
          end
          cur_text = +""
          cur_thought = +""
        end

        events.each do |ev|
          updated_at = ev["ts"] if ev["ts"]
          case ev["type"]
          when "user_message"
            flush_assistant.call
            txt = ev["text"].to_s
            atts = ev["attachments"].is_a?(Array) ? ev["attachments"] : []
            if title == "New Chat"
              title_src = txt.strip
              first_att = atts.first
              title_src = "📎 #{first_att['name']}" if title_src.empty? && first_att.is_a?(Hash) && !first_att["name"].to_s.empty?
              unless title_src.empty?
                clean = title_src.gsub(/\s+/, " ")
                title = clean.length > 44 ? "#{clean[0, 44]}..." : clean
              end
            end
            unless atts.empty?
              att_notes = atts.select { |a| a.is_a?(Hash) }.map do |a|
                kind = a["isImage"] ? "image" : "file"
                "[Attached #{kind}: `#{a['name'] || 'attachment'}` (#{a['mimeType'] || 'application/octet-stream'}, #{a['size'].to_i} bytes)]"
              end
              unless att_notes.empty?
                txt = txt.strip.empty? ? att_notes.join("\n") : "#{txt}\n\n#{att_notes.join("\n")}"
              end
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

        {
          messages: messages,
          title: title,
          updated_at: updated_at,
          last_usage: last_usage
        }
      end

      def self.extract_searchable_text(type_str, ev)
        case type_str
        when "user_message"
          txt = ev["text"].to_s
          return "" if txt.lstrip.start_with?("/search")
          atts = ev["attachments"].is_a?(Array) ? ev["attachments"] : []
          att_names = atts.select { |a| a.is_a?(Hash) }.map { |a| a["name"].to_s }.reject(&:empty?)
          att_names.empty? ? txt : "#{txt}\n#{att_names.join(' ')}".strip
        when "text_chunk"
          ev["text"].to_s
        when "tool_call"
          title = ev["title"].to_s
          code = ev["rawInput"].is_a?(Hash) ? ev["rawInput"]["code"].to_s : ""
          "#{title}\n#{code[0, 4096]}".strip
        when "tool_call_update"
          ev["rawOutput"].to_s[0, 2048]
        when "ui_card"
          title = ev["title"].to_s
          plain = ev["html"].to_s.gsub(/<[^>]+>/, " ").gsub(/\s+/, " ").strip
          "#{title}\n#{plain[0, 2048]}".strip
        when "compaction"
          ev["summary"].to_s
        else
          ""
        end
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
        if self.class.store_ready?
          type_str = ev["type"].to_s
          searchable = self.class.extract_searchable_text(type_str, ev)
          Rgr::Store.transaction do
            save_meta!
            Rgr::Store.exec(
              "INSERT OR REPLACE INTO session_events(session_id, seq, event_type, ts, payload_json, searchable_text) VALUES (?, ?, ?, ?, ?, ?)",
              [@id, ev["seq"].to_i, type_str, ev["ts"].to_s, JSON.generate(ev), searchable]
            )
          end
        else
          FileUtils.mkdir_p(Rgr::Agent.sessions_dir)
          File.write(log_path, "#{JSON.generate(ev)}\n", mode: "a")
        end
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
        scope.define_singleton_method(:memory_status) do
          cfg = rt ? rt.config_for(sess) : nil
          mem.status(sess.messages, last_usage: sess.last_usage, config: cfg)
        end
        scope.define_singleton_method(:compact_memory!) do |reason: nil, instruction: nil|
          cfg = rt ? rt.config_for(sess) : nil
          res = mem.compact!(sess.messages, reason: reason, instruction: instruction, async: true, cancel: Rgr::Loop.current_cancel, config: cfg)
          sess.last_usage = nil if res[:compacted]
          res
        end
        scope.define_singleton_method(:agent) { rt }
        scope.define_singleton_method(:ui) { ui_surface }
        scope.define_singleton_method(:session_id) { sess.id }
        scope.define_singleton_method(:rgr_dir) { Rgr::Agent.rgr_dir }
        scope.define_singleton_method(:agent_entry) { Rgr::Agent.entry_file }
        scope.define_singleton_method(:patches_dir) { Rgr::Agent.patches_dir }
        scope.define_singleton_method(:concerns_dir) { Rgr::Agent.concerns_dir }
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
        scope.define_singleton_method(:cron) do |expr, name: nil, replace: true, &blk|
          Rgr::Loop.cron(expr, name: name, replace: replace, &blk)
        end
        scope.define_singleton_method(:clear_cron) { |id_or_name| Rgr::Loop.clear_cron(id_or_name) }
        scope.define_singleton_method(:publish) do |topic, payload = nil, source: "code_eval"|
          Rgr::Bus.publish(topic, payload, source: source)
        end
        scope.define_singleton_method(:publish_sync) do |topic, payload = nil, source: "code_eval"|
          Rgr::Bus.publish_sync(topic, payload, source: source)
        end
        scope.define_singleton_method(:subscribe) do |pattern, name: nil, once: false, replace: true, &blk|
          Rgr::Bus.subscribe(pattern, name: name, once: once, replace: replace, &blk)
        end
        scope.define_singleton_method(:unsubscribe) { |id_or_name| Rgr::Bus.unsubscribe(id_or_name) }
        scope.define_singleton_method(:trigger_turn) do |prompt_text, session_id: nil, new_session: false, title: nil, source: "code_eval"|
          raise "agent runtime unavailable" unless rt
          rt.trigger_turn(prompt_text, session_id: session_id, new_session: new_session, title: title, source: source)
        end
        scope.define_singleton_method(:inspect_image) do |path, label: nil|
          raise "agent runtime unavailable" unless rt
          rt.inspect_image_for_session(sess.id, sess, path.to_s, label: label, cancel: Rgr::Loop.current_cancel)
        end
        scope.define_singleton_method(:inspect_file) do |path, purpose: :auto, label: nil|
          raise "agent runtime unavailable" unless rt
          rt.inspect_file_for_session(sess.id, sess, path.to_s, purpose: purpose, label: label, cancel: Rgr::Loop.current_cancel)
        end

        rt.setup_eval_scope(scope, sess) if rt && rt.respond_to?(:setup_eval_scope)
        scope.instance_eval { binding }
      end
    end
  end
end
