//! `exec`: run a program in its own process group (SPEC.md §6.1).

use crate::capture::{Capture, parse_json};
use fw_core::action::{ActionResult, ExecSpec};
use fw_core::compiled::defaults::STEP_TIMEOUT;
use fw_core::util::format_duration;
use rustix::process::{Pid, Signal, kill_process_group};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempPath;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep_until, timeout_at};

/// After a timeout's terminate signal, how long the group gets before it is killed.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// After the program exits, how long to keep reading output that a leftover background process
/// still holds open. Normal programs close their output on exit, so this is rarely waited for.
const EOF_GRACE: Duration = Duration::from_millis(500);
const READ_CHUNK: usize = 16 * 1024;

pub(crate) struct ExecEnv {
    pub default_cwd: PathBuf,
    /// `bin_dir` followed by the inherited PATH.
    pub path: OsString,
    pub output_max_bytes: usize,
}

impl ExecEnv {
    pub fn new(bin_dir: &Path, default_cwd: PathBuf, output_max_bytes: usize) -> Self {
        ExecEnv { default_cwd, path: fw_core::util::command_path(bin_dir), output_max_bytes }
    }
}

/// The running program. Dropped while armed (the action's future was dropped mid-run: a
/// cancelled, replaced, paused or timed-out run), it stops the process group softly, as a step
/// timeout does: the terminate signal at once, the kill once the program exits or `KILL_GRACE`
/// passes, from a background task that also reaps the program, so no zombie is left behind
/// (tokio's own reaping of dropped children is best-effort). If that task is dropped (the
/// runtime shuts down) the kill is sent then; with no runtime at all, at once.
struct Running {
    child: Option<Child>,
    /// The program's process group (`process_group(0)` at spawn: the program's pid).
    group: Pid,
    armed: bool,
}

impl Running {
    fn child(&mut self) -> &mut Child {
        self.child.as_mut().expect("child is present until drop")
    }

    /// Signal the whole group; a group that is already gone (ESRCH) is fine.
    fn signal(&self, sig: Signal) {
        let _ = kill_process_group(self.group, sig);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            self.signal(Signal::KILL);
            return;
        };
        self.signal(Signal::TERM);
        let child = self.child.take();
        let group = GroupKill(self.group);
        rt.spawn(async move {
            let Some(mut child) = child else { return };
            let exited = tokio::time::timeout(KILL_GRACE, child.wait()).await.is_ok();
            // Whatever is left of the group (children of the program) goes now.
            drop(group);
            if !exited {
                let _ = child.wait().await;
            }
        });
    }
}

/// Kills a process group when dropped.
struct GroupKill(Pid);

impl Drop for GroupKill {
    fn drop(&mut self) {
        let _ = kill_process_group(self.0, Signal::KILL);
    }
}

