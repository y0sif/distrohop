//! Scenarios: what `distrohop test` runs on each target, and how a run is judged.
//!
//! A scenario is a directory of files, built in or in an app's `.distrohop/scenarios/` ([`find`]):
//! - `run`, a host-side executable. It drives the booted guest with distrohop's own
//!   subcommands (`ssh`, `session`, `tty`, `window`, `mic`, `key`, `shot`, and `stop`
//!   then `run` to restart it on the same disk),
//!   exits 0 for PASS and anything else for FAIL, and prints its reason as the last
//!   line of its stdout.
//! - `params`, optional: the params it takes, one per line: name, default, the
//!   allowed values when it has a fixed set (`auto|uinput`), what it does.
//!   `--param name=value` sets one; a name not listed, or a value not allowed, is
//!   refused before any VM starts.
//! - `local-build`, optional: a host-side executable (a `#!` script) that builds the
//!   app from a checkout. Only a scenario with one takes `--local`; on another,
//!   `--local` is refused before any VM starts.
//! - `scenario.toml`, optional ([`Asks`]): `run_limit` and `local_build_limit`, the minutes
//!   `run` may take on each target and `local-build` may take (60 each). `host_input = "fail"`
//!   fails a run when the host's input devices changed while it ran (for a guest that makes
//!   input devices); by default ("warn") the verdict stands and its reason names the change.
//! - the data files it uses, next to `run` (a subdirectory is refused).
//!
//! The runner copies the directory into the run's artifacts and runs `run` from the
//! target's artifacts directory, its stdin empty, its output saved in
//! `scenario.log`, with this environment:
//! `DISTROHOP` (this binary), `DISTROHOP_TARGETS` (when `--targets` was given),
//! `DISTROHOP_TARGET`, `DISTROHOP_DISTRO`, `DISTROHOP_VERSION`, `DISTROHOP_DESKTOP`,
//! `DISTROHOP_SESSION`, `DISTROHOP_USER`, `DISTROHOP_PASSWORD`,
//! `DISTROHOP_ARTIFACTS` (where its evidence goes: the target's directory in the
//! run's), `DISTROHOP_CACHE` (a host cache kept across runs, by scenario name: an app's
//! names start with the app's),
//! `DISTROHOP_PARAM_<NAME>` for every param, given or default (name upper-cased, `-`
//! as `_`), and with `--local`, `DISTROHOP_LOCAL` (the checkout, an absolute path:
//! [`local_var`]) and `DISTROHOP_LOCAL_BUILD` (the build: `local/` in the run's
//! directory). `DISTROHOP_TEST` (the scenario's name) and `DISTROHOP_SET` (the test's
//! `--set` values) make its own distrohop calls test use, on the test's VM
//! ([`crate::config`]). Nothing in it reaches the user's desktop: no X or Wayland display,
//! sound server, session bus or tmux ([`isolate`]), so rootless podman needs
//! `--cgroup-manager=cgroupfs`. It runs in its own process
//! group, stopped as a whole when it ends, times out or the test is interrupted.
//!
//! With `--local`, the runner runs `local-build` once, before the first target and
//! with no VM up, in the same way and environment as `run` but without the target's
//! variables and with its own limit, from `DISTROHOP_LOCAL_BUILD` (new and empty),
//! its output saved in `local-build.log` in the run's directory. It builds
//! `DISTROHOP_LOCAL` into `DISTROHOP_LOCAL_BUILD`, the build's own log in `build.log`
//! there, and exits 0 when it built; its last non-empty stdout line says what it
//! built or why it could not. When it fails, the end of `build.log` is printed, no
//! VM starts and every target fails with its reason. `run` then installs from
//! `DISTROHOP_LOCAL_BUILD` only.

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::interrupt;
use crate::targets::is_id;

/// Scenario files built into the binary: `scenarios/<name>/<file>`, any bytes.
const EMBEDDED_SCENARIOS: &[(&str, &[u8])] = &[
    (
        "scenarios/example/run",
        include_bytes!("../scenarios/example/run"),
    ),
    (
        "scenarios/example/params",
        include_bytes!("../scenarios/example/params"),
    ),
    (
        "scenarios/example/scenario.toml",
        include_bytes!("../scenarios/example/scenario.toml"),
    ),
    (
        "scenarios/whisrs-dictation/run",
        include_bytes!("../scenarios/whisrs-dictation/run"),
    ),
    (
        "scenarios/whisrs-dictation/params",
        include_bytes!("../scenarios/whisrs-dictation/params"),
    ),
    (
        "scenarios/whisrs-dictation/scenario.toml",
        include_bytes!("../scenarios/whisrs-dictation/scenario.toml"),
    ),
    (
        "scenarios/whisrs-dictation/verdict",
        include_bytes!("../scenarios/whisrs-dictation/verdict"),
    ),
    (
        "scenarios/whisrs-dictation/speech.wav",
        include_bytes!("../scenarios/whisrs-dictation/speech.wav"),
    ),
    (
        "scenarios/whisrs-dictation/local-build",
        include_bytes!("../scenarios/whisrs-dictation/local-build"),
    ),
    (
        "scenarios/whisrs-dictation/builder.Containerfile",
        include_bytes!("../scenarios/whisrs-dictation/builder.Containerfile"),
    ),
    (
        "scenarios/whisrs-dictation/local-curl",
        include_bytes!("../scenarios/whisrs-dictation/local-curl"),
    ),
];

/// Where an app's repo keeps its scenarios, one directory each.
const APP_DIR: &str = ".distrohop/scenarios";

/// The scenario `distrohop test` runs, and where [`find`] found it.
#[derive(Debug)]
pub struct Found {
    pub name: String,
    /// The directory it was read from; `None`: built in.
    pub from: Option<PathBuf>,
    /// It has a built-in scenario's name, and runs instead of that one.
    pub shadows_builtin: bool,
    /// Its files, by file name, sorted.
    pub files: Vec<(String, Vec<u8>)>,
}

