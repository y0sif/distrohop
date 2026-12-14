//! `distrohop test`: a scenario on each target in turn, in one VM slot ([`crate::onevm`]).
//!
//! Per target: snapshot the host's `/proc/bus/input/devices`, reset the target's test
//! VM and wait for the desktop, run the scenario ([`crate::scenario`]), snapshot
//! again, stop the VM and delete its disk. The test VM ([`Instance::Test`]) has its own
//! domain, disk and UEFI variables, so the target's own run is never touched; with
//! test.overlay = "shared" the test resets and uses the target's own run instead. A
//! listed target's own VM is the user's: unless `--force`, the test refuses when it
//! runs, or under "shared" when its run has a disk; `--force` shuts it down first.
//! Settings are test use's ([`crate::config`]), and the scenario's own distrohop calls
//! get them, on the same VM. The artifacts of a run go to
//! `$XDG_STATE_HOME/distrohop/runs/<UTC time>/`: the scenario as it ran, with
//! `--local` its build in `local/` and `local-build.log` (built once, before any VM;
//! when it fails, no VM starts and every target fails), then one directory per
//! target with the snapshots, screenshots, `scenario.log`, the scenario's own
//! evidence and `verdict.txt`; `summary.txt` holds the table printed at the end.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use crate::backend::{for_target, require_base};
use crate::config::{self, Config, Host, Settings, Use};
use crate::guest::Tty;
use crate::image;
use crate::libvirt;
use crate::scenario::{self, Asks, Outcome};
use crate::targets::{Catalog, Instance, Target};
use crate::{interrupt, onevm, paths};

const HOST_INPUT: &str = "/proc/bus/input/devices";

fn minutes(m: u64) -> Duration {
    Duration::from_secs(m * 60)
}

pub struct TestArgs<'a> {
    pub scenario: &'a str,
    pub on: &'a [String],
    pub params: &'a [String],
    /// Leave the last target's VM running.
    pub keep: bool,
    /// The `--targets` file, passed on to the scenario's own distrohop calls.
    pub targets_file: Option<&'a Path>,
    /// `--local`: the checkout the scenario installs instead of the release.
    pub local: Option<&'a Path>,
    /// Stop a listed target's own VM when it runs; under "shared", reset its disk.
    pub force: bool,
    pub config: &'a Config,
    /// The `--set` values, passed on to the scenario's own distrohop calls.
    pub sets: &'a [String],
}

struct Row {
    target: String,
    pass: bool,
    took: Duration,
    reason: String,
    dir: PathBuf,
}

