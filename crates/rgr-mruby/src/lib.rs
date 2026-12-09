//! Lightweight embedded mruby runtime for the `rgr` Rust host.
//!
//! `Vm` owns the embedded C `mrb_state`. Rust capability crates implement
//! [`HostModule`] to bind native functions/classes into the VM via [`Context`].

use std::cell::Cell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
use std::fs;
use std::path::Path;
use std::ptr;
use std::slice;
use std::sync::OnceLock;
use std::time::Instant;

pub use rgr_mruby_sys as sys;
pub use rgr_mruby_sys::args;

/// Errors returned by the embedded mruby runtime.
#[derive(Debug)]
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
    pub fn format_with_backtrace(&self) -> String {
        match self {
            Self::Ruby { message, backtrace } if !backtrace.is_empty() => {
                let mut out = format!("{message}\n");
                for frame in backtrace {
                    out.push_str(&format!("  from {frame}\n"));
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
/// future `rgr-tui`) to bind native APIs into the embedded mruby VM.
pub trait HostModule {
    /// Mount this module's Ruby classes, modules, constants, and functions.
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError>;
}

/// Thin wrapper around an `mrb_value`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Value(sys::mrb_value);

impl Value {
    pub fn nil() -> Self {
        Self(unsafe { sys::rgr_mrb_nil_value() })
    }

    pub fn bool(b: bool) -> Self {
        Self(unsafe { sys::rgr_mrb_bool_value(u8::from(b)) })
    }

    pub fn from_raw(raw: sys::mrb_value) -> Self {
        Self(raw)
    }

    pub fn into_raw(self) -> sys::mrb_value {
        self.0
    }

    pub fn is_nil(self) -> bool {
        unsafe { sys::rgr_mrb_nil_p(self.0) != 0 }
    }

    pub fn is_true(self) -> bool {
        unsafe { sys::rgr_mrb_true_p(self.0) != 0 }
    }

    pub fn is_false(self) -> bool {
        unsafe { sys::rgr_mrb_false_p(self.0) != 0 }
    }

    pub fn as_bool(self) -> Option<bool> {
        if self.is_true() {
            Some(true)
        } else if self.is_false() {
            Some(false)
        } else {
            None
        }
    }

    pub fn is_truthy(self) -> bool {
        unsafe { sys::rgr_mrb_test(self.0) != 0 }
    }

    pub fn is_integer(self) -> bool {
        unsafe { sys::rgr_mrb_integer_p(self.0) != 0 }
    }

    pub fn is_float(self) -> bool {
        unsafe { sys::rgr_mrb_float_p(self.0) != 0 }
    }

    pub fn is_symbol(self) -> bool {
        unsafe { sys::rgr_mrb_symbol_p(self.0) != 0 }
    }

    pub fn is_string(self) -> bool {
        unsafe { sys::rgr_mrb_string_p(self.0) != 0 }
    }

    pub fn is_array(self) -> bool {
        unsafe { sys::rgr_mrb_array_p(self.0) != 0 }
    }

    pub fn is_hash(self) -> bool {
        unsafe { sys::rgr_mrb_hash_p(self.0) != 0 }
    }

    pub fn as_i64(self) -> Option<i64> {
        if self.is_integer() {
            Some(unsafe { sys::rgr_mrb_integer(self.0) })
        } else {
            None
        }
    }

    pub fn as_f64(self) -> Option<f64> {
        if self.is_float() {
            Some(unsafe { sys::rgr_mrb_float(self.0) })
        } else {
            None
        }
    }

    pub fn as_bytes(self) -> Option<Vec<u8>> {
        if !self.is_string() {
            return None;
        }
        unsafe {
            let ptr = sys::rgr_mrb_str_ptr(self.0) as *const u8;
            let len = sys::rgr_mrb_str_len(self.0).max(0) as usize;
            if len == 0 {
                return Some(Vec::new());
            }
            Some(slice::from_raw_parts(ptr, len).to_vec())
        }
    }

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
        drop(unsafe { Box::from_raw(ptr as *mut T) });
    }
}

/// RAII guard restoring mruby's GC arena index on drop.
pub struct ArenaGuard {
    raw: *mut sys::mrb_state,
    idx: c_int,
}

impl Drop for ArenaGuard {
    fn drop(&mut self) {
        unsafe { sys::rgr_mrb_gc_arena_restore(self.raw, self.idx) };
    }
}

/// Handle to a Ruby module or class inside an embedded mruby VM.
#[derive(Copy, Clone)]
pub struct ModuleHandle {
    ctx: Context,
    raw: *mut sys::RClass,
}

impl ModuleHandle {
    pub fn raw(self) -> *mut sys::RClass {
        self.raw
    }

    /// Define a nested module under this module/class.
    pub fn define_module(self, name: &CStr) -> ModuleHandle {
        let raw = unsafe { sys::mrb_define_module_under(self.ctx.raw, self.raw, name.as_ptr()) };
        ModuleHandle { ctx: self.ctx, raw }
    }

    /// Define a nested class under this module/class (defaulting to `Object` superclass).
    pub fn define_class(self, name: &CStr, super_class: Option<ModuleHandle>) -> ModuleHandle {
        let super_raw = super_class
            .map(ModuleHandle::raw)
            .unwrap_or_else(|| unsafe { sys::rgr_mrb_object_class(self.ctx.raw) });
        let raw = unsafe {
            sys::mrb_define_class_under(self.ctx.raw, self.raw, name.as_ptr(), super_raw)
        };
        ModuleHandle { ctx: self.ctx, raw }
    }

    /// Define a nested class configured with `MRB_TT_CDATA` for wrapping Rust `Box<T>` userdata.
    pub fn define_data_class(self, name: &CStr, super_class: Option<ModuleHandle>) -> ModuleHandle {
        let cls = self.define_class(name, super_class);
        unsafe { sys::rgr_mrb_set_instance_tt_cdata(cls.raw) };
        cls
    }

    /// Look up an existing nested class under this module/class.
    pub fn class_get(self, name: &CStr) -> ModuleHandle {
        let raw = unsafe { sys::mrb_class_get_under(self.ctx.raw, self.raw, name.as_ptr()) };
        ModuleHandle { ctx: self.ctx, raw }
    }

    /// Look up an existing nested module under this module/class.
    pub fn module_get(self, name: &CStr) -> ModuleHandle {
        let raw = unsafe { sys::mrb_module_get_under(self.ctx.raw, self.raw, name.as_ptr()) };
        ModuleHandle { ctx: self.ctx, raw }
    }

    /// Define a constant on this module/class.
    pub fn define_const(self, name: &CStr, val: Value) {
        unsafe { sys::mrb_define_const(self.ctx.raw, self.raw, name.as_ptr(), val.into_raw()) };
    }

    /// Fetch a constant defined directly on this module/class, if present.
    pub fn const_get(self, name: &CStr) -> Option<Value> {
        unsafe {
            let mod_val = sys::rgr_mrb_obj_value(self.raw as *mut c_void);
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
        unsafe { sys::mrb_define_method(self.ctx.raw, self.raw, name.as_ptr(), func, aspec) };
    }

    /// Define a class/singleton method on this module/class.
    pub fn define_class_method(self, name: &CStr, func: sys::mrb_func_t, aspec: sys::mrb_aspec) {
        unsafe {
            sys::mrb_define_class_method(self.ctx.raw, self.raw, name.as_ptr(), func, aspec)
        };
    }

    /// Define a module function (`Module.fn` and private instance method).
    pub fn define_module_function(
        self,
        name: &CStr,
        func: sys::mrb_func_t,
        aspec: sys::mrb_aspec,
    ) {
        unsafe {
            sys::mrb_define_module_function(self.ctx.raw, self.raw, name.as_ptr(), func, aspec)
        };
    }
}

/// Non-owning borrowed handle to an active `mrb_state`.
///
/// Passed to [`HostModule::mount`] and constructible inside `extern "C"`
/// native callbacks via [`Context::from_raw`].
#[derive(Copy, Clone)]
pub struct Context {
    raw: *mut sys::mrb_state,
}

impl Context {
    /// Wrap a raw `*mut mrb_state` pointer inside a native C callback.
    ///
    /// # Safety
    /// `raw` must be a valid, live `*mut mrb_state` pointer for the duration of use.
    pub unsafe fn from_raw(raw: *mut sys::mrb_state) -> Self {
        Self { raw }
    }

    /// Return the underlying raw `*mut mrb_state` pointer.
    pub fn raw(self) -> *mut sys::mrb_state {
        self.raw
    }

    /// Save the GC arena index; automatically restored when the returned guard drops.
    pub fn arena_guard(self) -> ArenaGuard {
        let idx = unsafe { sys::rgr_mrb_gc_arena_save(self.raw) };
        ArenaGuard { raw: self.raw, idx }
    }

    /// Handle to Ruby's `StandardError` class.
    pub fn standard_error_class(self) -> ModuleHandle {
        let raw = unsafe { sys::rgr_mrb_standard_error_class(self.raw) };
        ModuleHandle { ctx: self, raw }
    }

    /// Define (or reopen) a top-level Ruby module.
    pub fn define_module(self, name: &CStr) -> ModuleHandle {
        let raw = unsafe { sys::mrb_define_module(self.raw, name.as_ptr()) };
        ModuleHandle { ctx: self, raw }
    }

    /// Define (or reopen) a top-level Ruby class (defaulting to `Object` superclass).
    pub fn define_class(self, name: &CStr, super_class: Option<ModuleHandle>) -> ModuleHandle {
        let super_raw = super_class
            .map(ModuleHandle::raw)
            .unwrap_or_else(|| unsafe { sys::rgr_mrb_object_class(self.raw) });
        let raw = unsafe { sys::mrb_define_class(self.raw, name.as_ptr(), super_raw) };
        ModuleHandle { ctx: self, raw }
    }

    /// Look up an existing top-level Ruby module.
    pub fn module_get(self, name: &CStr) -> ModuleHandle {
        let raw = unsafe { sys::mrb_module_get(self.raw, name.as_ptr()) };
        ModuleHandle { ctx: self, raw }
    }

    /// Look up an existing top-level Ruby class.
    pub fn class_get(self, name: &CStr) -> ModuleHandle {
        let raw = unsafe { sys::mrb_class_get(self.raw, name.as_ptr()) };
        ModuleHandle { ctx: self, raw }
    }

    /// Construct a Ruby `Integer` value.
    pub fn int(self, v: i64) -> Value {
        Value::from_raw(unsafe { sys::rgr_mrb_int_value(self.raw, v) })
    }

    /// Construct a Ruby `Float` value.
    pub fn float(self, v: f64) -> Value {
        Value::from_raw(unsafe { sys::rgr_mrb_float_value(self.raw, v) })
    }

    /// Construct a Ruby `String` value from a Rust `&str`.
    pub fn str(self, s: &str) -> Value {
        self.bytes(s.as_bytes())
    }

    /// Construct a Ruby `String` value from arbitrary bytes (binary safe).
    pub fn bytes(self, data: &[u8]) -> Value {
        let raw = unsafe {
            sys::mrb_str_new(self.raw, data.as_ptr() as *const c_char, data.len() as i64)
        };
        Value::from_raw(raw)
    }

    /// Construct a Ruby `Symbol` value from a C string name.
    pub fn symbol(self, name: &CStr) -> Value {
        let sym = unsafe { sys::mrb_intern_cstr(self.raw, name.as_ptr()) };
        Value::from_raw(unsafe { sys::rgr_mrb_symbol_value(sym) })
    }

    /// Extract the string name of a Ruby `Symbol` value.
    pub fn symbol_name(self, val: Value) -> Option<String> {
        if !val.is_symbol() {
            return None;
        }
        unsafe {
            let sym = sys::rgr_mrb_symbol(val.into_raw());
            let mut len: sys::mrb_int = 0;
            let ptr = sys::mrb_sym_name_len(self.raw, sym, &mut len);
            if ptr.is_null() {
                return None;
            }
            let bytes = slice::from_raw_parts(ptr as *const u8, len.max(0) as usize);
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    }

    /* ---------- Arrays & Hashes ---------- */

    pub fn new_array(self, capacity: usize) -> Value {
        Value::from_raw(unsafe { sys::mrb_ary_new_capa(self.raw, capacity as sys::mrb_int) })
    }

    pub fn array_push(self, array: Value, elem: Value) {
        unsafe { sys::mrb_ary_push(self.raw, array.into_raw(), elem.into_raw()) };
    }

    pub fn array_len(self, array: Value) -> usize {
        if !array.is_array() {
            return 0;
        }
        unsafe { sys::rgr_mrb_ary_len(array.into_raw()).max(0) as usize }
    }

    pub fn array_get(self, array: Value, idx: usize) -> Value {
        Value::from_raw(unsafe {
            sys::rgr_mrb_ary_ref(self.raw, array.into_raw(), idx as sys::mrb_int)
        })
    }

    pub fn new_hash(self, capacity: usize) -> Value {
        Value::from_raw(unsafe { sys::mrb_hash_new_capa(self.raw, capacity as sys::mrb_int) })
    }

    pub fn hash_set(self, hash: Value, key: Value, val: Value) {
        unsafe {
            sys::mrb_hash_set(
                self.raw,
                hash.into_raw(),
                key.into_raw(),
                val.into_raw(),
            )
        };
    }

    pub fn hash_get(self, hash: Value, key: Value) -> Value {
        Value::from_raw(unsafe { sys::mrb_hash_get(self.raw, hash.into_raw(), key.into_raw()) })
    }

    pub fn hash_entries(self, hash: Value) -> Vec<(Value, Value)> {
        if !hash.is_hash() {
            return Vec::new();
        }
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
    pub fn wrap_data<T>(
        self,
        class: ModuleHandle,
        value: T,
        data_type: &'static sys::mrb_data_type,
    ) -> Value {
        let ptr = Box::into_raw(Box::new(value)) as *mut c_void;
        let raw = unsafe { sys::rgr_mrb_data_wrap(self.raw, class.raw(), ptr, data_type) };
        Value::from_raw(raw)
    }

    /// Borrow a mutable reference to the wrapped Rust value inside `obj`.
    ///
    /// # Safety
    /// Caller must ensure no overlapping mutable references to the same `T` exist
    /// and that `T` matches the type stored under `data_type`.
    pub unsafe fn data_mut<'a, T>(
        self,
        obj: Value,
        data_type: &'static sys::mrb_data_type,
    ) -> Option<&'a mut T> {
        let ptr = unsafe { sys::mrb_data_check_get_ptr(self.raw, obj.into_raw(), data_type) };
        if ptr.is_null() {
            None
        } else {
            Some(unsafe { &mut *(ptr as *mut T) })
        }
    }

    /// Take ownership of the wrapped Rust value out of `obj` (setting its `DATA_PTR` to NULL).
    ///
    /// # Safety
    /// `T` must match the type originally stored under `data_type`.
    pub unsafe fn take_data<T>(
        self,
        obj: Value,
        data_type: &'static sys::mrb_data_type,
    ) -> Option<Box<T>> {
        let ptr = unsafe { sys::mrb_data_check_get_ptr(self.raw, obj.into_raw(), data_type) };
        if ptr.is_null() {
            None
        } else {
            unsafe {
                sys::rgr_mrb_data_set_ptr(obj.into_raw(), ptr::null_mut());
                Some(Box::from_raw(ptr as *mut T))
            }
        }
    }

    /* ---------- Callback helpers ---------- */

    /// Retrieve positional arguments passed to the current native callback.
    pub fn args(self) -> Vec<Value> {
        unsafe {
            let argc = sys::mrb_get_argc(self.raw).max(0) as usize;
            if argc == 0 {
                return Vec::new();
            }
            let argv = sys::mrb_get_argv(self.raw);
            slice::from_raw_parts(argv, argc)
                .iter()
                .copied()
                .map(Value::from_raw)
                .collect()
        }
    }

    /// Convert a Ruby value to a Rust `String` via Ruby `to_s`.
    pub fn value_to_string(self, val: Value) -> String {
        let _arena = self.arena_guard();
        let s = Value::from_raw(unsafe { sys::mrb_obj_as_string(self.raw, val.into_raw()) });
        s.to_string_lossy().unwrap_or_default()
    }

    /// Raise an exception of `class` with `msg`.
    ///
    /// Note: diverges via mruby `longjmp`! Make sure any Rust `Drop` values on the
    /// current stack frame are dropped before calling this.
    pub fn raise(self, class: ModuleHandle, msg: &CStr) -> ! {
        unsafe { sys::mrb_raise(self.raw, class.raw(), msg.as_ptr()) }
    }

    /// Raise a Ruby `RuntimeError` (diverges via mruby `longjmp`; drop Rust locals first!).
    pub fn raise_runtime_error(self, msg: &CStr) -> ! {
        unsafe { sys::rgr_mrb_raise_runtime_error(self.raw, msg.as_ptr()) }
    }

    /// Raise a Ruby `ArgumentError` (diverges via mruby `longjmp`; drop Rust locals first!).
    pub fn raise_argument_error(self, msg: &CStr) -> ! {
        unsafe { sys::rgr_mrb_raise_argument_error(self.raw, msg.as_ptr()) }
    }

    /// Raise a Ruby `TypeError` (diverges via mruby `longjmp`; drop Rust locals first!).
    pub fn raise_type_error(self, msg: &CStr) -> ! {
        unsafe { sys::rgr_mrb_raise_type_error(self.raw, msg.as_ptr()) }
    }

    /// Returns `true` if `libmruby.a` was compiled with `MRB_USE_DEBUG_HOOK`.
    pub fn has_eval_guard_support() -> bool {
        unsafe { sys::rgr_mrb_has_debug_hook_support() != 0 }
    }

    /// Arm a bytecode-level execution guard on this VM (`timeout_ms` and/or `max_steps`).
    ///
    /// When the limit is hit (e.g. a pure-Ruby `while true; end` infinite loop),
    /// the hook disarms itself and raises `Rgr::EvalTimeoutError` or
    /// `Rgr::EvalStepLimitError` (falling back to `RuntimeError` if undefined).
    pub fn arm_eval_guard(self, timeout_ms: Option<u64>, max_steps: Option<u64>) {
        let deadline_ns = timeout_ms
            .map(|ms| monotonic_now_ns().saturating_add(ms.saturating_mul(1_000_000)))
            .unwrap_or(0);
        let state = EvalGuardState {
            deadline_ns,
            max_steps: max_steps.unwrap_or(0),
            steps: 0,
        };
        EVAL_GUARD.with(|cell| cell.set(Some(state)));
        unsafe { sys::rgr_mrb_set_code_fetch_hook(self.raw, Some(eval_guard_hook)) };
    }

    /// Disarm any active bytecode-level execution guard on this VM.
    pub fn disarm_eval_guard(self) {
        EVAL_GUARD.with(|cell| cell.set(None));
        unsafe { sys::rgr_mrb_set_code_fetch_hook(self.raw, None) };
    }

    /// Evaluate Ruby source bytes with a custom filename for backtraces.
    pub fn eval_named(self, source: &[u8], filename: &CStr) -> Result<Value, RuntimeError> {
        let cxt = unsafe { sys::mrb_ccontext_new(self.raw) };
        if cxt.is_null() {
            return Err(RuntimeError::CompileContext);
        }

        let val = unsafe {
            sys::mrb_ccontext_filename(self.raw, cxt, filename.as_ptr());
            let result = sys::mrb_load_nstring_cxt(
                self.raw,
                source.as_ptr() as *const c_char,
                source.len(),
                cxt,
            );
            sys::mrb_ccontext_free(self.raw, cxt);
            result
        };

        if let Some(err) = self.take_exception_error() {
            return Err(err);
        }

        Ok(Value::from_raw(val))
    }

    fn take_exception_error(self) -> Option<RuntimeError> {
        unsafe {
            if sys::rgr_mrb_has_exc(self.raw) == 0 {
                return None;
            }
            let _arena = self.arena_guard();
            let exc = sys::rgr_mrb_take_exc(self.raw);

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

            Some(RuntimeError::Ruby { message, backtrace })
        }
    }
}

/// Owned embedded official C mruby virtual machine.
pub struct Vm {
    raw: *mut sys::mrb_state,
}

impl Vm {
    /// Boot a new embedded mruby VM instance.
    pub fn new() -> Result<Self, RuntimeError> {
        let raw = unsafe { sys::mrb_open() };
        if raw.is_null() {
            return Err(RuntimeError::OpenFailed);
        }
        Ok(Self { raw })
    }

    /// Borrow a [`Context`] handle to this VM.
    pub fn ctx(&self) -> Context {
        Context { raw: self.raw }
    }

    /// Mount a Rust host capability module into this VM.
    pub fn mount<M: HostModule>(&self, module: &M) -> Result<&Self, RuntimeError> {
        module.mount(self.ctx())?;
        Ok(self)
    }

    /// Evaluate an inline Ruby source string.
    pub fn eval(&self, source: &str) -> Result<Value, RuntimeError> {
        self.ctx().eval_named(source.as_bytes(), c"-e")
    }

    /// Load and evaluate a Ruby script file, stamping its path for backtraces.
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
}

impl Drop for Vm {
    fn drop(&mut self) {
        unsafe {
            sys::rgr_mrb_set_code_fetch_hook(self.raw, None);
            sys::mrb_close(self.raw);
        }
    }
}

#[derive(Copy, Clone)]
struct EvalGuardState {
    deadline_ns: u64,
    max_steps: u64,
    steps: u64,
}

static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();

fn monotonic_now_ns() -> u64 {
    let epoch = MONOTONIC_EPOCH.get_or_init(Instant::now);
    epoch.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

thread_local! {
    static EVAL_GUARD: Cell<Option<EvalGuardState>> = const { Cell::new(None) };
}

unsafe extern "C" fn eval_guard_hook(
    mrb: *mut sys::mrb_state,
    _irep: *const c_void,
    _pc: *const c_void,
    _regs: *mut sys::mrb_value,
) {
    let triggered: Option<(&CStr, &CStr)> = EVAL_GUARD.with(|cell| {
        let mut st = cell.get()?;
        st.steps = st.steps.saturating_add(1);
        if st.max_steps > 0 && st.steps >= st.max_steps {
            cell.set(None);
            return Some((c"EvalStepLimitError", c"eval exceeded maximum bytecode steps"));
        }
        if st.deadline_ns > 0 && (st.steps & 0x3ff) == 0 && monotonic_now_ns() >= st.deadline_ns {
            cell.set(None);
            return Some((c"EvalTimeoutError", c"eval execution timed out"));
        }
        cell.set(Some(st));
        None
    });

    if let Some((err_name, msg)) = triggered {
        unsafe { sys::rgr_mrb_set_code_fetch_hook(mrb, None) };
        let ctx = unsafe { Context::from_raw(mrb) };
        let obj_cls = unsafe { sys::rgr_mrb_object_class(mrb) };
        let obj_handle = ModuleHandle { ctx, raw: obj_cls };
        if obj_handle.const_get(c"Rgr").is_some() {
            let rgr_mod = ctx.module_get(c"Rgr");
            if rgr_mod.const_get(err_name).is_some() {
                let err_cls = rgr_mod.class_get(err_name);
                ctx.raise(err_cls, msg);
            }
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
}
