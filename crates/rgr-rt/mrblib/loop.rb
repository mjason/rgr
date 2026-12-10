# frozen_string_literal: true
#
# Pure-mruby Fiber scheduler & CancelToken built on `Rgr::Loop::Native`.
#
# All `Fiber.yield` / `Fiber#resume` happens strictly in Ruby frames — never
# across a C callback boundary.

module Rgr
  # Cooperative cancellation token shared across one or more async host tasks.
  class CancelToken
    def initialize
      @cancelled = false
      @task_ids = {}
      @callbacks = []
    end

    def cancelled?
      @cancelled
    end

    def watch(task_id)
      return self if task_id.nil?
      if @cancelled
        Rgr::Loop.cancel(task_id)
      else
        @task_ids[task_id] = true
      end
      self
    end

    def unwatch(task_id)
      @task_ids.delete(task_id)
      self
    end

    def on_cancel(&block)
      return self unless block
      if @cancelled
        block.call
      else
        @callbacks << block
      end
      self
    end

    def cancel!
      return false if @cancelled
      @cancelled = true
      ids = @task_ids.keys
      @task_ids.clear
      ids.each { |tid| Rgr::Loop.cancel(tid) }
      cbs = @callbacks.dup
      @callbacks.clear
      cbs.each(&:call)
      true
    end
  end

  module Loop
    class Error < StandardError; end
    class TimeoutError < Error; end
    class CancelledError < Error; end

    TERMINAL_KINDS = [:timer, :http_end, :http_error, :exec_exit, :exec_error, :acp_closed, :tui_closed, :cancelled].freeze

    # Handle to a spawned Ruby Fiber task inside `Rgr::Loop.run`.
    class Task
      attr_reader :value, :error

      def initialize(scheduler, cancel: nil, &block)
        @scheduler = scheduler
        @done = false
        @value = nil
        @error = nil
        @joiners = []
        @fiber = Fiber.new do
          fid = Fiber.current.object_id
          @scheduler.set_fiber_cancel(fid, cancel) if cancel
          begin
            @value = block.call
          rescue => e
            @error = e
          ensure
            @scheduler.clear_fiber_cancel(fid)
            @done = true
            @scheduler.notify_task_done(self, @joiners)
            @joiners = []
          end
        end
      end

      def fiber
        @fiber
      end

      def done?
        @done
      end

      def add_joiner(fiber)
        @joiners << fiber
      end

      def remove_joiner(fiber)
        @joiners.delete(fiber)
      end

      def await
        cancel = @scheduler.current_cancel
        raise CancelledError, "task cancelled" if cancel && cancel.cancelled?
        unless @done
          @scheduler.wait_for_ruby_task(self, cancel)
        end
        raise CancelledError, "task cancelled" if cancel && cancel.cancelled?
        raise @error if @error
        @value
      end
    end

    # Single-value async promise resolved/rejected by another Fiber inside `Rgr::Loop.run`.
    class Promise
      def initialize
        @done = false
        @value = nil
        @error = nil
        @waiters = []
      end

      def done?
        @done
      end

      def add_waiter(fiber)
        @waiters << fiber
      end

      def resolve(val = nil)
        return false if @done
        @value = val
        @done = true
        wake_waiters
        true
      end

      def reject(err)
        return false if @done
        @error = err
        @done = true
        wake_waiters
        true
      end

      def await
        unless @done
          Rgr::Loop.current.wait_for_promise(self)
        end
        raise @error if @error
        @value
      end

      private

      def wake_waiters
        sched = Rgr::Loop.current
        ws = @waiters
        @waiters = []
        sched.wake_fibers(ws) if sched && !ws.empty?
      end
    end

    # Handle to a JS-style non-blocking background timer (`set_timeout` / `set_interval`).
    # Runs on a detached Fiber with its own `CancelToken`, surviving `code_eval` completion
    # and cancelling any in-flight `HTTP`/`Exec` immediately on `cancel!`.
    class TimerHandle
      attr_reader :id, :name, :kind, :interval_ms, :run_count, :last_error

      def initialize(scheduler, id:, kind:, interval_ms:, name: nil)
        @scheduler = scheduler
        @id = id
        @kind = kind
        @interval_ms = interval_ms
        @name = name ? name.to_s : nil
        @cancel = Rgr::CancelToken.new
        @active = true
        @run_count = 0
        @last_error = nil
      end

      def cancel_token
        @cancel
      end

      def active?
        @active && !@cancel.cancelled?
      end

      def cancel!
        return false unless @active
        @active = false
        @scheduler.unregister_timer(self)
        @cancel.cancel!
        true
      end

      def mark_finished!
        @active = false
        @scheduler.unregister_timer(self)
      end

      def record_tick!
        @run_count += 1
      end

      def record_error!(err)
        @last_error = "#{err.class}: #{err.message}"
      end

      def to_h
        {
          id: @id,
          name: @name,
          kind: @kind,
          interval_ms: @interval_ms,
          active: active?,
          run_count: @run_count,
          last_error: @last_error
        }
      end

      def inspect
        label = @name ? " name=#{@name.inspect}" : ""
        "#<Rgr::Loop::TimerHandle id=#{@id}#{label} kind=#{@kind} ms=#{@interval_ms} active=#{active?} runs=#{@run_count}>"
      end
    end

    # Single-threaded Fiber scheduler driven by `Rgr::Loop::Native.poll`.
    class Scheduler
      def initialize
        @ready = []        # Array of [Fiber, resume_value]
        @task_waiters = {} # host_task_id => Fiber
        @queues = {}       # host_task_id => Array<Hash>
        @fiber_cancels = {} # fiber.object_id => CancelToken
        @timers = {}       # timer_id => TimerHandle
        @next_timer_id = 0
      end

      def run(&block)
        root = spawn(&block)

        loop do
          drain_ready
          break if root.done?

          ev = Rgr::Loop::Native.poll(50)
          next unless ev
          dispatch_event(ev)
        end

        raise root.error if root.error
        root.value
      ensure
        clear_all_timers
        @ready.clear
        @task_waiters.clear
        @queues.clear
        @fiber_cancels.clear
      end

      def register_timer(kind:, interval_ms:, name: nil, replace: true)
        if name && replace
          clear_timer(name)
        end
        @next_timer_id += 1
        handle = TimerHandle.new(
          self,
          id: @next_timer_id,
          kind: kind,
          interval_ms: interval_ms,
          name: name
        )
        @timers[handle.id] = handle
        handle
      end

      def unregister_timer(handle)
        @timers.delete(handle.id)
      end

      def active_timers
        @timers.values.select(&:active?)
      end

      def clear_timer(target)
        return false if target.nil?
        if target.is_a?(TimerHandle)
          return target.cancel!
        end
        if target.is_a?(Integer)
          h = @timers[target]
          return h ? h.cancel! : false
        end
        target_name = target.to_s
        matched = @timers.values.select { |h| h.name == target_name }
        return false if matched.empty?
        matched.each(&:cancel!)
        true
      end

      def clear_all_timers
        list = @timers.values.dup
        @timers.clear
        list.each(&:cancel!)
        list.length
      end

      def current_cancel
        @fiber_cancels[Fiber.current.object_id]
      end

      def set_fiber_cancel(fid, token)
        if token
          @fiber_cancels[fid] = token
        else
          @fiber_cancels.delete(fid)
        end
      end

      def clear_fiber_cancel(fid)
        @fiber_cancels.delete(fid)
      end

      def with_cancel(token)
        fid = Fiber.current.object_id
        prev = @fiber_cancels[fid]
        set_fiber_cancel(fid, token)
        begin
          yield
        ensure
          set_fiber_cancel(fid, prev)
        end
      end

      def spawn(cancel: :inherit, &block)
        tok = cancel == :inherit ? current_cancel : cancel
        task = Task.new(self, cancel: tok, &block)
        @ready << [task.fiber, nil]
        task
      end

      def next_event(task_id)
        q = @queues[task_id]
        if q && !q.empty?
          ev = q.shift
          @queues.delete(task_id) if q.empty? && TERMINAL_KINDS.include?(ev[:kind])
          return ev
        end
        suspend_fiber([:wait_host_task, task_id])
      end

      def wait_for_ruby_task(task, cancel = nil)
        return if task.done?
        if cancel
          f = Fiber.current
          cancel.on_cancel do
            unless task.done?
              task.remove_joiner(f)
              @ready << [f, :cancelled] unless @ready.any? { |item| item[0].equal?(f) }
            end
          end
        end
        suspend_fiber([:wait_ruby_task, task])
      end

      def wait_for_promise(promise)
        return if promise.done?
        suspend_fiber([:wait_promise, promise])
      end

      def wake_fibers(fibers)
        fibers.each { |f| @ready << [f, nil] unless @ready.any? { |item| item[0].equal?(f) } }
      end

      def yield_now
        suspend_fiber([:yield])
      end

      def notify_task_done(_task, joiners)
        wake_fibers(joiners)
      end

      private

      def suspend_fiber(req)
        paused = defined?(Rgr::Native) && Rgr::Native.respond_to?(:pause_eval_guard) && Rgr::Native.pause_eval_guard
        begin
          Fiber.yield(req)
        ensure
          Rgr::Native.resume_eval_guard if paused
        end
      end

      def drain_ready
        while (item = @ready.shift)
          fiber, val = item
          next unless fiber.alive?
          req = fiber.resume(val)
          next unless fiber.alive?
          handle_yield(fiber, req)
        end
      end

      def handle_yield(fiber, req)
        return unless req.is_a?(Array)
        case req[0]
        when :wait_host_task
          tid = req[1]
          q = @queues[tid]
          if q && !q.empty?
            ev = q.shift
            @queues.delete(tid) if q.empty? && TERMINAL_KINDS.include?(ev[:kind])
            @ready << [fiber, ev]
          else
            @task_waiters[tid] = fiber
          end
        when :wait_ruby_task
          task = req[1]
          if task.done?
            @ready << [fiber, nil]
          else
            task.add_joiner(fiber)
          end
        when :wait_promise
          promise = req[1]
          if promise.done?
            @ready << [fiber, nil]
          else
            promise.add_waiter(fiber)
          end
        when :yield
          @ready << [fiber, nil]
        end
      end

      def dispatch_event(ev)
        tid = ev[:task_id]
        if (waiter = @task_waiters.delete(tid))
          @ready << [waiter, ev]
        else
          (@queues[tid] ||= []) << ev
        end
      end
    end

    @current = nil

    class << self
      def current
        @current
      end

      def running?
        !@current.nil?
      end

      # Start the Fiber event loop and run the root block to completion.
      def run(&block)
        raise Error, "Rgr::Loop.run requires a block" unless block
        raise Error, "Rgr::Loop.run cannot be nested" if @current
        scheduler = Scheduler.new
        @current = scheduler
        begin
          scheduler.run(&block)
        ensure
          @current = nil
        end
      end

      # Current ambient `CancelToken` for the active Fiber (inherited across `spawn`).
      def current_cancel
        @current ? @current.current_cancel : nil
      end

      # Execute a block with an ambient `CancelToken` automatically inherited by
      # child `spawn` tasks, `HTTP` requests, `Rgr::Exec`, and `Rgr::Loop.sleep`.
      def with_cancel(token, &block)
        require_running!
        @current.with_cancel(token, &block)
      end

      # Spawn a concurrent Ruby Fiber task inside an active `Rgr::Loop.run`.
      def spawn(cancel: :inherit, &block)
        require_running!
        @current.spawn(cancel: cancel, &block)
      end

      # Non-blocking sleep for the current Fiber (milliseconds).
      def sleep(ms, cancel: nil)
        require_running!
        tok = cancel || current_cancel
        raise CancelledError, "sleep cancelled" if tok && tok.cancelled?
        tid = Native.timer(ms.to_i)
        tok.watch(tid) if tok
        ev = next_event(tid)
        tok.unwatch(tid) if tok
        raise CancelledError, "sleep cancelled" if ev && ev[:kind] == :cancelled
        nil
      end

      # Suspend the current Fiber until the next event for `task_id` arrives.
      def next_event(task_id)
        require_running!
        @current.next_event(task_id)
      end

      # Yield control back to the scheduler so other ready Fibers can run.
      def pass
        require_running!
        @current.yield_now
        nil
      end

      # Await all `Task`s concurrently and return their results in input order.
      def await_all(tasks)
        require_running!
        tasks.map(&:await)
      end

      # Run a block with a timeout in milliseconds; triggers `cancel` token on timeout.
      def with_timeout(ms, cancel: nil, &block)
        require_running!
        token = cancel || CancelToken.new
        timed_out = false
        timer_id = Native.timer(ms.to_i)

        # Watcher task must NOT inherit `token` so it doesn't cancel itself before firing.
        spawn(cancel: nil) do
          ev = next_event(timer_id)
          if ev && ev[:kind] == :timer
            timed_out = true
            token.cancel!
          end
        end

        begin
          result = with_cancel(token) { block.call(token) }
          raise TimeoutError, "operation timed out after #{ms}ms" if timed_out
          raise CancelledError, "operation cancelled" if token.cancelled?
          result
        rescue CancelledError => e
          raise TimeoutError, "operation timed out after #{ms}ms" if timed_out
          raise e
        ensure
          Native.cancel(timer_id) unless timed_out
        end
      end

      # JS-style one-shot non-blocking timer (`setTimeout`). Runs on a detached
      # background Fiber so it survives `code_eval` completion without blocking the loop.
      def set_timeout(ms, name: nil, replace: true, &block)
        require_running!
        raise ArgumentError, "set_timeout requires a block" unless block
        delay_ms = [ms.to_i, 0].max
        handle = @current.register_timer(kind: :timeout, interval_ms: delay_ms, name: name, replace: replace)

        @current.spawn(cancel: handle.cancel_token) do
          begin
            sleep(delay_ms, cancel: handle.cancel_token) if delay_ms > 0
            if handle.active?
              handle.record_tick!
              block.call(handle)
            end
          rescue CancelledError
            # Cancelled cleanly before or during callback.
          rescue => e
            handle.record_error!(e)
            Rgr.log("set_timeout#{handle.name ? " (#{handle.name})" : ''} error: #{e.class}: #{e.message}") if defined?(Rgr) && Rgr.respond_to?(:log)
          ensure
            handle.mark_finished!
          end
        end

        handle
      end

      # JS-style repeating non-blocking timer (`setInterval`). Runs on a detached
      # background Fiber (non-overlapping: waits for each tick before sleeping `ms`).
      # Pass `name:` to deduplicate/replace an existing timer with the same name.
      def set_interval(ms, name: nil, immediate: false, replace: true, &block)
        require_running!
        raise ArgumentError, "set_interval requires a block" unless block
        interval_ms = [ms.to_i, 1].max
        handle = @current.register_timer(kind: :interval, interval_ms: interval_ms, name: name, replace: replace)

        @current.spawn(cancel: handle.cancel_token) do
          first = true
          begin
            while handle.active?
              unless first && immediate
                sleep(interval_ms, cancel: handle.cancel_token)
              end
              first = false
              break unless handle.active?
              begin
                handle.record_tick!
                block.call(handle)
              rescue CancelledError
                break
              rescue => e
                handle.record_error!(e)
                Rgr.log("set_interval#{handle.name ? " (#{handle.name})" : ''} error: #{e.class}: #{e.message}") if defined?(Rgr) && Rgr.respond_to?(:log)
              end
            end
          rescue CancelledError
            # Cancelled cleanly during sleep.
          ensure
            handle.mark_finished!
          end
        end

        handle
      end

      # Cancel a timer created by `set_timeout` or `set_interval` (accepts TimerHandle, id, or name).
      def clear_timer(target)
        return false unless @current
        @current.clear_timer(target)
      end
      alias clear_timeout clear_timer
      alias clear_interval clear_timer

      # List all currently active `set_timeout` / `set_interval` handles.
      def timers
        return [] unless @current
        @current.active_timers
      end

      # Cancel all active background timers and return how many were cleared.
      def clear_all_timers
        return 0 unless @current
        @current.clear_all_timers
      end

      # Cancel a background Rust task by its `task_id`.
      def cancel(task_id)
        Native.cancel(task_id)
      end

      # Number of currently active background Rust tasks.
      def active_tasks
        Native.active_tasks
      end

      private

      def require_running!
        raise Error, "must be called inside Rgr::Loop.run { ... }" unless @current
      end
    end
  end
end
