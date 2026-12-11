//! Ctrl+C and SIGTERM. The first one sets a flag that the next wait point (a poll
//! loop, or a long child process) turns into an "interrupted" error, so the
//! command's own cleanup runs: drop guards stop and forget build VMs, `test` stops
//! its VM and closes its terminal, `run` stops a VM that is not up yet. A second
//! one exits at once.
//!
//! Long child processes (podman, bcvk, curl, ssh) run in their own process group:
//! an interrupt stops the whole group, whether it came from the terminal or was
//! sent to distrohop's pid alone.

use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;

static FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

const POLL: Duration = Duration::from_millis(100);
/// How long a child's group gets between SIGTERM and SIGKILL.
pub const GRACE: Duration = Duration::from_secs(5);

pub fn install() -> Result<()> {
    let flag = FLAG.get_or_init(|| Arc::new(AtomicBool::new(false)));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        // Registered first, so it sees the flag still unset on the first signal.
        signal_hook::flag::register_conditional_shutdown(sig, 130, Arc::clone(flag))?;
        signal_hook::flag::register(sig, Arc::clone(flag))?;
    }
    Ok(())
}

pub fn interrupted() -> bool {
    FLAG.get().is_some_and(|f| f.load(Ordering::SeqCst))
}

pub fn check() -> Result<()> {
    if interrupted() {
        bail!("interrupted");
    }
    Ok(())
}

/// Sleeps, failing early on an interrupt.
pub fn sleep(d: Duration) -> Result<()> {
    let end = Instant::now() + d;
    loop {
        check()?;
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        thread::sleep(left.min(POLL));
    }
}

/// Starts `cmd` in its own process group.
pub fn spawn(cmd: &mut Command) -> Result<Child> {
    cmd.process_group(0)
        .spawn()
        .with_context(|| format!("running {}", cmd.get_program().to_string_lossy()))
}

/// Waits for a child started by [`spawn`]; on an interrupt, stops its group and fails.
pub fn wait(child: &mut Child) -> Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if interrupted() {
            stop_group(child, GRACE);
            bail!("interrupted");
        }
        thread::sleep(POLL);
    }
}

/// Runs `cmd` to its end in its own process group, with `input` on its stdin
/// (none: empty), and returns its output; fails on an interrupt.
pub fn output(cmd: &mut Command, input: Option<&[u8]>) -> Result<Output> {
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = spawn(cmd)?;
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
        let input = input.to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let readers = [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    ]
    .map(|pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    });
    let status = wait(&mut child)?;
    let [stdout, stderr] = readers.map(|r| r.join().unwrap_or_default());
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// SIGTERM to the process group `child` leads, SIGKILL to what is left after
/// `grace`; reaps the child.
pub fn stop_group(child: &mut Child, grace: Duration) {
    let group = -(child.id() as libc::pid_t);
    // SAFETY: kill(2) with a negative pid signals a process group; no memory involved.
    let signal = |sig| unsafe { libc::kill(group, sig) };
    signal(libc::SIGTERM);
    let t0 = Instant::now();
    loop {
        let _ = child.try_wait();
        if signal(0) != 0 || t0.elapsed() > grace {
            break;
        }
        thread::sleep(POLL);
    }
    signal(libc::SIGKILL);
    let _ = child.wait();
}
