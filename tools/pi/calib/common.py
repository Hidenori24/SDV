"""Shared helpers for the calibration commands in tools/pi/calib."""
import json
import os
import sys
from pathlib import Path

CONFIG = Path(os.environ.get("SDV_CALIB_CONFIG", Path.home() / "picarx-calib.json"))


def load() -> dict:
    if not CONFIG.exists():
        sys.exit(f"{CONFIG} がありません。先に tools/pi/calib/init.sh を実行してください")
    return json.loads(CONFIG.read_text())


def save(config: dict) -> None:
    tmp = CONFIG.with_name(CONFIG.name + ".tmp")
    tmp.write_text(json.dumps(config, indent=2, ensure_ascii=False) + "\n")
    os.replace(tmp, CONFIG)


def problems(config: dict) -> list:
    """The limits the vehicle host itself checks (Calibration::is_valid, MotorCalibration::is_valid)."""
    m, v = config["motor"], config["vehicle"]
    out = []
    if not 0.0 <= m["minimum_duty"] <= 1.0:
        out.append("motor.minimum_duty は 0〜1")
    if not m["minimum_duty"] <= m["maximum_duty"] <= 1.0:
        out.append("motor.maximum_duty は minimum_duty 以上、1 以下")
    if v["max_drive_accel_mps2"] <= 0 or v["max_steering_rad"] <= 0:
        out.append("vehicle.max_drive_accel_mps2 と vehicle.max_steering_rad は 0 より大きく")
    if v["max_steering_servo_degrees"] <= 0:
        out.append("vehicle.max_steering_servo_degrees は 0 より大きく")
    if abs(v["steering_center_degrees"]) + v["max_steering_servo_degrees"] > 90:
        out.append("|vehicle.steering_center_degrees| + vehicle.max_steering_servo_degrees は 90 以下")
    if v["steering_direction"] not in (1, -1):
        out.append("vehicle.steering_direction は 1 か -1")
    if not 0.0 <= v["max_forward_power"] <= 1.0:
        out.append("vehicle.max_forward_power は 0〜1")
    return out


def show(config: dict) -> None:
    print(json.dumps({"motor": config["motor"], "vehicle": config["vehicle"]}, indent=2, ensure_ascii=False))
