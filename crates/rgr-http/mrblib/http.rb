# frozen_string_literal: true
#
# Full http.rb-compatible client library for mruby, backed by Rust `wreq`.

module HTTP
  VERSION = "5.2.0-rgr-wreq"

  # ---------- Exception Hierarchy ----------

  class Error < StandardError; end
  class RequestError < Error; end
  class ResponseError < Error; end
  class ConnectionError < Error; end
  class TimeoutError < Error; end
  class ConnectTimeoutError < TimeoutError; end
  class ReadTimeoutError < TimeoutError; end
  class StateError < Error; end

  class Redirector
    class TooManyRedirectsError < HTTP::Error; end
  end

  def self.raise_error_kind(kind, message)
    klass = case kind.to_s
            when "request"            then RequestError
            when "response"           then ResponseError
            when "connection"         then ConnectionError
            when "timeout"            then TimeoutError
            when "connect_timeout"    then ConnectTimeoutError
            when "read_timeout"       then ReadTimeoutError
            when "too_many_redirects" then Redirector::TooManyRedirectsError
            when "state"              then StateError
            else Error
            end
    raise klass, message.to_s
  end

  # ---------- MIME Type Registry ----------

  module MimeType
    @adapters = {}
    @shortcuts = {
      json: "application/json",
      xml: "application/xml",
      html: "text/html",
      text: "text/plain",
      form: "application/x-www-form-urlencoded",
      multipart: "multipart/form-data",
      binary: "application/octet-stream"
    }

    class << self
      def normalize(type)
        return type.to_s unless type.is_a?(Symbol)
        @shortcuts[type] || type.to_s
      end

      def register_alias(type, shortcut)
        @shortcuts[shortcut.to_sym] = type.to_s
      end

      def register_adapter(type, adapter)
        @adapters[normalize(type).downcase] = adapter
      end

      def [](type)
        key = normalize(type).downcase
        @adapters[key] || raise(HTTP::Error, "Unknown MIME type adapter: #{type.inspect}")
      end
    end

    module JSONAdapter
      def self.encode(obj)
        Rgr::Http::Native::Json.dump(obj)
      end

      def self.decode(str)
        Rgr::Http::Native::Json.parse(str)
      end
    end

    register_adapter "application/json", JSONAdapter
    register_adapter "application/problem+json", JSONAdapter
    register_adapter "text/json", JSONAdapter
  end

  # ---------- Content-Type Parser ----------

  class ContentType
    attr_reader :mime_type, :charset

    def self.parse(str)
      return new(nil, nil) if str.nil? || str.empty?
      parts = str.to_s.split(";")
      mime = parts.shift
      mime = mime ? mime.strip.downcase : nil
      charset = nil
      parts.each do |param|
        k, v = param.split("=", 2)
        next unless k && v
        if k.strip.downcase == "charset"
          charset = v.strip.gsub(/\A["']|["']\z/, "")
        end
      end
      new(mime, charset)
    end

    def initialize(mime_type = nil, charset = nil)
      @mime_type = mime_type
      @charset = charset
    end
  end

  # ---------- Case-Insensitive Multi-Value Headers ----------

  class Headers
    include Enumerable

    ACCEPT            = "Accept"
    ACCEPT_ENCODING   = "Accept-Encoding"
    AGE               = "Age"
    AUTHORIZATION     = "Authorization"
    CACHE_CONTROL     = "Cache-Control"
    CONNECTION        = "Connection"
    CONTENT_ENCODING  = "Content-Encoding"
    CONTENT_LENGTH    = "Content-Length"
    CONTENT_TYPE      = "Content-Type"
    COOKIE            = "Cookie"
    DATE              = "Date"
    ETAG              = "ETag"
    EXPIRES           = "Expires"
    HOST              = "Host"
    IF_MODIFIED_SINCE = "If-Modified-Since"
    IF_NONE_MATCH     = "If-None-Match"
    LAST_MODIFIED     = "Last-Modified"
    LOCATION          = "Location"
    PROXY_AUTHORIZATION = "Proxy-Authorization"
    SET_COOKIE        = "Set-Cookie"
    TRANSFER_ENCODING = "Transfer-Encoding"
    USER_AGENT        = "User-Agent"
    VARY              = "Vary"

    def self.coerce(object)
      return object.dup if object.is_a?(self)
      headers = new
      return headers if object.nil?

      if object.is_a?(Hash)
        object.each do |k, v|
          if v.is_a?(Array)
            v.each { |item| headers.add(k, item) }
          else
            headers.set(k, v)
          end
        end
      elsif object.is_a?(Array)
        object.each { |pair| headers.add(pair[0], pair[1]) if pair.is_a?(Array) && pair.size >= 2 }
      else
        raise HTTP::Error, "Cannot coerce #{object.class} into HTTP::Headers"
      end
      headers
    end

    def initialize(pairs = nil)
      @entries = []
      if pairs
        pairs.each { |k, v| add(k, v) }
      end
    end

    def dup
      copy = self.class.new
      @entries.each { |k, v| copy.add(k, v) }
      copy
    end

    def set(name, value)
      delete(name)
      add(name, value)
      self
    end
    alias []= set

    def add(name, value)
      key = normalize_name(name)
      if value.is_a?(Array)
        value.each { |v| @entries << [key, v.to_s] }
      elsif !value.nil?
        @entries << [key, value.to_s]
      end
      self
    end

    def delete(name)
      target = normalize_name(name).downcase
      @entries.reject! { |k, _| k.downcase == target }
      self
    end

    def get(name)
      target = normalize_name(name).downcase
      vals = []
      @entries.each { |k, v| vals << v if k.downcase == target }
      vals
    end

    def [](name)
      vals = get(name)
      return nil if vals.empty?
      vals.size == 1 ? vals[0] : vals
    end

    def include?(name)
      !get(name).empty?
    end
    alias key? include?

    def empty?
      @entries.empty?
    end

    def keys
      seen = {}
      out = []
      @entries.each do |k, _|
        low = k.downcase
        unless seen[low]
          seen[low] = true
          out << k
        end
      end
      out
    end

    def each(&block)
      return @entries.dup unless block
      @entries.each { |k, v| block.call(k, v) }
      self
    end

    def to_a
      @entries.map { |k, v| [k, v] }
    end

    def to_h
      result = {}
      keys.each { |k| result[k] = self[k] }
      result
    end

    def merge!(other)
      coerced = self.class.coerce(other)
      coerced.keys.each do |k|
        delete(k)
        coerced.get(k).each { |v| add(k, v) }
      end
      self
    end

    def merge(other)
      dup.merge!(other)
    end

    def ==(other)
      return false unless other.is_a?(Headers)
      to_h == other.to_h
    end

    def inspect
      "#<HTTP::Headers #{to_h.inspect}>"
    end

    private

    def normalize_name(name)
      if name.is_a?(Symbol)
        name.to_s.split("_").map { |s| s.capitalize }.join("-")
      else
        name.to_s
      end
    end
  end

  # ---------- Cookies ----------

  class Cookie
    attr_reader :name, :value, :attrs

    def self.parse_set_cookie(header_value)
      parts = header_value.to_s.split(";")
      return nil if parts.empty?
      first = parts.shift
      eq = first.index("=")
      return nil unless eq
      name = first[0, eq].strip
      value = first[(eq + 1)..-1].to_s.strip
      attrs = {}
      parts.each do |attr_part|
        k, v = attr_part.split("=", 2)
        next unless k
        attrs[k.strip.downcase] = v ? v.strip : true
      end
      new(name, value, attrs)
    end

    def initialize(name, value, attrs = {})
      @name = name.to_s
      @value = value.to_s
      @attrs = attrs
    end

    def cookie_value
      "#{@name}=#{@value}"
    end

    def to_s
      cookie_value
    end
  end

  class CookieJar
    include Enumerable

    def initialize(cookies = nil)
      @cookies = {}
      merge!(cookies) if cookies
    end

    def dup
      copy = self.class.new
      @cookies.each { |k, c| copy.add(c) }
      copy
    end

    def add(cookie)
      @cookies[cookie.name] = cookie
      self
    end

    def [](name)
      @cookies[name.to_s]
    end

    def empty?
      @cookies.empty?
    end

    def each(&block)
      return @cookies.values unless block
      @cookies.each_value(&block)
      self
    end

    def merge!(other)
      return self if other.nil?
      if other.is_a?(CookieJar)
        other.each { |c| add(c) }
      elsif other.is_a?(Hash)
        other.each { |k, v| add(Cookie.new(k, v)) }
      elsif other.is_a?(Array)
        other.each do |item|
          if item.is_a?(Cookie)
            add(item)
          elsif item.is_a?(String)
            c = Cookie.parse_set_cookie(item)
            add(c) if c
          end
        end
      end
      self
    end

    def merge(other)
      dup.merge!(other)
    end

    def to_header_value
      @cookies.values.map(&:cookie_value).join("; ")
    end
  end

  # ---------- FormData (Multipart Uploads) ----------

  module FormData
    class Part
      attr_reader :data, :content_type, :filename

      def initialize(body, content_type: nil, filename: nil)
        @data = body.to_s
        @content_type = content_type
        @filename = filename
      end
    end

    class File < Part
      def initialize(path_or_io, content_type: "application/octet-stream", filename: nil)
        if path_or_io.is_a?(String)
          data = ::File.read(path_or_io)
          fname = filename || path_or_io.split("/").last
        elsif path_or_io.respond_to?(:read)
          data = path_or_io.read
          fname = filename || "upload.bin"
        else
          raise HTTP::RequestError, "HTTP::FormData::File expects a file path or IO"
        end
        super(data, content_type: content_type, filename: fname)
      end
    end
  end

  # ---------- Response Status ----------

  class Response
    class Status
      REASONS = {
        100 => "Continue", 101 => "Switching Protocols",
        200 => "OK", 201 => "Created", 202 => "Accepted", 204 => "No Content", 206 => "Partial Content",
        301 => "Moved Permanently", 302 => "Found", 303 => "See Other", 304 => "Not Modified",
        307 => "Temporary Redirect", 308 => "Permanent Redirect",
        400 => "Bad Request", 401 => "Unauthorized", 403 => "Forbidden", 404 => "Not Found",
        405 => "Method Not Allowed", 408 => "Request Timeout", 409 => "Conflict", 422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error", 502 => "Bad Gateway", 503 => "Service Unavailable", 504 => "Gateway Timeout"
      }.freeze

      attr_reader :code, :reason

      def initialize(code, reason = nil)
        @code = code.to_i
        @reason = (reason && !reason.empty?) ? reason.to_s : (REASONS[@code] || "")
      end

      def to_i; @code; end
      def to_s; "#{@code} #{@reason}".strip; end

      def informational?; @code >= 100 && @code < 200; end
      def success?;       @code >= 200 && @code < 300; end
      def redirect?;      @code >= 300 && @code < 400; end
      def client_error?;  @code >= 400 && @code < 500; end
      def server_error?;  @code >= 500 && @code < 600; end

      def ok?;                    @code == 200; end
      def created?;               @code == 201; end
      def accepted?;              @code == 202; end
      def no_content?;            @code == 204; end
      def moved_permanently?;     @code == 301; end
      def found?;                 @code == 302; end
      def not_modified?;          @code == 304; end
      def bad_request?;           @code == 400; end
      def unauthorized?;          @code == 401; end
      def forbidden?;             @code == 403; end
      def not_found?;             @code == 404; end
      def too_many_requests?;     @code == 429; end
      def internal_server_error?; @code == 500; end
      def bad_gateway?;           @code == 502; end
      def service_unavailable?;   @code == 503; end

      def ==(other)
        case other
        when Status  then @code == other.code
        when Integer then @code == other
        when Symbol  then to_sym == other
        else false
        end
      end

      def to_sym
        @reason.downcase.gsub(/[^a-z0-9]+/, "_").gsub(/\A_|_\z/, "").to_sym
      end

      def inspect
        "#<HTTP::Response::Status #{self}>"
      end
    end

    # ---------- Streaming Response Body ----------

    class Body
      include Enumerable

      def initialize(native_stream)
        @stream = native_stream
        @contents = nil
        @streaming = false
      end

      def readpartial(size = nil)
        raise HTTP::StateError, "body has already been consumed via to_s" if @contents
        @streaming = true
        @stream.read_chunk(size)
      end

      def each(&block)
        return to_a unless block
        if @contents
          block.call(@contents) unless @contents.empty?
          return self
        end
        @streaming = true
        while (chunk = @stream.read_chunk(nil))
          block.call(chunk)
        end
        self
      end

      # Convenient line-by-line streaming helper (ideal for SSE / NDJSON).
      def each_line(sep = "\n", &block)
        lines = []
        buffer = +""
        each do |chunk|
          buffer << chunk
          while (idx = buffer.index(sep))
            line = buffer.slice!(0, idx + sep.bytesize)
            block ? block.call(line) : (lines << line)
          end
        end
        unless buffer.empty?
          block ? block.call(buffer) : (lines << buffer)
        end
        block ? self : lines
      end

      def to_s
        return @contents if @contents
        raise HTTP::StateError, "body is being streamed" if @streaming && !@stream.closed?
        @contents = @stream.read_all
      end
      alias to_str to_s

      def empty?
        to_s.empty?
      end

      def clear!
        @stream.close
        @contents = ""
        self
      end

      def connection_closed?
        @stream.closed?
      end

      def inspect
        "#<HTTP::Response::Body:#{object_id}>"
      end
    end

    # ---------- HTTP::Response ----------

    attr_reader :status, :version, :headers, :uri, :body

    def initialize(status:, reason:, version:, uri:, headers:, stream:)
      @status = Status.new(status, reason)
      @version = version.to_s
      @uri = uri.to_s
      @headers = Headers.coerce(headers)
      @body = Body.new(stream)
      @cookies = nil
    end

    def code
      @status.code
    end

    def reason
      @status.reason
    end

    def content_type
      @content_type ||= ContentType.parse(@headers[Headers::CONTENT_TYPE])
    end

    def mime_type
      content_type.mime_type
    end

    def charset
      content_type.charset
    end

    def content_length
      val = @headers[Headers::CONTENT_LENGTH]
      val ? val.to_i : nil
    end

    def chunked?
      te = @headers[Headers::TRANSFER_ENCODING]
      te ? te.to_s.downcase.include?("chunked") : false
    end

    def chunked?
      te = @headers[Headers::TRANSFER_ENCODING]
      te ? te.to_s.downcase.include?("chunked") : false
    end

    def cookies
      return @cookies if @cookies
      jar = CookieJar.new
      @headers.get(Headers::SET_COOKIE).each do |raw|
        c = Cookie.parse_set_cookie(raw)
        jar.add(c) if c
      end
      @cookies = jar
    end

    def to_s
      @body.to_s
    end
    alias to_str to_s

    def parse(type = nil)
      target = type || mime_type
      raise HTTP::Error, "Unknown MIME type: cannot parse response without Content-Type or explicit type" unless target
      MimeType[target].decode(to_s)
    end

    def flush
      @body.clear!
      self
    end

    def inspect
      "#<HTTP::Response/#{@version} #{@status} #{headers.to_h.inspect}>"
    end
  end

  # ---------- Async Event-Loop Streaming Response (Fiber-friendly) ----------

  class AsyncResponse
    class Body
      include Enumerable

      def initialize(task_id, cancel_token = nil)
        @task_id = task_id
        @cancel_token = cancel_token
        @contents = nil
        @closed = false
        @cancelled = false
      end

      def cancelled?
        @cancelled
      end

      def closed?
        @closed
      end

      def connection_closed?
        @closed
      end

      def readpartial(size = nil)
        raise HTTP::StateError, "body has already been consumed via to_s" if @contents
        @read_buf ||= +""
        while @read_buf.empty? && !@closed
          ev = Rgr::Loop.next_event(@task_id)
          break unless ev
          case ev[:kind]
          when :http_chunk
            @read_buf << ev[:data]
          when :http_end
            @closed = true
            @cancel_token.unwatch(@task_id) if @cancel_token
            break
          when :cancelled
            @cancelled = true
            @closed = true
            @cancel_token.unwatch(@task_id) if @cancel_token
            break
          when :http_error
            @closed = true
            @cancel_token.unwatch(@task_id) if @cancel_token
            HTTP.raise_error_kind(ev[:error_kind], ev[:message])
          end
        end
        return nil if @read_buf.empty?
        if size && size.to_i > 0 && @read_buf.bytesize > size.to_i
          out = @read_buf.byteslice(0, size.to_i)
          @read_buf = @read_buf.byteslice(size.to_i, @read_buf.bytesize - size.to_i)
          out
        else
          out = @read_buf
          @read_buf = +""
          out
        end
      end

      def each(&block)
        return to_a unless block
        if @contents
          block.call(@contents) unless @contents.empty?
          return self
        end
        return self if @closed

        begin
          loop do
            ev = Rgr::Loop.next_event(@task_id)
            break unless ev
            case ev[:kind]
            when :http_chunk
              block.call(ev[:data])
            when :http_end
              @closed = true
              break
            when :cancelled
              @cancelled = true
              @closed = true
              break
            when :http_error
              @closed = true
              HTTP.raise_error_kind(ev[:error_kind], ev[:message])
            end
          end
        ensure
          @cancel_token.unwatch(@task_id) if @cancel_token && @closed
        end
        self
      end

      def each_line(sep = "\n", &block)
        lines = []
        buffer = +""
        each do |chunk|
          buffer << chunk
          while (idx = buffer.index(sep))
            line = buffer.slice!(0, idx + sep.bytesize)
            block ? block.call(line) : (lines << line)
          end
        end
        unless buffer.empty?
          block ? block.call(buffer) : (lines << buffer)
        end
        block ? self : lines
      end

      def to_s
        return @contents if @contents
        buf = +""
        each { |chunk| buf << chunk }
        @contents = buf
      end
      alias to_str to_s

      def empty?
        to_s.empty?
      end

      def cancel!
        return self if @closed
        @cancelled = true
        @closed = true
        Rgr::Loop.cancel(@task_id)
        @cancel_token.unwatch(@task_id) if @cancel_token
        self
      end

      def clear!
        cancel!
        @contents = ""
        self
      end
    end

    attr_reader :task_id, :status, :version, :headers, :uri, :body

    def initialize(task_id:, status:, reason:, version:, uri:, headers:, cancel_token: nil)
      @task_id = task_id
      @status = Response::Status.new(status, reason)
      @version = version.to_s
      @uri = uri.to_s
      @headers = Headers.coerce(headers)
      @body = Body.new(task_id, cancel_token)
      @cookies = nil
    end

    def code;           @status.code; end
    def reason;         @status.reason; end
    def content_type;   @content_type ||= ContentType.parse(@headers[Headers::CONTENT_TYPE]); end
    def mime_type;      content_type.mime_type; end
    def charset;        content_type.charset; end
    def cancelled?;     @body.cancelled?; end
    def closed?;        @body.closed?; end

    def content_length
      val = @headers[Headers::CONTENT_LENGTH]
      val ? val.to_i : nil
    end

    def chunked?
      te = @headers[Headers::TRANSFER_ENCODING]
      te ? te.to_s.downcase.include?("chunked") : false
    end

    def cookies
      return @cookies if @cookies
      jar = CookieJar.new
      @headers.get(Headers::SET_COOKIE).each do |raw|
        c = Cookie.parse_set_cookie(raw)
        jar.add(c) if c
      end
      @cookies = jar
    end

    def to_s
      @body.to_s
    end
    alias to_str to_s

    def parse(type = nil)
      target = type || mime_type
      raise HTTP::Error, "Unknown MIME type: cannot parse response without Content-Type or explicit type" unless target
      MimeType[target].decode(to_s)
    end

    def cancel!
      @body.cancel!
      self
    end

    def flush
      @body.clear!
      self
    end

    def inspect
      "#<HTTP::AsyncResponse/#{@version} #{@status} task=#{@task_id}>"
    end
  end

  # ---------- Immutable Options ----------

  class Options
    attr_reader :headers, :cookies, :params, :form, :json, :body,
                :timeout_options, :follow, :proxy, :persistent,
                :verify_ssl, :auto_decompress, :nodelay, :encoding, :features

    def initialize(opts = {})
      @headers         = Headers.coerce(opts[:headers])
      @cookies         = CookieJar.new(opts[:cookies])
      @params          = opts[:params]
      @form            = opts[:form]
      @json            = opts[:json]
      @body            = opts[:body]
      @timeout_options = opts[:timeout_options] ? opts[:timeout_options].dup : {}
      @follow          = opts[:follow]
      @proxy           = opts[:proxy] ? opts[:proxy].dup : {}
      @persistent      = opts[:persistent]
      @verify_ssl      = opts.key?(:verify_ssl) ? opts[:verify_ssl] : true
      @auto_decompress = opts.key?(:auto_decompress) ? opts[:auto_decompress] : true
      @nodelay         = opts.key?(:nodelay) ? opts[:nodelay] : false
      @encoding        = opts[:encoding]
      @features        = opts[:features] ? opts[:features].dup : []
    end

    def to_hash
      {
        headers: @headers,
        cookies: @cookies,
        params: @params,
        form: @form,
        json: @json,
        body: @body,
        timeout_options: @timeout_options,
        follow: @follow,
        proxy: @proxy,
        persistent: @persistent,
        verify_ssl: @verify_ssl,
        auto_decompress: @auto_decompress,
        nodelay: @nodelay,
        encoding: @encoding,
        features: @features
      }
    end

    def merge(other)
      other_h = other.is_a?(Options) ? other.to_hash : other
      merged = to_hash
      other_h.each do |k, v|
        next if v.nil? && k != :verify_ssl && k != :auto_decompress && k != :follow
        case k
        when :headers
          merged[:headers] = @headers.merge(v)
        when :cookies
          merged[:cookies] = @cookies.merge(v)
        when :timeout_options
          merged[:timeout_options] = @timeout_options.merge(v)
        when :proxy
          merged[:proxy] = @proxy.merge(v)
        when :features
          merged[:features] = (@features + Array(v)).uniq
        else
          merged[k] = v
        end
      end
      Options.new(merged)
    end
  end

  # ---------- Chainable HTTP::Client ----------

  class Client
    attr_reader :default_options

    def initialize(default_options = {}, native_client = nil)
      @default_options = default_options.is_a?(Options) ? default_options : Options.new(default_options)
      @native_client = native_client
    end

    def branch(options)
      self.class.new(@default_options.merge(options), @native_client)
    end

    # ----- Chainable Builders -----

    def headers(hash)
      branch(headers: hash)
    end

    def accept(type)
      headers(Headers::ACCEPT => MimeType.normalize(type))
    end

    def auth(value)
      headers(Headers::AUTHORIZATION => value.to_s)
    end

    def basic_auth(opts)
      user = opts[:user] || opts["user"]
      pass = opts[:pass] || opts["pass"]
      raise ArgumentError, "basic_auth requires :user and :pass" unless user && pass
      encoded = ["#{user}:#{pass}"].pack("m0")
      auth("Basic #{encoded}")
    end

    def bearer_auth(token)
      auth("Bearer #{token}")
    end

    def cookies(cookies_hash)
      branch(cookies: cookies_hash)
    end

    def encoding(enc)
      branch(encoding: enc)
    end

    def follow(options = true)
      if options == false || options.nil?
        branch(follow: false)
      elsif options == true
        branch(follow: { max_hops: 5 })
      elsif options.is_a?(Hash)
        branch(follow: { max_hops: 5 }.merge(options))
      else
        raise ArgumentError, "follow expects true, false, or a Hash"
      end
    end

    def timeout(options)
      if options.is_a?(Numeric)
        branch(timeout_options: { global: options.to_f })
      elsif options.is_a?(Hash)
        t = {}
        t[:global]  = options[:global].to_f  if options[:global]
        t[:connect] = options[:connect].to_f if options[:connect]
        t[:read]    = options[:read].to_f    if options[:read]
        t[:write]   = options[:write].to_f   if options[:write]
        branch(timeout_options: t)
      else
        raise ArgumentError, "timeout expects a Numeric or Hash"
      end
    end

    def via(host, port = 8080, user = nil, pass = nil, _headers = nil)
      url = host.to_s.include?("://") ? host.to_s : "http://#{host}:#{port}"
      branch(proxy: { url: url, user: user, pass: pass })
    end

    def proxy(url, user: nil, pass: nil)
      branch(proxy: { url: url.to_s, user: user, pass: pass })
    end

    def verify_ssl(enabled)
      branch(verify_ssl: !!enabled)
    end

    def nodelay
      branch(nodelay: true)
    end

    def use(*features)
      auto_decomp = @default_options.auto_decompress
      features.each do |f|
        auto_decomp = true if f == :auto_inflate
      end
      branch(features: features, auto_decompress: auto_decomp)
    end

    def persistent(origin, timeout: nil)
      opts = { persistent: origin.to_s.sub(%r{/+\z}, "") }
      opts[:timeout_options] = { global: timeout.to_f } if timeout
      merged = @default_options.merge(opts)
      native = Rgr::Http::Native::Client.open(build_transport_config(merged))
      client = self.class.new(merged, native)
      if block_given?
        begin
          yield client
        ensure
          client.close
        end
      else
        client
      end
    end

    def close
      @native_client.close if @native_client
      nil
    end

    # ----- HTTP Verbs -----

    def get(uri, options = {});     request(:get, uri, options); end
    def post(uri, options = {});    request(:post, uri, options); end
    def put(uri, options = {});     request(:put, uri, options); end
    def patch(uri, options = {});   request(:patch, uri, options); end
    def delete(uri, options = {});  request(:delete, uri, options); end
    def head(uri, options = {});    request(:head, uri, options); end
    def options(uri, options = {}); request(:options, uri, options); end
    def trace(uri, options = {});   request(:trace, uri, options); end

    def get_async(uri, options = {});     request_async(:get, uri, options); end
    def post_async(uri, options = {});    request_async(:post, uri, options); end
    def put_async(uri, options = {});     request_async(:put, uri, options); end
    def patch_async(uri, options = {});   request_async(:patch, uri, options); end
    def delete_async(uri, options = {});  request_async(:delete, uri, options); end
    def head_async(uri, options = {});    request_async(:head, uri, options); end
    def options_async(uri, options = {}); request_async(:options, uri, options); end
    def trace_async(uri, options = {});   request_async(:trace, uri, options); end

    def request(verb, uri, options = {})
      opts_hash = options ? options.dup : {}
      force_sync = opts_hash.delete(:sync)
      if !force_sync && defined?(Rgr::Loop) && Rgr::Loop.running?
        return request_async(verb, uri, opts_hash)
      end

      spec = build_request_spec(verb, uri, opts_hash)

      raw = if @native_client
              @native_client.request(spec)
            else
              Rgr::Http::Native.request(spec)
            end

      Response.new(
        status:  raw[0],
        reason:  raw[1],
        version: raw[2],
        uri:     raw[3],
        headers: raw[4],
        stream:  raw[5]
      )
    end

    # Non-blocking Fiber-friendly request executed on `Rgr::Loop`.
    # Yields the current Fiber while awaiting response headers and streams the
    # body asynchronously via `HTTP::AsyncResponse`.
    def request_async(verb, uri, options = {})
      raise HTTP::StateError, "request_async must be called inside Rgr::Loop.run { ... }" unless Rgr::Loop.running?

      opts_hash = options ? options.dup : {}
      cancel_token = opts_hash.delete(:cancel) || Rgr::Loop.current_cancel
      raise Rgr::Loop::CancelledError, "request cancelled before start" if cancel_token && cancel_token.cancelled?

      spec = build_request_spec(verb, uri, opts_hash)

      task_id = if @native_client
                  @native_client.request_async(spec)
                else
                  Rgr::Http::Native.request_async(spec)
                end

      cancel_token.watch(task_id) if cancel_token

      ev = Rgr::Loop.next_event(task_id)
      case ev[:kind]
      when :http_headers
        AsyncResponse.new(
          task_id:      task_id,
          status:       ev[:status],
          reason:       ev[:reason],
          version:      ev[:version],
          uri:          ev[:uri],
          headers:      ev[:headers],
          cancel_token: cancel_token
        )
      when :cancelled
        cancel_token.unwatch(task_id) if cancel_token
        raise Rgr::Loop::CancelledError, "HTTP request cancelled"
      when :http_error
        cancel_token.unwatch(task_id) if cancel_token
        HTTP.raise_error_kind(ev[:error_kind], ev[:message])
      else
        cancel_token.unwatch(task_id) if cancel_token
        raise HTTP::Error, "unexpected event while awaiting HTTP headers: #{ev.inspect}"
      end
    end

    private

    def build_request_spec(verb, uri, options)
      opts = @default_options.merge(options || {})
      resolved_uri = resolve_uri(uri, opts.persistent)

      req_headers = opts.headers.dup
      unless opts.cookies.empty?
        existing = req_headers[Headers::COOKIE]
        cookie_str = opts.cookies.to_header_value
        req_headers.set(Headers::COOKIE, existing ? "#{existing}; #{cookie_str}" : cookie_str)
      end

      spec = build_transport_config(opts)
      spec["method"]  = verb.to_s.upcase
      spec["uri"]     = resolved_uri
      spec["headers"] = req_headers.to_a

      if opts.params
        spec["query"] = flatten_pairs(opts.params)
      end

      encode_body!(spec, opts)
      spec
    end

    def resolve_uri(uri, persistent_origin)
      s = uri.to_s
      if persistent_origin && !s.include?("://")
        path = s.start_with?("/") ? s : "/#{s}"
        "#{persistent_origin}#{path}"
      else
        s
      end
    end

    def build_transport_config(opts)
      cfg = {
        "verify_ssl"      => opts.verify_ssl,
        "auto_decompress" => opts.auto_decompress,
        "nodelay"         => opts.nodelay
      }

      t = opts.timeout_options
      cfg["timeout"]         = t[:global]  if t[:global]
      cfg["connect_timeout"] = t[:connect] if t[:connect]
      cfg["read_timeout"]    = t[:read]    if t[:read]

      if opts.follow.is_a?(Hash)
        cfg["follow"]   = true
        cfg["max_hops"] = (opts.follow[:max_hops] || 5).to_i
      elsif opts.follow
        cfg["follow"]   = true
        cfg["max_hops"] = 5
      else
        cfg["follow"]   = false
      end

      if opts.proxy && opts.proxy[:url]
        cfg["proxy_url"]  = opts.proxy[:url]
        cfg["proxy_user"] = opts.proxy[:user] if opts.proxy[:user]
        cfg["proxy_pass"] = opts.proxy[:pass] if opts.proxy[:pass]
      end

      cfg
    end

    def encode_body!(spec, opts)
      if !opts.json.nil?
        spec["body_kind"] = "json"
        spec["body"] = opts.json
      elsif !opts.form.nil?
        if multipart_form?(opts.form)
          spec["body_kind"] = "multipart"
          spec["body"] = build_multipart_parts(opts.form)
        else
          spec["body_kind"] = "form"
          spec["body"] = flatten_pairs(opts.form)
        end
      elsif !opts.body.nil?
        spec["body_kind"] = "raw"
        spec["body"] = opts.body.respond_to?(:read) ? opts.body.read : opts.body.to_s
      else
        spec["body_kind"] = "none"
      end
    end

    def multipart_form?(form)
      return false unless form.is_a?(Hash)
      form.each_value do |v|
        return true if v.is_a?(FormData::Part)
        if v.is_a?(Array)
          return true if v.any? { |x| x.is_a?(FormData::Part) }
        end
      end
      false
    end

    def build_multipart_parts(form)
      parts = []
      form.each do |k, v|
        values = v.is_a?(Array) ? v : [v]
        values.each do |item|
          if item.is_a?(FormData::Part)
            p = { "name" => k.to_s, "data" => item.data }
            p["filename"] = item.filename if item.filename
            p["content_type"] = item.content_type if item.content_type
            parts << p
          else
            parts << { "name" => k.to_s, "data" => item.to_s }
          end
        end
      end
      parts
    end

    def flatten_pairs(obj)
      pairs = []
      if obj.is_a?(Hash)
        obj.each do |k, v|
          if v.is_a?(Array)
            v.each { |item| pairs << [k.to_s, item.to_s] }
          else
            pairs << [k.to_s, v.to_s]
          end
        end
      elsif obj.is_a?(Array)
        obj.each { |pair| pairs << [pair[0].to_s, pair[1].to_s] if pair.is_a?(Array) && pair.size >= 2 }
      end
      pairs
    end
  end

  # ---------- Top-Level Module Chainable Facade ----------

  @default_options = Options.new

  class << self
    attr_reader :default_options

    def default_options=(opts)
      @default_options = opts.is_a?(Options) ? opts : Options.new(opts)
    end

    def client
      Client.new(@default_options)
    end

    def headers(hash);                                    client.headers(hash); end
    def accept(type);                                     client.accept(type); end
    def auth(value);                                      client.auth(value); end
    def basic_auth(opts);                                 client.basic_auth(opts); end
    def bearer_auth(token);                               client.bearer_auth(token); end
    def cookies(cookies_hash);                            client.cookies(cookies_hash); end
    def encoding(enc);                                    client.encoding(enc); end
    def follow(options = true);                           client.follow(options); end
    def timeout(options);                                 client.timeout(options); end
    def via(host, port = 8080, user = nil, pass = nil, headers = nil)
      client.via(host, port, user, pass, headers)
    end
    def proxy(url, user: nil, pass: nil);                 client.proxy(url, user: user, pass: pass); end
    def verify_ssl(enabled);                              client.verify_ssl(enabled); end
    def nodelay;                                          client.nodelay; end
    def use(*features);                                   client.use(*features); end
    def persistent(origin, timeout: nil, &block);         client.persistent(origin, timeout: timeout, &block); end

    def get(uri, options = {});                           client.get(uri, options); end
    def post(uri, options = {});                          client.post(uri, options); end
    def put(uri, options = {});                           client.put(uri, options); end
    def patch(uri, options = {});                         client.patch(uri, options); end
    def delete(uri, options = {});                        client.delete(uri, options); end
    def head(uri, options = {});                          client.head(uri, options); end
    def options(uri, options = {});                       client.options(uri, options); end
    def trace(uri, options = {});                         client.trace(uri, options); end
    def request(verb, uri, options = {});                 client.request(verb, uri, options); end

    def get_async(uri, options = {});                     client.get_async(uri, options); end
    def post_async(uri, options = {});                    client.post_async(uri, options); end
    def put_async(uri, options = {});                     client.put_async(uri, options); end
    def patch_async(uri, options = {});                   client.patch_async(uri, options); end
    def delete_async(uri, options = {});                  client.delete_async(uri, options); end
    def head_async(uri, options = {});                    client.head_async(uri, options); end
    def options_async(uri, options = {});                 client.options_async(uri, options); end
    def trace_async(uri, options = {});                   client.trace_async(uri, options); end
    def request_async(verb, uri, options = {});           client.request_async(verb, uri, options); end
  end
end
