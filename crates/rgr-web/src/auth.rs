//! Localhost and LAN token-to-cookie authentication and `Origin` validation for `rgr-web`.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::hint::black_box;
use std::io::Write;
use std::path::Path;

use axum::http::{HeaderMap, header};

/// Name of the `HttpOnly` authentication cookie set after `?token=...` exchange.
pub const SESSION_COOKIE_NAME: &str = "rgr_session";

/// Cryptographically random session token protecting local HTTP and WebSocket endpoints.
#[derive(Clone)]
pub struct AuthToken {
    secret: String,
}

impl fmt::Debug for AuthToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthToken")
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl AuthToken {
    /// Generate a fresh 256-bit random hex token using the OS CSPRNG.
    ///
    /// # Errors
    /// Returns an error if the OS random number generator fails.
    pub fn generate() -> Result<Self, getrandom::Error> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes)?;
        let mut hex = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
        }
        Ok(Self { secret: hex })
    }

    /// Load an existing token from `path`, or generate and persist a fresh 256-bit
    /// token there (mode `0600` on Unix) so restarting `rgr web` does not kick out
    /// already-authenticated local or LAN browser tabs.
    ///
    /// # Errors
    /// Returns an error if generating random bytes fails. Filesystem persistence
    /// failures fall back cleanly to an in-memory generated token.
    pub fn load_or_create(path: &Path) -> Result<Self, getrandom::Error> {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if trimmed.len() >= 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(Self {
                    secret: trimmed.to_owned(),
                });
            }
        }
        let fresh = Self::generate()?;
        fresh.save_best_effort(path);
        Ok(fresh)
    }

    /// Generate a fresh token and overwrite `path` (mode `0600` on Unix).
    ///
    /// # Errors
    /// Returns an error if generating random bytes fails.
    pub fn rotate_at(path: &Path) -> Result<Self, getrandom::Error> {
        let fresh = Self::generate()?;
        fresh.save_best_effort(path);
        Ok(fresh)
    }

    fn save_best_effort(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        if let Ok(mut file) = opts.open(path) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // `O_CREAT` mode only applies to newly created files; explicitly tighten
                // permissions in case `path` pre-existed with a broader mode.
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            }
            let _ = writeln!(file, "{}", self.secret);
        }
    }

    /// Construct an [`AuthToken`] from an explicit secret string (primarily for tests).
    #[must_use]
    pub fn from_secret(secret: impl Into<String>) -> Self {
        Self {
            secret: secret.into(),
        }
    }

    /// Raw token value for constructing the initial one-time launch URL.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.secret
    }

    /// Best-effort constant-time equality check over equal-length candidate tokens.
    #[must_use]
    pub fn matches(&self, candidate: &str) -> bool {
        let a = self.secret.as_bytes();
        let b = candidate.as_bytes();
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0_u8;
        for (&x, &y) in a.iter().zip(b.iter()) {
            diff |= black_box(x ^ y);
        }
        black_box(diff) == 0
    }

    /// Build the `Set-Cookie` header value storing this token in an `HttpOnly` cookie.
    #[must_use]
    pub fn set_cookie_header(&self) -> String {
        format!(
            "{SESSION_COOKIE_NAME}={}; Path=/; HttpOnly; SameSite=Strict",
            self.secret
        )
    }

    /// Verify that incoming HTTP/WebSocket request headers carry a valid session cookie
    /// (or matching `Authorization: Bearer <token>` header).
    #[must_use]
    pub(crate) fn is_authorized(&self, headers: &HeaderMap) -> bool {
        if let Some(cookie_val) = extract_cookie(headers, SESSION_COOKIE_NAME)
            && self.matches(cookie_val)
        {
            return true;
        }
        if let Some(auth) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            && let Some(token) = auth.strip_prefix("Bearer ")
            && self.matches(token.trim())
        {
            return true;
        }
        false
    }
}

/// Extract a named cookie value from the `Cookie` request header.
#[must_use]
pub(crate) fn extract_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let trimmed = pair.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == name
            {
                return Some(v.trim());
            }
        }
    }
    None
}

fn is_loopback_origin(origin: &str, port: u16) -> bool {
    let Some(authority) = origin.strip_prefix("http://") else {
        return false;
    };
    let Some((host, port_str)) = authority.rsplit_once(':') else {
        return false;
    };
    port_str.parse::<u16>().ok() == Some(port)
        && matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Validate the `Origin` header on WebSocket upgrades against Cross-Site
/// WebSocket Hijacking (CSWSH).
///
/// - In localhost-only mode (`allow_lan == false`), only loopback origins matching
///   `port` are accepted (`127.0.0.1`, `localhost`, `[::1]`).
/// - In LAN mode (`allow_lan == true`), same-host origins matching the request's
///   `Host` header (plus loopback origins on `port`) are accepted, while third-party
///   sites (`https://evil.example`, etc.) are rejected with `403 Forbidden`.
#[must_use]
pub(crate) fn is_valid_origin(headers: &HeaderMap, port: u16, allow_lan: bool) -> bool {
    let Some(origin_val) = headers.get(header::ORIGIN) else {
        // Non-browser clients (e.g. curl/tests without Origin) are still gated by cookie/bearer.
        return true;
    };
    let Ok(origin) = origin_val.to_str() else {
        return false;
    };
    if is_loopback_origin(origin, port) {
        return true;
    }

    if !allow_lan {
        return false;
    }

    let Some(host_val) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(origin_authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    if origin_authority.contains('/') {
        return false;
    }
    origin_authority.eq_ignore_ascii_case(host_val.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn token_matches_and_cookie_auth_works() {
        let tok = AuthToken::from_secret("deadbeef1234");
        assert!(tok.matches("deadbeef1234"));
        assert!(!tok.matches("deadbeef1235"));
        assert!(!tok.matches("short"));

        let mut headers = HeaderMap::new();
        assert!(!tok.is_authorized(&headers));

        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("other=1; rgr_session=deadbeef1234"),
        );
        assert!(tok.is_authorized(&headers));
    }

    #[test]
    fn origin_validation_blocks_remote_origins_and_supports_same_host_lan() {
        let mut headers = HeaderMap::new();
        assert!(is_valid_origin(&headers, 7878, false));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:7878"),
        );
        assert!(is_valid_origin(&headers, 7878, false));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://localhost:7878"),
        );
        assert!(is_valid_origin(&headers, 7878, false));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://[::1]:7878"),
        );
        assert!(is_valid_origin(&headers, 7878, false));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://192.168.1.50:7878"),
        );
        headers.insert(header::HOST, HeaderValue::from_static("192.168.1.50:7878"));
        // Blocked in localhost-only mode, allowed when same-host in LAN mode
        assert!(!is_valid_origin(&headers, 7878, false));
        assert!(is_valid_origin(&headers, 7878, true));

        // Cross-site attack is still blocked even in LAN mode
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert!(!is_valid_origin(&headers, 7878, false));
        assert!(!is_valid_origin(&headers, 7878, true));

        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:9999"),
        );
        assert!(!is_valid_origin(&headers, 7878, false));
        assert!(!is_valid_origin(&headers, 7878, true));
    }

    #[cfg(unix)]
    #[test]
    fn rotate_at_tightens_preexisting_permissive_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let path =
            std::env::temp_dir().join(format!("rgr_token_perm_test_{}.txt", std::process::id()));
        fs::write(&path, "old-token\n").expect("write pre-existing token");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("set 0644");

        let _tok = AuthToken::rotate_at(&path).expect("rotate token");
        let mode = fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        let _ = fs::remove_file(&path);
        assert_eq!(mode, 0o600);
    }
}
