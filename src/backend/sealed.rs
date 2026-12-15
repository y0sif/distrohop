//! A sealed base and the throwaway overlay each run boots: the run path both
//! backends share. A backend only builds the base; booting, resetting, stopping and
//! ssh are the same for every target.
//!
//! A base is two files under `base/`, the qcow2 and its UEFI variables file. The
//! seal makes both read-only and records their sha256 in `base/SHA256SUMS`; nothing
//! writes them after that (qemu opens a backing file read-only, the variables are
//! copied per run). The run's own UEFI variables are a copy of the base's, never the
//! libvirt `<nvram template>`: with firmware autoselection libvirt refuses a
//! template no firmware descriptor names. A reset deletes the overlay and that copy.
//! Each instance of a target ([`crate::targets::Instance`]) has its own run.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use super::{BaseState, Booted};
use crate::desktop::secs;
use crate::image;
use crate::interrupt;
use crate::libvirt::{self, BUILD_SIZE, DomainSpec, Size, Spice};
use crate::onevm;
use crate::paths::TargetDirs;
use crate::ssh::{Reply, Ssh};
use crate::targets::Target;
use crate::tools::Tools;

const STOP_TIMEOUT: Duration = Duration::from_secs(120);
const POWEROFF_TIMEOUT: Duration = Duration::from_secs(180);

pub struct Sealed<'a> {
    pub target: &'a Target,
    pub dirs: TargetDirs,
}

