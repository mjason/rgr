# rgr

Rust multi-crate host embedding the official C **mruby** virtual machine with self-owned, minimal C FFI bindings (no `beni` / no `bindgen`).

Rust owns the process and embeds mruby, mounting native capability crates (e.g. future `rgr-http`, `rgr-tui`, etc.) as `HostModule`s; application/agent logic is written in mruby under `scripts/`.

## Workspace Structure

```text
.
├── Cargo.toml                 # Cargo workspace root
├── .cargo/config.toml         # Auto-configures MRUBY_LIB_DIR for rgr-mruby-sys
├── build_config.rb            # Official mruby C build & mrbgems configuration
├── Makefile                   # Helper targets (`make mruby`, `make test`, `make run`)
├── scripts/
│   └── main.rb                # Default mruby entrypoint
├── vendor/mruby/              # Official mruby C source & build output (gitignored)
└── crates/
    ├── rgr-core/              # Pure Rust kernel types, config, errors
    ├── rgr-mruby-sys/         # Minimal self-owned C FFI + thin C shim (`c/shim.c`) linking `libmruby.a`
    ├── rgr-mruby/             # Safe embedded mruby VM wrapper (`Vm`, `Context`, `Value`, `HostModule`, eval guard)
    ├── rgr-rt/                # Shared Tokio runtime + `Rgr::Loop` event loop & Fiber scheduler + `CancelToken`
    ├── rgr-std/               # `JSON`, `require`/`load`, `Rgr::Docs` (RBS registry), `capture_output`, `Rgr::Host.reboot!`
    ├── rgr-http/              # `wreq`-backed full `http.rb` client (sync streaming + async `Rgr::Loop`)
    ├── rgr-exec/              # Async/sync subprocess execution (`Rgr::Exec.run`/`spawn`, process-group kill, streaming)
    ├── rgr-acp/               # Agent Client Protocol (ACP, JSON-RPC 2.0) over in-process duplex or stdio (`--acp`)
    ├── rgr-tui/               # Declarative `ratatui` Tree Renderer & async terminal events (`Rgr::Tui`)
    └── rgr/                   # Host CLI binary (`rgr`) with Supervisor hot-reboot, `--acp`, and 2-thread `--tui` mode
```

## Quick Start

```bash
# 1. Build official C mruby library (only needed once, or after editing build_config.rb)
make mruby

# 2. Run workspace tests
cargo test --workspace

# 3. Run the default mruby entrypoint (scripts/main.rb)
cargo run

# 4. Run a specific script, inline code, ACP stdio server, or 2-thread TUI
cargo run -- path/to/script.rb
cargo run -- -e 'puts Rgr.version'
cargo run -- --acp scripts/agent.rb
cargo run -- --tui
```

## Adding a New Rust Host Capability Crate (e.g. `rgr-http`, `rgr-tui`)

1. Create `crates/rgr-<name>/` and add it to `[workspace] members` and `[workspace.dependencies]` in `Cargo.toml`.
2. Depend on `rgr-mruby` and implement `rgr_mruby::HostModule` to bind your Rust APIs into the embedded VM via `Context` (and `rgr_mruby::sys` whenever raw C FFI access is needed).
3. Mount it in `crates/rgr/src/main.rs` via `vm.mount(&YourModule)?`.

## Adding C mrbgems

Add `conf.gem ...` entries to `build_config.rb`, then rebuild mruby with `make mruby`.
