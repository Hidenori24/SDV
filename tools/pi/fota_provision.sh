#!/usr/bin/env bash
# On the Pi: set up the real FOTA (stage 1, issue #206) and the live-demo car agent.
#
#   tools/pi/fota_provision.sh --server <PC address> --public-key <hex> --mac-key <hex>
#   tools/pi/fota_provision.sh --server <PC address> --dummy-keys   # bench only
#
# --public-key and --mac-key are printed by tools/demo/server_setup.sh / sdv-demo-server on the PC.
# --dummy-keys takes both from deploy/demo/dummy-keys.json, which is public (anyone can sign updates and
# drive the car): only with server_setup.sh --dummy-keys on the PC, and the tyres off the ground.
# Needs, before it starts: the FOTA data volume mounted at /var/lib/sdv-fota (pi_bringup.md, stage 1),
# the calibration in ~/picarx-calib.json (tools/pi/calib), and tools/pi/build_demo_images.sh run once.
# Stop tools/pi/calib/host.sh first: the vehicle host started here needs the same GPIO lines.
# Binaries built elsewhere (tools/demo/update_pi.sh cross-builds them on the PC): SDV_PI_BIN=<dir> with
# sdv-fota, sdv-fota-launcher, sdv-picarx-health and sdv-car-agent, and SDV_DEMO_IMAGES=<dir> with
# sdv-picarx-1.0. Then nothing needs building on the Pi.
# It asks for sudo. Running it again re-applies the configuration; it does not reset an initialized slot.
set -euo pipefail
umask 022
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
CALIB=${SDV_CALIB_CONFIG:-$HOME/picarx-calib.json}
# Drive power cap while the car is driven from a screen (ADR-0006, decided 2026-12-08): 30 % of the
# calibrated range, tyres off the ground only. Raise it only on purpose: SDV_MAX_FORWARD_POWER=0.5 ...
MAX_FORWARD_POWER=${SDV_MAX_FORWARD_POWER:-0.3}
# The highest limit the live screen may set later ("出力の上限"). The car refuses anything above it.
MAX_FORWARD_POWER_CEILING=${SDV_MAX_FORWARD_POWER_CEILING:-0.6}
# The front ultrasonic sensor as "<trigger line>:<echo line>" (#161), e.g. SDV_ULTRASONIC=27:22. Check the
# lines first with: rust/sdv-picarx/target/release/sdv-picarx-ultrasonic --trigger 27 --echo 22
# Empty (SDV_ULTRASONIC=): no sensor, the speed is predicted from the commands only. Not set at all: keep
# the lines of the agent installed earlier, if it had a sensor.
ULTRASONIC=${SDV_ULTRASONIC-keep}
IMAGES=${SDV_DEMO_IMAGES:-$HOME/sdv-demo-images}
SERVER="" PUBLIC_KEY="" MAC_KEY="" DUMMY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --server) SERVER=$2; shift 2 ;;
    --public-key) PUBLIC_KEY=$2; shift 2 ;;
    --mac-key) MAC_KEY=$2; shift 2 ;;
    --dummy-keys) DUMMY=1; shift ;;
    -h|--help) awk 'NR > 1 && !/^#/ { exit } NR > 1 { sub(/^# ?/, ""); print }' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
