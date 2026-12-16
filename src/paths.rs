//! Where distrohop keeps things.
//!
//! Per target, under `$XDG_DATA_HOME/distrohop/<target>/`:
//! `base/` the sealed base (never written after the seal), `key/` the target's ssh
//! key, `run/` the throwaway state of the target's own run, `run-test/` that of its
//! test VM ([`Instance::Test`]), `build/` the files a build makes on the way, `logs/`
//! console logs and build logs.
//! The settings file is `$XDG_CONFIG_HOME/distrohop/config.toml` ([`crate::config`]).
//! Downloads go to `$XDG_CACHE_HOME/distrohop/`, the artifacts of `distrohop test`
//! runs to `$XDG_STATE_HOME/distrohop/runs/`, the VM lock to `$XDG_RUNTIME_DIR/distrohop/`,
//! passt's sockets to `/tmp/distrohop-<uid>/` ([`passt_dir`]).

use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::targets::{Instance, Target};

fn xdg(var: &str, fallback: &str) -> Result<PathBuf> {
    if let Some(v) = std::env::var_os(var) {
        let p = PathBuf::from(v);
        if p.is_absolute() {
            return Ok(p);
        }
    }
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => Ok(PathBuf::from(home).join(fallback)),
        _ => bail!("neither {var} nor HOME is set"),
    }
}

pub fn data_root() -> Result<PathBuf> {
    Ok(xdg("XDG_DATA_HOME", ".local/share")?.join("distrohop"))
}

pub fn cache_root() -> Result<PathBuf> {
    Ok(xdg("XDG_CACHE_HOME", ".cache")?.join("distrohop"))
}

pub fn state_root() -> Result<PathBuf> {
    Ok(xdg("XDG_STATE_HOME", ".local/state")?.join("distrohop"))
}

pub fn config_root() -> Result<PathBuf> {
    Ok(config_home()?.join("distrohop"))
}

/// `$XDG_CONFIG_HOME`, else `~/.config`.
pub fn config_home() -> Result<PathBuf> {
    xdg("XDG_CONFIG_HOME", ".config")
}

pub fn uid() -> Result<u32> {
    Ok(fs::metadata("/proc/self")
        .context("reading /proc/self")?
        .uid())
}

/// `/tmp/distrohop-<uid>`, private: passt's sockets and pid files. AppArmor's passt
/// profile (Debian, Ubuntu) lets passt write in /tmp and the home directory only, SELinux's
/// (Fedora) in /tmp and the runtime directory but not below the home directory.
pub fn passt_dir() -> Result<PathBuf> {
    let uid = uid()?;
    let dir = PathBuf::from(format!("/tmp/distrohop-{uid}"));
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("creating {}", dir.display()));
        }
        _ => {}
    }
    // /tmp is shared: not another user's directory, or a link.
    let m = fs::symlink_metadata(&dir).with_context(|| format!("reading {}", dir.display()))?;
    if !m.is_dir() || m.uid() != uid {
        bail!("{} is not a directory of yours", dir.display());
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// `$XDG_RUNTIME_DIR/distrohop` (the VM lock, a scenario's tmux), else a private
/// directory under the temp dir.
pub fn runtime_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(d) if d.is_absolute() => d.join("distrohop"),
        _ => std::env::temp_dir().join(format!("distrohop-{}", uid()?)),
    };
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// The directories of one target's VM: `run` and `console_log` are its instance's.
#[derive(Debug, Clone)]
pub struct TargetDirs {
    pub base: PathBuf,
    pub key: PathBuf,
    pub run: PathBuf,
    pub build: PathBuf,
    pub logs: PathBuf,
    /// The serial console's log of a run.
    pub console_log: PathBuf,
    root: PathBuf,
}

impl TargetDirs {
    /// The directories of `t`'s VM ([`Target::instance`]).
    pub fn of(t: &Target) -> Result<TargetDirs> {
        let root = data_root()?.join(&t.name);
        let (run, console) = match t.instance {
            Instance::Main => ("run", "console.log"),
            Instance::Test => ("run-test", "console-test.log"),
        };
        Ok(TargetDirs {
            base: root.join("base"),
            key: root.join("key"),
            run: root.join(run),
            build: root.join("build"),
            logs: root.join("logs"),
            console_log: root.join("logs").join(console),
            root,
        })
    }

    /// The run's disk: an overlay on the sealed base.
    pub fn overlay(&self) -> PathBuf {
        self.run.join("overlay.qcow2")
    }

    /// The private key of the target's ssh key pair (`.pub` next to it).
    pub fn ssh_key(&self) -> PathBuf {
        self.key.join("id_ed25519")
    }

    /// The run directories of every instance.
    pub fn all_runs(&self) -> [PathBuf; 2] {
        [self.root.join("run"), self.root.join("run-test")]
    }
}
