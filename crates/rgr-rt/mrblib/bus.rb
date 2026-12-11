# frozen_string_literal: true
#
# Built-in async Pub/Sub Event Bus (`Rgr::Bus`) for decoupled communication
# between timers, cron jobs, UI actions, RSI patches, and the Agent runtime.

module Rgr
  module Bus
    MAX_HISTORY = 100

    # Immutable event envelope delivered to matching subscribers.
    class Event
      attr_reader :id, :topic, :payload, :timestamp, :source

      def initialize(id:, topic:, payload: nil, timestamp: nil, source: nil)
        @id = id
        @topic = topic.to_s
        @payload = payload
        @timestamp = timestamp || default_timestamp
        @source = source ? source.to_s : nil
      end

      def default_timestamp
        now = Time.now
        now = now.utc if now.respond_to?(:utc)
        now.respond_to?(:iso8601) ? now.iso8601 : now.to_s
      end

      def to_h
        {
          id: @id,
          topic: @topic,
          payload: @payload,
          timestamp: @timestamp,
          source: @source
        }
      end

      def inspect
        src = @source ? " source=#{@source.inspect}" : ""
        "#<Rgr::Bus::Event id=#{@id} topic=#{@topic.inspect}#{src} payload=#{@payload.inspect}>"
      end
    end

    # Handle to an active Pub/Sub subscription.
    class Subscription
      attr_reader :id, :name, :pattern, :once, :call_count, :last_error

      def initialize(id:, pattern:, block:, name: nil, once: false)
        @id = id
        @pattern = pattern
        @regex = compile_pattern(pattern)
        @block = block
        @name = name ? name.to_s : nil
        @once = !!once
        @active = true
        @call_count = 0
        @last_error = nil
      end

      def active?
        @active
      end

      def matches?(topic)
        return false unless @active
        !@regex.match(topic.to_s).nil?
      end

      def invoke!(event, allow_inactive: false)
        return unless allow_inactive || @active
        @call_count += 1
        @block.call(event)
      end

      def record_error!(err)
        @last_error = "#{err.class}: #{err.message}"
      end

      def unsubscribe!
        return false unless @active
        @active = false
        Rgr::Bus.remove_subscription(self)
        true
      end

      def to_h
        {
          id: @id,
          name: @name,
          pattern: @pattern.is_a?(Regexp) ? @pattern.inspect : @pattern.to_s,
          once: @once,
          active: @active,
          call_count: @call_count,
          last_error: @last_error
        }
      end

      def inspect
        label = @name ? " name=#{@name.inspect}" : ""
        "#<Rgr::Bus::Subscription id=#{@id}#{label} pattern=#{@pattern.inspect} active=#{@active} calls=#{@call_count}>"
      end

      private

      # Supports:
      # - Regexp (used directly)
      # - `"*"` / `"**"` (matches every topic)
      # - Wildcard strings split on `:` (e.g. `"nvda:*"` matches single segment,
      #   `"market:**"` matches zero or more remaining segments).
      def compile_pattern(pat)
        return pat if pat.is_a?(Regexp)
        raw = pat.to_s.strip
        return /\A.*\z/ if raw == "*" || raw == "**"

        parts = raw.split(":", -1)
        expr_parts = parts.map do |seg|
          if seg == "**"
            ".*"
          elsif seg == "*"
            "[^:]+"
          else
            Regexp.escape(seg).gsub("\\*", "[^:]*")
          end
        end
        Regexp.new("\\A#{expr_parts.join(':')}\\z")
      end
    end

    @subscriptions = []
    @history = []
    @next_sub_id = 0
    @next_event_id = 0

    class << self
      # Subscribe to `pattern` (`String` with `*`/`**` wildcards, or `Regexp`).
      # When `name:` is given and `replace: true` (default), any existing
      # subscription with the same name is replaced cleanly.
      def subscribe(pattern, name: nil, once: false, replace: true, &block)
        raise ArgumentError, "subscribe requires a block" unless block
        unsubscribe(name) if name && replace

        @next_sub_id += 1
        sub = Subscription.new(
          id: @next_sub_id,
          pattern: pattern,
          block: block,
          name: name,
          once: once
        )
        @subscriptions << sub
        sub
      end

      # Subscribe to the next matching event only, then automatically unsubscribe.
      def once(pattern, name: nil, replace: true, &block)
        subscribe(pattern, name: name, once: true, replace: replace, &block)
      end

      # Remove a subscription by `Subscription` handle, numeric `id`, or `name`.
      def unsubscribe(target)
        return false if target.nil?
        if target.is_a?(Subscription)
          return target.unsubscribe!
        end
        matched =
          if target.is_a?(Integer)
            @subscriptions.select { |s| s.id == target }
          else
            key = target.to_s
            @subscriptions.select { |s| s.name == key }
          end
        return false if matched.empty?
        matched.each(&:unsubscribe!)
        true
      end

      # Internal helper used by `Subscription#unsubscribe!`.
      def remove_subscription(sub)
        @subscriptions.delete(sub)
        nil
      end

      # List all active subscriptions.
      def subscriptions
        @subscriptions.select(&:active?)
      end

      # Recent events from the bounded in-memory ring buffer (newest last).
      # Optional `pattern` filters by topic using the same wildcard/Regexp rules.
      def history(pattern = nil, limit: 20)
        list =
          if pattern
            probe = Subscription.new(id: 0, pattern: pattern, block: ->(_) {})
            @history.select { |ev| probe.matches?(ev.topic) }
          else
            @history.dup
          end
        n = limit.to_i
        return list if n <= 0 || list.length <= n
        list[(list.length - n)..-1] || []
      end

      # Publish an event asynchronously (non-blocking).
      # Inside `Rgr::Loop.run`, each matching subscriber runs on its own detached
      # Fiber with an isolated `CancelToken` so slow/failing subscribers never
      # block the publisher or other subscribers. Outside `Rgr::Loop.run`, runs
      # subscribers inline with error isolation.
      def publish(topic, payload = nil, source: nil)
        event = record_event(topic, payload, source: source)
        matched = matching_subscribers(event.topic)
        return event if matched.empty?

        in_loop = defined?(Rgr::Loop) && Rgr::Loop.running?
        matched.each do |sub|
          was_once = sub.once
          sub.unsubscribe! if was_once
          if in_loop
            Rgr::Loop.spawn(cancel: Rgr::CancelToken.new) do
              deliver_safe(sub, event, allow_inactive: was_once)
            end
          else
            deliver_safe(sub, event, allow_inactive: was_once)
          end
        end
        event
      end

      # Publish an event and wait for all matching subscribers to finish inline.
      def publish_sync(topic, payload = nil, source: nil)
        event = record_event(topic, payload, source: source)
        matched = matching_subscribers(event.topic)
        matched.each do |sub|
          was_once = sub.once
          sub.unsubscribe! if was_once
          deliver_safe(sub, event, allow_inactive: was_once)
        end
        event
      end

      # Clear all subscriptions and (optionally) event history.
      def clear!(clear_history: false)
        @subscriptions.dup.each(&:unsubscribe!)
        @subscriptions.clear
        @history.clear if clear_history
        nil
      end

      private

      def record_event(topic, payload, source: nil)
        @next_event_id += 1
        ev = Event.new(id: @next_event_id, topic: topic, payload: payload, source: source)
        @history << ev
        @history.shift while @history.length > MAX_HISTORY
        ev
      end

      def matching_subscribers(topic)
        @subscriptions.select { |s| s.matches?(topic) }
      end

      def deliver_safe(sub, event, allow_inactive: false)
        sub.invoke!(event, allow_inactive: allow_inactive)
      rescue Rgr::Loop::CancelledError
        # Detached subscriber cancelled cleanly.
      rescue StandardError, ScriptError => e
        sub.record_error!(e)
        label = sub.name ? " (#{sub.name})" : ""
        Rgr.log("Rgr::Bus subscriber#{label} error on #{event.topic}: #{e.class}: #{e.message}") if defined?(Rgr) && Rgr.respond_to?(:log)
        if event.topic != "bus:error"
          publish(
            "bus:error",
            {
              topic: event.topic,
              subscriber_id: sub.id,
              subscriber_name: sub.name,
              error: "#{e.class}: #{e.message}"
            },
            source: "Rgr::Bus"
          )
        end
      end
    end
  end
end
