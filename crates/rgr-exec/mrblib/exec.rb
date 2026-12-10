# frozen_string_literal: true
#
# Async & sync subprocess execution API (`Rgr::Exec`) backed by Rust Tokio
# with Unix process-group kill, streaming stdout/stderr, and output capping.

module Rgr
  module Exec
    class Result
      attr_reader :exit_code, :stdout, :stderr, :duration_ms

      def initialize(exit_code:, stdout:, stderr:, timed_out:, cancelled:, truncated:, duration_ms:)
        @exit_code   = exit_code
        @stdout      = stdout
        @stderr      = stderr
        @timed_out   = !!timed_out
        @cancelled   = !!cancelled
        @truncated   = !!truncated
        @duration_ms = duration_ms.to_i
      end

      def timed_out?; @timed_out; end
      def cancelled?; @cancelled; end
      def truncated?; @truncated; end

      def success?
        @exit_code == 0 && !@timed_out && !@cancelled
      end

      def to_h
        {
          exit_code:   @exit_code,
          stdout:      @stdout,
          stderr:      @stderr,
          timed_out:   @timed_out,
          cancelled:   @cancelled,
          truncated:   @truncated,
          duration_ms: @duration_ms
        }
      end

      def inspect
        "#<Rgr::Exec::Result exit=#{@exit_code.inspect} timed_out=#{@timed_out} cancelled=#{@cancelled} duration=#{@duration_ms}ms>"
      end
    end

    # Live streaming handle to a spawned subprocess inside `Rgr::Loop.run`.
    class Process
      attr_reader :task_id

      def initialize(task_id, stdin_handle, cancel_token = nil)
        @task_id = task_id
        @stdin = stdin_handle
        @cancel_token = cancel_token
        @stdout = +""
        @stderr = +""
        @result = nil
      end

      def write_stdin(data)
        return false unless @stdin
        @stdin.write(data.to_s)
      end

      def close_stdin
        @stdin.close if @stdin
        nil
      end

      def done?
        !@result.nil?
      end

      def kill!
        return false if @result
        close_stdin
        Rgr::Loop.cancel(@task_id)
      end

      # Stream stdout/stderr chunks as they arrive, yielding `(stream_sym, chunk)`.
      # Returns the final `Rgr::Exec::Result` once the process exits or is cancelled.
      def each_output(&block)
        return @result if @result

        begin
          loop do
            ev = Rgr::Loop.next_event(@task_id)
            break unless ev
            case ev[:kind]
            when :exec_output
              stream = ev[:stream]
              data = ev[:data]
              if stream == :stderr
                @stderr << data
              else
                @stdout << data
              end
              block.call(stream, data) if block
            when :exec_exit
              @result = Result.new(
                exit_code:   ev[:exit_code],
                stdout:      @stdout,
                stderr:      @stderr,
                timed_out:   ev[:timed_out],
                cancelled:   ev[:cancelled],
                truncated:   ev[:truncated],
                duration_ms: ev[:duration_ms]
              )
              break
            when :cancelled
              @result = Result.new(
                exit_code:   nil,
                stdout:      @stdout,
                stderr:      @stderr,
                timed_out:   false,
                cancelled:   true,
                truncated:   false,
                duration_ms: 0
              )
              break
            when :exec_error
              raise Rgr::Exec::Error, ev[:message].to_s
            end
          end
        ensure
          close_stdin
          @cancel_token.unwatch(@task_id) if @cancel_token && @result
        end

        @result
      end

      # Wait for process completion and return `Rgr::Exec::Result`.
      def wait
        each_output
      end
    end

    class << self
      # Spawn a streaming subprocess on `Rgr::Loop` (must be inside `Rgr::Loop.run`).
      def spawn(cmd, args: nil, shell: nil, cwd: nil, env: nil, stdin: nil,
                timeout_ms: nil, max_output_bytes: nil, cancel: nil)
        raise Rgr::Exec::Error, "Rgr::Exec.spawn must be called inside Rgr::Loop.run { ... }" unless Rgr::Loop.running?
        cancel ||= Rgr::Loop.current_cancel
        raise Rgr::Loop::CancelledError, "exec cancelled before start" if cancel && cancel.cancelled?

        spec = build_spec(cmd, args: args, shell: shell, cwd: cwd, env: env,
                          stdin: stdin, timeout_ms: timeout_ms, max_output_bytes: max_output_bytes)
        pair = Native.spawn_async(spec, true)
        task_id = pair[0]
        stdin_handle = pair[1]
        cancel.watch(task_id) if cancel
        Process.new(task_id, stdin_handle, cancel)
      end

      # Run a command to completion and return `Rgr::Exec::Result`.
      # Automatically uses non-blocking `Rgr::Loop` when inside `Rgr::Loop.run`,
      # or executes synchronously when called from a top-level script.
      def run(cmd, args: nil, shell: nil, cwd: nil, env: nil, stdin: nil,
              timeout_ms: nil, max_output_bytes: nil, cancel: nil, &on_output)
        spec = build_spec(cmd, args: args, shell: shell, cwd: cwd, env: env,
                          stdin: stdin, timeout_ms: timeout_ms, max_output_bytes: max_output_bytes)

        if defined?(Rgr::Loop) && Rgr::Loop.running?
          cancel ||= Rgr::Loop.current_cancel
          raise Rgr::Loop::CancelledError, "exec cancelled before start" if cancel && cancel.cancelled?
          pair = Native.spawn_async(spec, false)
          task_id = pair[0]
          cancel.watch(task_id) if cancel
          proc_handle = Process.new(task_id, nil, cancel)
          return proc_handle.each_output(&on_output)
        end

        raw = Native.run_sync(spec)
        res = Result.new(
          exit_code:   raw[:exit_code],
          stdout:      raw[:stdout],
          stderr:      raw[:stderr],
          timed_out:   raw[:timed_out],
          cancelled:   raw[:cancelled],
          truncated:   raw[:truncated],
          duration_ms: raw[:duration_ms]
        )
        if on_output
          on_output.call(:stdout, res.stdout) unless res.stdout.empty?
          on_output.call(:stderr, res.stderr) unless res.stderr.empty?
        end
        res
      end

      private

      def build_spec(cmd, args:, shell:, cwd:, env:, stdin:, timeout_ms:, max_output_bytes:)
        spec = { "cmd" => cmd.to_s }
        spec["args"] = args.map(&:to_s) if args
        spec["shell"] = !!shell unless shell.nil?
        spec["cwd"] = cwd.to_s if cwd
        spec["env"] = env if env
        spec["stdin"] = stdin.to_s unless stdin.nil?
        spec["timeout_ms"] = timeout_ms.to_i if timeout_ms
        spec["max_output_bytes"] = max_output_bytes.to_i if max_output_bytes
        spec
      end
    end
  end
end
