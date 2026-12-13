//! Built-in zero-build Web Components assets and optional `.rgr/web/` overlay
//! (custom CSS & plugin ESM modules) with strict path-traversal protection.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// An embedded static asset with its MIME content type.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EmbeddedAsset {
    /// HTTP `Content-Type` header value.
    pub(crate) content_type: &'static str,
    /// Raw UTF-8 asset body.
    pub(crate) body: &'static str,
}

/// Outcome of resolving an overlay file path under `.rgr/web/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OverlayLookup {
    /// Canonical path to an existing regular file strictly inside the overlay root.
    Found(PathBuf),
    /// Path is syntactically safe, but no matching regular file exists.
    Missing,
    /// Path attempted directory traversal, NUL injection, or symlink escape.
    Forbidden,
}

const INDEX_HTML: &str = include_str!("../assets/index.html");
const FAVICON_SVG: &str = include_str!("../assets/favicon.svg");
const TOKENS_CSS: &str = include_str!("../assets/tokens.css");
const LAYOUT_CSS: &str = include_str!("../assets/layout.css");
const COMPONENTS_CSS: &str = include_str!("../assets/components.css");

const JS_STORE: &str = include_str!("../assets/js/store.js");
const JS_ELEMENT: &str = include_str!("../assets/js/element.js");
const JS_MARKDOWN: &str = include_str!("../assets/js/markdown.js");
const JS_SYNTAX: &str = include_str!("../assets/js/syntax.js");
const JS_ACP: &str = include_str!("../assets/js/acp.js");
const JS_UI: &str = include_str!("../assets/js/ui.js");
const JS_COMPONENTS: &str = include_str!("../assets/js/components.js");
const JS_APP: &str = include_str!("../assets/js/app.js");

/// Look up an embedded static asset by its URL path (relative to root, without leading `/`).
#[must_use]
pub(crate) fn embedded_asset(rel_path: &str) -> Option<EmbeddedAsset> {
    match rel_path {
        "" | "index.html" => Some(EmbeddedAsset {
            content_type: "text/html; charset=utf-8",
            body: INDEX_HTML,
        }),
        "favicon.svg" | "assets/favicon.svg" => Some(EmbeddedAsset {
            content_type: "image/svg+xml",
            body: FAVICON_SVG,
        }),
        "assets/tokens.css" => Some(EmbeddedAsset {
            content_type: "text/css; charset=utf-8",
            body: TOKENS_CSS,
        }),
        "assets/layout.css" => Some(EmbeddedAsset {
            content_type: "text/css; charset=utf-8",
            body: LAYOUT_CSS,
        }),
        "assets/components.css" => Some(EmbeddedAsset {
            content_type: "text/css; charset=utf-8",
            body: COMPONENTS_CSS,
        }),
        "assets/js/store.js" => Some(EmbeddedAsset {
            content_type: "text/javascript; charset=utf-8",
            body: JS_STORE,
        }),
        "assets/js/element.js" => Some(EmbeddedAsset {
            content_type: "text/javascript; charset=utf-8",
            body: JS_ELEMENT,
        }),
        "assets/js/markdown.js" => Some(EmbeddedAsset {
            content_type: "text/javascript; charset=utf-8",
            body: JS_MARKDOWN,
        }),
        "assets/js/syntax.js" => Some(EmbeddedAsset {
            content_type: "text/javascript; charset=utf-8",
            body: JS_SYNTAX,
        }),
        "assets/js/acp.js" => Some(EmbeddedAsset {
            content_type: "text/javascript; charset=utf-8",
            body: JS_ACP,
        }),
        "assets/js/ui.js" => Some(EmbeddedAsset {
            content_type: "text/javascript; charset=utf-8",
            body: JS_UI,
        }),
        "assets/js/components.js" => Some(EmbeddedAsset {
            content_type: "text/javascript; charset=utf-8",
            body: JS_COMPONENTS,
        }),
        "assets/js/app.js" => Some(EmbeddedAsset {
            content_type: "text/javascript; charset=utf-8",
            body: JS_APP,
        }),
        _ => None,
    }
}

