#!/usr/bin/env bash
# Copy the calibration starting point to ~/picarx-calib.json. Never overwrites an existing file.
# Starting values: drive power 0, steering travel 5 degrees, steering center 0 degrees.
set -euo pipefail
CONFIG=${SDV_CALIB_CONFIG:-$HOME/picarx-calib.json}
if [ -e "$CONFIG" ]; then
  echo "$CONFIG はもうあります（上書きしません）。最初からやり直すなら、消してから実行してください"
  exit 0
fi
install -m 0644 "$(dirname "$0")/picarx.calib.json" "$CONFIG"
echo "$CONFIG を作りました"
