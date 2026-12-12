# frozen_string_literal: true
#
# Standard Ruby compatibility layer for `rgr`:
# - IO.write / IO.binread / IO.binwrite / IO.readlines (inherited by File)
# - File.empty? / File::FNM_DOTMATCH / File::FNM_CASEFOLD
# - Dir.glob / Dir[]
# - FileUtils (mkdir_p, mkdir, rm, rm_f, rm_r, rm_rf, cp, cp_r, mv, touch, pwd, cd)
# - Pathname + Kernel#Pathname
# - Base64
# - Digest::SHA256 / SHA384 / SHA512 / SHA1 / MD5
# - SecureRandom
# - Shellwords (+ String#shellescape, Array#shelljoin)
# - URI
# - StringScanner
# - Time#iso8601 / Time.iso8601

# ---------- IO / File helpers ----------

class IO
  unless methods(false).include?(:write)
    def self.write(path, string, offset = nil, mode: nil)
      str = string.to_s
      if offset
        open_mode = mode || (File.exist?(path) ? "r+" : "w")
        File.open(path, open_mode) do |f|
          f.seek(offset)
          f.write(str)
        end
      else
        open_mode = mode || "w"
        File.open(path, open_mode) { |f| f.write(str) }
      end
    end
  end

  unless methods(false).include?(:binread)
    def self.binread(path, length = nil, offset = nil)
      File.open(path, "rb") do |f|
        f.seek(offset) if offset
        length ? f.read(length) : f.read
      end
    end
  end

  unless methods(false).include?(:binwrite)
    def self.binwrite(path, string, offset = nil, mode: nil)
      str = string.to_s
      if offset
        open_mode = mode || (File.exist?(path) ? "rb+" : "wb")
        File.open(path, open_mode) do |f|
          f.seek(offset)
          f.write(str)
        end
      else
        open_mode = mode || "wb"
        File.open(path, open_mode) { |f| f.write(str) }
      end
    end
  end

  unless methods(false).include?(:readlines)
    def self.readlines(path, chomp: false)
      lines = []
      File.open(path, "r") do |f|
        f.each_line do |line|
          lines << (chomp ? line.chomp : line)
        end
      end
      lines
    end
  end
end

class File
  FNM_DOTMATCH = 0x04 unless const_defined?(:FNM_DOTMATCH)
  FNM_CASEFOLD = 0x08 unless const_defined?(:FNM_CASEFOLD)

  unless respond_to?(:empty?)
    def self.empty?(path)
      zero?(path)
    end
  end
end

# ---------- Dir.glob / Dir[] ----------

class Dir
  unless respond_to?(:glob)
    def self.glob(pattern, flags = 0, base: nil, &block)
      patterns = pattern.is_a?(Array) ? pattern : [pattern]
      base_prefix = nil
      if base
        b = base.to_s.sub(%r{/+\z}, "")
        base_prefix = b.empty? ? "/" : "#{b}/"
      end

      results = []
      patterns.each do |pat|
        p_str = pat.to_s
        full_pat =
          if base_prefix && !p_str.start_with?("/")
            "#{base_prefix}#{p_str}"
          else
            p_str
          end
        matched = Rgr::Native.glob(full_pat, flags.to_i)
        matched.each do |entry|
          if base_prefix && entry.start_with?(base_prefix)
            results << entry[base_prefix.length, entry.length - base_prefix.length]
          else
            results << entry
          end
        end
      end

      if block
        results.each { |m| block.call(m) }
        nil
      else
        results
      end
    end

    def self.[](*patterns, base: nil)
      glob(patterns, 0, base: base)
    end
  end
end

# ---------- FileUtils ----------

