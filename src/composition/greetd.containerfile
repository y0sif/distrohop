ARG TEST_USER
RUN <<'DESKTOP'
set -eu
@INSTALL@

# Register the Wayland session before the compositor starts. Its own environment
# alone cannot change the type that pam_systemd has already given the login.
pam=/etc/pam.d/greetd
if [ ! -f "$pam" ]; then pam=/usr/lib/pam.d/greetd; fi
{
    echo 'session required pam_env.so readenv=0 conffile=/etc/greetd/distrohop-env.conf'
    cat "$pam"
} > /etc/pam.d/distrohop-greetd
install -d /etc/greetd
echo 'XDG_SESSION_TYPE DEFAULT=wayland OVERRIDE=wayland' > /etc/greetd/distrohop-env.conf
cat > /etc/greetd/config.toml <<LOGIN
[general]
service = "distrohop-greetd"
[terminal]
vt = 1
[default_session]
command = "agreety --cmd @COMMAND@"
user = "greeter"
[initial_session]
command = "@COMMAND@"
user = "$TEST_USER"
LOGIN
systemctl enable greetd.service
systemctl set-default graphical.target
DESKTOP
