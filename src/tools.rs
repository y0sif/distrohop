//! The host's QEMU, qemu-img, passt and UEFI firmware: a [host] setting's path, used as
//! is, else looked up where Arch, Fedora, Debian, Ubuntu and openSUSE put them.
//!
//! The firmware is an x86_64 UEFI for q35 with its code and a variables template in
//! flash, no Secure Boot, enrolled keys or SMM, 4 MiB in all; raw ahead of qcow2
//! (Fedora ships its 4 MiB build as qcow2 only). The first QEMU firmware descriptor that
//! names one wins: the files of `/usr/share/qemu/firmware/`, each replaced by one of
//! the same name in `/etc/qemu/firmware/` (an empty one hides it), in name order, as
//! libvirt reads them. Without one, a distro's own pair ([`KNOWN_FIRMWARE`]). libvirt's
//! firmware autoselection takes only a pair a descriptor names, so any other pair is
//! given to it as is ([`Firmware::descriptor`]).
//!
//! Programs: `/usr/bin` (every one of those distros), then PATH. qemu-img is taken from
//! next to qemu-system-x86_64 first: an Android SDK puts an old one of its own on PATH.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::Deserialize;

/// The size of the firmware's flash, code and variables together.
const FLASH_SIZE: u64 = 4 << 20;

/// Each distro's 4 MiB pair without Secure Boot, from its package's file list, for a
/// host whose descriptors name none: who ships it, code, variables template, format.
const KNOWN_FIRMWARE: [(&str, &str, &str, Format); 4] = [
    (
        "Arch",
        "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
        "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
        Format::Raw,
    ),
    (
        "Debian, Ubuntu",
        "/usr/share/OVMF/OVMF_CODE_4M.fd",
        "/usr/share/OVMF/OVMF_VARS_4M.fd",
        Format::Raw,
    ),
    (
        "openSUSE",
        "/usr/share/qemu/ovmf-x86_64-4m-code.bin",
        "/usr/share/qemu/ovmf-x86_64-4m-vars.bin",
        Format::Raw,
    ),
    (
        "Fedora",
        "/usr/share/edk2/ovmf/OVMF_CODE_4M.qcow2",
        "/usr/share/edk2/ovmf/OVMF_VARS_4M.qcow2",
        Format::Qcow2,
    ),
];

const DESCRIPTOR_DIRS: [&str; 2] = ["/usr/share/qemu/firmware", "/etc/qemu/firmware"];

/// A program distrohop runs: its [host] key, file name, and the packages that ship it.
struct Program {
    key: &'static str,
    name: &'static str,
    packages: &'static str,
}

const QEMU_SYSTEM: Program = Program {
    key: "qemu_system",
    name: "qemu-system-x86_64",
    packages: "qemu-system-x86 (Arch, Debian, Ubuntu), qemu-system-x86-core (Fedora) or \
               qemu-x86 (openSUSE)",
};
const QEMU_IMG: Program = Program {
    key: "qemu_img",
    name: "qemu-img",
    packages: "qemu-img (Arch, Fedora, openSUSE) or qemu-utils (Debian, Ubuntu)",
};
const PASST: Program = Program {
    key: "passt",
    name: "passt",
    packages: "passt",
};

/// How a firmware file is stored; the domain's loader and variables are the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Raw,
    Qcow2,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::Raw => "raw",
            Format::Qcow2 => "qcow2",
        }
    }

    fn parse(s: &str) -> Option<Format> {
        [Format::Raw, Format::Qcow2]
            .into_iter()
            .find(|f| f.name() == s)
    }

    /// A file's: qcow2 by its magic, else raw.
    fn of(path: &Path) -> Format {
        match qcow2_size(path) {
            Some(_) => Format::Qcow2,
            None => Format::Raw,
        }
    }
}

