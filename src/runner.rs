//! External command execution behind a trait, so backends that shell out
//! (ipmitool, framework_tool, nvidia-smi) are tested against a mock.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

pub trait CommandRunner: Send + Sync {
    /// Run `program args...`, return its output. A non-zero exit is NOT an error
    /// here; use `run_ok` for that.
    fn run(&self, program: &str, args: &[String]) -> Result<Output>;

    fn run_ok(&self, program: &str, args: &[String]) -> Result<String> {
        let out = self.run(program, args)?;
        if out.status != 0 {
            bail!(
                "{program} {} exited {}: {}",
                args.join(" "),
                out.status,
                out.stderr.trim()
            );
        }
        Ok(out.stdout)
    }
}

/// Runs real processes with a hard time bound. stdout and stderr are drained
/// on their own threads while the child runs (a child that fills a pipe never
/// stalls) and capped at `max_output` bytes each (the rest is read and
/// dropped). A child that overruns `timeout` is killed; if it cannot be reaped
/// within `KILL_GRACE` (stuck in uninterruptible sleep, e.g. nvidia-smi on a
/// GPU that fell off the bus) a thread is left to reap it and `run` returns
/// an error instead of blocking. Output still open after the child exited
/// (a grandchild holding the pipe) is also bounded by `timeout`.
pub struct SystemRunner {
    pub timeout: Duration,
    pub max_output: usize,
}

/// How long to wait for a killed child to be reaped.
pub const KILL_GRACE: Duration = Duration::from_secs(1);

impl Default for SystemRunner {
    fn default() -> Self {
        SystemRunner {
            timeout: Duration::from_secs(10),
            max_output: 1 << 20,
        }
    }
}

fn drain<R: Read + Send + 'static>(mut r: R, cap: usize) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = cap.saturating_sub(kept.len());
                    kept.extend_from_slice(&buf[..n.min(room)]);
                }
            }
        }
        let _ = tx.send(kept);
    });
    rx
}

/// Kill and reap `child` without blocking for more than `KILL_GRACE`.
fn kill_bounded(mut child: Child) {
    let _ = child.kill();
    let start = Instant::now();
    while start.elapsed() < KILL_GRACE {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // still not reaped: leave a thread to collect it so it never stays a zombie
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

impl CommandRunner for SystemRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Output> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("spawning {program}"))?;
        let deadline = Instant::now() + self.timeout;
        let out_rx = child.stdout.take().map(|s| drain(s, self.max_output));
        let err_rx = child.stderr.take().map(|s| drain(s, self.max_output));
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {}
                Err(e) => {
                    kill_bounded(child);
                    return Err(e).with_context(|| format!("waiting for {program}"));
                }
            }
            if Instant::now() >= deadline {
                kill_bounded(child);
                bail!("{program} timed out after {:?}", self.timeout);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let collect = |rx: Option<mpsc::Receiver<Vec<u8>>>| -> Result<String> {
            let Some(rx) = rx else {
                return Ok(String::new());
            };
            let left = deadline.saturating_duration_since(Instant::now());
            let bytes = rx.recv_timeout(left).map_err(|_| {
                anyhow::anyhow!(
                    "{program} exited but its output stayed open past {:?}",
                    self.timeout
                )
            })?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        };
        let stdout = collect(out_rx)?;
        let stderr = collect(err_rx)?;
        Ok(Output {
            status: status.code().unwrap_or(-1),
            stdout,
            stderr,
        })
    }
}

/// Test double: records every invocation and answers from a rule list
/// (first rule whose args prefix matches wins; unmatched calls succeed empty).
type Rule = (Vec<String>, Result<Output, String>);

#[derive(Default)]
pub struct MockRunner {
    pub calls: Mutex<Vec<Vec<String>>>,
    rules: Mutex<Vec<Rule>>,
}

impl MockRunner {
    pub fn new() -> MockRunner {
        MockRunner::default()
    }

