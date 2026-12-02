//! HTTP client for the CLI's client commands (`status`, `emit`, `call`, `test`).

use anyhow::{Context, Result, anyhow};
use reqwest::{Method, Url};
use serde_json::Value;
use std::time::Duration;

/// Default service URL (`FIREWHEN_URL` overrides it).
pub const DEFAULT_URL: &str = "http://127.0.0.1:7790";

pub struct Client {
    base: Url,
    token: Option<String>,
    http: reqwest::Client,
}

impl Client {
    /// `base` like `http://127.0.0.1:7790`; `token` is sent as a bearer token when set.
    pub fn new(base: &str, token: Option<String>) -> Result<Self> {
        fw_actions::install_crypto_provider();
        let base = Url::parse(base).with_context(|| format!("invalid service URL `{base}`"))?;
        if base.cannot_be_a_base() {
            return Err(anyhow!("invalid service URL `{base}`"));
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .user_agent(format!("firewhen-cli/{}", fw_core::VERSION))
            .build()?;
        Ok(Client { base, token: token.filter(|t| !t.is_empty()), http })
    }

    /// From `FIREWHEN_URL` (default `http://127.0.0.1:7790`) and `FIREWHEN_TOKEN`.
    pub fn from_env() -> Result<Self> {
        let url = std::env::var("FIREWHEN_URL").ok().filter(|u| !u.trim().is_empty());
        Self::new(url.as_deref().unwrap_or(DEFAULT_URL), std::env::var("FIREWHEN_TOKEN").ok())
    }

    /// `segments` are appended to the base path, each percent-encoded.
    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut().expect("checked in new").pop_if_empty().extend(segments);
        url
    }

    /// `GET`, the JSON response.
    pub async fn get(&self, segments: &[&str]) -> Result<Value> {
        self.send(Method::GET, self.url(segments), None).await
    }

    /// `POST` with an optional JSON body, the JSON response.
    pub async fn post(&self, segments: &[&str], body: Option<&Value>) -> Result<Value> {
        self.send(Method::POST, self.url(segments), body).await
    }

    /// `POST` with query parameters and an optional JSON body, the JSON response.
    pub async fn post_query(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let mut url = self.url(segments);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        self.send(Method::POST, url, body).await
    }

    async fn send(&self, method: Method, url: Url, body: Option<&Value>) -> Result<Value> {
        let mut req = self.http.request(method, url.clone());
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await.with_context(|| format!("cannot reach firewhen at {url}"))?;
        let status = resp.status();
        let text = resp.text().await.with_context(|| format!("reading the reply from {url}"))?;
        let json: Option<Value> = serde_json::from_str(&text).ok();
        if status.is_success() {
            return json.ok_or_else(|| anyhow!("{url}: the reply is not JSON: {text}"));
        }
        Err(anyhow!("{status}: {}", error_text(json.as_ref(), &text)))
    }
}

/// `{"error", "errors"?}` as text (one error per line), else the raw body.
fn error_text(json: Option<&Value>, raw: &str) -> String {
    let Some(err) = json.and_then(|j| j.get("error")).and_then(Value::as_str) else {
        return raw.trim().to_string();
    };
    let details: Vec<&str> = json
        .and_then(|j| j.get("errors"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if details.is_empty() { err.to_string() } else { format!("{err}\n  {}", details.join("\n  ")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn urls_encode_segments() {
        let c = Client::new("http://127.0.0.1:7790", None).unwrap();
        assert_eq!(c.url(&["api", "status"]).as_str(), "http://127.0.0.1:7790/api/status");
        let c = Client::new("http://127.0.0.1:7790/base/", None).unwrap();
        assert_eq!(
            c.url(&["api", "mcp", "my tools", "a/b"]).as_str(),
            "http://127.0.0.1:7790/base/api/mcp/my%20tools/a%2Fb"
        );
        assert!(Client::new("not a url", None).is_err());
    }

    #[test]
    fn error_bodies() {
        let j = json!({"error": "invalid: x", "errors": ["line 1: x", "line 2: y"]});
        assert_eq!(error_text(Some(&j), ""), "invalid: x\n  line 1: x\n  line 2: y");
        assert_eq!(error_text(Some(&json!({"error": "nope"})), ""), "nope");
        assert_eq!(error_text(None, " plain \n"), "plain");
    }
}
