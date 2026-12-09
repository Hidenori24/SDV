#!/usr/bin/env bash
# On the PC (Linux): cross-build the Pi's demo images of the vehicle host into demo-images/, so the
# server can sign them without building on the Pi and copying them over (#236).
#
#   tools/demo/build_pi_images.sh               # demo-images/sdv-picarx-{1.0,1.1,broken}
#   tools/demo/build_pi_images.sh --out <dir>
#   tools/demo/build_pi_images.sh --check       # only say whether this PC can cross-build
#   tools/demo/build_pi_images.sh --tools <dir> # also the Pi's tools outside FOTA (tools/demo/update_pi.sh):
#                                               # sdv-fota, sdv-fota-launcher, sdv-picarx-health,
#                                               # sdv-picarx-ultrasonic, sdv-car-agent
#
# Same build as tools/pi/build_demo_images.sh on the Pi (release, SDV_DEMO_VARIANT, no features),
# for aarch64-unknown-linux-gnu with the cross toolchain the CI's aarch64 job uses. Needs, once:
#   rustup target add aarch64-unknown-linux-gnu
#   sudo apt-get install gcc-aarch64-linux-gnu libc6-dev-arm64-cross     # Ubuntu / Debian
# The images need the glibc of the PC's cross toolchain (Ubuntu 24.04: 2.39), which must not be
# newer than the Pi's: 2.41 on the Raspberry Pi OS trixie of docs/notes/pi_bringup_log.md. For
# another Pi, give its version (ldd --version on the Pi): SDV_PI_GLIBC=2.36 tools/demo/...
# Exit 3: this PC cannot cross-build (it says what is missing). Exit 4: the images would need a
# newer glibc than the Pi has (they are removed). Either way, build on the Pi instead.
set -euo pipefail
umask 022
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT=$ROOT/demo-images CHECK=0 TOOLS=
while [ $# -gt 0 ]; do
  case "$1" in
    --out) OUT=$2; shift 2 ;;
    --check) CHECK=1; shift ;;
    --tools) TOOLS=$2; shift 2 ;;
    -h|--help) awk 'NR > 1 && !/^#/ { exit } NR > 1 { sub(/^# ?/, ""); print }' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

TARGET=aarch64-unknown-linux-gnu
LINKER=${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER:-aarch64-linux-gnu-gcc}
# The Pi's glibc (Raspberry Pi OS trixie, docs/notes/pi_bringup_log.md).
PI_GLIBC=${SDV_PI_GLIBC:-2.41}

missing=()
[ "$(uname -s)" = Linux ] || missing+=("Linux の PC（macOS では Pi でビルドしてください）")
OBJDUMP=${LINKER%gcc}objdump
command -v "$OBJDUMP" >/dev/null 2>&1 || missing+=("$OBJDUMP（binutils-aarch64-linux-gnu）")
command -v "$LINKER" >/dev/null 2>&1 || missing+=("$LINKER（sudo apt-get install gcc-aarch64-linux-gnu libc6-dev-arm64-cross）")
if ! rustup target list --installed 2>/dev/null | grep -qx "$TARGET"; then
  missing+=("Rust の $TARGET（rustup target add $TARGET）")
fi
if [ ${#missing[@]} -gt 0 ]; then
  echo "この PC では Pi のイメージをクロスビルドできません。足りないもの:" >&2
  printf '  - %s\n' "${missing[@]}" >&2
  echo "Pi でビルドして持ってくることもできます: Pi で tools/pi/build_demo_images.sh、PC で scp '<ユーザー>@<Pi>:sdv-demo-images/sdv-picarx-*' demo-images/" >&2
  exit 3
fi
if [ "$CHECK" = 1 ]; then
  echo "この PC で Pi のイメージをクロスビルドできます（$TARGET、$LINKER）"
  exit 0
fi

export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=$LINKER
MANIFEST=$ROOT/rust/sdv-picarx/Cargo.toml
BUILT=$ROOT/rust/sdv-picarx/target/$TARGET/release/sdv-picarx
mkdir -p "$OUT"
for variant in 1.0 1.1 broken; do
  echo "== sdv-picarx ($variant) for $TARGET"
  SDV_DEMO_VARIANT=$variant cargo build -q --release --target "$TARGET" --manifest-path "$MANIFEST" --bin sdv-picarx
  install -m 0755 "$BUILT" "$OUT/sdv-picarx-$variant"
done

BUILT_FILES=("$OUT"/sdv-picarx-1.0 "$OUT"/sdv-picarx-1.1 "$OUT"/sdv-picarx-broken)
if [ -n "$TOOLS" ]; then
  echo "== the Pi's tools for $TARGET"
  mkdir -p "$TOOLS"
  for spec in sdv-fota:sdv-fota sdv-fota:sdv-fota-launcher sdv-picarx:sdv-picarx-health \
              sdv-picarx:sdv-picarx-ultrasonic sdv-demo:sdv-car-agent; do
    crate=${spec%%:*} bin=${spec#*:}
    cargo build -q --release --target "$TARGET" --manifest-path "$ROOT/rust/$crate/Cargo.toml" --bin "$bin"
    install -m 0755 "$ROOT/rust/$crate/target/$TARGET/release/$bin" "$TOOLS/$bin"
    BUILT_FILES+=("$TOOLS/$bin")
  done
fi

# The newest glibc symbol version the binaries need (GLIBC_2.xx), so a too new toolchain shows
# here and not as "version GLIBC_2.xx not found" on the Pi (an image would fail its trial).
needed=$(for f in "${BUILT_FILES[@]}"; do "$OBJDUMP" -T "$f"; done | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)
newest=$(printf '%s\n%s\n' "$needed" "$PI_GLIBC" | sort -V | tail -1)
if [ "$newest" != "$PI_GLIBC" ]; then
  rm -f "${BUILT_FILES[@]}"
  echo "作ったものは glibc $needed を要りますが、Pi は $PI_GLIBC です（SDV_PI_GLIBC）。Pi では起動できないので消しました。" >&2
  echo "Pi でビルドしてください: Pi で tools/pi/build_demo_images.sh、PC で scp '<ユーザー>@<Pi>:sdv-demo-images/sdv-picarx-*' demo-images/" >&2
  exit 4
fi
echo "glibc: 要るのは $needed まで（Pi の $PI_GLIBC で動きます）"
ls -l "${BUILT_FILES[@]}"
