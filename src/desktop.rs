//! When is a target's desktop up, and the per-run session settings.
//!
//! Each desktop is a file, `desktops/<name>.toml` ([`Desktop`] has its keys), built in
//! or next to a targets file ([`crate::targets`]).
//!
//! A desktop counts as up when the guest user has a logind session of the
//! target's type (wayland or x11), the desktop's main process runs as that user,
//! and the desktop's own check answers (GNOME: Shell's version on D-Bus; Sway: an
//! active output on its IPC socket). A desktop answers before it draws (GNOME by
//! about 2 s), so for desktops with `frame_check` the wait goes on until a
//! screenshot is no longer the dark boot screen. A desktop that stays dark gets
//! its `wake` once, then the same wait again.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::image;
use crate::interrupt;
use crate::libvirt;
use crate::ssh::{Reply, Ssh, sh_quote, sudo_prelude};
use crate::targets::{Session, Target};

/// One `desktops/<name>.toml`. The shell keys lose their trailing whitespace.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Desktop {
    /// The file's name.
    #[serde(skip)]
    pub name: String,
    /// 1 to 99, never changed: the last two digits of the ssh port of every target
    /// composed with it ([`crate::targets`]).
    pub number: u16,
    /// The session of a target composed with it.
    pub session: Session,
    /// The session's main process, run by the guest user.
    pub process: String,
    /// Shell run over plain ssh, without the session's environment, once the process
    /// is up: exits non-zero until the desktop answers, and sets `detail` for the report.
    pub answers: String,
    /// Shell that exports additional session variables before the display check.
    /// On OpenRC it gets the main process environment, without assuming which
    /// child process started first.
    #[serde(default)]
    pub session_env: String,
    /// Also wait for a frame that is not the boot splash.
    #[serde(default = "yes")]
    pub frame_check: bool,
    /// Shell run over plain ssh, with `S` (sudo) defined, when the screen is still dark
    /// after the frame wait: makes the desktop draw. Empty: nothing to try.
    #[serde(default)]
    pub wake: String,
    /// Run in the session (its environment, as [`session_prelude`] gives it) after
    /// every boot, whoever uses the VM: what distrohop itself relies on.
    #[serde(default)]
    pub per_boot: String,
    /// Run in the session after [`Desktop::per_boot`] when the settings ask for
    /// desktop tweaks (`desktop_tweaks`, on for tests): nothing idles, blanks or locks.
    /// Changes that live in the run's disk only.
    #[serde(default)]
    pub tweaks: String,
    /// Run in the session last, after [`Desktop::per_boot`] and the tweaks, each on its
    /// own whatever the others returned: make the desktop read the files they wrote.
    /// Last, so a reload that fails (a service not on D-Bus yet, which reads its files
    /// when it starts) skips no write.
    #[serde(default)]
    pub reload: Vec<String>,
    /// Shell that opens a terminal window titled `$title` running `sh -c "$cmd"`; run
    /// with the session's environment, detached, in a `bash` of its own.
    pub terminal: String,
    /// Shell that exits 0 once the window titled `$title` has the keyboard focus,
    /// giving it the focus if it can. Empty when the desktop lets no client do
    /// that; a window opened from the session gets the focus there.
    #[serde(default)]
    pub focus: String,
}

fn yes() -> bool {
    true
}

impl Desktop {
    /// The desktop `name` from the text of its file.
    pub fn parse(name: &str, text: &str) -> Result<Desktop> {
        let mut d: Desktop = toml::from_str(text)?;
        d.name = name.to_string();
        let shell = [
            &mut d.process,
            &mut d.answers,
            &mut d.session_env,
            &mut d.wake,
            &mut d.per_boot,
            &mut d.tweaks,
            &mut d.terminal,
            &mut d.focus,
        ];
        for s in shell.into_iter().chain(d.reload.iter_mut()) {
            s.truncate(s.trim_end().len());
        }
        if !(1..=99).contains(&d.number) {
            bail!("number {} is outside 1..=99", d.number);
        }
        for (key, value) in [
            ("process", &d.process),
            ("answers", &d.answers),
            ("terminal", &d.terminal),
        ] {
            if value.is_empty() {
                bail!("{key} is empty");
            }
        }
        Ok(d)
    }

    /// A `pgrep -x` pattern for the main process: its name, or the name it runs under on
    /// NixOS, where makeWrapper starts `.<name>-wrapped` (the kernel keeps 15 bytes of it).
    pub fn process_pattern(&self) -> String {
        let wrapped: String = format!(".{}-wrapped", self.process)
            .chars()
            .take(15)
            .collect();
        format!("{}|{}", self.process, wrapped.replace('.', "\\."))
    }
}

