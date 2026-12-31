# Mint has already selected LightDM and Cinnamon for this user. As in
# gdm3.postinst, select the vendor service explicitly (gdm3.service is an alias).
printf '%s\n' /usr/sbin/gdm3 > /etc/X11/default-display-manager
ln -sfn /usr/lib/systemd/system/gdm.service /etc/systemd/system/display-manager.service
install -d /var/lib/AccountsService/users
printf '%s\n' '[User]' 'XSession=gnome' 'Session=gnome' 'SessionType=wayland' > /var/lib/AccountsService/users/@USER@
chmod 0600 /var/lib/AccountsService/users/@USER@
