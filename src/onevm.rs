//! VM slots: how many distrohop VMs run at once (host.max_vms, see [`crate::config`]).
//!
//! A distrohop command that starts a VM (`build`, `run`, `reset`, `view`, `test`) takes a
//! slot and holds it while its VM work runs: a lock file in `$XDG_RUNTIME_DIR/distrohop/`
//! (`vm.lock`, `vm-2.lock`, ...). Its first line is `PID COMMAND`, all an older binary
//! reads; then `max_vms N`, `memory MIB` (the most its VMs get) and `domain NAME` for each
//! domain it runs. A distrohop domain still running after its command ended (`run`
//! leaves it up) takes a slot too, and under other_vms = "busy" so does another tool's
//! VM: a domain in `qemu:///session`, or a `qemu-system` process of this user that is not
//! one (bcvk's install VM runs in a podman container, which libvirt does not see; so do
//! GNOME Boxes and other tools).
//!
//! The strictest limit wins: a VM starts only while the count stays within the smallest
//! max_vms of this command and every holder (a file without one: 1, as older binaries
//! ran), and the memory of the distrohop VMs running plus its own fits in the host's.
//! One target runs one VM at a time: its other VM running, or a holder of any of its
//! domains, blocks a command whatever max_vms is.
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

use crate::config::Host;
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
    /// MiB of memory its VM gets.
    memory_mib: u64,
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
/// the domains `mine` (with `memory_mib` MiB at most), never beside `never_with`. `None`
/// when this process, or the `test` this command runs under, holds one already: then it
/// only [`check`]s.
pub fn claim(
    what: &str,
    mine: &[String],
    never_with: &[String],
    memory_mib: u32,
    q: &Queue,
) -> Result<Option<Slot>> {
    let memory_mib = u64::from(memory_mib);
    *CLAIM.lock().unwrap_or_else(|e| e.into_inner()) = Some(Claim {
        queue: q.clone(),
        mine: mine.to_vec(),
        never_with: never_with.to_vec(),
        memory_mib,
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
        let busy = assess(&seen, mine, never_with, q);
        warn_once(&busy, q);
        if busy.next(q, memory_mib, Host::read()?.total_mib, t0.elapsed())? {
            if let Some(mut file) = take_slot(&dir, busy.limit)? {
                let me = Holder {
                    pid: Some(std::process::id()),
                    what: what.to_string(),
                    max_vms: Some(q.max_vms),
                    memory_mib,
                    domains: mine.to_vec(),
                };
                file.set_len(0)?;
                file.write_all(me.text().as_bytes())?;
                HELD.store(true, Ordering::SeqCst);
                if told {
                    eprintln!("a VM slot is free after {}; going on", secs(t0.elapsed()));
                }
                return Ok(Some(Slot { _file: file }));
            }
            // An older binary took the free slot since: busy after all.
            if q.wait.is_none() {
                bail!("{}", busy.refusal(q, false));
            }
        } else if !told {
            eprintln!(
                "waiting for a VM slot ({}): {}; for up to {} min ({}.wait_limit), Ctrl+C \
                 to stop",
                busy.max_vms(),
                busy.holders(),
                q.wait.unwrap_or_default().as_secs() / 60,
                q.section
            );
            told = true;
        }
        drop(gate);
        interrupt::sleep(POLL).context("stopped waiting for a VM slot")?;
    }
}

/// Right before a VM starts: fails when its slot is not free any more (another VM came
/// up since the claim), or its memory does not fit beside the VMs running.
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
            memory_mib: 0,
        });
    let dir = runtime_dir()?;
    let _gate = lock(&dir.join("vm-claim.lock"), libc::LOCK_EX)?;
    let busy = assess(
        &observe(&dir)?,
        &claim.mine,
        &claim.never_with,
        &claim.queue,
    );
    warn_once(&busy, &claim.queue);
    if !busy.free() {
        bail!("{}", busy.refusal(&claim.queue, true));
    }
    busy.room(claim.memory_mib, Host::read()?.total_mib)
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

/// A slot another distrohop command holds: its slot file.
#[derive(Debug, PartialEq)]
struct Holder {
    pid: Option<u32>,
    what: String,
    /// The host.max_vms it runs under; `None` (an older binary): 1.
    max_vms: Option<usize>,
    /// MiB of memory its VM gets.
    memory_mib: u64,
    domains: Vec<String>,
}

