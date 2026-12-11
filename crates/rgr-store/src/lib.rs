//! Embedded SQLite (WAL + FTS5) persistence module (`Rgr::Store`) for `rgr`.
//!
//! Mount [`StoreModule`] onto an [`rgr_mruby::Vm`] (sharing the same [`StoreHandle`]
//! across the main Agent VM and isolated Sandbox Worker VMs) to provide:
//! - Independent per-VM SQLite WAL connections (isolated transactions + concurrent reads)
//! - Zero-schema namespaced KV buckets (`Rgr::Store.bucket("stock_watch")`)
//! - Parameterized SQL queries & nested transactions (`Rgr::Store.query` / `exec` / `transaction`)
//! - Built-in `sessions`, `session_events`, and `session_events_fts` (FTS5) tables

mod db;

use std::sync::Arc;

use rgr_mruby::{Context, HostModule, RuntimeError, Value, args, drop_boxed_data, sys};
use serde_json::{Value as JsonValue, json};

pub use crate::db::{StoreError, StoreHandle, StoreSession};

/// Embedded Ruby source for `Rgr::Store`.
pub const STORE_RB_SOURCE: &str = include_str!("../mrblib/store.rb");

/// RBS signature text for `rgr-store` (`Rgr::Store`).
pub const STORE_RBS: &str = include_str!("../sig/store.rbs");

struct StoreHolder {
    session: Arc<StoreSession>,
}

static STORE_DATA_TYPE: sys::mrb_data_type = sys::mrb_data_type {
    struct_name: c"RgrStoreSession".as_ptr(),
    dfree: Some(drop_boxed_data::<StoreHolder>),
};

/// Retrieve the per-VM [`StoreSession`] mounted on the given mruby [`Context`].
#[must_use]
pub fn store_session(ctx: Context) -> Option<Arc<StoreSession>> {
    let native = ctx
        .module_get(c"Rgr")?
        .module_get(c"Store")?
        .module_get(c"Native")?;
    let inst = native.const_get(c"INSTANCE")?;
    // SAFETY: `INSTANCE` is always wrapped with `StoreHolder` and `STORE_DATA_TYPE`.
    unsafe {
        ctx.data_mut::<StoreHolder>(inst, &STORE_DATA_TYPE)
            .map(|h| Arc::clone(&h.session))
    }
}

fn require_session(ctx: Context) -> Result<Arc<StoreSession>, String> {
    store_session(ctx).ok_or_else(|| "StoreModule is not mounted".to_owned())
}

fn require_str(call_args: &[Value], idx: usize, name: &str) -> Result<String, String> {
    call_args
        .get(idx)
        .and_then(|v| v.to_string_lossy())
        .ok_or_else(|| format!("expected string argument `{name}`"))
}

fn parse_params_array(params_json: &str) -> Result<Vec<JsonValue>, String> {
    if params_json.trim().is_empty() {
        return Ok(Vec::new());
    }
    let val: JsonValue =
        serde_json::from_str(params_json).map_err(|e| format!("invalid SQL params json: {e}"))?;
    val.as_array()
        .cloned()
        .ok_or_else(|| "SQL bind params must be a JSON array".to_owned())
}

fn handle_result(ctx: Context, res: Result<Value, String>) -> sys::mrb_value {
    match res {
        Ok(val) => val.into_raw(),
        Err(msg) => ctx.raise_runtime_owned(msg),
    }
}

