# frozen_string_literal: true
#
# Default Rails-style Ruby UI panels (`Rgr::UI::Helper`) for `Rgr::Agent::Base`.
# Subclasses can override any method with `super` or register additional panels
# declaratively via `slot`, `action`, and `every` macros on `Rgr::Agent::Base`.

module Rgr
  module Agent
    module DefaultUI
      def inspector_tabs(active)
        row(gap: :xs, class: "rgr-seg-tabs") do
          btn("Memory", action: "memory:inspect", variant: active == :memory ? :primary : :ghost, size: :xs)
          btn("Shell Env", action: "env:inspect", variant: active == :env ? :primary : :ghost, size: :xs)
          btn("RSI Libs", action: "libs:inspect", variant: active == :libs ? :primary : :ghost, size: :xs)
          btn("Bus", action: "bus:inspect", variant: active == :bus ? :primary : :ghost, size: :xs)
          btn("Kernel", action: "source:inspect", variant: active == :source ? :primary : :ghost, size: :xs)
        end
      end

      def setup_ui
        @ui.on_emit_card do |sid, html, title|
          @sessions[sid]&.record_event("ui_card", html: html, title: title)
        end
        refresh_workspace_slot(nil, notify: false)

        @ui.on_action("memory:inspect") { |_params, sid| @open_app_id = nil; render_memory_inspector(sid) }
        @ui.on_action("memory:compact") { |_params, sid| handle_ui_compact(sid) }
        @ui.on_action("env:inspect") { |_params, sid| @open_app_id = nil; render_env_inspector(sid) }
        @ui.on_action("libs:inspect") { |_params, _sid| @open_app_id = nil; render_libs_inspector }
        @ui.on_action("libs:view") { |params, _sid| @open_app_id = nil; render_lib_file_inspector(params) }
        @ui.on_action("concerns:view") { |params, _sid| @open_app_id = nil; render_concern_file_inspector(params) }
        @ui.on_action("patches:view") { |params, _sid| @open_app_id = nil; render_patch_file_inspector(params) }
        @ui.on_action("bus:inspect") { |_params, _sid| @open_app_id = nil; render_bus_inspector }
        @ui.on_action("source:inspect") { |_params, _sid| @open_app_id = nil; render_source_inspector }
        @ui.on_action("source:view") { |params, _sid| @open_app_id = nil; render_source_module_inspector(params) }
        @ui.on_action("app:open") { |params, sid| open_app(params["id"].to_s, session_id: sid) }
        @ui.on_action("app:refresh") { |params, sid| refresh_app(params["id"].to_s, session_id: sid, open: true) }
        @ui.on_action("app:launcher") { |_params, sid| @open_app_id = nil; render_apps_launcher(sid) }
        @ui.on_action("model:cycle_effort") do |_params, sid|
          eff = @config.cycle_effort!
          @agent.notify("rgr/status/update", build_status_hash(current_session(sid)))
          @ui.toast("Thinking effort: #{eff}", level: :info)
          { effort: eff }
        end

        @ui.on_action("agent:reboot") do |_params, _sid|
          msg = schedule_reboot(note: "UI reboot button")
          @ui.toast(msg, level: :info)
          trigger_deferred_reboot_if_pending
          "rebooting"
        end

        # Register declarative `action` handlers declared on the subclass
        self.class.registered_actions.each do |act_name, blk|
          @ui.on_action(act_name) { |params, sid| instance_exec(params, sid, &blk) }
        end
      end

      def refresh_workspace_slot(session = nil, notify: true)
        sess = session || current_session
        st = build_status_hash(sess)
        used = st["promptTokens"].to_i > 0 ? st["promptTokens"].to_i : st["estimatedTokens"].to_i
        pct = st["usagePercent"].to_f
        cache_hit = st["cacheHitTokens"].to_i
        branch = st["gitBranch"]
        daily_count = @memory.list_daily_files.length
        lib_dir = Rgr::Agent.lib_dir
        concerns_dir = Rgr::Agent.concerns_dir
        patches_dir = Rgr::Agent.patches_dir
        libs_count = File.directory?(lib_dir) ? Dir.glob("**/*.rb", base: lib_dir).length : 0
        concerns_count = File.directory?(concerns_dir) ? Dir.glob("**/*.rb", base: concerns_dir).length : 0
        patches_count = File.directory?(patches_dir) ? Dir.glob("*.rb", base: patches_dir).length : 0
        rsi_total = libs_count + concerns_count + patches_count

        @ui.render_slot(:sidebar, id: "workspace_nav", title: "Workspace", order: 10, notify: notify) do
          section(title: "Workspace") do
            nav_item("Memory", action: "memory:inspect", icon: :layers, badge: daily_count > 0 ? "#{daily_count}d" : nil)
            nav_item("Shell Env", action: "env:inspect", icon: :terminal, badge: branch)
            nav_item("RSI Extensions", action: "libs:inspect", icon: :package, badge: rsi_total > 0 ? rsi_total.to_s : nil)
            nav_item("Compact Context", action: "memory:compact", icon: :sparkles)
          end
        end

        refresh_apps_launcher_slot(sess, notify: notify)

        @ui.render_slot(:sidebar_footer, id: "runtime_footer", title: "Runtime", order: 10, notify: notify) do
          card(compact: true) do
            stack(gap: :xs) do
              progress(
                value: used,
                max: st["contextWindow"].to_i,
                label: "Context",
                tone: pct >= 80 ? :warn : :info
              )
              kv_list(
                "Model" => st["model"],
                "Cache" => cache_hit > 0 ? "#{cache_hit} tok" : "0",
                "Boot" => "##{st['bootCount']}"
              )
            end
          end
        end

        # Render declarative `slot` blocks registered on the subclass
        self.class.registered_slots.each do |spec|
          @ui.render_slot(
            spec[:slot],
            id: spec[:id],
            title: spec[:title],
            order: spec[:order],
            notify: notify
          ) do
            instance_exec(sess, &spec[:block])
          end
        end
      end

      # Evaluate live badge metadata for all registered Mini-Apps.
      def apps_manifest(session = nil)
        sess = session || current_session
        self.class.registered_apps
          .sort_by { |a| [a[:order].to_i, a[:id].to_s] }
          .map do |spec|
            badge_text, badge_tone = resolve_app_badge(spec, sess)
            {
              "id" => spec[:id],
              "title" => spec[:title],
              "subtitle" => spec[:subtitle],
              "icon" => spec[:icon].to_s,
              "order" => spec[:order],
              "badge" => badge_text,
              "badgeTone" => badge_tone.to_s
            }
          end
      end

      def refresh_apps_launcher_slot(session = nil, notify: true)
        manifest = apps_manifest(session)
        if manifest.empty?
          @ui.clear_slot(:sidebar, id: "apps_launcher") if notify
          @ui.push_apps([]) if notify
          return
        end

        @ui.render_slot(:sidebar, id: "apps_launcher", title: "Apps", order: 5, notify: notify) do
          section(title: "Apps") do
            manifest.each do |item|
              nav_item(
                item["title"],
                action: "app:open",
                params: { id: item["id"] },
                icon: item["icon"].to_sym,
                badge: item["badge"],
                tone: item["badgeTone"].to_sym
              )
            end
          end
        end
        @ui.push_apps(manifest) if notify
      end

      # Open a registered Mini-App inside the unified Right Workbench.
      def open_app(id, session_id: nil)
        app_id = id.to_s
        spec = self.class.registered_apps.find { |a| a[:id] == app_id }
        unless spec
          @ui.toast("Unknown app: #{app_id}", level: :warn)
          return "missing"
        end
        sess = current_session(session_id)
        @open_app_id = app_id
        @ui.open_inspector(title: spec[:title], subtitle: spec[:subtitle], app_id: app_id) do
          instance_exec(sess, &spec[:block])
        end
        refresh_apps_launcher_slot(sess, notify: true)
        "ok"
      end

      # Refresh a Mini-App's sidebar badge, and live-update the Right Workbench if currently open (or `open: true`).
      def refresh_app(id, session_id: nil, open: false)
        app_id = id.to_s
        sess = current_session(session_id)
        refresh_apps_launcher_slot(sess, notify: true)
        if open || @open_app_id == app_id
          open_app(app_id, session_id: session_id)
        end
        "ok"
      end

      # Render the "All Mini-Apps" hub inside the Right Workbench (WeChat Mini-Program grid style).
      def render_apps_launcher(sid = nil)
        sess = current_session(sid)
        manifest = apps_manifest(sess)
        @ui.open_inspector(title: "Mini-Apps", subtitle: "#{manifest.length} installed") do
          stack(gap: :md) do
            if manifest.empty?
              card(title: "No Mini-Apps yet", compact: true) do
                markdown_block(
                  "Ask the agent to build a dashboard or tool using the `app` DSL in `.rgr/concerns/*.rb`.\n\n" \
                  "```ruby\napp :my_tool, title: \"My Tool\", icon: :chart do |sess|\n  card { text(\"Hello from Right Workbench\") }\nend\n```"
                )
              end
            else
              stack(gap: :sm) do
                manifest.each do |item|
                  card(
                    title: item["title"],
                    subtitle: item["subtitle"],
                    badge: item["badge"],
                    badge_tone: item["badgeTone"].to_sym,
                    compact: true
                  ) do
                    row(justify: :end, gap: :xs) do
                      btn("Open", action: "app:open", params: { id: item["id"] }, variant: :primary, size: :xs)
                    end
                  end
                end
              end
            end
            divider
            text("System Inspectors", muted: true)
            inspector_tabs(:apps)
          end
        end
        "ok"
      end

      def resolve_app_badge(spec, sess)
        raw = spec[:badge]
        val = raw.respond_to?(:call) ? instance_exec(sess, &raw) : raw
        if val.is_a?(Array)
          [val[0] ? val[0].to_s : nil, (val[1] || spec[:badge_tone] || :neutral).to_sym]
        elsif val.nil? || val.to_s.empty?
          [nil, (spec[:badge_tone] || :neutral).to_sym]
        else
          [val.to_s, (spec[:badge_tone] || :neutral).to_sym]
        end
      rescue StandardError => e
        Rgr.log("app badge error (#{spec[:id]}): #{e.message}")
        [nil, :neutral]
      end

      def render_memory_inspector(sid)
        sess = current_session(sid)
        mem = @memory.status(sess ? sess.messages : [], last_usage: sess&.last_usage)
        ltm = @memory.read_long_term
        daily = @memory.list_daily_files

        @ui.open_inspector(title: "RSI Memory") do
          stack(gap: :md) do
            inspector_tabs(:memory)
            card(title: "Context Budget", badge: "#{mem[:usage_percent]}%", badge_tone: mem[:usage_percent] >= 80 ? :warn : :info) do
              stack(gap: :sm) do
                progress(
                  value: mem[:last_prompt_tokens] || mem[:estimated_tokens],
                  max: mem[:context_window],
                  label: "1M Window Usage",
                  tone: mem[:usage_percent] >= 80 ? :warn : :info
                )
                auto_label = mem[:auto_compact] ? "#{mem[:compact_threshold]} tok (reserve #{mem[:reserve_tokens]})" : "manual only"
                kv_list(
                  "Memory Class" => mem[:memory_class],
                  "Messages" => mem[:messages_count],
                  "Estimated" => mem[:estimated_tokens],
                  "Last Prompt" => mem[:last_prompt_tokens] || "-",
                  "Cache Hit" => mem[:cache_hit_tokens] || 0,
                  "Auto-Compact" => auto_label,
                  "Keep Recent" => "#{mem[:keep_recent_tokens]} tok"
                )
                row(gap: :xs) do
                  btn("Compact Now", action: "memory:compact", variant: :primary)
                  btn("Refresh", action: "memory:inspect", variant: :ghost)
                end
              end
            end

            card(title: "MEMORY.md", subtitle: "Durable project & user facts", badge: mem[:long_term_exists] ? "active" : "empty") do
              if ltm.empty?
                markdown_block("No durable memory yet. Call `remember!(fact)` or click **Compact Now** to distill key context.")
              else
                markdown_block(ltm)
              end
            end

            card(title: "Daily Logs", subtitle: "Auto-pruned after #{mem[:retention_days]} days", badge: daily.length.to_s) do
              if daily.empty?
                text("No daily logs yet.", muted: true)
              else
                stack(gap: :xs) do
                  daily.reverse.each do |fname|
                    content = File.read(File.join(Rgr::Agent.daily_dir, fname)).to_s
                    details(fname, id: "daily-#{fname}") do
                      markdown_block(content)
                    end
                  end
                end
              end
            end
          end
        end
        "ok"
      end

      def handle_ui_compact(sid)
        sess = current_session(sid)
        unless sess
          @ui.toast("No active session to compact", level: :warn)
          return "no_session"
        end
        res = @memory.compact!(sess.messages, reason: "UI compact button", async: true)
        if res[:compacted]
          sess.last_usage = nil
          summary = "Memory compacted: #{res[:before_messages]} -> #{res[:after_messages]} msgs (~#{res[:before_tokens]} -> ~#{res[:after_tokens]} tokens)"
          sess.record_event("compaction", summary: summary)
          @agent.send_update(sess.id, { sessionUpdate: "compaction", summary: summary })
          @ui.toast(summary, level: :success)
          refresh_workspace_slot(sess)
          @agent.notify("rgr/status/update", build_status_hash(sess))
        else
          @ui.toast("Compaction skipped: #{res[:reason]}", level: :warn)
        end
        res
      end

      def render_env_inspector(sid)
        sess = current_session(sid)
        info = ShellEnv.snapshot(sess ? sess.cwd : Dir.pwd, refresh: true)
        @ui.open_inspector(title: "Shell Environment") do
          stack(gap: :md) do
            inspector_tabs(:env)
            card(title: "Host Runtime", badge: info[:git] ? info[:git][:branch] : nil) do
              kv_list(
                "OS / Arch" => info[:os],
                "Shell" => info[:shell],
                "User" => info[:user],
                "CWD" => info[:cwd],
                "Git Changes" => info[:git] ? "#{info[:git][:dirty_count]} files" : "n/a"
              )
            end
            card(title: "Detected CLI Tools", badge: info[:tools].length.to_s) do
              row(gap: :xs) do
                info[:tools].each { |t| badge(t, tone: :neutral) }
              end
            end
            unless info[:project_markers].empty?
              card(title: "Project Markers") do
                row(gap: :xs) do
                  info[:project_markers].each { |m| badge(m, tone: :info) }
                end
              end
            end
          end
        end
        "ok"
      end

      def render_libs_inspector
        lib_dir = Rgr::Agent.lib_dir
        concerns_dir = Rgr::Agent.concerns_dir
        patches_dir = Rgr::Agent.patches_dir
        lib_files = File.directory?(lib_dir) ? Dir.glob("**/*.rb", base: lib_dir).sort : []
        concern_files = File.directory?(concerns_dir) ? Dir.glob("**/*.rb", base: concerns_dir).sort : []
        patch_files = File.directory?(patches_dir) ? Dir.glob("*.rb", base: patches_dir).sort : []
        err_map = {}
        Rgr::Agent.patch_errors.each { |pe| err_map[pe[:file]] = pe[:error] }

        @ui.open_inspector(title: "RSI Extensions (.rgr)") do
          stack(gap: :md) do
            inspector_tabs(:libs)

            card(title: "Concerns (.rgr/concerns)", badge: concern_files.length.to_s, compact: true) do
              if concern_files.empty?
                text("Mixins extending `Rgr::Agent::Concern` and included in `.rgr/agent.rb` appear here.", muted: true)
              else
                stack(gap: :xs) do
                  concern_files.each do |rel|
                    full = File.join(concerns_dir, rel)
                    lines_n = File.file?(full) ? File.readlines(full).length : 0
                    nav_item(rel, action: "concerns:view", params: { file: rel }, icon: :file, badge: "#{lines_n}L")
                  end
                end
              end
            end

            card(title: "Libraries (.rgr/lib)", badge: lib_files.length.to_s, compact: true) do
              if lib_files.empty?
                text("Reusable Ruby tools saved under `.rgr/lib/*.rb` will appear here automatically.", muted: true)
              else
                stack(gap: :xs) do
                  lib_files.each do |rel|
                    full = File.join(lib_dir, rel)
                    lines_n = File.file?(full) ? File.readlines(full).length : 0
                    nav_item(rel, action: "libs:view", params: { file: rel }, icon: :file, badge: "#{lines_n}L")
                  end
                end
              end
            end

            unless patch_files.empty?
              card(title: "Auto-Loaded Patches (.rgr/patches)", badge: patch_files.length.to_s, compact: true) do
                stack(gap: :xs) do
                  patch_files.each do |rel|
                    full = File.join(patches_dir, rel)
                    lines_n = File.file?(full) ? File.readlines(full).length : 0
                    label_badge = err_map[rel] ? "ERR" : "#{lines_n}L"
                    nav_item(rel, action: "patches:view", params: { file: rel }, icon: :file, badge: label_badge)
                  end
                end
              end
            end
          end
        end
        "ok"
      end

      def render_lib_file_inspector(params)
        render_project_ruby_file(Rgr::Agent.lib_dir, ".rgr/lib", params["file"].to_s)
      end

      def render_concern_file_inspector(params)
        render_project_ruby_file(Rgr::Agent.concerns_dir, ".rgr/concerns", params["file"].to_s)
      end

      def render_patch_file_inspector(params)
        render_project_ruby_file(Rgr::Agent.patches_dir, ".rgr/patches", params["file"].to_s)
      end

      def render_project_ruby_file(base_dir, display_prefix, rel)
        if rel.empty? || rel.include?("..") || rel.start_with?("/")
          @ui.toast("Invalid file path", level: :danger)
          return "invalid"
        end
        full = File.join(base_dir, rel)
        unless File.file?(full)
          @ui.toast("File not found: #{rel}", level: :warn)
          return "missing"
        end
        src = File.read(full)
        @ui.open_inspector(title: "#{display_prefix}/#{rel}") do
          stack(gap: :sm) do
            inspector_tabs(:libs)
            row(justify: :between) do
              btn("← All Extensions", action: "libs:inspect", variant: :ghost, size: :xs)
              badge("#{src.lines.length} lines", tone: :neutral)
            end
            code_block(src, lang: "ruby")
          end
        end
        "ok"
      end

      def render_bus_inspector
        timers = Rgr::Loop.timers
        watchers = Rgr::Loop.watchers
        subs = Rgr::Bus.subscriptions
        events = Rgr::Bus.history(nil, limit: 15).reverse

        @ui.open_inspector(title: "Event Bus & Schedules") do
          stack(gap: :md) do
            inspector_tabs(:bus)

            card(title: "Active Timers & Crons", badge: timers.length.to_s, compact: true) do
              if timers.empty?
                text("No active intervals or cron schedules.", muted: true)
              else
                rows = timers.map do |t|
                  spec = t.cron_expr ? "cron #{t.cron_expr} (next #{t.next_run_at})" : "#{t.kind} #{t.interval_ms}ms"
                  [t.name || "##{t.id}", spec, t.run_count.to_s, t.last_error || "ok"]
                end
                table(headers: ["Name", "Schedule", "Runs", "Status"], rows: rows)
              end
            end

            card(title: "File Watchers (OS Native)", badge: watchers.length.to_s, compact: true) do
              if watchers.empty?
                text("No active Rgr::Loop.watch file watchers.", muted: true)
              else
                rows = watchers.map do |w|
                  mode = w.recursive ? "recursive (#{w.debounce_ms}ms)" : "shallow (#{w.debounce_ms}ms)"
                  [w.name || "##{w.id}", w.path, mode, w.run_count.to_s, w.last_error || "ok"]
                end
                table(headers: ["Name", "Path", "Mode", "Events", "Status"], rows: rows)
              end
            end

            card(title: "Pub/Sub Subscriptions", badge: subs.length.to_s, compact: true) do
              if subs.empty?
                text("No active Rgr::Bus subscriptions.", muted: true)
              else
                rows = subs.map do |s|
                  [s.name || "##{s.id}", s.pattern.to_s, s.call_count.to_s, s.last_error || "ok"]
                end
                table(headers: ["Name", "Pattern", "Calls", "Status"], rows: rows)
              end
            end

            card(title: "Recent Events", badge: events.length.to_s, compact: true) do
              if events.empty?
                text("No events published yet.", muted: true)
              else
                rows = events.map do |ev|
                  ["##{ev.id}", ev.topic, ev.source || "-", ev.payload.nil? ? "" : ev.payload.inspect[0, 60]]
                end
                table(headers: ["ID", "Topic", "Source", "Payload"], rows: rows)
              end
            end
          end
        end
        "ok"
      end

      def render_source_inspector
        mods = Rgr::Source.summary
        @ui.open_inspector(title: "Built-in Kernel Source") do
          stack(gap: :md) do
            inspector_tabs(:source)
            card(title: "Embedded Ruby Modules", badge: mods.length.to_s, compact: true) do
              stack(gap: :xs) do
                mods.each do |m|
                  nav_item(m[:name], action: "source:view", params: { name: m[:name] }, icon: :file, badge: "#{m[:lines]}L")
                end
              end
            end
          end
        end
        "ok"
      end

      def render_source_module_inspector(params)
        name = params["name"].to_s
        src = Rgr::Source.read(name)
        unless src
          @ui.toast("Unknown module: #{name}", level: :warn)
          return "missing"
        end
        @ui.open_inspector(title: "kernel://#{name}.rb") do
          stack(gap: :sm) do
            inspector_tabs(:source)
            row(justify: :between) do
              btn("← All Modules", action: "source:inspect", variant: :ghost, size: :xs)
              badge("#{src.lines.length} lines", tone: :neutral)
            end
            code_block(src, lang: "ruby")
          end
        end
        "ok"
      end
    end
  end
end
