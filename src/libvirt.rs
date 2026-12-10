//! libvirt through `virsh`, always in `qemu:///session` (rootless).
//!
//! Domains are hand-written XML, not virt-install (which adds sound, a SPICE
//! channel and USB redirection). The invariants every domain keeps, checked by
//! [`check_domain`] on what libvirt actually defined:
//! - no `<sound>` device, and every `<audio>` backend is `type='none'`;
//! - no `<graphics>` unless a console was asked for (`distrohop view`), and then only
//!   SPICE or VNC listening on 127.0.0.1;
//! - every forwarded port binds 127.0.0.1;
//! - no host devices: no `<hostdev>`, `<redirdev>`, evdev or passthrough input;
//! - at most 4 GiB of memory.
//!
//! `virsh define` refuses to replace a domain of the same name with a different
//! `<uuid>`, so a redefine reuses the uuid libvirt already has.

use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

pub const URI: &str = "qemu:///session";
pub const MEMORY_MIB: u32 = 4096;
pub const VCPUS: u32 = 4;
pub const OVMF_CODE: &str = "/usr/share/edk2/x64/OVMF_CODE.4m.fd";
pub const OVMF_VARS: &str = "/usr/share/edk2/x64/OVMF_VARS.4m.fd";
const EMULATOR: &str = "/usr/bin/qemu-system-x86_64";

fn virsh(args: &[&str]) -> Command {
    let mut cmd = Command::new("virsh");
    cmd.env("LC_ALL", "C").args(["-q", "-c", URI]).args(args);
    cmd
}

