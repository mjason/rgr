//! Authenticated file & image upload storage (`.rgr/uploads/`) for `rgr-web`.
//!
//! Files uploaded via `POST /api/uploads` are stored under `<uploads_dir>` with a
//! random hex prefix and sanitized basename. `GET /uploads/{id}` enforces strict
//! single-segment filename validation, `X-Content-Type-Options: nosniff`, and
//! `Content-Disposition: inline` strictly for safe raster image formats (`PNG`,
//! `JPEG`, `WebP`, `GIF`); all other files are served as `attachment` to prevent
//! stored XSS on the local Web UI origin.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Maximum allowed single-file upload size (25 MiB).
pub(crate) const MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;

const MAX_BASENAME_CHARS: usize = 80;
const MAX_EXT_CHARS: usize = 12;

/// Errors returned when validating or persisting an uploaded file.
#[derive(Debug, thiserror::Error)]
pub(crate) enum UploadError {
    /// Upload body was zero bytes.
    #[error("uploaded file is empty")]
    Empty,
    /// Upload body exceeded [`MAX_UPLOAD_BYTES`].
    #[error("uploaded file exceeds {max_mib} MiB limit")]
    TooLarge { max_mib: usize },
    /// Filesystem or OS entropy failure while persisting the file.
    #[error("upload storage error: {0}")]
    Io(String),
}

/// Metadata returned to the browser after storing an uploaded attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredUpload {
    pub(crate) id: String,
    pub(crate) original_name: String,
    pub(crate) mime_type: String,
    pub(crate) size: usize,
    pub(crate) is_image: bool,
    pub(crate) url: String,
    pub(crate) path: PathBuf,
}

/// Detect safe raster image MIME type from file magic bytes.
#[must_use]
pub(crate) fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Returns `true` only for raster image MIME types safe to render `inline` in browsers
/// and send directly to `DeepSeek` V4 vision.
#[must_use]
pub(crate) fn is_safe_inline_image_mime(mime: &str) -> bool {
    matches!(
        mime.split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    )
}

fn default_ext_for_image(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "bin",
    }
}

/// Percent-decode an HTTP header filename value (best-effort UTF-8).
#[must_use]
pub(crate) fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Sanitize a user-provided filename to a safe single-segment ASCII-friendly filename,
/// preserving the file extension even when long stems are truncated.
fn sanitize_storage_name(raw_name: &str, fallback_ext: Option<&str>) -> String {
    let base = raw_name.rsplit(['/', '\\']).next().unwrap_or("").trim();

    let (raw_stem, raw_ext) = match base.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => {
            let clean_ext: String = e
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .take(MAX_EXT_CHARS)
                .collect();
            if clean_ext.is_empty() {
                (base, None)
            } else {
                (s, Some(clean_ext))
            }
        }
        _ => (base, None),
    };

    let ext_reserve = raw_ext.as_ref().map_or(0, |e| e.len() + 1);
    let max_stem = MAX_BASENAME_CHARS.saturating_sub(ext_reserve).max(1);

    let mut stem = String::with_capacity(raw_stem.len().min(max_stem));
    for ch in raw_stem.chars() {
        if stem.len() >= max_stem {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            stem.push(ch);
        } else if ch.is_whitespace() {
            stem.push('_');
        }
    }

    let trimmed_stem = stem.trim_matches('.').trim_matches('_');
    if !trimmed_stem.is_empty() && trimmed_stem != "." && trimmed_stem != ".." {
        return match raw_ext {
            Some(ext) => format!("{trimmed_stem}.{ext}"),
            None => trimmed_stem.to_owned(),
        };
    }

    let ext = raw_ext.as_deref().or(fallback_ext).unwrap_or("bin");
    format!("upload.{ext}")
}

fn clean_display_name(raw_name: &str, fallback: &str) -> String {
    let base = raw_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>();
    let trimmed = base.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.chars().take(120).collect()
    }
}

fn random_hex_prefix() -> Result<String, UploadError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes)
        .map_err(|e| UploadError::Io(format!("failed to generate upload id: {e}")))?;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    Ok(out)
}

