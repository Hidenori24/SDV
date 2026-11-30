#!/usr/bin/env python3
"""Send one fixed command to the vehicle host for a few seconds, then stop.

    tools/pi/calib/probe.py --steer 0                  # steering to the center, no drive
    tools/pi/calib/probe.py --steer 1                  # steering to one end (center + travel)
    tools/pi/calib/probe.py --throttle 0.2 --seconds 2 # rear wheels, only with the tires lifted
    tools/pi/calib/probe.py --throttle 0.2 --estop     # E-stop asserted: the wheels must not turn

Frames go out every 20 ms. When the time is up the frames stop, the host sees stale input and
stops the motors, and host.sh starts the host again for the next probe.

The vehicle state in each frame claims zero speed. It is not measured: this is for calibration with
the tires lifted, not for driving. Throttle is limited to 0.5 and the duration to 10 seconds.
"""
import argparse
import json
import socket
import sys
import time

import common

PERIOD_S = 0.02
ZERO_STATE = {"t": 0.0, "x": 0.0, "y": 0.0, "yaw": 0.0, "v": 0.0, "yaw_rate": 0.0, "wheel_omega": 0.0}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--steer", type=float, default=0.0, help="-1 .. 1 (default 0)")
    parser.add_argument("--throttle", type=float, default=0.0, help="0 .. 0.5 (default 0)")
    parser.add_argument("--seconds", type=float, default=3.0, help="0.2 .. 10 (default 3)")
    parser.add_argument("--estop", action="store_true", help="assert E-stop (the motors must stay stopped)")
    args = parser.parse_args()
    if not -1.0 <= args.steer <= 1.0:
        parser.error("--steer は -1 〜 1")
    if not 0.0 <= args.throttle <= 0.5:
        parser.error("--throttle は 0 〜 0.5（較正なので上限を低くしています）")
    if not 0.2 <= args.seconds <= 10.0:
        parser.error("--seconds は 0.2 〜 10")

    config = common.load()
    path = config["input_socket"]
    power = min(1.0, args.throttle * 2.0 / config["vehicle"]["max_drive_accel_mps2"]) * config["vehicle"]["max_forward_power"]
    print(f"steer {args.steer:+.2f}, throttle {args.throttle:.2f}, estop {args.estop}, {args.seconds:.1f} s"
          f"（駆動の強さの目安 {power:.2f}。max_forward_power {config['vehicle']['max_forward_power']}）", flush=True)

    sequence = 0
    started = None
    waiting_since = time.monotonic()
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as peer:
        try:
            while started is None or time.monotonic() - started < args.seconds:
                sequence += 1
                frame = {
                    "sequence": sequence,
                    "sampled_at_monotonic_ns": time.monotonic_ns(),
                    "throttle": args.throttle,
                    "brake": 0.0,
                    "steer": args.steer,
                    "estop": args.estop,
                    "vehicle": ZERO_STATE,
                }
                try:
                    peer.sendto(json.dumps(frame).encode(), path)
                    if started is None:
                        started = time.monotonic()
                except (FileNotFoundError, ConnectionRefusedError):
                    if time.monotonic() - waiting_since > 10:
                        print(f"{path} に送れません。host.sh は動いていますか？", file=sys.stderr)
                        return 1
                time.sleep(PERIOD_S)
        except KeyboardInterrupt:
            print("途中で止めました", flush=True)
            return 130
    print("送り終わりました（車両アプリは入力が古くなって止まり、host.sh が起動し直します）", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
