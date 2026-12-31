# distrohop: agent guide

What distrohop is, its targets, requirements and use: `README.md`. A real-machine "hop" mode
comes later.

One Rust binary. It shells out to `podman`, `bcvk`, `virsh`, `passt`, `qemu-img`, `xorriso`,
`ssh`, `tmux`, `curl` and `openssl` instead of linking libvirt. Everything runs rootless in
`qemu:///session`.

## Build and check

The gate, which CI (`.github/workflows/ci.yml`) runs on every pull request and push to main:
```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## Release

Bump `version` in `Cargo.toml` (and `Cargo.lock`), merge, tag `vX.Y.Z` on main and push the tag.
`.github/workflows/release.yml` builds the static musl binary, fails unless the tag is `v` + that
version, and drafts a release with `distrohop-linux-x86_64.tar.gz` and `SHA256SUMS`: add the notes,
publish. Then `cargo publish`, and update the AUR's `distrohop` (`pkgver`, the tag archive's
`sha256sums`, `makepkg --printsrcinfo > .SRCINFO`); `distrohop-git` follows the tags by itself.

## How it works

- **Targets**: `src/targets.rs` combines distros from `targets.toml` with `desktops/<name>.toml`.
  Built-in install plans live in `src/composition.rs` and `src/composition/`. An explicit target
  or matching image layer takes priority. Register desktop, recipe and image files in `EMBEDDED_FILES`.
- **Backends** build a target's base: `bootc` and `disk` in `src/backend/`; every target runs
  on the shared path in `src/backend/sealed.rs`. Where bases, runs and logs live: `src/paths.rs`.
- **Scenarios**: built-in ones in `scenarios/<name>/`, embedded like `images/` (list each file in
  `EMBEDDED_SCENARIOS`), an app's in its repo's `.distrohop/scenarios/<name>/`. Lookup and contract:
  `src/scenario.rs`; `distrohop test` is in `src/runner.rs`, on a test VM of its own.
- **Settings** differ by use (a person, or a test): `src/config.rs`; the key reference is
  `distrohop config --help`.

## Product invariants (enforced in code, for every user)

- No sudo on the host. sudo inside a guest is fine.
- Ports and SPICE listen on 127.0.0.1 only. A guest reaches the host's 127.0.0.1 only for DNS
  (port 53, `passt_args`): its network is distrohop's passt. Never run a domain `bcvk libvirt run` makes.
- No host device passthrough (hostdev, evdev, input-linux, usb-host); USB only through spicevmc
  slots a SPICE client fills. A guest's uinput never reaches the host.
- Host audio only through a SPICE client: a sound card has spice audio, nothing else.
- `check_domain` (`src/libvirt.rs`) checks every domain against these rules.
- [host] paths are trusted as given: `check_domain` reads only the XML, not what they run.
- Never write to a sealed base disk or its UEFI variables file.
- The interactive terminal is a private tmux server (`tmux -L <domain> -f /dev/null`), never
  the user's own.

## Rules for agents

- Never open a viewer: `distrohop view` only with `--uri`, never virt-manager or remote-viewer.
- Keep the defaults (one VM at a time, 4 GiB) unless the user asks. Never edit the user's
  `config.toml`: use `DISTROHOP_CONFIG=<file>`, never `XDG_CONFIG_HOME` (a libvirt session
  daemon virsh starts keeps its domains there).
- Never test hop mode on the user's machine.

## Gotchas

- QEMU, passt and the firmware come from `src/tools.rs`, never PATH alone (an Android SDK's qemu-img).
- libvirt refuses `virsh define` for an existing name without the same `<uuid>`: reuse it.
- Image layers can't write `/etc/hostname` (podman mounts its own in every build step); the
  bootc first boot sets it. Arch layers upgrade with `pacman -Syu --ignore linux`: Bootcrew built
  the initramfs for the base image's kernel. Its pacman.conf skips `/usr/share/doc` (NoExtract).
- Fedora's bootc image differs from a plain install (read-only `/usr/local` and `/opt`, groups
  in `/usr/lib/group`): see `images/fedora/Containerfile`. Fedora layers keep `/var/log`'s
  directories (why: `images/fedora-kde/Containerfile`).
- A desktop layer says in its Containerfile what it changes from stock (popups), and why.
- Ubuntu disk recipe: boot the base once before sealing (cloud-init installs snaps on first
  boot), disable systemd-networkd, mark gnome-initial-setup done for the guest user.
- Ubuntu recipe: no updater runs at boot; how, in `recipes/ubuntu-gnome/user-data.in`.
- Mint recipe: no updater runs at boot; how, in `recipes/mint-cinnamon/late.sh.in`.
- Mint boots `degraded`: stock `casper-md5check.service` fails every boot; leave it.
- Gentoo recipe: the Handbook's install, no updater at boot; in `recipes/gentoo-sway/install.sh.in`.
- NixOS recipe: typed on the ISO's serial console (`Typed`, `src/backend/disk.rs`); in `recipes/nixos-gnome/`.
- OpenRC guests have no systemd user manager: see `session_prelude` and `mic_setup`.
- Idle blanking, locks and sleep, and Hyprland's first-config warning bar: off under
  `desktop_tweaks` (`tweaks` in `desktops/<name>.toml`).
- GNOME Shell 46 can stall dark at start when a keyboard appears: see `wake` in `desktops/gnome.toml`.
