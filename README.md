# distrohop

[![CI](https://github.com/y0sif/distrohop/actions/workflows/ci.yml/badge.svg)](https://github.com/y0sif/distrohop/actions/workflows/ci.yml)

Distro hop without reinstalling.

distrohop runs Linux distros and desktops in virtual machines (VMs) on your computer and resets
them in seconds. Its main use is testing an app on the Linux setups you don't run: boot a target,
install the app the way users do, run a scenario, check the result, reset.

![distrohop switches between Arch Sway, Arch Hyprland and Fedora KDE Plasma, then runs the same test on all three. All pass.](https://raw.githubusercontent.com/y0sif/distrohop/main/demo/demo.gif)

You can also try a distro for a while. Each target has a sealed base disk you build once.
The VM saves changes in a layer on top. `reset` or a rebuild discards that layer, so
distrohop is best suited to testing apps rather than daily use.

## Targets

A target pairs one distro with one desktop. Run `distrohop ls` to see the combinations.
`verified` means the catalog maintainers tested the target. `available` means it has an
install plan you can try. Unavailable pairs are listed with the reason. The BASE column
shows what you've built locally.

For example, `distrohop build arch-ratspace` installs Arch Linux with Ratspace as the
Wayland compositor. Use `distrohop run arch-ratspace` to boot it. The same desktop can
run on several distros without a separate image definition for each pair. All six use
the same [Ratspace release](https://github.com/orhun/ratspace/releases/tag/v0.6.0)
and verify the archive's SHA-256 before installation.

| Backend | Distros | How the base is built |
|---|---|---|
| `bootc` | Arch Linux (rolling), Fedora 45 | Podman builds a container image with the desktop, then bcvk installs it to disk. |
| `disk` | Gentoo (rolling), Linux Mint 22.3, NixOS 26.11, Ubuntu 24.04.4 | The distro's installer runs unattended in a VM with the selected desktop settings. |

Wayland desktops are COSMIC, GNOME, Hyprland, KDE Plasma, Ratspace and Sway. Cinnamon,
i3 and Xfce use X11. Each built-in target logs in automatically as `tester`, password
`tester`, with sudo inside the VM.

Your own targets, distros and desktops go in a `targets.toml` like [this repo's](targets.toml)
(its header lists the fields), with `desktops/`, `recipes/` and `images/` next to it. Pass it
with `--targets FILE` or `DISTROHOP_TARGETS=FILE`: it adds to the built-in ones, and wins over
those of the same name. An explicit target takes priority, followed by a dedicated
desktop layer or recipe, then the built-in [install plan](src/composition.rs). A
custom target can also supply a combination listed as unavailable.

## Requirements

distrohop runs on x86_64 Linux hosts. It needs:

- KVM: a `/dev/kvm` your user can read and write.
- libvirt's session daemon, as your user (no root): `virsh -c qemu:///session list` should work.
- QEMU (`qemu-system-x86_64`, `qemu-img`), the OVMF UEFI firmware and passt (the VMs' network),
  where Arch, Fedora, Debian, Ubuntu and openSUSE put them or your [settings](#settings) say.
- `ssh`, `ssh-keygen`, `sha256sum` and `tmux`.
- For `bootc` targets: rootless podman, [bcvk](https://github.com/bootc-dev/bcvk) and virtiofsd.
- For `disk` targets: `curl`, `xorriso` and `openssl`.
- To see a VM's screen: virt-manager or remote-viewer.

On Arch Linux (bcvk is in the AUR as `bootc-bcvk`):

```sh
sudo pacman -S libvirt qemu-desktop edk2-ovmf passt podman openssh tmux curl libisoburn openssl virt-manager
```

Elsewhere, libvirt, QEMU, the firmware and passt are Fedora's `libvirt-daemon-driver-qemu
libvirt-client qemu-system-x86-core qemu-img edk2-ovmf passt` and Ubuntu's `libvirt-daemon
libvirt-clients qemu-system-x86 qemu-utils ovmf passt`; QEMU, the firmware and passt are Debian's
`qemu-system-x86 qemu-utils ovmf passt` and openSUSE's `qemu-x86 qemu-img qemu-ovmf-x86_64 passt`.
For `bootc` targets, Fedora has `bcvk` and `virtiofsd`, Ubuntu `virtiofsd`. Ubuntu 24.04's
passt can't carry the VMs' network and its virtiofsd is too old for bcvk: set a current
[passt](https://passt.top) as `[host] passt`, and give `distrohop build` a current virtiofsd in its
environment as `VIRTIOFSD_BIN`.

Disk: a built base takes 6 to 18 GiB in `~/.local/share/distrohop/` (`distrohop ls` shows each),
plus the ISO (in `~/.cache/distrohop/`) or container images it was built from.
RAM: one VM runs at a time by default, with 4 GiB and 4 CPUs.

## Install

distrohop is one binary that carries the targets, their files and the built-in scenarios, so it
needs no other files. The release binary is static and runs on any x86_64 Linux:

```sh
curl -fLO https://github.com/y0sif/distrohop/releases/latest/download/distrohop-linux-x86_64.tar.gz
tar -xzf distrohop-linux-x86_64.tar.gz distrohop
install -Dm755 distrohop ~/.local/bin/distrohop
```

<details>
<summary>Arch Linux (AUR) and cargo</summary>

The AUR packages pull in what distrohop always needs, and list what bootc and disk targets add
as optional dependencies. cargo needs Rust 1.88 or newer.

```sh
yay -S distrohop        # the latest release
yay -S distrohop-git    # the main branch
cargo install distrohop --locked
cargo install --git https://github.com/y0sif/distrohop --locked   # the main branch
```

</details>

## Quick start

Build a target's base once, then boot it as often as you like:

```sh
distrohop build arch-sway   # once per target: downloads and installs it
distrohop run arch-sway     # boots and waits for the desktop
distrohop view arch-sway    # opens its screen in virt-manager
distrohop ssh arch-sway     # a shell in the VM as tester
distrohop reset arch-sway   # throws the last run away and boots fresh
distrohop stop arch-sway
distrohop ls                # every target, its base and its VM
```

`run` keeps the disk of the last run; `reset` starts again from the base. `view` shows the screen
over SPICE, a remote display protocol, and boots the target first when it is not running.

Then test something on it:

```sh
distrohop test example --on arch-sway
```

This boots a test VM of its own, opens a terminal window on the desktop that writes a line to a
file, reads the file back over ssh, saves a screenshot and stops the VM. It ends with PASS or FAIL
for each target, the reason, and the directory with its logs and screenshots, under
`~/.local/state/distrohop/runs/`. Use `--on` with comma-separated targets to run them in turn.

Add `--report markdown` to save a local `report.md` beside the run's `summary.txt` for sharing.
It lists the scenario, the build ID when available, and each target's result and duration.
It leaves out paths, parameter values, logs and reasons.

## Scenarios

A scenario is a directory with an executable `run` that tests one thing on a booted target. `run`
runs on the host and drives the VM with distrohop's own commands:

| Command | What it does in a running target |
|---|---|
| `ssh TARGET -- CMD` | runs a command as the guest user |
| `session TARGET -- CMD` | runs a command in the user's graphical session |
| `window TARGET -- CMD` | opens a terminal window on the screen, running a command |
| `tty TARGET ...` | an interactive terminal: start, type, press keys, wait for text, read the screen |
| `key TARGET KEY_LEFTCTRL KEY_S` | presses keys together, by Linux key name |
| `mic TARGET ...` | a fake microphone: set it up, play a WAV file into it |
| `shot TARGET FILE` | saves a screenshot as PNG |

`distrohop stop` then `distrohop run` restarts the VM on the same disk. The scenario's `run` exits
0 for PASS and anything else for FAIL, and the last line it prints is the reason.

Built-in scenarios:

- [`example`](scenarios/example/): the one above, and the start for your own. Its `text` param
  sets the line it writes.
- `whisrs-dictation`: a real one. It installs
  [whisrs](https://github.com/y0sif/whisrs), a dictation tool, the way its README says, runs its
  setup like a user, plays speech into a fake microphone and checks the text that arrives. Params:
  `backend` (`auto` or `uinput`) and `relogin` (`true` or `false`). With `--local CHECKOUT` it
  tests a whisrs checkout instead of the release.

### Your app's scenarios

Keep them in your app's repo, one directory each in `.distrohop/scenarios/<name>/`. From anywhere
in the repo, `distrohop test <name> --on TARGETS` finds the nearest one. Start each name with your
app's name, since the cache kept between runs is per name. A scenario with a built-in's name
runs instead of the built-in one, and a scenario given as a path (with a `/`) runs that directory.

| File | What it is |
|---|---|
| `run` | Required. The test, an executable run on the host. |
| `params` | Optional. One param per line: name, default, the allowed values when fixed (`true\|false`), what it does. `--param NAME=VALUE` sets one. |
| `local-build` | Optional. Builds the app from the checkout `--local` names, once, before any VM starts. `run` then installs that build. |
| `scenario.toml` | Optional. `run_limit` and `local_build_limit`, the minutes each may take (60 by default). `host_input = "fail"` fails a run when the host's input devices changed during it; by default (`"warn"`) the reason says so. |
| other files | Data `run` uses, next to it. Subdirectories are refused. |

`run` gets the target, the params and where to save evidence in `DISTROHOP_*` variables, and no
access to your desktop: no display, sound server, session bus or tmux. The full contract is the
comment at the top of [`src/scenario.rs`](src/scenario.rs).

`test --keep` leaves the last target's VM running so you can look at it. A test refuses while a
listed target's own VM runs; `--force` shuts that VM down first.

## Settings

Settings are optional, in `~/.config/distrohop/config.toml`, and differ for you and for tests:
sound, clipboard, USB redirection, memory, CPUs, how many VMs may run at once, what to do when
none is free, and where QEMU, its firmware and passt are.

```sh
distrohop config --help        # every key, its values and defaults
distrohop config arch-sway     # the values a target gets, and where each comes from
```

`--set SECTION.KEY=VALUE` on `run`, `reset`, `view`, `test` or `config` changes one for that
command only.

## Safety

distrohop runs as your user and keeps its VMs away from your host:

- It never uses sudo on the host.
- Ports and displays listen on 127.0.0.1 only. A VM reaches nothing on your host's 127.0.0.1
  but its DNS resolver.
- No host device is passed to a VM. A USB device goes in only through a viewer's redirection
  slots, when you pick it there.
- Sound passes between a VM and your host only through a SPICE viewer you open. With none open,
  nothing is heard.
- It checks each VM against these rules as it defines it and after it boots, and refuses or
  stops one that breaks them.
- It never writes to a sealed base.

## License

MIT. See [LICENSE](LICENSE). Working on distrohop itself: [AGENTS.md](AGENTS.md).
