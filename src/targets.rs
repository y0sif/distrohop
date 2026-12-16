//! The target catalog: `targets.toml`, the desktops, and the recipe and layer files they
//! point at.
//!
//! A target is one distro with one desktop. A targets file lists some (`[[target]]`);
//! the others are composed: a bootc distro (`[[distro]]`) and a desktop
//! (`desktops/<name>.toml`) make the target `<distro>-<desktop>` when the layer
//! `images/<distro>-<desktop>/` exists. Its layers are the distro's, that one and
//! [`TESTKIT`]; its ssh port is [`COMPOSED_PORTS`] + 100 × the distro's number + the
//! desktop's, so adding a distro or a desktop never moves a port. A listed target wins
//! over the composed one of its name.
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
        "images/fedora-kde/Containerfile",
        include_str!("../images/fedora-kde/Containerfile"),
    ),
    (
        "images/testkit/Containerfile",
        include_str!("../images/testkit/Containerfile"),
    ),
];

/// A composed target's ssh port is this + 100 × its distro's number + its desktop's.
const COMPOSED_PORTS: u16 = 22000;

/// The last layer of every composed target: the guest user and distrohop's ssh key.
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

#[derive(Debug, Clone, Deserialize)]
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

/// A distro bootc targets are composed on.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Distro {
    name: String,
    version: String,
    /// The image its layer builds on.
    from: String,
    /// Its own layer, under images/.
    layer: String,
    /// 1 to 99, never changed: the hundreds of its composed targets' ssh ports.
    number: u16,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTarget {
    name: String,
    distro: String,
    version: String,
    desktop: String,
    desktop_version: Option<String>,
    session: Session,
    backend: BackendKind,
    ssh_port: u16,
    user: String,
    password: String,
    disk: Option<DiskSpec>,
    bootc: Option<BootcSpec>,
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
    /// Names the targets files' maintainers tested.
    tested: Vec<String>,
    desktops: BTreeMap<String, Arc<Desktop>>,
    /// The `--targets` file's directory, whose files win over the built-in ones.
    root: Option<PathBuf>,
}

