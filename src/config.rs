//! Settings: how a target's VM is set up, by who uses it. The keys, their values and
//! defaults are [`REFERENCE`], which is also `distrohop config --help`.
//!
//! A value comes from the last layer that sets it: the built-in default, the file's
//! sections, the target's own sections in the file, then `--set` on the command line.
//! A scenario's own distrohop calls under `distrohop test` are test use ([`TEST_VAR`]),
//! with the test's `--set` values ([`SET_VAR`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::libvirt::{Size, Spice};
use crate::onevm::{OtherVms, Queue};
use crate::tools::Overrides;

/// The key reference, shown by `distrohop config --help`.
pub const REFERENCE: &str = "\
Print the settings a target's VM gets, and where each value comes from.

Settings depend on who uses the VM: a person (`run`, `reset`, `view`, `build`:
interactive use) or a test (`distrohop test` and the scenario's own distrohop calls).

The file is $XDG_CONFIG_HOME/distrohop/config.toml (~/.config/distrohop/config.toml),
optional; DISTROHOP_CONFIG=FILE reads another one instead. A value comes from the last of
these that sets it:
  1. the built-in default;
  2. [vm] (both uses), then [interactive] or [test]; [host] for the machine's keys;
  3. [target.NAME.vm], then [target.NAME.interactive] or [target.NAME.test];
  4. --set SECTION.KEY=VALUE on run, reset, view, test and config (SECTION: vm,
     interactive, test or host; vm first, then the use's own).
An unknown key or a bad value is refused, naming the file and the key; a
[target.NAME] section for a target that doesn't exist is skipped with a warning.

Keys of a target's VM (interactive default, test default):
  sound = \"viewer\" | \"off\"                   (\"viewer\", \"viewer\")
      \"viewer\": an ich9 HDA sound card. Its sound and microphone reach the host only
      through a SPICE client you open (`distrohop view`); with none open, nothing is
      heard. \"off\": no sound card.
  clipboard = true | false                   (true, true)
      The SPICE agent channel (spice-vdagent in the guest): clipboard and resize with
      the viewer.
  usb_redirect = true | false                (true, true)
      Two USB redirection slots, which you fill from the viewer with a USB device you
      pick. With clipboard or usb_redirect on, the pointer is a USB tablet.
  desktop_tweaks = true | false              (false, true)
      Idle blanking, the lock screen and display sleep off, GNOME's overview and
      Hyprland's config warning closed at start: for scripted runs nobody watches.
  viewer = \"virt-manager\" | \"remote-viewer\"  ([interactive] only: \"virt-manager\")
      What `distrohop view` opens.
  overlay = \"own\" | \"shared\"                 ([test] only: \"own\")
      \"own\": a test boots its own disk, UEFI variables and domain
      (distrohop-NAME-test), fresh every time, and never touches the target's own run.
      \"shared\": a test resets and uses the target's own run.
  memory = 1024 or more                      (4096, 4096)
      MiB; all distrohop VMs running fit in the host's total. Warns when less is free.
  cpus = 1 or more                           (4, 4)
      Virtual CPUs, at most the host's. A build's VMs get 4096 MiB and 4 CPUs.

Keys of a use, for every target ([vm], [interactive], [test]; not [target.NAME.*]):
  when_busy = \"wait\" | \"fail\"                (\"fail\", \"wait\")
      When no VM slot (host.max_vms) or memory is left, a command uses the target, or
      (run, reset, view) its test VM runs: \"fail\" says what holds it and stops; \"wait\"
      waits, not for a test or build VM left up. `test` stops your VM only with --force.
  wait_limit = 1 or more                     (60, 60)
      Minutes \"wait\" waits before it gives up. Ctrl+C stops waiting.
  other_vms = \"busy\" | \"warn\" | \"ignore\"     (\"warn\", \"busy\")
      Other tools' running VMs (another libvirt domain, any other qemu-system of
      yours): \"busy\": each takes a slot; \"warn\": distrohop says so and goes on.

Machine-wide keys ([host] only):
  max_vms = 1 or more                        ([host] only: 1)
      How many distrohop VMs may run at once, a build's included.
      The lowest limit of the commands and VMs running wins; no file or --set raises it.
  qemu_system = \"FILE\"                       ([host] only: looked up)
  qemu_img = \"FILE\"                          ([host] only: looked up)
  passt = \"FILE\"                             ([host] only: looked up)
  ovmf_code = \"FILE\"                         ([host] only: looked up)
  ovmf_vars = \"FILE\"                         ([host] only: looked up)
      qemu-system-x86_64, qemu-img, passt, and the UEFI firmware's code and variables
      template (both or neither), used as set. Unset: QEMU's firmware descriptors, then
      where Arch, Fedora, Debian, Ubuntu and openSUSE put each, then PATH (qemu-img:
      next to qemu-system-x86_64, never PATH).

Example:
  [vm]
  sound = \"off\"

  [test]
  desktop_tweaks = false

  [target.ubuntu-gnome.interactive]
  viewer = \"remote-viewer\"

  [host]
  max_vms = 2";

/// Set by `distrohop test` for its scenario (the scenario's name): the scenario's own
/// distrohop calls are test use, on the test's VM.
pub const TEST_VAR: &str = "DISTROHOP_TEST";
/// The test's `--set` values, one per line, for the scenario's own distrohop calls.
pub const SET_VAR: &str = "DISTROHOP_SET";

/// Who a VM is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    /// `run`, `reset`, `view`: a person using the VM.
    Interactive,
    /// `distrohop test` and the scenario's own calls.
    Test,
}

