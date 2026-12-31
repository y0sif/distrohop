//! The target catalog: `targets.toml`, the desktops, and the recipe and layer files they
//! point at.
//!
//! A target is one distro with one desktop. A targets file lists some (`[[target]]`);
//! the others combine a distro (`[[distro]]`) with a desktop (`desktops/<name>.toml`).
//! A matching bootc layer or disk recipe takes precedence over a built-in install plan.
//! A composed target's ssh port is [`COMPOSED_PORTS`] + 100 × the distro's number + the
//! desktop's, so adding a distro or a desktop never moves a port. Numbers under
//! [`USER_NUMBERS`] are the built-in ones', and listed ports have [`BUILT_IN_PORTS`] and
//! [`USER_PORTS`], so a later built-in one never takes a user's.
//! A listed target wins over the composed one of its name; one with only a name and an
//! ssh port pins the composed one's port.
//!
//! The binary embeds the repo's `targets.toml`, desktops, recipes and image layers.
//! `--targets FILE` (or `DISTROHOP_TARGETS`) adds a file to them: its targets and
//! distros, and the `desktops/<name>.toml`, `recipes/<recipe>/` and `images/<layer>/`
//! next to it, win over the built-in ones of the same name. Scenarios are found apart
//! from it ([`crate::scenario::find`]). Every target is validated on load, so a bad file
//! fails before any VM work starts.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::composition::{self, Plan};
use crate::desktop::Desktop;

const EMBEDDED_TARGETS: &str = include_str!("../targets.toml");

/// Desktop, recipe and image files built into the binary, by path relative to the repo
/// root.
const EMBEDDED_FILES: &[(&str, &str)] = &[
    (
        "desktops/cinnamon.toml",
        include_str!("../desktops/cinnamon.toml"),
    ),
    (
        "desktops/cosmic.toml",
        include_str!("../desktops/cosmic.toml"),
    ),
    (
        "desktops/gnome.toml",
        include_str!("../desktops/gnome.toml"),
    ),
    (
        "desktops/hyprland.toml",
        include_str!("../desktops/hyprland.toml"),
    ),
    ("desktops/i3.toml", include_str!("../desktops/i3.toml")),
    ("desktops/kde.toml", include_str!("../desktops/kde.toml")),
    (
        "desktops/ratspace.toml",
        include_str!("../desktops/ratspace.toml"),
    ),
    ("desktops/sway.toml", include_str!("../desktops/sway.toml")),
    ("desktops/xfce.toml", include_str!("../desktops/xfce.toml")),
    (
        "recipes/ubuntu-gnome/user-data.in",
        include_str!("../recipes/ubuntu-gnome/user-data.in"),
    ),
    (
        "recipes/ubuntu-gnome/firstboot-info.sh",
        include_str!("../recipes/ubuntu-gnome/firstboot-info.sh"),
    ),
    (
        "recipes/mint-cinnamon/preseed.cfg.in",
        include_str!("../recipes/mint-cinnamon/preseed.cfg.in"),
    ),
    (
        "recipes/mint-cinnamon/late.sh.in",
        include_str!("../recipes/mint-cinnamon/late.sh.in"),
    ),
    (
        "recipes/mint-cinnamon/firstboot-info.sh",
        include_str!("../recipes/mint-cinnamon/firstboot-info.sh"),
    ),
    (
        "recipes/gentoo-sway/distrohop.start.in",
        include_str!("../recipes/gentoo-sway/distrohop.start.in"),
    ),
    (
        "recipes/gentoo-sway/install.sh.in",
        include_str!("../recipes/gentoo-sway/install.sh.in"),
    ),
    (
        "recipes/gentoo-sway/firstboot-info.sh",
        include_str!("../recipes/gentoo-sway/firstboot-info.sh"),
    ),
    (
        "recipes/nixos-gnome/install.sh.in",
        include_str!("../recipes/nixos-gnome/install.sh.in"),
    ),
    (
        "recipes/nixos-gnome/configuration.nix.in",
        include_str!("../recipes/nixos-gnome/configuration.nix.in"),
    ),
    (
        "recipes/nixos-gnome/firstboot-info.sh",
        include_str!("../recipes/nixos-gnome/firstboot-info.sh"),
    ),
    (
        "images/arch/Containerfile",
        include_str!("../images/arch/Containerfile"),
    ),
    (
        "images/arch-cinnamon/Containerfile",
        include_str!("../images/arch-cinnamon/Containerfile"),
    ),
    (
        "images/arch-cosmic/Containerfile",
        include_str!("../images/arch-cosmic/Containerfile"),
    ),
    (
        "images/arch-gnome/Containerfile",
        include_str!("../images/arch-gnome/Containerfile"),
    ),
    (
        "images/arch-hyprland/Containerfile",
        include_str!("../images/arch-hyprland/Containerfile"),
    ),
    (
        "images/arch-i3/Containerfile",
        include_str!("../images/arch-i3/Containerfile"),
    ),
    (
        "images/arch-kde/Containerfile",
        include_str!("../images/arch-kde/Containerfile"),
    ),
    (
        "images/arch-sway/Containerfile",
        include_str!("../images/arch-sway/Containerfile"),
    ),
    (
        "images/arch-xfce/Containerfile",
        include_str!("../images/arch-xfce/Containerfile"),
    ),
    (
        "images/fedora/Containerfile",
        include_str!("../images/fedora/Containerfile"),
    ),
    (
        "images/fedora-cinnamon/Containerfile",
        include_str!("../images/fedora-cinnamon/Containerfile"),
    ),
    (
        "images/fedora-cosmic/Containerfile",
        include_str!("../images/fedora-cosmic/Containerfile"),
    ),
    (
        "images/fedora-gnome/Containerfile",
        include_str!("../images/fedora-gnome/Containerfile"),
    ),
    (
        "images/fedora-i3/Containerfile",
        include_str!("../images/fedora-i3/Containerfile"),
    ),
    (
        "images/fedora-kde/Containerfile",
        include_str!("../images/fedora-kde/Containerfile"),
    ),
    (
        "images/fedora-sway/Containerfile",
        include_str!("../images/fedora-sway/Containerfile"),
    ),
    (
        "images/fedora-xfce/Containerfile",
        include_str!("../images/fedora-xfce/Containerfile"),
    ),
    (
        "images/testkit/Containerfile",
        include_str!("../images/testkit/Containerfile"),
    ),
];

/// A composed target's ssh port is this + 100 × its distro's number + its desktop's.
const COMPOSED_PORTS: u16 = 22000;

/// Distro and desktop numbers from this one to 99 are for users' files; the built-in ones
/// are below it.
const USER_NUMBERS: u16 = 50;

/// The ssh ports of listed targets and pins: the built-in file's, and users' files'.
const BUILT_IN_PORTS: std::ops::RangeInclusive<u16> = 2297..=2399;
const USER_PORTS: std::ops::RangeInclusive<u16> = 2400..=2999;

/// The last layer of every composed bootc target: the guest user and distrohop's ssh key.
const TESTKIT: &str = "testkit";

/// A composed target's guest user and password.
const GUEST: &str = "tester";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Session {
    Wayland,
    X11,
}

impl fmt::Display for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Session::Wayland => "wayland",
            Session::X11 => "x11",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum BackendKind {
    Disk,
    Bootc,
}

