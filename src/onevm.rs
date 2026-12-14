//! VM slots: how many distrohop VMs run at once (host.max_vms, see [`crate::config`]).
//!
//! A distrohop command that starts a VM (`build`, `run`, `reset`, `view`, `test`) takes a
//! slot: a lock file in `$XDG_RUNTIME_DIR/distrohop/` (`vm.lock`, `vm-2.lock`, ...). Its
//! first line is `PID COMMAND`, all an older binary reads; then `max_vms N`, `memory MIB`
//! (the most its VMs get), `started SECS`, `domain NAME` for each domain it runs and `up
//! NAME` for each it started. The file holds the slot, never taken over, while its command
//! flocks it or a domain it started runs (`run` leaves its VM up); starting a domain drops
//! it from the other unlocked files. A distrohop domain with no file takes a slot too, and
//! under other_vms = "busy" so does another tool's VM: a domain in `qemu:///session`, or a
//! `qemu-system` process of this user that is not one (bcvk's install VM runs in a podman
//! container, which libvirt does not see; so do GNOME Boxes and other tools).
//!
//! The strictest limit wins: a VM starts only while the count stays within the smallest
//! max_vms of this command and every holder (a file without one: 1, as older binaries
//! ran), and the memory of the distrohop VMs running plus its own fits in the host's.
//! One target runs one VM at a time: its other VM running, or a holder of any of its
//! domains, blocks a command whatever max_vms is. A refusal names each holder and what
//! frees it: its end for a running test or build, else `distrohop stop TARGET`.
//!
//! [`claim`] counts and takes a slot under a short lock of its own, `vm-claim.lock`, so
//! two commands started together count each other. With no slot or too little memory
//! free it fails, naming what holds them, or under when_busy = "wait" waits (not for a VM
//! bigger than the host, nor for a test's or build's VM left running). Right before each
//! VM start, [`check`] counts again. A scenario's own distrohop calls go ahead under their
//! `test`'s slot: the runner names itself in `DISTROHOP_VM_LOCK_PID`.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use crate::config::Host;
use crate::desktop::secs;
use crate::interrupt;
use crate::libvirt::{self, DomainSpec};
use crate::paths::{runtime_dir, uid};
use crate::scenario::utc_stamp;
use crate::targets::DOMAIN_SUFFIXES;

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

/// This process's slot file, while it holds one.
static SLOT: Mutex<Option<File>> = Mutex::new(None);
static CLAIM: Mutex<Option<Claim>> = Mutex::new(None);
static WARNED: AtomicBool = AtomicBool::new(false);

/// A slot; released when dropped (closing its file releases the flock).
pub struct Slot(());

