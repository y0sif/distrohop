//! What a scenario drives a running target with, besides `ssh`, `shot`, `stop` and
//! `run`: commands in the guest user's graphical session, an interactive
//! terminal, a terminal window on the guest's screen, a fake microphone, and key
//! presses. Each is a subcommand, so a scenario is a plain script.
//!
//! The interactive terminal is `ssh -tt` into the guest inside a private tmux
//! server (`tmux -L distrohop-<target>`, no config file): never the user's own
//! server. A scenario types into it and reads its screen; `distrohop stop` and the
//! test runner kill it.

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::desktop::{group, session_prelude};
use crate::interrupt;
use crate::libvirt;
use crate::ssh::{Ssh, sh_quote};
use crate::targets::Target;

/// Runs `line` (a shell command line, as `ssh` takes one) in the guest user's
/// graphical session, replacing this process: its output and exit code are the
/// command's.
pub fn session(t: &Target, ssh: &Ssh, line: &[String]) -> anyhow::Error {
    if line.is_empty() {
        return anyhow::anyhow!("give the command to run after `--`");
    }
    let remote = format!("{}{}", session_prelude(t), line.join(" "));
    ssh.exec(&[remote])
}

/// Window titles are put in shell words and Sway criteria as they are.
fn check_title(title: &str) -> Result<()> {
    if title.is_empty()
        || !title
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("a window title is letters, digits, '-' and '_' only");
    }
    Ok(())
}