impl<'a> Sealed<'a> {
    pub fn new(target: &'a Target) -> Result<Sealed<'a>> {
        Ok(Sealed {
            target,
            dirs: TargetDirs::of(target)?,
        })
    }

    pub fn base_disk(&self) -> PathBuf {
        self.dirs.base.join("base.qcow2")
    }

    pub fn base_vars(&self) -> PathBuf {
        self.dirs.base.join("base_VARS.fd")
    }

    fn sums(&self) -> PathBuf {
        self.dirs.base.join("SHA256SUMS")
    }

    fn overlay(&self) -> PathBuf {
        self.dirs.overlay()
    }

    fn run_vars(&self) -> PathBuf {
        self.dirs.run.join("VARS.fd")
    }

    pub fn sealed(&self) -> bool {
        self.sums().exists() && self.base_disk().exists() && self.base_vars().exists()
    }

    /// Fails when the base is already built.
    pub fn check_unbuilt(&self) -> Result<()> {
        if self.sealed() {
            bail!(
                "{} is already built; to build it again, delete {} first",
                self.target.name,
                self.dirs.base.display()
            );
        }
        Ok(())
    }

    /// Prints a build step and appends it to `logs/build.log`.
    pub fn log(&self, msg: &str) {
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

    /// Saves a screenshot of `domain` as `logs/<name>`, best effort.
    pub fn shot(&self, domain: &str, name: &str) {
        let _ = fs::create_dir_all(&self.dirs.logs);
        let _ = image::shot(
            domain,
            &self.dirs.logs.join("shot.img"),
            &self.dirs.logs.join(name),
        );
    }

    /// The target's ssh key pair, made on first use. Its public half goes into the
    /// base, so it stays with the base.
    pub fn ensure_key(&self) -> Result<String> {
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

    /// Removes this instance's run: its overlay and UEFI variables copy.
    pub fn drop_run(&self) {
        for f in [self.overlay(), self.run_vars()] {
            let _ = fs::remove_file(f);
        }
    }

    /// Removes every instance's run: they point at the base being replaced.
    pub fn drop_all_runs(&self) {
        for dir in self.dirs.all_runs() {
            for f in ["overlay.qcow2", "VARS.fd"] {
                let _ = fs::remove_file(dir.join(f));
            }
        }
    }

    /// Shell that defines `S`, which runs a command as root with the guest user's sudo.
    pub fn sudo_prelude(&self) -> String {
        crate::ssh::sudo_prelude(&self.target.password)
    }

    /// Boots the unsealed base itself, read-write, in the `-firstboot` domain and
    /// waits for ssh. The domain is stopped and forgotten when the caller fails
    /// before [`FirstBoot::finish`].
    pub fn first_boot(&self, ssh_timeout: Duration, tools: &Tools) -> Result<FirstBoot> {
        let name = format!("{}-firstboot", self.target.main_domain());
        let ssh = self.ssh()?;
        let base = self.base_disk();
        let vars = self.base_vars();
        let console_log = self.dirs.logs.join("firstboot-console.log");
        fs::write(&console_log, "")?;
        let uuid = libvirt::uuid(&name)?;
        let net_socket = libvirt::net_socket(&name)?;
        let spec = DomainSpec {
            name: &name,
            size: BUILD_SIZE,
            uuid: uuid.as_deref(),
            disk: &base,
            nvram: &vars,
            serial_log: &console_log,
            ssh_port: Some(self.target.ssh_port),
            net_socket: &net_socket,
            kernel_boot: None,
            cdroms: Vec::new(),
            spice: None,
            tools,
        };
        libvirt::define(&spec, &self.dirs.build.join("firstboot.xml"))?;
        let started = Instant::now();
        onevm::start(&spec)?;
        let fb = FirstBoot {
            domain: BuildDomain::new(name),
            ssh,
            started,
        };
        self.log(&format!("first boot started (domain {})", fb.domain.name));
        loop {
            if let Reply::Ran { .. } = fb.ssh.run("true")? {
                break;
            }
            if !libvirt::is_running(&fb.domain.name)? {
                bail!(
                    "first boot: the VM stopped before ssh came up; see {}",
                    console_log.display()
                );
            }
            if started.elapsed() > ssh_timeout {
                self.shot(&fb.domain.name, "firstboot-nossh.png");
                bail!("first boot: no ssh after {}", secs(ssh_timeout));
            }
            interrupt::sleep(Duration::from_secs(3))?;
        }
        self.log(&format!(
            "first boot: ssh up after {}",
            secs(started.elapsed())
        ));
        Ok(fb)
    }

    /// Powers a first boot's guest off from inside (a hard stop after 180 s) and
    /// forgets its domain. Returns how long the first boot took.
    pub fn finish_first_boot(&self, mut fb: FirstBoot) -> Result<Duration> {
        // The connection drops as the guest goes down. `poweroff` is systemctl's
        // under systemd, the init's own elsewhere (sysvinit's on Gentoo).
        let _ = fb.ssh.script(&format!("{}S poweroff", self.sudo_prelude()));
        if !libvirt::wait_shut_off(&fb.domain.name, POWEROFF_TIMEOUT, Duration::from_secs(1))? {
            self.log(&format!(
                "first boot: no poweroff after {}, stopping it hard",
                secs(POWEROFF_TIMEOUT)
            ));
            libvirt::destroy(&fb.domain.name)?;
        }
        let took = fb.started.elapsed();
        fb.domain.done()?;
        Ok(took)
    }

    /// Makes the base read-only and records its sha256.
    pub fn seal(&self) -> Result<()> {
        interrupt::check()?;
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

    /// Bytes the base takes on the host's disk.
    pub fn base_bytes(&self) -> u64 {
        allocated(&self.base_disk()) + allocated(&self.base_vars())
    }

    pub fn base_state(&self) -> BaseState {
        if self.sealed() {
            BaseState::Sealed {
                bytes: self.base_bytes(),
            }
        } else if self.base_disk().exists() {
            BaseState::Partial
        } else {
            BaseState::Missing
        }
    }

    fn new_overlay(&self, qemu_img: &Path) -> Result<()> {
        fs::create_dir_all(&self.dirs.run)?;
        self.drop_run();
        run_tool(
            Command::new(qemu_img)
                .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
                .arg(self.base_disk())
                .arg(self.overlay()),
        )?;
        fs::copy(self.base_vars(), self.run_vars())?;
        fs::set_permissions(self.run_vars(), fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    /// Boots the run's overlay, made first when missing; `fresh` throws the last
    /// run away first. `build_time` goes into the hint when there is no base.
    pub fn boot(
        &self,
        fresh: bool,
        spice: Spice,
        size: Size,
        build_time: &str,
        tools: &Tools,
    ) -> Result<Booted> {
        if !self.sealed() {
            bail!(
                "{0} has no base yet; build it with `distrohop build {0}` ({build_time})",
                self.target.name
            );
        }
        if fs::metadata(self.base_disk())?.permissions().mode() & 0o222 != 0 {
            bail!(
                "{} is writable, so it is not a sealed base; refusing to boot on it",
                self.base_disk().display()
            );
        }
        // The base's variables keep the format and size of the firmware it was built with.
        if let Err(e) = tools.firmware.check_vars(&self.base_vars()) {
            bail!(
                "{}'s base was built with other UEFI firmware: {e}; rebuild it (delete {} \
                 first), or change or unset [host] ovmf_code and ovmf_vars",
                self.target.name,
                self.dirs.base.display()
            );
        }
        let domain = self.target.domain();
        let t0 = Instant::now();
        if fresh {
            if libvirt::is_running(&domain)? {
                libvirt::destroy(&domain)?;
            }
            self.drop_run();
        }
        if !self.overlay().exists() || !self.run_vars().exists() {
            self.new_overlay(&tools.qemu_img)?;
        }
        fs::create_dir_all(&self.dirs.logs)?;
        let console_log = &self.dirs.console_log;
        if fresh {
            fs::write(console_log, "")?;
        }
        let uuid = libvirt::uuid(&domain)?;
        let overlay = self.overlay();
        let vars = self.run_vars();
        let net_socket = libvirt::net_socket(&domain)?;
        let spec = DomainSpec {
            name: &domain,
            size,
            uuid: uuid.as_deref(),
            disk: &overlay,
            nvram: &vars,
            serial_log: console_log,
            ssh_port: Some(self.target.ssh_port),
            net_socket: &net_socket,
            kernel_boot: None,
            cdroms: Vec::new(),
            spice: Some(spice),
            tools,
        };
        libvirt::define(&spec, &self.dirs.run.join("domain.xml"))?;
        let reset_took = fresh.then(|| t0.elapsed());
        let started = Instant::now();
        onevm::start(&spec)?;
        Ok(Booted {
            started,
            reset_took,
        })
    }

    pub fn stop(&self) -> Result<()> {
        let domain = self.target.domain();
        if !libvirt::shutdown(&domain, STOP_TIMEOUT)? {
            eprintln!(
                "warning: {domain} did not shut down in {}; stopped it hard",
                secs(STOP_TIMEOUT)
            );
        }
        Ok(())
    }

    pub fn ssh(&self) -> Result<Ssh> {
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

/// A base's first boot, running.
pub struct FirstBoot {
    pub domain: BuildDomain,
    pub ssh: Ssh,
    pub started: Instant,
}

/// A started build domain: stopped hard and undefined when a build step fails
/// (dropped before [`BuildDomain::done`]), so no build VM outlives its build.
pub struct BuildDomain {
    pub name: String,
    armed: bool,
}

impl BuildDomain {
    pub fn new(name: String) -> BuildDomain {
        BuildDomain { name, armed: true }
    }

    /// The domain is shut off: forget it, keeping its UEFI variables (the base's).
    pub fn done(&mut self) -> Result<()> {
        self.armed = false;
        libvirt::undefine(&self.name)
    }
}

impl Drop for BuildDomain {
    fn drop(&mut self) {
        if self.armed {
            if libvirt::is_running(&self.name).unwrap_or(false) {
                let _ = libvirt::destroy(&self.name);
            }
            let _ = libvirt::undefine(&self.name);
        }
    }
}

/// Runs a tool, failing with its stderr.
pub fn run_tool(cmd: &mut Command) -> Result<()> {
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

/// Fails unless each tool is on PATH (QEMU, qemu-img and passt: [`crate::tools`]).
pub fn on_path(tools: &[&str]) -> Result<()> {
    for tool in tools {
        let found = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).any(|dir| dir.join(tool).is_file()))
            .unwrap_or(false);
        if !found {
            bail!("{tool} is not installed (not on PATH)");
        }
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