/// Runs the test; `Ok(false)` when a target failed.
pub fn test(catalog: &Catalog, a: &TestArgs) -> Result<bool> {
    let files = catalog.scenario_files(a.scenario)?;
    let file = |name: &str| {
        files
            .iter()
            .find(|(f, _)| f == name)
            .map(|(_, bytes)| String::from_utf8_lossy(bytes))
    };
    let declared = match file("params") {
        Some(text) => {
            scenario::parse_params(&text).with_context(|| format!("scenario {}", a.scenario))?
        }
        None => Vec::new(),
    };
    let params = scenario::resolve_params(&declared, a.params)?;
    let asks = match file("scenario.toml") {
        Some(text) => scenario::parse_asks(&text)
            .with_context(|| format!("scenario {}: scenario.toml", a.scenario))?,
        None => Asks::default(),
    };
    let builds = files
        .iter()
        .any(|(f, bytes)| f == "local-build" && bytes.starts_with(b"#!"));
    let local = a
        .local
        .map(|checkout| scenario::local_var(checkout, builds))
        .transpose()?;

    let mut targets: Vec<&Target> = Vec::new();
    for name in a.on {
        let t = catalog.get(name.trim())?;
        if targets.iter().any(|x| x.name == t.name) {
            bail!("{} is listed twice in --on", t.name);
        }
        targets.push(t);
    }
    if targets.is_empty() {
        bail!("--on names no target");
    }
    for t in &targets {
        require_base(t, for_target(t, catalog)?.as_ref())?;
    }
    let vms: Vec<(Target, Settings)> = targets
        .iter()
        .map(|t| {
            let s = a.config.settings(&t.name, Use::Test);
            (crate::test_vm(t, &s), s)
        })
        .collect();
    // Before any wait for a slot: a VM bigger than the host never fits.
    let host = Host::read()?;
    for (vm, s) in &vms {
        s.fits(&host).with_context(|| vm.name.clone())?;
    }
    // The listed targets' VMs: their own are stopped below (with --force), and their
    // test VMs are this test's.
    let ours: Vec<String> = targets
        .iter()
        .flat_map(|t| [t.main_domain(), t.as_instance(Instance::Test).domain()])
        .collect();
    // Its VMs run one at a time.
    let memory = vms.iter().map(|(_, s)| s.memory_mib).max().unwrap_or(0);
    let runs: Vec<String> = vms.iter().map(|(vm, _)| vm.domain()).collect();
    let _slot = onevm::claim(
        &format!("distrohop test {}", a.scenario),
        &runs,
        &ours,
        &[],
        memory,
        &a.config.queue(Use::Test),
    )?;
    // A listed target's own VM is the user's: running, or under test.overlay = "shared"
    // its disk, running or not, which the test resets.
    let mut running = Vec::new();
    let mut disks = Vec::new();
    for (t, (vm, _)) in targets.iter().zip(&vms) {
        let up = libvirt::is_running(&t.main_domain())?;
        if vm.instance == Instance::Main {
            if up || paths::TargetDirs::of(vm)?.overlay().exists() {
                disks.push(t.name.as_str());
            }
        } else if up {
            running.push(t.name.as_str());
        }
    }
    if !disks.is_empty() && !a.force {
        bail!(
            "this test would reset your VM disk of {} (test.overlay = \"shared\"): whatever \
             its last run kept is lost. Add --force to reset it anyway (a running VM is shut \
             down first), or set test.overlay = \"own\" to test on a VM of its own",
            disks.join(", ")
        );
    }
    if !running.is_empty() && !a.force {
        bail!(
            "{} {} running for you (its own VM, not a test's); a test does not stop it. Stop \
             it first (`distrohop stop NAME`), or add --force to have the test shut it down \
             (its disk is kept: the test runs on a VM of its own)",
            running.join(", "),
            if running.len() == 1 { "is" } else { "are" }
        );
    }
    let root = run_dir()?;
    let scenario_dir = root.join("scenario");
    fs::create_dir_all(&scenario_dir)?;
    for (name, bytes) in &files {
        let path = scenario_dir.join(name);
        fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
        if bytes.starts_with(b"#!") {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
    }
    let cache = paths::cache_root()?.join("scenarios").join(a.scenario);
    fs::create_dir_all(&cache)?;
    let mut env = vec![
        (
            "DISTROHOP".to_string(),
            std::env::current_exe()
                .context("finding this binary")?
                .to_string_lossy()
                .into_owned(),
        ),
        (
            "DISTROHOP_CACHE".to_string(),
            cache.to_string_lossy().into_owned(),
        ),
        // The scenario's own `distrohop run` goes ahead in this test's slot.
        (
            onevm::HOLDER_VAR.to_string(),
            std::process::id().to_string(),
        ),
        // Its own distrohop calls are test use, on the test's VM, with its --set values.
        (config::TEST_VAR.to_string(), a.scenario.to_string()),
        (config::SET_VAR.to_string(), a.sets.join("\n")),
    ];
    if let Some(file) = a.targets_file {
        let abs = fs::canonicalize(file).with_context(|| format!("{}", file.display()))?;
        env.push((
            "DISTROHOP_TARGETS".to_string(),
            abs.to_string_lossy().into_owned(),
        ));
    }
    for (name, value) in &params {
        env.push((scenario::param_var(name), value.clone()));
    }
    let build = root.join("local");
    if let Some(var) = &local {
        fs::create_dir_all(&build)?;
        env.push(var.clone());
        env.push((
            "DISTROHOP_LOCAL_BUILD".to_string(),
            build.to_string_lossy().into_owned(),
        ));
    }

    let names: Vec<&str> = targets.iter().map(|t| t.name.as_str()).collect();
    let mut overlays: Vec<&str> = vms
        .iter()
        .map(|(vm, _)| match vm.instance {
            Instance::Test => "own",
            Instance::Main => "shared",
        })
        .collect();
    overlays.sort();
    overlays.dedup();
    println!(
        "test {} on {} (test.overlay {}){}{}; artifacts in {}",
        a.scenario,
        names.join(", "),
        overlays.join(", "),
        if params.is_empty() {
            String::new()
        } else {
            let p: Vec<String> = params.iter().map(|(n, v)| format!("{n}={v}")).collect();
            format!(" ({})", p.join(", "))
        },
        match &local {
            Some((_, path)) => format!(" from {path}"),
            None => String::new(),
        },
        root.display()
    );
    for t in &targets {
        if libvirt::is_running(&t.main_domain())? {
            println!("{}: shutting your VM down (--force)", t.name);
        }
        for vm in [t.as_instance(Instance::Main), t.as_instance(Instance::Test)] {
            crate::stop_vm(catalog, &vm)?;
        }
    }
    let unbuilt = match &local {
        Some(_) => local_build(
            &scenario_dir,
            &env,
            &root,
            &build,
            minutes(asks.local_build_limit),
        )
        .err(),
        None => None,
    };
    let mut rows = Vec::new();
    for (i, (t, s)) in vms.iter().enumerate() {
        let keep = a.keep && i + 1 == targets.len();
        let row = match &unbuilt {
            // No VM boots after a failed build.
            Some(why) => Row {
                target: t.name.clone(),
                pass: false,
                took: Duration::ZERO,
                reason: why.clone(),
                dir: build.clone(),
            },
            None if interrupt::interrupted() => break,
            None => one_target(catalog, t, s, &env, &root, &asks, keep)?,
        };
        println!(
            "{}: {} in {}: {}",
            t.name,
            if row.pass { "PASS" } else { "FAIL" },
            clock(row.took),
            row.reason
        );
        rows.push(row);
    }

    let table = summary(&rows);
    print!("\n{table}");
    fs::write(root.join("summary.txt"), &table)?;
    interrupt::check()?;
    if a.keep
        && unbuilt.is_none()
        && let Some((last, _)) = vms.last()
    {
        println!(
            "{} is still running (--keep); `distrohop stop {}` when done",
            last.label(),
            last.name
        );
    }
    Ok(rows.iter().all(|r| r.pass))
}

/// `runs/<UTC time>/`, made new.
fn run_dir() -> Result<PathBuf> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    new_dir(
        &paths::state_root()?.join("runs"),
        &scenario::utc_stamp(secs),
    )
}

