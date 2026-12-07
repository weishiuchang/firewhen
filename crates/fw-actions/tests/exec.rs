//! exec actions: results, stdin, env, cwd, PATH lookup, capping, timeouts and cancellation.

use fw_actions::{ActionRunner, ActionSettings};
use fw_core::action::{ActionResult, ExecSpec, ResolvedAction, Runner};
use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn runner_with(dir: &Path, output_max_bytes: usize, max_concurrent: usize) -> Arc<ActionRunner> {
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    ActionRunner::new(ActionSettings {
        output_max_bytes,
        bin_dir: dir.join("bin"),
        default_cwd: dir.to_path_buf(),
        max_concurrent,
        user_agent: "firewhen-test".into(),
        mcp_idle: ActionSettings::MCP_IDLE,
    })
    .unwrap()
}

fn runner(dir: &Path) -> Arc<ActionRunner> {
    runner_with(dir, 64 * 1024, 16)
}

fn spec(argv: &[&str]) -> ExecSpec {
    ExecSpec {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        timeout: Some(Duration::from_secs(20)),
        ..Default::default()
    }
}

fn exec(argv: &[&str]) -> ResolvedAction {
    ResolvedAction::Exec(spec(argv))
}

fn pid(raw: i32) -> Pid {
    Pid::from_raw(raw).expect("a process id")
}

fn alive(raw: i32) -> bool {
    test_kill_process(pid(raw)).is_ok()
}

/// Wait up to `within` for a process to be gone (reparented zombies take a moment to be reaped).
async fn gone(pid: i32, within: Duration) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    !alive(pid)
}

fn kill(raw: i32) {
    let _ = kill_process(pid(raw), Signal::KILL);
}

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn success_and_json() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());
    let res = r.run(exec(&["echo", "hello"])).await;
    assert!(res.ok, "{res:?}");
    assert_eq!(res.exit, Some(0));
    assert_eq!(res.out, "hello\n");
    assert_eq!(res.json, None);
    assert_eq!(res.error, None);
    assert_eq!(res.out_bytes, 6);
    assert!(!res.out_truncated);
    assert!(res.started_ms > 0);

    let res = r.run(exec(&["printf", r#"{"a": [1, 2]}"#])).await;
    assert_eq!(res.json, Some(serde_json::json!({"a": [1, 2]})));
    let res = r.run(exec(&["echo", "42"])).await;
    assert_eq!(res.json, Some(serde_json::json!(42)));
}

fn script(text: &str) -> ResolvedAction {
    ResolvedAction::Exec(ExecSpec {
        script: Some(text.into()),
        timeout: Some(Duration::from_secs(20)),
        ..Default::default()
    })
}

#[tokio::test]
async fn scripts_run_as_files_through_their_shebang() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());

    // An arbitrary interpreter: cat prints the script file it was handed, as written.
    let res = r.run(script("#!/bin/cat\nliteral {{ text }}\n")).await;
    assert!(res.ok, "{res:?}");
    assert_eq!(res.out, "#!/bin/cat\nliteral {{ text }}\n");

    // stdin, env and cwd are the same as for exec.
    let s = ExecSpec {
        script: Some(
            "#!/bin/sh\nread line\nprintf '%s|%s|%s' \"$WHO\" \"$line\" \"$(pwd -P)\"\n".into(),
        ),
        stdin: Some("from stdin".into()),
        env: vec![("WHO".into(), "env".into())],
        cwd: Some(".".into()),
        timeout: Some(Duration::from_secs(20)),
        ..Default::default()
    };
    let res = r.run(ResolvedAction::Exec(s)).await;
    assert!(res.ok, "{res:?}");
    let canon = std::fs::canonicalize(dir.path()).unwrap();
    assert_eq!(res.out, format!("env|from stdin|{}", canon.display()));

    // The temporary file is removed once the run ends.
    let res = r.run(script("#!/bin/sh\necho \"$0\"\n")).await;
    assert!(res.ok, "{res:?}");
    let path = res.out.trim();
    assert!(path.contains("firewhen-"), "{path}");
    assert!(!Path::new(path).exists(), "temporary script left behind: {path}");
}

