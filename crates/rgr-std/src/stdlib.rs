//! Native Rust helpers backing Ruby standard library compatibility shims
//! (`Dir.glob`, `FileUtils`, `Digest`, `SecureRandom`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::time::SystemTime;

use glob::{MatchOptions, glob_with};
use md5::Md5;
use rgr_mruby::{Context, ModuleHandle, Value, args, sys};
use sha1::Sha1;
use sha2::{Digest as _, Sha256, Sha384, Sha512};

/// Flag bit matching Ruby's `File::FNM_DOTMATCH` (0x04).
const FNM_DOTMATCH: i64 = 0x04;
/// Flag bit matching Ruby's `File::FNM_CASEFOLD` (0x08).
const FNM_CASEFOLD: i64 = 0x08;
/// Maximum byte length allowed in a single `SecureRandom.random_bytes` call (64 MiB).
const MAX_RANDOM_BYTES: usize = 64 * 1024 * 1024;

/// Register native stdlib helper functions onto `Rgr::Native`.
pub(crate) fn mount_native_helpers(native: ModuleHandle) {
    native.define_module_function(c"glob", native_glob, args::arg(1, 1));
    native.define_module_function(c"random_bytes", native_random_bytes, args::req(1));
    native.define_module_function(c"digest", native_digest, args::req(2));
    native.define_module_function(c"digest_file", native_digest_file, args::req(2));
    native.define_module_function(c"rm_rf", native_rm_rf, args::req(1));
    native.define_module_function(c"copy_file", native_copy_file, args::req(2));
    native.define_module_function(c"touch_file", native_touch_file, args::req(1));
}

fn glob_impl(ctx: Context) -> Result<Vec<String>, String> {
    let call_args = ctx.args();
    let pattern = call_args
        .first()
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "Dir.glob pattern must be a String".to_owned())?;
    let flags = call_args.get(1).and_then(|v| v.as_i64()).unwrap_or(0);

    let options = MatchOptions {
        case_sensitive: (flags & FNM_CASEFOLD) == 0,
        require_literal_separator: true,
        require_literal_leading_dot: (flags & FNM_DOTMATCH) == 0,
    };

    let entries = glob_with(&pattern, options)
        .map_err(|e| format!("invalid glob pattern `{pattern}`: {e}"))?;

    let mut out = Vec::new();
    for entry in entries.flatten() {
        out.push(entry.to_string_lossy().into_owned());
    }
    out.sort();
    Ok(out)
}

unsafe extern "C" fn native_glob(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match glob_impl(ctx) {
        Ok(paths) => {
            let arr = ctx.new_array(paths.len());
            for p in &paths {
                ctx.array_push(arr, ctx.str(p));
            }
            arr.into_raw()
        }
        Err(msg) => ctx.raise_runtime_owned(msg),
    }
}

fn random_bytes_impl(ctx: Context) -> Result<Vec<u8>, String> {
    let call_args = ctx.args();
    let count = call_args
        .first()
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "random_bytes expects a non-negative Integer".to_owned())?;
    let len = usize::try_from(count)
        .map_err(|_| format!("negative string size (or size too big): {count}"))?;
    if len > MAX_RANDOM_BYTES {
        return Err(format!(
            "random_bytes size {len} exceeds maximum limit ({MAX_RANDOM_BYTES} bytes)"
        ));
    }

    let mut buf = Vec::new();
    buf.try_reserve_exact(len)
        .map_err(|e| format!("failed to allocate {len} random bytes: {e}"))?;
    buf.resize(len, 0);
    if len > 0 {
        getrandom::fill(&mut buf).map_err(|e| format!("OS random generator failed: {e}"))?;
    }
    Ok(buf)
}

unsafe extern "C" fn native_random_bytes(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match random_bytes_impl(ctx) {
        Ok(buf) => ctx.bytes(&buf).into_raw(),
        Err(msg) => ctx.raise_runtime_owned(msg),
    }
}

fn compute_digest(algo: &str, data: &[u8]) -> Result<Vec<u8>, String> {
    match algo {
        "sha256" => Ok(Sha256::digest(data).to_vec()),
        "sha384" => Ok(Sha384::digest(data).to_vec()),
        "sha512" => Ok(Sha512::digest(data).to_vec()),
        "sha1" => Ok(Sha1::digest(data).to_vec()),
        "md5" => Ok(Md5::digest(data).to_vec()),
        other => Err(format!("unsupported digest algorithm `{other}`")),
    }
}