impl Drop for Slot {
    fn drop(&mut self) {
        *SLOT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Takes a slot for `what` (the command, for another one's message), to run the domains
/// `runs` (with `memory_mib` MiB at most; its record names them) after it stops or
/// replaces `stops`, never beside `never_with`. `None` when this process, or the `test`
/// this command runs under, holds one already: then it only [`check`]s.
pub fn claim(
    what: &str,
    runs: &[String],
    stops: &[String],
    never_with: &[String],
    memory_mib: u32,
    q: &Queue,
) -> Result<Option<Slot>> {
    let memory_mib = u64::from(memory_mib);
    let mut mine = runs.to_vec();
    mine.extend(stops.iter().filter(|d| !runs.contains(d)).cloned());
    *CLAIM.lock().unwrap_or_else(|e| e.into_inner()) = Some(Claim {
        queue: q.clone(),
        mine: mine.clone(),
        never_with: never_with.to_vec(),
        memory_mib,
    });
    if SLOT.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
        return check().map(|()| None);
    }
    let dir = runtime_dir()?;
    let t0 = Instant::now();
    let mut told: Option<&str> = None;
    loop {
        let gate = lock(&dir.join("vm-claim.lock"), libc::LOCK_EX)?.context("vm-claim.lock")?;
        let seen = observe(&dir)?;
        if seen.own {
            drop(gate);
            return check().map(|()| None);
        }
        let busy = assess(&seen, &mine, never_with, q);
        warn_once(&busy, q);
        match busy.next(q, memory_mib, Host::read()?.total_mib, t0.elapsed())? {
            None => {
                let mut file = take_slot(&dir, &busy.kept)?;
                let me = Holder {
                    pid: Some(std::process::id()),
                    what: what.to_string(),
                    max_vms: Some(q.max_vms),
                    memory_mib,
                    started: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .ok()
                        .map(|d| d.as_secs()),
                    domains: runs.to_vec(),
                    up: Vec::new(),
                };
                file.set_len(0)?;
                file.write_all(me.text().as_bytes())?;
                *SLOT.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
                if let Some(what) = told {
                    eprintln!("{what} is free after {}; going on", secs(t0.elapsed()));
                }
                return Ok(Some(Slot(())));
            }
            Some(w) if told != Some(w.what) => {
                eprintln!(
                    "waiting for {}: {}; for up to {} min ({}.wait_limit), Ctrl+C to stop",
                    w.what,
                    w.why,
                    q.wait.unwrap_or_default().as_secs() / 60,
                    q.section
                );
                told = Some(w.what);
            }
            Some(_) => {}
        }
        drop(gate);
        interrupt::sleep(POLL)
            .with_context(|| format!("stopped waiting for {}", told.unwrap_or("a VM slot")))?;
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
    busy.room(&claim.queue, claim.memory_mib, Host::read()?.total_mib)
}

/// Starts a domain and its network after [`check`]; this command's record marks it `up`.
pub fn start(spec: &DomainSpec) -> Result<()> {
    check()?;
    forget(&runtime_dir()?, spec.name)?;
    if let Some(file) = SLOT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        writeln!(file, "up {}", spec.name)?;
    }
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

/// The slot files in `dir`, by slot number.
fn slot_files(dir: &Path) -> Result<Vec<(usize, PathBuf)>> {
    let mut slots: Vec<(usize, PathBuf)> = fs::read_dir(dir)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let n = match name.as_str() {
                "vm.lock" => 1,
                _ => name
                    .strip_prefix("vm-")?
                    .strip_suffix(".lock")?
                    .parse()
                    .ok()?,
            };
            Some((n, e.path()))
        })
        .collect();
    slots.sort();
    Ok(slots)
}

/// The first free slot file, locked, never one in `kept` (a record that counts). It may
/// be past max_vms: [`assess`]'s count is the limit.
fn take_slot(dir: &Path, kept: &[usize]) -> Result<File> {
    let mut n = 1;
    loop {
        if !kept.contains(&n)
            && let Some(f) = lock(&slot_path(dir, n), libc::LOCK_EX | libc::LOCK_NB)?
        {
            return Ok(f);
        }
        n += 1;
    }
}

/// Right before `domain` starts under this command's record: drops it from every record
/// no process holds, so it counts once, after this command too.
fn forget(dir: &Path, domain: &str) -> Result<()> {
    let _gate = lock(&dir.join("vm-claim.lock"), libc::LOCK_EX)?;
    for (_, path) in slot_files(dir)? {
        let Some(mut file) = lock(&path, libc::LOCK_EX | libc::LOCK_NB)? else {
            continue;
        };
        let mut h = Holder::parse(&fs::read_to_string(&path).unwrap_or_default());
        if h.domains.iter().chain(&h.up).any(|d| d == domain) {
            h.domains.retain(|d| d != domain);
            h.up.retain(|d| d != domain);
            file.set_len(0)?;
            file.write_all(h.text().as_bytes())?;
        }
    }
    Ok(())
}

/// A slot file: the record of the command that took it.
#[derive(Debug, PartialEq)]
struct Holder {
    pid: Option<u32>,
    what: String,
    /// The host.max_vms it runs under; `None` (an older binary): 1.
    max_vms: Option<usize>,
    /// MiB of memory its VM gets.
    memory_mib: u64,
    /// When it took the slot, in seconds since the epoch.
    started: Option<u64>,
    /// The domains it runs.
    domains: Vec<String>,
    /// The domains it started: they keep its slot after it ends, while they run.
    up: Vec<String>,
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
        if let Some(s) = self.started {
            out.push_str(&format!("started {s}\n"));
        }
        for d in &self.domains {
            out.push_str(&format!("domain {d}\n"));
        }
        for d in &self.up {
            out.push_str(&format!("up {d}\n"));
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
            started: None,
            domains: Vec::new(),
            up: Vec::new(),
        };
        for line in lines {
            match line.split_once(' ') {
                Some(("max_vms", n)) => h.max_vms = n.parse().ok().filter(|n| *n >= 1),
                Some(("memory", m)) => h.memory_mib = m.parse().unwrap_or(0),
                Some(("started", s)) => h.started = s.parse().ok(),
                Some(("domain", d)) => h.domains.push(d.to_string()),
                Some(("up", d)) => h.up.push(d.to_string()),
                _ => {}
            }
        }
        h
    }

