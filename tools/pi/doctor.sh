#!/usr/bin/env bash
# On the Pi: check the live demo's setup in one go and say what to fix (#234).
#
#   tools/pi/doctor.sh
#
# For when the screen cannot tell (the car agent is down, or cannot reach the PC): the data volume,
# the services and their last errors, the socket directory, the keys (fingerprints as the screen shows
# them), the agent's and the vehicle host's settings, the PC's reachability and the demo images.
# Prints one line per check: ✓ fine, ! worth a look, ✗ broken (with what to do). Exits 1 if any ✗.
# Read-only: it asks for sudo to read root's files and the journal, and changes nothing.
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SUDO=""
[ "$(id -u)" = 0 ] || SUDO="sudo"
case "${1:-}" in
  -h|--help) awk 'NR > 1 && !/^#/ { exit } NR > 1 { sub(/^# ?/, ""); print }' "$0"; exit 0 ;;
  "") ;;
  *) echo "unknown option: $1 (try --help)" >&2; exit 2 ;;
esac

BAD=0
ok()   { printf '  \033[32m✓\033[0m %s\n' "$1"; }
warn() { printf '  \033[33m!\033[0m %s\n' "$1"; [ -z "${2:-}" ] || printf '      → %s\n' "$2"; }
bad()  { printf '  \033[31m✗\033[0m %s\n' "$1"; [ -z "${2:-}" ] || printf '      → %s\n' "$2"; BAD=$((BAD + 1)); }
section() { printf '\n%s\n' "$1"; }
reprovision="git pull して tools/pi/fota_provision.sh を打ち直す"

# The fingerprint the screen shows (#232): first 4 bytes of SHA-256("sdv-demo/1 fingerprint" || key).
fingerprint() { python3 -c 'import hashlib, sys; print(hashlib.sha256(b"sdv-demo/1 fingerprint" + bytes.fromhex(sys.argv[1])).hexdigest()[:8])' "$1"; }
dummy() { python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))[sys.argv[2]])' "$ROOT/deploy/demo/dummy-keys.json" "$1"; }
json_get() { $SUDO python3 -c 'import json, sys
value = json.load(open(sys.argv[1]))
for key in sys.argv[2].split("."):
    value = value.get(key) if isinstance(value, dict) else None
print("" if value is None else value)' "$1" "$2" 2>/dev/null; }

section "データ領域（/var/lib/sdv-fota）"
if source=$(findmnt -n -o SOURCE --mountpoint /var/lib/sdv-fota 2>/dev/null) && [ -n "$source" ]; then
  ok "マウント済み（$source）"
else
  bad "マウントされていません" "ファイルをループデバイスにしているなら: sudo systemctl start sdv-fota-loop.service 'var-lib-sdv\\x2dfota.mount'。ユニットが無ければ $reprovision"
fi
if [ -f /srv/sdv-fota.img ]; then
  if systemctl is-enabled --quiet sdv-fota-loop.service 2>/dev/null; then
    ok "再起動のあとにつなぎ直すユニット（sdv-fota-loop）が有効"
  else
    bad "/srv/sdv-fota.img があるのに、つなぎ直すユニット（sdv-fota-loop）が有効ではない（再起動でマウントが外れる）" "$reprovision"
  fi
fi

section "サービス"
for unit in sdv-fota-launcher.service sdv-car-agent.service; do
  state=$(systemctl is-active "$unit" 2>/dev/null)
  restarts=$(systemctl show -p NRestarts --value "$unit" 2>/dev/null)
  if [ "$state" = active ]; then
    ok "$unit: active${restarts:+（再起動 $restarts 回）}"
  else
    bad "$unit: ${state:-unknown}${restarts:+（再起動 $restarts 回）}" "最後のログ（下）を見る。直したら sudo systemctl reset-failed $unit && sudo systemctl restart $unit"
    $SUDO journalctl -u "$unit" -b -n 40 --no-pager -o cat 2>/dev/null \
      | grep -v -E 'Scheduled restart job|^Starting |^Started |^Stopped |Deactivated successfully|^Consumed ' \
      | tail -n 6 | sed 's/^/        | /'
  fi
done
if [ -x /usr/bin/sdv-picarx-health ]; then
  if $SUDO /usr/bin/sdv-picarx-health --socket /run/sdv-picarx/health.sock >/dev/null 2>&1; then
    ok "車両アプリ: READY"
  else
    bad "車両アプリ: 応答なし（NOT READY）" "launcher が active でも、入力が途絶えると止まる。sdv-car-agent も動いているか見る"
  fi
fi

section "ソケットの置き場（/run/sdv-picarx）"
if [ -f /etc/tmpfiles.d/sdv-picarx.conf ]; then
  ok "tmpfiles の設定がある"
else
  bad "/etc/tmpfiles.d/sdv-picarx.conf が無い（車両アプリがソケットを作れない）" "$reprovision"
fi
owner=$($SUDO stat -c %U /run/sdv-picarx 2>/dev/null)
if [ "$owner" = sdv-app ]; then
  ok "持ち主 sdv-app"
else
  bad "持ち主が ${owner:-（フォルダが無い）}（sdv-app のはず）" "$reprovision"
fi
for sock in health.sock input.sock; do
  if $SUDO test -S "/run/sdv-picarx/$sock"; then ok "$sock がある"; else bad "$sock が無い" "車両アプリが起動できていない。上のサービスのログを見る"; fi
done

section "鍵（画面の「5. 鍵」と同じ指紋）"
dummy_mac=$(fingerprint "$(dummy mac_key_hex)")
dummy_public=$(fingerprint "$(dummy public_key_hex)")
label() { if [ "$1" = "$2" ]; then echo "$1（ダミー）"; else echo "$1"; fi; }
if mac=$($SUDO cat /etc/sdv-demo/mac.key 2>/dev/null | tr -d ' \n') && [ -n "$mac" ]; then
  ok "MAC: $(label "$(fingerprint "$mac")" "$dummy_mac")"
else
  bad "/etc/sdv-demo/mac.key が無い" "$reprovision"
fi
public=$(json_get /etc/sdv-demo/agent.json config_public_key_hex)
if [ -n "$public" ]; then
  ok "署名（Config・出力の上限）: $(label "$(fingerprint "$public")" "$dummy_public")"
else
  bad "/etc/sdv-demo/agent.json に config_public_key_hex が無い" "$reprovision"
fi
trusted=$($SUDO awk '!/^#/ && NF >= 2 { print $2 }' /etc/sdv-fota/trusted-keys 2>/dev/null)
if [ -n "$trusted" ]; then
  for key in $trusted; do ok "署名（FW の更新）: $(label "$(fingerprint "$key")" "$dummy_public")"; done
  [ -z "$public" ] || printf '%s\n' "$trusted" | grep -qx "$public" \
    || warn "FW の更新の鍵と、Config の鍵が違う（同じ PC から送るなら同じはず）" "$reprovision"
else
  bad "/etc/sdv-fota/trusted-keys が無い" "$reprovision"
fi
echo "      PC の指紋は、画面の「5. 鍵」の PC の列と比べる"

section "PC（サーバ）"
server_ws=$(json_get /etc/sdv-demo/agent.json server_ws)
host=$(printf '%s' "$server_ws" | sed -E 's#^[a-z]+://##; s#[:/].*$##')
if [ -z "$host" ]; then
  bad "/etc/sdv-demo/agent.json に server_ws が無い" "$reprovision"
else
  case "$host" in
    localhost|127.*) bad "server_ws が $server_ws（Pi 自身）" "tools/pi/fota_provision.sh --server <PC の IP> で打ち直す" ;;
  esac
  for port in 8090 8080; do
    if timeout 2 bash -c "exec 3<>/dev/tcp/$host/$port" 2>/dev/null; then
      ok "$host:$port につながる"
    else
      bad "$host:$port につながらない" "PC で sdv-demo-server が動いているか、PC の IP が変わっていないか（PC で hostname -I）、PC のファイアウォール（ufw なら sudo ufw allow 8080,8090/tcp）"
    fi
  done
