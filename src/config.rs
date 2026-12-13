//! Settings: how a target's VM is set up, by who uses it. The keys, their values and
//! defaults are [`REFERENCE`], which is also `distrohop config --help`.
//!
//! A value comes from the last layer that sets it: the built-in default, the file's
//! sections, the target's own sections in the file, then `--set` on the command line.
//! A scenario's own distrohop calls under `distrohop test` are test use ([`TEST_VAR`]),
//! with the test's `--set` values ([`SET_VAR`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::libvirt::Spice;

/// The key reference, shown by `distrohop config --help`.
pub const REFERENCE: &str = "\
Print the settings a target's VM gets, and where each value comes from.

Settings depend on who uses the VM: a person (`run`, `reset`, `view`: interactive use)
or a test (`distrohop test` and the scenario's own distrohop calls under it).

The file is $XDG_CONFIG_HOME/distrohop/config.toml (~/.config/distrohop/config.toml),
optional; DISTROHOP_CONFIG=FILE reads another one instead. A value comes from the last of
these that sets it:
  1. the built-in default;
  2. [vm] (both uses), then [interactive] or [test];
  3. [target.NAME.vm], then [target.NAME.interactive] or [target.NAME.test];
  4. --set SECTION.KEY=VALUE on run, reset, view, test and config (SECTION: vm,
     interactive or test; vm first, then the use's own).
An unknown key or a bad value is refused, naming the file and the key; a
[target.NAME] section for a target that doesn't exist is skipped with a warning.

Keys (interactive default, test default):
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
      Idle blanking, the lock screen and display sleep off, GNOME's overview closed at
      start: for scripted runs nobody watches.
  viewer = \"virt-manager\" | \"remote-viewer\"  ([interactive] only: \"virt-manager\")
      What `distrohop view` opens.
  overlay = \"own\" | \"shared\"                 ([test] only: \"own\")
      \"own\": a test boots its own disk, UEFI variables and domain
      (distrohop-NAME-test), fresh every time, and never touches the target's own run.
      \"shared\": a test resets and uses the target's own run.

Example:
  [vm]
  sound = \"off\"

  [test]
  desktop_tweaks = false

  [target.ubuntu-gnome.interactive]
  viewer = \"remote-viewer\"";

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
            Use::Interactive => "interactive (run, reset, view)",
            Use::Test => "test (distrohop test)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Vm,
    Interactive,
    Test,
}

const SECTIONS: [Section; 3] = [Section::Vm, Section::Interactive, Section::Test];

impl Section {
    fn name(self) -> &'static str {
        match self {
            Section::Vm => "vm",
            Section::Interactive => "interactive",
            Section::Test => "test",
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
            Section::Vm => k.interactive.is_some() && k.test.is_some(),
            Section::Interactive => k.interactive.is_some(),
            Section::Test => k.test.is_some(),
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Bool,
    OneOf(&'static [&'static str]),
}

struct Key {
    name: &'static str,
    kind: Kind,
    /// The built-in default for each use; `None` when the key is not one of that use.
    interactive: Option<&'static str>,
    test: Option<&'static str>,
}

const KEYS: &[Key] = &[
    Key {
        name: "sound",
        kind: Kind::OneOf(&["viewer", "off"]),
        interactive: Some("viewer"),
        test: Some("viewer"),
    },
    Key {
        name: "clipboard",
        kind: Kind::Bool,
        interactive: Some("true"),
        test: Some("true"),
    },
    Key {
        name: "usb_redirect",
        kind: Kind::Bool,
        interactive: Some("true"),
        test: Some("true"),
    },
    Key {
        name: "desktop_tweaks",
        kind: Kind::Bool,
        interactive: Some("false"),
        test: Some("true"),
    },
    Key {
        name: "viewer",
        kind: Kind::OneOf(&["virt-manager", "remote-viewer"]),
        interactive: Some("virt-manager"),
        test: None,
    },
    Key {
        name: "overlay",
        kind: Kind::OneOf(&["own", "shared"]),
        interactive: None,
        test: Some("own"),
    },
];

impl Key {
    fn default_for(&self, u: Use) -> Option<&'static str> {
        match u {
            Use::Interactive => self.interactive,
            Use::Test => self.test,
        }
    }

    /// The value as distrohop keeps it (`true`, `viewer`), or what is wrong with it.
    fn check(&self, v: &toml::Value) -> Result<String, String> {
        match (self.kind, v) {
            (Kind::Bool, toml::Value::Boolean(b)) => Ok(b.to_string()),
            (Kind::Bool, _) => Err(format!("{} must be true or false, not {v}", self.name)),
            (Kind::OneOf(choices), toml::Value::String(s)) if choices.contains(&s.as_str()) => {
                Ok(s.clone())
            }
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
struct Layer([BTreeMap<&'static str, String>; 3]);

impl Layer {
    fn get(&self, s: Section, key: &str) -> Option<&String> {
        self.0[s as usize].get(key)
    }

    fn set(&mut self, s: Section, key: &'static str, value: String) {
        self.0[s as usize].insert(key, value);
    }

    /// Reads one section's table; `place` names it in errors (`[vm]`).
    fn read(&mut self, s: Section, place: &str, table: &toml::Value) -> Result<()> {
        let Some(table) = table.as_table() else {
            bail!("{place} must be a table");
        };
        for (name, value) in table {
            let k = match key(name) {
                Some(k) if s.holds(k) => k,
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
                        KEYS.iter().filter(|k| s.holds(k)).map(|k| k.name).collect();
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
                self.file.read(s, &format!("[{name}]"), value)?;
                continue;
            }
            if name != "target" {
                if key(name).is_some() {
                    bail!("{name}: a key goes in a section: [vm], [interactive] or [test]");
                }
                bail!(
                    "[{name}]: unknown section; sections: [vm], [interactive], [test], \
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
                    let Some(s) = Section::parse(name) else {
                        bail!(
                            "{place}: unknown section; a target takes [target.{t}.vm], \
                             [target.{t}.interactive] and [target.{t}.test]"
                        );
                    };
                    layer.read(s, &place, value)?;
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

    /// The settings of `target`'s VM for use `u`.
    pub fn settings(&self, target: &str, u: Use) -> Settings {
        let entries = self.entries(Some(target), u);
        let value = |name: &str| -> String {
            entries
                .iter()
                .find(|e| e.key == name)
                .map(|e| e.value.clone())
                // A key of the other use only (viewer under test): its default.
                .or_else(|| key(name).and_then(|k| k.interactive.or(k.test).map(String::from)))
                .unwrap_or_default()
        };
        Settings {
            sound: value("sound") == "viewer",
            clipboard: value("clipboard") == "true",
            usb_redirect: value("usb_redirect") == "true",
            desktop_tweaks: value("desktop_tweaks") == "true",
            own_overlay: value("overlay") == "own",
            viewer: value("viewer"),
        }
    }

    /// What `distrohop config [TARGET]` prints.
    pub fn report(&self, target: Option<&str>) -> String {
        let mut out = format!(
            "config file: {} ({})\n",
            self.path.display(),
            if self.exists { "read" } else { "none" }
        );
        for u in [Use::Interactive, Use::Test] {
            out.push('\n');
            match target {
                Some(t) => out.push_str(&format!("{t}, {}:\n", u.describe())),
                None => out.push_str(&format!(
                    "{}, before any target's own values:\n",
                    u.describe()
                )),
            }
            let entries = self.entries(target, u);
            let w = entries.iter().map(|e| e.key.len()).max().unwrap_or(0);
            let wv = entries.iter().map(|e| e.value.len()).max().unwrap_or(0);
            for e in entries {
                out.push_str(&format!("  {:w$}  {:wv$}  {}\n", e.key, e.value, e.source));
            }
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
        bail!("{section}: unknown section; SECTION is vm, interactive or test");
    };
    let raw = raw.trim();
    let value = match key(name).map(|k| k.kind) {
        Some(Kind::Bool) => match raw {
            "true" => toml::Value::Boolean(true),
            "false" => toml::Value::Boolean(false),
            _ => toml::Value::String(raw.to_string()),
        },
        _ => toml::Value::String(raw.trim_matches('"').to_string()),
    };
    let mut table = toml::Table::new();
    table.insert(name.to_string(), value);
    flags.read(s, &format!("[{section}]"), &toml::Value::Table(table))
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
        ];
        for (row, text, sets, want) in rows {
            let sets: Vec<String> = sets.iter().map(|s| s.to_string()).collect();
            let got = Config::parse(path, text, &targets, &sets);
            match (want, got) {
                (Ok((target, u, k, value, source)), Ok(c)) => {
                    let e = c
                        .entries(target, u)
                        .into_iter()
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
        // `distrohop config --help` names every key, its values and its defaults.
        for k in KEYS {
            let show = |v: &str| match k.kind {
                Kind::Bool => v.to_string(),
                Kind::OneOf(_) => format!("{v:?}"),
            };
            let choices = match k.kind {
                Kind::Bool => "true | false".to_string(),
                Kind::OneOf(c) => c.iter().map(|v| show(v)).collect::<Vec<_>>().join(" | "),
            };
            let defaults = match (k.interactive, k.test) {
                (Some(i), Some(t)) => format!("({}, {})", show(i), show(t)),
                (Some(i), None) => format!("([interactive] only: {})", show(i)),
                (None, Some(t)) => format!("([test] only: {})", show(t)),
                (None, None) => panic!("{}: a key of no use", k.name),
            };
            let start = format!("  {} = {choices} ", k.name);
            assert!(
                REFERENCE
                    .lines()
                    .any(|l| l.starts_with(&start) && l.ends_with(&defaults)),
                "REFERENCE lacks a line `{start}... {defaults}`"
            );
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