impl Found {
    /// Where it came from, as the test's header says.
    pub fn source(&self) -> String {
        match (&self.from, self.shadows_builtin) {
            (None, _) => "built in".to_string(),
            (Some(dir), false) => dir.display().to_string(),
            (Some(dir), true) => format!("{}, over the built-in one", dir.display()),
        }
    }
}

/// The scenario `distrohop test SCENARIO` runs from the directory `start` (`None`: the
/// working directory is gone, so no app folder), or why there is none, in one line,
/// before any VM starts. The first of:
/// 1. SCENARIO holds a `/`: the directory it names, relative to `start` or absolute; its
///    name is the directory's (resolved through symlinks).
/// 2. `<name>/` in the nearest `.distrohop/scenarios/` of `start` or a parent: the app's.
///    An outer one is not read. When another user owns it or its `.distrohop/`, it is
///    refused, as git refuses a repo another user owns (`/tmp/.distrohop`, say).
/// 3. The built-in `<name>`.
pub fn find(scenario: &str, start: Option<&Path>) -> Result<Found> {
    // SAFETY: geteuid(2) only returns the caller's effective user id.
    find_from(scenario, start, Path::new("/"), unsafe { libc::geteuid() })
}

/// [`find`], walking up from `start` no higher than `stop`, for the user `uid`.
fn find_from(scenario: &str, start: Option<&Path>, stop: &Path, uid: u32) -> Result<Found> {
    let builtin = builtin_names();
    if scenario.contains('/') {
        let given = start.map_or_else(|| PathBuf::from(scenario), |s| s.join(scenario));
        match std::fs::metadata(&given) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => bail!("scenario {scenario}: not a directory"),
            Err(e) if e.kind() == ErrorKind::NotADirectory => {
                bail!("scenario {scenario}: not a directory")
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                bail!("scenario {scenario}: no such directory")
            }
            Err(e) => return Err(e).with_context(|| format!("scenario {scenario}")),
        }
        let dir = std::fs::canonicalize(&given).with_context(|| format!("scenario {scenario}"))?;
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        check_id(&name).with_context(|| format!("scenario {scenario}"))?;
        let files = dir_files(&dir, &name)?;
        return Ok(Found {
            shadows_builtin: builtin.contains(&name),
            name,
            from: Some(dir),
            files,
        });
    }
    check_id(scenario)?;
    let mut app = None;
    for a in start
        .into_iter()
        .flat_map(Path::ancestors)
        .take_while(|a| a.starts_with(stop))
    {
        let dir = a.join(APP_DIR);
        match std::fs::metadata(&dir) {
            Ok(m) if m.is_dir() => {}
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {}
            _ => continue,
        }
        for d in [a.join(".distrohop"), dir.clone()] {
            let m = std::fs::metadata(&d)
                .with_context(|| format!("scenario {scenario}: {}", d.display()))?;
            if m.uid() != uid {
                bail!(
                    "{} is owned by another user; to run a scenario from it on purpose, give \
                     the path: distrohop test {}",
                    d.display(),
                    dir.join(scenario).display()
                );
            }
        }
        app = Some(dir);
        break;
    }
    if let Some(app) = &app {
        let dir = app.join(scenario);
        match std::fs::symlink_metadata(&dir) {
            Ok(_) => {
                return Ok(Found {
                    files: dir_files(&dir, scenario)?,
                    name: scenario.to_string(),
                    from: Some(dir),
                    shadows_builtin: builtin.iter().any(|b| b == scenario),
                });
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("scenario {scenario}: {}", app.display()));
            }
        }
    }
    let prefix = format!("scenarios/{scenario}/");
    let files: Vec<(String, Vec<u8>)> = EMBEDDED_SCENARIOS
        .iter()
        .filter_map(|(p, bytes)| Some((p.strip_prefix(&prefix)?.to_string(), bytes.to_vec())))
        .collect();
    if !files.is_empty() {
        return Ok(Found {
            name: scenario.to_string(),
            from: None,
            shadows_builtin: false,
            files: with_run(scenario, files)?,
        });
    }
    let mut msg = format!("no scenario named {scenario:?}");
    if let Some(app) = &app {
        let mut names: Vec<String> = std::fs::read_dir(app)
            .with_context(|| format!("scenario {scenario}: {}", app.display()))?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| is_id(n))
            .collect();
        names.sort();
        let names = if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        };
        msg.push_str(&format!("; in {}: {names}", app.display()));
    }
    bail!("{msg}; built in: {}", builtin.join(", "))
}

/// The built-in scenarios, by name.
fn builtin_names() -> Vec<String> {
    let mut names: Vec<String> = EMBEDDED_SCENARIOS
        .iter()
        .filter_map(|(p, _)| p.split('/').nth(1).map(String::from))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Refuses a scenario name distrohop can't make paths of.
fn check_id(name: &str) -> Result<()> {
    if !is_id(name) {
        bail!(
            "{name:?} is not a scenario name (a-z, 0-9 and '-', starting with a letter or digit)"
        );
    }
    Ok(())
}

/// The files of the scenario directory `dir`, read through symlinks once it passes: a `run`,
/// and no subdirectory or anything else that is not a file (refused, not skipped).
fn dir_files(dir: &Path, name: &str) -> Result<Vec<(String, Vec<u8>)>> {
    let mut paths = Vec::new();
    let entries =
        std::fs::read_dir(dir).with_context(|| format!("scenario {name}: {}", dir.display()))?;
    for e in entries {
        let path = e?.path();
        if path.is_dir() {
            bail!(
                "scenario {name}: {} is a directory; a scenario's files sit next to its `run`",
                path.display()
            );
        }
        if !path.is_file() {
            bail!("scenario {name}: {} is not a file", path.display());
        }
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        paths.push((file.into_owned(), path));
    }
    with_run(&format!("{name} ({})", dir.display()), paths)?
        .into_iter()
        .map(|(file, path)| {
            let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()));
            Ok((file, bytes?))
        })
        .collect()
}

