//! The disk backend, for distros bootc can't host: an unattended install from the
//! distro's ISO into a base qcow2, booted once, then sealed; every run boots a
//! throwaway overlay on top of it.
//!
//! Booting, resetting and sealing are the shared [`super::sealed`] path.
//!
//! The first boot runs on the base itself, before the seal, so no run redoes its
//! work (Ubuntu: cloud-init installs the snaps, most of that boot).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::sealed::{BuildDomain, Sealed, on_path, run_tool};
use super::{Backend, BaseState, Booted, human_bytes, iso};
use crate::composition::{Plan, disk};
use crate::desktop::secs;
use crate::libvirt::{self, BUILD_SIZE, DomainSpec, KernelBoot, Size, Spice};
use crate::ssh::{Reply, Ssh, sh_quote};
use crate::targets::{Catalog, DiskSpec, Installer, Target};
use crate::tools::Tools;
use crate::{guest, interrupt};
use crate::{onevm, paths};

const INSTALL_TIMEOUT: Duration = Duration::from_secs(120 * 60);
const SSH_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// From the install VM's start to the shell prompt a [`Typed`] command waits for.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// From typing a [`Typed`] command to its `started` marker on the console; a few seconds
/// when the console took the line.
const STARTED_TIMEOUT: Duration = Duration::from_secs(2 * 60);

/// Installer specifics.
struct InstallerKind {
    boot: Boot,
    /// The recipe's files the installer gets, placeholders filled: (file in the
    /// recipe, name the installer sees).
    files: &'static [(&'static str, &'static str)],
    seed: Seed,
    /// Typed on the live system's serial console to start the install; `None` when
    /// the installer starts it by itself.
    typed: Option<Typed>,
    /// Printed on the serial console when the install fails.
    failed_marker: &'static str,
    /// Printed on the serial console as the install's last step.
    done_marker: &'static str,
    /// Waits, in the guest, for the work the installer left to the first boot.
    first_boot_wait: &'static str,
}

/// The installer's kernel, initrd and command line.
enum Boot {
    /// At fixed paths in the ISO.
    Fixed {
        kernel: &'static str,
        initrd: &'static str,
        cmdline: &'static str,
    },
    /// The ISO's own isolinux entry `label` (its paths change with every ISO), with
    /// `extra` after its command line.
    Isolinux {
        label: &'static str,
        extra: &'static str,
    },
}

/// The ISO's isolinux config, where [`Boot::Isolinux`] reads its entry.
const ISOLINUX_CFG: &str = "/isolinux/isolinux.cfg";

/// A command line typed on the live system's serial console.
struct Typed {
    /// On the console once the shell there waits for input.
    prompt: &'static str,
    /// Typed, then Enter.
    line: &'static str,
    /// Starts a console line once the command has started the install: a line the
    /// console lost would otherwise idle until [`INSTALL_TIMEOUT`].
    started: &'static str,
}

/// How the installer gets the recipe's files.
#[derive(Clone, Copy)]
enum Seed {
    /// On a CIDATA (NoCloud) ISO, a second CD, with a `meta-data`.
    Cidata,
    /// In the installer's initrd: a cpio appended to it.
    Initrd,
    /// On a second CD labelled [`SEED_LABEL`], which the typed command mounts.
    Cd,
}

const SEED_LABEL: &str = "DISTROHOP";

/// Nothing is left to the first boot: wait for systemd to settle.
const SYSTEMD_SETTLED: &str = "s=$(timeout 600 systemctl is-system-running --wait); echo \"system $s\"; \
                               [ \"$s\" = running ] || [ \"$s\" = degraded ]";

