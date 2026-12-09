use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn parse_flags_mak(path: &Path) -> (Vec<String>, Vec<String>) {
    let text = fs::read_to_string(path).unwrap_or_else(|e| {
        panic!(
            "rgr-mruby-sys: failed to read {} ({e}). Run `make mruby` first.",
            path.display()
        )
    });

    let mut defines = Vec::new();
    let mut libs = Vec::new();

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MRUBY_CFLAGS = ") {
            for token in rest.split_whitespace() {
                if token.starts_with("-D") {
                    defines.push(token.to_owned());
                }
            }
        } else if let Some(rest) = line.strip_prefix("MRUBY_LIBS = ") {
            for token in rest.split_whitespace() {
                if let Some(lib) = token.strip_prefix("-l") {
                    libs.push(lib.to_owned());
                }
            }
        }
    }

    (defines, libs)
}

fn main() {
    println!("cargo:rerun-if-env-changed=MRUBY_LIB_DIR");
    println!("cargo:rerun-if-changed=c/shim.c");

    let lib_dir = PathBuf::from(env::var("MRUBY_LIB_DIR").unwrap_or_else(|_| {
        panic!(
            "rgr-mruby-sys: MRUBY_LIB_DIR is not set. \
             Build mruby via `make mruby` and ensure `.cargo/config.toml` sets MRUBY_LIB_DIR."
        )
    }));

    let archive = lib_dir.join("libmruby.a");
    if !archive.exists() {
        panic!(
            "rgr-mruby-sys: {} does not exist. Run `make mruby` to build official mruby.",
            archive.display()
        );
    }

    let include_dir = lib_dir.join("..").join("include");
    if !include_dir.exists() {
        panic!(
            "rgr-mruby-sys: {} does not exist. Run `make mruby` to stage headers.",
            include_dir.display()
        );
    }

    let flags_mak = lib_dir.join("libmruby.flags.mak");
    println!("cargo:rerun-if-changed={}", flags_mak.display());
    println!("cargo:rerun-if-changed={}", archive.display());

    let (defines, libs) = parse_flags_mak(&flags_mak);

    let mut build = cc::Build::new();
    build.file("c/shim.c").include(&include_dir);
    for def in &defines {
        build.flag(def);
    }
    build.compile("rgr_mruby_shim");

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=mruby");
    for lib in libs {
        if lib != "mruby" {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}
