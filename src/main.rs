//! distrohop: switch Linux distros and desktops in a VM, and reset them in seconds.

mod backend;
mod composition;
mod config;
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
mod tools;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use backend::{BaseState, for_target, require_base};
use config::{Config, Settings, Use};
use desktop::{Ready, secs};
use paths::TargetDirs;
use targets::{Catalog, Instance, Target};

/// How long a boot may take to reach the desktop.
const DESKTOP_TIMEOUT: Duration = Duration::from_secs(300);

/// The domains a build runs, by suffix to the target's domain, and what they do.
const BUILD_DOMAINS: [(&str, &str); 2] = [("-install", "installing"), ("-firstboot", "first boot")];

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// A targets.toml to add to the built-in targets; it and the desktops/, recipes/ and
    /// images/ next to it win over built-in ones of the same name
    #[arg(long, global = true, env = "DISTROHOP_TARGETS", value_name = "FILE")]
    targets: Option<PathBuf>,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List targets, their verification status, bases and VMs, and why some pairs are unavailable
    Ls,
    /// Build a target's base
    Build { target: String },
    /// Boot a target and wait for its desktop; keeps the disk of its last run
    Run {
        target: String,
        #[command(flatten)]
        set: SetArgs,
    },
    /// Throw away a target's last run, boot it fresh and wait for its desktop
    Reset {
        target: String,
        #[command(flatten)]
        set: SetArgs,
    },
    /// Shut a target down cleanly (its own VM and its test VM); with no target, every
    /// running one
    Stop { target: Option<String> },
    /// Open a target's display (SPICE on 127.0.0.1) in the `viewer` setting's program,
    /// booting it first when it is not running
    View {
        target: String,
        /// Print the running VM's display address (spice://127.0.0.1:PORT); opens nothing
        /// and never boots
        #[arg(long)]
        uri: bool,
        #[command(flatten)]
        set: SetArgs,
    },
    /// Print the settings a target's VM gets and where each comes from
    #[command(long_about = config::REFERENCE)]
    Config {
        /// With a target, its own values ([target.NAME.*]) too
        target: Option<String>,
        #[command(flatten)]
        set: SetArgs,
    },
    /// Run a scenario on each target in turn, on a test VM of its own: reset, run, judge, stop
    Test {
        /// The scenario: a path to its directory when it holds a '/', else NAME in the nearest
        /// .distrohop/scenarios/ from the working directory up, else the built-in NAME
        ///
        /// An app's repo keeps its scenarios in .distrohop/scenarios/<name>/; the built-in
        /// `example` is a start for one.
        scenario: String,
        /// The targets, in order, comma-separated
        #[arg(long, required = true, value_delimiter = ',', value_name = "TARGETS")]
        on: Vec<String>,
        /// A scenario param (repeatable)
        #[arg(long = "param", value_name = "NAME=VALUE")]
        params: Vec<String>,
        /// Save a shareable report.md alongside the run's summary.txt
        #[arg(long, value_name = "FORMAT", value_parser = ["markdown"])]
        report: Option<String>,
        /// Leave the last target's VM running
        #[arg(long)]
        keep: bool,
        /// Install the app from this checkout instead of its release, built once before any VM
        /// by the scenario's local-build
        #[arg(long, value_name = "CHECKOUT")]
        local: Option<PathBuf>,
        /// Stop a listed target's own VM when it is running, and under test.overlay =
        /// "shared" reset its disk (else the test refuses)
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        set: SetArgs,
    },
    /// ssh into a running target as its guest user, or run a command there
    Ssh {
        target: String,
        /// Command to run instead of a login shell
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Save a screenshot of a running target as PNG
    Shot { target: String, file: PathBuf },
    /// Run a command in the guest user's graphical session of a running target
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
    /// A fake microphone in a running target, the default input whether or not it has a sound card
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

#[derive(clap::Args)]
struct SetArgs {
    /// A setting for this command only (repeatable); keys in `distrohop config --help`
    #[arg(long = "set", value_name = "SECTION.KEY=VALUE")]
    set: Vec<String>,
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
    let load = |sets: &[String]| Config::load(&catalog.names(), sets);
    // The commands a scenario drives a running target with.
    let running = |name: &str| -> Result<(Target, ssh::Ssh)> {
        let t = running_vm(&catalog, name)?;
        require_running(&t)?;
        let ssh = for_target(&t, &catalog)?.ssh()?;
        Ok((t, ssh))
    };
    match cli.command {
        Cmd::Ls => ls(&catalog),
        Cmd::Build { target } => {
            let t = catalog.get(&target)?;
            let b = for_target(t, &catalog)?;
            let config = load(&[])?;
            let tools = config.tool_paths().find()?;
            let q = config.queue(Use::current(Use::Interactive));
            let mine = BUILD_DOMAINS.map(|(suffix, _)| format!("{}{suffix}", t.main_domain()));
            let what = format!("distrohop build {target}");
            let _slot = onevm::claim(&what, &mine, &[], &[], libvirt::BUILD_SIZE.memory_mib, &q)?;
            b.build(&tools)
        }
        Cmd::Run { target, set } => {
            let (t, s) = booted_vm(&catalog, &load(&set.set)?, &target)?;
            boot(&catalog, &t, false, &s, &set.set)
        }
        Cmd::Reset { target, set } => {
            let (t, s) = booted_vm(&catalog, &load(&set.set)?, &target)?;
            boot(&catalog, &t, true, &s, &set.set)
        }
        Cmd::Stop { target } => stop(&catalog, target.as_deref()),
        Cmd::View { target, uri, set } => view(&catalog, &load(&set.set)?, &target, uri, &set.set),
        Cmd::Config { target, set } => {
            let c = load(&set.set)?;
            if let Some(t) = &target {
                catalog.get(t)?;
            }
            print!("{}", c.report(target.as_deref()));
            Ok(())
        }
        Cmd::Ssh { target, command } => {
            let t = running_vm(&catalog, &target)?;
            require_running(&t)?;
            Err(for_target(&t, &catalog)?.ssh()?.exec(&command))
        }
        Cmd::Shot { target, file } => {
            let t = running_vm(&catalog, &target)?;
            require_running(&t)?;
            let dirs = TargetDirs::of(&t)?;
            fs::create_dir_all(&dirs.run)?;
            image::shot(&t.domain(), &dirs.run.join("shot.img"), &file)?;
            println!("{}", file.display());
            Ok(())
        }
        Cmd::Test {
            scenario,
            on,
            params,
            report,
            keep,
            local,
            force,
            set,
        } => {
            let here = std::env::current_dir().ok();
            let found = scenario::find(&scenario, here.as_deref())?;
            let config = load(&set.set)?;
            let args = runner::TestArgs {
                scenario: &found,
                on: &on,
                params: &params,
                markdown: report.is_some(),
                keep,
                targets_file: cli.targets.as_deref(),
                local: local.as_deref(),
                force,
                config: &config,
                sets: &set.set,
            };
            if !runner::test(&catalog, &args)? {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Session { target, command } => {
            let (t, ssh) = running(&target)?;
            Err(guest::session(&t, &ssh, &command))
        }
        Cmd::Tty { target, action } => tty(&catalog, &target, action),
        Cmd::Window {
            target,
            title,
            command,
        } => {
            let (t, ssh) = running(&target)?;
            guest::window(&t, &ssh, &title, &command.join(" "))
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
            guest::key(&t, &keys)
        }
    }
}

/// Under `distrohop test`: the test's VM of `t`, its own unless test.overlay = "shared".
fn test_vm(t: &Target, s: &Settings) -> Target {
    t.as_instance(if s.own_overlay {
        Instance::Test
    } else {
        Instance::Main
    })
}

/// The VM `run`, `reset` and `view` boot, and its settings: the target's own, for
/// interactive use; under `distrohop test` the test's, for test use.
fn booted_vm(catalog: &Catalog, config: &Config, name: &str) -> Result<(Target, Settings)> {
    let t = catalog.get(name)?;
    match Use::current(Use::Interactive) {
        Use::Interactive => Ok((t.clone(), config.settings(&t.name, Use::Interactive))),
        Use::Test => {
            let s = config.settings(&t.name, Use::Test);
            Ok((test_vm(t, &s), s))
        }
    }
}

/// The VM of `name` a command drives: under `distrohop test` the test's; otherwise
/// the one running (the target's own, or the test VM `test --keep` left), else the
/// target's own.
fn running_vm(catalog: &Catalog, name: &str) -> Result<Target> {
    let t = catalog.get(name)?;
    if Use::current(Use::Interactive) == Use::Test {
        let config = Config::load(&catalog.names(), &[])?;
        return Ok(test_vm(t, &config.settings(&t.name, Use::Test)));
    }
    for i in [Instance::Main, Instance::Test] {
        let vm = t.as_instance(i);
        if libvirt::is_running(&vm.domain())? {
            return Ok(vm);
        }
    }
    Ok(t.clone())
}

fn tty(catalog: &Catalog, target: &str, action: TtyAction) -> Result<()> {
    let t = &running_vm(catalog, target)?;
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
            "{} is not running; start it with `distrohop run {}`",
            t.label(),
            t.name
        );
    }
    Ok(())
}

fn ls(catalog: &Catalog) -> Result<()> {
    // Listing all combinations should not launch several virsh processes for
    // every pair, especially when most of them have never been built.
    let running = libvirt::running()?;
    let domains = libvirt::domains()?;
    let mut rows = vec![[
        "TARGET".to_string(),
        "SYSTEM".to_string(),
        "BACKEND".to_string(),
        "SSH".to_string(),
        "STATUS".to_string(),
        "BASE".to_string(),
        "VM".to_string(),
    ]];
    for t in &catalog.targets {
        let desktop = match &t.desktop_version {
            Some(v) => format!("{} {v}", t.desktop.name),
            None => t.desktop.name.clone(),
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
            if catalog.tested(t) {
                "verified"
            } else {
                "available"
            }
            .to_string(),
            base,
            vm_state(t, &running, &domains)?,
        ]);
    }
    let widths: Vec<usize> = (0..7)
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
    if !catalog.unavailable.is_empty() {
        println!("\nUnavailable");
        for (name, reason) in &catalog.unavailable {
            println!("{name}  {reason}");
        }
    }
    Ok(())
}

