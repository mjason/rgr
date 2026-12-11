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

    # Minimal `.env` loader (does not overwrite already-set ENV vars).
    module Dotenv
      def self.load(path)
        return {} unless File.exist?(path)

        loaded = {}
        File.readlines(path, chomp: true).each do |raw|
          line = raw.strip
          next if line.empty? || line.start_with?("#")
          line = line[7..-1].to_s.strip if line.start_with?("export ")
          idx = line.index("=")
          next unless idx && idx > 0

          key = line[0, idx].strip
          val = line[(idx + 1)..-1].to_s.strip
          if (val.start_with?('"') && val.end_with?('"')) || (val.start_with?("'") && val.end_with?("'"))
            val = val[1...-1].to_s
          elsif (hash_idx = val.index(" #"))
            val = val[0, hash_idx].rstrip
          end

          loaded[key] = val
          ENV[key] = val if ENV[key].nil? || ENV[key].empty?
        end
        loaded
      end
    end

    # DeepSeek V4 runtime configuration.
    class Config
      DEFAULT_BASE_URL = "https://api.deepseek.com"
      DEFAULT_MODEL = "deepseek-flash"
      DEFAULT_CONTEXT_WINDOW = 1_000_000 # DeepSeek-V4 Flash & Pro both have 1M context
      DEFAULT_MAX_TOKENS = 65_536        # DeepSeek-V4 supports up to 384K output

      attr_reader :api_key, :base_url, :model, :max_tokens, :temperature,
                  :thinking, :reasoning_effort,
                  :context_window, :compact_ratio, :compact_tokens,
                  :max_tool_rounds, :eval_timeout_ms,
                  :keep_recent_messages, :memory_retention_days

      def initialize(env_path: Rgr::Agent.env_file)
        Dotenv.load(env_path)

        @api_key = env_str("DEEPSEEK_API_KEY")
        @base_url = env_str("DEEPSEEK_BASE_URL", DEFAULT_BASE_URL).sub(%r{/+\z}, "")
        @model = env_str("DEEPSEEK_MODEL", DEFAULT_MODEL)

        thinking = env_str("DEEPSEEK_THINKING").downcase
        @thinking = thinking.empty? ? nil : thinking
        effort = env_str("DEEPSEEK_REASONING_EFFORT").downcase
        @reasoning_effort = effort.empty? ? nil : effort

        @max_tokens = env_int("DEEPSEEK_MAX_TOKENS", env_int("LLM_MAX_TOKENS", DEFAULT_MAX_TOKENS))
        temp = env_str("DEEPSEEK_TEMPERATURE", env_str("LLM_TEMPERATURE"))
        @temperature = temp.empty? ? nil : temp.to_f

        @context_window = env_int("DEEPSEEK_CONTEXT_WINDOW", env_int("LLM_CONTEXT_WINDOW", DEFAULT_CONTEXT_WINDOW))
        ratio_str = env_str("RGR_COMPACT_RATIO")
        @compact_ratio = ratio_str.empty? ? 0.65 : [[ratio_str.to_f, 0.1].max, 0.95].min
        @compact_tokens = env_int("RGR_COMPACT_TOKENS", (@context_window * @compact_ratio).to_i)

        @max_tool_rounds = env_int("RGR_MAX_TOOL_ROUNDS", 0) # 0 = unlimited
        @eval_timeout_ms = env_int("RGR_EVAL_TIMEOUT_MS", 30_000)
        @keep_recent_messages = env_int("RGR_KEEP_RECENT_MESSAGES", 6)
        @memory_retention_days = env_int("RGR_MEMORY_RETENTION_DAYS", 3)
      end

      def provider
        "deepseek"
      end

      def configured?
        !@api_key.empty?
      end

      private

      def env_str(name, fallback = "")
        v = (ENV[name] || "").strip
        v.empty? ? fallback : v
      end

      def env_int(name, fallback)
        s = env_str(name)
        s.empty? ? fallback : s.to_i
      end
    end
  end
end
