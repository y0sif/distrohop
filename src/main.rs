//! distrohop: switch Linux distros and desktops in a VM, and reset them in seconds.

mod backend;
mod desktop;
mod image;
mod libvirt;
mod paths;
mod ssh;
mod targets;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use backend::{BaseState, for_target};
use desktop::{Ready, secs};
use paths::TargetDirs;
use targets::{Catalog, Target};

/// How long a boot may take to reach the desktop.
const DESKTOP_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// targets.toml to use instead of the built-in one (its recipes/ next to it)
    #[arg(long, global = true, env = "DISTROHOP_TARGETS", value_name = "FILE")]
    targets: Option<PathBuf>,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List the targets, their bases and VMs
    Ls,
    /// Build a target's base (minutes for a bootc target, about an hour for a disk one)
    Build { target: String },
    /// Boot a target and wait for its desktop; keeps the disk of its last run
    Run { target: String },
    /// Throw away a target's last run, boot it fresh and wait for its desktop
    Reset { target: String },
    /// Shut a target down cleanly; with no target, every running one
    Stop { target: Option<String> },
    /// Boot a target with a console and open it in virt-manager; the console
    /// stays on across resets until `stop`
    View { target: String },
    /// ssh into a running target as its test user, or run a command there
    Ssh {
        target: String,
        /// Command to run instead of a login shell
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Save a screenshot of a running target as PNG
    Shot { target: String, file: PathBuf },
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    let catalog = Catalog::load(cli.targets.as_deref())?;
    match cli.command {
        Cmd::Ls => ls(&catalog),
        Cmd::Build { target } => for_target(catalog.get(&target)?, &catalog)?.build(),
        Cmd::Run { target } => boot(&catalog, catalog.get(&target)?, false),
        Cmd::Reset { target } => boot(&catalog, catalog.get(&target)?, true),
        Cmd::Stop { target } => stop(&catalog, target.as_deref()),
        Cmd::View { target } => view(&catalog, catalog.get(&target)?),
        Cmd::Ssh { target, command } => {
            let t = catalog.get(&target)?;
            require_running(t)?;
            Err(for_target(t, &catalog)?.ssh()?.exec(&command))
        }
        Cmd::Shot { target, file } => {
            let t = catalog.get(&target)?;
            require_running(t)?;
            let dirs = TargetDirs::new(&t.name)?;
            fs::create_dir_all(&dirs.run)?;
            image::shot(&t.domain(), &dirs.run.join("shot.img"), &file)?;
            println!("{}", file.display());
            Ok(())
        }
    }
}

fn require_running(t: &Target) -> Result<()> {
    if !libvirt::is_running(&t.domain())? {
        bail!(
            "{0} is not running; start it with `distrohop run {0}`",
            t.name
        );
    }
    Ok(())
}

fn ls(catalog: &Catalog) -> Result<()> {
    let mut rows = vec![[
        "TARGET".to_string(),
        "SYSTEM".to_string(),
        "BACKEND".to_string(),
        "SSH".to_string(),
        "BASE".to_string(),
        "VM".to_string(),
    ]];
    for t in &catalog.targets {
        let desktop = match &t.desktop_version {
            Some(v) => format!("{} {v}", t.desktop),
            None => t.desktop.clone(),
        };
        let base = match for_target(t, catalog).and_then(|b| b.base_state()) {
            Ok(BaseState::Missing) => "not built".to_string(),
            Ok(BaseState::Partial) => "build unfinished".to_string(),
            Ok(BaseState::Sealed { bytes }) => {
                format!("built, {}", backend::human_bytes(bytes))
            }
            Err(e) => format!("n/a ({e:#})"),
        };
        rows.push([
            t.name.clone(),
            format!("{} {}, {desktop}, {}", t.distro, t.version, t.session),
            t.backend.kind().to_string(),
            t.ssh_port.to_string(),
            base,
            vm_state(t)?,
        ]);
    }
    let widths: Vec<usize> = (0..6)
        .map(|c| rows.iter().map(|r| r[c].len()).max().unwrap_or(0))
        .collect();
    for row in rows {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell:w$}"))
            .collect();
        println!("{}", line.join("  ").trim_end());
    }
    Ok(())
}