/// How a disk target's unattended install runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Installer {
    /// Ubuntu live-server ISO: casper kernel boot with `autoinstall`, a CIDATA seed,
    /// cloud-init finishing the install on the first boot.
    UbuntuAutoinstall,
    /// Linux Mint live ISO: casper kernel boot with `automatic-ubiquity`, a debconf
    /// preseed in the initrd.
    MintUbiquity,
    /// Gentoo minimal install ISO: dracut live kernel boot, the recipe's install script
    /// (the Handbook's steps) copied into the live root from the initrd's `/updates`
    /// and started by OpenRC's `local` service.
    GentooLivecd,
    /// NixOS minimal ISO: its own boot entry, then a command typed on the live system's
    /// serial console (the nixos user's autologin shell) runs the recipe's install script
    /// (the manual's steps, `nixos-install`) from a second CD.
    NixosInstall,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiskSpec {
    pub installer: Installer,
    pub iso_url: String,
    pub iso_sha256: String,
    /// The distro's pointer to its current ISO, used when `iso_url` is gone.
    pub iso_latest: Option<String>,
    pub recipe: String,
    #[serde(default = "default_disk_gib")]
    pub disk_gib: u32,
    /// The swap partition a recipe makes (`@SWAP_GIB@`).
    pub swap_gib: Option<u32>,
}

fn default_disk_gib() -> u32 {
    30
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootcSpec {
    pub from: String,
    pub layers: Vec<String>,
    #[serde(default = "default_bootc_disk_gib")]
    pub disk_gib: u32,
}

fn default_bootc_disk_gib() -> u32 {
    20
}

#[derive(Debug, Clone)]
pub enum BackendSpec {
    Disk(DiskSpec),
    Bootc(BootcSpec),
}

impl BackendSpec {
    pub fn kind(&self) -> &'static str {
        match self {
            BackendSpec::Disk(_) => "disk",
            BackendSpec::Bootc(_) => "bootc",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    /// Targets the file's maintainers tested.
    #[serde(default)]
    tested: Vec<String>,
    #[serde(default)]
    distro: Vec<Distro>,
    #[serde(default)]
    target: Vec<RawTarget>,
}

/// A distro targets are composed on.
#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Distro {
    name: String,
    version: String,
    /// The image its layer builds on.
    from: Option<String>,
    /// Its own layer, under images/.
    layer: Option<String>,
    /// A disk distro has an installer instead of an image and layer.
    disk: Option<DiskSpec>,
    /// 1 to 99, never changed: the hundreds of its composed targets' ssh ports.
    number: u16,
}

/// A `[[target]]` as written: the full definition or a port pin with an optional version.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTarget {
    name: String,
    distro: Option<String>,
    version: Option<String>,
    desktop: Option<String>,
    desktop_version: Option<String>,
    session: Option<Session>,
    backend: Option<BackendKind>,
    ssh_port: u16,
    user: Option<String>,
    password: Option<String>,
    disk: Option<DiskSpec>,
    bootc: Option<BootcSpec>,
}

impl RawTarget {
    /// A composed target's port, optionally with the desktop version for ls.
    fn is_pin(&self) -> bool {
        matches!(
            self,
            RawTarget {
                name: _,
                ssh_port: _,
                distro: None,
                version: None,
                desktop: None,
                desktop_version: _,
                session: None,
                backend: None,
                user: None,
                password: None,
                disk: None,
                bootc: None,
            }
        )
    }
}

/// A key every `[[target]]` but a port pin has.
fn required<T>(key: &str, value: Option<T>) -> Result<T> {
    value.with_context(|| format!("{key} is missing; only a port pin leaves it out"))
}

/// Which VM of a target: its own, which `run`, `reset` and `view` boot, or the one
/// `distrohop test` boots with test.overlay = "own" ([`crate::config`]), with a domain,
/// disk and UEFI variables of its own. Both forward the target's `ssh_port`, so the two
/// never run together ([`crate::onevm`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Instance {
    Main,
    Test,
}

/// Domain name suffixes distrohop adds to a target's domain: a target name may not end
/// in one, or two targets' domains could share a name.
pub const DOMAIN_SUFFIXES: [&str; 3] = ["-test", "-install", "-firstboot"];

#[derive(Debug, Clone)]
pub struct Target {
    pub name: String,
    pub distro: String,
    pub version: String,
    pub desktop: Arc<Desktop>,
    pub desktop_version: Option<String>,
    pub session: Session,
    pub ssh_port: u16,
    pub user: String,
    pub password: String,
    pub backend: BackendSpec,
    /// Extra installation steps when no dedicated desktop layer or recipe exists.
    pub plan: Option<Plan>,
    /// The VM a command works on; the catalog's targets are [`Instance::Main`].
    pub instance: Instance,
}

impl Target {
    /// The libvirt domain this instance of the target boots in.
    pub fn domain(&self) -> String {
        match self.instance {
            Instance::Main => self.main_domain(),
            Instance::Test => format!("{}-test", self.main_domain()),
        }
    }

    /// The target's own domain; build domains are named after it.
    pub fn main_domain(&self) -> String {
        format!("distrohop-{}", self.name)
    }

    /// This target, as `instance`.
    pub fn as_instance(&self, instance: Instance) -> Target {
        Target {
            instance,
            ..self.clone()
        }
    }

    /// The VM, in messages: the target's name, or "NAME's test VM".
    pub fn label(&self) -> String {
        match self.instance {
            Instance::Main => self.name.clone(),
            Instance::Test => format!("{}'s test VM", self.name),
        }
    }
}

/// Every target, listed and composed, plus where their files come from.
pub struct Catalog {
    /// By name.
    pub targets: Vec<Target>,
    /// Known pairs with no supported install path. Never handed to a backend.
    pub unavailable: BTreeMap<String, String>,
    /// Names the targets files' maintainers tested; see [`Catalog::tested`].
    tested: BTreeSet<String>,
    /// Bootc distros for which a user can provide an image layer.
    distros: BTreeSet<String>,
    desktops: BTreeMap<String, Arc<Desktop>>,
    /// The `--targets` file's directory, whose files win over the built-in ones.
    root: Option<PathBuf>,
}

/// One targets file, validated.
struct File {
    tested: Vec<String>,
    distros: Vec<Distro>,
    targets: Vec<Target>,
    /// Composed targets' ports, by name.
    pins: Vec<(String, Pin)>,
}

struct Pin {
    port: u16,
    desktop_version: Option<String>,
}

/// A `[[target]]`: a whole target, or a composed one's port.
enum Listed {
    Whole(Box<Target>),
    Pin(Pin),
}

impl Catalog {
    /// The built-in catalog, plus the targets file at `path`.
    pub fn load(path: Option<&Path>) -> Result<Catalog> {
        let Some(path) = path else {
            return Catalog::assemble(None, None);
        };
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let root = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        Catalog::assemble(Some((&text, &path.display().to_string())), Some(root))
    }

