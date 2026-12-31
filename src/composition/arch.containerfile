ARG BASE
FROM ${BASE}

RUN --mount=type=tmpfs,dst=/tmp \
    --mount=type=tmpfs,dst=/usr/lib/sysimage/cache/pacman/pkg \
    pacman -Syu --noconfirm --needed --ignore linux \
      greetd polkit ttf-dejavu mesa spice-vdagent @PACKAGES@ && \
    rm -rf /usr/lib/sysimage/log/* /var/log/* /var/cache/*
