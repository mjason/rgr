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

    TERMINAL_KINDS = [:timer, :http_end, :http_error, :exec_exit, :exec_error, :acp_closed, :tui_closed, :fs_watch_error, :cancelled, "sandbox_done"].freeze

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
          rescue StandardError, ScriptError => e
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

    # Standard 5-field cron schedule parser (`minute hour day-of-month month day-of-week`).
    # Supports `*`, `*/n`, `a-b`, `a-b/n`, `a,b,c`, `dow` 0/7 (Sunday), and presets
    # `@hourly`, `@daily`, `@weekly`, `@monthly`.
    class CronSchedule
      PRESETS = {
        "@hourly" => "0 * * * *",
        "@daily" => "0 0 * * *",
        "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *"
      }.freeze

      attr_reader :expression

      def initialize(expression)
        raw = expression.to_s.strip
        expanded = PRESETS[raw.downcase] || raw
        fields = expanded.split(/\s+/)
        unless fields.length == 5
          raise ArgumentError, "cron expression must have 5 fields (`min hour dom month dow`): #{expression.inspect}"
        end

        @expression = raw
        @minutes = parse_field(fields[0], 0, 59)
        @hours = parse_field(fields[1], 0, 23)
        @dom_wildcard = (fields[2] == "*")
        @days = parse_field(fields[2], 1, 31)
        @months = parse_field(fields[3], 1, 12)
        @dow_wildcard = (fields[4] == "*")
        @weekdays = parse_field(fields[4], 0, 7, wrap_seven: true)
      end

      def matches?(time)
        return false unless @months[time.month]
        return false unless @hours[time.hour]
        return false unless @minutes[time.min]
        day_matches?(time)
      end

      # Compute the next matching `Time` strictly after `after` (rounded up to the next whole minute).
      def next_time(after = Time.now)
        start_sec = ((after.to_i / 60) + 1) * 60
        max_sec = start_sec + (4 * 366 * 86_400)
        cur = Time.at(start_sec)

        while cur.to_i <= max_sec
          unless @months[cur.month]
            next_m = cur.month + 1
            next_y = cur.year
            if next_m > 12
              next_m = 1
              next_y += 1
            end
            cur = Time.local(next_y, next_m, 1, 0, 0, 0)
            next
          end

          unless day_matches?(cur)
            day_base = Time.local(cur.year, cur.month, cur.day, 0, 0, 0)
            cur = Time.at(day_base.to_i + 86_400)
            cur = Time.local(cur.year, cur.month, cur.day, 0, 0, 0)
            next
          end

          unless @hours[cur.hour]
            cur = Time.at(cur.to_i + (60 - cur.min) * 60)
            next
          end

          unless @minutes[cur.min]
            cur = Time.at(cur.to_i + 60)
            next
          end

          return cur
        end

        raise ArgumentError, "cron expression never matches within 4 years: #{@expression.inspect}"
      end

      private

      def day_matches?(time)
        dom_ok = @days[time.day]
        dow_ok = @weekdays[time.wday]
        if !@dom_wildcard && !@dow_wildcard
          dom_ok || dow_ok
        else
          dom_ok && dow_ok
        end
      end

      def parse_field(token, min_val, max_val, wrap_seven: false)
        allowed = {}
        token.split(",").each do |part|
          part = part.strip
          raise ArgumentError, "empty cron field segment in #{token.inspect}" if part.empty?

          range_str, step_str = part.split("/", 2)
          step =
            if step_str.nil?
              1
            else
              unless /\A\d+\z/.match(step_str) && step_str.to_i > 0
                raise ArgumentError, "invalid cron step #{step_str.inspect}"
              end
              step_str.to_i
            end

          if range_str == "*"
            lo = min_val
            hi = wrap_seven ? 6 : max_val
          elsif range_str.include?("-")
            a_s, b_s = range_str.split("-", 2)
            unless /\A\d+\z/.match(a_s) && /\A\d+\z/.match(b_s)
              raise ArgumentError, "invalid cron range #{range_str.inspect}"
            end
            lo = a_s.to_i
            hi = b_s.to_i
            if lo < min_val || hi > max_val || lo > hi
              raise ArgumentError, "cron range #{range_str.inspect} out of bounds (#{min_val}..#{max_val})"
            end
          else
            unless /\A\d+\z/.match(range_str)
              raise ArgumentError, "invalid cron value #{range_str.inspect}"
            end
            lo = range_str.to_i
            if lo < min_val || lo > max_val
              raise ArgumentError, "cron value #{lo} out of bounds (#{min_val}..#{max_val})"
            end
            hi = step_str.nil? ? lo : (wrap_seven ? 6 : max_val)
          end

          v = lo
          while v <= hi
            allowed[wrap_seven && v == 7 ? 0 : v] = true
            v += step
          end
        end
        raise ArgumentError, "cron field #{token.inspect} matched no values" if allowed.empty?
        allowed
      end
    end

    # Handle to a JS-style non-blocking background timer (`set_timeout` / `set_interval` / `cron`).
    # Runs on a detached Fiber with its own `CancelToken`, surviving `code_eval` completion
    # and cancelling any in-flight `HTTP`/`Exec` immediately on `cancel!`.
    class TimerHandle
      attr_reader :id, :name, :kind, :interval_ms, :cron_expr, :next_run_at, :run_count, :last_error

      def initialize(scheduler, id:, kind:, interval_ms:, name: nil, cron_expr: nil)
        @scheduler = scheduler
        @id = id
        @kind = kind
        @interval_ms = interval_ms
        @name = name ? name.to_s : nil
        @cron_expr = cron_expr ? cron_expr.to_s : nil
        @next_run_at = nil
        @cancel = Rgr::CancelToken.new
        @active = true
        @run_count = 0
        @last_error = nil
      end

      def set_next_run_at!(time)
        @next_run_at = time ? (time.respond_to?(:iso8601) ? time.iso8601 : time.to_s) : nil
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
        h = {
          id: @id,
          name: @name,
          kind: @kind,
          interval_ms: @interval_ms,
          active: active?,
          run_count: @run_count,
          last_error: @last_error
        }
        h[:cron_expr] = @cron_expr if @cron_expr
        h[:next_run_at] = @next_run_at if @next_run_at
        h
      end

      def inspect
        label = @name ? " name=#{@name.inspect}" : ""
        spec = @cron_expr ? " cron=#{@cron_expr.inspect}" : " ms=#{@interval_ms}"
        "#<Rgr::Loop::TimerHandle id=#{@id}#{label} kind=#{@kind}#{spec} active=#{active?} runs=#{@run_count}>"
      end
    end

    # Handle to an OS-native background filesystem watcher (`Rgr::Loop.watch`).
    class WatchHandle
      attr_reader :id, :name, :path, :recursive, :debounce_ms, :run_count, :last_error

      def initialize(scheduler, id:, path:, recursive: false, debounce_ms: 120, name: nil)
        @scheduler = scheduler
        @id = id
        @path = path.to_s
        @recursive = !!recursive
        @debounce_ms = debounce_ms.to_i
        @name = name ? name.to_s : nil
        @cancel = CancelToken.new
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
        return false unless active?
        @active = false
        @scheduler.unregister_watcher(self)
        @cancel.cancel!
        true
      end

      def mark_finished!
        @active = false
        @scheduler.unregister_watcher(self)
      end

      def record_event!
        @run_count += 1
      end

      def record_error!(err)
        @last_error = "#{err.class}: #{err.message}"
      end

      def to_h
        {
          id: @id,
          name: @name,
          path: @path,
          recursive: @recursive,
          debounce_ms: @debounce_ms,
          active: active?,
          run_count: @run_count,
          last_error: @last_error
        }
      end

      def inspect
        label = @name ? " name=#{@name.inspect}" : ""
        mode = @recursive ? "recursive" : "shallow"
        "#<Rgr::Loop::WatchHandle id=#{@id}#{label} path=#{@path.inspect} mode=#{mode} active=#{active?} events=#{@run_count}>"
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
        @watchers = {}     # watcher_id => WatchHandle
        @next_watcher_id = 0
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
        clear_all_watchers
        @ready.clear
        @task_waiters.clear
        @queues.clear
        @fiber_cancels.clear
      end

      def register_timer(kind:, interval_ms:, name: nil, cron_expr: nil, replace: true)
        if name && replace
          clear_timer(name)
        end
        @next_timer_id += 1
        handle = TimerHandle.new(
          self,
          id: @next_timer_id,
          kind: kind,
          interval_ms: interval_ms,
          name: name,
          cron_expr: cron_expr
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

      def register_watcher(path:, recursive: false, debounce_ms: 120, name: nil, replace: true)
        if name && replace
          clear_watch(name)
        end
        @next_watcher_id += 1
        handle = WatchHandle.new(
          self,
          id: @next_watcher_id,
          path: path,
          recursive: recursive,
          debounce_ms: debounce_ms,
          name: name
        )
        @watchers[handle.id] = handle
        handle
      end

      def unregister_watcher(handle)
        @watchers.delete(handle.id)
      end

      def active_watchers
        @watchers.values.select(&:active?)
      end

      def clear_watch(target)
        return false if target.nil?
        if target.is_a?(WatchHandle)
          return target.cancel!
        end
        if target.is_a?(Integer)
          h = @watchers[target]
          return h ? h.cancel! : false
        end
        target_name = target.to_s
        matched = @watchers.values.select { |h| h.name == target_name }
        return false if matched.empty?
        matched.each(&:cancel!)
        true
      end

      def clear_all_watchers
        list = @watchers.values.dup
        @watchers.clear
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
          rescue StandardError, ScriptError => e
            handle.record_error!(e)
            notify_timer_error(handle, e)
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
              rescue StandardError, ScriptError => e
                handle.record_error!(e)
                notify_timer_error(handle, e)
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

      # Wall-clock 5-field cron background timer (`min hour dom month dow` or
      # `@hourly`/`@daily`/`@weekly`/`@monthly`). Runs on a detached non-blocking Fiber.
      def cron(expression, name: nil, replace: true, &block)
        require_running!
        raise ArgumentError, "cron requires a block" unless block
        schedule = CronSchedule.new(expression)
        handle = @current.register_timer(
          kind: :cron,
          interval_ms: 0,
          name: name,
          cron_expr: schedule.expression,
          replace: replace
        )
        first_run = schedule.next_time(Time.now)
        handle.set_next_run_at!(first_run)

        @current.spawn(cancel: handle.cancel_token) do
          target = first_run
          begin
            while handle.active?
              wait_ms = ((target.to_f - Time.now.to_f) * 1000.0).ceil
              sleep(wait_ms, cancel: handle.cancel_token) if wait_ms > 0
              break unless handle.active?

              # Compute next run strictly after the scheduled target minute so a fast
              # callback never double-fires within the same minute.
              next_target = schedule.next_time(target)
              handle.set_next_run_at!(next_target)
              begin
                handle.record_tick!
                block.call(handle)
              rescue CancelledError
                break
              rescue StandardError, ScriptError => e
                handle.record_error!(e)
                notify_timer_error(handle, e)
              end
              target = next_target
            end
          rescue CancelledError
            # Cancelled cleanly during sleep.
          ensure
            handle.mark_finished!
          end
        end

        handle
      end

      # Cancel a timer created by `set_timeout`, `set_interval`, or `cron` (accepts TimerHandle, id, or name).
      def clear_timer(target)
        return false unless @current
        @current.clear_timer(target)
      end
      alias clear_timeout clear_timer
      alias clear_interval clear_timer
      alias clear_cron clear_timer

      # List all currently active `set_timeout` / `set_interval` / `cron` handles.
      def timers
        return [] unless @current
        @current.active_timers
      end

      # Cancel all active background timers and return how many were cleared.
      def clear_all_timers
        return 0 unless @current
        @current.clear_all_timers
      end

      # OS-native filesystem watcher (`inotify` / `FSEvents` / `ReadDirectoryChangesW`).
      # Runs on a detached background Fiber with zero idle polling and built-in debouncing.
      # Pass `name:` to deduplicate/replace an existing watcher with the same name.
      def watch(path, recursive: false, debounce_ms: 120, name: nil, replace: true, &block)
        require_running!
        raise ArgumentError, "watch requires a block" unless block
        target_path = path.to_s
        raise ArgumentError, "watch path cannot be empty" if target_path.empty?
        debounce = [debounce_ms.to_i, 0].max

        handle = @current.register_watcher(
          path: target_path,
          recursive: !!recursive,
          debounce_ms: debounce,
          name: name,
          replace: replace
        )
        begin
          task_id = Native.watch(target_path, !!recursive, debounce)
        rescue StandardError, ScriptError => e
          handle.mark_finished!
          raise e
        end
        handle.cancel_token.watch(task_id)

        @current.spawn(cancel: handle.cancel_token) do
          begin
            while handle.active?
              ev = next_event(task_id)
              break if ev.nil? || ev[:kind] == :cancelled || !handle.active?
              if ev[:kind] == :fs_watch_error
                err = Error.new(ev[:message].to_s)
                handle.record_error!(err)
                notify_watcher_error(handle, err)
                break
              end
              next unless ev[:kind] == :fs_watch

              payload = {
                kind: ev[:change_kind].to_s,
                paths: ev[:paths] || [],
                watch: handle
              }
              begin
                handle.record_event!
                if block.arity == 1
                  block.call(payload)
                else
                  block.call(payload, handle)
                end
              rescue CancelledError
                break
              rescue StandardError, ScriptError => e
                handle.record_error!(e)
                notify_watcher_error(handle, e)
              end
            end
          rescue CancelledError
            # Cancelled cleanly.
          ensure
            handle.cancel_token.unwatch(task_id)
            Native.cancel(task_id)
            handle.mark_finished!
          end
        end

        handle
      end

      # Cancel an OS file watcher by `WatchHandle`, integer `id`, or `name`.
      def clear_watch(target)
        return false unless @current
        @current.clear_watch(target)
      end

      # List all currently active `Rgr::Loop.watch` handles.
      def watchers
        return [] unless @current
        @current.active_watchers
      end

      # Cancel all active background file watchers and return how many were cleared.
      def clear_all_watchers
        return 0 unless @current
        @current.clear_all_watchers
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

      def notify_timer_error(handle, err)
        label = handle.name ? " (#{handle.name})" : ""
        Rgr.log("#{handle.kind}#{label} error: #{err.class}: #{err.message}") if defined?(Rgr) && Rgr.respond_to?(:log)
        if defined?(Rgr::Bus)
          Rgr::Bus.publish(
            "timer:error",
            {
              timer_id: handle.id,
              name: handle.name,
              kind: handle.kind.to_s,
              error: "#{err.class}: #{err.message}"
            },
            source: "Rgr::Loop"
          )
        end
      end

      def notify_watcher_error(handle, err)
        label = handle.name ? " (#{handle.name})" : ""
        Rgr.log("watch#{label} error: #{err.class}: #{err.message}") if defined?(Rgr) && Rgr.respond_to?(:log)
        if defined?(Rgr::Bus)
          Rgr::Bus.publish(
            "watch:error",
            {
              watch_id: handle.id,
              name: handle.name,
              path: handle.path,
              error: "#{err.class}: #{err.message}"
            },
            source: "Rgr::Loop"
          )
        end
      end

      def require_running!
        raise Error, "must be called inside Rgr::Loop.run { ... }" unless @current
      end
    end
  end
end
