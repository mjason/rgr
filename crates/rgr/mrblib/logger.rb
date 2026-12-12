# frozen_string_literal: true
#
# Rails-style structured logger (`Rgr::Logger` & `Rgr.logger`) backed by Rust's
# atomic size-rotating, secret-redacting log writer (`.rgr/log/rgr.log`).

module Rgr
  class Logger
    LEVEL_NUM = { "debug" => 0, "info" => 1, "warn" => 2, "error" => 3 }.freeze

    def initialize(tags: [])
      @tags = Array(tags).map(&:to_s).reject(&:empty?)
    end

    def level
      self.class._level
    end

    def level=(val)
      self.class._set_level(val.to_s)
    end

    def path
      self.class._path
    end

    def configure(rgr_dir: nil, path: nil, level: nil, max_size_mb: nil, max_bytes: nil, keep_files: nil, stderr: nil)
      opts = {}
      opts["rgr_dir"] = rgr_dir.to_s unless rgr_dir.nil?
      opts["path"] = path.to_s unless path.nil?
      opts["level"] = level.to_s unless level.nil?
      opts["max_size_mb"] = max_size_mb.to_i unless max_size_mb.nil?
      opts["max_bytes"] = max_bytes.to_i unless max_bytes.nil?
      opts["keep_files"] = keep_files.to_i unless keep_files.nil?
      opts["stderr"] = !!stderr unless stderr.nil?
      self.class._configure(JSON.generate(opts))
      self
    end

    def tagged(*new_tags)
      flat = new_tags.flatten.compact.map(&:to_s).reject(&:empty?)
      child = self.class.new(tags: @tags + flat)
      return child unless block_given?

      prev = @tags
      @tags = prev + flat
      begin
        yield child
      ensure
        @tags = prev
      end
    end

    def with_tag(*new_tags)
      flat = new_tags.flatten.compact.map(&:to_s).reject(&:empty?)
      self.class.new(tags: @tags + flat)
    end

    def debug(msg = nil, **fields, &block)
      log_at("debug", msg, fields, &block)
    end

    def info(msg = nil, **fields, &block)
      log_at("info", msg, fields, &block)
    end

    def warn(msg = nil, **fields, &block)
      log_at("warn", msg, fields, &block)
    end

    def error(msg = nil, **fields, &block)
      log_at("error", msg, fields, &block)
    end

    def tail(limit = 50, tag: nil, level: nil)
      raw = self.class._tail(limit.to_i, tag ? tag.to_s : nil, level ? level.to_s : nil)
      JSON.parse(raw)
    end

    private

    def log_at(lvl, msg, fields)
      return false if (LEVEL_NUM[lvl] || 1) < (LEVEL_NUM[self.class._level] || 1)

      text =
        if !msg.nil?
          msg.to_s
        elsif block_given?
          yield.to_s
        else
          ""
        end
      fields_json = fields.empty? ? nil : JSON.generate(fields)
      self.class._write(lvl, JSON.generate(@tags), text, fields_json)
    end
  end

  def self.logger
    @logger ||= Rgr::Logger.new
  end

  # Backwards-compatible delegate for existing `Rgr.log(msg)` call sites.
  def self.log(msg)
    logger.info(msg.to_s)
    nil
  end
end
