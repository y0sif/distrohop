# distrohop: agent guide

distrohop switches Linux distros and desktops in a VM, and resets them in seconds. Its main use is
testing an app on the Linux setups its developer doesn't run: boot a target, install the app the
way users do, run a scenario, check the result, reset. A real-machine "hop" mode comes later.

One Rust binary. It shells out to `podman`, `bcvk`, `virsh`, `passt`, `qemu-img`, `xorriso`,
`ssh`, `tmux`, `curl` and `openssl` instead of linking libvirt. Everything runs rootless in
`qemu:///session`.

## Build and check

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## How it works

- **Targets** are listed in `targets.toml`: a distro, a desktop, and a backend.
- **Backends** build a target's base: `bootc` and `disk` in `src/backend/`; every target runs
  on the shared path in `src/backend/sealed.rs`. Where bases, runs and logs live: `src/paths.rs`.
- **Scenarios** live in `scenarios/<name>/`, embedded like `images/` (list each file in
  `EMBEDDED_SCENARIOS`, `src/targets.rs`). The contract is in `src/scenario.rs`; `distrohop test`
  is in `src/runner.rs`.

## Safety rules (never break these)

- No sudo on the host. sudo inside a guest is fine.
- No audio: no `<sound>` device in any domain, `<audio type='none'/>`. Check every domain XML.
- No window on the user's screen unless they run `distrohop view` themselves. Domains are
  headless by default; screenshots come from `virsh screenshot`.
- Never pass host input devices to a guest. Never let a guest's uinput reach the host.
- Sound only inside a guest: a scenario plays into the guest's fake microphone (`distrohop mic`).
- The interactive terminal is a private tmux server (`tmux -L distrohop-<target> -f /dev/null`),
  never the user's own server.
- Forwarded ports and SPICE listen on 127.0.0.1 only. No guest reaches the host's 127.0.0.1: its
  network is distrohop's passt (`src/libvirt.rs`). Never run a domain `bcvk libvirt run` makes.
- One VM at a time (`src/onevm.rs`), 4 GiB, unless the user asks for more.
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
- Ubuntu recipe: no updater runs at boot; how, in `recipes/ubuntu-gnome/user-data.in`.
- Mint recipe: no updater runs at boot; how, in `recipes/mint-cinnamon/late.sh.in`.
- Mint boots `degraded`: stock `casper-md5check.service` fails every boot; leave it.
- Gentoo recipe: the Handbook's install, no updater at boot; in `recipes/gentoo-sway/install.sh.in`.
- NixOS recipe: typed on the ISO's serial console (`Typed`, `src/backend/disk.rs`); in `recipes/nixos-gnome/`.
- OpenRC guests have no systemd user manager: see `session_prelude` and `mic_setup`.
- GNOME and Cinnamon blank, lock or sleep when idle: off per run (`per_run`, `src/desktop.rs`).
- GNOME Shell 46 can stall dark at start when a keyboard appears: see `wake` in `src/desktop.rs`.
