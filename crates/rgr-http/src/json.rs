//! Native JSON <-> mruby `Value` conversion powered by `serde_json`.

use rgr_mruby::{Context, Value};
use serde_json::{Map, Number, Value as JsonValue};

/// Convert an mruby `Value` into a `serde_json::Value`.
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
            let elem = ctx.array_get(val, i);
            items.push(mrb_to_json(ctx, elem)?);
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

/// Convert a `serde_json::Value` into an mruby `Value`.
pub fn json_to_mrb(ctx: Context, val: &JsonValue) -> Value {
    match val {
        JsonValue::Null => Value::nil(),
        JsonValue::Bool(b) => Value::bool(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                ctx.int(i)
            } else if let Some(u) = n.as_u64() {
                if u <= i64::MAX as u64 {
                    ctx.int(u as i64)
                } else {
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
