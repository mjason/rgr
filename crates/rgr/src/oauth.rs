//! Encrypted `OAuth2` token vault (`.rgr/oauth_tokens.enc` via `MasterKey`),
//! CSPRNG helpers, and `rgr-web` `/oauth/callback` broker bridge for `Rgr::OAuth`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rgr_mruby::{Context, HostModule, RuntimeError, Value, args, sys};
use rgr_rt::shared_tokio;
use rgr_std::{register_doc, register_source};
use rgr_web::{OAuthCallbackBroker, start_oauth_loopback_broker};
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::secrets;

/// Embedded Ruby implementation of `Rgr::OAuth` and `Rgr::OAuth::Client`.
pub(crate) const OAUTH_RB_SOURCE: &str = include_str!("../mrblib/oauth.rb");
/// RBS type signatures for `Rgr::OAuth`.
pub(crate) const OAUTH_RBS: &str = include_str!("../sig/oauth.rbs");

/// Encrypted OAuth provider & token store filename inside `.rgr/`.
pub(crate) const OAUTH_TOKENS_FILE: &str = "oauth_tokens.enc";

const MIN_REDACT_LEN: usize = 6;

/// Typed FFI error raised after all Rust stack locals have been dropped.
#[derive(Debug)]
enum NativeError {
    Argument(String),
    Runtime(String),
}

impl NativeError {
    fn raise(self, ctx: Context) -> ! {
        match self {
            Self::Argument(msg) => ctx.raise_argument_owned(msg),
            Self::Runtime(msg) => ctx.raise_runtime_owned(msg),
        }
    }
}

static WEB_BROKER: OnceLock<Mutex<Option<OAuthCallbackBroker>>> = OnceLock::new();
static FALLBACK_BROKER: OnceLock<Mutex<Option<OAuthCallbackBroker>>> = OnceLock::new();
static VAULT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn web_broker_slot() -> &'static Mutex<Option<OAuthCallbackBroker>> {
    WEB_BROKER.get_or_init(|| Mutex::new(None))
}

fn fallback_broker_slot() -> &'static Mutex<Option<OAuthCallbackBroker>> {
    FALLBACK_BROKER.get_or_init(|| Mutex::new(None))
}

fn vault_lock() -> &'static Mutex<()> {
    VAULT_LOCK.get_or_init(|| Mutex::new(()))
}

/// Register (or clear) the active `rgr-web` [`OAuthCallbackBroker`] so
/// `Rgr::OAuth` reuses the project's fixed web port for `/oauth/callback`.
pub(crate) fn set_web_broker(broker: Option<OAuthCallbackBroker>) {
    *web_broker_slot()
        .lock()
        .expect("oauth web broker lock poisoned") = broker;
}

fn active_broker() -> Option<OAuthCallbackBroker> {
    if let Some(ref broker) = *web_broker_slot()
        .lock()
        .expect("oauth web broker lock poisoned")
    {
        return Some(broker.clone());
    }
    if let Some(ref broker) = *fallback_broker_slot()
        .lock()
        .expect("oauth fallback broker lock poisoned")
    {
        return Some(broker.clone());
    }
    None
}

fn ensure_broker(preferred_port: u16) -> Result<OAuthCallbackBroker, String> {
    if let Some(existing) = active_broker() {
        return Ok(existing);
    }

    let mut guard = fallback_broker_slot()
        .lock()
        .expect("oauth fallback broker lock poisoned");
    if let Some(ref existing) = *guard {
        return Ok(existing.clone());
    }

    let broker = shared_tokio()
        .block_on(start_oauth_loopback_broker(preferred_port))
        .map_err(|e| format!("failed to start local OAuth callback listener: {e}"))?;
    *guard = Some(broker.clone());
    Ok(broker)
}

/// Path to `<rgr_dir>/oauth_tokens.enc`.
#[must_use]
pub(crate) fn oauth_tokens_path(rgr_dir: &Path) -> PathBuf {
    rgr_dir.join(OAUTH_TOKENS_FILE)
}

