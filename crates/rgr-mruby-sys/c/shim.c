#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <mruby.h>
#include <mruby/array.h>
#include <mruby/class.h>
#include <mruby/compile.h>
#include <mruby/data.h>
#include <mruby/error.h>
#include <mruby/hash.h>
#include <mruby/internal.h>
#include <mruby/proc.h>
#include <mruby/string.h>
#include <mruby/value.h>
#include <mruby/variable.h>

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

struct RClass *rgr_mrb_try_class_get_under(mrb_state *mrb, struct RClass *outer, const char *name) {
    struct RClass *base = outer ? outer : mrb->object_class;
    mrb_sym sym = mrb_intern_cstr(mrb, name);
    mrb_value base_val = mrb_obj_value(base);
    if (!mrb_const_defined_at(mrb, base_val, sym)) {
        return NULL;
    }
    mrb_value v = mrb_const_get(mrb, base_val, sym);
    if (mrb_type(v) == MRB_TT_CLASS) {
        return mrb_class_ptr(v);
    }
    return NULL;
}

struct RClass *rgr_mrb_try_module_get_under(mrb_state *mrb, struct RClass *outer, const char *name) {
    struct RClass *base = outer ? outer : mrb->object_class;
    mrb_sym sym = mrb_intern_cstr(mrb, name);
    mrb_value base_val = mrb_obj_value(base);
    if (!mrb_const_defined_at(mrb, base_val, sym)) {
        return NULL;
    }
    mrb_value v = mrb_const_get(mrb, base_val, sym);
    if (mrb_type(v) == MRB_TT_MODULE || mrb_type(v) == MRB_TT_CLASS) {
        return mrb_class_ptr(v);
    }
    return NULL;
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

void rgr_mrb_ccontext_set_no_exec(mrb_ccontext *cxt, uint8_t enable) {
    cxt->no_exec = enable ? 1 : 0;
}

mrb_value rgr_mrb_top_run_proc(mrb_state *mrb, mrb_value proc_val) {
    if (!mrb_proc_p(proc_val)) {
        return proc_val;
    }
    struct RProc *proc = mrb_proc_ptr(proc_val);
    struct RClass *target = mrb->object_class;
    MRB_PROC_SET_TARGET_CLASS(proc, target);
    if (mrb->c->ci) {
        mrb_vm_ci_target_class_set(mrb->c->ci, target);
    }
    return mrb_top_run(mrb, proc, mrb_top_self(mrb), 0);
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

/* ---------- Persistent REPL session (inspired by official mirb) ---------- */

typedef struct rgr_repl_state {
    mrb_state *mrb;
    mrb_ccontext *cxt;
    mrb_int stack_keep;
} rgr_repl_state;

enum {
    RGR_REPL_OK = 0,
    RGR_REPL_INCOMPLETE = 1,
    RGR_REPL_SYNTAX_ERROR = 2,
    RGR_REPL_EXCEPTION = 3
};

static mrb_bool rgr_is_code_block_open(struct mrb_parser_state *parser) {
    if (parser->parsing_heredoc != NULL) return TRUE;
    if (parser->lex_strterm) return TRUE;

    if (parser->nerr > 0) {
        const char unexpected_end[] = "syntax error, unexpected end of file";
        const char unexpected_eoi[] = "syntax error, unexpected end-of-input";
        const char *message = parser->error_buffer[0].message;
        if (message == NULL) return FALSE;

        if (strncmp(message, unexpected_end, sizeof(unexpected_end) - 1) == 0 ||
            strncmp(message, unexpected_eoi, sizeof(unexpected_eoi) - 1) == 0) {
            return TRUE;
        }
        if (strcmp(message, "syntax error, unexpected keyword_end") == 0 ||
            strcmp(message, "syntax error, unexpected tREGEXP_BEG") == 0) {
            return FALSE;
        }
        return FALSE;
    }

    switch (parser->lstate) {
    case EXPR_DOT:
    case EXPR_CLASS:
    case EXPR_FNAME:
    case EXPR_VALUE:
        return TRUE;
    default:
        return FALSE;
    }
}

rgr_repl_state *rgr_repl_new(mrb_state *mrb, const char *filename) {
    rgr_repl_state *repl = (rgr_repl_state *)calloc(1, sizeof(rgr_repl_state));
    if (repl == NULL) {
        return NULL;
    }
    mrb_ccontext *cxt = mrb_ccontext_new(mrb);
    if (cxt == NULL) {
        free(repl);
        return NULL;
    }

    repl->mrb = mrb;
    repl->cxt = cxt;
    repl->stack_keep = 0;

    /* Declare local variable `_ = nil` in slot 1 so REPL retains last value. */
    struct mrb_parser_state *parser = mrb_parse_string(mrb, "_ = nil", cxt);
    if (parser != NULL) {
        struct RProc *proc = mrb_generate_code(mrb, parser);
        if (proc != NULL) {
            mrb_vm_run(mrb, proc, mrb_top_self(mrb), 0);
            repl->stack_keep = proc->body.irep->nlocals;
            mrb->exc = NULL;
        }
        mrb_parser_free(parser);
    }

    cxt->capture_errors = TRUE;
    cxt->lineno = 1;
    mrb_ccontext_filename(mrb, cxt, filename ? filename : "(rgr-irb)");
    return repl;
}

int rgr_repl_compile(
    rgr_repl_state *repl,
    const char *code,
    size_t len,
    mrb_value *out_proc,
    int *err_line,
    int *err_col,
    char *err_buf,
    size_t err_buf_len
) {
    mrb_state *mrb = repl->mrb;
    mrb_ccontext *cxt = repl->cxt;

    if (out_proc) *out_proc = mrb_nil_value();
    if (err_line) *err_line = 0;
    if (err_col) *err_col = 0;
    if (err_buf && err_buf_len > 0) err_buf[0] = '\0';

    struct mrb_parser_state *parser = mrb_parser_new(mrb);
    if (parser == NULL) {
        if (err_buf && err_buf_len > 0) {
            snprintf(err_buf, err_buf_len, "failed to allocate mruby parser");
        }
        return RGR_REPL_SYNTAX_ERROR;
    }

    parser->s = code;
    parser->send = code + len;
    parser->lineno = cxt->lineno;
    mrb_parser_parse(parser, cxt);

    if (rgr_is_code_block_open(parser)) {
        mrb_parser_free(parser);
        return RGR_REPL_INCOMPLETE;
    }

    if (parser->nerr > 0) {
        int abs_line = parser->error_buffer[0].lineno;
        int rel_line = abs_line - cxt->lineno + 1;
        if (rel_line < 1) rel_line = 1;
        if (err_line) *err_line = rel_line;
        if (err_col) *err_col = parser->error_buffer[0].column;
        if (err_buf && err_buf_len > 0) {
            const char *msg = parser->error_buffer[0].message;
            snprintf(err_buf, err_buf_len, "%s", msg ? msg : "syntax error");
        }
        mrb_parser_free(parser);
        return RGR_REPL_SYNTAX_ERROR;
    }

    struct RProc *proc = mrb_generate_code(mrb, parser);
    mrb_parser_free(parser);
    if (proc == NULL) {
        if (err_buf && err_buf_len > 0) {
            snprintf(err_buf, err_buf_len, "failed to generate mruby bytecode");
        }
        return RGR_REPL_SYNTAX_ERROR;
    }

    if (out_proc) *out_proc = mrb_obj_value(proc);
    return RGR_REPL_OK;
}

int rgr_repl_run(
    rgr_repl_state *repl,
    mrb_value proc_val,
    int lines,
    mrb_value *out_val
) {
    mrb_state *mrb = repl->mrb;
    mrb_ccontext *cxt = repl->cxt;
    if (out_val) *out_val = mrb_nil_value();

    if (!mrb_proc_p(proc_val)) {
        return RGR_REPL_OK;
    }
    struct RProc *proc = mrb_proc_ptr(proc_val);

    if (mrb->c->cibase->u.env) {
        struct REnv *e = mrb_vm_ci_env(mrb->c->cibase);
        if (e && MRB_ENV_LEN(e) < proc->body.irep->nlocals) {
            MRB_ENV_SET_LEN(e, proc->body.irep->nlocals);
        }
    }

    mrb_value result = mrb_vm_run(mrb, proc, mrb_top_self(mrb), repl->stack_keep);
    repl->stack_keep = proc->body.irep->nlocals;
    cxt->lineno = (uint16_t)(cxt->lineno + lines);

    if (mrb->exc != NULL) {
        return RGR_REPL_EXCEPTION;
    }

    /* Update `_` (local slot 1) with last successful evaluation result. */
    if (repl->stack_keep >= 2 && mrb->c->ci && mrb->c->ci->stack) {
        *(mrb->c->ci->stack + 1) = result;
    }

    if (out_val) *out_val = result;
    return RGR_REPL_OK;
}

void rgr_repl_free(rgr_repl_state *repl) {
    if (repl == NULL) return;
    if (repl->cxt != NULL) {
        mrb_ccontext_free(repl->mrb, repl->cxt);
        repl->cxt = NULL;
    }
    free(repl);
}