#[tokio::test]
async fn failures_and_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());

    let res = r.run(exec(&["sh", "-c", "echo oops >&2; exit 3"])).await;
    assert!(!res.ok);
    assert_eq!(res.exit, Some(3));
    assert_eq!(res.err, "oops\n");
    assert_eq!(res.err_bytes, 5);
    assert_eq!(res.error, None);

    let res = r.run(exec(&["false"])).await;
    assert!(!res.ok);
    assert_eq!(res.exit, Some(1));

    let res = r.run(exec(&["sh", "-c", "kill -9 $$"])).await;
    assert!(!res.ok);
    assert_eq!(res.exit, None);
    assert_eq!(res.error.as_deref(), Some("killed by signal 9"));

    let res = r.run(exec(&["firewhen-no-such-program-xyz"])).await;
    assert!(!res.ok);
    assert!(res.error.as_deref().unwrap().contains("not found on PATH"), "{res:?}");

    let res = r.run(exec(&[])).await;
    assert!(!res.ok);
    assert!(res.error.is_some());

    let res = r.run(exec(&["./missing/script"])).await;
    assert!(!res.ok);
    assert!(res.error.as_deref().unwrap().contains("cannot start"), "{res:?}");

    let mut s = spec(&["true"]);
    s.cwd = Some("no-such-dir".into());
    let res = r.run(ResolvedAction::Exec(s)).await;
    assert!(!res.ok);
    assert!(res.error.as_deref().unwrap().contains("working directory"), "{res:?}");
}

#[tokio::test]
async fn stdin_is_written_then_closed() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());
    let mut s = spec(&["cat"]);
    s.stdin = Some("line one\nline two".into());
    let res = r.run(ResolvedAction::Exec(s)).await;
    assert!(res.ok);
    assert_eq!(res.out, "line one\nline two");

    // No stdin: the program reads end-of-file at once instead of hanging.
    let res = r.run(exec(&["cat"])).await;
    assert!(res.ok);
    assert_eq!(res.out, "");

    // A program that ignores a large input still finishes (EPIPE is not an error).
    let mut s = spec(&["true"]);
    s.stdin = Some("x".repeat(1 << 20));
    let res = r.run(ResolvedAction::Exec(s)).await;
    assert!(res.ok, "{res:?}");
}

#[tokio::test]
async fn env_and_path() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());
    let mut s = spec(&["sh", "-c", "echo \"$FOO|$PATH\""]);
    s.env = vec![("FOO".into(), "bar baz".into())];
    let res = r.run(ResolvedAction::Exec(s)).await;
    let (foo, path) = res.out.trim_end().split_once('|').unwrap();
    assert_eq!(foo, "bar baz");
    let bin = dir.path().join("bin");
    assert!(path.starts_with(&format!("{}:", bin.display())), "{path}");
    // The service's own environment is inherited.
    let res = r.run(exec(&["sh", "-c", "echo $HOME"])).await;
    assert_eq!(res.out.trim_end(), std::env::var("HOME").unwrap());
}

#[tokio::test]
async fn cwd_default_and_relative() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let canon = std::fs::canonicalize(dir.path()).unwrap();

    let res = r.run(exec(&["pwd", "-P"])).await;
    assert_eq!(res.out.trim_end(), canon.display().to_string());

    let mut s = spec(&["pwd", "-P"]);
    s.cwd = Some("sub".into());
    let res = r.run(ResolvedAction::Exec(s)).await;
    assert_eq!(res.out.trim_end(), canon.join("sub").display().to_string());

    let mut s = spec(&["sh", "-c", "echo $PWD"]);
    s.cwd = Some(dir.path().join("sub").display().to_string());
    let res = r.run(ResolvedAction::Exec(s)).await;
    assert_eq!(res.out.trim_end(), dir.path().join("sub").display().to_string());
}

#[tokio::test]
async fn bin_scripts_come_first_on_path() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());
    write_script(&dir.path().join("bin/hello"), "echo from-bin \"$0\" \"$@\"");
    // Shadows the system `ls`.
    write_script(&dir.path().join("bin/ls"), "echo shadowed");
    // Not executable: skipped, so the system `cat` is found.
    std::fs::write(dir.path().join("bin/cat"), "#!/bin/sh\necho wrong\n").unwrap();

    let res = r.run(exec(&["hello", "a b"])).await;
    assert!(res.ok, "{res:?}");
    assert!(res.out.starts_with("from-bin "), "{}", res.out);
    assert!(res.out.trim_end().ends_with(" a b"), "{}", res.out);
    assert_eq!(r.run(exec(&["ls"])).await.out, "shadowed\n");
    let mut s = spec(&["cat"]);
    s.stdin = Some("real cat".into());
    assert_eq!(r.run(ResolvedAction::Exec(s)).await.out, "real cat");
    // A path with `/` is relative to the working directory.
    assert!(r.run(exec(&["bin/hello"])).await.out.starts_with("from-bin"));
    // Scripts added after the runner was built are found too.
    write_script(&dir.path().join("bin/later"), "echo later");
    assert_eq!(r.run(exec(&["later"])).await.out, "later\n");
}

