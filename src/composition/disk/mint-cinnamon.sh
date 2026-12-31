# LightDM logs the guest user in. Ubiquity writes this for passwd/auto-login; written
# here only when it did not.
if ! grep -rqs '^autologin-user=@USER@$' /target/etc/lightdm/; then
  install -d /target/etc/lightdm/lightdm.conf.d
  printf '[Seat:*]\nautologin-user=@USER@\nautologin-user-timeout=0\n' \
    > /target/etc/lightdm/lightdm.conf.d/90-distrohop-autologin.conf
  echo "autologin: written by distrohop" > /target/root/distrohop-autologin.txt
else
  echo "autologin: Ubiquity's: $(grep -rs '^autologin-user=' /target/etc/lightdm/)" \
    > /target/root/distrohop-autologin.txt
fi