impl Holder {
    /// The slot file's text (its format is in the module doc).
    fn text(&self) -> String {
        let pid = self.pid.map_or("?".to_string(), |p| p.to_string());
        let mut out = format!("{pid} {}\n", self.what);
        if let Some(n) = self.max_vms {
            out.push_str(&format!("max_vms {n}\n"));
        }
        out.push_str(&format!("memory {}\n", self.memory_mib));
        for d in &self.domains {
            out.push_str(&format!("domain {d}\n"));
        }
        out
    }

    fn parse(text: &str) -> Holder {
        let mut lines = text.lines();
        let first = lines.next().unwrap_or("");
        let (pid, what) = first.split_once(' ').unwrap_or((first, ""));
        let mut h = Holder {
            pid: pid.parse().ok(),
            what: if what.is_empty() {
                "a distrohop command".to_string()
            } else {
                what.to_string()
            },
            max_vms: None,
            memory_mib: 0,
            domains: Vec::new(),
        };
        for line in lines {
            match line.split_once(' ') {
                Some(("max_vms", n)) => h.max_vms = n.parse().ok().filter(|n| *n >= 1),
                Some(("memory", m)) => h.memory_mib = m.parse().unwrap_or(0),
                Some(("domain", d)) => h.domains.push(d.to_string()),
                _ => {}
            }
        }
        h
    }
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
    /// MiB of memory of each running distrohop domain no slot file names.
    mib: Vec<(String, u64)>,
    qemu: Vec<Qemu>,
}

impl Seen {
    /// A held slot file: another command's slot, or this command's own (`me`: its pid
    /// and the pid of the `test` it runs under).
    fn slot(&mut self, text: &str, me: &[u32]) {
        let h = Holder::parse(text);
        if h.pid.is_some_and(|p| me.contains(&p)) {
            self.own = true;
        } else {
            self.holders.push(h);
        }
    }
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
        seen.slot(&fs::read_to_string(&path).unwrap_or_default(), &me);
    }
    seen.mib = seen
        .domains
        .iter()
        .filter(|d| is_distrohop(d) && !seen.holders.iter().any(|h| h.domains.contains(d)))
        .filter_map(|d| Some((d.clone(), libvirt::memory_mib(d).ok()??)))
        .collect();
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
    /// What never runs beside this VM: the target's other VM, or a command on its domains.
    blocking: Vec<String>,
    /// Other tools' VMs under other_vms = "warn".
    warn: Vec<String>,
    /// How many VMs may run: the smallest max_vms of this command and every holder.
    limit: usize,
    /// A holder's max_vms set `limit`, below this command's own.
    strict: bool,
    /// The distrohop VMs that take a slot, with their MiB of memory.
    memory: Vec<(String, u64)>,
}

impl InUse {
    fn free(&self) -> bool {
        self.blocking.is_empty() && self.taken.len() < self.limit
    }

    /// `host.max_vms = N`, for messages.
    fn max_vms(&self) -> String {
        if self.strict {
            format!("host.max_vms = {}, a running command's", self.limit)
        } else {
            format!("host.max_vms = {}", self.limit)
        }
    }

    /// Refuses a VM of `request` MiB that the host's `total` MiB cannot hold beside the
    /// distrohop VMs running.
    fn room(&self, request: u64, total: u64) -> Result<()> {
        let running: u64 = self.memory.iter().map(|(_, m)| m).sum();
        if running + request <= total {
            return Ok(());
        }
        let each: Vec<String> = self
            .memory
            .iter()
            .map(|(what, m)| format!("{what}: {m} MiB"))
            .collect();
        bail!(
            "this VM's {request} MiB and the {running} MiB of the distrohop VMs running ({}) \
             are more than this host's {total} MiB of memory. Stop one first, or lower memory \
             (`distrohop config TARGET` shows where it is set)",
            each.join(", ")
        )
    }

