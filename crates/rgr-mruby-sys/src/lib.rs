//! Minimal, self-owned C FFI bindings to official `libmruby.a`.
//!
//! No `bindgen` or third-party wrapper dependencies — only direct `extern "C"`
//! declarations to mruby's `MRB_API` plus a small ABI-checked C shim (`c/shim.c`)
//! for `static inline` helpers and macros.

#![allow(non_camel_case_types)]

use core::ffi::{c_char, c_int, c_void};

/// Opaque mruby interpreter state (`mrb_state`).
#[repr(C)]
#[derive(Debug)]
pub struct mrb_state {
    _private: [u8; 0],
}

/// Opaque Ruby class/module struct (`struct RClass`).
#[repr(C)]
#[derive(Debug)]
pub struct RClass {
    _private: [u8; 0],
}

/// Opaque mruby compile context (`mrb_ccontext`).
#[repr(C)]
#[derive(Debug)]
pub struct mrb_ccontext {
    _private: [u8; 0],
}

/// Opaque persistent REPL session state (`rgr_repl_state`).
#[repr(C)]
#[derive(Debug)]
pub struct rgr_repl_state {
    _private: [u8; 0],
}

/// Word-boxed `mrb_value` (size statically verified in `c/shim.c`).
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct mrb_value {
    pub w: usize,
}

/// Descriptor for typed native userdata wrapped in mruby `RData`.
#[repr(C)]
#[derive(Debug)]
pub struct mrb_data_type {
    pub struct_name: *const c_char,
    pub dfree: Option<unsafe extern "C" fn(mrb: *mut mrb_state, ptr: *mut c_void)>,
}

// SAFETY: `mrb_data_type` holds only immutable static C string and function pointers.
unsafe impl Sync for mrb_data_type {}

pub type mrb_int = i64;
pub type mrb_float = f64;
pub type mrb_sym = u32;
pub type mrb_aspec = u32;
pub type mrb_func_t = unsafe extern "C" fn(mrb: *mut mrb_state, self_val: mrb_value) -> mrb_value;
pub type rgr_mrb_code_fetch_hook_t = unsafe extern "C" fn(
    mrb: *mut mrb_state,
    irep: *const c_void,
    pc: *const c_void,
    regs: *mut mrb_value,
);

/// Method arity specification helpers (matching `MRB_ARGS_*` macros in `mruby.h`).
pub mod args {
    use super::mrb_aspec;

    #[must_use]
    pub const fn none() -> mrb_aspec {
        0
    }

    #[must_use]
    pub const fn req(n: u32) -> mrb_aspec {
        (n & 0x1f) << 18
    }

    #[must_use]
    pub const fn opt(n: u32) -> mrb_aspec {
        (n & 0x1f) << 13
    }

    #[must_use]
    pub const fn arg(required: u32, optional: u32) -> mrb_aspec {
        req(required) | opt(optional)
    }

    #[must_use]
    pub const fn rest() -> mrb_aspec {
        1 << 12
    }

    #[must_use]
    pub const fn any() -> mrb_aspec {
        rest()
    }

    #[must_use]
    pub const fn block() -> mrb_aspec {
        1
    }
}

