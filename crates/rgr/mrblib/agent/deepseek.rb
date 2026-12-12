# frozen_string_literal: true
#
# DeepSeek V4 HTTP Client (Streaming SSE + JSON Mode) for `Rgr::Agent`.

module Rgr
  module Agent
    class DeepSeekClient
      MAX_INLINE_IMAGE_TURNS = 2

      def initialize(config)
        @config = config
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
          img_indices << idx if c.is_a?(Array) && c.any? { |p| p.is_a?(Hash) && p["type"].to_s == "image_url" }
        end
        keep_from = img_indices.length > MAX_INLINE_IMAGE_TURNS ? img_indices[-MAX_INLINE_IMAGE_TURNS] : 0
        messages.each_with_index do |m, idx|
          api_messages << to_deepseek_message(m, include_images: idx >= keep_from)
        end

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
            parts = []
            content.each do |part|
              next unless part.is_a?(Hash)
              case part["type"].to_s
              when "text"
                parts << { type: "text", text: part["text"].to_s }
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
            if include_images && parts.any? { |p| p[:type] == "image_url" }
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