/// Runs virsh and returns its stdout, or fails with its stderr.
pub fn run(args: &[&str]) -> Result<String> {
    let out = virsh(args)
        .stdin(Stdio::null())
        .output()
        .context("running virsh (is libvirt installed?)")?;
    if !out.status.success() {
        bail!(
            "virsh {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn names(out: &str) -> Vec<String> {
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

pub fn defined(name: &str) -> Result<bool> {
    Ok(names(&run(&["list", "--all", "--name"])?)
        .iter()
        .any(|n| n == name))
}

/// The domains running in the session, of any tool.
pub fn running() -> Result<Vec<String>> {
    Ok(names(&run(&["list", "--name"])?))
}

pub fn is_running(name: &str) -> Result<bool> {
    Ok(running()?.iter().any(|n| n == name))
}

/// `virsh domstate`, or `None` when no such domain is defined.
pub fn state(name: &str) -> Result<Option<String>> {
    if !defined(name)? {
        return Ok(None);
    }
    let out = run(&["domstate", name])?;
    Ok(out.lines().next().map(|l| l.trim().to_string()))
}

pub fn uuid(name: &str) -> Result<Option<String>> {
    if !defined(name)? {
        return Ok(None);
    }
    Ok(run(&["domuuid", name])?
        .lines()
        .next()
        .map(|l| l.trim().to_string()))
}

/// Writes `xml` to `path`, defines it, and checks what libvirt defined.
pub fn define(name: &str, xml: &str, path: &Path, console: bool) -> Result<()> {
    std::fs::write(path, xml).with_context(|| format!("writing {}", path.display()))?;
    run(&["define", &path.to_string_lossy()])?;
    check_domain(&run(&["dumpxml", "--inactive", name])?, console)
        .with_context(|| format!("domain {name} as libvirt defined it"))
}

pub fn start(name: &str) -> Result<()> {
    run(&["start", name]).map(drop)
}

pub fn destroy(name: &str) -> Result<()> {
    run(&["destroy", name]).map(drop)
}

/// Removes a stopped domain's definition, keeping its UEFI variables file.
pub fn undefine(name: &str) -> Result<()> {
    run(&["undefine", "--keep-nvram", name]).map(drop)
}

pub fn dumpxml(name: &str) -> Result<String> {
    run(&["dumpxml", name])
}

/// `virsh screenshot`: PNG or PPM, depending on what libvirt and qemu support.
pub fn screenshot(name: &str, file: &Path) -> Result<()> {
    run(&["screenshot", name, "--file", &file.to_string_lossy()]).map(drop)
}

/// Polls until the domain is shut off; `false` on timeout.
pub fn wait_shut_off(name: &str, timeout: Duration, poll: Duration) -> Result<bool> {
    let t0 = Instant::now();
    loop {
        if !is_running(name)? {
            return Ok(true);
        }
        if t0.elapsed() > timeout {
            return Ok(false);
        }
        sleep(poll);
    }
}

/// Clean shutdown (ACPI), sent again every 15 s, then a hard stop after `timeout`.
/// Returns `true` when the guest shut down by itself.
pub fn shutdown(name: &str, timeout: Duration) -> Result<bool> {
    let t0 = Instant::now();
    while t0.elapsed() < timeout {
        if !is_running(name)? {
            return Ok(true);
        }
        // A guest still booting can ignore the request; that is not an error.
        let _ = run(&["shutdown", name]);
        if wait_shut_off(name, Duration::from_secs(15), Duration::from_millis(500))? {
            return Ok(true);
        }
    }
    destroy(name)?;
    Ok(false)
}

/// Fails when any session domain other than `except` runs: one VM at a time.
pub fn ensure_alone(except: Option<&str>) -> Result<()> {
    let others: Vec<String> = running()?
        .into_iter()
        .filter(|n| Some(n.as_str()) != except)
        .collect();
    if !others.is_empty() {
        bail!(
            "another VM is running in {URI}: {}. distrohop runs one VM at a time; \
             stop it first (`distrohop stop`, or `virsh -c {URI} shutdown NAME` for others)",
            others.join(", ")
        );
    }
    Ok(())
}

/// Direct kernel boot, used by installers.
pub struct KernelBoot<'a> {
    pub kernel: &'a Path,
    pub initrd: &'a Path,
    pub cmdline: &'a str,
}

/// One libvirt domain as distrohop writes it.
pub struct DomainSpec<'a> {
    pub name: &'a str,
    /// The uuid libvirt already has for `name`, if defined.
    pub uuid: Option<&'a str>,
    pub disk: &'a Path,
    /// UEFI variables file; created from OVMF's template when missing.
    pub nvram: &'a Path,
    pub serial_log: &'a Path,
    /// Host port on 127.0.0.1 forwarded to the guest's port 22.
    pub ssh_port: Option<u16>,
    pub kernel_boot: Option<KernelBoot<'a>>,
    pub cdroms: Vec<&'a Path>,
    /// A SPICE console on 127.0.0.1, for `distrohop view`.
    pub console: bool,
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&apos;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

fn p(path: &Path) -> String {
    esc(&path.to_string_lossy())
}

impl DomainSpec<'_> {
    pub fn to_xml(&self) -> String {
        let uuid = self
            .uuid
            .map(|u| format!("\n  <uuid>{}</uuid>", esc(u)))
            .unwrap_or_default();
        let (kernel, disk_boot) = match &self.kernel_boot {
            Some(k) => (
                format!(
                    "\n    <kernel>{}</kernel>\n    <initrd>{}</initrd>\n    <cmdline>{}</cmdline>",
                    p(k.kernel),
                    p(k.initrd),
                    esc(k.cmdline)
                ),
                String::new(),
            ),
            None => (String::new(), "\n      <boot order='1'/>".to_string()),
        };
        let mut cdroms = String::new();
        for (i, c) in self.cdroms.iter().enumerate() {
            let letter = (b'a' + i as u8) as char;
            cdroms.push_str(&format!(
                "\n    <disk type='file' device='cdrom'>\n      <driver name='qemu' type='raw'/>\n      \
                 <source file='{}'/>\n      <target dev='sd{letter}' bus='sata'/>\n      <readonly/>\n    </disk>",
                p(c)
            ));
        }
        let graphics = if self.console {
            "\n    <graphics type='spice' autoport='yes'><listen type='address' address='127.0.0.1'/></graphics>"
        } else {
            ""
        };
        let fwd = self
            .ssh_port
            .map(|port| format!(",hostfwd=tcp:127.0.0.1:{port}-:22"))
            .unwrap_or_default();
        format!(
            "<domain type='kvm' xmlns:qemu='http://libvirt.org/schemas/domain/qemu/1.0'>
  <name>{name}</name>{uuid}
  <memory unit='MiB'>{MEMORY_MIB}</memory>
  <currentMemory unit='MiB'>{MEMORY_MIB}</currentMemory>
  <vcpu placement='static'>{VCPUS}</vcpu>
  <os firmware='efi'>
    <type arch='x86_64' machine='q35'>hvm</type>
    <firmware>
      <feature enabled='no' name='enrolled-keys'/>
      <feature enabled='no' name='secure-boot'/>
    </firmware>
    <loader readonly='yes' secure='no' type='pflash' format='raw'>{OVMF_CODE}</loader>
    <nvram template='{OVMF_VARS}' templateFormat='raw' format='raw'>{nvram}</nvram>{kernel}
  </os>
  <features><acpi/><apic/><vmport state='off'/></features>
  <cpu mode='host-passthrough' check='none' migratable='on'/>
  <clock offset='utc'>
    <timer name='rtc' tickpolicy='catchup'/>
    <timer name='pit' tickpolicy='delay'/>
    <timer name='hpet' present='no'/>
  </clock>
  <on_poweroff>destroy</on_poweroff>
  <on_reboot>restart</on_reboot>
  <on_crash>destroy</on_crash>
  <devices>
    <emulator>{EMULATOR}</emulator>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2' discard='unmap'/>
      <source file='{disk}'/>
      <target dev='vda' bus='virtio'/>{disk_boot}
    </disk>{cdroms}
    <serial type='pty'>
      <log file='{serial_log}' append='on'/>
      <target type='isa-serial' port='0'><model name='isa-serial'/></target>
    </serial>
    <console type='pty'><target type='serial' port='0'/></console>
    <video><model type='virtio' heads='1' primary='yes'/></video>{graphics}
    <audio id='1' type='none'/>
    <memballoon model='virtio'/>
  </devices>
  <qemu:commandline>
    <qemu:arg value='-netdev'/>
    <qemu:arg value='user,id=net0{fwd}'/>
    <qemu:arg value='-device'/>
    <qemu:arg value='virtio-net-pci,netdev=net0,addr=0x3'/>
  </qemu:commandline>
</domain>
",
            name = esc(self.name),
            nvram = p(self.nvram),
            disk = p(self.disk),
            serial_log = p(self.serial_log),
        )
    }
}

/// Each element `<tag ...>` in `xml`: from its `<` to the end of the element.
fn elements<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        // `<audio` must not match `<audiodev`.
        if !after.starts_with([' ', '>', '/', '\n', '\t']) {
            rest = after;
            continue;
        }
        let elem = &rest[i..];
        let head_end = elem.find('>').map_or(elem.len(), |e| e + 1);
        let end = if elem[..head_end].ends_with("/>") {
            head_end
        } else {
            elem.find(&close).map_or(head_end, |e| e + close.len())
        };
        found.push(&elem[..end]);
        rest = &elem[end..];
    }
    found
}

