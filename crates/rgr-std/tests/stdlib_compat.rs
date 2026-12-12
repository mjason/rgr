//! Integration tests covering newly enabled mruby 4.1.0 core gems and
//! `rgr-std`'s Ruby standard library compatibility layer.

use rgr_mruby::Vm;
use rgr_std::{HostBridge, StdModule};

#[test]
fn core_gems_and_stdlib_compat_work_end_to_end() {
    let vm = Vm::new().expect("open mruby VM");
    vm.mount(&StdModule::new(HostBridge::new()))
        .expect("mount StdModule");

    let tmp_dir = std::env::temp_dir().join(format!(
        "rgr_stdlib_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let tmp_str = tmp_dir.display().to_string();
    let escaped_tmp = serde_json::to_string(&tmp_str).expect("escape tmp path");

    let script = format!(
        r#"
        tmp = {escaped_tmp}
        begin
          # 1. Built-in `require` no-op compatibility
          %w[json fileutils pathname base64 digest digest/sha2 securerandom shellwords uri strscan benchmark time set].each do |feat|
            raise "expected false for builtin require(#{{feat}})" unless require(feat) == false
          end

          # 2. Newly enabled mruby 4.1.0 core gems
          t = Time.utc(2026, 12, 9, 14, 30, 45)
          raise "strftime failed" unless t.strftime("%Y-%m-%d %H:%M:%S") == "2026-12-09 14:30:45"
          raise "iso8601 failed" unless t.iso8601 == "2026-12-09T14:30:45Z"
          t2 = Time.iso8601("2026-12-09T22:30:45+08:00")
          raise "Time.iso8601 tz offset failed: #{{t2.iso8601}}" unless t2.to_i == t.to_i

          s_utf8 = "hello你好"
          raise "Encoding::UTF_8 failed" unless s_utf8.encoding == Encoding::UTF_8 && s_utf8.valid_encoding?
          raise "Integer#chr utf8 failed" unless 0x4F60.chr("UTF-8") == "你"

          rt = Benchmark.realtime {{ 100.times {{ |i| i * i }} }}
          raise "Benchmark.realtime failed" unless rt.is_a?(Float) && rt >= 0.0

          sz = ObjectSpace.memsize_of("a" * 128)
          raise "ObjectSpace.memsize_of failed" unless sz.is_a?(Integer) && sz > 0

          # 3. FileUtils + File.write/readlines/binread/binwrite/empty? + Dir.glob + Pathname
          FileUtils.mkdir_p(File.join(tmp, "a", "b"))
          f1 = File.join(tmp, "a", "hello.txt")
          f2 = File.join(tmp, "a", "b", "nested.rb")
          File.write(f1, "line1\nline2\n")
          File.write(f2, "puts :ok\n")
          raise "File.readlines failed" unless File.readlines(f1, chomp: true) == ["line1", "line2"]
          raise "File.empty? should be false" if File.empty?(f1)

          empty_file = File.join(tmp, "empty.txt")
          FileUtils.touch(empty_file)
          raise "File.empty? should be true" unless File.empty?(empty_file)

          bin_path = File.join(tmp, "raw.bin")
          raw = "\x00\x01\x02\xFF"
          File.binwrite(bin_path, raw)
          raise "binread/binwrite mismatch" unless File.binread(bin_path) == raw

          globbed = Dir.glob("**/*.rb", base: tmp)
          raise "Dir.glob failed: #{{globbed.inspect}}" unless globbed == ["a/b/nested.rb"]
          bracket = Dir["*.txt", base: File.join(tmp, "a")]
          raise "Dir[] failed: #{{bracket.inspect}}" unless bracket == ["hello.txt"]

          p = Pathname(tmp) / "a" / "hello.txt"
          raise "Pathname read failed" unless p.exist? && p.file? && p.read == "line1\nline2\n"
          raise "Pathname extname failed" unless p.extname == ".txt" && p.basename(".txt").to_s == "hello"

          dst_dir = Pathname(tmp) / "copy_dst"
          FileUtils.cp_r(File.join(tmp, "a"), dst_dir.to_s)
          raise "cp_r failed" unless (dst_dir / "b" / "nested.rb").exist?
          FileUtils.mv((dst_dir / "hello.txt").to_s, (dst_dir / "moved.txt").to_s)
          raise "mv failed" unless (dst_dir / "moved.txt").exist? && !(dst_dir / "hello.txt").exist?

          # Defensive cp_r (self-copy, including through symlinked ancestor like macOS /var -> /private/var)
          self_copy_rejected = false
          begin
            FileUtils.cp_r(File.join(tmp, "a"), File.join(tmp, "a", "nested_self"))
          rescue ArgumentError
            self_copy_rejected = true
          end
          raise "cp_r should reject copying into itself" unless self_copy_rejected

          if File.respond_to?(:symlink)
            link_tmp = File.join(tmp, "alias_a")
            File.symlink(File.join(tmp, "a"), link_tmp)
            sym_self_rejected = false
            begin
              FileUtils.cp_r(File.join(tmp, "a"), File.join(link_tmp, "nested_via_symlink"))
            rescue ArgumentError
              sym_self_rejected = true
            end
            raise "cp_r should reject self-copy through symlinked ancestor" unless sym_self_rejected
          end

          mv_enoent = false
          begin
            FileUtils.mv(File.join(tmp, "does_not_exist"), File.join(tmp, "x"))
          rescue Errno::ENOENT
            mv_enoent = true
          end
          raise "mv should raise Errno::ENOENT for missing src" unless mv_enoent

          # Oversized SecureRandom.random_bytes must fail cleanly instead of OOM-aborting
          oversized_rejected = false
          begin
            SecureRandom.random_bytes(1024 * 1024 * 1024)
          rescue RuntimeError
            oversized_rejected = true
          end
          raise "oversized random_bytes should raise RuntimeError" unless oversized_rejected

          # 4. Base64
          enc = Base64.strict_encode64("hello world\x00\xFF")
          raise "Base64 roundtrip failed" unless Base64.strict_decode64(enc) == "hello world\x00\xFF"
          url_enc = Base64.urlsafe_encode64("\xFB\xFF\xFE", padding: false)
          raise "urlsafe_encode64 bad chars: #{{url_enc}}" if url_enc.include?("+") || url_enc.include?("/") || url_enc.include?("=")
          raise "urlsafe_decode64 failed" unless Base64.urlsafe_decode64(url_enc) == "\xFB\xFF\xFE"

          # 5. Digest (known NIST/RFC vectors + .file + incremental)
          sha256_abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
          raise "SHA256 failed" unless Digest::SHA256.hexdigest("abc") == sha256_abc
          inc = Digest::SHA256.new
          inc << "a" << "bc"
          raise "incremental SHA256 failed" unless inc.hexdigest == sha256_abc
          File.write(File.join(tmp, "abc.txt"), "abc")
          raise "Digest::SHA256.file failed" unless Digest::SHA256.file(File.join(tmp, "abc.txt")).hexdigest == sha256_abc
          raise "MD5 failed" unless Digest::MD5.hexdigest("abc") == "900150983cd24fb0d6963f7d28e17f72"
          raise "SHA1 failed" unless Digest::SHA1.hexdigest("abc") == "a9993e364706816aba3e25717850c26c9cd0d89d"

          # 6. SecureRandom
          hex16 = SecureRandom.hex(16)
          raise "SecureRandom.hex bad" unless hex16.length == 32 && hex16 =~ /\A[0-9a-f]{{32}}\z/
          uuid = SecureRandom.uuid
          raise "SecureRandom.uuid bad: #{{uuid}}" unless uuid =~ /\A[0-9a-f]{{8}}-[0-9a-f]{{4}}-4[0-9a-f]{{3}}-[89ab][0-9a-f]{{3}}-[0-9a-f]{{12}}\z/
          an = SecureRandom.alphanumeric(24)
          raise "SecureRandom.alphanumeric bad" unless an.length == 24 && an =~ /\A[0-9A-Za-z]{{24}}\z/
          rn = SecureRandom.random_number(10..20)
          raise "SecureRandom.random_number range bad" unless rn.is_a?(Integer) && rn >= 10 && rn <= 20

          # 7. Shellwords
          escaped = Shellwords.join(["echo", "hello world", "it's ok"])
          raise "Shellwords roundtrip failed" unless Shellwords.split(escaped) == ["echo", "hello world", "it's ok"]

          # 8. URI
          u = URI.parse("https://user:pass@example.com:8443/v1/chat?model=gpt&q=a+b#top")
          raise "URI parse failed" unless u.scheme == "https" && u.user == "user" && u.password == "pass" && u.host == "example.com" && u.port == 8443 && u.path == "/v1/chat" && u.query == "model=gpt&q=a+b" && u.fragment == "top"
          form = URI.encode_www_form([["q", "hello world"], ["lang", "中文"]])
          raise "URI form roundtrip failed" unless URI.decode_www_form(form) == [["q", "hello world"], ["lang", "中文"]]

          # 9. StringScanner
          sc = StringScanner.new("key=123; next=456")
          raise "scan key failed" unless sc.scan(/\w+/) == "key"
          raise "scan = failed" unless sc.scan(/=/) == "="
          raise "scan digits failed" unless sc.scan(/(\d+)/) == "123" && sc[1] == "123"
          raise "scan_until failed" unless sc.scan_until(/next=/) == "; next="
          raise "rest failed" unless sc.rest == "456"

          # 10. RBS doc registered
          raise "missing stdlib rbs" unless Rgr::Docs.list.include?("stdlib") && Rgr::Docs.read("stdlib").include?("module FileUtils")

          "stdlib_ok"
        ensure
          FileUtils.rm_rf(tmp)
        end
        "#
    );

    let out = vm
        .eval(&script)
        .unwrap_or_else(|e| panic!("stdlib_compat test failed:\n{}", e.format_with_backtrace()));
    assert_eq!(out.to_string_lossy().as_deref(), Some("stdlib_ok"));
}

#[test]
fn require_relative_handles_nested_deferred_calls_and_dir_helper() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "rgr_req_rel_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let sub_dir = tmp_dir.join("sub");
    std::fs::create_dir_all(&sub_dir).expect("create sub dir");

    std::fs::write(
        tmp_dir.join("shared.rb"),
        "$shared_loads = ($shared_loads || 0) + 1\nSHARED_DIR = __dir__\n",
    )
    .expect("write shared.rb");

    std::fs::write(
        sub_dir.join("lazy.rb"),
        "LAZY_LOADED = :yes\nLAZY_DIR = __dir__\n",
    )
    .expect("write lazy.rb");

    std::fs::write(
        sub_dir.join("helper.rb"),
        r#"
        require_relative "../shared"
        HELPER_DIR = __dir__

        module SubHelper
          def self.where
            __dir__
          end

          def self.load_lazy
            require_relative "lazy"
          end
        end
        "#,
    )
    .expect("write helper.rb");

    std::fs::write(
        tmp_dir.join("entry.rb"),
        r#"
        ENTRY_DIR = __dir__
        first = require_relative "sub/helper"
        second = require_relative "sub/helper"
        raise "expected true then false" unless first == true && second == false
        "#,
    )
    .expect("write entry.rb");

    let vm = Vm::new().expect("open mruby VM");
    vm.mount(&StdModule::new(HostBridge::new()))
        .expect("mount StdModule");

    let canon_tmp = std::fs::canonicalize(&tmp_dir)
        .expect("canonicalize tmp")
        .display()
        .to_string();
    let canon_sub = std::fs::canonicalize(&sub_dir)
        .expect("canonicalize sub")
        .display()
        .to_string();

    rgr_std::run_entry_file(vm.ctx(), &tmp_dir.join("entry.rb"))
        .unwrap_or_else(|e| panic!("entry.rb failed:\n{}", e.format_with_backtrace()));

    let check = format!(
        r#"
        raise "inline __dir__ should be nil" unless __dir__.nil?
        raise "ENTRY_DIR mismatch: #{{ENTRY_DIR}}" unless ENTRY_DIR == {tmp_q}
        raise "SHARED_DIR mismatch: #{{SHARED_DIR}}" unless SHARED_DIR == {tmp_q}
        raise "HELPER_DIR mismatch: #{{HELPER_DIR}}" unless HELPER_DIR == {sub_q}
        raise "SubHelper.where mismatch: #{{SubHelper.where}}" unless SubHelper.where == {sub_q}
        raise "shared loaded wrong count" unless $shared_loads == 1

        # Deferred require_relative called from a method defined in sub/helper.rb
        # AFTER entry.rb has already finished loading!
        r1 = SubHelper.load_lazy
        r2 = SubHelper.load_lazy
        raise "deferred require_relative failed" unless r1 == true && r2 == false
        raise "LAZY_LOADED missing" unless LAZY_LOADED == :yes
        raise "LAZY_DIR mismatch: #{{LAZY_DIR}}" unless LAZY_DIR == {sub_q}

        "req_rel_ok"
        "#,
        tmp_q = serde_json::to_string(&canon_tmp).expect("quote tmp"),
        sub_q = serde_json::to_string(&canon_sub).expect("quote sub"),
    );

    let res = vm.eval(&check);
    let _ = std::fs::remove_dir_all(&tmp_dir);

    let out = res.unwrap_or_else(|e| panic!("check failed:\n{}", e.format_with_backtrace()));
    assert_eq!(out.to_string_lossy().as_deref(), Some("req_rel_ok"));
}
