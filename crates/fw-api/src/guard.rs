//! Host check, Origin check and the optional token (SPEC.md §11).

use crate::ApiOptions;
use crate::error::ApiError;
use crate::page::{PageRequest, is_page_request};
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http::header::{AUTHORIZATION, COOKIE, HOST, ORIGIN, WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use std::sync::Arc;

pub(crate) const COOKIE_NAME: &str = "firewhen_token";

pub(crate) struct Guard {
    port: u16,
    /// `allowed_hosts` as (lowercase host, port); no port = any port.
    extra: Vec<(String, Option<u16>)>,
    token: Option<String>,
    /// The token as stored in the cookie (percent-encoded where cookies need it).
    cookie_value: Option<String>,
}

impl Guard {
    pub fn new(opts: &ApiOptions) -> Self {
        let extra = opts.allowed_hosts.iter().filter_map(|h| parse_authority(h)).collect();
        let token = opts.token.clone().filter(|t| !t.is_empty());
        let cookie_value = token.as_deref().map(cookie_encode);
        Guard { port: opts.port, extra, token, cookie_value }
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn cookie_value(&self) -> Option<&str> {
        self.cookie_value.as_deref()
    }

    /// `authority` is `host[:port]`; a missing port means `default_port`.
    fn authority_allowed(&self, authority: &str, default_port: u16) -> bool {
        let Some((host, port)) = parse_authority(authority) else { return false };
        let port = port.unwrap_or(default_port);
        let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]");
        (loopback && port == self.port)
            || self.extra.iter().any(|(h, p)| *h == host && p.is_none_or(|p| p == port))
    }

    /// `Origin: scheme://host[:port]`; `null` and anything unparsable are refused.
    fn origin_allowed(&self, origin: &str) -> bool {
        let Some((scheme, authority)) = origin.trim().split_once("://") else { return false };
        let default_port = match scheme.to_ascii_lowercase().as_str() {
            "http" => 80,
            "https" => 443,
            _ => return false,
        };
        !authority.contains('/') && self.authority_allowed(authority, default_port)
    }

    fn token_ok(&self, headers: &HeaderMap) -> bool {
        let (Some(token), Some(cookie)) = (&self.token, &self.cookie_value) else { return true };
        let bearer =
            headers.get_all(AUTHORIZATION).iter().filter_map(|v| v.to_str().ok()).any(|v| {
                v.trim().split_once(' ').is_some_and(|(scheme, cred)| {
                    scheme.eq_ignore_ascii_case("bearer") && ct_eq(cred.trim(), token)
                })
            });
        bearer
            || headers
                .get_all(COOKIE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.split(';'))
                .filter_map(|pair| pair.trim().split_once('='))
                .any(|(name, value)| name == COOKIE_NAME && ct_eq(value, cookie))
    }
}

/// Middleware for every route: Host (403), then Origin (403), then token (401). Every response
/// gets `X-Content-Type-Options: nosniff`, so a browser never runs one as another type.
///
/// A page emit (`Origin: null` on `POST`/`OPTIONS /api/events/<name>`, SPEC.md §4.2.6) skips the
/// Origin and token checks and is marked [`PageRequest`]: the emit handler requires its key.
pub(crate) async fn guard(State(g): State<Arc<Guard>>, req: Request, next: Next) -> Response {
    let mut resp = check(&g, req, next).await;
    resp.headers_mut().insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    resp
}

async fn check(g: &Guard, mut req: Request, next: Next) -> Response {
    let authority = req
        .headers()
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()));
    if !authority.is_some_and(|a| g.authority_allowed(a, 80)) {
        return ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden: Host not allowed (use 127.0.0.1, localhost or [::1] with the service \
             port, or add the host to allowed_hosts)",
        )
        .into_response();
    }
    if is_page_request(&req) {
        req.extensions_mut().insert(PageRequest);
        return next.run(req).await;
    }
    if req.method() != Method::GET
        && req.method() != Method::HEAD
        && let Some(origin) = req.headers().get(ORIGIN)
        && !origin.to_str().is_ok_and(|o| g.origin_allowed(o))
    {
        return ApiError::new(StatusCode::FORBIDDEN, "forbidden: cross-origin request")
            .into_response();
    }
    let path = req.uri().path();
    if path != "/healthz" && path != "/login" && !g.token_ok(req.headers()) {
        let mut resp = ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized: send `Authorization: Bearer <token>` or open /login?token=<token>",
        )
        .into_response();
        resp.headers_mut().insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return resp;
    }
    next.run(req).await
}

