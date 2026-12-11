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
  class EvalCancelledError < EvalError; end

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

  # ---------- In-Memory Embedded Ruby Source Registry ----------

  module Source
    class << self
      def register(name, ruby_source)
        REGISTRY[name.to_s] = ruby_source.to_s
        nil
      end

      def list
        REGISTRY.keys.sort
      end

      # Return metadata `{ name:, lines:, bytes: }` for every built-in module.
      def summary
        list.map do |name|
          src = REGISTRY[name]
          { name: name, lines: src.lines.length, bytes: src.bytesize }
        end
      end

      # Read an embedded Ruby module's full source or a 1-based inclusive line slice.
      def read(name, start_line: nil, end_line: nil, numbered: false)
        src = REGISTRY[name.to_s]
        return nil unless src

        if start_line.nil? && end_line.nil? && !numbered
          return src
        end

        lines = src.lines
        total = lines.length
        s = start_line ? [start_line.to_i, 1].max : 1
        e = end_line ? [end_line.to_i, total].min : total
        return "" if s > e || s > total

        selected = lines[(s - 1)..(e - 1)] || []
        return selected.join unless numbered

        width = e.to_s.length
        out = +""
        selected.each_with_index do |line, idx|
          no = (s + idx).to_s.rjust(width)
          out << "#{no}: #{line}"
        end
        out
      end

      # Search all embedded Ruby sources by String (case-insensitive) or Regexp.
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

      # Locate a built-in class, module, or method definition and return its source.
      #
      # Examples:
      #   Rgr::Source.method_source("RgrAgent::Runtime#wire_default_ui")
      #   Rgr::Source.method_source("RgrAgent.build_system_prompt")
      #   Rgr::Source.method_source(RgrAgent::Memory, :compact!)
      #   Rgr::Source.method_source("RgrAgent::Memory")
      def method_source(target, method_name = nil)
        scope_name, meth, kind = parse_target(target, method_name)

        candidates = list
        if scope_name && scope_name.start_with?("RgrAgent")
          agent_first = candidates.select { |n| n.start_with?("agent/") }
          candidates = agent_first + (candidates - agent_first)
        end

        if meth
          candidates.each do |mod_name|
            hit = find_method_in_source(mod_name, REGISTRY[mod_name], scope_name, meth, kind)
            return hit if hit
          end
          nil
        elsif scope_name
          candidates.each do |mod_name|
            hit = find_scope_in_source(mod_name, REGISTRY[mod_name], scope_name)
            return hit if hit
          end
          nil
        else
          nil
        end
      end

      alias locate method_source

      # Optionally materialize all embedded `.rb` sources into a directory on disk.
      def export_to(dir)
        target_dir = dir.to_s.sub(%r{/+\z}, "")
        Rgr::Native.mkdir_p(target_dir)
        written = []
        list.each do |name|
          path = "#{target_dir}/#{name}.rb"
          parent = path.rindex("/") ? path[0, path.rindex("/")] : target_dir
          Rgr::Native.mkdir_p(parent)
          ::File.open(path, "w") { |f| f.write(REGISTRY[name]) }
          written << path
        end
        written
      end

      private

      def parse_target(target, method_name)
        if method_name
          scope = target ? target.to_s.sub(/\A::/, "") : nil
          m = method_name.to_s
          kind = nil
          if m.start_with?("#")
            kind = :instance
            m = m[1..-1]
          elsif m.start_with?(".")
            kind = :singleton
            m = m[1..-1]
          end
          return [scope, m, kind]
        end

        raw = target.to_s.strip.sub(/\A::/, "")
        if (idx = raw.index("#"))
          scope = raw[0, idx]
          [scope.empty? ? nil : scope, raw[(idx + 1)..-1], :instance]
        elsif (md = /\A([A-Z][\w:]*)\.([^\s]+)\z/.match(raw))
          [md[1], md[2], :singleton]
        elsif /\A[A-Z][\w:]*\z/.match(raw)
          [raw, nil, nil]
        else
          [nil, raw, nil]
        end
      end

      def leading_indent(line)
        m = /\A(\s*)/.match(line)
        m ? m[1].length : 0
      end

      def current_scope_name(stack)
        parts = []
        stack.each do |frame|
          parts << frame[:name] if frame[:name]
        end
        parts.join("::")
      end

      def in_singleton_block?(stack)
        stack.any? { |f| f[:singleton] }
      end

      def scope_matches?(stack, expected_scope)
        return true if expected_scope.nil? || expected_scope.empty?
        cur = current_scope_name(stack)
        cur == expected_scope || cur.end_with?("::#{expected_scope}")
      end

      def extract_indented_block(lines, start_idx, indent)
        first = lines[start_idx]
        # Single-line definition such as `def foo; 1; end` or `class Err < StandardError; end`
        if /\A\s*(?:def|class|module)\b.*\bend\s*(?:#.*)?\z/.match(first)
          return [start_idx + 1, start_idx + 1, first]
        end

        end_idx = start_idx
        i = start_idx + 1
        while i < lines.length
          line = lines[i]
          if leading_indent(line) == indent && /\A\s*end\b/.match(line)
            end_idx = i
            break
          end
          i += 1
        end
        [start_idx + 1, end_idx + 1, lines[start_idx..end_idx].join]
      end

      def find_method_in_source(mod_name, src, expected_scope, meth, kind)
        lines = src.lines
        stack = []
        escaped = Regexp.escape(meth)
        self_re = Regexp.new("\\A\\s*def\\s+self\\.#{escaped}(?:[\\s(;]|\\z)")
        plain_re = Regexp.new("\\A\\s*def\\s+#{escaped}(?:[\\s(;]|\\z)")

        lines.each_with_index do |line, idx|
          stripped = line.strip
          next if stripped.empty? || stripped.start_with?("#")

          indent = leading_indent(line)
          while !stack.empty? && indent <= stack.last[:indent]
            if indent == stack.last[:indent] && /\Aend\b/.match(stripped)
              stack.pop
              break
            elsif indent < stack.last[:indent]
              stack.pop
            else
              break
            end
          end

          if (md = /\A(?:module|class)\s+([A-Z][\w:]*)/.match(stripped))
            unless /\bend\s*(?:#.*)?\z/.match(stripped)
              stack.push({ indent: indent, name: md[1], singleton: false })
            end
            next
          elsif /\Aclass\s*<<\s*self\b/.match(stripped)
            stack.push({ indent: indent, name: nil, singleton: true })
            next
          end

          next unless scope_matches?(stack, expected_scope)

          matched =
            if kind == :singleton
              !!self_re.match(line) || (in_singleton_block?(stack) && !!plain_re.match(line))
            elsif kind == :instance
              !in_singleton_block?(stack) && !!plain_re.match(line)
            else
              !!self_re.match(line) || !!plain_re.match(line)
            end

          if matched
            s_line, e_line, body = extract_indented_block(lines, idx, indent)
            return {
              name: mod_name,
              scope: current_scope_name(stack),
              method: meth,
              start_line: s_line,
              end_line: e_line,
              source: body
            }
          end
        end
        nil
      end

      def find_scope_in_source(mod_name, src, expected_scope)
        lines = src.lines
        stack = []

        lines.each_with_index do |line, idx|
          stripped = line.strip
          next if stripped.empty? || stripped.start_with?("#")

          indent = leading_indent(line)
          while !stack.empty? && indent <= stack.last[:indent]
            if indent == stack.last[:indent] && /\Aend\b/.match(stripped)
              stack.pop
              break
            elsif indent < stack.last[:indent]
              stack.pop
            else
              break
            end
          end

          if (md = /\A(?:module|class)\s+([A-Z][\w:]*)/.match(stripped))
            one_liner = !!/\bend\s*(?:#.*)?\z/.match(stripped)
            stack.push({ indent: indent, name: md[1], singleton: false })
            if scope_matches?(stack, expected_scope)
              s_line, e_line, body = extract_indented_block(lines, idx, indent)
              return {
                name: mod_name,
                scope: current_scope_name(stack),
                start_line: s_line,
                end_line: e_line,
                source: body
              }
            end
            stack.pop if one_liner
          elsif /\Aclass\s*<<\s*self\b/.match(stripped)
            stack.push({ indent: indent, name: nil, singleton: true })
          end
        end
        nil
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
