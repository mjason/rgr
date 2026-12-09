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

      def initialize(scheduler, &block)
        @scheduler = scheduler
        @done = false
        @value = nil
        @error = nil
        @joiners = []
        @fiber = Fiber.new do
          begin
            @value = block.call
          rescue => e
            @error = e
          ensure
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

      def await
        unless @done
          @scheduler.wait_for_ruby_task(self)
        end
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

    # Single-threaded Fiber scheduler driven by `Rgr::Loop::Native.poll`.
    class Scheduler
      def initialize
        @ready = []        # Array of [Fiber, resume_value]
        @task_waiters = {} # host_task_id => Fiber
        @queues = {}       # host_task_id => Array<Hash>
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
        @ready.clear
        @task_waiters.clear
        @queues.clear
      end

      def spawn(&block)
        task = Task.new(self, &block)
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
        Fiber.yield([:wait_host_task, task_id])
      end

      def wait_for_ruby_task(task)
        return if task.done?
        Fiber.yield([:wait_ruby_task, task])
      end

      def wait_for_promise(promise)
        return if promise.done?
        Fiber.yield([:wait_promise, promise])
      end

      def wake_fibers(fibers)
        fibers.each { |f| @ready << [f, nil] }
      end

      def yield_now
        Fiber.yield([:yield])
      end

      def notify_task_done(_task, joiners)
        joiners.each { |f| @ready << [f, nil] }
      end

      private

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

      # Spawn a concurrent Ruby Fiber task inside an active `Rgr::Loop.run`.
      def spawn(&block)
        require_running!
        @current.spawn(&block)
      end

      # Non-blocking sleep for the current Fiber (milliseconds).
      def sleep(ms)
        require_running!
        tid = Native.timer(ms.to_i)
        next_event(tid)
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

        spawn do
          ev = next_event(timer_id)
          if ev && ev[:kind] == :timer
            timed_out = true
            token.cancel!
          end
        end

        begin
          result = block.call(token)
          raise TimeoutError, "operation timed out after #{ms}ms" if timed_out
          result
        rescue CancelledError => e
          raise TimeoutError, "operation timed out after #{ms}ms" if timed_out
          raise e
        ensure
          Native.cancel(timer_id) unless timed_out
        end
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