unsafe extern "C" {
    /* ---------- Official mruby MRB_API ---------- */

    pub fn mrb_open() -> *mut mrb_state;
    pub fn mrb_close(mrb: *mut mrb_state);

    pub fn mrb_define_module(mrb: *mut mrb_state, name: *const c_char) -> *mut RClass;
    pub fn mrb_define_module_under(
        mrb: *mut mrb_state,
        outer: *mut RClass,
        name: *const c_char,
    ) -> *mut RClass;
    pub fn mrb_define_class(
        mrb: *mut mrb_state,
        name: *const c_char,
        super_class: *mut RClass,
    ) -> *mut RClass;
    pub fn mrb_define_class_under(
        mrb: *mut mrb_state,
        outer: *mut RClass,
        name: *const c_char,
        super_class: *mut RClass,
    ) -> *mut RClass;

    pub fn mrb_class_get(mrb: *mut mrb_state, name: *const c_char) -> *mut RClass;
    pub fn mrb_class_get_under(
        mrb: *mut mrb_state,
        outer: *mut RClass,
        name: *const c_char,
    ) -> *mut RClass;
    pub fn mrb_module_get(mrb: *mut mrb_state, name: *const c_char) -> *mut RClass;
    pub fn mrb_module_get_under(
        mrb: *mut mrb_state,
        outer: *mut RClass,
        name: *const c_char,
    ) -> *mut RClass;

    pub fn mrb_define_const(
        mrb: *mut mrb_state,
        cla: *mut RClass,
        name: *const c_char,
        val: mrb_value,
    );
    pub fn mrb_define_global_const(mrb: *mut mrb_state, name: *const c_char, val: mrb_value);
    pub fn mrb_gv_set(mrb: *mut mrb_state, sym: mrb_sym, val: mrb_value);
    pub fn mrb_const_get(mrb: *mut mrb_state, mod_val: mrb_value, id: mrb_sym) -> mrb_value;
    pub fn mrb_const_defined_at(mrb: *mut mrb_state, mod_val: mrb_value, id: mrb_sym) -> u8;
    pub fn mrb_define_method(
        mrb: *mut mrb_state,
        cla: *mut RClass,
        name: *const c_char,
        func: mrb_func_t,
        aspec: mrb_aspec,
    );
    pub fn mrb_define_class_method(
        mrb: *mut mrb_state,
        cla: *mut RClass,
        name: *const c_char,
        func: mrb_func_t,
        aspec: mrb_aspec,
    );
    pub fn mrb_define_module_function(
        mrb: *mut mrb_state,
        cla: *mut RClass,
        name: *const c_char,
        func: mrb_func_t,
        aspec: mrb_aspec,
    );

    pub fn mrb_get_argc(mrb: *mut mrb_state) -> mrb_int;
    pub fn mrb_get_argv(mrb: *mut mrb_state) -> *const mrb_value;
    pub fn mrb_get_arg1(mrb: *mut mrb_state) -> mrb_value;

    pub fn mrb_intern_cstr(mrb: *mut mrb_state, s: *const c_char) -> mrb_sym;
    pub fn mrb_sym_name_len(mrb: *mut mrb_state, sym: mrb_sym, lenp: *mut mrb_int)
    -> *const c_char;
    pub fn mrb_funcall_argv(
        mrb: *mut mrb_state,
        val: mrb_value,
        name: mrb_sym,
        argc: mrb_int,
        argv: *const mrb_value,
    ) -> mrb_value;

    pub fn mrb_str_new(mrb: *mut mrb_state, p: *const c_char, len: mrb_int) -> mrb_value;
    pub fn mrb_str_new_cstr(mrb: *mut mrb_state, s: *const c_char) -> mrb_value;
    pub fn mrb_obj_as_string(mrb: *mut mrb_state, obj: mrb_value) -> mrb_value;
    pub fn mrb_inspect(mrb: *mut mrb_state, obj: mrb_value) -> mrb_value;

    pub fn mrb_ary_new(mrb: *mut mrb_state) -> mrb_value;
    pub fn mrb_ary_new_capa(mrb: *mut mrb_state, capa: mrb_int) -> mrb_value;
    pub fn mrb_ary_push(mrb: *mut mrb_state, array: mrb_value, value: mrb_value);

    pub fn mrb_hash_new(mrb: *mut mrb_state) -> mrb_value;
    pub fn mrb_hash_new_capa(mrb: *mut mrb_state, capa: mrb_int) -> mrb_value;
    pub fn mrb_hash_set(mrb: *mut mrb_state, hash: mrb_value, key: mrb_value, val: mrb_value);
    pub fn mrb_hash_get(mrb: *mut mrb_state, hash: mrb_value, key: mrb_value) -> mrb_value;
    pub fn mrb_hash_keys(mrb: *mut mrb_state, hash: mrb_value) -> mrb_value;
    pub fn mrb_hash_size(mrb: *mut mrb_state, hash: mrb_value) -> mrb_int;

    pub fn mrb_data_get_ptr(
        mrb: *mut mrb_state,
        obj: mrb_value,
        dtype: *const mrb_data_type,
    ) -> *mut c_void;
    pub fn mrb_data_check_get_ptr(
        mrb: *mut mrb_state,
        obj: mrb_value,
        dtype: *const mrb_data_type,
    ) -> *mut c_void;

    pub fn mrb_raise(mrb: *mut mrb_state, c: *mut RClass, msg: *const c_char) -> !;
    pub fn mrb_exc_raise(mrb: *mut mrb_state, exc: mrb_value) -> !;

    pub fn mrb_ccontext_new(mrb: *mut mrb_state) -> *mut mrb_ccontext;
    pub fn mrb_ccontext_free(mrb: *mut mrb_state, cxt: *mut mrb_ccontext);
    pub fn mrb_ccontext_filename(
        mrb: *mut mrb_state,
        cxt: *mut mrb_ccontext,
        s: *const c_char,
    ) -> *const c_char;

    pub fn mrb_load_nstring_cxt(
        mrb: *mut mrb_state,
        s: *const c_char,
        len: usize,
        cxt: *mut mrb_ccontext,
    ) -> mrb_value;

    /* ---------- Thin C shim helpers (c/shim.c) ---------- */

    pub fn rgr_mrb_nil_value() -> mrb_value;
    pub fn rgr_mrb_true_value() -> mrb_value;
    pub fn rgr_mrb_false_value() -> mrb_value;
    pub fn rgr_mrb_bool_value(b: u8) -> mrb_value;
    pub fn rgr_mrb_int_value(mrb: *mut mrb_state, v: mrb_int) -> mrb_value;
    pub fn rgr_mrb_float_value(mrb: *mut mrb_state, v: mrb_float) -> mrb_value;
    pub fn rgr_mrb_symbol_value(sym: mrb_sym) -> mrb_value;
    pub fn rgr_mrb_obj_value(p: *mut c_void) -> mrb_value;

    pub fn rgr_mrb_nil_p(v: mrb_value) -> u8;
    pub fn rgr_mrb_true_p(v: mrb_value) -> u8;
    pub fn rgr_mrb_false_p(v: mrb_value) -> u8;
    pub fn rgr_mrb_test(v: mrb_value) -> u8;
    pub fn rgr_mrb_integer_p(v: mrb_value) -> u8;
    pub fn rgr_mrb_float_p(v: mrb_value) -> u8;
    pub fn rgr_mrb_symbol_p(v: mrb_value) -> u8;
    pub fn rgr_mrb_string_p(v: mrb_value) -> u8;
    pub fn rgr_mrb_array_p(v: mrb_value) -> u8;
    pub fn rgr_mrb_hash_p(v: mrb_value) -> u8;

    pub fn rgr_mrb_integer(v: mrb_value) -> mrb_int;
    pub fn rgr_mrb_float(v: mrb_value) -> mrb_float;
    pub fn rgr_mrb_symbol(v: mrb_value) -> mrb_sym;
    pub fn rgr_mrb_str_ptr(v: mrb_value) -> *const c_char;
    pub fn rgr_mrb_str_len(v: mrb_value) -> mrb_int;
    pub fn rgr_mrb_ary_len(v: mrb_value) -> mrb_int;
    pub fn rgr_mrb_ary_ref(mrb: *mut mrb_state, ary: mrb_value, idx: mrb_int) -> mrb_value;

    pub fn rgr_mrb_set_instance_tt_cdata(klass: *mut RClass);
    pub fn rgr_mrb_data_wrap(
        mrb: *mut mrb_state,
        klass: *mut RClass,
        ptr: *mut c_void,
        dtype: *const mrb_data_type,
    ) -> mrb_value;
    pub fn rgr_mrb_data_set_ptr(obj: mrb_value, ptr: *mut c_void);

    pub fn rgr_mrb_object_class(mrb: *mut mrb_state) -> *mut RClass;
    pub fn rgr_mrb_standard_error_class(mrb: *mut mrb_state) -> *mut RClass;
    pub fn rgr_mrb_try_class_get_under(
        mrb: *mut mrb_state,
        outer: *mut RClass,
        name: *const c_char,
    ) -> *mut RClass;
    pub fn rgr_mrb_try_module_get_under(
        mrb: *mut mrb_state,
        outer: *mut RClass,
        name: *const c_char,
    ) -> *mut RClass;
    pub fn rgr_mrb_gc_arena_save(mrb: *mut mrb_state) -> c_int;
    pub fn rgr_mrb_gc_arena_restore(mrb: *mut mrb_state, idx: c_int);

    pub fn rgr_mrb_has_exc(mrb: *mut mrb_state) -> u8;
    pub fn rgr_mrb_take_exc(mrb: *mut mrb_state) -> mrb_value;
    pub fn rgr_mrb_clear_exc(mrb: *mut mrb_state);

    pub fn rgr_mrb_raise_runtime_error(mrb: *mut mrb_state, msg: *const c_char) -> !;
    pub fn rgr_mrb_raise_type_error(mrb: *mut mrb_state, msg: *const c_char) -> !;
    pub fn rgr_mrb_raise_argument_error(mrb: *mut mrb_state, msg: *const c_char) -> !;

    pub fn rgr_mrb_ccontext_set_capture_errors(cxt: *mut mrb_ccontext, enable: u8);
    pub fn rgr_mrb_ccontext_set_no_exec(cxt: *mut mrb_ccontext, enable: u8);
    pub fn rgr_mrb_top_run_proc(mrb: *mut mrb_state, proc_val: mrb_value) -> mrb_value;
    pub fn rgr_mrb_set_code_fetch_hook(
        mrb: *mut mrb_state,
        hook: Option<rgr_mrb_code_fetch_hook_t>,
    );
    pub fn rgr_mrb_has_debug_hook_support() -> u8;

    pub fn rgr_repl_new(mrb: *mut mrb_state, filename: *const c_char) -> *mut rgr_repl_state;
    pub fn rgr_repl_compile(
        repl: *mut rgr_repl_state,
        code: *const c_char,
        len: usize,
        out_proc: *mut mrb_value,
        err_line: *mut c_int,
        err_col: *mut c_int,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> c_int;
    pub fn rgr_repl_run(
        repl: *mut rgr_repl_state,
        proc_val: mrb_value,
        lines: c_int,
        out_val: *mut mrb_value,
    ) -> c_int;
    pub fn rgr_repl_free(repl: *mut rgr_repl_state);
}
