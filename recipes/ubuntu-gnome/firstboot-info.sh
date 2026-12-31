# Facts about a fresh Ubuntu base, collected on its first boot before sealing.
# `distrohop build` runs it over ssh as the guest user and defines S (sudo).
echo "== versions"; S cat /root/distrohop-versions.txt; lsb_release -ds; uname -r; if command -v gnome-shell >/dev/null; then gnome-shell --version; fi
echo "== removed/kept server packages"; S cat /root/distrohop-removed.txt
echo "== installer NIC at late-commands start"; S cat /root/distrohop-netdev-late-start.txt
echo "== installer NIC at late-commands end"; S cat /root/distrohop-netdev-late-end.txt
echo "== this boot's NIC (first boot: cloud-init snaps etc.)"; cat /proc/net/dev
echo "== apt Fetched lines in installer logs"; S sh -c 'grep -rh "^Fetched" /var/log/installer/ 2>/dev/null' || true
echo "== snaps"; snap list
echo "== snap changes"; snap changes
echo "== cloud-init"; cloud-init status --long
if [ -e /etc/gdm3/custom.conf ]; then echo "== gdm custom.conf"; cat /etc/gdm3/custom.conf; fi
echo "== networkd (disabled by the seed)"; systemctl is-enabled systemd-networkd.service systemd-networkd.socket systemd-networkd-wait-online.service NetworkManager.service
echo "== sessions"; loginctl list-sessions; for s in $(loginctl list-sessions --no-legend | awk '{print $1}'); do loginctl show-session "$s" -p Name -p Type -p State -p Class -p Desktop; done
echo "== failed units"; systemctl --failed --no-legend
echo "== df"; df -h /
echo "== systemd-analyze"; systemd-analyze
echo "== updaters (off in the base)"; systemctl is-enabled apt-daily.timer apt-daily-upgrade.timer distrohop-snap-hold.service; cat /etc/apt/apt.conf.d/20auto-upgrades; snap refresh --time; cat ~/.config/autostart/update-notifier.desktop