module FileUtils
  class << self
    def mkdir_p(list)
      paths = list.is_a?(Array) ? list : [list]
      paths.each do |p|
        ok = Rgr::Native.mkdir_p(p.to_s)
        raise RuntimeError, "FileUtils.mkdir_p failed for `#{p}`" unless ok
      end
      paths.length == 1 ? paths.first.to_s : paths.map(&:to_s)
    end
    alias mkpath mkdir_p
    alias makedirs mkdir_p

    def mkdir(list)
      paths = list.is_a?(Array) ? list : [list]
      paths.each { |p| Dir.mkdir(p.to_s) }
      paths.length == 1 ? paths.first.to_s : paths.map(&:to_s)
    end

    def rm(list, force: false)
      paths = list.is_a?(Array) ? list : [list]
      paths.each do |p|
        s = p.to_s
        if File.exist?(s) || File.symlink?(s)
          File.unlink(s)
        elsif !force
          raise Errno::ENOENT, s
        end
      end
      paths
    end
    alias remove rm

    def rm_f(list)
      rm(list, force: true)
    end
    alias safe_unlink rm_f

    def rm_r(list, force: false)
      paths = list.is_a?(Array) ? list : [list]
      paths.each do |p|
        s = p.to_s
        if !force && !File.exist?(s) && !File.symlink?(s)
          raise Errno::ENOENT, s
        end
        Rgr::Native.rm_rf(s)
      end
      paths
    end

    def rm_rf(list)
      rm_r(list, force: true)
    end
    alias rmtree rm_rf

    def cp(src, dst)
      s = src.to_s
      d = dst.to_s
      target = File.directory?(d) ? File.join(d, File.basename(s)) : d
      Rgr::Native.copy_file(s, target)
      nil
    end
    alias copy cp

    def cp_r(src, dst)
      s = src.to_s
      d = dst.to_s
      if File.directory?(s) && !File.symlink?(s)
        target = File.directory?(d) ? File.join(d, File.basename(s)) : d
        src_real = File.realpath(s)
        dst_real = resolve_real_target(target)
        if dst_real == src_real || dst_real.start_with?("#{src_real}/")
          raise ArgumentError, "cannot copy directory `#{s}` into itself `#{target}`"
        end
        mkdir_p(target)
        Dir.children(s).each do |entry|
          child_src = File.join(s, entry)
          child_dst = File.join(target, entry)
          next if File.symlink?(child_src) && File.directory?(child_src)
          cp_r(child_src, child_dst)
        end
      else
        cp(s, d)
      end
      nil
    end

    def resolve_real_target(path)
      abs = File.expand_path(path)
      return File.realpath(abs) if File.exist?(abs)

      tail = []
      cur = abs
      loop do
        parent = File.dirname(cur)
        base = File.basename(cur)
        break if parent == cur

        tail.unshift(base)
        cur = parent
        return File.join(File.realpath(cur), *tail) if File.exist?(cur)
      end
      abs
    end

    def mv(src, dst)
      s = src.to_s
      d = dst.to_s
      raise Errno::ENOENT, s unless File.exist?(s) || File.symlink?(s)
      target = File.directory?(d) ? File.join(d, File.basename(s)) : d
      begin
        File.rename(s, target)
      rescue SystemCallError => e
        raise e unless File.exist?(s) || File.symlink?(s)
        cp_r(s, target)
        rm_rf(s)
      end
      nil
    end
    alias move mv

    def touch(list)
      paths = list.is_a?(Array) ? list : [list]
      paths.each { |p| Rgr::Native.touch_file(p.to_s) }
      paths
    end

    def pwd
      Dir.pwd
    end
    alias getwd pwd

    def cd(dir, &block)
      Dir.chdir(dir.to_s, &block)
    end
    alias chdir cd
  end
end

# ---------- Pathname ----------

