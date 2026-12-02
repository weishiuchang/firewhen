//! MCP over the streamable HTTP endpoint with raw JSON-RPC: initialize, tools/list, tools/call.

mod common;

use axum::Router;
use axum::body::Body;
use common::*;
use fw_core::control::Kind;
use http::Response;
use serde_json::{Value, json};

struct Client<'a> {
    router: &'a Router,
    session: Option<String>,
    version: String,
    next_id: i64,
}

impl<'a> Client<'a> {
    fn new(router: &'a Router) -> Self {
        Client { router, session: None, version: "2025-06-18".into(), next_id: 1 }
    }

    async fn post(&self, msg: &Value) -> Response<Body> {
        let mut b = req("POST", "/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some(s) = &self.session {
            b = b.header("mcp-session-id", s).header("mcp-protocol-version", &self.version);
        }
        send(self.router, b.body(Body::from(msg.to_string())).unwrap()).await
    }

    /// Send a request and return its JSON-RPC response (from an SSE or JSON body).
    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let r = self
            .post(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        assert_eq!(r.status(), 200, "{method}");
        if self.session.is_none()
            && let Some(s) = r.headers().get("mcp-session-id")
        {
            self.session = Some(s.to_str().unwrap().to_string());
        }
        let ctype = r.headers()["content-type"].to_str().unwrap().to_string();
        if ctype.starts_with("application/json") {
            return json_of(r).await;
        }
        assert!(ctype.starts_with("text/event-stream"), "{ctype}");
        let mut sse = SseReader::new(r);
        loop {
            let m = sse.next().await.expect("stream ended before the response");
            let v: Value = serde_json::from_str(&m.data).unwrap();
            if v["id"] == id {
                return v;
            }
        }
    }

    async fn call(&mut self, tool: &str, args: Value) -> Value {
        let v = self.request("tools/call", json!({"name": tool, "arguments": args})).await;
        assert!(v["error"].is_null(), "{v}");
        v["result"].clone()
    }
}

/// The JSON a tool returned: structured content, or the text block for legacy peers.
fn payload(result: &Value) -> Value {
    if !result["structuredContent"].is_null() {
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, result["structuredContent"], "text and structured content agree");
        return result["structuredContent"].clone();
    }
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

async fn connected(router: &Router) -> Client<'_> {
    let mut c = Client::new(router);
    let init = c
        .request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}),
        )
        .await;
    let result = &init["result"];
    assert_eq!(result["serverInfo"]["name"], "firewhen");
    assert_eq!(result["serverInfo"]["version"], fw_core::VERSION);
    let instructions = result["instructions"].as_str().unwrap();
    assert!(instructions.contains("`firewhen` skill"));
    assert!(instructions.contains("triggers/<name>.yaml"));
    assert!(result["capabilities"]["tools"].is_object());
    c.version = result["protocolVersion"].as_str().unwrap().to_string();
    assert!(c.session.is_some(), "stateful session");
    let r = c.post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;
    assert_eq!(r.status(), 202);
    c
}