impl Use {
    /// The use of a command that boots a VM: test under `distrohop test`, else `default`.
    pub fn current(default: Use) -> Use {
        if std::env::var_os(TEST_VAR).is_some() {
            Use::Test
        } else {
            default
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Use::Interactive => "interactive (run, reset, view, build)",
            Use::Test => "test (distrohop test)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Vm,
    Interactive,
    Test,
    /// The machine's own keys.
    Host,
}

const SECTIONS: [Section; 4] = [
    Section::Vm,
    Section::Interactive,
    Section::Test,
    Section::Host,
];

impl Section {
    fn name(self) -> &'static str {
        match self {
            Section::Vm => "vm",
            Section::Interactive => "interactive",
            Section::Test => "test",
            Section::Host => "host",
        }
    }

    fn parse(s: &str) -> Option<Section> {
        SECTIONS.into_iter().find(|x| x.name() == s)
    }

    fn of(u: Use) -> Section {
        match u {
            Use::Interactive => Section::Interactive,
            Use::Test => Section::Test,
        }
    }

    /// Whether `k` may be set in this section: [vm] holds the keys of both uses.
    fn holds(self, k: &Key) -> bool {
        match self {
            Section::Vm => {
                k.default_for(Use::Interactive).is_some() && k.default_for(Use::Test).is_some()
            }
            Section::Interactive => k.default_for(Use::Interactive).is_some(),
            Section::Test => k.default_for(Use::Test).is_some(),
            Section::Host => matches!(k.defaults, Defaults::Host(_)),
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Bool,
    OneOf(&'static [&'static str]),
    /// A whole number, at least this.
    Int(u32),
    /// An absolute path.
    Path,
}

/// Where a key is set, with its built-in defaults.
#[derive(Clone, Copy)]
enum Defaults {
    /// A key of a target's VM, per use and per target: each use's default, `None` when
    /// the key is not one of that use.
    Vm(Option<&'static str>, Option<&'static str>),
    /// A key of a use, for every target: [vm], [interactive] and [test] only.
    Use(&'static str, &'static str),
    /// Machine-wide: [host] only; `None`: looked up ([`crate::tools`]).
    Host(Option<&'static str>),
}

struct Key {
    name: &'static str,
    kind: Kind,
    defaults: Defaults,
}

const KEYS: &[Key] = &[
    Key {
        name: "sound",
        kind: Kind::OneOf(&["viewer", "off"]),
        defaults: Defaults::Vm(Some("viewer"), Some("viewer")),
    },
    Key {
        name: "clipboard",
        kind: Kind::Bool,
        defaults: Defaults::Vm(Some("true"), Some("true")),
    },
    Key {
        name: "usb_redirect",
        kind: Kind::Bool,
        defaults: Defaults::Vm(Some("true"), Some("true")),
    },
    Key {
        name: "desktop_tweaks",
        kind: Kind::Bool,
        defaults: Defaults::Vm(Some("false"), Some("true")),
    },
    Key {
        name: "viewer",
        kind: Kind::OneOf(&["virt-manager", "remote-viewer"]),
        defaults: Defaults::Vm(Some("virt-manager"), None),
    },
    Key {
        name: "overlay",
        kind: Kind::OneOf(&["own", "shared"]),
        defaults: Defaults::Vm(None, Some("own")),
    },
    Key {
        name: "memory",
        kind: Kind::Int(1024),
        defaults: Defaults::Vm(Some("4096"), Some("4096")),
    },
    Key {
        name: "cpus",
        kind: Kind::Int(1),
        defaults: Defaults::Vm(Some("4"), Some("4")),
    },
    Key {
        name: "when_busy",
        kind: Kind::OneOf(&["wait", "fail"]),
        defaults: Defaults::Use("fail", "wait"),
    },
    Key {
        name: "wait_limit",
        kind: Kind::Int(1),
        defaults: Defaults::Use("60", "60"),
    },
    Key {
        name: "other_vms",
        kind: Kind::OneOf(&["busy", "warn", "ignore"]),
        defaults: Defaults::Use("warn", "busy"),
    },
    Key {
        name: "max_vms",
        kind: Kind::Int(1),
        defaults: Defaults::Host(Some("1")),
    },
    Key {
        name: "qemu_system",
        kind: Kind::Path,
        defaults: Defaults::Host(None),
    },
    Key {
        name: "qemu_img",
        kind: Kind::Path,
        defaults: Defaults::Host(None),
    },
    Key {
        name: "passt",
        kind: Kind::Path,
        defaults: Defaults::Host(None),
    },
    Key {
        name: "ovmf_code",
        kind: Kind::Path,
        defaults: Defaults::Host(None),
    },
    Key {
        name: "ovmf_vars",
        kind: Kind::Path,
        defaults: Defaults::Host(None),
    },
];

impl Key {
    fn default_for(&self, u: Use) -> Option<&'static str> {
        match (self.defaults, u) {
            (Defaults::Vm(i, _), Use::Interactive) => i,
            (Defaults::Vm(_, t), Use::Test) => t,
            (Defaults::Use(i, _), Use::Interactive) => Some(i),
            (Defaults::Use(_, t), Use::Test) => Some(t),
            (Defaults::Host(_), _) => None,
        }
    }

    /// The value as distrohop keeps it (`true`, `viewer`), or what is wrong with it.
    fn check(&self, v: &toml::Value) -> Result<String, String> {
        match (self.kind, v) {
            (Kind::Bool, toml::Value::Boolean(b)) => Ok(b.to_string()),
            (Kind::Bool, _) => Err(format!("{} must be true or false, not {v}", self.name)),
            (Kind::Int(min), toml::Value::Integer(n))
                if (i64::from(min)..=i64::from(u32::MAX)).contains(n) =>
            {
                Ok(n.to_string())
            }
            (Kind::Int(min), _) => Err(format!(
                "{} must be a whole number, {min} or more, not {v}",
                self.name
            )),
            (Kind::OneOf(choices), toml::Value::String(s)) if choices.contains(&s.as_str()) => {
                Ok(s.clone())
            }
            (Kind::Path, toml::Value::String(s)) if s.starts_with('/') => Ok(s.clone()),
            (Kind::Path, _) => Err(format!("{} must be an absolute path, not {v}", self.name)),
            (Kind::OneOf(choices), _) => {
                let quoted: Vec<String> = choices.iter().map(|c| format!("{c:?}")).collect();
                Err(format!(
                    "{} must be {}, not {v}",
                    self.name,
                    quoted.join(" or ")
                ))
            }
        }
    }
}

fn key(name: &str) -> Option<&'static Key> {
    KEYS.iter().find(|k| k.name == name)
}

/// The values one place sets ([`Config`]'s file, a target's tables, the flags), by section.
#[derive(Debug, Default)]
struct Layer([BTreeMap<&'static str, String>; 4]);

impl Layer {
    fn get(&self, s: Section, key: &str) -> Option<&String> {
        self.0[s as usize].get(key)
    }

    fn set(&mut self, s: Section, key: &'static str, value: String) {
        self.0[s as usize].insert(key, value);
    }

    /// Reads one section's table; `place` names it in errors (`[vm]`). `of_target`: a
    /// target's own section, which takes only the keys of its VM.
    fn read(
        &mut self,
        s: Section,
        place: &str,
        table: &toml::Value,
        of_target: bool,
    ) -> Result<()> {
        let Some(table) = table.as_table() else {
            bail!("{place} must be a table");
        };
        let takes = |k: &Key| s.holds(k) && (!of_target || matches!(k.defaults, Defaults::Vm(..)));
        for (name, value) in table {
            let k = match key(name) {
                Some(k) if takes(k) => k,
                Some(k) if s.holds(k) => {
                    bail!(
                        "{place} {name}: not a key of a target; it goes in [vm], [interactive] \
                         or [test]"
                    )
                }
                Some(k) => {
                    let home: Vec<String> = SECTIONS
                        .iter()
                        .filter(|x| x.holds(k))
                        .map(|x| format!("[{}]", x.name()))
                        .collect();
                    bail!(
                        "{place} {name}: not a key of {place}; it goes in {}",
                        home.join(" or ")
                    )
                }
                None => {
                    let keys: Vec<&str> =
                        KEYS.iter().filter(|k| takes(k)).map(|k| k.name).collect();
                    bail!(
                        "{place} {name}: unknown key; {place} takes {}",
                        keys.join(", ")
                    )
                }
            };
            let v = k.check(value).map_err(|e| anyhow::anyhow!("{place} {e}"))?;
            self.set(s, k.name, v);
        }
        Ok(())
    }
}

/// Every value a VM is set up with, for one target and use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// sound = "viewer": an HDA card that only a SPICE client hears.
    pub sound: bool,
    pub clipboard: bool,
    pub usb_redirect: bool,
    pub desktop_tweaks: bool,
    /// test.overlay = "own".
    pub own_overlay: bool,
    /// What `view` opens.
    pub viewer: String,
    pub memory_mib: u32,
    pub cpus: u32,
    /// How the VM gets its slot ([`crate::onevm`]).
    pub queue: Queue,
    /// [host]'s paths of QEMU, passt and the firmware; the rest are looked up at boot.
    pub tool_paths: Overrides,
}

impl Settings {
    /// What the VM's SPICE display offers a client.
    pub fn spice(&self) -> Spice {
        Spice {
            sound: self.sound,
            agent: self.clipboard,
            usb_redirect: self.usb_redirect,
        }
    }

    pub fn size(&self) -> Size {
        Size {
            memory_mib: self.memory_mib,
            vcpus: self.cpus,
        }
    }

    /// Refuses a VM bigger than `host`; a warning when less memory is free than it gets.
    pub fn fits(&self, host: &Host) -> Result<Option<String>> {
        let hint = "`distrohop config TARGET` shows where it is set";
        if u64::from(self.memory_mib) > host.total_mib {
            bail!(
                "memory = {} is more than this host's {} MiB; {hint}",
                self.memory_mib,
                host.total_mib
            );
        }
        if self.cpus > host.cpus {
            bail!(
                "cpus = {} is more than this host's {} CPUs; {hint}",
                self.cpus,
                host.cpus
            );
        }
        Ok((u64::from(self.memory_mib) > host.available_mib).then(|| {
            format!(
                "{} MiB of memory is free on this host, less than the {} MiB the VM gets \
                 (memory); the host may swap",
                host.available_mib, self.memory_mib
            )
        }))
    }

    /// [`Settings::fits`] on this host, its warning once per command.
    pub fn check_host(&self) -> Result<()> {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if let Some(w) = self.fits(&Host::read()?)?
            && !WARNED.swap(true, Ordering::SeqCst)
        {
            eprintln!("warning: {w}");
        }
        Ok(())
    }
}

/// The host's memory (`/proc/meminfo`) and CPUs.
pub struct Host {
    pub total_mib: u64,
    pub available_mib: u64,
    pub cpus: u32,
}

impl Host {
    pub fn read() -> Result<Host> {
        let text = std::fs::read_to_string("/proc/meminfo").context("reading /proc/meminfo")?;
        let kib = |name: &str| {
            text.lines().find_map(|l| {
                let v = l.strip_prefix(name)?.strip_prefix(':')?.trim();
                v.strip_suffix("kB")?.trim().parse::<u64>().ok()
            })
        };
        let (Some(total), Some(available)) = (kib("MemTotal"), kib("MemAvailable")) else {
            bail!("/proc/meminfo has no MemTotal or MemAvailable");
        };
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        Ok(Host {
            total_mib: total / 1024,
            available_mib: available / 1024,
            cpus: u32::try_from(cpus).unwrap_or(u32::MAX),
        })
    }
}

/// One effective value and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub key: &'static str,
    pub value: String,
    /// `built-in`, `file [vm]`, `target [target.NAME.test]` or `flag --set test.KEY`.
    pub source: String,
}

/// The settings file and the command's `--set` values, checked.
#[derive(Debug)]
pub struct Config {
    path: PathBuf,
    exists: bool,
    file: Layer,
    targets: BTreeMap<String, Layer>,
    /// The file's `[target.NAME]` sections for targets not in the catalog, unread.
    ignored: Vec<String>,
    flags: Layer,
}

/// Another settings file in place of the user's, for this command only.
pub const CONFIG_VAR: &str = "DISTROHOP_CONFIG";

/// [`CONFIG_VAR`], else `$XDG_CONFIG_HOME/distrohop/config.toml`.
pub fn path() -> Result<PathBuf> {
    match std::env::var_os(CONFIG_VAR) {
        Some(p) if !p.is_empty() => Ok(PathBuf::from(p)),
        _ => Ok(crate::paths::config_root()?.join("config.toml")),
    }
}

impl Config {
    /// Reads the file (when there is one) and `sets` (`SECTION.KEY=VALUE`), refusing
    /// unknown keys and bad values; the sections of targets not in `targets` get a
    /// warning and are ignored. Under a test, the test's `--set` values ([`SET_VAR`])
    /// come before `sets`.
    pub fn load(targets: &[&str], sets: &[String]) -> Result<Config> {
        let path = path()?;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut all: Vec<String> = Vec::new();
        if std::env::var_os(TEST_VAR).is_some()
            && let Ok(inherited) = std::env::var(SET_VAR)
        {
            all.extend(
                inherited
                    .lines()
                    .filter(|l| !l.is_empty())
                    .map(String::from),
            );
        }
        all.extend(sets.iter().cloned());
        let c = Config::parse(&path, text.as_deref(), targets, &all)?;
        if !c.ignored.is_empty() {
            let sections: Vec<String> = c.ignored.iter().map(|t| format!("[target.{t}]")).collect();
            eprintln!(
                "warning: {}: ignoring {}: no such target; targets: {}",
                path.display(),
                sections.join(", "),
                targets.join(", ")
            );
        }
        Ok(c)
    }

