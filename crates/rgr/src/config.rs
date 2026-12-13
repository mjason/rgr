//! Project (`.rgr/config.toml`, `.rgr/.env`) and global (`~/.config/rgr/`)
//! configuration resolution, unified `.env` / TOML parsing, and deterministic
//! 5-digit port allocation.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Lower bound (inclusive) for auto-assigned 5-digit project Web UI ports.
pub(crate) const PORT_MIN: u16 = 10_000;
/// Upper bound (inclusive) for auto-assigned 5-digit project Web UI ports,
/// staying strictly below the IANA dynamic/ephemeral range (`49152..=65535`).
pub(crate) const PORT_MAX: u16 = 49_151;
/// Number of distinct ports in `PORT_MIN..=PORT_MAX`.
const PORT_SPAN: u16 = PORT_MAX - PORT_MIN + 1;
/// Maximum consecutive candidates probed for local availability during `rgr init`.
const PORT_PROBE_LIMIT: u16 = 256;
/// Backward-compatible fallback port when no CLI flag, env var, or config file sets one.
pub(crate) const FALLBACK_WEB_PORT: u16 = 7878;

#[derive(Debug, Default, Deserialize)]
struct RgrConfigFile {
    #[serde(default)]
    web: WebSection,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WebSection {
    host: Option<String>,
    port: Option<u16>,
    lan: Option<bool>,
}

#[derive(Debug, Default, Clone, Copy)]
struct EnvWebOverrides<'a> {
    host: Option<&'a str>,
    port: Option<&'a str>,
}

/// Resolve the user-level global configuration directory (`~/.config/rgr/` on Unix/macOS,
/// `%APPDATA%\rgr` on Windows, or `$RGR_CONFIG_DIR` when explicitly overridden).
#[must_use]
pub(crate) fn global_config_dir() -> Option<PathBuf> {
    if let Some(override_dir) = non_empty_env("RGR_CONFIG_DIR") {
        return Some(PathBuf::from(override_dir));
    }

    #[cfg(windows)]
    {
        if let Some(appdata) = non_empty_env("APPDATA") {
            return Some(PathBuf::from(appdata).join("rgr"));
        }
        non_empty_env("USERPROFILE").map(|home| PathBuf::from(home).join(".config").join("rgr"))
    }

    #[cfg(not(windows))]
    {
        if let Some(xdg) = non_empty_env("XDG_CONFIG_HOME") {
            return Some(PathBuf::from(xdg).join("rgr"));
        }
        non_empty_env("HOME").map(|home| PathBuf::from(home).join(".config").join("rgr"))
    }
}

/// Return `<rgr_dir>/config.toml`.
#[must_use]
pub(crate) fn project_config_file(rgr_dir: &Path) -> PathBuf {
    rgr_dir.join("config.toml")
}

/// Return `<rgr_dir>/.env`.
#[must_use]
pub(crate) fn project_env_file(rgr_dir: &Path) -> PathBuf {
    rgr_dir.join(".env")
}

/// Compute a deterministic 5-digit port in `10000..=49151` from a project's canonical path.
#[must_use]
pub(crate) fn stable_hash_port(project_root: &Path) -> u16 {
    let canonical = fs::canonicalize(project_root).unwrap_or_else(|_| {
        if project_root.is_absolute() {
            project_root.to_path_buf()
        } else {
            env::current_dir()
                .map_or_else(|_| project_root.to_path_buf(), |cwd| cwd.join(project_root))
        }
    });
    let normalized = canonical.to_string_lossy();
    let hash = fnv1a_64(normalized.as_bytes());
    let offset = u16::try_from(hash % u64::from(PORT_SPAN)).unwrap_or(0);
    PORT_MIN + offset
}

