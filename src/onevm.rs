//! VM slots: how many distrohop VMs run at once (host.max_vms, see [`crate::config`]).
//!
//! A distrohop command that starts a VM (`build`, `run`, `reset`, `view`, `test`) takes a
//! slot and holds it while its VM work runs: a lock file in `$XDG_RUNTIME_DIR/distrohop/`
//! (`vm.lock`, `vm-2.lock`, ...) that names it and the domains it runs. A distrohop
//! domain still running after its command ended (`run` leaves it up) takes a slot too,
//! and under other_vms = "busy" so does another tool's VM: a domain in
//! `qemu:///session`, or a `qemu-system` process of this user that is not one (bcvk's
//! install VM runs in a podman container, which libvirt does not see; so do GNOME Boxes
//! and other tools). A target's own VM and its test VM never run together.
//!
//! [`claim`] counts and takes a slot under a short lock of its own, `vm-claim.lock`, so
//! two commands started together count each other. With every slot taken it fails,
//! naming what holds them, or under when_busy = "wait" says so once and waits. Right
//! before each VM start, [`check`] counts again. A scenario's own distrohop calls go
//! ahead under their `test`'s slot: the runner names itself in `DISTROHOP_VM_LOCK_PID`.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::desktop::secs;
use crate::interrupt;
use crate::libvirt::{self, DomainSpec};
use crate::paths::{runtime_dir, uid};

/// Set by `test` for its scenario: the pid holding the slot.
pub const HOLDER_VAR: &str = "DISTROHOP_VM_LOCK_PID";

/// How often a waiting command looks again.
const POLL: Duration = Duration::from_secs(3);

/// What other tools' running VMs mean (`other_vms`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtherVms {
    /// Each takes a slot.
    Busy,
    /// Told once, then ignored.
    Warn,
    Ignore,
}

/// How a command gets its slot: its use's settings and host.max_vms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queue {
    /// The section of its settings, for messages: `interactive` or `test`.
    pub section: &'static str,
    pub max_vms: usize,
    /// when_busy = "wait": for at most this long (wait_limit); `None`: fail at once.
    pub wait: Option<Duration>,
    pub other_vms: OtherVms,
}

/// This process's last claim, for [`check`].
#[derive(Clone)]
struct Claim {
    queue: Queue,
    /// The domains it runs or replaces: they take no slot of their own.
    mine: Vec<String>,
    /// The domains that never run beside it.
    never_with: Vec<String>,
}

static HELD: AtomicBool = AtomicBool::new(false);
static CLAIM: Mutex<Option<Claim>> = Mutex::new(None);
static WARNED: AtomicBool = AtomicBool::new(false);

/// A slot; released when dropped (closing the file releases the flock).
pub struct Slot {
    _file: File,
}

impl Drop for Slot {
    fn drop(&mut self) {
        HELD.store(false, Ordering::SeqCst);
    }
}

/// Takes a slot for `what` (the command, for another one's message), to run or replace
/// the domains `mine`, never beside `never_with`. `None` when this process, or the
/// `test` this command runs under, holds one already: then it only [`check`]s.
pub fn claim(
    what: &str,
    mine: &[String],
    never_with: &[String],
    q: &Queue,
) -> Result<Option<Slot>> {
    *CLAIM.lock().unwrap_or_else(|e| e.into_inner()) = Some(Claim {
        queue: q.clone(),
        mine: mine.to_vec(),
        never_with: never_with.to_vec(),
    });
    if HELD.load(Ordering::SeqCst) {
        return check().map(|()| None);
    }
    let dir = runtime_dir()?;
    let t0 = Instant::now();
    let mut told = false;
    loop {
        let gate = lock(&dir.join("vm-claim.lock"), libc::LOCK_EX)?.context("vm-claim.lock")?;
        let seen = observe(&dir)?;
        if seen.own {
            drop(gate);
            return check().map(|()| None);
        }
        let busy = assess(&seen, mine, never_with, q.other_vms);
        warn_once(&busy, q);
        if busy.free(q.max_vms)
            && let Some(mut file) = take_slot(&dir, q.max_vms)?
        {
            file.set_len(0)?;
            writeln!(file, "{} {what}", std::process::id())?;
            for d in mine {
                writeln!(file, "{d}")?;
            }
            HELD.store(true, Ordering::SeqCst);
            if told {
                eprintln!("a VM slot is free after {}; going on", secs(t0.elapsed()));
            }
            return Ok(Some(Slot { _file: file }));
        }
        drop(gate);
        let Some(limit) = q.wait else {
            bail!("{}", busy.refusal(q, false));
        };
        if !told {
            eprintln!(
                "waiting for a VM slot (host.max_vms = {}): {}; for up to {} min \
                 ({}.wait_limit), Ctrl+C to stop",
                q.max_vms,
                busy.holders(),
                limit.as_secs() / 60,
                q.section
            );
            told = true;
        }
        if t0.elapsed() >= limit {
            bail!(
                "gave up waiting for a VM slot after {} min ({}.wait_limit): {}",
                limit.as_secs() / 60,
                q.section,
                busy.holders()
            );
        }
        interrupt::sleep(POLL).context("stopped waiting for a VM slot")?;
    }
}

