//! Serve the embedded React build (feature `embed-web`) with a SPA fallback.
//! Without the feature, all lookups miss and the handler 404s — pure-Rust
//! builds need no Node/pnpm and no populated web/dist.
use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use std::borrow::Cow;

#[cfg(feature = "embed-web")]
#[derive(rust_embed::Embed)]
#[folder = "web/dist/"]
struct Assets;

/// Guess a content-type from the path extension (only the types our build emits).
#[allow(dead_code)]
fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        _ => "application/octet-stream",
    }
}

/// Look up an embedded asset. Always None without the `embed-web` feature.
pub fn lookup(path: &str) -> Option<(&'static str, Cow<'static, [u8]>)> {
    #[cfg(feature = "embed-web")]
    {
        let file = Assets::get(path)?;
        Some((mime_for(path), file.data))
    }
    #[cfg(not(feature = "embed-web"))]
    {
        let _ = path;
        None
    }
}

/// SPA fallback: strip leading '/', try the asset; on miss serve index.html so
/// the client router handles the route. Without embed-web, 404.
pub async fn static_handler(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    if let Some((mime, bytes)) = lookup(path) {
        return ([(header::CONTENT_TYPE, mime)], bytes.into_owned()).into_response();
    }
    if let Some((mime, bytes)) = lookup("index.html") {
        return ([(header::CONTENT_TYPE, mime)], bytes.into_owned()).into_response();
    }
    (StatusCode::NOT_FOUND, "not found").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_covers_build_output_types() {
        assert_eq!(mime_for("assets/index-abc.js"), "text/javascript; charset=utf-8");
        assert_eq!(mime_for("assets/index-abc.css"), "text/css; charset=utf-8");
        assert_eq!(mime_for("index.html"), "text/html; charset=utf-8");
        assert_eq!(mime_for("logo.svg"), "image/svg+xml");
        assert_eq!(mime_for("noext"), "application/octet-stream");
    }

    #[tokio::test]
    async fn missing_asset_without_feature_404s() {
        // Under `cargo test`（默认无 embed-web），lookup 恒 None → 404。
        let resp = static_handler("/nope.js".parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn lookup_is_none_without_feature() {
        #[cfg(not(feature = "embed-web"))]
        assert!(lookup("index.html").is_none());
    }
}
