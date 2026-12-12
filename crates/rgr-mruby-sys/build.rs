use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn parse_flags_mak(path: &Path) -> (Vec<(String, Option<String>)>, Vec<String>) {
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
                if let Some(def) = token
                    .strip_prefix("-D")
                    .or_else(|| token.strip_prefix("/D"))
                {
                    if let Some((k, v)) = def.split_once('=') {
                        defines.push((k.to_owned(), Some(v.to_owned())));
                    } else if !def.is_empty() {
                        defines.push((def.to_owned(), None));
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("MRUBY_LIBS = ") {
            for token in rest.split_whitespace() {
                if let Some(lib) = token.strip_prefix("-l") {
                    libs.push(lib.to_owned());
                } else if let Some(lib) = token
                    .strip_suffix(".lib")
                    .or_else(|| token.strip_suffix(".LIB"))
                {
                    // Avoid absolute paths; extract bare library stem.
                    if let Some(stem) = Path::new(lib).file_name().and_then(|s| s.to_str()) {
                        libs.push(stem.to_owned());
                    }
                }
            }
        }
    }

    (defines, libs)
}

fn find_mruby_archive(lib_dir: &Path) -> (PathBuf, &'static str) {
    let is_msvc = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    let candidates: &[(&str, &str)] = if is_msvc {
        &[
            ("libmruby.lib", "libmruby"),
            ("mruby.lib", "mruby"),
            ("libmruby.a", "mruby"),
        ]
    } else {
        &[
            ("libmruby.a", "mruby"),
            ("libmruby.lib", "libmruby"),
            ("mruby.lib", "mruby"),
        ]
    };

    for &(filename, link_name) in candidates {
        let candidate = lib_dir.join(filename);
        if candidate.exists() {
            return (candidate, link_name);
        }
    }

    panic!(
        "rgr-mruby-sys: no mruby static archive found in {} (checked libmruby.a / libmruby.lib). \
         Run `make mruby` to build official mruby.",
        lib_dir.display()
    );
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

    let (archive, link_name) = find_mruby_archive(&lib_dir);

    let include_dir = lib_dir.join("..").join("include");
    assert!(
        include_dir.exists(),
        "rgr-mruby-sys: {} does not exist. Run `make mruby` to stage headers.",
        include_dir.display()
    );

    let flags_mak = lib_dir.join("libmruby.flags.mak");
    println!("cargo:rerun-if-changed={}", flags_mak.display());
    println!("cargo:rerun-if-changed={}", archive.display());

    let (defines, libs) = parse_flags_mak(&flags_mak);

    let mut build = cc::Build::new();
    build.file("c/shim.c").include(&include_dir);
    for (key, val) in &defines {
        build.define(key, val.as_deref());
    }
    build.compile("rgr_mruby_shim");

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static={link_name}");
    for lib in libs {
        if lib != "mruby" && lib != "libmruby" {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}
