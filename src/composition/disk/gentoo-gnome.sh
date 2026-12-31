# Gentoo's GDM activates GNOME's OpenRC session leader. Start the user's D-Bus
# in the boot runlevel so it is already available when the session starts.
mkdir -p /etc/gdm
printf '%s\n' '[daemon]' 'AutomaticLoginEnable=True' 'AutomaticLogin=@USER@' > /etc/gdm/custom.conf
install -d -o @USER@ -g "$(id -gn @USER@)" /home/@USER@/.config/rc/runlevels/boot
ln -s /etc/user/init.d/dbus /home/@USER@/.config/rc/runlevels/boot/dbus
echo yes > /home/@USER@/.config/gnome-initial-setup-done
chown -R @USER@: /home/@USER@/.config
