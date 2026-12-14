//! ssh into a guest as its guest user, with the target's own key only: no
//! `~/.ssh` config, keys, agent or known_hosts.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result, bail};

use crate::interrupt;

#[derive(Debug, Clone)]
pub struct Ssh {
    pub user: String,
    pub port: u16,
    pub key: PathBuf,
}

/// What a remote command came back with.
pub enum Reply {
    /// ssh itself failed (exit 255): the guest's sshd is not reachable yet.
    Unreachable,
    /// The command ran; its exit code and stdout.
    Ran { ok: bool, stdout: String },
}

impl Ssh {
    /// The ssh arguments up to the destination; `tty` forces a terminal (`-tt`).
    pub fn args(&self, tty: bool) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "-F".into(),
            "/dev/null".into(),
            "-i".into(),
            self.key.to_string_lossy().into_owned(),
        ];
        for opt in [
            "IdentitiesOnly=yes",
            "IdentityAgent=none",
            "StrictHostKeyChecking=no",
            "UserKnownHostsFile=/dev/null",
            "LogLevel=ERROR",
            "ConnectTimeout=3",
            "BatchMode=yes",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=4",
        ] {
            args.push("-o".into());
            args.push(opt.into());
        }
        if tty {
            args.push("-tt".into());
        }
        args.push("-p".into());
        args.push(self.port.to_string());
        args.push(format!("{}@127.0.0.1", self.user));
        args
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.args(self.args(false));
        cmd
    }

    /// Runs `remote` (a shell command line) with no stdin.
    pub fn run(&self, remote: &str) -> Result<Reply> {
        Ok(reply(interrupt::output(self.command().arg(remote), None)?))
    }

    /// Runs `remote` and returns its stdout; fails when it fails.
    pub fn output(&self, remote: &str) -> Result<String> {
        match self.run(remote)? {
            Reply::Ran { ok: true, stdout } => Ok(stdout),
            Reply::Ran { ok: false, .. } => bail!("`{remote}` failed in the guest"),
            Reply::Unreachable => bail!("ssh to 127.0.0.1:{} failed", self.port),
        }
    }

    /// Runs a script with `bash -s`, fed on stdin: whether it exited 0, and its
    /// stdout and stderr together. Fails when ssh fails.
    pub fn script_status(&self, script: &str) -> Result<(bool, String)> {
        let out = interrupt::output(self.command().arg("bash -s"), Some(script.as_bytes()))?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        if out.status.code() == Some(255) {
            bail!("ssh to 127.0.0.1:{} failed: {}", self.port, text.trim());
        }
        Ok((out.status.success(), text))
    }

    /// As [`Ssh::script_status`], and fails when the script fails.
    pub fn script(&self, script: &str) -> Result<String> {
        match self.script_status(script)? {
            (true, text) => Ok(text),
            (false, text) => bail!("a script in the guest failed:\n{}", text.trim_end()),
        }
    }

    /// Copies a host file to `remote` (a path the guest shell expands) through ssh's stdin.
    pub fn put(&self, local: &Path, remote: &str) -> Result<()> {
        let file =
            std::fs::File::open(local).with_context(|| format!("opening {}", local.display()))?;
        let out = self
            .command()
            .arg(format!("cat > {remote}"))
            .stdin(file)
            .output()
            .context("running ssh")?;
        if !out.status.success() {
            bail!(
                "copying {} to the guest failed: {}",
                local.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Replaces this process with ssh: an interactive login, or `args` run remotely
    /// with this terminal's stdin and stdout.
    pub fn exec(&self, args: &[String]) -> anyhow::Error {
        let err = self.command().args(args).exec();
        anyhow::Error::new(err).context("running ssh")
    }
}

fn reply(out: Output) -> Reply {
    if out.status.code() == Some(255) {
        return Reply::Unreachable;
    }
    Reply::Ran {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
    }
}

/// Shell that defines `S`, which runs a command as root with the guest user's sudo.
pub fn sudo_prelude(password: &str) -> String {
    format!(
        "S() {{ echo {} | sudo -S -p '' \"$@\"; }}\n",
        sh_quote(password)
    )
}

/// Quotes `s` for a POSIX shell.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}
