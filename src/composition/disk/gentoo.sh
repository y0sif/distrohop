# Autologin on tty1 (agetty), starting the desktop in the user's D-Bus session.
sed -i 's|^c1:.*|c1:12345:respawn:/sbin/agetty --autologin @USER@ --noclear 38400 tty1 linux|' /etc/inittab
grep '^c1:' /etc/inittab | grep -q -- '--autologin @USER@'
cat >> /home/@USER@/.bashrc <<'BASHRC'

if [ "$(tty)" = /dev/tty1 ]; then
  @ENVIRONMENT@
  exec dbus-run-session @COMMAND@
fi
BASHRC
chown @USER@: /home/@USER@/.bashrc
