# login opens the logind session before the shell can export XDG_SESSION_TYPE.
# Set it only on the autologin console. Other consoles and ssh are unaffected.
printf '%s\n' 'XDG_SESSION_TYPE DEFAULT=wayland OVERRIDE=wayland' >/etc/security/distrohop.conf
sed -i '1i session [success=1 default=ignore] pam_succeed_if.so quiet tty !~ *tty1\nsession optional pam_env.so readenv=0 conffile=/etc/security/distrohop.conf' /etc/pam.d/login
mkdir -p /etc/systemd/system/getty@tty1.service.d
cat > /etc/systemd/system/getty@tty1.service.d/autologin.conf <<'GETTY'
[Service]
ExecStart=
ExecStart=-/sbin/agetty --autologin @USER@ --noclear %I linux
GETTY
cat >> /home/@USER@/.profile <<'PROFILE'

if [ "$(tty)" = /dev/tty1 ]; then
  export XDG_SESSION_TYPE=wayland
  exec @COMMAND@
fi
PROFILE
chown @USER@:@USER@ /home/@USER@/.profile
systemctl add-wants multi-user.target getty@tty1.service
systemctl set-default multi-user.target
