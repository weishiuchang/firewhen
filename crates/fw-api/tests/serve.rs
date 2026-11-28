//! Over a real socket: SSE events arrive at once, and a graceful shutdown finishes despite an
//! open `/api/stream` once `StreamShutdown::shutdown` is called.

mod common;

use axum::serve::ListenerExt;
use common::*;
use fw_api::ApiOptions;
use fw_core::control::LiveEvent;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn read_until(conn: &mut TcpStream, buf: &mut Vec<u8>, needle: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(buf).contains(needle) {
        let mut chunk = [0u8; 4096];
        let n = tokio::time::timeout_at(deadline, conn.read(&mut chunk))
            .await
            .unwrap_or_else(|_| {
                panic!("timed out waiting for {needle:?}; got {:?}", String::from_utf8_lossy(buf))
            })
            .unwrap();
        assert!(n > 0, "connection closed before {needle:?}");
        buf.extend_from_slice(&chunk[..n]);
    }
}

#[tokio::test]
async fn graceful_shutdown_with_open_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let a = app_with(ApiOptions { port, allowed_hosts: vec![], token: None }, 16);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown = a.shutdown.clone();
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, a.router)
            .with_graceful_shutdown(async move {
                let _ = stop_rx.await;
                shutdown.shutdown();
            })
            .await
    });

    let mut conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!("GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    conn.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    read_until(&mut conn, &mut buf, "\r\n\r\n").await;
    let head = String::from_utf8_lossy(&buf).to_string();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.to_ascii_lowercase().contains("content-type: text/event-stream"), "{head}");

    a.ctl.tx.send(LiveEvent::ConfigReloaded { errors: 0 }).unwrap();
    read_until(&mut conn, &mut buf, "event: config_reloaded").await;

    stop_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), server).await;
    assert!(result.expect("graceful shutdown finished").unwrap().is_ok());
}
