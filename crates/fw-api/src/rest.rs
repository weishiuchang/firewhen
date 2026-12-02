//! REST endpoints and SSE (SPEC.md §10.1).

use crate::error::{ApiError, blocking};
use crate::guard::{self, COOKIE_NAME, Guard, ct_eq};
use crate::page::{self, KEY_HEADER, PageRequest};
use crate::{ApiOptions, Closed, SSE_KEEP_ALIVE, web};
use axum::Json;
use axum::extract::{Extension, Path, Request, State};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, patch, post};
use bytes::Bytes;
use futures::StreamExt;
use fw_core::control::{Control, Kind, SettingsPatch};
use fw_core::history::{EventQuery, HistoryQuery, RunQuery, RunStatus, StatsQuery};
use fw_core::util::valid_name;
use http::header::{CACHE_CONTROL, ETAG, IF_MATCH, LOCATION, SET_COOKIE};
use http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use tokio_stream::wrappers::BroadcastStream;

#[derive(Clone)]
pub(crate) struct AppState {
    ctl: Arc<dyn Control>,
    hist: Arc<dyn HistoryQuery>,
    guard: Arc<Guard>,
    closed: Closed,
}

type ApiResult = Result<Response, ApiError>;

pub(crate) fn router<M>(
    ctl: Arc<dyn Control>,
    hist: Arc<dyn HistoryQuery>,
    opts: &ApiOptions,
    closed: Closed,
    mcp: M,
) -> axum::Router
where
    M: tower::Service<Request, Error = Infallible> + Clone + Send + Sync + 'static,
    M::Response: IntoResponse + 'static,
    M::Future: Send + 'static,
{
    let guard = Arc::new(Guard::new(opts));
    let state = AppState { ctl, hist, guard: guard.clone(), closed };
    axum::Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/login", get(login))
        .route("/api/status", get(status))
        .route("/api/list", get(list))
        .route("/api/triggers/{name}", object_routes(Kind::Trigger))
        .route("/api/rules/{name}", object_routes(Kind::Rule))
        .route("/api/triggers/{name}/enabled", enabled_route(Kind::Trigger))
        .route("/api/rules/{name}/enabled", enabled_route(Kind::Rule))
        .route("/api/settings", patch(set_settings))
        .route(
            "/api/templates",
            get(|State(s): State<AppState>| async move { Json(s.ctl.templates()) }),
        )
        .route("/api/validate/{kind}", post(validate))
        .route("/api/rules/{name}/test", post(test_rule))
        .route("/api/events/{trigger}", post(emit).options(preflight))
        .route("/api/events", get(events))
        .route("/api/runs", get(runs))
        .route("/api/runs/{id}", get(run))
        .route("/api/probes", get(probes))
        .route("/api/stats", get(stats))
        .route("/api/samples", get(samples))
        .route("/api/mcp/{server}/{tool}", post(call_mcp))
        .route("/api/stream", get(stream))
        .route_service("/mcp", mcp)
        .fallback(fallback)
        .with_state(state)
        .layer(axum::middleware::from_fn_with_state(guard, guard::guard))
}

fn object_routes(kind: Kind) -> MethodRouter<AppState> {
    get(move |State(s): State<AppState>, Path(name): Path<String>| get_object(s, kind, name))
        .put(
            move |State(s): State<AppState>,
                  Path(name): Path<String>,
                  h: HeaderMap,
                  body: Bytes| { put_object(s, kind, name, h, body) },
        )
        .delete(move |State(s): State<AppState>, Path(name): Path<String>, h: HeaderMap| {
            delete_object(s, kind, name, h)
        })
}

// ---- helpers -------------------------------------------------------------------------------

fn check_name(name: &str) -> Result<(), ApiError> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(ApiError::bad_request(format!(
            "invalid name `{name}` (must match ^[a-z0-9][a-z0-9_-]{{0,63}}$)"
        )))
    }
}

fn text_body(body: Bytes) -> Result<String, ApiError> {
    String::from_utf8(body.into()).map_err(|_| ApiError::bad_request("body is not UTF-8 text"))
}

/// A JSON body; an empty body is `{}`.
fn json_body(body: &[u8]) -> Result<Value, ApiError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(body)
        .map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))
}

/// `If-Match: "<hash>"` → the hash. `*` (any version) checks nothing.
fn if_match(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(v) = headers.get(IF_MATCH) else { return Ok(None) };
    let v = v.to_str().map_err(|_| ApiError::bad_request("invalid If-Match header"))?.trim();
    Ok(strip_etag(v))
}

