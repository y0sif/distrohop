//! ssh into a guest as its test user, with the target's own key only: no
//! `~/.ssh` config, keys, agent or known_hosts.

use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail};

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
    fn command(&self) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.arg("-F")
            .arg("/dev/null")
            .arg("-i")
            .arg(&self.key)
            .args([
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "IdentityAgent=none",
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                "-o",
                "LogLevel=ERROR",
                "-o",
                "ConnectTimeout=3",
                "-o",
                "BatchMode=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=4",
                "-p",
            ])
            .arg(self.port.to_string())
            .arg(format!("{}@127.0.0.1", self.user));
        cmd
    }

    /// Runs `remote` (a shell command line) with no stdin.
    pub fn run(&self, remote: &str) -> Result<Reply> {
        let out = self
            .command()
            .arg(remote)
            .stdin(Stdio::null())
            .output()
            .context("running ssh")?;
        Ok(reply(out))
    }

    /// Runs `remote` and returns its stdout; fails when it fails.
    pub fn output(&self, remote: &str) -> Result<String> {
        match self.run(remote)? {
            Reply::Ran { ok: true, stdout } => Ok(stdout),
            Reply::Ran { ok: false, .. } => bail!("`{remote}` failed in the guest"),
            Reply::Unreachable => bail!("ssh to 127.0.0.1:{} failed", self.port),
        }
    }

    /// Runs a script with `bash -s`, fed on stdin; returns stdout and stderr together.
    pub fn script(&self, script: &str) -> Result<String> {
        let mut child = self
            .command()
            .arg("bash -s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("running ssh")?;
        child
            .stdin
            .take()
            .context("ssh stdin")?
            .write_all(script.as_bytes())?;
        let out = child.wait_with_output()?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        if out.status.code() == Some(255) {
            bail!("ssh to 127.0.0.1:{} failed: {}", self.port, text.trim());
        }
        Ok(text)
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

/// Quotes `s` for a POSIX shell.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}
