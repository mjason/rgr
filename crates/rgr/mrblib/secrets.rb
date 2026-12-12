# frozen_string_literal: true
#
# Rails-style encrypted secrets vault (`secrets.enc` + `master.key`) API
# and mruby `IO.sysopen` file-access guard for `master.key` / `.secrets.unlocked`.

module Rgr
  module Secrets
    class << self
      def rgr_dir
        if defined?(Rgr::Agent) && Rgr::Agent.respond_to?(:rgr_dir)
          Rgr::Agent.rgr_dir
        elsif defined?($__rgr_worker_session) && $__rgr_worker_session && $__rgr_worker_session.respond_to?(:rgr_dir)
          $__rgr_worker_session.rgr_dir
        else
          File.expand_path(".rgr")
        end
      end

      def keys(rgr_dir: self.rgr_dir)
        load_all(rgr_dir).keys.sort
      end

      def key?(name, rgr_dir: self.rgr_dir)
        load_all(rgr_dir).key?(name.to_s)
      end
      alias has? key?

      def get(name, default = nil, rgr_dir: self.rgr_dir)
        entries = load_all(rgr_dir)
        k = name.to_s
        entries.key?(k) ? entries[k] : default
      end

      def [](name)
        get(name)
      end

      def set(key, value, rgr_dir: self.rgr_dir)
        _set(rgr_dir.to_s, key.to_s, value.to_s)
        true
      end

      def unset(key, rgr_dir: self.rgr_dir)
        _unset(rgr_dir.to_s, key.to_s)
      end
      alias delete unset

      def _mode_flags(mode)
        return [true, false] if mode.nil?

        if mode.is_a?(Integer)
          wronly = defined?(File::WRONLY) ? File::WRONLY : 1
          rdwr = defined?(File::RDWR) ? File::RDWR : 2
          acc = mode & 3
          allows_read = (acc != wronly)
          allows_write = (acc == wronly || acc == rdwr)
          return [allows_read, allows_write]
        end

        base = mode.to_s.split(":", 2).first.to_s
        plus = base.include?("+")
        starts_w_or_a = base.start_with?("w") || base.start_with?("a")
        allows_read = !starts_w_or_a || plus
        allows_write = starts_w_or_a || plus
        [allows_read, allows_write]
      end

      private

      def load_all(dir)
        raw = _load_json(dir.to_s)
        return {} if raw.nil? || raw.empty?
        parsed = JSON.parse(raw)
        parsed.is_a?(Hash) ? parsed : {}
      end
    end
  end
end

# Guard `IO.sysopen` inside a closure capturing the original native `Method`
# references directly so no unwrapped alias exists on `IO` and monkey-patching
# `Rgr::Secrets._check_open` cannot bypass the check.
unless Rgr::Secrets.instance_variable_defined?(:@sysopen_guarded)
  orig_sysopen = IO.method(:sysopen)
  check_open = Rgr::Secrets.method(:_check_open)
  mode_flags = Rgr::Secrets.method(:_mode_flags)
  Rgr::Secrets.instance_variable_set(:@sysopen_guarded, true)

  IO.define_singleton_method(:sysopen) do |path, mode = "r", perm = 0o666|
    allows_read, allows_write = mode_flags.call(mode)
    check_open.call(path.to_s, allows_read, allows_write)
    orig_sysopen.call(path, mode, perm)
  end
end
