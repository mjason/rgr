//! Unified Rails-style logger (`Rgr::Logger` / `Rgr.logger`) writing redacted,
//! size-rotated structured logs to `.rgr/log/rgr.log` (with optional `stderr` mirroring).

use std::collections::VecDeque;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rgr_mruby::{Context, HostModule, RuntimeError, Value, args, sys};
use rgr_std::{register_doc, register_source};
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::{config, oauth, secrets};

/// Embedded Ruby implementation of `Rgr::Logger` and `Rgr.logger`.
pub(crate) const LOGGER_RB_SOURCE: &str = include_str!("../mrblib/logger.rb");
/// RBS type signatures for `Rgr::Logger`.
pub(crate) const LOGGER_RBS: &str = include_str!("../sig/logger.rbs");

const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024; // 10 MiB
const DEFAULT_KEEP_FILES: usize = 5;
const DEFAULT_TAIL_LIMIT: usize = 50;
const MAX_TAIL_LIMIT: usize = 1000;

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

/// Severity level for `Rgr::Logger`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LogLevel {
    Debug = 0,
    Info = 1,
    Warn = 2,
    Error = 3,
}

impl FromStr for LogLevel {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "debug" => Ok(Self::Debug),
            "info" => Ok(Self::Info),
            "warn" | "warning" => Ok(Self::Warn),
            "error" | "err" => Ok(Self::Error),
            other => Err(format!(
                "invalid log level `{other}` (expected: debug, info, warn, error)"
            )),
        }
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_lower())
    }
}