/// Safely resolve a relative path inside `root`, rejecting any traversal outside `root`.
#[must_use]
pub(crate) fn resolve_overlay_file(root: &Path, rel_path: &str) -> OverlayLookup {
    if rel_path.is_empty() || rel_path.contains('\0') {
        return OverlayLookup::Forbidden;
    }

    let mut clean = PathBuf::new();
    for comp in Path::new(rel_path).components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return OverlayLookup::Forbidden;
            }
        }
    }

    if !root.exists() {
        return OverlayLookup::Missing;
    }
    let Ok(canonical_root) = fs::canonicalize(root) else {
        return OverlayLookup::Missing;
    };

    let candidate = canonical_root.join(&clean);
    if !candidate.exists() {
        return OverlayLookup::Missing;
    }

    let Ok(canonical_file) = fs::canonicalize(&candidate) else {
        return OverlayLookup::Missing;
    };
    if !canonical_file.starts_with(&canonical_root) {
        return OverlayLookup::Forbidden;
    }
    if !canonical_file.is_file() {
        return OverlayLookup::Missing;
    }

    OverlayLookup::Found(canonical_file)
}

/// Non-blocking wrapper around [`resolve_overlay_file`] for async Axum handlers.
pub(crate) async fn resolve_overlay_file_async(root: PathBuf, rel_path: String) -> OverlayLookup {
    tokio::task::spawn_blocking(move || resolve_overlay_file(&root, &rel_path))
        .await
        .unwrap_or(OverlayLookup::Missing)
}

/// Versioned metadata for a zero-build ESM plugin under `<web_dir>/plugins/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PluginManifestEntry {
    pub(crate) file: String,
    pub(crate) version: String,
}

/// Snapshot returned by `/api/plugins` so the browser can hot-reload only
/// changed ESM plugins and `custom.css` without a full page refresh.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PluginManifest {
    pub(crate) entries: Vec<PluginManifestEntry>,
    pub(crate) custom_css_version: Option<String>,
}

fn file_version_stamp(path: &Path) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return "0".to_owned();
    };
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    format!("{mtime_ns}-{}", meta.len())
}

/// List zero-build ESM plugin filenames + version stamps under `<web_dir>/plugins/`.
#[must_use]
pub(crate) fn read_plugin_manifest(web_dir: &Path) -> PluginManifest {
    let custom_css = web_dir.join("custom.css");
    let custom_css_version = custom_css
        .is_file()
        .then(|| file_version_stamp(&custom_css));

    let plugins_dir = web_dir.join("plugins");
    let Ok(entries_iter) = fs::read_dir(plugins_dir) else {
        return PluginManifest {
            entries: Vec::new(),
            custom_css_version,
        };
    };
    let mut entries: Vec<PluginManifestEntry> = entries_iter
        .filter_map(Result::ok)
        .filter_map(|e| {
            let path = e.path();
            if !path.is_file() {
                return None;
            }
            let file = e.file_name().to_str()?.to_owned();
            if file.starts_with('.') {
                return None;
            }
            let is_js = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs")
                });
            is_js.then(|| PluginManifestEntry {
                version: file_version_stamp(&path),
                file,
            })
        })
        .collect();
    entries.sort_by(|a, b| a.file.cmp(&b.file));
    PluginManifest {
        entries,
        custom_css_version,
    }
}

/// Non-blocking wrapper around [`read_plugin_manifest`] for async Axum handlers.
pub(crate) async fn read_plugin_manifest_async(web_dir: PathBuf) -> PluginManifest {
    tokio::task::spawn_blocking(move || read_plugin_manifest(&web_dir))
        .await
        .unwrap_or_default()
}

/// Guess a safe static `Content-Type` from a file extension.
#[must_use]
pub(crate) fn mime_for_path(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}
