# Facts about a fresh Mint base, collected on its first boot before sealing.
# `distrohop build` runs it over ssh as the guest user and defines S (sudo).
echo "== versions"; S cat /root/distrohop-versions.txt; lsb_release -ds; cat /etc/linuxmint/info 2>/dev/null; uname -r; cinnamon --version; ldd --version | head -1
echo "== installer NIC at late start"; S cat /root/distrohop-netdev-late-start.txt
echo "== installer NIC at late end"; S cat /root/distrohop-netdev-late-end.txt
echo "== this boot's NIC"; cat /proc/net/dev
echo "== apt Fetched lines in installer logs"; S sh -c 'grep -rh "Fetched" /var/log/installer/ 2>/dev/null' || true
echo "== autologin"; if S test -f /root/distrohop-autologin.txt; then S cat /root/distrohop-autologin.txt; fi; grep -rs '^autologin\|^user-session\|^greeter-session' /etc/lightdm/
echo "== sessions"; loginctl list-sessions; for s in $(loginctl list-sessions --no-legend | awk '{print $1}'); do loginctl show-session "$s" -p Name -p Type -p State -p Class -p Desktop -p Service; done
echo "== session environment (systemd user manager)"; systemctl --user show-environment | grep -E '^(DISPLAY|XAUTHORITY|WAYLAND_DISPLAY|XDG_CURRENT_DESKTOP|XDG_SESSION_TYPE|DBUS_SESSION_BUS_ADDRESS)='
echo "== tools a scenario uses"; for c in curl gnome-terminal pw-play pw-cli pw-metadata gdbus gsettings getfacl xdotool wmctrl; do printf '%s: %s\n' "$c" "$(command -v "$c" || echo missing)"; done; systemctl --user is-active pipewire.service pipewire-pulse.service wireplumber.service
echo "== /dev/uinput"; ls -l /dev/uinput; id
echo "== failed units"; systemctl --failed --no-legend
echo "== df"; df -h /; ls -l /swapfile
echo "== systemd-analyze"; systemd-analyze
echo "== updaters (off in the base)"; systemctl list-unit-files 'apt-daily*' 'mintupdate*' 'fwupd*' --no-legend; cat /etc/apt/apt.conf.d/20auto-upgrades; grep -H 'X-GNOME-Autostart-enabled' ~/.config/autostart/mintupdate.desktop; pgrep -a mintUpdate || echo "no mintUpdate running"; journalctl --user -b --no-pager | grep -i 'could not read.*autostart' || true; ls ~/.linuxmint/mintwelcome/
echo "== autostart entries"; ls /etc/xdg/autostart/
echo "== user processes"; ps -u "$(id -u)" -o pid,comm --no-headers | sort -k2 | awk '{print $2}' | uniq -c