    /// Who holds the slot, for messages, and what frees it; `live`: its command runs.
    fn taker(&self, live: bool) -> Taker {
        let mut about = Vec::new();
        let text = if live {
            about.push(format!(
                "pid {}",
                self.pid.map_or("?".to_string(), |p| p.to_string())
            ));
            if let Some(s) = self.started {
                about.push(format!("started {}", utc_stamp(s)));
            }
            if !self.domains.is_empty() {
                about.push(format!("on {}", self.domains.join(", ")));
            }
            format!("{} ({})", self.what, about.join(", "))
        } else {
            let at = self
                .started
                .map_or(String::new(), |s| format!(" at {}", utc_stamp(s)));
            format!(
                "{} (started by `{}`{at})",
                self.domains.join(", "),
                self.what
            )
        };
        let target = self
            .domains
            .first()
            .and_then(|d| target_of(d))
            .map(|(t, _)| t.to_string());
        let kind = match (target, self.what.split_whitespace().nth(1)) {
            (Some(t), Some("run" | "reset")) => Kind::Person(t),
            (Some(t), _) if !live => Kind::Left(t),
            _ => Kind::Ends,
        };
        Taker { text, kind }
    }
}

/// The target of a distrohop domain, and whether it is the target's own VM (not its
/// test VM or a build's).
fn target_of(domain: &str) -> Option<(&str, bool)> {
    let name = domain.strip_prefix("distrohop-")?;
    Some(
        match DOMAIN_SUFFIXES.iter().find_map(|s| name.strip_suffix(s)) {
            Some(t) => (t, false),
            None => (name, true),
        },
    )
}

/// What takes a slot or blocks a VM, for messages.
#[derive(Debug, Clone)]
struct Taker {
    text: String,
    kind: Kind,
}

/// What frees a slot.
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    /// A VM a person started (`run`, `reset`, `view`): `distrohop stop TARGET`.
    Person(String),
    /// A test's or build's VM no running command holds (`test --keep`, a killed command):
    /// nothing ends it but `distrohop stop TARGET`, so no command waits for it.
    Left(String),
    /// A running test or build: it ends on its own; stopping its VM would kill it.
    Ends,
    /// Another tool's VM.
    Other,
}

/// A running `qemu-system` process of this user.
struct Qemu {
    pid: u32,
    /// Its `-name` (`guest=NAME,...` or `NAME`), libvirt's domain name.
    guest: Option<String>,
}

/// A slot file that holds a slot.
struct Held {
    /// Its slot number.
    slot: usize,
    /// Its command runs (holds the flock); else a running domain it started keeps it.
    live: bool,
    /// Its record; a kept one names only the domains it started that run.
    record: Holder,
}

/// What runs on the machine besides this command.
#[derive(Default)]
struct Seen {
    /// Slots of other commands, and of the VMs they left running.
    holders: Vec<Held>,
    /// This command, or the `test` it runs under, holds a slot.
    own: bool,
    /// The domains running in the session, of any tool.
    domains: Vec<String>,
    /// MiB of memory of each running distrohop domain no slot file names.
    mib: Vec<(String, u64)>,
    qemu: Vec<Qemu>,
}