/// Right before a VM starts: fails when its slot is not free any more (another VM came
/// up since the claim).
pub fn check() -> Result<()> {
    let claim = CLAIM
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or(Claim {
            queue: Queue {
                section: "interactive",
                max_vms: 1,
                wait: None,
                other_vms: OtherVms::Busy,
            },
            mine: Vec::new(),
            never_with: Vec::new(),
        });
    let dir = runtime_dir()?;
    let _gate = lock(&dir.join("vm-claim.lock"), libc::LOCK_EX)?;
    let busy = assess(
        &observe(&dir)?,
        &claim.mine,
        &claim.never_with,
        claim.queue.other_vms,
    );
    warn_once(&busy, &claim.queue);
    if !busy.free(claim.queue.max_vms) {
        bail!("{}", busy.refusal(&claim.queue, true));
    }
    Ok(())
}

/// Starts a domain and its network, after [`check`].
pub fn start(spec: &DomainSpec) -> Result<()> {
    check()?;
    let net = libvirt::Passt::start(spec)?;
    libvirt::start(spec.name)?;
    net.started();
    Ok(())
}

/// Opens `path` (made when missing) and flocks it with `op`; `None` when `op` has
/// `LOCK_NB` and another holds it.
fn lock(path: &Path, op: libc::c_int) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: flock(2) on a file descriptor this process owns.
    if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
        return Ok(Some(file));
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::WouldBlock {
        return Ok(None);
    }
    Err(e).with_context(|| format!("locking {}", path.display()))
}

/// Slot `n`'s lock file: slot 1 is `vm.lock`, as before slots.
fn slot_path(dir: &Path, n: usize) -> PathBuf {
    match n {
        1 => dir.join("vm.lock"),
        n => dir.join(format!("vm-{n}.lock")),
    }
}

/// The first free of slots 1 to `max`, locked.
fn take_slot(dir: &Path, max: usize) -> Result<Option<File>> {
    for n in 1..=max {
        if let Some(f) = lock(&slot_path(dir, n), libc::LOCK_EX | libc::LOCK_NB)? {
            return Ok(Some(f));
        }
    }
    Ok(None)
}

/// A slot another distrohop command holds.
struct Holder {
    pid: Option<u32>,
    what: String,
    domains: Vec<String>,
}

/// A running `qemu-system` process of this user.
struct Qemu {
    pid: u32,
    /// Its `-name` (`guest=NAME,...` or `NAME`), libvirt's domain name.
    guest: Option<String>,
}

/// What runs on the machine besides this command.
#[derive(Default)]
struct Seen {
    /// Slots of other commands.
    holders: Vec<Holder>,
    /// This command, or the `test` it runs under, holds a slot.
    own: bool,
    /// The domains running in the session, of any tool.
    domains: Vec<String>,
    qemu: Vec<Qemu>,
}