impl LogLevel {
    const fn as_lower(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    const fn as_upper(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct VaultMtimes {
    project_secrets: Option<SystemTime>,
    global_secrets: Option<SystemTime>,
    project_key: Option<SystemTime>,
    global_key: Option<SystemTime>,
    oauth_tokens: Option<SystemTime>,
}

impl VaultMtimes {
    fn snapshot(rgr_dir: &Path) -> Self {
        let global_dir = config::global_config_dir();
        Self {
            project_secrets: file_mtime(&secrets::secrets_enc_path(rgr_dir)),
            global_secrets: global_dir
                .as_deref()
                .and_then(|g| file_mtime(&secrets::secrets_enc_path(g))),
            project_key: file_mtime(&secrets::master_key_path(rgr_dir)),
            global_key: global_dir
                .as_deref()
                .and_then(|g| file_mtime(&secrets::master_key_path(g))),
            oauth_tokens: file_mtime(&oauth::oauth_tokens_path(rgr_dir)),
        }
    }
}

#[derive(Debug, Default)]
struct RedactionCache {
    rgr_dir: PathBuf,
    mtimes: VaultMtimes,
    pairs: Vec<(String, String)>,
    initialized: bool,
}

impl RedactionCache {
    fn pairs_for(&mut self, rgr_dir: &Path) -> &[(String, String)] {
        let current = VaultMtimes::snapshot(rgr_dir);
        let unchanged = self.initialized && self.rgr_dir == rgr_dir && self.mtimes == current;
        if !unchanged {
            self.rgr_dir = rgr_dir.to_path_buf();
            self.mtimes = current;
            self.pairs = secrets::collect_redaction_pairs(rgr_dir);
            self.initialized = true;
        }
        &self.pairs
    }
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

#[derive(Debug)]
struct LoggerState {
    rgr_dir: PathBuf,
    log_path: PathBuf,
    explicit_path: bool,
    level: LogLevel,
    max_bytes: u64,
    keep_files: usize,
    stderr: bool,
    redaction_cache: RedactionCache,
}

impl Default for LoggerState {
    fn default() -> Self {
        let rgr_dir = PathBuf::from(".rgr");
        let log_path = rgr_dir.join("log").join("rgr.log");
        Self {
            rgr_dir,
            log_path,
            explicit_path: false,
            level: LogLevel::Info,
            max_bytes: DEFAULT_MAX_BYTES,
            keep_files: DEFAULT_KEEP_FILES,
            stderr: true,
            redaction_cache: RedactionCache::default(),
        }
    }
}

impl LoggerState {
    fn should_write_file(&self) -> bool {
        self.explicit_path || self.rgr_dir.is_dir()
    }

    fn apply_config_json(&mut self, json_str: &str) -> Result<(), String> {
        let parsed: JsonValue = serde_json::from_str(json_str)
            .map_err(|e| format!("invalid logger config JSON: {e}"))?;
        let Some(obj) = parsed.as_object() else {
            return Err("logger config must be a JSON object".to_owned());
        };

        if let Some(dir) = obj.get("rgr_dir").and_then(JsonValue::as_str)
            && !dir.trim().is_empty()
        {
            self.rgr_dir = PathBuf::from(dir);
            if !self.explicit_path {
                self.log_path = self.rgr_dir.join("log").join("rgr.log");
            }
        }
        if let Some(path) = obj.get("path").and_then(JsonValue::as_str)
            && !path.trim().is_empty()
        {
            self.log_path = PathBuf::from(path);
            self.explicit_path = true;
        }
        if let Some(lvl) = obj.get("level").and_then(JsonValue::as_str)
            && !lvl.trim().is_empty()
        {
            self.level = lvl.parse()?;
        }
        if let Some(mb) = obj.get("max_size_mb").and_then(JsonValue::as_u64) {
            self.max_bytes = mb.saturating_mul(1024 * 1024);
        }
        if let Some(bytes) = obj.get("max_bytes").and_then(JsonValue::as_u64) {
            self.max_bytes = bytes;
        }
        if let Some(keep) = obj.get("keep_files").and_then(JsonValue::as_u64) {
            self.keep_files = usize::try_from(keep).unwrap_or(DEFAULT_KEEP_FILES).min(50);
        }
        if let Some(stderr_flag) = obj.get("stderr").and_then(JsonValue::as_bool) {
            self.stderr = stderr_flag;
        }

        Ok(())
    }

    fn write_entry(
        &mut self,
        level: LogLevel,
        tags: &[String],
        message: &str,
        fields: Option<&JsonMap<String, JsonValue>>,
    ) -> Result<bool, String> {
        if level < self.level {
            return Ok(false);
        }

        let raw_line = format_log_line(level, tags, message, fields);
        let pairs = self.redaction_cache.pairs_for(&self.rgr_dir);
        let safe_line = secrets::redact_secrets(&raw_line, pairs);

        if self.stderr {
            let _ = writeln!(std::io::stderr(), "{safe_line}");
        }

        if self.should_write_file() {
            append_with_rotation(&self.log_path, &safe_line, self.max_bytes, self.keep_files)?;
        }

        Ok(true)
    }

    fn tail(
        &self,
        limit: usize,
        tag_filter: Option<&str>,
        level_filter: Option<LogLevel>,
    ) -> Result<Vec<String>, String> {
        let clamped = limit.clamp(1, MAX_TAIL_LIMIT);
        let file = match File::open(&self.log_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(format!(
                    "failed to read log file `{}`: {e}",
                    self.log_path.display()
                ));
            }
        };

        let tag_needle = tag_filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|t| format!("[{t}]"));
        let level_needle = level_filter.map(|lvl| format!(" {} ", lvl.as_upper()));

        let mut ring = VecDeque::with_capacity(clamped);
        for line_res in BufReader::new(file).lines() {
            let line = line_res.map_err(|e| {
                format!("failed to read log file `{}`: {e}", self.log_path.display())
            })?;
            if let Some(ref lvl) = level_needle
                && !line.contains(lvl.as_str())
            {
                continue;
            }
            if let Some(ref tag) = tag_needle
                && !line.contains(tag.as_str())
            {
                continue;
            }
            if ring.len() == clamped {
                ring.pop_front();
            }
            ring.push_back(line);
        }

        Ok(ring.into_iter().collect())
    }
}

static SHARED_LOGGER: OnceLock<Arc<Mutex<LoggerState>>> = OnceLock::new();

fn shared_logger() -> &'static Arc<Mutex<LoggerState>> {
    SHARED_LOGGER.get_or_init(|| Arc::new(Mutex::new(LoggerState::default())))
}

fn format_log_line(
    level: LogLevel,
    tags: &[String],
    message: &str,
    fields: Option<&JsonMap<String, JsonValue>>,
) -> String {
    let ts = format_utc_timestamp(SystemTime::now());
    let mut out = String::with_capacity(message.len() + 64);
    out.push_str(&ts);
    out.push(' ');
    out.push_str(level.as_upper());

    for tag in tags {
        let clean = sanitize_single_line(tag);
        if !clean.is_empty() {
            out.push_str(" [");
            out.push_str(&clean);
            out.push(']');
        }
    }

    let clean_msg = sanitize_single_line(message);
    if !clean_msg.is_empty() {
        out.push(' ');
        out.push_str(&clean_msg);
    }

    if let Some(map) = fields {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for key in keys {
            if let Some(val) = map.get(key) {
                out.push(' ');
                out.push_str(&sanitize_single_line(key));
                out.push('=');
                out.push_str(&format_field_value(val));
            }
        }
    }

    out
}

fn sanitize_single_line(raw: &str) -> String {
    raw.replace('\r', "\\r").replace('\n', "\\n")
}

fn format_field_value(val: &JsonValue) -> String {
    match val {
        JsonValue::Null => "null".to_owned(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Number(n) => n.to_string(),
        JsonValue::String(s) => {
            let clean = sanitize_single_line(s);
            let needs_quotes = clean.is_empty()
                || clean
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '=' | '\\'));
            if needs_quotes {
                serde_json::to_string(&clean).unwrap_or_else(|_| format!("\"{clean}\""))
            } else {
                clean
            }
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_owned()),
    }
}