/// Opens a terminal window titled `title` on the guest's screen, running `line`
/// with `sh -c`, and returns once the command runs and (where the desktop allows
/// asking) the window has the keyboard focus.
pub fn window(t: &Target, ssh: &Ssh, title: &str, line: &str) -> Result<()> {
    check_title(title)?;
    let d = &t.desktop;
    let pidfile = format!("/tmp/distrohop-window-{title}.pid");
    let cmd = format!("echo $$ > {pidfile}; exec sh -c {}", sh_quote(line));
    let focus = if d.focus.is_empty() {
        String::new()
    } else {
        format!(
            "i=0
until {focus}; do
  i=$((i+1)); [ $i -lt 50 ] || {{ echo \"window $title did not get the focus\" >&2; exit 1; }}
  sleep 0.2
done
",
            focus = group(&d.focus)
        )
    };
    // The terminal runs in a shell of its own in a new session, so all of it is detached.
    let terminal = format!("title=$1 cmd=$2\n{}", group(&d.terminal));
    let script = format!(
        "{prelude}title={title}
cmd={cmd}
rm -f {pidfile}
setsid -f bash -c {terminal} distrohop-terminal \"$title\" \"$cmd\" >/dev/null 2>&1 </dev/null
i=0
until [ -s {pidfile} ]; do
  i=$((i+1)); [ $i -lt 100 ] || {{ echo \"the terminal for window $title did not start its command\" >&2; exit 1; }}
  sleep 0.2
done
{focus}echo \"window $title open, command pid $(cat {pidfile})\"
",
        prelude = session_prelude(t),
        cmd = sh_quote(&cmd),
        terminal = sh_quote(&terminal),
    );
    let out = ssh
        .script(&script)
        .with_context(|| format!("opening window {title} failed"))?;
    print!("{out}");
    if !out.contains(&format!("window {title} open")) {
        bail!("opening window {title} failed");
    }
    Ok(())
}

/// The sink a scenario plays into; the fake microphone hears it.
pub const MIC_FEED: &str = "distrohop-mic-feed";

/// A fake microphone in the guest's PipeWire (through pipewire-pulse, so no extra
/// package): a null sink to play into, a source remapping its monitor as the
/// default input, and a second null sink as the default output, so an app's own
/// sounds do not reach the microphone. Both defaults are the user's choice in
/// WirePlumber, so they hold over a sound card's own (sound = "viewer"). Kept in the
/// user's PipeWire config, so it survives a restart of the same run. pipewire-pulse
/// restarts to load it, as a systemd user unit or an OpenRC user service.
pub fn mic_setup(ssh: &Ssh) -> Result<()> {
    let script = format!(
        r#"if systemctl --user cat pipewire-pulse.service >/dev/null 2>&1; then
  restart='systemctl --user restart pipewire-pulse.service'
elif rc-service --user -e pipewire-pulse 2>/dev/null; then
  restart='rc-service --user pipewire-pulse restart'
else
  echo "no pipewire-pulse in the guest (no systemd or OpenRC user service)" >&2; exit 1
fi
mkdir -p ~/.config/pipewire/pipewire-pulse.conf.d
cat > ~/.config/pipewire/pipewire-pulse.conf.d/90-distrohop-mic.conf <<'EOF'
# distrohop's fake microphone: play into {feed}; the default input
# distrohop-mic hears it. distrohop-speakers is the default output.
pulse.cmd = [
  {{ cmd = "load-module" args = "module-null-sink sink_name=distrohop-speakers sink_properties=device.description=distrohop-speakers" }}
  {{ cmd = "load-module" args = "module-null-sink sink_name={feed} sink_properties=device.description={feed}" }}
  {{ cmd = "load-module" args = "module-remap-source master={feed}.monitor source_name=distrohop-mic source_properties=device.description=distrohop-mic" }}
]
EOF
$restart >/dev/null
i=0
until pw-cli ls Node 2>/dev/null | grep -q 'node.name = "distrohop-mic"'; do
  i=$((i+1)); [ $i -lt 50 ] || {{ echo "the fake microphone did not appear in PipeWire" >&2; exit 1; }}
  sleep 0.2
done
pw-metadata -n default 0 default.configured.audio.source '{{ "name": "distrohop-mic" }}' Spa:String:JSON >/dev/null 2>&1
pw-metadata -n default 0 default.configured.audio.sink '{{ "name": "distrohop-speakers" }}' Spa:String:JSON >/dev/null 2>&1
echo "fake microphone ready: default input distrohop-mic hears {feed}"
"#,
        feed = MIC_FEED
    );
    let out = ssh
        .script(&script)
        .context("setting up the fake microphone failed")?;
    print!("{out}");
    if !out.contains("fake microphone ready") {
        bail!("setting up the fake microphone failed");
    }
    Ok(())
}

/// Plays a WAV into the fake microphone, inside the guest; returns when it ends.
/// With pw-play, or paplay where PipeWire is built without it (Gentoo without
/// USE=extra).
pub fn mic_play(ssh: &Ssh, wav: &Path) -> Result<()> {
    if !wav.is_file() {
        bail!("{} is not a file", wav.display());
    }
    ssh.put(wav, "/tmp/distrohop-play.wav")?;
    ssh.output(&format!(
        "if command -v pw-play >/dev/null; then pw-play --target {MIC_FEED} /tmp/distrohop-play.wav; \
         else paplay --device={MIC_FEED} /tmp/distrohop-play.wav; fi"
    ))
    .context("playing into the fake microphone (has `distrohop mic TARGET setup` run?)")?;
    Ok(())
}

/// Presses `keys` together in the guest (`virsh send-key`, Linux key names such as
/// KEY_LEFTCTRL KEY_S), as from its own keyboard.
pub fn key(t: &Target, keys: &[String]) -> Result<()> {
    if keys.is_empty() {
        bail!("give at least one key, e.g. KEY_ENTER");
    }
    let domain = t.domain();
    let mut args = vec!["send-key", domain.as_str()];
    args.extend(keys.iter().map(String::as_str));
    libvirt::run(&args).map(drop)
}

/// tmux on the private server `socket` (`distrohop-...`), never the user's own.
pub fn tmux(socket: &str) -> Command {
    let mut cmd = Command::new("tmux");
    // -f /dev/null: none of the user's tmux config; TMUX unset: never their server.
    // TMUX_TMPDIR unset: the same socket from a scenario (which has its own) and
    // from the runner or `stop`.
    cmd.env_remove("TMUX")
        .env_remove("TMUX_TMPDIR")
        .args(["-L", socket, "-f", "/dev/null"])
        .stdin(Stdio::null())
        // As virsh: the cleanup after a Ctrl+C closes the terminal.
        .process_group(0);
    cmd
}

/// Runs a tmux command on the private server `socket`; its stdout, or fails with its stderr.
pub fn tmux_run(socket: &str, args: &[&str]) -> Result<String> {
    let out = tmux(socket)
        .args(args)
        .output()
        .context("running tmux (is it installed?)")?;
    if !out.status.success() {
        bail!(
            "tmux {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Kills the private tmux server `socket` and removes its socket, which tmux leaves
/// behind.
pub fn tmux_kill(socket: &str) -> Result<()> {
    let path = tmux_run(socket, &["display-message", "-p", "#{socket_path}"]).unwrap_or_default();
    tmux_run(socket, &["kill-server"])?;
    let path = path.trim();
    if !path.is_empty() {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

/// The interactive terminal of a target: `ssh -tt` in a private tmux server.
pub struct Tty {
    pub socket: String,
}

const TTY_SESSION: &str = "tty";

impl Tty {
    /// The terminal of `t`'s VM: the server is named after its domain.
    pub fn new(t: &Target) -> Tty {
        Tty { socket: t.domain() }
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        tmux_run(&self.socket, args)
    }

    pub fn running(&self) -> bool {
        tmux(&self.socket)
            .args(["has-session", "-t", TTY_SESSION])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Starts the terminal: a shell in the guest user's graphical session, with
    /// TERM=xterm-256color, `cols` x `rows`. `log` gets everything the terminal
    /// shows, escapes included. Returns once the guest shell is about to start.
    pub fn start(
        &self,
        t: &Target,
        ssh: &Ssh,
        cols: u16,
        rows: u16,
        log: Option<&Path>,
    ) -> Result<()> {
        if self.running() {
            bail!(
                "{0}'s terminal is already running; `distrohop tty {0} stop` first",
                t.name
            );
        }
        let remote = format!(
            "{}export TERM=xterm-256color\nprintf 'distrohop: terminal ready\\n'\nexec \"${{SHELL:-sh}}\" -i",
            session_prelude(t)
        );
        let (cols, rows) = (cols.to_string(), rows.to_string());
        let mut args = vec![
            "new-session",
            "-d",
            "-s",
            TTY_SESSION,
            "-x",
            &cols,
            "-y",
            &rows,
            "ssh",
        ];
        let ssh_args = ssh.args(true);
        args.extend(ssh_args.iter().map(String::as_str));
        args.push(&remote);
        self.run(&args)?;
        self.run(&["set-option", "-t", TTY_SESSION, "remain-on-exit", "on"])?;
        if let Some(log) = log {
            if let Some(dir) = log.parent() {
                std::fs::create_dir_all(dir)?;
            }
            // pipe-pane runs its command with the default shell, the user's login shell.
            self.run(&["set-option", "-g", "default-shell", "/bin/sh"])?;
            let pipe = format!("cat >> {}", sh_quote(&log.to_string_lossy()));
            self.run(&["pipe-pane", "-t", TTY_SESSION, "-o", &pipe])?;
        }
        if self
            .wait(
                &["distrohop: terminal ready".to_string()],
                false,
                Duration::from_secs(30),
            )?
            .is_none()
        {
            let screen = self.screen(true).unwrap_or_default();
            let _ = self.stop();
            bail!(
                "the terminal did not reach the guest in 30 s:\n{}",
                screen.trim_end()
            );
        }
        Ok(())
    }

    fn require(&self) -> Result<()> {
        if !self.running() {
            bail!("no terminal is running; start one with `distrohop tty TARGET start`");
        }
        Ok(())
    }

    /// Types `text` as it is.
    pub fn type_text(&self, text: &str) -> Result<()> {
        self.require()?;
        self.run(&["send-keys", "-t", TTY_SESSION, "-l", text])
            .map(drop)
    }

    /// Presses keys by tmux's names: Enter, Space, Escape, BSpace, Tab, Up, Down,
    /// C-c, or a single character.
    pub fn keys(&self, keys: &[String]) -> Result<()> {
        self.require()?;
        if keys.is_empty() {
            bail!("give at least one key, e.g. Enter");
        }
        let mut args = vec!["send-keys", "-t", TTY_SESSION];
        args.extend(keys.iter().map(String::as_str));
        self.run(&args).map(drop)
    }

    /// The screen as text; `all` adds the scrollback.
    pub fn screen(&self, all: bool) -> Result<String> {
        self.require()?;
        let mut args = vec!["capture-pane", "-p", "-t", TTY_SESSION];
        if all {
            args.extend(["-S", "-"]);
        }
        self.run(&args)
    }

    fn dead(&self) -> bool {
        self.run(&["display-message", "-p", "-t", TTY_SESSION, "#{pane_dead}"])
            .map(|s| s.trim() == "1")
            .unwrap_or(true)
    }

    /// The line the cursor is on.
    fn cursor_line(&self) -> Result<String> {
        let y = self.run(&["display-message", "-p", "-t", TTY_SESSION, "#{cursor_y}"])?;
        let y = y.trim();
        self.run(&["capture-pane", "-p", "-t", TTY_SESSION, "-S", y, "-E", y])
    }

    /// Waits until the screen shows one of `texts` (each within one screen line);
    /// returns its index, or `None` after `timeout`. `at_cursor` looks at the
    /// cursor's line only: a prompt waiting for input, not an old one still on
    /// screen. Fails when the ssh behind the terminal has ended.
    pub fn wait(
        &self,
        texts: &[String],
        at_cursor: bool,
        timeout: Duration,
    ) -> Result<Option<usize>> {
        self.require()?;
        let t0 = Instant::now();
        loop {
            let seen = if at_cursor {
                self.cursor_line()?
            } else {
                self.screen(false)?
            };
            if let Some(i) = texts.iter().position(|t| seen.contains(t.as_str())) {
                return Ok(Some(i));
            }
            if self.dead() {
                bail!(
                    "the terminal's ssh has ended:\n{}",
                    self.screen(false)?.trim_end()
                );
            }
            if t0.elapsed() > timeout {
                return Ok(None);
            }
            interrupt::sleep(Duration::from_millis(200))?;
        }
    }

    /// Kills the private tmux server ([`tmux_kill`]); `true` when one was running.
    pub fn stop(&self) -> Result<bool> {
        let was = self.running();
        if was {
            tmux_kill(&self.socket)?;
        }
        Ok(was)
    }
}