/// Choose a 5-digit port in `10000..=49151` for a newly initialized project.
///
/// Starts from [`stable_hash_port`] and probes consecutive ports on `127.0.0.1`
/// so two projects initialized on the same host never collide on an active port.
#[must_use]
pub(crate) fn pick_project_port(project_root: &Path) -> u16 {
    let base = stable_hash_port(project_root);
    pick_available_port_from(base)
}

fn pick_available_port_from(base: u16) -> u16 {
    let base_offset = base.saturating_sub(PORT_MIN) % PORT_SPAN;
    for step in 0..PORT_PROBE_LIMIT {
        let candidate = PORT_MIN + ((base_offset + step) % PORT_SPAN);
        if is_local_port_available(candidate) {
            return candidate;
        }
    }
    PORT_MIN + base_offset
}

fn is_local_port_available(port: u16) -> bool {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
}

/// Parse `.env` text into a deterministic map of non-empty `KEY -> VALUE` pairs.
///
/// Supports UTF-8 BOM, CRLF line endings, `#` comment lines, optional `export `
/// prefixes, single-quoted literals, double-quoted strings with standard escapes
/// (`\n`, `\r`, `\t`, `\"`, `\\`), inline ` # comment` stripping, last-line-wins
/// duplicate keys, and explicit empty assignments (`KEY=`) clearing earlier values
/// in the same file.
#[must_use]
pub(crate) fn parse_dotenv_str(content: &str) -> BTreeMap<String, String> {
    let mut parsed = BTreeMap::new();
    let body = content.strip_prefix('\u{feff}').unwrap_or(content);

    for raw in body.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map_or(line, str::trim);
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() {
            continue;
        }

        let val = parse_dotenv_value(raw_val);
        if val.is_empty() {
            parsed.remove(key);
        } else {
            parsed.insert(key.to_owned(), val);
        }
    }

    parsed
}

fn parse_dotenv_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        return parse_double_quoted_dotenv(rest);
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        if let Some(end) = rest.find('\'') {
            return rest[..end].to_owned();
        }
        return trimmed.to_owned();
    }
    trimmed.split(" #").next().unwrap_or("").trim().to_owned()
}

fn parse_double_quoted_dotenv(rest: &str) -> String {
    let mut out = String::with_capacity(rest.len());
    let mut chars = rest.chars();
    let mut closed = false;
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') | None => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
            },
            '"' => {
                closed = true;
                break;
            }
            other => out.push(other),
        }
    }
    if closed { out } else { format!("\"{rest}") }
}

/// Load and parse a `.env` file into a deterministic `BTreeMap`.
///
/// Returns `Ok(None)` when the file does not exist.
///
/// # Errors
/// Returns an error string if the file exists but cannot be read.
pub(crate) fn parse_dotenv_file(path: &Path) -> Result<Option<BTreeMap<String, String>>, String> {
    let Some(raw) = read_optional_file(path)? else {
        return Ok(None);
    };
    Ok(Some(parse_dotenv_str(&raw)))
}

/// Load a `.env` file and serialize its parsed `KEY -> VALUE` map as a JSON object
/// for the embedded Ruby VM.
///
/// Returns `Ok(None)` when the file does not exist.
///
/// # Errors
/// Returns an error string if the file exists but cannot be read or JSON-encoded.
pub(crate) fn load_dotenv_as_json(path: &Path) -> Result<Option<String>, String> {
    let Some(entries) = parse_dotenv_file(path)? else {
        return Ok(None);
    };
    serde_json::to_string(&entries)
        .map(Some)
        .map_err(|e| format!("failed to encode `{}` as JSON: {e}", path.display()))
}

/// Load a TOML file and serialize its parsed tree as a JSON string for the embedded Ruby VM.
///
/// Returns `Ok(None)` when the file does not exist.
///
/// # Errors
/// Returns an error string if the file exists but cannot be read or contains invalid TOML.
pub(crate) fn load_toml_as_json(path: &Path) -> Result<Option<String>, String> {
    let Some(raw) = read_optional_file(path)? else {
        return Ok(None);
    };
    let value: toml::Value =
        toml::from_str(&raw).map_err(|e| format!("invalid TOML in `{}`: {e}", path.display()))?;
    serde_json::to_string(&value)
        .map(Some)
        .map_err(|e| format!("failed to encode `{}` as JSON: {e}", path.display()))
}

