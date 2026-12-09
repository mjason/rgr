# frozen_string_literal: true
#
# Standard Ruby host helpers for `rgr`:
# - `Rgr::EvalError` / `with_eval_guard`
# - `Rgr.capture_output`
# - `Rgr::Docs` (in-memory RBS docs & search + optional disk export)
# - `Rgr::Host` (context-preserving VM reboot)
# - `Kernel#require`, `Kernel#require_relative`, `Kernel#load`

$LOAD_PATH = ["."] unless defined?($LOAD_PATH) && $LOAD_PATH
$LOADED_FEATURES = [] unless defined?($LOADED_FEATURES) && $LOADED_FEATURES

module Rgr
  class EvalError < StandardError; end
  class EvalTimeoutError < EvalError; end
  class EvalStepLimitError < EvalError; end

  # Execute a block under a bytecode-level instruction/time guard to prevent
  # runaway pure-Ruby loops (e.g. `while true; end`) from freezing the VM.
  def self.with_eval_guard(timeout_ms: nil, max_steps: nil)
    raise ArgumentError, "with_eval_guard requires a block" unless block_given?
    Rgr::Native.arm_eval_guard(timeout_ms, max_steps)
    begin
      yield
    ensure
      Rgr::Native.disarm_eval_guard
    end
  end

  # ---------- Output Capture (for `code_eval` & TUI safety) ----------

  module OutputCapture
    @stack = []

    class << self
      def active?
        !@stack.empty?
      end

      def write(str)
        buf = @stack.last
        buf << str.to_s if buf
        nil
      end

      def capture
        buf = +""
        @stack.push(buf)
        begin
          result = yield
          [result, buf]
        ensure
          @stack.pop
        end
      end
    end
  end

  # Capture `puts` / `print` / `p` output inside the block and return `[value, captured_string]`.
  def self.capture_output(&block)
    raise ArgumentError, "capture_output requires a block" unless block
    OutputCapture.capture(&block)
  end

  # ---------- In-Memory RBS Documentation Registry ----------

  module Docs
    class << self
      def register(name, rbs_text)
        REGISTRY[name.to_s] = rbs_text.to_s
        nil
      end

      def list
        REGISTRY.keys.sort
      end

      def read(name)
        REGISTRY[name.to_s]
      end

      # Search all registered RBS docs by String (case-insensitive) or Regexp.
      # Returns an Array of `{ name:, line:, text: }` Hashes.
      def search(query)
        matcher = query.is_a?(Regexp) ? query : Regexp.new(Regexp.escape(query.to_s), Regexp::IGNORECASE)
        matches = []
        list.each do |name|
          content = REGISTRY[name]
          line_no = 0
          content.each_line do |line|
            line_no += 1
            if matcher =~ line
              matches << { name: name, line: line_no, text: line.rstrip }
            end
          end
        end
        matches
      end

      # Optionally materialize all embedded `.rbs` files into a directory on disk.
      def export_to(dir)
        target_dir = dir.to_s.sub(%r{/+\z}, "")
        Rgr::Native.mkdir_p(target_dir)
        written = []
        list.each do |name|
          path = "#{target_dir}/#{name}.rbs"
          ::File.open(path, "w") { |f| f.write(REGISTRY[name]) }
          written << path
        end
        written
      end
    end
  end

  # ---------- Host Supervisor Reboot Contract ----------

  module Host
    # Internal unwind signal caught by the outer Rust supervisor to trigger a
    # clean VM reboot with preserved state.
    class RebootSignal < Exception; end

    class << self
      # Request a clean VM reboot while preserving `state` (JSON-serializable)
      # and optionally switching the entry script.
      def reboot!(entry: nil, state: nil)
        Rgr::Native.host_request_reboot(entry ? entry.to_s : nil, state)
        raise RebootSignal, "host reboot requested"
      end

      # State snapshot preserved from the previous VM boot (`nil` on cold boot).
      def restored_state
        Rgr::Native.host_restored_state
      end

      # Number of VM boots in the current Rust host process (starts at 1).
      def boot_count
        Rgr::Native.host_boot_count
      end

      # If the previous rebooted script crashed on startup and the supervisor
      # rolled back, returns `{ entry:, error:, backtrace: }`; otherwise `nil`.
      def last_boot_error
        Rgr::Native.host_last_boot_error
      end
    end
  end

  # ---------- Ruby Script Loader (`require` / `require_relative` / `load`) ----------

  module Loader
    BUILTIN_FEATURES = {
      "json" => true,
      "http" => true,
      "fileutils" => true,
      "pathname" => true,
      "base64" => true,
      "digest" => true,
      "digest/sha2" => true,
      "digest/sha1" => true,
      "digest/md5" => true,
      "securerandom" => true,
      "shellwords" => true,
      "uri" => true,
      "strscan" => true,
      "benchmark" => true,
      "time" => true,
      "set" => true,
      "socket" => true,
    }

    @file_stack = []

    class << self
      def current_dir
        cur = @file_stack.last
        return "." unless cur
        idx = cur.rindex("/")
        idx ? (idx == 0 ? "/" : cur[0, idx]) : "."
      end

      def load_file(path)
        resolved = resolve_path(path, search_load_path: true)
        raise LoadError, "cannot load such file -- #{path}" unless resolved
        eval_with_stack(resolved)
        true
      end

      def require_file(feature)
        key = feature.to_s.sub(/\.rb\z/, "")
        return false if BUILTIN_FEATURES[key]

        resolved = resolve_path(feature, search_load_path: true)
        raise LoadError, "cannot load such file -- #{feature}" unless resolved
        return false if $LOADED_FEATURES.include?(resolved)
        $LOADED_FEATURES << resolved
        begin
          eval_with_stack(resolved)
        rescue Exception => e
          $LOADED_FEATURES.delete(resolved)
          raise e
        end
        true
      end

      def caller_file(frames)
        return nil unless frames && !frames.empty?
        frame = frames.first.to_s
        path = frame.sub(/:\d+(?::in .*)?\z/, "")
        return nil if path.empty? || path == "-e" || path == "-" ||
                      path.start_with?("(") || path.start_with?("<")
        path
      end

      def require_relative_file(relative_path, caller_path: nil)
        base =
          if caller_path
            File.dirname(File.expand_path(caller_path))
          else
            current_dir
          end
        rel = relative_path.to_s
        joined = rel.start_with?("/") ? rel : "#{base}/#{rel}"
        resolved = resolve_path(joined, search_load_path: false)
        raise LoadError, "cannot load such file -- #{relative_path} (from #{base})" unless resolved
        return false if $LOADED_FEATURES.include?(resolved)
        $LOADED_FEATURES << resolved
        begin
          eval_with_stack(resolved)
        rescue Exception => e
          $LOADED_FEATURES.delete(resolved)
          raise e
        end
        true
      end

      private

      def eval_with_stack(canon_path)
        @file_stack.push(canon_path)
        begin
          Rgr::Native.eval_file(canon_path)
        ensure
          @file_stack.pop
        end
      end

      def resolve_path(name, search_load_path:)
        s = name.to_s
        candidates = s.end_with?(".rb") ? [s] : [s, "#{s}.rb"]

        if s.start_with?("/") || s.start_with?("./") || s.start_with?("../") || !search_load_path
          candidates.each do |c|
            canon = Rgr::Native.canonical_path(c)
            return canon if canon
          end
          return nil
        end

        $LOAD_PATH.each do |dir|
          base = dir.to_s.sub(%r{/+\z}, "")
          candidates.each do |c|
            canon = Rgr::Native.canonical_path("#{base}/#{c}")
            return canon if canon
          end
        end
        nil
      end
    end
  end