impl Seen {
    /// Slot file `n` (after [`Seen::domains`]): `live` when a process holds it, another
    /// command's or this command's own (`me`: its pid and the pid of the `test` it runs
    /// under); else stale unless a domain it started runs.
    fn slot(&mut self, n: usize, text: &str, live: bool, me: &[u32]) {
        let mut record = Holder::parse(text);
        if live && record.pid.is_some_and(|p| me.contains(&p)) {
            self.own = true;
            return;
        }
        if !live {
            record
                .domains
                .retain(|d| record.up.contains(d) && self.domains.contains(d));
            if record.domains.is_empty() {
                return;
            }
        }
        self.holders.push(Held {
            slot: n,
            live,
            record,
        });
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
    for (n, path) in slot_files(dir)? {
        // A shared lock not taken: a process holds the slot.
        let live = lock(&path, libc::LOCK_SH | libc::LOCK_NB)?.is_none();
        seen.slot(n, &fs::read_to_string(&path).unwrap_or_default(), live, &me);
    }
    seen.mib = seen
        .domains
        .iter()
        .filter(|d| is_distrohop(d) && !seen.holders.iter().any(|h| h.record.domains.contains(d)))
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
    taken: Vec<Taker>,
    /// What never runs beside this VM: the target's other VM, or a command on its domains.
    blocking: Vec<Taker>,
    /// Other tools' VMs under other_vms = "warn".
    warn: Vec<String>,
    /// How many VMs may run: the smallest max_vms of this command and every holder.
    limit: usize,
    /// A holder's max_vms set `limit`, below this command's own.
    strict: bool,
    /// The distrohop VMs that take a slot, with their MiB of memory.
    memory: Vec<(Taker, u64)>,
    /// The slots of every record that counts, live or kept: never taken over.
    kept: Vec<usize>,
}

/// What a waiting command waits for (`a VM slot`, `memory`), and why.
struct Waiting {
    what: &'static str,
    why: String,
}

/// How to lower a VM's memory.
const LOWER: &str = "lower memory (`distrohop config TARGET` shows where it is set)";

impl InUse {
    fn free(&self) -> bool {
        self.blocking.is_empty() && self.taken.len() < self.limit
    }

    /// Whether waiting can free a slot: not while the VMs only a stop ends block it or
    /// fill every slot.
    fn may_free(&self) -> bool {
        let left = |v: &[Taker]| v.iter().filter(|t| matches!(t.kind, Kind::Left(_))).count();
        left(&self.blocking) == 0 && left(&self.taken) < self.limit
    }

    /// Whether waiting can make room for `request` MiB in the host's `total`: not while
    /// the VMs only a stop ends leave too little.
    fn may_fit(&self, request: u64, total: u64) -> bool {
        let left: u64 = self
            .memory
            .iter()
            .filter(|(t, _)| matches!(t.kind, Kind::Left(_)))
            .map(|(_, m)| m)
            .sum();
        left + request <= total
    }

    /// `host.max_vms = N`, for messages.
    fn max_vms(&self) -> String {
        if self.strict {
            format!("host.max_vms = {}, set by what runs", self.limit)
        } else {
            format!("host.max_vms = {}", self.limit)
        }
    }

    /// Why the host's `total` MiB cannot hold a VM of `request` MiB beside the distrohop
    /// VMs running; `None` when it can.
    fn short(&self, request: u64, total: u64) -> Option<String> {
        let running: u64 = self.memory.iter().map(|(_, m)| m).sum();
        (running + request > total).then(|| {
            let each: Vec<String> = self
                .memory
                .iter()
                .map(|(t, m)| format!("{}: {m} MiB", t.text))
                .collect();
            format!(
                "this VM's {request} MiB and the {running} MiB of the distrohop VMs running \
                 ({}) are more than this host's {total} MiB of memory",
                each.join(", ")
            )
        })
    }

    /// Refuses a VM of `request` MiB that the host's `total` MiB cannot hold beside the
    /// distrohop VMs running, right before it starts (no waiting then).
    fn room(&self, q: &Queue, request: u64, total: u64) -> Result<()> {
        match self.short(request, total) {
            Some(why) => bail!("{why}. {}", self.how_memory(q, false)),
            None => Ok(()),
        }
    }

    fn how_memory(&self, q: &Queue, wait: bool) -> String {
        let them: Vec<&Taker> = self.memory.iter().map(|(t, _)| t).collect();
        how(&them, q, wait, Some(LOWER))
    }