/// `files`, sorted, when they hold a `run`; `what` names the scenario.
fn with_run<T: Ord>(what: &str, mut files: Vec<(String, T)>) -> Result<Vec<(String, T)>> {
    if !files.iter().any(|(f, _)| f == "run") {
        bail!("scenario {what} has no `run` script");
    }
    files.sort();
    Ok(files)
}

/// A param a scenario takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    pub default: String,
    /// The values it takes; empty: any.
    pub allowed: Vec<String>,
}

fn is_param_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z'))
        && bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
}

/// Parses a scenario's `params` file: `name default [a|b|c] what it does`, `#`
/// comments.
pub fn parse_params(text: &str) -> Result<Vec<Param>> {
    let mut params: Vec<Param> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut words = line.split_whitespace();
        let (Some(name), Some(default)) = (words.next(), words.next()) else {
            bail!("params line {}: give a name and a default", i + 1);
        };
        if !is_param_name(name) {
            bail!(
                "params line {}: {name:?} is not a param name ([a-z][a-z0-9_-]*)",
                i + 1
            );
        }
        if params.iter().any(|p| p.name == name) {
            bail!("params line {}: {name} is listed twice", i + 1);
        }
        let allowed: Vec<String> = match words.next() {
            Some(w) if w.contains('|') => w.split('|').map(String::from).collect(),
            _ => Vec::new(),
        };
        if !allowed.is_empty() && !allowed.iter().any(|a| a == default) {
            bail!(
                "params line {}: the default {default:?} is not one of {}",
                i + 1,
                allowed.join("|")
            );
        }
        params.push(Param {
            name: name.to_string(),
            default: default.to_string(),
            allowed,
        });
    }
    Ok(params)
}

/// The value of every declared param: `given` (`name=value`, from `--param`) over
/// the defaults, in the declared order.
pub fn resolve_params(declared: &[Param], given: &[String]) -> Result<Vec<(String, String)>> {
    let mut values: Vec<(String, String)> = declared
        .iter()
        .map(|p| (p.name.clone(), p.default.clone()))
        .collect();
    let mut seen: Vec<&str> = Vec::new();
    for g in given {
        let Some((name, value)) = g.split_once('=') else {
            bail!("--param takes name=value, not {g:?}");
        };
        let Some((slot, param)) = values
            .iter_mut()
            .zip(declared)
            .find(|((n, _), _)| n == name)
        else {
            let names: Vec<&str> = declared.iter().map(|p| p.name.as_str()).collect();
            if names.is_empty() {
                bail!("this scenario takes no params, not {name:?}");
            }
            bail!(
                "this scenario takes no param {name:?}; its params: {}",
                names.join(", ")
            );
        };
        if seen.contains(&name) {
            bail!("--param {name} is given twice");
        }
        if !param.allowed.is_empty() && !param.allowed.iter().any(|a| a == value) {
            bail!(
                "--param {name} takes {}, not {value:?}",
                param.allowed.join(" or ")
            );
        }
        seen.push(name);
        slot.1 = value.to_string();
    }
    Ok(values)
}

/// The environment variable a param reaches the script in.
pub fn param_var(name: &str) -> String {
    format!(
        "DISTROHOP_PARAM_{}",
        name.to_ascii_uppercase().replace('-', "_")
    )
}

/// `DISTROHOP_LOCAL` and its value for `--local`: the checkout as an absolute path
/// (the script runs elsewhere), refused before any VM starts unless the scenario
/// `builds` (it has a `local-build`) and the checkout is a directory.
pub fn local_var(checkout: &Path, builds: bool) -> Result<(String, String)> {
    if !builds {
        bail!("this scenario takes no --local: it has no local-build to build the checkout");
    }
    let abs = std::fs::canonicalize(checkout)
        .with_context(|| format!("--local {}", checkout.display()))?;
    if !abs.is_dir() {
        bail!("--local {}: not a directory", checkout.display());
    }
    Ok((
        "DISTROHOP_LOCAL".to_string(),
        abs.to_string_lossy().into_owned(),
    ))
}

/// What a scenario's `scenario.toml` asks of the runner; a key not given keeps its default.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Asks {
    /// Minutes `run` may take on one target.
    pub run_limit: u64,
    /// Minutes `local-build` may take.
    pub local_build_limit: u64,
    pub host_input: HostInput,
}

/// What a change in the host's input devices while `run` ran does to its verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostInput {
    /// The run fails: a guest's input device must never reach the host.
    Fail,
    /// The verdict stands; its reason names the change.
    Warn,
}

impl Default for Asks {
    fn default() -> Asks {
        Asks {
            run_limit: 60,
            local_build_limit: 60,
            host_input: HostInput::Warn,
        }
    }
}

/// Parses a scenario's `scenario.toml`.
fn parse_asks(text: &str) -> Result<Asks> {
    let asks: Asks = toml::from_str(text)?;
    for (key, min) in [
        ("run_limit", asks.run_limit),
        ("local_build_limit", asks.local_build_limit),
    ] {
        if !(1..=1440).contains(&min) {
            bail!("{key} is in minutes, 1 to 1440, not {min}");
        }
    }
    Ok(asks)
}

/// What a scenario's files ask: its `scenario.toml`, else the defaults.
pub fn asks_of(files: &[(String, Vec<u8>)]) -> Result<Asks> {
    match files.iter().find(|(f, _)| f == "scenario.toml") {
        Some((_, bytes)) => parse_asks(&String::from_utf8_lossy(bytes)).context("scenario.toml"),
        None => Ok(Asks::default()),
    }
}