fn vm_state(t: &Target) -> Result<String> {
    let domain = t.domain();
    for (suffix, what) in [("-install", "installing"), ("-firstboot", "first boot")] {
        if libvirt::is_running(&format!("{domain}{suffix}"))? {
            return Ok(format!("building ({what})"));
        }
    }
    Ok(libvirt::state(&domain)?.unwrap_or_else(|| "-".to_string()))
}

/// `run` (keep the last run's disk) and `reset` (fresh).
fn boot(catalog: &Catalog, t: &Target, fresh: bool) -> Result<()> {
    let domain = t.domain();
    let b = for_target(t, catalog)?;
    let dirs = TargetDirs::new(&t.name)?;
    if !fresh && libvirt::is_running(&domain)? {
        println!("{} is already running", t.name);
        let ready = desktop::wait_ready(t, &b.ssh()?, Instant::now(), &dirs.run, DESKTOP_TIMEOUT)?;
        println!("{}: desktop up ({})", t.name, ready.detail);
        return Ok(());
    }
    libvirt::ensure_alone(fresh.then_some(domain.as_str()))?;
    let console = dirs.console_marker().exists();
    let ssh = b.ssh()?;
    let t0 = Instant::now();
    let booted = b.boot(fresh, console)?;
    let ready = after_start(t, &ssh, booted.started, &dirs, console)?;
    match booted.reset_took {
        Some(reset) => println!(
            "{}: reset in {}, desktop up {} after the reset command ({})",
            t.name,
            secs(reset),
            secs(booted.started.duration_since(t0) + ready.up()),
            ready.describe()
        ),
        None => println!(
            "{}: desktop up {} after VM start ({})",
            t.name,
            secs(ready.up()),
            ready.describe()
        ),
    }
    if console {
        println!("console on: `distrohop view {}` opens it", t.name);
    }
    Ok(())
}

/// Checks the running domain against the safety rules, then waits for the desktop.
fn after_start(
    t: &Target,
    ssh: &ssh::Ssh,
    started: Instant,
    dirs: &TargetDirs,
    console: bool,
) -> Result<Ready> {
    let domain = t.domain();
    if let Err(e) = libvirt::check_domain(&libvirt::dumpxml(&domain)?, console) {
        let _ = libvirt::destroy(&domain);
        return Err(e.context(format!("{domain} was stopped")));
    }
    fs::create_dir_all(&dirs.run)?;
    desktop::wait_ready(t, ssh, started, &dirs.run, DESKTOP_TIMEOUT)
}

fn stop(catalog: &Catalog, name: Option<&str>) -> Result<()> {
    let chosen: Vec<&Target> = match name {
        Some(n) => vec![catalog.get(n)?],
        None => catalog.targets.iter().collect(),
    };
    let mut stopped = 0;
    for t in chosen {
        let dirs = TargetDirs::new(&t.name)?;
        let _ = fs::remove_file(dirs.console_marker());
        if !libvirt::is_running(&t.domain())? {
            if name.is_some() {
                println!("{} is not running", t.name);
            }
            continue;
        }
        let t0 = Instant::now();
        for_target(t, catalog)?.stop()?;
        println!("{}: stopped in {}", t.name, secs(t0.elapsed()));
        stopped += 1;
    }
    if name.is_none() && stopped == 0 {
        println!("no target is running");
    }
    Ok(())
}

fn view(catalog: &Catalog, t: &Target) -> Result<()> {
    let domain = t.domain();
    let dirs = TargetDirs::new(&t.name)?;
    if libvirt::is_running(&domain)? {
        if !libvirt::dumpxml(&domain)?.contains("<graphics") {
            bail!(
                "{0} is running without a console; `distrohop stop {0}`, then `distrohop view {0}` \
                 (the run's disk is kept)",
                t.name
            );
        }
    } else {
        libvirt::ensure_alone(None)?;
        let b = for_target(t, catalog)?;
        let ssh = b.ssh()?;
        let booted = b.boot(false, true)?;
        let ready = after_start(t, &ssh, booted.started, &dirs, true)?;
        println!(
            "{}: desktop up {} after VM start ({})",
            t.name,
            secs(ready.up()),
            ready.describe()
        );
    }
    fs::create_dir_all(&dirs.run)?;
    fs::write(dirs.console_marker(), "")?;
    let status = Command::new("virt-manager")
        .args(["-c", libvirt::URI, "--show-domain-console", &domain])
        .status()
        .context("running virt-manager (is it installed?)")?;
    if !status.success() {
        bail!("virt-manager failed");
    }
    Ok(())
}