/// Format a [`SystemTime`] as `YYYY-MM-DDTHH:MM:SS.mmmZ` without external date crates.
fn format_utc_timestamp(now: SystemTime) -> String {
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs();
    let millis = dur.subsec_millis();

    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    let (year, month, day) = civil_from_days(i64::try_from(days).unwrap_or(0));
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
const fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    #[expect(
        clippy::cast_possible_truncation,
        reason = "month (1..=12) and day (1..=31) always fit in u32"
    )]
    (year, m as u32, d as u32)
}

fn rotated_path(base: &Path, index: usize) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(format!(".{index}"));
    PathBuf::from(os)
}

fn rotate_log_file(path: &Path, keep_files: usize) -> Result<(), String> {
    if keep_files == 0 {
        let _ = fs::remove_file(path);
        return Ok(());
    }

    let oldest = rotated_path(path, keep_files);
    let _ = fs::remove_file(&oldest);

    for idx in (1..keep_files).rev() {
        let src = rotated_path(path, idx);
        let dst = rotated_path(path, idx + 1);
        if src.exists() {
            fs::rename(&src, &dst).map_err(|e| {
                format!(
                    "failed to rotate `{}` -> `{}`: {e}",
                    src.display(),
                    dst.display()
                )
            })?;
        }
    }

    if path.exists() {
        let first = rotated_path(path, 1);
        fs::rename(path, &first).map_err(|e| {
            format!(
                "failed to rotate `{}` -> `{}`: {e}",
                path.display(),
                first.display()
            )
        })?;
    }

    Ok(())
}

fn append_with_rotation(
    path: &Path,
    line: &str,
    max_bytes: u64,
    keep_files: usize,
) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create log directory `{}`: {e}", parent.display()))?;
    }

    let incoming = u64::try_from(line.len().saturating_add(1)).unwrap_or(u64::MAX);
    if max_bytes > 0
        && let Ok(meta) = fs::metadata(path)
        && meta.len().saturating_add(incoming) > max_bytes
    {
        rotate_log_file(path, keep_files)?;
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("failed to open log file `{}`: {e}", path.display()))?;
    writeln!(file, "{line}")
        .map_err(|e| format!("failed to write log file `{}`: {e}", path.display()))?;
    Ok(())
}

