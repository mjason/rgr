//! Native `JSON` module (`JSON.parse`, `JSON.generate`, `JSON.pretty_generate`).

use std::ffi::CStr;

use rgr_mruby::{Context, ModuleHandle, Value, args, sys};
use serde_json::{Map, Number, Value as JsonValue};

/// Convert an mruby [`Value`] into a [`serde_json::Value`].
///
/// # Errors
/// Returns an error message if a non-finite float (`NaN` / `Infinity`) is encountered.
pub fn mrb_to_json(ctx: Context, val: Value) -> Result<JsonValue, String> {
    if val.is_nil() {
        return Ok(JsonValue::Null);
    }
    if let Some(b) = val.as_bool() {
        return Ok(JsonValue::Bool(b));
    }
    if let Some(i) = val.as_i64() {
        return Ok(JsonValue::Number(Number::from(i)));
    }
    if let Some(f) = val.as_f64() {
        let num = Number::from_f64(f)
            .ok_or_else(|| format!("cannot serialize non-finite float `{f}` as JSON"))?;
        return Ok(JsonValue::Number(num));
    }
    if val.is_string() {
        return Ok(JsonValue::String(val.to_string_lossy().unwrap_or_default()));
    }
    if let Some(sym) = ctx.symbol_name(val) {
        return Ok(JsonValue::String(sym));
    }
    if val.is_array() {
        let len = ctx.array_len(val);
        let mut items = Vec::with_capacity(len);
        for i in 0..len {
            items.push(mrb_to_json(ctx, ctx.array_get(val, i))?);
        }
        return Ok(JsonValue::Array(items));
    }
    if val.is_hash() {
        let entries = ctx.hash_entries(val);
        let mut map = Map::with_capacity(entries.len());
        for (k, v) in entries {
            let key = if let Some(s) = k.to_string_lossy() {
                s
            } else if let Some(sym) = ctx.symbol_name(k) {
                sym
            } else {
                ctx.value_to_string(k)
            };
            map.insert(key, mrb_to_json(ctx, v)?);
        }
        return Ok(JsonValue::Object(map));
    }
    Ok(JsonValue::String(ctx.value_to_string(val)))
}

/// Convert a [`serde_json::Value`] into an mruby [`Value`].
#[must_use]
pub fn json_to_mrb(ctx: Context, val: &JsonValue) -> Value {
    match val {
        JsonValue::Null => Value::nil(),
        JsonValue::Bool(b) => Value::bool(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                ctx.int(i)
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    ctx.int(i)
                } else {
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "JSON integers exceeding i64::MAX promote to Ruby Float"
                    )]
                    ctx.float(u as f64)
                }
            } else if let Some(f) = n.as_f64() {
                ctx.float(f)
            } else {
                Value::nil()
            }
        }
        JsonValue::String(s) => ctx.str(s),
        JsonValue::Array(items) => {
            let ary = ctx.new_array(items.len());
            for item in items {
                let _arena = ctx.arena_guard();
                let v = json_to_mrb(ctx, item);
                ctx.array_push(ary, v);
            }
            ary
        }
        JsonValue::Object(map) => {
            let hash = ctx.new_hash(map.len());
            for (k, v) in map {
                let _arena = ctx.arena_guard();
                let mk = ctx.str(k);
                let mv = json_to_mrb(ctx, v);
                ctx.hash_set(hash, mk, mv);
            }
            hash
        }
    }
}

fn raise_json_error(ctx: Context, class_name: &CStr, msg: String) -> ! {
    let err_cls = ctx
        .module_get(c"JSON")
        .and_then(|json_mod| json_mod.class_get(class_name))
        .unwrap_or_else(|| ctx.standard_error_class());
    ctx.raise_owned(err_cls, msg)
}

pub(crate) fn define_json_module(ctx: Context) -> ModuleHandle {
    let json_mod = ctx.define_module(c"JSON");
    let std_err = ctx.standard_error_class();
    let json_err = json_mod.define_class(c"JSONError", Some(std_err));
    let _ = json_mod.define_class(c"ParserError", Some(json_err));
    let _ = json_mod.define_class(c"GeneratorError", Some(json_err));

    json_mod.define_module_function(c"parse", json_parse, args::req(1));
    json_mod.define_module_function(c"generate", json_generate, args::req(1));
    json_mod.define_module_function(c"dump", json_generate, args::req(1));
    json_mod.define_module_function(c"pretty_generate", json_pretty_generate, args::req(1));
    json_mod
}

fn parse_impl(ctx: Context) -> Result<Value, String> {
    let call_args = ctx.args();
    let arg = *call_args
        .first()
        .ok_or_else(|| "JSON.parse expects 1 argument".to_owned())?;
    let s = arg
        .to_string_lossy()
        .unwrap_or_else(|| ctx.value_to_string(arg));
    let parsed: JsonValue = serde_json::from_str(&s).map_err(|e| e.to_string())?;
    Ok(json_to_mrb(ctx, &parsed))
}

unsafe extern "C" fn json_parse(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match parse_impl(ctx) {
        Ok(val) => val.into_raw(),
        Err(msg) => raise_json_error(ctx, c"ParserError", msg),
    }
}

fn generate_impl(ctx: Context, pretty: bool) -> Result<Value, String> {
    let call_args = ctx.args();
    let arg = *call_args
        .first()
        .ok_or_else(|| "JSON.generate expects 1 argument".to_owned())?;
    let j = mrb_to_json(ctx, arg)?;
    let out = if pretty {
        serde_json::to_string_pretty(&j)
    } else {
        serde_json::to_string(&j)
    }
    .map_err(|e| e.to_string())?;
    Ok(ctx.str(&out))
}

unsafe extern "C" fn json_generate(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match generate_impl(ctx, false) {
        Ok(val) => val.into_raw(),
        Err(msg) => raise_json_error(ctx, c"GeneratorError", msg),
    }
}

unsafe extern "C" fn json_pretty_generate(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match generate_impl(ctx, true) {
        Ok(val) => val.into_raw(),
        Err(msg) => raise_json_error(ctx, c"GeneratorError", msg),
    }
}