#[tokio::test]
async fn output_is_capped_head_and_tail() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner_with(dir.path(), 1024, 16);
    let res = r.run(exec(&["seq", "1", "20000"])).await;
    let expect_bytes: u64 = (1..=20000u64).map(|n| n.to_string().len() as u64 + 1).sum();
    assert!(res.ok);
    assert!(res.out_truncated);
    assert_eq!(res.out_bytes, expect_bytes);
    assert!(res.out.starts_with("1\n2\n3\n"), "{}", &res.out[..40]);
    assert!(res.out.ends_with("19999\n20000\n"));
    assert!(res.out.contains("bytes omitted"));
    assert!(res.out.len() < 1024 + 64, "{}", res.out.len());
    // Truncated output that looks like JSON is not parsed.
    assert_eq!(res.json, None);

    // stderr is capped separately.
    let res = r.run(exec(&["sh", "-c", "seq 1 5000 >&2; echo ok"])).await;
    assert_eq!(res.out, "ok\n");
    assert!(!res.out_truncated);
    assert!(res.err_truncated);
}

/// Run a timed-out `sh` script that prints its background child's pid once it is set up, and
/// return the result, how long it took and that pid. On a loaded machine the timeout can land
/// before `sh` gets that far (it then dies at once, printing nothing): such attempts test
/// nothing, so they are retried. A printed pid shows the setup before it (such as a trap) ran.
async fn timed_out_after_setup(
    dir: &Path,
    script: &str,
    timeout: Duration,
) -> (ActionResult, Duration, i32) {
    let r = runner(dir);
    for _ in 0..5 {
        let mut s = spec(&["sh", "-c", script]);
        s.timeout = Some(timeout);
        let t = Instant::now();
        let res = r.run(ResolvedAction::Exec(s)).await;
        let took = t.elapsed();
        if let Ok(pid) = res.out.trim().parse() {
            return (res, took, pid);
        }
    }
    panic!("`{script}` never got as far as printing its child's pid in 5 attempts");
}

#[tokio::test]
async fn timeout_terminates_the_group() {
    let dir = tempfile::tempdir().unwrap();
    // `sh` and its child `sleep` both die on the terminate signal.
    let (res, took, grandchild) =
        timed_out_after_setup(dir.path(), "sleep 30 & echo $!; wait", Duration::from_secs(1)).await;
    assert!(!res.ok);
    assert_eq!(res.error.as_deref(), Some("timed out after 1s"));
    assert!(took < Duration::from_millis(2200), "{took:?}");
    assert!(gone(grandchild, Duration::from_secs(3)).await, "grandchild {grandchild} survived");
}

#[tokio::test]
async fn timeout_kills_a_group_that_ignores_terminate() {
    let dir = tempfile::tempdir().unwrap();
    // Ignored signals are inherited, so the grandchild ignores the terminate signal too.
    let script = "trap '' TERM; sleep 30 & echo $!; wait";
    let (res, took, grandchild) =
        timed_out_after_setup(dir.path(), script, Duration::from_secs(1)).await;
    assert!(!res.ok);
    assert!(res.error.as_deref().unwrap().starts_with("timed out"));
    assert!(took >= Duration::from_millis(3000), "kill came before the grace: {took:?}");
    assert!(took < Duration::from_secs(6), "{took:?}");
    assert!(gone(grandchild, Duration::from_secs(3)).await, "grandchild {grandchild} survived");
}

#[tokio::test]
async fn background_child_holding_output_does_not_hang() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());
    let t = Instant::now();
    let res = r.run(exec(&["sh", "-c", "sleep 30 & echo $!"])).await;
    assert!(res.ok, "{res:?}");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    let pid: i32 = res.out.trim().parse().unwrap();
    kill(pid);
    assert!(gone(pid, Duration::from_secs(3)).await);
}

