//! libvirt through `virsh`, always in `qemu:///session` (rootless).
//!
//! Domains are hand-written XML, not virt-install. A run's domain has a SPICE display
//! on 127.0.0.1 with what its settings ask for ([`Spice`]); build domains have no
//! display. The invariants every domain keeps, checked by [`check_domain`] on what
//! libvirt actually defined:
//! - no host audio: every `<audio>` backend is `none`, or `spice` with SPICE graphics,
//!   and a `<sound>` device only with SPICE graphics: its sound reaches the host only
//!   through a SPICE client the user opens;
//! - no `<graphics>` in a build domain; elsewhere only SPICE or VNC on 127.0.0.1;
//! - the network is distrohop's own passt only (qemu's `user` network and libvirt's
//!   `<interface>` both map the host's 127.0.0.1 into the guest); see [`Passt`];
//! - no host devices: no `<hostdev>`, evdev or passthrough input, usb-host or
//!   input-linux; `<redirdev>` only of type spicevmc (a slot a SPICE client fills with a
//!   device its user picks), and `<channel>` only SPICE's agent channel;
//! - the memory and vCPUs distrohop asked for ([`Size`]).
//!
//! `virsh define` refuses to replace a domain of the same name with a different
//! `<uuid>`, so a redefine reuses the uuid libvirt already has.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::tools::Tools;

pub const URI: &str = "qemu:///session";

fn virsh(args: &[&str]) -> Command {
    let mut cmd = Command::new("virsh");
    cmd.env("LC_ALL", "C").args(["-q", "-c", URI]).args(args);
    // Its own process group: a Ctrl+C on the terminal reaches distrohop only, so
    // the cleanup after it can still use virsh.
    cmd.process_group(0);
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

/// Writes the domain's XML to `path`, defines it, and checks what libvirt defined.
pub fn define(spec: &DomainSpec, path: &Path) -> Result<()> {
    std::fs::write(path, spec.to_xml()).with_context(|| format!("writing {}", path.display()))?;
    run(&["define", &path.to_string_lossy()])?;
    let name = spec.name;
    check_domain(
        &run(&["dumpxml", "--inactive", name])?,
        spec.spice.is_some(),
        spec.size,
    )
    .with_context(|| format!("domain {name} as libvirt defined it"))
}

/// The address a running domain's display listens on (`spice://127.0.0.1:5900`).
pub fn display(name: &str) -> Result<String> {
    let uri = run(&["domdisplay", name])?.trim().to_string();
    if uri.is_empty() {
        bail!("{name} has no display");
    }
    Ok(uri)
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

/// A domain's memory in MiB, from its XML.
pub fn memory_mib(name: &str) -> Result<Option<u64>> {
    Ok(memory_kib(&dumpxml(name)?).map(|kib| kib / 1024))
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

/// Direct kernel boot, used by installers.
pub struct KernelBoot<'a> {
    pub kernel: &'a Path,
    pub initrd: &'a Path,
    pub cmdline: &'a str,
}

/// What a run's SPICE display on 127.0.0.1 offers a client, besides the screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spice {
    /// An ich9 HDA sound card with SPICE audio: heard only in a SPICE client.
    pub sound: bool,
    /// The spice-vdagent channel: clipboard and resize.
    pub agent: bool,
    /// Two USB redirection slots a client fills with a device its user picks.
    pub usb_redirect: bool,
}

impl Spice {
    /// The devices, in `<devices>`; with the agent or redirection, a USB tablet too.
    fn devices(&self) -> String {
        let mut out = String::from(
            "\n    <graphics type='spice' autoport='yes'><listen type='address' address='127.0.0.1'/></graphics>",
        );
        if self.sound {
            out.push_str("\n    <sound model='ich9'><audio id='1'/></sound>");
        }
        if self.agent {
            out.push_str(
                "\n    <channel type='spicevmc'><target type='virtio' name='com.redhat.spice.0'/></channel>",
            );
        }
        if self.usb_redirect {
            out.push_str("\n    <controller type='usb' model='qemu-xhci' ports='15'/>");
            for _ in 0..2 {
                out.push_str("\n    <redirdev bus='usb' type='spicevmc'/>");
            }
        }
        if self.agent || self.usb_redirect {
            out.push_str("\n    <input type='tablet' bus='usb'/>");
        }
        out
    }
}

/// A domain's memory and virtual CPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub memory_mib: u32,
    pub vcpus: u32,
}