class Pathname
  def initialize(path)
    @path = path.is_a?(Pathname) ? path.to_s.dup : path.to_s
  end

  def to_s
    @path.dup
  end
  alias to_path to_s
  alias to_str to_s

  def inspect
    "#<Pathname:#{@path}>"
  end

  def ==(other)
    other.is_a?(Pathname) && @path == other.to_s
  end
  alias eql? ==

  def <=>(other)
    return nil unless other.is_a?(Pathname)
    @path <=> other.to_s
  end

  def hash
    @path.hash
  end

  def +(other)
    other_str = other.to_s
    return Pathname.new(other_str) if other_str.start_with?("/")
    return Pathname.new(@path) if other_str.empty? || other_str == "."
    return Pathname.new(other_str) if @path.empty? || @path == "."
    Pathname.new(File.join(@path, other_str))
  end
  alias / +

  def join(*parts)
    parts.inject(self) { |acc, part| acc + part }
  end

  def basename(suffix = nil)
    Pathname.new(suffix ? File.basename(@path, suffix) : File.basename(@path))
  end

  def dirname
    Pathname.new(File.dirname(@path))
  end
  alias parent dirname

  def extname
    File.extname(@path)
  end

  def expand_path(dir = nil)
    Pathname.new(dir ? File.expand_path(@path, dir.to_s) : File.expand_path(@path))
  end

  def realpath
    Pathname.new(File.realpath(@path))
  end

  def absolute?
    @path.start_with?("/")
  end

  def relative?
    !absolute?
  end

  def exist?
    File.exist?(@path)
  end

  def file?
    File.file?(@path)
  end

  def directory?
    File.directory?(@path)
  end

  def symlink?
    File.symlink?(@path)
  end

  def empty?
    directory? ? Dir.empty?(@path) : File.empty?(@path)
  end

  def size
    File.size(@path)
  end

  def read(*args)
    File.read(@path, *args)
  end

  def binread(*args)
    File.binread(@path, *args)
  end

  def write(string, offset = nil, mode: nil)
    File.write(@path, string, offset, mode: mode)
  end

  def binwrite(string, offset = nil, mode: nil)
    File.binwrite(@path, string, offset, mode: mode)
  end

  def readlines(chomp: false)
    File.readlines(@path, chomp: chomp)
  end

  def each_line(&block)
    File.open(@path, "r") { |f| f.each_line(&block) }
  end

  def open(mode = "r", &block)
    File.open(@path, mode, &block)
  end

  def mkdir
    Dir.mkdir(@path)
    self
  end

  def mkpath
    FileUtils.mkdir_p(@path)
    self
  end

  def rmtree
    FileUtils.rm_rf(@path)
    self
  end

  def unlink
    File.directory?(@path) ? Dir.rmdir(@path) : File.unlink(@path)
    self
  end
  alias delete unlink

  def rename(to)
    File.rename(@path, to.to_s)
    Pathname.new(to.to_s)
  end

  def children(with_directory = true)
    Dir.children(@path).map do |name|
      with_directory ? Pathname.new(File.join(@path, name)) : Pathname.new(name)
    end
  end

  def entries
    Dir.entries(@path).map { |name| Pathname.new(name) }
  end

  def glob(pattern, flags = 0, &block)
    matches = Dir.glob(pattern, flags, base: @path).map { |m| self + m }
    if block
      matches.each { |p| block.call(p) }
      nil
    else
      matches
    end
  end

  def self.pwd
    new(Dir.pwd)
  end
  class << self
    alias getwd pwd
  end
end

module Kernel
  def Pathname(path)
    path.is_a?(Pathname) ? path : Pathname.new(path)
  end
end

# ---------- Base64 ----------

module Base64
  class << self
    def encode64(bin)
      [bin.to_s].pack("m")
    end

    def strict_encode64(bin)
      [bin.to_s].pack("m").delete("\n")
    end

    def urlsafe_encode64(bin, padding: true)
      str = strict_encode64(bin).tr("+/", "-_")
      padding ? str : str.delete("=")
    end

    def decode64(str)
      str.to_s.unpack("m").first || ""
    end

    def strict_decode64(str)
      s = str.to_s
      if (s.bytesize % 4) != 0 || !(s =~ /\A[A-Za-z0-9+\/]*={0,2}\z/)
        raise ArgumentError, "invalid base64"
      end
      if s.include?("=") && !(s =~ /\A[A-Za-z0-9+\/]+={1,2}\z/)
        raise ArgumentError, "invalid base64"
      end
      s.unpack("m").first || ""
    end

    def urlsafe_decode64(str)
      s = str.to_s.tr("-_", "+/")
      rem = s.bytesize % 4
      if rem == 2
        s = "#{s}=="
      elsif rem == 3
        s = "#{s}="
      elsif rem == 1
        raise ArgumentError, "invalid base64"
      end
      strict_decode64(s)
    end
  end
end

# ---------- Digest ----------

