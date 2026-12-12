//! Lightweight embedded mruby runtime for the `rgr` Rust host.
//!
//! [`Vm`] owns the embedded C `mrb_state`. Rust capability crates implement
//! [`HostModule`] to bind native functions and classes into the VM via
//! [`Context`].

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt::{self, Write as _};
use std::fs;
use std::path::Path;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// Process-wide lock around mruby 4.1.0's Prism compiler (`mrc_presym.c` uses a
/// static `offset` global during parsing/codegen). Only held during compilation,
/// never during Ruby bytecode execution, so multiple VMs run fully concurrently.
static COMPILE_LOCK: Mutex<()> = Mutex::new(());

fn lock_compiler() -> std::sync::MutexGuard<'static, ()> {
    COMPILE_LOCK
        .lock()
        .expect("mruby compiler lock poisoned by unexpected panic")
}

pub use rgr_mruby_sys as sys;
pub use rgr_mruby_sys::args;

/// Thread-safe cancellation handle for interrupting a guarded mruby evaluation
/// (including pure-Ruby infinite loops) from another thread.
#[derive(Clone, Debug, Default)]
pub struct EvalCancelHandle(Arc<AtomicBool>);

impl EvalCancelHandle {
    /// Create a new uncancelled handle.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Signal cancellation; the guarded mruby VM will raise
    /// `Rgr::EvalCancelledError` within at most 1024 bytecode operations.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Return `true` if [`Self::cancel`] has been called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Errors returned by the embedded mruby runtime.
#[derive(Debug)]
#[non_exhaustive]
pub enum RuntimeError {
    /// `mrb_open()` returned NULL.
    OpenFailed,
    /// Failed to read a `.rb` script file from disk.
    ReadScript {
        path: String,
        source: std::io::Error,
    },
    /// Failed to allocate `mrb_ccontext`.
    CompileContext,
    /// Filename passed to `eval_file` contains an interior NUL byte.
    InvalidFilename(String),
    /// A Ruby exception or syntax error occurred inside mruby.
    Ruby {
        message: String,
        backtrace: Vec<String>,
    },
}

impl RuntimeError {
    /// Format the error together with any captured Ruby backtrace frames.
    #[must_use]
    pub fn format_with_backtrace(&self) -> String {
        match self {
            Self::Ruby { message, backtrace } if !backtrace.is_empty() => {
                let mut out = format!("{message}\n");
                for frame in backtrace {
                    let _ = writeln!(out, "  from {frame}");
                }
                out
            }
            other => other.to_string(),
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenFailed => write!(f, "failed to initialize embedded mruby VM"),
            Self::ReadScript { path, source } => {
                write!(f, "failed to read script `{path}`: {source}")
            }
            Self::CompileContext => write!(f, "failed to allocate mruby compile context"),
            Self::InvalidFilename(path) => {
                write!(f, "invalid script filename `{path}` (contains NUL byte)")
            }
            Self::Ruby { message, .. } => write!(f, "mruby error: {message}"),
        }
    }
}

impl std::error::Error for RuntimeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ReadScript { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Trait implemented by Rust host capability crates (e.g. `rgr-std`, `rgr-http`,
/// `rgr-exec`, `rgr-acp`) to bind native APIs into the embedded mruby VM.
pub trait HostModule {
    /// Mount this module's Ruby classes, modules, constants, and functions.
    ///
    /// # Errors
    /// Returns [`RuntimeError`] if evaluating embedded Ruby definitions fails.
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError>;
}

/// Thin wrapper around an `mrb_value`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Value(sys::mrb_value);

impl Value {
    #[must_use]
    pub fn nil() -> Self {
        // SAFETY: `rgr_mrb_nil_value` returns a pure immediate word-boxed nil.
        Self(unsafe { sys::rgr_mrb_nil_value() })
    }

    #[must_use]
    pub fn bool(b: bool) -> Self {
        // SAFETY: `rgr_mrb_bool_value` returns an immediate word-boxed boolean.
        Self(unsafe { sys::rgr_mrb_bool_value(u8::from(b)) })
    }

    #[must_use]
    pub const fn from_raw(raw: sys::mrb_value) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn into_raw(self) -> sys::mrb_value {
        self.0
    }

    #[must_use]
    pub fn is_nil(self) -> bool {
        // SAFETY: Pure tag inspection on `mrb_value`.
        unsafe { sys::rgr_mrb_nil_p(self.0) != 0 }
    }

    #[must_use]
    pub fn is_true(self) -> bool {
        // SAFETY: Pure tag inspection on `mrb_value`.
        unsafe { sys::rgr_mrb_true_p(self.0) != 0 }
    }

    #[must_use]
    pub fn is_false(self) -> bool {
        // SAFETY: Pure tag inspection on `mrb_value`.
        unsafe { sys::rgr_mrb_false_p(self.0) != 0 }
    }

    #[must_use]
    pub fn as_bool(self) -> Option<bool> {
        if self.is_true() {
            Some(true)
        } else if self.is_false() {
            Some(false)
        } else {
            None
        }
    }

    #[must_use]
    pub fn is_truthy(self) -> bool {
        // SAFETY: Pure tag inspection on `mrb_value`.
        unsafe { sys::rgr_mrb_test(self.0) != 0 }
    }

    #[must_use]
    pub fn is_integer(self) -> bool {
        // SAFETY: Pure tag inspection on `mrb_value`.
        unsafe { sys::rgr_mrb_integer_p(self.0) != 0 }
    }

    #[must_use]
    pub fn is_float(self) -> bool {
        // SAFETY: Pure tag inspection on `mrb_value`.
        unsafe { sys::rgr_mrb_float_p(self.0) != 0 }
    }

    #[must_use]
    pub fn is_symbol(self) -> bool {
        // SAFETY: Pure tag inspection on `mrb_value`.
        unsafe { sys::rgr_mrb_symbol_p(self.0) != 0 }
    }

    #[must_use]
    pub fn is_string(self) -> bool {
        // SAFETY: Pure tag inspection on `mrb_value`.
        unsafe { sys::rgr_mrb_string_p(self.0) != 0 }
    }

    #[must_use]
    pub fn is_array(self) -> bool {
        // SAFETY: Pure tag inspection on `mrb_value`.
        unsafe { sys::rgr_mrb_array_p(self.0) != 0 }
    }

    #[must_use]
    pub fn is_hash(self) -> bool {
        // SAFETY: Pure tag inspection on `mrb_value`.
        unsafe { sys::rgr_mrb_hash_p(self.0) != 0 }
    }

    #[must_use]
    pub fn as_i64(self) -> Option<i64> {
        if self.is_integer() {
            // SAFETY: Tag verified as integer above.
            Some(unsafe { sys::rgr_mrb_integer(self.0) })
        } else {
            None
        }
    }

    #[must_use]
    pub fn as_f64(self) -> Option<f64> {
        if self.is_float() {
            // SAFETY: Tag verified as float above.
            Some(unsafe { sys::rgr_mrb_float(self.0) })
        } else {
            None
        }
    }

    #[must_use]
    pub fn as_bytes(self) -> Option<Vec<u8>> {
        if !self.is_string() {
            return None;
        }
        // SAFETY: Tag verified as string; `RSTRING_PTR` is valid for `RSTRING_LEN` bytes.
        unsafe {
            let ptr = sys::rgr_mrb_str_ptr(self.0).cast::<u8>();
            let len = usize::try_from(sys::rgr_mrb_str_len(self.0)).unwrap_or(0);
            if len == 0 || ptr.is_null() {
                return Some(Vec::new());
            }
            Some(slice::from_raw_parts(ptr, len).to_vec())
        }
    }

    #[must_use]
    pub fn to_string_lossy(self) -> Option<String> {
        self.as_bytes()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// Standard `dfree` callback for `Box<T>` wrapped in mruby `RData`.
///
/// # Safety
/// `ptr` must be null or have been created via `Box::into_raw(Box::new(value))` for the same `T`.
pub unsafe extern "C" fn drop_boxed_data<T>(_mrb: *mut sys::mrb_state, ptr: *mut c_void) {
    if !ptr.is_null() {
        // SAFETY: Caller guarantees `ptr` came from `Box::into_raw` for `T`.
        drop(unsafe { Box::from_raw(ptr.cast::<T>()) });
    }
}

/// RAII guard restoring mruby's GC arena index on drop.
#[derive(Debug)]
pub struct ArenaGuard {
    raw: *mut sys::mrb_state,
    idx: c_int,
}

impl Drop for ArenaGuard {
    fn drop(&mut self) {
        // SAFETY: `self.raw` is a live `mrb_state` borrowed by the scope that created the guard.
        unsafe { sys::rgr_mrb_gc_arena_restore(self.raw, self.idx) };
    }
}

/// Handle to a Ruby module or class inside an embedded mruby VM.
#[derive(Copy, Clone, Debug)]
pub struct ModuleHandle {
    ctx: Context,
    raw: *mut sys::RClass,
}

impl ModuleHandle {
    #[must_use]
    pub const fn raw(self) -> *mut sys::RClass {
        self.raw
    }

    /// Define a nested module under this module/class.
    #[must_use]
    pub fn define_module(self, name: &CStr) -> Self {
        // SAFETY: `self.ctx.raw` and `self.raw` are valid VM pointers; `name` is NUL-terminated.
        let raw = unsafe { sys::mrb_define_module_under(self.ctx.raw, self.raw, name.as_ptr()) };
        Self { ctx: self.ctx, raw }
    }

    /// Define a nested class under this module/class (defaulting to `Object` superclass).
    #[must_use]
    pub fn define_class(self, name: &CStr, super_class: Option<Self>) -> Self {
        let super_raw = super_class.map_or_else(
            // SAFETY: `self.ctx.raw` is a valid `mrb_state`.
            || unsafe { sys::rgr_mrb_object_class(self.ctx.raw) },
            Self::raw,
        );
        // SAFETY: All pointers are valid for this VM and `name` is NUL-terminated.
        let raw = unsafe {
            sys::mrb_define_class_under(self.ctx.raw, self.raw, name.as_ptr(), super_raw)
        };
        Self { ctx: self.ctx, raw }
    }

    /// Define a nested class configured with `MRB_TT_CDATA` for wrapping Rust `Box<T>` userdata.
    #[must_use]
    pub fn define_data_class(self, name: &CStr, super_class: Option<Self>) -> Self {
        let cls = self.define_class(name, super_class);
        // SAFETY: `cls.raw` was just defined on this VM.
        unsafe { sys::rgr_mrb_set_instance_tt_cdata(cls.raw) };
        cls
    }

    /// Look up an existing nested class under this module/class without risking a C `longjmp`.
    #[must_use]
    pub fn class_get(self, name: &CStr) -> Option<Self> {
        // SAFETY: Valid VM and outer `RClass` pointers; `name` is NUL-terminated.
        let raw =
            unsafe { sys::rgr_mrb_try_class_get_under(self.ctx.raw, self.raw, name.as_ptr()) };
        (!raw.is_null()).then_some(Self { ctx: self.ctx, raw })
    }

    /// Look up an existing nested module (or class) under this module/class without risking a C `longjmp`.
    #[must_use]
    pub fn module_get(self, name: &CStr) -> Option<Self> {
        // SAFETY: Valid VM and outer `RClass` pointers; `name` is NUL-terminated.
        let raw =
            unsafe { sys::rgr_mrb_try_module_get_under(self.ctx.raw, self.raw, name.as_ptr()) };
        (!raw.is_null()).then_some(Self { ctx: self.ctx, raw })
    }

    /// Define a constant on this module/class.
    pub fn define_const(self, name: &CStr, val: Value) {
        // SAFETY: Valid VM and `RClass` pointers; `name` is NUL-terminated.
        unsafe { sys::mrb_define_const(self.ctx.raw, self.raw, name.as_ptr(), val.into_raw()) };
    }

    /// Fetch a constant defined directly on this module/class, if present.
    #[must_use]
    pub fn const_get(self, name: &CStr) -> Option<Value> {
        // SAFETY: Valid VM and `RClass` pointers; existence checked before reading.
        unsafe {
            let mod_val = sys::rgr_mrb_obj_value(self.raw.cast::<c_void>());
            let sym = sys::mrb_intern_cstr(self.ctx.raw, name.as_ptr());
            if sys::mrb_const_defined_at(self.ctx.raw, mod_val, sym) == 0 {
                return None;
            }
            Some(Value::from_raw(sys::mrb_const_get(
                self.ctx.raw,
                mod_val,
                sym,
            )))
        }
    }

    /// Define an instance method on this module/class.
    pub fn define_method(self, name: &CStr, func: sys::mrb_func_t, aspec: sys::mrb_aspec) {
        // SAFETY: Valid VM and `RClass` pointers; `name` is NUL-terminated.
        unsafe { sys::mrb_define_method(self.ctx.raw, self.raw, name.as_ptr(), func, aspec) };
    }

    /// Define a class/singleton method on this module/class.
    pub fn define_class_method(self, name: &CStr, func: sys::mrb_func_t, aspec: sys::mrb_aspec) {
        // SAFETY: Valid VM and `RClass` pointers; `name` is NUL-terminated.
        unsafe {
            sys::mrb_define_class_method(self.ctx.raw, self.raw, name.as_ptr(), func, aspec);
        }
    }

    /// Define a module function (`Module.fn` and private instance method).
    pub fn define_module_function(self, name: &CStr, func: sys::mrb_func_t, aspec: sys::mrb_aspec) {
        // SAFETY: Valid VM and `RClass` pointers; `name` is NUL-terminated.
        unsafe {
            sys::mrb_define_module_function(self.ctx.raw, self.raw, name.as_ptr(), func, aspec);
        }
    }
}

/// Non-owning borrowed handle to an active `mrb_state`.
///
/// Passed to [`HostModule::mount`] and constructible inside `extern "C"`
/// native callbacks via [`Context::from_raw`].
#[derive(Copy, Clone, Debug)]
pub struct Context {
    raw: *mut sys::mrb_state,
}

impl Context {
    /// Wrap a raw `*mut mrb_state` pointer inside a native C callback.
    ///
    /// # Safety
    /// `raw` must be a valid, live `*mut mrb_state` pointer for the duration of use.
    #[must_use]
    pub const unsafe fn from_raw(raw: *mut sys::mrb_state) -> Self {
        Self { raw }
    }

    /// Return the underlying raw `*mut mrb_state` pointer.
    #[must_use]
    pub const fn raw(self) -> *mut sys::mrb_state {
        self.raw
    }

    /// Save the GC arena index; automatically restored when the returned guard drops.
    #[must_use]
    pub fn arena_guard(self) -> ArenaGuard {
        // SAFETY: `self.raw` is a live `mrb_state`.
        let idx = unsafe { sys::rgr_mrb_gc_arena_save(self.raw) };
        ArenaGuard { raw: self.raw, idx }
    }

    /// Handle to Ruby's `StandardError` class.
    #[must_use]
    pub fn standard_error_class(self) -> ModuleHandle {
        // SAFETY: `self.raw` is a live `mrb_state`.
        let raw = unsafe { sys::rgr_mrb_standard_error_class(self.raw) };
        ModuleHandle { ctx: self, raw }
    }

    /// Define (or reopen) a top-level Ruby module.
    #[must_use]
    pub fn define_module(self, name: &CStr) -> ModuleHandle {
        // SAFETY: `self.raw` is live and `name` is NUL-terminated.
        let raw = unsafe { sys::mrb_define_module(self.raw, name.as_ptr()) };
        ModuleHandle { ctx: self, raw }
    }

    /// Define (or reopen) a top-level Ruby class (defaulting to `Object` superclass).
    #[must_use]
    pub fn define_class(self, name: &CStr, super_class: Option<ModuleHandle>) -> ModuleHandle {
        let super_raw = super_class.map_or_else(
            // SAFETY: `self.raw` is live.
            || unsafe { sys::rgr_mrb_object_class(self.raw) },
            ModuleHandle::raw,
        );
        // SAFETY: `self.raw` and `super_raw` are valid; `name` is NUL-terminated.
        let raw = unsafe { sys::mrb_define_class(self.raw, name.as_ptr(), super_raw) };
        ModuleHandle { ctx: self, raw }
    }

    /// Look up an existing top-level Ruby module (or class) without risking a C `longjmp`.
    #[must_use]
    pub fn module_get(self, name: &CStr) -> Option<ModuleHandle> {
        // SAFETY: `self.raw` is live and `name` is NUL-terminated.
        let raw =
            unsafe { sys::rgr_mrb_try_module_get_under(self.raw, ptr::null_mut(), name.as_ptr()) };
        (!raw.is_null()).then_some(ModuleHandle { ctx: self, raw })
    }

    /// Look up an existing top-level Ruby class without risking a C `longjmp`.
    #[must_use]
    pub fn class_get(self, name: &CStr) -> Option<ModuleHandle> {
        // SAFETY: `self.raw` is live and `name` is NUL-terminated.
        let raw =
            unsafe { sys::rgr_mrb_try_class_get_under(self.raw, ptr::null_mut(), name.as_ptr()) };
        (!raw.is_null()).then_some(ModuleHandle { ctx: self, raw })
    }

    /// Construct a Ruby `Integer` value.
    #[must_use]
    pub fn int(self, v: i64) -> Value {
        // SAFETY: `self.raw` is live.
        Value::from_raw(unsafe { sys::rgr_mrb_int_value(self.raw, v) })
    }

    /// Construct a Ruby `Float` value.
    #[must_use]
    pub fn float(self, v: f64) -> Value {
        // SAFETY: `self.raw` is live.
        Value::from_raw(unsafe { sys::rgr_mrb_float_value(self.raw, v) })
    }

    /// Construct a Ruby `String` value from a Rust `&str`.
    #[must_use]
    pub fn str(self, s: &str) -> Value {
        self.bytes(s.as_bytes())
    }

    /// Construct a Ruby `String` value from arbitrary bytes (binary safe).
    #[must_use]
    pub fn bytes(self, data: &[u8]) -> Value {
        let len = i64::try_from(data.len()).unwrap_or(i64::MAX);
        // SAFETY: `self.raw` is live and `data` is valid for `len` bytes.
        let raw = unsafe { sys::mrb_str_new(self.raw, data.as_ptr().cast::<c_char>(), len) };
        Value::from_raw(raw)
    }

    /// Construct a Ruby `Symbol` value from a C string name.
    #[must_use]
    pub fn symbol(self, name: &CStr) -> Value {
        // SAFETY: `self.raw` is live and `name` is NUL-terminated.
        let sym = unsafe { sys::mrb_intern_cstr(self.raw, name.as_ptr()) };
        // SAFETY: `sym` is a valid interned symbol id.
        Value::from_raw(unsafe { sys::rgr_mrb_symbol_value(sym) })
    }

    /// Extract the string name of a Ruby `Symbol` value.
    #[must_use]
    pub fn symbol_name(self, val: Value) -> Option<String> {
        if !val.is_symbol() {
            return None;
        }
        // SAFETY: `val` was verified to be a Symbol; `mrb_sym_name_len` writes a valid byte length.
        unsafe {
            let sym = sys::rgr_mrb_symbol(val.into_raw());
            let mut len: sys::mrb_int = 0;
            let ptr = sys::mrb_sym_name_len(self.raw, sym, ptr::from_mut(&mut len));
            if ptr.is_null() {
                return None;
            }
            let byte_len = usize::try_from(len).unwrap_or(0);
            let bytes = slice::from_raw_parts(ptr.cast::<u8>(), byte_len);
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    }

    /* ---------- Arrays & Hashes ---------- */

    #[must_use]
    pub fn new_array(self, capacity: usize) -> Value {
        let cap = sys::mrb_int::try_from(capacity).unwrap_or(sys::mrb_int::MAX);
        // SAFETY: `self.raw` is live.
        Value::from_raw(unsafe { sys::mrb_ary_new_capa(self.raw, cap) })
    }

    pub fn array_push(self, array: Value, elem: Value) {
        // SAFETY: `self.raw` is live.
        unsafe { sys::mrb_ary_push(self.raw, array.into_raw(), elem.into_raw()) };
    }

    #[must_use]
    pub fn array_len(self, array: Value) -> usize {
        if !array.is_array() {
            return 0;
        }
        // SAFETY: `array` was verified to be an Array.
        usize::try_from(unsafe { sys::rgr_mrb_ary_len(array.into_raw()) }).unwrap_or(0)
    }

    #[must_use]
    pub fn array_get(self, array: Value, idx: usize) -> Value {
        let mrb_idx = sys::mrb_int::try_from(idx).unwrap_or(sys::mrb_int::MAX);
        // SAFETY: `self.raw` is live.
        Value::from_raw(unsafe { sys::rgr_mrb_ary_ref(self.raw, array.into_raw(), mrb_idx) })
    }

    #[must_use]
    pub fn new_hash(self, capacity: usize) -> Value {
        let cap = sys::mrb_int::try_from(capacity).unwrap_or(sys::mrb_int::MAX);
        // SAFETY: `self.raw` is live.
        Value::from_raw(unsafe { sys::mrb_hash_new_capa(self.raw, cap) })
    }

    pub fn hash_set(self, hash: Value, key: Value, val: Value) {
        // SAFETY: `self.raw` is live.
        unsafe {
            sys::mrb_hash_set(self.raw, hash.into_raw(), key.into_raw(), val.into_raw());
        }
    }

    #[must_use]
    pub fn hash_get(self, hash: Value, key: Value) -> Value {
        // SAFETY: `self.raw` is live.
        Value::from_raw(unsafe { sys::mrb_hash_get(self.raw, hash.into_raw(), key.into_raw()) })
    }

    #[must_use]
    pub fn hash_entries(self, hash: Value) -> Vec<(Value, Value)> {
        if !hash.is_hash() {
            return Vec::new();
        }
        // SAFETY: `self.raw` is live and `hash` was verified to be a Hash.
        let keys = Value::from_raw(unsafe { sys::mrb_hash_keys(self.raw, hash.into_raw()) });
        let len = self.array_len(keys);
        let mut entries = Vec::with_capacity(len);
        for i in 0..len {
            let k = self.array_get(keys, i);
            let v = self.hash_get(hash, k);
            entries.push((k, v));
        }
        entries
    }

    /* ---------- Typed Rust Userdata (`RData`) ---------- */

    /// Wrap a boxed Rust value into an mruby `RData` instance of `class`.
    ///
    /// `class` must have been created with [`ModuleHandle::define_data_class`], and
    /// `data_type.dfree` should typically be `Some(drop_boxed_data::<T>)`.
    #[must_use]
    pub fn wrap_data<T>(
        self,
        class: ModuleHandle,
        value: T,
        data_type: &'static sys::mrb_data_type,
    ) -> Value {
        let ptr = Box::into_raw(Box::new(value)).cast::<c_void>();
        // SAFETY: `ptr` is owned by the allocated `RData` and released by `data_type.dfree`.
        let raw = unsafe { sys::rgr_mrb_data_wrap(self.raw, class.raw(), ptr, data_type) };
        Value::from_raw(raw)
    }

    /// Borrow a mutable reference to the wrapped Rust value inside `obj`.
    ///
    /// # Safety
    /// Caller must ensure no overlapping mutable references to the same `T` exist
    /// and that `T` matches the type stored under `data_type`.
    #[must_use]
    pub unsafe fn data_mut<'a, T>(
        self,
        obj: Value,
        data_type: &'static sys::mrb_data_type,
    ) -> Option<&'a mut T> {
        // SAFETY: `self.raw` is live; `mrb_data_check_get_ptr` verifies `data_type` matches.
        let ptr = unsafe { sys::mrb_data_check_get_ptr(self.raw, obj.into_raw(), data_type) };
        if ptr.is_null() {
            None
        } else {
            // SAFETY: Non-null pointer verified against `data_type` by mruby; caller upholds aliasing.
            Some(unsafe { &mut *ptr.cast::<T>() })
        }
    }

    /// Take ownership of the wrapped Rust value out of `obj` (setting its `DATA_PTR` to NULL).
    ///
    /// # Safety
    /// `T` must match the type originally stored under `data_type`.
    #[must_use]
    pub unsafe fn take_data<T>(
        self,
        obj: Value,
        data_type: &'static sys::mrb_data_type,
    ) -> Option<Box<T>> {
        // SAFETY: `self.raw` is live; `mrb_data_check_get_ptr` verifies `data_type` matches.
        let ptr = unsafe { sys::mrb_data_check_get_ptr(self.raw, obj.into_raw(), data_type) };
        if ptr.is_null() {
            None
        } else {
            // SAFETY: Clearing `DATA_PTR` prevents double-free when GC later runs `dfree`.
            unsafe {
                sys::rgr_mrb_data_set_ptr(obj.into_raw(), ptr::null_mut());
                Some(Box::from_raw(ptr.cast::<T>()))
            }
        }
    }

    /* ---------- Callback helpers ---------- */

    /// Retrieve positional arguments passed to the current native callback.
    #[must_use]
    pub fn args(self) -> Vec<Value> {
        // SAFETY: Called inside an active mruby C callback frame on `self.raw`.
        unsafe {
            let count = usize::try_from(sys::mrb_get_argc(self.raw)).unwrap_or(0);
            if count == 0 {
                return Vec::new();
            }
            let ptr = sys::mrb_get_argv(self.raw);
            slice::from_raw_parts(ptr, count)
                .iter()
                .copied()
                .map(Value::from_raw)
                .collect()
        }
    }

    /// Convert a Ruby value to a Rust `String` via Ruby `to_s`.
    #[must_use]
    pub fn value_to_string(self, val: Value) -> String {
        let _arena = self.arena_guard();
        // SAFETY: `self.raw` is live.
        let s = Value::from_raw(unsafe { sys::mrb_obj_as_string(self.raw, val.into_raw()) });
        s.to_string_lossy().unwrap_or_default()
    }

    /// Raise an exception of `class` with `msg`.
    ///
    /// Note: diverges via mruby `longjmp`! Ensure all Rust `Drop` locals on the
    /// current stack frame are dropped before calling this.
    pub fn raise(self, class: ModuleHandle, msg: &CStr) -> ! {
        // SAFETY: `self.raw` and `class.raw()` are valid VM pointers; `msg` is NUL-terminated.
        unsafe { sys::mrb_raise(self.raw, class.raw(), msg.as_ptr()) }
    }

    /// Copy `msg` onto a stack buffer, drop the owned `String` BEFORE mruby's
    /// `longjmp`, and raise `class`.
    pub fn raise_owned(self, class: ModuleHandle, msg: String) -> ! {
        let (buf, len) = sanitize_error_message(msg);
        // SAFETY: `buf[..=len]` has no interior NUL bytes and ends with a NUL terminator.
        let cstr = unsafe { CStr::from_bytes_with_nul_unchecked(&buf[..=len]) };
        self.raise(class, cstr)
    }

    /// Raise a Ruby `RuntimeError` (diverges via mruby `longjmp`; drop Rust locals first!).
    pub fn raise_runtime_error(self, msg: &CStr) -> ! {
        // SAFETY: `self.raw` is live and `msg` is NUL-terminated.
        unsafe { sys::rgr_mrb_raise_runtime_error(self.raw, msg.as_ptr()) }
    }

    /// Copy `msg` onto a stack buffer, drop the owned `String` BEFORE mruby's
    /// `longjmp`, and raise `RuntimeError`.
    pub fn raise_runtime_owned(self, msg: String) -> ! {
        let (buf, len) = sanitize_error_message(msg);
        // SAFETY: `buf[..=len]` has no interior NUL bytes and ends with a NUL terminator.
        let cstr = unsafe { CStr::from_bytes_with_nul_unchecked(&buf[..=len]) };
        self.raise_runtime_error(cstr)
    }

    /// Raise a Ruby `ArgumentError` (diverges via mruby `longjmp`; drop Rust locals first!).
    pub fn raise_argument_error(self, msg: &CStr) -> ! {
        // SAFETY: `self.raw` is live and `msg` is NUL-terminated.
        unsafe { sys::rgr_mrb_raise_argument_error(self.raw, msg.as_ptr()) }
    }

    /// Copy `msg` onto a stack buffer, drop the owned `String` BEFORE mruby's
    /// `longjmp`, and raise `ArgumentError`.
    pub fn raise_argument_owned(self, msg: String) -> ! {
        let (buf, len) = sanitize_error_message(msg);
        // SAFETY: `buf[..=len]` has no interior NUL bytes and ends with a NUL terminator.
        let cstr = unsafe { CStr::from_bytes_with_nul_unchecked(&buf[..=len]) };
        self.raise_argument_error(cstr)
    }

    /// Re-raise an existing mruby exception object directly (diverges via mruby
    /// `longjmp`; drop all owned Rust values first!).
    pub fn raise_value(self, exc: Value) -> ! {
        // SAFETY: `self.raw` is live and `exc` is an mruby exception object from this VM.
        unsafe { sys::mrb_exc_raise(self.raw, exc.into_raw()) }
    }

    /// Raise a Ruby `TypeError` (diverges via mruby `longjmp`; drop Rust locals first!).
    pub fn raise_type_error(self, msg: &CStr) -> ! {
        // SAFETY: `self.raw` is live and `msg` is NUL-terminated.
        unsafe { sys::rgr_mrb_raise_type_error(self.raw, msg.as_ptr()) }
    }

    /// Returns `true` if `libmruby.a` was compiled with `MRB_USE_DEBUG_HOOK`.
    #[must_use]
    pub fn has_eval_guard_support() -> bool {
        // SAFETY: Pure compile-time feature query in C shim.
        unsafe { sys::rgr_mrb_has_debug_hook_support() != 0 }
    }

    /// Arm a bytecode-level execution guard on this VM (`timeout_ms` and/or `max_steps`).
    ///
    /// Nested calls push onto a per-VM guard stack so inner guards never clobber
    /// outer guards or other VMs on the same thread. When the limit is hit (e.g.
    /// a pure-Ruby `while true; end` infinite loop), the hook disarms the
    /// triggered guard and raises `Rgr::EvalTimeoutError` or
    /// `Rgr::EvalStepLimitError` (falling back to `RuntimeError` if undefined).
    pub fn arm_eval_guard(self, timeout_ms: Option<u64>, max_steps: Option<u64>) {
        self.arm_eval_guard_inner(timeout_ms, max_steps, None);
    }

    /// Arm a bytecode-level execution guard with an external [`EvalCancelHandle`]
    /// (checked every 1024 bytecode ops so pure-Ruby infinite loops abort in
    /// sub-millisecond time when cancelled from another thread).
    pub fn arm_eval_guard_with_cancel(
        self,
        timeout_ms: Option<u64>,
        max_steps: Option<u64>,
        cancel: EvalCancelHandle,
    ) {
        self.arm_eval_guard_inner(timeout_ms, max_steps, Some(cancel));
    }

    fn arm_eval_guard_inner(
        self,
        timeout_ms: Option<u64>,
        max_steps: Option<u64>,
        cancel: Option<EvalCancelHandle>,
    ) {
        let deadline_ns = timeout_ms.map_or(0, |ms| {
            monotonic_now_ns().saturating_add(ms.saturating_mul(1_000_000))
        });
        let state = EvalGuardState {
            mrb_addr: self.raw as usize,
            deadline_ns,
            max_steps: max_steps.unwrap_or(0),
            steps: 0,
            paused: false,
            cancel,
        };
        EVAL_GUARDS.with(|stack| stack.borrow_mut().push(state));
        // SAFETY: `self.raw` is live; `eval_guard_hook` is a valid C hook function.
        unsafe { sys::rgr_mrb_set_code_fetch_hook(self.raw, Some(eval_guard_hook)) };
    }

    /// Temporarily pause the active execution guard for this VM (e.g. while
    /// yielding out of a guarded Fiber into the event-loop scheduler). Returns
    /// `true` if a guard was active and paused, so the caller knows to call
    /// [`Self::resume_eval_guard`].
    #[must_use]
    pub fn pause_eval_guard(self) -> bool {
        let addr = self.raw as usize;
        let did_pause = EVAL_GUARDS.with(|stack| {
            let mut guards = stack.borrow_mut();
            let Some(st) = guards.iter_mut().rev().find(|g| g.mrb_addr == addr) else {
                return false;
            };
            if st.paused {
                return false;
            }
            st.paused = true;
            true
        });
        if did_pause {
            // SAFETY: `self.raw` is live.
            unsafe { sys::rgr_mrb_set_code_fetch_hook(self.raw, None) };
        }
        did_pause
    }

    /// Resume a previously paused execution guard for this VM.
    pub fn resume_eval_guard(self) {
        let addr = self.raw as usize;
        let should_resume = EVAL_GUARDS.with(|stack| {
            let mut guards = stack.borrow_mut();
            let Some(st) = guards.iter_mut().rev().find(|g| g.mrb_addr == addr) else {
                return false;
            };
            if !st.paused {
                return false;
            }
            st.paused = false;
            true
        });
        if should_resume {
            // SAFETY: `self.raw` is live; `eval_guard_hook` is a valid C hook function.
            unsafe { sys::rgr_mrb_set_code_fetch_hook(self.raw, Some(eval_guard_hook)) };
        }
    }

    /// Disarm the topmost bytecode-level execution guard for this VM, restoring
    /// the hook state of any enclosing outer guard on the same VM.
    pub fn disarm_eval_guard(self) {
        let addr = self.raw as usize;
        let outer_active = EVAL_GUARDS.with(|stack| {
            let mut guards = stack.borrow_mut();
            if let Some(pos) = guards.iter().rposition(|g| g.mrb_addr == addr) {
                guards.remove(pos);
            }
            guards
                .iter()
                .rev()
                .find(|g| g.mrb_addr == addr)
                .is_some_and(|g| !g.paused)
        });
        let hook = outer_active.then_some(eval_guard_hook as _);
        // SAFETY: `self.raw` is live; `hook` is either `None` or a valid C hook function.
        unsafe { sys::rgr_mrb_set_code_fetch_hook(self.raw, hook) };
    }

    /// Define a global constant (e.g. `ARGV`).
    pub fn define_global_const(self, name: &CStr, value: Value) {
        // SAFETY: `self.raw` is live and `name` is NUL-terminated.
        unsafe { sys::mrb_define_global_const(self.raw, name.as_ptr(), value.into_raw()) };
    }

    /// Set a Ruby global variable (e.g. `c"$0"`).
    pub fn set_global(self, name: &CStr, value: Value) {
        // SAFETY: `self.raw` is live and `name` is NUL-terminated.
        unsafe {
            let sym = sys::mrb_intern_cstr(self.raw, name.as_ptr());
            sys::mrb_gv_set(self.raw, sym, value.into_raw());
        }
    }

    /// Inspect a Ruby value into a Rust `String` (clearing any exception from `#inspect`).
    #[must_use]
    pub fn inspect(self, value: Value) -> String {
        let _arena = self.arena_guard();
        // SAFETY: `self.raw` is live; temporary Ruby string is scoped to `_arena`.
        unsafe {
            let inspected = Value::from_raw(sys::mrb_inspect(self.raw, value.into_raw()));
            if sys::rgr_mrb_has_exc(self.raw) != 0 {
                sys::rgr_mrb_clear_exc(self.raw);
                return self.value_to_string(value);
            }
            inspected
                .to_string_lossy()
                .unwrap_or_else(|| self.value_to_string(value))
        }
    }

    /// Compile and evaluate Ruby source bytes with a custom filename, returning
    /// either the resulting [`Value`] or [`EvalRawError`] so callers like
    /// `Kernel#require` can re-raise the original Ruby exception object via
    /// [`Context::raise_value`].
    ///
    /// Note: The returned [`Value`] remains registered in the caller's current
    /// mruby GC arena. Callers evaluating in a loop should scope each iteration
    /// with [`Context::arena_guard`].
    ///
    /// # Errors
    /// Returns [`EvalRawError::RubyException`] when Ruby raised an exception, or
    /// [`EvalRawError::Runtime`] if allocating the compile context failed.
    pub fn eval_named_raw_exc(self, source: &[u8], filename: &CStr) -> Result<Value, EvalRawError> {
        // SAFETY: `self.raw` is live.
        let cxt = unsafe { sys::mrb_ccontext_new(self.raw) };
        if cxt.is_null() {
            return Err(EvalRawError::Runtime(RuntimeError::CompileContext));
        }

        // Phase 1: Compile under `COMPILE_LOCK` (`no_exec = true`) so concurrent VMs
        // cannot race on mruby-compiler's static presym offset.
        let proc_val = {
            let _guard = lock_compiler();
            // SAFETY: `cxt` is non-null, `filename` is NUL-terminated, `source` is valid for its len.
            unsafe {
                sys::mrb_ccontext_filename(self.raw, cxt, filename.as_ptr());
                sys::rgr_mrb_ccontext_set_no_exec(cxt, 1);
                let compiled = sys::mrb_load_nstring_cxt(
                    self.raw,
                    source.as_ptr().cast::<c_char>(),
                    source.len(),
                    cxt,
                );
                sys::mrb_ccontext_free(self.raw, cxt);
                compiled
            }
        };

        // SAFETY: `self.raw` is live.
        if unsafe { sys::rgr_mrb_has_exc(self.raw) != 0 } {
            let exc = Value::from_raw(unsafe { sys::rgr_mrb_take_exc(self.raw) });
            return Err(EvalRawError::RubyException(exc));
        }

        // Phase 2: Execute compiled `RProc` outside `COMPILE_LOCK`.
        // SAFETY: `proc_val` was produced by `mrb_load_nstring_cxt` with `no_exec = 1`.
        let val = unsafe { sys::rgr_mrb_top_run_proc(self.raw, proc_val) };
        if unsafe { sys::rgr_mrb_has_exc(self.raw) != 0 } {
            let exc = Value::from_raw(unsafe { sys::rgr_mrb_take_exc(self.raw) });
            return Err(EvalRawError::RubyException(exc));
        }

        Ok(Value::from_raw(val))
    }

    /// Evaluate Ruby source bytes with a custom filename for backtraces.
    ///
    /// Note: The returned [`Value`] remains registered in the caller's current
    /// mruby GC arena. Callers evaluating in a loop should scope each iteration
    /// with [`Context::arena_guard`].
    ///
    /// # Errors
    /// Returns [`RuntimeError::CompileContext`] if allocating `mrb_ccontext` fails,
    /// or [`RuntimeError::Ruby`] if parsing or execution raises an exception.
    pub fn eval_named(self, source: &[u8], filename: &CStr) -> Result<Value, RuntimeError> {
        match self.eval_named_raw_exc(source, filename) {
            Ok(val) => Ok(val),
            Err(EvalRawError::Runtime(err)) => Err(err),
            Err(EvalRawError::RubyException(exc)) => {
                Err(self.format_exception_value(exc.into_raw()))
            }
        }
    }

    fn format_exception_value(self, exc: sys::mrb_value) -> RuntimeError {
        // SAFETY: `self.raw` is live; all temporary Ruby values are scoped by `_arena`.
        unsafe {
            let _arena = self.arena_guard();
            let inspected = Value::from_raw(sys::mrb_inspect(self.raw, exc));
            let message = inspected
                .to_string_lossy()
                .unwrap_or_else(|| "unknown mruby exception".to_owned());

            let mut backtrace = Vec::new();
            let sym_bt = sys::mrb_intern_cstr(self.raw, c"backtrace".as_ptr());
            let bt_val = sys::mrb_funcall_argv(self.raw, exc, sym_bt, 0, ptr::null());
            if sys::rgr_mrb_has_exc(self.raw) != 0 {
                sys::rgr_mrb_clear_exc(self.raw);
            } else if sys::rgr_mrb_array_p(bt_val) != 0 {
                let len = sys::rgr_mrb_ary_len(bt_val);
                for i in 0..len {
                    let elem = Value::from_raw(sys::rgr_mrb_ary_ref(self.raw, bt_val, i));
                    if let Some(frame) = elem.to_string_lossy() {
                        backtrace.push(frame);
                    }
                }
            }

            RuntimeError::Ruby { message, backtrace }
        }
    }

    fn take_exception_error(self) -> Option<RuntimeError> {
        // SAFETY: `self.raw` is live.
        unsafe {
            if sys::rgr_mrb_has_exc(self.raw) == 0 {
                return None;
            }
            let exc = sys::rgr_mrb_take_exc(self.raw);
            Some(self.format_exception_value(exc))
        }
    }
}

const RAISE_MSG_BUF_LEN: usize = 2048;

fn sanitize_error_message(msg: String) -> ([u8; RAISE_MSG_BUF_LEN], usize) {
    let mut buf = [0u8; RAISE_MSG_BUF_LEN];
    let mut len = 0;
    for &b in msg.as_bytes().iter().take(RAISE_MSG_BUF_LEN - 1) {
        buf[len] = if b == 0 { b' ' } else { b };
        len += 1;
    }
    buf[len] = 0;
    drop(msg);
    (buf, len)
}

/// Owned embedded official C mruby virtual machine.
#[derive(Debug)]
pub struct Vm {
    raw: *mut sys::mrb_state,
}

impl Vm {
    /// Boot a new embedded mruby VM instance.
    ///
    /// # Errors
    /// Returns [`RuntimeError::OpenFailed`] if `mrb_open()` returns NULL.
    pub fn new() -> Result<Self, RuntimeError> {
        // SAFETY: `mrb_open` initializes a fresh, independent `mrb_state`.
        let raw = unsafe { sys::mrb_open() };
        if raw.is_null() {
            return Err(RuntimeError::OpenFailed);
        }
        Ok(Self { raw })
    }

    /// Borrow a [`Context`] handle to this VM.
    #[must_use]
    pub const fn ctx(&self) -> Context {
        Context { raw: self.raw }
    }

    /// Mount a Rust host capability module into this VM.
    ///
    /// # Errors
    /// Propagates any [`RuntimeError`] from [`HostModule::mount`].
    pub fn mount<M: HostModule>(&self, module: &M) -> Result<&Self, RuntimeError> {
        module.mount(self.ctx())?;
        Ok(self)
    }

    /// Evaluate an inline Ruby source string.
    ///
    /// # Errors
    /// Returns [`RuntimeError`] on parse or runtime failure.
    pub fn eval(&self, source: &str) -> Result<Value, RuntimeError> {
        self.ctx().eval_named(source.as_bytes(), c"-e")
    }

    /// Load and evaluate a Ruby script file, stamping its path for backtraces.
    ///
    /// # Errors
    /// Returns [`RuntimeError`] if reading the file fails, the path contains a
    /// NUL byte, or evaluating the script raises an exception.
    pub fn eval_file<P: AsRef<Path>>(&self, path: P) -> Result<Value, RuntimeError> {
        let path = path.as_ref();
        let display_path = path.display().to_string();
        let source = fs::read(path).map_err(|source| RuntimeError::ReadScript {
            path: display_path.clone(),
            source,
        })?;
        let c_filename = CString::new(display_path.as_str())
            .map_err(|_| RuntimeError::InvalidFilename(display_path))?;
        self.ctx().eval_named(&source, &c_filename)
    }

    /// Open an exclusive persistent interactive REPL session bound to this VM.
    ///
    /// Taking `&mut self` guarantees at most one active [`ReplSession`] per
    /// [`Vm`] so top-level local variable slots (including `_`) cannot be
    /// aliased or corrupted by concurrent sessions.
    ///
    /// # Errors
    /// Returns [`RuntimeError::CompileContext`] if allocating the REPL compile
    /// context fails.
    pub fn repl_session(&mut self, filename: &CStr) -> Result<ReplSession<'_>, RuntimeError> {
        let _guard = lock_compiler();
        // SAFETY: `self.raw` is live and `filename` is NUL-terminated.
        let raw = unsafe { sys::rgr_repl_new(self.raw, filename.as_ptr()) };
        if raw.is_null() {
            return Err(RuntimeError::CompileContext);
        }
        Ok(ReplSession { vm: self, raw })
    }
}

/// Error returned by [`Context::eval_named_raw_exc`].
#[derive(Debug)]
#[non_exhaustive]
pub enum EvalRawError {
    /// Ruby raised an exception object (already cleared from `mrb->exc`).
    RubyException(Value),
    /// Host-side runtime error before Ruby execution.
    Runtime(RuntimeError),
}

/// Outcome of evaluating a snippet in [`ReplSession`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ReplOutcome {
    /// Expression evaluated successfully; holds its `#inspect` string (also saved in `_`).
    Value(String),
    /// Code has an unclosed block/string/paren/heredoc; prompt for more lines.
    Incomplete,
    /// Parse error on complete input.
    SyntaxError {
        line: i32,
        column: i32,
        message: String,
    },
    /// Runtime Ruby exception raised while evaluating the snippet.
    Exception(RuntimeError),
}

/// Persistent interactive REPL session tied to a [`Vm`].
#[derive(Debug)]
pub struct ReplSession<'vm> {
    vm: &'vm Vm,
    raw: *mut sys::rgr_repl_state,
}

impl ReplSession<'_> {
    /// Evaluate a Ruby snippet inside this persistent REPL session.
    #[must_use]
    pub fn eval(&mut self, code: &str) -> ReplOutcome {
        let ctx = self.vm.ctx();
        let _arena = ctx.arena_guard();
        let mut proc_val = Value::nil().into_raw();
        let mut err_line: c_int = 0;
        let mut err_col: c_int = 0;
        let mut err_buf = [0u8; 512];

        let compile_status = {
            let _guard = lock_compiler();
            // SAFETY: `self.raw` is valid for the lifetime of `ReplSession`, `code` is valid
            // for `code.len()`, and all output pointers are valid stack locals.
            unsafe {
                sys::rgr_repl_compile(
                    self.raw,
                    code.as_ptr().cast::<c_char>(),
                    code.len(),
                    &raw mut proc_val,
                    &raw mut err_line,
                    &raw mut err_col,
                    err_buf.as_mut_ptr().cast::<c_char>(),
                    err_buf.len(),
                )
            }
        };

        match compile_status {
            0 => {}
            1 => return ReplOutcome::Incomplete,
            _ => {
                let end = err_buf
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(err_buf.len());
                let message = String::from_utf8_lossy(&err_buf[..end]).into_owned();
                return ReplOutcome::SyntaxError {
                    line: err_line,
                    column: err_col,
                    message,
                };
            }
        }

        let line_count =
            c_int::try_from(code.bytes().filter(|&b| b == b'\n').count() + 1).unwrap_or(1);
        let mut out_val = Value::nil().into_raw();
        // SAFETY: `proc_val` was just compiled by `rgr_repl_compile` while `_arena` pins it.
        let run_status =
            unsafe { sys::rgr_repl_run(self.raw, proc_val, line_count, &raw mut out_val) };

        if run_status == 0 {
            ReplOutcome::Value(ctx.inspect(Value::from_raw(out_val)))
        } else {
            let err = ctx.take_exception_error().unwrap_or(RuntimeError::Ruby {
                message: "unknown mruby exception".to_owned(),
                backtrace: Vec::new(),
            });
            ReplOutcome::Exception(err)
        }
    }
}

