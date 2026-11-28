//! The web page: files under `web/`, embedded in release builds (read from disk in debug
//! builds), served with `Cache-Control: no-cache`, a content ETag and a Content-Security-Policy.

use crate::error::ApiError;
use axum::body::Body;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, IF_NONE_MATCH, X_FRAME_OPTIONS,
};
use http::{HeaderMap, HeaderValue, StatusCode};
use rust_embed::RustEmbed;
use std::borrow::Cow;
use std::fmt::Write;

/// `$CARGO_MANIFEST_DIR/../../web`, written relative: rust-embed resolves relative folders
/// against the crate's manifest dir, and `$VAR` expansion needs a feature we don't enable.
#[derive(RustEmbed)]
#[folder = "../../web"]
pub(crate) struct Web;

/// Only the page's own files: no inline or remote scripts, styles or frames (app.js builds the
/// DOM with elements and text, and sets styles through CSSOM, which this allows), and the data:
/// URL of the empty icon. Defence in depth: the page has no HTML injection sinks.
const CSP: &str = "default-src 'self'; img-src 'self' data:; object-src 'none'; \
                   base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// Serve `path` (`/` → `index.html`) from `E`, or a JSON 404.
pub(crate) fn serve<E: RustEmbed>(path: &str, headers: &HeaderMap) -> Response {
    let mut rel = path.strip_prefix('/').unwrap_or(path).to_string();
    if rel.is_empty() || rel.ends_with('/') {
        rel.push_str("index.html");
    }
    let traversal = rel.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..");
    let Some(file) = (!traversal && !rel.contains('\\')).then(|| E::get(&rel)).flatten() else {
        return ApiError::not_found(format!("not found: {path}")).into_response();
    };
    let mut etag = String::with_capacity(34);
    etag.push('"');
    for b in &file.metadata.sha256_hash()[..16] {
        let _ = write!(etag, "{b:02x}");
    }
    etag.push('"');
    let not_modified = headers
        .get(IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim().trim_start_matches("W/") == etag));
    let etag = HeaderValue::from_str(&etag).expect("hex is a valid header value");
    let mut resp = if not_modified {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let body = match file.data {
            Cow::Borrowed(b) => Bytes::from_static(b),
            Cow::Owned(v) => Bytes::from(v),
        };
        let mime = mime_guess::from_path(&rel).first_or_octet_stream();
        let text =
            mime.type_() == "text" || matches!(mime.subtype().as_str(), "javascript" | "json");
        let ctype = if text { format!("{mime}; charset=utf-8") } else { mime.to_string() };
        let mut r = Response::new(Body::from(body));
        if let Ok(v) = HeaderValue::from_str(&ctype) {
            r.headers_mut().insert(CONTENT_TYPE, v);
        }
        r
    };
    let h = resp.headers_mut();
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(ETAG, etag);
    h.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    // The page can start runs; never let another site frame it (CSP `frame-ancestors` too).
    h.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(RustEmbed)]
    #[folder = "tests/fixtures/web"]
    struct Fixture;

    async fn body(r: Response) -> String {
        let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        String::from_utf8(b.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn index_and_types() {
        let r = serve::<Fixture>("/", &HeaderMap::new());
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()[CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(r.headers()[CACHE_CONTROL], "no-cache");
        assert_eq!(r.headers()[CONTENT_SECURITY_POLICY], CSP);
        assert_eq!(r.headers()[X_FRAME_OPTIONS], "DENY");
        assert!(body(r).await.contains("fixture page"));

        let r = serve::<Fixture>("/app.js", &HeaderMap::new());
        assert_eq!(r.status(), StatusCode::OK);
        let ct = r.headers()[CONTENT_TYPE].to_str().unwrap().to_string();
        assert!(ct.ends_with("javascript; charset=utf-8"), "{ct}");

        let r = serve::<Fixture>("/style.css", &HeaderMap::new());
        assert_eq!(r.headers()[CONTENT_TYPE], "text/css; charset=utf-8");
    }

    #[tokio::test]
    async fn etag_revalidation() {
        let r = serve::<Fixture>("/index.html", &HeaderMap::new());
        let etag = r.headers()[ETAG].clone();
        assert!(etag.to_str().unwrap().starts_with('"'));
        let mut h = HeaderMap::new();
        h.insert(IF_NONE_MATCH, etag.clone());
        let r = serve::<Fixture>("/", &h);
        assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(r.headers()[ETAG], etag);
        assert!(body(r).await.is_empty());
    }

    #[tokio::test]
    async fn missing_and_traversal() {
        for p in ["/nope.js", "/../Cargo.toml", "/a/../index.html", "//index.html", "/.\\x"] {
            let r = serve::<Fixture>(p, &HeaderMap::new());
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "{p}");
            assert!(body(r).await.contains("\"error\""));
        }
    }
}