/// What changed between two snapshots of `/proc/bus/input/devices`, one entry per
/// device: `+"name"` added, `-"name"` gone, `~"name"` changed.
pub fn input_changes(before: &str, after: &str) -> Vec<String> {
    fn blocks(s: &str) -> Vec<&str> {
        s.split("\n\n")
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .collect()
    }
    fn name(block: &str) -> String {
        block
            .lines()
            .find_map(|l| l.strip_prefix("N: Name="))
            .unwrap_or("\"(no name)\"")
            .to_string()
    }
    let mut gone = blocks(before);
    let mut added = Vec::new();
    for b in blocks(after) {
        match gone.iter().position(|g| *g == b) {
            Some(i) => {
                gone.remove(i);
            }
            None => added.push(b),
        }
    }
    let added: Vec<String> = added.into_iter().map(name).collect();
    let gone: Vec<String> = gone.into_iter().map(name).collect();
    let mut changes = Vec::new();
    for n in &added {
        if gone.contains(n) {
            changes.push(format!("~{n}"));
        } else {
            changes.push(format!("+{n}"));
        }
    }
    for n in &gone {
        if !added.contains(n) {
            changes.push(format!("-{n}"));
        }
    }
    if changes.is_empty() && before != after {
        changes.push("the devices' order".to_string());
    }
    changes
}

/// How a scenario script ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Exited(i32),
    /// Ended by a signal.
    Killed,
    /// Ran past the time limit and was killed.
    TimedOut(Duration),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub ended: Ended,
    /// The last non-empty line of its stdout.
    pub reason: String,
}

/// PASS or FAIL, and the one-line reason. `ran` is the scenario's outcome, or why
/// it did not run; `changes` is [`input_changes`] around the run, judged as `input` says.
pub fn verdict(
    ran: Result<&Outcome, &str>,
    changes: &[String],
    input: HostInput,
) -> (bool, String) {
    if changes.is_empty() {
        return judge(ran);
    }
    let changed = format!("the host's input devices changed: {}", changes.join(", "));
    match input {
        HostInput::Fail => (false, changed),
        HostInput::Warn => {
            let (pass, reason) = judge(ran);
            (pass, format!("{reason} (warning: {changed})"))
        }
    }
}

/// The verdict on a script's outcome alone.
pub fn judge(ran: Result<&Outcome, &str>) -> (bool, String) {
    let o = match ran {
        Ok(o) => o,
        Err(why) => return (false, why.to_string()),
    };
    let said = |fallback: String| {
        if o.reason.is_empty() {
            fallback
        } else {
            o.reason.clone()
        }
    };
    match o.ended {
        Ended::Exited(0) => (true, said("passed".to_string())),
        Ended::Exited(code) => (false, said(format!("exited with code {code}"))),
        Ended::Killed => (false, said("killed by a signal".to_string())),
        Ended::TimedOut(limit) => (
            false,
            format!(
                "ran past its {} min limit; last said: {}",
                limit.as_secs() / 60,
                said("nothing".to_string())
            ),
        ),
    }
}

/// What a scenario script runs on the host must not reach the user's screen,
/// speakers, desktop session or tmux: no display (an unset `WAYLAND_DISPLAY` means
/// `wayland-0`), sound server or session bus, no compositor or session to talk
/// to, and a `TMUX_TMPDIR` of its own (tmux falls back to /tmp when it is missing).
/// distrohop's own subcommands need none of them.
fn isolate(cmd: &mut Command) -> Result<()> {
    let tmux = crate::paths::runtime_dir()?.join("scenario-tmux");
    std::fs::create_dir_all(&tmux).with_context(|| format!("creating {}", tmux.display()))?;
    for var in [
        "TMUX",
        "DISPLAY",
        "XAUTHORITY",
        "WAYLAND_SOCKET",
        "SWAYSOCK",
        "I3SOCK",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "NIRI_SOCKET",
        "XDG_SESSION_ID",
        "XDG_SESSION_TYPE",
        "XDG_SESSION_CLASS",
        "XDG_SESSION_DESKTOP",
        "XDG_CURRENT_DESKTOP",
        "XDG_SEAT",
        "XDG_VTNR",
        "DESKTOP_SESSION",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("WAYLAND_DISPLAY", "distrohop-no-display")
        .env("PULSE_SERVER", "unix:/nonexistent/distrohop-no-sound")
        .env("PIPEWIRE_REMOTE", "distrohop-no-sound")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/distrohop-no-bus",
        )
        .env("TMUX_TMPDIR", tmux);
    Ok(())
}

/// Held by each test that writes a script and runs it: a child another test thread
/// forks keeps that thread's script open for writing until its exec, and running the
/// script meanwhile fails with "Text file busy".
#[cfg(test)]
pub static SCRIPTS: Mutex<()> = Mutex::new(());

/// Runs a scenario script: `env` added to its environment ([`isolate`]d), stdin
/// empty, cwd `cwd`, in its own process group. Its stdout and stderr go to `log`
/// and, line by line after `prefix`, to this process's stderr. Stopped after
/// `limit`; fails when interrupted. Whatever it left in its group is stopped too.
pub fn run_script(
    script: &Path,
    cwd: &Path,
    env: &[(String, String)],
    log: &Path,
    prefix: &str,
    limit: Duration,
) -> Result<Outcome> {
    let mut cmd = Command::new(script);
    cmd.current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    isolate(&mut cmd)?;
    let mut child = interrupt::spawn(&mut cmd)?;
    let log = Arc::new(Mutex::new(
        File::create(log).with_context(|| format!("creating {}", log.display()))?,
    ));
    let (done_tx, done_rx) = mpsc::channel::<Option<String>>();
    let pipes: [(Box<dyn Read + Send>, bool); 2] = [
        (Box::new(child.stdout.take().context("stdout")?), true),
        (Box::new(child.stderr.take().context("stderr")?), false),
    ];
    for (pipe, is_stdout) in pipes {
        let log = Arc::clone(&log);
        let done = done_tx.clone();
        let prefix = prefix.to_string();
        thread::spawn(move || {
            let mut last = None;
            let mut reader = BufReader::new(pipe);
            let mut buf = Vec::new();
            while reader.read_until(b'\n', &mut buf).unwrap_or(0) > 0 {
                let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                buf.clear();
                if let Ok(mut f) = log.lock() {
                    let _ = writeln!(f, "{line}");
                }
                eprintln!("{prefix}{line}");
                if is_stdout && !line.trim().is_empty() {
                    last = Some(line.trim().to_string());
                }
            }
            let _ = done.send(if is_stdout { last } else { None });
        });
    }
    drop(done_tx);
    let t0 = Instant::now();
    let ended = loop {
        if let Some(status) = child.try_wait()? {
            break match status.code() {
                Some(code) => Ended::Exited(code),
                None => Ended::Killed,
            };
        }
        if interrupt::interrupted() {
            interrupt::stop_group(&mut child, interrupt::GRACE);
            bail!("interrupted");
        }
        if t0.elapsed() > limit {
            break Ended::TimedOut(limit);
        }
        sleep(Duration::from_millis(200));
    };
    interrupt::stop_group(&mut child, interrupt::GRACE);
    // Something outside its group can still hold its pipes open: wait a little only.
    let mut reason = String::new();
    for _ in 0..2 {
        match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Some(last)) => reason = last,
            Ok(None) => {}
            Err(_) => break,
        }
    }
    Ok(Outcome { ended, reason })
}

