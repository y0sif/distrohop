//! The target catalog: `targets.toml` and the recipe files it points at.
//!
//! The binary embeds the repo's `targets.toml`, recipes, image layers and
//! scenarios. `--targets FILE` (or `DISTROHOP_TARGETS`) loads another file
//! instead; its recipes, layers and scenarios are then read from `recipes/`,
//! `images/` and `scenarios/` next to it. Every target is validated on load, so a
//! bad file fails before any VM work starts.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

const EMBEDDED_TARGETS: &str = include_str!("../targets.toml");

/// Recipe and image files built into the binary, by path relative to the repo root.
const EMBEDDED_FILES: &[(&str, &str)] = &[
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
        "images/sway/Containerfile",
        include_str!("../images/sway/Containerfile"),
    ),
    (
        "images/testkit/Containerfile",
        include_str!("../images/testkit/Containerfile"),
    ),
];

/// Scenario files built into the binary: `scenarios/<name>/<file>`, any bytes.
const EMBEDDED_SCENARIOS: &[(&str, &[u8])] = &[
    (
        "scenarios/whisrs-dictation/run",
        include_bytes!("../scenarios/whisrs-dictation/run"),
    ),
    (
        "scenarios/whisrs-dictation/params",
        include_bytes!("../scenarios/whisrs-dictation/params"),
    ),
    (
        "scenarios/whisrs-dictation/scenario.toml",
        include_bytes!("../scenarios/whisrs-dictation/scenario.toml"),
    ),
    (
        "scenarios/whisrs-dictation/verdict",
        include_bytes!("../scenarios/whisrs-dictation/verdict"),
    ),
    (
        "scenarios/whisrs-dictation/speech.wav",
        include_bytes!("../scenarios/whisrs-dictation/speech.wav"),
    ),
    (
        "scenarios/whisrs-dictation/local-build",
        include_bytes!("../scenarios/whisrs-dictation/local-build"),
    ),
    (
        "scenarios/whisrs-dictation/builder.Containerfile",
        include_bytes!("../scenarios/whisrs-dictation/builder.Containerfile"),
    ),
    (
        "scenarios/whisrs-dictation/local-curl",
        include_bytes!("../scenarios/whisrs-dictation/local-curl"),
    ),
];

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
    #[serde(default)]
    target: Vec<RawTarget>,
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
    pub desktop: String,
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

/// The loaded targets plus where their recipe files come from.
pub struct Catalog {
    pub targets: Vec<Target>,
    /// Directory holding `recipes/` and `images/`; `None` reads the embedded copies.
    root: Option<PathBuf>,
}

impl Catalog {
    /// Loads `path`, or the embedded `targets.toml` when `path` is `None`.
    pub fn load(path: Option<&Path>) -> Result<Catalog> {
        match path {
            None => Ok(Catalog {
                targets: parse(EMBEDDED_TARGETS).context("built-in targets.toml")?,
                root: None,
            }),
            Some(path) => {
                let text = std::fs::read_to_string(path)
                    .with_context(|| format!("reading {}", path.display()))?;
                let targets = parse(&text).with_context(|| format!("{}", path.display()))?;
                let root = path
                    .parent()
                    .map(|p| {
                        if p.as_os_str().is_empty() {
                            PathBuf::from(".")
                        } else {
                            p.to_path_buf()
                        }
                    })
                    .unwrap_or_else(|| PathBuf::from("."));
                Ok(Catalog {
                    targets,
                    root: Some(root),
                })
            }
        }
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

    /// Reads a file of the repo layout (`recipes/<recipe>/<file>`,
    /// `images/<layer>/Containerfile`).
    pub fn read_file(&self, rel: &str) -> Result<String> {
        match &self.root {
            Some(root) => {
                let path = root.join(rel);
                std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))
            }
            None => EMBEDDED_FILES
                .iter()
                .find(|(p, _)| *p == rel)
                .map(|(_, text)| (*text).to_string())
                .with_context(|| format!("{rel} is not built into this binary")),
        }
    }
}