#[tokio::test]
async fn initialize_and_list_tools() {
    let a = app();
    let mut c = connected(&a.router).await;
    let v = c.request("tools/list", json!({})).await;
    let tools = v["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["delete", "emit", "get", "list", "put", "runs", "settings", "test"]);
    for t in tools {
        assert!(t["description"].as_str().unwrap().len() > 30, "{t}");
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
    }
    let put = tools.iter().find(|t| t["name"] == "put").unwrap();
    let mut required: Vec<&str> = put["inputSchema"]["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap())
        .collect();
    required.sort();
    assert_eq!(required, ["kind", "name", "yaml"]);
    assert!(put["inputSchema"]["properties"]["if_match"].is_object());
    let runs = tools.iter().find(|t| t["name"] == "runs").unwrap();
    assert!(runs["inputSchema"].get("required").is_none_or(|r| r.as_array().unwrap().is_empty()));

    // A request without a session is refused.
    let mut fresh = Client::new(&a.router);
    fresh.session = Some("no-such-session".into());
    let r = fresh.post(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await;
    assert!(r.status().is_client_error(), "{}", r.status());
}

#[tokio::test]
async fn tool_calls() {
    let a = app();
    let mut c = connected(&a.router).await;

    let r = c.call("list", json!({})).await;
    assert_eq!(r["isError"], false);
    let listing = payload(&r);
    assert_eq!(listing["triggers"][0]["name"], "tick");

    let r = c.call("get", json!({"kind": "rule", "name": "notify"})).await;
    let file = payload(&r);
    assert_eq!(file["text"], "on: tick\ndo:\n  - exec: [true]\n");
    let hash = file["info"]["hash"].as_str().unwrap().to_string();

    let r = c.call("get", json!({"kind": "rule", "name": "ghost"})).await;
    assert_eq!(r["isError"], true);
    assert!(payload(&r)["error"].as_str().unwrap().contains("not found"));

    // put: conditional update, conflict, invalid, create (plural kind accepted).
    let r = c.call("put", json!({"kind": "rule", "name": "notify", "yaml": "on: warn\ndo: []\n", "if_match": hash})).await;
    let out = payload(&r);
    assert_eq!(out["created"], false);
    assert_eq!(out["warnings"][0], "unknown trigger `nope`");
    let r = c.call("put", json!({"kind": "rule", "name": "notify", "yaml": "on: x\n", "if_match": format!("\"{hash}\"")})).await;
    assert_eq!(r["isError"], true);
    let err = payload(&r);
    assert_eq!(err["current_hash"].as_str(), a.ctl.hash_of(Kind::Rule, "notify").as_deref());
    let r = c.call("put", json!({"kind": "trigger", "name": "t2", "yaml": "bad: 1\n"})).await;
    assert_eq!(r["isError"], true);
    assert_eq!(payload(&r)["errors"][0], "line 1: unknown field `bad`");
    let r = c.call("put", json!({"kind": "triggers", "name": "t2", "yaml": "every: 5m\n"})).await;
    assert_eq!(payload(&r)["created"], true);
    assert!(a.ctl.hash_of(Kind::Trigger, "t2").is_some());

    // Bad arguments are a tool error, not a protocol error.
    let r = c.call("get", json!({"kind": "thing", "name": "x"})).await;
    assert_eq!(r["isError"], true);

    let r = c.call("delete", json!({"kind": "trigger", "name": "t2"})).await;
    assert_eq!(payload(&r), json!({"deleted": true}));
    assert!(a.ctl.hash_of(Kind::Trigger, "t2").is_none());

    let r = c.call("test", json!({"rule": "notify"})).await;
    let report = payload(&r);
    assert_eq!(report["executed"], false);
    let r = c.call("test", json!({"rule": "notify", "event": {"data": 1}, "execute": true})).await;
    assert_eq!(payload(&r)["run_id"], 7);
    assert_eq!(a.ctl.tested.lock().unwrap()[1].1, Some(json!({"data": 1})));

    let r = c.call("emit", json!({"trigger": "tick"})).await;
    assert_eq!(payload(&r)["event_id"], 99);
    c.call("emit", json!({"trigger": "tick", "payload": {"line": "x"}, "wait": "2s"})).await;
    let r = c.call("emit", json!({"trigger": "tick", "wait": "9m"})).await;
    assert_eq!(r["isError"], true, "{r}");
    let emitted = a.ctl.emitted.lock().unwrap().clone();
    assert_eq!(
        emitted,
        vec![
            ("tick".to_string(), json!({}), None),
            ("tick".to_string(), json!({"line": "x"}), Some(std::time::Duration::from_secs(2))),
        ]
    );

    // runs: list (array result), detail, stats, missing.
    let r = c
        .call("runs", json!({"rule": "notify", "status": "failed", "since_ms": 5, "limit": 9999}))
        .await;
    assert_eq!(payload(&r)[0]["id"], 1);
    let q = a.hist.runs_q.lock().unwrap().clone().unwrap();
    assert_eq!(
        (q.rule.as_deref(), q.status, q.since_ms, q.limit),
        (Some("notify"), Some(fw_core::history::RunStatus::Failed), Some(5), Some(500))
    );
    let r = c.call("runs", json!({"id": 42})).await;
    assert_eq!(payload(&r)["run"]["id"], 42);
    let r = c.call("runs", json!({"id": 43})).await;
    assert_eq!(r["isError"], true);
    let r = c.call("runs", json!({"stats": true, "since_ms": 100})).await;
    assert_eq!(payload(&r)[0]["key"], "notify");
    assert_eq!(a.hist.stats_q.lock().unwrap().clone().unwrap().since_ms, Some(100));
    let r = c.call("runs", json!({"id": 500})).await;
    assert_eq!(payload(&r)["error"], "store: disk on fire");

    // settings: no arguments reads the status; arguments change it.
    let r = c.call("settings", json!({})).await;
    assert_eq!(
        (payload(&r)["web"].clone(), payload(&r)["paused"].clone()),
        (json!(true), json!(false))
    );
    let r = c.call("settings", json!({"web": false, "paused": true})).await;
    assert_eq!(
        (payload(&r)["web"].clone(), payload(&r)["paused"].clone()),
        (json!(false), json!(true))
    );
    assert!(!a.ctl.web.load(std::sync::atomic::Ordering::Relaxed));
    let r = c.call("settings", json!({"history_max_bytes": "1KB"})).await;
    assert_eq!(r["isError"], true);
    // failures: a trigger name sets it, "" clears it.
    let r = c.call("settings", json!({"failures": "run_failed"})).await;
    assert_eq!(payload(&r)["failures"], "run_failed");
    let r = c.call("settings", json!({"failures": " "})).await;
    assert_eq!(payload(&r)["failures"], Value::Null);
}

#[tokio::test]
async fn shutdown_ends_streams_and_sessions() {
    let a = app();
    let mut c = connected(&a.router).await;
    c.call("list", json!({})).await;
    // The standalone GET stream for server-to-client messages stays open until shutdown.
    let get = req("GET", "/mcp")
        .header("accept", "text/event-stream")
        .header("mcp-session-id", c.session.clone().unwrap())
        .header("mcp-protocol-version", &c.version)
        .body(Body::empty())
        .unwrap();
    let r = send(&a.router, get).await;
    assert_eq!(r.status(), 200);
    let mut stream = SseReader::new(r);
    a.shutdown.shutdown();
    assert!(stream.next().await.is_none(), "GET stream ends on shutdown");
    let r = c.post(&json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list"})).await;
    assert!(r.status().is_server_error() || r.status().is_client_error(), "{}", r.status());
}
