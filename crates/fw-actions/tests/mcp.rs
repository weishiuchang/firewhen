//! mcp actions against an in-process rmcp streamable-HTTP server.

use axum::serve::ListenerExt;
use fw_actions::{ActionRunner, ActionSettings};
use fw_core::action::{ActionResult, McpSpec, ResolvedAction, Runner};
use fw_core::spec::McpServerSpec;
use fw_core::util::Dur;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ServerCapabilities,
    ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone)]
struct Tools {
    id: &'static str,
}

impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = Value::Object(request.arguments.unwrap_or_default());
        let text = |s: &str| ContentBlock::text(s.to_string());
        let result = match request.name.as_ref() {
            "echo" => CallToolResult::success(vec![text(args["msg"].as_str().unwrap_or(""))]),
            "whoami" => CallToolResult::success(vec![text(self.id)]),
            "multi" => CallToolResult::success(vec![text("a"), text("b")]),
            "json_text" => CallToolResult::success(vec![text(r#"{"a": 1}"#)]),
            "structured" => CallToolResult::structured(json!({"n": 42})),
            "fail" => CallToolResult::error(vec![text("bad input")]),
            "header" => {
                let parts = context.extensions.get::<http::request::Parts>();
                let v = parts
                    .and_then(|p| p.headers.get("x-home"))
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("<missing>");
                CallToolResult::success(vec![text(v)])
            }
            "slow" => {
                tokio::time::sleep(Duration::from_secs(5)).await;
                CallToolResult::success(vec![text("late")])
            }
            "pause" => {
                let ms = args["ms"].as_u64().unwrap_or(0);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                CallToolResult::success(vec![text("done")])
            }
            other => return Err(ErrorData::invalid_params(format!("no tool {other}"), None)),
        };
        Ok(result.into())
    }
}

struct TestServer {
    port: u16,
    sessions: Arc<LocalSessionManager>,
    stop: Box<dyn FnOnce() + Send>,
    task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(id: &'static str, port: u16) -> Self {
        let config = StreamableHttpServerConfig::default();
        let ct = config.cancellation_token.clone();
        let sessions = Arc::new(LocalSessionManager::default());
        let service: StreamableHttpService<Tools, LocalSessionManager> =
            StreamableHttpService::new(move || Ok(Tools { id }), sessions.clone(), config);
        let router = axum::Router::new().nest_service("/mcp", service);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // As the service does: no Nagle delay on the small SSE writes.
        let listener = listener.tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
        let shutdown = ct.clone();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move { shutdown.cancelled_owned().await })
                .await;
        });
        TestServer { port, sessions, stop: Box::new(move || ct.cancel()), task }
    }

    async fn open_sessions(&self) -> usize {
        self.sessions.sessions.read().await.len()
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    async fn stop(self) {
        (self.stop)();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("server did not shut down")
            .unwrap();
    }
}

fn runner() -> Arc<ActionRunner> {
    runner_idle(ActionSettings::MCP_IDLE)
}

fn runner_idle(mcp_idle: Duration) -> Arc<ActionRunner> {
    let dir = std::env::temp_dir();
    ActionRunner::new(ActionSettings {
        output_max_bytes: 64 * 1024,
        bin_dir: dir.join("firewhen-test-no-bin"),
        default_cwd: dir,
        max_concurrent: 16,
        user_agent: "firewhen-test".into(),
        mcp_idle,
    })
    .unwrap()
}

fn server(url: String) -> McpServerSpec {
    McpServerSpec { url, headers: BTreeMap::new(), timeout: None }
}

