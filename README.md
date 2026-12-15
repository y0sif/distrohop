# distrohop

[![CI](https://github.com/y0sif/distrohop/actions/workflows/ci.yml/badge.svg)](https://github.com/y0sif/distrohop/actions/workflows/ci.yml)

Distro hop without reinstalling.

distrohop runs Linux distros and desktops in virtual machines (VMs) on your computer and resets
them in seconds. Its main use is testing an app on the Linux setups you don't run: boot a target,
install the app the way users do, run a scenario, check the result, reset. You can also boot a
desktop just to try it.

Each target is built once into a sealed base, a disk image that is never written again. Every run
boots a throwaway layer on top of it, so a reset only deletes that layer.

## Targets

A target is one distro with one desktop. distrohop comes with seven:

| Target | Distro | Desktop | Session | Built from |
|---|---|---|---|---|
| `arch-sway` | Arch Linux (rolling) | Sway | Wayland | bootc image |
| `arch-hyprland` | Arch Linux (rolling) | Hyprland | Wayland | bootc image |
| `fedora-kde` | Fedora 45 | KDE Plasma | Wayland | bootc image |
| `gentoo-sway` | Gentoo (rolling) | Sway | Wayland | installer ISO |
| `mint-cinnamon` | Linux Mint 22.3 | Cinnamon 6.6 | X11 | installer ISO |
| `nixos-gnome` | NixOS 26.11 | GNOME 51 | Wayland | installer ISO |
| `ubuntu-gnome` | Ubuntu 24.04.4 | GNOME 46 | Wayland | installer ISO |

A bootc image is an operating system packaged as a container image. distrohop builds it with
podman and installs it to a disk, in minutes. An installer ISO target installs the distro from
its own ISO, unattended, in about an hour.

Every target logs in to its desktop by itself as the user `tester`, password `tester`, who can
use sudo inside the VM.

Your own targets go in a `targets.toml` like this repo's (its header lists the fields), with
`recipes/` and `images/` next to it. Pass it with `--targets FILE` or `DISTROHOP_TARGETS=FILE`.

## Requirements

distrohop needs an x86_64 host running Arch Linux, or a distro that puts QEMU, its firmware
and passt where Arch does, with:

- KVM: a `/dev/kvm` your user can read and write.
- libvirt, used as your user through its session daemon (`qemu:///session`), so no root.
  `virsh -c qemu:///session list` should work.
- QEMU (`qemu-system-x86_64`, `qemu-img`), the OVMF UEFI firmware, and passt (the VMs'
  network). distrohop looks for them where Arch Linux puts them: `/usr/bin/` and
  `/usr/share/edk2/x64/OVMF_CODE.4m.fd`.
- `ssh`, `ssh-keygen`, `sha256sum` and `tmux`.
- For bootc image targets: rootless podman and [bcvk](https://github.com/bootc-dev/bcvk), which
  installs a bootc image to a disk.
- For installer ISO targets: `curl`, `xorriso` and `openssl`.
- To see a VM's screen: virt-manager or remote-viewer.

On Arch Linux:

```sh
sudo pacman -S libvirt qemu-system-x86 qemu-img edk2-ovmf passt podman openssh tmux curl libisoburn openssl
```

bcvk is in the AUR as `bootc-bcvk`.

Disk: a built base takes 6 to 18 GiB (`fedora-kde` is the largest; `distrohop ls` shows each),
plus the ISO or container images it was built from. Bases live in `~/.local/share/distrohop/`, downloads in `~/.cache/distrohop/`.
RAM: one VM runs at a time by default, with 4 GiB and 4 CPUs.

## Install

distrohop is one Rust binary. Install it with cargo (Rust 1.88 or newer):

```sh
cargo install --git https://github.com/y0sif/distrohop --locked
```

The binary carries the targets, their recipes and the built-in scenarios, so it needs no other
files.

<details>
<summary>From a checkout</summary>

```sh
git clone https://github.com/y0sif/distrohop
cd distrohop
cargo install --path . --locked
```

</details>

## Quick start

Build a target's base once, then boot it as often as you like:

```sh
distrohop build arch-sway   # minutes; an installer ISO target takes about an hour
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
`~/.local/state/distrohop/runs/`. `--on` takes several targets, comma-separated, and runs them in
turn.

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

- `example`: the one above, and the start for your own. Its `text` param sets the line it writes.
- `whisrs-dictation`: a real one, where distrohop began. It installs
  [whisrs](https://github.com/y0sif/whisrs), a dictation tool, the way its README says, runs its
  setup like a user, plays speech into a fake microphone and checks the text that arrives. Params:
  `backend` (`auto` or `uinput`) and `relogin` (`true` or `false`). With `--local CHECKOUT` it
  tests a whisrs checkout instead of the release.

### Your app's scenarios

Keep them in your app's repo, one directory each in `.distrohop/scenarios/<name>/`. From anywhere
in the repo, `distrohop test <name> --on TARGETS` finds the nearest one. Start each name with your
app's name, since the cache kept between runs is per name. To start, copy `scenarios/example/`
from this repo. A scenario with a built-in's name runs instead of the built-in one, and a
scenario given as a path (with a `/`) runs that directory.

| File | What it is |
|---|---|
| `run` | Required. The test, an executable run on the host. |
| `params` | Optional. One param per line: name, default, the allowed values when fixed (`true\|false`), what it does. `--param NAME=VALUE` sets one. |
| `local-build` | Optional. Builds the app from the checkout `--local` names, once, before any VM starts. `run` then installs that build. |
| `scenario.toml` | Optional. `run_limit` and `local_build_limit`, the minutes each may take (60 by default). `host_input = "fail"` fails a run when the host's input devices changed during it; by default (`"warn"`) the reason says so. |
| other files | Data `run` uses, next to it. Subdirectories are refused. |

`run` gets the target in `DISTROHOP_TARGET`, `DISTROHOP_DISTRO`, `DISTROHOP_VERSION`,
`DISTROHOP_DESKTOP`, `DISTROHOP_SESSION`, `DISTROHOP_USER` and `DISTROHOP_PASSWORD`; the binary
to call in `DISTROHOP`; where to save evidence in `DISTROHOP_ARTIFACTS`; a host cache kept
between runs in `DISTROHOP_CACHE`; and each param in `DISTROHOP_PARAM_<NAME>`. It runs with no
access to your desktop: no display, sound server, session bus or tmux. The full contract is the
comment at the top of [`src/scenario.rs`](src/scenario.rs).

`test --keep` leaves the last target's VM running so you can look at it. A test refuses while a
listed target's own VM runs; `--force` shuts that VM down first.

## Settings

Settings are optional, in `~/.config/distrohop/config.toml`, and differ for you and for tests:
sound, clipboard, USB redirection, memory, CPUs, how many VMs may run at once, and what to do when
none is free.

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