fn read_store_json_unlocked(rgr_dir: &Path) -> Result<String, String> {
    let path = oauth_tokens_path(rgr_dir);
    let doc = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok("{}".to_owned()),
        Err(e) => return Err(format!("failed to read `{}`: {e}", path.display())),
    };
    let resolved = secrets::find_master_key(Some(rgr_dir))?.ok_or_else(|| {
        format!(
            "cannot decrypt `{}`: no master key found (set `RGR_MASTER_KEY` or run `rgr init`)",
            path.display()
        )
    })?;
    resolved.key.decrypt(&doc)
}

fn write_store_json_unlocked(rgr_dir: &Path, json_str: &str) -> Result<(), String> {
    let parsed: JsonValue =
        serde_json::from_str(json_str).map_err(|e| format!("invalid OAuth store JSON: {e}"))?;
    if !parsed.is_object() {
        return Err("OAuth store root must be a JSON object".to_owned());
    }

    fs::create_dir_all(rgr_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", rgr_dir.display()))?;
    let (resolved, _) = secrets::ensure_master_key(Some(rgr_dir))?;
    let encrypted = resolved.key.encrypt(json_str)?;
    let path = oauth_tokens_path(rgr_dir);
    secrets::write_file_secret(&path, encrypted.as_bytes())
}

fn load_store_map_unlocked(rgr_dir: &Path) -> Result<JsonMap<String, JsonValue>, String> {
    let raw = read_store_json_unlocked(rgr_dir)?;
    match serde_json::from_str::<JsonValue>(&raw) {
        Ok(JsonValue::Object(map)) => Ok(map),
        Ok(_) => Ok(JsonMap::new()),
        Err(e) => Err(format!("corrupt OAuth store JSON: {e}")),
    }
}

fn ensure_sub_object<'a>(
    root: &'a mut JsonMap<String, JsonValue>,
    key: &str,
) -> &'a mut JsonMap<String, JsonValue> {
    if !root.get(key).is_some_and(JsonValue::is_object) {
        root.insert(key.to_owned(), JsonValue::Object(JsonMap::new()));
    }
    root.get_mut(key)
        .and_then(JsonValue::as_object_mut)
        .expect("sub-object just ensured")
}

/// Apply an atomic single-key mutation to `<rgr_dir>/oauth_tokens.enc` under
/// `VAULT_LOCK` so concurrent updates across the main Agent VM and isolated
/// `code_eval` Sandbox VMs never clobber unrelated providers.
fn mutate_store_atomic(rgr_dir: &Path, op_json: &str) -> Result<JsonValue, NativeError> {
    let op_val: JsonValue = serde_json::from_str(op_json)
        .map_err(|e| NativeError::Argument(format!("invalid OAuth mutation JSON: {e}")))?;
    let Some(op_obj) = op_val.as_object() else {
        return Err(NativeError::Argument(
            "OAuth mutation payload must be a JSON object".to_owned(),
        ));
    };
    let op = op_obj
        .get("op")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| NativeError::Argument("missing `op` in OAuth mutation".to_owned()))?;

    let _guard = vault_lock().lock().expect("oauth vault lock poisoned");
    let mut root = load_store_map_unlocked(rgr_dir).map_err(NativeError::Runtime)?;
    let (result, dirty) = apply_store_op(&mut root, op, op_obj)?;

    if dirty {
        let encoded = JsonValue::Object(root).to_string();
        write_store_json_unlocked(rgr_dir, &encoded).map_err(NativeError::Runtime)?;
    }
    Ok(result)
}

