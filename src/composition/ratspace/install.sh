# Run inside the guest image. All distros use the same TTY-enabled upstream release.
(
    set -eu
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    cd "$tmp"
    curl -fsSL --retry 3 -o ratspace.tar.gz \
        @@URL@@
    echo '@@SHA256@@  ratspace.tar.gz' | sha256sum -c -
    tar -xzf ratspace.tar.gz ratspace
    install -m 755 ratspace /usr/bin/ratspace
    cat > /usr/bin/distrohop-ratspace <<'START'
#!/bin/sh
@@START@@
START
    chmod 755 /usr/bin/distrohop-ratspace
)
