ARG BASE
FROM ${BASE}

# Keep the log directories for SELinux labeling at install.
RUN --mount=type=tmpfs,dst=/tmp --mount=type=tmpfs,dst=/var/cache \
    dnf -y install @core @base-graphical @fonts @guest-desktop-agents @hardware-support \
      @multimedia greetd polkit mesa-dri-drivers mesa-libEGL @PACKAGES@ && \
    find /var/log -type f -delete && \
    systemctl mask kmsconvt@tty1.service