/// The virtual size of a qcow2 image, `None` when `path` is not one.
fn qcow2_size(path: &Path) -> Option<u64> {
    let mut head = [0u8; 32];
    File::open(path).ok()?.read_exact(&mut head).ok()?;
    let size: [u8; 8] = head[24..32].try_into().ok()?;
    (head[..4] == *b"QFI\xfb").then(|| u64::from_be_bytes(size))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Firmware {
    pub code: PathBuf,
    /// The template a domain's own UEFI variables start as.
    pub vars: PathBuf,
    pub format: Format,
    /// The descriptor that names the pair; `None`: libvirt gets the pair as is.
    pub descriptor: Option<PathBuf>,
}

/// Where the host's tools are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tools {
    pub qemu_system: PathBuf,
    pub qemu_img: PathBuf,
    pub passt: PathBuf,
    pub firmware: Firmware,
}

/// Each tool, or why it is missing.
pub struct Lookup {
    pub qemu_system: Result<PathBuf, String>,
    pub qemu_img: Result<PathBuf, String>,
    pub passt: Result<PathBuf, String>,
    pub firmware: Result<Firmware, String>,
}

impl Lookup {
    /// The path of the tool a [host] key names, `Err` when it is missing.
    pub fn path(&self, key: &str) -> Option<Result<&Path, ()>> {
        fn path(r: &Result<PathBuf, String>) -> Result<&Path, ()> {
            r.as_deref().map_err(drop)
        }
        let fw = self.firmware.as_ref().map_err(drop);
        match key {
            "qemu_system" => Some(path(&self.qemu_system)),
            "qemu_img" => Some(path(&self.qemu_img)),
            "passt" => Some(path(&self.passt)),
            "ovmf_code" => Some(fw.map(|f| f.code.as_path())),
            "ovmf_vars" => Some(fw.map(|f| f.vars.as_path())),
            _ => None,
        }
    }

    /// Every tool, or an error naming each one missing.
    pub fn tools(self) -> Result<Tools> {
        match (self.qemu_system, self.qemu_img, self.passt, self.firmware) {
            (Ok(qemu_system), Ok(qemu_img), Ok(passt), Ok(firmware)) => Ok(Tools {
                qemu_system,
                qemu_img,
                passt,
                firmware,
            }),
            (a, b, c, d) => {
                let missing: Vec<String> = [a.err(), b.err(), c.err(), d.err()]
                    .into_iter()
                    .flatten()
                    .collect();
                bail!("{}", missing.join("\n"))
            }
        }
    }
}

/// The [host] keys that set a tool's path; `None`: looked up.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    pub qemu_system: Option<PathBuf>,
    pub qemu_img: Option<PathBuf>,
    pub passt: Option<PathBuf>,
    pub ovmf_code: Option<PathBuf>,
    pub ovmf_vars: Option<PathBuf>,
}

impl Overrides {
    /// Each tool on this host.
    pub fn lookup(&self) -> Lookup {
        lookup(
            Path::new("/"),
            self,
            &std::env::var_os("PATH").unwrap_or_default(),
        )
    }

    /// The tools on this host, or an error naming each one missing.
    pub fn find(&self) -> Result<Tools> {
        self.lookup().tools()
    }
}

/// Each tool under `root` (`/` but in tests), with `$PATH` `path_var`.
fn lookup(root: &Path, set: &Overrides, path_var: &OsStr) -> Lookup {
    let qemu_system = program(
        &QEMU_SYSTEM,
        set.qemu_system.as_deref(),
        root,
        None,
        path_var,
    );
    let next_to = qemu_system
        .as_ref()
        .ok()
        .map(|q| q.with_file_name(QEMU_IMG.name));
    let qemu_img = program(&QEMU_IMG, set.qemu_img.as_deref(), root, next_to, path_var);
    Lookup {
        qemu_system,
        qemu_img,
        passt: program(&PASST, set.passt.as_deref(), root, None, path_var),
        firmware: firmware(root, set),
    }
}

/// `p` under `root`: `/usr/bin/x` is `<root>/usr/bin/x`.
fn under(root: &Path, p: impl AsRef<Path>) -> PathBuf {
    let p = p.as_ref();
    root.join(p.strip_prefix("/").unwrap_or(p))
}

fn executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// A [host] key's path, when it is a file (an executable one for `program`).
fn checked(key: &str, path: &Path, program: bool) -> Result<PathBuf, String> {
    let wrong = match fs::metadata(path) {
        Err(_) => "no such file",
        Ok(m) if !m.is_file() => "not a file",
        Ok(_) if program && !executable(path) => "not executable",
        Ok(_) => return Ok(path.to_path_buf()),
    };
    Err(format!("[host] {key} = {path:?}: {wrong}"))
}

