#!/usr/bin/env bash
set -euo pipefail

dnf install -y cargo rust pkgconf-pkg-config fontconfig-devel freetype-devel \
  libxkbcommon-devel wayland-devel libX11-devel libxcb-devel dosfstools qemu-img libnbd bzip2
cargo build --workspace --release --locked
cargo test --workspace --locked
bash scripts/ci/run-ignored.sh \
  virtual_disk::tests::providers_roundtrip_bound_sources_and_reject_oversized_targets \
  source_snapshot::tests::protected_snapshot_is_stable_and_read_only