/// Merge top-level sections from `patch_json` into a TOML file and write it atomically.
///
/// Existing unrelated top-level sections (such as `[web]`, `[memory]`, `[runtime]`, `[log]`)
/// are preserved intact. Setting a top-level section to JSON `null` removes that section.
///
/// # Errors
/// Returns an error string if the existing file cannot be parsed, `patch_json` is not a JSON
/// object, TOML serialization fails, or writing the file fails.
pub(crate) fn save_toml_sections_from_json(path: &Path, patch_json: &str) -> Result<(), String> {
    let mut root: toml::Table = match read_optional_file(path)? {
        Some(raw) if !raw.trim().is_empty() => toml::from_str(&raw)
            .map_err(|e| format!("invalid TOML in `{}`: {e}", path.display()))?,
        _ => toml::Table::new(),
    };

    let updates: serde_json::Value = serde_json::from_str(patch_json)
        .map_err(|e| format!("invalid JSON patch for `{}`: {e}", path.display()))?;
    let serde_json::Value::Object(entries) = updates else {
        return Err("TOML patch must be a JSON object".to_owned());
    };

    for (key, val) in entries {
        if let Some(toml_val) = json_to_toml_value(val)? {
            root.insert(key, toml_val);
        } else {
            root.remove(&key);
        }
    }

    let rendered = toml::to_string_pretty(&root)
        .map_err(|e| format!("failed to serialize TOML for `{}`: {e}", path.display()))?;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory `{}`: {e}", parent.display()))?;
    }

    write_file_atomic(path, rendered.as_bytes())
}

fn json_to_toml_value(val: serde_json::Value) -> Result<Option<toml::Value>, String> {
    match val {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Bool(b) => Ok(Some(toml::Value::Boolean(b))),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(toml::Value::Integer(i)))
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    Ok(Some(toml::Value::Integer(i)))
                } else {
                    n.as_f64()
                        .map(|f| Some(toml::Value::Float(f)))
                        .ok_or_else(|| format!("number `{n}` out of TOML range"))
                }
            } else if let Some(f) = n.as_f64() {
                Ok(Some(toml::Value::Float(f)))
            } else {
                Err(format!("unsupported JSON number `{n}`"))
            }
        }
        serde_json::Value::String(s) => Ok(Some(toml::Value::String(s))),
        serde_json::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if let Some(converted) = json_to_toml_value(item)? {
                    out.push(converted);
                }
            }
            Ok(Some(toml::Value::Array(out)))
        }
        serde_json::Value::Object(map) => {
            let mut table = toml::Table::new();
            for (k, v) in map {
                if let Some(converted) = json_to_toml_value(v)? {
                    table.insert(k, converted);
                }
            }
            Ok(Some(toml::Value::Table(table)))
        }
    }
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.toml");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{fname}.tmp.{}.{nanos}.{seq}", std::process::id()));
    fs::write(&tmp_path, bytes)
        .map_err(|e| format!("failed to write temp file `{}`: {e}", tmp_path.display()))?;
    if let Err(rename_err) = fs::rename(&tmp_path, path) {
        #[cfg(windows)]
        {
            // On Windows, `rename` fails if the destination exists; fall back to
            // direct overwrite while keeping `tmp_path` intact until write succeeds.
            if fs::write(path, bytes).is_ok() {
                let _ = fs::remove_file(&tmp_path);
                return Ok(());
            }
        }
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to replace `{}`: {rename_err}",
            path.display()
        ));
    }
    Ok(())
}

