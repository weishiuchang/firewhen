//! `http`: one shared client, conditional GETs with remembered ETags (SPEC.md §6.2).

use crate::capture::{Capture, capture_all, error_chain, looks_like_json};
use fw_core::action::{ActionResult, HttpSpec};
use fw_core::compiled::defaults::STEP_TIMEOUT;
use fw_core::util::format_duration;
use parking_lot::Mutex;
use reqwest::header::{CONTENT_TYPE, ETAG, HeaderName, HeaderValue, IF_NONE_MATCH};
use reqwest::{Method, StatusCode, Url, redirect};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// URLs whose last ETag and body are remembered for conditional GETs, and the bytes of body they
/// may hold together (oldest entries go first; a forgotten URL just gets a full response).
const ETAG_ENTRIES: usize = 256;
const ETAG_BYTES: usize = 4 << 20;
/// Idle pooled connections are kept this long (SPEC.md §6.2).
pub(crate) const POOL_IDLE: Duration = Duration::from_secs(600);

pub(crate) struct Http {
    client: reqwest::Client,
    etags: Mutex<EtagCache>,
    output_max_bytes: usize,
}

#[derive(Default)]
struct EtagCache {
    map: HashMap<String, EtagEntry>,
    bytes: usize,
    seq: u64,
}

struct EtagEntry {
    etag: HeaderValue,
    body: Arc<str>,
    content_type: Option<String>,
    seq: u64,
}

impl EtagCache {
    fn get(&self, url: &str) -> Option<(HeaderValue, Arc<str>, Option<String>)> {
        self.map.get(url).map(|e| (e.etag.clone(), e.body.clone(), e.content_type.clone()))
    }

    fn put(&mut self, url: &str, etag: HeaderValue, body: Arc<str>, content_type: Option<String>) {
        if body.len() > ETAG_BYTES {
            self.remove(url);
            return;
        }
        self.seq += 1;
        self.remove(url);
        while self.map.len() >= ETAG_ENTRIES || self.bytes + body.len() > ETAG_BYTES {
            let Some(oldest) = self.map.iter().min_by_key(|(_, e)| e.seq).map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
        self.bytes += body.len();
        self.map.insert(url.to_string(), EtagEntry { etag, body, content_type, seq: self.seq });
    }

    fn remove(&mut self, url: &str) {
        if let Some(e) = self.map.remove(url) {
            self.bytes -= e.body.len();
        }
    }
}

/// Builder settings shared by the http and MCP clients: OS trust store (rustls platform
/// verifier, reqwest's default with `rustls-no-provider`), long-lived idle connections, and no
/// keep-alive traffic of any kind while idle.
pub(crate) fn client_builder(user_agent: &str) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(user_agent)
        .pool_idle_timeout(POOL_IDLE)
        .http2_adaptive_window(true)
        .tcp_keepalive(None)
}

/// Redirects an http step follows: reqwest's default (up to 10, to any origin; Authorization
/// and cookies are dropped when the origin changes), except from https to plain http, which
/// would send the step's other headers, and for 307/308 its body, unencrypted.
fn redirects() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        if is_downgrade(attempt.previous().last(), attempt.url()) {
            attempt.error("refused to follow a redirect from https to plain http")
        } else {
            redirect::Policy::default().redirect(attempt)
        }
    })
}

fn is_downgrade(from: Option<&Url>, to: &Url) -> bool {
    from.is_some_and(|f| f.scheme() == "https") && to.scheme() == "http"
}

impl Http {
    pub fn new(user_agent: &str, output_max_bytes: usize) -> Result<Self, String> {
        let client = client_builder(user_agent)
            .redirect(redirects())
            .build()
            .map_err(|e| error_chain(&e))?;
        Ok(Http { client, etags: Mutex::new(EtagCache::default()), output_max_bytes })
    }

    pub async fn run(&self, spec: HttpSpec) -> ActionResult {
        let method = if spec.method.is_empty() {
            Method::GET
        } else {
            match Method::from_bytes(spec.method.to_ascii_uppercase().as_bytes()) {
                Ok(m) => m,
                Err(_) => {
                    return ActionResult::failed(format!("http: invalid method `{}`", spec.method));
                }
            }
        };
        let limit = spec.timeout.unwrap_or(STEP_TIMEOUT);
        let mut req = self.client.request(method.clone(), &spec.url).timeout(limit);
        let mut has_inm = false;
        for (k, v) in &spec.headers {
            let name = match HeaderName::from_bytes(k.as_bytes()) {
                Ok(n) => n,
                Err(_) => return ActionResult::failed(format!("http: invalid header name `{k}`")),
            };
            let value = match HeaderValue::from_str(v) {
                Ok(v) => v,
                Err(_) => {
                    return ActionResult::failed(format!("http: invalid value for header `{k}`"));
                }
            };
            has_inm |= name == IF_NONE_MATCH;
            req = req.header(name, value);
        }
        let conditional = spec.conditional && method == Method::GET;
        let cached = if conditional { self.etags.lock().get(&spec.url) } else { None };
        if let Some((etag, _, _)) = &cached
            && !has_inm
        {
            req = req.header(IF_NONE_MATCH, etag.clone());
        }
        if let Some(body) = spec.body {
            req = req.body(body);
        }

        let exchange = async {
            let mut resp = req.send().await?;
            let status = resp.status();
            let etag = resp.headers().get(ETAG).cloned();
            let content_type =
                resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_string);
            let mut body = Capture::new(self.output_max_bytes);
            let mut body_error = None;
            loop {
                match resp.chunk().await {
                    Ok(Some(b)) => body.push(&b),
                    Ok(None) => break,
                    Err(e) => {
                        body_error = Some(e);
                        break;
                    }
                }
            }
            Ok::<_, reqwest::Error>((status, etag, content_type, body, body_error))
        };
        let (status, etag, content_type, body, body_error) =
            match tokio::time::timeout(limit, exchange).await {
                Err(_) => return timed_out(limit),
                Ok(Err(e)) if e.is_timeout() => return timed_out(limit),
                Ok(Err(e)) => return ActionResult::failed(format!("http: {}", error_chain(&e))),
                Ok(Ok(r)) => r,
            };

