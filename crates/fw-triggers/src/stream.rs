//! Stream wake source: a long-running command, one wake per stdout line (SPEC.md §4.2.3).

use crate::clock::WallClock;
use crate::task::CellRef;
use futures::StreamExt;
use fw_core::event::{Wake, WakeKind};
use parking_lot::Mutex;
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Map, Value};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::bytes::BytesMut;
use tokio_util::codec::{Decoder, FramedRead};

/// Lines longer than this are cut (SPEC.md §4.2.3).
pub(crate) const MAX_LINE: usize = 64 * 1024;
/// Restart delays double up to this.
pub(crate) const MAX_RESTART: Duration = Duration::from_secs(300);
/// Uptime after which the restart delay resets to its base.
pub(crate) const RESET_AFTER: Duration = Duration::from_secs(60);
/// Bytes of stderr kept for the status error.
const STDERR_TAIL: usize = 1024;

/// Splits on `\n` (dropping a trailing `\r`); a line longer than `max` bytes is delivered cut to
/// `max` (at a UTF-8 boundary) and the rest of it is discarded.
#[derive(Debug)]
pub(crate) struct CutLines {
    max: usize,
    scanned: usize,
    discarding: bool,
}

impl CutLines {
    pub fn new(max: usize) -> Self {
        CutLines { max, scanned: 0, discarding: false }
    }
}

/// A complete line: over `max` it is cut at a UTF-8 boundary, else a trailing `\r` is dropped.
fn text(mut b: &[u8], max: usize) -> String {
    if b.len() > max {
        let mut cut = max;
        while cut > 0 && max - cut < 3 && (b[cut] & 0xC0) == 0x80 {
            cut -= 1;
        }
        b = &b[..cut];
    } else if let [rest @ .., b'\r'] = b {
        b = rest;
    }
    String::from_utf8_lossy(b).into_owned()
}

impl Decoder for CutLines {
    type Item = String;
    type Error = std::io::Error;

    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<String>, Self::Error> {
        loop {
            if let Some(i) = buf[self.scanned..].iter().position(|&b| b == b'\n') {
                let end = self.scanned + i;
                let line = buf.split_to(end + 1);
                self.scanned = 0;
                if std::mem::take(&mut self.discarding) {
                    continue;
                }
                return Ok(Some(text(&line[..end], self.max)));
            }
            if self.discarding {
                buf.clear();
                self.scanned = 0;
                return Ok(None);
            }
            if buf.len() > self.max {
                // No newline yet and already too long: deliver the cut part, drop the rest of
                // the line as it arrives.
                let line = text(&buf.split(), self.max);
                self.discarding = true;
                self.scanned = 0;
                return Ok(Some(line));
            }
            self.scanned = buf.len();
            return Ok(None);
        }
    }

    fn decode_eof(&mut self, buf: &mut BytesMut) -> Result<Option<String>, Self::Error> {
        if let Some(line) = self.decode(buf)? {
            return Ok(Some(line));
        }
        self.scanned = 0;
        if buf.is_empty() || std::mem::take(&mut self.discarding) {
            buf.clear();
            return Ok(None);
        }
        let rest = buf.split();
        Ok(Some(text(&rest, self.max)))
    }
}

/// Kills the whole process group when dropped (the trigger stopped or changed).
struct Group(Option<Pid>);