impl Catalog {
    /// The scenarios there are, by name.
    pub fn scenario_names(&self) -> Vec<String> {
        let mut names: Vec<String> = match &self.root {
            Some(root) => std::fs::read_dir(root.join("scenarios"))
                .map(|dir| {
                    dir.filter_map(|e| e.ok())
                        .filter(|e| e.path().is_dir())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default(),
            None => EMBEDDED_SCENARIOS
                .iter()
                .filter_map(|(p, _)| p.split('/').nth(1).map(String::from))
                .collect(),
        };
        names.sort();
        names.dedup();
        names
    }

    /// The files of scenario `name` (`scenarios/<name>/`, files at its top level),
    /// by file name. Fails when it has no `run`.
    pub fn scenario_files(&self, name: &str) -> Result<Vec<(String, Vec<u8>)>> {
        let unknown = || {
            anyhow::anyhow!(
                "no scenario named {name:?}; scenarios: {}",
                self.scenario_names().join(", ")
            )
        };
        if !is_id(name) {
            return Err(unknown());
        }
        let mut files = Vec::new();
        match &self.root {
            Some(root) => {
                let dir = root.join("scenarios").join(name);
                let entries = std::fs::read_dir(&dir).map_err(|_| unknown())?;
                for e in entries {
                    let e = e?;
                    if e.file_type()?.is_file() {
                        let bytes = std::fs::read(e.path())
                            .with_context(|| format!("reading {}", e.path().display()))?;
                        files.push((e.file_name().to_string_lossy().into_owned(), bytes));
                    }
                }
            }
            None => {
                let prefix = format!("scenarios/{name}/");
                for (path, bytes) in EMBEDDED_SCENARIOS {
                    if let Some(file) = path.strip_prefix(&prefix) {
                        files.push((file.to_string(), bytes.to_vec()));
                    }
                }
            }
        }
        if files.is_empty() {
            return Err(unknown());
        }
        if !files.iter().any(|(f, _)| f == "run") {
            bail!("scenario {name:?} has no `run` script");
        }
        files.sort();
        Ok(files)
    }

    /// Refuses a disk target whose swap_gib disagrees with its recipe: set exactly when
    /// a file of the recipe holds `@SWAP_GIB@`. `distrohop build` asks before any download.
    pub fn check_swap(&self, t: &Target) -> Result<()> {
        let BackendSpec::Disk(d) = &t.backend else {
            return Ok(());
        };
        let prefix = format!("recipes/{}/", d.recipe);
        let texts: Vec<String> = match &self.root {
            Some(root) => {
                let dir = root.join(&prefix);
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

/// Parses and validates a targets file.
fn parse(text: &str) -> Result<Vec<Target>> {
    let raw: RawFile = toml::from_str(text)?;
    if raw.target.is_empty() {
        bail!("no [[target]] entries");
    }
    let mut names = HashSet::new();
    let mut ports = HashSet::new();
    let mut targets = Vec::with_capacity(raw.target.len());
    for t in raw.target {
        let name = t.name.clone();
        let target = validate(t).with_context(|| format!("target {name:?}"))?;
        if !names.insert(target.name.clone()) {
            bail!("target {name:?} is listed twice");
        }
        if !ports.insert(target.ssh_port) {
            bail!(
                "target {name:?}: ssh_port {} is already used by another target",
                target.ssh_port
            );
        }
        targets.push(target);
    }
    Ok(targets)
}

fn validate(t: RawTarget) -> Result<Target> {
    if !is_id(&t.name) {
        bail!("name must be lowercase letters, digits and '-', starting with a letter or digit");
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
    crate::desktop::lookup(&t.desktop)?;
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
            validate_bootc(&bootc)?;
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
        desktop: t.desktop,
        desktop_version: t.desktop_version,
        session: t.session,
        ssh_port: t.ssh_port,
        user: t.user,
        password: t.password,
        backend,
        instance: Instance::Main,
    })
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

fn validate_bootc(b: &BootcSpec) -> Result<()> {
    if b.from.trim().is_empty() || b.from.contains(char::is_whitespace) {
        bail!("bootc.from must be an image reference");
    }
    if b.layers.is_empty() {
        bail!("bootc.layers is empty");
    }
    if let Some(bad) = b.layers.iter().find(|l| !is_id(l)) {
        bail!("bootc layer {bad:?} must name a directory under images/ ([a-z0-9-])");
    }
    check_disk_gib(b.disk_gib)
}

fn check_disk_gib(gib: u32) -> Result<()> {
    if !(10..=500).contains(&gib) {
        bail!("disk_gib {gib} is outside 10..=500");
    }
    Ok(())
}

fn is_id(s: &str) -> bool {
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
layers = ["arch", "sway", "testkit"]
"#;

    /// Each row: a description, the file text, and `None` when it must load and agree with
    /// the built-in recipes, or `Some(fragment)` of the error it must fail with.
    #[test]
    fn targets_file_validation() {
        let dup_name = format!("{UBUNTU}{}", UBUNTU.replace("2297", "2299"));
        let dup_port = format!("{UBUNTU}{}", SWAY.replace("2298", "2297"));
        let rows: Vec<(&str, String, Option<&str>)> = vec![
            ("built-in file", EMBEDDED_TARGETS.to_string(), None),
            ("empty file", String::new(), Some("no [[target]]")),
            ("duplicate name", dup_name, Some("listed twice")),
            ("duplicate ssh port", dup_port, Some("already used")),
            (
                "bad name",
                UBUNTU.replace("\"ubuntu-gnome\"\ndistro", "\"Ubuntu_GNOME\"\ndistro"),
                Some("name must be"),
            ),
            (
                "name ending like a test VM's domain",
                UBUNTU.replace("\"ubuntu-gnome\"\ndistro", "\"ubuntu-test\"\ndistro"),
                Some("must not end in \"-test\""),
            ),
            (
                "desktop with no readiness check",
                UBUNTU.replace("desktop = \"gnome\"", "desktop = \"kde\""),
                Some("desktop \"kde\""),
            ),
            (
                "privileged ssh port",
                UBUNTU.replace("2297", "22"),
                Some("below 1024"),
            ),
            (
                "bad user",
                UBUNTU.replace("user = \"tester\"", "user = \"Tester X\""),
                Some("not a valid Linux user"),
            ),
            (
                "disk backend without its table",
                UBUNTU.split("[target.disk]").next().unwrap().to_string(),
                Some("needs a [target.disk]"),
            ),
            (
                "disk backend with a bootc table too",
                format!("{UBUNTU}[target.bootc]\nfrom = \"x\"\nlayers = []\n"),
                Some("needs a [target.disk]"),
            ),
            (
                "bootc backend without its table",
                SWAY.split("[target.bootc]").next().unwrap().to_string(),
                Some("needs a [target.bootc]"),
            ),
            (
                "short sha256",
                UBUNTU.replace("e907d92e", "e907"),
                Some("64 hex digits"),
            ),
            (
                "iso url without a file name",
                UBUNTU.replace("https://example.org/u.iso", "https://example.org/"),
                Some("iso_url"),
            ),
            (
                "bootc layer that is not a directory name",
                SWAY.replace("\"testkit\"]", "\"../testkit\"]"),
                Some("bootc layer"),
            ),
            (
                "bootc without layers",
                SWAY.replace("[\"arch\", \"sway\", \"testkit\"]", "[]"),
                Some("layers is empty"),
            ),
            (
                "bootc from that is not an image reference",
                SWAY.replace("ghcr.io/bootcrew/arch-bootc:latest", "arch bootc"),
                Some("image reference"),
            ),
            (
                "bootc backend with a disk too small",
                format!("{SWAY}disk_gib = 5\n"),
                Some("disk_gib 5"),
            ),
            (
                "disk backend with a disk too large",
                format!("{UBUNTU}disk_gib = 900\n"),
                Some("disk_gib 900"),
            ),
            (
                "swap over half the disk",
                format!("{UBUNTU}swap_gib = 16\n"),
                Some("swap_gib 16 is outside 1..=15"),
            ),
            (
                "no swap",
                format!("{UBUNTU}swap_gib = 0\n"),
                Some("swap_gib 0 is outside 1..=15"),
            ),
            (
                "a recipe's swap partition without swap_gib",
                EMBEDDED_TARGETS.replace("swap_gib = 8\n", ""),
                Some(
                    "target \"nixos-gnome\": recipe nixos-gnome makes a swap partition: set swap_gib",
                ),
            ),
            (
                "swap_gib for a recipe without a swap partition",
                format!("{UBUNTU}swap_gib = 4\n"),
                Some(
                    "target \"ubuntu-gnome\": recipe ubuntu-gnome makes no swap partition: remove swap_gib",
                ),
            ),
        ];
        for (row, text, want_err) in rows {
            let got = parse(&text).and_then(|targets| {
                let catalog = Catalog {
                    targets,
                    root: None,
                };
                catalog
                    .targets
                    .iter()
                    .try_for_each(|t| catalog.check_swap(t))
            });
            match (want_err, got) {
                (None, Ok(_)) => {}
                (None, Err(e)) => panic!("{row}: want Ok, got error: {e:#}"),
                (Some(frag), Ok(_)) => panic!("{row}: want an error with {frag:?}, got Ok"),
                (Some(frag), Err(e)) => {
                    let msg = format!("{e:#}");
                    assert!(msg.contains(frag), "{row}: error {msg:?} lacks {frag:?}");
                }
            }
        }

        // A --targets folder whose recipe file is a symlink: the swap check reads through it.
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = repo.join("target/test-scratch/swap-symlink");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("recipes/nixos-gnome")).unwrap();
        std::os::unix::fs::symlink(
            repo.join("recipes/nixos-gnome/install.sh.in"),
            root.join("recipes/nixos-gnome/install.sh.in"),
        )
        .unwrap();
        let catalog = Catalog {
            targets: parse(EMBEDDED_TARGETS).unwrap(),
            root: Some(root),
        };
        let nixos = catalog.targets.iter().find(|t| t.name == "nixos-gnome");
        catalog
            .check_swap(nixos.unwrap())
            .expect("swap_gib set, the swap partition behind a symlink");
    }
}