fail() { echo "fota_provision: $*" >&2; exit 1; }
if [ "$ULTRASONIC" = keep ]; then
  ULTRASONIC=$(sudo cat /etc/sdv-demo/agent.json 2>/dev/null | python3 -c '
import json, sys
try:
    u = json.load(sys.stdin)["ultrasonic"]
    print("%d:%d" % (int(u["trigger_line"]), int(u["echo_line"])))
except Exception:
    pass' || true)
  [ -z "$ULTRASONIC" ] || echo "  keeping the ultrasonic sensor on lines $ULTRASONIC (SDV_ULTRASONIC= to remove it)"
fi
# Where the binaries come from: built on this Pi, or SDV_PI_BIN.
pi_bin() {
  if [ -n "${SDV_PI_BIN:-}" ]; then echo "$SDV_PI_BIN/$2"; else echo "$ROOT/rust/$1/target/release/$2"; fi
}
FOTA_BIN=$(pi_bin sdv-fota sdv-fota) LAUNCHER_BIN=$(pi_bin sdv-fota sdv-fota-launcher)
HEALTH_BIN=$(pi_bin sdv-picarx sdv-picarx-health) AGENT_BIN=$(pi_bin sdv-demo sdv-car-agent)
if [ "$DUMMY" = 1 ]; then
  [ -z "$PUBLIC_KEY$MAC_KEY" ] || fail "--dummy-keys and --public-key/--mac-key do not go together"
  dummy() { python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))[sys.argv[2]])' "$ROOT/deploy/demo/dummy-keys.json" "$1"; }
  PUBLIC_KEY=$(dummy public_key_hex)
  MAC_KEY=$(dummy mac_key_hex)
  echo "注意: ダミーの鍵（deploy/demo/dummy-keys.json、だれでも使える）を入れます。タイヤを浮かせた台の上だけで使ってください" >&2
fi
python3 -c "import sys; c, g = float(sys.argv[1]), float(sys.argv[2]); sys.exit(0 if 0 < c <= g <= 1 else 1)" \
  "$MAX_FORWARD_POWER" "$MAX_FORWARD_POWER_CEILING" \
  || fail "need 0 < SDV_MAX_FORWARD_POWER ($MAX_FORWARD_POWER) <= SDV_MAX_FORWARD_POWER_CEILING ($MAX_FORWARD_POWER_CEILING) <= 1"
[ -n "$SERVER" ] && [ -n "$PUBLIC_KEY" ] && [ -n "$MAC_KEY" ] || fail "--server and either --public-key/--mac-key or --dummy-keys are required (see --help)"
[[ "$PUBLIC_KEY" =~ ^[0-9a-fA-F]{64}$ ]] || fail "--public-key must be 64 hex digits"
[[ "$MAC_KEY" =~ ^[0-9a-fA-F]{32,}$ ]] || fail "--mac-key must be at least 32 hex digits"
[ -z "$ULTRASONIC" ] || [[ "$ULTRASONIC" =~ ^[0-9]+:[0-9]+$ ]] || fail "SDV_ULTRASONIC must be <trigger>:<echo>, e.g. 27:22"
findmnt --mountpoint /var/lib/sdv-fota >/dev/null || fail "/var/lib/sdv-fota is not mounted (pi_bringup.md, stage 1)"
[ -f "$CALIB" ] || fail "$CALIB is missing (tools/pi/calib)"
for f in "$IMAGES/sdv-picarx-1.0" "$FOTA_BIN" "$LAUNCHER_BIN" "$HEALTH_BIN" "$AGENT_BIN"; do
  [ -e "$f" ] || fail "$f is missing: run tools/pi/build_demo_images.sh first (or tools/demo/update_pi.sh on the PC)"
done
if pgrep -x sdv-picarx >/dev/null && ! systemctl is-active --quiet sdv-fota-launcher.service; then
  fail "a sdv-picarx is running (tools/pi/calib/host.sh?): stop it first"
fi

echo "== 1. the application account and the binaries"
id sdv-app >/dev/null 2>&1 || sudo useradd --system --user-group --home-dir /nonexistent --no-create-home --shell /usr/sbin/nologin sdv-app
sudo install -m 0755 "$FOTA_BIN" /usr/bin/sdv-fota
sudo install -m 0755 "$LAUNCHER_BIN" /usr/bin/sdv-fota-launcher
sudo install -m 0755 "$HEALTH_BIN" /usr/bin/sdv-picarx-health
sudo install -m 0755 "$AGENT_BIN" /usr/bin/sdv-car-agent