fn vm_state(t: &Target, running: &[String], domains: &[String]) -> Result<String> {
    let domain = t.main_domain();
    for (suffix, what) in BUILD_DOMAINS {
        if running.contains(&format!("{domain}{suffix}")) {
            return Ok(format!("building ({what})"));
        }
    }
    if running.contains(&t.as_instance(Instance::Test).domain()) {
        return Ok("test VM running".to_string());
    }
    if domains.contains(&domain) {
        return Ok(libvirt::run(&["domstate", &domain])?.trim().to_string());
    }
    Ok("-".to_string())
}

/// Tells that the command's `--set` values miss the VM `t`, which already runs.
fn sets_wait(t: &Target, sets: &[String]) {
    if !sets.is_empty() {
        eprintln!(
            "{} is already running: sound, clipboard, usb_redirect, memory and cpus from --set \
             apply at its next boot",
            t.label()
        );
    }
}

/// `run` (keep the last run's disk) and `reset` (fresh) of the VM `t`, set up as `s`
/// (with the command's `sets`).
fn boot(catalog: &Catalog, t: &Target, fresh: bool, s: &Settings, sets: &[String]) -> Result<()> {
    let domain = t.domain();
    let b = for_target(t, catalog)?;
    require_base(t, b.as_ref())?;
    let dirs = TargetDirs::of(t)?;
    if !fresh && libvirt::is_running(&domain)? {
        println!("{} is already running", t.label());
        sets_wait(t, sets);
        let ready = desktop::wait_ready(
            t,
            &b.ssh()?,
            Instant::now(),
            &dirs.run,
            DESKTOP_TIMEOUT,
            s.desktop_tweaks,
        )?;
        println!("{}: desktop up ({})", t.label(), ready.detail);
        return Ok(());
    }
    s.fits(&config::Host::read()?)?;
    let tools = s.tool_paths.find()?;
    // A target's own VM and its test VM forward the same ssh port.
    let sibling = t.as_instance(match t.instance {
        Instance::Main => Instance::Test,
        Instance::Test => Instance::Main,
    });
    let _slot = onevm::claim(
        &format!(
            "distrohop {} {}",
            if fresh { "reset" } else { "run" },
            t.label()
        ),
        std::slice::from_ref(&domain),
        &[],
        &[sibling.domain()],
        s.memory_mib,
        &s.queue,
    )?;
    // Memory a VM that ran until now gave back counts as free.
    s.check_host()?;
    let ssh = b.ssh()?;
    let t0 = Instant::now();
    let booted = b.boot(fresh, s.spice(), s.size(), &tools)?;
    let ready = match after_start(t, &ssh, booted.started, &dirs, s) {
        Err(e) if interrupt::interrupted() => {
            let _ = libvirt::destroy(&domain);
            return Err(e.context(format!("{domain} was stopped")));
        }
        r => r?,
    };
    match booted.reset_took {
        Some(reset) => println!(
            "{}: reset in {}, desktop up {} after the reset command ({})",
            t.label(),
            secs(reset),
            secs(booted.started.duration_since(t0) + ready.up()),
            ready.describe()
        ),
        None => println!(
            "{}: desktop up {} after VM start ({})",
            t.label(),
            secs(ready.up()),
            ready.describe()
        ),
    }
    Ok(())
}