/// `runs/<stamp>`, or `<stamp>-2`, ... when another run made it first: made by this
/// call alone, so two tests started in the same second never share one.
pub(crate) fn new_dir(runs: &Path, stamp: &str) -> Result<PathBuf> {
    fs::create_dir_all(runs).with_context(|| format!("creating {}", runs.display()))?;
    for n in 1.. {
        let dir = if n == 1 {
            runs.join(stamp)
        } else {
            runs.join(format!("{stamp}-{n}"))
        };
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
        }
    }
    unreachable!()
}

/// `--local`: the scenario's `local-build`, once, into `out`, stopped after `limit` (the
/// contract is in [`crate::scenario`]). On failure, prints the end of its `build.log` and
/// returns the reason every target fails with.
fn local_build(
    scenario_dir: &Path,
    env: &[(String, String)],
    root: &Path,
    out: &Path,
    limit: Duration,
) -> Result<(), String> {
    let t0 = Instant::now();
    let ran = scenario::run_script(
        &scenario_dir.join("local-build"),
        out,
        env,
        &root.join("local-build.log"),
        "  local-build | ",
        limit,
    );
    let (built, said) = match &ran {
        Ok(o) => scenario::judge(Ok(o)),
        Err(_) if interrupt::interrupted() => (false, "interrupted".to_string()),
        Err(e) => (false, format!("it did not run: {e:#}")),
    };
    println!(
        "local build: {} in {}: {said}",
        if built { "OK" } else { "FAIL" },
        clock(t0.elapsed())
    );
    if built {
        return Ok(());
    }
    let log = out.join("build.log");
    if let Ok(text) = fs::read_to_string(&log) {
        let lines: Vec<&str> = text.lines().collect();
        println!("the end of {}:", log.display());
        for line in &lines[lines.len().saturating_sub(20)..] {
            println!("  {line}");
        }
    }
    Err(format!("the local build failed: {said}"))
}

fn host_input() -> Result<String> {
    fs::read_to_string(HOST_INPUT).with_context(|| format!("reading {HOST_INPUT}"))
}

