//! http actions against a local axum server: status, JSON, ETag/304, capping, timeouts.

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{any, get};
use axum::serve::ListenerExt;
use fw_actions::{ActionRunner, ActionSettings};
use fw_core::action::{HttpSpec, ResolvedAction, Runner};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Hits {
    etag_full: AtomicUsize,
    etag_304: AtomicUsize,
}

async fn serve() -> (String, Arc<Hits>) {
    let hits = Arc::new(Hits::default());
    let app = Router::new()
        .route("/text", get(|| async { "hello" }))
        .route(
            "/json",
            get(|| async { ([(header::CONTENT_TYPE, "application/json")], r#"{"n": 7}"#) }),
        )
        .route(
            "/json-untyped",
            get(|| async { ([(header::CONTENT_TYPE, "text/plain")], "[1, 2]") }),
        )
        .route(
            "/problem",
            get(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "application/problem+json; charset=utf-8")],
                    r#"{"title": "bad"}"#,
                )
            }),
        )
        .route(
            "/status/{code}",
            get(|Path(code): Path<u16>| async move { (StatusCode::from_u16(code).unwrap(), "s") }),
        )
        .route(
            "/echo",
            any(|method: Method, headers: HeaderMap, body: Bytes| async move {
                let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
                axum::Json(serde_json::json!({
                    "method": method.as_str(),
                    "x_test": h("x-test"),
                    "content_type": h("content-type"),
                    "user_agent": h("user-agent"),
                    "body": String::from_utf8_lossy(&body),
                }))
            }),
        )
        .route(
            "/etag",
            get(|State(hits): State<Arc<Hits>>, headers: HeaderMap| async move {
                if headers.get(header::IF_NONE_MATCH).is_some_and(|v| v == "\"v1\"") {
                    hits.etag_304.fetch_add(1, Ordering::SeqCst);
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                hits.etag_full.fetch_add(1, Ordering::SeqCst);
                (
                    [(header::ETAG, "\"v1\""), (header::CONTENT_TYPE, "application/json")],
                    "{\"v\":1}",
                )
                    .into_response()
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                "late"
            }),
        )
        .route("/big", get(|| async { "x".repeat(10_000) }))
        .route(
            "/redirect/{n}",
            get(|Path(n): Path<u32>| async move {
                if n == 0 {
                    return "landed".into_response();
                }
                let to = format!("/redirect/{}", n - 1);
                (StatusCode::FOUND, [(header::LOCATION, to)]).into_response()
            }),
        )
        .with_state(hits.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), hits)
}

fn runner(output_max_bytes: usize) -> Arc<ActionRunner> {
    let dir = std::env::temp_dir();
    ActionRunner::new(ActionSettings {
        output_max_bytes,
        bin_dir: dir.join("firewhen-test-no-bin"),
        default_cwd: dir,
        max_concurrent: 16,
        user_agent: "firewhen-test/1".into(),
        mcp_idle: ActionSettings::MCP_IDLE,
    })
    .unwrap()
}

fn get_spec(url: String) -> HttpSpec {
    HttpSpec {
        method: "GET".into(),
        url,
        timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    }
}

#[tokio::test]
async fn status_body_and_json() {
    let (base, _) = serve().await;
    let r = runner(64 * 1024);

    let res = r.run(ResolvedAction::Http(get_spec(format!("{base}/text")))).await;
    assert!(res.ok, "{res:?}");
    assert_eq!(res.status, Some(200));
    assert_eq!(res.out, "hello");
    assert_eq!(res.json, None);
    assert_eq!(res.exit, None);
    assert_eq!(res.out_bytes, 5);

    let res = r.run(ResolvedAction::Http(get_spec(format!("{base}/json")))).await;
    assert_eq!(res.json, Some(serde_json::json!({"n": 7})));
    let res = r.run(ResolvedAction::Http(get_spec(format!("{base}/json-untyped")))).await;
    assert_eq!(res.json, Some(serde_json::json!([1, 2])));

    let res = r.run(ResolvedAction::Http(get_spec(format!("{base}/problem")))).await;
    assert!(!res.ok);
    assert_eq!(res.status, Some(400));
    assert_eq!(res.json, Some(serde_json::json!({"title": "bad"})));
    assert_eq!(res.error, None);

    for (code, ok) in [(204, true), (302, true), (404, false), (503, false)] {
        let mut s = get_spec(format!("{base}/status/{code}"));
        s.method = String::new(); // empty means GET
        let res = r.run(ResolvedAction::Http(s)).await;
        assert_eq!(res.status, Some(code), "{res:?}");
        assert_eq!(res.ok, ok, "{code}");
    }
}