/// What a build's domains get (bcvk's install VM too), whatever the settings say.
pub const BUILD_SIZE: Size = Size {
    memory_mib: 4096,
    vcpus: 4,
};

/// One libvirt domain as distrohop writes it.
pub struct DomainSpec<'a> {
    pub name: &'a str,
    pub size: Size,
    /// The uuid libvirt already has for `name`, if defined.
    pub uuid: Option<&'a str>,
    pub disk: &'a Path,
    /// UEFI variables file; created from the firmware's template when missing.
    pub nvram: &'a Path,
    pub serial_log: &'a Path,
    /// Host port on 127.0.0.1 forwarded to the guest's port 22.
    pub ssh_port: Option<u16>,
    /// The socket of the domain's passt ([`net_socket`]).
    pub net_socket: &'a Path,
    pub kernel_boot: Option<KernelBoot<'a>>,
    pub cdroms: Vec<&'a Path>,
    /// A run's SPICE display on 127.0.0.1 (`distrohop view`); `None` for a build's.
    pub spice: Option<Spice>,
    /// The emulator, the firmware and passt.
    pub tools: &'a Tools,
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
        let display = self.spice.map(|s| s.devices()).unwrap_or_default();
        let audio = match self.spice {
            Some(Spice { sound: true, .. }) => "spice",
            _ => "none",
        };
        // qemu's option syntax doubles a comma inside a value.
        let net_socket = self.net_socket.to_string_lossy().replace(',', ",,");
        let fw = &self.tools.firmware;
        // libvirt's firmware autoselection takes only a pair a descriptor names; any
        // other pair goes to libvirt as is.
        let (os, features) = match fw.descriptor {
            Some(_) => (
                " firmware='efi'",
                "\n    <firmware>\n      <feature enabled='no' name='enrolled-keys'/>\n      \
                 <feature enabled='no' name='secure-boot'/>\n    </firmware>",
            ),
            None => ("", ""),
        };
        format!(
            "<domain type='kvm' xmlns:qemu='http://libvirt.org/schemas/domain/qemu/1.0'>
  <name>{name}</name>{uuid}
  <memory unit='MiB'>{memory}</memory>
  <currentMemory unit='MiB'>{memory}</currentMemory>
  <vcpu placement='static'>{vcpus}</vcpu>
  <os{os}>
    <type arch='x86_64' machine='q35'>hvm</type>{features}
    <loader readonly='yes' secure='no' type='pflash' format='{format}'>{code}</loader>
    <nvram template='{vars}' templateFormat='{format}' format='{format}'>{nvram}</nvram>{kernel}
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
    <emulator>{emulator}</emulator>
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
    <video><model type='virtio' heads='1' primary='yes'/></video>{display}
    <audio id='1' type='{audio}'/>
    <memballoon model='virtio'/>
  </devices>
  <qemu:commandline>
    <qemu:arg value='-netdev'/>
    <qemu:arg value='stream,id=net0,server=off,addr.type=unix,addr.path={net_socket}'/>
    <qemu:arg value='-device'/>
    <qemu:arg value='virtio-net-pci,netdev=net0,addr=0x3'/>
  </qemu:commandline>
</domain>
",
            name = esc(self.name),
            memory = self.size.memory_mib,
            vcpus = self.size.vcpus,
            format = fw.format.name(),
            code = p(&fw.code),
            vars = p(&fw.vars),
            nvram = p(self.nvram),
            emulator = p(&self.tools.qemu_system),
            disk = p(self.disk),
            serial_log = p(self.serial_log),
            net_socket = esc(&net_socket),
        )
    }

    /// passt's arguments: the ssh forward on 127.0.0.1 only, and the gateway not
    /// mapped to the host's loopback. A host resolver on loopback (127.0.0.53) is
    /// given to the guest as [`GUEST_DNS`], which passt forwards to it (port 53 only).
    pub fn passt_args(&self, pidfile: &Path) -> Vec<String> {
        let mut args: Vec<String> = [
            "--one-off",
            "--quiet",
            "--no-map-gw",
            "--dns-forward",
            GUEST_DNS,
        ]
        .map(String::from)
        .to_vec();
        if let Some(port) = self.ssh_port {
            args.extend(["-t".to_string(), format!("127.0.0.1/{port}:22")]);
        }
        args.extend(["-u".to_string(), "none".to_string()]);
        args.extend([
            "--socket".to_string(),
            self.net_socket.to_string_lossy().into_owned(),
        ]);
        args.extend(["--pid".to_string(), pidfile.to_string_lossy().into_owned()]);
        args
    }
}

