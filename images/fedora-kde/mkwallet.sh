#!/bin/sh
# Makes the empty-password KDE wallet that the Containerfile next to this file puts in
# /etc/skel, the way pam_kwallet makes one at a password login (salt file, PBKDF2-SHA512
# of the password, `ksecretd --pam-login`), on a private session bus. Not part of the
# build. Run it in a throwaway container of the fedora-kde layer, then put the two files
# into the Containerfile as base64:
#   mkdir out
#   podman run --rm --tmpfs /run --tmpfs /tmp -v ./images/fedora-kde/mkwallet.sh:/mkwallet.sh:ro \
#     -v ./out:/out localhost/distrohop-fedora-kde:fedora-kde sh /mkwallet.sh /out
#   base64 -w0 out/kwalletd/kdewallet.kwl; base64 -w0 out/kwalletd/kdewallet.salt
set -eu
out=$1
export HOME=$(mktemp -d)
export XDG_RUNTIME_DIR=/run/user/0
mkdir -p -m 0700 "$XDG_RUNTIME_DIR"
mkdir -p /run/systemd/journal
python3 -I -c 'import socket, time; s = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM); s.bind("/run/systemd/journal/socket"); time.sleep(60)' &
journal=$!
sleep 0.5
printf '%s\n' 0123456789abcdef0123456789abcdef > /etc/machine-id
printf '%s\n' '<busconfig><type>session</type><policy context="default"><allow send_destination="*"/><allow own="*"/></policy></busconfig>' > "$HOME/bus.conf"
systemd-socket-activate -E XDG_RUNTIME_DIR -l "$XDG_RUNTIME_DIR/bus" dbus-broker-launch --scope user --config-file "$HOME/bus.conf" &
bus=$!
export DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus
python3 -I - <<'EOF'
import hashlib, os, socket, subprocess, time
d = os.path.expanduser('~/.local/share/kwalletd')
os.makedirs(d, mode=0o700)
salt = os.urandom(56)
fd = os.open(d + '/kdewallet.salt', os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
os.write(fd, salt)
os.close(fd)
key = hashlib.pbkdf2_hmac('sha512', b'', salt, 50000, 56)
r, w = os.pipe()
path = os.environ['XDG_RUNTIME_DIR'] + '/kwallet.sock'
srv = socket.socket(socket.AF_UNIX)
srv.bind(path)
srv.listen(1)
env = dict(os.environ, PAM_KWALLET5_LOGIN=path, QT_QPA_PLATFORM='offscreen')
p = subprocess.Popen(['ksecretd', '--pam-login', str(r), str(srv.fileno())],
                     env=env, pass_fds=(r, srv.fileno()))
os.write(w, key)
os.close(w)
c = socket.socket(socket.AF_UNIX)
c.connect(path)
c.sendall(('DBUS_SESSION_BUS_ADDRESS=%s\n' % os.environ['DBUS_SESSION_BUS_ADDRESS']).encode())
c.close()
wallet = d + '/kdewallet.kwl'
for _ in range(100):
    if os.path.exists(wallet) and os.path.getsize(wallet) >= 60:
        break
    time.sleep(0.1)
time.sleep(1)
p.terminate()
print('ksecretd rc', p.wait(), 'wallet', os.path.getsize(wallet))
EOF
kill $bus $journal
: > /etc/machine-id
cp -a "$HOME/.local/share/kwalletd" "$out/"
ls -la "$out/kwalletd"
