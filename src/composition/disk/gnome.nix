# GNOME (Wayland only), GDM logging the guest user in. The getty on tty1 races GDM's
# autologin (the NixOS wiki's GNOME page).
services.displayManager.gdm.enable = true;
services.desktopManager.gnome.enable = true;
services.displayManager.autoLogin = {
  enable = true;
  user = "@USER@";
};
systemd.services."getty@tty1".enable = false;
systemd.services."autovt@tty1".enable = false;
# No first-login wizard or welcome tour over the test session.
services.gnome.gnome-initial-setup.enable = false;
environment.gnome.excludePackages = [ pkgs.gnome-tour ];
# The terminal distrohop opens windows with (GNOME on NixOS ships Console).
programs.gnome-terminal.enable = true;