/// `"abc"`, `W/"abc"` or `abc` → `abc`; `*` and empty → None.
pub(crate) fn strip_etag(v: &str) -> Option<String> {
    let v = v.trim();
    let v = v.strip_prefix("W/").unwrap_or(v);
    let v = v.strip_prefix('"').and_then(|x| x.strip_suffix('"')).unwrap_or(v).trim();
    (!v.is_empty() && v != "*").then(|| v.to_string())
}

fn with_etag(mut resp: Response, hash: Option<&str>) -> Response {
    if let Some(v) = hash.and_then(|h| HeaderValue::from_str(&format!("\"{h}\"")).ok()) {
        resp.headers_mut().insert(ETAG, v);
    }
    resp
}

/// Query parameters; empty values count as absent.
struct Params(HashMap<String, String>);

impl Params {
    fn from_uri(uri: &Uri) -> Result<Self, ApiError> {
        let q = axum::extract::Query::<HashMap<String, String>>::try_from_uri(uri)
            .map_err(|e| ApiError::bad_request(format!("invalid query: {e}")))?;
        Ok(Params(q.0.into_iter().filter(|(_, v)| !v.is_empty()).collect()))
    }

    fn str(&self, k: &str) -> Option<String> {
        self.0.get(k).cloned()
    }

    fn num<T: std::str::FromStr>(&self, k: &str) -> Result<Option<T>, ApiError> {
        self.0
            .get(k)
            .map(|v| {
                v.parse::<T>().map_err(|_| ApiError::bad_request(format!("invalid `{k}`: {v}")))
            })
            .transpose()
    }

    fn status(&self) -> Result<Option<RunStatus>, ApiError> {
        self.0
            .get("status")
            .map(|v| {
                RunStatus::parse(v)
                    .ok_or_else(|| ApiError::bad_request(format!("invalid `status`: {v}")))
            })
            .transpose()
    }

    fn event_query(&self) -> Result<EventQuery, ApiError> {
        Ok(EventQuery {
            trigger: self.str("trigger"),
            since_ms: self.num("since")?,
            limit: self.num("limit")?,
        })
    }
}

/// Runs: default 50, max 500 (SPEC.md §10.1).
pub(crate) fn run_limit(limit: Option<u32>) -> u32 {
    limit.unwrap_or(50).clamp(1, 500)
}

// ---- handlers ------------------------------------------------------------------------------

async fn login(State(s): State<AppState>, uri: Uri) -> ApiResult {
    let Some(token) = s.guard.token() else { return Ok(redirect_home(None)) };
    let params = Params::from_uri(&uri)?;
    if !params.0.get("token").is_some_and(|t| ct_eq(t, token)) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized: wrong token"));
    }
    let cookie = format!(
        "{COOKIE_NAME}={}; HttpOnly; SameSite=Strict; Path=/",
        s.guard.cookie_value().unwrap_or_default()
    );
    Ok(redirect_home(HeaderValue::from_str(&cookie).ok()))
}

