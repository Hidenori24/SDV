#!/usr/bin/env python3
"""Commissioning input peer: keeps the vehicle host fed with a "stand still" frame.

Sends one frame every 20 ms to the host's input socket: no throttle, no brake, centered steering,
E-stop asserted, and a vehicle state of zero speed. It lets the `sdv-picarx` host run its 10 ms loop
on the real Pi with zero output, so the I2C / GPIO / health-socket path can be checked before any
calibration.

The vehicle state here is NOT measured. It claims the car is standing still, which is true only
because E-stop is asserted and the drive power is zero. Do not use this with a configuration that can
drive the motors. Stop it with Ctrl+C: the host then sees stale input and stops the motors.

    python3 tools/pi/hold_input.py [/tmp/sdv-picarx-input.sock]
"""
import json
import socket
import sys
import time

PATH = sys.argv[1] if len(sys.argv) > 1 else "/tmp/sdv-picarx-input.sock"
PERIOD_S = 0.02
ZERO_STATE = {"t": 0.0, "x": 0.0, "y": 0.0, "yaw": 0.0, "v": 0.0, "yaw_rate": 0.0, "wheel_omega": 0.0}


def main() -> int:
    sequence = 0
    waiting = False
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as peer:
        try:
            while True:
                sequence += 1
                frame = {
                    "sequence": sequence,
                    "sampled_at_monotonic_ns": time.monotonic_ns(),
                    "throttle": 0.0,
                    "brake": 0.0,
                    "steer": 0.0,
                    "estop": True,
                    "vehicle": ZERO_STATE,
                }
                try:
                    peer.sendto(json.dumps(frame).encode(), PATH)
                    if waiting:
                        print(f"sending to {PATH}", flush=True)
                        waiting = False
                except (FileNotFoundError, ConnectionRefusedError):
                    if not waiting:
                        print(f"waiting for the host to create {PATH} ...", flush=True)
                        waiting = True
                time.sleep(PERIOD_S)
        except KeyboardInterrupt:
            print(f"stopped after {sequence} frames", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