#[tokio::test]
async fn dropping_the_future_kills_the_group() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());
    let pidfile = dir.path().join("pids");
    let script = format!("sleep 30 & echo $$ $! > {}.tmp; mv {0}.tmp {0}; wait", pidfile.display());
    let mut run = Box::pin(r.run(exec(&["sh", "-c", &script])));
    let until = Instant::now() + Duration::from_secs(5);
    let pids = loop {
        tokio::select! {
            res = &mut run => panic!("finished early: {res:?}"),
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        if let Ok(text) = std::fs::read_to_string(&pidfile) {
            break text;
        }
        assert!(Instant::now() < until, "script never wrote its pids");
    };
    // Dropping the running future cancels the action.
    drop(run);
    let pids: Vec<i32> = pids.split_whitespace().map(|p| p.parse().unwrap()).collect();
    assert_eq!(pids.len(), 2);
    for pid in pids {
        let ok = gone(pid, Duration::from_secs(3)).await;
        let ps = std::process::Command::new("ps")
            .args(["-o", "pid,ppid,pgid,stat,command", "-p", &pid.to_string()])
            .output()
            .unwrap();
        assert!(ok, "process {pid} survived the drop:\n{}", String::from_utf8_lossy(&ps.stdout));
    }
}

#[tokio::test]
async fn dropping_the_future_terminates_first_and_kills_after_the_grace() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());
    let pidfile = dir.path().join("pids");
    // Ignored signals are inherited, so the background sleep ignores the terminate signal too.
    let script = format!(
        "trap '' TERM; sleep 30 & echo $$ $! > {}.tmp; mv {0}.tmp {0}; wait",
        pidfile.display()
    );
    let mut run = Box::pin(r.run(exec(&["sh", "-c", &script])));
    let until = Instant::now() + Duration::from_secs(5);
    let pids = loop {
        tokio::select! {
            res = &mut run => panic!("finished early: {res:?}"),
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        if let Ok(text) = std::fs::read_to_string(&pidfile) {
            break text;
        }
        assert!(Instant::now() < until, "script never wrote its pids");
    };
    let t = Instant::now();
    drop(run);
    let pids: Vec<i32> = pids.split_whitespace().map(|p| p.parse().unwrap()).collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    for &pid in &pids {
        assert!(alive(pid), "{pid} was killed before the grace ran out");
    }
    for pid in pids {
        assert!(gone(pid, Duration::from_secs(4)).await, "{pid} survived the grace");
    }
    assert!(t.elapsed() >= Duration::from_secs(2), "{:?}", t.elapsed());
}

#[tokio::test]
async fn concurrency_limit_and_wait_time() {
    let dir = tempfile::tempdir().unwrap();
    let r = runner_with(dir.path(), 1024, 1);
    let (a, b) = tokio::join!(r.run(exec(&["sleep", "0.3"])), r.run(exec(&["sleep", "0.3"])));
    let (first, second) = if a.wait_ms <= b.wait_ms { (a, b) } else { (b, a) };
    assert!(first.wait_ms < 100, "{}", first.wait_ms);
    assert!(second.wait_ms >= 250, "{}", second.wait_ms);
    assert!(second.duration_ms < 1000 && second.duration_ms >= 250, "{}", second.duration_ms);
    assert!(second.started_ms >= first.started_ms + 250);

    r.set_max_concurrent(2);
    let (a, b) = tokio::join!(r.run(exec(&["sleep", "0.3"])), r.run(exec(&["sleep", "0.3"])));
    assert!(a.wait_ms < 100 && b.wait_ms < 100, "{} {}", a.wait_ms, b.wait_ms);
}

/// Per-exec cost of running `true`, against a bare `std::process::Command` spawn + wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_overhead_benchmark() {
    const N: u32 = 200;
    let dir = tempfile::tempdir().unwrap();
    let r = runner(dir.path());
    for _ in 0..10 {
        assert!(r.run(exec(&["true"])).await.ok);
    }
    let t = Instant::now();
    for _ in 0..N {
        assert!(r.run(exec(&["true"])).await.ok);
    }
    let ours = t.elapsed() / N;
    let truebin = fw_actions_test_true_path();
    let t = Instant::now();
    for _ in 0..N {
        assert!(std::process::Command::new(&truebin).status().unwrap().success());
    }
    let bare = t.elapsed() / N;
    println!(
        "exec `true`: {ours:?} per run; bare spawn+wait {bare:?}; overhead {:?}",
        ours.saturating_sub(bare)
    );
}

fn fw_actions_test_true_path() -> String {
    for p in ["/usr/bin/true", "/bin/true"] {
        if Path::new(p).exists() {
            return p.to_string();
        }
    }
    "true".to_string()
}
