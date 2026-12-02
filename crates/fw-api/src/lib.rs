//! REST API, SSE, MCP server and the embedded web page (SPEC.md §10, §11).
//!
//! CONTRACT (fixed by the scaffold): the public items below keep their signatures.

mod error;
mod guard;
mod mcp;
mod page;
mod rest;
mod web;

use futures::future::BoxFuture;
use fw_core::control::Control;
use fw_core::history::HistoryQuery;
use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ApiOptions {
    /// Port the service is reachable on from the browser (for the default allowed hosts).
    pub port: u16,
    /// Extra accepted Host header values.
    pub allowed_hosts: Vec<String>,
    /// Required bearer token / cookie when set (SPEC.md §11).
    pub token: Option<String>,
}

/// The complete HTTP app: `/healthz`, `/api/*`, `/mcp`, `/login`, and the web page at `/`.
pub fn router(
    ctl: Arc<dyn Control>,
    hist: Arc<dyn HistoryQuery>,
    opts: ApiOptions,
) -> axum::Router {
    router_with_shutdown(ctl, hist, opts).0
}

/// Keep-alive comment interval for `/api/stream` and MCP streams; only runs while a client is
/// connected.
const SSE_KEEP_ALIVE: Duration = Duration::from_secs(30);

/// [`router`] plus a handle that ends its long-lived responses.
///
/// `/api/stream` and MCP streams never finish on their own, so a graceful shutdown
/// (`axum::serve(..).with_graceful_shutdown(..)`) would wait for every open browser tab and MCP
/// client. Call [`StreamShutdown::shutdown`] when the shutdown signal arrives.
pub fn router_with_shutdown(
    ctl: Arc<dyn Control>,
    hist: Arc<dyn HistoryQuery>,
    opts: ApiOptions,
) -> (axum::Router, StreamShutdown) {
    let mcp_config = StreamableHttpServerConfig::default()
        .with_sse_keep_alive(Some(SSE_KEEP_ALIVE))
        // The guard middleware checks Host and Origin for every route (SPEC.md §11),
        // including `allowed_hosts`, which rmcp's loopback-only list would reject.
        .disable_allowed_hosts()
        .disable_allowed_origins();
    let token = mcp_config.cancellation_token.clone();
    let wait_token = token.clone();
    let shutdown = StreamShutdown { cancel: Arc::new(move || token.cancel()) };
    let closed = Closed(Arc::new(move || Box::pin(wait_token.clone().cancelled_owned())));
    let mcp = mcp::service(ctl.clone(), hist.clone(), mcp_config);
    (rest::router(ctl, hist, &opts, closed, mcp), shutdown)
}

/// Ends `/api/stream` responses and MCP streams and sessions (see [`router_with_shutdown`]).
#[derive(Clone)]
pub struct StreamShutdown {
    cancel: Arc<dyn Fn() + Send + Sync>,
}

impl StreamShutdown {
    /// End every open stream now; new streams end at once. Idempotent.
    pub fn shutdown(&self) {
        (self.cancel)()
    }
}

impl std::fmt::Debug for StreamShutdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StreamShutdown")
    }
}

/// A future factory that resolves once [`StreamShutdown::shutdown`] was called.
#[derive(Clone)]
pub(crate) struct Closed(Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>);

impl Closed {
    pub(crate) fn wait(&self) -> BoxFuture<'static, ()> {
        (self.0)()
    }
}
