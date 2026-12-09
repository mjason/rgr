# Default mruby entrypoint for rgr.
# All agent logic lives in mruby; Rust crates expose native capabilities.

Rgr.log("rgr kernel v#{Rgr::VERSION} booted (mruby #{MRUBY_VERSION})")
puts "Hello from mruby #{MRUBY_DESCRIPTION}!"
