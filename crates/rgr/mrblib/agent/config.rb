# frozen_string_literal: true
#
# Core paths, patch loader, `.env` loader, and DeepSeek configuration for `Rgr::Agent`.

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

    # DeepSeek V4 & runtime configuration.
    # Precedence (highest -> lowest):
    #   process ENV > .rgr/.env > .rgr/config.toml > ~/.config/rgr/.env > ~/.config/rgr/config.toml > defaults
    class Config
      DEFAULT_BASE_URL           = "https://api.deepseek.com"
      DEFAULT_MODEL              = "deepseek-flash"
      DEFAULT_CONTEXT_WINDOW     = 1_000_000 # DeepSeek-V4 Flash & Pro 1M context window
      DEFAULT_MAX_TOKENS         = 65_536    # DeepSeek-V4 output budget (thinking + content)
      DEFAULT_RESERVE_TOKENS     = 150_000   # pi-style reserve headroom -> 85% (850K) trigger on 1M ctx
      DEFAULT_KEEP_RECENT_TOKENS = 20_000    # pi-style verbatim recent tail preserved during compaction
      DEFAULT_AUTO_COMPACT       = true

      attr_reader :api_key, :base_url, :model, :max_tokens, :temperature,
                  :thinking, :reasoning_effort, :files_api,
                  :context_window, :auto_compact, :reserve_tokens, :keep_recent_tokens,
                  :compact_tokens, :compact_ratio,
                  :max_tool_rounds, :eval_timeout_ms,
                  :memory_retention_days,
                  :log_level, :log_max_size_mb, :log_keep_files, :log_stderr

      def self.clamp_reserve_tokens(raw_reserve, context_window)
        ctx = context_window.to_i
        raw = raw_reserve.to_i
        return [raw, 0].max if ctx < 4096
        max_reserve = (ctx * 0.30).to_i
        [[raw, 1024].max, max_reserve].min
      end

      def initialize(
        env_path: Rgr::Agent.env_file,
        config_path: Rgr::Agent.config_file,
        global_env_path: Rgr::Agent.global_env_file,
        global_config_path: Rgr::Agent.global_config_file
      )
        @rgr_dir = config_path ? File.dirname(config_path) : Rgr::Agent.rgr_dir
        @project_env = Dotenv.parse(env_path)
        @global_env = Dotenv.parse(global_env_path)
        Dotenv.apply_to_env(@project_env)
        Dotenv.apply_to_env(@global_env)

        @project_toml = Rgr::Agent.load_toml(config_path)
        @global_toml = Rgr::Agent.load_toml(global_config_path)

        @api_key = resolve_secret("DEEPSEEK_API_KEY")
        @base_url = resolve_str(["DEEPSEEK_BASE_URL"], "model", "base_url", DEFAULT_BASE_URL).sub(%r{/+\z}, "")
        @model = resolve_str(["DEEPSEEK_MODEL"], "model", "name", DEFAULT_MODEL)

        thinking = resolve_str(["DEEPSEEK_THINKING"], "model", "thinking", "").downcase
        @thinking = thinking.empty? ? nil : thinking
        effort = resolve_str(["DEEPSEEK_REASONING_EFFORT"], "model", "reasoning_effort", "").downcase
        @reasoning_effort = effort.empty? ? nil : effort

        @max_tokens = resolve_int(["DEEPSEEK_MAX_TOKENS", "LLM_MAX_TOKENS"], "model", "max_tokens", DEFAULT_MAX_TOKENS)
        temp = resolve_raw(["DEEPSEEK_TEMPERATURE", "LLM_TEMPERATURE"], "model", "temperature")
        @temperature = temp.nil? || temp.to_s.strip.empty? ? nil : temp.to_f
        default_files_api = @base_url.downcase.include?("api.deepseek.com")
        @files_api = resolve_bool(["DEEPSEEK_FILES_API", "LLM_FILES_API"], "model", "files_api", default_files_api)

        @context_window = resolve_int(["DEEPSEEK_CONTEXT_WINDOW", "LLM_CONTEXT_WINDOW"], "model", "context_window", DEFAULT_CONTEXT_WINDOW)
        @auto_compact = resolve_bool(["RGR_AUTO_COMPACT"], "memory", "auto_compact", DEFAULT_AUTO_COMPACT)

        raw_reserve = resolve_int(["RGR_RESERVE_TOKENS"], "memory", "reserve_tokens", DEFAULT_RESERVE_TOKENS)
        @reserve_tokens = self.class.clamp_reserve_tokens(raw_reserve, @context_window)
        @compact_tokens = [@context_window - @reserve_tokens, 1024].max
        @compact_ratio = @context_window > 0 ? (@compact_tokens.to_f / @context_window).round(4) : 0.85

        @keep_recent_tokens = [resolve_int(["RGR_KEEP_RECENT_TOKENS"], "memory", "keep_recent_tokens", DEFAULT_KEEP_RECENT_TOKENS), 512].max
        @max_tool_rounds = resolve_int(["RGR_MAX_TOOL_ROUNDS"], "runtime", "max_tool_rounds", 0) # 0 = unlimited
        @eval_timeout_ms = resolve_int(["RGR_EVAL_TIMEOUT_MS"], "runtime", "eval_timeout_ms", 30_000)
        @memory_retention_days = resolve_int(["RGR_MEMORY_RETENTION_DAYS"], "memory", "retention_days", 3)

        @log_level = resolve_str(["RGR_LOG_LEVEL"], "log", "level", "info").downcase
        @log_max_size_mb = [resolve_int(["RGR_LOG_MAX_SIZE_MB"], "log", "max_size_mb", 10), 1].max
        @log_keep_files = [resolve_int(["RGR_LOG_KEEP_FILES"], "log", "keep_files", 5), 0].max
        @log_stderr = resolve_bool(["RGR_LOG_STDERR"], "log", "stderr", true)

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

      def provider
        "deepseek"
      end

      def configured?
        !@api_key.empty?
      end

      def files_api?
        !!@files_api
      end

      def effective_effort
        return "off" if @thinking == "disabled" || @reasoning_effort == "none"
        @reasoning_effort || "high"
      end

      def set_effort!(level)
        v = level.to_s.strip.downcase
        case v
        when "low", "high", "max"
          @thinking = "enabled"
          @reasoning_effort = v
        when "off", "none", "disabled"
          @thinking = "disabled"
          @reasoning_effort = nil
        when "default", "auto"
          @thinking = nil
          @reasoning_effort = nil
        else
          raise ArgumentError, "invalid effort `#{level}` (expected: low, high, max, off, default)"
        end
        effective_effort
      end

      def cycle_effort!
        order = %w[high low max off]
        idx = order.index(effective_effort) || 0
        next_level = order[(idx + 1) % order.length]
        set_effort!(next_level)
      end

      private

      def resolve_secret(name)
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
