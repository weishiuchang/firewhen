//! `mcp`: tool calls over streamable HTTP, one lazily opened session per server (SPEC.md §6.3).
//!
//! An open session keeps an event stream to its server, whose keep-alives wake the service,
//! so a session with no call for a while is closed; the next call opens a new one.

use crate::capture::{capture_all, error_chain, parse_json};
use fw_core::action::{ActionResult, McpSpec};
use fw_core::compiled::defaults::STEP_TIMEOUT;
use fw_core::control::McpServerStatus;
use fw_core::spec::McpServerSpec;
use fw_core::util::format_duration;
use parking_lot::{Mutex, RwLock};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    ProtocolVersion,
};
use rmcp::service::{ClientInitializeError, RunningService};
use rmcp::transport::common::client_side_sse::ExponentialBackoff;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransportConfig, StreamableHttpError,
};
use rmcp::transport::{DynamicTransportError, StreamableHttpClientTransport};
use rmcp::{RoleClient, ServiceError, ServiceExt};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::time::Instant;

type Session = RunningService<RoleClient, ClientConfig>;

/// Most redirects one MCP request follows.
const MAX_REDIRECTS: usize = 10;
/// Reconnects of a session's event stream before it is given up (rmcp's default never gives
/// up), and the longest wait between them. Calls still work without the stream.
const STREAM_RETRIES: usize = 3;
const STREAM_RETRY_MAX_DELAY: Duration = Duration::from_secs(10);

pub(crate) struct Mcp {
    client: reqwest::Client,
    servers: RwLock<BTreeMap<String, Arc<Server>>>,
    output_max_bytes: usize,
    /// A session with no call for this long is closed.
    idle: Duration,
}

struct Server {
    name: String,
    spec: McpServerSpec,
    /// The open session, if any. Calls clone the `Arc`, so a replaced or dropped session closes
    /// once its last call finishes.
    session: Mutex<Option<Arc<Session>>>,
    /// Serializes connecting, so concurrent first calls share one session.
    connecting: tokio::sync::Mutex<()>,
    last_error: Mutex<Option<String>>,
    usage: Mutex<Usage>,
}

/// Calls in progress and when the last one ended, for closing idle sessions.
#[derive(Clone, Copy)]
struct Usage {
    calls: usize,
    last: Instant,
}

/// Counts a call in progress while it lives.
struct Busy<'a>(&'a Server);

impl<'a> Busy<'a> {
    fn new(server: &'a Server) -> Self {
        server.usage.lock().calls += 1;
        Busy(server)
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        let mut u = self.0.usage.lock();
        u.calls -= 1;
        u.last = Instant::now();
    }
}

impl Mcp {
    pub fn new(user_agent: &str, output_max_bytes: usize, idle: Duration) -> Result<Self, String> {
        let client = crate::http::client_builder(user_agent)
            .redirect(same_origin_redirects())
            .build()
            .map_err(|e| error_chain(&e))?;
        Ok(Mcp { client, servers: RwLock::new(BTreeMap::new()), output_max_bytes, idle })
    }

    pub fn set_servers(&self, specs: BTreeMap<String, McpServerSpec>) {
        let mut servers = self.servers.write();
        let next = specs
            .into_iter()
            .map(|(name, spec)| {
                let server = match servers.get(&name) {
                    Some(s) if s.spec == spec => s.clone(),
                    _ => Arc::new(Server {
                        name: name.clone(),
                        spec,
                        session: Mutex::new(None),
                        connecting: tokio::sync::Mutex::new(()),
                        last_error: Mutex::new(None),
                        usage: Mutex::new(Usage { calls: 0, last: Instant::now() }),
                    }),
                };
                (name, server)
            })
            .collect();
        // Servers left out (removed or changed) drop here; so do their sessions, once idle.
        *servers = next;
    }

    pub fn status(&self) -> Vec<McpServerStatus> {
        self.servers
            .read()
            .values()
            .map(|s| McpServerStatus {
                name: s.name.clone(),
                url: s.spec.url.clone(),
                connected: s.session.lock().as_ref().is_some_and(|x| is_open(x)),
                error: s.last_error.lock().clone(),
            })
            .collect()
    }