fn apply_store_op(
    root: &mut JsonMap<String, JsonValue>,
    op: &str,
    op_obj: &JsonMap<String, JsonValue>,
) -> Result<(JsonValue, bool), NativeError> {
    match op {
        "upsert_provider" => {
            let key = required_str_field(op_obj, "key")?;
            let patch = op_obj
                .get("patch")
                .and_then(JsonValue::as_object)
                .ok_or_else(|| NativeError::Argument("missing `patch` object".to_owned()))?;
            let providers = ensure_sub_object(root, "providers");
            let entry = ensure_sub_object(providers, key);
            for (k, v) in patch {
                if !v.is_null() {
                    entry.insert(k.clone(), v.clone());
                }
            }
            Ok((JsonValue::Object(entry.clone()), true))
        }
        "set_token" => {
            let key = required_str_field(op_obj, "key")?;
            let token = op_obj
                .get("token")
                .cloned()
                .filter(JsonValue::is_object)
                .ok_or_else(|| NativeError::Argument("missing `token` object".to_owned()))?;
            let providers = ensure_sub_object(root, "providers");
            let Some(entry) = providers.get_mut(key).and_then(JsonValue::as_object_mut) else {
                return Err(NativeError::Runtime(format!(
                    "unknown OAuth provider `{key}` (call Rgr::OAuth.configure or Rgr::OAuth.discover first)"
                )));
            };
            entry.insert("token".to_owned(), token);
            Ok((JsonValue::Object(entry.clone()), true))
        }
        "revoke_token" => {
            let key = required_str_field(op_obj, "key")?;
            let removed = root
                .get_mut("providers")
                .and_then(JsonValue::as_object_mut)
                .and_then(|p| p.get_mut(key))
                .and_then(JsonValue::as_object_mut)
                .is_some_and(|entry| entry.remove("token").is_some());
            Ok((JsonValue::Bool(removed), removed))
        }
        "delete_provider" => {
            let key = required_str_field(op_obj, "key")?;
            let removed = root
                .get_mut("providers")
                .and_then(JsonValue::as_object_mut)
                .is_some_and(|p| p.remove(key).is_some());
            Ok((JsonValue::Bool(removed), removed))
        }
        "put_pending" => {
            let state = required_str_field(op_obj, "state")?;
            let flow = op_obj
                .get("flow")
                .cloned()
                .filter(JsonValue::is_object)
                .ok_or_else(|| NativeError::Argument("missing `flow` object".to_owned()))?;
            let cutoff = op_obj
                .get("cutoff")
                .and_then(JsonValue::as_i64)
                .unwrap_or(0);
            let pending = ensure_sub_object(root, "pending");
            pending.retain(|_, v| {
                v.as_object()
                    .and_then(|o| o.get("created_at"))
                    .and_then(JsonValue::as_i64)
                    .is_some_and(|ts| ts >= cutoff)
            });
            pending.insert(state.to_owned(), flow);
            Ok((JsonValue::Bool(true), true))
        }
        "take_pending" => {
            let state = required_str_field(op_obj, "state")?;
            let taken = root
                .get_mut("pending")
                .and_then(JsonValue::as_object_mut)
                .and_then(|p| p.remove(state));
            let dirty = taken.is_some();
            Ok((taken.unwrap_or(JsonValue::Null), dirty))
        }
        other => Err(NativeError::Argument(format!(
            "unknown OAuth store op `{other}`"
        ))),
    }
}

fn required_str_field<'a>(
    obj: &'a JsonMap<String, JsonValue>,
    name: &str,
) -> Result<&'a str, NativeError> {
    obj.get(name)
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| NativeError::Argument(format!("missing `{name}` string")))
}

/// Collect sensitive OAuth values (`access_token`, `refresh_token`, `client_secret`)
/// from `<rgr_dir>/oauth_tokens.enc` for automatic redaction in `code_eval` and `Rgr::Logger`.
pub(crate) fn append_redaction_pairs(rgr_dir: &Path, pairs: &mut Vec<(String, String)>) {
    let _guard = vault_lock().lock().expect("oauth vault lock poisoned");
    let Ok(raw) = read_store_json_unlocked(rgr_dir) else {
        return;
    };
    let Ok(JsonValue::Object(root)) = serde_json::from_str::<JsonValue>(&raw) else {
        return;
    };
    let Some(JsonValue::Object(providers)) = root.get("providers") else {
        return;
    };

    for (name, entry) in providers {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let label_prefix = name.to_ascii_uppercase();
        if let Some(secret) = obj.get("client_secret").and_then(JsonValue::as_str)
            && secret.len() >= MIN_REDACT_LEN
        {
            pairs.push((
                format!("OAUTH_{label_prefix}_CLIENT_SECRET"),
                secret.to_owned(),
            ));
        }
        if let Some(tokens) = obj.get("token").and_then(JsonValue::as_object) {
            for (field, tag) in [
                ("access_token", "ACCESS_TOKEN"),
                ("refresh_token", "REFRESH_TOKEN"),
                ("id_token", "ID_TOKEN"),
            ] {
                if let Some(val) = tokens.get(field).and_then(JsonValue::as_str)
                    && val.len() >= MIN_REDACT_LEN
                {
                    pairs.push((format!("OAUTH_{label_prefix}_{tag}"), val.to_owned()));
                }
            }
        }
    }
}