/// The test on the VM `t`, set up as `s`, of the scenario in `root`'s `scenario/`.
fn one_target(
    catalog: &Catalog,
    t: &Target,
    s: &Settings,
    env: &[(String, String)],
    root: &Path,
    asks: &Asks,
    keep: bool,
) -> Result<Row> {
    let dir = root.join(&t.name);
    fs::create_dir_all(&dir)?;
    let t0 = Instant::now();
    let tty = Tty::new(t);
    let _ = tty.stop();
    let before = host_input()?;
    fs::write(dir.join("host-input-before.txt"), &before)?;
    let domain = t.domain();
    let shot = |name: &str| {
        let _ = image::shot(&domain, &dir.join("shot.img"), &dir.join(name));
    };

    let ran: Result<Outcome, String> = match crate::boot(catalog, t, true, s, &[]) {
        Err(e) => Err(format!("reset failed: {e:#}")),
        Ok(()) => {
            shot("desktop.png");
            let mut env = env.to_vec();
            let artifacts = dir.to_string_lossy().into_owned();
            let session = t.session.to_string();
            for (k, v) in [
                ("DISTROHOP_TARGET", t.name.as_str()),
                ("DISTROHOP_DISTRO", t.distro.as_str()),
                ("DISTROHOP_VERSION", t.version.as_str()),
                ("DISTROHOP_DESKTOP", t.desktop.as_str()),
                ("DISTROHOP_SESSION", session.as_str()),
                ("DISTROHOP_USER", t.user.as_str()),
                ("DISTROHOP_PASSWORD", t.password.as_str()),
                ("DISTROHOP_ARTIFACTS", artifacts.as_str()),
            ] {
                env.push((k.to_string(), v.to_string()));
            }
            scenario::run_script(
                &root.join("scenario").join("run"),
                &dir,
                &env,
                &dir.join("scenario.log"),
                &format!("  {} | ", t.name),
                minutes(asks.run_limit),
            )
            .map_err(|e| {
                if interrupt::interrupted() {
                    "interrupted".to_string()
                } else {
                    format!("the scenario did not run: {e:#}")
                }
            })
        }
    };
    let _ = tty.stop();
    if libvirt::is_running(&domain).unwrap_or(false) {
        shot("end.png");
    }
    let after = host_input()?;
    fs::write(dir.join("host-input-after.txt"), &after)?;
    let changes = scenario::input_changes(&before, &after);
    let (pass, reason) = scenario::verdict(
        ran.as_ref().map_err(String::as_str),
        &changes,
        asks.host_input,
    );

    if !keep {
        crate::stop_vm(catalog, t)?;
        // Nothing boots a test VM's disk again: the next test resets it.
        if t.instance == Instance::Test {
            for_target(t, catalog)?.drop_run();
        }
    }
    let took = t0.elapsed();
    fs::write(
        dir.join("verdict.txt"),
        format!(
            "{}\n{reason}\n{}\n",
            if pass { "PASS" } else { "FAIL" },
            clock(took)
        ),
    )?;
    Ok(Row {
        target: t.name.clone(),
        pass,
        took,
        reason,
        dir,
    })
}

fn clock(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

fn summary(rows: &[Row]) -> String {
    let mut cells = vec![[
        "TARGET".to_string(),
        "VERDICT".to_string(),
        "TIME".to_string(),
        "ARTIFACTS".to_string(),
        "REASON".to_string(),
    ]];
    for r in rows {
        cells.push([
            r.target.clone(),
            if r.pass { "PASS" } else { "FAIL" }.to_string(),
            clock(r.took),
            r.dir.display().to_string(),
            r.reason.clone(),
        ]);
    }
    let widths: Vec<usize> = (0..5)
        .map(|c| {
            cells
                .iter()
                .map(|r| r[c].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in cells {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell:w$}"))
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--local`'s build runs in `DISTROHOP_LOCAL_BUILD` within the scenario's limit, and
    /// a failed one gives the reason every target fails with. Each row: the script after
    /// a check of its directory, its limit, and Ok or the reason.
    #[test]
    fn local_build_outcome() {
        let _scripts = scenario::SCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join("local-build-test");
        let minute = minutes(1);
        let rows: [(&str, &str, Duration, Result<(), &str>); 4] = [
            ("built", "echo built local-abc\n", minute, Ok(())),
            (
                "failed with its reason and a build.log",
                "echo 'error[E0425]' > build.log\necho 'cargo build failed'\nexit 1\n",
                minute,
                Err("the local build failed: cargo build failed"),
            ),
            (
                "failed with no reason and no build.log",
                "exit 2\n",
                minute,
                Err("the local build failed: exited with code 2"),
            ),
            (
                "past its limit",
                "echo building\nsleep 30\necho built local-abc\n",
                Duration::from_secs(1),
                Err("the local build failed: ran past its 0 min limit; last said: building"),
            ),
        ];
        for (i, (row, body, limit, want)) in rows.into_iter().enumerate() {
            let scenario_dir = dir.join(i.to_string());
            let out = scenario_dir.join("local");
            fs::create_dir_all(&out).unwrap();
            let script = scenario_dir.join("local-build");
            let check = r#"[ "$(pwd -P)" = "$DISTROHOP_LOCAL_BUILD" ] || { echo "ran in $(pwd -P)"; exit 1; }"#;
            fs::write(&script, format!("#!/bin/sh\n{check}\n{body}")).unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            let out_abs = fs::canonicalize(&out).unwrap();
            let env = vec![
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                (
                    "DISTROHOP_LOCAL_BUILD".to_string(),
                    out_abs.display().to_string(),
                ),
            ];
            let got = local_build(&scenario_dir, &env, &scenario_dir, &out, limit);
            match (&got, want) {
                (Ok(()), Ok(())) => {}
                (Err(why), Err(w)) => assert_eq!(why, w, "{row}"),
                _ => panic!("{row}: got {got:?}, want {want:?}"),
            }
        }
    }
}