/// The opening tag of an element, attributes included.
fn head(elem: &str) -> &str {
    elem.find('>').map_or(elem, |i| &elem[..=i])
}

/// Every value of attribute `name` inside `elem` (any quote style).
fn attrs<'a>(elem: &'a str, name: &str) -> Vec<&'a str> {
    let mut values = Vec::new();
    for quote in ['\'', '"'] {
        let pat = format!(" {name}={quote}");
        let mut rest = elem;
        while let Some(i) = rest.find(&pat) {
            let v = &rest[i + pat.len()..];
            let end = v.find(quote).unwrap_or(v.len());
            values.push(&v[..end]);
            rest = &v[end..];
        }
    }
    values
}

/// Checks a domain's XML (as `virsh dumpxml` prints it) against the safety rules.
pub fn check_domain(xml: &str, console: bool) -> Result<()> {
    let mut bad = Vec::new();
    if !elements(xml, "sound").is_empty() {
        bad.push("has a <sound> device".to_string());
    }
    let audio = elements(xml, "audio");
    if audio.is_empty() {
        bad.push("has no <audio type='none'/>".to_string());
    }
    for a in &audio {
        if attrs(head(a), "type") != ["none"] {
            bad.push(format!("audio backend is not none: {a}"));
        }
    }
    let graphics = elements(xml, "graphics");
    if !console && !graphics.is_empty() {
        bad.push("has <graphics> but no console was asked for".to_string());
    }
    for g in &graphics {
        if !matches!(attrs(head(g), "type").as_slice(), ["spice"] | ["vnc"]) {
            bad.push(format!("graphics type other than spice or vnc: {g}"));
        }
        let listens: Vec<&str> = attrs(g, "listen")
            .into_iter()
            .chain(attrs(g, "address"))
            .collect();
        if listens.is_empty() || listens.iter().any(|a| *a != "127.0.0.1") {
            bad.push(format!("graphics not bound to 127.0.0.1 only: {g}"));
        }
    }
    for tag in ["hostdev", "redirdev"] {
        if !elements(xml, tag).is_empty() {
            bad.push(format!("has a host device (<{tag}>)"));
        }
    }
    for input in elements(xml, "input") {
        if attrs(head(input), "type")
            .iter()
            .any(|t| *t == "evdev" || *t == "passthrough")
        {
            bad.push(format!("passes a host input device: {input}"));
        }
    }
    for fwd in xml.split("hostfwd=").skip(1) {
        let proto_end = fwd.find(':').map_or(0, |i| i + 1);
        if !fwd[proto_end..].starts_with("127.0.0.1:") {
            let shown = fwd.split(['\'', '"', ',']).next().unwrap_or(fwd);
            bad.push(format!(
                "port forward not bound to 127.0.0.1: hostfwd={shown}"
            ));
        }
    }
    for pf in elements(xml, "portForward") {
        if attrs(head(pf), "address") != ["127.0.0.1"] {
            bad.push(format!("port forward not bound to 127.0.0.1: {pf}"));
        }
    }
    for arg in elements(xml, "qemu:arg") {
        for v in attrs(arg, "value") {
            let forbidden_flag = [
                "-display",
                "-spice",
                "-vnc",
                "-audiodev",
                "-audio",
                "-soundhw",
            ]
            .contains(&v);
            let forbidden_dev = [
                "hda",
                "ac97",
                "sb16",
                "es1370",
                "usb-host",
                "input-host",
                "vfio",
            ]
            .iter()
            .any(|d| v.contains(d));
            if forbidden_flag || forbidden_dev {
                bad.push(format!("qemu argument not allowed: {v}"));
            }
        }
    }
    match memory_kib(xml) {
        Some(kib) if kib <= u64::from(MEMORY_MIB) * 1024 => {}
        Some(kib) => bad.push(format!(
            "memory {} MiB is over {MEMORY_MIB} MiB",
            kib / 1024
        )),
        None => bad.push("no <memory> size".to_string()),
    }
    if bad.is_empty() {
        Ok(())
    } else {
        bail!("unsafe domain: {}", bad.join("; "))
    }
}

