# frozen_string_literal: true
#
# Agent Client Protocol (ACP, JSON-RPC 2.0) Connection, Agent, and Client
# built on `Rgr::Loop` and `Rgr::Acp::Native`.

module Rgr
  module Acp
    PROTOCOL_VERSION = 1

    PARSE_ERROR      = -32700
    INVALID_REQUEST  = -32600
    METHOD_NOT_FOUND = -32601
    INVALID_PARAMS   = -32602
    INTERNAL_ERROR   = -32603

    class RpcError < Error
      attr_reader :code, :data

      def initialize(code, message, data = nil)
        @code = code.to_i
        @data = data
        super(message.to_s)
      end
    end

    # Symmetric bidirectional JSON-RPC 2.0 connection over `Rgr::Acp::Native`.
    class Connection
      def initialize
        @next_id = 0
        @pending = {}           # id => Rgr::Loop::Promise
        @inflight = []          # Array<Rgr::Loop::Task>
        @request_handler = nil
        @notification_handler = nil
        @close_handler = nil
        @reader_task_id = nil
        @closed = false
      end

      def closed?
        @closed
      end

      def on_request(&block)
        @request_handler = block
        self
      end

      def on_notification(&block)
        @notification_handler = block
        self
      end

      def on_close(&block)
        @close_handler = block
        self
      end

      def send_message(hash)
        Rgr::Acp::Native.send_line(JSON.generate(hash))
      end

      def notify(method, params = nil)
        msg = { jsonrpc: "2.0", method: method.to_s }
        msg[:params] = params unless params.nil?
        send_message(msg)
      end

      def respond(id, result)
        send_message({ jsonrpc: "2.0", id: id, result: result })
      end

      def respond_error(id, code, message, data = nil)
        err = { code: code.to_i, message: message.to_s }
        err[:data] = data unless data.nil?
        send_message({ jsonrpc: "2.0", id: id, error: err })
      end

      # Send a JSON-RPC request and suspend the current Fiber until the peer responds.
      def request(method, params = nil)
        raise Error, "ACP connection is closed" if @closed
        raise Error, "ACP request must run inside Rgr::Loop.run { ... }" unless Rgr::Loop.running?

        @next_id += 1
        id = @next_id
        promise = Rgr::Loop::Promise.new
        @pending[id] = promise

        msg = { jsonrpc: "2.0", id: id, method: method.to_s }
        msg[:params] = params unless params.nil?
        unless send_message(msg)
          @pending.delete(id)
          raise Error, "failed to send ACP request `#{method}` (channel closed)"
        end

        promise.await
      end

      # Start pumping incoming messages in a background Fiber and return its `Task`.
      def start
        raise Error, "ACP Connection#start requires Rgr::Loop.run { ... }" unless Rgr::Loop.running?
        return @reader_fiber_task if @reader_fiber_task

        @reader_task_id = Rgr::Acp::Native.start_reader
        @reader_fiber_task = Rgr::Loop.spawn { pump_loop }
      end

      # Run the reader loop on the current Fiber until the peer disconnects or `close` is called.
      def run
        raise Error, "ACP Connection#run requires Rgr::Loop.run { ... }" unless Rgr::Loop.running?
        @reader_task_id ||= Rgr::Acp::Native.start_reader
        pump_loop
      end

      def close
        return if @closed
        @closed = true
        Rgr::Loop.cancel(@reader_task_id) if @reader_task_id
        Rgr::Acp::Native.close
        fail_pending("ACP connection closed")
        nil
      end

      private

      def pump_loop
        batch = 0
        loop do
          ev = Rgr::Loop.next_event(@reader_task_id)
          break unless ev

          case ev[:kind]
          when :acp_message
            handle_raw_line(ev[:message])
            batch += 1
            if batch >= 32
              batch = 0
              Rgr::Loop.pass
            end
          when :acp_closed
            drain_inflight
            break
          when :cancelled
            break
          end
        end
      ensure
        @closed = true
        fail_pending("ACP connection closed")
        @close_handler.call if @close_handler
      end

      def drain_inflight
        tasks = @inflight
        @inflight = []
        tasks.each do |t|
          begin
            t.await
          rescue => _e
            # Individual handler errors were already reported over JSON-RPC.
          end
        end
      end

      def fail_pending(reason)
        pending = @pending
        @pending = {}
        err = Error.new(reason)
        pending.each_value { |p| p.reject(err) }
      end

      def handle_raw_line(line)
        begin
          msg = JSON.parse(line)
        rescue => e
          respond_error(nil, PARSE_ERROR, "Parse error: #{e.message}")
          return
        end

        unless msg.is_a?(Hash)
          respond_error(nil, INVALID_REQUEST, "Invalid Request: expected JSON object")
          return
        end

        has_method = msg.key?("method")
        has_id     = msg.key?("id")

        if has_method && has_id
          dispatch_request(msg["id"], msg["method"].to_s, msg["params"])
        elsif has_method
          dispatch_notification(msg["method"].to_s, msg["params"])
        elsif has_id
          dispatch_response(msg["id"], msg)
        end
      end

      def dispatch_response(id, msg)
        promise = @pending.delete(id)
        return unless promise

        if msg.key?("error") && msg["error"]
          err = msg["error"]
          code = err.is_a?(Hash) ? (err["code"] || INTERNAL_ERROR) : INTERNAL_ERROR
          message = err.is_a?(Hash) ? (err["message"] || "RPC error") : err.to_s
          data = err.is_a?(Hash) ? err["data"] : nil
          promise.reject(RpcError.new(code, message, data))
        else
          promise.resolve(msg["result"])
        end
      end

      def dispatch_request(id, method, params)
        unless @request_handler
          respond_error(id, METHOD_NOT_FOUND, "Method not found: #{method}")
          return
        end

        # Spawn per-request Fiber so `session/cancel` and bidirectional RPCs
        # (e.g. `session/request_permission`) never deadlock.
        @inflight.reject!(&:done?)
        task = Rgr::Loop.spawn do
          begin
            result = @request_handler.call(id, method, params)
            respond(id, result)
          rescue RpcError => e
            respond_error(id, e.code, e.message, e.data)
          rescue Rgr::Host::RebootSignal => e
            # Propagate VM reboot cleanly without swallowing it.
            raise e
          rescue StandardError, ScriptError => e
            respond_error(id, INTERNAL_ERROR, "#{e.class}: #{e.message}")
          end
        end
        @inflight << task
      end

      def dispatch_notification(method, params)
        return unless @notification_handler
        begin
          @notification_handler.call(method, params)
        rescue Rgr::Host::RebootSignal => e
          raise e
        rescue StandardError, ScriptError => e
          Rgr.log("ACP notification handler error (#{method}): #{e.class}: #{e.message}")
        end
      end
    end

    # High-level ACP Agent Server helper (Thread 2 / `rgr --acp`).
    class Agent
      attr_reader :connection

      def initialize(connection = Connection.new)
        @connection = connection
        @sessions = {} # session_id => Rgr::CancelToken (active turn)
        @on_initialize = nil
        @on_new_session = nil
        @on_prompt = nil
        @on_cancel = nil
        @on_custom_request = nil
        @on_custom_notification = nil
        wire_handlers
      end

      def on_initialize(&block);          @on_initialize = block; self; end
      def on_new_session(&block);         @on_new_session = block; self; end
      def on_prompt(&block);              @on_prompt = block; self; end
      def on_cancel(&block);              @on_cancel = block; self; end
      def on_custom_request(&block);      @on_custom_request = block; self; end
      def on_custom_notification(&block); @on_custom_notification = block; self; end

      def send_update(session_id, update)
        @connection.notify("session/update", {
          sessionId: session_id.to_s,
          update: update
        })
      end

      def send_text_chunk(session_id, text)
        send_update(session_id, {
          sessionUpdate: "agent_message_chunk",
          content: { type: "text", text: text.to_s }
        })
      end

      def send_thought_chunk(session_id, text)
        send_update(session_id, {
          sessionUpdate: "agent_thought_chunk",
          content: { type: "text", text: text.to_s }
        })
      end

      def send_tool_call(session_id, tool_call_id:, title:, kind: "other", status: "pending", raw_input: nil)
        update = {
          sessionUpdate: "tool_call",
          toolCallId: tool_call_id.to_s,
          title: title.to_s,
          kind: kind.to_s,
          status: status.to_s
        }
        update[:rawInput] = raw_input unless raw_input.nil?
        send_update(session_id, update)
      end

      def send_tool_call_update(session_id, tool_call_id:, status:, content: nil, raw_output: nil)
        update = {
          sessionUpdate: "tool_call_update",
          toolCallId: tool_call_id.to_s,
          status: status.to_s
        }
        update[:content] = content unless content.nil?
        update[:rawOutput] = raw_output unless raw_output.nil?
        send_update(session_id, update)
      end

      # Ask the ACP client (TUI or Editor) for permission to run a tool.
      def request_permission(session_id, tool_call:, options:)
        @connection.request("session/request_permission", {
          sessionId: session_id.to_s,
          toolCall: tool_call,
          options: options
        })
      end

      def notify(method, params = nil)
        @connection.notify(method, params)
      end

      def serve
        @connection.run
      end

      def cancel_session(session_id)
        token = @sessions[session_id.to_s]
        token.cancel! if token
        !token.nil?
      end

      def close
        @connection.close
      end

      private

      def wire_handlers
        @connection.on_request do |_id, method, params|
          p = params.is_a?(Hash) ? params : {}
          case method
          when "initialize"
            if @on_initialize
              @on_initialize.call(p)
            else
              {
                protocolVersion: PROTOCOL_VERSION,
                agentInfo: { name: "rgr", version: Rgr::VERSION },
                agentCapabilities: {}
              }
            end
          when "session/new"
            if @on_new_session
              @on_new_session.call(p)
            else
              { sessionId: "session-1" }
            end
          when "session/prompt"
            raise RpcError.new(METHOD_NOT_FOUND, "session/prompt handler not registered") unless @on_prompt
            sid = (p["sessionId"] || "default").to_s
            token = Rgr::CancelToken.new
            @sessions[sid] = token
            Rgr::Acp::Native.clear_cancel_flag
            begin
              @on_prompt.call(p, token)
            ensure
              @sessions.delete(sid) if @sessions[sid] == token
            end
          else
            if @on_custom_request
              @on_custom_request.call(method, p)
            else
              raise RpcError.new(METHOD_NOT_FOUND, "Method not found: #{method}")
            end
          end
        end

        @connection.on_notification do |method, params|
          p = params.is_a?(Hash) ? params : {}
          case method
          when "session/cancel"
            sid = (p["sessionId"] || "default").to_s
            token = @sessions[sid]
            token.cancel! if token
            @on_cancel.call(sid) if @on_cancel
          else
            @on_custom_notification.call(method, p) if @on_custom_notification
          end
        end
      end
    end

    # High-level ACP Client helper (Thread 1 TUI VM or test harness).
    class Client
      attr_reader :connection

      def initialize(connection = Connection.new)
        @connection = connection
        @on_update = nil
        @on_permission_request = nil
        @on_notification = nil
        wire_handlers
      end

      def on_update(&block);             @on_update = block; self; end
      def on_permission_request(&block); @on_permission_request = block; self; end
      def on_notification(&block);       @on_notification = block; self; end

      def start
        @connection.start
      end

      def initialize_agent(client_info: { name: "rgr-client", version: Rgr::VERSION }, capabilities: {})
        @connection.request("initialize", {
          protocolVersion: PROTOCOL_VERSION,
          clientInfo: client_info,
          clientCapabilities: capabilities
        })
      end

      def new_session(cwd: ".", mcp_servers: [])
        @connection.request("session/new", {
          cwd: cwd.to_s,
          mcpServers: mcp_servers
        })
      end

      def prompt(session_id, content)
        blocks = if content.is_a?(Array)
                   content
                 else
                   [{ type: "text", text: content.to_s }]
                 end
        @connection.request("session/prompt", {
          sessionId: session_id.to_s,
          prompt: blocks
        })
      end

      def cancel(session_id)
        @connection.notify("session/cancel", { sessionId: session_id.to_s })
      end

      def notify(method, params = nil)
        @connection.notify(method, params)
      end

      def request(method, params = nil)
        @connection.request(method, params)
      end

      def close
        @connection.close
      end

      private

      def wire_handlers
        @connection.on_notification do |method, params|
          p = params.is_a?(Hash) ? params : {}
          if method == "session/update"
            @on_update.call(p) if @on_update
          else
            @on_notification.call(method, p) if @on_notification
          end
        end

        @connection.on_request do |_id, method, params|
          p = params.is_a?(Hash) ? params : {}
          if method == "session/request_permission"
            if @on_permission_request
              @on_permission_request.call(p)
            else
              { outcome: { outcome: "cancelled" } }
            end
          else
            raise RpcError.new(METHOD_NOT_FOUND, "Client method not found: #{method}")
          end
        end
      end
    end

    class << self
      def cancel_requested?
        Native.cancel_requested?
      end

      def clear_cancel_flag
        Native.clear_cancel_flag
      end
    end
  end
end
