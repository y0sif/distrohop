#!/usr/bin/env bash
# curl -fsSL https://y0sif.github.io/distrohop/install.sh | bash
(
    set -euo pipefail
    if [[ $(uname -s) != Linux || $(uname -m) != x86_64 ]]; then
        echo 'distrohop requires x86_64 Linux.' >&2
        exit 1
    fi

    # Stage on the destination filesystem so even an upgrade is a single rename.
    bin=${HOME:?}/.local/bin
    mkdir -p "$bin"
    tmp=$(mktemp -d "$bin/.distrohop.XXXXXXXX")
    trap 'rm -rf -- "$tmp"' EXIT
    cd "$tmp"

    base=https://github.com/y0sif/distrohop/releases/latest/download
    asset=distrohop-linux-x86_64.tar.gz
    for file in "$asset" SHA256SUMS; do
        curl -qfsSL --proto '=https' -o "$file" "$base/$file"
    done
    sum=$(sha256sum "$asset")
    if ! grep -Fxq "$sum" SHA256SUMS; then
        echo 'distrohop download failed checksum verification.' >&2
        exit 1
    fi

    tar -xOzf "$asset" distrohop > distrohop
    if [[ ! -s distrohop ]]; then
        echo 'The release archive contains no binary.' >&2
        exit 1
    fi
    chmod 755 distrohop
    mv -fT distrohop "$bin/distrohop"
    echo "Installed $bin/distrohop"
    if [[ $(command -v distrohop) != "$bin/distrohop" ]]; then
        echo 'Put ~/.local/bin first in your PATH to use this binary.'
    fi
)