echo "== 2. the vehicle host's configuration (calibration from $CALIB)"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
python3 - "$ROOT/rust/sdv-picarx/config/pi5.fota.disabled.example.json" "$CALIB" "$TMP/vehicle.json" "$MAX_FORWARD_POWER" "$MAX_FORWARD_POWER_CEILING" <<'PY'
import json, os, sys
base = json.load(open(sys.argv[1]))
calib = json.load(open(sys.argv[2]))
cap = float(sys.argv[4])
ceiling = float(sys.argv[5])
base["gpio_chip"] = "/dev/gpiochip0"            # the RP1 on the Pi 5 (checked with sdv-picarx-discover)
base["motor"] = calib["motor"]
base["vehicle"] = dict(calib["vehicle"])
power = float(base["vehicle"].get("max_forward_power", 0.0))
if power > cap:
    # The calibration may still hold max_forward_power 1.0 from measuring the duty directly.
    print(f"  max_forward_power {power} in the calibration is above the cap {cap}: using {cap}"
          " (ADR-0006; SDV_MAX_FORWARD_POWER to change the cap)")
    base["vehicle"]["max_forward_power"] = cap
else:
    print(f"  max_forward_power {power} (cap {cap})")
# Keep a limit set from the live screen earlier (up to the ceiling), instead of resetting it.
try:
    kept = json.load(open("/etc/sdv-picarx/vehicle.json"))["vehicle"]["max_forward_power"]
    if 0 < float(kept) <= ceiling:
        base["vehicle"]["max_forward_power"] = float(kept)
        print(f"  keeping max_forward_power {kept} set earlier (ceiling {ceiling})")
except (OSError, KeyError, ValueError, TypeError):
    pass
base["core_config"] = "/etc/sdv-picarx/core.json"
json.dump(base, open(sys.argv[3], "w"), indent=2)
PY
echo '{"schema": 1, "steering": {"max_steer_angle_rad": 0.35}}' > "$TMP/core.json"
sudo install -d -o root -g root -m 0755 /etc/sdv-picarx
sudo install -o root -g root -m 0644 "$TMP/vehicle.json" /etc/sdv-picarx/vehicle.json
[ -e /etc/sdv-picarx/core.json ] || sudo install -o root -g root -m 0644 "$TMP/core.json" /etc/sdv-picarx/core.json

echo "== 3. the first image (v1.0) in slot a"
sudo install -d -o root -g root -m 0755 /var/lib/sdv-fota/slots /var/lib/sdv-fota/slots/a /var/lib/sdv-fota/slots/b
if sudo sdv-fota status --state-root /var/lib/sdv-fota >/dev/null 2>&1; then
  echo "   already initialized:"; sudo sdv-fota status --state-root /var/lib/sdv-fota | grep -E '^(active_version|trial)' | sed 's/^/   /'
else
  sudo install -o root -g root -m 0755 "$IMAGES/sdv-picarx-1.0" /var/lib/sdv-fota/slots/a/sdv-image.bin
  sudo sdv-fota init --state-root /var/lib/sdv-fota --active-slot a --active-version 1.0.0 --security-version 1
fi

echo "== 4. the trusted public key and the launcher's identity"
sudo install -d -o root -g root -m 0755 /etc/sdv-fota
printf 'demo %s\n' "$PUBLIC_KEY" | sudo tee /etc/sdv-fota/trusted-keys >/dev/null
sudo chmod 0644 /etc/sdv-fota/trusted-keys
GROUPS_CSV=$(for g in i2c gpio; do getent group "$g" | cut -d: -f3; done | paste -sd, -)
printf 'SDV_FOTA_APP_UID=%s\nSDV_FOTA_APP_GID=%s\nSDV_FOTA_APP_GROUPS=%s\nSDV_FOTA_ECU_APP_UID=%s\nSDV_FOTA_ECU_APP_GID=%s\nSDV_FOTA_ECU_APP_GROUPS=\nSDV_PICARX_CONFIG=/etc/sdv-picarx/vehicle.json\n' \
  "$(id -u sdv-app)" "$(id -g sdv-app)" "$GROUPS_CSV" "$(id -u sdv-app)" "$(id -g sdv-app)" | sudo tee /etc/default/sdv-fota-launcher >/dev/null
