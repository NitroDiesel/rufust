#!/usr/bin/env bash
set -euo pipefail

dnf install -y cargo rust pkgconf-pkg-config fontconfig-devel freetype-devel \
  libxkbcommon-devel wayland-devel libX11-devel libxcb-devel dosfstools qemu-img libnbd bzip2
if [[ ${RUFUST_SKIP_RELEASE_BUILD:-false} != true ]]; then
  cargo build --workspace --release --locked
fi
cargo test --workspace --locked
cargo test -p rufust-helper providers_roundtrip --locked -- --ignored
cargo test -p rufust-helper protected_snapshot --locked -- --ignored
