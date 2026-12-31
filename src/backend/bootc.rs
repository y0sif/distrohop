//! The bootc backend: podman builds an OCI image from the distro, desktop and
//! test kit. The desktop layer comes from images/ or an install plan. The image is installed by
//! `bcvk to-disk` into a qcow2, booted once and sealed as the base. From there it
//! runs like any target, on the shared [`super::sealed`] path: distrohop's own
//! domain XML, a throwaway overlay per run, reset = delete the overlay.
//!
//! bcvk only installs: its libvirt domains have SPICE audio and an ssh forward on
//! every host interface, so distrohop never runs one. The install runs in bcvk's
//! ephemeral VM, a qemu inside a rootless podman container: no display, no sound
//! device, host container storage mounted read-only, and its ssh forward stays
//! inside the container's network namespace (nothing listens on the host).
//!
//! Each layer's Containerfile starts `ARG BASE` / `FROM ${BASE}`: distrohop passes the
//! image below it (the target's or its distro's `from` for the first layer), and the
//! guest user's settings to the layers that declare them (see [`build_args`]). The images are
//! tagged `localhost/distrohop-<target>:<layer>`, the last one also `:latest`. The
//! target's ssh public key is one of those settings, so the base carries it like a
//! disk target's base does; nothing is injected at boot.
//!
//! The first boot, on the base before the seal, does a first boot's one-time work
//! (machine id, ssh host keys) once instead of in every run, and sets the static
//! hostname, which an image build cannot write (podman mounts its own
//! /etc/hostname in every build step).

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::sealed::{Sealed, on_path, run_tool};
use super::{Backend, BaseState, Booted, human_bytes};
use crate::desktop::secs;
use crate::interrupt;
use crate::libvirt::{BUILD_SIZE, Size, Spice};
use crate::onevm;
use crate::ssh::{Ssh, sh_quote};
use crate::targets::{BootcSpec, Catalog, Target};
use crate::tools::Tools;

const SSH_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub struct Bootc<'a> {
    base: Sealed<'a>,
    spec: &'a BootcSpec,
    catalog: &'a Catalog,
}