fn servers(list: Vec<(&str, McpServerSpec)>) -> BTreeMap<String, McpServerSpec> {
    list.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

async fn call(r: &ActionRunner, server: &str, tool: &str, args: Value) -> ActionResult {
    r.run(ResolvedAction::Mcp(McpSpec {
        server: server.into(),
        tool: tool.into(),
        args,
        timeout: Some(Duration::from_secs(10)),
    }))
    .await
}

#[tokio::test]
async fn tool_calls_and_result_mapping() {
    let srv = TestServer::start("a", 0).await;
    let r = runner();
    r.set_mcp_servers(servers(vec![("local", server(srv.url()))]));
    let status = r.mcp_status();
    assert_eq!(status.len(), 1);
    assert_eq!(status[0].name, "local");
    assert!(!status[0].connected, "sessions open lazily");

    let res = call(&r, "local", "echo", json!({"msg": "hi there"})).await;
    assert!(res.ok, "{res:?}");
    assert_eq!(res.out, "hi there");
    assert_eq!(res.json, None);
    assert_eq!(res.error, None);
    let status = r.mcp_status();
    assert!(status[0].connected);
    assert_eq!(status[0].error, None);

    let res = call(&r, "local", "multi", Value::Null).await;
    assert_eq!(res.out, "a\nb");

    let res = call(&r, "local", "json_text", json!({})).await;
    assert_eq!(res.json, Some(json!({"a": 1})));

    let res = call(&r, "local", "structured", json!({})).await;
    assert!(res.ok);
    assert_eq!(res.json, Some(json!({"n": 42})));

    // An error result is a failed action, but not an error of the transport.
    let res = call(&r, "local", "fail", json!({})).await;
    assert!(!res.ok);
    assert_eq!(res.out, "bad input");
    assert_eq!(res.error, None);

    // A JSON-RPC error keeps the session.
    let res = call(&r, "local", "nope", json!({})).await;
    assert!(!res.ok);
    assert!(res.error.as_deref().unwrap().contains("no tool nope"), "{res:?}");
    assert!(r.mcp_status()[0].connected);

    let res = call(&r, "local", "echo", json!([1, 2])).await;
    assert!(!res.ok);
    assert!(res.error.unwrap().contains("must be a JSON object"));

    let res = call(&r, "missing", "echo", json!({})).await;
    assert!(!res.ok);
    assert_eq!(res.error.as_deref(), Some("mcp: unknown server `missing`"));

    // Concurrent first calls on a fresh runner share one session.
    let r2 = runner();
    r2.set_mcp_servers(servers(vec![("local", server(srv.url()))]));
    let calls: Vec<_> =
        (0..8).map(|i| call(&r2, "local", "echo", json!({"msg": i.to_string()}))).collect();
    let results = futures::future::join_all(calls).await;
    for (i, res) in results.iter().enumerate() {
        assert_eq!(res.out, i.to_string(), "{res:?}");
    }
    srv.stop().await;
}

#[tokio::test]
async fn headers_expand_environment_variables() {
    let srv = TestServer::start("a", 0).await;
    let r = runner();
    let mut spec = server(srv.url());
    spec.headers.insert("X-Home".into(), "${HOME}".into());
    let mut broken = server(srv.url());
    broken.headers.insert("X-Home".into(), "${FIREWHEN_TEST_SURELY_UNSET}".into());
    r.set_mcp_servers(servers(vec![("env", spec), ("broken", broken)]));

    let res = call(&r, "env", "header", json!({})).await;
    assert_eq!(res.out, std::env::var("HOME").unwrap());

    let res = call(&r, "broken", "header", json!({})).await;
    assert!(!res.ok);
    let err = res.error.unwrap();
    assert!(err.contains("FIREWHEN_TEST_SURELY_UNSET") && err.contains("not set"), "{err}");
    let st = r.mcp_status();
    let broken = st.iter().find(|s| s.name == "broken").unwrap();
    assert!(!broken.connected);
    assert_eq!(broken.error.as_deref(), Some(err.as_str()));
    srv.stop().await;
}

#[tokio::test]
async fn timeouts_keep_the_session() {
    let srv = TestServer::start("a", 0).await;
    let r = runner();
    let mut capped = server(srv.url());
    capped.timeout = Some(Dur(Duration::from_millis(200)));
    r.set_mcp_servers(servers(vec![("local", server(srv.url())), ("capped", capped)]));

    let t = Instant::now();
    let res = r
        .run(ResolvedAction::Mcp(McpSpec {
            server: "local".into(),
            tool: "slow".into(),
            args: json!({}),
            timeout: Some(Duration::from_millis(300)),
        }))
        .await;
    assert!(!res.ok);
    assert_eq!(res.error.as_deref(), Some("timed out after 300ms"));
    assert!(t.elapsed() < Duration::from_secs(2));
    assert!(call(&r, "local", "echo", json!({"msg": "still here"})).await.ok);
    assert!(r.mcp_status().iter().find(|s| s.name == "local").unwrap().connected);

    // The server's own timeout caps the call's.
    let res = call(&r, "capped", "slow", json!({})).await;
    assert_eq!(res.error.as_deref(), Some("timed out after 200ms"));
    srv.stop().await;
}

#[tokio::test]
async fn idle_sessions_close_and_the_next_call_reopens() {
    let srv = TestServer::start("idle", 0).await;
    let idle = Duration::from_millis(300);
    let r = runner_idle(idle);
    r.set_mcp_servers(servers(vec![("local", server(srv.url()))]));
    assert_eq!(call(&r, "local", "whoami", json!({})).await.out, "idle");
    assert!(r.mcp_status()[0].connected);
    assert_eq!(srv.open_sessions().await, 1);

    // Calls closer together than `idle` keep the session open.
    for _ in 0..4 {
        tokio::time::sleep(idle / 2).await;
        assert_eq!(call(&r, "local", "whoami", json!({})).await.out, "idle");
        assert!(r.mcp_status()[0].connected);
    }
    // So does a call that lasts longer than `idle`.
    assert_eq!(
        call(&r, "local", "pause", json!({"ms": 3 * idle.as_millis() as u64})).await.out,
        "done"
    );
    assert!(r.mcp_status()[0].connected);

    // Quiet for longer than `idle`: closed here and ended on the server, with no error.
    let deadline = Instant::now() + Duration::from_secs(5);
    while r.mcp_status()[0].connected || srv.open_sessions().await > 0 {
        assert!(Instant::now() < deadline, "idle session never closed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(r.mcp_status()[0].error, None);

    // The next call opens a new session.
    assert_eq!(call(&r, "local", "whoami", json!({})).await.out, "idle");
    assert!(r.mcp_status()[0].connected);
    assert_eq!(srv.open_sessions().await, 1);
    srv.stop().await;
}

#[tokio::test]
async fn reconnects_after_server_restart() {
    let srv = TestServer::start("first", 0).await;
    let port = srv.port;
    let r = runner();
    r.set_mcp_servers(servers(vec![("local", server(srv.url()))]));
    assert_eq!(call(&r, "local", "whoami", json!({})).await.out, "first");
    srv.stop().await;

    // While the server is down calls fail, and the session is dropped.
    let res = call(&r, "local", "whoami", json!({})).await;
    assert!(!res.ok, "{res:?}");
    eprintln!("server down: {}", res.error.as_deref().unwrap());
    let st = &r.mcp_status()[0];
    assert!(!st.connected);
    assert!(st.error.is_some());

    // Back up on the same port: the next call opens a new session.
    let srv = TestServer::start("second", port).await;
    let res = call(&r, "local", "whoami", json!({})).await;
    assert!(res.ok, "{res:?}");
    assert_eq!(res.out, "second");
    let st = &r.mcp_status()[0];
    assert!(st.connected);
    assert_eq!(st.error, None);

    // Restarted while idle. Usually the first call just works; right after a fast restart it
    // can still go out on a pooled connection to the old server, and since such a call may have
    // been received it is not repeated: it fails, and the call after it reconnects.
    srv.stop().await;
    let srv = TestServer::start("third", port).await;
    let first = call(&r, "local", "whoami", json!({})).await;
    let res = if first.ok {
        first
    } else {
        let e = first.error.unwrap();
        assert!(e.starts_with("mcp: local: error sending request"), "{e}");
        call(&r, "local", "whoami", json!({})).await
    };
    assert!(res.ok, "{res:?}");
    assert_eq!(res.out, "third");
    srv.stop().await;
}

#[tokio::test]
async fn server_table_changes() {
    let a = TestServer::start("a", 0).await;
    let b = TestServer::start("b", 0).await;
    let r = runner();
    r.set_mcp_servers(servers(vec![("x", server(a.url())), ("y", server(b.url()))]));
    assert_eq!(call(&r, "x", "whoami", json!({})).await.out, "a");
    assert_eq!(call(&r, "y", "whoami", json!({})).await.out, "b");

    // Unchanged servers keep their session; changed ones get a new one; removed ones are gone.
    r.set_mcp_servers(servers(vec![("x", server(b.url())), ("z", server(a.url()))]));
    let st = r.mcp_status();
    assert_eq!(st.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["x", "z"]);
    assert!(st.iter().all(|s| !s.connected));
    assert_eq!(call(&r, "x", "whoami", json!({})).await.out, "b");
    assert_eq!(call(&r, "z", "whoami", json!({})).await.out, "a");
    assert!(call(&r, "y", "whoami", json!({})).await.error.unwrap().contains("unknown server"));

    r.set_mcp_servers(servers(vec![("x", server(b.url())), ("z", server(a.url()))]));
    assert!(r.mcp_status().iter().all(|s| s.connected), "same specs keep their sessions");
    a.stop().await;
    b.stop().await;
}

/// Sequential tool calls over one session: per-call cost (catches connection-reuse stalls).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_latency_benchmark() {
    const N: u32 = 200;
    let srv = TestServer::start("a", 0).await;
    let r = runner();
    r.set_mcp_servers(servers(vec![("local", server(srv.url()))]));
    assert!(call(&r, "local", "echo", json!({"msg": "warm"})).await.ok);
    let t = Instant::now();
    for _ in 0..N {
        assert!(call(&r, "local", "echo", json!({"msg": "x"})).await.ok);
    }
    let per = t.elapsed() / N;
    println!("mcp tool call: {per:?} per call");
    assert!(per < Duration::from_millis(20), "{per:?} per call: connection reuse stalls?");
    srv.stop().await;
}