fn installer(kind: Installer) -> InstallerKind {
    match kind {
        Installer::UbuntuAutoinstall => InstallerKind {
            boot: Boot::Fixed {
                kernel: "/casper/vmlinuz",
                initrd: "/casper/initrd",
                // noprompt: no "remove the installation medium" prompt at poweroff.
                cmdline: "autoinstall ds=nocloud noprompt console=tty1 console=ttyS0,115200n8",
            },
            files: &[("user-data.in", "user-data")],
            seed: Seed::Cidata,
            typed: None,
            failed_marker: "DISTROHOP-AUTOINSTALL-FAILED",
            done_marker: "DISTROHOP-LATE-END",
            // Exit 2: done, with recoverable errors (warnings); 1 is an error.
            first_boot_wait: "timeout 2400 cloud-init status --wait --long; rc=$?; [ $rc = 0 ] || [ $rc = 2 ]",
        },
        Installer::MintUbiquity => InstallerKind {
            boot: Boot::Fixed {
                kernel: "/casper/vmlinuz",
                initrd: "/casper/initrd.lz",
                // As the ISO's own boot entry, plus automatic-ubiquity: the installer
                // instead of the live desktop, every page whose questions are all
                // preseeded skipped. casper loads /preseed.cfg from the initrd's root.
                cmdline: "boot=casper username=mint hostname=mint automatic-ubiquity noprompt \
                          console=tty1 console=ttyS0,115200n8",
            },
            files: &[
                ("preseed.cfg.in", "preseed.cfg"),
                ("late.sh.in", "distrohop-late.sh"),
            ],
            seed: Seed::Initrd,
            typed: None,
            failed_marker: "DISTROHOP-UBIQUITY-FAILED",
            done_marker: "DISTROHOP-LATE-END",
            first_boot_wait: SYSTEMD_SETTLED,
        },
        Installer::GentooLivecd => InstallerKind {
            boot: Boot::Fixed {
                kernel: "/boot/gentoo",
                initrd: "/boot/gentoo.igz",
                // As the ISO's own boot entry, without `dokeymap` (it asks for a keymap), and
                // the ISO by device (the only CD), not by its dated label. dracut's
                // live-updates hook copies the initrd's /updates into the live root.
                cmdline: "nodhcp root=live:/dev/sr0 rd.live.dir=/ \
                          rd.live.squashimg=image.squashfs cdroot console=tty1 console=ttyS0,115200n8",
            },
            files: &[
                ("install.sh.in", "updates/root/distrohop-install.sh"),
                ("distrohop.start.in", "updates/etc/local.d/distrohop.start"),
            ],
            seed: Seed::Initrd,
            typed: None,
            failed_marker: "DISTROHOP-GENTOO-FAILED",
            done_marker: "DISTROHOP-LATE-END",
            // Nothing is left to the first boot: wait until OpenRC has started the
            // default runlevel and no service is still starting.
            first_boot_wait: "timeout 600 sh -c 'until [ \"$(rc-status --runlevel)\" = default ] && \
                              ! rc-status --all 2>/dev/null | grep -q starting; do sleep 2; done'; s=$?; \
                              rc-status default; [ $s = 0 ]",
        },
        Installer::NixosInstall => InstallerKind {
            // The ISO's default entry, its stage 2 messages and a getty on the serial
            // console too (the last console= is /dev/console).
            boot: Boot::Isolinux {
                label: "boot",
                extra: "console=tty1 console=ttyS0,115200n8",
            },
            files: &[
                ("install.sh.in", "install.sh"),
                ("configuration.nix.in", "configuration.nix"),
            ],
            seed: Seed::Cd,
            // The ISO logs the nixos user in on every getty, the serial one included;
            // its sudo takes no password. `sudo -i`: root's login environment, as the
            // manual installs (NIX_PATH names the ISO's channel). The marker is split so
            // the console's echo of this line does not hold it.
            typed: Some(Typed {
                prompt: "nixos@nixos:~]$",
                line: "sudo mkdir -p /run/distrohop && \
                       sudo mount -o ro /dev/disk/by-label/DISTROHOP /run/distrohop && \
                       sudo -i bash /run/distrohop/install.sh || echo DISTROHOP-NIXOS-\"\"FAILED: the typed command",
                started: "DISTROHOP-LATE-START",
            }),
            failed_marker: "DISTROHOP-NIXOS-FAILED",
            done_marker: "DISTROHOP-LATE-END",
            first_boot_wait: SYSTEMD_SETTLED,
        },
    }
}

pub struct Disk<'a> {
    base: Sealed<'a>,
    spec: &'a DiskSpec,
    catalog: &'a Catalog,
}