/// Persist an uploaded file into `uploads_dir` and return its metadata.
///
/// # Errors
/// Returns [`UploadError`] if the upload is empty, exceeds [`MAX_UPLOAD_BYTES`],
/// or fails to write to disk.
pub(crate) fn save_upload(
    uploads_dir: &Path,
    raw_name: &str,
    declared_mime: &str,
    bytes: &[u8],
) -> Result<StoredUpload, UploadError> {
    if bytes.is_empty() {
        return Err(UploadError::Empty);
    }
    if bytes.len() > MAX_UPLOAD_BYTES {
        return Err(UploadError::TooLarge {
            max_mib: MAX_UPLOAD_BYTES / (1024 * 1024),
        });
    }

    let sniffed_img = sniff_image_mime(bytes);
    let is_image = sniffed_img.is_some();
    let mime_type = if let Some(img_mime) = sniffed_img {
        img_mime.to_owned()
    } else {
        let base_mime = declared_mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if base_mime.is_empty() || base_mime.starts_with("image/") {
            // Never trust a spoofed `image/*` Content-Type when magic bytes don't match.
            "application/octet-stream".to_owned()
        } else {
            base_mime
        }
    };

    let safe_tail = sanitize_storage_name(raw_name, sniffed_img.map(default_ext_for_image));
    let display_name = clean_display_name(raw_name, &safe_tail);
    let id = format!("{}-{safe_tail}", random_hex_prefix()?);

    fs::create_dir_all(uploads_dir)
        .map_err(|e| UploadError::Io(format!("failed to create uploads dir: {e}")))?;
    let dest = uploads_dir.join(&id);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&dest)
        .map_err(|e| UploadError::Io(format!("failed to create upload file: {e}")))?;
    if let Err(e) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(&dest);
        return Err(UploadError::Io(format!("failed to write upload file: {e}")));
    }

    let abs_path = fs::canonicalize(&dest).unwrap_or(dest);
    let url = format!("/uploads/{id}");

    Ok(StoredUpload {
        id,
        original_name: display_name,
        mime_type,
        size: bytes.len(),
        is_image,
        url,
        path: abs_path,
    })
}

/// Resolve a single-segment upload `id` safely inside `uploads_dir`.
///
/// Rejects path separators, parent traversal (`..`), hidden dotfiles, and NUL bytes.
#[must_use]
pub(crate) fn resolve_upload_path(uploads_dir: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty()
        || id.starts_with('.')
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.contains('\0')
    {
        return None;
    }
    let candidate = uploads_dir.join(id);
    let canon_root = fs::canonicalize(uploads_dir).ok()?;
    let canon_file = fs::canonicalize(candidate).ok()?;
    if canon_file.parent() == Some(canon_root.as_path()) && canon_file.is_file() {
        Some(canon_file)
    } else {
        None
    }
}

/// Infer safe serving MIME type for an already-stored upload.
#[must_use]
pub(crate) fn mime_for_stored_upload(path: &Path, bytes: &[u8]) -> &'static str {
    if let Some(img) = sniff_image_mime(bytes) {
        return img;
    }
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("txt" | "log" | "rb" | "rs" | "py" | "ts" | "js" | "toml" | "yaml" | "yml" | "md") => {
            "text/plain; charset=utf-8"
        }
        Some("json") => "application/json; charset=utf-8",
        Some("csv") => "text/csv; charset=utf-8",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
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
    fn save_upload_sniffs_png_rejects_spoofed_image_and_blocks_traversal() {
        let dir = unique_tmp_dir("rgr_uploads_unit");
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";

        let img = save_upload(
            &dir,
            "../截图 screenshot.png",
            "application/octet-stream",
            png_bytes,
        )
        .expect("save png");
        assert!(img.is_image);
        assert_eq!(img.mime_type, "image/png");
        assert!(img.url.starts_with("/uploads/"));
        assert!(resolve_upload_path(&dir, &img.id).is_some());
        assert!(resolve_upload_path(&dir, "../etc/passwd").is_none());
        assert!(resolve_upload_path(&dir, ".hidden").is_none());

        // Spoofed `image/png` with HTML payload must NOT be treated as an inline image.
        let spoof = save_upload(&dir, "evil.svg", "image/svg+xml", b"<svg onload=alert(1)>")
            .expect("save non-raster file");
        assert!(!spoof.is_image);
        assert!(!is_safe_inline_image_mime(&spoof.mime_type));

        // Long filename must preserve its extension when stem is truncated.
        let long_name = format!("{}.pdf", "report_".repeat(20));
        let pdf =
            save_upload(&dir, &long_name, "application/pdf", b"%PDF-1.7").expect("save long pdf");
        assert!(
            Path::new(&pdf.id)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf")),
            "got id: {}",
            pdf.id
        );
        assert!(pdf.id.len() <= 17 + MAX_BASENAME_CHARS);

        // Empty and oversized uploads map to typed errors.
        assert!(matches!(
            save_upload(&dir, "empty.txt", "text/plain", b""),
            Err(UploadError::Empty)
        ));
        let oversized = vec![b'x'; MAX_UPLOAD_BYTES + 1];
        assert!(matches!(
            save_upload(&dir, "huge.bin", "application/octet-stream", &oversized),
            Err(UploadError::TooLarge { .. })
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