    fn parse(path: &Path, text: Option<&str>, targets: &[&str], sets: &[String]) -> Result<Config> {
        let mut c = Config {
            path: path.to_path_buf(),
            exists: text.is_some(),
            file: Layer::default(),
            targets: BTreeMap::new(),
            ignored: Vec::new(),
            flags: Layer::default(),
        };
        if let Some(text) = text {
            c.read_file(text, targets)
                .with_context(|| format!("{}", path.display()))?;
        }
        for set in sets {
            read_set(&mut c.flags, set).with_context(|| format!("--set {set}"))?;
        }
        Ok(c)
    }

    fn read_file(&mut self, text: &str, targets: &[&str]) -> Result<()> {
        let table: toml::Table = toml::from_str(text)?;
        for (name, value) in &table {
            if let Some(s) = Section::parse(name) {
                self.file.read(s, &format!("[{name}]"), value, false)?;
                continue;
            }
            if name != "target" {
                if key(name).is_some() {
                    bail!("{name}: a key goes in a section: [vm], [interactive], [test] or [host]");
                }
                bail!(
                    "[{name}]: unknown section; sections: [vm], [interactive], [test], [host], \
                     [target.NAME.vm|interactive|test]"
                );
            }
            let Some(per_target) = value.as_table() else {
                bail!("target must be a table: [target.NAME.vm|interactive|test]");
            };
            for (t, sections) in per_target {
                // Another targets file, or a target a later release dropped.
                if !targets.contains(&t.as_str()) {
                    self.ignored.push(t.clone());
                    continue;
                }
                let Some(sections) = sections.as_table() else {
                    bail!("[target.{t}] must be a table");
                };
                let mut layer = Layer::default();
                for (name, value) in sections {
                    let place = format!("[target.{t}.{name}]");
                    let Some(s) = Section::parse(name).filter(|s| *s != Section::Host) else {
                        bail!(
                            "{place}: unknown section; a target takes [target.{t}.vm], \
                             [target.{t}.interactive] and [target.{t}.test]"
                        );
                    };
                    layer.read(s, &place, value, true)?;
                }
                self.targets.insert(t.clone(), layer);
            }
        }
        Ok(())
    }