end

class LoadError < ScriptError; end unless defined?(LoadError)

module Kernel
  alias __rgr_orig_puts puts
  alias __rgr_orig_print print
  alias __rgr_orig_p p

  def puts(*args)
    if Rgr::OutputCapture.active?
      if args.empty?
        Rgr::OutputCapture.write("\n")
      else
        args.each do |arg|
          s = arg.to_s
          Rgr::OutputCapture.write(s)
          Rgr::OutputCapture.write("\n") unless s.end_with?("\n")
        end
      end
      nil
    else
      __rgr_orig_puts(*args)
    end
  end

  def print(*args)
    if Rgr::OutputCapture.active?
      args.each { |arg| Rgr::OutputCapture.write(arg.to_s) }
      nil
    else
      __rgr_orig_print(*args)
    end
  end

  def p(*args)
    if Rgr::OutputCapture.active?
      args.each { |arg| Rgr::OutputCapture.write("#{arg.inspect}\n") }
      args.size <= 1 ? args.first : args
    else
      __rgr_orig_p(*args)
    end
  end

  def require(feature)
    Rgr::Loader.require_file(feature)
  end

  def require_relative(relative_path)
    caller_path = Rgr::Loader.caller_file(caller(1, 1))
    Rgr::Loader.require_relative_file(relative_path, caller_path: caller_path)
  end

  def load(path)
    Rgr::Loader.load_file(path)
  end

  def __dir__
    path = Rgr::Loader.caller_file(caller(1, 1))
    return nil unless path
    File.dirname(File.expand_path(path))
  end
end
