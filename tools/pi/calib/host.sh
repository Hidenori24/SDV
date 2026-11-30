#!/usr/bin/env bash
# Run the vehicle host with the calibration config, and start it again whenever it stops.
#
# The host stops on purpose when its input goes stale, which happens at the end of every probe.py
# run. This loop lets you change a value with set.py and send the next probe without restarting
# anything by hand. Every start reads the config again, sets the motor PWM to 0, and waits for input.
# Stop the loop with Ctrl+C.
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
CONFIG=${SDV_CALIB_CONFIG:-$HOME/picarx-calib.json}
HOST="$ROOT/rust/sdv-picarx/target/debug/sdv-picarx"
[ -x "$HOST" ] || { echo "$HOST がありません。先に tools/pi/bringup_check.sh でビルドしてください"; exit 1; }
[ -e "$CONFIG" ] || { echo "$CONFIG がありません。先に tools/pi/calib/init.sh を実行してください"; exit 1; }
trap 'echo; echo "host.sh を止めました"; exit 0' INT TERM
QUICK_FAILS=0
while true; do
  echo "--- 車両アプリを起動します（入力待ち） $(date +%T)"
  STARTED=$SECONDS
  "$HOST" --config "$CONFIG"
  CODE=$?
  # A host that ran a probe stops on stale input after some seconds. One that exits at once could not
  # start at all (a GPIO line held by another process, a bad config): stop instead of looping.
  if [ $((SECONDS - STARTED)) -lt 2 ]; then QUICK_FAILS=$((QUICK_FAILS + 1)); else QUICK_FAILS=0; fi
  if [ "$QUICK_FAILS" -ge 3 ]; then
    echo "--- 起動してすぐに止まるのが 3 回続いたので、やめます。上のエラーを見てください"
    echo "    Errno 16（使用中）なら、別の sdv-picarx が動いていないか: pgrep -a sdv-picarx"
    exit 1
  fi
  echo "--- 車両アプリが止まりました（終了コード $CODE）。1 秒後に起動し直します"
  sleep 1
done
