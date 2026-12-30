#!/usr/bin/env bash
set -euo pipefail

apt-get update
apt-get install -y --no-install-recommends pkg-config libfontconfig1-dev \
  libfreetype-dev libxkbcommon-dev libwayland-dev libx11-dev libxcb1-dev \
  dosfstools qemu-utils libnbd-bin bzip2
cargo build --workspace --release --locked
cargo test --workspace --locked
bash scripts/ci/run-ignored.sh \
  virtual_disk::tests::providers_roundtrip_bound_sources_and_reject_oversized_targets \
  source_snapshot::tests::protected_snapshot_is_stable_and_read_only