#[tokio::test]
async fn method_headers_and_body() {
    let (base, _) = serve().await;
    let r = runner(64 * 1024);
    let res = r
        .run(ResolvedAction::Http(HttpSpec {
            method: "post".into(),
            url: format!("{base}/echo"),
            headers: vec![
                ("X-Test".into(), "yes".into()),
                ("Content-Type".into(), "application/json".into()),
            ],
            body: Some(r#"{"k":"v"}"#.into()),
            conditional: false,
            timeout: Some(Duration::from_secs(5)),
        }))
        .await;
    assert!(res.ok, "{res:?}");
    let j = res.json.unwrap();
    assert_eq!(j["method"], "POST");
    assert_eq!(j["x_test"], "yes");
    assert_eq!(j["content_type"], "application/json");
    assert_eq!(j["user_agent"], "firewhen-test/1");
    assert_eq!(j["body"], r#"{"k":"v"}"#);

    let mut bad = get_spec(format!("{base}/echo"));
    bad.headers = vec![("bad header".into(), "v".into())];
    let res = r.run(ResolvedAction::Http(bad)).await;
    assert!(!res.ok);
    assert!(res.error.unwrap().contains("invalid header name"));
    let mut bad = get_spec(format!("{base}/echo"));
    bad.method = "GE T".into();
    assert!(r.run(ResolvedAction::Http(bad)).await.error.unwrap().contains("invalid method"));
}

#[tokio::test]
async fn conditional_get_uses_the_remembered_etag() {
    let (base, hits) = serve().await;
    let r = runner(64 * 1024);
    let mut s = get_spec(format!("{base}/etag"));
    s.conditional = true;

    let first = r.run(ResolvedAction::Http(s.clone())).await;
    assert_eq!(first.status, Some(200));
    assert_eq!(first.out, "{\"v\":1}");

    let second = r.run(ResolvedAction::Http(s.clone())).await;
    assert!(second.ok, "{second:?}");
    assert_eq!(second.status, Some(304));
    assert_eq!(second.out, "{\"v\":1}", "a 304 returns the remembered body");
    assert_eq!(second.json, Some(serde_json::json!({"v": 1})));
    assert_eq!(hits.etag_full.load(Ordering::SeqCst), 1);
    assert_eq!(hits.etag_304.load(Ordering::SeqCst), 1);

    // Not conditional: no If-None-Match, full response.
    let mut plain = s.clone();
    plain.conditional = false;
    let third = r.run(ResolvedAction::Http(plain)).await;
    assert_eq!(third.status, Some(200));
    assert_eq!(hits.etag_full.load(Ordering::SeqCst), 2);

    // Conditional only applies to GET.
    let mut post = s.clone();
    post.method = "POST".into();
    let fourth = r.run(ResolvedAction::Http(post)).await;
    assert_eq!(fourth.status, Some(405));
}

#[tokio::test]
async fn body_is_capped() {
    let (base, _) = serve().await;
    let r = runner(1000);
    let res = r.run(ResolvedAction::Http(get_spec(format!("{base}/big")))).await;
    assert!(res.ok);
    assert!(res.out_truncated);
    assert_eq!(res.out_bytes, 10_000);
    assert!(res.out.starts_with(&"x".repeat(500)));
    assert!(res.out.ends_with(&"x".repeat(500)));
    assert!(res.out.contains("[9000 bytes omitted]"));
}

#[tokio::test]
async fn timeout_and_connection_errors() {
    let (base, _) = serve().await;
    let r = runner(64 * 1024);
    let mut s = get_spec(format!("{base}/slow"));
    s.timeout = Some(Duration::from_millis(300));
    let t = Instant::now();
    let res = r.run(ResolvedAction::Http(s)).await;
    assert!(!res.ok);
    assert_eq!(res.error.as_deref(), Some("timed out after 300ms"));
    assert!(t.elapsed() < Duration::from_secs(2));

    // A port nothing listens on.
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let res = r.run(ResolvedAction::Http(get_spec(format!("http://127.0.0.1:{port}/")))).await;
    assert!(!res.ok);
    assert_eq!(res.status, None);
    assert!(res.error.as_deref().unwrap().starts_with("http: "), "{res:?}");

    let res = r.run(ResolvedAction::Http(get_spec("not a url".into()))).await;
    assert!(!res.ok);
    assert!(res.error.is_some());
}

/// The TLS stack builds (ring provider + OS trust store) without a network round trip.
#[test]
fn tls_client_builds() {
    fw_actions::install_crypto_provider();
    fw_actions::install_crypto_provider();
    let _ = runner(1024);
}

/// Sequential GETs over one pooled connection: per-request cost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_latency_benchmark() {
    const N: u32 = 500;
    let (base, _) = serve().await;
    let r = runner(64 * 1024);
    let spec = get_spec(format!("{base}/json"));
    assert!(r.run(ResolvedAction::Http(spec.clone())).await.ok);
    let t = Instant::now();
    for _ in 0..N {
        assert!(r.run(ResolvedAction::Http(spec.clone())).await.ok);
    }
    let per = t.elapsed() / N;
    println!("http GET: {per:?} per request");
    assert!(per < Duration::from_millis(20), "{per:?} per request");
}

#[tokio::test]
async fn redirects_are_followed_up_to_ten() {
    let (base, _) = serve().await;
    let r = runner(64 * 1024);
    let res = r.run(ResolvedAction::Http(get_spec(format!("{base}/redirect/10")))).await;
    assert!(res.ok, "{res:?}");
    assert_eq!(res.out, "landed");
    let res = r.run(ResolvedAction::Http(get_spec(format!("{base}/redirect/11")))).await;
    assert!(!res.ok);
    assert!(res.error.as_deref().unwrap().contains("too many redirects"), "{res:?}");
}