module Digest
  class Base
    def self.algorithm_name
      raise NotImplementedError, "subclass must define algorithm_name"
    end

    def self.digest(data)
      Rgr::Native.digest(algorithm_name, data.to_s)
    end

    def self.hexdigest(data)
      digest(data).unpack("H*").first
    end

    def self.base64digest(data)
      Base64.strict_encode64(digest(data))
    end

    def self.file(path)
      raw = Rgr::Native.digest_file(algorithm_name, path.to_s)
      inst = new
      inst.instance_variable_set(:@prebuilt_digest, raw)
      inst
    end

    def initialize
      @buf = +""
      @prebuilt_digest = nil
    end

    def update(str)
      @prebuilt_digest = nil
      @buf << str.to_s
      self
    end
    alias << update

    def reset
      @buf = +""
      @prebuilt_digest = nil
      self
    end

    def digest(str = nil)
      return self.class.digest(str) unless str.nil?
      @prebuilt_digest || Rgr::Native.digest(self.class.algorithm_name, @buf)
    end

    def hexdigest(str = nil)
      digest(str).unpack("H*").first
    end
    alias to_s hexdigest

    def base64digest(str = nil)
      Base64.strict_encode64(digest(str))
    end

    def ==(other)
      hexdigest == (other.is_a?(Digest::Base) ? other.hexdigest : other.to_s)
    end
  end

  class SHA256 < Base
    def self.algorithm_name = "sha256"
  end

  class SHA384 < Base
    def self.algorithm_name = "sha384"
  end

  class SHA512 < Base
    def self.algorithm_name = "sha512"
  end

  class SHA1 < Base
    def self.algorithm_name = "sha1"
  end

  class MD5 < Base
    def self.algorithm_name = "md5"
  end

  def self.hexencode(str)
    str.to_s.unpack("H*").first
  end
end

# ---------- SecureRandom ----------

module SecureRandom
  ALPHANUMERIC = (
    ("0".."9").to_a + ("A".."Z").to_a + ("a".."z").to_a
  ).freeze

  class << self
    def random_bytes(n = nil)
      len = n.nil? ? 16 : n.to_i
      raise ArgumentError, "negative string size (or size too big)" if len < 0
      Rgr::Native.random_bytes(len)
    end
    alias bytes random_bytes

    def hex(n = nil)
      random_bytes(n).unpack("H*").first
    end

    def base64(n = nil)
      Base64.strict_encode64(random_bytes(n))
    end

    def urlsafe_base64(n = nil, padding = false)
      Base64.urlsafe_encode64(random_bytes(n), padding: padding)
    end

    def uuid
      b = random_bytes(16).unpack("C16")
      b[6] = (b[6] & 0x0f) | 0x40
      b[8] = (b[8] & 0x3f) | 0x80
      format(
        "%02x%02x%02x%02x-%02x%02x-%02x%02x-%02x%02x-%02x%02x%02x%02x%02x%02x",
        *b
      )
    end

    def alphanumeric(n = nil, chars: nil)
      len = n.nil? ? 16 : n.to_i
      raise ArgumentError, "negative string size" if len < 0
      pool = chars ? chars.to_a : ALPHANUMERIC
      raise ArgumentError, "chars must not be empty" if pool.empty?
      pool_size = pool.length
      limit = 256 - (256 % pool_size)
      out = +""
      while out.length < len
        chunk = random_bytes(len - out.length + 8).unpack("C*")
        chunk.each do |byte|
          next if byte >= limit
          out << pool[byte % pool_size].to_s
          break if out.length >= len
        end
      end
      out
    end

    def random_number(n = 0)
      if n.is_a?(Range)
        lo = n.begin
        hi = n.end
        if lo.is_a?(Integer) && hi.is_a?(Integer)
          span = n.exclude_end? ? (hi - lo) : (hi - lo + 1)
          raise ArgumentError, "empty range" if span <= 0
          return lo + random_int_below(span)
        else
          span = hi.to_f - lo.to_f
          raise ArgumentError, "empty range" if span <= 0.0
          return lo.to_f + random_float * span
        end
      end

      if n.nil? || n == 0
        random_float
      elsif n.is_a?(Integer)
        raise ArgumentError, "invalid argument - #{n}" if n < 0
        random_int_below(n)
      else
        f = n.to_f
        raise ArgumentError, "invalid argument - #{n}" if f <= 0.0
        random_float * f
      end
    end
    alias rand random_number

    private

    def random_float
      # 53-bit precision float in [0.0, 1.0)
      hi, lo = random_bytes(8).unpack("NN")
      val = ((hi >> 5) * 67_108_864) + (lo >> 6)
      val.to_f / 9_007_199_254_740_992.0
    end

    def random_int_below(max)
      return 0 if max <= 1
      # Rejection sampling using 64-bit unsigned draws
      max_u64 = 18_446_744_073_709_551_616 # 2**64 (mruby-bigint)
      limit = max_u64 - (max_u64 % max)
      loop do
        hi, lo = random_bytes(8).unpack("NN")
        v = (hi << 32) | lo
        return v % max if v < limit
      end
    end
  end
end

# ---------- Shellwords ----------