    /// The built-in catalog plus `own`, a targets file's text and name, in `root`.
    fn assemble(own: Option<(&str, &str)>, root: Option<PathBuf>) -> Result<Catalog> {
        let mut c = Catalog {
            targets: Vec::new(),
            unavailable: BTreeMap::new(),
            tested: BTreeSet::new(),
            distros: BTreeSet::new(),
            desktops: BTreeMap::new(),
            root,
        };
        c.desktops = c.read_desktops()?;
        // The built-in targets' ports: a user's file may keep the one of a name it redefines.
        let kept_ports: BTreeMap<String, u16> = match own {
            Some(_) => Catalog::assemble(None, None)?
                .targets
                .into_iter()
                .map(|t| (t.name, t.ssh_port))
                .collect(),
            None => BTreeMap::new(),
        };
        // Each by name, with whether the built-in file has it.
        let mut distros: BTreeMap<String, (Distro, bool)> = BTreeMap::new();
        let mut custom_distros = BTreeSet::new();
        let mut listed: BTreeMap<String, (Listed, bool)> = BTreeMap::new();
        let mut tested = Vec::new();
        let files = [(EMBEDDED_TARGETS, "built-in targets.toml", true)]
            .into_iter()
            .chain(own.map(|(text, name)| (text, name, false)));
        for (text, label, built_in) in files {
            let mut add = || -> Result<()> {
                let file = c.parse(text)?;
                for d in file.distros {
                    let kept = distros
                        .get(&d.name)
                        .filter(|(_, b)| *b)
                        .map(|(d, _)| d.number);
                    check_number("distro", d.number, built_in, kept)
                        .with_context(|| format!("distro {:?}", d.name))?;
                    // Built-in plans depend on this distro's image or ISO and installer.
                    if !built_in && distros.get(&d.name).is_none_or(|(base, _)| base != &d) {
                        custom_distros.insert(d.name.clone());
                    }
                    // A user could already have a bootc distro named ubuntu, for
                    // instance. Keep the original ISO target and its port independent
                    // of that distro, just as when it was a full [[target]].
                    if let Some((base, true)) = distros.get(&d.name)
                        && let Some(old) = &base.disk
                        && d.disk.as_ref().is_none_or(|new| new.recipe != old.recipe)
                        && let Some((Listed::Pin(pin), true)) = listed.get(&old.recipe)
                        && let Some(k) = c
                            .desktops
                            .values()
                            .find(|k| format!("{}-{}", base.name, k.name) == old.recipe)
                    {
                        let original = c.compose(base, k, Some(pin), None)?;
                        listed.insert(
                            old.recipe.clone(),
                            (Listed::Whole(Box::new(original)), true),
                        );
                    }
                    distros.insert(d.name.clone(), (d, built_in));
                }
                for (name, mut pin) in file.pins {
                    check_port(pin.port, built_in, kept_ports.get(&name).copied())
                        .with_context(|| format!("target {name:?}"))?;
                    if let Some((Listed::Pin(old), _)) = listed.get(&name)
                        && pin.desktop_version.is_none()
                    {
                        pin.desktop_version.clone_from(&old.desktop_version);
                    }
                    listed.insert(name, (Listed::Pin(pin), built_in));
                }
                for t in file.targets {
                    check_port(t.ssh_port, built_in, kept_ports.get(&t.name).copied())
                        .with_context(|| format!("target {:?}", t.name))?;
                    listed.insert(t.name.clone(), (Listed::Whole(Box::new(t)), built_in));
                }
                tested.extend(file.tested.into_iter().map(|n| (n, built_in)));
                Ok(())
            };
            add().with_context(|| label.to_string())?;
        }
        let mut numbers = BTreeMap::new();
        for (d, _) in distros.values() {
            if d.disk.is_none() {
                c.distros.insert(d.name.clone());
            }
            if let Some(other) = numbers.insert(d.number, &d.name) {
                bail!("distro {:?}: number {} is {other}'s too", d.name, d.number);
            }
        }
        // Targets whose every part is built in: entry, distro, desktop, layers or recipe.
        let mut built_in = BTreeSet::new();
        let mut targets = BTreeMap::new();
        let mut pins = BTreeMap::new();
        for (name, (entry, b)) in listed {
            match entry {
                Listed::Whole(t) => {
                    if b && c.files_built_in(&t) {
                        built_in.insert(name.clone());
                    }
                    targets.insert(name, *t);
                }
                Listed::Pin(pin) => {
                    pins.insert(name, (pin, b));
                }
            }
        }
        let mut composed = BTreeMap::new();
        for (d, distro_built_in) in distros.values() {
            let plans = !custom_distros.contains(&d.name)
                && d.disk
                    .as_ref()
                    .is_none_or(|disk| c.recipe_takes_desktop(&disk.recipe));
            for k in c.desktops.values() {
                let name = format!("{}-{}", d.name, k.name);
                if targets.contains_key(&name) {
                    continue;
                }
                let exact = match &d.disk {
                    Some(spec) => spec.recipe == name,
                    None => c.has_layer(&name),
                };
                let plan = if exact {
                    None
                } else {
                    if !plans || (d.disk.is_none() && c.local(&format!("images/{name}")).is_some())
                    {
                        continue;
                    }
                    match composition::resolve(&d.name, &k.name) {
                        Some(Ok(plan)) => Some(plan),
                        Some(Err(reason)) => {
                            c.unavailable.insert(name, reason);
                            continue;
                        }
                        None => continue,
                    }
                };
                let pin = pins.get(&name);
                let t = c
                    .compose(d, k, pin.map(|(pin, _)| pin), plan)
                    .with_context(|| format!("distro {:?} with desktop {:?}", d.name, k.name))?;
                if *distro_built_in && pin.is_none_or(|(_, b)| *b) && c.files_built_in(&t) {
                    built_in.insert(name.clone());
                }
                if c.unavailable.contains_key(&name) || composed.insert(name.clone(), t).is_some() {
                    bail!("two distro and desktop pairs make the target {name:?}");
                }
            }
        }
        for name in pins.keys() {
            if !composed.contains_key(name) {
                let reason = c
                    .unavailable
                    .get(name)
                    .cloned()
                    .or_else(|| c.no_layer(name))
                    .unwrap_or_else(|| "no distro and desktop make it".to_string());
                bail!("target {name:?}: cannot pin its ssh port: {reason}");
            }
        }
        targets.append(&mut composed);
        c.targets = targets.into_values().collect();
        let mut ports = BTreeMap::new();
        for t in &c.targets {
            if let Some(other) = ports.insert(t.ssh_port, &t.name) {
                bail!(
                    "target {:?}: ssh_port {} is already used by {other}",
                    t.name,
                    t.ssh_port
                );
            }
        }
        for (name, from_built_in) in tested {
            if !c.names().contains(&name.as_str()) {
                // A user's folder hid it (an images/<name>/ with no Containerfile): nothing
                // to mark. The built-in file's names are checked as it loads alone, above.
                if from_built_in && own.is_some() {
                    continue;
                }
                bail!("tested: there is no target {name:?}");
            }
            if !from_built_in || built_in.contains(&name) {
                c.tested.insert(name);
            }
        }
        Ok(c)
    }

    pub fn get(&self, name: &str) -> Result<&Target> {
        if let Some(reason) = self.unavailable.get(name) {
            bail!("target {name:?} is unavailable: {reason}");
        }
        match self.targets.iter().find(|t| t.name == name) {
            Some(t) => Ok(t),
            None => bail!(
                "no target named {name:?}{}; targets: {}",
                self.no_layer(name)
                    .map(|s| format!(": {s}"))
                    .unwrap_or_default(),
                self.names().join(", ")
            ),
        }
    }

    pub fn names(&self) -> Vec<&str> {
        self.targets.iter().map(|t| t.name.as_str()).collect()
    }

    /// Whether the maintainers of a targets file tested `t`. A built-in file's word holds
    /// only while `t`'s entry or distro, desktop, and layers or recipe are all built in.
    pub fn tested(&self, t: &Target) -> bool {
        self.tested.contains(&t.name)
    }

    /// The distro and desktop whose names make `name`, layer or not.
    fn pair(&self, name: &str) -> Option<(&str, &str)> {
        self.distros.iter().find_map(|d| {
            let k = name.strip_prefix(d.as_str())?.strip_prefix('-')?;
            let (k, _) = self.desktops.get_key_value(k)?;
            Some((d.as_str(), k.as_str()))
        })
    }

    /// For a name a distro and a desktop make but no layer does: what makes it a target.
    fn no_layer(&self, name: &str) -> Option<String> {
        let (d, k) = self.pair(name)?;
        (!self.has_layer(name)).then(|| {
            format!(
                "the distro {d} and the desktop {k} make it with a layer in \
                 images/{name}/Containerfile next to a --targets file"
            )
        })
    }