/// Resolve Web UI `(host, port)` across all configuration layers:
///
/// `CLI flags > process ENV > .rgr/.env > .rgr/config.toml > ~/.config/rgr/.env > ~/.config/rgr/config.toml > defaults`
///
/// # Errors
/// Returns an error string if an existing `config.toml` contains invalid TOML, unknown
/// `[web]` keys, if an existing `.env` file cannot be read, or if any configured host IP /
/// port value in ENV, `.env`, or `config.toml` cannot be parsed.
pub(crate) fn resolve_web_bind(
    rgr_dir: &Path,
    cli_host: Option<IpAddr>,
    cli_port: Option<u16>,
) -> Result<(IpAddr, u16), String> {
    let global_dir = global_config_dir();
    let env_host = non_empty_env("RGR_WEB_HOST");
    let env_port = non_empty_env("RGR_WEB_PORT");
    resolve_web_bind_with_sources(
        rgr_dir,
        global_dir.as_deref(),
        EnvWebOverrides {
            host: env_host.as_deref(),
            port: env_port.as_deref(),
        },
        cli_host,
        cli_port,
    )
}

fn resolve_web_bind_with_sources(
    rgr_dir: &Path,
    global_dir: Option<&Path>,
    env_overrides: EnvWebOverrides<'_>,
    cli_host: Option<IpAddr>,
    cli_port: Option<u16>,
) -> Result<(IpAddr, u16), String> {
    let project_env_path = project_env_file(rgr_dir);
    let project_env = parse_dotenv_file(&project_env_path)?;
    let project_cfg_path = project_config_file(rgr_dir);
    let project_cfg = load_config_file(&project_cfg_path)?;

    let global_env_path = global_dir.map(|d| d.join(".env"));
    let global_env = match global_env_path.as_deref() {
        Some(path) => parse_dotenv_file(path)?,
        None => None,
    };
    let global_cfg_path = global_dir.map(|d| d.join("config.toml"));
    let global_cfg = match global_cfg_path.as_deref() {
        Some(path) => load_config_file(path)?,
        None => None,
    };

    let project_env_pair = project_env
        .as_ref()
        .map(|entries| (project_env_path.as_path(), entries));
    let project_cfg_pair = project_cfg
        .as_ref()
        .map(|cfg| (project_cfg_path.as_path(), cfg));
    let global_env_pair = global_env_path.as_deref().zip(global_env.as_ref());
    let global_cfg_pair = global_cfg_path.as_deref().zip(global_cfg.as_ref());

    let host = resolve_host(
        cli_host,
        env_overrides.host,
        project_env_pair,
        project_cfg_pair,
        global_env_pair,
        global_cfg_pair,
    )?;

    let port = resolve_port(
        cli_port,
        env_overrides.port,
        project_env_pair,
        project_cfg.as_ref(),
        global_env_pair,
        global_cfg.as_ref(),
    )?;

    Ok((host, port))
}

type DotenvSource<'a> = Option<(&'a Path, &'a BTreeMap<String, String>)>;
type TomlSource<'a> = Option<(&'a Path, &'a RgrConfigFile)>;

