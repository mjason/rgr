# frozen_string_literal: true
#
# Core paths, patch loader, `.env` loader, and multi-provider OpenAI Responses API
# configuration for `Rgr::Agent`.

module Rgr
  module Agent
    MAX_TOOL_OUTPUT_BYTES = 16 * 1024

    @loaded_patches = []
    @patch_errors = []

    class << self
      attr_reader :loaded_patches, :patch_errors

      def entry_file
        prog = defined?($0) ? $0.to_s : ""
        if !prog.empty? && !prog.start_with?("-") && !prog.start_with?("<") && prog != "rgr-irb" && File.exist?(prog)
          File.expand_path(prog)
        else
          File.expand_path(".rgr/agent.rb")
        end
      end

      def rgr_dir
        entry = entry_file
        if File.basename(entry) == "agent.rb"
          File.dirname(entry)
        else
          File.expand_path(".rgr")
        end
      end

      def env_file
        File.join(rgr_dir, ".env")
      end

      def config_file
        File.join(rgr_dir, "config.toml")
      end

      def global_config_dir
        _global_config_dir
      end

      def global_env_file
        dir = global_config_dir
        dir ? File.join(dir, ".env") : nil
      end

      def global_config_file
        dir = global_config_dir
        dir ? File.join(dir, "config.toml") : nil
      end

      def load_toml(path)
        return {} if path.nil? || path.to_s.empty?
        raw = _load_toml_json(path.to_s)
        return {} if raw.nil? || raw.empty?
        parsed = JSON.parse(raw)
        parsed.is_a?(Hash) ? parsed : {}
      end

      def save_toml_sections(path, patch)
        raise ArgumentError, "config path cannot be empty" if path.nil? || path.to_s.empty?
        raise ArgumentError, "TOML patch must be a Hash" unless patch.is_a?(Hash)
        _save_toml_sections(path.to_s, JSON.generate(patch))
      end

      def memory_dir
        File.join(rgr_dir, "memory")
      end

      def daily_dir
        File.join(memory_dir, "daily")
      end

      def long_term_memory_file
        File.join(memory_dir, "MEMORY.md")
      end

      def sessions_dir
        File.join(rgr_dir, "sessions")
      end

      def db_file
        File.join(rgr_dir, "rgr.db")
      end

      def lib_dir
        File.join(rgr_dir, "lib")
      end

      def concerns_dir
        File.join(rgr_dir, "concerns")
      end

      def patches_dir
        File.join(rgr_dir, "patches")
      end

      # Load all `.rgr/patches/*.rb` files in sorted order.
      # Each patch is isolated so a broken patch never bricks agent startup;
      # failures are captured in `Rgr::Agent.patch_errors` and surfaced to the LLM.
      def load_patches!(dir = patches_dir)
        @loaded_patches = []
        @patch_errors = []
        return [] unless File.directory?(dir)

        Dir.glob("*.rb", base: dir).sort.each do |rel|
          full = File.join(dir, rel)
          begin
            load(full)
            @loaded_patches << { file: rel, path: full }
          rescue Rgr::Host::RebootSignal => e
            raise e
          rescue Exception => e
            bt = e.backtrace ? e.backtrace.first(5) : []
            @patch_errors << {
              file: rel,
              path: full,
              error: "#{e.class}: #{e.message}",
              backtrace: bt
            }
            Rgr.log("patch failed (#{rel}): #{e.class}: #{e.message}")
          end
        end
        @loaded_patches
      end

      def truncate_output(str)
        s = str.to_s
        return s if s.bytesize <= MAX_TOOL_OUTPUT_BYTES
        half = (MAX_TOOL_OUTPUT_BYTES / 2) - 64
        head = s.byteslice(0, half)
        tail = s.byteslice(s.bytesize - half, half)
        "#{head}\n... [truncated #{s.bytesize - MAX_TOOL_OUTPUT_BYTES} bytes] ...\n#{tail}"
      end
    end

    # `.env` bridge backed by the Rust host parser (single source of truth for
    # both Rust CLI and embedded Ruby VM; never overwrites process ENV).
    module Dotenv
      @injected_env = {}

      def self.parse(path)
        return {} if path.nil? || path.to_s.empty?
        raw = Rgr::Agent._load_dotenv_json(path.to_s)
        return {} if raw.nil? || raw.empty?
        parsed = JSON.parse(raw)
        parsed.is_a?(Hash) ? parsed : {}
      end

      def self.apply_to_env(entries)
        @injected_env ||= {}
        entries.each do |key, val|
          next if val.nil? || val.empty?
          if ENV[key].nil? || ENV[key].empty?
            ENV[key] = val
            @injected_env[key] = val
          end
        end
        entries
      end

      def self.load(path)
        apply_to_env(parse(path))
      end

      def self.process_env(key)
        raw = ENV[key]
        return "" if raw.nil? || raw.empty?
        @injected_env ||= {}
        return "" if @injected_env[key] == raw
        raw.strip
      end
    end

    # Multi-provider OpenAI Responses API & runtime configuration.
    # Precedence (highest -> lowest):
    #   process ENV > .rgr/.env > .rgr/config.toml > ~/.config/rgr/.env > ~/.config/rgr/config.toml > defaults
    class Config
      DEFAULT_PROVIDER           = "deepseek"
      DEFAULT_BASE_URL           = "https://api.deepseek.com"
      DEFAULT_MODEL              = "deepseek-flash"
      DEFAULT_CONTEXT_WINDOW     = 1_000_000 # DeepSeek-V4 Flash & Pro 1M context window
      DEFAULT_MAX_TOKENS         = 65_536    # DeepSeek-V4 output budget (thinking + content)
      DEFAULT_RESERVE_RATIO      = 0.15      # pi-style 15% reserve headroom -> 85% auto-compact trigger
      DEFAULT_KEEP_RECENT_TOKENS = 20_000    # pi-style verbatim recent tail preserved during compaction
      DEFAULT_AUTO_COMPACT       = true

      BUILTIN_PROVIDERS = {
        "deepseek" => {
          "base_url" => DEFAULT_BASE_URL,
          "api_key_env" => "DEEPSEEK_API_KEY",
          "files_api" => true,
          "models" => [
            {
              "id" => "deepseek-flash",
              "context_window" => 1_000_000,
              "max_tokens" => 65_536,
              "vision" => true,
              "thinking" => true
            },
            {
              "id" => "deepseek-pro",
              "context_window" => 1_000_000,
              "max_tokens" => 65_536,
              "vision" => true,
              "thinking" => true
            }
          ]
        }
      }.freeze

      attr_reader :provider, :api_key, :api_key_env, :base_url, :model, :model_alias, :active_model_key,
                  :max_tokens, :temperature, :thinking, :reasoning_effort, :files_api,
                  :vision, :supports_thinking, :providers,
                  :context_window, :auto_compact, :reserve_tokens, :keep_recent_tokens,
                  :compact_tokens, :compact_ratio,
                  :max_tool_rounds, :eval_timeout_ms,
                  :memory_retention_days,
                  :log_level, :log_max_size_mb, :log_keep_files, :log_stderr,
                  :config_path, :global_config_path

      def self.clamp_reserve_tokens(raw_reserve, context_window)
        ctx = context_window.to_i
        raw = raw_reserve.to_i
        return [raw, 0].max if ctx < 4096
        max_reserve = (ctx * 0.30).to_i
        [[raw, 1024].max, max_reserve].min
      end

      def self.normalize_base_url(raw)
        url = raw.to_s.strip.sub(%r{/+\z}, "")
        url = url.sub(%r{/(models|responses|chat/completions)\z}i, "")
        url.sub(%r{/+\z}, "")
      end

      def self.valid_provider_id?(id)
        s = id.to_s.strip
        !s.empty? && !!(s =~ /\A[a-zA-Z0-9_-]+\z/)
      end

      def self.valid_env_name?(name)
        s = name.to_s.strip
        s.empty? || !!(s =~ /\A[A-Za-z_][A-Za-z0-9_]*\z/)
      end

      def initialize(
        env_path: Rgr::Agent.env_file,
        config_path: Rgr::Agent.config_file,
        global_env_path: Rgr::Agent.global_env_file,
        global_config_path: Rgr::Agent.global_config_file
      )
        @config_path = config_path
        @global_config_path = global_config_path
        @rgr_dir = config_path ? File.dirname(config_path) : Rgr::Agent.rgr_dir
        @global_dir = global_config_path ? File.dirname(global_config_path) : Rgr::Agent.global_config_dir

        @project_env = Dotenv.parse(env_path)
        @global_env = Dotenv.parse(global_env_path)
        Dotenv.apply_to_env(@project_env)
        Dotenv.apply_to_env(@global_env)

        @project_toml = Rgr::Agent.load_toml(config_path)
        @global_toml = Rgr::Agent.load_toml(global_config_path)

        @auto_compact = resolve_bool(["RGR_AUTO_COMPACT"], "memory", "auto_compact", DEFAULT_AUTO_COMPACT)
        @explicit_reserve_tokens = resolve_raw(["RGR_RESERVE_TOKENS"], "memory", "reserve_tokens")
        @keep_recent_tokens = [resolve_int(["RGR_KEEP_RECENT_TOKENS"], "memory", "keep_recent_tokens", DEFAULT_KEEP_RECENT_TOKENS), 512].max
        @max_tool_rounds = resolve_int(["RGR_MAX_TOOL_ROUNDS"], "runtime", "max_tool_rounds", 0) # 0 = unlimited
        @eval_timeout_ms = resolve_int(["RGR_EVAL_TIMEOUT_MS"], "runtime", "eval_timeout_ms", 30_000)
        @memory_retention_days = resolve_int(["RGR_MEMORY_RETENTION_DAYS"], "memory", "retention_days", 3)

        @log_level = resolve_str(["RGR_LOG_LEVEL"], "log", "level", "info").downcase
        @log_max_size_mb = [resolve_int(["RGR_LOG_MAX_SIZE_MB"], "log", "max_size_mb", 10), 1].max
        @log_keep_files = [resolve_int(["RGR_LOG_KEEP_FILES"], "log", "keep_files", 5), 0].max
        @log_stderr = resolve_bool(["RGR_LOG_STDERR"], "log", "stderr", true)

        @runtime_model_override = nil
        @runtime_thinking_override = nil
        @runtime_effort_override = nil

        reload_models!

        if defined?(Rgr::Logger) && Rgr.respond_to?(:logger)
          Rgr.logger.configure(
            rgr_dir: @rgr_dir,
            level: @log_level,
            max_size_mb: @log_max_size_mb,
            keep_files: @log_keep_files,
            stderr: @log_stderr
          )
        end
        Rgr::OAuth.rgr_dir = @rgr_dir if defined?(Rgr::OAuth)
      end

      def configured?
        return true if @api_key_env.nil? || @api_key_env.empty?
        !@api_key.empty?
      end

      def files_api?
        !!@files_api
      end

      def vision?
        !!@vision
      end

      def supports_thinking?
        !!@supports_thinking
      end

      def display_name
        (@model_alias && !@model_alias.empty?) ? @model_alias : @model
      end

      def effective_effort
        return "off" unless @supports_thinking
        return "off" if @thinking == "disabled" || @reasoning_effort == "none"
        @reasoning_effort || "high"
      end

      # Immutable per-session / per-turn resolved model snapshot so concurrent sessions
      # can run different providers, models, and thinking levels without interfering.
      class ModelView
        attr_reader :provider, :model, :model_alias, :active_model_key, :base_url,
                    :api_key, :api_key_env, :context_window, :max_tokens, :temperature,
                    :thinking, :reasoning_effort, :reserve_tokens, :max_tool_rounds

        def initialize(
          provider:, model:, model_alias:, active_model_key:, base_url:,
          api_key:, api_key_env:, vision:, supports_thinking:, files_api:,
          context_window:, max_tokens:, temperature:, thinking:,
          reasoning_effort:, reserve_tokens:, max_tool_rounds:
        )
          @provider = provider
          @model = model
          @model_alias = model_alias
          @active_model_key = active_model_key
          @base_url = base_url
          @api_key = api_key
          @api_key_env = api_key_env
          @vision = !!vision
          @supports_thinking = !!supports_thinking
          @files_api = !!files_api
          @context_window = context_window
          @max_tokens = max_tokens
          @temperature = temperature
          @thinking = thinking
          @reasoning_effort = reasoning_effort
          @reserve_tokens = reserve_tokens
          @max_tool_rounds = max_tool_rounds
        end

        def configured?
          @api_key_env.to_s.empty? || !@api_key.to_s.empty?
        end

        def vision?
          @vision
        end

        def supports_thinking?
          @supports_thinking
        end

        def files_api?
          @files_api
        end

        def display_name
          (@model_alias && !@model_alias.empty?) ? @model_alias : @model
        end

        def effective_effort
          return "off" unless @supports_thinking
          return "off" if @thinking == "disabled" || @reasoning_effort == "none"
          @reasoning_effort || "high"
        end
      end

      def self.normalize_effort(level)
        v = level.to_s.strip.downcase
        case v
        when "low", "high", "max"
          ["enabled", v]
        when "off", "none", "disabled"
          ["disabled", "none"]
        when "default", "auto"
          [nil, nil]
        else
          raise ArgumentError, "invalid effort `#{level}` (expected: low, high, max, off, default)"
        end
      end

      def set_effort!(level)
        @thinking, @reasoning_effort = self.class.normalize_effort(level)
        @runtime_thinking_override = @thinking
        @runtime_effort_override = @reasoning_effort
        effective_effort
      end

      def cycle_effort!
        return "off" unless @supports_thinking
        order = %w[high low max off]
        idx = order.index(effective_effort) || 0
        next_level = order[(idx + 1) % order.length]
        set_effort!(next_level)
      end

      def resolve_model_key(selector)
        sel = selector.to_s.strip
        raise ArgumentError, "model selector cannot be empty" if sel.empty?
        pid, mid = resolve_selector(sel)
        "#{pid}/#{mid}"
      end

      # Build an immutable per-session / per-turn config view. Falls back to the
      # global active model / effort when `model_key` or `effort` is nil or stale.
      def for_session(model_key: nil, effort: nil)
        target_sel = model_key.to_s.strip
        use_global_model = target_sel.empty? || target_sel == @active_model_key

        if use_global_model
          pid = @provider
          mid = @model
          m_alias = @model_alias
          active_key = @active_model_key
          base = @base_url
          key_env = @api_key_env
          key_val = @api_key
          vis = @vision
          thk_cap = @supports_thinking
          files = @files_api
          ctx = @context_window
          max_tok = @max_tokens
          res_tok = @reserve_tokens
        else
          pid, mid = resolve_selector(target_sel, fallback: true)
          prov = @providers[pid] || @providers[DEFAULT_PROVIDER]
          model_spec = (prov["models"] || []).find { |m| m["id"] == mid } || {}
          al = model_spec["alias"].to_s.strip
          m_alias = al.empty? ? nil : al
          active_key = "#{pid}/#{mid}"
          base = prov["base_url"].to_s
          if pid == DEFAULT_PROVIDER
            legacy_url = resolve_raw(["DEEPSEEK_BASE_URL"], "model", "base_url")
            base = self.class.normalize_base_url(legacy_url) if legacy_url && !legacy_url.to_s.strip.empty?
          end
          base = DEFAULT_BASE_URL if base.empty?
          key_env = prov["api_key_env"].to_s
          key_val = key_env.empty? ? "" : resolve_secret(key_env)
          vis = model_spec.key?("vision") ? !!model_spec["vision"] : (pid == DEFAULT_PROVIDER)
          thk_cap = model_spec.key?("thinking") ? !!model_spec["thinking"] : true
          files = !!prov["files_api"]
          ctx = model_spec["context_window"].to_i
          ctx = (base.downcase.include?("api.deepseek.com") ? DEFAULT_CONTEXT_WINDOW : 131_072) if ctx <= 0
          max_tok = model_spec["max_tokens"].to_i
          max_tok = (base.downcase.include?("api.deepseek.com") ? DEFAULT_MAX_TOKENS : 16_384) if max_tok <= 0
          raw_res = @explicit_reserve_tokens.nil? ? (ctx * 15 / 100) : @explicit_reserve_tokens.to_i
          res_tok = self.class.clamp_reserve_tokens(raw_res, ctx)
        end

        eff_str = effort.to_s.strip
        if eff_str.empty?
          thk_val = @thinking
          eff_val = @reasoning_effort
        else
          thk_val, eff_val = self.class.normalize_effort(eff_str)
        end

        ModelView.new(
          provider: pid,
          model: mid,
          model_alias: m_alias,
          active_model_key: active_key,
          base_url: base,
          api_key: key_val,
          api_key_env: key_env,
          vision: vis,
          supports_thinking: thk_cap,
          files_api: files,
          context_window: ctx,
          max_tokens: max_tok,
          temperature: @temperature,
          thinking: thk_val,
          reasoning_effort: eff_val,
          reserve_tokens: res_tok,
          max_tool_rounds: @max_tool_rounds
        )
      end

      # Return flat list of all configured models across all providers for Web UI & `/model`.
      def available_models(active_key: nil)
        active_sel = active_key.to_s.strip
        active_sel = @active_model_key if active_sel.empty?
        items = []
        @providers.keys.sort.each do |pid|
          prov = @providers[pid]
          env_name = prov["api_key_env"].to_s
          prov_configured = env_name.empty? || !resolve_secret(env_name).empty?
          models = prov["models"].is_a?(Array) ? prov["models"] : []
          models.each do |m|
            mid = m["id"].to_s
            next if mid.empty?
            key = "#{pid}/#{mid}"
            al = m["alias"].to_s.strip
            items << {
              "key" => key,
              "provider" => pid,
              "id" => mid,
              "alias" => al,
              "display_name" => al.empty? ? mid : al,
              "base_url" => prov["base_url"].to_s,
              "api_key_env" => env_name,
              "files_api" => !!prov["files_api"],
              "context_window" => m["context_window"].to_i,
              "max_tokens" => m["max_tokens"].to_i,
              "vision" => !!m["vision"],
              "thinking" => !!m["thinking"],
              "source" => prov["source"].to_s,
              "configured" => prov_configured,
              "active" => (key == active_sel)
            }
          end
        end
        items
      end

      # Resolve an API key using the exact same precedence as `Config`
      # (`process ENV > Rgr::Secrets > project .env > global .env`).
      def resolve_api_key(env_name)
        resolve_secret(env_name)
      end

      # Switch active model at runtime (accepts `"provider/model_id"` or `"model_id"`).
      # `persist_scope:` accepts `:auto` (updates project TOML if project already overrides `[model].active`,
      # otherwise global TOML), `:global`, `:project`, or `nil` (in-memory only).
      def select_model!(selector, persist_scope: nil)
        sel = selector.to_s.strip
        raise ArgumentError, "model selector cannot be empty" if sel.empty?

        pid, mid = resolve_selector(sel)
        @runtime_model_override = "#{pid}/#{mid}"
        apply_active_model!(pid, mid, allow_legacy_env: false)

        if persist_scope
          effective_scope =
            if persist_scope.to_s == "auto"
              toml_lookup(@project_toml, "model", "active") ? :project : :global
            else
              persist_scope
            end
          path = target_config_path(effective_scope)
          existing = Rgr::Agent.load_toml(path)
          model_sec = existing["model"].is_a?(Hash) ? existing["model"].dup : {}
          model_sec["active"] = @active_model_key
          Rgr::Agent.save_toml_sections(path, { "model" => model_sec })
          reload_toml_files!
        end

        @active_model_key
      end

      # Create or update a provider in global (`~/.config/rgr/config.toml`) or project (`.rgr/config.toml`).
      # Never writes plaintext API keys to TOML; when `api_key_value` is given, encrypts it via `Rgr::Secrets`.
      def upsert_provider!(
        id:,
        base_url:,
        api_key_env: "",
        api_key_value: nil,
        files_api: false,
        models: [],
        scope: :global,
        activate_model: nil
      )
        pid = id.to_s.strip
        unless self.class.valid_provider_id?(pid)
          raise ArgumentError, "invalid provider id `#{pid}` (use letters, digits, `-`, `_`)"
        end

        norm_url = self.class.normalize_base_url(base_url)
        raise ArgumentError, "base_url must start with http:// or https://" unless norm_url =~ %r{\Ahttps?://}i

        env_name = api_key_env.to_s.strip
        unless self.class.valid_env_name?(env_name)
          raise ArgumentError, "invalid api_key_env `#{env_name}` (use letters, digits, `_`, starting with a letter or `_`)"
        end
        secret_val = api_key_value.to_s.strip
        if !secret_val.empty?
          env_name = "#{pid.upcase.gsub(/[^A-Z0-9]/, '_')}_API_KEY" if env_name.empty?
          env_name = "PROVIDER_#{env_name}" unless env_name =~ /\A[A-Za-z_]/
          secret_dir = target_rgr_dir(scope)
          if defined?(Rgr::Secrets)
            Rgr::Secrets.set(env_name, secret_val, rgr_dir: secret_dir)
          else
            raise "Rgr::Secrets unavailable; set #{env_name} in your environment"
          end
        end

        clean_models = normalize_model_list(models, default_max_tokens: 16_384, default_ctx: 131_072)
        raise ArgumentError, "at least one model id is required" if clean_models.empty?

        path = target_config_path(scope)
        existing = Rgr::Agent.load_toml(path)
        provs = existing["providers"].is_a?(Hash) ? existing["providers"].dup : {}
        provs[pid] = {
          "base_url" => norm_url,
          "api_key_env" => env_name,
          "files_api" => !!files_api,
          "models" => clean_models
        }

        patch = { "providers" => provs }
        if activate_model && !activate_model.to_s.strip.empty?
          target_mid = activate_model.to_s.strip
          model_sec = existing["model"].is_a?(Hash) ? existing["model"].dup : {}
          model_sec["active"] = "#{pid}/#{target_mid}"
          patch["model"] = model_sec
          @runtime_model_override = "#{pid}/#{target_mid}"
        end

        Rgr::Agent.save_toml_sections(path, patch)
        reload_models!
        @providers[pid]
      end

      def delete_provider!(id, scope: :global)
        pid = id.to_s.strip
        path = target_config_path(scope)
        existing = Rgr::Agent.load_toml(path)
        provs = existing["providers"].is_a?(Hash) ? existing["providers"].dup : {}
        return false unless provs.key?(pid)

        provs.delete(pid)
        patch = { "providers" => provs.empty? ? nil : provs }
        if existing["model"].is_a?(Hash) && existing["model"]["active"].to_s.start_with?("#{pid}/")
          model_sec = existing["model"].dup
          model_sec.delete("active")
          patch["model"] = model_sec.empty? ? nil : model_sec
          @runtime_model_override = nil
        elsif @runtime_model_override.to_s.start_with?("#{pid}/")
          @runtime_model_override = nil
        end

        Rgr::Agent.save_toml_sections(path, patch)
        reload_models!
        true
      end

      def reload_models!
        reload_toml_files!
        @providers = load_merged_providers

        selector = @runtime_model_override
        allow_legacy = selector.nil?
        if selector.nil?
          env_active = resolve_env_only(["RGR_MODEL"])
          if !env_active.empty?
            selector = env_active
            allow_legacy = false
          else
            toml_active = toml_lookup(@project_toml, "model", "active") || toml_lookup(@global_toml, "model", "active")
            if toml_active && !toml_active.to_s.strip.empty?
              selector = toml_active.to_s.strip
            else
              legacy_name = resolve_str(["DEEPSEEK_MODEL"], "model", "name", DEFAULT_MODEL)
              selector = "#{DEFAULT_PROVIDER}/#{legacy_name}"
            end
          end
        end

        pid, mid = resolve_selector(selector, fallback: true)
        apply_active_model!(pid, mid, allow_legacy_env: allow_legacy)
      end

      def target_config_path(scope)
        case scope.to_s.downcase
        when "project", "local"
          @config_path || Rgr::Agent.config_file
        else
          @global_config_path || Rgr::Agent.global_config_file || @config_path || Rgr::Agent.config_file
        end
      end

      def target_rgr_dir(scope)
        case scope.to_s.downcase
        when "project", "local"
          @rgr_dir
        else
          @global_dir || @rgr_dir
        end
      end

      private

      def reload_toml_files!
        @project_toml = Rgr::Agent.load_toml(@config_path)
        @global_toml = Rgr::Agent.load_toml(@global_config_path)
      end

      def load_merged_providers
        merged = {}
        BUILTIN_PROVIDERS.each do |pid, spec|
          merged[pid] = normalize_provider_spec(pid, spec, source: "builtin")
        end
        [
          [@global_toml, "global"],
          [@project_toml, "project"]
        ].each do |tree, src|
          next unless tree.is_a?(Hash) && tree["providers"].is_a?(Hash)
          tree["providers"].each do |pid, spec|
            next unless spec.is_a?(Hash)
            merged[pid.to_s] = normalize_provider_spec(pid.to_s, spec, source: src)
          end
        end
        merged
      end

      def normalize_provider_spec(pid, spec, source:)
        url = self.class.normalize_base_url(spec["base_url"] || (pid == DEFAULT_PROVIDER ? DEFAULT_BASE_URL : ""))
        env_name = spec.key?("api_key_env") ? spec["api_key_env"].to_s.strip : (pid == DEFAULT_PROVIDER ? "DEEPSEEK_API_KEY" : "")
        default_files = url.downcase.include?("api.deepseek.com")
        files = spec.key?("files_api") ? !!spec["files_api"] : default_files
        default_ctx = url.downcase.include?("api.deepseek.com") ? DEFAULT_CONTEXT_WINDOW : 131_072
        default_max = url.downcase.include?("api.deepseek.com") ? DEFAULT_MAX_TOKENS : 16_384
        models = normalize_model_list(spec["models"], default_max_tokens: default_max, default_ctx: default_ctx)
        {
          "id" => pid,
          "base_url" => url,
          "api_key_env" => env_name,
          "files_api" => files,
          "models" => models,
          "source" => source
        }
      end

      def normalize_model_list(raw_models, default_max_tokens:, default_ctx:)
        list = raw_models.is_a?(Array) ? raw_models : []
        seen = {}
        out = []
        list.each do |entry|
          if entry.is_a?(String)
            mid = entry.strip
            next if mid.empty? || seen[mid]
            seen[mid] = true
            out << {
              "id" => mid,
              "context_window" => default_ctx,
              "max_tokens" => default_max_tokens,
              "vision" => false,
              "thinking" => true
            }
          elsif entry.is_a?(Hash)
            mid = (entry["id"] || entry[:id] || "").to_s.strip
            next if mid.empty? || seen[mid]
            seen[mid] = true
            ctx = (entry["context_window"] || entry[:context_window] || default_ctx).to_i
            ctx = default_ctx if ctx <= 0
            max_tok = (entry["max_tokens"] || entry[:max_tokens] || default_max_tokens).to_i
            max_tok = default_max_tokens if max_tok <= 0
            vis = entry.key?("vision") ? !!entry["vision"] : (entry.key?(:vision) ? !!entry[:vision] : false)
            thk = entry.key?("thinking") ? !!entry["thinking"] : (entry.key?(:thinking) ? !!entry[:thinking] : true)
            al = (entry["alias"] || entry[:alias] || "").to_s.strip
            item = {
              "id" => mid,
              "context_window" => ctx,
              "max_tokens" => max_tok,
              "vision" => vis,
              "thinking" => thk
            }
            item["alias"] = al unless al.empty?
            out << item
          end
        end
        out
      end

      def resolve_selector(sel, fallback: false)
        if sel.include?("/")
          pid, mid = sel.split("/", 2)
          pid = pid.to_s.strip
          mid = mid.to_s.strip
          if @providers.key?(pid) && !mid.empty?
            return [pid, mid]
          end
        else
          # Match by exact model id or alias across providers (prefer current provider if present)
          if @provider && @providers[@provider]
            matched = @providers[@provider]["models"].find { |m| m["id"] == sel || (!m["alias"].to_s.empty? && m["alias"].to_s.casecmp?(sel)) }
            return [@provider, matched["id"]] if matched
          end
          @providers.each do |pid, prov|
            matched = prov["models"].find { |m| m["id"] == sel || (!m["alias"].to_s.empty? && m["alias"].to_s.casecmp?(sel)) }
            return [pid, matched["id"]] if matched
          end
          return [@provider || DEFAULT_PROVIDER, sel] if fallback
        end

        return [DEFAULT_PROVIDER, DEFAULT_MODEL] if fallback
        raise ArgumentError, "unknown model `#{sel}` (available: #{available_models.map { |m| m['key'] }.join(', ')})"
      end

      def apply_active_model!(pid, mid, allow_legacy_env: true)
        prov = @providers[pid] || @providers[DEFAULT_PROVIDER]
        model_spec = (prov["models"] || []).find { |m| m["id"] == mid } || {}

        @provider = pid
        @model = mid
        al = model_spec["alias"].to_s.strip
        @model_alias = al.empty? ? nil : al
        @active_model_key = "#{pid}/#{mid}"

        base = prov["base_url"].to_s
        if allow_legacy_env && pid == DEFAULT_PROVIDER
          legacy_url = resolve_raw(["DEEPSEEK_BASE_URL"], "model", "base_url")
          base = self.class.normalize_base_url(legacy_url) if legacy_url && !legacy_url.to_s.strip.empty?
        end
        @base_url = base.empty? ? DEFAULT_BASE_URL : base

        @api_key_env = prov["api_key_env"].to_s
        @api_key = @api_key_env.empty? ? "" : resolve_secret(@api_key_env)

        @vision = model_spec.key?("vision") ? !!model_spec["vision"] : (pid == DEFAULT_PROVIDER)
        @supports_thinking = model_spec.key?("thinking") ? !!model_spec["thinking"] : true

        default_files =
          if allow_legacy_env && pid == DEFAULT_PROVIDER
            @base_url.downcase.include?("api.deepseek.com")
          else
            !!prov["files_api"]
          end
        @files_api =
          if allow_legacy_env
            resolve_bool(["DEEPSEEK_FILES_API", "LLM_FILES_API"], "model", "files_api", default_files)
          else
            default_files
          end

        default_ctx = model_spec["context_window"].to_i
        default_ctx = (@base_url.downcase.include?("api.deepseek.com") ? DEFAULT_CONTEXT_WINDOW : 131_072) if default_ctx <= 0
        @context_window =
          if allow_legacy_env
            resolve_int(["DEEPSEEK_CONTEXT_WINDOW", "LLM_CONTEXT_WINDOW"], "model", "context_window", default_ctx)
          else
            default_ctx
          end

        default_max = model_spec["max_tokens"].to_i
        default_max = (@base_url.downcase.include?("api.deepseek.com") ? DEFAULT_MAX_TOKENS : 16_384) if default_max <= 0
        @max_tokens =
          if allow_legacy_env
            resolve_int(["DEEPSEEK_MAX_TOKENS", "LLM_MAX_TOKENS"], "model", "max_tokens", default_max)
          else
            default_max
          end

        temp = resolve_raw(["DEEPSEEK_TEMPERATURE", "LLM_TEMPERATURE"], "model", "temperature")
        @temperature = temp.nil? || temp.to_s.strip.empty? ? nil : temp.to_f

        if @runtime_thinking_override || @runtime_effort_override
          @thinking = @runtime_thinking_override
          @reasoning_effort = @runtime_effort_override
        else
          thinking = resolve_str(["DEEPSEEK_THINKING"], "model", "thinking", "").downcase
          @thinking = thinking.empty? ? nil : thinking
          effort = resolve_str(["DEEPSEEK_REASONING_EFFORT"], "model", "reasoning_effort", "").downcase
          @reasoning_effort = effort.empty? ? nil : effort
        end

        raw_reserve =
          if @explicit_reserve_tokens.nil?
            (@context_window * DEFAULT_RESERVE_RATIO).to_i
          else
            @explicit_reserve_tokens.to_i
          end
        @reserve_tokens = self.class.clamp_reserve_tokens(raw_reserve, @context_window)
        @compact_tokens = [@context_window - @reserve_tokens, 1024].max
        @compact_ratio = @context_window > 0 ? (@compact_tokens.to_f / @context_window).round(4) : 0.85
      end

      def resolve_secret(name)
        return "" if name.nil? || name.to_s.strip.empty?
        v = Dotenv.process_env(name)
        return v unless v.empty?
        if defined?(Rgr::Secrets)
          s = Rgr::Secrets.get(name, nil, rgr_dir: @rgr_dir)
          return s.to_s.strip unless s.nil? || s.to_s.strip.empty?
        end
        v = (@project_env[name] || "").strip
        return v unless v.empty?
        (@global_env[name] || "").strip
      end

      def resolve_env_only(env_names)
        env_names.each do |name|
          v = Dotenv.process_env(name)
          return v unless v.empty?
        end
        env_names.each do |name|
          v = (@project_env[name] || "").strip
          return v unless v.empty?
        end
        env_names.each do |name|
          v = (@global_env[name] || "").strip
          return v unless v.empty?
        end
        ""
      end

      def toml_lookup(tree, section, key)
        return nil unless tree.is_a?(Hash)
        sec = tree[section]
        return nil unless sec.is_a?(Hash)
        return nil unless sec.key?(key)
        val = sec[key]
        return nil if val.nil?
        return nil if val.is_a?(String) && val.strip.empty?
        val
      end

      def resolve_raw(env_names, section, key)
        env_names.each do |name|
          v = Dotenv.process_env(name)
          return v unless v.empty?
        end
        env_names.each do |name|
          v = (@project_env[name] || "").strip
          return v unless v.empty?
        end
        v = toml_lookup(@project_toml, section, key)
        return v unless v.nil?
        env_names.each do |name|
          v = (@global_env[name] || "").strip
          return v unless v.empty?
        end
        toml_lookup(@global_toml, section, key)
      end

      def resolve_str(env_names, section, key, fallback = "")
        v = resolve_raw(env_names, section, key)
        return fallback if v.nil?
        s = v.to_s.strip
        s.empty? ? fallback : s
      end

      def resolve_int(env_names, section, key, fallback)
        v = resolve_raw(env_names, section, key)
        return fallback if v.nil?
        return v if v.is_a?(Integer)
        s = v.to_s.strip
        s.empty? ? fallback : s.to_i
      end

      def resolve_bool(env_names, section, key, fallback)
        v = resolve_raw(env_names, section, key)
        return fallback if v.nil?
        return v if v == true || v == false
        s = v.to_s.strip.downcase
        return fallback if s.empty?
        !%w[0 false no off].include?(s)
      end
    end
  end
end
