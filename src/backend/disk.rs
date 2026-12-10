//! The disk backend, for distros bootc can't host: an unattended install from the
//! distro's ISO into a base qcow2, booted once, then sealed; every run boots a
//! throwaway overlay on top of it.
//!
//! A base is two files, the qcow2 and its UEFI variables file. The seal makes
//! both read-only and records their sha256 in `base/SHA256SUMS`; nothing writes
//! them after that (qemu opens a backing file read-only, the variables are copied
//! per run). The run's own UEFI variables are a copy of the base's, never the
//! libvirt `<nvram template>`: with firmware autoselection libvirt refuses a
//! template no firmware descriptor names.
//!
//! The first boot runs on the base itself, before the seal, because the installer
//! leaves work to it (Ubuntu: cloud-init installs the snaps, which takes most of
//! that boot); without it every run would redo that work.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use super::{Backend, BaseState, Booted, human_bytes};
use crate::desktop::{self, secs};
use crate::image;
use crate::libvirt::{self, DomainSpec, KernelBoot};
use crate::paths::{self, TargetDirs};
use crate::ssh::{Reply, Ssh, sh_quote};
use crate::targets::{Catalog, DiskSpec, Installer, Target};

/// The qemu-img first on PATH can be another one (an Android SDK's): use the system's.
const QEMU_IMG: &str = "/usr/bin/qemu-img";

const INSTALL_TIMEOUT: Duration = Duration::from_secs(120 * 60);
const SSH_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const STOP_TIMEOUT: Duration = Duration::from_secs(120);

/// Installer specifics.
struct InstallerKind {
    kernel: &'static str,
    initrd: &'static str,
    cmdline: &'static str,
    /// Printed on the serial console when the install fails.
    failed_marker: &'static str,
    /// Printed on the serial console as the install's last step.
    done_marker: &'static str,
    /// Waits, in the guest, for the work the installer left to the first boot.
    first_boot_wait: &'static str,
}

fn installer(kind: Installer) -> InstallerKind {
    match kind {
        Installer::UbuntuAutoinstall => InstallerKind {
            kernel: "/casper/vmlinuz",
            initrd: "/casper/initrd",
            // noprompt: no "remove the installation medium" prompt at poweroff.
            cmdline: "autoinstall ds=nocloud noprompt console=tty1 console=ttyS0,115200n8",
            failed_marker: "DISTROHOP-AUTOINSTALL-FAILED",
            done_marker: "DISTROHOP-LATE-END",
            first_boot_wait: "timeout 2400 cloud-init status --wait --long",
        },
    }
}

pub struct Disk<'a> {
    target: &'a Target,
    spec: &'a DiskSpec,
    catalog: &'a Catalog,
    dirs: TargetDirs,
}

