#!/usr/bin/env bash
# On the Pi: build the three demo images of the vehicle host and the car agent (release builds).
#
#   tools/pi/build_demo_images.sh          # images go to ~/sdv-demo-images/
#
# The images differ only by SDV_DEMO_VARIANT (rust/sdv-picarx/README.md, "Demo builds"). Copy the
# folder to the PC that runs sdv-demo-server (its images_dir); the PC signs them, the Pi never does.
set -euo pipefail
umask 022
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT=${SDV_DEMO_IMAGES:-$HOME/sdv-demo-images}
mkdir -p "$OUT"
for variant in 1.0 1.1 broken; do
  echo "== sdv-picarx ($variant)"
  SDV_DEMO_VARIANT=$variant cargo build --release --manifest-path "$ROOT/rust/sdv-picarx/Cargo.toml" --bin sdv-picarx
  install -m 0755 "$ROOT/rust/sdv-picarx/target/release/sdv-picarx" "$OUT/sdv-picarx-$variant"
done
echo "== the other Pi binaries"
cargo build --release --manifest-path "$ROOT/rust/sdv-picarx/Cargo.toml" --bin sdv-picarx-health --bin sdv-picarx-ultrasonic
cargo build --release --manifest-path "$ROOT/rust/sdv-fota/Cargo.toml" --bin sdv-fota --bin sdv-fota-launcher
cargo build --release --manifest-path "$ROOT/rust/sdv-demo/Cargo.toml" --bin sdv-car-agent
ls -l "$OUT"
echo "PC へコピーします（PC で）: scp '<ユーザー>@sdv-pi.local:$OUT/sdv-picarx-*' demo-images/"
