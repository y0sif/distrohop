install -d /etc/lightdm/lightdm.conf.d
printf '%s\n' '[Seat:*]' 'autologin-user=@USER@' 'autologin-user-timeout=0' \
  'autologin-session=@SESSION@' 'user-session=@SESSION@' > /etc/lightdm/lightdm.conf.d/99-distrohop.conf
