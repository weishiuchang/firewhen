//! Stream triggers: lines, JSON lines, cut lines, restart backoff, killing the group.

use super::*;
use fw_core::event::WakeKind;
use serde_json::json;
use tokio::time::Instant;

fn line(e: &Event) -> &str {
    e.data["line"].as_str().expect("line")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lines_become_wakes() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(trig(
        "s",
        stream(r#"echo hello; echo '{"a":1}'; echo 42; exec sleep 30"#),
    ))]);
    let a = h.event(ms(3000)).await.expect("line 1");
    assert_eq!((a.kind, line(&a)), (WakeKind::Stream, "hello"));
    assert!(a.data.get("json").is_none(), "no json for a non-JSON line");
    let b = h.event(ms(3000)).await.expect("line 2");
    assert_eq!(b.data["json"], json!({"a": 1}));
    let c = h.event(ms(3000)).await.expect("line 3");
    assert_eq!(c.data["json"], json!(42));
    h.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_find_bin_scripts_and_run_in_the_config_dir() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().canonicalize().unwrap();
    let bin = config.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = bin.join("where-am-i");
    std::fs::write(&script, "#!/bin/sh\npwd -P\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let settings = TriggerSettings {
        command_path: fw_core::util::command_path(&bin),
        command_cwd: config.clone(),
        ..native()
    };
    let mut h = harness_with(settings, StateStore::default());
    let argv = vec!["where-am-i".to_string()];
    h.host.apply(vec![Arc::new(trig("s", WakeSource::Stream { argv, restart: ms(100) }))]);
    let a = h.event(ms(3000)).await.expect("a line from the bin/ script");
    assert_eq!(line(&a), config.to_str().unwrap());
    h.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_lines_are_cut() {
    let mut h = harness();
    h.host.apply(vec![Arc::new(trig(
        "s",
        stream(r"head -c 70000 /dev/zero | tr '\0' x; echo; echo next; exec sleep 30"),
    ))]);
    let a = h.event(ms(3000)).await.expect("long line");
    assert_eq!(line(&a).len(), crate::stream::MAX_LINE);
    assert!(line(&a).bytes().all(|b| b == b'x'));
    let b = h.event(ms(3000)).await.expect("next line");
    assert_eq!(line(&b), "next");
    h.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restarts_with_doubling_backoff() {
    let mut h = harness();
    let t = trig(
        "s",
        WakeSource::Stream {
            argv: vec!["sh".into(), "-c".into(), "echo up".into()],
            restart: ms(150),
        },
    );
    h.host.apply(vec![Arc::new(t)]);
    let mut at = Vec::new();
    for _ in 0..4 {
        h.event(ms(3000)).await.expect("line after (re)start");
        at.push(Instant::now());
    }
    let gaps: Vec<u128> = at.windows(2).map(|w| (w[1] - w[0]).as_millis()).collect();
    assert!(gaps[0] >= 140, "first restart after the base delay: {gaps:?}");
    assert!(gaps[1] * 10 > gaps[0] * 15 && gaps[2] * 10 > gaps[1] * 15, "delays double: {gaps:?}");
    let err = wait_error(&h).await;
    assert!(err.contains("exited with code 0") && err.contains("restarting in"), "{err}");
    h.host.shutdown().await;
}

async fn wait_error(h: &H) -> String {
    let deadline = Instant::now() + ms(3000);
    loop {
        if let Some(err) = h.status_of("s").error {
            return err;
        }
        assert!(Instant::now() < deadline, "no error reported");
        tokio::time::sleep(ms(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_error_shows_stderr() {
    let h = harness();
    let t = trig(
        "s",
        WakeSource::Stream {
            argv: vec!["sh".into(), "-c".into(), "echo oops >&2; exit 3".into()],
            restart: ms(10_000),
        },
    );
    h.host.apply(vec![Arc::new(t)]);
    let err = wait_error(&h).await;
    assert!(err.contains("exited with code 3") && err.contains("oops"), "{err}");
    h.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_program_is_reported() {
    let h = harness();
    let t = trig(
        "s",
        WakeSource::Stream { argv: vec!["/nonexistent/firewhen-test".into()], restart: ms(10_000) },
    );
    h.host.apply(vec![Arc::new(t)]);
    tokio::time::sleep(ms(200)).await;
    let err = h.status_of("s").error.expect("spawn error");
    assert!(err.contains("cannot start"), "{err}");
    assert!(h.status_of("s").running, "the trigger keeps running and retries");
    h.host.shutdown().await;
}

/// A grandchild in the stream's process group (`sleep` started by `sh`).
async fn start_with_grandchild(h: &mut H) -> i32 {
    h.host.apply(vec![Arc::new(trig("s", stream("sleep 30 & echo $!; wait")))]);
    let e = h.event(ms(3000)).await.expect("pid line");
    let pid: i32 = line(&e).trim().parse().expect("pid");
    assert!(alive(pid));
    pid
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_the_trigger_kills_the_group() {
    let mut h = harness();
    let pid = start_with_grandchild(&mut h).await;
    h.host.apply(vec![]);
    assert!(wait_dead(pid).await, "grandchild {pid} survived removal");
    assert!(h.host.status().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_kills_the_group() {
    let mut h = harness();
    let pid = start_with_grandchild(&mut h).await;
    h.host.shutdown().await;
    assert!(wait_dead(pid).await, "grandchild {pid} survived shutdown");
    // Nothing restarts after shutdown.
    h.host.apply(vec![Arc::new(trig("s", stream("echo again; exec sleep 30")))]);
    assert!(h.events_for(ms(300)).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_host_kills_the_group() {
    let mut h = harness();
    let pid = start_with_grandchild(&mut h).await;
    let H { host, .. } = h;
    drop(host);
    assert!(wait_dead(pid).await, "grandchild {pid} survived dropping the host");
}
