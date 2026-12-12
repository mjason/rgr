# frozen_string_literal: true
#
# Rails / Hotwire-inspired Ruby UI DSL (`Rgr::UI::Helper`) and Surface controller
# (`Rgr::UI::Surface`) for driving the built-in native Web Components shell over ACP.

module Rgr
  module UI
    ESCAPE_MAP = {
      "&" => "&amp;",
      "<" => "&lt;",
      ">" => "&gt;",
      '"' => "&quot;",
      "'" => "&#39;"
    }.freeze

    VOID_TAGS = %w[
      area base br col embed hr img input link meta param source track wbr
    ].freeze

    def self.escape_html(str)
      str.to_s.gsub(/[&<>"']/) { |ch| ESCAPE_MAP[ch] }
    end

    # Wrapper marking an HTML fragment as already escaped (Rails SafeBuffer style).
    class SafeHtml
      attr_reader :raw

      def initialize(raw)
        @raw = raw.to_s
      end

      def to_s
        @raw
      end

      def html_safe?
        true
      end

      def empty?
        @raw.empty?
      end

      def +(other)
        SafeHtml.new(@raw + (other.is_a?(SafeHtml) ? other.raw : UI.escape_html(other)))
      end

      def ==(other)
        other.is_a?(SafeHtml) && @raw == other.raw
      end
    end

    def self.html_safe(str)
      str.is_a?(SafeHtml) ? str : SafeHtml.new(str)
    end

    # Buffer stack allowing nested Ruby block DSL calls (`stack { card { ... }; btn(...) }`)
    # without manual concatenation, while also supporting direct return values and
    # positional child arguments without duplication.
    module BufferStack
      @stack = []

      class << self
        def current
          @stack.last
        end

        def push(node)
          @stack.last << node if @stack.last
          node
        end

        def consume_positional(args)
          buf = @stack.last
          return unless buf && !buf.empty?
          args.each do |arg|
            if arg.is_a?(Array)
              consume_positional(arg)
            elsif arg.is_a?(SafeHtml)
              idx = buf.rindex { |item| item.equal?(arg) }
              buf.delete_at(idx) if idx
            end
          end
        end

        def capture(*args, &block)
          buf = []
          @stack.push(buf)
          begin
            ret = args.empty? ? block.call : block.call(*args)
          ensure
            @stack.pop
          end
          if !buf.empty?
            SafeHtml.new(buf.map(&:raw).join)
          elsif ret.is_a?(SafeHtml)
            ret
          elsif ret.is_a?(Array)
            SafeHtml.new(ret.map { |x| x.is_a?(SafeHtml) ? x.raw : UI.escape_html(x) }.join)
          elsif ret.nil?
            SafeHtml.new("")
          else
            SafeHtml.new(UI.escape_html(ret))
          end
        end
      end
    end

    # Rails-style HTML & Web Component helpers (`include Rgr::UI::Helper`).
    module Helper
      def h(str)
        UI.escape_html(str)
      end

      def raw(str)
        BufferStack.push(UI.html_safe(str))
      end

      # Join an Array of `SafeHtml` / plain Strings without losing HTML safety (Rails `safe_join`).
      # Prefer passing `Array<SafeHtml>` directly to `tag`/`stack`/`card` or calling `safe_join`
      # instead of `Array#join` (which converts `SafeHtml` back to a plain `String`).
      def safe_join(items, sep = "")
        arr = Array(items).flatten.compact
        BufferStack.consume_positional(arr)
        sep_html = sep.is_a?(SafeHtml) ? sep.raw : UI.escape_html(sep)
        joined = arr.map { |item| item.is_a?(SafeHtml) ? item.raw : UI.escape_html(item) }.join(sep_html)
        BufferStack.push(SafeHtml.new(joined))
      end

      def capture(*args, &block)
        BufferStack.capture(*args, &block)
      end

      def fragment(&block)
        node = BufferStack.capture(&block)
        BufferStack.push(node)
      end

      # Render any HTML or `<rgr-*>` Web Component tag with automatic attribute & text escaping.
      def tag(name, *children, **attrs, &block)
        BufferStack.consume_positional(children)
        tag_name = name.to_s.downcase
        attr_str = render_attrs(attrs)

        if VOID_TAGS.include?(tag_name) && children.empty? && !block
          return BufferStack.push(SafeHtml.new("<#{tag_name}#{attr_str}>"))
        end

        inner_parts = children.flatten.compact.map do |child|
          child.is_a?(SafeHtml) ? child.raw : UI.escape_html(child)
        end
        inner_parts << BufferStack.capture(&block).raw if block

        BufferStack.push(SafeHtml.new("<#{tag_name}#{attr_str}>#{inner_parts.join}</#{tag_name}>"))
      end

      # Vertical layout stack (`gap: :xs | :sm | :md | :lg`).
      def stack(*children, gap: :sm, **attrs, &block)
        attrs = attrs.merge("data-gap" => gap.to_s)
        tag("rgr-stack", *children, **attrs, &block)
      end

      # Horizontal wrapping flex row (`gap: :xs | :sm | :md`, `align: :center | :start | :end`, `justify: :between | :start | :end`).
      def row(*children, gap: :sm, align: :center, justify: nil, wrap: true, **attrs, &block)
        extra = {
          "data-gap" => gap.to_s,
          "data-align" => align.to_s
        }
        extra["data-justify"] = justify.to_s if justify
        extra["data-nowrap"] = "true" unless wrap
        tag("rgr-row", *children, **extra.merge(attrs), &block)
      end

      # Semantic card container with optional header title & badge.
      def card(title: nil, subtitle: nil, badge: nil, badge_tone: :neutral, compact: false, **attrs, &block)
        extra = {}
        extra["data-compact"] = "true" if compact
        tag("rgr-card", **extra.merge(attrs)) do
          if title || badge || subtitle
            tag(:div, class: "rgr-card-head") do
              tag(:div, class: "rgr-card-titles") do
                tag(:div, title.to_s, class: "rgr-card-title") if title
                tag(:div, subtitle.to_s, class: "rgr-card-subtitle") if subtitle
              end
              self.badge(badge, tone: badge_tone) if badge
            end
          end
          if block
            tag(:div, class: "rgr-card-body", &block)
          end
        end
      end

      # Pill badge (`tone: :neutral | :info | :success | :warn | :danger`).
      def badge(text, tone: :neutral, **attrs)
        tag("rgr-badge", text.to_s, **attrs.merge("data-tone" => tone.to_s))
      end

      # Interactive button wired to a Ruby action (`action: "memory:compact"`, `params: {...}`).
      def btn(label, action: nil, params: nil, variant: :default, size: :sm, type: :button, disabled: false, **attrs)
        extra = {
          type: type.to_s,
          class: ["rgr-btn", "rgr-btn--#{variant}", "rgr-btn--#{size}", attrs[:class]].compact.join(" ")
        }
        extra["data-rgr-action"] = action.to_s if action
        extra["data-rgr-params"] = JSON.generate(params) if params
        extra[:disabled] = true if disabled
        merged = attrs.merge(extra)
        tag(:button, label.to_s, **merged)
      end

      # Key-value summary list (`{ "Model" => "deepseek-flash", ... }`).
      def kv_list(pairs)
        tag("rgr-kv") do
          pairs.each do |k, v|
            tag(:div, class: "rgr-kv-row") do
              tag(:span, k.to_s, class: "rgr-kv-key")
              if v.is_a?(SafeHtml)
                tag(:span, v, class: "rgr-kv-val")
              else
                tag(:span, v.to_s, class: "rgr-kv-val")
              end
            end
          end
        end
      end

      # Progress bar (`value`, `max`, optional `label`, `tone: :info | :warn | :danger | :success`).
      def progress(value:, max: 100, label: nil, tone: :info, **attrs)
        pct = max.to_f > 0 ? [[(value.to_f / max.to_f) * 100.0, 0.0].max, 100.0].min : 0.0
        extra = {
          "data-tone" => tone.to_s
        }
        extra["data-empty"] = "true" if pct <= 0.0
        tag("rgr-progress", **extra.merge(attrs)) do
          if label
            tag(:div, class: "rgr-progress-head") do
              tag(:span, label.to_s, class: "rgr-progress-label")
              tag(:span, "#{pct.round(1)}%", class: "rgr-progress-pct")
            end
          end
          tag(:div, class: "rgr-progress-track") do
            tag(:div, "", class: "rgr-progress-fill", style: "width: #{pct.round(2)}%")
          end
        end
      end

      # Responsive table wrapped in a horizontal scroll container.
      def table(headers:, rows:, **attrs)
        tag("rgr-table", **attrs) do
          tag(:div, class: "rgr-table-scroll") do
            tag(:table) do
              unless headers.nil? || headers.empty?
                tag(:thead) do
                  tag(:tr) do
                    headers.each { |h_cell| tag(:th, h_cell) }
                  end
                end
              end
              tag(:tbody) do
                rows.each do |r|
                  tag(:tr) do
                    r.each { |cell| tag(:td, cell) }
                  end
                end
              end
            end
          end
        end
      end

      # Collapsible disclosure section (preserves open state across DOM morphs when `id:` is set).
      def details(summary, open: false, **attrs, &block)
        extra = {}
        extra[:open] = true if open
        tag(:details, class: ["rgr-details", attrs[:class]].compact.join(" "), **attrs.merge(extra)) do
          tag(:summary, summary.to_s)
          tag(:div, class: "rgr-details-body", &block) if block
        end
      end

      # Code block rendered by the built-in `<rgr-code>` Web Component (with Copy button).
      def code_block(source, lang: "", **attrs)
        tag("rgr-code", **attrs.merge("data-lang" => lang.to_s)) do
          tag(:pre) { tag(:code, source.to_s) }
        end
      end

      # Markdown block rendered client-side by the built-in `<rgr-markdown>` Web Component.
      def markdown_block(md_text, **attrs)
        tag("rgr-markdown", md_text.to_s, **attrs.merge("data-source" => "text"))
      end

      # Form wired to a Ruby action (browser serializes FormData into JSON params on submit).
      def form(action:, **attrs, &block)
        extra = {
          "data-rgr-action" => action.to_s,
          class: ["rgr-form", attrs[:class]].compact.join(" ")
        }
        tag(:form, **attrs.merge(extra), &block)
      end

      def text_field(name, value: "", label: nil, placeholder: "", **attrs)
        tag(:label, class: "rgr-field") do
          tag(:span, label.to_s, class: "rgr-field-label") if label
          tag(:input, type: "text", name: name.to_s, value: value.to_s, placeholder: placeholder.to_s, class: "rgr-input", **attrs)
        end
      end

      def select_field(name, options:, selected: nil, label: nil, **attrs)
        tag(:label, class: "rgr-field") do
          tag(:span, label.to_s, class: "rgr-field-label") if label
          tag(:select, name: name.to_s, class: "rgr-select", **attrs) do
            options.each do |opt|
              opt_val, opt_label = opt.is_a?(Array) ? [opt[0], opt[1]] : [opt, opt]
              opt_attrs = { value: opt_val.to_s }
              opt_attrs[:selected] = true if !selected.nil? && opt_val.to_s == selected.to_s
              tag(:option, opt_label.to_s, **opt_attrs)
            end
          end
        end
      end

      # Built-in crisp monochrome SVG icons usable in `nav_item(icon: ...)`.
      ICONS = {
        layers: '<svg viewBox="0 0 24 24"><path d="M12 2L2 7l10 5 10-5-10-5z"/><path d="M2 17l10 5 10-5"/><path d="M2 12l10 5 10-5"/></svg>',
        terminal: '<svg viewBox="0 0 24 24"><path d="M4 17l6-5-6-5"/><path d="M12 19h8"/></svg>',
        package: '<svg viewBox="0 0 24 24"><path d="M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z"/><path d="M3.27 6.96L12 12.01l8.73-5.05"/><path d="M12 22.08V12"/></svg>',
        sparkles: '<svg viewBox="0 0 24 24"><path d="M12 3l1.9 5.3L19 10l-5.1 1.7L12 17l-1.9-5.3L5 10l5.1-1.7L12 3z"/></svg>',
        refresh: '<svg viewBox="0 0 24 24"><path d="M21 12a9 9 0 1 1-2.64-6.36"/><path d="M21 3v6h-6"/></svg>',
        file: '<svg viewBox="0 0 24 24"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><path d="M14 2v6h6"/></svg>',
        chart: '<svg viewBox="0 0 24 24"><path d="M3 3v18h18"/><path d="M7 15l4-4 3 3 6-7"/></svg>',
        grid: '<svg viewBox="0 0 24 24"><path d="M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h7v7h-7z"/></svg>'
      }.freeze

      # Titled sidebar navigation section (`section(title: "Workspace") { nav_item(...) }`).
      def section(title:, **attrs, &block)
        merged = attrs.merge(class: ["rgr-nav-section", attrs[:class]].compact.join(" "))
        tag(:div, **merged) do
          tag(:div, title.to_s, class: "rgr-sidebar-section-title")
          block.call if block
        end
      end

      # Tactile sidebar navigation row wired to a Ruby action (`icon: :layers | :terminal | :package | :sparkles | :refresh | :file`).
      def nav_item(label, action:, icon: nil, badge: nil, tone: :neutral, params: nil, **attrs)
        extra = {
          type: "button",
          class: ["rgr-nav-item", attrs[:class]].compact.join(" "),
          "data-rgr-action" => action.to_s
        }
        extra["data-rgr-params"] = JSON.generate(params) if params
        icon_svg = icon ? ICONS[icon.to_sym] : nil

        tag(:button, **attrs.merge(extra)) do
          tag(:span, class: "rgr-nav-item-left") do
            tag(:span, raw(icon_svg), class: "rgr-nav-icon") if icon_svg
            tag(:span, label.to_s, class: "rgr-nav-label")
          end
          self.badge(badge, tone: tone) if badge
        end
      end

      def text(str, muted: false, mono: false, **attrs)
        cls = ["rgr-text"]
        cls << "rgr-text--muted" if muted
        cls << "rgr-text--mono" if mono
        cls << attrs[:class] if attrs[:class]
        tag(:p, str.to_s, **attrs.merge(class: cls.join(" ")))
      end

      def divider
        tag(:hr, class: "rgr-divider")
      end

      # Safe hyperlink helper (`link("Docs", "https://...")` / `link_to`).
      # Rejects non-http(s)/mailto/relative schemes (e.g. `javascript:`) and defaults to external target.
      def link(label, href, external: true, **attrs)
        url = href.to_s.strip
        safe_href = /\A(?:https?:|mailto:|\/|#)/i.match?(url) ? url : "#"
        extra = {
          href: safe_href,
          class: ["rgr-link", attrs[:class]].compact.join(" ")
        }
        if external && safe_href != "#" && !safe_href.start_with?("#")
          extra[:target] ||= "_blank"
          extra[:rel] ||= "noopener noreferrer"
        end
        tag(:a, label.to_s, **attrs.merge(extra))
      end
      alias link_to link

      private

      def render_attrs(attrs)
        return "" if attrs.nil? || attrs.empty?
        out = +""
        attrs.each do |k, v|
          next if v.nil? || v == false
          key = k.to_s.tr("_", "-")
          # Strip unsafe inline event handler attributes at the Ruby DSL boundary too.
          next if key.downcase.start_with?("on")
          if v == true
            out << " #{key}"
          else
            out << " #{key}=\"#{UI.escape_html(v)}\""
          end
        end
        out
      end
    end

    # Server-side UI controller bridging Ruby DSL updates and browser `data-rgr-action`
    # callbacks over an `Rgr::Acp::Agent` connection.
    class Surface
      include Helper

      attr_reader :slots

      def initialize(agent)
        @agent = agent
        @slots = {
          "header" => {},
          "sidebar" => {},
          "sidebar_footer" => {},
          "composer_top" => {}
        }
        @actions = {}
        @on_emit_card = nil
      end

      # Optional hook invoked whenever `emit_card` emits HTML (used by session log persistence).
      def on_emit_card(&block)
        @on_emit_card = block
        self
      end

      # Register a handler for browser clicks/form submits carrying `data-rgr-action="<name>"`.
      def on_action(name, &block)
        @actions[name.to_s] = block
        self
      end

      # Dispatch an incoming `rgr/ui/action` JSON-RPC call from the browser.
      def dispatch_action(action_name, params = {}, session_id: nil)
        handler = @actions[action_name.to_s]
        unless handler
          return { ok: false, error: "unknown UI action: #{action_name}" }
        end
        res = handler.call(params.is_a?(Hash) ? params : {}, session_id)
        { ok: true, result: res.is_a?(SafeHtml) ? res.to_s : res }
      rescue StandardError => e
        toast("Action `#{action_name}` failed: #{e.message}", level: :danger)
        { ok: false, error: e.message }
      end

      # Push/update a named item in a UI slot (`:header`, `:sidebar`, `:composer_top`).
      def render_slot(area, id:, html: nil, title: nil, order: 100, notify: true, &block)
        area_key = area.to_s
        rendered = block ? capture(self, &block) : html
        html_str = rendered.is_a?(SafeHtml) ? rendered.raw : UI.escape_html(rendered)

        item = {
          "id" => id.to_s,
          "area" => area_key,
          "title" => title ? title.to_s : id.to_s,
          "order" => order.to_i,
          "html" => html_str
        }
        (@slots[area_key] ||= {})[id.to_s] = item

        @agent.notify("rgr/ui/slot", item) if notify
        item
      end

      # Remove an item from a UI slot.
      def clear_slot(area, id:)
        area_key = area.to_s
        @slots[area_key]&.delete(id.to_s)
        @agent.notify("rgr/ui/slot_remove", { "area" => area_key, "id" => id.to_s })
        nil
      end

      # Open the right-hand Inspector drawer with Ruby-rendered HTML.
      def open_inspector(title:, html: nil, app_id: nil, subtitle: nil, &block)
        rendered = block ? capture(self, &block) : html
        html_str = rendered.is_a?(SafeHtml) ? rendered.raw : UI.escape_html(rendered)
        payload = { "open" => true, "title" => title.to_s, "html" => html_str }
        payload["appId"] = app_id.to_s if app_id && !app_id.to_s.empty?
        payload["subtitle"] = subtitle.to_s if subtitle && !subtitle.to_s.empty?
        @agent.notify("rgr/ui/inspector", payload)
        nil
      end

      def close_inspector
        @agent.notify("rgr/ui/inspector", { "open" => false })
        nil
      end

      # Broadcast the current Mini-Apps manifest to connected Web UI clients.
      def push_apps(apps)
        @agent.notify("rgr/ui/apps", { "apps" => Array(apps) })
        nil
      end

      STREAM_ACTIONS = %w[morph update replace append prepend before after remove].freeze

      # Turbo Streams-style targeted partial DOM update (`morph`, `update`, `replace`,
      # `append`, `prepend`, `before`, `after`, `remove`) on any `#target` element.
      def stream(action, target:, html: nil, &block)
        act = action.to_s.downcase
        unless STREAM_ACTIONS.include?(act)
          raise ArgumentError, "unsupported ui.stream action `#{action}` (expected #{STREAM_ACTIONS.join(', ')})"
        end
        payload = { "action" => act, "target" => target.to_s }
        if act != "remove"
          rendered = block ? capture(self, &block) : html
          payload["html"] = rendered.is_a?(SafeHtml) ? rendered.raw : UI.escape_html(rendered)
        end
        @agent.notify("rgr/ui/stream", payload)
        nil
      end

      # Ask connected browsers to hot-reload changed `.rgr/web/plugins/*.js` and `custom.css` without F5.
      def reload_plugins!(force: false)
        @agent.notify("rgr/ui/reload_plugins", { "force" => !!force })
        nil
      end

      # Push full live UI state (slots, apps, status, and plugin hot-reload) to connected clients.
      def sync_ui!(apps: [], status: nil, rebooted: false)
        payload = {
          "slots" => snapshot,
          "apps" => Array(apps),
          "rebooted" => !!rebooted
        }
        payload["status"] = status if status
        @agent.notify("rgr/ui/sync", payload)
        nil
      end

      # Show a transient toast notification (`level: :info | :success | :warn | :danger`).
      def toast(message, level: :info)
        @agent.notify("rgr/ui/toast", { "message" => message.to_s, "level" => level.to_s })
        nil
      end

      # Emit a rich Ruby-rendered card directly into the active session's chat stream.
      def emit_card(session_id, html = nil, title: nil, &block)
        rendered = block ? capture(self, &block) : html
        html_str = rendered.is_a?(SafeHtml) ? rendered.raw : UI.escape_html(rendered)
        title_str = title ? title.to_s : nil
        @on_emit_card.call(session_id.to_s, html_str, title_str) if @on_emit_card
        @agent.send_update(session_id, {
          sessionUpdate: "ui_card",
          title: title_str,
          html: html_str
        })
        nil
      end

      # Return a serializable snapshot of all active slots (sent during `rgr/session/replay`).
      def snapshot
        out = {}
        @slots.each do |area, map|
          out[area] = map.values.sort_by { |item| [item["order"].to_i, item["id"].to_s] }
        end
        out
      end
    end
  end
end