/// `YYYYMMDD-HHMMSSZ` for a time in seconds since the Unix epoch (UTC).
pub fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a scenario takes, refused before any VM starts when it does not take it:
    /// the `params` file, then `--param` over its defaults, `--local`, and what its
    /// `scenario.toml` asks. Each row: the scenario's files, the given params, `--local`
    /// (the checkout, and whether the scenario has a `local-build`), and the env and asks
    /// it must give or the error.
    #[test]
    fn scenario_inputs() {
        let params = "# name default what\nbackend auto auto|uinput the typing backend\nre-login false reboot\n";
        // The params file and scenario.toml, each left out when empty.
        let files = |params: &str, toml: &str| -> Vec<(String, Vec<u8>)> {
            [("params", params), ("scenario.toml", toml)]
                .into_iter()
                .filter(|(_, text)| !text.is_empty())
                .map(|(f, text)| (f.to_string(), text.as_bytes().to_vec()))
                .collect()
        };
        let file = || files(params, "");
        let env = |backend, re_login| {
            vec![
                ("DISTROHOP_PARAM_BACKEND", backend),
                ("DISTROHOP_PARAM_RE_LOGIN", re_login),
            ]
        };
        let defaults = Asks {
            run_limit: 60,
            local_build_limit: 60,
            host_input: HostInput::Warn,
        };
        type Env<'a> = Result<(Vec<(&'a str, &'a str)>, Asks), &'a str>;
        type Local<'a> = Option<(&'a str, bool)>;
        type Files = Vec<(String, Vec<u8>)>;
        let rows: Vec<(&str, Files, Vec<&str>, Local, Env)> = vec![
            (
                "defaults",
                file(),
                vec![],
                None,
                Ok((env("auto", "false"), defaults.clone())),
            ),
            (
                "one given, value with '='",
                file(),
                vec!["re-login=a=b"],
                None,
                Ok((env("auto", "a=b"), defaults.clone())),
            ),
            (
                "empty value",
                file(),
                vec!["re-login="],
                None,
                Ok((env("auto", ""), defaults.clone())),
            ),
            (
                "an allowed value",
                file(),
                vec!["backend=uinput"],
                None,
                Ok((env("uinput", "false"), defaults.clone())),
            ),
            (
                "a value not allowed",
                file(),
                vec!["backend=bogus"],
                None,
                Err("takes auto or uinput, not \"bogus\""),
            ),
            (
                "a default not allowed",
                files("backend x auto|uinput the typing backend\n", ""),
                vec![],
                None,
                Err("not one of auto|uinput"),
            ),
            ("no '='", file(), vec!["backend"], None, Err("name=value")),
            (
                "unknown",
                file(),
                vec!["mode=x"],
                None,
                Err("its params: backend, re-login"),
            ),
            (
                "given twice",
                file(),
                vec!["re-login=a", "re-login=b"],
                None,
                Err("given twice"),
            ),
            (
                "no params file",
                files("", ""),
                vec!["x=1"],
                None,
                Err("takes no params"),
            ),
            (
                "no default",
                files("backend\n", ""),
                vec![],
                None,
                Err("a name and a default"),
            ),
            (
                "bad name",
                files("Backend auto\n", ""),
                vec![],
                None,
                Err("not a param name"),
            ),
            (
                "listed twice",
                files("a 1\na 2\n", ""),
                vec![],
                None,
                Err("listed twice"),
            ),
            (
                "--local, not a directory",
                file(),
                vec![],
                Some(("Cargo.toml", true)),
                Err("not a directory"),
            ),
            (
                "--local, the scenario has no local-build",
                file(),
                vec![],
                Some(("scenarios", false)),
                Err("takes no --local"),
            ),
            (
                "no run limit",
                files(params, "run_limit = 0\n"),
                vec![],
                None,
                Err("run_limit is in minutes, 1 to 1440, not 0"),
            ),
            (
                "a local build limit over a day",
                files(params, "local_build_limit = 1441\n"),
                vec![],
                None,
                Err("local_build_limit is in minutes, 1 to 1440, not 1441"),
            ),
            (
                "the built-in example, as the runner finds it",
                find("example", None).expect("the built-in example").files,
                vec![],
                None,
                Ok((
                    vec![("DISTROHOP_PARAM_TEXT", "hello-from-distrohop")],
                    Asks {
                        run_limit: 5,
                        ..defaults.clone()
                    },
                )),
            ),
            (
                "the built-in whisrs-dictation, as the runner finds it",
                find("whisrs-dictation", None)
                    .expect("the built-in whisrs-dictation")
                    .files,
                vec![],
                None,
                Ok((
                    vec![
                        ("DISTROHOP_PARAM_BACKEND", "auto"),
                        ("DISTROHOP_PARAM_RELOGIN", "false"),
                    ],
                    Asks {
                        run_limit: 45,
                        local_build_limit: 30,
                        host_input: HostInput::Fail,
                    },
                )),
            ),
        ];
        for (row, files, given, local, want) in rows {
            let given: Vec<String> = given.into_iter().map(String::from).collect();
            let text = files
                .iter()
                .find(|(f, _)| f == "params")
                .map_or(String::new(), |(_, b)| {
                    String::from_utf8_lossy(b).into_owned()
                });
            let got = parse_params(&text)
                .and_then(|d| resolve_params(&d, &given))
                .and_then(|env| match local {
                    Some((checkout, builds)) => local_var(Path::new(checkout), builds).map(|_| env),
                    None => Ok(env),
                })
                .and_then(|env| Ok((env, asks_of(&files)?)));
            match (want, got) {
                (Ok((want, want_asks)), Ok((got, asks))) => {
                    let got: Vec<(String, String)> =
                        got.into_iter().map(|(n, v)| (param_var(&n), v)).collect();
                    let want: Vec<(String, String)> = want
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect();
                    assert_eq!(got, want, "{row}");
                    assert_eq!(asks, want_asks, "{row}");
                }
                (Ok(_), Err(e)) => panic!("{row}: want Ok, got {e:#}"),
                (Err(frag), Ok(got)) => panic!("{row}: want an error with {frag:?}, got {got:?}"),
                (Err(frag), Err(e)) => {
                    let msg = format!("{e:#}");
                    assert!(msg.contains(frag), "{row}: error {msg:?} lacks {frag:?}");
                }
            }
        }
    }

    /// Where `distrohop test SCENARIO` finds a scenario, or why it refuses before any VM: a
    /// path holding a `/` first, then the nearest app folder (`.distrohop/scenarios/`) from
    /// the working directory up to the fixtures' root, refused when another user owns it,
    /// then the built-in ones; files read through symlinks, a subdirectory refused. Each row:
    /// SCENARIO, the directory it runs from and the user it runs as, and the name, the
    /// source the test's header shows (paths under the root) and the file names, or a
    /// fragment of the error.
    #[test]
    fn scenario_lookup() {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-scratch/scenario-lookup");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let run: &[u8] = b"#!/bin/sh\necho ok\n";
        for (file, bytes) in [
            ("shared/run", run),
            ("shared/data", b"data"),
            ("app/.distrohop/scenarios/foo/run", run),
            ("app/.distrohop/scenarios/example/run", run),
            ("app/.distrohop/scenarios/nested/run", run),
            ("app/.distrohop/scenarios/nested/data/x", b"x"),
            ("app/.distrohop/scenarios/smoke_test/run", run),
            ("app/inner/.distrohop/scenarios/bar/run", run),
            ("loose/example/run", run),
            ("loose/norun/params", b"a 1\n"),
            ("loose/Bad_Name/run", run),
            ("loose/notdir", run),
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
        }
        for dir in ["app/src/deep", "plain"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for (link, to) in [
            ("app/.distrohop/scenarios/linked/run", "shared/run"),
            ("app/.distrohop/scenarios/linked/data", "shared/data"),
            ("linkapp/.distrohop", "app/.distrohop"),
        ] {
            let link = root.join(link);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(root.join(to), link).unwrap();
        }
        let mine = std::fs::metadata(&root).unwrap().uid();
        let other = mine + 1;
        let example: &[&str] = &["params", "run", "scenario.toml"];
        let just_run: &[&str] = &["run"];
        let foo = Ok(("foo", "app/.distrohop/scenarios/foo", just_run));
        let bar = Ok(("bar", "app/inner/.distrohop/scenarios/bar", just_run));
        let apps = root.join("app/.distrohop/scenarios");
        type Want<'a> = Result<(&'a str, &'a str, &'a [&'a str]), String>;
        let rows: Vec<(&str, String, (&str, u32), Want)> = vec![
            (
                "a built-in one, no app folder up the tree",
                "example".into(),
                ("plain", mine),
                Ok(("example", "built in", example)),
            ),
            (
                "the app's, from its repo root",
                "foo".into(),
                ("app", mine),
                foo.clone(),
            ),
            (
                "the app's, from a subdirectory",
                "foo".into(),
                ("app/src/deep", mine),
                foo.clone(),
            ),
            (
                "the app's, over a built-in one",
                "example".into(),
                ("app", mine),
                Ok((
                    "example",
                    "app/.distrohop/scenarios/example, over the built-in one",
                    just_run,
                )),
            ),
            (
                "the nearest app folder",
                "bar".into(),
                ("app/inner", mine),
                bar.clone(),
            ),
            (
                "a name only in an outer app folder: the built-in one",
                "example".into(),
                ("app/inner", mine),
                Ok(("example", "built in", example)),
            ),
            (
                "an unknown name lists the app's and the built-in ones",
                "nope".into(),
                ("app", mine),
                Err(format!(
                    "no scenario named \"nope\"; in {}: example, foo, linked, nested; built in: \
                     example, whisrs-dictation",
                    apps.display()
                )),
            ),
            (
                "a name that is not a scenario name",
                "smoke_test".into(),
                ("app", mine),
                Err("\"smoke_test\" is not a scenario name".into()),
            ),
            (
                "an app folder another user owns",
                "foo".into(),
                ("app", other),
                Err(format!(
                    "{} is owned by another user; to run a scenario from it on purpose, give \
                     the path: distrohop test {}/foo",
                    root.join("app/.distrohop").display(),
                    apps.display()
                )),
            ),
            (
                "a path into an app folder another user owns",
                ".distrohop/scenarios/foo".into(),
                ("app", other),
                foo.clone(),
            ),
            (
                "a path, relative, over the app's and the built-in one",
                "../loose/example".into(),
                ("app", mine),
                Ok(("example", "loose/example, over the built-in one", just_run)),
            ),
            (
                "a path, absolute",
                root.join("app/inner/.distrohop/scenarios/bar")
                    .display()
                    .to_string(),
                ("plain", mine),
                bar,
            ),
            (
                "a path with no run",
                "../loose/norun".into(),
                ("app", mine),
                Err("has no `run` script".into()),
            ),
            (
                "a path whose directory name is not a scenario name",
                "../loose/Bad_Name".into(),
                ("app", mine),
                Err("\"Bad_Name\" is not a scenario name".into()),
            ),
            (
                "a path to a file",
                "../loose/notdir".into(),
                ("app", mine),
                Err("../loose/notdir: not a directory".into()),
            ),
            (
                "a path to a file, with a trailing /",
                "../loose/notdir/".into(),
                ("app", mine),
                Err("../loose/notdir/: not a directory".into()),
            ),
            (
                "a symlinked run and data file, read through the links",
                "linked".into(),
                ("app", mine),
                Ok((
                    "linked",
                    "app/.distrohop/scenarios/linked",
                    &["data", "run"],
                )),
            ),
            (
                "a subdirectory in a scenario",
                "nested".into(),
                ("app", mine),
                Err("nested/data is a directory".into()),
            ),
            (
                "a symlinked .distrohop",
                "foo".into(),
                ("linkapp", mine),
                Ok(("foo", "linkapp/.distrohop/scenarios/foo", just_run)),
            ),
        ];
        let under_root = format!("{}/", root.display());
        for (row, scenario, (start, uid), want) in rows {
            match (
                want,
                find_from(&scenario, Some(&root.join(start)), &root, uid),
            ) {
                (Ok((name, source, files)), Ok(got)) => {
                    assert_eq!(got.name, name, "{row}");
                    assert_eq!(got.source().replace(&under_root, ""), source, "{row}");
                    let names: Vec<&str> = got.files.iter().map(|(f, _)| f.as_str()).collect();
                    assert_eq!(names, files, "{row}");
                }
                (Ok(_), Err(e)) => panic!("{row}: want Ok, got {e:#}"),
                (Err(frag), Ok(got)) => {
                    panic!("{row}: want an error with {frag:?}, got {:?}", got.from)
                }
                (Err(frag), Err(e)) => {
                    let msg = format!("{e:#}");
                    assert!(msg.contains(&frag), "{row}: error {msg:?} lacks {frag:?}");
                    assert!(!msg.contains('\n'), "{row}: error {msg:?} is not one line");
                }
            }
        }
    }

    const KBD: &str = "I: Bus=0011 Vendor=0001 Product=0001 Version=ab41\n\
                       N: Name=\"AT Translated Set 2 keyboard\"\n\
                       H: Handlers=sysrq kbd event0 leds";
    const MOUSE: &str = "I: Bus=0011 Vendor=0002 Product=0013 Version=0006\n\
                         N: Name=\"ImPS/2 Logitech Wheel Mouse\"\n\
                         H: Handlers=mouse0 event1";
    const WHISRS: &str = "I: Bus=0006 Vendor=1234 Product=5678 Version=0001\n\
                          N: Name=\"whisrs virtual keyboard\"\n\
                          H: Handlers=sysrq kbd event9";

    /// The verdict of a target's run: the scenario's exit and reason, and a change in
    /// the host's input devices, which fails it or only adds a warning, as the scenario
    /// asks. Each row: the snapshots before and after, what the scenario asks, how it
    /// ran, and the verdict.
    #[test]
    fn run_verdict() {
        use HostInput::{Fail, Warn};
        let two = format!("{KBD}\n\n{MOUSE}\n\n");
        let three = format!("{KBD}\n\n{MOUSE}\n\n{WHISRS}\n\n");
        let mouse_moved = format!("{KBD}\n\n{}\n\n", MOUSE.replace("event1", "event1 js0"));
        let swapped = format!("{MOUSE}\n\n{KBD}\n\n");
        let ran = |code: i32, reason: &str| Outcome {
            ended: Ended::Exited(code),
            reason: reason.to_string(),
        };
        let pass = ran(0, "typed \"The quick\"");
        type Ran<'a> = Result<Outcome, &'a str>;
        let rows: Vec<(&str, &str, &str, HostInput, Ran, bool, &str)> = vec![
            (
                "pass without a reason",
                &two,
                &two,
                Warn,
                Ok(ran(0, "")),
                true,
                "passed",
            ),
            (
                "fail without a reason",
                &two,
                &two,
                Warn,
                Ok(ran(3, "")),
                false,
                "exited with code 3",
            ),
            (
                "killed",
                &two,
                &two,
                Warn,
                Ok(Outcome {
                    ended: Ended::Killed,
                    reason: String::new(),
                }),
                false,
                "killed by a signal",
            ),
            (
                "timed out",
                &two,
                &two,
                Warn,
                Ok(Outcome {
                    ended: Ended::TimedOut(Duration::from_secs(1800)),
                    reason: "dictating".to_string(),
                }),
                false,
                "past its 30 min limit; last said: dictating",
            ),
            (
                "did not run",
                &two,
                &two,
                Fail,
                Err("reset failed: no desktop"),
                false,
                "reset failed",
            ),
            (
                "pass, but a device appeared on the host",
                &two,
                &three,
                Fail,
                Ok(pass.clone()),
                false,
                "changed: +\"whisrs virtual keyboard\"",
            ),
            (
                "a device went away",
                &three,
                &two,
                Fail,
                Ok(pass.clone()),
                false,
                "changed: -\"whisrs virtual keyboard\"",
            ),
            (
                "a device changed",
                &two,
                &mouse_moved,
                Fail,
                Ok(pass.clone()),
                false,
                "changed: ~\"ImPS/2 Logitech Wheel Mouse\"",
            ),
            (
                "the same devices in another order",
                &two,
                &swapped,
                Fail,
                Ok(pass.clone()),
                false,
                "changed: the devices' order",
            ),
            (
                "fail and a device appeared: the device wins",
                &two,
                &three,
                Fail,
                Ok(ran(1, "nothing typed")),
                false,
                "+\"whisrs virtual keyboard\"",
            ),
            (
                "pass and a device appeared, failing not asked: a warning only",
                &two,
                &three,
                Warn,
                Ok(pass.clone()),
                true,
                "typed \"The quick\" (warning: the host's input devices changed: +\"whisrs virtual keyboard\")",
            ),
            (
                "fail and a device appeared, failing not asked: its own reason first",
                &two,
                &three,
                Warn,
                Ok(ran(1, "nothing typed")),
                false,
                "nothing typed (warning: the host's input devices changed: +\"whisrs virtual keyboard\")",
            ),
        ];
        for (row, before, after, input, ran, want_pass, want) in rows {
            let (pass, reason) = verdict(
                ran.as_ref().map_err(|e| *e),
                &input_changes(before, after),
                input,
            );
            assert_eq!(pass, want_pass, "{row}: {reason}");
            assert!(
                reason.contains(want),
                "{row}: reason {reason:?} lacks {want:?}"
            );
            assert!(
                input == Warn || !reason.contains("(warning"),
                "{row}: a failing change is no warning: {reason:?}"
            );
        }
    }

    /// The scenario contract, through a real script: its exit code makes the verdict,
    /// its last non-empty stdout line the reason; past its limit its whole process
    /// group is stopped; nothing of the user's desktop reaches it; `--local`'s
    /// checkout reaches it as a path it can use. Each row: the script, its limit,
    /// PASS or not, and a fragment of the reason.
    #[test]
    fn scenario_script_contract() {
        let _scripts = SCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join("scenario-contract");
        std::fs::create_dir_all(&dir).unwrap();
        // The host's desktop, as the test runs from a terminal in it, and `--local`
        // relative to the test's working directory, the package root.
        let mut env: Vec<(String, String)> = [
            ("DISPLAY", ":0"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("PULSE_SERVER", "unix:/run/user/1000/pulse/native"),
            ("PIPEWIRE_REMOTE", "pipewire-0"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
            ("TMUX", "/tmp/tmux-1000/default,4242,0"),
            ("TMUX_TMPDIR", "/tmp"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .to_vec();
        env.push(local_var(Path::new("scenarios"), true).unwrap());
        let second = Duration::from_secs(1);
        let rows = [
            (
                "pass",
                "echo progress >&2\necho first\necho 'typed it'\necho\n",
                Duration::from_secs(60),
                true,
                "typed it",
            ),
            (
                "fail with its reason",
                "echo 'nothing typed'\nexit 3\n",
                Duration::from_secs(60),
                false,
                "nothing typed",
            ),
            (
                "past its limit, a child holding its output",
                "echo dictating\nsleep 30\n",
                second,
                false,
                "last said: dictating",
            ),
            (
                "no display, sound, session bus or tmux server of the user's",
                r#"r=isolated
[ -z "${DISPLAY-}" ] || r="DISPLAY=$DISPLAY"
[ -z "${TMUX-}" ] || r="TMUX=$TMUX"
[ -d "${TMUX_TMPDIR-}" ] && [ "$TMUX_TMPDIR" != /tmp ] || r="TMUX_TMPDIR=${TMUX_TMPDIR-}"
for v in WAYLAND_DISPLAY PULSE_SERVER PIPEWIRE_REMOTE DBUS_SESSION_BUS_ADDRESS; do
  eval "x=\${$v-}"
  case $x in ''|wayland-1|*/run/user/1000/*|pipewire-0) r="$v=$x" ;; esac
done
echo "$r"
"#,
                Duration::from_secs(60),
                true,
                "isolated",
            ),
            (
                "the --local checkout, absolute: the script runs in another directory",
                r#"case $DISTROHOP_LOCAL in
/*) [ -d "$DISTROHOP_LOCAL" ] && echo "checkout at $DISTROHOP_LOCAL" ;;
*) echo "relative: $DISTROHOP_LOCAL" ;;
esac
"#,
                Duration::from_secs(60),
                true,
                "/scenarios",
            ),
        ];
        for (i, (row, body, limit, want_pass, want)) in rows.into_iter().enumerate() {
            let script = dir.join(format!("{i}.sh"));
            std::fs::write(&script, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            let t0 = Instant::now();
            let outcome = run_script(
                &script,
                &dir,
                &env,
                &dir.join(format!("{i}.log")),
                "",
                limit,
            )
            .unwrap_or_else(|e| panic!("{row}: {e:#}"));
            let (pass, reason) = judge(Ok(&outcome));
            assert_eq!(pass, want_pass, "{row}: {reason}");
            assert!(
                reason.contains(want),
                "{row}: reason {reason:?} lacks {want:?}"
            );
            assert!(
                t0.elapsed() < limit + interrupt::GRACE,
                "{row}: took {:?}",
                t0.elapsed()
            );
        }
    }

    /// Run directories are named by the UTC time the run started; a run started in the
    /// same second gets a new one.
    #[test]
    fn utc_stamp_names_runs() {
        for (secs, want) in [
            (0, "19700101-000000Z"),
            (1_709_208_000, "20240229-120000Z"),
            (1_796_908_657, "20261210-131737Z"),
            (1_798_761_599, "20261231-235959Z"),
        ] {
            assert_eq!(utc_stamp(secs), want, "{secs}");
        }
        let runs = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join("run-dirs-test");
        let _ = std::fs::remove_dir_all(&runs);
        let names: Vec<String> = (0..3)
            .map(|_| crate::runner::new_dir(&runs, "20261210-131737Z").unwrap())
            .map(|d| d.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "20261210-131737Z",
                "20261210-131737Z-2",
                "20261210-131737Z-3"
            ]
        );
    }
}