module Shellwords
  class << self
    def shellescape(str)
      s = str.to_s
      return "''" if s.empty?
      return s if s =~ /\A[A-Za-z0-9_\-.,:\/@+=]+\z/
      "'#{s.gsub("'", "'\\\\''")}'"
    end
    alias escape shellescape

    def shelljoin(array)
      array.map { |arg| shellescape(arg) }.join(" ")
    end
    alias join shelljoin

    def shellsplit(line)
      words = []
      field = +""
      in_word = false
      quote = nil
      escaped = false
      s = line.to_s
      i = 0
      len = s.length

      while i < len
        ch = s[i]
        i += 1
        if escaped
          field << ch
          in_word = true
          escaped = false
        elsif quote == "'"
          if ch == "'"
            quote = nil
          else
            field << ch
          end
          in_word = true
        elsif quote == '"'
          if ch == "\\" && i < len && %w[$ ` " \\ \n].include?(s[i])
            nxt = s[i]
            i += 1
            field << nxt unless nxt == "\n"
          elsif ch == '"'
            quote = nil
          else
            field << ch
          end
          in_word = true
        else
          case ch
          when "\\"
            escaped = true
            in_word = true
          when "'", '"'
            quote = ch
            in_word = true
          when " ", "\t", "\r", "\n"
            if in_word
              words << field
              field = +""
              in_word = false
            end
          else
            field << ch
            in_word = true
          end
        end
      end

      raise ArgumentError, "Unmatched quote: #{line.inspect}" if quote || escaped
      words << field if in_word
      words
    end
    alias split shellsplit
  end
end

class String
  def shellescape
    Shellwords.shellescape(self)
  end
end

class Array
  def shelljoin
    Shellwords.shelljoin(self)
  end
end

# ---------- URI ----------

module URI
  class InvalidURIError < StandardError; end

  class Generic
    attr_accessor :scheme, :userinfo, :host, :port, :path, :query, :fragment

    def initialize(scheme:, userinfo: nil, host: nil, port: nil, path: "", query: nil, fragment: nil)
      @scheme = scheme
      @userinfo = userinfo
      @host = host
      @port = port || default_port
      @path = path || ""
      @query = query
      @fragment = fragment
    end

    def default_port
      nil
    end

    def user
      return nil unless @userinfo
      @userinfo.split(":", 2).first
    end

    def password
      return nil unless @userinfo && @userinfo.include?(":")
      @userinfo.split(":", 2)[1]
    end

    def request_uri
      p = (@path.nil? || @path.empty?) ? "/" : @path
      @query ? "#{p}?#{@query}" : p
    end

    def to_s
      out = +""
      out << "#{@scheme}:" if @scheme
      if @host
        out << "//"
        out << "#{@userinfo}@" if @userinfo
        out << @host
        out << ":#{@port}" if @port && @port != default_port
      end
      out << @path.to_s
      out << "?#{@query}" if @query
      out << "##{@fragment}" if @fragment
      out
    end

    def ==(other)
      other.is_a?(URI::Generic) && to_s == other.to_s
    end
  end

  class HTTP < Generic
    def default_port = 80
  end

  class HTTPS < HTTP
    def default_port = 443
  end

  class << self
    def encode_www_form_component(str)
      out = +""
      str.to_s.bytes.each do |b|
        if b == 0x20
          out << "+"
        elsif (b >= 0x30 && b <= 0x39) || (b >= 0x41 && b <= 0x5A) || (b >= 0x61 && b <= 0x7A) ||
              b == 0x2D || b == 0x2E || b == 0x5F || b == 0x2A
          out << b.chr
        else
          out << format("%%%02X", b)
        end
      end
      out
    end

    def decode_www_form_component(str)
      s = str.to_s.tr("+", " ")
      bytes = []
      i = 0
      raw = s.bytes
      len = raw.length
      while i < len
        if raw[i] == 0x25 && i + 2 < len
          hex = s.byteslice(i + 1, 2)
          if hex =~ /\A[0-9A-Fa-f]{2}\z/
            bytes << hex.to_i(16)
            i += 3
            next
          end
        end
        bytes << raw[i]
        i += 1
      end
      bytes.pack("C*")
    end

    def encode_www_form(enum)
      pairs = []
      enum.each do |k, v|
        if v.is_a?(Array)
          v.each { |item| pairs << "#{encode_www_form_component(k)}=#{encode_www_form_component(item)}" }
        elsif v.nil?
          pairs << encode_www_form_component(k)
        else
          pairs << "#{encode_www_form_component(k)}=#{encode_www_form_component(v)}"
        end
      end
      pairs.join("&")
    end

    def decode_www_form(str)
      s = str.to_s
      return [] if s.empty?
      s.split("&").map do |part|
        k, v = part.split("=", 2)
        [decode_www_form_component(k || ""), decode_www_form_component(v || "")]
      end
    end

    def parse(uri)
      return uri if uri.is_a?(URI::Generic)
      s = uri.to_s.strip
      m = /\A(?:([A-Za-z][A-Za-z0-9+\-.]*):)?(?:\/\/([^\/?#]*))?([^?#]*)(?:\?([^#]*))?(?:#(.*))?\z/.match(s)
      raise InvalidURIError, "bad URI(is not URI?): #{uri.inspect}" unless m

      scheme = m[1] ? m[1].downcase : nil
      authority = m[2]
      path = m[3] || ""
      query = m[4]
      fragment = m[5]

      userinfo = nil
      host = nil
      port = nil
      if authority
        rest = authority
        if rest.include?("@")
          userinfo, rest = rest.split("@", 2)
        end
        if rest.start_with?("[")
          # IPv6 literal host
          hm = /\A(\[[^\]]+\])(?::(\d+))?\z/.match(rest)
          raise InvalidURIError, "bad URI host: #{uri.inspect}" unless hm
          host = hm[1]
          port = hm[2] ? hm[2].to_i : nil
        elsif rest.include?(":")
          h, p_str = rest.split(":", 2)
          host = h
          port = p_str.empty? ? nil : p_str.to_i
        else
          host = rest
        end
      end

      klass =
        case scheme
        when "http" then URI::HTTP
        when "https" then URI::HTTPS
        else URI::Generic
        end

      klass.new(
        scheme: scheme,
        userinfo: userinfo,
        host: host,
        port: port,
        path: path,
        query: query,
        fragment: fragment
      )
    end
  end
end

# ---------- StringScanner ----------

class StringScanner
  attr_reader :string, :pos

  def initialize(string)
    @string = string.to_s
    @pos = 0
    @prev_pos = nil
    @last_match = nil
    @match_start = nil
    @match_end = nil
    @matched_str = nil
  end

  def pos=(n)
    idx = n.to_i
    idx = 0 if idx < 0
    idx = @string.length if idx > @string.length
    @pos = idx
  end

  def eos?
    @pos >= @string.length
  end

  def bol?
    @pos == 0 || @string[@pos - 1] == "\n"
  end
  alias beginning_of_line? bol?

  def rest
    @string[@pos, @string.length - @pos] || ""
  end

  def rest_size
    @string.length - @pos
  end

  def peek(len)
    @string[@pos, len.to_i] || ""
  end

  def getch
    return nil if eos?
    @prev_pos = @pos
    ch = @string[@pos, 1]
    @match_start = @pos
    @pos += 1
    @match_end = @pos
    @matched_str = ch
    @last_match = nil
    ch
  end

  def scan(pattern)
    match_at_pos(pattern, advance: true)
  end

  def check(pattern)
    match_at_pos(pattern, advance: false)
  end

  def skip(pattern)
    m = scan(pattern)
    m ? m.length : nil
  end

  def scan_until(pattern)
    re = pattern.is_a?(Regexp) ? pattern : Regexp.new(Regexp.escape(pattern.to_s))
    md = re.match(@string, @pos)
    if md
      @prev_pos = @pos
      start_pos = @pos
      @pos = md.end(0)
      @match_start = md.begin(0)
      @match_end = md.end(0)
      @matched_str = md[0]
      @last_match = md
      @string[start_pos, @pos - start_pos]
    else
      clear_match
      nil
    end
  end

  def check_until(pattern)
    re = pattern.is_a?(Regexp) ? pattern : Regexp.new(Regexp.escape(pattern.to_s))
    md = re.match(@string, @pos)
    if md
      @match_start = md.begin(0)
      @match_end = md.end(0)
      @matched_str = md[0]
      @last_match = md
      @string[@pos, md.end(0) - @pos]
    else
      clear_match
      nil
    end
  end

  def skip_until(pattern)
    m = scan_until(pattern)
    m ? m.length : nil
  end

  def matched
    @matched_str
  end

  def matched_size
    @matched_str ? @matched_str.length : nil
  end

  def matched?
    !@matched_str.nil?
  end

  def [](idx)
    if @last_match
      @last_match[idx]
    elsif idx == 0
      @matched_str
    else
      nil
    end
  end

  def captures
    @last_match ? @last_match.captures : nil
  end

  def pre_match
    return nil if @match_start.nil?
    @string[0, @match_start]
  end

  def post_match
    return nil if @match_end.nil?
    @string[@match_end, @string.length - @match_end] || ""
  end

  def unscan
    raise RuntimeError, "unscan failed: previous match record not exist" if @prev_pos.nil?
    @pos = @prev_pos
    @prev_pos = nil
    clear_match
    self
  end

  def reset
    @pos = 0
    @prev_pos = nil
    clear_match
    self
  end

  def terminate
    @pos = @string.length
    clear_match
    self
  end

  private

  def clear_match
    @last_match = nil
    @match_start = nil
    @match_end = nil
    @matched_str = nil
  end

  def match_at_pos(pattern, advance:)
    unless pattern.is_a?(Regexp)
      lit = pattern.to_s
      if @string[@pos, lit.length] == lit
        @prev_pos = @pos if advance
        @match_start = @pos
        @match_end = @pos + lit.length
        @pos = @match_end if advance
        @matched_str = lit
        @last_match = nil
        return lit
      else
        clear_match
        return nil
      end
    end

    src = pattern.source
    # Fast anchored match on the remaining slice avoids O(N^2) scanning when
    # the pattern does not depend on characters before `@pos`.
    if !src.include?("^") && !src.include?("\\A") && !src.include?("\\b") &&
       !src.include?("\\B") && !src.include?("(?<=") && !src.include?("(?<!")
      anchored = Regexp.new("\\A(?:#{src})", pattern.options)
      md = anchored.match(rest)
      if md
        @prev_pos = @pos if advance
        @match_start = @pos
        @match_end = @pos + md[0].length
        @pos = @match_end if advance
        @matched_str = md[0]
        @last_match = md
        return md[0]
      else
        clear_match
        return nil
      end
    end

    md = pattern.match(@string, @pos)
    if md && md.begin(0) == @pos
      @prev_pos = @pos if advance
      @match_start = @pos
      @match_end = md.end(0)
      @pos = @match_end if advance
      @matched_str = md[0]
      @last_match = md
      md[0]
    else
      clear_match
      nil
    end
  end
end

# ---------- Time#iso8601 / Time.iso8601 ----------

class Time
  unless method_defined?(:iso8601)
    def iso8601(fraction_digits = 0)
      base = strftime("%Y-%m-%dT%H:%M:%S")
      frac = ""
      if fraction_digits && fraction_digits > 0
        us = format("%06d", usec)
        frac = ".#{us[0, fraction_digits].ljust(fraction_digits, '0')}"
      end
      tz =
        if utc?
          "Z"
        else
          z = strftime("%z")
          z.length == 5 ? "#{z[0, 3]}:#{z[3, 2]}" : z
        end
      "#{base}#{frac}#{tz}"
    end
    alias xmlschema iso8601
  end

  unless respond_to?(:iso8601)
    def self.iso8601(str)
      m = /\A(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{2}):(\d{2}):(\d{2})(?:\.(\d+))?)?(Z|[+-]\d{2}:?\d{2})?\z/i.match(str.to_s.strip)
      raise ArgumentError, "invalid iso8601 time: #{str.inspect}" unless m

      year = m[1].to_i
      mon = m[2].to_i
      day = m[3].to_i
      hour = (m[4] || 0).to_i
      min = (m[5] || 0).to_i
      sec = (m[6] || 0).to_i
      usec = m[7] ? m[7][0, 6].ljust(6, "0").to_i : 0
      tz = m[8]

      if tz.nil?
        Time.local(year, mon, day, hour, min, sec, usec)
      elsif tz.upcase == "Z"
        Time.utc(year, mon, day, hour, min, sec, usec)
      else
        sign = tz.start_with?("-") ? -1 : 1
        digits = tz[1, tz.length - 1].delete(":")
        offset_sec = sign * (digits[0, 2].to_i * 3600 + digits[2, 2].to_i * 60)
        t = Time.utc(year, mon, day, hour, min, sec, usec) - offset_sec
        t.utc
      end
    end
    class << self
      alias xmlschema iso8601
    end
  end
end
