# mruby C library build configuration for rgr.
#
# Run `make mruby` (or `MRUBY_CONFIG=../..build_config.rb rake` inside vendor/mruby)
# to build `vendor/mruby/build/host/lib/libmruby.a` and `libmruby.flags.mak`.
#
# Add upstream or third-party C mrbgems here using `conf.gem`.

MRuby::Build.new do |conf|
  conf.toolchain

  # Standard mruby gembox (includes compiler, fiber, print, io, etc.)
  conf.gembox "default"

  # UTF-8 string support (recommended for modern agent text/JSON handling)
  conf.cc.defines << "MRB_UTF8_STRING"

  # Enable debug info so Ruby stack traces report file names and line numbers
  conf.enable_debug

  # Add additional C mrbgems below, e.g.:
  # conf.gem core: "mruby-eval"
  # conf.gem github: "mattn/mruby-json"
end