pub(crate) async fn run(env: &ExecEnv, spec: ExecSpec) -> ActionResult {
    let ExecSpec { mut argv, script, stdin: input, env: vars, cwd: cwd_spec, timeout } = spec;
    // Kept until the process has ended so the script is not removed early. The path owns no open
    // file handle: Linux refuses to execute a file that is still open for writing (ETXTBSY).
    let _script_path = match script {
        Some(script) => match write_script(&script) {
            Ok(path) => {
                argv = vec![path.to_string_lossy().into_owned()];
                Some(path)
            }
            Err(e) => {
                return ActionResult::failed(format!(
                    "script: cannot create a temporary file: {e}"
                ));
            }
        },
        None => None,
    };
    let Some(arg0) = argv.first() else {
        return ActionResult::failed("exec: empty argument list");
    };
    let cwd = match &cwd_spec {
        Some(c) if !c.is_empty() => env.default_cwd.join(c),
        _ => env.default_cwd.clone(),
    };
    let path_var = vars
        .iter()
        .rev()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| OsString::from(v))
        .unwrap_or_else(|| env.path.clone());
    let program = match resolve_program(arg0, &path_var, &cwd) {
        Ok(p) => p,
        Err(e) => return ActionResult::failed(e),
    };

    let mut cmd = Command::new(&program);
    cmd.arg0(arg0)
        .args(&argv[1..])
        .current_dir(&cwd)
        .env("PATH", &env.path)
        .env("PWD", &cwd)
        .envs(vars.iter().map(|(k, v)| (k, v)))
        .process_group(0)
        .kill_on_drop(true)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if !cwd.is_dir() => {
            return ActionResult::failed(format!(
                "exec: working directory {} is not a directory: {e}",
                cwd.display()
            ));
        }
        Err(e) => {
            return ActionResult::failed(format!("exec: cannot start {}: {e}", program.display()));
        }
    };
    let Some(group) = child.id().and_then(|id| Pid::from_raw(id as i32)) else {
        return ActionResult::failed("exec: process exited before it could be tracked");
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut proc = Running { child: Some(child), group, armed: true };
    let limit = timeout.unwrap_or(STEP_TIMEOUT);
    let deadline = Instant::now() + limit;
    let mut out = Capture::new(env.output_max_bytes);
    let mut err = Capture::new(env.output_max_bytes);
    let mut timed_out = false;

    let status = {
        let io = async {
            let write = async {
                if let (Some(mut w), Some(data)) = (stdin, input.as_deref()) {
                    // A program that doesn't read its input closes the pipe: EPIPE is fine.
                    let _ = w.write_all(data.as_bytes()).await;
                    let _ = w.shutdown().await;
                }
            };
            tokio::join!(write, read_into(stdout, &mut out), read_into(stderr, &mut err));
        };
        tokio::pin!(io);
        let mut io_done = false;

        let exited = loop {
            tokio::select! {
                r = proc.child().wait() => break Some(r),
                () = &mut io, if !io_done => io_done = true,
                () = sleep_until(deadline) => break None,
            }
        };
        match exited {
            Some(status) => {
                if !io_done {
                    let _ = timeout_at(Instant::now() + EOF_GRACE, &mut io).await;
                }
                status
            }
            None => {
                timed_out = true;
                proc.signal(Signal::TERM);
                let kill_at = Instant::now() + KILL_GRACE;
                let exited = loop {
                    tokio::select! {
                        r = proc.child().wait() => break Some(r),
                        () = &mut io, if !io_done => io_done = true,
                        () = sleep_until(kill_at) => break None,
                    }
                };
                // Whatever is left of the group (children of the program) goes now.
                proc.signal(Signal::KILL);
                let status = match exited {
                    Some(s) => s,
                    None => proc.child().wait().await,
                };
                if !io_done {
                    let _ = timeout_at(Instant::now() + EOF_GRACE, &mut io).await;
                }
                status
            }
        }
    };
    proc.armed = false;

    let out = out.finish();
    let err = err.finish();
    let (exit, error) = match &status {
        Ok(s) => (
            s.code(),
            if timed_out {
                Some(format!("timed out after {}", format_duration(limit)))
            } else {
                s.signal().map(|sig| format!("killed by signal {sig}"))
            },
        ),
        Err(e) => (None, Some(format!("exec: waiting for the process failed: {e}"))),
    };
    let json = if out.truncated { None } else { parse_json(&out.text) };
    ActionResult {
        ok: !timed_out && exit == Some(0),
        exit,
        out: out.text,
        err: err.text,
        json,
        error,
        out_truncated: out.truncated,
        err_truncated: err.truncated,
        out_bytes: out.bytes,
        err_bytes: err.bytes,
        ..Default::default()
    }
}

/// An embedded script as a private executable file. The returned path's file is already closed,
/// because Linux refuses to execute a file still open for writing. The caller holds the path until
/// the run ends, then it is removed; the kernel reads its `#!` line and runs the interpreter.
fn write_script(text: &str) -> std::io::Result<TempPath> {
    let mut file = tempfile::Builder::new().prefix("firewhen-").suffix(".script").tempfile()?;
    file.write_all(text.as_bytes())?;
    file.as_file().set_permissions(std::fs::Permissions::from_mode(0o700))?;
    Ok(file.into_temp_path())
}

async fn read_into<R: AsyncRead + Unpin>(r: Option<R>, cap: &mut Capture) {
    let Some(mut r) = r else { return };
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        match r.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => cap.push(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// Find the program: a name without `/` is looked up on `path` (config `bin/` first); a path
/// with `/` is taken relative to the working directory.
pub(crate) fn resolve_program(arg0: &str, path: &OsStr, cwd: &Path) -> Result<PathBuf, String> {
    if arg0.is_empty() {
        return Err("exec: empty program name".into());
    }
    if arg0.contains('/') {
        return Ok(cwd.join(arg0));
    }
    for dir in std::env::split_paths(path) {
        let dir = if dir.as_os_str().is_empty() { cwd.to_path_buf() } else { dir };
        let candidate = dir.join(arg0);
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    Err(format!("exec: `{arg0}` not found on PATH"))
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}
