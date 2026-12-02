//! Page emits: `POST /api/events/<name>` from a page opened from a file (SPEC.md §4.2.6), and
//! the emit's `wait` (§10.1).
//!
//! Browsers send such a page's requests with `Origin: null`. The guard lets exactly these
//! through, marked [`PageRequest`], without the token; the emit handler then requires the
//! trigger's key ([`key_verdict`]) and every reply gets [`cors`].

use crate::error::ApiError;
use crate::guard::ct_eq;
use axum::extract::Request;
use axum::response::{IntoResponse, Response};
use http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, ALLOW, ORIGIN, VARY,
};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use std::path::Path;
use std::time::Duration;

/// The header a page sends its trigger's key in.
pub(crate) const KEY_HEADER: &str = "x-firewhen-key";

/// The shortest key accepted.
const KEY_MIN: usize = 16;

/// The longest `wait`.
pub(crate) const WAIT_MAX: Duration = Duration::from_secs(5 * 60);

/// Request extension: a page emit, or its preflight, let through by the guard.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PageRequest;

/// `Origin: null` on `POST` or `OPTIONS /api/events/<one segment>`.
pub(crate) fn is_page_request(req: &Request) -> bool {
    let null_origin = req.headers().get(ORIGIN).is_some_and(|o| o.as_bytes() == b"null");
    let method = req.method() == Method::POST || req.method() == Method::OPTIONS;
    let event_path = req
        .uri()
        .path()
        .strip_prefix("/api/events/")
        .is_some_and(|name| !name.is_empty() && !name.contains('/'));
    null_origin && method && event_path
}

/// Let the page read the reply.
pub(crate) fn cors(headers: &mut HeaderMap) {
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("null"));
    headers.insert(VARY, HeaderValue::from_static("Origin"));
}

/// `OPTIONS /api/events/<name>`: the same answer for every name, so it tells a website nothing.
pub(crate) fn preflight(page: bool, request: &HeaderMap) -> Response {
    if !page {
        return (StatusCode::METHOD_NOT_ALLOWED, [(ALLOW, "POST")]).into_response();
    }
    let mut resp = StatusCode::NO_CONTENT.into_response();
    let h = resp.headers_mut();
    cors(h);
    h.insert(ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("POST"));
    h.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("content-type, x-firewhen-key"),
    );
    h.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
    if request.contains_key("access-control-request-private-network") {
        h.insert("access-control-allow-private-network", HeaderValue::from_static("true"));
    }
    resp
}

/// The one refusal, whatever the reason (the reason goes to the log).
pub(crate) fn refused() -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "forbidden: page emit refused")
}

/// Why a page emit with key `given` is refused, if it is: `file` is the trigger's key file.
pub(crate) fn key_verdict(file: Option<&Path>, given: &str) -> Result<(), String> {
    let file = file.ok_or("no such trigger, or it has no page_key_file")?;
    let shown = file.display();
    let meta = std::fs::metadata(file).map_err(|e| format!("key file {shown}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("key file {shown} is not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(format!("key file {shown} is open to others: chmod 600 it"));
        }
    }
    let text = std::fs::read_to_string(file).map_err(|e| format!("key file {shown}: {e}"))?;
    let key = text.trim();
    if key.len() < KEY_MIN {
        return Err(format!("key file {shown} holds under {KEY_MIN} bytes"));
    }
    if given.is_empty() {
        return Err(format!("no {KEY_HEADER} header"));
    }
    if !ct_eq(given, key) {
        return Err("wrong key".into());
    }
    Ok(())
}

/// An emit's `wait`: a duration, positive and at most [`WAIT_MAX`].
pub(crate) fn parse_wait(text: &str) -> Result<Duration, String> {
    let wait = fw_core::util::parse_duration(text).map_err(|e| format!("invalid `wait`: {e}"))?;
    if wait.is_zero() || wait > WAIT_MAX {
        return Err(format!("`wait` must be over 0 and at most 5m, not `{text}`"));
    }
    Ok(wait)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    fn req(method: Method, path: &str, origin: Option<&str>) -> Request {
        let mut b = Request::builder().method(method).uri(path);
        if let Some(o) = origin {
            b = b.header(ORIGIN, o);
        }
        b.body(Body::empty()).unwrap()
    }

    #[test]
    fn page_requests() {
        assert!(is_page_request(&req(Method::POST, "/api/events/go", Some("null"))));
        assert!(is_page_request(&req(Method::OPTIONS, "/api/events/go", Some("null"))));
        assert!(!is_page_request(&req(Method::POST, "/api/events/go", None)));
        assert!(!is_page_request(&req(Method::POST, "/api/events/go", Some("https://x.com"))));
        assert!(!is_page_request(&req(Method::POST, "/api/events/go", Some("NULL"))));
        assert!(!is_page_request(&req(Method::PUT, "/api/events/go", Some("null"))));
        assert!(!is_page_request(&req(Method::POST, "/api/events/", Some("null"))));
        assert!(!is_page_request(&req(Method::POST, "/api/events/a/b", Some("null"))));
        assert!(!is_page_request(&req(Method::POST, "/api/rules/go/test", Some("null"))));
        assert!(!is_page_request(&req(Method::GET, "/api/events/go", Some("null"))));
    }

    #[test]
    fn keys() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("k");
        let key = "0123456789abcdef0123";
        std::fs::write(&file, format!("{key}\n")).unwrap();
        let set_mode = |mode: u32| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        set_mode(0o600);
        assert_eq!(key_verdict(Some(&file), key), Ok(()));
        assert_eq!(key_verdict(Some(&file), "nope"), Err("wrong key".into()));
        assert!(key_verdict(Some(&file), "").unwrap_err().contains("no x-firewhen-key"));
        assert!(key_verdict(None, key).unwrap_err().contains("no page_key_file"));
        assert!(key_verdict(Some(&dir.path().join("gone")), key).is_err());
        assert!(key_verdict(Some(dir.path()), key).unwrap_err().contains("not a regular file"));
        #[cfg(unix)]
        {
            set_mode(0o640);
            assert!(key_verdict(Some(&file), key).unwrap_err().contains("chmod 600"));
            set_mode(0o600);
        }
        std::fs::write(&file, "short\n").unwrap();
        assert!(key_verdict(Some(&file), "short").unwrap_err().contains("under 16 bytes"));
    }

    #[test]
    fn waits() {
        assert_eq!(parse_wait("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_wait("5m"), Ok(WAIT_MAX));
        assert_eq!(parse_wait("2"), Ok(Duration::from_secs(2)));
        assert!(parse_wait("6m").is_err());
        assert!(parse_wait("0s").is_err());
        assert!(parse_wait("soon").is_err());
    }

    #[test]
    fn preflights() {
        let r = preflight(false, &HeaderMap::new());
        assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
        let mut asked = HeaderMap::new();
        asked.insert("access-control-request-private-network", HeaderValue::from_static("true"));
        let r = preflight(true, &asked);
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        let h = r.headers();
        assert_eq!(h[ACCESS_CONTROL_ALLOW_ORIGIN], "null");
        assert_eq!(h[ACCESS_CONTROL_ALLOW_METHODS], "POST");
        assert_eq!(h[ACCESS_CONTROL_ALLOW_HEADERS], "content-type, x-firewhen-key");
        assert_eq!(h["access-control-allow-private-network"], "true");
        assert!(
            !preflight(true, &HeaderMap::new())
                .headers()
                .contains_key("access-control-allow-private-network")
        );
    }
}