fn memory_kib(xml: &str) -> Option<u64> {
    let elem = elements(xml, "memory").into_iter().next()?;
    let value: u64 = elem[elem.find('>')? + 1..]
        .split('<')
        .next()?
        .trim()
        .parse()
        .ok()?;
    let unit = attrs(head(elem), "unit").first().copied().unwrap_or("KiB");
    match unit {
        "KiB" | "k" | "K" => Some(value),
        "MiB" | "M" => Some(value * 1024),
        "GiB" | "G" => Some(value * 1024 * 1024),
        "b" | "bytes" => Some(value / 1024),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec<'a>(name: &'a str) -> DomainSpec<'a> {
        DomainSpec {
            name,
            uuid: None,
            disk: Path::new("/d/base.qcow2"),
            nvram: Path::new("/d/VARS.fd"),
            serial_log: Path::new("/d/console.log"),
            ssh_port: None,
            kernel_boot: None,
            cdroms: Vec::new(),
            console: false,
        }
    }

    /// Every kind of domain distrohop defines keeps the safety rules: no sound,
    /// audio none, graphics only with a console and then on 127.0.0.1, the ssh
    /// forward on 127.0.0.1, and the uuid kept on a redefine.
    #[test]
    fn domain_xml_keeps_safety_invariants() {
        let kernel = KernelBoot {
            kernel: Path::new("/b/vmlinuz"),
            initrd: Path::new("/b/initrd"),
            cmdline: "autoinstall ds=nocloud noprompt",
        };
        let install = DomainSpec {
            kernel_boot: Some(kernel),
            cdroms: vec![Path::new("/c/u.iso"), Path::new("/b/seed.iso")],
            ..spec("distrohop-x-install")
        };
        let firstboot = DomainSpec {
            ssh_port: Some(2297),
            ..spec("distrohop-x-firstboot")
        };
        let run = DomainSpec {
            uuid: Some("3224e282-0000-4000-8000-000000000001"),
            ssh_port: Some(2297),
            ..spec("distrohop-x")
        };
        let view = DomainSpec {
            console: true,
            ..DomainSpec {
                uuid: Some("3224e282-0000-4000-8000-000000000001"),
                ssh_port: Some(2297),
                ..spec("distrohop-x")
            }
        };
        let odd_path = DomainSpec {
            disk: Path::new("/home/a'b & <c>/o.qcow2"),
            ssh_port: Some(2297),
            ..spec("distrohop-x")
        };
        let rows = [
            ("install", install),
            ("first boot", firstboot),
            ("run", run),
            ("view", view),
            ("path with xml characters", odd_path),
        ];
        for (row, spec) in rows {
            let xml = spec.to_xml();
            assert_eq!(xml.matches("<sound").count(), 0, "{row}: sound device");
            assert_eq!(
                xml.matches("<audio id='1' type='none'/>").count(),
                1,
                "{row}: audio none"
            );
            let want_graphics = usize::from(spec.console);
            assert_eq!(
                xml.matches("<graphics").count(),
                want_graphics,
                "{row}: graphics"
            );
            if spec.console {
                assert!(
                    xml.contains("<listen type='address' address='127.0.0.1'/>"),
                    "{row}: SPICE listens on 127.0.0.1"
                );
            }
            match spec.ssh_port {
                Some(port) => assert!(
                    xml.contains(&format!("hostfwd=tcp:127.0.0.1:{port}-:22")),
                    "{row}: ssh forward on 127.0.0.1"
                ),
                None => assert!(!xml.contains("hostfwd"), "{row}: no forward"),
            }
            match spec.uuid {
                Some(u) => assert!(
                    xml.contains(&format!("<uuid>{u}</uuid>")),
                    "{row}: uuid kept"
                ),
                None => assert!(!xml.contains("<uuid>"), "{row}: no uuid"),
            }
            assert!(!xml.contains("a'b &"), "{row}: path escaped");
            check_domain(&xml, spec.console).unwrap_or_else(|e| panic!("{row}: {e:#}"));
        }
    }

    /// What libvirt defined is refused when it breaks a safety rule, even if
    /// distrohop did not write it (libvirt defaults, another backend's tool).
    #[test]
    fn domain_check_refuses_unsafe_domains() {
        let good = DomainSpec {
            ssh_port: Some(2297),
            ..spec("distrohop-x")
        }
        .to_xml();
        let with_console = DomainSpec {
            ssh_port: Some(2297),
            console: true,
            ..spec("distrohop-x")
        }
        .to_xml();
        let add =
            |s: &str, extra: &str| s.replace("<memballoon", &format!("{extra}\n    <memballoon"));
        let rows: Vec<(&str, String, bool, &str)> = vec![
            (
                "sound device",
                add(&good, "<sound model='ich9'/>"),
                false,
                "<sound>",
            ),
            (
                "audio backend",
                good.replace("type='none'/>", "type='pulseaudio'/>"),
                false,
                "audio backend",
            ),
            (
                "no audio element",
                good.replace("<audio id='1' type='none'/>", ""),
                false,
                "no <audio",
            ),
            (
                "graphics without a console",
                add(
                    &good,
                    "<graphics type='spice' autoport='yes' listen='127.0.0.1'/>",
                ),
                false,
                "no console was asked",
            ),
            (
                "SPICE on all interfaces",
                with_console.replace("address='127.0.0.1'", "address='0.0.0.0'"),
                true,
                "127.0.0.1 only",
            ),
            (
                "SDL window",
                with_console.replace("type='spice'", "type='sdl'"),
                true,
                "spice or vnc",
            ),
            (
                "forward on all interfaces",
                good.replace("hostfwd=tcp:127.0.0.1:2297", "hostfwd=tcp::2297"),
                false,
                "port forward",
            ),
            (
                "host input device",
                add(
                    &good,
                    "<input type='evdev'><source dev='/dev/input/event3'/></input>",
                ),
                false,
                "host input",
            ),
            (
                "host usb device",
                add(&good, "<hostdev mode='subsystem' type='usb'/>"),
                false,
                "host device",
            ),
            (
                "qemu display argument",
                good.replace("value='-device'", "value='-display'"),
                false,
                "not allowed",
            ),
            (
                "8 GiB of memory",
                good.replace("unit='MiB'>4096</memory>", "unit='MiB'>8192</memory>"),
                false,
                "memory",
            ),
        ];
        for (row, xml, console, want) in rows {
            match check_domain(&xml, console) {
                Ok(()) => panic!("{row}: accepted"),
                Err(e) => {
                    let msg = format!("{e:#}");
                    assert!(msg.contains(want), "{row}: error {msg:?} lacks {want:?}");
                }
            }
        }
    }
}