unsafe extern "C" fn native_random_urlsafe(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res: Result<String, NativeError> = {
        let call_args = ctx.args();
        let raw = call_args.first().and_then(|v| v.as_i64()).unwrap_or(32);
        let n_bytes = usize::try_from(raw).unwrap_or(32).clamp(16, 128);
        let mut buf = vec![0u8; n_bytes];
        getrandom::fill(&mut buf)
            .map(|()| URL_SAFE_NO_PAD.encode(buf))
            .map_err(|err| NativeError::Runtime(format!("OS CSPRNG failed: {err}")))
    };
    match res {
        Ok(encoded) => ctx.str(&encoded).into_raw(),
        Err(err) => err.raise(ctx),
    }
}

unsafe extern "C" fn native_default_callback_url(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    match active_broker() {
        Some(broker) => ctx.str(broker.callback_url()).into_raw(),
        None => Value::nil().into_raw(),
    }
}

unsafe extern "C" fn native_register_callback(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res: Result<String, NativeError> = {
        let call_args = ctx.args();
        match call_args.first().and_then(|v| v.to_string_lossy()) {
            None => Err(NativeError::Argument(
                "expected non-empty OAuth state string".to_owned(),
            )),
            Some(st) => {
                let port = call_args
                    .get(1)
                    .and_then(|v| v.as_i64())
                    .and_then(|n| u16::try_from(n).ok())
                    .unwrap_or(0);
                ensure_broker(port)
                    .map(|broker| {
                        broker.register(st);
                        broker.callback_url().to_owned()
                    })
                    .map_err(NativeError::Runtime)
            }
        }
    };
    match res {
        Ok(url) => ctx.str(&url).into_raw(),
        Err(err) => err.raise(ctx),
    }
}

unsafe extern "C" fn native_poll_callback(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let state = {
        let call_args = ctx.args();
        let Some(st) = call_args.first().and_then(|v| v.to_string_lossy()) else {
            return Value::nil().into_raw();
        };
        st
    };
    let Some(broker) = active_broker() else {
        return Value::nil().into_raw();
    };
    match broker.take_result(&state) {
        Some(payload) => {
            let mut obj = JsonMap::new();
            obj.insert("state".to_owned(), JsonValue::String(payload.state));
            if let Some(code) = payload.code {
                obj.insert("code".to_owned(), JsonValue::String(code));
            }
            if let Some(err) = payload.error {
                obj.insert("error".to_owned(), JsonValue::String(err));
            }
            if let Some(desc) = payload.error_description {
                obj.insert("error_description".to_owned(), JsonValue::String(desc));
            }
            let encoded = JsonValue::Object(obj).to_string();
            ctx.str(&encoded).into_raw()
        }
        None => Value::nil().into_raw(),
    }
}

unsafe extern "C" fn native_cancel_callback(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let state = {
        let call_args = ctx.args();
        call_args.first().and_then(|v| v.to_string_lossy())
    };
    if let (Some(st), Some(broker)) = (state, active_broker()) {
        broker.cancel(&st);
    }
    Value::nil().into_raw()
}

unsafe extern "C" fn native_load_store_json(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res: Result<String, NativeError> = {
        let call_args = ctx.args();
        let dir = call_args
            .first()
            .and_then(|v| v.to_string_lossy())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| ".rgr".to_owned());
        let _guard = vault_lock().lock().expect("oauth vault lock poisoned");
        read_store_json_unlocked(Path::new(&dir)).map_err(NativeError::Runtime)
    };
    match res {
        Ok(json) => ctx.str(&json).into_raw(),
        Err(err) => err.raise(ctx),
    }
}

unsafe extern "C" fn native_mutate_store_json(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res: Result<String, NativeError> = {
        let call_args = ctx.args();
        let dir = call_args
            .first()
            .and_then(|v| v.to_string_lossy())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| ".rgr".to_owned());
        match call_args.get(1).and_then(|v| v.to_string_lossy()) {
            None => Err(NativeError::Argument(
                "expected OAuth mutation JSON string".to_owned(),
            )),
            Some(op_json) => {
                mutate_store_atomic(Path::new(&dir), &op_json).map(|val| val.to_string())
            }
        }
    };
    match res {
        Ok(encoded) => ctx.str(&encoded).into_raw(),
        Err(err) => err.raise(ctx),
    }
}