/// `p`'s path: as set, else `first`, `/usr/bin`, then each directory on `path_var`.
fn program(
    p: &Program,
    set: Option<&Path>,
    root: &Path,
    first: Option<PathBuf>,
    path_var: &OsStr,
) -> Result<PathBuf, String> {
    if let Some(path) = set {
        return checked(p.key, path, true);
    }
    let on_path = std::env::split_paths(path_var)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(p.name));
    first
        .into_iter()
        .chain([under(root, "/usr/bin").join(p.name)])
        .chain(on_path)
        .find(|c| executable(c))
        .ok_or_else(|| {
            format!(
                "{} is not in /usr/bin or on PATH; install {}, or set its path as [host] {}",
                p.name, p.packages, p.key
            )
        })
}

/// The firmware: as set, else the first descriptor's pair that fits (raw first), else a
/// distro's known pair.
fn firmware(root: &Path, set: &Overrides) -> Result<Firmware, String> {
    match (&set.ovmf_code, &set.ovmf_vars) {
        (Some(code), Some(vars)) => {
            let code = checked("ovmf_code", code, false)?;
            let vars = checked("ovmf_vars", vars, false)?;
            let format = Format::of(&code);
            if Format::of(&vars) != format {
                return Err(
                    "[host] ovmf_code and ovmf_vars are not of one format (raw or qcow2)".into(),
                );
            }
            return Ok(Firmware {
                code,
                vars,
                format,
                descriptor: None,
            });
        }
        (None, None) => {}
        _ => return Err("[host] ovmf_code and ovmf_vars go together: set both or neither".into()),
    }
    let mut fits: Vec<Firmware> = descriptors(root)
        .iter()
        .filter_map(|d| fitting(root, d))
        .collect();
    // Stable: descriptor order within a format.
    fits.sort_by_key(|f| f.format != Format::Raw);
    if let Some(f) = fits.into_iter().next() {
        return Ok(f);
    }
    let known = KNOWN_FIRMWARE.map(|(_, code, vars, format)| Firmware {
        code: under(root, code),
        vars: under(root, vars),
        format,
        descriptor: None,
    });
    known
        .into_iter()
        .find(|f| f.code.is_file() && f.vars.is_file())
        .ok_or_else(|| {
            let places: Vec<String> = KNOWN_FIRMWARE
                .iter()
                .map(|(who, code, _, _)| format!("{code} ({who})"))
                .collect();
            format!(
                "no UEFI firmware: no QEMU firmware descriptor in {} names a 4 MiB x86_64 one \
                 without Secure Boot, and none is at {}; install edk2-ovmf (Arch, Fedora), ovmf \
                 (Debian, Ubuntu) or qemu-ovmf-x86_64 (openSUSE), or set its code and variables \
                 template as [host] ovmf_code and ovmf_vars",
                DESCRIPTOR_DIRS.join(" or "),
                places.join(", ")
            )
        })
}

/// QEMU's firmware descriptors in the order a match is taken: by file name, one in
/// `/etc/qemu/firmware` in place of `/usr/share`'s of that name (an empty one, which
/// names nothing, hides it).
fn descriptors(root: &Path) -> Vec<PathBuf> {
    let mut by_name = BTreeMap::new();
    for dir in DESCRIPTOR_DIRS {
        let Ok(entries) = fs::read_dir(under(root, dir)) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.extension() == Some(OsStr::new("json")) {
                by_name.insert(e.file_name(), path);
            }
        }
    }
    by_name.into_values().collect()
}