fn hash_reader<D: sha2::Digest, R: Read>(mut reader: R) -> Result<Vec<u8>, String> {
    let mut hasher = D::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("failed to read file: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_vec())
}

fn compute_digest_reader<R: Read>(algo: &str, reader: R) -> Result<Vec<u8>, String> {
    match algo {
        "sha256" => hash_reader::<Sha256, _>(reader),
        "sha384" => hash_reader::<Sha384, _>(reader),
        "sha512" => hash_reader::<Sha512, _>(reader),
        "sha1" => hash_reader::<Sha1, _>(reader),
        "md5" => hash_reader::<Md5, _>(reader),
        other => Err(format!("unsupported digest algorithm `{other}`")),
    }
}

fn digest_impl(ctx: Context) -> Result<Vec<u8>, String> {
    let call_args = ctx.args();
    let algo = call_args
        .first()
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "digest expects algorithm name String".to_owned())?;
    let data = call_args
        .get(1)
        .and_then(|v| v.as_bytes())
        .ok_or_else(|| "digest expects data String".to_owned())?;
    compute_digest(&algo, &data)
}

unsafe extern "C" fn native_digest(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match digest_impl(ctx) {
        Ok(bytes) => ctx.bytes(&bytes).into_raw(),
        Err(msg) => ctx.raise_runtime_owned(msg),
    }
}

fn digest_file_impl(ctx: Context) -> Result<Vec<u8>, String> {
    let call_args = ctx.args();
    let algo = call_args
        .first()
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "digest_file expects algorithm name String".to_owned())?;
    let path = call_args
        .get(1)
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "digest_file expects path String".to_owned())?;
    let file = File::open(&path).map_err(|e| format!("cannot open `{path}`: {e}"))?;
    compute_digest_reader(&algo, file)
}

unsafe extern "C" fn native_digest_file(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match digest_file_impl(ctx) {
        Ok(bytes) => ctx.bytes(&bytes).into_raw(),
        Err(msg) => ctx.raise_runtime_owned(msg),
    }
}

fn rm_rf_impl(ctx: Context) -> Result<(), String> {
    let call_args = ctx.args();
    let path_str = call_args
        .first()
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "rm_rf expects a path String".to_owned())?;
    let path = Path::new(&path_str);
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() {
                fs::remove_dir_all(path)
                    .map_err(|e| format!("failed to remove directory `{path_str}`: {e}"))?;
            } else {
                fs::remove_file(path)
                    .map_err(|e| format!("failed to remove file `{path_str}`: {e}"))?;
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("failed to inspect `{path_str}`: {e}")),
    }
}

unsafe extern "C" fn native_rm_rf(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match rm_rf_impl(ctx) {
        Ok(()) => Value::nil().into_raw(),
        Err(msg) => ctx.raise_runtime_owned(msg),
    }
}

fn copy_file_impl(ctx: Context) -> Result<(), String> {
    let call_args = ctx.args();
    let src = call_args
        .first()
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "copy_file expects src path String".to_owned())?;
    let dst = call_args
        .get(1)
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "copy_file expects dst path String".to_owned())?;
    fs::copy(&src, &dst).map_err(|e| format!("failed to copy `{src}` to `{dst}`: {e}"))?;
    Ok(())
}

unsafe extern "C" fn native_copy_file(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match copy_file_impl(ctx) {
        Ok(()) => Value::nil().into_raw(),
        Err(msg) => ctx.raise_runtime_owned(msg),
    }
}

fn touch_file_impl(ctx: Context) -> Result<(), String> {
    let call_args = ctx.args();
    let path_str = call_args
        .first()
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| "touch_file expects a path String".to_owned())?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path_str)
        .map_err(|e| format!("failed to touch `{path_str}`: {e}"))?;
    file.set_modified(SystemTime::now())
        .map_err(|e| format!("failed to update mtime for `{path_str}`: {e}"))?;
    Ok(())
}

unsafe extern "C" fn native_touch_file(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match touch_file_impl(ctx) {
        Ok(()) => Value::nil().into_raw(),
        Err(msg) => ctx.raise_runtime_owned(msg),
    }
}
