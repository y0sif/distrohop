# distrohop: agent guide

distrohop switches Linux distros and desktops in a VM, and resets them in seconds. Its main use is
testing an app on the Linux setups its developer doesn't run: boot a target, install the app the
way users do, run a scenario, check the result, reset. A real-machine "hop" mode comes later.

One Rust binary. It shells out to `podman`, `bcvk`, `virsh`, `qemu-img`, `xorriso`, `ssh`,
`curl` and `openssl` instead of linking libvirt. Everything runs rootless in `qemu:///session`.

## Build and check

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## How it works

- **Targets** are listed in `targets.toml`: a distro, a desktop, and a backend.
- **Two backends** behind one trait; they differ only in how the base qcow2 is made:
  - `bootc`: an OCI image built with podman from layered Containerfiles in `images/` (distro
    base, then desktop, then the test kit), installed by `bcvk to-disk`. Never run a domain
    `bcvk libvirt run` makes: it has SPICE audio and an ssh forward on every interface.
  - `disk`: distros bootc can't host (Ubuntu, Mint, Gentoo/Artix with OpenRC, NixOS). An
    unattended install from the distro's ISO (recipe in `recipes/<target>/`).
- Either way the base is booted once and sealed read-only with its UEFI variables file. Each
  run boots a throwaway qcow2 overlay in distrohop's own domain XML; reset deletes the overlay.
- **Bases** are built by `distrohop build` and kept under `$XDG_DATA_HOME/distrohop` (6 to 13 GB
  each). Downloads (ISOs) are cached under `$XDG_CACHE_HOME/distrohop`.
- **Scenarios** live in `scenarios/<name>/`: a script run against a booted target plus host-side
  checks. The runner resets the target, snapshots the host's `/proc/bus/input/devices`, runs the
  scenario, and fails the run if the snapshot changed.

The spike this tool grew from, with every measurement and gotcha:
`~/Projects/whisrs/.claude/spikes/os-control/` (`FINDINGS.md`, `notes/`, `ubuntu/`).

## Safety rules (never break these)

- No sudo on the host. sudo inside a guest is fine.
- No audio: no `<sound>` device in any domain, `<audio type='none'/>`. Check every domain XML.
- No window on the user's screen unless they run `distrohop view` themselves. Domains are
  headless by default; screenshots come from `virsh screenshot`.
- Never pass host input devices to a guest. Never let a guest's uinput reach the host.
- Forwarded ports and SPICE listen on 127.0.0.1 only.
- One VM at a time, 4 GiB, unless the user asks for more.
- Never write to a sealed base disk or its UEFI variables file.
- Never test hop mode on the user's machine.

## Gotchas

- `qemu-img`: call `/usr/bin/qemu-img`. An old Android SDK `qemu-img` comes first on this
  machine's PATH.
- libvirt refuses `virsh define` for an existing name without the same `<uuid>`: reuse it.
- Image layers can't write `/etc/hostname` (podman mounts its own in every build step); the
  bootc first boot sets it. Arch layers upgrade with `pacman -Syu --ignore linux`: Bootcrew built
  the initramfs for the base image's kernel.
- Ubuntu disk recipe: boot the base once before sealing (cloud-init installs snaps on first
  boot), disable systemd-networkd, mark gnome-initial-setup done for the test user.
- GNOME blanks and locks after 5 min idle: turn it off per run in the overlay.