unsafe extern "C" fn native_open(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let call_args = ctx.args();
        let path = require_str(&call_args, 0, "path")?;
        let session = require_session(ctx)?;
        let opened = session.open(&path).map_err(|e| e.to_string())?;
        Ok(ctx.str(&opened.to_string_lossy()))
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_path(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let session = require_session(ctx)?;
        let val = match session.path().map_err(|e| e.to_string())? {
            Some(p) => ctx.str(&p.to_string_lossy()),
            None => Value::nil(),
        };
        Ok(val)
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_close(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let session = require_session(ctx)?;
        session.close().map_err(|e| e.to_string())?;
        Ok(Value::nil())
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_kv_get(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let call_args = ctx.args();
        let bucket = require_str(&call_args, 0, "bucket")?;
        let key = require_str(&call_args, 1, "key")?;
        let session = require_session(ctx)?;
        let val = match session.kv_get(&bucket, &key).map_err(|e| e.to_string())? {
            Some(v) => ctx.str(&v.to_string()),
            None => Value::nil(),
        };
        Ok(val)
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_kv_set(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let call_args = ctx.args();
        let bucket = require_str(&call_args, 0, "bucket")?;
        let key = require_str(&call_args, 1, "key")?;
        let value_json = require_str(&call_args, 2, "value_json")?;
        let updated_at = require_str(&call_args, 3, "updated_at")?;
        let value: JsonValue =
            serde_json::from_str(&value_json).map_err(|e| format!("invalid kv value json: {e}"))?;
        let session = require_session(ctx)?;
        session
            .kv_set(&bucket, &key, &value, &updated_at)
            .map_err(|e| e.to_string())?;
        Ok(Value::bool(true))
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_kv_delete(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let call_args = ctx.args();
        let bucket = require_str(&call_args, 0, "bucket")?;
        let key = require_str(&call_args, 1, "key")?;
        let session = require_session(ctx)?;
        let deleted = session
            .kv_delete(&bucket, &key)
            .map_err(|e| e.to_string())?;
        Ok(Value::bool(deleted))
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_kv_scan(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let call_args = ctx.args();
        let bucket = require_str(&call_args, 0, "bucket")?;
        let prefix = require_str(&call_args, 1, "prefix")?;
        let raw_limit = call_args
            .get(2)
            .and_then(|v| v.as_i64())
            .ok_or_else(|| "expected non-negative integer argument `limit`".to_owned())?;
        let limit = usize::try_from(raw_limit)
            .map_err(|_| format!("kv_scan limit must be non-negative (got {raw_limit})"))?;
        let session = require_session(ctx)?;
        let entries = session
            .kv_scan(&bucket, &prefix, limit)
            .map_err(|e| e.to_string())?;
        let json_rows: Vec<_> = entries
            .into_iter()
            .map(|(k, v, ts)| json!([k, v, ts]))
            .collect();
        Ok(ctx.str(&json!(json_rows).to_string()))
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_kv_clear(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let call_args = ctx.args();
        let bucket = require_str(&call_args, 0, "bucket")?;
        let session = require_session(ctx)?;
        let deleted = session.kv_clear(&bucket).map_err(|e| e.to_string())?;
        Ok(ctx.int(i64::try_from(deleted).unwrap_or(i64::MAX)))
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_kv_buckets(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let session = require_session(ctx)?;
        let list = session.kv_buckets().map_err(|e| e.to_string())?;
        let rows: Vec<_> = list.into_iter().map(|(b, c)| json!([b, c])).collect();
        Ok(ctx.str(&json!(rows).to_string()))
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_query(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let call_args = ctx.args();
        let sql = require_str(&call_args, 0, "sql")?;
        let params_json = require_str(&call_args, 1, "params_json")?;
        let params = parse_params_array(&params_json)?;
        let session = require_session(ctx)?;
        let rows = session.query(&sql, &params).map_err(|e| e.to_string())?;
        Ok(ctx.str(&json!(rows).to_string()))
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_exec(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let call_args = ctx.args();
        let sql = require_str(&call_args, 0, "sql")?;
        let params_json = require_str(&call_args, 1, "params_json")?;
        let params = parse_params_array(&params_json)?;
        let session = require_session(ctx)?;
        let changed = session.exec(&sql, &params).map_err(|e| e.to_string())?;
        Ok(ctx.int(i64::try_from(changed).unwrap_or(i64::MAX)))
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_begin_tx(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let session = require_session(ctx)?;
        session.begin_tx().map_err(|e| e.to_string())?;
        Ok(Value::nil())
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_commit_tx(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let session = require_session(ctx)?;
        session.commit_tx().map_err(|e| e.to_string())?;
        Ok(Value::nil())
    })();
    handle_result(ctx, res)
}

unsafe extern "C" fn native_rollback_tx(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = (|| {
        let session = require_session(ctx)?;
        session.rollback_tx().map_err(|e| e.to_string())?;
        Ok(Value::nil())
    })();
    handle_result(ctx, res)
}

/// Rust host module mounting `Rgr::Store` onto an embedded mruby VM.
#[derive(Debug, Clone, Default)]
pub struct StoreModule {
    handle: StoreHandle,
}

impl StoreModule {
    /// Create a [`StoreModule`] backed by an existing shared [`StoreHandle`].
    #[must_use]
    pub const fn new(handle: StoreHandle) -> Self {
        Self { handle }
    }
}

impl HostModule for StoreModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        let store = rgr.define_module(c"Store");
        let native = store.define_module(c"Native");
        let cls = native.define_data_class(c"Handle", None);
        let inst = ctx.wrap_data(
            cls,
            StoreHolder {
                session: Arc::new(self.handle.session()),
            },
            &STORE_DATA_TYPE,
        );
        native.define_const(c"INSTANCE", inst);

        native.define_module_function(c"open", native_open, args::req(1));
        native.define_module_function(c"path", native_path, args::none());
        native.define_module_function(c"close", native_close, args::none());
        native.define_module_function(c"kv_get", native_kv_get, args::req(2));
        native.define_module_function(c"kv_set", native_kv_set, args::req(4));
        native.define_module_function(c"kv_delete", native_kv_delete, args::req(2));
        native.define_module_function(c"kv_scan", native_kv_scan, args::req(3));
        native.define_module_function(c"kv_clear", native_kv_clear, args::req(1));
        native.define_module_function(c"kv_buckets", native_kv_buckets, args::none());
        native.define_module_function(c"query", native_query, args::req(2));
        native.define_module_function(c"exec", native_exec, args::req(2));
        native.define_module_function(c"begin_tx", native_begin_tx, args::none());
        native.define_module_function(c"commit_tx", native_commit_tx, args::none());
        native.define_module_function(c"rollback_tx", native_rollback_tx, args::none());

        ctx.eval_named(STORE_RB_SOURCE.as_bytes(), c"<rgr-store>/store.rb")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rgr_mruby::Vm;
    use rgr_std::{HostBridge, StdModule};

    use super::*;

    #[test]
    fn supports_kv_buckets_sql_nested_transactions_cascade_and_fts5() {
        let vm = Vm::new().expect("open mruby VM");
        vm.mount(&StdModule::new(HostBridge::new()))
            .expect("mount StdModule");
        vm.mount(&StoreModule::new(StoreHandle::new()))
            .expect("mount StoreModule");

        let out = vm
            .eval(
                r#"
                Rgr::Store.open(":memory:")
                raise "not open" unless Rgr::Store.open?

                # 1. Zero-schema KV Bucket + prefix scan + delete + negative limit rejection
                b = Rgr::Store.bucket("stock_watch")
                b.set("nvda:1", { "price" => 125.5 })
                b.set("nvda:2", { "price" => 130.0 })
                b.set("xf:1", { "price" => 52.1 })
                raise "bad get" unless b.get("nvda:1")["price"] == 125.5
                raise "bad default" unless b.get("missing", :fallback) == :fallback
                raise "bad prefix keys" unless b.keys(prefix: "nvda:") == ["nvda:1", "nvda:2"]
                raise "bad count" unless b.count == 3
                raise "bad buckets" unless Rgr::Store.buckets == [["stock_watch", 3]]
                raise "bad delete" unless b.delete("xf:1") == true && b.delete("xf:1") == false
                neg_err = begin
                  b.scan(limit: -1)
                  nil
                rescue RuntimeError => e
                  e.message
                end
                raise "expected negative limit error" unless neg_err && neg_err.include?("non-negative")

                # 2. Nested transaction rollback + outer commit
                Rgr::Store.transaction do
                  b.set("tx:outer", "ok")
                  begin
                    Rgr::Store.transaction do
                      b.set("tx:inner", "nope")
                      raise "abort inner"
                    end
                  rescue RuntimeError
                    # inner savepoint rolled back
                  end
                end
                raise "outer lost" unless b.get("tx:outer") == "ok"
                raise "inner leaked" unless b.get("tx:inner").nil?

                # 3. Sessions + CASCADE delete + FTS5 full-text search
                Rgr::Store.exec(
                  "INSERT INTO sessions(id, cwd, title, updated_at, created_at) VALUES (?, ?, ?, ?, ?)",
                  ["s1", ".", "NVDA Watch", "2026-12-11T00:00:00Z", "2026-12-11T00:00:00Z"]
                )
                Rgr::Store.exec(
                  "INSERT INTO session_events(session_id, seq, event_type, ts, payload_json, searchable_text) VALUES (?, ?, ?, ?, ?, ?)",
                  ["s1", 1, "user_message", "2026-12-11T00:00:01Z", '{"text":"Nvidia earnings report"}', "Nvidia earnings report"]
                )
                hits = Rgr::Store.search_events("Nvidia")
                raise "expected FTS5 hit: #{hits.inspect}" unless hits.length == 1 && hits.first["session_id"] == "s1"

                # CASCADE deletes session_events + trigger cleans session_events_fts via rowid
                Rgr::Store.exec("DELETE FROM sessions WHERE id = ?", ["s1"])
                raise "events not cascaded" unless Rgr::Store.query("SELECT * FROM session_events WHERE session_id = ?", ["s1"]).empty?
                raise "fts not cleaned" unless Rgr::Store.search_events("Nvidia").empty?

                Rgr::Store.close
                raise "still open" if Rgr::Store.open?
                "store_ok"
                "#,
            )
            .unwrap_or_else(|e| panic!("rgr-store test failed:\n{}", e.format_with_backtrace()));

        assert_eq!(out.to_string_lossy().as_deref(), Some("store_ok"));
    }
}