unsafe extern "C" fn native_configure(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res: Result<(), NativeError> = {
        let call_args = ctx.args();
        match call_args.first().and_then(|v| v.to_string_lossy()) {
            None => Err(NativeError::Argument(
                "expected logger config JSON string".to_owned(),
            )),
            Some(raw) => {
                let mut guard = shared_logger().lock().expect("logger lock poisoned");
                guard.apply_config_json(&raw).map_err(NativeError::Argument)
            }
        }
    };
    match res {
        Ok(()) => Value::bool(true).into_raw(),
        Err(err) => err.raise(ctx),
    }
}

unsafe extern "C" fn native_write(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res: Result<bool, NativeError> = {
        let call_args = ctx.args();
        match call_args.first().and_then(|v| v.to_string_lossy()) {
            None => Err(NativeError::Argument(
                "expected log level string".to_owned(),
            )),
            Some(lvl) => match lvl.parse::<LogLevel>() {
                Err(err) => Err(NativeError::Argument(err)),
                Ok(level) => {
                    let tags_json = call_args
                        .get(1)
                        .and_then(|v| v.to_string_lossy())
                        .unwrap_or_else(|| "[]".to_owned());
                    let message = call_args
                        .get(2)
                        .and_then(|v| v.to_string_lossy())
                        .unwrap_or_default();
                    let fields_json = call_args.get(3).and_then(|v| v.to_string_lossy());
                    let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
                    let fields_map: Option<JsonMap<String, JsonValue>> = fields_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<JsonValue>(s).ok())
                        .and_then(|v| match v {
                            JsonValue::Object(map) if !map.is_empty() => Some(map),
                            _ => None,
                        });
                    let mut guard = shared_logger().lock().expect("logger lock poisoned");
                    guard
                        .write_entry(level, &tags, &message, fields_map.as_ref())
                        .map_err(NativeError::Runtime)
                }
            },
        }
    };
    match res {
        Ok(written) => Value::bool(written).into_raw(),
        Err(err) => err.raise(ctx),
    }
}

unsafe extern "C" fn native_level(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let level = shared_logger()
        .lock()
        .expect("logger lock poisoned")
        .level
        .as_lower();
    ctx.str(level).into_raw()
}

unsafe extern "C" fn native_set_level(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res: Result<LogLevel, NativeError> = {
        let call_args = ctx.args();
        match call_args.first().and_then(|v| v.to_string_lossy()) {
            None => Err(NativeError::Argument(
                "expected log level string".to_owned(),
            )),
            Some(s) => s.parse::<LogLevel>().map_err(NativeError::Argument),
        }
    };
    let lvl = match res {
        Ok(l) => l,
        Err(err) => err.raise(ctx),
    };
    shared_logger().lock().expect("logger lock poisoned").level = lvl;
    ctx.str(lvl.as_lower()).into_raw()
}

unsafe extern "C" fn native_path(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let path = shared_logger()
        .lock()
        .expect("logger lock poisoned")
        .log_path
        .display()
        .to_string();
    ctx.str(&path).into_raw()
}

