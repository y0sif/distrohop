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
- Mint disk recipe: Ubiquity in automatic mode (`automatic-ubiquity`), its preseed appended to
  the initrd as `/preseed.cfg`; the late script (`success_command`) installs openssh-server,
  which Mint lacks.
- Mint recipe, no updater at boot (`recipes/mint-cinnamon/late.sh.in`):
  - apt-daily and apt-daily-upgrade timers disabled, `APT::Periodic` set to 0;
  - mintupdate's automation timers (upgrade, autoremove) disabled (they already are on Mint);
  - Update Manager's autostart off for the test user, as Startup Applications does it: a whole
    copy of the entry with `X-GNOME-Autostart-enabled=false` (cinnamon-session ignores a bare
    `Hidden=true` copy);
  - fwupd-refresh timer disabled.
- Mint keeps casper installed: `casper-md5check.service` fails on every boot, so the system is
  `degraded`. Stock; left alone.
- GNOME blanks and locks after 5 min idle: turn it off per run in the overlay. Cinnamon too, its
  display sleeps after 30 min and X's own screensaver blanks after 10 min. Cinnamon's power
  button asks what to do: per run it shuts down, or `distrohop stop` waits 2 min, then kills.
- GNOME Shell 46 can stall dark at start when a keyboard appears: see `wake` in `src/desktop.rs`.
