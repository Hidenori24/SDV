#!/usr/bin/env bash
# On the PC (Linux): update the Pi's software outside FOTA from here (#237). Cross-builds the car
# agent and the Pi's tools (tools/demo/build_pi_images.sh), sends them with the provisioning files
# over ssh to ~/sdv-bundle on the Pi, and runs tools/pi/fota_provision.sh there with this PC's
# address and keys. Nothing is built on the Pi, so it needs no Rust and no git pull.
#
#   tools/demo/update_pi.sh --pi <user>@<Pi address>
#   tools/demo/update_pi.sh --pi <user>@<Pi address> --address <this PC's address seen from the Pi>
#
# The vehicle host itself (the slot images) still changes only by FOTA, from the screen; the image
# sent here is used only when the Pi's FOTA was never initialized. Before it starts: on the PC,
# tools/demo/server_setup.sh (keys and demo-server.json); on the Pi, the FOTA data volume and
# ~/picarx-calib.json (docs/notes/pi_bringup.md, docs/notes/fota_live_demo.md).
# --address defaults to the host in demo-server.json's public_base_url. The Pi asks for its sudo
# password (ssh -t). SDV_ULTRASONIC, SDV_MAX_FORWARD_POWER, SDV_MAX_FORWARD_POWER_CEILING,
# SDV_CALIB_CONFIG and SDV_PI_GLIBC are passed on when they are set; without SDV_ULTRASONIC the
# Pi keeps the sensor it has.
set -euo pipefail
umask 022
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"
PI="" ADDRESS=""
while [ $# -gt 0 ]; do
  case "$1" in
    --pi) PI=$2; shift 2 ;;
    --address) ADDRESS=$2; shift 2 ;;
    -h|--help) awk 'NR > 1 && !/^#/ { exit } NR > 1 { sub(/^# ?/, ""); print }' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
fail() { echo "update_pi: $*" >&2; exit 1; }
[ -n "$PI" ] || fail "--pi <user>@<Pi address> is required (see --help)"
SERVER_BIN=rust/sdv-demo/target/release/sdv-demo-server
[ -f demo-server.json ] && [ -x "$SERVER_BIN" ] || fail "run tools/demo/server_setup.sh first"
if [ -z "$ADDRESS" ]; then
  ADDRESS=$(python3 -c 'import json, urllib.parse; print(urllib.parse.urlparse(json.load(open("demo-server.json"))["public_base_url"]).hostname or "")')
fi
case "$ADDRESS" in
  ""|localhost|127.*|::1) fail "the Pi cannot reach this PC at '$ADDRESS': give --address <this PC's address seen from the Pi>" ;;
esac
KEYS=$("$SERVER_BIN" --config demo-server.json --print-keys)
PUBLIC_KEY=$(printf '%s\n' "$KEYS" | awk '$1 == "public_key" {print $2}')
MAC_KEY=$(printf '%s\n' "$KEYS" | awk '$1 == "mac_key" {print $2}')
[ -n "$PUBLIC_KEY" ] && [ -n "$MAC_KEY" ] || fail "cannot read the keys (sdv-demo-server --print-keys)"

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
echo "== 1. cross-build for the Pi"
tools/demo/build_pi_images.sh --out "$STAGE/images" --tools "$STAGE/bin"
rm -f "$STAGE/images/sdv-picarx-1.1" "$STAGE/images/sdv-picarx-broken" # only v1.0 seeds a new slot

echo "== 2. send to $PI:sdv-bundle"
mkdir -p "$STAGE/rust/sdv-picarx"
cp -R tools "$STAGE/"
cp -R deploy "$STAGE/"
cp -R rust/sdv-picarx/config "$STAGE/rust/sdv-picarx/"
git describe --always --dirty > "$STAGE/VERSION" 2>/dev/null || echo unknown > "$STAGE/VERSION"
# Replace the whole bundle, so nothing of an older one stays behind.
tar -C "$STAGE" -czf - . | ssh "$PI" 'umask 022 && rm -rf ~/sdv-bundle.new && mkdir ~/sdv-bundle.new &&
  tar -xzf - -C ~/sdv-bundle.new && rm -rf ~/sdv-bundle && mv ~/sdv-bundle.new ~/sdv-bundle'

echo "== 3. provision on the Pi (sudo there)"
ENV="SDV_PI_BIN=\$HOME/sdv-bundle/bin SDV_DEMO_IMAGES=\$HOME/sdv-bundle/images"
for name in SDV_ULTRASONIC SDV_MAX_FORWARD_POWER SDV_MAX_FORWARD_POWER_CEILING SDV_CALIB_CONFIG; do
  if [ -n "${!name+set}" ]; then ENV="$ENV $name=$(printf '%q' "${!name}")"; fi
done
ssh -t "$PI" "cd ~/sdv-bundle && env $ENV tools/pi/fota_provision.sh --server $(printf '%q' "$ADDRESS") --public-key $PUBLIC_KEY --mac-key $MAC_KEY"
echo
echo "Pi のソフトを $(cat "$STAGE/VERSION") にしました（~/sdv-bundle）。画面の「車: 接続」を見てください。"