    /// Answer calls whose `program args...` starts with `prefix`.
    pub fn on(&self, prefix: &[&str], stdout: &str) -> &Self {
        self.rules.lock().unwrap().push((
            prefix.iter().map(|s| s.to_string()).collect(),
            Ok(Output {
                status: 0,
                stdout: stdout.into(),
                stderr: String::new(),
            }),
        ));
        self
    }

    /// Answer with both an exit status and stdout.
    pub fn on_output(&self, prefix: &[&str], status: i32, stdout: &str) -> &Self {
        self.rules.lock().unwrap().push((
            prefix.iter().map(|s| s.to_string()).collect(),
            Ok(Output {
                status,
                stdout: stdout.into(),
                stderr: "mock failure".into(),
            }),
        ));
        self
    }

    pub fn on_status(&self, prefix: &[&str], status: i32) -> &Self {
        self.rules.lock().unwrap().push((
            prefix.iter().map(|s| s.to_string()).collect(),
            Ok(Output {
                status,
                stdout: String::new(),
                stderr: "mock failure".into(),
            }),
        ));
        self
    }

    pub fn on_error(&self, prefix: &[&str], msg: &str) -> &Self {
        self.rules.lock().unwrap().push((
            prefix.iter().map(|s| s.to_string()).collect(),
            Err(msg.into()),
        ));
        self
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.join(" "))
            .collect()
    }

    pub fn clear(&self) {
        self.calls.lock().unwrap().clear();
    }
}

impl CommandRunner for MockRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Output> {
        let mut full = vec![program.to_string()];
        full.extend(args.iter().cloned());
        self.calls.lock().unwrap().push(full.clone());
        for (prefix, ans) in self.rules.lock().unwrap().iter() {
            if full.len() >= prefix.len() && full[..prefix.len()] == prefix[..] {
                return match ans {
                    Ok(o) => Ok(o.clone()),
                    Err(e) => Err(anyhow::anyhow!(e.clone())),
                };
            }
        }
        Ok(Output::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_runner_captures_output_and_status() {
        let r = SystemRunner::default();
        let out = r
            .run("sh", &["-c".into(), "echo hi; exit 3".into()])
            .unwrap();
        assert_eq!(out.stdout.trim(), "hi");
        assert_eq!(out.status, 3);
        assert!(r.run_ok("sh", &["-c".into(), "exit 1".into()]).is_err());
    }

    #[test]
    fn system_runner_times_out() {
        let r = SystemRunner {
            timeout: Duration::from_millis(100),
            ..Default::default()
        };
        let t = Instant::now();
        assert!(r.run("sleep", &["5".into()]).is_err());
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn system_runner_drains_output_larger_than_a_pipe_and_caps_it() {
        let r = SystemRunner {
            timeout: Duration::from_secs(5),
            max_output: 100_000,
        };
        let t = Instant::now();
        let out = r
            .run(
                "sh",
                &["-c".into(), "head -c 3000000 /dev/zero | tr '\\0' x".into()],
            )
            .unwrap();
        assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
        assert_eq!(out.status, 0);
        assert_eq!(out.stdout.len(), 100_000);
    }

    #[test]
    fn system_runner_is_bounded_when_a_grandchild_holds_the_pipe() {
        let r = SystemRunner {
            timeout: Duration::from_millis(300),
            ..Default::default()
        };
        let t = Instant::now();
        let res = r.run("sh", &["-c".into(), "sleep 5 & echo hi".into()]);
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert!(res.is_err());
    }

    #[test]
    fn mock_matches_prefix_and_records() {
        let m = MockRunner::new();
        m.on(&["tool", "--read"], "42");
        assert_eq!(
            m.run_ok("tool", &["--read".into(), "x".into()]).unwrap(),
            "42"
        );
        assert_eq!(m.run_ok("tool", &["--other".into()]).unwrap(), "");
        assert_eq!(m.calls(), vec!["tool --read x", "tool --other"]);
    }
}