/// A desktop file's shell `s` as one command: a `# comment` in it can't take in what
/// follows, and `&&`, `||` and redirections apply to all of its lines. It exits as `s`
/// does; an `s` of only comments does nothing.
pub fn group(s: &str) -> String {
    format!("{{ :\n{s}\n}}")
}

/// Shell that gives what follows it the guest user's graphical session, as a
/// terminal opened in that session has it: the environment the session's systemd
/// user manager holds (WAYLAND_DISPLAY or DISPLAY, D-Bus, XDG_CURRENT_DESKTOP,
/// SWAYSOCK on Sway; desktops put it there for the apps and services they start),
/// or with no user manager (OpenRC) the environment of the desktop or its first
/// child. The desktop can export extra variables with `session_env`. The session
/// has its proper type and no trace of ssh. Fails when there is no display.
pub fn session_prelude(t: &Target) -> String {
    let (child, extra) = if t.desktop.session_env.is_empty() {
        (
            r#"distrohop_pid=$(pgrep -u "$(id -u)" -o -P "${distrohop_pid:-0}" || echo "$distrohop_pid")"#,
            String::new(),
        )
    } else {
        ("", format!("{} || exit 1\n", group(&t.desktop.session_env)))
    };
    format!(
        r#"distrohop_keep() {{
  case ${{1%%=*}} in
    HOME|PATH|SHELL|USER|LOGNAME|PWD|OLDPWD|SHLVL|MAIL|TERM|_) return 1 ;;
    # One process's own: a connected socket (Sway gives swaybar one), launch tokens.
    WAYLAND_SOCKET|XDG_ACTIVATION_TOKEN|DESKTOP_STARTUP_ID) return 1 ;;
    *[!A-Za-z0-9_]*|'') return 1 ;;
  esac
}}
if distrohop_env=$(systemctl --user show-environment 2>/dev/null); then
  distrohop_from='systemctl --user show-environment'
  # Values come shell-escaped.
  while IFS= read -r l; do
    distrohop_keep "$l" && eval "export $l"
  done <<DISTROHOP_ENV
$distrohop_env
DISTROHOP_ENV
else
  distrohop_pid=$(pgrep -u "$(id -u)" -xo {pattern})
  {child}
  distrohop_from="the {name} session environment (no systemd user manager)"
  # Values come raw, one per NUL-ended line.
  while IFS= read -r l; do
    distrohop_keep "$l" && export "$l"
  done <<DISTROHOP_ENV
$(tr '\0' '\n' 2>/dev/null < "/proc/${{distrohop_pid:-0}}/environ")
DISTROHOP_ENV
fi
unset SSH_CLIENT SSH_CONNECTION SSH_TTY distrohop_env distrohop_pid
unset -f distrohop_keep
export XDG_SESSION_TYPE={session}
{extra}if [ -z "${{WAYLAND_DISPLAY:-}}${{DISPLAY:-}}" ]; then
  echo "distrohop: $(id -un) has no graphical session (no WAYLAND_DISPLAY or DISPLAY in $distrohop_from)" >&2
  exit 1
fi
unset distrohop_from
"#,
        pattern = sh_quote(&t.desktop.process_pattern()),
        name = t.desktop.process,
        session = t.session,
    )
}