/// Rust host module mounting `Rgr::OAuth` into mruby VMs.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct OAuthModule;

impl HostModule for OAuthModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        let oauth = rgr.define_module(c"OAuth");
        oauth.define_module_function(c"_random_urlsafe", native_random_urlsafe, args::arg(0, 1));
        oauth.define_module_function(
            c"_default_callback_url",
            native_default_callback_url,
            args::none(),
        );
        oauth.define_module_function(
            c"_register_callback",
            native_register_callback,
            args::arg(1, 1),
        );
        oauth.define_module_function(c"_poll_callback", native_poll_callback, args::req(1));
        oauth.define_module_function(c"_cancel_callback", native_cancel_callback, args::req(1));
        oauth.define_module_function(c"_load_store_json", native_load_store_json, args::arg(0, 1));
        oauth.define_module_function(
            c"_mutate_store_json",
            native_mutate_store_json,
            args::req(2),
        );

        ctx.eval_named(OAUTH_RB_SOURCE.as_bytes(), c"<rgr-oauth>/oauth.rb")?;
        register_source(ctx, "oauth", OAUTH_RB_SOURCE)?;
        register_doc(ctx, "oauth", OAUTH_RBS)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_tmp_dir(prefix: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "{prefix}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ))
    }

    #[test]
    fn encrypted_oauth_vault_roundtrips_atomically_and_populates_redaction_pairs() {
        let tmp = unique_tmp_dir("rgr_oauth_vault_unit");
        let rgr_dir = tmp.join(".rgr");
        fs::create_dir_all(&rgr_dir).expect("create .rgr");

        let key_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        fs::write(secrets::master_key_path(&rgr_dir), format!("{key_hex}\n"))
            .expect("write project master.key");

        // Interleaved atomic updates on distinct providers never clobber one another.
        mutate_store_atomic(
            &rgr_dir,
            &serde_json::json!({
                "op": "upsert_provider",
                "key": "pikpak",
                "patch": {
                    "token_url": "https://pikpak.ai/oauth/token",
                    "client_id": "cid-123",
                    "client_secret": "csec-very-secret-999"
                }
            })
            .to_string(),
        )
        .expect("upsert pikpak");

        mutate_store_atomic(
            &rgr_dir,
            &serde_json::json!({
                "op": "upsert_provider",
                "key": "github",
                "patch": {
                    "token_url": "https://github.com/login/oauth/access_token",
                    "client_id": "gh-cid"
                }
            })
            .to_string(),
        )
        .expect("upsert github");

        mutate_store_atomic(
            &rgr_dir,
            &serde_json::json!({
                "op": "set_token",
                "key": "pikpak",
                "token": {
                    "access_token": "eyJhbGciOiJSUzI1NiJ9.supersecretaccess",
                    "refresh_token": "rt_super_secret_refresh_token"
                }
            })
            .to_string(),
        )
        .expect("set pikpak token");

        let on_disk = fs::read_to_string(oauth_tokens_path(&rgr_dir)).expect("read ciphertext");
        assert!(on_disk.contains("rgr-secrets-v1:"));
        assert!(!on_disk.contains("supersecretaccess"));
        assert!(!on_disk.contains("rt_super_secret_refresh_token"));

        let decrypted: JsonValue =
            serde_json::from_str(&read_store_json_unlocked(&rgr_dir).expect("decrypt"))
                .expect("parse decrypted JSON");
        assert_eq!(decrypted["providers"]["github"]["client_id"], "gh-cid");
        assert_eq!(decrypted["providers"]["pikpak"]["client_id"], "cid-123");

        let mut pairs = Vec::new();
        append_redaction_pairs(&rgr_dir, &mut pairs);
        assert!(
            pairs
                .iter()
                .any(|(k, v)| k == "OAUTH_PIKPAK_ACCESS_TOKEN" && v.contains("supersecretaccess"))
        );
        assert!(pairs.iter().any(
            |(k, v)| k == "OAUTH_PIKPAK_REFRESH_TOKEN" && v == "rt_super_secret_refresh_token"
        ));
        assert!(
            pairs
                .iter()
                .any(|(k, v)| k == "OAUTH_PIKPAK_CLIENT_SECRET" && v == "csec-very-secret-999")
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