    /// Under the claim's gate, `waited` into it: go on (`None`) or wait. An error stops
    /// the command: busy under when_busy = "fail" or with only a stop to free it, past
    /// wait_limit, or `request` MiB more than the host's `total` (it never fits).
    fn next(
        &self,
        q: &Queue,
        request: u64,
        total: u64,
        waited: Duration,
    ) -> Result<Option<Waiting>> {
        if request > total {
            bail!(
                "this VM's {request} MiB is more than this host's {total} MiB of memory; {LOWER}"
            );
        }
        let w = if !self.free() {
            if q.wait.is_none() || !self.may_free() {
                bail!("{}", self.refusal(q, false));
            }
            Waiting {
                what: "a VM slot",
                why: self.holders(),
            }
        } else if let Some(why) = self.short(request, total) {
            let may = self.may_fit(request, total);
            if q.wait.is_none() || !may {
                bail!("{why}. {}", self.how_memory(q, may));
            }
            Waiting {
                what: "memory",
                why,
            }
        } else {
            return Ok(None);
        };
        let limit = q.wait.unwrap_or_default();
        if waited >= limit {
            bail!(
                "gave up waiting for {} after {} min ({}.wait_limit): {}",
                w.what,
                limit.as_secs() / 60,
                q.section,
                w.why
            );
        }
        Ok(Some(w))
    }

    fn holders(&self) -> String {
        if self.blocking.is_empty() {
            format!("{}, taken by {}", self.max_vms(), texts(&self.taken))
        } else {
            format!(
                "{} runs, and one target runs one VM at a time",
                texts(&self.blocking)
            )
        }
    }

