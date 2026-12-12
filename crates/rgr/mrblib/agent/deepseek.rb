# frozen_string_literal: true
#
# DeepSeek V4 HTTP Client (Streaming SSE + JSON Mode) for `Rgr::Agent`.

module Rgr
  module Agent
    class DeepSeekClient
      MAX_INLINE_IMAGE_TURNS = 2
      FILES_API_EXPIRES_SECONDS = 7 * 24 * 3600 # 7 days auto-expiry
      FILE_CACHE_TTL_MARGIN_SECONDS = 300
      MAX_FILE_CACHE_ENTRIES = 256
      FILES_API_MAX_DOC_BYTES = 100 * 1024 * 1024
      FILES_API_MAX_IMAGE_BYTES = 64 * 1024 * 1024
      FILES_API_MAX_DATA_BYTES = 32 * 1024 * 1024
      VALID_FILE_PURPOSES = %w[user_data text_recognition rich_layout_recognition].freeze
      FILES_API_IMAGE_EXTS = %w[.png .jpg .jpeg .webp .gif .bmp .tiff .tif].freeze
      FILES_API_RICH_DOC_EXTS = %w[.pdf .doc .docx .ppt .pptx].freeze
      FILES_API_STRUCTURED_DOC_EXTS = %w[.pdf .doc .docx .ppt .pptx .xlsx .xls .epub .mobi].freeze
      FILES_API_USER_DATA_EXTS = (
        FILES_API_IMAGE_EXTS +
        %w[
          .txt .md .csv .json .xml .yaml .yml .toml .rb .rs .py .js .ts .html .css .sql .log
          .xlsx .xls .epub .mobi
        ]
      ).freeze

      def self.structured_document?(path, mime = nil)
        ext = File.extname(path.to_s).downcase
        return true if FILES_API_STRUCTURED_DOC_EXTS.include?(ext)
        m = mime.to_s.downcase
        m == "application/pdf" ||
          m == "application/msword" ||
          m == "application/vnd.ms-powerpoint" ||
          m == "application/epub+zip" ||
          m.include?("wordprocessingml") ||
          m.include?("presentationml") ||
          m.include?("spreadsheet")
      end

      def initialize(config)
        @config = config
        @files_api_disabled = false
        @file_id_cache = {}
      end

      def supports_vision?
        true
      end

      def supports_files_api?
        return false if @files_api_disabled
        @config.respond_to?(:files_api?) ? @config.files_api? : false
      end

      def default_file_purpose(path, mime: nil)
        ext = File.extname(path.to_s).downcase
        return "rich_layout_recognition" if FILES_API_RICH_DOC_EXTS.include?(ext)
        return "user_data" if FILES_API_USER_DATA_EXTS.include?(ext)

        m = mime.to_s.downcase
        if m == "application/pdf" ||
           m.include?("wordprocessingml") ||
           m.include?("presentationml") ||
           m == "application/msword" ||
           m == "application/vnd.ms-powerpoint"
          return "rich_layout_recognition"
        end
        if m.start_with?("image/", "text/") ||
           m == "application/json" ||
           m.include?("spreadsheet") ||
           m == "application/epub+zip"
          return "user_data"
        end
        nil
      end

      # Upload a local file to `POST /files` and return its `file_id` (cached by SHA-256 + purpose).
      # Returns `nil` when Files API is unsupported/disabled, file exceeds limits, or upload fails.
      def upload_file(path, purpose: :auto, filename: nil, mime: nil, async: true, cancel: nil)
        started_at = Time.now
        raw = nil
        return nil unless supports_files_api?
        return nil unless path && File.file?(path)

        resolved_purpose =
          if purpose.nil? || purpose.to_sym == :auto
            default_file_purpose(path, mime: mime)
          else
            p_str = purpose.to_s
            VALID_FILE_PURPOSES.include?(p_str) ? p_str : nil
          end
        return nil unless resolved_purpose

        disk_size = File.size(path)
        ext = File.extname(path.to_s).downcase
        is_image_file = FILES_API_IMAGE_EXTS.include?(ext) || mime.to_s.downcase.start_with?("image/")
        max_bytes =
          if resolved_purpose == "rich_layout_recognition" || resolved_purpose == "text_recognition"
            FILES_API_MAX_DOC_BYTES
          elsif is_image_file
            FILES_API_MAX_IMAGE_BYTES
          else
            FILES_API_MAX_DATA_BYTES
          end
        return nil if disk_size <= 0 || disk_size > max_bytes

        raw = File.open(path, "rb") { |f| f.read }.to_s
        return nil if raw.empty? || raw.bytesize > max_bytes

        now = Time.now.to_i
        cache_key = "#{resolved_purpose}:#{Digest::SHA256.hexdigest(raw)}"
        if (cached = @file_id_cache[cache_key])
          return cached[:id] if cached[:expires_at] > now
          @file_id_cache.delete(cache_key)
        end

        fname = (filename && !filename.to_s.empty?) ? filename.to_s : File.basename(path)
        ct = (mime && !mime.to_s.empty?) ? mime.to_s : "application/octet-stream"
        part = HTTP::FormData::Part.new(raw, filename: fname, content_type: ct)

        # DeepSeek Files API requires `purpose` BEFORE `file` in multipart/form-data.
        form = {
          "purpose" => resolved_purpose,
          "expires_after[anchor]" => "created_at",
          "expires_after[seconds]" => FILES_API_EXPIRES_SECONDS.to_s,
          "file" => part
        }

        url = "#{@config.base_url}/files"
        is_doc = resolved_purpose == "rich_layout_recognition" || resolved_purpose == "text_recognition"
        upload_timeout = is_doc ? 120 : 45

        resp = nil
        2.times do |attempt|
          client = HTTP
            .timeout(connect: 15, global: upload_timeout)
            .headers(
              "Authorization" => "Bearer #{@config.api_key}",
              "User-Agent" => "rgr/#{Rgr::VERSION}"
            )
          begin
            resp =
              if async
                client.post_async(url, form: form, cancel: cancel)
              else
                client.post(url, form: form, sync: true)
              end
            break
          rescue Rgr::Loop::CancelledError => e
            raise e
          rescue HTTP::RequestError, HTTP::ConnectionError => e
            raise e if attempt >= 1
            elapsed = (Time.now - started_at).round(2)
            Rgr.log("Files API upload transient error (#{raw.bytesize}B, #{elapsed}s, retrying): #{e.class}: #{e.message}")
          end
        end

        if [404, 405, 501].include?(resp.code)
          @files_api_disabled = true
          Rgr.log("Files API unsupported by #{@config.base_url} (HTTP #{resp.code}); auto-falling back to inline/local mode")
          return nil
        end
        unless resp.status.success?
          Rgr.log("Files API upload failed (HTTP #{resp.code}): #{resp.to_s[0, 200]}")
          return nil
        end

        data = parse_json_safe(resp.to_s)
        fid = data.is_a?(Hash) ? data["id"].to_s : ""
        return nil if fid.empty?
        if @file_id_cache.length >= MAX_FILE_CACHE_ENTRIES
          @file_id_cache.delete_if { |_k, v| v[:expires_at] <= now }
          if @file_id_cache.length >= MAX_FILE_CACHE_ENTRIES
            oldest_key = @file_id_cache.keys.first
            @file_id_cache.delete(oldest_key) if oldest_key
          end
        end
        @file_id_cache[cache_key] = {
          id: fid,
          expires_at: now + FILES_API_EXPIRES_SECONDS - FILE_CACHE_TTL_MARGIN_SECONDS
        }
        fid
      rescue Rgr::Loop::CancelledError => e
        raise e
      rescue StandardError => e
        elapsed = (Time.now - started_at).round(2)
        size_hint = raw ? "#{raw.bytesize}B, " : ""
        Rgr.log("Files API upload error (#{size_hint}#{elapsed}s): #{e.class}: #{e.message}")
        nil
      end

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
            client.post(url, json: payload, sync: true)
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

      # Returns `{ text:, reasoning:, tool_calls:, usage:, finish_reason: }`.
      def stream_turn(system_prompt:, messages:, cancel:, on_text:, on_thought:, tools: nil)
        api_messages = [{ role: "system", content: system_prompt }]
        img_indices = []
        messages.each_with_index do |m, idx|
          c = m["content"]
          has_img = c.is_a?(Array) && c.any? { |p| p.is_a?(Hash) && p["type"].to_s == "image_url" }
          if !has_img && m["_attachments"].is_a?(Array)
            has_img = m["_attachments"].any? { |p| p.is_a?(Hash) && p["type"].to_s == "image_url" }
          end
          img_indices << idx if has_img
        end
        keep_from = img_indices.length > MAX_INLINE_IMAGE_TURNS ? img_indices[-MAX_INLINE_IMAGE_TURNS] : 0

        # pi-ai style batching: OpenAI/DeepSeek Chat Completions require all `role: "tool"`
        # replies immediately after `assistant(tool_calls)`. Any multimodal blocks attached
        # by tools (`inspect_image` / `inspect_file`) are collected and flushed together in
        # one synthetic `role: "user"` message immediately after the consecutive tool batch
        # (or merged into a following `role: "user"` message to avoid consecutive user turns).
        pending_tool_parts = []
        flush_tool_attachments = lambda do |merge_into_user = nil|
          parts = pending_tool_parts
          pending_tool_parts = []
          has_media = parts.any? { |p| p[:type] == "image_url" || p[:type] == "file" }
          return merge_into_user unless has_media

          prefix = [{ type: "text", text: "Attached item(s) from tool result:" }] + parts
          if merge_into_user
            existing = merge_into_user[:content]
            merged =
              if existing.is_a?(Array)
                prefix + existing
              else
                txt = existing.to_s
                txt.empty? ? prefix : (prefix + [{ type: "text", text: txt }])
              end
            return { role: "user", content: merged }
          end
          api_messages << { role: "user", content: prefix }
          nil
        end

        messages.each_with_index do |m, idx|
          if m["role"] == "tool"
            api_messages << to_deepseek_message(m, include_images: idx >= keep_from)
            if m["_attachments"].is_a?(Array) && !m["_attachments"].empty?
              pending_tool_parts.concat(serialize_content_parts(m["_attachments"], include_images: idx >= keep_from))
            end
          elsif m["role"] == "user" && !pending_tool_parts.empty?
            user_msg = to_deepseek_message(m, include_images: idx >= keep_from)
            api_messages << flush_tool_attachments.call(user_msg)
          else
            flush_tool_attachments.call
            api_messages << to_deepseek_message(m, include_images: idx >= keep_from)
          end
        end
        flush_tool_attachments.call

        tool_defs = (tools || [CODE_EVAL_TOOL]).map do |t|
          {
            type: "function",
            function: {
              name: t[:name],
              description: t[:description],
              parameters: t[:parameters]
            }
          }
        end

        payload = {
          model: @config.model,
          messages: api_messages,
          tools: tool_defs,
          stream: true,
          stream_options: { include_usage: true },
          max_tokens: @config.max_tokens
        }

        payload[:thinking] = { type: @config.thinking } if @config.thinking
        payload[:reasoning_effort] = @config.reasoning_effort if @config.reasoning_effort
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
        tool_acc = {}
        usage = nil
        finish_reason = nil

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
          choice = choices[0]
          finish_reason = choice["finish_reason"] if choice["finish_reason"]
          delta = choice["delta"]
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

        {
          text: text_buf,
          reasoning: reasoning_buf,
          tool_calls: tool_calls,
          usage: usage,
          finish_reason: finish_reason
        }
      end

      private

      def serialize_content_parts(content, include_images: true)
        parts = []
        content.each do |part|
          next unless part.is_a?(Hash)
          case part["type"].to_s
          when "text"
            parts << { type: "text", text: part["text"].to_s }
          when "file"
            fid = (part["file_id"] || part[:file_id]).to_s
            parts << { type: "file", file_id: fid } unless fid.empty?
          when "image_url"
            if include_images
              iu = part["image_url"]
              url = iu.is_a?(Hash) ? (iu["url"] || iu[:url]).to_s : iu.to_s
              parts << { type: "image_url", image_url: { url: url } } unless url.empty?
            else
              meta = part["_meta"].is_a?(Hash) ? part["_meta"] : {}
              label = meta["name"] || "image"
              path_hint = meta["path"] ? " (#{meta['path']})" : ""
              parts << { type: "text", text: "[earlier image omitted: #{label}#{path_hint}]" }
            end
          end
        end
        parts
      end

      def to_deepseek_message(msg, include_images: true)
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
          content = msg["content"]
          if content.is_a?(Array)
            parts = serialize_content_parts(content, include_images: include_images)
            has_media = parts.any? { |p| p[:type] == "image_url" || p[:type] == "file" }
            if has_media
              { role: msg["role"], content: parts }
            else
              text_only = parts.map { |p| p[:text].to_s }.reject(&:empty?).join("\n")
              { role: msg["role"], content: text_only }
            end
          else
            { role: msg["role"], content: content.to_s }
          end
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
  end
end
