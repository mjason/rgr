# frozen_string_literal: true
#
# Declarative TUI API (`Rgr::Tui`) backed by Rust `ratatui` + `crossterm`.

module Rgr
  module Tui
    class << self
      # Render a declarative Hash UI tree onto the active terminal.
      def render(tree)
        Native.render(tree)
      end

      # Return current terminal dimensions `[cols, rows]`.
      def size
        Native.size
      end

      # Compute terminal display column width (CJK / emoji aware).
      def display_width(str)
        Native.display_width(str.to_s)
      end

      # Start pumping terminal input events into `Rgr::Loop` and return `task_id`.
      def start_events
        raise Error, "Rgr::Tui.start_events requires Rgr::Loop.run { ... }" unless Rgr::Loop.running?
        Native.start_events
      end

      # Stream terminal events (`:tui_key`, `:tui_paste`, `:tui_resize`, `:tui_mouse`)
      # inside `Rgr::Loop.run` until closed or cancelled.
      def each_event(cancel: nil)
        raise ArgumentError, "Rgr::Tui.each_event requires a block" unless block_given?
        tid = start_events
        cancel.watch(tid) if cancel
        begin
          loop do
            ev = Rgr::Loop.next_event(tid)
            break unless ev
            break if ev[:kind] == :tui_closed || ev[:kind] == :cancelled
            yield ev
          end
        ensure
          Rgr::Loop.cancel(tid)
          cancel.unwatch(tid) if cancel
        end
        nil
      end

      # Close and restore the terminal immediately.
      def close
        Native.close
      end
    end
  end
end