fn redirect_home(cookie: Option<HeaderValue>) -> Response {
    let mut resp = StatusCode::SEE_OTHER.into_response();
    let h = resp.headers_mut();
    h.insert(LOCATION, HeaderValue::from_static("/"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(c) = cookie {
        h.insert(SET_COOKIE, c);
    }
    resp
}

async fn status(State(s): State<AppState>) -> ApiResult {
    Ok(Json(blocking(move || s.ctl.status()).await?).into_response())
}

async fn list(State(s): State<AppState>) -> ApiResult {
    Ok(Json(blocking(move || s.ctl.list()).await?).into_response())
}

async fn get_object(s: AppState, kind: Kind, name: String) -> ApiResult {
    check_name(&name)?;
    let file = blocking(move || s.ctl.get(kind, &name)).await??;
    let hash = file.info.hash.clone();
    Ok(with_etag(Json(file).into_response(), hash.as_deref()))
}

async fn put_object(
    s: AppState,
    kind: Kind,
    name: String,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    check_name(&name)?;
    let text = text_body(body)?;
    let if_match = if_match(&headers)?;
    let out = s.ctl.put(kind, &name, &text, if_match.as_deref()).await?;
    let code = if out.created { StatusCode::CREATED } else { StatusCode::OK };
    let hash = out.info.hash.clone();
    Ok(with_etag((code, Json(out)).into_response(), hash.as_deref()))
}

async fn delete_object(s: AppState, kind: Kind, name: String, headers: HeaderMap) -> ApiResult {
    check_name(&name)?;
    let if_match = if_match(&headers)?;
    s.ctl.delete(kind, &name, if_match.as_deref()).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnabledBody {
    enabled: bool,
}

fn enabled_route(kind: Kind) -> MethodRouter<AppState> {
    post(move |State(s): State<AppState>, Path(name): Path<String>, body: Bytes| {
        set_enabled(s, kind, name, body)
    })
}

/// `{"enabled": bool}` → the object's `enabled:` line is set (SPEC.md §10.1).
async fn set_enabled(s: AppState, kind: Kind, name: String, body: Bytes) -> ApiResult {
    check_name(&name)?;
    let b: EnabledBody = serde_json::from_value(json_body(&body)?)
        .map_err(|e| ApiError::bad_request(format!("expected {{\"enabled\": true|false}}: {e}")))?;
    let out = s.ctl.set_enabled(kind, &name, b.enabled).await?;
    let hash = out.info.hash.clone();
    Ok(with_etag(Json(out).into_response(), hash.as_deref()))
}

/// `{"history_max_bytes"?, "paused"?, "web"?, "failures"?}` → written to `firewhen.yaml`;
/// answers the new status.
async fn set_settings(State(s): State<AppState>, body: Bytes) -> ApiResult {
    let patch: SettingsPatch = serde_json::from_value(json_body(&body)?).map_err(|e| {
        ApiError::bad_request(format!(
            "settings: {e} (accepted: history_max_bytes, paused, web, failures)"
        ))
    })?;
    if patch == SettingsPatch::default() {
        return Err(ApiError::bad_request("settings: nothing to change"));
    }
    Ok(Json(s.ctl.set_settings(patch).await?).into_response())
}

async fn validate(State(s): State<AppState>, Path(kind): Path<String>, body: Bytes) -> ApiResult {
    let kind =
        Kind::parse(&kind).ok_or_else(|| ApiError::not_found(format!("unknown kind `{kind}`")))?;
    let text = text_body(body)?;
    let (errors, warnings) = match s.ctl.validate(kind, &text).await {
        Ok(warnings) => (Vec::new(), warnings),
        Err(fw_core::control::ControlError::Invalid(errors)) => (errors, Vec::new()),
        Err(e) => return Err(e.into()),
    };
    Ok(Json(json!({ "ok": errors.is_empty(), "errors": errors, "warnings": warnings }))
        .into_response())
}

#[derive(Deserialize, Default)]
struct TestBody {
    event: Option<Value>,
    execute: Option<bool>,
}

async fn test_rule(State(s): State<AppState>, Path(name): Path<String>, body: Bytes) -> ApiResult {
    check_name(&name)?;
    let body: TestBody = serde_json::from_value(json_body(&body)?)
        .map_err(|e| ApiError::bad_request(format!("invalid test request: {e}")))?;
    let report = s.ctl.test(&name, body.event, body.execute.unwrap_or(false)).await?;
    Ok(Json(report).into_response())
}

/// `POST /api/events/{trigger}`; a page emit (SPEC.md §4.2.6) needs the trigger's key, and
/// every reply to one, refusals included, carries the CORS headers.
async fn emit(
    State(s): State<AppState>,
    Path(trigger): Path<String>,
    page: Option<Extension<PageRequest>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let page = page.is_some();
    let mut resp = emit_reply(&s, &trigger, page, &headers, &uri, &body)
        .await
        .unwrap_or_else(IntoResponse::into_response);
    if page {
        page::cors(resp.headers_mut());
    }
    resp
}

async fn emit_reply(
    s: &AppState,
    trigger: &str,
    page: bool,
    headers: &HeaderMap,
    uri: &Uri,
    body: &Bytes,
) -> ApiResult {
    check_name(trigger)?;
    if page {
        let file = s.ctl.page_key_file(trigger);
        let given = headers.get(KEY_HEADER).and_then(|v| v.to_str().ok()).unwrap_or("").trim();
        let given = given.to_string();
        if let Err(reason) = blocking(move || page::key_verdict(file.as_deref(), &given)).await? {
            tracing::warn!(trigger, "page emit refused: {reason}");
            return Err(page::refused());
        }
    }
    let payload = json_body(body)?;
    let wait = Params::from_uri(uri)?
        .str("wait")
        .map(|w| page::parse_wait(&w).map_err(ApiError::bad_request))
        .transpose()?;
    Ok(Json(s.ctl.emit(trigger, payload, wait).await?).into_response())
}

/// `OPTIONS /api/events/{trigger}`: a page's CORS preflight (SPEC.md §4.2.6).
async fn preflight(page: Option<Extension<PageRequest>>, headers: HeaderMap) -> Response {
    page::preflight(page.is_some(), &headers)
}

async fn call_mcp(
    State(s): State<AppState>,
    Path((server, tool)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult {
    let args = json_body(&body)?;
    Ok(Json(s.ctl.call_mcp(&server, &tool, args).await?).into_response())
}

async fn runs(State(s): State<AppState>, uri: Uri) -> ApiResult {
    let p = Params::from_uri(&uri)?;
    let q = RunQuery {
        rule: p.str("rule"),
        status: p.status()?,
        since_ms: p.num("since")?,
        until_ms: p.num("until")?,
        before_id: p.num("before")?,
        limit: Some(run_limit(p.num("limit")?)),
    };
    Ok(Json(blocking(move || s.hist.runs(&q)).await??).into_response())
}

async fn run(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let id: i64 =
        id.parse().map_err(|_| ApiError::bad_request(format!("invalid run id `{id}`")))?;
    match blocking(move || s.hist.run(id)).await?? {
        Some(detail) => Ok(Json(detail).into_response()),
        None => Err(ApiError::not_found(format!("not found: run {id}"))),
    }
}

async fn events(State(s): State<AppState>, uri: Uri) -> ApiResult {
    let q = Params::from_uri(&uri)?.event_query()?;
    Ok(Json(blocking(move || s.hist.events(&q)).await??).into_response())
}

async fn probes(State(s): State<AppState>, uri: Uri) -> ApiResult {
    let q = Params::from_uri(&uri)?.event_query()?;
    Ok(Json(blocking(move || s.hist.probes(&q)).await??).into_response())
}

async fn stats(State(s): State<AppState>, uri: Uri) -> ApiResult {
    let p = Params::from_uri(&uri)?;
    let q = StatsQuery {
        rule: p.str("rule"),
        trigger: p.str("trigger"),
        since_ms: p.num("since")?,
        until_ms: p.num("until")?,
    };
    Ok(Json(blocking(move || s.hist.stats(&q)).await??).into_response())
}

async fn samples(State(s): State<AppState>, uri: Uri) -> ApiResult {
    let p = Params::from_uri(&uri)?;
    let (since, limit) = (p.num("since")?, p.num("limit")?);
    Ok(Json(blocking(move || s.hist.samples(since, limit)).await??).into_response())
}

/// Live events: event name = `LiveEvent::type_name()`, data = the event as JSON. Lagging
/// subscribers skip what they missed; the stream ends when the sender closes or on shutdown.
async fn stream(State(s): State<AppState>) -> Response {
    let events = BroadcastStream::new(s.ctl.subscribe()).filter_map(|item| async move {
        let ev = item.ok()?;
        SseEvent::default().event(ev.type_name()).json_data(&ev).ok().map(Ok::<_, Infallible>)
    });
    let events = events.take_until(s.closed.wait());
    Sse::new(events).keep_alive(KeepAlive::new().interval(SSE_KEEP_ALIVE)).into_response()
}

/// The web page for GET/HEAD outside `/api/`; JSON 404 otherwise.
async fn fallback(
    State(s): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let path = uri.path();
    if path.starts_with("/api/") || (method != Method::GET && method != Method::HEAD) {
        return ApiError::not_found(format!("not found: {method} {path}")).into_response();
    }
    if !s.ctl.web() {
        return web_off(&headers);
    }
    web::serve::<web::Web>(path, &headers)
}

/// The page's answer while `web: false`: how to turn it back on.
fn web_off(headers: &HeaderMap) -> Response {
    let host =
        headers.get(http::header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("127.0.0.1:7790");
    let text = format!(
        "The firewhen web page is turned off (web: false in firewhen.yaml); the API and MCP \
         still work.\nTurn it on with:\n  curl -X PATCH -d '{{\"web\": true}}' \
         http://{host}/api/settings\nor the MCP tool `settings` with {{\"web\": true}}, then \
         reload this page.\n"
    );
    let mut r = (StatusCode::NOT_FOUND, text).into_response();
    r.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etags() {
        assert_eq!(strip_etag("\"abc\""), Some("abc".into()));
        assert_eq!(strip_etag("W/\"abc\""), Some("abc".into()));
        assert_eq!(strip_etag("abc"), Some("abc".into()));
        assert_eq!(strip_etag("*"), None);
        assert_eq!(strip_etag("\"\""), None);
    }

    #[test]
    fn limits() {
        assert_eq!(run_limit(None), 50);
        assert_eq!(run_limit(Some(1000)), 500);
        assert_eq!(run_limit(Some(0)), 1);
        assert_eq!(run_limit(Some(7)), 7);
    }

    #[test]
    fn json_bodies() {
        assert_eq!(json_body(b"").unwrap(), json!({}));
        assert_eq!(json_body(b" \n").unwrap(), json!({}));
        assert_eq!(json_body(b"[1]").unwrap(), json!([1]));
        assert_eq!(json_body(b"{").unwrap_err().status, StatusCode::BAD_REQUEST);
    }
}
