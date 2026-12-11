//! One VM at a time. Every command that starts a VM (`build`, `run`, `reset`,
//! `view`, `test`) holds an exclusive lock, `$XDG_RUNTIME_DIR/distrohop/vm.lock`,
//! while its VM work runs, so two commands started together cannot both start
//! one. A scenario's own `distrohop run` goes ahead under its `test`'s lock: the
//! runner names itself in `DISTROHOP_VM_LOCK_PID`.
//!
//! Right before each VM start, [`ensure_alone`] refuses when any other VM runs: a
//! domain in `qemu:///session`, or any `qemu-system` process of this user (bcvk's
//! install VM runs in a podman container, which libvirt does not see; so do GNOME
//! Boxes and other tools).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};

use crate::libvirt::{self, DomainSpec};
use crate::paths::{runtime_dir, uid};

/// Set by `test` for its scenario: the pid holding the lock.
pub const HOLDER_VAR: &str = "DISTROHOP_VM_LOCK_PID";

static HELD: AtomicBool = AtomicBool::new(false);

/// The lock; released when dropped (closing the file releases the flock).
pub struct VmLock {
    _file: File,
}

impl Drop for VmLock {
    fn drop(&mut self) {
        HELD.store(false, Ordering::SeqCst);
    }
}

/// Takes the lock for `what` (the command, for another one's message), or fails
/// naming the command holding it. `None` when this process, or the `test` this
/// command runs under, holds it already.
pub fn lock(what: &str) -> Result<Option<VmLock>> {
    if HELD.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let path = runtime_dir()?.join("vm.lock");
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: flock(2) on a file descriptor this process owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let holder = fs::read_to_string(&path).unwrap_or_default();
        let holder = holder.trim();
        let pid = holder.split_whitespace().next();
        if pid.is_some() && std::env::var(HOLDER_VAR).ok().as_deref() == pid {
            return Ok(None);
        }
        bail!(
            "another distrohop command is starting or running a VM (pid {}). distrohop runs \
             one VM at a time; wait for it to end, or stop it",
            if holder.is_empty() { "?" } else { holder }
        );
    }
    file.set_len(0)?;
    writeln!(file, "{} {what}", std::process::id())?;
    HELD.store(true, Ordering::SeqCst);
    Ok(Some(VmLock { _file: file }))
}

/// A running `qemu-system` process of this user.
struct Qemu {
    pid: u32,
    /// Its `-name` (`guest=NAME,...` or `NAME`), libvirt's domain name.
    guest: Option<String>,
}

fn qemu_processes() -> Result<Vec<Qemu>> {
    let me = uid()?;
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let dir = entry.path();
        if fs::metadata(&dir).ok().map(|m| m.uid()) != Some(me) {
            continue;
        }
        let comm = fs::read_to_string(dir.join("comm")).unwrap_or_default();
        let status = fs::read_to_string(dir.join("status")).unwrap_or_default();
        let gone = status
            .lines()
            .find_map(|l| l.strip_prefix("State:"))
            .is_some_and(|s| matches!(s.trim().chars().next(), Some('Z' | 'X')));
        let args: Vec<String> = fs::read(dir.join("cmdline"))
            .unwrap_or_default()
            .split(|b| *b == 0)
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let argv0 = args.first().map(|a| a.rsplit('/').next().unwrap_or(a));
        let is_qemu =
            comm.starts_with("qemu-system") || argv0.is_some_and(|a| a.starts_with("qemu-system"));
        if !is_qemu || gone {
            continue;
        }
        let guest = args
            .iter()
            .position(|a| a == "-name")
            .and_then(|i| args.get(i + 1))
            .map(|v| {
                let first = v.split(',').next().unwrap_or(v);
                first.strip_prefix("guest=").unwrap_or(first).to_string()
            });
        found.push(Qemu { pid, guest });
    }
    Ok(found)
}

/// Fails when a VM other than the `except` domains runs: a session domain, or a
/// `qemu-system` process of this user.
pub fn ensure_alone(except: &[String]) -> Result<()> {
    let domains = libvirt::running()?;
    let mut others: Vec<String> = domains
        .iter()
        .filter(|d| !except.contains(d))
        .map(|d| format!("{d} (a domain in {})", libvirt::URI))
        .collect();
    for q in qemu_processes()? {
        match &q.guest {
            Some(g) if except.contains(g) || domains.contains(g) => {}
            Some(g) => others.push(format!("qemu-system pid {} (guest {g})", q.pid)),
            None => others.push(format!(
                "qemu-system pid {} (no libvirt domain: bcvk's install VM, GNOME Boxes or another tool)",
                q.pid
            )),
        }
    }
    if !others.is_empty() {
        bail!(
            "another VM is running: {}. distrohop runs one VM at a time; stop it first \
             (`distrohop stop`, or `virsh -c {} shutdown NAME` for other domains)",
            others.join(", "),
            libvirt::URI
        );
    }
    Ok(())
}

/// Starts a domain and its network, after checking that no other VM runs.
pub fn start(spec: &DomainSpec) -> Result<()> {
    ensure_alone(&[])?;
    let net = libvirt::Passt::start(spec)?;
    libvirt::start(spec.name)?;
    net.started();
    Ok(())
}
