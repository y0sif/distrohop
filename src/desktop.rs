//! When is a target's desktop up, and the per-run session settings.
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

use anyhow::{Context, Result, bail};

use crate::image;
use crate::interrupt;
use crate::libvirt;
use crate::ssh::{Reply, Ssh, sh_quote, sudo_prelude};
use crate::targets::Target;

pub struct Desktop {
    pub name: &'static str,
    /// The session's main process, run by the guest user.
    pub process: &'static str,
    /// Shell run once the process is up: exits non-zero until the desktop answers,
    /// and sets `detail` for the report.
    pub answers: &'static str,
    /// Also wait for a frame that is not the boot splash.
    pub frame_check: bool,
    /// Shell run, with `S` (sudo) defined, when the screen is still dark after the
    /// frame wait: makes the desktop draw. Empty: nothing to try.
    pub wake: &'static str,
    /// Run in the session (its environment, as [`session_prelude`] gives it) after
    /// every boot, whoever uses the VM: what distrohop itself relies on.
    pub per_boot: &'static str,
    /// Run in the session after [`Desktop::per_boot`] when the settings ask for
    /// desktop tweaks (`desktop_tweaks`, on for tests): nothing idles, blanks or locks.
    /// Changes that live in the run's disk only.
    pub tweaks: &'static str,
    /// Run in the session last, after [`Desktop::per_boot`] and the tweaks, each on its
    /// own whatever the others returned: make the desktop read the files they wrote.
    /// Last, so a reload that fails (a service not on D-Bus yet, which reads its files
    /// when it starts) skips no write.
    pub reload: &'static [&'static str],
    /// Shell that opens a terminal window titled `$title` running `sh -c "$cmd"`,
    /// detached; run with the session's environment.
    pub terminal: &'static str,
    /// Shell that exits 0 once the window titled `$title` has the keyboard focus,
    /// giving it the focus if it can. Empty when the desktop lets no client do
    /// that; a window opened from the session gets the focus there.
    pub focus: &'static str,
}