    /// Whether `t`'s desktop, and its layers or recipe, are the built-in ones.
    fn files_built_in(&self, t: &Target) -> bool {
        let mut rels = vec![format!("desktops/{}.toml", t.desktop.name)];
        match &t.backend {
            BackendSpec::Bootc(b) => rels.extend(b.layers.iter().map(|l| format!("images/{l}"))),
            BackendSpec::Disk(d) => rels.push(format!("recipes/{}", d.recipe)),
        }
        rels.iter().all(|rel| self.local(rel).is_none())
    }

    #[cfg(test)]
    pub fn desktops(&self) -> impl Iterator<Item = &Arc<Desktop>> {
        self.desktops.values()
    }

    /// Reads a file of the repo layout (`recipes/<recipe>/<file>`,
    /// `images/<layer>/Containerfile`, `desktops/<name>.toml`).
    pub fn read_file(&self, rel: &str) -> Result<String> {
        match self.local(rel) {
            Some(path) => std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display())),
            None => embedded(rel)
                .map(str::to_string)
                .with_context(|| match &self.root {
                    Some(root) => format!("{} has no {rel}, nor is it built in", root.display()),
                    None => format!("{rel} is not built into this binary"),
                }),
        }
    }

    /// Where `rel` is next to the targets file: when its recipe or layer directory, or
    /// its desktop file, is there. `None`: it is the built-in one.
    fn local(&self, rel: &str) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        let top: PathBuf = Path::new(rel).iter().take(2).collect();
        root.join(top).exists().then(|| root.join(rel))
    }

    /// A user's older recipe may install one desktop unconditionally. Keep that
    /// target, but don't advertise the same install under other desktop names.
    fn recipe_takes_desktop(&self, recipe: &str) -> bool {
        let prefix = format!("recipes/{recipe}/");
        if self.local(&prefix).is_none() {
            return true;
        }
        EMBEDDED_FILES.iter().any(|(path, body)| {
            path.starts_with(&prefix)
                && body.contains("@DESKTOP@")
                && self.read_file(path).is_ok_and(|s| s.contains("@DESKTOP@"))
        })
    }

    fn has_layer(&self, layer: &str) -> bool {
        let rel = format!("images/{layer}/Containerfile");
        match self.local(&rel) {
            Some(path) => path.is_file(),
            None => embedded(&rel).is_some(),
        }
    }

    /// The built-in desktops and those in `desktops/` next to the targets file, by name.
    fn read_desktops(&self) -> Result<BTreeMap<String, Arc<Desktop>>> {
        let mut names: BTreeSet<String> = EMBEDDED_FILES
            .iter()
            .filter_map(|(p, _)| p.strip_prefix("desktops/")?.strip_suffix(".toml"))
            .map(String::from)
            .collect();
        if let Some(dir) = self.root.as_ref().map(|r| r.join("desktops"))
            && dir.is_dir()
        {
            for e in
                std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?
            {
                if let Some(name) = e?
                    .file_name()
                    .to_str()
                    .and_then(|f| f.strip_suffix(".toml"))
                {
                    names.insert(name.to_string());
                }
            }
        }
        let mut desktops = BTreeMap::new();
        let mut numbers = BTreeMap::new();
        for name in names {
            let rel = format!("desktops/{name}.toml");
            let local = self.local(&rel);
            let place = match &local {
                Some(path) => path.display().to_string(),
                None => format!("built-in {rel}"),
            };
            if !is_id(&name) {
                bail!("{place}: a desktop's name is lowercase letters, digits and '-'");
            }
            let d = Desktop::parse(&name, &self.read_file(&rel)?).with_context(|| place.clone())?;
            let kept = match (&local, embedded(&rel)) {
                (Some(_), Some(text)) => Some(Desktop::parse(&name, text)?.number),
                _ => None,
            };
            check_number("desktop", d.number, local.is_none(), kept)
                .with_context(|| place.clone())?;
            if let Some(other) = numbers.insert(d.number, name.clone()) {
                bail!("{place}: number {} is {other}'s too", d.number);
            }
            desktops.insert(name, Arc::new(d));
        }
        Ok(desktops)
    }

    /// Parses and validates a targets file.
    fn parse(&self, text: &str) -> Result<File> {
        let raw: RawFile = toml::from_str(text)?;
        let mut names = HashSet::new();
        let mut targets = Vec::with_capacity(raw.target.len());
        let mut pins = Vec::new();
        for t in raw.target {
            let name = t.name.clone();
            if !names.insert(name.clone()) {
                bail!("target {name:?} is listed twice");
            }
            if t.is_pin() {
                pins.push((
                    name,
                    Pin {
                        port: t.ssh_port,
                        desktop_version: t.desktop_version,
                    },
                ));
                continue;
            }
            targets.push(
                self.validate(t)
                    .with_context(|| format!("target {name:?}"))?,
            );
        }
        names.clear();
        for d in &raw.distro {
            if !names.insert(d.name.clone()) {
                bail!("distro {:?} is listed twice", d.name);
            }
            self.validate_distro(d)
                .with_context(|| format!("distro {:?}", d.name))?;
        }
        Ok(File {
            tested: raw.tested,
            distros: raw.distro,
            targets,
            pins,
        })
    }

    /// The target of distro `d` with desktop `k`, at port `pin` when that is set.
    fn compose(
        &self,
        d: &Distro,
        k: &Desktop,
        pin: Option<&Pin>,
        plan: Option<Plan>,
    ) -> Result<Target> {
        let name = format!("{}-{}", d.name, k.name);
        let (kind, bootc) = match (&d.from, &d.layer) {
            (Some(from), Some(layer)) => {
                let mut layers = vec![layer.clone()];
                if plan.is_none() {
                    layers.push(name.clone());
                }
                layers.push(TESTKIT.to_string());
                (
                    BackendKind::Bootc,
                    Some(BootcSpec {
                        from: from.clone(),
                        layers,
                        disk_gib: default_bootc_disk_gib(),
                    }),
                )
            }
            _ => (BackendKind::Disk, None),
        };
        let mut t = self.validate(RawTarget {
            distro: Some(d.name.clone()),
            version: Some(d.version.clone()),
            desktop: Some(k.name.clone()),
            desktop_version: pin.and_then(|p| p.desktop_version.clone()).or_else(|| {
                (plan.is_some() && k.name == "ratspace")
                    .then(|| composition::RATSPACE_VERSION.to_string())
            }),
            session: Some(k.session),
            backend: Some(kind),
            ssh_port: pin.map_or(COMPOSED_PORTS + 100 * d.number + k.number, |p| p.port),
            user: Some(GUEST.to_string()),
            password: Some(GUEST.to_string()),
            disk: d.disk.clone(),
            bootc,
            name,
        })?;
        t.plan = plan;
        Ok(t)
    }

    fn validate(&self, t: RawTarget) -> Result<Target> {
        if !is_id(&t.name) {
            bail!(
                "name must be lowercase letters, digits and '-', starting with a letter or digit"
            );
        }
        if let Some(s) = DOMAIN_SUFFIXES.iter().find(|s| t.name.ends_with(*s)) {
            bail!("name must not end in {s:?}: distrohop names its own domains so");
        }
        let distro = required("distro", t.distro)?;
        let version = required("version", t.version)?;
        let desktop = required("desktop", t.desktop)?;
        let session = required("session", t.session)?;
        let backend = required("backend", t.backend)?;
        let user = required("user", t.user)?;
        let password = required("password", t.password)?;
        for (key, value) in [
            ("distro", &distro),
            ("version", &version),
            ("desktop", &desktop),
            ("password", &password),
        ] {
            if value.trim().is_empty() {
                bail!("{key} is empty");
            }
        }
        let Some(k) = self.desktops.get(&desktop) else {
            bail!(
                "no desktop {desktop:?} (desktops/{desktop}.toml); desktops: {}",
                self.desktops.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        };
        if t.ssh_port < 1024 {
            bail!("ssh_port {} is below 1024", t.ssh_port);
        }
        if !is_user_name(&user) {
            bail!("user {user:?} is not a valid Linux user name");
        }
        let backend = match (backend, t.disk, t.bootc) {
            (BackendKind::Disk, Some(disk), None) => {
                validate_disk(&disk)?;
                BackendSpec::Disk(disk)
            }
            (BackendKind::Bootc, None, Some(bootc)) => {
                self.validate_bootc(&bootc)?;
                BackendSpec::Bootc(bootc)
            }
            (BackendKind::Disk, _, _) => {
                bail!("backend \"disk\" needs a [target.disk] table and no other")
            }
            (BackendKind::Bootc, _, _) => {
                bail!("backend \"bootc\" needs a [target.bootc] table and no other")
            }
        };
        Ok(Target {
            name: t.name,
            distro,
            version,
            desktop: k.clone(),
            desktop_version: t.desktop_version,
            session,
            ssh_port: t.ssh_port,
            user,
            password,
            backend,
            plan: None,
            instance: Instance::Main,
        })
    }

    fn validate_bootc(&self, b: &BootcSpec) -> Result<()> {
        check_image(&b.from)?;
        if b.layers.is_empty() {
            bail!("bootc.layers is empty");
        }
        for layer in &b.layers {
            if !is_id(layer) {
                bail!("bootc layer {layer:?} must name a directory under images/ ([a-z0-9-])");
            }
            if !self.has_layer(layer) {
                bail!("bootc layer {layer:?} has no images/{layer}/Containerfile");
            }
        }
        check_disk_gib(b.disk_gib)
    }

    fn validate_distro(&self, d: &Distro) -> Result<()> {
        if !is_id(&d.name) {
            bail!("name must be lowercase letters, digits and '-'");
        }
        if d.version.trim().is_empty() {
            bail!("version is empty");
        }
        match (&d.from, &d.layer, &d.disk) {
            (None, None, Some(spec)) => validate_disk(spec)?,
            (Some(from), Some(layer), None) => {
                check_image(from)?;
                if !is_id(layer) {
                    bail!("layer must be lowercase letters, digits and '-'");
                }
                if !self.has_layer(layer) {
                    bail!("layer {layer:?} has no images/{layer}/Containerfile");
                }
            }
            _ => bail!("set either from and layer or [distro.disk]"),
        }
        if !(1..=99).contains(&d.number) {
            bail!("number {} is outside 1..=99", d.number);
        }
        Ok(())
    }

    /// Refuses a disk target whose swap_gib disagrees with its recipe: set exactly when
    /// a file of the recipe holds `@SWAP_GIB@`. `distrohop build` asks before any download.
    pub fn check_swap(&self, t: &Target) -> Result<()> {
        let BackendSpec::Disk(d) = &t.backend else {
            return Ok(());
        };
        let prefix = format!("recipes/{}/", d.recipe);
        let texts: Vec<String> = match self.local(&prefix) {
            Some(dir) => {
                let mut texts = Vec::new();
                for e in
                    std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?
                {
                    // path().is_file() follows symlinks, as the install step's reads do.
                    let path = e?.path();
                    if path.is_file() {
                        let bytes = std::fs::read(&path)
                            .with_context(|| format!("reading {}", path.display()))?;
                        texts.push(String::from_utf8_lossy(&bytes).into_owned());
                    }
                }
                texts
            }
            None => EMBEDDED_FILES
                .iter()
                .filter(|(p, _)| p.starts_with(&prefix))
                .map(|(_, text)| (*text).to_string())
                .collect(),
        };
        let swap = texts.iter().any(|text| text.contains("@SWAP_GIB@"));
        match (swap, d.swap_gib) {
            (true, None) => bail!(
                "target {:?}: recipe {} makes a swap partition: set swap_gib (GiB) in its disk table",
                t.name,
                d.recipe
            ),
            (false, Some(_)) => bail!(
                "target {:?}: recipe {} makes no swap partition: remove swap_gib from its disk table",
                t.name,
                d.recipe
            ),
            _ => Ok(()),
        }
    }
}

