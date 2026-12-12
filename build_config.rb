# mruby C library build configuration for rgr.
#
# Run `make mruby` (or `MRUBY_CONFIG=../..build_config.rb rake` inside vendor/mruby)
# to build `vendor/mruby/build/host/lib/libmruby.a` and `libmruby.flags.mak`.
#
# Add upstream or third-party C mrbgems here using `conf.gem`.

# On Windows (RubyInstaller/MSYS2), Ruby prepends `msys64/usr/bin` to ENV["PATH"]
# at boot, which shadows MSVC `link.exe` with GNU coreutils `link.exe`.
# Re-prepend MSVC's bin directory when VCToolsInstallDir is set.
if ENV["VCToolsInstallDir"] && !ENV["VCToolsInstallDir"].empty?
  msvc_bin = File.join(ENV["VCToolsInstallDir"], "bin", "Hostx64", "x64").tr("/", "\\")
  ENV["PATH"] = "#{msvc_bin};#{ENV['PATH']}" if File.directory?(msvc_bin)
end

MRuby::Build.new do |conf|
  conf.toolchain

  # Core standard library gemboxes (includes mruby-regexp, mruby-io, mruby-dir,
  # mruby-socket, mruby-env, mruby-process, mruby-time, mruby-set, mruby-pack,
  # mruby-fiber, mruby-eval, mruby-binding, mruby-bigint, etc.)
  conf.gembox "stdlib"
  conf.gembox "stdlib-ext"
  conf.gembox "stdlib-io"
  conf.gembox "math"
  conf.gembox "metaprog"

  # Bytecode compiler & build flags exporter (`libmruby.flags.mak` for rgr-mruby-sys)
  conf.gem core: "mruby-bin-mrbc"
  conf.gem core: "mruby-bin-config"

  # Additional curated mruby 4.1.0 core gems for agent & scripting ergonomics.
  # Deliberately excluded:
  # - mruby-exit  (exit! calls C exit() and would abruptly terminate the Rust host/TUI)
  # - mruby-sleep (blocking Kernel#sleep would stall the rgr-rt Fiber event loop)
  # - mruby-task  (preemptive timer scheduler conflicts with rgr-rt & eval_guard)
  conf.gem core: "mruby-strftime"
  conf.gem core: "mruby-encoding"
  conf.gem core: "mruby-error"
  conf.gem core: "mruby-benchmark"
  conf.gem core: "mruby-os-memsize"

  # UTF-8 string support (recommended for modern agent text/JSON handling)
  conf.cc.defines << "MRB_UTF8_STRING"

  # Required by rgr's bytecode-level eval_guard (`mrb->code_fetch_hook`)
  conf.cc.defines << "MRB_USE_DEBUG_HOOK"

  # Enable debug info so Ruby stack traces report file names and line numbers
  conf.enable_debug
end