unsafe extern "C" fn native_tail(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res: Result<String, NativeError> = {
        let call_args = ctx.args();
        let lim = call_args
            .first()
            .and_then(|v| v.as_i64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(DEFAULT_TAIL_LIMIT);
        let tag_opt = call_args.get(1).and_then(|v| v.to_string_lossy());
        let level_opt = call_args.get(2).and_then(|v| v.to_string_lossy());

        let parsed_level = match level_opt.as_deref() {
            Some(s) if !s.trim().is_empty() => s
                .parse::<LogLevel>()
                .map(Some)
                .map_err(NativeError::Argument),
            _ => Ok(None),
        };
        parsed_level.and_then(|lvl| {
            let guard = shared_logger().lock().expect("logger lock poisoned");
            guard
                .tail(lim, tag_opt.as_deref(), lvl)
                .map_err(NativeError::Runtime)
                .map(|lines| serde_json::to_string(&lines).unwrap_or_else(|_| "[]".to_owned()))
        })
    };
    match res {
        Ok(encoded) => ctx.str(&encoded).into_raw(),
        Err(err) => err.raise(ctx),
    }
}

/// Rust host module mounting `Rgr::Logger` and `Rgr.logger` into mruby VMs.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct LoggerModule;

impl HostModule for LoggerModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        let logger_cls = rgr.define_class(c"Logger", None);
        logger_cls.define_class_method(c"_configure", native_configure, args::req(1));
        logger_cls.define_class_method(c"_write", native_write, args::arg(3, 1));
        logger_cls.define_class_method(c"_level", native_level, args::none());
        logger_cls.define_class_method(c"_set_level", native_set_level, args::req(1));
        logger_cls.define_class_method(c"_path", native_path, args::none());
        logger_cls.define_class_method(c"_tail", native_tail, args::arg(0, 3));

        ctx.eval_named(LOGGER_RB_SOURCE.as_bytes(), c"<rgr-logger>/logger.rb")?;
        register_source(ctx, "logger", LOGGER_RB_SOURCE)?;
        register_doc(ctx, "logger", LOGGER_RBS)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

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
    fn logger_rotates_and_filters_tail_with_secret_redaction() {
        let tmp = unique_tmp_dir("rgr_logger_unit");
        let rgr_dir = tmp.join(".rgr");
        fs::create_dir_all(&rgr_dir).expect("create .rgr");

        let mut state = LoggerState {
            rgr_dir: rgr_dir.clone(),
            log_path: rgr_dir.join("log").join("rgr.log"),
            explicit_path: true,
            level: LogLevel::Debug,
            max_bytes: 180,
            keep_files: 2,
            stderr: false,
            redaction_cache: RedactionCache {
                rgr_dir: rgr_dir.clone(),
                mtimes: VaultMtimes::snapshot(&rgr_dir),
                pairs: vec![("API_KEY".to_owned(), "sk-super-secret-9999".to_owned())],
                initialized: true,
            },
        };

        let mut fields = JsonMap::new();
        fields.insert(
            "auth".to_owned(),
            JsonValue::String("sk-super-secret-9999".to_owned()),
        );
        fields.insert("ms".to_owned(), JsonValue::from(42));

        // Write enough lines to trigger rotation at least once.
        for idx in 0..6 {
            let written = state
                .write_entry(
                    if idx % 2 == 0 {
                        LogLevel::Info
                    } else {
                        LogLevel::Warn
                    },
                    &["pikpak".to_owned()],
                    &format!("request #{idx} token=sk-super-secret-9999"),
                    Some(&fields),
                )
                .expect("write log line");
            assert!(written);
        }

        assert!(state.log_path.exists(), "primary rgr.log must exist");
        assert!(
            rotated_path(&state.log_path, 1).exists(),
            "rotated rgr.log.1 must exist"
        );
        assert!(
            !rotated_path(&state.log_path, 3).exists(),
            "keep_files=2 must not leave rgr.log.3"
        );

        let raw = fs::read_to_string(&state.log_path).expect("read rgr.log");
        assert!(
            !raw.contains("sk-super-secret-9999"),
            "secret leaked in log:\n{raw}"
        );
        assert!(
            raw.contains("[REDACTED:API_KEY]"),
            "missing redaction marker:\n{raw}"
        );
        assert!(raw.contains("[pikpak]"), "missing tag:\n{raw}");

        let warns = state
            .tail(10, Some("pikpak"), Some(LogLevel::Warn))
            .expect("tail warn");
        assert_ne!(warns, [] as [String; 0]);
        assert!(
            warns
                .iter()
                .all(|l| l.contains(" WARN ") && l.contains("[pikpak]"))
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
