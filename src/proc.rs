//! One place to run a short-lived CLI with a timeout. It drains stdout and stderr in threads
//! (a full pipe can never stall the child), writes an optional stdin, kills the whole process
//! group on timeout, and never waits on a pipe that a grandchild keeps open.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long to keep waiting for the pipes after the child exited or was killed.
const DRAIN_GRACE: Duration = Duration::from_millis(1500);

#[derive(Debug)]
pub struct Output {
    /// `None` when the child was killed because of the timeout.
    pub status: Option<ExitStatus>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl Output {
    pub fn success(&self) -> bool {
        !self.timed_out && self.status.is_some_and(|s| s.success())
    }
    pub fn code(&self) -> i32 {
        self.status.and_then(|s| s.code()).unwrap_or(-1)
    }
}

type Shared = Arc<Mutex<Vec<u8>>>;

fn drain(mut r: impl Read + Send + 'static, done: mpsc::Sender<()>) -> Shared {
    let buf: Shared = Arc::default();
    let b = buf.clone();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(n) = r.read(&mut chunk) {
            if n == 0 {
                break;
            }
            if let Ok(mut g) = b.lock() {
                g.extend_from_slice(&chunk[..n]);
            }
        }
        let _ = done.send(());
    });
    buf
}

fn text(b: &Shared) -> String {
    String::from_utf8_lossy(&b.lock().map(|g| g.clone()).unwrap_or_default()).into_owned()
}

/// Run `cmd` (stdout/stderr are piped here, stdin is `stdin` or null). Err only when the
/// process cannot be started.
pub fn run_with_timeout(cmd: &mut Command, stdin: Option<&str>, timeout: Duration) -> Result<Output, std::io::Error> {
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let (dtx, drx) = mpsc::channel();
    let out = drain(child.stdout.take().expect("piped"), dtx.clone());
    let err = drain(child.stderr.take().expect("piped"), dtx);
    if let (Some(t), Some(mut w)) = (stdin, child.stdin.take()) {
        let t = t.to_string();
        // a thread: a prompt larger than the pipe must not block while the child writes
        std::thread::spawn(move || {
            let _ = w.write_all(t.as_bytes());
        });
    }
    let start = Instant::now();
    let (status, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(st)) => break (Some(st), false),
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                kill_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                break (None, true);
            }
        }
    };
    // wait for both readers, but not forever: a grandchild may hold the pipes open. When the
    // grace expires it is killed with the rest of the group, which also unblocks the readers
    // and a stdin writer stuck on a full pipe.
    let deadline = Instant::now() + DRAIN_GRACE;
    let mut open = 2;
    while open > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if drx.recv_timeout(left).is_err() {
            break;
        }
        open -= 1;
    }
    if open > 0 {
        kill_group(pid);
        // the readers see EOF now; take what they had left
        while open > 0 && drx.recv_timeout(Duration::from_millis(500)).is_ok() {
            open -= 1;
        }
    }
    Ok(Output { status, stdout: text(&out), stderr: text(&err), timed_out })
}

// Known limit: a grandchild that calls setsid/setpgid leaves the group and survives this kill;
// our wait stays bounded (the grace period) either way.
fn kill_group(pid: u32) {
    // the child leads its own group (process_group(0)), so -pid reaches its descendants
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn large_stderr_does_not_stall_the_child() {
        let o = run_with_timeout(&mut sh("head -c 204800 /dev/zero | tr '\\0' x >&2; echo done"), None, Duration::from_secs(10)).unwrap();
        assert!(o.success() && !o.timed_out);
        assert_eq!(o.stdout.trim(), "done");
        assert_eq!(o.stderr.len(), 204800);
    }

    #[test]
    fn stdin_is_delivered_even_when_large() {
        let big = "y".repeat(300_000);
        let o = run_with_timeout(&mut sh("cat"), Some(&big), Duration::from_secs(10)).unwrap();
        assert_eq!(o.stdout.len(), big.len());
    }

    #[test]
    fn timeout_kills_the_child_and_its_descendants() {
        let t = Instant::now();
        let o = run_with_timeout(&mut sh("sleep 30 & sleep 30"), None, Duration::from_millis(300)).unwrap();
        assert!(o.timed_out && !o.success());
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_grandchild_holding_the_pipe_does_not_block_us() {
        let t = Instant::now();
        let o = run_with_timeout(&mut sh("echo hi; (sleep 20 &) ; exit 3"), None, Duration::from_secs(10)).unwrap();
        assert_eq!(o.code(), 3);
        assert_eq!(o.stdout.trim(), "hi");
        assert!(t.elapsed() < Duration::from_secs(6));
    }

    #[test]
    fn missing_executable_is_an_error() {
        assert!(run_with_timeout(&mut Command::new("/nonexistent/x"), None, Duration::from_secs(1)).is_err());
    }

    #[test]
    fn a_surviving_grandchild_holding_the_pipe_is_killed_after_the_grace() {
        let marker = std::env::temp_dir().join(format!("sr-proc-gc-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        // the grandchild would create the marker after 3 s if it survived
        let script = format!("(sleep 3; touch {}) & exit 0", marker.display());
        let o = run_with_timeout(&mut sh(&script), None, Duration::from_secs(10)).unwrap();
        assert!(o.success());
        std::thread::sleep(Duration::from_millis(3500));
        assert!(!marker.exists(), "the grandchild survived");
        // a stdin writer on a child that never reads cannot hang us either
        let big = "z".repeat(1_000_000);
        let t = Instant::now();
        let o = run_with_timeout(&mut sh("(sleep 20 &) ; exit 0"), Some(&big), Duration::from_secs(10)).unwrap();
        assert!(o.success() && t.elapsed() < Duration::from_secs(6));
    }
}
