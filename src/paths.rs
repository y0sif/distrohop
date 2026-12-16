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
use std::path::{Path, PathBuf};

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
    let dir = PathBuf::from(format!("/tmp/distrohop-{}", uid()?));
    private_dir(&dir)?;
    Ok(dir)
}

/// `$XDG_RUNTIME_DIR/distrohop` (the VM lock, a scenario's tmux), else a private
/// directory under the temp dir.
pub fn runtime_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(d) if d.is_absolute() => d.join("distrohop"),
        _ => {
            let dir = std::env::temp_dir().join(format!("distrohop-{}", uid()?));
            private_dir(&dir)?;
            return Ok(dir);
        }
    };
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Makes `dir`, in a directory others share like /tmp, a directory only the user can
/// enter. Refuses whatever is there already that is not a directory of the user's (a link
/// to one included).
fn private_dir(dir: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("creating {}", dir.display()));
        }
        _ => {}
    }
    let m = fs::symlink_metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
    let (uid, owner) = (uid()?, m.uid());
    if !m.is_dir() || owner != uid {
        let t = m.file_type();
        let what = if t.is_symlink() {
            "a link"
        } else if t.is_dir() {
            "a directory"
        } else if t.is_file() {
            "a file"
        } else {
            "a special file"
        };
        let fix = if owner == uid {
            "remove it"
        } else {
            "only root can remove it, or a reboot"
        };
        bail!(
            "{} is {what} owned by uid {owner}, not a directory of yours (uid {uid}): {fix}",
            dir.display()
        );
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// Each row: what is at the path first, then the error, if `private_dir` refuses it.
    /// Another user's directory takes root to make, so no row has one.
    #[test]
    fn private_dir_refuses_what_is_not_the_users_directory() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-scratch/private-dir");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("ours")).unwrap();
        type Make = fn(&Path) -> std::io::Result<()>;
        let rows: [(&str, Make, Option<&str>); 4] = [
            ("new", |_| Ok(()), None),
            (
                "ours, open to all",
                |p| fs::DirBuilder::new().mode(0o755).create(p),
                None,
            ),
            ("a link to ours", |p| symlink("ours", p), Some("is a link")),
            ("a file", |p| fs::write(p, ""), Some("is a file")),
        ];
        for (row, make, want) in rows {
            let dir = base.join(row);
            make(&dir).unwrap_or_else(|e| panic!("{row}: {e}"));
            match (private_dir(&dir), want) {
                (Ok(()), None) => {
                    let m = fs::symlink_metadata(&dir).unwrap();
                    assert!(m.is_dir() && m.mode() & 0o777 == 0o700, "{row}: {m:?}");
                }
                (Err(e), Some(want)) => assert!(format!("{e}").contains(want), "{row}: {e}"),
                (got, want) => panic!("{row}: got {got:?}, want {want:?}"),
            }
        }
    }
}