const DESKTOPS: &[Desktop] = &[
    Desktop {
        name: "gnome",
        process: "gnome-shell",
        answers: "v=$(gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell \
                  --method org.freedesktop.DBus.Properties.Get org.gnome.Shell ShellVersion 2>/dev/null) || exit 1\n\
                  detail=\"GNOME Shell $(printf '%s' \"$v\" | tr -dc '0-9.')\"",
        frame_check: true,
        // GNOME Shell 46 can stall before its first frame when a keyboard appears
        // while it starts (an app's uinput keyboard at login): the output is on but
        // empty, and input goes nowhere, until that keyboard is gone. Leaving its VT
        // and coming back makes it set the mode again and draw.
        wake: "vt=$(S fgconsole) && S chvt $((vt == 3 ? 4 : 3)) && sleep 1 && S chvt \"$vt\"",
        per_boot: "",
        // GNOME blanks and locks after 5 min idle; a test run must not. Upstream GNOME
        // starts in the overview, where keys go to its search and not to a window opened
        // later: leave it when it is open (Ubuntu's starts on the desktop).
        tweaks: "gsettings set org.gnome.desktop.session idle-delay 0 && \
                  gsettings set org.gnome.desktop.screensaver lock-enabled false && \
                  if gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell \
                  --method org.freedesktop.DBus.Properties.Get org.gnome.Shell OverviewActive | \
                  grep -q true; then gdbus call --session --dest org.gnome.Shell \
                  --object-path /org/gnome/Shell --method org.freedesktop.DBus.Properties.Set \
                  org.gnome.Shell OverviewActive '<false>' >/dev/null; fi",
        reload: &[],
        terminal: "gnome-terminal --title=\"$title\" -- sh -c \"$cmd\"",
        // GNOME Shell takes no focus requests from clients (Shell.Eval is locked
        // since GNOME 41); a window launched from the session gets the focus.
        focus: "",
    },
    Desktop {
        name: "sway",
        process: "sway",
        // The IPC socket is $SWAYSOCK in the session: sway-ipc.<uid>.<pid>.sock.
        answers: "pid=$(pgrep -u \"$(id -u)\" -xo sway) && \
                  sock=\"/run/user/$(id -u)/sway-ipc.$(id -u).$pid.sock\" && \
                  swaymsg -s \"$sock\" -r -t get_outputs 2>/dev/null | grep -Eq '\"active\": ?true' || exit 1\n\
                  detail=\"Sway $(swaymsg -s \"$sock\" -r -t get_version | \
                  sed -n 's/.*\"human_readable\": *\"\\([^\"]*\\)\".*/\\1/p')\"",
        frame_check: true,
        wake: "",
        per_boot: "",
        // Sway has no idle blanking or lock unless configured.
        tweaks: "",
        reload: &[],
        terminal: "foot --title=\"$title\" -- sh -c \"$cmd\"",
        focus: "swaymsg \"[title=\\\"^$title\\$\\\"] focus\" >/dev/null 2>&1",
    },
    Desktop {
        name: "cinnamon",
        process: "cinnamon",
        answers: "v=$(gdbus call --session --dest org.Cinnamon --object-path /org/Cinnamon \
                  --method org.freedesktop.DBus.Properties.Get org.Cinnamon CinnamonVersion 2>/dev/null) || exit 1\n\
                  detail=\"Cinnamon $(printf '%s' \"$v\" | tr -dc '0-9.')\"",
        frame_check: true,
        wake: "",
        // The power button (`distrohop stop`) asks what to do, and nobody answers: it
        // shuts down instead.
        per_boot: "gsettings set org.cinnamon.settings-daemon.plugins.power button-power shutdown",
        // Cinnamon starts its screensaver (blank, then lock) after 5 min idle, its
        // power plugin puts the display to sleep after 30 min, and the X server's own
        // screensaver, left on, blanks it after 10 min.
        tweaks: "gsettings set org.cinnamon.desktop.session idle-delay 0 && \
                  gsettings set org.cinnamon.desktop.screensaver lock-enabled false && \
                  gsettings set org.cinnamon.settings-daemon.plugins.power sleep-display-ac 0 && \
                  xset s off",
        reload: &[],
        terminal: "gnome-terminal --title=\"$title\" -- sh -c \"$cmd\"",
        focus: "",
    },
    Desktop {
        name: "kde",
        process: "plasmashell",
        // KWin's version is Plasma's.
        answers: "gdbus call --session --dest org.kde.plasmashell --object-path /PlasmaShell \
                  --method org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1 || exit 1\n\
                  v=$(gdbus call --session --dest org.kde.KWin --object-path /KWin \
                  --method org.kde.KWin.supportInformation 2>/dev/null | grep -o 'KWin version: [0-9.]*')\n\
                  detail=\"Plasma $(printf '%s' \"$v\" | tr -dc '0-9.')\"",
        frame_check: true,
        wake: "",
        // The power button (`distrohop stop`) opens the logout screen, which waits for an
        // answer: it shuts down instead.
        per_boot: "kwriteconfig6 --file powerdevilrc --group AC --group SuspendAndShutdown \
                   --key PowerButtonAction 8",
        // Plasma dims the screen and locks it after 5 min idle and turns it off after 10
        // (Powerdevil's AC profile, the one a VM gets).
        tweaks: "kwriteconfig6 --file kscreenlockerrc --group Daemon --key Autolock false && \
                  kwriteconfig6 --file kscreenlockerrc --group Daemon --key LockOnResume false && \
                  kwriteconfig6 --file powerdevilrc --group AC --group Display \
                  --key DimDisplayWhenIdle false && \
                  kwriteconfig6 --file powerdevilrc --group AC --group Display \
                  --key TurnOffDisplayWhenIdle false",
        // The screen locker (in KWin, up when the desktop answers) and Powerdevil (it may
        // not be on D-Bus yet) read their config again when asked.
        reload: &[
            "gdbus call --session --dest org.freedesktop.ScreenSaver --object-path /ScreenSaver \
             --method org.kde.screensaver.configure >/dev/null",
            "gdbus call --session --dest org.kde.Solid.PowerManagement \
             --object-path /org/kde/Solid/PowerManagement \
             --method org.kde.Solid.PowerManagement.refreshStatus >/dev/null",
        ],
        // Konsole's window caption starts with the tab title, then a space.
        terminal: "konsole -p tabtitle=\"$title\" -e sh -c \"$cmd\"",
        // KWin's window runner finds the window by its caption. A search that ends in one
        // of its action words (close, min, max, shade, ...; translated in a translated
        // session) asks for that action and keeps what comes before the word, a prefix of
        // the title, so the window still matches, with the id "<action>_<window>". Run
        // takes the action from the id: 0_ activates.
        focus: "id=$(gdbus call --session --dest org.kde.KWin --object-path /WindowsRunner \
                --method org.kde.krunner1.Match \"$title\" 2>/dev/null | \
                grep -o \"'[0-9]*_{[^}]*}', '$title \" | head -n 1 | cut -d\"'\" -f2) && \
                [ -n \"$id\" ] && gdbus call --session --dest org.kde.KWin \
                --object-path /WindowsRunner --method org.kde.krunner1.Run \"0_${id#*_}\" '' \
                >/dev/null",
    },
    Desktop {
        name: "hyprland",
        process: "Hyprland",
        // hyprctl -i 0: the user's first Hyprland instance, found in $XDG_RUNTIME_DIR/hypr.
        answers: "hyprctl -i 0 -j monitors 2>/dev/null | grep -q '\"name\"' || exit 1\n\
                  detail=\"Hyprland $(hyprctl -i 0 -j version | \
                  sed -n 's/^ *\"version\": *\"\\([^\"]*\\)\".*/\\1/p')\"",
        frame_check: true,
        wake: "",
        per_boot: "",
        // Hyprland has no idle blanking or lock unless hypridle runs. The config it writes at
        // the first login shows a warning bar over the top of the screen until its
        // `autogenerated` line is gone.
        tweaks: "if grep -qs '^hl.config({ autogenerated = true })' ~/.config/hypr/hyprland.lua; then \
                  sed -i '/^hl.config({ autogenerated = true })/d' ~/.config/hypr/hyprland.lua && \
                  hyprctl reload >/dev/null; fi",
        reload: &[],
        terminal: "kitty --title \"$title\" sh -c \"$cmd\"",
        // `hyprctl dispatch` takes Lua, as Hyprland's config does; it answers ok even when
        // no window matches.
        focus: "hyprctl dispatch \"hl.dsp.focus({window = \\\"title:^$title\\$\\\"})\" >/dev/null 2>&1; \
                hyprctl -j activewindow | grep -q \"\\\"title\\\": \\\"$title\\\"\"",
    },
];