impl<'a> Disk<'a> {
    pub fn new(target: &'a Target, spec: &'a DiskSpec, catalog: &'a Catalog) -> Result<Disk<'a>> {
        Ok(Disk {
            target,
            spec,
            catalog,
            dirs: TargetDirs::new(&target.name)?,
        })
    }

    fn base_disk(&self) -> PathBuf {
        self.dirs.base.join("base.qcow2")
    }

    fn base_vars(&self) -> PathBuf {
        self.dirs.base.join("base_VARS.fd")
    }

    fn sums(&self) -> PathBuf {
        self.dirs.base.join("SHA256SUMS")
    }

    fn overlay(&self) -> PathBuf {
        self.dirs.run.join("overlay.qcow2")
    }

    fn run_vars(&self) -> PathBuf {
        self.dirs.run.join("VARS.fd")
    }

    fn sealed(&self) -> bool {
        self.sums().exists() && self.base_disk().exists() && self.base_vars().exists()
    }

    fn log(&self, msg: &str) {
        let line = format!("[{}] {}: {msg}", utc_clock(), self.target.name);
        eprintln!("{line}");
        let _ = fs::create_dir_all(&self.dirs.logs);
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dirs.logs.join("build.log"))
        {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
    }

    fn shot(&self, domain: &str, name: &str) {
        let _ = fs::create_dir_all(&self.dirs.logs);
        let _ = image::shot(
            domain,
            &self.dirs.logs.join("shot.img"),
            &self.dirs.logs.join(name),
        );
    }

    /// The installer ISO from the cache, downloaded first if needed, its sha256
    /// checked once per download.
    fn fetch_iso(&self) -> Result<PathBuf> {
        let name = self
            .spec
            .iso_url
            .rsplit('/')
            .next()
            .context("iso_url has no file name")?;
        let dir = paths::cache_root()?.join("iso");
        fs::create_dir_all(&dir)?;
        let iso = dir.join(name);
        if !iso.exists() {
            need("curl")?;
            let part = dir.join(format!("{name}.part"));
            self.log(&format!("downloading {}", self.spec.iso_url));
            let status = Command::new("curl")
                .args(["-fL", "--retry", "3", "-C", "-", "-o"])
                .arg(&part)
                .arg(&self.spec.iso_url)
                .status()
                .context("running curl")?;
            if !status.success() {
                bail!("downloading {} failed", self.spec.iso_url);
            }
            fs::rename(&part, &iso)?;
        }
        let ok = dir.join(format!("{name}.sha256-ok"));
        let checked = match (fs::metadata(&ok), fs::metadata(&iso)) {
            (Ok(m), Ok(i)) => m.modified()? >= i.modified()?,
            _ => false,
        };
        if !checked {
            self.log(&format!("checking the sha256 of {}", iso.display()));
            let got = sha256(&iso)?;
            if !got.eq_ignore_ascii_case(&self.spec.iso_sha256) {
                bail!(
                    "{} has sha256 {got}, targets.toml says {}; delete it to download it again",
                    iso.display(),
                    self.spec.iso_sha256
                );
            }
            fs::write(&ok, format!("{got}  {name}\n"))?;
        }
        Ok(iso)
    }

    /// The target's ssh key pair, made on first use. Its public half goes into the
    /// base, so it stays with the base.
    fn ensure_key(&self) -> Result<String> {
        let key = self.dirs.ssh_key();
        if !key.exists() {
            fs::create_dir_all(&self.dirs.key)?;
            fs::set_permissions(&self.dirs.key, fs::Permissions::from_mode(0o700))?;
            run_tool(
                Command::new("ssh-keygen")
                    .args(["-q", "-t", "ed25519", "-N", "", "-C"])
                    .arg(format!("distrohop-{}", self.target.name))
                    .arg("-f")
                    .arg(&key),
            )?;
        }
        let public = key.with_extension("pub");
        Ok(fs::read_to_string(&public)
            .with_context(|| format!("reading {}", public.display()))?
            .trim()
            .to_string())
    }

    /// The autoinstall seed: the recipe's user-data with its placeholders filled,
    /// on a CIDATA (NoCloud) ISO.
    fn make_seed(&self, public_key: &str) -> Result<PathBuf> {
        let b = &self.dirs.build;
        let hash = password_hash(&self.target.password)?;
        let hostname = self.target.domain();
        let template = self
            .catalog
            .read_file(&format!("recipes/{}/user-data.in", self.spec.recipe))?;
        let user_data = render(
            &template,
            &[
                ("@SSH_PUBKEY@", public_key),
                ("@PASSWORD_HASH@", &hash),
                ("@USER@", &self.target.user),
                ("@HOSTNAME@", &hostname),
            ],
        )?;
        fs::write(b.join("user-data"), user_data)?;
        fs::write(
            b.join("meta-data"),
            format!("instance-id: {hostname}-install\nlocal-hostname: {hostname}\n"),
        )?;
        let seed = b.join("seed.iso");
        let _ = fs::remove_file(&seed);
        run_tool(
            Command::new("xorriso")
                .args(["-as", "mkisofs", "-quiet", "-o"])
                .arg(&seed)
                .args(["-V", "CIDATA", "-J", "-r"])
                .arg(b.join("user-data"))
                .arg(b.join("meta-data")),
        )?;
        Ok(seed)
    }

    /// The installer's kernel and initrd, out of the ISO (rootless, no mount).
    fn extract_boot(&self, iso: &Path, kind: &InstallerKind) -> Result<(PathBuf, PathBuf)> {
        let kernel = self.dirs.build.join("vmlinuz");
        let initrd = self.dirs.build.join("initrd");
        for f in [&kernel, &initrd] {
            let _ = fs::remove_file(f);
        }
        run_tool(
            Command::new("xorriso")
                .args(["-osirrox", "on", "-indev"])
                .arg(iso)
                .args(["-extract", kind.kernel])
                .arg(&kernel)
                .args(["-extract", kind.initrd])
                .arg(&initrd),
        )?;
        for f in [&kernel, &initrd] {
            fs::set_permissions(f, fs::Permissions::from_mode(0o644))?;
        }
        Ok((kernel, initrd))
    }

    fn install_domain(&self) -> String {
        format!("{}-install", self.target.domain())
    }

    fn firstboot_domain(&self) -> String {
        format!("{}-firstboot", self.target.domain())
    }

    fn install(&self, iso: &Path, seed: &Path, kind: &InstallerKind) -> Result<Duration> {
        let (kernel, initrd) = self.extract_boot(iso, kind)?;
        let base = self.base_disk();
        let vars = self.base_vars();
        fs::create_dir_all(&self.dirs.base)?;
        for f in [&base, &vars] {
            let _ = fs::remove_file(f);
        }
        run_tool(
            Command::new(QEMU_IMG)
                .args(["create", "-q", "-f", "qcow2"])
                .arg(&base)
                .arg(format!("{}G", self.spec.disk_gib)),
        )?;
        let name = self.install_domain();
        let console_log = self.dirs.logs.join("install-console.log");
        fs::write(&console_log, "")?;
        let uuid = libvirt::uuid(&name)?;
        let spec = DomainSpec {
            name: &name,
            uuid: uuid.as_deref(),
            disk: &base,
            nvram: &vars,
            serial_log: &console_log,
            ssh_port: None,
            kernel_boot: Some(KernelBoot {
                kernel: &kernel,
                initrd: &initrd,
                cmdline: kind.cmdline,
            }),
            cdroms: vec![iso, seed],
            console: false,
        };
        libvirt::define(
            &name,
            &spec.to_xml(),
            &self.dirs.build.join("install.xml"),
            false,
        )?;
        let t0 = Instant::now();
        libvirt::start(&name)?;
        let mut guard = BuildDomain::new(&name);
        self.log(&format!(
            "install started (domain {name}); serial console: {}",
            console_log.display()
        ));
        let mut rounds = 0u32;
        loop {
            sleep(Duration::from_secs(10));
            if !libvirt::is_running(&name)? {
                break;
            }
            let console =
                String::from_utf8_lossy(&fs::read(&console_log).unwrap_or_default()).into_owned();
            if console.contains(kind.failed_marker) {
                self.shot(&name, "install-failed.png");
                bail!(
                    "the unattended install failed; see {} and logs/install-failed.png",
                    console_log.display()
                );
            }
            rounds += 1;
            if rounds.is_multiple_of(12) {
                self.shot(&name, "install-latest.png");
                self.log(&format!("installing, {} min", t0.elapsed().as_secs() / 60));
            }
            if t0.elapsed() > INSTALL_TIMEOUT {
                self.shot(&name, "install-timeout.png");
                bail!(
                    "the install did not finish in {} min",
                    INSTALL_TIMEOUT.as_secs() / 60
                );
            }
        }
        let took = t0.elapsed();
        guard.done()?;
        // The marker as the command printed it, not the installer's echo of the command.
        let console = String::from_utf8_lossy(&fs::read(&console_log)?).into_owned();
        if !console
            .lines()
            .any(|l| l.trim_start().starts_with(kind.done_marker))
        {
            bail!(
                "the install VM stopped before the install's last step; see {}",
                console_log.display()
            );
        }
        let _ = fs::remove_file(&kernel);
        let _ = fs::remove_file(&initrd);
        Ok(took)
    }

    /// Boots the installed base once: the installer's leftover work, then facts
    /// for the build log, fstrim, poweroff.
    fn first_boot(&self, kind: &InstallerKind) -> Result<Duration> {
        let name = self.firstboot_domain();
        let ssh = self.ssh()?;
        let d = desktop::lookup(&self.target.desktop)?;
        let base = self.base_disk();
        let vars = self.base_vars();
        let console_log = self.dirs.logs.join("firstboot-console.log");
        fs::write(&console_log, "")?;
        let uuid = libvirt::uuid(&name)?;
        let spec = DomainSpec {
            name: &name,
            uuid: uuid.as_deref(),
            disk: &base,
            nvram: &vars,
            serial_log: &console_log,
            ssh_port: Some(self.target.ssh_port),
            kernel_boot: None,
            cdroms: Vec::new(),
            console: false,
        };
        libvirt::define(
            &name,
            &spec.to_xml(),
            &self.dirs.build.join("firstboot.xml"),
            false,
        )?;
        let t0 = Instant::now();
        libvirt::start(&name)?;
        let mut guard = BuildDomain::new(&name);
        self.log(&format!("first boot started (domain {name})"));
        loop {
            if let Reply::Ran { .. } = ssh.run("true")? {
                break;
            }
            if t0.elapsed() > SSH_TIMEOUT {
                self.shot(&name, "firstboot-nossh.png");
                bail!("first boot: no ssh after {}", secs(SSH_TIMEOUT));
            }
            sleep(Duration::from_secs(3));
        }
        self.log(&format!("first boot: ssh up after {}", secs(t0.elapsed())));
        let waited = ssh.script(kind.first_boot_wait)?;
        fs::write(self.dirs.logs.join("firstboot-wait.txt"), &waited)?;
        self.log(&format!(
            "first boot: installer's leftover work done after {}",
            secs(t0.elapsed())
        ));
        let user = sh_quote(&self.target.user);
        let t_desktop = Instant::now();
        loop {
            if let Reply::Ran { ok: true, .. } =
                ssh.run(&format!("pgrep -u {user} -x {}", sh_quote(d.process)))?
            {
                break;
            }
            if t_desktop.elapsed() > SSH_TIMEOUT {
                self.shot(&name, "firstboot-nodesktop.png");
                bail!("first boot: no {} after {}", d.process, secs(SSH_TIMEOUT));
            }
            sleep(Duration::from_secs(3));
        }
        self.log(&format!(
            "first boot: {} up after {}",
            d.process,
            secs(t0.elapsed())
        ));
        sleep(Duration::from_secs(20));
        self.shot(&name, "firstboot-desktop.png");
        let sudo = format!(
            "S() {{ echo {} | sudo -S -p '' \"$@\"; }}\n",
            sh_quote(&self.target.password)
        );
        let info_script = self
            .catalog
            .read_file(&format!("recipes/{}/firstboot-info.sh", self.spec.recipe))?;
        let mut info = ssh.script(&format!("{sudo}{info_script}"))?;
        info.push_str("== fstrim\n");
        info.push_str(&ssh.script(&format!("{sudo}S fstrim -av"))?);
        fs::write(self.dirs.logs.join("firstboot-info.txt"), &info)?;
        // The connection drops as the guest goes down.
        let _ = ssh.script(&format!("{sudo}S systemctl poweroff"));
        if !libvirt::wait_shut_off(&name, Duration::from_secs(180), Duration::from_secs(1))? {
            self.log("first boot: no poweroff after 180 s, stopping it hard");
            libvirt::destroy(&name)?;
        }
        let took = t0.elapsed();
        guard.done()?;
        Ok(took)
    }

    /// Makes the base read-only and records its sha256.
    fn seal(&self) -> Result<()> {
        for f in [self.base_disk(), self.base_vars()] {
            let mut perm = fs::metadata(&f)?.permissions();
            perm.set_mode(perm.mode() & !0o222);
            fs::set_permissions(&f, perm)?;
        }
        let t0 = Instant::now();
        let out = Command::new("sha256sum")
            .args(["base.qcow2", "base_VARS.fd"])
            .current_dir(&self.dirs.base)
            .output()
            .context("running sha256sum")?;
        if !out.status.success() {
            bail!("sha256sum failed: {}", String::from_utf8_lossy(&out.stderr));
        }
        let _ = fs::remove_file(self.sums());
        fs::write(self.sums(), &out.stdout)?;
        fs::set_permissions(self.sums(), fs::Permissions::from_mode(0o444))?;
        self.log(&format!(
            "sealed; sha256 took {}:\n{}",
            secs(t0.elapsed()),
            String::from_utf8_lossy(&out.stdout).trim_end()
        ));
        Ok(())
    }

    fn new_overlay(&self) -> Result<()> {
        fs::create_dir_all(&self.dirs.run)?;
        for f in [self.overlay(), self.run_vars()] {
            let _ = fs::remove_file(f);
        }
        run_tool(
            Command::new(QEMU_IMG)
                .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
                .arg(self.base_disk())
                .arg(self.overlay()),
        )?;
        fs::copy(self.base_vars(), self.run_vars())?;
        fs::set_permissions(self.run_vars(), fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
}

impl Backend for Disk<'_> {
    fn build(&self) -> Result<()> {
        if self.sealed() {
            bail!(
                "{} is already built; to build it again, delete {} first",
                self.target.name,
                self.dirs.base.display()
            );
        }
        for tool in [
            "virsh",
            "xorriso",
            "ssh",
            "ssh-keygen",
            "openssl",
            "sha256sum",
        ] {
            need(tool)?;
        }
        if !Path::new(QEMU_IMG).exists() {
            bail!("{QEMU_IMG} is missing (qemu-img)");
        }
        let kind = installer(self.spec.installer);
        for dir in [&self.dirs.build, &self.dirs.logs] {
            fs::create_dir_all(dir)?;
        }
        let t0 = Instant::now();
        self.log("build started");
        let iso = self.fetch_iso()?;
        let public_key = self.ensure_key()?;
        libvirt::ensure_alone(None)?;
        // An old run's overlay points at the base being replaced.
        for f in [self.overlay(), self.run_vars()] {
            let _ = fs::remove_file(f);
        }
        let installed = self.dirs.build.join("installed");
        let first_booted = self.dirs.build.join("first-booted");
        let mut install_took = None;
        let mut first_boot_took = None;
        if !(installed.exists() && self.base_disk().exists()) {
            let _ = fs::remove_file(&first_booted);
            let seed = self.make_seed(&public_key)?;
            let took = self.install(&iso, &seed, &kind)?;
            self.log(&format!(
                "install done in {:.1} min",
                took.as_secs_f64() / 60.0
            ));
            fs::write(&installed, "")?;
            install_took = Some(took);
        } else {
            self.log("install already done, going on with the first boot");
        }
        if !first_booted.exists() {
            let took = self.first_boot(&kind)?;
            self.log(&format!(
                "first boot done in {:.1} min",
                took.as_secs_f64() / 60.0
            ));
            fs::write(&first_booted, "")?;
            first_boot_took = Some(took);
        }
        self.seal()?;
        for f in [&installed, &first_booted] {
            let _ = fs::remove_file(f);
        }
        let mins = |d: Option<Duration>| {
            d.map_or("-".to_string(), |d| {
                format!("{:.1} min", d.as_secs_f64() / 60.0)
            })
        };
        self.log(&format!(
            "built in {:.1} min (install {}, first boot {}); base {}",
            t0.elapsed().as_secs_f64() / 60.0,
            mins(install_took),
            mins(first_boot_took),
            human_bytes(allocated(&self.base_disk()) + allocated(&self.base_vars())),
        ));
        Ok(())
    }

    fn base_state(&self) -> Result<BaseState> {
        Ok(if self.sealed() {
            BaseState::Sealed {
                bytes: allocated(&self.base_disk()) + allocated(&self.base_vars()),
            }
        } else if self.base_disk().exists() {
            BaseState::Partial
        } else {
            BaseState::Missing
        })
    }

    fn boot(&self, fresh: bool, console: bool) -> Result<Booted> {
        if !self.sealed() {
            bail!(
                "{0} has no base yet; build it with `distrohop build {0}` (about an hour)",
                self.target.name
            );
        }
        if fs::metadata(self.base_disk())?.permissions().mode() & 0o222 != 0 {
            bail!(
                "{} is writable, so it is not a sealed base; refusing to boot on it",
                self.base_disk().display()
            );
        }
        let domain = self.target.domain();
        let t0 = Instant::now();
        if fresh {
            if libvirt::is_running(&domain)? {
                libvirt::destroy(&domain)?;
            }
            for f in [self.overlay(), self.run_vars()] {
                let _ = fs::remove_file(f);
            }
        }
        if !self.overlay().exists() || !self.run_vars().exists() {
            self.new_overlay()?;
        }
        fs::create_dir_all(&self.dirs.logs)?;
        let console_log = self.dirs.logs.join("console.log");
        if fresh {
            fs::write(&console_log, "")?;
        }
        let uuid = libvirt::uuid(&domain)?;
        let overlay = self.overlay();
        let vars = self.run_vars();
        let spec = DomainSpec {
            name: &domain,
            uuid: uuid.as_deref(),
            disk: &overlay,
            nvram: &vars,
            serial_log: &console_log,
            ssh_port: Some(self.target.ssh_port),
            kernel_boot: None,
            cdroms: Vec::new(),
            console,
        };
        libvirt::define(
            &domain,
            &spec.to_xml(),
            &self.dirs.run.join("domain.xml"),
            console,
        )?;
        let reset_took = fresh.then(|| t0.elapsed());
        let started = Instant::now();
        libvirt::start(&domain)?;
        Ok(Booted {
            started,
            reset_took,
        })
    }

    fn stop(&self) -> Result<()> {
        let domain = self.target.domain();
        if !libvirt::shutdown(&domain, STOP_TIMEOUT)? {
            eprintln!(
                "warning: {domain} did not shut down in {}; stopped it hard",
                secs(STOP_TIMEOUT)
            );
        }
        Ok(())
    }

    fn ssh(&self) -> Result<Ssh> {
        let key = self.dirs.ssh_key();
        if !key.exists() {
            bail!(
                "{} has no ssh key yet ({}); build it first",
                self.target.name,
                key.display()
            );
        }
        Ok(Ssh {
            user: self.target.user.clone(),
            port: self.target.ssh_port,
            key,
        })
    }
}

/// A started build domain: stopped hard and undefined when a build step fails
/// (dropped before [`BuildDomain::done`]), so no build VM outlives its build.
struct BuildDomain<'a> {
    name: &'a str,
    armed: bool,
}

impl<'a> BuildDomain<'a> {
    fn new(name: &'a str) -> BuildDomain<'a> {
        BuildDomain { name, armed: true }
    }

    /// The domain is shut off: forget it, keeping its UEFI variables (the base's).
    fn done(&mut self) -> Result<()> {
        self.armed = false;
        libvirt::undefine(self.name)
    }
}

impl Drop for BuildDomain<'_> {
    fn drop(&mut self) {
        if self.armed {
            if libvirt::is_running(self.name).unwrap_or(false) {
                let _ = libvirt::destroy(self.name);
            }
            let _ = libvirt::undefine(self.name);
        }
    }
}

/// Fills `@NAME@` placeholders; fails when one is left.
fn render(template: &str, vars: &[(&str, &str)]) -> Result<String> {
    let mut out = template.to_string();
    for (key, value) in vars {
        out = out.replace(key, value);
    }
    let mut left = Vec::new();
    let mut i = 0;
    while let Some(at) = out[i..].find('@') {
        let start = i + at + 1;
        let len = out[start..]
            .bytes()
            .take_while(|b| b.is_ascii_uppercase() || *b == b'_')
            .count();
        if len > 0 && out[start + len..].starts_with('@') {
            left.push(&out[start..start + len]);
            i = start + len + 1;
        } else {
            i = start;
        }
    }
    if !left.is_empty() {
        bail!("the recipe has placeholders distrohop does not fill: {left:?}");
    }
    Ok(out)
}

/// A SHA-512 crypt hash, as the autoinstall identity wants it.
fn password_hash(password: &str) -> Result<String> {
    use std::io::Write;
    let mut child = Command::new("openssl")
        .args(["passwd", "-6", "-salt", "distrohop", "-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("running openssl")?;
    child
        .stdin
        .take()
        .context("openssl stdin")?
        .write_all(format!("{password}\n").as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("openssl passwd failed");
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

fn sha256(path: &Path) -> Result<String> {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .context("running sha256sum")?;
    if !out.status.success() {
        bail!("sha256sum {} failed", path.display());
    }
    String::from_utf8(out.stdout)?
        .split_whitespace()
        .next()
        .map(String::from)
        .context("no sha256sum output")
}

/// Runs a tool, failing with its stderr.
fn run_tool(cmd: &mut Command) -> Result<()> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {}", cmd.get_program().to_string_lossy()))?;
    if !out.status.success() {
        bail!(
            "{} failed: {}",
            cmd.get_program().to_string_lossy(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn need(tool: &str) -> Result<()> {
    let found = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join(tool).is_file()))
        .unwrap_or(false);
    if !found {
        bail!("{tool} is not installed (not on PATH)");
    }
    Ok(())
}

/// Bytes a file takes on disk (shared reflinked extents count in full).
fn allocated(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.blocks() * 512).unwrap_or(0)
}

fn utc_clock() -> String {
    let s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{:02}:{:02}:{:02}Z", s / 3600 % 24, s / 60 % 60, s % 60)
}