    /// Under the claim's gate, `waited` into it: go on (`true`) or wait (`false`). An
    /// error stops the command: busy under when_busy = "fail", past wait_limit, or no
    /// room for `request` MiB.
    fn next(&self, q: &Queue, request: u64, total: u64, waited: Duration) -> Result<bool> {
        if self.free() {
            self.room(request, total)?;
            return Ok(true);
        }
        let Some(limit) = q.wait else {
            bail!("{}", self.refusal(q, false));
        };
        if waited >= limit {
            bail!(
                "gave up waiting for a VM slot after {} min ({}.wait_limit): {}",
                limit.as_secs() / 60,
                q.section,
                self.holders()
            );
        }
        Ok(false)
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
                "every VM slot is taken ({}): {}",
                self.max_vms(),
                self.taken.join(", ")
            )
        } else {
            format!(
                "{} is running, and one target runs one VM at a time",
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

/// What takes a slot, blocks or is told about, for a VM of a command under `q` that runs
/// or replaces `mine`, never beside `never_with`.
fn assess(seen: &Seen, mine: &[String], never_with: &[String], q: &Queue) -> InUse {
    let mut b = InUse {
        limit: q.max_vms,
        ..InUse::default()
    };
    let other = |b: &mut InUse, what: String| match q.other_vms {
        OtherVms::Busy => b.taken.push(what),
        OtherVms::Warn => b.warn.push(what),
        OtherVms::Ignore => {}
    };
    // This VM's own domains take no slot; a holder's are its slot.
    let held = |d: &String| mine.contains(d) || seen.holders.iter().any(|h| h.domains.contains(d));
    for h in &seen.holders {
        let max_vms = h.max_vms.unwrap_or(1);
        if max_vms < b.limit {
            b.limit = max_vms;
            b.strict = true;
        }
        let pid = h.pid.map_or("?".to_string(), |p| p.to_string());
        let who = format!("distrohop pid {pid} ({})", h.what);
        if h.domains
            .iter()
            .any(|d| mine.contains(d) || never_with.contains(d))
        {
            b.blocking.push(who);
        } else {
            if h.memory_mib > 0 {
                b.memory.push((who.clone(), h.memory_mib));
            }
            b.taken.push(who);
        }
    }
    for d in &seen.domains {
        // A blocking holder's domain counts once, as its holder.
        if held(d) {
            continue;
        }
        if never_with.contains(d) {
            b.blocking.push(d.clone());
            continue;
        }
        if is_distrohop(d) {
            let who = format!("{d} (a distrohop VM)");
            if let Some((_, m)) = seen.mib.iter().find(|(n, _)| n == d) {
                b.memory.push((who.clone(), *m));
            }
            b.taken.push(who);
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

    /// Each row: the slot files held and what else runs besides a VM of target a,
    /// other_vms and max_vms, then whether the VM may start, with how many things take a
    /// slot, block it or are told. Slot files are read as this command does under a
    /// `test` with pid 200.
    #[test]
    fn vm_slots() {
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        // A slot file as claim writes it, for a VM of 4096 MiB.
        let slot = |pid: u32, max_vms: usize, domains: &[&str]| {
            Holder {
                pid: Some(pid),
                what: "distrohop test x".to_string(),
                max_vms: Some(max_vms),
                memory_mib: 4096,
                domains: s(domains),
            }
            .text()
        };
        let seen = |slots: &[String], domains: &[&str], qemu: &[(u32, Option<&str>)]| {
            let mut seen = Seen {
                domains: s(domains),
                qemu: qemu
                    .iter()
                    .map(|(pid, g)| Qemu {
                        pid: *pid,
                        guest: g.map(String::from),
                    })
                    .collect(),
                ..Seen::default()
            };
            for text in slots {
                seen.slot(text, &[100, 200]);
            }
            seen
        };
        let mine = s(&["distrohop-a"]);
        let sibling = s(&["distrohop-a-test"]);
        let queue = |max_vms, wait, other_vms| Queue {
            section: "test",
            max_vms,
            wait,
            other_vms,
        };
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
                    &[slot(10, 2, &["distrohop-b-test"])],
                    &["distrohop-b-test"],
                    &[(11, Some("distrohop-b-test"))],
                ),
                Busy,
                2,
                (true, 1, 0, 0),
            ),
            (
                "max_vms 2: a command's slot and a VM left running take both",
                seen(&[slot(10, 2, &[])], &["distrohop-b"], &[]),
                Busy,
                2,
                (false, 2, 0, 0),
            ),
            (
                "an older binary's slot file (one line) runs under max_vms 1",
                seen(&["10 distrohop run arch-sway\n".to_string()], &[], &[]),
                Busy,
                4,
                (false, 1, 0, 0),
            ),
            (
                "an unreadable slot file: a distrohop command under max_vms 1",
                seen(&[String::new()], &[], &[]),
                Busy,
                4,
                (false, 1, 0, 0),
            ),
            (
                "the slot of the test this command runs under takes none",
                seen(&[slot(200, 1, &["distrohop-a"])], &["distrohop-a"], &[]),
                Busy,
                1,
                (true, 0, 0, 0),
            ),
            (
                "a command on this VM blocks it, whatever max_vms",
                seen(&[slot(10, 4, &["distrohop-a"])], &[], &[]),
                Busy,
                4,
                (false, 0, 1, 0),
            ),
            (
                "a command on the target's test VM, up, blocks once, whatever max_vms",
                seen(
                    &[slot(10, 4, &["distrohop-a-test"])],
                    &["distrohop-a-test"],
                    &[(11, Some("distrohop-a-test"))],
                ),
                Busy,
                4,
                (false, 0, 1, 0),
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
            let b = assess(&seen, &mine, &sibling, &queue(max_vms, None, other_vms));
            assert_eq!(
                (b.free(), b.taken.len(), b.blocking.len(), b.warn.len()),
                want,
                "{row}: {b:?}"
            );
        }
        let h = Holder {
            pid: Some(10),
            what: "distrohop test x".to_string(),
            max_vms: Some(3),
            memory_mib: 8192,
            domains: s(&["distrohop-b", "distrohop-b-test"]),
        };
        assert_eq!(Holder::parse(&h.text()), h, "a slot file reads back whole");

        // Each row: what runs, when_busy ("wait": 60 min), max_vms, this VM's MiB on a
        // host of 16384 MiB and how long it waited, then go on, wait, or the error.
        let hour = Some(Duration::from_secs(3600));
        let now = Duration::ZERO;
        let b_left = || seen(&[slot(10, 1, &["distrohop-b"])], &["distrohop-b"], &[]);
        let with_c = |request| {
            let seen = Seen {
                mib: vec![("distrohop-c".to_string(), 4096)],
                ..seen(
                    &[slot(10, 3, &["distrohop-b"])],
                    &["distrohop-b", "distrohop-c"],
                    &[],
                )
            };
            (seen, request)
        };
        /// The row, what runs and this VM's MiB, when_busy, max_vms, waited, the outcome.
        type Row = (
            &'static str,
            (Seen, u64),
            Option<Duration>,
            usize,
            Duration,
            Result<bool, &'static str>,
        );
        let rows: Vec<Row> = vec![
            (
                "fail: stops at once, naming the holder",
                (b_left(), 4096),
                None,
                1,
                now,
                Err("every VM slot is taken (host.max_vms = 1): distrohop pid 10"),
            ),
            (
                "fail under a running command's lower max_vms: names it",
                (b_left(), 4096),
                None,
                4,
                now,
                Err("every VM slot is taken (host.max_vms = 1, a running command's)"),
            ),
            (
                "fail beside the target's test VM: says why",
                (seen(&[], &["distrohop-a-test"], &[]), 4096),
                None,
                4,
                now,
                Err("distrohop-a-test is running, and one target runs one VM at a time"),
            ),
            ("wait: waits", (b_left(), 4096), hour, 1, now, Ok(false)),
            (
                "wait, at wait_limit: gives up, naming the holder",
                (b_left(), 4096),
                hour,
                1,
                Duration::from_secs(3600),
                Err(
                    "gave up waiting for a VM slot after 60 min (test.wait_limit): taken by \
                     distrohop pid 10",
                ),
            ),
            (
                "a command's VM, a VM left running and this one fill the host's memory",
                with_c(8192),
                None,
                3,
                now,
                Ok(true),
            ),
            (
                "one MiB more than the host's memory",
                with_c(8193),
                None,
                3,
                now,
                Err(
                    "this VM's 8193 MiB and the 8192 MiB of the distrohop VMs running \
                     (distrohop pid 10 (distrohop test x): 4096 MiB, distrohop-c (a distrohop \
                     VM): 4096 MiB) are more than this host's 16384 MiB",
                ),
            ),
            (
                "the memory of the VM a reset replaces is free",
                (
                    Seen {
                        mib: vec![("distrohop-a".to_string(), 8192)],
                        ..seen(&[], &["distrohop-a"], &[])
                    },
                    16384,
                ),
                None,
                1,
                now,
                Ok(true),
            ),
        ];
        for (row, (seen, request), wait, max_vms, waited, want) in rows {
            let q = queue(max_vms, wait, Busy);
            let got = assess(&seen, &mine, &sibling, &q).next(&q, request, 16384, waited);
            match (got, want) {
                (Ok(go), Ok(w)) => assert_eq!(go, w, "{row}"),
                (Err(e), Err(f)) => assert!(format!("{e:#}").contains(f), "{row}: {e:#}"),
                (got, _) => panic!("{row}: got {got:?}, want {want:?}"),
            }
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