    /// Why the VM may not start, and what frees it; `at_start`: from [`check`], which
    /// never waits.
    fn refusal(&self, q: &Queue, at_start: bool) -> String {
        let (why, them) = if self.blocking.is_empty() {
            (
                format!(
                    "every VM slot is taken ({}): {}",
                    self.max_vms(),
                    texts(&self.taken)
                ),
                &self.taken,
            )
        } else {
            (
                format!(
                    "{} is running, and one target runs one VM at a time",
                    texts(&self.blocking)
                ),
                &self.blocking,
            )
        };
        let them: Vec<&Taker> = them.iter().collect();
        format!(
            "{why}. {}",
            how(&them, q, !at_start && self.may_free(), None)
        )
    }
}

fn texts(them: &[Taker]) -> String {
    them.iter()
        .map(|t| t.text.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// What frees the slots `them` hold, as a sentence: `distrohop stop TARGET` for a VM no
/// running test or build holds (stopping one would kill it); `also`, another way; then
/// when_busy = "wait" when `wait`.
fn how(them: &[&Taker], q: &Queue, wait: bool, also: Option<&str>) -> String {
    let mut stops: Vec<String> = Vec::new();
    for t in them {
        if let Kind::Person(name) | Kind::Left(name) = &t.kind {
            let stop = format!("`distrohop stop {name}`");
            if !stops.contains(&stop) {
                stops.push(stop);
            }
        }
    }
    if them.iter().any(|t| t.kind == Kind::Other) {
        stops.push(format!(
            "`virsh -c {} shutdown NAME` for another tool's domain",
            libvirt::URI
        ));
    }
    let mut ways = Vec::new();
    if !stops.is_empty() {
        ways.push(format!("stop it first ({})", stops.join(", ")));
    }
    if them.iter().any(|t| t.kind == Kind::Ends) {
        ways.push("try again when it ends".to_string());
    }
    ways.extend(also.map(String::from));
    if wait {
        ways.push(match q.section {
            // `test` always takes --set; `build` does not.
            "test" => "add `--set test.when_busy=wait` to wait for it".to_string(),
            s => format!("set {s}.when_busy = \"wait\" to wait for it"),
        });
    }
    let Some(last) = ways.pop() else {
        return String::new();
    };
    let out = if ways.is_empty() {
        last
    } else {
        format!("{}, or {last}", ways.join(", "))
    };
    let mut chars = out.chars();
    chars
        .next()
        .map_or(String::new(), |c| c.to_uppercase().chain(chars).collect())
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
    let other = |b: &mut InUse, text: String| match q.other_vms {
        OtherVms::Busy => b.taken.push(Taker {
            text,
            kind: Kind::Other,
        }),
        OtherVms::Warn => b.warn.push(text),
        OtherVms::Ignore => {}
    };
    // This VM's own domains take no slot; a holder's are its slot.
    let held =
        |d: &String| mine.contains(d) || seen.holders.iter().any(|h| h.record.domains.contains(d));
    for h in &seen.holders {
        let r = &h.record;
        // A live holder may exit before this command claims: its record must stay too.
        b.kept.push(h.slot);
        // A command's domains, or the running ones of a kept record, but the VMs this
        // command replaces: their slot is free (their record stays until they stop).
        let left: Vec<&String> = r
            .domains
            .iter()
            .filter(|d| h.live || !mine.contains(d))
            .collect();
        if !h.live && left.is_empty() {
            continue;
        }
        let max_vms = r.max_vms.unwrap_or(1);
        if max_vms < b.limit {
            b.limit = max_vms;
            b.strict = true;
        }
        let who = r.taker(h.live);
        if left
            .iter()
            .any(|d| mine.contains(d) || never_with.contains(d))
        {
            b.blocking.push(who);
        } else {
            if r.memory_mib > 0 {
                b.memory.push((who.clone(), r.memory_mib));
            }
            b.taken.push(who);
        }
    }
    for d in &seen.domains {
        // A blocking holder's domain counts once, as its holder.
        if held(d) {
            continue;
        }
        let Some((t, own)) = target_of(d) else {
            other(&mut b, format!("{d} (a domain in {})", libvirt::URI));
            continue;
        };
        // No record: the target's own VM is a person's; its test or build VM is left up.
        let kind = if own {
            Kind::Person(t.to_string())
        } else {
            Kind::Left(t.to_string())
        };
        if never_with.contains(d) {
            b.blocking.push(Taker {
                text: d.clone(),
                kind,
            });
            continue;
        }
        let who = Taker {
            text: format!("{d} (a distrohop VM)"),
            kind,
        };
        if let Some((_, m)) = seen.mib.iter().find(|(n, _)| n == d) {
            b.memory.push((who.clone(), *m));
        }
        b.taken.push(who);
    }
    for q in &seen.qemu {
        match &q.guest {
            Some(g) if held(g) || seen.domains.contains(g) => {}
            Some(g) if is_distrohop(g) => b.taken.push(Taker {
                text: format!("qemu-system pid {} (guest {g})", q.pid),
                kind: Kind::Ends,
            }),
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

    /// Each row: the slot files (held by their command, or left by one that ended) and
    /// what else runs besides a VM of target a, other_vms and max_vms, then whether the
    /// VM may start, with how many things take a slot, block it or are told. Slot files
    /// are read as this command does under a `test` with pid 200.
    #[test]
    fn vm_slots() {
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        // A slot file as claim and start write it, for a VM of 4096 MiB (20261210-131737Z):
        // held by `what`, or (`live` false) left by it, which started the domains `up`.
        let record = |live, pid, what: &str, max_vms, domains: &[&str], up: &[&str]| {
            let h = Holder {
                pid: Some(pid),
                what: what.to_string(),
                max_vms: Some(max_vms),
                memory_mib: 4096,
                started: Some(1_796_908_657),
                domains: s(domains),
                up: s(up),
            };
            (live, h.text())
        };
        let slot =
            |pid, max_vms, domains| record(true, pid, "distrohop test x", max_vms, domains, &[]);
        let left = |what, max_vms, domains| record(false, 10, what, max_vms, domains, domains);
        let seen = |slots: &[(bool, String)], domains: &[&str], qemu: &[(u32, Option<&str>)]| {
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
            for (n, (live, text)) in slots.iter().enumerate() {
                seen.slot(n + 1, text, *live, &[100, 200]);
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
                seen(
                    &[(true, "10 distrohop run arch-sway\n".to_string())],
                    &[],
                    &[],
                ),
                Busy,
                4,
                (false, 1, 0, 0),
            ),
            (
                "an unreadable slot file: a distrohop command under max_vms 1",
                seen(&[(true, String::new())], &[], &[]),
                Busy,
                4,
                (false, 1, 0, 0),
            ),
            (
                "a VM a run left up keeps its slot, under the run's max_vms 1",
                seen(
                    &[left("distrohop run b", 1, &["distrohop-b"])],
                    &["distrohop-b"],
                    &[(7, Some("distrohop-b"))],
                ),
                Busy,
                4,
                (false, 1, 0, 0),
            ),
            (
                "a record whose VM stopped is stale",
                seen(&[left("distrohop run b", 1, &["distrohop-b"])], &[], &[]),
                Busy,
                4,
                (true, 0, 0, 0),
            ),
            (
                "test.overlay = \"shared\": a refused test's record never holds the user's VM",
                seen(
                    &[
                        left("distrohop run b", 2, &["distrohop-b"]),
                        record(false, 11, "distrohop test x", 1, &["distrohop-b"], &[]),
                    ],
                    &["distrohop-b"],
                    &[],
                ),
                Busy,
                4,
                (true, 1, 0, 0),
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
                "the VM a reset replaces takes no slot, nor does its record",
                seen(
                    &[left("distrohop run a", 1, &["distrohop-a"])],
                    &["distrohop-a"],
                    &[(7, Some("distrohop-a"))],
                ),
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
            started: Some(1_796_908_657),
            domains: s(&["distrohop-b", "distrohop-b-test"]),
            up: s(&["distrohop-b-test"]),
        };
        assert_eq!(Holder::parse(&h.text()), h, "a slot file reads back whole");

        // Each row: what runs, when_busy ("wait": 60 min), max_vms, this VM's MiB on a
        // host of 16384 MiB and how long it waited, then go on, wait, or the error.
        let hour = Some(Duration::from_secs(3600));
        let now = Duration::ZERO;
        let b_left = || seen(&[slot(10, 1, &["distrohop-b"])], &["distrohop-b"], &[]);
        let b_run = || {
            let b = left("distrohop run b", 1, &["distrohop-b"]);
            seen(&[b], &["distrohop-b"], &[])
        };
        // The record of a VM a `test --keep`, or a killed test, left up.
        let kept = |max_vms| left("distrohop test x", max_vms, &["distrohop-b-test"]);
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
                "fail, a test holds the slot: names it, says to wait, never to stop it",
                (b_left(), 4096),
                None,
                1,
                now,
                Err(
                    "every VM slot is taken (host.max_vms = 1): distrohop test x (pid 10, \
                     started 20261210-131737Z, on distrohop-b). Try again when it ends, or add \
                     `--set test.when_busy=wait` to wait for it",
                ),
            ),
            (
                "fail under the lower max_vms of a VM a run left up: names it, says to stop it",
                (b_run(), 4096),
                None,
                4,
                now,
                Err(
                    "every VM slot is taken (host.max_vms = 1, set by what runs): distrohop-b \
                     (started by `distrohop run b` at 20261210-131737Z). Stop it first \
                     (`distrohop stop b`), or add `--set test.when_busy=wait` to wait for it",
                ),
            ),
            (
                "fail beside the target's test VM no record names: says to stop it, not to wait",
                (seen(&[], &["distrohop-a-test"], &[]), 4096),
                None,
                4,
                now,
                Err(
                    "distrohop-a-test is running, and one target runs one VM at a time. Stop it \
                     first (`distrohop stop a`)",
                ),
            ),
            (
                "wait, a VM a test left up holds the slot: fails at once, says to stop it",
                (seen(&[kept(1)], &["distrohop-b-test"], &[]), 4096),
                hour,
                1,
                now,
                Err(
                    "every VM slot is taken (host.max_vms = 1): distrohop-b-test (started by \
                     `distrohop test x` at 20261210-131737Z). Stop it first (`distrohop stop b`)",
                ),
            ),
            (
                "wait, max_vms 2 taken by a running test and a VM a test left up: waits",
                (
                    seen(
                        &[kept(2), slot(11, 2, &["distrohop-c-test"])],
                        &["distrohop-b-test", "distrohop-c-test"],
                        &[],
                    ),
                    4096,
                ),
                hour,
                2,
                now,
                Ok(false),
            ),
            ("wait: waits", (b_left(), 4096), hour, 1, now, Ok(false)),
            (
                "wait, at wait_limit: gives up, naming the holder",
                (b_left(), 4096),
                hour,
                1,
                Duration::from_secs(3600),
                Err(
                    "gave up waiting for a VM slot after 60 min (test.wait_limit): host.max_vms \
                     = 1, taken by distrohop test x (pid 10, started 20261210-131737Z, on \
                     distrohop-b)",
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
                "fail, one MiB more than the host's memory: names each VM and what frees it",
                with_c(8193),
                None,
                3,
                now,
                Err(
                    "this VM's 8193 MiB and the 8192 MiB of the distrohop VMs running \
                     (distrohop test x (pid 10, started 20261210-131737Z, on distrohop-b): \
                     4096 MiB, distrohop-c (a distrohop VM): 4096 MiB) are more than this \
                     host's 16384 MiB of memory. Stop it first (`distrohop stop c`), try again \
                     when it ends, lower memory (`distrohop config TARGET` shows where it is \
                     set), or add `--set test.when_busy=wait` to wait for it",
                ),
            ),
            (
                "wait, one MiB more than the host's memory: waits for the VMs running",
                with_c(8193),
                hour,
                3,
                now,
                Ok(false),
            ),
            (
                "wait, a VM a test left up leaves too little memory: fails at once",
                (seen(&[kept(4)], &["distrohop-b-test"], &[]), 12289),
                hour,
                4,
                now,
                Err(
                    "this VM's 12289 MiB and the 4096 MiB of the distrohop VMs running \
                     (distrohop-b-test (started by `distrohop test x` at 20261210-131737Z): 4096 \
                     MiB) are more than this host's 16384 MiB of memory. Stop it first \
                     (`distrohop stop b`), or lower memory (`distrohop config TARGET` shows \
                     where it is set)",
                ),
            ),
            (
                "wait, a VM bigger than the host: fails at once",
                (seen(&[], &[], &[]), 16385),
                hour,
                3,
                now,
                Err(
                    "this VM's 16385 MiB is more than this host's 16384 MiB of memory; lower \
                     memory (`distrohop config TARGET` shows where it is set)",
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
            let got = assess(&seen, &mine, &sibling, &q)
                .next(&q, request, 16384, waited)
                .map(|w| w.is_none());
            match (got, want) {
                (Ok(go), Ok(w)) => assert_eq!(go, w, "{row}"),
                (Err(e), Err(f)) => assert_eq!(format!("{e:#}"), f, "{row}"),
                (got, _) => panic!("{row}: got {got:?}, want {want:?}"),
            }
        }
        let live = assess(
            &seen(
                &[slot(11, 2, &["distrohop-b-test"])],
                &["distrohop-b-test"],
                &[],
            ),
            &mine,
            &[],
            &queue(2, None, Busy),
        );
        assert_eq!(
            live.kept,
            [1],
            "a live holder's slot is kept: it may exit before this command claims"
        );
        // Slot files. A test on a while the user's VM a runs (it replaces it, or is refused)
        // takes slot 2, past its max_vms 1: slot 1, the user's record, is never taken over.
        // No slot is let go and locked again: another test's child, forked in between,
        // would hold it until its exec.
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join("vm-slots-test");
        fs::create_dir_all(&dir).unwrap();
        let text = |n| fs::read_to_string(slot_path(&dir, n)).unwrap_or_default();
        let user = left("distrohop run a", 1, &["distrohop-a"]).1;
        fs::write(slot_path(&dir, 1), &user).unwrap();
        let busy = assess(
            &seen(&[(false, text(1))], &["distrohop-a"], &[]),
            &s(&["distrohop-a-test", "distrohop-a"]),
            &[],
            &queue(1, None, Busy),
        );
        let mut test_slot = take_slot(&dir, &busy.kept).unwrap();
        let refused = record(true, 11, "distrohop test x", 1, &["distrohop-a-test"], &[]).1;
        test_slot.set_len(0).unwrap();
        test_slot.write_all(refused.as_bytes()).unwrap();
        assert_eq!(
            [text(1), text(2)],
            [user.clone(), refused.clone()],
            "a refused test leaves the user's record intact"
        );
        // Starting distrohop-a-test drops it from the records no process holds: slot 3, left
        // by `test --keep --on a,b`, keeps b-test; slot 1 does not name it; slot 2 is held.
        let keep = |domains: &[&str]| record(false, 10, "distrohop test x", 1, domains, domains).1;
        fs::write(
            slot_path(&dir, 3),
            keep(&["distrohop-a-test", "distrohop-b-test"]),
        )
        .unwrap();
        forget(&dir, "distrohop-a-test").unwrap();
        assert_eq!(
            [text(1), text(2), text(3)],
            [user, refused, keep(&["distrohop-b-test"])],
            "forget drops only that domain, only from records no process holds"
        );
        drop(test_slot);
    }
}