/// The nameserver a guest is given in place of a host resolver on loopback.
const GUEST_DNS: &str = "10.0.2.3";

/// Where a domain's passt listens for qemu.
pub fn net_socket(domain: &str) -> Result<PathBuf> {
    Ok(crate::paths::runtime_dir()?.join(format!("{domain}.passt.sock")))
}

/// A domain's network: a passt process distrohop starts right before the domain,
/// with the domain's own arguments ([`DomainSpec::passt_args`]); qemu connects to
/// its socket as it starts. With `--one-off` passt ends when qemu does. Dropped
/// before [`Passt::started`] (the domain did not start), it is killed.
pub struct Passt {
    pidfile: PathBuf,
    armed: bool,
}

impl Passt {
    pub fn start(spec: &DomainSpec) -> Result<Passt> {
        let pidfile = spec.net_socket.with_extension("pid");
        // One left from an earlier start of this domain would hold the ssh port.
        kill_passt(&pidfile);
        let _ = fs::remove_file(spec.net_socket);
        let passt = &spec.tools.passt;
        let out = Command::new(passt)
            .args(spec.passt_args(&pidfile))
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("running {}", passt.display()))?;
        if !out.status.success() {
            bail!(
                "passt failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(Passt {
            pidfile,
            armed: true,
        })
    }

    /// The domain started: passt now ends with its qemu.
    pub fn started(mut self) {
        self.armed = false;
    }
}

impl Drop for Passt {
    fn drop(&mut self) {
        if self.armed {
            kill_passt(&self.pidfile);
        }
    }
}

/// Stops a passt distrohop started for `domain` that outlived its start (killed
/// before the domain started, nothing else ends it); `true` when one ran.
pub fn stop_passt(domain: &str) -> Result<bool> {
    Ok(kill_passt(&net_socket(domain)?.with_extension("pid")))
}

/// Stops the passt `pidfile` names, if it still runs, and waits until it is gone;
/// `true` when it ran.
fn kill_passt(pidfile: &Path) -> bool {
    let Some(pid) = fs::read_to_string(pidfile)
        .ok()
        .and_then(|s| s.trim().parse::<libc::pid_t>().ok())
    else {
        return false;
    };
    // This domain's passt: its command line names the pidfile (a stale pid may be reused).
    let mine = pidfile.to_string_lossy().into_owned();
    let alive = || {
        fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.starts_with("passt"))
            && fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|c| String::from_utf8_lossy(&c).contains(mine.as_str()))
    };
    let ran = alive();
    if ran {
        // SAFETY: kill(2) on a pid just checked to be a passt.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let t0 = Instant::now();
        while alive() && t0.elapsed() < Duration::from_secs(5) {
            sleep(Duration::from_millis(50));
        }
    }
    let _ = fs::remove_file(pidfile);
    ran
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

/// A `-netdev` value that connects, as a client, to a passt's unix socket
/// ([`net_socket`]): no inet address, no listening socket. `,,` is a comma.
fn is_passt_netdev(v: &str) -> bool {
    let v = v.replace(",,", "\0");
    let mut opts = v.split(',');
    let (mut unix, mut passt) = (false, false);
    opts.next() == Some("stream")
        && opts.all(|o| match o.split_once('=') {
            Some(("id", _) | ("server", "off")) => true,
            Some(("addr.type", t)) => {
                unix = t == "unix";
                unix
            }
            Some(("addr.path", p)) => {
                passt = p.ends_with(".passt.sock");
                passt
            }
            _ => false,
        })
        && unix
        && passt
}

/// `xml` without its `tag` elements.
fn without(xml: &str, tag: &str) -> String {
    let mut out = xml.to_string();
    for e in elements(xml, tag) {
        out = out.replacen(e, "", 1);
    }
    out
}