fn embedded(rel: &str) -> Option<&'static str> {
    EMBEDDED_FILES
        .iter()
        .find(|(p, _)| *p == rel)
        .map(|(_, text)| *text)
}

fn validate_disk(d: &DiskSpec) -> Result<()> {
    let scheme_ok = ["https://", "http://", "file://"]
        .iter()
        .any(|s| d.iso_url.starts_with(s));
    let file_name = d.iso_url.rsplit('/').next().unwrap_or("");
    if !scheme_ok || file_name.is_empty() {
        bail!("iso_url must be an http(s) or file URL ending in a file name");
    }
    if d.iso_sha256.len() != 64 || !d.iso_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("iso_sha256 must be 64 hex digits");
    }
    if let Some(latest) = &d.iso_latest {
        let path = latest
            .strip_prefix("https://")
            .and_then(|r| r.split_once('/'));
        if !path.is_some_and(|(host, file)| {
            !host.is_empty() && !file.is_empty() && !file.ends_with('/')
        }) {
            bail!("iso_latest must be an https URL ending in a file name");
        }
    }
    if !is_id(&d.recipe) {
        bail!("recipe must name a directory under recipes/ ([a-z0-9-])");
    }
    check_disk_gib(d.disk_gib)?;
    let most = d.disk_gib / 2;
    match d.swap_gib {
        Some(s) if s == 0 || s > most => {
            bail!("swap_gib {s} is outside 1..={most}: half of disk_gib at most")
        }
        _ => Ok(()),
    }
}