fi

section "車両の設定（/etc/sdv-picarx/vehicle.json）"
if $SUDO test -f /etc/sdv-picarx/vehicle.json; then
  power=$(json_get /etc/sdv-picarx/vehicle.json vehicle.max_forward_power)
  ceiling=$(json_get /etc/sdv-demo/agent.json max_forward_power_ceiling)
  ok "出力の上限 ${power:-?}（天井 ${ceiling:-?}）"
  ok "モーターの向き: 左 $(json_get /etc/sdv-picarx/vehicle.json motor.left_forward_high)・右 $(json_get /etc/sdv-picarx/vehicle.json motor.right_forward_high)、デューティ $(json_get /etc/sdv-picarx/vehicle.json motor.minimum_duty)〜$(json_get /etc/sdv-picarx/vehicle.json motor.maximum_duty)"
  ok "ステア: 中立 $(json_get /etc/sdv-picarx/vehicle.json vehicle.steering_center_degrees)°・振れ幅 $(json_get /etc/sdv-picarx/vehicle.json vehicle.max_steering_servo_degrees)°・向き $(json_get /etc/sdv-picarx/vehicle.json vehicle.steering_direction)"
  python3 -c 'import sys; sys.exit(0 if float(sys.argv[1] or 0) > 0 else 1)' "$(json_get /etc/sdv-picarx/vehicle.json motor.maximum_duty)" \
    || bad "maximum_duty が 0（車輪が回らない）" "較正（tools/pi/calib）のあとで fota_provision.sh を打ち直す"
else
  bad "/etc/sdv-picarx/vehicle.json が無い" "$reprovision"
fi

section "デモのイメージ（~/sdv-demo-images）"
for variant in 1.0 1.1 broken; do
  if [ -f "$HOME/sdv-demo-images/sdv-picarx-$variant" ]; then
    ok "sdv-picarx-$variant"
  else
    warn "sdv-picarx-$variant が無い" "tools/pi/build_demo_images.sh。PC の demo-images/ にも scp で持っていく"
  fi
done

echo
if [ "$BAD" = 0 ]; then
  echo "問題は見つかりませんでした。"
else
  echo "✗ が $BAD 件あります。上から順に直してください。"
  exit 1
fi
