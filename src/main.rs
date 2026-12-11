//! distrohop: switch Linux distros and desktops in a VM, and reset them in seconds.

mod backend;
mod desktop;
mod guest;
mod image;
mod interrupt;
mod libvirt;
mod onevm;
mod paths;
mod runner;
mod scenario;
mod ssh;
mod targets;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use backend::{BaseState, for_target, require_base};
use desktop::{Ready, secs};
use paths::TargetDirs;
use targets::{Catalog, Target};

/// How long a boot may take to reach the desktop.
const DESKTOP_TIMEOUT: Duration = Duration::from_secs(300);

/// The domains a build runs, by suffix to the target's domain, and what they do.
const BUILD_DOMAINS: [(&str, &str); 2] = [("-install", "installing"), ("-firstboot", "first boot")];

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// targets.toml to use instead of the built-in one (recipes/, images/ and scenarios/ next to it)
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
    /// Run a scenario on each target in turn: reset, run, judge, stop
    Test {
        /// A scenario under scenarios/
        scenario: String,
        /// The targets, in order, comma-separated
        #[arg(long, required = true, value_delimiter = ',', value_name = "TARGETS")]
        on: Vec<String>,
        /// A scenario param (repeatable)
        #[arg(long = "param", value_name = "NAME=VALUE")]
        params: Vec<String>,
        /// Leave the last target's VM running
        #[arg(long)]
        keep: bool,
        /// Install the app from this checkout instead of its release, built once before any VM
        /// by the scenario's local-build
        #[arg(long, value_name = "CHECKOUT")]
        local: Option<PathBuf>,
    },
    /// Run a command in the test user's graphical session of a running target
    Session {
        target: String,
        /// The command line, as `ssh` takes one
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// An interactive terminal into a running target, in a private tmux server
    Tty {
        target: String,
        #[command(subcommand)]
        action: TtyAction,
    },
    /// Open a terminal window on a running target's screen, running a command
    Window {
        target: String,
        /// The window's title: letters, digits, '-' and '_'
        #[arg(long, default_value = "distrohop")]
        title: String,
        /// The command line the window runs with `sh -c`
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// A fake microphone in a running target, with no sound card
    Mic {
        target: String,
        #[command(subcommand)]
        action: MicAction,
    },
    /// Press keys together in a running target, by Linux key name (KEY_LEFTCTRL KEY_S)
    Key {
        target: String,
        #[arg(required = true)]
        keys: Vec<String>,
    },
}

#[derive(Subcommand)]
enum TtyAction {
    /// Start it: a shell in the session, as a terminal window there has it
    Start {
        /// Columns x rows
        #[arg(long, default_value = "80x24")]
        size: String,
        /// Save everything it shows, escapes included, to this file
        #[arg(long)]
        log: Option<PathBuf>,
    },
    /// Type text as it is
    Type { text: String },
    /// Press keys by tmux name: Enter, Space, Escape, BSpace, Up, Down, C-c, a letter
    Keys {
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Wait until the screen shows one of the texts; prints the one it found
    Wait {
        /// Give up after this many seconds (exit 1)
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Look at the cursor's line only: a prompt waiting now, not an old one on screen
        #[arg(long)]
        cursor: bool,
        #[arg(required = true)]
        texts: Vec<String>,
    },
    /// Print the screen
    Screen {
        /// With the scrollback
        #[arg(long)]
        all: bool,
    },
    /// Close it
    Stop,
}

#[derive(Subcommand)]
enum MicAction {
    /// Set it up as the default input
    Setup,
    /// Play a WAV file into it, inside the guest
    Play { wav: PathBuf },
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = interrupt::install().and_then(|()| run(cli)) {
        eprintln!("error: {e:#}");
        std::process::exit(if interrupt::interrupted() { 130 } else { 1 });
    }
}

fn run(cli: Cli) -> Result<()> {
    let catalog = Catalog::load(cli.targets.as_deref())?;
    // The commands a scenario drives a running target with.
    let running = |name: &str| -> Result<(&Target, ssh::Ssh)> {
        let t = catalog.get(name)?;
        require_running(t)?;
        Ok((t, for_target(t, &catalog)?.ssh()?))
    };
    match cli.command {
        Cmd::Ls => ls(&catalog),
        Cmd::Build { target } => {
            let b = for_target(catalog.get(&target)?, &catalog)?;
            let _lock = onevm::lock(&format!("distrohop build {target}"))?;
            b.build()
        }
        Cmd::Run { target } => boot(&catalog, catalog.get(&target)?, false, true),
        Cmd::Reset { target } => boot(&catalog, catalog.get(&target)?, true, true),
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
        Cmd::Test {
            scenario,
            on,
            params,
            keep,
            local,
        } => {
            let args = runner::TestArgs {
                scenario: &scenario,
                on: &on,
                params: &params,
                keep,
                targets_file: cli.targets.as_deref(),
                local: local.as_deref(),
            };
            if !runner::test(&catalog, &args)? {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Session { target, command } => {
            let (t, ssh) = running(&target)?;
            Err(guest::session(t, &ssh, &command))
        }
        Cmd::Tty { target, action } => tty(&catalog, &target, action),
        Cmd::Window {
            target,
            title,
            command,
        } => {
            let (t, ssh) = running(&target)?;
            guest::window(t, &ssh, &title, &command.join(" "))
        }
        Cmd::Mic { target, action } => {
            let (_, ssh) = running(&target)?;
            match action {
                MicAction::Setup => guest::mic_setup(&ssh),
                MicAction::Play { wav } => guest::mic_play(&ssh, &wav),
            }
        }
        Cmd::Key { target, keys } => {
            let (t, _) = running(&target)?;
            guest::key(t, &keys)
        }
    }
}

fn tty(catalog: &Catalog, target: &str, action: TtyAction) -> Result<()> {
    let t = catalog.get(target)?;
    let tty = guest::Tty::new(t);
    match action {
        TtyAction::Start { size, log } => {
            require_running(t)?;
            let (cols, rows) = size
                .split_once('x')
                .and_then(|(c, r)| Some((c.parse().ok()?, r.parse().ok()?)))
                .filter(|&(c, r): &(u16, u16)| c >= 20 && r >= 5)
                .with_context(|| format!("--size takes COLSxROWS, like 80x24, not {size:?}"))?;
            tty.start(
                t,
                &for_target(t, catalog)?.ssh()?,
                cols,
                rows,
                log.as_deref(),
            )
        }
        TtyAction::Type { text } => tty.type_text(&text),
        TtyAction::Keys { keys } => tty.keys(&keys),
        TtyAction::Wait {
            timeout,
            cursor,
            texts,
        } => match tty.wait(&texts, cursor, Duration::from_secs(timeout))? {
            Some(i) => {
                println!("{}", texts[i]);
                Ok(())
            }
            None => bail!(
                "none of {} on {}'s terminal after {timeout} s",
                texts
                    .iter()
                    .map(|t| format!("{t:?}"))
                    .collect::<Vec<_>>()
                    .join(", "),
                t.name
            ),
        },
        TtyAction::Screen { all } => {
            print!("{}", tty.screen(all)?);
            Ok(())
        }
        TtyAction::Stop => {
            if !tty.stop()? {
                println!("{} has no terminal running", t.name);
            }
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
    for (suffix, what) in BUILD_DOMAINS {
        if libvirt::is_running(&format!("{domain}{suffix}"))? {
            return Ok(format!("building ({what})"));
        }
    }
    Ok(libvirt::state(&domain)?.unwrap_or_else(|| "-".to_string()))
}

/// `run` (keep the last run's disk) and `reset` (fresh). `keep_console`: a reset of
/// a domain running with `view`'s console keeps it; `test` always boots headless.
fn boot(catalog: &Catalog, t: &Target, fresh: bool, keep_console: bool) -> Result<()> {
    let domain = t.domain();
    let b = for_target(t, catalog)?;
    require_base(t, b.as_ref())?;
    let dirs = TargetDirs::new(&t.name)?;
    if !fresh && libvirt::is_running(&domain)? {
        println!("{} is already running", t.name);
        let ready = desktop::wait_ready(t, &b.ssh()?, Instant::now(), &dirs.run, DESKTOP_TIMEOUT)?;
        println!("{}: desktop up ({})", t.name, ready.detail);
        return Ok(());
    }
    let _lock = onevm::lock(&format!(
        "distrohop {} {}",
        if fresh { "reset" } else { "run" },
        t.name
    ))?;
    onevm::ensure_alone(std::slice::from_ref(&domain))?;
    // The console marker counts while its domain runs: a guest that shut itself
    // down after `view` boots headless again.
    let marker = dirs.console_marker();
    let console = keep_console && marker.exists() && libvirt::is_running(&domain)?;
    if !console {
        let _ = fs::remove_file(&marker);
    }
    let ssh = b.ssh()?;
    let t0 = Instant::now();
    let booted = b.boot(fresh, console)?;
    let ready = match after_start(t, &ssh, booted.started, &dirs, console) {
        Err(e) if interrupt::interrupted() => {
            let _ = libvirt::destroy(&domain);
            return Err(e.context(format!("{domain} was stopped")));
        }
        r => r?,
    };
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
        let before = stopped;
        if guest::Tty::new(t).stop().unwrap_or(false) {
            println!("{}: closed its terminal", t.name);
        }
        // A build's VM, left by a build that was killed: it holds no state to keep.
        for (suffix, _) in BUILD_DOMAINS {
            let build = format!("{}{suffix}", t.domain());
            if libvirt::is_running(&build)? {
                libvirt::destroy(&build)?;
                println!("{}: stopped its build VM {build}", t.name);
                stopped += 1;
            }
            if libvirt::defined(&build)? {
                libvirt::undefine(&build)?;
            }
        }
        if for_target(t, catalog)?.stop_build()? {
            println!("{}: stopped its install VM (bcvk)", t.name);
            stopped += 1;
        }
        let running = libvirt::is_running(&t.domain())?;
        if running {
            let t0 = Instant::now();
            for_target(t, catalog)?.stop()?;
            println!("{}: stopped in {}", t.name, secs(t0.elapsed()));
            stopped += 1;
        }
        // A passt whose domain never started (its start was killed in between).
        for suffix in std::iter::once("").chain(BUILD_DOMAINS.map(|(s, _)| s)) {
            let domain = format!("{}{suffix}", t.domain());
            if libvirt::stop_passt(&domain)? {
                println!("{}: stopped a leftover passt of {domain}", t.name);
                stopped += 1;
            }
        }
        if !running && name.is_some() && stopped == before {
            println!("{} is not running", t.name);
        }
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
        let b = for_target(t, catalog)?;
        require_base(t, b.as_ref())?;
        let _lock = onevm::lock(&format!("distrohop view {}", t.name))?;
        onevm::ensure_alone(&[])?;
        let ssh = b.ssh()?;
        let booted = b.boot(false, true)?;
        let ready = match after_start(t, &ssh, booted.started, &dirs, true) {
            Err(e) if interrupt::interrupted() => {
                let _ = libvirt::destroy(&domain);
                return Err(e.context(format!("{domain} was stopped")));
            }
            r => r?,
        };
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
