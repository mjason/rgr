# frozen_string_literal: true
#
# Structured SQLite (WAL + FTS5) persistence API for Rgr agents & RSI Concerns.

module Rgr
  module Store
    # Namespaced zero-schema KV bucket backed by SQLite `kv_store`.
    class Bucket
      attr_reader :name

      def initialize(name)
        @name = name.to_s
      end

      def get(key, default = nil)
        raw = Rgr::Store::Native.kv_get(@name, key.to_s)
        return default if raw.nil?
        JSON.parse(raw)
      end

      def set(key, value)
        ts = Time.now.utc.respond_to?(:iso8601) ? Time.now.utc.iso8601 : Time.now.to_i.to_s
        Rgr::Store::Native.kv_set(@name, key.to_s, JSON.generate(value), ts)
        value
      end

      def delete(key)
        Rgr::Store::Native.kv_delete(@name, key.to_s)
      end

      # Return ordered `[[key, value, updated_at], ...]` matching `prefix`.
      def scan(prefix: "", limit: 100)
        raw = Rgr::Store::Native.kv_scan(@name, prefix.to_s, limit.to_i)
        JSON.parse(raw)
      end

      def keys(prefix: "", limit: 500)
        scan(prefix: prefix, limit: limit).map { |row| row[0] }
      end

      def clear!
        Rgr::Store::Native.kv_clear(@name)
      end

      def count
        rows = Rgr::Store.query("SELECT COUNT(*) AS n FROM kv_store WHERE bucket = ?", [@name])
        rows.first ? rows.first["n"].to_i : 0
      end
    end

    class << self
      # Open (or create & migrate) the SQLite database at `path` (e.g. `.rgr/rgr.db`).
      def open(path)
        Native.open(path.to_s)
      end

      def path
        Native.path
      end

      def open?
        !Native.path.nil?
      end

      def close
        Native.close
      end

      # Obtain a zero-schema KV bucket (`Rgr::Store.bucket("stock_watch")`).
      def bucket(name)
        Bucket.new(name)
      end

      # Return `[[bucket_name, key_count], ...]` for all non-empty KV buckets.
      def buckets
        JSON.parse(Native.kv_buckets)
      end

      # Execute a parameterized `SELECT` / `PRAGMA` query; returns `Array[Hash]`.
      def query(sql, params = [])
        raw = Native.query(sql.to_s, JSON.generate(Array(params)))
        JSON.parse(raw)
      end

      # Execute a parameterized write statement; returns affected row count.
      def exec(sql, params = [])
        Native.exec(sql.to_s, JSON.generate(Array(params)))
      end

      # Run a block inside an ACID SQLite transaction (supports nesting via SAVEPOINT).
      def transaction
        raise ArgumentError, "Rgr::Store.transaction requires a block" unless block_given?
        Native.begin_tx
        committed = false
        begin
          result = yield
          Native.commit_tx
          committed = true
          result
        ensure
          Native.rollback_tx unless committed
        end
      end

      # Full-text search across persisted session events using SQLite FTS5.
      def search_events(query_str, session_id: nil, limit: 20)
        q = query_str.to_s.strip
        return [] if q.empty?
        # Quote raw user terms for safe FTS5 MATCH queries unless caller passed FTS operators.
        fts_query = q.include?('"') ? q : q.split(/\s+/).map { |t| "\"#{t.gsub('"', '""')}\"" }.join(" ")
        lim = [limit.to_i, 1].max
        if session_id && !session_id.to_s.empty?
          query(
            "SELECT f.session_id, f.seq, f.event_type, snippet(session_events_fts, 3, '[', ']', '...', 18) AS snippet, s.title AS session_title " \
            "FROM session_events_fts f LEFT JOIN sessions s ON s.id = f.session_id " \
            "WHERE session_events_fts MATCH ? AND f.session_id = ? ORDER BY bm25(session_events_fts) LIMIT ?",
            [fts_query, session_id.to_s, lim]
          )
        else
          query(
            "SELECT f.session_id, f.seq, f.event_type, snippet(session_events_fts, 3, '[', ']', '...', 18) AS snippet, s.title AS session_title " \
            "FROM session_events_fts f LEFT JOIN sessions s ON s.id = f.session_id " \
            "WHERE session_events_fts MATCH ? ORDER BY bm25(session_events_fts) LIMIT ?",
            [fts_query, lim]
          )
        end
      end
    end
  end
end