    /// Every key of use `u`, for `target` (`None`: before any target's own values).
    pub fn entries(&self, target: Option<&str>, u: Use) -> Vec<Entry> {
        let own = Section::of(u);
        let per_target = target.and_then(|t| self.targets.get(t).map(|l| (t, l)));
        let mut out = Vec::new();
        for k in KEYS {
            let Some(default) = k.default_for(u) else {
                continue;
            };
            let mut e = Entry {
                key: k.name,
                value: default.to_string(),
                source: "built-in".to_string(),
            };
            for s in [Section::Vm, own] {
                if let Some(v) = self.file.get(s, k.name) {
                    e.value = v.clone();
                    e.source = format!("file [{}]", s.name());
                }
            }
            if let Some((t, layer)) = per_target {
                for s in [Section::Vm, own] {
                    if let Some(v) = layer.get(s, k.name) {
                        e.value = v.clone();
                        e.source = format!("target [target.{t}.{}]", s.name());
                    }
                }
            }
            for s in [Section::Vm, own] {
                if let Some(v) = self.flags.get(s, k.name) {
                    e.value = v.clone();
                    e.source = format!("flag --set {}.{}", s.name(), k.name);
                }
            }
            out.push(e);
        }
        out
    }

    /// Every [host] key: the machine's, the same for every use and target.
    pub fn host_entries(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        for k in KEYS {
            let Defaults::Host(default) = k.defaults else {
                continue;
            };
            let mut e = Entry {
                key: k.name,
                value: default.unwrap_or_default().to_string(),
                source: "built-in".to_string(),
            };
            if let Some(v) = self.file.get(Section::Host, k.name) {
                e.value = v.clone();
                e.source = "file [host]".to_string();
            }
            if let Some(v) = self.flags.get(Section::Host, k.name) {
                e.value = v.clone();
                e.source = format!("flag --set host.{}", k.name);
            }
            out.push(e);
        }
        out
    }