fn resolve_host(
    cli_host: Option<IpAddr>,
    env_host: Option<&str>,
    project_env: DotenvSource<'_>,
    project_cfg: TomlSource<'_>,
    global_env: DotenvSource<'_>,
    global_cfg: TomlSource<'_>,
) -> Result<IpAddr, String> {
    if let Some(host) = cli_host {
        return Ok(host);
    }
    if let Some(raw) = env_host {
        return parse_ip_value(raw, "environment variable `RGR_WEB_HOST`");
    }
    if let Some((path, entries)) = project_env
        && let Some(raw) = entries.get("RGR_WEB_HOST")
    {
        return parse_ip_value(raw, &format!("`{}`", path.display()));
    }
    if let Some((path, cfg)) = project_cfg
        && let Some(host) = parse_web_section_host(path, &cfg.web)?
    {
        return Ok(host);
    }
    if let Some((path, entries)) = global_env
        && let Some(raw) = entries.get("RGR_WEB_HOST")
    {
        return parse_ip_value(raw, &format!("`{}`", path.display()));
    }
    if let Some((path, cfg)) = global_cfg
        && let Some(host) = parse_web_section_host(path, &cfg.web)?
    {
        return Ok(host);
    }
    Ok(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

fn resolve_port(
    cli_port: Option<u16>,
    env_port: Option<&str>,
    project_env: DotenvSource<'_>,
    project_cfg: Option<&RgrConfigFile>,
    global_env: DotenvSource<'_>,
    global_cfg: Option<&RgrConfigFile>,
) -> Result<u16, String> {
    if let Some(port) = cli_port {
        return Ok(port);
    }
    if let Some(raw) = env_port {
        return parse_port_value(raw, "environment variable `RGR_WEB_PORT`");
    }
    if let Some((path, entries)) = project_env
        && let Some(raw) = entries.get("RGR_WEB_PORT")
    {
        return parse_port_value(raw, &format!("`{}`", path.display()));
    }
    if let Some(port) = project_cfg.and_then(|c| c.web.port) {
        return Ok(port);
    }
    if let Some((path, entries)) = global_env
        && let Some(raw) = entries.get("RGR_WEB_PORT")
    {
        return parse_port_value(raw, &format!("`{}`", path.display()));
    }
    if let Some(port) = global_cfg.and_then(|c| c.web.port) {
        return Ok(port);
    }
    Ok(FALLBACK_WEB_PORT)
}

fn parse_web_section_host(path: &Path, web: &WebSection) -> Result<Option<IpAddr>, String> {
    if let Some(raw) = web.host.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return raw
            .parse::<IpAddr>()
            .map(Some)
            .map_err(|_| format!("invalid `[web].host` IP `{raw}` in `{}`", path.display()));
    }
    if let Some(lan) = web.lan {
        let ip = if lan {
            Ipv4Addr::UNSPECIFIED
        } else {
            Ipv4Addr::LOCALHOST
        };
        return Ok(Some(IpAddr::V4(ip)));
    }
    Ok(None)
}

fn read_optional_file(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("failed to read `{}`: {e}", path.display())),
    }
}

