MRUBY_VERSION ?= 4.1.0
MRUBY_DIR := $(CURDIR)/vendor/mruby
MRUBY_CONFIG := $(CURDIR)/build_config.rb

.PHONY: mruby mruby-clean build test run clean

# Clone (if missing) and build official C mruby + libmruby.flags.mak
mruby:
	@if [ ! -d "$(MRUBY_DIR)" ]; then \
		mkdir -p "$(dir $(MRUBY_DIR))"; \
		git clone --depth 1 --branch "$(MRUBY_VERSION)" https://github.com/mruby/mruby.git "$(MRUBY_DIR)"; \
	fi
	cd "$(MRUBY_DIR)" && MRUBY_CONFIG="$(MRUBY_CONFIG)" rake all build/host/lib/libmruby.flags.mak

mruby-clean:
	@if [ -d "$(MRUBY_DIR)" ]; then \
		cd "$(MRUBY_DIR)" && MRUBY_CONFIG="$(MRUBY_CONFIG)" rake deep_clean; \
	fi

build:
	cargo build --workspace

test:
	cargo test --workspace

run:
	cargo run --

clean:
	cargo clean
