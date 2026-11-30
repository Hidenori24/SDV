#!/usr/bin/env python3
"""Show or change one calibration value in ~/picarx-calib.json.

    tools/pi/calib/set.py                                   # show the current values
    tools/pi/calib/set.py vehicle.steering_center_degrees 3
    tools/pi/calib/set.py motor.left_forward_high false

The change is refused when the result would break a limit the vehicle host checks. host.sh picks up
the new value the next time the host starts (after the current probe ends).
"""
import json
import sys

import common

EDITABLE = {
    "motor.left_forward_high": bool,
    "motor.right_forward_high": bool,
    "motor.minimum_duty": float,
    "motor.maximum_duty": float,
    "vehicle.max_steering_servo_degrees": float,
    "vehicle.steering_center_degrees": float,
    "vehicle.steering_direction": float,
    "vehicle.max_forward_power": float,
}


def main(argv: list) -> int:
    config = common.load()
    if not argv:
        common.show(config)
        return 0
    if len(argv) != 2 or argv[0] not in EDITABLE:
        print(__doc__.strip(), file=sys.stderr)
        print("変えられる値: " + ", ".join(EDITABLE), file=sys.stderr)
        return 2
    key, raw = argv
    kind = EDITABLE[key]
    if kind is bool:
        if raw.lower() not in ("true", "false"):
            sys.exit(f"{key} は true か false")
        value = raw.lower() == "true"
    else:
        try:
            value = float(raw)
        except ValueError:
            sys.exit(f"{key} は数字: {raw!r}")
    section, name = key.split(".")
    before = config[section][name]
    config[section][name] = value
    errors = common.problems(config)
    if errors:
        sys.exit("変えませんでした: " + " / ".join(errors))
    common.save(config)
    print(f"{key}: {json.dumps(before)} -> {json.dumps(value)}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
