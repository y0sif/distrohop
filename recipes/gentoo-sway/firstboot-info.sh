# Facts about a fresh Gentoo base, collected on its first boot before sealing.
# `distrohop build` runs it over ssh as the guest user and defines S (sudo).
echo "== versions"; cat /etc/gentoo-release; S cat /root/distrohop-stage3.txt /root/distrohop-versions.txt; uname -r; if [ "$desktop" = sway ]; then sway --version; fi; eselect profile show 2>/dev/null; ldd --version | head -1
echo "== emerge: binary and built"; S cat /root/distrohop-emerge.txt
echo "== installer NIC at start"; S cat /root/distrohop-netdev-start.txt
echo "== installer NIC at end"; S cat /root/distrohop-netdev-end.txt
echo "== this boot's NIC"; cat /proc/net/dev
echo "== init"; ls -l /sbin/init; S rc-status --runlevel; S rc-status default; S rc-status boot; S rc-status --crashed || true
echo "== sessions (elogind)"; loginctl list-sessions; for s in $(loginctl list-sessions --no-legend | awk '{print $1}'); do loginctl show-session "$s" -p Name -p Type -p State -p Class -p TTY -p Service; done
echo "== user services (OpenRC)"; rc-status --user 2>&1; rc-update --user show 2>&1; echo "XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR"; ls -la "$XDG_RUNTIME_DIR"
echo "== session environment (a child of $desktop)"; pid=$(pgrep -u "$(id -u)" -xo "$desktop"); c=$(pgrep -o -P "$pid" || echo "$pid"); ps -o pid,comm= -p "$c"; tr '\0' '\n' < "/proc/$c/environ" | grep -E '^(DISPLAY|WAYLAND_DISPLAY|SWAYSOCK|XDG_CURRENT_DESKTOP|XDG_SESSION_TYPE|DBUS_SESSION_BUS_ADDRESS|XDG_RUNTIME_DIR)='
echo "== tools a scenario uses"; for c in curl foot pw-play paplay pw-cli pw-metadata pactl swaymsg getfacl setfacl rc-service loginctl systemctl journalctl; do printf '%s: %s\n' "$c" "$(command -v "$c" || echo missing)"; done; pgrep -a -u "$(id -u)" 'pipewire|wireplumber|dbus-daemon'
echo "== /dev/uinput"; ls -l /dev/uinput; lsmod | grep -w uinput || echo "uinput module not loaded"; id; getent group input
echo "== logs"; S tail -n 40 /var/log/messages; S tail -n 30 /var/log/rc.log
echo "== df"; df -h / /efi; free -m
echo "== boot loader"; S cat /proc/cmdline; S ls -R /efi/EFI
echo "== updaters (none at boot)"; ls /etc/cron.d /etc/cron.daily 2>&1; S rc-update show | grep -i -E 'cron|sync' || echo "no cron or sync service"
echo "== user processes"; ps -u "$(id -u)" -o pid,comm --no-headers | sort -k2 | awk '{print $2}' | uniq -c