fn observe(dir: &Path) -> Result<Seen> {
    let me: Vec<u32> = std::iter::once(std::process::id())
        .chain(std::env::var(HOLDER_VAR).ok().and_then(|p| p.parse().ok()))
        .collect();
    let mut seen = Seen {
        domains: libvirt::running()?,
        qemu: qemu_processes()?,
        ..Seen::default()
    };
    let mut slots: Vec<PathBuf> = fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name == "vm.lock"
                || name
                    .strip_prefix("vm-")
                    .and_then(|n| n.strip_suffix(".lock"))
                    .is_some_and(|n| n.parse::<usize>().is_ok())
        })
        .collect();
    slots.sort();
    for path in slots {
        // A shared lock taken is a free slot; it goes with the file.
        if lock(&path, libc::LOCK_SH | libc::LOCK_NB)?.is_some() {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap_or_default();
        let mut lines = text.lines();
        let first = lines.next().unwrap_or("");
        let (pid, what) = first.split_once(' ').unwrap_or((first, ""));
        let h = Holder {
            pid: pid.parse().ok(),
            what: if what.is_empty() {
                "a distrohop command".to_string()
            } else {
                what.to_string()
            },
            domains: lines.map(String::from).collect(),
        };
        if h.pid.is_some_and(|p| me.contains(&p)) {
            seen.own = true;
        } else {
            seen.holders.push(h);
        }
    }
    Ok(seen)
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

/// What stands in the way of a VM.
#[derive(Debug, Default)]
struct InUse {
    /// What takes a slot, one entry each.
    taken: Vec<String>,
    /// VMs that never run beside this one: the target's own VM or its test VM.
    blocking: Vec<String>,
    /// Other tools' VMs under other_vms = "warn".
    warn: Vec<String>,
}

impl InUse {
    fn free(&self, max_vms: usize) -> bool {
        self.blocking.is_empty() && self.taken.len() < max_vms
    }

    fn holders(&self) -> String {
        if self.blocking.is_empty() {
            format!("taken by {}", self.taken.join(", "))
        } else {
            format!("{} runs", self.blocking.join(", "))
        }
    }

    /// Why the VM may not start; `at_start`: from [`check`], which never waits.
    fn refusal(&self, q: &Queue, at_start: bool) -> String {
        let why = if self.blocking.is_empty() {
            format!(
                "every VM slot is taken (host.max_vms = {}): {}",
                q.max_vms,
                self.taken.join(", ")
            )
        } else {
            format!(
                "{} is running, and a target's own VM and its test VM never run together",
                self.blocking.join(", ")
            )
        };
        let mut out = format!(
            "{why}. Stop it first (`distrohop stop TARGET`, or `virsh -c {} shutdown NAME` \
             for another tool's domain)",
            libvirt::URI
        );
        if !at_start {
            out.push_str(&format!(
                ", or set {}.when_busy = \"wait\" to wait for it",
                q.section
            ));
        }
        out
    }
}

fn warn_once(busy: &InUse, q: &Queue) {
    if !busy.warn.is_empty() && !WARNED.swap(true, Ordering::SeqCst) {
        eprintln!(
            "warning: other VMs are running: {}; going on ({}.other_vms = \"warn\")",
            busy.warn.join(", "),
            q.section
        );
    }
}

fn is_distrohop(domain: &str) -> bool {
    domain.starts_with("distrohop-")
}

/// What takes a slot, blocks or is told about, for a VM that runs or replaces `mine`.
fn assess(seen: &Seen, mine: &[String], never_with: &[String], other_vms: OtherVms) -> InUse {
    let mut b = InUse::default();
    let other = |b: &mut InUse, what: String| match other_vms {
        OtherVms::Busy => b.taken.push(what),
        OtherVms::Warn => b.warn.push(what),
        OtherVms::Ignore => {}
    };
    // This VM's own domains take no slot; a holder's are its slot.
    let held = |d: &String| mine.contains(d) || seen.holders.iter().any(|h| h.domains.contains(d));
    for h in &seen.holders {
        let pid = h.pid.map_or("?".to_string(), |p| p.to_string());
        b.taken.push(format!("distrohop pid {pid} ({})", h.what));
    }
    for d in &seen.domains {
        if never_with.contains(d) {
            b.blocking.push(d.clone());
            continue;
        }
        if held(d) {
            continue;
        }
        if is_distrohop(d) {
            b.taken.push(format!("{d} (a distrohop VM)"));
        } else {
            other(&mut b, format!("{d} (a domain in {})", libvirt::URI));
        }
    }
    for q in &seen.qemu {
        match &q.guest {
            Some(g) if held(g) || seen.domains.contains(g) => {}
            Some(g) if is_distrohop(g) => {
                b.taken
                    .push(format!("qemu-system pid {} (guest {g})", q.pid));
            }
            Some(g) => other(&mut b, format!("qemu-system pid {} (guest {g})", q.pid)),
            None => other(
                &mut b,
                format!(
                    "qemu-system pid {} (no libvirt domain: bcvk's install VM, GNOME Boxes \
                     or another tool)",
                    q.pid
                ),
            ),
        }
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each row: what runs besides a VM of target a, other_vms and max_vms, then whether
    /// the VM may start, with how many things take a slot, block it or are told.
    #[test]
    fn vm_slots() {
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        let seen =
            |holders: &[(u32, &[&str])], domains: &[&str], qemu: &[(u32, Option<&str>)]| Seen {
                holders: holders
                    .iter()
                    .map(|(pid, d)| Holder {
                        pid: Some(*pid),
                        what: "distrohop test x".to_string(),
                        domains: s(d),
                    })
                    .collect(),
                own: false,
                domains: s(domains),
                qemu: qemu
                    .iter()
                    .map(|(pid, g)| Qemu {
                        pid: *pid,
                        guest: g.map(String::from),
                    })
                    .collect(),
            };
        let mine = s(&["distrohop-a"]);
        let sibling = s(&["distrohop-a-test"]);
        use OtherVms::{Busy, Ignore, Warn};
        /// Free, then how many take a slot, block, are told.
        type Want = (bool, usize, usize, usize);
        let rows: Vec<(&str, Seen, OtherVms, usize, Want)> = vec![
            (
                "nothing runs",
                seen(&[], &[], &[]),
                Busy,
                1,
                (true, 0, 0, 0),
            ),
            (
                "a distrohop VM left running takes the one slot",
                seen(&[], &["distrohop-b"], &[(7, Some("distrohop-b"))]),
                Busy,
                1,
                (false, 1, 0, 0),
            ),
            (
                "max_vms 2: one left running, a second starts",
                seen(&[], &["distrohop-b"], &[]),
                Busy,
                2,
                (true, 1, 0, 0),
            ),
            (
                "max_vms 2: a command's slot and its own running domain count once",
                seen(
                    &[(10, &["distrohop-b-test"])],
                    &["distrohop-b-test"],
                    &[(11, Some("distrohop-b-test"))],
                ),
                Busy,
                2,
                (true, 1, 0, 0),
            ),
            (
                "max_vms 2: a command's slot and a VM left running take both",
                seen(&[(10, &[])], &["distrohop-b"], &[]),
                Busy,
                2,
                (false, 2, 0, 0),
            ),
            (
                "the VM a reset replaces takes no slot",
                seen(&[], &["distrohop-a"], &[(7, Some("distrohop-a"))]),
                Busy,
                1,
                (true, 0, 0, 0),
            ),
            (
                "a target's own VM never runs beside its test VM, whatever max_vms",
                seen(&[], &["distrohop-a-test"], &[]),
                Busy,
                4,
                (false, 0, 1, 0),
            ),
            (
                "other_vms busy: another tool's domain takes a slot",
                seen(&[], &["win11"], &[(20, Some("win11"))]),
                Busy,
                1,
                (false, 1, 0, 0),
            ),
            (
                "other_vms busy: a qemu-system with no domain takes a slot",
                seen(&[], &[], &[(21, None)]),
                Busy,
                1,
                (false, 1, 0, 0),
            ),
            (
                "other_vms warn: told, and the VM starts",
                seen(&[], &["win11"], &[(20, Some("win11")), (21, None)]),
                Warn,
                1,
                (true, 0, 0, 2),
            ),
            (
                "other_vms ignore",
                seen(&[], &["win11"], &[(20, Some("win11")), (21, None)]),
                Ignore,
                1,
                (true, 0, 0, 0),
            ),
            (
                "a distrohop guest outside the session is distrohop's, whatever other_vms",
                seen(&[], &[], &[(22, Some("distrohop-b"))]),
                Ignore,
                1,
                (false, 1, 0, 0),
            ),
        ];
        for (row, seen, other_vms, max_vms, want) in rows {
            let b = assess(&seen, &mine, &sibling, other_vms);
            assert_eq!(
                (
                    b.free(max_vms),
                    b.taken.len(),
                    b.blocking.len(),
                    b.warn.len()
                ),
                want,
                "{row}: {b:?}"
            );
        }
        // Slot files: max_vms 2 gives slots 1 and 2, then none while both are held.
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join("vm-slots-test");
        fs::create_dir_all(&dir).unwrap();
        let first = take_slot(&dir, 2).unwrap().expect("slot 1");
        let second = take_slot(&dir, 2).unwrap().expect("slot 2");
        assert!(take_slot(&dir, 2).unwrap().is_none(), "a third slot");
        let held = |n| lock(&slot_path(&dir, n), libc::LOCK_SH | libc::LOCK_NB).unwrap();
        assert!(held(1).is_none() && held(2).is_none(), "slots 1 and 2 held");
        drop((first, second));
    }
}
