# Facts about a fresh NixOS base, collected on its first boot before sealing.
# `distrohop build` runs it over ssh as the guest user and defines S (sudo).
echo "== versions"; nixos-version; S cat /root/distrohop-iso.txt; uname -r; if [ "$desktop" = gnome-shell ]; then gnome-shell --version; fi; nix --version; readlink /run/current-system
echo "== installer NIC at start"; S cat /root/distrohop-netdev-start.txt
echo "== installer NIC at end"; S cat /root/distrohop-netdev-end.txt
echo "== this boot's NIC"; cat /proc/net/dev
echo "== store"; du -sh /nix/store 2>/dev/null; ls /nix/store | wc -l; nix-channel --list; S nix-channel --list
echo "== sessions"; loginctl list-sessions; for s in $(loginctl list-sessions --no-legend | awk '{print $1}'); do loginctl show-session "$s" -p Name -p Type -p State -p Class -p Desktop -p VTNr; done
if [ "$desktop" = gnome-shell ]; then echo "== gdm"; cat /etc/gdm/custom.conf; systemctl is-enabled getty@tty1.service autovt@tty1.service 2>&1; fi
echo "== failed units"; systemctl --failed --no-legend
echo "== df"; df -h / /boot; free -m; swapon --show
echo "== systemd-analyze"; systemd-analyze
echo "== updaters and GC (none at boot)"; systemctl is-enabled nixos-upgrade.timer nix-gc.timer nix-optimise.timer packagekit.service fwupd-refresh.timer 2>&1; systemctl list-timers --all --no-pager; nix config show 2>/dev/null | grep -E '^(auto-optimise-store|experimental-features|substituters) ' || grep -E 'experimental|auto-optimise|substituters' /etc/nix/nix.conf
if [ "$desktop" = gnome-shell ]; then echo "== idle and sleep (before the per-run settings)"; for k in "org.gnome.desktop.session idle-delay" "org.gnome.desktop.screensaver lock-enabled" "org.gnome.settings-daemon.plugins.power sleep-inactive-ac-type" "org.gnome.settings-daemon.plugins.power sleep-inactive-ac-timeout"; do printf '%s: ' "$k"; gsettings get $k; done; systemd-detect-virt; fi
echo "== tools a scenario uses"; for c in curl gnome-terminal kgx pw-play paplay pw-cli pw-metadata pactl gdbus gsettings getfacl setfacl fgconsole chvt loginctl journalctl sudo nix nixos-rebuild; do printf '%s: %s\n' "$c" "$(command -v "$c" || echo missing)"; done; sudo --version | head -1
echo "== PATH over ssh"; echo "$PATH"
echo "== user services"; systemctl --user is-active pipewire.service pipewire-pulse.service wireplumber.service 2>&1
echo "== /dev/uinput"; ls -l /dev/uinput; lsmod | grep -w uinput || echo "uinput module not loaded"; id; getent group input uinput
echo "== boot loader"; cat /proc/cmdline; S bootctl status 2>/dev/null | sed -n '1,25p'; S cat /boot/loader/loader.conf
echo "== journal warnings"; S journalctl -b -p warning --no-pager | tail -n 40
echo "== user processes"; ps -u "$(id -u)" -o pid,comm --no-headers | sort -k2 | awk '{print $2}' | uniq -c