    pub async fn run(&self, spec: McpSpec) -> ActionResult {
        let Some(server) = self.servers.read().get(&spec.server).cloned() else {
            return ActionResult::failed(format!("mcp: unknown server `{}`", spec.server));
        };
        let args = match spec.args {
            Value::Null => None,
            Value::Object(m) => Some(m),
            other => {
                return ActionResult::failed(format!(
                    "mcp: tool arguments must be a JSON object, got {other}"
                ));
            }
        };
        // The server's `timeout` caps every call to it, including connecting.
        let limit = match server.spec.timeout {
            Some(t) => spec.timeout.unwrap_or(STEP_TIMEOUT).min(t.0),
            None => spec.timeout.unwrap_or(STEP_TIMEOUT),
        };
        let call = server.call(&self.client, self.idle, &spec.tool, args);
        match tokio::time::timeout(limit, call).await {
            Err(_) => ActionResult::failed(format!("timed out after {}", format_duration(limit))),
            Ok(Err(e)) => ActionResult::failed(e),
            Ok(Ok(r)) => map_result(r, self.output_max_bytes),
        }
    }
}

impl Server {
    async fn call(
        self: &Arc<Self>,
        client: &reqwest::Client,
        idle: Duration,
        tool: &str,
        args: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, String> {
        let _busy = Busy::new(self);
        let session = self.session(client, idle).await?;
        let mut params = CallToolRequestParams::new(tool.to_string());
        if let Some(a) = args {
            params = params.with_arguments(a);
        }
        match session.call_tool(params).await {
            Ok(r) => Ok(r),
            Err(ServiceError::McpError(e)) => {
                Err(format!("mcp: {} error {}: {}", self.name, e.code.0, e.message))
            }
            Err(e @ (ServiceError::TransportSend(_) | ServiceError::TransportClosed)) => {
                // The call may have reached the server, so it is not repeated; the next call
                // opens a new session.
                let msg = format!("mcp: {}: {}", self.name, service_error_text(&e));
                self.drop_session(&session, &msg);
                Err(msg)
            }
            Err(e) => Err(format!("mcp: {}: {}", self.name, service_error_text(&e))),
        }
    }

    /// The open session, connecting first when there is none or it has closed.
    async fn session(
        self: &Arc<Self>,
        client: &reqwest::Client,
        idle: Duration,
    ) -> Result<Arc<Session>, String> {
        if let Some(s) = self.open_session() {
            return Ok(s);
        }
        let _connecting = self.connecting.lock().await;
        if let Some(s) = self.open_session() {
            return Ok(s);
        }
        match self.connect(client).await {
            Ok(s) => {
                let s = Arc::new(s);
                *self.session.lock() = Some(s.clone());
                *self.last_error.lock() = None;
                tokio::spawn(close_when_idle(Arc::downgrade(self), Arc::downgrade(&s), idle));
                Ok(s)
            }
            Err(e) => {
                *self.session.lock() = None;
                *self.last_error.lock() = Some(e.clone());
                Err(e)
            }
        }
    }

    fn open_session(&self) -> Option<Arc<Session>> {
        self.session.lock().as_ref().filter(|s| is_open(s)).cloned()
    }

    fn drop_session(&self, failed: &Arc<Session>, error: &str) {
        let mut cur = self.session.lock();
        if cur.as_ref().is_some_and(|s| Arc::ptr_eq(s, failed)) {
            *cur = None;
        }
        *self.last_error.lock() = Some(error.to_string());
    }

    async fn connect(&self, client: &reqwest::Client) -> Result<Session, String> {
        let mut headers = HashMap::with_capacity(self.spec.headers.len());
        for (k, v) in &self.spec.headers {
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|_| format!("mcp: {}: invalid header name `{k}`", self.name))?;
            let value =
                expand_env(v).map_err(|e| format!("mcp: {}: header `{k}`: {e}", self.name))?;
            let value = HeaderValue::from_str(&value)
                .map_err(|_| format!("mcp: {}: invalid value for header `{k}`", self.name))?;
            headers.insert(name, value);
        }
        let mut retry = ExponentialBackoff::default();
        retry.max_times = Some(STREAM_RETRIES);
        retry.max_delay = Some(STREAM_RETRY_MAX_DELAY);
        let mut config = StreamableHttpClientTransportConfig::with_uri(self.spec.url.as_str())
            .custom_headers(headers);
        config.retry_config = Arc::new(retry);
        let transport = StreamableHttpClientTransport::with_client(client.clone(), config);
        let info = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("firewhen", fw_core::VERSION),
        )
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE);
        info.serve(transport).await.map_err(|e| {
            format!(
                "mcp: {}: connecting to {} failed: {}",
                self.name,
                self.spec.url,
                init_error_text(&e)
            )
        })
    }
}