impl<'a> Bootc<'a> {
    pub fn new(target: &'a Target, spec: &'a BootcSpec, catalog: &'a Catalog) -> Result<Bootc<'a>> {
        Ok(Bootc {
            base: Sealed::new(target)?,
            spec,
            catalog,
        })
    }

    fn image(&self, tag: &str) -> String {
        format!("localhost/distrohop-{}:{tag}", self.base.target.name)
    }

    /// Builds the layers in order; returns the image to install.
    fn build_images(&self, public_key: &str) -> Result<String> {
        let t = self.base.target;
        let dirs = &self.base.dirs;
        // Every Containerfile is read before podman starts, so a bad layer fails at once.
        let mut layers = Vec::new();
        for layer in &self.spec.layers {
            let rel = format!("images/{layer}/Containerfile");
            layers.push((layer, rel.clone(), self.catalog.read_file(&rel)?));
        }
        if let Some(plan) = &t.plan {
            let crate::composition::Plan::Bootc(desktop) = plan else {
                bail!("a bootc image cannot use a disk installer");
            };
            // Composed images always end with the test kit.
            layers.insert(
                layers.len() - 1,
                (
                    &t.name,
                    format!("desktop {}", t.desktop.name),
                    desktop.clone(),
                ),
            );
        }
        let settings = [
            ("TEST_USER", t.user.as_str()),
            ("TEST_PASSWORD", t.password.as_str()),
            ("TEST_SSH_KEY", public_key),
        ];
        let log_path = dirs.logs.join("images.log");
        fs::write(&log_path, "")?;
        let mut below = self.spec.from.clone();
        for (i, (layer, rel, text)) in layers.iter().enumerate() {
            let args = build_args(text, &below, &settings).with_context(|| rel.clone())?;
            let ctx = dirs.build.join("images").join(layer);
            fs::create_dir_all(&ctx)?;
            fs::write(ctx.join("Containerfile"), text)?;
            let tag = self.image(layer);
            let mut cmd = Command::new("podman");
            cmd.arg("build");
            for (name, value) in &args {
                cmd.arg("--build-arg").arg(format!("{name}={value}"));
            }
            cmd.args(["-t", &tag]);
            if i + 1 == layers.len() {
                cmd.args(["-t", &self.image("latest")]);
            }
            cmd.arg(&ctx);
            self.base.log(&format!(
                "building image layer {layer} ({tag}); podman's log: {}",
                log_path.display()
            ));
            let t0 = Instant::now();
            run_logged(&mut cmd, &log_path)
                .with_context(|| format!("building image layer {layer}"))?;
            self.base
                .log(&format!("layer {layer} built in {}", secs(t0.elapsed())));
            below = tag;
        }
        Ok(self.image("latest"))
    }

    /// `bcvk to-disk`: bootc installs the image into the base qcow2 from inside
    /// an ephemeral VM, with systemd-boot on a composefs root. The base's UEFI
    /// variables are the firmware's template `vars`.
    fn install(&self, image: &str, vars_template: &Path) -> Result<()> {
        let dirs = &self.base.dirs;
        let disk = self.base.base_disk();
        fs::create_dir_all(&dirs.base)?;
        let _ = fs::remove_file(&disk);
        let log_path = dirs.logs.join("install.log");
        fs::write(&log_path, "")?;
        self.base.log(&format!(
            "installing {image} to {}; bcvk's log: {}",
            disk.display(),
            log_path.display()
        ));
        let mut cmd = Command::new("bcvk");
        cmd.args(["to-disk", "--format", "qcow2"])
            .arg(format!("--disk-size={}G", self.spec.disk_gib))
            .args([
                "--filesystem=ext4",
                "--composefs-backend",
                "--bootloader=systemd",
            ])
            .arg(format!("--memory={}M", BUILD_SIZE.memory_mib))
            .arg(format!("--vcpus={}", BUILD_SIZE.vcpus))
            // Kernel and systemd messages also go to the serial console, which
            // each run logs to logs/console.log.
            .args(["--karg=console=tty0", "--karg=console=ttyS0,115200n8"])
            .arg(image)
            .arg(&disk);
        if let Err(e) = run_logged(&mut cmd, &log_path) {
            // bcvk's install VM runs in a detached container, which bcvk removes
            // only when it is not stopped itself.
            if interrupt::interrupted() {
                let _ = self.stop_install_vm();
            }
            return Err(e.context("bcvk to-disk"));
        }
        if !disk.exists() {
            bail!("bcvk to-disk made no {}", disk.display());
        }
        // A base's UEFI variables start empty: the firmware boots the disk's
        // fallback path (Bootcrew images register no boot entry).
        let vars = self.base.base_vars();
        let _ = fs::remove_file(&vars);
        fs::copy(vars_template, &vars)
            .with_context(|| format!("copying {}", vars_template.display()))?;
        fs::set_permissions(&vars, fs::Permissions::from_mode(0o644))?;
        Ok(())
    }

    /// Removes the containers bcvk runs this target's install VM in (bcvk's
    /// ephemeral label, this target's image); `true` when there was one.
    fn stop_install_vm(&self) -> Result<bool> {
        let out = Command::new("podman")
            .args(["ps", "-q", "--filter", "label=bcvk.ephemeral=1", "--filter"])
            .arg(format!("ancestor={}", self.image("latest")))
            .stdin(Stdio::null())
            .output()
            .context("running podman")?;
        let ids: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(String::from)
            .collect();
        if ids.is_empty() {
            return Ok(false);
        }
        run_tool(
            Command::new("podman")
                .args(["rm", "--force", "--time", "5"])
                .args(&ids),
        )?;
        Ok(true)
    }

    /// Boots the installed base once: hostname, facts for the build log, poweroff.
    fn first_boot(&self, tools: &Tools) -> Result<Duration> {
        let fb = self.base.first_boot(SSH_TIMEOUT, tools)?;
        let script = format!(
            "{}set -e
S true 2>/dev/null # sudo's first-use lecture
S hostnamectl set-hostname {}
. /etc/os-release; echo \"$PRETTY_NAME, kernel $(uname -r)\"
df -h /sysroot | tail -n 1
",
            self.base.sudo_prelude(),
            sh_quote(&self.base.target.main_domain())
        );
        let out = fb.ssh.script(&script)?;
        fs::write(self.base.dirs.logs.join("firstboot-info.txt"), &out)?;
        self.base.log(&format!("first boot: {}", out.trim_end()));
        self.base.finish_first_boot(fb)
    }
}

impl Backend for Bootc<'_> {
    fn build(&self, tools: &Tools) -> Result<()> {
        self.base.check_unbuilt()?;
        on_path(&["podman", "bcvk", "virsh", "ssh", "ssh-keygen", "sha256sum"])?;
        let dirs = &self.base.dirs;
        for dir in [&dirs.build, &dirs.logs] {
            fs::create_dir_all(dir)?;
        }
        let t0 = Instant::now();
        self.base.log("build started");
        let public_key = self.base.ensure_key()?;
        let image = self.build_images(&public_key)?;
        let images_took = t0.elapsed();
        onevm::check()?;
        self.base.drop_all_runs();
        let t_install = Instant::now();
        self.install(&image, &tools.firmware.vars)?;
        let install_took = t_install.elapsed();
        self.base
            .log(&format!("installed in {}", secs(install_took)));
        let first_boot_took = self.first_boot(tools)?;
        self.base.seal()?;
        self.base.log(&format!(
            "built in {:.1} min (images {}, install {}, first boot {}); base {}",
            t0.elapsed().as_secs_f64() / 60.0,
            secs(images_took),
            secs(install_took),
            secs(first_boot_took),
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

    fn stop_build(&self) -> Result<bool> {
        self.stop_install_vm()
    }

    fn ssh(&self) -> Result<Ssh> {
        self.base.ssh()
    }
}

/// Runs a long tool with its stdout and stderr appended to `log`.
fn run_logged(cmd: &mut Command, log: &std::path::Path) -> Result<()> {
    let out = File::options()
        .append(true)
        .open(log)
        .with_context(|| format!("opening {}", log.display()))?;
    let status = interrupt::wait(&mut interrupt::spawn(
        cmd.stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out),
    )?)?;
    if !status.success() {
        bail!(
            "{} failed ({status}); see {}",
            cmd.get_program().to_string_lossy(),
            log.display()
        );
    }
    Ok(())
}

/// The `--build-arg`s for one layer: `BASE`, the image below it, which the layer
/// must declare and build `FROM`, plus each of `settings` the layer declares with
/// `ARG` (podman warns about build arguments a Containerfile does not use).
fn build_args<'v>(
    containerfile: &str,
    base: &'v str,
    settings: &[(&'static str, &'v str)],
) -> Result<Vec<(&'static str, &'v str)>> {
    let mut declared = Vec::new();
    let mut from_base = false;
    for line in containerfile.lines() {
        let mut words = line.split_whitespace();
        let Some(instruction) = words.next() else {
            continue;
        };
        if instruction.eq_ignore_ascii_case("ARG") {
            declared.extend(words.map(|w| w.split('=').next().unwrap_or(w)));
        } else if instruction.eq_ignore_ascii_case("FROM") {
            from_base |= matches!(words.next(), Some("${BASE}" | "$BASE"));
        }
    }
    if !declared.contains(&"BASE") || !from_base {
        bail!("a layer must start with `ARG BASE` and `FROM ${{BASE}}` (the image below it)");
    }
    let mut args = vec![("BASE", base)];
    args.extend(
        settings
            .iter()
            .filter(|(name, _)| declared.contains(name))
            .copied(),
    );
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A layer gets the image below it as BASE and only the settings it declares;
    /// a layer that does not build FROM BASE is refused.
    #[test]
    fn layer_build_args() {
        let settings = [("TEST_USER", "tester"), ("TEST_SSH_KEY", "ssh-ed25519 AAA")];
        let catalog = Catalog::load(None).unwrap();
        for t in &catalog.targets {
            if let Some(crate::composition::Plan::Bootc(file)) = &t.plan {
                let args = build_args(file, "below", &settings).unwrap();
                assert_eq!(
                    args,
                    [("BASE", "below"), ("TEST_USER", "tester")],
                    "{}",
                    t.name
                );
                let (_, script) = file.split_once("RUN <<'DESKTOP'\n").unwrap();
                let script = script.trim_end().strip_suffix("\nDESKTOP").unwrap();
                let check = Command::new("sh")
                    .args(["-n", "-c", script])
                    .output()
                    .unwrap();
                assert!(
                    check.status.success() && check.stderr.is_empty(),
                    "{}: {}",
                    t.name,
                    String::from_utf8_lossy(&check.stderr)
                );
            }
        }
        // (row, Containerfile, the arguments or a fragment of the error)
        type Row<'a> = (&'a str, &'a str, Result<Vec<&'a str>, &'a str>);
        let rows: Vec<Row> = vec![
            (
                "distro layer",
                "# a comment\nARG BASE\nFROM ${BASE}\nRUN pacman -Syu\n",
                Ok(vec!["BASE=below"]),
            ),
            (
                "test kit",
                "ARG BASE\nFROM ${BASE}\nARG TEST_USER\nARG TEST_SSH_KEY\nRUN true\n",
                Ok(vec![
                    "BASE=below",
                    "TEST_USER=tester",
                    "TEST_SSH_KEY=ssh-ed25519 AAA",
                ]),
            ),
            (
                "lower case, $BASE, a default and the layer's own argument",
                "arg BASE\nfrom $BASE\nARG TEST_USER=nobody OWN=1\n",
                Ok(vec!["BASE=below", "TEST_USER=tester"]),
            ),
            ("no ARG BASE", "FROM ${BASE}\n", Err("ARG BASE")),
            (
                "fixed FROM",
                "ARG BASE\nFROM docker.io/library/archlinux\n",
                Err("FROM ${BASE}"),
            ),
        ];
        for (row, file, want) in rows {
            let got = build_args(file, "below", &settings)
                .map(|args| {
                    args.iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect::<Vec<_>>()
                })
                .map_err(|e| format!("{e:#}"));
            match (want, got) {
                (Ok(want), Ok(got)) => assert_eq!(got, want, "{row}"),
                (Err(frag), Err(msg)) => {
                    assert!(msg.contains(frag), "{row}: error {msg:?} lacks {frag:?}")
                }
                (want, got) => panic!("{row}: want {want:?}, got {got:?}"),
            }
        }
    }
}