sudo chmod 0644 /etc/default/sdv-fota-launcher

echo "== 5. the car agent"
sudo install -d -o root -g root -m 0700 /etc/sdv-demo
printf '%s\n' "$MAC_KEY" | sudo tee /etc/sdv-demo/mac.key >/dev/null
sudo chmod 0600 /etc/sdv-demo/mac.key
python3 - "$ROOT/deploy/demo/agent.example.json" "$SERVER" "$PUBLIC_KEY" "$TMP/agent.json" "$MAX_FORWARD_POWER_CEILING" "$ULTRASONIC" "$TMP/vehicle.json" "$CALIB" <<'PY'
import json, os, sys
agent = json.load(open(sys.argv[1]))
# A calibration set from the screen is written back here too, so provisioning again keeps it (#235).
agent["calibration_file"] = os.path.abspath(sys.argv[8])
agent["server_ws"] = f"ws://{sys.argv[2]}:8090/"
agent["config_public_key_hex"] = sys.argv[3]
agent["max_forward_power_ceiling"] = float(sys.argv[5])
if sys.argv[6]:
    trigger, echo = (int(x) for x in sys.argv[6].split(":"))
    vehicle = json.load(open(sys.argv[7]))
    taken = {vehicle["left_direction_line"], vehicle["right_direction_line"]}
    if trigger == echo or {trigger, echo} & taken:
        sys.exit(f"fota_provision: ultrasonic lines {trigger}:{echo} must differ from each other and from the motor direction lines {sorted(taken)}")
    agent["ultrasonic"] = {"gpio_chip": vehicle["gpio_chip"], "trigger_line": trigger, "echo_line": echo}
    print(f"  ultrasonic sensor: trigger {trigger}, echo {echo} on {vehicle['gpio_chip']}")
else:
    agent.pop("ultrasonic", None)
    print("  no ultrasonic sensor (SDV_ULTRASONIC): the speed is predicted from the commands only")
json.dump(agent, open(sys.argv[4], "w"), indent=2)
PY
sudo install -o root -g root -m 0600 "$TMP/agent.json" /etc/sdv-demo/agent.json

echo "== 6. systemd"
# /run/sdv-picarx (the app's sockets) is made at boot by tmpfiles, owned by sdv-app.
sudo install -m 0644 "$ROOT/deploy/tmpfiles/sdv-picarx.conf" /etc/tmpfiles.d/sdv-picarx.conf
sudo systemd-tmpfiles --create /etc/tmpfiles.d/sdv-picarx.conf
sudo install -m 0644 "$ROOT/deploy/systemd/var-lib-sdv\\x2dfota.mount" /etc/systemd/system/
sudo install -m 0644 "$ROOT/deploy/systemd/sdv-fota-loop.service" /etc/systemd/system/
sudo install -m 0644 "$ROOT/deploy/systemd/sdv-fota-launcher.service" /etc/systemd/system/
sudo install -m 0644 "$ROOT/deploy/systemd/sdv-car-agent.service" /etc/systemd/system/
sudo systemctl daemon-reload
# Re-attaches /srv/sdv-fota.img after a reboot (file-backed setup); skipped when there is no such file.
sudo systemctl enable sdv-fota-loop.service
sudo systemctl enable --now sdv-fota-launcher.service
sudo systemctl enable --now sdv-car-agent.service
sudo systemctl restart sdv-fota-launcher.service sdv-car-agent.service
sleep 3
systemctl --no-pager --lines=5 status sdv-fota-launcher.service sdv-car-agent.service || true
echo
echo "完了。PC の画面（http://$SERVER:8080/）の「車: 接続」を見てください。"
echo "ログ: journalctl -u sdv-fota-launcher -u sdv-car-agent -f"
