# frozen_string_literal: true
#
# Host shell & project environment introspection for `Rgr::Agent`.

module Rgr
  module Agent
    module ShellEnv
      PROBED_TOOLS = %w[
        git rg fd cargo rustc ruby python3 node npm pnpm go docker jq curl make cmake
      ].freeze

      PROJECT_MARKERS = %w[
        Cargo.toml package.json pyproject.toml go.mod Gemfile Makefile CMakeLists.txt
      ].freeze

      @cache = {}

      class << self
        def snapshot(cwd, refresh: false)
          key = cwd.to_s
          return @cache[key] if !refresh && @cache[key]

          uname = run_quick(["uname", "-srm"], cwd) || "unknown"
          shell = ENV["SHELL"] || "unknown"
          user = ENV["USER"] || ENV["USERNAME"] || "unknown"
          term = ENV["TERM"] || "unknown"
          lang = ENV["LANG"] || ENV["LC_ALL"] || "unknown"

          tools = detect_tools
          markers = PROJECT_MARKERS.select { |m| File.exist?(File.join(key, m)) }
          git_info = detect_git(key, tools.include?("git"))

          @cache[key] = {
            os: uname,
            shell: shell,
            user: user,
            term: term,
            lang: lang,
            cwd: key,
            tools: tools,
            project_markers: markers,
            git: git_info
          }
        end

        def to_markdown(cwd, refresh: false)
          info = snapshot(cwd, refresh: refresh)
          lines = [
            "- OS / Arch: `#{info[:os]}` | Shell: `#{info[:shell]}` | User: `#{info[:user]}` | TERM: `#{info[:term]}`",
            "- Available CLI tools: #{info[:tools].empty? ? '(none detected)' : info[:tools].map { |t| "`#{t}`" }.join(', ')}"
          ]
          unless info[:project_markers].empty?
            lines << "- Project markers: #{info[:project_markers].map { |m| "`#{m}`" }.join(', ')}"
          end
          if info[:git]
            g = info[:git]
            lines << "- Git: branch `#{g[:branch]}` (#{g[:dirty_count]} changed files)"
          end
          lines.join("\n")
        end

        private

        def detect_tools
          dirs = (ENV["PATH"] || "").split(":").reject(&:empty?)
          PROBED_TOOLS.select do |tool|
            dirs.any? { |d| File.file?(File.join(d, tool)) }
          end
        end

        def detect_git(cwd, has_git)
          return nil unless has_git
          branch = run_quick(["git", "rev-parse", "--abbrev-ref", "HEAD"], cwd)
          return nil unless branch && !branch.empty?
          porcelain = run_quick(["git", "status", "--porcelain=v1"], cwd) || ""
          dirty = porcelain.lines.count { |l| !l.strip.empty? }
          { branch: branch, dirty_count: dirty }
        end

        def run_quick(cmd, cwd)
          prog = cmd.first.to_s
          args = cmd[1..-1] || []
          res = Rgr::Exec.run(prog, args: args, cwd: cwd, timeout_ms: 1500)
          return nil unless res.success?
          res.stdout.to_s.strip
        rescue StandardError
          nil
        end
      end
    end
  end
end
