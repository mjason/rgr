//! Lightweight embedded mruby runtime for the `rgr` Rust host.
//!
//! `Vm` owns the embedded C `mrb_state`. Rust capability crates implement
//! [`HostModule`] to bind native functions/classes into the VM via [`Context`].

use std::ffi::{CStr, CString, c_char, c_int};
use std::fmt;
use std::fs;
use std::path::Path;
use std::ptr;
use std::slice;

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

/// Trait implemented by Rust host capability crates (e.g. `rgr-std`, future
/// `rgr-http`, `rgr-tui`) to bind native APIs into the embedded mruby VM.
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

    pub fn is_truthy(self) -> bool {
        unsafe { sys::rgr_mrb_test(self.0) != 0 }
    }

    pub fn as_i64(self) -> Option<i64> {
        unsafe {
            if sys::rgr_mrb_integer_p(self.0) != 0 {
                Some(sys::rgr_mrb_integer(self.0))
            } else {
                None
            }
        }
    }

    pub fn as_f64(self) -> Option<f64> {
        unsafe {
            if sys::rgr_mrb_float_p(self.0) != 0 {
                Some(sys::rgr_mrb_float(self.0))
            } else {
                None
            }
        }
    }

    pub fn as_str_bytes(self) -> Option<&'static [u8]> {
        unsafe {
            if sys::rgr_mrb_string_p(self.0) == 0 {
                return None;
            }
            let ptr = sys::rgr_mrb_str_ptr(self.0) as *const u8;
            let len = sys::rgr_mrb_str_len(self.0).max(0) as usize;
            if len == 0 {
                return Some(&[]);
            }
            Some(slice::from_raw_parts(ptr, len))
        }
    }

    pub fn to_string_lossy(self) -> Option<String> {
        self.as_str_bytes()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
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

    /// Define a constant on this module/class.
    pub fn define_const(self, name: &CStr, val: Value) {
        unsafe { sys::mrb_define_const(self.ctx.raw, self.raw, name.as_ptr(), val.into_raw()) };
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
        let raw = unsafe { sys::mrb_str_new(self.raw, s.as_ptr() as *const c_char, s.len() as i64) };
        Value::from_raw(raw)
    }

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
        self.eval_named(source.as_bytes(), c"-e")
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
        self.eval_named(&source, &c_filename)
    }

    fn eval_named(&self, source: &[u8], filename: &CStr) -> Result<Value, RuntimeError> {
        let ctx = self.ctx();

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

        if let Some(err) = ctx.take_exception_error() {
            return Err(err);
        }

        Ok(Value::from_raw(val))
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        unsafe { sys::mrb_close(self.raw) };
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
}