/// One targets file, validated.
struct File {
    tested: Vec<String>,
    distros: Vec<Distro>,
    targets: Vec<Target>,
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
            tested: Vec::new(),
            desktops: BTreeMap::new(),
            root,
        };
        c.desktops = c.read_desktops()?;
        let mut distros = BTreeMap::new();
        let mut listed = BTreeMap::new();
        for (text, name) in [(EMBEDDED_TARGETS, "built-in targets.toml")]
            .into_iter()
            .chain(own)
        {
            let file = c.parse(text).with_context(|| name.to_string())?;
            c.tested.extend(file.tested);
            distros.extend(file.distros.into_iter().map(|d| (d.name.clone(), d)));
            listed.extend(file.targets.into_iter().map(|t| (t.name.clone(), t)));
        }
        let mut numbers = BTreeMap::new();
        for d in distros.values() {
            if let Some(other) = numbers.insert(d.number, &d.name) {
                bail!("distro {:?}: number {} is {other}'s too", d.name, d.number);
            }
        }
        let mut composed = BTreeMap::new();
        for d in distros.values() {
            for k in c.desktops.values() {
                let name = format!("{}-{}", d.name, k.name);
                if listed.contains_key(&name) || !c.has_layer(&name) {
                    continue;
                }
                let t = c
                    .compose(d, k)
                    .with_context(|| format!("distro {:?} with desktop {:?}", d.name, k.name))?;
                if composed.insert(name.clone(), t).is_some() {
                    bail!("two distro and desktop pairs make the target {name:?}");
                }
            }
        }
        listed.append(&mut composed);
        c.targets = listed.into_values().collect();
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
        if let Some(bad) = c.tested.iter().find(|n| !c.names().contains(&n.as_str())) {
            bail!("tested: there is no target {bad:?}");
        }
        Ok(c)
    }

    pub fn get(&self, name: &str) -> Result<&Target> {
        match self.targets.iter().find(|t| t.name == name) {
            Some(t) => Ok(t),
            None => bail!(
                "no target named {name:?}; targets: {}",
                self.names().join(", ")
            ),
        }
    }

    pub fn names(&self) -> Vec<&str> {
        self.targets.iter().map(|t| t.name.as_str()).collect()
    }

    /// Whether the maintainers of a targets file tested `t`.
    pub fn tested(&self, t: &Target) -> bool {
        self.tested.contains(&t.name)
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
            let place = match self.local(&rel) {
                Some(path) => path.display().to_string(),
                None => format!("built-in {rel}"),
            };
            if !is_id(&name) {
                bail!("{place}: a desktop's name is lowercase letters, digits and '-'");
            }
            let d = Desktop::parse(&name, &self.read_file(&rel)?).with_context(|| place.clone())?;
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
        for t in raw.target {
            let name = t.name.clone();
            if !names.insert(name.clone()) {
                bail!("target {name:?} is listed twice");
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
        })
    }

    /// The target of distro `d` with desktop `k`.
    fn compose(&self, d: &Distro, k: &Desktop) -> Result<Target> {
        let name = format!("{}-{}", d.name, k.name);
        self.validate(RawTarget {
            distro: d.name.clone(),
            version: d.version.clone(),
            desktop: k.name.clone(),
            desktop_version: None,
            session: k.session,
            backend: BackendKind::Bootc,
            ssh_port: COMPOSED_PORTS + 100 * d.number + k.number,
            user: GUEST.to_string(),
            password: GUEST.to_string(),
            disk: None,
            bootc: Some(BootcSpec {
                from: d.from.clone(),
                layers: vec![d.layer.clone(), name.clone(), TESTKIT.to_string()],
                disk_gib: default_bootc_disk_gib(),
            }),
            name,
        })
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
        for (key, value) in [
            ("distro", &t.distro),
            ("version", &t.version),
            ("desktop", &t.desktop),
            ("password", &t.password),
        ] {
            if value.trim().is_empty() {
                bail!("{key} is empty");
            }
        }
        let Some(desktop) = self.desktops.get(&t.desktop) else {
            bail!(
                "no desktop {:?} (desktops/{}.toml); desktops: {}",
                t.desktop,
                t.desktop,
                self.desktops.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        };
        if t.ssh_port < 1024 {
            bail!("ssh_port {} is below 1024", t.ssh_port);
        }
        if !is_user_name(&t.user) {
            bail!("user {:?} is not a valid Linux user name", t.user);
        }
        let backend = match (t.backend, t.disk, t.bootc) {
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
            distro: t.distro,
            version: t.version,
            desktop: desktop.clone(),
            desktop_version: t.desktop_version,
            session: t.session,
            ssh_port: t.ssh_port,
            user: t.user,
            password: t.password,
            backend,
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
        if !is_id(&d.name) || !is_id(&d.layer) {
            bail!("name and layer must be lowercase letters, digits and '-'");
        }
        if d.version.trim().is_empty() {
            bail!("version is empty");
        }
        check_image(&d.from)?;
        if !self.has_layer(&d.layer) {
            bail!(
                "layer {:?} has no images/{}/Containerfile",
                d.layer,
                d.layer
            );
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
                "target {:?}: recipe {} makes a swap partition: set swap_gib (GiB) in its \
                 [target.disk]",
                t.name,
                d.recipe
            ),
            (false, Some(_)) => bail!(
                "target {:?}: recipe {} makes no swap partition: remove swap_gib from its \
                 [target.disk]",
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
    /// and either targets the catalog must then have, by name and ssh port, or a fragment of
    /// the error it must fail with. Every disk target must agree with its recipe.
    #[test]
    fn targets_file_validation() {
        let dup_name = format!("{UBUNTU}{}", UBUNTU.replace("2297", "2299"));
        let dup_port = format!("{UBUNTU}{}", SWAY.replace("2298", "2297"));
        let xfce = include_str!("../desktops/xfce.toml");
        let lxqt = xfce.replace("number = 6", "number = 99");
        let layer = "ARG BASE\nFROM ${BASE}\n";
        type Files = Vec<(&'static str, String)>;
        type Want<'a> = Result<&'a [(&'a str, u16)], &'a str>;
        let file = |text: &str| vec![("targets.toml", text.to_string())];
        let rows: Vec<(&str, Files, Want)> = vec![
            ("built-in file", file(EMBEDDED_TARGETS), Ok(&[])),
            (
                // The built-in targets, listed and composed: a port never moves.
                "an empty file adds nothing",
                file(""),
                Ok(&[
                    ("arch-cinnamon", 22103),
                    ("arch-cosmic", 22108),
                    ("arch-gnome", 22101),
                    ("arch-hyprland", 2302),
                    ("arch-i3", 22107),
                    ("arch-kde", 22104),
                    ("arch-sway", 2298),
                    ("arch-xfce", 22106),
                    ("fedora-kde", 2303),
                    ("gentoo-sway", 2300),
                    ("mint-cinnamon", 2299),
                    ("nixos-gnome", 2301),
                    ("ubuntu-gnome", 2297),
                ]),
            ),
            (
                "a listed target wins over the composed one",
                file(
                    &SWAY
                        .replace("arch-sway\"\n", "arch-xfce\"\n")
                        .replace("2298", "2400"),
                ),
                Ok(&[("arch-xfce", 2400), ("arch-sway", 2298)]),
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
                Ok(&[("arch-mine", 2400)]),
            ),
            (
                "a desktop and a layer next to the file compose a target",
                vec![
                    ("targets.toml", String::new()),
                    ("desktops/lxqt.toml", lxqt.clone()),
                    ("images/arch-lxqt/Containerfile", layer.to_string()),
                ],
                Ok(&[("arch-lxqt", 22199), ("arch-xfce", 22106)]),
            ),
            (
                "a desktop next to the file wins over the built-in one",
                vec![
                    ("targets.toml", String::new()),
                    ("desktops/xfce.toml", lxqt.clone()),
                ],
                Ok(&[("arch-xfce", 22199)]),
            ),
            (
                "a distro in the file wins over the built-in one",
                file(
                    "[[distro]]\nname = \"arch\"\nversion = \"rolling\"\n\
                     from = \"localhost/arch\"\nlayer = \"arch\"\nnumber = 3\n",
                ),
                Ok(&[("arch-xfce", 22306), ("arch-sway", 2298)]),
            ),
            (
                "two desktops with one number",
                vec![
                    ("targets.toml", String::new()),
                    ("desktops/lxqt.toml", xfce.to_string()),
                ],
                Err("number 6 is lxqt's too"),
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
                "a desktop file without a terminal",
                vec![
                    ("targets.toml", String::new()),
                    (
                        "desktops/lxqt.toml",
                        "number = 99\nsession = \"x11\"\nprocess = \"a\"\nanswers = \"b\"\n"
                            .to_string(),
                    ),
                ],
                Err("missing field `terminal`"),
            ),
            (
                "a port a composed target has",
                file(&UBUNTU.replace("2297", "22106")),
                Err("ssh_port 22106 is already used by arch-xfce"),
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
                    for (name, port) in want {
                        let t = catalog.get(name).unwrap_or_else(|e| panic!("{row}: {e:#}"));
                        assert_eq!(t.ssh_port, *port, "{row}: {name}'s ssh port");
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

        // A composed target is its distro's layer, its own and the test kit; an unknown
        // name's error lists the targets.
        let builtin = Catalog::load(None).unwrap();
        let xfce = builtin.get("arch-xfce").unwrap();
        let BackendSpec::Bootc(b) = &xfce.backend else {
            panic!("arch-xfce is not bootc");
        };
        assert_eq!(b.layers, ["arch", "arch-xfce", "testkit"]);
        assert_eq!(xfce.session, Session::X11);
        let unknown = format!("{:#}", builtin.get("arch-lxqt").unwrap_err());
        assert!(unknown.contains("arch-sway, arch-xfce"), "{unknown}");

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