/// `host[:port]` → (lowercase host, port). IPv6 hosts keep their brackets.
fn parse_authority(s: &str) -> Option<(String, Option<u16>)> {
    let s = s.trim();
    let (host, port) = if s.starts_with('[') {
        let end = s.find(']')?;
        let rest = &s[end + 1..];
        let port = if rest.is_empty() { None } else { Some(rest.strip_prefix(':')?) };
        (&s[..=end], port)
    } else {
        match s.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (s, None),
        }
    };
    let port = match port {
        Some(p) => Some(p.parse::<u16>().ok()?),
        None => None,
    };
    let host = host.trim_end_matches('.');
    let bracketed = host.starts_with('[');
    if host.is_empty() || (!bracketed && host.contains(['@', '/', ' ', ':'])) {
        return None;
    }
    Some((host.to_ascii_lowercase(), port))
}

/// Constant-time string comparison (length is not hidden).
pub(crate) fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Percent-encode bytes that are not RFC 6265 cookie-octets (and `%` itself).
fn cookie_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let safe =
            matches!(b, 0x21 | 0x23..=0x24 | 0x26..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E);
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(extra: &[&str], token: Option<&str>) -> Guard {
        Guard::new(&ApiOptions {
            port: 7790,
            allowed_hosts: extra.iter().map(|s| s.to_string()).collect(),
            token: token.map(str::to_string),
        })
    }

    #[test]
    fn authorities() {
        assert_eq!(parse_authority("LocalHost:7790"), Some(("localhost".into(), Some(7790))));
        assert_eq!(parse_authority("[::1]:7790"), Some(("[::1]".into(), Some(7790))));
        assert_eq!(parse_authority("[::1]"), Some(("[::1]".into(), None)));
        assert_eq!(parse_authority("example.com"), Some(("example.com".into(), None)));
        assert_eq!(parse_authority("example.com:x"), None);
        assert_eq!(parse_authority("[::1]x"), None);
        assert_eq!(parse_authority("a@b:1"), None);
        assert_eq!(parse_authority(""), None);
    }

    #[test]
    fn hosts() {
        let g = guard(&["firewhen.local", "Box:8080"], None);
        assert!(g.authority_allowed("127.0.0.1:7790", 80));
        assert!(g.authority_allowed("localhost:7790", 80));
        assert!(g.authority_allowed("[::1]:7790", 80));
        assert!(!g.authority_allowed("127.0.0.1:7791", 80));
        assert!(!g.authority_allowed("localhost", 80));
        assert!(!g.authority_allowed("evil.com:7790", 80));
        assert!(g.authority_allowed("firewhen.local:1234", 80));
        assert!(g.authority_allowed("firewhen.local", 80));
        assert!(g.authority_allowed("box:8080", 80));
        assert!(!g.authority_allowed("box:8081", 80));
    }

    #[test]
    fn origins() {
        let g = guard(&[], None);
        assert!(g.origin_allowed("http://127.0.0.1:7790"));
        assert!(g.origin_allowed("http://localhost:7790"));
        assert!(!g.origin_allowed("http://localhost"));
        assert!(!g.origin_allowed("https://evil.com"));
        assert!(!g.origin_allowed("null"));
        assert!(!g.origin_allowed("http://localhost:7790/x"));
        assert!(!g.origin_allowed("file://localhost:7790"));
    }

    #[test]
    fn tokens() {
        let g = guard(&[], Some("s3cr3t"));
        let mut h = HeaderMap::new();
        assert!(!g.token_ok(&h));
        h.insert(AUTHORIZATION, HeaderValue::from_static("bearer s3cr3t"));
        assert!(g.token_ok(&h));
        h.insert(AUTHORIZATION, HeaderValue::from_static("Bearer nope"));
        assert!(!g.token_ok(&h));
        h.insert(COOKIE, HeaderValue::from_static("a=b; firewhen_token=s3cr3t"));
        assert!(g.token_ok(&h));
        assert!(guard(&[], None).token_ok(&HeaderMap::new()));
        assert!(guard(&[], Some("")).token_ok(&HeaderMap::new()));
    }

    #[test]
    fn cookie_encoding() {
        assert_eq!(cookie_encode("abc-123_~"), "abc-123_~");
        assert_eq!(cookie_encode("a b;c,d\"%"), "a%20b%3Bc%2Cd%22%25");
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "ab"));
    }
}
