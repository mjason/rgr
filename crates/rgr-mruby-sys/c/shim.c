#include <stddef.h>
#include <stdint.h>
#include <mruby.h>
#include <mruby/array.h>
#include <mruby/compile.h>
#include <mruby/error.h>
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

mrb_value rgr_mrb_obj_value(void *p) {
    return mrb_obj_value(p);
}

/* ---------- Predicates & extractors ---------- */

uint8_t rgr_mrb_nil_p(mrb_value v) {
    return mrb_nil_p(v) ? 1 : 0;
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

uint8_t rgr_mrb_string_p(mrb_value v) {
    return mrb_string_p(v) ? 1 : 0;
}

uint8_t rgr_mrb_array_p(mrb_value v) {
    return mrb_array_p(v) ? 1 : 0;
}

mrb_int rgr_mrb_integer(mrb_value v) {
    return mrb_integer(v);
}

mrb_float rgr_mrb_float(mrb_value v) {
    return mrb_float(v);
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

/* ---------- VM / GC / Class / Exception helpers ---------- */

struct RClass *rgr_mrb_object_class(mrb_state *mrb) {
    return mrb->object_class;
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
