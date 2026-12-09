#!/usr/bin/env bash
# Run the whole live demo on one Linux machine, without the Pi, before trying it at home.
#
#   tools/demo/server_setup.sh --address 127.0.0.1    # once
#   tools/demo/local_check.sh
#
# What is real: sdv-demo-server, sdv-car-agent, sdv-fota (signature, version and compatibility
# checks, A/B slots) and sdv-fota-launcher (trial, health, commit / rollback).
# What is faked: the vehicle host (small shell scripts as images), systemctl (restarts the launcher),
# and the browser (a Node script that presses the buttons). Nothing is installed on the system;
# everything lives in a temporary directory.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"
[ -f demo-server.json ] && [ -f demo-keys/mac.key ] || { echo "run tools/demo/server_setup.sh --address 127.0.0.1 first" >&2; exit 1; }
cargo build -q --manifest-path rust/sdv-fota/Cargo.toml --bin sdv-fota --bin sdv-fota-launcher
cargo build -q --manifest-path rust/sdv-demo/Cargo.toml --bin sdv-car-agent
cargo build -q --release --manifest-path rust/sdv-demo/Cargo.toml --features server --bin sdv-demo-server

W=$(mktemp -d /tmp/sdv-demo-check.XXXXXX)
chmod 755 "$W"
PIDS=()
cleanup() {
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
  pkill -f "sdv-fota-launcher $W/state" 2>/dev/null || true
  rm -rf "$W"
}
trap cleanup EXIT
FOTA="$ROOT/rust/sdv-fota/target/debug/sdv-fota"
LAUNCHER="$ROOT/rust/sdv-fota/target/debug/sdv-fota-launcher"
APP_UID=$(id -u); APP_GID=$(id -g)
[ "$APP_UID" = 0 ] && APP_UID=65534 && APP_GID=65534   # the launcher refuses to run the app as root
mkdir -p "$W/bin" "$W/images" "$W/run" && chmod 1777 "$W/run"

# Images: each writes its variant to a marker file the fake health check reads.
for variant in 1.0 1.1 broken; do
  printf '#!/bin/sh\necho %s > %s/run/variant\nexec sleep 60\n' "$variant" "$W" > "$W/images/sdv-picarx-$variant"
  chmod 755 "$W/images/sdv-picarx-$variant"
done
cat > "$W/bin/health" <<EOF
#!/bin/sh
sleep 0.5
[ -f $W/run/variant ] && ! grep -q broken $W/run/variant
EOF
cat > "$W/bin/systemctl" <<EOF
#!/bin/sh
# Fake: "restart" starts the launcher again, as the systemd unit would.
[ "\$1" = restart ] || exit 0
pkill -f "sdv-fota-launcher $W/state" 2>/dev/null
rm -f $W/run/variant
SDV_FOTA_TEST_TRUST_STORE=$W/trusted-keys SDV_FOTA_APP_UID=$APP_UID SDV_FOTA_APP_GID=$APP_GID \\
  nohup $LAUNCHER $W/state $W/bin/health > $W/launcher.log 2>&1 &
exit 0
EOF
chmod 755 "$W/bin/health" "$W/bin/systemctl"

# FOTA state with v1.0 active, and the server's public key as the (test) trust store.
(umask 022; mkdir -p "$W/state/slots/a" "$W/state/slots/b")
install -m 0755 "$W/images/sdv-picarx-1.0" "$W/state/slots/a/sdv-image.bin"
"$FOTA" init --state-root "$W/state" --active-slot a --active-version 1.0.0 --security-version 1 >/dev/null
KEYS=$(rust/sdv-demo/target/release/sdv-demo-server --config demo-server.json --print-keys)
PUBLIC_KEY=$(printf '%s\n' "$KEYS" | awk '$1 == "public_key" {print $2}')
printf 'demo %s\n' "$PUBLIC_KEY" > "$W/trusted-keys"; chmod 644 "$W/trusted-keys"
cp demo-keys/mac.key "$W/mac.key"; chmod 600 "$W/mac.key"
echo '{"schema":1,"steering":{"max_steer_angle_rad":0.35}}' > "$W/core.json"
cat > "$W/vehicle.json" <<'JSON'
{"motor": {"left_forward_high": true, "right_forward_high": false, "minimum_duty": 0.0, "maximum_duty": 0.6},
 "vehicle": {"max_drive_accel_mps2": 1.0, "max_steering_rad": 0.4, "max_steering_servo_degrees": 30.0,
             "steering_center_degrees": 0.0, "steering_direction": 1.0, "max_forward_power": 0.3}}
JSON
cp "$W/vehicle.json" "$W/picarx-calib.json"

# Server: same config, but the images and packages of this check.
python3 - "$W" <<'PY'
import json, sys
w = sys.argv[1]
config = json.load(open("demo-server.json"))
config.update(images_dir=f"{w}/images", packages_dir=f"{w}/packages", listen_http="127.0.0.1:18080",
              listen_ws="127.0.0.1:18090", public_base_url="http://127.0.0.1:18080")
json.dump(config, open(f"{w}/server.json", "w"))
agent = json.load(open("deploy/demo/agent.example.json"))
agent.update(server_ws="ws://127.0.0.1:18090/", mac_key_file=f"{w}/mac.key", input_socket=f"{w}/input.sock",
             fota_state_root=f"{w}/state", health_program="/bin/true",
             health_socket=f"{w}/health.sock", core_config=f"{w}/core.json",
             vehicle_config=f"{w}/vehicle.json", max_forward_power_ceiling=0.6,
             calibration_file=f"{w}/picarx-calib.json",
             fota_trusted_keys=f"{w}/trusted-keys")
json.dump(agent, open(f"{w}/agent.json", "w"))
PY
python3 - "$W" "$FOTA" "$PUBLIC_KEY" <<'PY'
import json, sys
w, fota, key = sys.argv[1:4]
agent = json.load(open(f"{w}/agent.json"))
agent.update(fota_program=fota, config_public_key_hex=key)
json.dump(agent, open(f"{w}/agent.json", "w"))
PY

# The vehicle host's input socket: record the last datagram the agent sends.
python3 - "$W/input.sock" "$W/last_input.json" <<'PY' &
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM); s.bind(sys.argv[1])
while True:
    data = s.recv(4096)
    open(sys.argv[2] + ".tmp", "wb").write(data)
    __import__("os").replace(sys.argv[2] + ".tmp", sys.argv[2])
PY
PIDS+=($!)
rust/sdv-demo/target/release/sdv-demo-server --config "$W/server.json" > "$W/server.log" 2>&1 &
PIDS+=($!)
sleep 1
PATH="$W/bin:$PATH" SDV_FOTA_TEST_TRUST_STORE="$W/trusted-keys" \
  rust/sdv-demo/target/debug/sdv-car-agent --config "$W/agent.json" > "$W/agent.log" 2>&1 &
PIDS+=($!)
"$W/bin/systemctl" restart sdv-fota-launcher.service
sleep 2

node "$ROOT/tools/demo/local_check_ui.mjs" "ws://127.0.0.1:18090/" "$W/last_input.json"