/// Checks the running domain against the safety rules and its settings `s`, then waits
/// for the desktop.
fn after_start(
    t: &Target,
    ssh: &ssh::Ssh,
    started: Instant,
    dirs: &TargetDirs,
    s: &Settings,
) -> Result<Ready> {
    let domain = t.domain();
    if let Err(e) = libvirt::check_domain(&libvirt::dumpxml(&domain)?, true, s.size()) {
        let _ = libvirt::destroy(&domain);
        return Err(e.context(format!("{domain} was stopped")));
    }
    fs::create_dir_all(&dirs.run)?;
    desktop::wait_ready(
        t,
        ssh,
        started,
        &dirs.run,
        DESKTOP_TIMEOUT,
        s.desktop_tweaks,
    )
}

fn stop(catalog: &Catalog, name: Option<&str>) -> Result<()> {
    let chosen: Vec<&Target> = match name {
        Some(n) => vec![catalog.get(n)?],
        None => catalog.targets.iter().collect(),
    };
    let mut stopped = 0;
    for t in chosen {
        let before = stopped;
        // Under a test, its own VM only; else the target's own VM and its test VM.
        let vms = match name {
            Some(n) if Use::current(Use::Interactive) == Use::Test => {
                vec![running_vm(catalog, n)?]
            }
            _ => vec![t.clone(), t.as_instance(Instance::Test)],
        };
        for vm in &vms {
            if guest::Tty::new(vm).stop().unwrap_or(false) {
                println!("{}: closed its terminal", vm.label());
            }
        }
        // A build's VM, left by a build that was killed: it holds no state to keep.
        for (suffix, _) in BUILD_DOMAINS {
            let build = format!("{}{suffix}", t.main_domain());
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
        let mut running = false;
        for vm in &vms {
            if stop_vm(catalog, vm)? {
                running = true;
                stopped += 1;
            }
        }
        // A passt whose domain never started (its start was killed in between).
        let domains = vms
            .iter()
            .map(|vm| vm.domain())
            .chain(BUILD_DOMAINS.map(|(s, _)| format!("{}{s}", t.main_domain())));
        for domain in domains {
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

/// Shuts the VM `vm` down when it runs; `true` when it did.
fn stop_vm(catalog: &Catalog, vm: &Target) -> Result<bool> {
    if !libvirt::is_running(&vm.domain())? {
        return Ok(false);
    }
    let t0 = Instant::now();
    for_target(vm, catalog)?.stop()?;
    println!("{}: stopped in {}", vm.label(), secs(t0.elapsed()));
    Ok(true)
}

/// Opens the display of `name`'s running VM (booted first as `run` boots it), or with
/// `uri_only` prints its address and never boots.
fn view(
    catalog: &Catalog,
    config: &Config,
    name: &str,
    uri_only: bool,
    sets: &[String],
) -> Result<()> {
    let mut t = running_vm(catalog, name)?;
    let domain = t.domain();
    if libvirt::is_running(&domain)? {
        if !libvirt::dumpxml(&domain)?.contains("<graphics") {
            bail!(
                "{} is running without a display (an older distrohop started it); \
                 `distrohop stop {1}`, then `distrohop view {1}` (the run's disk is kept)",
                t.label(),
                t.name
            );
        }
        sets_wait(&t, sets);
    } else if uri_only {
        require_running(&t)?;
    } else {
        let (vm, s) = booted_vm(catalog, config, name)?;
        boot(catalog, &vm, false, &s, sets)?;
        t = vm;
    }
    let domain = t.domain();
    let uri = libvirt::display(&domain)?;
    if uri_only {
        println!("{uri}");
        return Ok(());
    }
    let viewer = config.settings(&t.name, Use::Interactive).viewer;
    let status = match viewer.as_str() {
        "remote-viewer" => Command::new("remote-viewer").arg(&uri).status(),
        _ => Command::new("virt-manager")
            .args(["-c", libvirt::URI, "--show-domain-console", &domain])
            .status(),
    }
    .with_context(|| format!("running {viewer} (is it installed?)"))?;
    if !status.success() {
        bail!("{viewer} failed");
    }
    Ok(())
}
