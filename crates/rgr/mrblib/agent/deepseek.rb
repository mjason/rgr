# frozen_string_literal: true
#
# Unified OpenAI Responses API HTTP Client (Streaming SSE + JSON Mode + Files API +
# `/models` Discovery) for `Rgr::Agent`.
#
# Works identically with DeepSeek V4, SGLang, OpenAI, and modern vLLM endpoints.

module Rgr
  module Agent
    class ResponsesClient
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

      # Probe `GET {base_url}/models` on any OpenAI-compatible server (SGLang, vLLM, OpenAI, DeepSeek).
      # Returns an array of `{ "id" => String, "context_window" => Integer, "owned_by" => String }`.
      def self.fetch_models(base_url:, api_key: nil, async: true)
        norm = Config.normalize_base_url(base_url)
        raise ArgumentError, "base_url must start with http:// or https://" unless norm =~ %r{\Ahttps?://}i

        headers = { "User-Agent" => "rgr/#{Rgr::VERSION}" }
        key = api_key.to_s.strip
        headers["Authorization"] = "Bearer #{key}" unless key.empty?

        client = HTTP.timeout(connect: 8, global: 15).headers(headers)
        url = "#{norm}/models"
        resp = async ? client.get_async(url) : client.get(url, sync: true)
        unless resp.status.success?
          raise "GET #{url} failed (HTTP #{resp.code}): #{resp.to_s[0, 300]}"
        end

        parsed = JSON.parse(resp.to_s)
        rows = parsed.is_a?(Hash) && parsed["data"].is_a?(Array) ? parsed["data"] : []
        rows.filter_map do |row|
          next unless row.is_a?(Hash)
          mid = row["id"].to_s.strip
          next if mid.empty?
          ctx = (
            row["max_model_len"] ||
            row["context_length"] ||
            row["context_window"] ||
            row["max_context_length"] ||
            131_072
          ).to_i
          ctx = 131_072 if ctx <= 0
          {
            "id" => mid,
            "context_window" => ctx,
            "owned_by" => row["owned_by"].to_s
          }
        end
      end

      def initialize(config)
        @config = config
        @files_api_disabled_urls = {}
        @file_id_cache = {}
      end

      def supports_vision?(config: nil)
        cfg = config || @config
        cfg.respond_to?(:vision?) ? cfg.vision? : true
      end

      def supports_files_api?(config: nil)
        cfg = config || @config
        return false if @files_api_disabled_urls[cfg.base_url]
        cfg.respond_to?(:files_api?) ? cfg.files_api? : false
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

      # Upload a local file to `POST {base_url}/files` and return its `file_id`
      # (cached per provider base_url + SHA-256 + purpose).
      # Returns `nil` when Files API is unsupported/disabled, file exceeds limits, or upload fails.
      def upload_file(path, purpose: :auto, filename: nil, mime: nil, async: true, cancel: nil, config: nil)
        cfg = config || @config
        started_at = Time.now
        raw = nil
        return nil unless supports_files_api?(config: cfg)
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
        cache_key = "#{cfg.base_url}:#{resolved_purpose}:#{Digest::SHA256.hexdigest(raw)}"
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

        url = "#{cfg.base_url}/files"
        is_doc = resolved_purpose == "rich_layout_recognition" || resolved_purpose == "text_recognition"
        upload_timeout = is_doc ? 120 : 45

        resp = nil
        2.times do |attempt|
          client = HTTP
            .timeout(connect: 15, global: upload_timeout)
            .headers(auth_headers({}, config: cfg))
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
          @files_api_disabled_urls[cfg.base_url] = true
          Rgr.log("Files API unsupported by #{cfg.base_url} (HTTP #{resp.code}); auto-falling back to inline/local mode")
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

      def complete_json(system_prompt:, user_prompt:, async: true, cancel: nil, config: nil)
        cfg = config || @config
        payload = {
          model: cfg.model,
          instructions: system_prompt,
          input: user_prompt,
          stream: false,
          store: false,
          text: { format: { type: "json_object" } },
          max_output_tokens: [cfg.max_tokens, 8192].min
        }
        payload[:reasoning] = { effort: "none" } if cfg.supports_thinking?

        url = "#{cfg.base_url}/responses"
        client = HTTP.headers(auth_headers({}, config: cfg))
        resp =
          if async
            client.post_async(url, json: payload, cancel: cancel)
          else
            client.post(url, json: payload, sync: true)
          end

        unless resp.status.success?
          raise "Responses compaction HTTP #{resp.code}: #{resp.to_s[0, 400]}"
        end

        data = JSON.parse(resp.to_s)
        extract_response_text(data)
      end

      # Stream one assistant turn via `POST {base_url}/responses`.
      # Returns `{ text:, reasoning:, tool_calls:, usage:, finish_reason: }`.
      def stream_turn(system_prompt:, messages:, cancel:, on_text:, on_thought:, tools: nil, config: nil)
        cfg = config || @config
        input_items = build_input_items(messages, config: cfg)
        tool_defs = (tools || [CODE_EVAL_TOOL]).map do |t|
          {
            type: "function",
            name: t[:name],
            description: t[:description],
            parameters: t[:parameters]
          }
        end

        payload = {
          model: cfg.model,
          instructions: system_prompt,
          input: input_items,
          tools: tool_defs,
          stream: true,
          store: false,
          max_output_tokens: cfg.max_tokens
        }

        if cfg.supports_thinking?
          eff = cfg.effective_effort
          if eff == "off"
            payload[:reasoning] = { effort: "none" }
          elsif !cfg.reasoning_effort.nil? || !cfg.thinking.nil?
            payload[:reasoning] = { effort: eff }
          end
        end

        if (!cfg.supports_thinking? || cfg.effective_effort == "off") && !cfg.temperature.nil?
          payload[:temperature] = cfg.temperature
        end

        url = "#{cfg.base_url}/responses"
        resp = HTTP
          .headers(auth_headers({ "Accept" => "text/event-stream" }, config: cfg))
          .post_async(url, json: payload, cancel: cancel)

        unless resp.status.success?
          raise "LLM HTTP #{resp.code} (#{cfg.provider}/#{cfg.model}): #{resp.to_s[0, 500]}"
        end

        text_buf = +""
        reasoning_buf = +""
        tool_acc = {}
        item_to_index = {}
        usage = nil
        finish_reason = nil
        current_event = nil

        resp.body.each_line do |raw_line|
          break if cancel.cancelled?
          line = raw_line.strip
          if line.empty?
            current_event = nil
            next
          end
          if line.start_with?("event:")
            current_event = line[6..-1].to_s.strip
            next
          end
          next unless line.start_with?("data:")
          data = line[5..-1].to_s.strip
          break if data == "[DONE]"
          next if data.empty?

          evt = parse_json_safe(data)
          next unless evt.is_a?(Hash)

          ev_type = (evt["type"] || current_event).to_s
          case ev_type
          when "response.reasoning_text.delta", "response.reasoning_summary_text.delta"
            delta = evt["delta"]
            if delta.is_a?(String) && !delta.empty?
              reasoning_buf << delta
              on_thought.call(delta)
            end
          when "response.output_text.delta"
            delta = evt["delta"]
            if delta.is_a?(String) && !delta.empty?
              text_buf << delta
              on_text.call(delta)
            end
          when "response.output_item.added"
            item = evt["item"]
            if item.is_a?(Hash) && item["type"].to_s == "function_call"
              idx = (evt["output_index"] || tool_acc.length).to_i
              item_id = item["id"].to_s
              item_to_index[item_id] = idx unless item_id.empty?
              slot = (tool_acc[idx] ||= { id: "", name: "", args_json: +"" })
              cid = (item["call_id"] || item["id"]).to_s
              slot[:id] = cid unless cid.empty?
              slot[:name] = item["name"].to_s unless item["name"].to_s.empty?
              if item["arguments"].is_a?(String) && !item["arguments"].empty?
                slot[:args_json] = +item["arguments"]
              end
            end
          when "response.function_call_arguments.delta"
            idx = resolve_tool_index(evt, item_to_index)
            slot = (tool_acc[idx] ||= { id: "", name: "", args_json: +"" })
            delta = evt["delta"]
            slot[:args_json] << delta if delta.is_a?(String)
          when "response.function_call_arguments.done"
            idx = resolve_tool_index(evt, item_to_index)
            slot = (tool_acc[idx] ||= { id: "", name: "", args_json: +"" })
            slot[:name] = evt["name"].to_s unless evt["name"].to_s.empty?
            slot[:args_json] = +evt["arguments"] if evt["arguments"].is_a?(String)
          when "response.output_item.done"
            item = evt["item"]
            next unless item.is_a?(Hash)
            case item["type"].to_s
            when "function_call"
              idx = resolve_tool_index(evt, item_to_index, item_id: item["id"].to_s)
              slot = (tool_acc[idx] ||= { id: "", name: "", args_json: +"" })
              cid = (item["call_id"] || item["id"]).to_s
              slot[:id] = cid unless cid.empty?
              slot[:name] = item["name"].to_s unless item["name"].to_s.empty?
              slot[:args_json] = +item["arguments"] if item["arguments"].is_a?(String)
            when "reasoning"
              if reasoning_buf.empty?
                parts = item["content"].is_a?(Array) ? item["content"] : (item["summary"].is_a?(Array) ? item["summary"] : [])
                parts.each do |part|
                  next unless part.is_a?(Hash)
                  txt = part["text"].to_s
                  unless txt.empty?
                    reasoning_buf << txt
                    on_thought.call(txt)
                  end
                end
              end
            when "message"
              # Fallback if a server only sends `output_item.done` without delta events.
              if text_buf.empty? && item["content"].is_a?(Array)
                item["content"].each do |part|
                  next unless part.is_a?(Hash)
                  if (part["type"] == "output_text" || part["type"] == "text") && part["text"].is_a?(String) && !part["text"].empty?
                    text_buf << part["text"]
                    on_text.call(part["text"])
                  end
                end
              end
            end
          when "response.completed", "response.incomplete"
            response_obj = evt["response"]
            if response_obj.is_a?(Hash)
              usage = normalize_usage(response_obj["usage"]) if response_obj["usage"].is_a?(Hash)
              finish_reason =
                if ev_type == "response.incomplete"
                  inc = response_obj["incomplete_details"]
                  inc.is_a?(Hash) && inc["reason"] ? inc["reason"].to_s : "length"
                else
                  tool_acc.empty? ? "stop" : "tool_calls"
                end
              if text_buf.empty? && tool_acc.empty?
                fallback = extract_response_text(response_obj)
                unless fallback.empty?
                  text_buf << fallback
                  on_text.call(fallback)
                end
              end
            end
          when "response.failed", "error"
            err_obj = evt["error"] || (evt["response"].is_a?(Hash) ? evt["response"]["error"] : nil)
            msg = err_obj.is_a?(Hash) ? (err_obj["message"] || err_obj.to_s) : evt.to_s
            raise "LLM stream error (#{@config.provider}/#{@config.model}): #{msg[0, 500]}"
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

      def auth_headers(extra = {}, config: nil)
        cfg = config || @config
        h = { "User-Agent" => "rgr/#{Rgr::VERSION}" }.merge(extra)
        key = cfg.api_key.to_s.strip
        h["Authorization"] = "Bearer #{key}" unless key.empty?
        h
      end

      def resolve_tool_index(evt, item_to_index, item_id: nil)
        return evt["output_index"].to_i unless evt["output_index"].nil?
        iid = (item_id || evt["item_id"]).to_s
        return item_to_index[iid] if !iid.empty? && item_to_index.key?(iid)
        0
      end

      def normalize_usage(u)
        return nil unless u.is_a?(Hash)
        in_tok = (u["input_tokens"] || u["prompt_tokens"] || 0).to_i
        out_tok = (u["output_tokens"] || u["completion_tokens"] || 0).to_i
        total_tok = (u["total_tokens"] || (in_tok + out_tok)).to_i
        in_details = u["input_tokens_details"].is_a?(Hash) ? u["input_tokens_details"] : {}
        out_details = u["output_tokens_details"].is_a?(Hash) ? u["output_tokens_details"] : {}
        cached = (in_details["cached_tokens"] || u["prompt_cache_hit_tokens"] || 0).to_i
        reasoning_tok = (out_details["reasoning_tokens"] || 0).to_i
        {
          "prompt_tokens" => in_tok,
          "completion_tokens" => out_tok,
          "total_tokens" => total_tok,
          "prompt_cache_hit_tokens" => cached,
          "reasoning_tokens" => reasoning_tok
        }
      end

      def extract_response_text(data)
        return "" unless data.is_a?(Hash)
        return data["output_text"].to_s if data["output_text"].is_a?(String) && !data["output_text"].empty?
        out = data["output"]
        return "" unless out.is_a?(Array)
        chunks = []
        out.each do |item|
          next unless item.is_a?(Hash) && item["type"].to_s == "message"
          content = item["content"]
          if content.is_a?(String)
            chunks << content
          elsif content.is_a?(Array)
            content.each do |part|
              next unless part.is_a?(Hash)
              if (part["type"] == "output_text" || part["type"] == "text") && part["text"].is_a?(String)
                chunks << part["text"]
              end
            end
          end
        end
        chunks.join
      end

      def build_input_items(messages, config: nil)
        cfg = config || @config
        img_indices = []
        last_user_idx = -1
        messages.each_with_index do |m, idx|
          last_user_idx = idx if m.is_a?(Hash) && m["role"] == "user"
          c = m["content"]
          has_img = c.is_a?(Array) && c.any? { |p| p.is_a?(Hash) && p["type"].to_s == "image_url" }
          if !has_img && m["_attachments"].is_a?(Array)
            has_img = m["_attachments"].any? { |p| p.is_a?(Hash) && p["type"].to_s == "image_url" }
          end
          img_indices << idx if has_img
        end
        keep_from = img_indices.length > MAX_INLINE_IMAGE_TURNS ? img_indices[-MAX_INLINE_IMAGE_TURNS] : 0

        items = []
        pending_tool_parts = []
        emitted_calls = {}
        emitted_outputs = {}
        flush_tool_attachments = lambda do |merge_into_user = nil|
          parts = pending_tool_parts
          pending_tool_parts = []
          has_media = parts.any? { |p| p[:type] == "input_image" || p[:type] == "input_file" }
          return merge_into_user unless has_media

          prefix = [{ type: "input_text", text: "Attached item(s) from tool result:" }] + parts
          if merge_into_user
            existing = merge_into_user[:content]
            merged =
              if existing.is_a?(Array)
                prefix + existing
              else
                txt = existing.to_s
                txt.empty? ? prefix : (prefix + [{ type: "input_text", text: txt }])
              end
            return { type: "message", role: "user", content: merged }
          end
          items << { type: "message", role: "user", content: prefix }
          nil
        end

        messages.each_with_index do |m, idx|
          case m["role"]
          when "tool"
            call_id = m["tool_call_id"].to_s
            next if call_id.empty? || !emitted_calls[call_id] || emitted_outputs[call_id]
            emitted_outputs[call_id] = true
            items << {
              type: "function_call_output",
              call_id: call_id,
              output: m["content"].to_s
            }
            if m["_attachments"].is_a?(Array) && !m["_attachments"].empty?
              pending_tool_parts.concat(serialize_responses_parts(m["_attachments"], include_images: idx >= keep_from, config: cfg))
            end
          when "user"
            user_item = build_user_item(m, include_images: idx >= keep_from, config: cfg)
            items << flush_tool_attachments.call(user_item)
          when "assistant"
            flush_tool_attachments.call
            # DeepSeek Responses API requires passing back reasoning_text items for
            # assistant steps inside the active tool-calling turn (after last user message).
            reasoning = m["reasoning_content"].to_s
            if idx > last_user_idx && !reasoning.empty?
              items << {
                type: "reasoning",
                summary: [],
                content: [{ type: "reasoning_text", text: reasoning }]
              }
            end
            text = m["content"].to_s
            unless text.empty?
              items << {
                type: "message",
                role: "assistant",
                content: [{ type: "output_text", text: text }]
              }
            end
            if m["tool_calls"].is_a?(Array) && !m["tool_calls"].empty?
              # Collect tool_call_ids satisfied by immediately following `role: "tool"` messages
              # so any orphaned/cancelled `function_call` gets a synthetic output instead of HTTP 400.
              following_outputs = {}
              j = idx + 1
              while j < messages.length && messages[j].is_a?(Hash) && messages[j]["role"] == "tool"
                cid = messages[j]["tool_call_id"].to_s
                following_outputs[cid] = true unless cid.empty?
                j += 1
              end

              missing_call_ids = []
              m["tool_calls"].each do |tc|
                call_id = tc["id"].to_s
                next if call_id.empty?
                emitted_calls[call_id] = true
                items << {
                  type: "function_call",
                  call_id: call_id,
                  name: tc["name"].to_s,
                  arguments: JSON.generate(tc["arguments"] || {})
                }
                missing_call_ids << call_id unless following_outputs[call_id]
              end

              missing_call_ids.each do |call_id|
                next if emitted_outputs[call_id]
                emitted_outputs[call_id] = true
                items << {
                  type: "function_call_output",
                  call_id: call_id,
                  output: "[Tool execution interrupted before producing output]"
                }
              end
            end
          else
            flush_tool_attachments.call
            items << {
              type: "message",
              role: m["role"].to_s,
              content: m["content"].to_s
            }
          end
        end
        flush_tool_attachments.call
        items
      end

      def build_user_item(msg, include_images: true, config: nil)
        content = msg["content"]
        if content.is_a?(Array)
          parts = serialize_responses_parts(content, include_images: include_images, config: config)
          has_media = parts.any? { |p| p[:type] == "input_image" || p[:type] == "input_file" }
          if has_media
            { type: "message", role: "user", content: parts }
          else
            text_only = parts.map { |p| p[:text].to_s }.reject(&:empty?).join("\n")
            { type: "message", role: "user", content: text_only }
          end
        else
          { type: "message", role: "user", content: content.to_s }
        end
      end

      def serialize_responses_parts(content, include_images: true, config: nil)
        allow_vision = supports_vision?(config: config)
        allow_files = supports_files_api?(config: config)
        parts = []
        content.each do |part|
          next unless part.is_a?(Hash)
          case part["type"].to_s
          when "text", "input_text"
            parts << { type: "input_text", text: part["text"].to_s }
          when "file", "input_file"
            fid = (part["file_id"] || part[:file_id]).to_s
            if allow_files && !fid.empty?
              parts << { type: "input_file", file_id: fid }
            elsif !fid.empty?
              parts << { type: "input_text", text: "[file reference omitted: active provider does not support Files API]" }
            end
          when "image_url", "input_image"
            meta = part["_meta"].is_a?(Hash) ? part["_meta"] : {}
            label = meta["name"] || "image"
            path_hint = meta["path"] ? " (#{meta['path']})" : ""
            if allow_vision && include_images
              iu = part["image_url"]
              url = iu.is_a?(Hash) ? (iu["url"] || iu[:url]).to_s : iu.to_s
              parts << { type: "input_image", image_url: url } unless url.empty?
            elsif !allow_vision
              parts << { type: "input_text", text: "[image omitted: active model does not support vision: #{label}#{path_hint}]" }
            else
              parts << { type: "input_text", text: "[earlier image omitted: #{label}#{path_hint}]" }
            end
          end
        end
        parts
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

    # Backward-compatible alias for existing RSI user extensions.
    DeepSeekClient = ResponsesClient
  end
end