impl Drop for ReplSession<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was allocated by `rgr_repl_new` and freed once while `self.vm` is live.
        unsafe { sys::rgr_repl_free(self.raw) };
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        let addr = self.raw as usize;
        EVAL_GUARDS.with(|stack| stack.borrow_mut().retain(|g| g.mrb_addr != addr));
        // SAFETY: `self.raw` is uniquely owned by this `Vm` and closed exactly once.
        unsafe {
            sys::rgr_mrb_set_code_fetch_hook(self.raw, None);
            sys::mrb_close(self.raw);
        }
    }
}

#[derive(Clone)]
struct EvalGuardState {
    mrb_addr: usize,
    deadline_ns: u64,
    max_steps: u64,
    steps: u64,
    paused: bool,
    cancel: Option<EvalCancelHandle>,
}

static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();

fn monotonic_now_ns() -> u64 {
    let epoch = MONOTONIC_EPOCH.get_or_init(Instant::now);
    u64::try_from(epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

thread_local! {
    static EVAL_GUARDS: RefCell<Vec<EvalGuardState>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "C" fn eval_guard_hook(
    mrb: *mut sys::mrb_state,
    _irep: *const c_void,
    _pc: *const c_void,
    _regs: *mut sys::mrb_value,
) {
    let addr = mrb as usize;
    let triggered: Option<(&CStr, &CStr)> = EVAL_GUARDS.with(|stack| {
        let mut guards = stack.borrow_mut();
        let pos = guards.iter().rposition(|g| g.mrb_addr == addr)?;
        let st = &mut guards[pos];
        if st.paused {
            return None;
        }
        st.steps = st.steps.saturating_add(1);
        if st.steps.is_multiple_of(1024)
            && st
                .cancel
                .as_ref()
                .is_some_and(EvalCancelHandle::is_cancelled)
        {
            st.paused = true;
            return Some((c"EvalCancelledError", c"eval cancelled by host"));
        }
        if st.max_steps > 0 && st.steps >= st.max_steps {
            st.paused = true;
            return Some((
                c"EvalStepLimitError",
                c"eval exceeded maximum bytecode steps",
            ));
        }
        if st.deadline_ns > 0
            && st.steps.is_multiple_of(1024)
            && monotonic_now_ns() >= st.deadline_ns
        {
            st.paused = true;
            return Some((c"EvalTimeoutError", c"eval execution timed out"));
        }
        None
    });

    if let Some((err_name, msg)) = triggered {
        // SAFETY: `mrb` is live inside its own VM dispatch loop; disarm hook before raising.
        unsafe { sys::rgr_mrb_set_code_fetch_hook(mrb, None) };
        let ctx = unsafe { Context::from_raw(mrb) };
        if let Some(rgr_mod) = ctx.module_get(c"Rgr")
            && let Some(err_cls) = rgr_mod.class_get(err_name)
        {
            ctx.raise(err_cls, msg);
        }
        ctx.raise_runtime_error(msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_basic_mruby_expression() {
        let vm = Vm::new().expect("open mruby VM");
        let result = vm.eval("20 + 22").expect("eval ruby");
        assert_eq!(result.as_i64(), Some(42));
    }

    #[test]
    fn captures_ruby_exception_with_message_and_backtrace() {
        let vm = Vm::new().expect("open mruby VM");
        let err = vm.eval("raise 'boom'").unwrap_err();
        let rendered = err.format_with_backtrace();
        assert!(rendered.contains("boom"), "unexpected error: {rendered}");
        assert!(rendered.contains("-e:1"), "missing backtrace: {rendered}");
    }

    #[test]
    fn supports_hash_and_array_interop() {
        let vm = Vm::new().expect("open mruby VM");
        let val = vm.eval("{ a: [1, 'two'] }").expect("eval hash");
        assert!(val.is_hash());
        let entries = vm.ctx().hash_entries(val);
        assert_eq!(entries.len(), 1);
        assert_eq!(vm.ctx().symbol_name(entries[0].0).as_deref(), Some("a"));
        assert!(entries[0].1.is_array());
        assert_eq!(vm.ctx().array_len(entries[0].1), 2);
    }

    #[test]
    fn repl_session_persists_locals_underscore_and_detects_multiline() {
        let mut vm = Vm::new().expect("open mruby VM");
        let mut repl = vm.repl_session(c"(test-irb)").expect("open repl session");

        match repl.eval("x = 20") {
            ReplOutcome::Value(v) => assert_eq!(v, "20"),
            other => panic!("expected Value(20), got {other:?}"),
        }
        match repl.eval("x + 22") {
            ReplOutcome::Value(v) => assert_eq!(v, "42"),
            other => panic!("expected Value(42), got {other:?}"),
        }
        match repl.eval("_ * 2") {
            ReplOutcome::Value(v) => assert_eq!(v, "84"),
            other => panic!("expected Value(84) via `_`, got {other:?}"),
        }
        assert!(matches!(
            repl.eval("def double(n)"),
            ReplOutcome::Incomplete
        ));
        match repl.eval("def double(n)\n  n * 2\nend") {
            ReplOutcome::Value(v) => assert_eq!(v, ":double"),
            other => panic!("expected Value(:double), got {other:?}"),
        }
        match repl.eval("double(21)") {
            ReplOutcome::Value(v) => assert_eq!(v, "42"),
            other => panic!("expected Value(42), got {other:?}"),
        }
        assert!(matches!(
            repl.eval("1 + )"),
            ReplOutcome::SyntaxError { .. }
        ));
        assert!(matches!(
            repl.eval("raise 'oops'"),
            ReplOutcome::Exception(_)
        ));
    }

    #[test]
    fn module_and_class_lookups_return_none_safely_and_guards_nest() {
        let vm = Vm::new().expect("open mruby VM");
        let ctx = vm.ctx();

        assert!(ctx.module_get(c"NonExistentMod").is_none());
        assert!(ctx.class_get(c"NonExistentCls").is_none());

        vm.eval("NOT_A_MOD = 123").expect("define int const");
        assert!(ctx.module_get(c"NOT_A_MOD").is_none());
        assert!(ctx.class_get(c"NOT_A_MOD").is_none());

        // Nested eval guards keep outer guard armed after inner guard disarms.
        ctx.arm_eval_guard(None, Some(5000));
        ctx.arm_eval_guard(None, Some(50_000));
        ctx.disarm_eval_guard();
        let err = vm
            .eval("loop {}")
            .expect_err("outer guard should still stop infinite loop");
        assert!(err.to_string().contains("maximum bytecode steps"));
        ctx.disarm_eval_guard();
    }

    #[test]
    fn eval_guard_with_cancel_interrupts_infinite_loop_from_another_thread() {
        let vm = Vm::new().expect("open mruby VM");
        let ctx = vm.ctx();
        let cancel = EvalCancelHandle::new();
        let trigger = cancel.clone();

        let join = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            trigger.cancel();
        });

        let start = Instant::now();
        ctx.arm_eval_guard_with_cancel(Some(5_000), None, cancel);
        let err = vm
            .eval("while true; end")
            .expect_err("external cancel handle should interrupt infinite loop");
        ctx.disarm_eval_guard();
        join.join().expect("cancel thread finished");

        assert!(
            err.to_string().contains("eval cancelled by host"),
            "unexpected error: {err}"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "cancel took too long: {:?}",
            start.elapsed()
        );
    }
}