fn load_config_file(path: &Path) -> Result<Option<RgrConfigFile>, String> {
    let Some(raw) = read_optional_file(path)? else {
        return Ok(None);
    };
    toml::from_str::<RgrConfigFile>(&raw)
        .map(Some)
        .map_err(|e| format!("invalid TOML in `{}`: {e}", path.display()))
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn parse_ip_value(raw: &str, source: &str) -> Result<IpAddr, String> {
    raw.parse::<IpAddr>()
        .map_err(|_| format!("invalid `RGR_WEB_HOST` IP `{raw}` in {source}"))
}

fn parse_port_value(raw: &str, source: &str) -> Result<u16, String> {
    raw.parse::<u16>()
        .map_err(|_| format!("invalid `RGR_WEB_PORT` value `{raw}` in {source}"))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(prefix: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "{prefix}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parse_dotenv_str_handles_quotes_comments_exports_and_clears() {
        let input = "\u{feff}# leading comment\r\n\
            export FOO = bar # inline comment\r\n\
            DOUBLE=\"hello\\nworld \\\"ok\\\"\" # trailing comment\r\n\
            SINGLE='literal # not comment \\n' # trailing\r\n\
            DUP=first\r\n\
            DUP=second\r\n\
            CLEARED=value\r\n\
            CLEARED=\r\n\
            EMPTY=\r\n";

        let map = parse_dotenv_str(input);
        assert_eq!(map.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(
            map.get("DOUBLE").map(String::as_str),
            Some("hello\nworld \"ok\"")
        );
        assert_eq!(
            map.get("SINGLE").map(String::as_str),
            Some("literal # not comment \\n")
        );
        assert_eq!(map.get("DUP").map(String::as_str), Some("second"));
        assert!(!map.contains_key("CLEARED"));
        assert!(!map.contains_key("EMPTY"));
    }

    #[test]
    fn stable_hash_port_is_deterministic_and_five_digits() {
        let alpha = Path::new("/tmp/rgr-project-alpha");
        let beta = Path::new("/tmp/rgr-project-beta");
        let alpha_first = stable_hash_port(alpha);
        let alpha_second = stable_hash_port(alpha);
        let beta_port = stable_hash_port(beta);

        assert_eq!(alpha_first, alpha_second);
        assert!((PORT_MIN..=PORT_MAX).contains(&alpha_first));
        assert!((PORT_MIN..=PORT_MAX).contains(&beta_port));
        assert_ne!(alpha_first, beta_port);
    }

    #[test]
    fn pick_available_port_skips_occupied_port() {
        let target = pick_available_port_from(24_817);
        let _occupied =
            TcpListener::bind((Ipv4Addr::LOCALHOST, target)).expect("bind available test port");

        let picked = pick_available_port_from(target);
        assert_ne!(picked, target, "must skip busy port {target}");
        assert!((PORT_MIN..=PORT_MAX).contains(&picked));
    }

    #[test]
    fn resolve_web_bind_respects_all_seven_precedence_layers() {
        let root = tmp_dir("rgr_cfg_precedence");
        let project_rgr = root.join("proj/.rgr");
        let global_rgr = root.join("global");
        fs::create_dir_all(&project_rgr).expect("create project .rgr");
        fs::create_dir_all(&global_rgr).expect("create global rgr");
        let no_env = EnvWebOverrides::default();

        // 1. Built-in fallback when nothing exists.
        let (host, port) =
            resolve_web_bind_with_sources(&project_rgr, Some(&global_rgr), no_env, None, None)
                .expect("resolve fallback");
        assert_eq!(host, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(port, FALLBACK_WEB_PORT);

        // 2. Global config.toml sets lan=true and default port.
        fs::write(
            global_rgr.join("config.toml"),
            "[web]\nlan = true\nport = 21111\n",
        )
        .expect("write global config.toml");
        let (host, port) =
            resolve_web_bind_with_sources(&project_rgr, Some(&global_rgr), no_env, None, None)
                .expect("resolve global config.toml");
        assert_eq!(host, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(port, 21111);

        // 3. Global .env overrides global config.toml.
        fs::write(global_rgr.join(".env"), "RGR_WEB_PORT=22222\n").expect("write global .env");
        let (host, port) =
            resolve_web_bind_with_sources(&project_rgr, Some(&global_rgr), no_env, None, None)
                .expect("resolve global .env");
        assert_eq!(host, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(port, 22222);

        // 4. Project config.toml overrides global .env and global config.toml while inheriting host.
        fs::write(project_rgr.join("config.toml"), "[web]\nport = 33333\n")
            .expect("write project config.toml");
        let (host, port) =
            resolve_web_bind_with_sources(&project_rgr, Some(&global_rgr), no_env, None, None)
                .expect("resolve project config.toml");
        assert_eq!(host, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(port, 33333);

        // 5. Project .env overrides project config.toml (and last duplicate key wins).
        fs::write(
            project_rgr.join(".env"),
            "RGR_WEB_PORT=40000\nRGR_WEB_PORT=44444\n",
        )
        .expect("write project .env");
        let (_, port) =
            resolve_web_bind_with_sources(&project_rgr, Some(&global_rgr), no_env, None, None)
                .expect("resolve project .env");
        assert_eq!(port, 44444);

        // 6. Process ENV overrides project .env.
        let (host, port) = resolve_web_bind_with_sources(
            &project_rgr,
            Some(&global_rgr),
            EnvWebOverrides {
                host: Some("127.0.0.1"),
                port: Some("45000"),
            },
            None,
            None,
        )
        .expect("resolve process env");
        assert_eq!(host, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(port, 45000);

        // 7. CLI overrides everything.
        let (host, port) = resolve_web_bind_with_sources(
            &project_rgr,
            Some(&global_rgr),
            EnvWebOverrides {
                host: Some("0.0.0.0"),
                port: Some("45000"),
            },
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            Some(45555),
        )
        .expect("resolve cli");
        assert_eq!(host, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(port, 45555);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_web_bind_rejects_invalid_env_dotenv_and_unknown_web_keys() {
        let root = tmp_dir("rgr_cfg_errors");
        let project_rgr = root.join("proj/.rgr");
        fs::create_dir_all(&project_rgr).expect("create project .rgr");

        // Invalid process ENV host must error rather than falling back silently.
        let err = resolve_web_bind_with_sources(
            &project_rgr,
            None,
            EnvWebOverrides {
                host: Some("not-an-ip"),
                port: None,
            },
            None,
            None,
        )
        .expect_err("must reject invalid RGR_WEB_HOST env");
        assert!(err.contains("RGR_WEB_HOST"), "err: {err}");

        // Invalid .env port must error rather than falling back silently.
        fs::write(project_rgr.join(".env"), "RGR_WEB_PORT=not-a-port\n").expect("write bad .env");
        let err = resolve_web_bind_with_sources(
            &project_rgr,
            None,
            EnvWebOverrides::default(),
            None,
            None,
        )
        .expect_err("must reject invalid RGR_WEB_PORT in .env");
        assert!(err.contains("RGR_WEB_PORT"), "err: {err}");
        let _ = fs::remove_file(project_rgr.join(".env"));

        // Unknown field inside `[web]` must be caught.
        fs::write(project_rgr.join("config.toml"), "[web]\nprot = 24817\n")
            .expect("write typo config.toml");
        let err = resolve_web_bind_with_sources(
            &project_rgr,
            None,
            EnvWebOverrides::default(),
            None,
            None,
        )
        .expect_err("must reject unknown key in [web]");
        assert!(err.contains("unknown field `prot`"), "err: {err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_toml_as_json_reports_invalid_toml() {
        let root = tmp_dir("rgr_cfg_invalid");
        let bad = root.join("config.toml");
        fs::write(&bad, "[web\nport = 'oops'\n").expect("write invalid toml");

        let err = load_toml_as_json(&bad).expect_err("must reject invalid toml");
        assert!(err.contains("invalid TOML"), "err: {err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_toml_sections_preserves_unrelated_tables_and_roundtrips() {
        let dir = tmp_dir("rgr_save_toml");
        let path = dir.join("nested").join("config.toml");
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, "[web]\nport = 23456\nlan = false\n").expect("seed config");

        let updates = serde_json::json!({
            "model": { "active": "sglang/demo-model-32b-fp8" },
            "providers": {
                "sglang": {
                    "base_url": "https://llm.example.test/v1",
                    "api_key_env": "",
                    "files_api": false,
                    "models": [
                        {
                            "id": "demo-model-32b-fp8",
                            "alias": "demo32b",
                            "context_window": 131_072,
                            "max_tokens": 16_384,
                            "vision": false,
                            "thinking": true
                        }
                    ]
                }
            }
        })
        .to_string();

        save_toml_sections_from_json(&path, &updates).expect("save toml sections");

        let loaded = load_toml_as_json(&path)
            .expect("reload toml")
            .expect("file exists");
        let parsed: serde_json::Value = serde_json::from_str(&loaded).expect("parse json");
        assert_eq!(parsed["web"]["port"], 23456);
        assert_eq!(parsed["model"]["active"], "sglang/demo-model-32b-fp8");
        assert_eq!(
            parsed["providers"]["sglang"]["models"][0]["alias"],
            "demo32b"
        );
        assert_eq!(
            parsed["providers"]["sglang"]["models"][0]["context_window"],
            131_072
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