        if status == StatusCode::NOT_MODIFIED
            && let Some((_, cached_body, cached_type)) = cached
        {
            let c = capture_all(cached_body.as_bytes(), self.output_max_bytes);
            let json = body_json(&c.text, c.truncated, cached_type.as_deref());
            return ActionResult {
                ok: true,
                status: Some(status.as_u16()),
                out: c.text,
                json,
                out_truncated: c.truncated,
                out_bytes: c.bytes,
                ..Default::default()
            };
        }

        let body = body.finish();
        let error = body_error.map(|e| {
            if e.is_timeout() {
                format!("timed out after {}", format_duration(limit))
            } else {
                format!("http: reading the body failed: {}", error_chain(&e))
            }
        });
        if conditional && error.is_none() && status.is_success() {
            match etag {
                Some(etag) if !body.truncated => self.etags.lock().put(
                    &spec.url,
                    etag,
                    Arc::from(body.text.as_str()),
                    content_type.clone(),
                ),
                _ => self.etags.lock().remove(&spec.url),
            }
        }
        let json = body_json(&body.text, body.truncated, content_type.as_deref());
        ActionResult {
            ok: error.is_none() && status.as_u16() < 400,
            status: Some(status.as_u16()),
            out: body.text,
            json,
            error,
            out_truncated: body.truncated,
            out_bytes: body.bytes,
            ..Default::default()
        }
    }
}

fn timed_out(limit: Duration) -> ActionResult {
    ActionResult::failed(format!("timed out after {}", format_duration(limit)))
}

/// The parsed body when the content type says JSON or the body looks like JSON.
fn body_json(text: &str, truncated: bool, content_type: Option<&str>) -> Option<serde_json::Value> {
    if truncated {
        return None;
    }
    let typed = content_type.is_some_and(|t| {
        let t = t.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        t == "application/json" || t.ends_with("+json")
    });
    if typed || looks_like_json(text) { serde_json::from_str(text).ok() } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(c: &mut EtagCache, url: &str, len: usize) {
        c.put(url, HeaderValue::from_static("\"e\""), Arc::from("x".repeat(len)), None);
    }

    #[test]
    fn downgrades_are_redirects_from_https_to_http() {
        let url = |s: &str| Url::parse(s).unwrap();
        let (https, http) = (url("https://a.example/x"), url("http://a.example/x"));
        assert!(is_downgrade(Some(&https), &http));
        assert!(is_downgrade(Some(&url("https://b.example/")), &http), "any host");
        assert!(!is_downgrade(Some(&http), &https));
        assert!(!is_downgrade(Some(&http), &url("http://b.example/")));
        assert!(!is_downgrade(Some(&https), &url("https://b.example/")));
        assert!(!is_downgrade(None, &http));
    }

    #[test]
    fn etag_cache_is_bounded_by_entries_and_bytes() {
        let mut c = EtagCache::default();
        for i in 0..ETAG_ENTRIES + 10 {
            put(&mut c, &format!("u{i}"), 10);
        }
        assert_eq!(c.map.len(), ETAG_ENTRIES);
        assert!(c.get("u0").is_none(), "oldest entries go first");
        assert!(c.get(&format!("u{}", ETAG_ENTRIES + 9)).is_some());
        assert_eq!(c.bytes, ETAG_ENTRIES * 10);

        let big = ETAG_BYTES / 3;
        for i in 0..4 {
            put(&mut c, &format!("big{i}"), big);
        }
        assert!(c.bytes <= ETAG_BYTES, "{}", c.bytes);
        assert!(c.get("big0").is_none() && c.get("big3").is_some());

        // Replacing an entry updates the byte count; an oversized body is not kept.
        put(&mut c, "big3", 5);
        put(&mut c, "huge", ETAG_BYTES + 1);
        assert!(c.get("huge").is_none());
        let total: usize = c.map.values().map(|e| e.body.len()).sum();
        assert_eq!(c.bytes, total);
        c.remove("big3");
        assert_eq!(c.bytes, total - 5);
    }
}