impl Group {
    fn kill(&mut self) {
        if let Some(group) = self.0.take() {
            // A group that no longer exists (ESRCH) is fine.
            let _ = kill_process_group(group, Signal::KILL);
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

struct Proc {
    // Field order: the group is killed before the child handle is dropped.
    group: Group,
    child: Child,
    lines: FramedRead<ChildStdout, CutLines>,
    eof: bool,
    read_error: Option<String>,
    started: Instant,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_task: JoinHandle<()>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.stderr_task.abort();
    }
}

enum State {
    Waiting(Instant),
    Running(Box<Proc>),
}

pub(crate) struct StreamSource {
    argv: Vec<String>,
    path: std::ffi::OsString,
    cwd: std::path::PathBuf,
    base: Duration,
    delay: Duration,
    state: State,
    clock: Arc<dyn WallClock>,
    cell: CellRef,
}

async fn keep_tail(mut err: ChildStderr, tail: Arc<Mutex<Vec<u8>>>) {
    let mut buf = [0u8; 4096];
    while let Ok(n) = err.read(&mut buf).await {
        if n == 0 {
            break;
        }
        let mut t = tail.lock();
        t.extend_from_slice(&buf[..n]);
        if t.len() > STDERR_TAIL {
            let cut = t.len() - STDERR_TAIL;
            t.drain(..cut);
        }
    }
}

fn describe_exit(status: &std::io::Result<ExitStatus>) -> String {
    use std::os::unix::process::ExitStatusExt;
    match status {
        Ok(s) => match (s.code(), s.signal()) {
            (Some(c), _) => format!("exited with code {c}"),
            (None, Some(sig)) => format!("killed by signal {sig}"),
            _ => "exited".into(),
        },
        Err(e) => format!("wait failed: {e}"),
    }
}

impl StreamSource {
    pub fn new(
        argv: Vec<String>,
        restart: Duration,
        settings: &crate::TriggerSettings,
        clock: Arc<dyn WallClock>,
        cell: CellRef,
    ) -> Self {
        StreamSource {
            argv,
            path: settings.command_path.clone(),
            cwd: settings.command_cwd.clone(),
            base: restart,
            delay: restart,
            state: State::Waiting(Instant::now()),
            clock,
            cell,
        }
    }

    /// The delay before the next restart; doubles each time, reset after a long enough run.
    fn backoff(&mut self, uptime: Duration) -> Duration {
        if uptime >= RESET_AFTER {
            self.delay = self.base;
        }
        let d = self.delay;
        self.delay = (d * 2).min(MAX_RESTART).max(self.base);
        d
    }

    fn spawn(&mut self) -> State {
        let Some((prog, args)) = self.argv.split_first() else {
            self.cell.lock().source_error = Some("stream: empty command".into());
            return State::Waiting(Instant::now() + Duration::from_secs(86_400 * 365));
        };
        // With PATH set on the command, the program is looked up on it (bin/ first), as for
        // exec steps.
        let mut cmd = Command::new(prog);
        cmd.args(args)
            .env("PATH", &self.path)
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        match cmd.spawn() {
            Ok(mut child) => {
                let group = Group(child.id().and_then(|id| Pid::from_raw(id as i32)));
                let stdout = child.stdout.take().expect("stdout is piped");
                let stderr = Arc::new(Mutex::new(Vec::new()));
                let stderr_task = match child.stderr.take() {
                    Some(e) => tokio::spawn(keep_tail(e, Arc::clone(&stderr))),
                    None => tokio::spawn(async {}),
                };
                tracing::debug!(argv = ?self.argv, pid = ?child.id(), "stream started");
                State::Running(Box::new(Proc {
                    group,
                    child,
                    lines: FramedRead::new(stdout, CutLines::new(MAX_LINE)),
                    eof: false,
                    read_error: None,
                    started: Instant::now(),
                    stderr,
                    stderr_task,
                }))
            }
            Err(e) => {
                let msg = format!("stream: cannot start `{prog}`: {e}");
                let d = self.backoff(Duration::ZERO);
                self.cell.lock().source_error =
                    Some(format!("{msg}; retrying in {}", fw_core::util::format_duration(d)));
                State::Waiting(Instant::now() + d)
            }
        }
    }

    fn wake(&self, line: String) -> Wake {
        let mut data = Map::with_capacity(2);
        let json = fw_core::event::line_json(&line);
        data.insert("line".into(), Value::String(line));
        if let Some(j) = json {
            data.insert("json".into(), j);
        }
        self.cell.lock().source_error = None;
        let at_ms = self.clock.now_ms();
        Wake { kind: WakeKind::Stream, at_ms, data: Value::Object(data), depth: 0 }
    }

    /// Cancel-safe: the process and its partial line survive a dropped call.
    pub async fn next(&mut self) -> Wake {
        loop {
            match &mut self.state {
                State::Waiting(at) => {
                    tokio::time::sleep_until(*at).await;
                    self.state = self.spawn();
                }
                State::Running(p) if !p.eof => match p.lines.next().await {
                    Some(Ok(line)) => return self.wake(line),
                    Some(Err(e)) => {
                        p.read_error = Some(e.to_string());
                        p.eof = true;
                    }
                    None => p.eof = true,
                },
                State::Running(p) => {
                    let status = p.child.wait().await;
                    // Leftover children may hold stderr open: kill them, then read the tail.
                    p.group.kill();
                    let _ =
                        tokio::time::timeout(Duration::from_millis(200), &mut p.stderr_task).await;
                    let uptime = p.started.elapsed();
                    let tail = String::from_utf8_lossy(&p.stderr.lock()).trim().to_string();
                    let mut msg = format!("stream {}", describe_exit(&status));
                    if let Some(e) = p.read_error.take() {
                        msg.push_str(&format!(" (read error: {e})"));
                    }
                    if !tail.is_empty() {
                        msg.push_str(&format!("; stderr: {tail}"));
                    }
                    let d = self.backoff(uptime);
                    msg.push_str(&format!("; restarting in {}", fw_core::util::format_duration(d)));
                    tracing::info!(argv = ?self.argv, "{msg}");
                    self.cell.lock().source_error = Some(msg);
                    self.state = State::Waiting(Instant::now() + d);
                }
            }
        }
    }
}
