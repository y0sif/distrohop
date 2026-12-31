unset DISPLAY WAYLAND_DISPLAY
export XDG_CURRENT_DESKTOP=Ratspace XDG_SESSION_DESKTOP=Ratspace XDG_SESSION_TYPE=wayland LIBSEAT_BACKEND=logind

# The compositor picks an absolute socket path when the session opens. Publish it
# for services launched by the systemd user manager, too.
if [ -d /run/systemd/system ]; then
    (
        for i in $(seq 1 160); do
            WAYLAND_DISPLAY=$(ratspace session inspect distrohop 2>/dev/null | sed -n 's/^WAYLAND_DISPLAY=//p')
            if [ -S "$WAYLAND_DISPLAY" ]; then
                export WAYLAND_DISPLAY
                systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_DESKTOP XDG_SESSION_TYPE && break
            fi
            sleep 0.2
        done
    ) </dev/null &
fi
exec ratspace open --tty distrohop
