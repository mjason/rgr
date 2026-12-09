#include <stddef.h>
#include <stdint.h>
#include <mruby.h>
#include <mruby/array.h>
#include <mruby/class.h>
#include <mruby/compile.h>
#include <mruby/data.h>
#include <mruby/error.h>
#include <mruby/hash.h>
#include <mruby/string.h>
#include <mruby/value.h>

/* Keep Rust's `#[repr(C)] struct mrb_value { w: usize }` layout-checked at compile time. */
_Static_assert(sizeof(mrb_value) == sizeof(uintptr_t),
               "rgr-mruby-sys expects word-boxed mrb_value (sizeof(mrb_value) == sizeof(uintptr_t))");

/* ---------- Value constructors ---------- */

mrb_value rgr_mrb_nil_value(void) {
    return mrb_nil_value();
}

mrb_value rgr_mrb_true_value(void) {
    return mrb_true_value();
}

mrb_value rgr_mrb_false_value(void) {
    return mrb_false_value();
}

mrb_value rgr_mrb_bool_value(uint8_t b) {
    return mrb_bool_value(b != 0);
}

mrb_value rgr_mrb_int_value(mrb_state *mrb, mrb_int v) {
    return mrb_int_value(mrb, v);
}

mrb_value rgr_mrb_float_value(mrb_state *mrb, mrb_float v) {
    return mrb_float_value(mrb, v);
}

mrb_value rgr_mrb_symbol_value(mrb_sym sym) {
    return mrb_symbol_value(sym);
}

mrb_value rgr_mrb_obj_value(void *p) {
    return mrb_obj_value(p);
}

/* ---------- Predicates & extractors ---------- */

uint8_t rgr_mrb_nil_p(mrb_value v) {
    return mrb_nil_p(v) ? 1 : 0;
}

uint8_t rgr_mrb_true_p(mrb_value v) {
    return mrb_true_p(v) ? 1 : 0;
}

uint8_t rgr_mrb_false_p(mrb_value v) {
    return mrb_false_p(v) ? 1 : 0;
}

uint8_t rgr_mrb_test(mrb_value v) {
    return mrb_test(v) ? 1 : 0;
}

uint8_t rgr_mrb_integer_p(mrb_value v) {
    return mrb_integer_p(v) ? 1 : 0;
}

uint8_t rgr_mrb_float_p(mrb_value v) {
    return mrb_float_p(v) ? 1 : 0;
}

uint8_t rgr_mrb_symbol_p(mrb_value v) {
    return mrb_symbol_p(v) ? 1 : 0;
}

uint8_t rgr_mrb_string_p(mrb_value v) {
    return mrb_string_p(v) ? 1 : 0;
}

uint8_t rgr_mrb_array_p(mrb_value v) {
    return mrb_array_p(v) ? 1 : 0;
}

uint8_t rgr_mrb_hash_p(mrb_value v) {
    return mrb_hash_p(v) ? 1 : 0;
}

mrb_int rgr_mrb_integer(mrb_value v) {
    return mrb_integer(v);
}

mrb_float rgr_mrb_float(mrb_value v) {
    return mrb_float(v);
}

mrb_sym rgr_mrb_symbol(mrb_value v) {
    return mrb_symbol(v);
}

const char *rgr_mrb_str_ptr(mrb_value v) {
    return RSTRING_PTR(v);
}

mrb_int rgr_mrb_str_len(mrb_value v) {
    return RSTRING_LEN(v);
}

mrb_int rgr_mrb_ary_len(mrb_value v) {
    return RARRAY_LEN(v);
}

mrb_value rgr_mrb_ary_ref(mrb_state *mrb, mrb_value ary, mrb_int idx) {
    (void)mrb;
    return mrb_ary_ref(mrb, ary, idx);
}

/* ---------- RData (typed host userdata) ---------- */

void rgr_mrb_set_instance_tt_cdata(struct RClass *klass) {
    MRB_SET_INSTANCE_TT(klass, MRB_TT_CDATA);
}

mrb_value rgr_mrb_data_wrap(
    mrb_state *mrb,
    struct RClass *klass,
    void *ptr,
    const mrb_data_type *type
) {
    struct RData *data = mrb_data_object_alloc(mrb, klass, ptr, type);
    return mrb_obj_value(data);
}

void rgr_mrb_data_set_ptr(mrb_value obj, void *ptr) {
    DATA_PTR(obj) = ptr;
}

/* ---------- VM / GC / Class / Exception helpers ---------- */

struct RClass *rgr_mrb_object_class(mrb_state *mrb) {
    return mrb->object_class;
}

struct RClass *rgr_mrb_standard_error_class(mrb_state *mrb) {
    return mrb->eStandardError_class;
}

int rgr_mrb_gc_arena_save(mrb_state *mrb) {
    return mrb_gc_arena_save(mrb);
}

void rgr_mrb_gc_arena_restore(mrb_state *mrb, int idx) {
    mrb_gc_arena_restore(mrb, idx);
}

uint8_t rgr_mrb_has_exc(mrb_state *mrb) {
    return mrb->exc != NULL ? 1 : 0;
}

mrb_value rgr_mrb_take_exc(mrb_state *mrb) {
    if (mrb->exc == NULL) {
        return mrb_nil_value();
    }
    mrb_value exc = mrb_obj_value(mrb->exc);
    mrb->exc = NULL;
    return exc;
}

void rgr_mrb_clear_exc(mrb_state *mrb) {
    mrb->exc = NULL;
}

mrb_noreturn void rgr_mrb_raise_runtime_error(mrb_state *mrb, const char *msg) {
    mrb_raise(mrb, E_RUNTIME_ERROR, msg);
}

mrb_noreturn void rgr_mrb_raise_type_error(mrb_state *mrb, const char *msg) {
    mrb_raise(mrb, E_TYPE_ERROR, msg);
}

mrb_noreturn void rgr_mrb_raise_argument_error(mrb_state *mrb, const char *msg) {
    mrb_raise(mrb, E_ARGUMENT_ERROR, msg);
}

void rgr_mrb_ccontext_set_capture_errors(mrb_ccontext *cxt, uint8_t enable) {
    cxt->capture_errors = enable ? 1 : 0;
}

typedef void (*rgr_mrb_code_fetch_hook_t)(
    mrb_state *mrb,
    const void *irep,
    const void *pc,
    mrb_value *regs
);

void rgr_mrb_set_code_fetch_hook(mrb_state *mrb, rgr_mrb_code_fetch_hook_t hook) {
#ifdef MRB_USE_DEBUG_HOOK
    mrb->code_fetch_hook = (void (*)(
        mrb_state *,
        const struct mrb_irep *,
        const mrb_code *,
        mrb_value *
    ))hook;
#else
    (void)mrb;
    (void)hook;
#endif
}

uint8_t rgr_mrb_has_debug_hook_support(void) {
#ifdef MRB_USE_DEBUG_HOOK
    return 1;
#else
    return 0;
#endif
}
