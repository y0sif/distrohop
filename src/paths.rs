//! Where distrohop keeps things.
//!
//! Per target, under `$XDG_DATA_HOME/distrohop/<target>/`:
//! `base/` the sealed base (never written after the seal), `key/` the target's ssh
//! key, `run/` the throwaway state of the current run, `build/` the files a build
//! makes on the way, `logs/` console logs and build logs.
//! Downloads go to `$XDG_CACHE_HOME/distrohop/`, the artifacts of `distrohop test`
//! runs to `$XDG_STATE_HOME/distrohop/runs/`, the VM lock and passt's sockets to
//! `$XDG_RUNTIME_DIR/distrohop/`.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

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

pub fn uid() -> Result<u32> {
    Ok(fs::metadata("/proc/self")
        .context("reading /proc/self")?
        .uid())
}

/// `$XDG_RUNTIME_DIR/distrohop` (the VM lock, passt's sockets), else a private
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

/// The directories of one target.
#[derive(Debug, Clone)]
pub struct TargetDirs {
    pub base: PathBuf,
    pub key: PathBuf,
    pub run: PathBuf,
    pub build: PathBuf,
    pub logs: PathBuf,
}

impl TargetDirs {
    pub fn new(target: &str) -> Result<TargetDirs> {
        let root = data_root()?.join(target);
        Ok(TargetDirs {
            base: root.join("base"),
            key: root.join("key"),
            run: root.join("run"),
            build: root.join("build"),
            logs: root.join("logs"),
        })
    }

    /// The private key of the target's ssh key pair (`.pub` next to it).
    pub fn ssh_key(&self) -> PathBuf {
        self.key.join("id_ed25519")
    }

    /// Present while `distrohop view` has asked for a console; `stop` removes it.
    pub fn console_marker(&self) -> PathBuf {
        self.run.join("console")
    }
}