/// Checks a domain's XML (as `virsh dumpxml` prints it) against the safety rules.
/// `graphics`: a run's domain, which may have a display on 127.0.0.1; `size`: what
/// distrohop asked for.
pub fn check_domain(xml: &str, graphics: bool, size: Size) -> Result<()> {
    let mut bad = Vec::new();
    let displays = elements(xml, "graphics");
    let spice = displays.iter().any(|g| attrs(head(g), "type") == ["spice"]);
    // A <sound> names its backend with an <audio id> of its own: not one.
    let audio_xml = without(xml, "sound");
    let audio = elements(&audio_xml, "audio");
    if audio.is_empty() {
        bad.push("has no <audio> backend (none, or spice with SPICE graphics)".to_string());
    }
    for a in &audio {
        match attrs(head(a), "type").as_slice() {
            ["none"] => {}
            ["spice"] if spice => {}
            ["spice"] => bad.push(format!("spice audio without SPICE graphics: {a}")),
            _ => bad.push(format!(
                "audio backend other than none or spice (host audio): {a}"
            )),
        }
    }
    // Its audio is spice or none, as every backend is.
    if !elements(xml, "sound").is_empty() && !spice {
        bad.push("has a <sound> device without SPICE graphics".to_string());
    }
    if !graphics && !displays.is_empty() {
        bad.push("has <graphics> in a build's domain".to_string());
    }
    for g in &displays {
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
    if !elements(xml, "hostdev").is_empty() {
        bad.push("has a host device (<hostdev>)".to_string());
    }
    for r in elements(xml, "redirdev") {
        if attrs(head(r), "type") != ["spicevmc"] {
            bad.push(format!(
                "a <redirdev> other than spicevmc (a host device or a network one): {r}"
            ));
        } else if !spice {
            bad.push(format!("a spicevmc <redirdev> without SPICE graphics: {r}"));
        }
    }
    for c in elements(xml, "channel") {
        if attrs(head(c), "type") != ["spicevmc"] || !spice {
            bad.push(format!(
                "a <channel> other than SPICE's agent channel with SPICE graphics: {c}"
            ));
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
    if !elements(xml, "interface").is_empty() {
        bad.push("has a libvirt <interface> network, not distrohop's passt".to_string());
    }
    let args: Vec<&str> = elements(xml, "qemu:arg")
        .into_iter()
        .flat_map(|arg| attrs(arg, "value"))
        .collect();
    for pair in args.windows(2) {
        if pair[0] == "-netdev" && !is_passt_netdev(pair[1]) {
            bad.push(format!(
                "a network other than distrohop's passt: -netdev {}",
                pair[1]
            ));
        }
    }
    for (i, &v) in args.iter().enumerate() {
        // A -netdev value is checked above; it holds a path, with the target's name.
        if i > 0 && args[i - 1] == "-netdev" {
            continue;
        }
        let forbidden_flag = [
            "-display",
            "-spice",
            "-vnc",
            "-audiodev",
            "-audio",
            "-soundhw",
            // Shorthands for networks other than passt's.
            "-nic",
            "-net",
        ]
        .contains(&v);
        let forbidden_dev = [
            "hda",
            "ac97",
            "sb16",
            "es1370",
            "usb-host",
            "input-linux",
            "vfio",
        ]
        .iter()
        .any(|d| v.contains(d));
        if forbidden_flag || forbidden_dev {
            bad.push(format!("qemu argument not allowed: {v}"));
        }
    }
    match memory_kib(xml) {
        Some(kib) if kib == u64::from(size.memory_mib) * 1024 => {}
        Some(kib) => bad.push(format!(
            "memory {}, not the {} MiB distrohop asked for",
            if kib % 1024 == 0 {
                format!("{} MiB", kib / 1024)
            } else {
                format!("{kib} KiB")
            },
            size.memory_mib
        )),
        None => bad.push("no <memory> size".to_string()),
    }
    let vcpus = elements(xml, "vcpu").first().and_then(|e| number(e));
    if vcpus != Some(u64::from(size.vcpus)) {
        bad.push(format!(
            "{} vCPUs, not the {} distrohop asked for",
            vcpus.map_or("no".to_string(), |n| n.to_string()),
            size.vcpus
        ));
    }
    if bad.is_empty() {
        Ok(())
    } else {
        bail!("unsafe domain: {}", bad.join("; "))
    }
}

/// The number an element holds (`<vcpu placement='static'>4</vcpu>`).
fn number(elem: &str) -> Option<u64> {
    elem[elem.find('>')? + 1..]
        .split('<')
        .next()?
        .trim()
        .parse()
        .ok()
}

fn memory_kib(xml: &str) -> Option<u64> {
    let elem = elements(xml, "memory").into_iter().next()?;
    let value = number(elem)?;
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
    use std::sync::LazyLock;

    use super::*;
    use crate::tools::{Firmware, Format};

    /// Tools with a firmware pair a descriptor names (`descriptor`) or one given as is.
    fn tools(descriptor: bool, format: Format) -> Tools {
        Tools {
            qemu_system: "/usr/bin/qemu-system-x86_64".into(),
            qemu_img: "/usr/bin/qemu-img".into(),
            passt: "/usr/bin/passt".into(),
            firmware: Firmware {
                code: format!("/fw/CODE.{}", format.name()).into(),
                vars: format!("/fw/VARS.{}", format.name()).into(),
                format,
                descriptor: descriptor.then(|| "/fw/60-x64.json".into()),
            },
        }
    }

    static DESCRIBED: LazyLock<Tools> = LazyLock::new(|| tools(true, Format::Raw));
    static AS_IS: LazyLock<Tools> = LazyLock::new(|| tools(false, Format::Qcow2));

    fn spec<'a>(name: &'a str) -> DomainSpec<'a> {
        DomainSpec {
            name,
            size: BUILD_SIZE,
            uuid: None,
            disk: Path::new("/d/base.qcow2"),
            nvram: Path::new("/d/VARS.fd"),
            serial_log: Path::new("/d/console.log"),
            ssh_port: None,
            net_socket: Path::new("/r/d.passt.sock"),
            kernel_boot: None,
            cdroms: Vec::new(),
            spice: None,
            tools: &DESCRIBED,
        }
    }

    const ALL: Spice = Spice {
        sound: true,
        agent: true,
        usb_redirect: true,
    };

    /// Every kind of domain distrohop defines passes [`check_domain`], has the size,
    /// graphics, sound and SPICE's extras its settings ask for (graphics only in a run),
    /// its network through its passt (the ssh forward on 127.0.0.1, the gateway not
    /// mapped to the host), keeps its uuid on a redefine, and has its firmware under
    /// libvirt's autoselection when a descriptor names it, else as is.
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
            spice: Some(ALL),
            ..spec("distrohop-x")
        };
        let run_plain = DomainSpec {
            ssh_port: Some(2297),
            spice: Some(Spice::default()),
            ..spec("distrohop-x")
        };
        let only = |s: Spice| DomainSpec {
            ssh_port: Some(2297),
            spice: Some(s),
            ..spec("distrohop-x-test")
        };
        let agent_only = only(Spice {
            agent: true,
            ..Spice::default()
        });
        let usb_only = only(Spice {
            usb_redirect: true,
            ..Spice::default()
        });
        let big = DomainSpec {
            size: Size {
                memory_mib: 8192,
                vcpus: 8,
            },
            ..only(Spice::default())
        };
        let odd_path = DomainSpec {
            disk: Path::new("/home/a'b & <c>/o.qcow2"),
            ..only(Spice {
                sound: true,
                ..Spice::default()
            })
        };
        let as_is = DomainSpec {
            tools: &AS_IS,
            ..only(ALL)
        };
        let install_as_is = DomainSpec {
            tools: &AS_IS,
            ..spec("distrohop-x-install")
        };
        let rows = [
            ("install", install),
            ("first boot", firstboot),
            ("run, every SPICE extra", run),
            ("run, sound and SPICE extras off", run_plain),
            ("test run, clipboard only", agent_only),
            ("test run, usb redirection only", usb_only),
            ("test run, 8 GiB and 8 vCPUs", big),
            ("path with xml characters, sound only", odd_path),
            ("run, qcow2 firmware as is", as_is),
            ("install, qcow2 firmware as is", install_as_is),
        ];
        for (row, spec) in rows {
            let xml = spec.to_xml();
            let s = spec.spice.unwrap_or_default();
            let count = |pat: &str| xml.matches(pat).count();
            let fw = &spec.tools.firmware;
            let f = fw.format.name();
            let autoselected = usize::from(fw.descriptor.is_some());
            assert_eq!(
                (
                    count("<os firmware='efi'>"),
                    count("<feature enabled='no' name='secure-boot'/>"),
                    count(&format!(
                        "<loader readonly='yes' secure='no' type='pflash' format='{f}'>{}</loader>",
                        fw.code.display()
                    )),
                    count(&format!(
                        "<nvram template='{}' templateFormat='{f}' format='{f}'>",
                        fw.vars.display()
                    )),
                    count(&format!(
                        "<emulator>{}</emulator>",
                        spec.tools.qemu_system.display()
                    )),
                ),
                (autoselected, autoselected, 1, 1, 1),
                "{row}: firmware and emulator"
            );
            let Size { memory_mib, vcpus } = spec.size;
            assert_eq!(
                (
                    count(&format!("<memory unit='MiB'>{memory_mib}</memory>")),
                    count(&format!("<vcpu placement='static'>{vcpus}</vcpu>"))
                ),
                (1, 1),
                "{row}: size"
            );
            assert_eq!(
                count(
                    "<graphics type='spice' autoport='yes'><listen type='address' address='127.0.0.1'/>"
                ),
                usize::from(spec.spice.is_some()),
                "{row}: SPICE on 127.0.0.1 in a run only"
            );
            assert_eq!(
                count("<graphics"),
                usize::from(spec.spice.is_some()),
                "{row}: graphics"
            );
            assert_eq!(
                (
                    count("<sound model='ich9'>"),
                    count("<audio id='1' type='spice'/>")
                ),
                (usize::from(s.sound), usize::from(s.sound)),
                "{row}: sound only with SPICE audio"
            );
            assert_eq!(
                count("<audio id='1' type='none'/>"),
                usize::from(!s.sound),
                "{row}: no audio backend without sound"
            );
            assert_eq!(
                count("<channel type='spicevmc'>"),
                usize::from(s.agent),
                "{row}: agent channel"
            );
            assert_eq!(
                count("<redirdev bus='usb' type='spicevmc'/>"),
                2 * usize::from(s.usb_redirect),
                "{row}: redirection slots"
            );
            assert_eq!(
                count("<input type='tablet' bus='usb'/>"),
                usize::from(s.agent || s.usb_redirect),
                "{row}: tablet"
            );
            assert!(
                xml.contains(
                    "'stream,id=net0,server=off,addr.type=unix,addr.path=/r/d.passt.sock'"
                ),
                "{row}: network through its passt"
            );
            let passt = spec.passt_args(Path::new("/r/d.passt.pid")).join(" ");
            assert!(passt.contains("--no-map-gw"), "{row}: gateway mapped");
            match spec.ssh_port {
                Some(port) => assert!(
                    passt.contains(&format!("-t 127.0.0.1/{port}:22")),
                    "{row}: ssh forward on 127.0.0.1"
                ),
                None => assert!(!passt.contains("-t "), "{row}: no forward"),
            }
            match spec.uuid {
                Some(u) => assert!(
                    xml.contains(&format!("<uuid>{u}</uuid>")),
                    "{row}: uuid kept"
                ),
                None => assert!(!xml.contains("<uuid>"), "{row}: no uuid"),
            }
            assert!(!xml.contains("a'b &"), "{row}: path escaped");
            check_domain(&xml, spec.spice.is_some(), spec.size)
                .unwrap_or_else(|e| panic!("{row}: {e:#}"));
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
            spice: Some(ALL),
            ..spec("distrohop-x")
        }
        .to_xml();
        let add =
            |s: &str, extra: &str| s.replace("<memballoon", &format!("{extra}\n    <memballoon"));
        let spice_audio = "<audio id='1' type='spice'/>";
        let no_display = |s: &str| {
            s.replace(
                "<graphics type='spice' autoport='yes'><listen type='address' address='127.0.0.1'/></graphics>",
                "",
            )
        };
        let mut rows: Vec<(String, String, bool, &str)> = vec![
            (
                "sound device".into(),
                add(&good, "<sound model='ich9'/>"),
                false,
                "<sound>",
            ),
            (
                "sound and spice audio without SPICE graphics".into(),
                no_display(&with_console),
                true,
                "spice audio without SPICE graphics",
            ),
            (
                "tcp usb redirection".into(),
                add(
                    &with_console,
                    "<redirdev bus='usb' type='tcp'><source mode='connect' host='10.0.0.1' service='4000'/></redirdev>",
                ),
                true,
                "<redirdev> other than spicevmc",
            ),
            (
                "spicevmc usb redirection without SPICE graphics".into(),
                add(&good, "<redirdev bus='usb' type='spicevmc'/>"),
                false,
                "spicevmc <redirdev> without SPICE",
            ),
            (
                "a host channel".into(),
                add(
                    &with_console,
                    "<channel type='tcp'><source mode='bind' host='0.0.0.0' service='4555'/><target type='virtio' name='x'/></channel>",
                ),
                true,
                "<channel> other than SPICE's agent",
            ),
            (
                "qemu usb-host".into(),
                good.replace(
                    "virtio-net-pci,netdev=net0,addr=0x3",
                    "usb-host,vendorid=0x046d,productid=0xc52b",
                ),
                false,
                "not allowed",
            ),
        ];
        // Every backend that writes to the host's sound, under the HDA card.
        for backend in [
            "pulseaudio",
            "pipewire",
            "alsa",
            "oss",
            "jack",
            "sdl",
            "file",
            "dbus",
        ] {
            rows.push((
                format!("sound with {backend} audio"),
                with_console.replace(spice_audio, &format!("<audio id='1' type='{backend}'/>")),
                true,
                "audio backend other than none or spice",
            ));
        }
        let old: Vec<(&str, String, bool, &str)> = vec![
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
                "graphics in a build's domain",
                add(
                    &good,
                    "<graphics type='spice' autoport='yes' listen='127.0.0.1'/>",
                ),
                false,
                "in a build's domain",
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
                "qemu's user network",
                good.replace(
                    "stream,id=net0,server=off,addr.type=unix,addr.path=/r/d.passt.sock",
                    "user,id=net0,hostfwd=tcp:127.0.0.1:2297-:22",
                ),
                false,
                "other than distrohop's passt",
            ),
            (
                "stream network listening on all interfaces",
                good.replace(
                    "server=off,addr.type=unix,addr.path=/r/d.passt.sock",
                    "server=on,addr.type=inet,addr.host=0.0.0.0,addr.port=2297",
                ),
                false,
                "other than distrohop's passt",
            ),
            (
                "stream network to a unix socket not a passt's",
                good.replace("/r/d.passt.sock", "/run/user/1000/other.sock"),
                false,
                "other than distrohop's passt",
            ),
            (
                "libvirt network",
                add(
                    &good,
                    "<interface type='user'><backend type='passt'/></interface>",
                ),
                false,
                "<interface>",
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
                "qemu evdev passthrough",
                good.replace(
                    "virtio-net-pci,netdev=net0,addr=0x3",
                    "input-linux,id=kbd,evdev=/dev/input/event3",
                ),
                false,
                "not allowed",
            ),
            (
                "qemu display argument",
                good.replace("value='-device'", "value='-display'"),
                false,
                "not allowed",
            ),
            (
                "memory changed behind distrohop's back",
                good.replace("unit='MiB'>4096</memory>", "unit='MiB'>8192</memory>"),
                false,
                "memory 8192 MiB, not the 4096 MiB distrohop asked for",
            ),
            (
                "vCPUs changed behind distrohop's back",
                good.replace("'static'>4</vcpu>", "'static'>16</vcpu>"),
                false,
                "16 vCPUs, not the 4",
            ),
        ];
        rows.extend(old.into_iter().map(|(r, x, c, w)| (r.to_string(), x, c, w)));
        for (row, xml, console, want) in rows {
            match check_domain(&xml, console, BUILD_SIZE) {
                Ok(()) => panic!("{row}: accepted"),
                Err(e) => {
                    let msg = format!("{e:#}");
                    assert!(msg.contains(want), "{row}: error {msg:?} lacks {want:?}");
                }
            }
        }
    }
}
