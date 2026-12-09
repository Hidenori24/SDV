#!/usr/bin/env bash
# On the PC (macOS or Linux): build the update server and the signer, and make the demo keys.
#
#   tools/demo/server_setup.sh --address <this PC's address seen from the Pi, e.g. 192.168.0.10>
#   tools/demo/server_setup.sh --address <...> --dummy-keys   # bench only: the keys in the repository
#   tools/demo/server_setup.sh --address <...> --no-images    # keep demo-images/ (copied from the Pi)
#
# --dummy-keys uses deploy/demo/dummy-keys.json, which is public: anyone can sign updates and drive
# the car with it. Only for a car on the bench with its tyres off the ground. Pair it with
# tools/pi/fota_provision.sh --dummy-keys on the Pi (then no key needs copying). Keys made earlier
# are kept as demo-keys/*.before-dummy.
#
# Creates, in the repository root (all git-ignored):
#   demo-keys/seed.hex   Ed25519 signing seed (0600). Stays on this PC.
#   demo-keys/mac.key    MAC key for commands to the car (0600). Also goes to the Pi.
#   demo-images/         the Pi's images: cross-built here (tools/demo/build_pi_images.sh) on a
#                        Linux PC that can; otherwise build them on the Pi and copy them here
#   demo-server.json     the server's configuration
# Then prints the line to run on the Pi (tools/pi/fota_provision.sh).
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"
ADDRESS="" DUMMY=0 IMAGES=1
while [ $# -gt 0 ]; do
  case "$1" in
    --address) ADDRESS=$2; shift 2 ;;
    --dummy-keys) DUMMY=1; shift ;;
    --no-images) IMAGES=0; shift ;;   # keep demo-images/ as it is (e.g. images copied from the Pi)
    -h|--help) awk 'NR > 1 && !/^#/ { exit } NR > 1 { sub(/^# ?/, ""); print }' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
[ -n "$ADDRESS" ] || { echo "server_setup: --address is required (see --help)" >&2; exit 2; }
case "$ADDRESS" in
  # Fine for tools/demo/local_check.sh (everything on this PC), not for a real Pi.
  localhost|127.*|::1) echo "注意: --address $ADDRESS は、この PC 自身です。Pi からはつながりません（Pi で使うなら hostname -I の IP）" >&2 ;;
esac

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
if [ "$DUMMY" = 1 ]; then
  for pair in seed.hex:seed_hex mac.key:mac_key_hex; do
    file=demo-keys/${pair%%:*}
    value=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))[sys.argv[2]])' deploy/demo/dummy-keys.json "${pair#*:}")
    if [ -f "$file" ] && [ "$(tr -d ' \n' < "$file")" != "$value" ]; then
      mv "$file" "$file.before-dummy"
    fi
    (umask 077; printf '%s\n' "$value" > "$file")
  done
  echo "注意: ダミーの鍵（deploy/demo/dummy-keys.json、だれでも使える）にしました。タイヤを浮かせた台の上だけで使ってください" >&2
fi
[ -f demo-keys/seed.hex ] || new_key demo-keys/seed.hex
[ -f demo-keys/mac.key ] || new_key demo-keys/mac.key
chmod 600 demo-keys/seed.hex demo-keys/mac.key

IMAGES_BUILT=0
if [ "$IMAGES" = 1 ]; then
  if tools/demo/build_pi_images.sh --out demo-images; then
    IMAGES_BUILT=1
  else
    echo "注意: Pi のイメージをこの PC で作れませんでした（上の理由）。Pi で作って持ってきます（下の 1）" >&2
  fi
fi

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
if [ "$IMAGES_BUILT" = 1 ]; then
  echo "1. Pi のイメージは、この PC で作って demo-images/ に入れました（tools/demo/build_pi_images.sh）"
else
  echo "1. Pi のイメージを demo-images/ にコピーする（Pi で tools/pi/build_demo_images.sh のあと）"
  echo "     scp '<ユーザー>@sdv-pi.local:sdv-demo-images/sdv-picarx-*' demo-images/"
fi
echo "2. Pi で次を実行する"
if [ "$DUMMY" = 1 ]; then
  echo "     tools/pi/fota_provision.sh --server $ADDRESS --dummy-keys"
else
  echo "     tools/pi/fota_provision.sh --server $ADDRESS --public-key $PUBLIC_KEY --mac-key $MAC_KEY"
fi
echo "3. この PC でサーバを動かす"
echo "     rust/sdv-demo/target/release/sdv-demo-server --config demo-server.json"
echo "4. 同じネットワークの端末のブラウザで http://$ADDRESS:8080/ を開く"