impl<'a> Disk<'a> {
    pub fn new(target: &'a Target, spec: &'a DiskSpec, catalog: &'a Catalog) -> Result<Disk<'a>> {
        Ok(Disk {
            base: Sealed::new(target)?,
            spec,
            catalog,
        })
    }

    fn target(&self) -> &Target {
        self.base.target
    }

    /// The installer ISO, in the cache ([`iso::fetch`]).
    fn fetch_iso(&self) -> Result<PathBuf> {
        let dir = paths::cache_root()?.join("iso");
        fs::create_dir_all(&dir)?;
        iso::fetch(self.spec, &dir, &|msg| self.base.log(msg))
    }

    /// The install seed: the recipe's files with their placeholders filled, on a
    /// CIDATA ISO ([`Seed::Cidata`]), in a cpio for the initrd ([`Seed::Initrd`]), or
    /// on a CD labelled [`SEED_LABEL`] ([`Seed::Cd`]).
    fn make_seed(&self, public_key: &str, kind: &InstallerKind) -> Result<PathBuf> {
        let b = &self.base.dirs.build;
        let hash = password_hash(&self.target().password)?;
        let hostname = self.target().main_domain();
        let vars = seed_vars(self.target(), self.spec, public_key, hash)?;
        let mut files = Vec::new();
        for (src, dst) in kind.files {
            let template = self
                .catalog
                .read_file(&format!("recipes/{}/{src}", self.spec.recipe))?;
            let text = render(&template, &vars)?;
            let local = b.join(dst);
            if let Some(dir) = local.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(local, &text)?;
            files.push((*dst, text));
        }
        // A seed CD holding the files, plus `more` (in the build directory).
        let seed_cd = |label: &str, more: &[&str]| -> Result<PathBuf> {
            let seed = b.join("seed.iso");
            let _ = fs::remove_file(&seed);
            let mut cmd = Command::new("xorriso");
            cmd.args(["-as", "mkisofs", "-quiet", "-o"])
                .arg(&seed)
                .args(["-V", label, "-J", "-r"]);
            for dst in files
                .iter()
                .map(|(dst, _)| *dst)
                .chain(more.iter().copied())
            {
                cmd.arg(b.join(dst));
            }
            run_tool(&mut cmd)?;
            Ok(seed)
        };
        match kind.seed {
            Seed::Cidata => {
                fs::write(
                    b.join("meta-data"),
                    format!("instance-id: {hostname}-install\nlocal-hostname: {hostname}\n"),
                )?;
                seed_cd("CIDATA", &["meta-data"])
            }
            Seed::Cd => seed_cd(SEED_LABEL, &[]),
            Seed::Initrd => {
                let seed = b.join("seed.cpio");
                let entries: Vec<(&str, &[u8])> =
                    files.iter().map(|(n, t)| (*n, t.as_bytes())).collect();
                fs::write(&seed, cpio(&entries))?;
                Ok(seed)
            }
        }
    }

    /// The installer's kernel and initrd, out of the ISO (rootless, no mount), and its
    /// command line.
    fn extract_boot(&self, iso: &Path, kind: &InstallerKind) -> Result<(PathBuf, PathBuf, String)> {
        let b = &self.base.dirs.build;
        let kernel = b.join("vmlinuz");
        let initrd = b.join("initrd");
        let cfg = b.join("isolinux.cfg");
        for f in [&kernel, &initrd, &cfg] {
            let _ = fs::remove_file(f);
        }
        let extract = |from: &str, to: &Path| {
            let mut cmd = Command::new("xorriso");
            cmd.args(["-osirrox", "on", "-indev"])
                .arg(iso)
                .args(["-extract", from])
                .arg(to);
            cmd
        };
        let (from_kernel, from_initrd, cmdline) = match kind.boot {
            Boot::Fixed {
                kernel,
                initrd,
                cmdline,
            } => (kernel.to_string(), initrd.to_string(), cmdline.to_string()),
            Boot::Isolinux { label, extra } => {
                run_tool(&mut extract(ISOLINUX_CFG, &cfg))?;
                let (k, i, append) = isolinux_entry(&fs::read_to_string(&cfg)?, label)
                    .with_context(|| format!("{ISOLINUX_CFG} in {}", iso.display()))?;
                (k, i, format!("{append} {extra}").trim().to_string())
            }
        };
        run_tool(
            extract(&from_kernel, &kernel)
                .args(["-extract", &from_initrd])
                .arg(&initrd),
        )?;
        for f in [&kernel, &initrd] {
            fs::set_permissions(f, fs::Permissions::from_mode(0o644))?;
        }
        Ok((kernel, initrd, cmdline))
    }

    /// Appends a cpio to the extracted initrd. The kernel unpacks concatenated
    /// archives in order; an uncompressed one starts on a 4-byte boundary.
    fn append_to_initrd(initrd: &Path, cpio: &Path) -> Result<()> {
        use std::io::Write;
        let mut f = fs::OpenOptions::new().append(true).open(initrd)?;
        let len = f.metadata()?.len();
        f.write_all(&vec![0u8; ((4 - len % 4) % 4) as usize])?;
        f.write_all(&fs::read(cpio)?)?;
        Ok(())
    }

    fn install_domain(&self) -> String {
        format!("{}-install", self.target().main_domain())
    }

    fn install(
        &self,
        iso: &Path,
        seed: &Path,
        kind: &InstallerKind,
        tools: &Tools,
    ) -> Result<Duration> {
        let (kernel, initrd, cmdline) = self.extract_boot(iso, kind)?;
        let mut cdroms = vec![iso];
        match kind.seed {
            Seed::Cidata | Seed::Cd => cdroms.push(seed),
            Seed::Initrd => Self::append_to_initrd(&initrd, seed)?,
        }
        let base = self.base.base_disk();
        let vars = self.base.base_vars();
        fs::create_dir_all(&self.base.dirs.base)?;
        for f in [&base, &vars] {
            let _ = fs::remove_file(f);
        }
        run_tool(
            Command::new(&tools.qemu_img)
                .args(["create", "-q", "-f", "qcow2"])
                .arg(&base)
                .arg(format!("{}G", self.spec.disk_gib)),
        )?;
        let name = self.install_domain();
        let console_log = self.base.dirs.logs.join("install-console.log");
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
            ssh_port: None,
            net_socket: &net_socket,
            kernel_boot: Some(KernelBoot {
                kernel: &kernel,
                initrd: &initrd,
                cmdline: &cmdline,
            }),
            cdroms,
            spice: None,
            tools,
        };
        libvirt::define(&spec, &self.base.dirs.build.join("install.xml"))?;
        let t0 = Instant::now();
        onevm::start(&spec)?;
        let mut guard = BuildDomain::new(name.clone());
        self.base.log(&format!(
            "install started (domain {name}); serial console: {}",
            console_log.display()
        ));
        let mut rounds = 0u32;
        let mut to_type = kind.typed.as_ref();
        // The typed command and when it was typed, until its `started` marker shows.
        let mut to_start: Option<(&Typed, Instant)> = None;
        loop {
            interrupt::sleep(Duration::from_secs(10))?;
            if !libvirt::is_running(&name)? {
                break;
            }
            let console =
                String::from_utf8_lossy(&fs::read(&console_log).unwrap_or_default()).into_owned();
            if let Some(typed) = to_type {
                if console.contains(typed.prompt) {
                    type_on_serial(&name, &format!("{name}-serial"), typed.line)?;
                    self.base
                        .log("typed the install command on the serial console");
                    to_type = None;
                    to_start = Some((typed, Instant::now()));
                } else if t0.elapsed() > PROMPT_TIMEOUT {
                    self.base.shot(&name, "install-noprompt.png");
                    bail!(
                        "no shell prompt on the installer's serial console after {}; see {}",
                        secs(PROMPT_TIMEOUT),
                        console_log.display()
                    );
                }
            }
            if console.contains(kind.failed_marker) {
                self.base.shot(&name, "install-failed.png");
                bail!(
                    "the unattended install failed; see {} and logs/install-failed.png",
                    console_log.display()
                );
            }
            if let Some((typed, at)) = to_start {
                if marker_line(&console, typed.started) {
                    to_start = None;
                } else if at.elapsed() > STARTED_TIMEOUT {
                    self.base.shot(&name, "install-notstarted.png");
                    bail!(
                        "the install did not start: no {} on the installer's serial console {} \
                         after the install command was typed there (the console lost the line?); \
                         see {} and logs/install-notstarted.png",
                        typed.started,
                        secs(STARTED_TIMEOUT),
                        console_log.display()
                    );
                }
            }
            rounds += 1;
            if rounds.is_multiple_of(12) {
                self.base.shot(&name, "install-latest.png");
                self.base
                    .log(&format!("installing, {} min", t0.elapsed().as_secs() / 60));
            }
            if t0.elapsed() > INSTALL_TIMEOUT {
                self.base.shot(&name, "install-timeout.png");
                bail!(
                    "the install did not finish in {} min",
                    INSTALL_TIMEOUT.as_secs() / 60
                );
            }
        }
        let took = t0.elapsed();
        guard.done()?;
        let console = String::from_utf8_lossy(&fs::read(&console_log)?).into_owned();
        if !marker_line(&console, kind.done_marker) {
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
    fn first_boot(&self, kind: &InstallerKind, tools: &Tools) -> Result<Duration> {
        let fb = self.base.first_boot(SSH_TIMEOUT, tools)?;
        let (name, ssh, t0) = (fb.domain.name.clone(), &fb.ssh, fb.started);
        let d = &self.target().desktop;
        let waited = ssh.script(kind.first_boot_wait)?;
        fs::write(self.base.dirs.logs.join("firstboot-wait.txt"), &waited)?;
        self.base.log(&format!(
            "first boot: installer's leftover work done after {}",
            secs(t0.elapsed())
        ));
        let user = sh_quote(&self.target().user);
        let t_desktop = Instant::now();
        loop {
            if let Reply::Ran { ok: true, .. } = ssh.run(&format!(
                "pgrep -u {user} -x {}",
                sh_quote(&d.process_pattern())
            ))? {
                break;
            }
            if !libvirt::is_running(&name)? {
                bail!("first boot: the VM stopped before {} came up", d.process);
            }
            if t_desktop.elapsed() > SSH_TIMEOUT {
                self.base.shot(&name, "firstboot-nodesktop.png");
                bail!("first boot: no {} after {}", d.process, secs(SSH_TIMEOUT));
            }
            interrupt::sleep(Duration::from_secs(3))?;
        }
        self.base.log(&format!(
            "first boot: {} up after {}",
            d.process,
            secs(t0.elapsed())
        ));
        interrupt::sleep(Duration::from_secs(20))?;
        self.base.shot(&name, "firstboot-desktop.png");
        let sudo = self.base.sudo_prelude();
        let info_script = self
            .catalog
            .read_file(&format!("recipes/{}/firstboot-info.sh", self.spec.recipe))?;
        // Facts for the log: a command among them failing does not fail the build.
        let desktop = sh_quote(&d.process);
        let mut info = ssh.script_status(&format!(
            "{sudo}desktop={desktop}\necho \"== desktop: $desktop\"; pgrep -a -u {user} -x \"$desktop\"\n\
             if [ \"$desktop\" = ratspace ]; then ratspace --version; ratspace session list; fi\n{info_script}"
        ))?.1;
        info.push_str("== fstrim\n");
        info.push_str(&ssh.script_status(&format!("{sudo}S fstrim -av"))?.1);
        fs::write(self.base.dirs.logs.join("firstboot-info.txt"), &info)?;
        self.base.finish_first_boot(fb)
    }
}

impl Backend for Disk<'_> {
    fn build(&self, tools: &Tools) -> Result<()> {
        self.base.check_unbuilt()?;
        self.catalog.check_swap(self.target())?;
        on_path(&[
            "virsh",
            "xorriso",
            "ssh",
            "ssh-keygen",
            "openssl",
            "sha256sum",
        ])?;
        let kind = installer(self.spec.installer);
        let dirs = &self.base.dirs;
        for dir in [&dirs.build, &dirs.logs] {
            fs::create_dir_all(dir)?;
        }
        let t0 = Instant::now();
        self.base.log("build started");
        let iso = self.fetch_iso()?;
        let public_key = self.base.ensure_key()?;
        onevm::check()?;
        self.base.drop_all_runs();
        let installed = dirs.build.join("installed");
        let first_booted = dirs.build.join("first-booted");
        let mut install_took = None;
        let mut first_boot_took = None;
        if !(installed.exists() && self.base.base_disk().exists()) {
            let _ = fs::remove_file(&first_booted);
            let seed = self.make_seed(&public_key, &kind)?;
            let took = self.install(&iso, &seed, &kind, tools)?;
            self.base.log(&format!(
                "install done in {:.1} min",
                took.as_secs_f64() / 60.0
            ));
            fs::write(&installed, "")?;
            install_took = Some(took);
        } else {
            self.base
                .log("install already done, going on with the first boot");
        }
        if !first_booted.exists() {
            let took = self.first_boot(&kind, tools)?;
            self.base.log(&format!(
                "first boot done in {:.1} min",
                took.as_secs_f64() / 60.0
            ));
            fs::write(&first_booted, "")?;
            first_boot_took = Some(took);
        }
        self.base.seal()?;
        for f in [&installed, &first_booted] {
            let _ = fs::remove_file(f);
        }
        let mins = |d: Option<Duration>| {
            d.map_or("-".to_string(), |d| {
                format!("{:.1} min", d.as_secs_f64() / 60.0)
            })
        };
        self.base.log(&format!(
            "built in {:.1} min (install {}, first boot {}); base {}",
            t0.elapsed().as_secs_f64() / 60.0,
            mins(install_took),
            mins(first_boot_took),
            human_bytes(self.base.base_bytes()),
        ));
        Ok(())
    }

    fn base_state(&self) -> Result<BaseState> {
        Ok(self.base.base_state())
    }

    fn boot(&self, fresh: bool, spice: Spice, size: Size, tools: &Tools) -> Result<Booted> {
        self.base.boot(fresh, spice, size, tools)
    }

    fn drop_run(&self) {
        self.base.drop_run();
    }

    fn stop(&self) -> Result<()> {
        self.base.stop()
    }

    fn ssh(&self) -> Result<Ssh> {
        self.base.ssh()
    }
}

/// Types `line` and Enter on a running domain's serial console: `virsh console` in the
/// private tmux server `socket` ([`guest::tmux`]); the server is gone when this returns.
fn type_on_serial(domain: &str, socket: &str, line: &str) -> Result<()> {
    on_path(&["tmux"])?;
    let tmux = |args: &[&str]| guest::tmux_run(socket, args);
    // LC_ALL=C: virsh's messages in English, the one this waits for too.
    tmux(&[
        "new-session",
        "-d",
        "-s",
        "serial",
        "-x",
        "200",
        "-y",
        "50",
        "env",
        "LC_ALL=C",
        "virsh",
        "-c",
        libvirt::URI,
        "console",
        "--force",
        domain,
    ])?;
    let typed = (|| {
        // virsh prints its escape character once it holds the console.
        let t0 = Instant::now();
        while !tmux(&["capture-pane", "-p", "-t", "serial"])
            .with_context(|| format!("`virsh console {domain}` ended before it connected"))?
            .contains("Escape character")
        {
            if t0.elapsed() > Duration::from_secs(30) {
                bail!("`virsh console {domain}` did not connect in 30 s");
            }
            interrupt::sleep(Duration::from_millis(200))?;
        }
        tmux(&["send-keys", "-t", "serial", "-l", line])?;
        tmux(&["send-keys", "-t", "serial", "Enter"])?;
        // Until the guest has read it.
        interrupt::sleep(Duration::from_secs(2))
    })();
    let _ = guest::tmux_kill(socket);
    typed
}

/// A console line starts with `marker`: the marker as a command printed it, not a
/// console's echo of the command that prints it.
fn marker_line(console: &str, marker: &str) -> bool {
    console.lines().any(|l| l.trim_start().starts_with(marker))
}

/// The kernel, initrd and APPEND line of the `label` entry in an isolinux config.
fn isolinux_entry(cfg: &str, label: &str) -> Result<(String, String, String)> {
    let (mut kernel, mut initrd, mut append) = (None, None, String::new());
    let mut inside = false;
    for line in cfg.lines() {
        let line = line.trim();
        let (key, rest) = line
            .split_once(char::is_whitespace)
            .map_or((line, ""), |(k, r)| (k, r.trim()));
        match key.to_ascii_uppercase().as_str() {
            "LABEL" if inside => break,
            "LABEL" => inside = rest == label,
            "LINUX" | "KERNEL" if inside => kernel = Some(rest.to_string()),
            "INITRD" if inside => initrd = Some(rest.to_string()),
            "APPEND" if inside => append = rest.to_string(),
            _ => {}
        }
    }
    match (kernel, initrd) {
        (Some(k), Some(i)) => Ok((k, i, append)),
        _ => bail!("no `LABEL {label}` entry with LINUX and INITRD"),
    }
}

/// Desktop setup can itself use the target's login name. Expand its fragments first.
fn seed_vars(
    t: &Target,
    spec: &DiskSpec,
    key: &str,
    hash: String,
) -> Result<Vec<(&'static str, String)>> {
    let mut vars = match &t.plan {
        Some(Plan::Disk(vars)) => vars.clone(),
        Some(Plan::Bootc(_)) => bail!("a disk installer cannot use a bootc layer"),
        None => disk::defaults(spec.installer),
    };
    vars.extend([
        ("@SSH_PUBKEY@", key.into()),
        ("@PASSWORD_HASH@", hash),
        ("@USER@", t.user.clone()),
        ("@HOSTNAME@", t.main_domain()),
    ]);
    // Set exactly when the recipe makes swap ([`Catalog::check_swap`]).
    if let Some(gib) = spec.swap_gib {
        vars.push(("@SWAP_GIB@", gib.to_string()));
    }
    Ok(vars)
}

/// Fills `@NAME@` placeholders; fails when one is left.
fn render(template: &str, vars: &[(&str, String)]) -> Result<String> {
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

/// A newc cpio archive of `files`, root-owned, as the kernel unpacks an initrd: a
/// file is mode 0755 when it starts with `#!`, else 0644; a name with slashes gets
/// an entry (0755) for each directory above it first.
fn cpio(files: &[(&str, &[u8])]) -> Vec<u8> {
    fn entry(out: &mut Vec<u8>, ino: u32, mode: u32, name: &str, data: &[u8]) {
        let nlink = 1;
        let namesize = name.len() as u32 + 1;
        // ino mode uid gid nlink mtime filesize devmajor devminor rdevmajor rdevminor namesize check
        let fields = [
            ino,
            mode,
            0,
            0,
            nlink,
            0,
            data.len() as u32,
            0,
            0,
            0,
            0,
            namesize,
            0,
        ];
        out.extend_from_slice(b"070701");
        for f in fields {
            out.extend_from_slice(format!("{f:08X}").as_bytes());
        }
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    let mut out = Vec::new();
    let mut dirs: Vec<&str> = Vec::new();
    let mut ino = 0;
    for (name, data) in files {
        for (at, _) in name.match_indices('/') {
            let dir = &name[..at];
            if !dirs.contains(&dir) {
                dirs.push(dir);
                ino += 1;
                entry(&mut out, ino, 0o040755, dir, &[]);
            }
        }
        let mode = if data.starts_with(b"#!") {
            0o100755
        } else {
            0o100644
        };
        ino += 1;
        entry(&mut out, ino, mode, name, data);
    }
    entry(&mut out, 0, 0, "TRAILER!!!", &[]);
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_installer_seeds() -> Result<()> {
        let catalog = Catalog::load(None)?;
        for name in catalog.names() {
            let t = catalog.get(name)?;
            let crate::targets::BackendSpec::Disk(spec) = &t.backend else {
                continue;
            };
            let vars = seed_vars(t, spec, "public-key", "hashed-password".into())?;
            for (src, _) in installer(spec.installer).files {
                let template = catalog.read_file(&format!("recipes/{}/{src}", spec.recipe))?;
                let seed = render(&template, &vars).with_context(|| format!("{name}: {src}"))?;
                // Parse the actual shell, including the chroot heredocs passed to
                // the installed system and the YAML block scalar on Ubuntu.
                let script = match *src {
                    "user-data.in" => seed
                        .split_once("<<'EOF'\n")
                        .unwrap()
                        .1
                        .split_once("\n      EOF\n")
                        .unwrap()
                        .0
                        .replace("\n      ", "\n"),
                    "install.sh.in" if spec.installer == Installer::GentooLivecd => {
                        seed.replace("<<'CHROOT'", "").replace("\nCHROOT\n", "\n")
                    }
                    "late.sh.in" => seed.replace("<<'DESKTOP'", "").replace("\nDESKTOP\n", "\n"),
                    "install.sh.in" | "distrohop.start.in" => seed,
                    _ => continue,
                };
                let check = Command::new("bash").args(["-n", "-c", &script]).output()?;
                assert!(
                    check.status.success() && check.stderr.is_empty(),
                    "{name}: {src}: {}",
                    String::from_utf8_lossy(&check.stderr)
                );
            }
        }
        Ok(())
    }

    /// An isolinux entry is the lines from its `LABEL` to the next `LABEL`, keys in
    /// any case, `KERNEL` as `LINUX`; `MENU LABEL` is not a label; an entry without
    /// LINUX or INITRD, or no such label, is an error.
    #[test]
    fn isolinux_entry_reads_one_label() {
        // From the NixOS 26.11 minimal ISO's /isolinux/isolinux.cfg, its other entries cut.
        const NIXOS: &str = "SERIAL 0 115200
TIMEOUT 100
UI vesamenu.c32
MENU TITLE NixOS

DEFAULT boot

LABEL boot
MENU LABEL NixOS 26.11.2099.66c57d832198 Installer (Linux LTS)
LINUX /boot//nix/store/11lfb72yd5l6kwdsab5v761yh2rvlf8f-linux-6.18.67/bzImage
APPEND init=/nix/store/1ss9pmxp4iz9fsipxg7h2nhnd3w57srg-nixos-system-nixos-26.11.2099.66c57d832198/init nohibernate root=fstab loglevel=4 lsm=landlock,yama,bpf
INITRD /boot//nix/store/a3vqkrl2c66nzlj6f6j43f6l6i34rqzh-initrd-linux-6.18.67/initrd


LABEL boot-latest_kernel
MENU LABEL NixOS 26.11.2099.66c57d832198 Installer (Linux 7.3.8)
LINUX /boot//nix/store/j6mgx8xys7yvsnmr46k9hipcygfy3s9v-linux-7.3.8/bzImage
APPEND init=/nix/store/f8a9dxpdwpjrz9ks1amzvk10yxn651ad-nixos-system-nixos-26.11.2099.66c57d832198/init root=fstab loglevel=4 lsm=landlock,yama,bpf
INITRD /boot//nix/store/l6hakqyz0gs66076b0g34404s7axii2v-initrd-linux-7.3.8/initrd

MENU BEGIN Options
MENU END

LABEL memtest
MENU LABEL Memtest86+
LINUX /boot/memtest.bin
APPEND
";
        // (row, cfg, label, kernel, initrd, append); no kernel: an error.
        let rows = [
            (
                "the ISO's boot entry, before boot-latest_kernel",
                NIXOS,
                "boot",
                Some("/boot//nix/store/11lfb72yd5l6kwdsab5v761yh2rvlf8f-linux-6.18.67/bzImage"),
                "/boot//nix/store/a3vqkrl2c66nzlj6f6j43f6l6i34rqzh-initrd-linux-6.18.67/initrd",
                "init=/nix/store/1ss9pmxp4iz9fsipxg7h2nhnd3w57srg-nixos-system-nixos-26.11.2099.66c57d832198/init \
                 nohibernate root=fstab loglevel=4 lsm=landlock,yama,bpf",
            ),
            (
                "the ISO's boot-latest_kernel entry, not boot's",
                NIXOS,
                "boot-latest_kernel",
                Some("/boot//nix/store/j6mgx8xys7yvsnmr46k9hipcygfy3s9v-linux-7.3.8/bzImage"),
                "/boot//nix/store/l6hakqyz0gs66076b0g34404s7axii2v-initrd-linux-7.3.8/initrd",
                "init=/nix/store/f8a9dxpdwpjrz9ks1amzvk10yxn651ad-nixos-system-nixos-26.11.2099.66c57d832198/init \
                 root=fstab loglevel=4 lsm=landlock,yama,bpf",
            ),
            (
                "lowercase keys, indented",
                "label live\n  linux /k\n  initrd /i\n  append quiet\nlabel other\n  linux /x\n",
                "live",
                Some("/k"),
                "/i",
                "quiet",
            ),
            (
                "KERNEL for LINUX, no APPEND",
                "LABEL live\nKERNEL /k\nINITRD /i\n",
                "live",
                Some("/k"),
                "/i",
                "",
            ),
            (
                "no INITRD (the ISO's memtest)",
                NIXOS,
                "memtest",
                None,
                "",
                "",
            ),
            (
                "a MENU LABEL's text",
                NIXOS,
                "NixOS 26.11.2099.66c57d832198 Installer (Linux LTS)",
                None,
                "",
                "",
            ),
            ("no such label", NIXOS, "boot-serial", None, "", ""),
        ];
        for (row, cfg, label, kernel, initrd, append) in rows {
            let got = isolinux_entry(cfg, label);
            match kernel {
                Some(kernel) => {
                    let got = got.unwrap_or_else(|e| panic!("{row}: {e:#}"));
                    assert_eq!(
                        got,
                        (kernel.to_string(), initrd.to_string(), append.to_string()),
                        "{row}"
                    );
                }
                None => {
                    let e = got.expect_err(row);
                    assert!(
                        e.to_string().contains(&format!("`LABEL {label}`")),
                        "{row}: {e:#}"
                    );
                }
            }
        }
    }

    /// The seed cpio reads back as newc: every header and every file's data start
    /// 4-aligned, namesize counts the NUL, each file comes back byte for byte, root
    /// owned, 0755 with a `#!` and 0644 without, each directory above a file comes
    /// once and before it, and TRAILER!!! ends the archive.
    #[test]
    fn seed_cpio_is_newc() {
        // (row, files). A header is 110 bytes, so names of 1 to 4 bytes put the
        // data start on each remainder mod 4; data lengths do the same for the next header.
        let rows: Vec<(&str, Vec<(&str, &str)>)> = vec![
            ("no files", vec![]),
            (
                "the Mint seed",
                vec![
                    ("preseed.cfg", "d-i x\n"),
                    ("distrohop-late.sh", "#!/bin/sh\n"),
                ],
            ),
            (
                "the Gentoo seed, in a directory",
                vec![
                    ("updates/root/distrohop-install.sh", "#!/bin/bash\n"),
                    ("updates/etc/local.d/distrohop.start", "#!/bin/sh\n"),
                    ("updates/x", "x"),
                ],
            ),
            ("empty file", vec![("e", "")]),
            (
                "name lengths 1 to 4",
                vec![("a", "1"), ("ab", "12"), ("abc", "123"), ("abcd", "1234")],
            ),
            (
                "data lengths 5 to 8",
                vec![
                    ("w", "12345"),
                    ("x", "123456"),
                    ("y", "1234567"),
                    ("z", "12345678"),
                ],
            ),
        ];
        for (row, files) in rows {
            let files: Vec<(&str, &[u8])> = files.iter().map(|(n, d)| (*n, d.as_bytes())).collect();
            let a = cpio(&files);
            let mut got: Vec<(&str, &[u8])> = Vec::new();
            let mut dirs: Vec<&str> = Vec::new();
            let mut at = 0;
            loop {
                assert_eq!(at % 4, 0, "{row}: header at {at} not 4-aligned");
                let head = a
                    .get(at..at + 110)
                    .and_then(|h| std::str::from_utf8(h).ok())
                    .unwrap_or_else(|| panic!("{row}: no header at {at}"));
                assert_eq!(&head[..6], "070701", "{row}: magic at {at}");
                let field = |i: usize| {
                    usize::from_str_radix(&head[6 + 8 * i..14 + 8 * i], 16)
                        .unwrap_or_else(|e| panic!("{row}: field {i} at {at}: {e}"))
                };
                let (mode, uid, gid, size, namesize) =
                    (field(1), field(2), field(3), field(6), field(11));
                let name_end = at + 110 + namesize;
                assert_eq!(
                    a.get(name_end - 1),
                    Some(&0),
                    "{row}: name at {at} not NUL-ended"
                );
                let name = std::str::from_utf8(&a[at + 110..name_end - 1])
                    .unwrap_or_else(|e| panic!("{row}: name at {at}: {e}"));
                let data = name_end.next_multiple_of(4);
                let next = (data + size).next_multiple_of(4);
                let pad =
                    |r: std::ops::Range<usize>| a.get(r).is_some_and(|p| p.iter().all(|b| *b == 0));
                assert!(
                    pad(name_end..data),
                    "{row}: padding after the name {name:?}"
                );
                assert!(
                    pad(data + size..next),
                    "{row}: padding after the data of {name:?}"
                );
                at = next;
                if name == "TRAILER!!!" {
                    assert_eq!(size, 0, "{row}: trailer with data");
                    break;
                }
                assert_eq!((uid, gid), (0, 0), "{row}: {name:?} owner");
                if mode == 0o040755 {
                    assert_eq!(size, 0, "{row}: directory {name:?} with data");
                    assert!(!dirs.contains(&name), "{row}: directory {name:?} twice");
                    dirs.push(name);
                    continue;
                }
                let body = &a[data..data + size];
                let want = if body.starts_with(b"#!") {
                    0o100755
                } else {
                    0o100644
                };
                assert_eq!(mode, want, "{row}: {name:?} mode");
                for (slash, _) in name.match_indices('/') {
                    assert!(
                        dirs.contains(&&name[..slash]),
                        "{row}: {name:?} before its directory"
                    );
                }
                got.push((name, body));
            }
            assert_eq!(at, a.len(), "{row}: bytes after the trailer");
            assert_eq!(got, files, "{row}: files round trip");
        }
    }
}
