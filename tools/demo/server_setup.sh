#!/usr/bin/env bash
# On the PC (macOS or Linux): build the update server and the signer, and make the demo keys.
#
#   tools/demo/server_setup.sh --address <this PC's address seen from the Pi, e.g. 192.168.0.10>
#
# Creates, in the repository root (all git-ignored):
#   demo-keys/seed.hex   Ed25519 signing seed (0600). Stays on this PC.
#   demo-keys/mac.key    MAC key for commands to the car (0600). Also goes to the Pi.
#   demo-images/         put the Pi's images here (tools/pi/build_demo_images.sh)
#   demo-server.json     the server's configuration
# Then prints the line to run on the Pi (tools/pi/fota_provision.sh).
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"
ADDRESS=""
while [ $# -gt 0 ]; do
  case "$1" in
    --address) ADDRESS=$2; shift 2 ;;
    -h|--help) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
[ -n "$ADDRESS" ] || { echo "server_setup: --address is required (see --help)" >&2; exit 2; }

cargo build --release --manifest-path rust/sdv-fota/Cargo.toml --features host-signing --bin sdv-fota-sign
cargo build --release --manifest-path rust/sdv-demo/Cargo.toml --features server --bin sdv-demo-server

# The screen checks Config values with sdv_core.wasm first. Best effort: without it the screen
# falls back to a simple range check.
if rustup target add wasm32-unknown-unknown >/dev/null 2>&1 &&
   cargo build -q --release --target wasm32-unknown-unknown --manifest-path rust/sdv-core/Cargo.toml; then
  cp rust/sdv-core/target/wasm32-unknown-unknown/release/sdv_core.wasm web/
else
  echo "注意: sdv_core.wasm を作れませんでした（画面の Config の検査は簡易版になります）" >&2
fi

mkdir -p demo-keys demo-images demo-packages
chmod 700 demo-keys
new_key() { (umask 077; head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$1"); }
[ -f demo-keys/seed.hex ] || new_key demo-keys/seed.hex
[ -f demo-keys/mac.key ] || new_key demo-keys/mac.key
chmod 600 demo-keys/seed.hex demo-keys/mac.key

python3 - "$ADDRESS" <<'PY'
import json, sys
config = json.load(open("deploy/demo/server.example.json"))
config["public_base_url"] = f"http://{sys.argv[1]}:8080"
json.dump(config, open("demo-server.json", "w"), indent=2)
PY

KEYS=$(rust/sdv-demo/target/release/sdv-demo-server --config demo-server.json --print-keys)
PUBLIC_KEY=$(printf '%s\n' "$KEYS" | awk '$1 == "public_key" {print $2}')
MAC_KEY=$(printf '%s\n' "$KEYS" | awk '$1 == "mac_key" {print $2}')
echo
echo "準備ができました。"
echo "1. Pi のイメージを demo-images/ にコピーする（Pi で tools/pi/build_demo_images.sh のあと）"
echo "     scp '<ユーザー>@sdv-pi.local:sdv-demo-images/sdv-picarx-*' demo-images/"
echo "2. Pi で次を実行する"
echo "     tools/pi/fota_provision.sh --server $ADDRESS --public-key $PUBLIC_KEY --mac-key $MAC_KEY"
echo "3. この PC でサーバを動かす"
echo "     rust/sdv-demo/target/release/sdv-demo-server --config demo-server.json"
echo "4. 同じネットワークの端末のブラウザで http://$ADDRESS:8080/ を開く"
