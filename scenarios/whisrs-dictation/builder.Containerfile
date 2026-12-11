# The image `local-build` builds a whisrs checkout in: whisrs's release.yml builds on the
# ubuntu-24.04 runner with stable Rust. The first apt line is release.yml's; the second adds
# what that runner image has preinstalled and the build needs: a C/C++ toolchain, cmake and
# libclang for whisper.cpp, binutils for scripts/check-cpu-baseline.sh. Rust is the stable of
# the day the image is built; `local-build` builds a new image when this file changes.
FROM docker.io/library/ubuntu:24.04
RUN apt-get update \
 && apt-get install -y libasound2-dev libxkbcommon-dev pkg-config \
 && apt-get install -y --no-install-recommends build-essential cmake clang libclang-dev \
      ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
  | sh -s -- -y --no-modify-path --profile minimal --default-toolchain stable