impl Desktop {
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

pub fn lookup(name: &str) -> Result<&'static Desktop> {
    DESKTOPS
        .iter()
        .find(|d| d.name == name)
        .with_context(|| format!("no readiness check for desktop {name:?} yet"))
}

/// Shell that gives what follows it the guest user's graphical session, as a
/// terminal opened in that session has it: the environment the session's systemd
/// user manager holds (WAYLAND_DISPLAY or DISPLAY, D-Bus, XDG_CURRENT_DESKTOP,
/// SWAYSOCK on Sway; desktops put it there for the apps and services they start),
/// or with no user manager (OpenRC) the environment of the oldest process the
/// desktop's main process started; the session type, and no trace of ssh. Fails
/// when there is no graphical session.
pub fn session_prelude(t: &Target) -> String {
    let (process, pattern) = lookup(&t.desktop)
        .map(|d| (d.process, d.process_pattern()))
        .unwrap_or_default();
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
  distrohop_pid=$(pgrep -u "$(id -u)" -o -P "${{distrohop_pid:-0}}" || echo "$distrohop_pid")
  distrohop_from="the environment of the first process {name} started (no systemd user manager)"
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
if [ -z "${{WAYLAND_DISPLAY:-}}${{DISPLAY:-}}" ]; then
  echo "distrohop: $(id -un) has no graphical session (no WAYLAND_DISPLAY or DISPLAY in $distrohop_from)" >&2
  exit 1
fi
unset distrohop_from
"#,
        pattern = sh_quote(&pattern),
        name = process,
        session = t.session,
    )
}

fn probe_script(d: &Desktop, t: &Target) -> String {
    let user = sh_quote(&t.user);
    format!(
        "sid=''
for s in $(loginctl list-sessions --no-legend | awk -v u={user} '$3==u {{print $1}}'); do
  if [ \"$(loginctl show-session \"$s\" -p Type --value)\" = {session} ]; then sid=$s; break; fi
done
[ -n \"$sid\" ] || exit 1
state=$(loginctl show-session \"$sid\" -p State --value)
pgrep -u {user} -x {pattern} >/dev/null || exit 1
{answers}
echo \"$detail, {session} session $sid $state\"",
        session = t.session,
        pattern = sh_quote(&d.process_pattern()),
        answers = d.answers,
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
    let d = lookup(&t.desktop)?;
    let domain = t.domain();
    let script = probe_script(d, t);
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
                t.desktop,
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
            let wake = format!("{}{}", sudo_prelude(&t.password), d.wake);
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
    let writes: Vec<&str> = [d.per_boot, if tweaks { d.tweaks } else { "" }]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    let steps: Vec<String> = (!writes.is_empty())
        .then(|| writes.join(" && "))
        .into_iter()
        .chain(d.reload.iter().map(|r| r.to_string()))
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
    use super::*;

    /// The pattern matches the main process's name, or the kernel's 15-byte comm of
    /// NixOS's `.<name>-wrapped`, dots escaped: one row per desktop.
    #[test]
    fn process_pattern_matches_the_wrapped_comm() {
        let rows = [
            ("gnome", "gnome-shell|\\.gnome-shell-wr"),
            ("sway", "sway|\\.sway-wrapped"),
            ("cinnamon", "cinnamon|\\.cinnamon-wrapp"),
            ("kde", "plasmashell|\\.plasmashell-wr"),
            ("hyprland", "Hyprland|\\.Hyprland-wrapp"),
        ];
        assert_eq!(rows.len(), DESKTOPS.len(), "one row per desktop");
        for (name, want) in rows {
            let d = lookup(name).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            assert_eq!(d.process_pattern(), want, "{name}");
        }
    }
}
