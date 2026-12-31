# GDM autologin for the guest user. Wayland is GDM's default; WaylandEnable stays commented.
f=/etc/gdm3/custom.conf
sed -i -e 's/^#\s*AutomaticLoginEnable\s*=.*/AutomaticLoginEnable=true/' \
       -e 's/^#\s*AutomaticLogin\s*=.*/AutomaticLogin=@USER@/' "$f"
if ! grep -q '^AutomaticLoginEnable=true' "$f" || ! grep -q '^AutomaticLogin=@USER@' "$f"; then
  sed -i '/^\[daemon\]/a AutomaticLoginEnable=true\nAutomaticLogin=@USER@' "$f"
fi
# The guest user has been through GNOME's first-login welcome, else it shows on every fresh overlay.
install -d -o @USER@ -g @USER@ -m 0755 /home/@USER@/.config
echo yes > /home/@USER@/.config/gnome-initial-setup-done
chown @USER@:@USER@ /home/@USER@/.config/gnome-initial-setup-done