    /// The settings of `target`'s VM for use `u`.
    pub fn settings(&self, target: &str, u: Use) -> Settings {
        let entries = self.entries(Some(target), u);
        let value = |name: &str| -> String {
            entries
                .iter()
                .find(|e| e.key == name)
                .map(|e| e.value.clone())
                // A key of the other use only (viewer under test): its default.
                .or_else(|| {
                    key(name).and_then(|k| {
                        k.default_for(Use::Interactive)
                            .or(k.default_for(Use::Test))
                            .map(String::from)
                    })
                })
                .unwrap_or_default()
        };
        Settings {
            sound: value("sound") == "viewer",
            clipboard: value("clipboard") == "true",
            usb_redirect: value("usb_redirect") == "true",
            desktop_tweaks: value("desktop_tweaks") == "true",
            own_overlay: value("overlay") == "own",
            viewer: value("viewer"),
            memory_mib: value("memory").parse().unwrap_or_default(),
            cpus: value("cpus").parse().unwrap_or_default(),
            queue: self.queue(u),
            tool_paths: self.tool_paths(),
        }
    }

    /// The tools' paths [host] sets.
    pub fn tool_paths(&self) -> Overrides {
        let entries = self.host_entries();
        let set = |name: &str| {
            entries
                .iter()
                .find(|e| e.key == name && !e.value.is_empty())
                .map(|e| PathBuf::from(&e.value))
        };
        Overrides {
            qemu_system: set("qemu_system"),
            qemu_img: set("qemu_img"),
            passt: set("passt"),
            ovmf_code: set("ovmf_code"),
            ovmf_vars: set("ovmf_vars"),
        }
    }

    /// How a VM of use `u` gets its slot.
    pub fn queue(&self, u: Use) -> Queue {
        let entries: Vec<Entry> = self
            .entries(None, u)
            .into_iter()
            .chain(self.host_entries())
            .collect();
        let value = |name: &str| {
            entries
                .iter()
                .find(|e| e.key == name)
                .map_or("", |e| e.value.as_str())
        };
        let minutes: u64 = value("wait_limit").parse().unwrap_or_default();
        Queue {
            section: Section::of(u).name(),
            max_vms: value("max_vms").parse().unwrap_or(1),
            wait: (value("when_busy") == "wait").then(|| Duration::from_secs(60 * minutes)),
            other_vms: match value("other_vms") {
                "busy" => OtherVms::Busy,
                "ignore" => OtherVms::Ignore,
                _ => OtherVms::Warn,
            },
        }
    }