/// A firmware descriptor, as far as distrohop reads it (QEMU's
/// `docs/interop/firmware.json`).
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Descriptor {
    #[serde(default)]
    interface_types: Vec<String>,
    mapping: Mapping,
    #[serde(default)]
    targets: Vec<Target>,
    #[serde(default)]
    features: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Mapping {
    device: String,
    mode: Option<String>,
    executable: Option<FlashFile>,
    nvram_template: Option<FlashFile>,
}

#[derive(Deserialize)]
struct FlashFile {
    filename: PathBuf,
    format: String,
}

#[derive(Deserialize)]
struct Target {
    architecture: String,
    #[serde(default)]
    machines: Vec<String>,
}

/// The pair `descriptor` names when distrohop's domains can boot it: UEFI for an x86_64
/// q35 machine in split flash (code, variables template), raw or qcow2, 4 MiB, without
/// Secure Boot, enrolled keys or SMM (the domain turns them off).
fn fitting(root: &Path, descriptor: &Path) -> Option<Firmware> {
    let d: Descriptor = serde_json::from_str(&fs::read_to_string(descriptor).ok()?).ok()?;
    let q35 = d.targets.iter().any(|t| {
        t.architecture == "x86_64"
            && t.machines
                .iter()
                .any(|m| m == "*" || m.starts_with("pc-q35-"))
    });
    let barred = ["secure-boot", "enrolled-keys", "requires-smm"];
    if !d.interface_types.iter().any(|i| i == "uefi")
        || d.mapping.device != "flash"
        || d.mapping.mode.as_deref().is_some_and(|m| m != "split")
        || !q35
        || d.features.iter().any(|f| barred.contains(&f.as_str()))
    {
        return None;
    }
    let (code, vars) = (d.mapping.executable?, d.mapping.nvram_template?);
    let format = Format::parse(&code.format)?;
    if Format::parse(&vars.format)? != format {
        return None;
    }
    let (code, vars) = (under(root, &code.filename), under(root, &vars.filename));
    let size = |p: &Path| match format {
        Format::Raw => fs::metadata(p)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len()),
        Format::Qcow2 => qcow2_size(p),
    };
    (size(&code)? + size(&vars)? == FLASH_SIZE).then(|| Firmware {
        code,
        vars,
        format,
        descriptor: Some(descriptor.to_path_buf()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One file of a fake root: a program, a raw firmware file of a size, a qcow2 one of
    /// a virtual size, or a text (a descriptor; empty hides one).
    #[derive(Clone)]
    enum F {
        Prog,
        Raw(u64),
        Qcow2(u64),
        Text(String),
    }

    /// OVMF's 4 MiB split into code and variables, raw and qcow2; Fedora's raw is 2 MiB.
    const CODE: F = F::Raw(3_653_632);
    const VARS: F = F::Raw(540_672);
    const QCODE: F = F::Qcow2(3_653_632);
    const QVARS: F = F::Qcow2(540_672);
    const CODE_2M: F = F::Raw(1_966_080);
    const VARS_2M: F = F::Raw(131_072);

    type Files = Vec<(String, F)>;

    fn programs(dir: &str) -> Files {
        ["qemu-system-x86_64", "qemu-img", "passt"]
            .map(|p| (format!("{dir}/{p}"), F::Prog))
            .to_vec()
    }

    /// `files` in `dir`, and a descriptor for each "NAME CODE VARS [FEATURE,...]": a
    /// pair in `dir` (qcow2 by the extension), NAME in /usr/share/qemu/firmware unless
    /// it is a path.
    fn ovmf(dir: &str, files: &[(&str, F)], descriptors: &[&str]) -> Files {
        let mut out: Files = files
            .iter()
            .map(|(f, kind)| (format!("{dir}/{f}"), kind.clone()))
            .collect();
        for d in descriptors {
            let w: Vec<&str> = d.split_whitespace().collect();
            let features: Vec<&str> = w.get(3).map_or(vec![], |f| f.split(',').collect());
            let format = if w[1].ends_with(".qcow2") {
                "qcow2"
            } else {
                "raw"
            };
            let text = format!(
                r#"{{"interface-types": ["uefi"],
  "mapping": {{"device": "flash", "mode": "split",
    "executable": {{"filename": "{dir}/{}", "format": "{format}"}},
    "nvram-template": {{"filename": "{dir}/{}", "format": "{format}"}}}},
  "targets": [{{"architecture": "x86_64", "machines": ["pc-i440fx-*", "pc-q35-*"]}}],
  "features": {features:?}}}"#,
                w[1], w[2]
            );
            let name = if w[0].contains('/') {
                format!("{}.json", w[0])
            } else {
                format!("/usr/share/qemu/firmware/{}.json", w[0])
            };
            out.push((name, F::Text(text)));
        }
        out
    }

    /// Each row: a host's files under a fake root, its PATH (directories under the
    /// root), the [host] settings (paths under the root), then the tools found, as paths
    /// under the root (qemu-system-x86_64, qemu-img, passt, code, variables, format,
    /// descriptor), or fragments of the error.
    #[test]
    fn host_tools_lookup() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-scratch/host-tools");
        let _ = fs::remove_dir_all(&base);
        let arch = |descriptors: &[&str]| {
            let files = [
                ("OVMF_CODE.4m.fd", CODE),
                ("OVMF_CODE.secboot.4m.fd", CODE),
                ("OVMF_VARS.4m.fd", VARS),
            ];
            ovmf("/usr/share/edk2/x64", &files, descriptors)
        };
        let arch_sb = "50-edk2-ovmf-x86_64-secure-4m OVMF_CODE.secboot.4m.fd OVMF_VARS.4m.fd \
                       secure-boot,requires-smm";
        let arch_x64 = "60-edk2-ovmf-x86_64-4m OVMF_CODE.4m.fd OVMF_VARS.4m.fd acpi-s3";
        let microvm = (
            "/usr/share/qemu/firmware/50-edk2-ovmf-x64-microvm.json".to_string(),
            F::Text(
                r#"{"interface-types": ["uefi"], "mapping": {"device": "memory", "filename":
                "/usr/share/edk2/x64/MICROVM.4m.fd"}, "targets": [{"architecture": "x86_64",
                "machines": ["microvm"]}]}"#
                    .to_string(),
            ),
        );
        let sdk = ("/sdk/emulator/qemu-img".to_string(), F::Prog);
        let fedora = ovmf(
            "/usr/share/edk2/ovmf",
            &[
                ("OVMF_CODE_4M.qcow2", QCODE),
                ("OVMF_CODE_4M.secboot.qcow2", QCODE),
                ("OVMF_VARS_4M.qcow2", QVARS),
                ("OVMF_CODE.fd", CODE_2M),
                ("OVMF_VARS.fd", VARS_2M),
            ],
            &[
                "40-edk2-ovmf-4m-qcow2-x64-sb OVMF_CODE_4M.secboot.qcow2 OVMF_VARS_4M.qcow2 \
                 secure-boot",
                "50-edk2-ovmf-4m-qcow2-x64-nosb OVMF_CODE_4M.qcow2 OVMF_VARS_4M.qcow2 amd-sev",
                "51-edk2-ovmf-2m-raw-x64-nosb OVMF_CODE.fd OVMF_VARS.fd amd-sev",
            ],
        );
        let debian = ovmf(
            "/usr/share/OVMF",
            &[
                ("OVMF_CODE_4M.fd", CODE),
                ("OVMF_CODE_4M.secboot.fd", CODE),
                ("OVMF_VARS_4M.fd", VARS),
            ],
            &[
                "50-edk2-x86_64-secure OVMF_CODE_4M.secboot.fd OVMF_VARS_4M.fd secure-boot",
                "60-edk2-x86_64 OVMF_CODE_4M.fd OVMF_VARS_4M.fd",
            ],
        );
        let opensuse = ovmf(
            "/usr/share/qemu",
            &[
                ("ovmf-x86_64-4m-code.bin", CODE),
                ("ovmf-x86_64-4m-vars.bin", VARS),
                ("ovmf-x86_64-suse-4m-vars.bin", VARS),
                ("ovmf-x86_64-4m-code.qcow2", QCODE),
                ("ovmf-x86_64-4m-vars.qcow2", QVARS),
            ],
            &[
                "60-ovmf-x86_64-qcow2 ovmf-x86_64-4m-code.qcow2 ovmf-x86_64-4m-vars.qcow2",
                "61-ovmf-x86_64-suse ovmf-x86_64-4m-code.bin ovmf-x86_64-suse-4m-vars.bin \
                 secure-boot,enrolled-keys",
                "61-ovmf-x86_64 ovmf-x86_64-4m-code.bin ovmf-x86_64-4m-vars.bin",
            ],
        );
        // Programs on PATH only, an Android SDK's qemu-img first; Arch's firmware, its
        // descriptor hidden by an empty one in /etc, and another pair /etc names.
        let descriptors_only = [
            programs("/nix/bin"),
            vec![sdk.clone()],
            arch(&[arch_x64]),
            vec![(
                "/etc/qemu/firmware/60-edk2-ovmf-x86_64-4m.json".to_string(),
                F::Text(String::new()),
            )],
            ovmf(
                "/opt/fw",
                &[("code.fd", CODE), ("vars.fd", VARS)],
                &["/etc/qemu/firmware/70-local code.fd vars.fd"],
            ),
        ];
        let custom = ovmf(
            "/custom",
            &[("CODE.qcow2", F::Qcow2(1)), ("VARS.qcow2", F::Qcow2(1))],
            &[],
        );
        let bin = || programs("/usr/bin");
        type Settings = &'static [(&'static str, &'static str)];
        let none: Settings = &[];
        type Want = Result<[&'static str; 7], &'static [&'static str]>;
        let found = |code, vars, format, descriptor| -> Want {
            Ok([
                "/usr/bin/qemu-system-x86_64",
                "/usr/bin/qemu-img",
                "/usr/bin/passt",
                code,
                vars,
                format,
                descriptor,
            ])
        };
        let rows: Vec<(&str, Vec<Files>, &str, Settings, Want)> = vec![
            (
                "Arch: its x64 descriptor, past the secure one; /usr/bin before PATH's qemu-img",
                vec![bin(), arch(&[arch_sb, arch_x64]), vec![microvm, sdk]],
                "/sdk/emulator",
                none,
                found(
                    "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
                    "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
                    "raw",
                    "60-edk2-ovmf-x86_64-4m.json",
                ),
            ),
            (
                "Fedora: its 4 MiB qcow2, not the 2 MiB raw pair",
                vec![bin(), fedora],
                "",
                none,
                found(
                    "/usr/share/edk2/ovmf/OVMF_CODE_4M.qcow2",
                    "/usr/share/edk2/ovmf/OVMF_VARS_4M.qcow2",
                    "qcow2",
                    "50-edk2-ovmf-4m-qcow2-x64-nosb.json",
                ),
            ),
            (
                "Debian and Ubuntu",
                vec![bin(), debian],
                "",
                none,
                found(
                    "/usr/share/OVMF/OVMF_CODE_4M.fd",
                    "/usr/share/OVMF/OVMF_VARS_4M.fd",
                    "raw",
                    "60-edk2-x86_64.json",
                ),
            ),
            (
                "openSUSE: raw ahead of the qcow2 that sorts first",
                vec![bin(), opensuse],
                "",
                none,
                found(
                    "/usr/share/qemu/ovmf-x86_64-4m-code.bin",
                    "/usr/share/qemu/ovmf-x86_64-4m-vars.bin",
                    "raw",
                    "61-ovmf-x86_64.json",
                ),
            ),
            (
                "descriptors only, programs on PATH, qemu-img next to qemu-system",
                descriptors_only.to_vec(),
                "/sdk/emulator:/nix/bin",
                none,
                Ok([
                    "/nix/bin/qemu-system-x86_64",
                    "/nix/bin/qemu-img",
                    "/nix/bin/passt",
                    "/opt/fw/code.fd",
                    "/opt/fw/vars.fd",
                    "raw",
                    "70-local.json",
                ]),
            ),
            (
                "a secure-boot-only descriptor skipped: Arch's own pair, as is",
                vec![bin(), arch(&[arch_sb])],
                "",
                none,
                found(
                    "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
                    "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
                    "raw",
                    "",
                ),
            ),
            (
                "settings: qemu-img and the firmware, as is",
                vec![bin(), arch(&[arch_x64]), custom, programs("/custom")],
                "",
                &[
                    ("qemu_img", "/custom/qemu-img"),
                    ("ovmf_code", "/custom/CODE.qcow2"),
                    ("ovmf_vars", "/custom/VARS.qcow2"),
                ],
                Ok([
                    "/usr/bin/qemu-system-x86_64",
                    "/custom/qemu-img",
                    "/usr/bin/passt",
                    "/custom/CODE.qcow2",
                    "/custom/VARS.qcow2",
                    "qcow2",
                    "",
                ]),
            ),
            (
                "settings at missing files, and half the firmware",
                vec![bin(), arch(&[arch_x64])],
                "",
                &[("passt", "/nope/passt"), ("ovmf_vars", "/x/VARS.fd")],
                Err(&[
                    "[host] passt = \"",
                    "/nope/passt\": no such file",
                    "[host] ovmf_code and ovmf_vars go together",
                ]),
            ),
            (
                "nothing found",
                vec![vec![("/usr/bin/qemu-img".to_string(), F::Raw(1))]],
                "",
                none,
                Err(&[
                    "qemu-system-x86_64 is not in /usr/bin or on PATH; install qemu-system-x86 \
                     (Arch, Debian, Ubuntu), qemu-system-x86-core (Fedora) or qemu-x86 \
                     (openSUSE), or set its path as [host] qemu_system",
                    "qemu-img is not in /usr/bin or on PATH; install qemu-img (Arch, Fedora, \
                     openSUSE) or qemu-utils (Debian, Ubuntu), or set its path as [host] qemu_img",
                    "passt is not in /usr/bin or on PATH; install passt, or set its path as \
                     [host] passt",
                    "no UEFI firmware: no QEMU firmware descriptor in /usr/share/qemu/firmware or \
                     /etc/qemu/firmware names",
                    "/usr/share/edk2/ovmf/OVMF_CODE_4M.qcow2 (Fedora)",
                    "install edk2-ovmf (Arch, Fedora), ovmf (Debian, Ubuntu) or qemu-ovmf-x86_64 \
                     (openSUSE), or set its code and variables template as [host] ovmf_code and \
                     ovmf_vars",
                ]),
            ),
        ];
        for (i, (row, files, path, set, want)) in rows.into_iter().enumerate() {
            let root = base.join(i.to_string());
            for (file, kind) in files.concat() {
                let p = under(&root, &file);
                fs::create_dir_all(p.parent().unwrap()).unwrap_or_else(|e| panic!("{row}: {e}"));
                match kind {
                    F::Prog => {
                        fs::write(&p, "#!/bin/sh\n").unwrap();
                        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
                    }
                    F::Raw(len) => File::create(&p).and_then(|f| f.set_len(len)).unwrap(),
                    F::Qcow2(size) => {
                        let mut head = b"QFI\xfb\0\0\0\x03".to_vec();
                        head.resize(24, 0);
                        head.extend(size.to_be_bytes());
                        fs::write(&p, head).unwrap();
                    }
                    F::Text(text) => fs::write(&p, text).unwrap(),
                }
            }
            let path_var: Vec<PathBuf> = std::env::split_paths(path)
                .filter(|d| !d.as_os_str().is_empty())
                .map(|d| under(&root, d))
                .collect();
            let path_var = std::env::join_paths(path_var).unwrap();
            let get = |k: &str| {
                set.iter()
                    .find(|(key, _)| *key == k)
                    .map(|(_, v)| under(&root, v))
            };
            let set = Overrides {
                qemu_system: get("qemu_system"),
                qemu_img: get("qemu_img"),
                passt: get("passt"),
                ovmf_code: get("ovmf_code"),
                ovmf_vars: get("ovmf_vars"),
            };
            let got = lookup(&root, &set, &path_var).tools();
            match (got, want) {
                (Ok(t), Ok(want)) => {
                    let rel =
                        |p: &Path| format!("/{}", p.strip_prefix(&root).unwrap_or(p).display());
                    let name = t
                        .firmware
                        .descriptor
                        .as_deref()
                        .and_then(Path::file_name)
                        .map_or(String::new(), |n| n.to_string_lossy().into_owned());
                    let got = [
                        rel(&t.qemu_system),
                        rel(&t.qemu_img),
                        rel(&t.passt),
                        rel(&t.firmware.code),
                        rel(&t.firmware.vars),
                        t.firmware.format.name().to_string(),
                        name,
                    ];
                    assert_eq!(got, want, "{row}");
                }
                (Err(e), Err(frags)) => {
                    let msg = format!("{e:#}");
                    for f in frags {
                        assert!(msg.contains(f), "{row}: error {msg:?} lacks {f:?}");
                    }
                }
                (got, want) => panic!("{row}: got {got:?}, want {want:?}"),
            }
        }
    }
}