fn probe_script(t: &Target) -> String {
    let user = sh_quote(&t.user);
    format!(
        "sid=''
for s in $(loginctl list-sessions --no-legend | awk -v u={user} '$3==u {{print $1}}'); do
  if [ \"$(loginctl show-session \"$s\" -p Type --value)\" = {session} ]; then sid=$s; break; fi
done
[ -n \"$sid\" ] || exit 1
state=$(loginctl show-session \"$sid\" -p State --value)
distrohop_pid=$(pgrep -u {user} -xo {pattern}) || exit 1
# On OpenRC the compositor may have a private dbus-run-session bus.
# The SSH login cannot discover it at /run/user/UID/bus.
if [ -z \"${{DBUS_SESSION_BUS_ADDRESS:-}}\" ]; then
  distrohop_bus=$(tr '\\0' '\\n' < /proc/$distrohop_pid/environ | sed -n 's/^DBUS_SESSION_BUS_ADDRESS=//p')
  if [ -n \"$distrohop_bus\" ]; then export DBUS_SESSION_BUS_ADDRESS=\"$distrohop_bus\"; fi
fi
{answers} || exit 1
echo \"$detail, {session} session $sid $state\"",
        session = t.session,
        pattern = sh_quote(&t.desktop.process_pattern()),
        answers = group(&t.desktop.answers),
    )
}

/// How long a boot took, from the moment the domain was started.
pub struct Ready {
    pub ssh: Duration,
    pub answered: Duration,
    pub on_screen: Option<Duration>,
    /// It drew only after its `wake`.
    pub woken: bool,
    pub detail: String,
}

impl Ready {
    /// The time the desktop was up: on screen when that was checked.
    pub fn up(&self) -> Duration {
        self.on_screen.unwrap_or(self.answered)
    }

    pub fn describe(&self) -> String {
        let mut s = format!(
            "ssh {}, {} at {}",
            secs(self.ssh),
            self.detail,
            secs(self.answered)
        );
        if let Some(t) = self.on_screen {
            s.push_str(&format!(", on screen at {}", secs(t)));
            if self.woken {
                s.push_str(" after a wake (dark until then)");
            }
        }
        s
    }
}

pub fn secs(d: Duration) -> String {
    format!("{:.1} s", d.as_secs_f64())
}

/// Waits for the desktop of a started domain, then applies the per-boot settings, and
/// the desktop tweaks when `tweaks`. `scratch` is a directory for screenshots.
pub fn wait_ready(
    t: &Target,
    ssh: &Ssh,
    started: Instant,
    scratch: &Path,
    timeout: Duration,
    tweaks: bool,
) -> Result<Ready> {
    let d = &t.desktop;
    let domain = t.domain();
    let script = probe_script(t);
    let mut ssh_at = None;
    let (answered, detail) = loop {
        if !libvirt::is_running(&domain)? {
            bail!("{domain} stopped while booting");
        }
        let elapsed = started.elapsed();
        if let Reply::Ran { ok, stdout } = ssh.run(&script)? {
            ssh_at.get_or_insert(elapsed);
            if ok {
                break (started.elapsed(), stdout.trim().to_string());
            }
        }
        if elapsed > timeout {
            let shot = scratch.join("no-desktop.png");
            let _ = image::shot(&domain, &scratch.join("frame.img"), &shot);
            bail!(
                "no {} desktop {} after start (ssh {}); screenshot: {}; the VM is still \
                 running (`distrohop stop {}`)",
                d.name,
                secs(timeout),
                if ssh_at.is_some() {
                    "up"
                } else {
                    "never answered"
                },
                shot.display(),
                t.name
            );
        }
        interrupt::sleep(Duration::from_secs(2))?;
    };
    let mut on_screen = None;
    let mut woken = false;
    if d.frame_check {
        on_screen = wait_frame(&domain, scratch, started)?;
        if on_screen.is_none() && !d.wake.is_empty() {
            let wake = format!("{}{}\n", sudo_prelude(&t.password), group(&d.wake));
            match ssh.script(&wake) {
                Ok(_) => {
                    on_screen = wait_frame(&domain, scratch, started)?;
                    woken = on_screen.is_some();
                }
                Err(e) => {
                    interrupt::check()?;
                    eprintln!("warning: waking the dark screen failed: {e:#}");
                }
            }
        }
        if on_screen.is_none() {
            eprintln!(
                "warning: the desktop answered but the screen still looks like the boot splash"
            );
        }
    }
    let writes: Vec<String> = [
        d.per_boot.as_str(),
        if tweaks { d.tweaks.as_str() } else { "" },
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .map(group)
    .collect();
    let steps: Vec<String> = (!writes.is_empty())
        .then(|| writes.join(" && "))
        .into_iter()
        .chain(d.reload.iter().filter(|s| !s.is_empty()).map(|s| group(s)))
        .map(|s| format!("{s} || rc=1\n"))
        .collect();
    if !steps.is_empty()
        && let Err(e) = ssh.output(&format!(
            "{}rc=0\n{}exit $rc\n",
            session_prelude(t),
            steps.concat()
        ))
    {
        interrupt::check()?;
        eprintln!("warning: per-boot desktop settings failed: {e:#}");
    }
    Ok(Ready {
        ssh: ssh_at.unwrap_or(answered),
        answered,
        on_screen,
        woken,
        detail,
    })
}

/// Screenshots every 0.5 s until most of the frame is lit; `None` after 20 s.
fn wait_frame(domain: &str, scratch: &Path, started: Instant) -> Result<Option<Duration>> {
    let file = scratch.join("frame.img");
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(20) {
        libvirt::screenshot(domain, &file)?;
        let lit = image::lit_fraction(&image::load(&file)?);
        if lit > 0.5 {
            let _ = std::fs::remove_file(&file);
            return Ok(Some(started.elapsed()));
        }
        interrupt::sleep(Duration::from_millis(500))?;
    }
    let _ = std::fs::remove_file(&file);
    Ok(None)
}

#[cfg(test)]
mod tests {
    /// The pattern matches the main process's name, or the kernel's 15-byte comm of
    /// NixOS's `.<name>-wrapped`, dots escaped: one row per built-in desktop file.
    #[test]
    fn process_pattern_matches_the_wrapped_comm() {
        let rows = [
            ("cinnamon", "cinnamon|\\.cinnamon-wrapp"),
            ("cosmic", "cosmic-comp|\\.cosmic-comp-wr"),
            ("gnome", "gnome-shell|\\.gnome-shell-wr"),
            ("hyprland", "Hyprland|\\.Hyprland-wrapp"),
            ("i3", "i3|\\.i3-wrapped"),
            ("kde", "plasmashell|\\.plasmashell-wr"),
            ("ratspace", "ratspace|\\.ratspace-wrapp"),
            ("sway", "sway|\\.sway-wrapped"),
            ("xfce", "xfce4-session|\\.xfce4-session-"),
        ];
        let catalog = crate::targets::Catalog::load(None).unwrap();
        let got: Vec<(&str, String)> = catalog
            .desktops()
            .map(|d| (d.name.as_str(), d.process_pattern()))
            .collect();
        let want: Vec<(&str, String)> = rows.iter().map(|(n, p)| (*n, p.to_string())).collect();
        assert_eq!(got, want, "one row per desktop file, in name order");
    }

    /// A private bus is discoverable from a desktop process even over plain SSH.
    #[test]
    fn probe_finds_private_session_bus() {
        let catalog = crate::targets::Catalog::load(None).unwrap();
        let mut target = catalog.get("gentoo-xfce").unwrap().clone();
        let mut desktop =
            super::Desktop::parse("xfce", include_str!("../desktops/xfce.toml")).unwrap();
        desktop.answers = r#"detail="$DBUS_SESSION_BUS_ADDRESS""#.into();
        target.desktop = desktop.into();
        // /proc/$$/environ retains the original environment after unset.
        let script = format!(
            r#"unset DBUS_SESSION_BUS_ADDRESS
pgrep() {{ echo $$; }}
loginctl() {{
  case "$1 $4" in
    list-sessions*) echo '1 1000 tester' ;;
    *Type) echo x11 ;;
    *State) echo active ;;
  esac
}}
{}"#,
            super::probe_script(&target)
        );
        let out = std::process::Command::new("bash")
            .args(["-c", &script])
            .env_clear()
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/private")
            .output()
            .unwrap();
        assert_eq!(out.stdout, b"unix:path=/private, x11 session 1 active\n");
    }

    /// The session hook can supply a missing display or reject a stale one.
    #[test]
    fn session_env_runs_before_checking_the_display() {
        let catalog = crate::targets::Catalog::load(None).unwrap();
        let mut target = catalog.get("arch-sway").unwrap().clone();
        for (hook, manager, expected) in [
            ("export WAYLAND_DISPLAY=live", "return 1", Some("live")),
            ("false", "echo WAYLAND_DISPLAY=stale", None),
            ("", "echo WAYLAND_DISPLAY=default", Some("default")),
            ("true", "return 1", None),
        ] {
            let mut desktop =
                super::Desktop::parse("sway", include_str!("../desktops/sway.toml")).unwrap();
            desktop.session_env = hook.into();
            target.desktop = desktop.into();
            let script = format!(
                "systemctl() {{ {manager}; }}\npgrep() {{ echo $$; }}\n{}printf %s \"$WAYLAND_DISPLAY\"",
                super::session_prelude(&target)
            );
            let out = std::process::Command::new("bash")
                .args(["-c", &script])
                .env_clear()
                .output()
                .unwrap();
            let got = out
                .status
                .success()
                .then(|| String::from_utf8(out.stdout).unwrap());
            assert_eq!(got.as_deref(), expected, "{hook} with {manager}");
        }
    }

    /// A desktop file's snippet, grouped, is one command that exits as the snippet does,
    /// through the bash the guest runs it in. Each row: the snippets, joined by `&&`
    /// after grouping, then what bash prints and its exit code.
    #[test]
    fn group_runs_a_snippet_as_one_command() {
        let rows: [(&str, &[&str], &str, i32); 5] = [
            (
                "only a comment",
                &["# nothing to turn off", "echo next"],
                "next\n",
                0,
            ),
            ("empty", &["", "echo next"], "next\n", 0),
            (
                "a trailing comment, then another snippet",
                &["echo one # the first", "echo two"],
                "one\ntwo\n",
                0,
            ),
            ("several lines", &["echo one\necho two"], "one\ntwo\n", 0),
            (
                "a failing last line",
                &["echo one\nfalse", "echo two"],
                "one\n",
                1,
            ),
        ];
        for (row, snippets, out, code) in rows {
            let script: Vec<String> = snippets.iter().map(|s| super::group(s)).collect();
            let got = std::process::Command::new("bash")
                .arg("-c")
                .arg(script.join(" && "))
                .output()
                .unwrap_or_else(|e| panic!("{row}: {e}"));
            assert_eq!(
                (
                    String::from_utf8_lossy(&got.stdout).as_ref(),
                    got.status.code()
                ),
                (out, Some(code)),
                "{row}: {}",
                String::from_utf8_lossy(&got.stderr)
            );
        }
    }
}