    /// What `distrohop config [TARGET]` prints.
    pub fn report(&self, target: Option<&str>) -> String {
        let mut out = format!(
            "config file: {} ({})\n",
            self.path.display(),
            if self.exists { "read" } else { "none" }
        );
        let blocks = [Use::Interactive, Use::Test].map(|u| {
            let head = match target {
                Some(t) => format!("{t}, {}:", u.describe()),
                None => format!("{}, before any target's own values:", u.describe()),
            };
            (head, self.entries(target, u))
        });
        // The tools' paths: as set, else as looked up.
        let found = self.tool_paths().lookup();
        let descriptor = found
            .firmware
            .as_ref()
            .ok()
            .and_then(|f| f.descriptor.as_ref());
        let mut host = self.host_entries();
        for e in &mut host {
            match (found.path(e.key), e.value.is_empty()) {
                (Some(Ok(path)), unset) => {
                    e.value = path.display().to_string();
                    if unset {
                        e.source = match (descriptor, e.key) {
                            (Some(d), "ovmf_code" | "ovmf_vars") => {
                                format!("looked up: descriptor {}", d.display())
                            }
                            _ => "looked up".to_string(),
                        };
                    }
                }
                (Some(Err(())), true) => {
                    e.value = "-".to_string();
                    e.source = "not found: see below".to_string();
                }
                _ => {}
            }
        }
        let host = ("machine-wide ([host]):".to_string(), host);
        for (head, entries) in blocks.into_iter().chain([host]) {
            out.push_str(&format!("\n{head}\n"));
            let w = entries.iter().map(|e| e.key.len()).max().unwrap_or(0);
            let wv = entries.iter().map(|e| e.value.len()).max().unwrap_or(0);
            for e in entries {
                out.push_str(&format!("  {:w$}  {:wv$}  {}\n", e.key, e.value, e.source));
            }
        }
        if let Err(e) = found.tools() {
            out.push_str(&format!(
                "\nnot found:\n  {}\n",
                format!("{e:#}").replace('\n', "\n  ")
            ));
        }
        if target.is_none() && !self.targets.is_empty() {
            let names: Vec<&str> = self.targets.keys().map(String::as_str).collect();
            out.push_str(&format!(
                "\ntargets with values of their own: {} (`distrohop config TARGET`)\n",
                names.join(", ")
            ));
        }
        out
    }
}

/// One `--set SECTION.KEY=VALUE`.
fn read_set(flags: &mut Layer, set: &str) -> Result<()> {
    let Some((name, raw)) = set.split_once('=') else {
        bail!("takes SECTION.KEY=VALUE, like interactive.sound=off");
    };
    let Some((section, name)) = name.trim().split_once('.') else {
        bail!("takes SECTION.KEY=VALUE, like interactive.sound=off");
    };
    let Some(s) = Section::parse(section) else {
        bail!("{section}: unknown section; SECTION is vm, interactive, test or host");
    };
    let raw = raw.trim();
    let value = match key(name).map(|k| k.kind) {
        Some(Kind::Bool) => match raw {
            "true" => toml::Value::Boolean(true),
            "false" => toml::Value::Boolean(false),
            _ => toml::Value::String(raw.to_string()),
        },
        Some(Kind::Int(_)) => raw.parse().map_or_else(
            |_| toml::Value::String(raw.to_string()),
            toml::Value::Integer,
        ),
        _ => toml::Value::String(raw.trim_matches('"').to_string()),
    };
    let mut table = toml::Table::new();
    table.insert(name.to_string(), value);
    flags.read(
        s,
        &format!("[{section}]"),
        &toml::Value::Table(table),
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guest::Tty;
    use crate::paths::TargetDirs;
    use crate::targets::{Catalog, Target};

    /// Each row: the file (`None`: no file), the `--set` values, then for one target
    /// (`None`: before targets) and use, the key's value and source; or the error's
    /// fragments. File errors name the file and the key.
    #[test]
    fn config_layers_and_validation() {
        let path = Path::new("/c/distrohop/config.toml");
        let targets = ["ubuntu-gnome", "arch-sway"];
        type Want = Result<
            (
                Option<&'static str>,
                Use,
                &'static str,
                &'static str,
                &'static str,
            ),
            &'static [&'static str],
        >;
        let rows: Vec<(&str, Option<&str>, &[&str], Want)> = vec![
            (
                "no file: built-in, interactive tweaks off",
                None,
                &[],
                Ok((
                    Some("ubuntu-gnome"),
                    Use::Interactive,
                    "desktop_tweaks",
                    "false",
                    "built-in",
                )),
            ),
            (
                "no file: test tweaks on",
                None,
                &[],
                Ok((
                    Some("ubuntu-gnome"),
                    Use::Test,
                    "desktop_tweaks",
                    "true",
                    "built-in",
                )),
            ),
            (
                "no file: test overlay own",
                None,
                &[],
                Ok((None, Use::Test, "overlay", "own", "built-in")),
            ),
            (
                "[vm] for both uses",
                Some("[vm]\nsound = \"off\"\n"),
                &[],
                Ok((Some("arch-sway"), Use::Test, "sound", "off", "file [vm]")),
            ),
            (
                "[test] over [vm]",
                Some("[vm]\nsound = \"off\"\n[test]\nsound = \"viewer\"\n"),
                &[],
                Ok((None, Use::Test, "sound", "viewer", "file [test]")),
            ),
            (
                "target [vm] over the file's [interactive]",
                Some(
                    "[interactive]\nclipboard = false\n[target.ubuntu-gnome.vm]\nclipboard = true\n",
                ),
                &[],
                Ok((
                    Some("ubuntu-gnome"),
                    Use::Interactive,
                    "clipboard",
                    "true",
                    "target [target.ubuntu-gnome.vm]",
                )),
            ),
            (
                "another target's values do not apply",
                Some("[target.ubuntu-gnome.interactive]\nviewer = \"remote-viewer\"\n"),
                &[],
                Ok((
                    Some("arch-sway"),
                    Use::Interactive,
                    "viewer",
                    "virt-manager",
                    "built-in",
                )),
            ),
            (
                "--set over the target's values",
                Some("[target.ubuntu-gnome.interactive]\nsound = \"off\"\n"),
                &["interactive.sound=viewer"],
                Ok((
                    Some("ubuntu-gnome"),
                    Use::Interactive,
                    "sound",
                    "viewer",
                    "flag --set interactive.sound",
                )),
            ),
            (
                "--set of the use over --set vm, whatever the order",
                None,
                &["test.usb_redirect=false", "vm.usb_redirect=true"],
                Ok((
                    None,
                    Use::Test,
                    "usb_redirect",
                    "false",
                    "flag --set test.usb_redirect",
                )),
            ),
            (
                "--set with a quoted value",
                None,
                &["test.overlay=\"shared\""],
                Ok((
                    None,
                    Use::Test,
                    "overlay",
                    "shared",
                    "flag --set test.overlay",
                )),
            ),
            (
                "unknown key",
                Some("[vm]\nsond = \"off\"\n"),
                &[],
                Err(&["config.toml", "[vm] sond: unknown key"]),
            ),
            (
                "bad value",
                Some("[interactive]\nsound = \"loud\"\n"),
                &[],
                Err(&[
                    "config.toml",
                    "[interactive] sound must be \"viewer\" or \"off\"",
                ]),
            ),
            (
                "a bool as a string",
                Some("[vm]\nclipboard = \"yes\"\n"),
                &[],
                Err(&["config.toml", "[vm] clipboard must be true or false"]),
            ),
            (
                "a key of one use in [vm]",
                Some("[vm]\noverlay = \"shared\"\n"),
                &[],
                Err(&[
                    "config.toml",
                    "[vm] overlay: not a key of [vm]; it goes in [test]",
                ]),
            ),
            (
                "a key outside a section",
                Some("sound = \"off\"\n"),
                &[],
                Err(&["config.toml", "sound: a key goes in a section"]),
            ),
            (
                "unknown section",
                Some("[vms]\n"),
                &[],
                Err(&["config.toml", "[vms]: unknown section"]),
            ),
            (
                "a target not in the catalog: ignored, bad keys too",
                Some("[target.ubuntu.vm]\nsound = \"off\"\nsond = 1\n"),
                &[],
                Ok((Some("ubuntu"), Use::Test, "sound", "viewer", "built-in")),
            ),
            (
                "bad key in a target's section",
                Some("[target.arch-sway.test]\nviewer = \"remote-viewer\"\n"),
                &[],
                Err(&["config.toml", "[target.arch-sway.test] viewer: not a key"]),
            ),
            (
                "unknown section in a target",
                Some("[target.arch-sway.run]\n"),
                &[],
                Err(&["config.toml", "[target.arch-sway.run]: unknown section"]),
            ),
            ("not TOML", Some("[vm\n"), &[], Err(&["config.toml"])),
            (
                "--set without a value",
                None,
                &["vm.sound"],
                Err(&["--set vm.sound", "SECTION.KEY=VALUE"]),
            ),
            (
                "--set unknown section",
                None,
                &["run.sound=off"],
                Err(&["--set run.sound=off", "unknown section"]),
            ),
            (
                "--set bad value",
                None,
                &["vm.clipboard=yes"],
                Err(&["--set vm.clipboard=yes", "true or false"]),
            ),
            (
                "--set unknown key",
                None,
                &["test.tweaks=true"],
                Err(&["--set test.tweaks=true", "[test] tweaks: unknown key"]),
            ),
            (
                "--set a number",
                None,
                &["vm.memory=2048"],
                Ok((
                    Some("arch-sway"),
                    Use::Test,
                    "memory",
                    "2048",
                    "flag --set vm.memory",
                )),
            ),
            (
                "a number in a target's section",
                Some("[target.arch-sway.test]\ncpus = 8\n"),
                &[],
                Ok((
                    Some("arch-sway"),
                    Use::Test,
                    "cpus",
                    "8",
                    "target [target.arch-sway.test]",
                )),
            ),
            (
                "a number below its floor",
                Some("[vm]\nmemory = 512\n"),
                &[],
                Err(&[
                    "config.toml",
                    "[vm] memory must be a whole number, 1024 or more, not 512",
                ]),
            ),
            (
                "--set a number that is not one",
                None,
                &["test.cpus=two"],
                Err(&[
                    "--set test.cpus=two",
                    "cpus must be a whole number, 1 or more",
                ]),
            ),
            (
                "a use's key in [vm]",
                Some("[vm]\nwhen_busy = \"wait\"\n"),
                &[],
                Ok((None, Use::Interactive, "when_busy", "wait", "file [vm]")),
            ),
            (
                "a use's key in a target's section",
                Some("[target.arch-sway.test]\nwhen_busy = \"fail\"\n"),
                &[],
                Err(&[
                    "config.toml",
                    "[target.arch-sway.test] when_busy: not a key of a target",
                ]),
            ),
            (
                "[host] for every use and target",
                Some("[host]\nmax_vms = 2\n"),
                &[],
                Ok((Some("arch-sway"), Use::Test, "max_vms", "2", "file [host]")),
            ),
            (
                "--set host over [host]",
                Some("[host]\nmax_vms = 2\n"),
                &["host.max_vms=3"],
                Ok((
                    None,
                    Use::Interactive,
                    "max_vms",
                    "3",
                    "flag --set host.max_vms",
                )),
            ),
            (
                "a machine key in [vm]",
                Some("[vm]\nmax_vms = 2\n"),
                &[],
                Err(&[
                    "config.toml",
                    "[vm] max_vms: not a key of [vm]; it goes in [host]",
                ]),
            ),
            (
                "[host] in a target",
                Some("[target.arch-sway.host]\nmax_vms = 2\n"),
                &[],
                Err(&["config.toml", "[target.arch-sway.host]: unknown section"]),
            ),
            (
                "a tool's path by --set",
                None,
                &["host.qemu_img=/opt/qemu/bin/qemu-img"],
                Ok((
                    None,
                    Use::Test,
                    "qemu_img",
                    "/opt/qemu/bin/qemu-img",
                    "flag --set host.qemu_img",
                )),
            ),
            (
                "a tool's path that is not absolute",
                Some("[host]\novmf_code = \"OVMF_CODE.fd\"\n"),
                &[],
                Err(&[
                    "config.toml",
                    "[host] ovmf_code must be an absolute path, not \"OVMF_CODE.fd\"",
                ]),
            ),
        ];
        for (row, text, sets, want) in rows {
            let sets: Vec<String> = sets.iter().map(|s| s.to_string()).collect();
            let got = Config::parse(path, text, &targets, &sets);
            match (want, got) {
                (Ok((target, u, k, value, source)), Ok(c)) => {
                    let e = c
                        .entries(target, u)
                        .into_iter()
                        .chain(c.host_entries())
                        .find(|e| e.key == k)
                        .unwrap_or_else(|| panic!("{row}: no {k}"));
                    assert_eq!(
                        (e.value.as_str(), e.source.as_str()),
                        (value, source),
                        "{row}"
                    );
                }
                (Ok(_), Err(e)) => panic!("{row}: want Ok, got error: {e:#}"),
                (Err(frags), Ok(_)) => panic!("{row}: want an error with {frags:?}, got Ok"),
                (Err(frags), Err(e)) => {
                    let msg = format!("{e:#}");
                    for f in frags {
                        assert!(msg.contains(f), "{row}: error {msg:?} lacks {f:?}");
                    }
                }
            }
        }
        // `distrohop config --help` names every key, its values and its defaults, under
        // the heading of where it is set.
        for k in KEYS {
            let show = |v: &str| match k.kind {
                Kind::OneOf(_) => format!("{v:?}"),
                _ => v.to_string(),
            };
            let choices = match k.kind {
                Kind::Bool => "true | false".to_string(),
                Kind::OneOf(c) => c.iter().map(|v| show(v)).collect::<Vec<_>>().join(" | "),
                Kind::Int(min) => format!("{min} or more"),
                Kind::Path => "\"FILE\"".to_string(),
            };
            let defaults = match k.defaults {
                Defaults::Vm(Some(i), Some(t)) | Defaults::Use(i, t) => {
                    format!("({}, {})", show(i), show(t))
                }
                Defaults::Vm(Some(i), None) => format!("([interactive] only: {})", show(i)),
                Defaults::Vm(None, Some(t)) => format!("([test] only: {})", show(t)),
                Defaults::Vm(None, None) => panic!("{}: a key of no use", k.name),
                Defaults::Host(h) => {
                    format!("([host] only: {})", h.map_or("looked up".to_string(), show))
                }
            };
            let heading = match k.defaults {
                Defaults::Vm(..) => "Keys of a target's VM",
                Defaults::Use(..) => "Keys of a use",
                Defaults::Host(_) => "Machine-wide keys",
            };
            let start = format!("  {} = {choices} ", k.name);
            let at = REFERENCE
                .lines()
                .position(|l| l.starts_with(&start) && l.ends_with(&defaults))
                .unwrap_or_else(|| panic!("REFERENCE lacks a line `{start}... {defaults}`"));
            let under = REFERENCE
                .lines()
                .take(at)
                .filter(|l| !l.is_empty() && !l.starts_with(' '))
                .last();
            assert!(
                under.is_some_and(|h| h.starts_with(heading)),
                "{}: under {under:?}, not {heading:?}",
                k.name
            );
        }
    }

    /// Each row: the VM's memory and cpus on a host with 16384 MiB (12288 free) and 8
    /// CPUs, then no warning, a warning or the error, by a fragment.
    #[test]
    fn vm_size_fits_host() {
        let host = Host {
            total_mib: 16384,
            available_mib: 12288,
            cpus: 8,
        };
        type Want = Result<Option<&'static str>, &'static str>;
        let rows: [(&str, &[&str], Want); 4] = [
            ("built-in", &[], Ok(None)),
            (
                "more than is free: a warning",
                &["vm.memory=14336"],
                Ok(Some("12288 MiB of memory is free")),
            ),
            (
                "more memory than the host has",
                &["vm.memory=16385"],
                Err("memory = 16385 is more than this host's 16384 MiB"),
            ),
            (
                "more CPUs than the host has",
                &["vm.cpus=9"],
                Err("cpus = 9 is more than this host's 8 CPUs"),
            ),
        ];
        for (row, sets, want) in rows {
            let sets: Vec<String> = sets.iter().map(|s| s.to_string()).collect();
            let c = Config::parse(Path::new("/c/config.toml"), None, &["x"], &sets)
                .unwrap_or_else(|e| panic!("{row}: {e:#}"));
            match (c.settings("x", Use::Test).fits(&host), want) {
                (Ok(None), Ok(None)) => {}
                (Ok(Some(w)), Ok(Some(f))) => assert!(w.contains(f), "{row}: {w:?} lacks {f:?}"),
                (Err(e), Err(f)) => {
                    assert!(format!("{e:#}").contains(f), "{row}: {e:#} lacks {f:?}")
                }
                (got, _) => panic!("{row}: got {got:?}, want {want:?}"),
            }
        }
    }

    /// Each row: the `--set` values, then the VM a test boots: its domain, run
    /// directory, console log and tty server. Only "shared" reaches the target's own run.
    #[test]
    fn test_vm_isolation() {
        let x = Target {
            name: "x".to_string(),
            ..Catalog::load(None).unwrap().targets[0].clone()
        };
        let rows: [(&str, &[&str], [&str; 4]); 2] = [
            (
                "built-in",
                &[],
                [
                    "distrohop-x-test",
                    "run-test",
                    "console-test.log",
                    "distrohop-x-test",
                ],
            ),
            (
                "--set test.overlay=shared",
                &["test.overlay=shared"],
                ["distrohop-x", "run", "console.log", "distrohop-x"],
            ),
        ];
        let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
        for (row, sets, want) in rows {
            let sets: Vec<String> = sets.iter().map(|s| s.to_string()).collect();
            let c = Config::parse(Path::new("/c/config.toml"), None, &["x"], &sets)
                .unwrap_or_else(|e| panic!("{row}: {e:#}"));
            let vm = crate::test_vm(&x, &c.settings("x", Use::Test));
            let dirs = TargetDirs::of(&vm).unwrap_or_else(|e| panic!("{row}: {e:#}"));
            let got = [
                vm.domain(),
                name(&dirs.run),
                name(&dirs.console_log),
                Tty::new(&vm).socket,
            ];
            assert_eq!(got, want, "{row}");
        }
    }
}