/// Closes `session` once its server has had no call for `idle` (the next call opens a new
/// one). Ends early when the session was replaced or the server removed.
async fn close_when_idle(server: Weak<Server>, session: Weak<Session>, idle: Duration) {
    let mut until = Instant::now() + idle;
    loop {
        tokio::time::sleep_until(until).await;
        let Some(server) = server.upgrade() else { return };
        let ours = |cur: &Option<Arc<Session>>| {
            cur.as_ref().is_some_and(|s| std::ptr::eq(Arc::as_ptr(s), session.as_ptr()))
        };
        if !ours(&server.session.lock()) {
            return;
        }
        let usage = *server.usage.lock();
        let now = Instant::now();
        if usage.calls > 0 {
            until = now + idle;
            continue;
        }
        if usage.last + idle > now {
            until = usage.last + idle;
            continue;
        }
        let closing = {
            let mut cur = server.session.lock();
            if ours(&cur) { cur.take() } else { None }
        };
        // Closes the session (rmcp ends it on the server too) unless a call still holds it;
        // then it closes when that call ends.
        drop(closing);
        return;
    }
}

// rmcp's transport errors print the transport's type name and drop the HTTP client's error
// chain (`StreamableHttpError::Client` has no source); these recover the useful part.

fn service_error_text(e: &ServiceError) -> String {
    match e {
        ServiceError::TransportSend(t) => transport_error_text(t),
        other => error_chain(other),
    }
}

fn init_error_text(e: &ClientInitializeError) -> String {
    match e {
        ClientInitializeError::TransportError { error, context } => {
            format!("{} (during {context})", transport_error_text(error))
        }
        other => error_chain(other),
    }
}

fn transport_error_text(t: &DynamicTransportError) -> String {
    let inner: &(dyn std::error::Error + 'static) = t.error.as_ref();
    match inner.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
        Some(StreamableHttpError::Client(e)) => error_chain(e),
        _ => error_chain(inner),
    }
}

fn is_open(s: &Session) -> bool {
    !s.is_closed() && !s.peer().is_transport_closed()
}

/// Map a tool result (SPEC.md §6.3): text contents joined by newlines; `json` is the structured
/// content, else the text parsed as JSON; `ok` unless it is an error result.
fn map_result(r: CallToolResult, cap: usize) -> ActionResult {
    let text = r
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    let c = capture_all(text.as_bytes(), cap);
    let json = match r.structured_content {
        Some(v) => Some(v),
        None if !c.truncated => parse_json(&c.text),
        None => None,
    };
    ActionResult {
        ok: !r.is_error.unwrap_or(false),
        out: c.text,
        json,
        out_truncated: c.truncated,
        out_bytes: c.bytes,
        ..Default::default()
    }
}

/// Expand `${VAR}` from the service's environment; `$` not followed by `{` is kept as-is.
pub(crate) fn expand_env(s: &str) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let Some(end) = after.find('}') else {
            return Err(format!("unclosed `${{` in `{s}`"));
        };
        let var = &after[..end];
        match std::env::var(var) {
            Ok(v) => out.push_str(&v),
            Err(_) => return Err(format!("environment variable `{var}` is not set")),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Redirects an MCP client follows: same-origin 307/308 only, which keep the method and body;
/// anything else would drop the JSON-RPC message or replay the session and headers elsewhere.
fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let keeps_body = matches!(
            attempt.status(),
            reqwest::StatusCode::TEMPORARY_REDIRECT | reqwest::StatusCode::PERMANENT_REDIRECT
        );
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() == attempt.url().origin());
        if !keeps_body || !same_origin {
            attempt.stop()
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error(format!("more than {MAX_REDIRECTS} redirects"))
        } else {
            attempt.follow()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_expansion() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand_env("Bearer ${HOME}").unwrap(), format!("Bearer {home}"));
        assert_eq!(expand_env("a$b ${HOME}${HOME}").unwrap(), format!("a$b {home}{home}"));
        assert_eq!(expand_env("plain").unwrap(), "plain");
        assert!(expand_env("${FIREWHEN_SURELY_UNSET_VAR_X}").unwrap_err().contains("not set"));
        assert!(expand_env("${HOME").unwrap_err().contains("unclosed"));
    }
}