/// Refuses a `kind` (distro or desktop) number outside its file's range: under
/// [`USER_NUMBERS`] for a built-in one, from it up for a user's, unless it is `kept`, the
/// number of the built-in one the user's redefines.
fn check_number(kind: &str, number: u16, built_in: bool, kept: Option<u16>) -> Result<()> {
    if built_in && number >= USER_NUMBERS {
        bail!("number {number} is a user's: a built-in {kind} takes one from 1 to 49");
    }
    if !built_in && number < USER_NUMBERS && kept != Some(number) {
        bail!(
            "number {number} is under 50, which distrohop keeps for its own {kind}s: use one \
             from 50 to 99{}",
            kept.map(|n| format!(", or {n}, the built-in {kind}'s"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

/// Refuses a listed target's or a pin's ssh port outside its file's range:
/// [`BUILT_IN_PORTS`] for a built-in one, [`USER_PORTS`] for a user's, unless it is `kept`,
/// the port of the built-in target the user's redefines.
fn check_port(port: u16, built_in: bool, kept: Option<u16>) -> Result<()> {
    let (b, u) = (&BUILT_IN_PORTS, &USER_PORTS);
    if built_in && !b.contains(&port) {
        bail!(
            "ssh_port {port} is outside the built-in targets' ports, {} to {}",
            b.start(),
            b.end()
        );
    }
    if !built_in && !u.contains(&port) && kept != Some(port) {
        bail!(
            "ssh_port {port} is outside the ports for your targets: use one from {} to {}{}",
            u.start(),
            u.end(),
            kept.map(|p| format!(", or {p}, the built-in target's"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

fn check_image(from: &str) -> Result<()> {
    if from.trim().is_empty() || from.contains(char::is_whitespace) {
        bail!("from must be an image reference");
    }
    Ok(())
}

fn check_disk_gib(gib: u32) -> Result<()> {
    if !(10..=500).contains(&gib) {
        bail!("disk_gib {gib} is outside 10..=500");
    }
    Ok(())
}

/// A name distrohop makes paths of: lowercase letters, digits and '-', starting with a
/// letter or digit.
pub(crate) fn is_id(s: &str) -> bool {
    let mut bytes = s.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z' | b'0'..=b'9'))
        && bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn is_user_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    s.len() <= 32
        && matches!(bytes.next(), Some(b'a'..=b'z' | b'_'))
        && bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const UBUNTU: &str = r#"
[[target]]
name = "ubuntu-gnome"
distro = "ubuntu"
version = "24.04.4"
desktop = "gnome"
session = "wayland"
backend = "disk"
ssh_port = 2297
user = "tester"
password = "tester"
[target.disk]
installer = "ubuntu-autoinstall"
iso_url = "https://example.org/u.iso"
iso_sha256 = "e907d92eeec9df64163a7e454cbc8d7755e8ddc7ed42f99dbc80c40f1a138433"
recipe = "ubuntu-gnome"
"#;

    const SWAY: &str = r#"
[[target]]
name = "arch-sway"
distro = "arch"
version = "rolling"
desktop = "sway"
session = "wayland"
backend = "bootc"
ssh_port = 2298
user = "tester"
password = "tester"
[target.bootc]
from = "ghcr.io/bootcrew/arch-bootc:latest"
layers = ["arch", "arch-sway", "testkit"]
"#;

    /// Each row: a description, the files of a `--targets` folder (its targets.toml first),
    /// and either targets the catalog must then have, by name, ssh port and whether
    /// `ls` says verified, or a fragment of the error it must fail with. Every disk target
    /// must agree with its recipe.
    #[test]
    fn targets_file_validation() {
        let dup_name = format!("{UBUNTU}{}", UBUNTU.replace("2297", "2299"));
        let dup_port = format!(
            "{}{}",
            UBUNTU.replace("2297", "2400"),
            SWAY.replace("2298", "2400")
        );
        let xfce = include_str!("../desktops/xfce.toml");
        let lxqt = xfce.replace("number = 6", "number = 99");
        let layer = "ARG BASE\nFROM ${BASE}\n";
        let distro = |name: &str, number: u16| {
            format!(
                "[[distro]]\nname = \"{name}\"\nversion = \"1\"\nfrom = \"localhost/{name}\"\n\
                 layer = \"arch\"\nnumber = {number}\n"
            )
        };
        let pin_at =
            |name: &str, port: u16| format!("[[target]]\nname = \"{name}\"\nssh_port = {port}\n");
        let pin = |name: &str| pin_at(name, 2400);
        type Files = Vec<(&'static str, String)>;
        type Want<'a> = Result<&'a [(&'a str, u16, bool)], &'a str>;
        let file = |text: &str| vec![("targets.toml", text.to_string())];
        let rows: Vec<(&str, Files, Want)> = vec![
            (
                "a target in the file wins over the built-in one of its name",
                file(&SWAY.replace("2298", "2400")),
                Ok(&[("arch-sway", 2400, false), ("arch-hyprland", 2302, true)]),
            ),
            (
                // The built-in targets, listed and composed: a port never moves.
                "an empty file adds nothing",
                file(""),
                Ok(&[
                    ("arch-cinnamon", 22103, true),
                    ("arch-cosmic", 22108, true),
                    ("arch-gnome", 22101, true),
                    ("arch-hyprland", 2302, true),
                    ("arch-i3", 22107, true),
                    ("arch-kde", 22104, true),
                    ("arch-ratspace", 22109, true),
                    ("arch-sway", 2298, true),
                    ("arch-xfce", 22106, true),
                    ("fedora-cinnamon", 22203, true),
                    ("fedora-cosmic", 22208, true),
                    ("fedora-gnome", 22201, true),
                    ("fedora-i3", 22207, true),
                    ("fedora-kde", 2303, true),
                    ("fedora-ratspace", 22209, false),
                    ("fedora-sway", 22202, true),
                    ("fedora-xfce", 22206, true),
                    ("gentoo-sway", 2300, true),
                    ("mint-cinnamon", 2299, true),
                    ("nixos-gnome", 2301, true),
                    ("ubuntu-gnome", 2297, true),
                ]),
            ),
            (
                "a listed target wins over the composed one",
                file(
                    &SWAY
                        .replace("arch-sway\"\n", "arch-xfce\"\n")
                        .replace("2298", "2400"),
                ),
                Ok(&[("arch-xfce", 2400, false), ("arch-sway", 2298, true)]),
            ),
            (
                "a target with only a name and a port pins a composed target's port",
                file(&pin("arch-xfce")),
                Ok(&[("arch-xfce", 2400, false)]),
            ),
            (
                "a pin of a name a distro and a desktop make without a layer",
                file(&format!("{}{}", distro("alpine", 50), pin("alpine-sway"))),
                Err("images/alpine-sway/Containerfile"),
            ),
            (
                "a pin cannot make an unavailable target runnable",
                file(&pin("fedora-hyprland")),
                Err("Hyprland"),
            ),
            (
                "a local layer supplies an otherwise unavailable target",
                vec![
                    ("targets.toml", String::new()),
                    ("images/fedora-hyprland/Containerfile", layer.to_string()),
                ],
                Ok(&[("fedora-hyprland", 22205, false)]),
            ),
            (
                "a pin works for install plans and disk recipes",
                file(&format!(
                    "{}{}",
                    pin("arch-ratspace"),
                    pin_at("ubuntu-gnome", 2401)
                )),
                Ok(&[
                    ("arch-ratspace", 2400, false),
                    ("ubuntu-gnome", 2401, false),
                ]),
            ),
            (
                "a legacy disk recipe cannot install other desktops",
                vec![
                    ("targets.toml", "tested = [\"ubuntu-ratspace\"]".to_string()),
                    (
                        "recipes/ubuntu-gnome/user-data.in",
                        "packages: [ubuntu-desktop-minimal]".to_string(),
                    ),
                ],
                Err("there is no target \"ubuntu-ratspace\""),
            ),
            (
                "a pin of a target no distro and desktop make",
                file(&pin("unknown-gnome")),
                Err("no distro and desktop make it"),
            ),
            (
                "a target with some keys but not all",
                file(&format!("{}distro = \"arch\"\n", pin("arch-xfce"))),
                Err("version is missing"),
            ),
            (
                "files next to the file unmark the built-in targets they change",
                vec![
                    ("targets.toml", String::new()),
                    ("images/arch/Containerfile", layer.to_string()),
                    ("recipes/mint-cinnamon/late.sh.in", String::new()),
                ],
                Ok(&[
                    ("arch-cinnamon", 22103, false),
                    ("arch-sway", 2298, false),
                    ("fedora-kde", 2303, true),
                    ("mint-cinnamon", 2299, false),
                    ("ubuntu-gnome", 2297, true),
                ]),
            ),
            (
                "a listed target with its own desktop on built-in layers",
                vec![
                    (
                        "targets.toml",
                        SWAY.replace("\"sway\"", "\"mine\"")
                            .replace("arch-sway\"\n", "arch-mine\"\n")
                            .replace("2298", "2400"),
                    ),
                    ("desktops/mine.toml", lxqt.clone()),
                ],
                Ok(&[("arch-mine", 2400, false)]),
            ),
            (
                "a desktop and a layer next to the file compose a target it marks tested",
                vec![
                    ("targets.toml", "tested = [\"arch-lxqt\"]\n".to_string()),
                    ("desktops/lxqt.toml", lxqt.clone()),
                    ("images/arch-lxqt/Containerfile", layer.to_string()),
                ],
                Ok(&[("arch-lxqt", 22199, true), ("arch-xfce", 22106, true)]),
            ),
            (
                "a desktop next to the file wins over the built-in one",
                vec![
                    ("targets.toml", String::new()),
                    ("desktops/xfce.toml", lxqt.clone()),
                ],
                Ok(&[("arch-xfce", 22199, false)]),
            ),
            (
                "a desktop the file redefines keeps its built-in number",
                vec![
                    ("targets.toml", String::new()),
                    ("desktops/xfce.toml", xfce.to_string()),
                ],
                Ok(&[("arch-xfce", 22106, false)]),
            ),
            (
                // A distro reaches the targets that pin a port too.
                "a distro in the file wins over the built-in one",
                file(&distro("arch", 53)),
                Ok(&[
                    ("arch-xfce", 27306, false),
                    ("arch-sway", 2298, false),
                    ("fedora-kde", 2303, true),
                ]),
            ),
            (
                "a custom bootc distro can share a name with a built-in ISO distro",
                vec![
                    ("targets.toml", distro("ubuntu", 50)),
                    ("images/ubuntu-sway/Containerfile", layer.to_string()),
                ],
                Ok(&[("ubuntu-gnome", 2297, true), ("ubuntu-sway", 27002, false)]),
            ),
            (
                "a user pin can still select a local layer over the original ISO target",
                vec![
                    (
                        "targets.toml",
                        format!("{}{}", distro("ubuntu", 50), pin("ubuntu-gnome")),
                    ),
                    ("images/ubuntu-gnome/Containerfile", layer.to_string()),
                ],
                Ok(&[("ubuntu-gnome", 2400, false)]),
            ),
            (
                "a distro the file redefines with another built-in number",
                file(&distro("arch", 2)),
                Err(
                    "number 2 is under 50, which distrohop keeps for its own distros: use one \
                     from 50 to 99, or 1, the built-in distro's",
                ),
            ),
            (
                "a new desktop with a number distrohop keeps",
                vec![
                    ("targets.toml", String::new()),
                    (
                        "desktops/lxqt.toml",
                        xfce.replace("number = 6", "number = 9"),
                    ),
                ],
                Err("number 9 is under 50, which distrohop keeps for its own desktops"),
            ),
            (
                "a new distro with a number distrohop keeps",
                file(&distro("alpine", 9)),
                Err("distro \"alpine\": number 9 is under 50"),
            ),
            (
                "two desktops with one number",
                vec![
                    ("targets.toml", String::new()),
                    ("desktops/lxqt.toml", lxqt.clone()),
                    ("desktops/mine.toml", lxqt.clone()),
                ],
                Err("number 99 is lxqt's too"),
            ),
            (
                "two distros with one number",
                file(&format!("{}{}", distro("alpine", 50), distro("void", 50))),
                Err("number 50 is alpine's too"),
            ),
            (
                "a desktop number that would reach the next distro's ports",
                vec![
                    ("targets.toml", String::new()),
                    (
                        "desktops/lxqt.toml",
                        xfce.replace("number = 6", "number = 100"),
                    ),
                ],
                Err("number 100 is outside 1..=99"),
            ),
            (
                "a distro number past the last port",
                file(&distro("alpine", 100)),
                Err("number 100 is outside 1..=99"),
            ),
            (
                "a desktop file with an empty terminal",
                vec![
                    ("targets.toml", String::new()),
                    (
                        "desktops/lxqt.toml",
                        "number = 99\nsession = \"x11\"\nprocess = \"a\"\nanswers = \"b\"\n\
                         terminal = \"\"\n"
                            .to_string(),
                    ),
                ],
                Err("terminal is empty"),
            ),
            (
                "targets the file redefines keep their built-in ports",
                file(&format!("{SWAY}{}", pin_at("arch-xfce", 22106))),
                Ok(&[("arch-sway", 2298, false), ("arch-xfce", 22106, false)]),
            ),
            (
                "a target the file redefines at another target's port",
                file(&UBUNTU.replace("2297", "22106")),
                Err(
                    "ssh_port 22106 is outside the ports for your targets: use one from 2400 \
                     to 2999, or 2297, the built-in target's",
                ),
            ),
            (
                "a new target at the next port after the built-in ones",
                file(
                    &UBUNTU
                        .replace("\"ubuntu-gnome\"\ndistro", "\"ubuntu-mine\"\ndistro")
                        .replace("2297", "2304"),
                ),
                Err(
                    "ssh_port 2304 is outside the ports for your targets: use one from 2400 to 2999",
                ),
            ),
            (
                "a pin of a new composed target outside the user ports",
                vec![
                    ("targets.toml", pin_at("arch-lxqt", 22199)),
                    ("desktops/lxqt.toml", lxqt.clone()),
                    ("images/arch-lxqt/Containerfile", layer.to_string()),
                ],
                Err("target \"arch-lxqt\": ssh_port 22199 is outside the ports for your targets"),
            ),
            (
                "a built-in tested target a folder without its layer hides",
                vec![
                    ("targets.toml", String::new()),
                    ("images/arch-gnome/notes", String::new()),
                ],
                Ok(&[("arch-xfce", 22106, true)]),
            ),
            (
                "two distro and desktop pairs that make one name",
                vec![
                    ("targets.toml", distro("arch-a", 50)),
                    ("desktops/b.toml", lxqt.clone()),
                    (
                        "desktops/a-b.toml",
                        xfce.replace("number = 6", "number = 98"),
                    ),
                    ("images/arch-a-b/Containerfile", layer.to_string()),
                ],
                Err("two distro and desktop pairs make the target \"arch-a-b\""),
            ),
            (
                "a tested name that is no target",
                file("tested = [\"arch-lxqt\"]\n"),
                Err("there is no target \"arch-lxqt\""),
            ),
            ("duplicate name", file(&dup_name), Err("listed twice")),
            ("duplicate ssh port", file(&dup_port), Err("already used")),
            (
                "bad name",
                file(&UBUNTU.replace("\"ubuntu-gnome\"\ndistro", "\"Ubuntu_GNOME\"\ndistro")),
                Err("name must be"),
            ),
            (
                "name ending like a test VM's domain",
                file(&UBUNTU.replace("\"ubuntu-gnome\"\ndistro", "\"ubuntu-test\"\ndistro")),
                Err("must not end in \"-test\""),
            ),
            (
                "a desktop with no file",
                file(&UBUNTU.replace("desktop = \"gnome\"", "desktop = \"lxqt\"")),
                Err("no desktop \"lxqt\""),
            ),
            (
                "privileged ssh port",
                file(&UBUNTU.replace("2297", "22")),
                Err("below 1024"),
            ),
            (
                "bad user",
                file(&UBUNTU.replace("user = \"tester\"", "user = \"Tester X\"")),
                Err("not a valid Linux user"),
            ),
            (
                "disk backend without its table",
                file(UBUNTU.split("[target.disk]").next().unwrap()),
                Err("needs a [target.disk]"),
            ),
            (
                "disk backend with a bootc table too",
                file(&format!(
                    "{UBUNTU}[target.bootc]\nfrom = \"x\"\nlayers = []\n"
                )),
                Err("needs a [target.disk]"),
            ),
            (
                "bootc backend without its table",
                file(SWAY.split("[target.bootc]").next().unwrap()),
                Err("needs a [target.bootc]"),
            ),
            (
                "short sha256",
                file(&UBUNTU.replace("e907d92e", "e907")),
                Err("64 hex digits"),
            ),
            (
                "iso url without a file name",
                file(&UBUNTU.replace("https://example.org/u.iso", "https://example.org/")),
                Err("iso_url"),
            ),
            (
                "latest pointer not over https",
                file(&UBUNTU.replace(
                    "recipe = ",
                    "iso_latest = \"http://example.org/latest.txt\"\nrecipe = ",
                )),
                Err("iso_latest must be an https URL"),
            ),
            (
                "bootc layer that is not a directory name",
                file(&SWAY.replace("\"testkit\"]", "\"../testkit\"]")),
                Err("bootc layer"),
            ),
            (
                "bootc layer with no Containerfile",
                file(&SWAY.replace("\"arch-sway\",", "\"arch-lxqt\",")),
                Err("no images/arch-lxqt/Containerfile"),
            ),
            (
                "bootc without layers",
                file(&SWAY.replace("[\"arch\", \"arch-sway\", \"testkit\"]", "[]")),
                Err("layers is empty"),
            ),
            (
                "bootc from that is not an image reference",
                file(&SWAY.replace("ghcr.io/bootcrew/arch-bootc:latest", "arch bootc")),
                Err("image reference"),
            ),
            (
                "bootc backend with a disk too small",
                file(&format!("{SWAY}disk_gib = 5\n")),
                Err("disk_gib 5"),
            ),
            (
                "disk backend with a disk too large",
                file(&format!("{UBUNTU}disk_gib = 900\n")),
                Err("disk_gib 900"),
            ),
            (
                "swap over half the disk",
                file(&format!("{UBUNTU}swap_gib = 16\n")),
                Err("swap_gib 16 is outside 1..=15"),
            ),
            (
                "no swap",
                file(&format!("{UBUNTU}swap_gib = 0\n")),
                Err("swap_gib 0 is outside 1..=15"),
            ),
            (
                "a recipe's swap partition without swap_gib",
                file(&EMBEDDED_TARGETS.replace("swap_gib = 8\n", "")),
                Err(
                    "target \"nixos-gnome\": recipe nixos-gnome makes a swap partition: set swap_gib",
                ),
            ),
            (
                "swap_gib for a recipe without a swap partition",
                file(&format!("{UBUNTU}swap_gib = 4\n")),
                Err(
                    "target \"ubuntu-gnome\": recipe ubuntu-gnome makes no swap partition: remove swap_gib",
                ),
            ),
        ];
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let scratch = repo.join("target/test-scratch/targets-file");
        let _ = std::fs::remove_dir_all(&scratch);
        for (i, (row, files, want)) in rows.into_iter().enumerate() {
            let root = scratch.join(i.to_string());
            for (rel, text) in &files {
                let path = root.join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, text).unwrap_or_else(|e| panic!("{row}: {e}"));
            }
            let got = Catalog::load(Some(&root.join("targets.toml"))).and_then(|catalog| {
                for t in &catalog.targets {
                    catalog.check_swap(t)?;
                }
                Ok(catalog)
            });
            match (want, got) {
                (Ok(want), Ok(catalog)) => {
                    for (name, port, tested) in want {
                        let t = catalog.get(name).unwrap_or_else(|e| panic!("{row}: {e:#}"));
                        assert_eq!(
                            (t.ssh_port, catalog.tested(t)),
                            (*port, *tested),
                            "{row}: {name}'s ssh port and whether it is tested"
                        );
                    }
                }
                (Ok(_), Err(e)) => panic!("{row}: want Ok, got error: {e:#}"),
                (Err(frag), Ok(_)) => panic!("{row}: want an error with {frag:?}, got Ok"),
                (Err(frag), Err(e)) => {
                    let msg = format!("{e:#}");
                    assert!(msg.contains(frag), "{row}: error {msg:?} lacks {frag:?}");
                }
            }
        }

        // A composed target is its distro's image and layer, its own and the test kit; one
        // that pins its port is what it was when listed, so its base stays. An unknown
        // name's error lists the targets, and the layer a distro and a desktop lack.
        let builtin = Catalog::load(None).unwrap();
        let arch = "ghcr.io/bootcrew/arch-bootc:latest";
        for (name, from, layers) in [
            ("arch-xfce", arch, ["arch", "arch-xfce", "testkit"]),
            ("arch-sway", arch, ["arch", "arch-sway", "testkit"]),
            (
                "fedora-kde",
                "quay.io/fedora/fedora-bootc:45",
                ["fedora", "fedora-kde", "testkit"],
            ),
        ] {
            let BackendSpec::Bootc(b) = &builtin.get(name).unwrap().backend else {
                panic!("{name} is not bootc");
            };
            assert_eq!(
                (b.from.as_str(), &b.layers),
                (from, &layers.map(String::from).to_vec()),
                "{name}"
            );
        }
        assert_eq!(builtin.get("arch-xfce").unwrap().session, Session::X11);
        let custom = Catalog::assemble(Some((&distro("alpine", 50), "custom")), None).unwrap();
        let unknown = format!("{:#}", custom.get("alpine-sway").unwrap_err());
        assert!(
            unknown.contains("images/alpine-sway/Containerfile")
                && unknown.contains("arch-sway, arch-xfce"),
            "{unknown}"
        );

        // Every built-in pair has either a runnable target or a reason visible to the CLI.
        let file: RawFile = toml::from_str(EMBEDDED_TARGETS).unwrap();
        for d in file.distro {
            for k in builtin.desktops() {
                let name = format!("{}-{}", d.name, k.name);
                if k.name == "ratspace" {
                    let t = builtin.get(&name).unwrap();
                    assert_eq!(
                        t.desktop_version.as_deref(),
                        Some(composition::RATSPACE_VERSION),
                        "{name}"
                    );
                }
                if let Some(reason) = builtin.unavailable.get(&name) {
                    let error = builtin.get(&name).unwrap_err().to_string();
                    assert!(
                        !reason.is_empty() && error.contains(reason),
                        "{name}: {error}"
                    );
                    continue;
                }
                let t = builtin.get(&name).unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(t.session, k.session, "{name}");
                match (&t.backend, &d.disk) {
                    (BackendSpec::Disk(spec), Some(disk)) => {
                        assert_eq!(spec, disk, "{name}");
                        if disk.recipe == name {
                            assert!(t.plan.is_none(), "{name}");
                        } else {
                            assert!(matches!(t.plan, Some(Plan::Disk(_))), "{name}");
                        }
                    }
                    (BackendSpec::Bootc(b), None) if k.name == "ratspace" => {
                        assert_eq!(b.layers, [d.name.as_str(), "testkit"], "{name}");
                        assert!(matches!(t.plan, Some(Plan::Bootc(_))), "{name}");
                    }
                    (BackendSpec::Bootc(_), None) => assert!(t.plan.is_none(), "{name}"),
                    _ => panic!("{name}: wrong backend"),
                }
            }
        }
        for (name, version) in [
            ("ubuntu-gnome", "46"),
            ("mint-cinnamon", "6.6"),
            ("nixos-gnome", "51"),
        ] {
            assert_eq!(
                builtin.get(name).unwrap().desktop_version.as_deref(),
                Some(version),
                "{name}"
            );
        }

        // Every desktop and layer of the repo is built into the binary: a layer that is not
        // composes no target.
        for dir in ["desktops", "images"] {
            for e in std::fs::read_dir(repo.join(dir)).unwrap() {
                let name = e.unwrap().file_name().into_string().unwrap();
                let rel = match dir {
                    "images" => format!("images/{name}/Containerfile"),
                    _ => format!("desktops/{name}"),
                };
                assert!(embedded(&rel).is_some(), "{rel} is not built in");
            }
        }

        // A --targets folder whose recipe file is a symlink: the swap check reads through it.
        let root = repo.join("target/test-scratch/swap-symlink");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("recipes/nixos-gnome")).unwrap();
        std::os::unix::fs::symlink(
            repo.join("recipes/nixos-gnome/install.sh.in"),
            root.join("recipes/nixos-gnome/install.sh.in"),
        )
        .unwrap();
        std::fs::write(root.join("targets.toml"), "").unwrap();
        let catalog = Catalog::load(Some(&root.join("targets.toml"))).unwrap();
        catalog
            .check_swap(catalog.get("nixos-gnome").unwrap())
            .expect("swap_gib set, the swap partition behind a symlink");
    }
}
