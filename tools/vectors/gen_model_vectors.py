#!/usr/bin/env python3
"""Generate tests/vectors/model.json: shared test vectors for the Model layer (issue #183, ADR-0004 option E).

The expected values come from this file, a third implementation written from the documented formulas
(src/model/*.h comments, docs). The C++ tests (tests/test_model_vectors.cpp) and the Rust tests
(rust/sdv-core/tests/model_vectors.rs) read the same JSON, so changing a formula on one side only fails.

When a Model formula changes on purpose: change C++ and Rust in the same PR, change the formula here,
and regenerate:   python3 tools/vectors/gen_model_vectors.py
"""
import json
import math
from pathlib import Path

OUT = Path(__file__).resolve().parents[2] / "tests" / "vectors" / "model.json"

# Default parameters (the values the SWCs run with)
ENGINE = {"max_accel_mps2": 2.0}
BRAKE = {"max_decel_mps2": 4.0, "estop_max_decel_mps2": 6.0}
STEER = {"max_steer_angle_rad": 0.40, "time_constant_s": 0.15}
VEHICLE = {"wheel_radius_m": 0.03, "wheelbase_m": 0.20, "linear_drag": 0.15, "max_speed_mps": 3.0,
           "estop_decel_mps2": 6.0, "tire_friction_mu": 0.6, "gravity_mps2": 9.81}
SPEC = {"wheelbase_m": 0.20, "max_steer_angle_rad": 0.40}
PHYS = {"gravity_mps2": 9.81, "tire_friction_mu": 0.6}


def clamp(x, lo, hi):
    return min(max(x, lo), hi)


def drive_accel(throttle, estop, p):
    return 0.0 if estop else clamp(throttle, 0.0, 1.0) * p["max_accel_mps2"]


def brake_decel(brake, estop, p):
    return p["estop_max_decel_mps2"] if estop else clamp(brake, 0.0, 1.0) * p["max_decel_mps2"]


def steer_target(steer, estop, p):
    if estop:
        return 0.0
    m = p["max_steer_angle_rad"]
    return clamp(clamp(steer, -1.0, 1.0) * m, -m, m)


def steer_dynamics(current, target, dt, p):
    m = p["max_steer_angle_rad"]
    target = clamp(target, -m, m)
    if dt <= 0.0:
        return current
    tau = max(p["time_constant_s"], 1e-3)
    return current + (1.0 - math.exp(-dt / tau)) * (target - current)


def step_vehicle(s, dt, drive, brake, steer, estop, p):
    """Longitudinal, then the kinematic bicycle with the grip limit.

    The speed is signed (ADR-0007, negative = backwards). The brake and the E-Stop deceleration act
    against the motion and stop at zero. Forward-only inputs: the speed stays in [0, max]."""
    o = dict(s)
    forward = o["v"] > 0.0 or (o["v"] == 0.0 and drive >= 0.0)
    if forward:
        accel = drive - brake - p["linear_drag"] * o["v"]
        if estop:
            accel -= p["estop_decel_mps2"]
        o["v"] = clamp(o["v"] + accel * dt, 0.0, p["max_speed_mps"])
    else:
        accel = drive + brake - p["linear_drag"] * o["v"]
        if estop:
            accel += p["estop_decel_mps2"]
        o["v"] = clamp(o["v"] + accel * dt, -p["max_speed_mps"], 0.0)
    o["wheel_omega"] = o["v"] / max(p["wheel_radius_m"], 1e-4)
    o["t"] = o["t"] + dt
    L = max(p["wheelbase_m"], 1e-3)
    if o["v"] != 0.0:
        a_lat = max(p["tire_friction_mu"] * p["gravity_mps2"], 1e-3)
        limit = math.atan(L * a_lat / (o["v"] ** 2))
        steer = clamp(steer, -limit, limit)
    o["yaw_rate"] = (o["v"] / L) * math.tan(steer)
    o["yaw"] = o["yaw"] + o["yaw_rate"] * dt
    o["x"] = o["x"] + o["v"] * math.cos(o["yaw"]) * dt
    o["y"] = o["y"] + o["v"] * math.sin(o["yaw"]) * dt
    return o


GEAR = {"switch_hold_s": 0.5, "stopped_speed_mps": 0.02}
DIRECTION = {"N": 0.0, "D": 1.0, "R": -1.0}


def step_gear(s, request, v, estop, dt, p):
    """ADR-0007: N at once (and on E-Stop); from N into D/R at once unless rolling the other way;
    between D and R (or against the rolling direction) after standing still for switch_hold_s."""
    if estop or request == "N":
        return {"gear": "N", "stopped_for_s": 0.0}
    if request == s["gear"]:
        return {"gear": s["gear"], "stopped_for_s": 0.0}
    rolling_against = v * DIRECTION[request] < -p["stopped_speed_mps"]
    if s["gear"] == "N" and not rolling_against:
        return {"gear": request, "stopped_for_s": 0.0}
    if abs(v) > p["stopped_speed_mps"]:
        return {"gear": s["gear"], "stopped_for_s": 0.0}
    stopped_for = s["stopped_for_s"] + max(dt, 0.0)
    if stopped_for >= p["switch_hold_s"] - 1e-6:
        return {"gear": request, "stopped_for_s": 0.0}
    return {"gear": s["gear"], "stopped_for_s": stopped_for}


def geared_drive(mag, gear, request):
    return 0.0 if gear != request else mag * DIRECTION[gear]


def max_steer_at_speed(v, spec, phys):
    v = abs(v)
    if v == 0.0:
        return spec["max_steer_angle_rad"]
    L = max(spec["wheelbase_m"], 1e-3)
    a = max(phys["tire_friction_mu"] * phys["gravity_mps2"], 1e-3)
    return min(spec["max_steer_angle_rad"], math.atan(L * a / (v * v)))


def yaw_rate_at_full_lock(v, spec, phys):
    L = max(spec["wheelbase_m"], 1e-3)
    return (v / L) * math.tan(max_steer_at_speed(v, spec, phys))


def derive(spec, phys):
    L = max(spec["wheelbase_m"], 1e-3)
    r = L / math.tan(spec["max_steer_angle_rad"])
    a = phys["tire_friction_mu"] * phys["gravity_mps2"]
    return {"min_turn_radius_m": r, "max_lateral_accel_mps2": a, "critical_speed_mps": math.sqrt(a * r)}


def round_floats(x):
    if isinstance(x, float):
        return float(f"{x:.12g}")
    if isinstance(x, dict):
        return {k: round_floats(v) for k, v in x.items()}
    if isinstance(x, list):
        return [round_floats(v) for v in x]
    return x


def state(**kw):
    s = {"t": 0.0, "x": 0.0, "y": 0.0, "yaw": 0.0, "v": 0.0, "yaw_rate": 0.0, "wheel_omega": 0.0}
    s.update(kw)
    return s


def main():
    crit = derive(SPEC, PHYS)["critical_speed_mps"]
    v = {"tolerance": {"abs": 1e-5, "rel": 1e-5}}
    v["_comment"] = ("Shared Model test vectors (issue #183). Generated by tools/vectors/gen_model_vectors.py; "
                     "read by the C++ tests (tests/test_model_vectors.cpp) and the Rust tests "
                     "(rust/sdv-core/tests/model_vectors.rs). Do not edit by hand.")

    v["engine"] = [{"name": n, "throttle": th, "estop": e, "params": ENGINE, "expect": drive_accel(th, e, ENGINE)}
                   for n, th, e in [("zero", 0.0, False), ("half", 0.5, False), ("full", 1.0, False),
                                    ("above range is clamped", 1.7, False), ("below range is clamped", -0.3, False),
                                    ("estop cuts drive", 0.8, True)]]
    v["brake"] = [{"name": n, "brake": b, "estop": e, "params": BRAKE, "expect": brake_decel(b, e, BRAKE)}
                  for n, b, e in [("zero", 0.0, False), ("half", 0.5, False), ("full", 1.0, False),
                                  ("above range is clamped", 2.0, False), ("below range is clamped", -1.0, False),
                                  ("estop forces its own deceleration", 0.0, True)]]
    v["steer_target"] = [{"name": n, "steer": st, "estop": e, "params": STEER, "expect": steer_target(st, e, STEER)}
                         for n, st, e in [("centre", 0.0, False), ("half left", 0.5, False), ("full right", -1.0, False),
                                          ("beyond full lock is clamped", 1.5, False), ("estop centres", 0.7, True)]]
    sd = [("one step towards the target", 0.0, 0.3, 0.01), ("from the other side", 0.2, -0.2, 0.01),
          ("target beyond the limit is clamped", 0.0, 1.0, 0.05), ("long step does not overshoot", 0.1, 0.3, 10.0),
          ("dt 0 keeps the angle", 0.12, 0.3, 0.0), ("negative dt keeps the angle", 0.12, 0.3, -0.01)]
    v["steer_dynamics"] = [{"name": n, "current": c, "target": t, "dt": dt, "params": STEER,
                            "expect": steer_dynamics(c, t, dt, STEER)} for n, c, t, dt in sd]
    v["steer_dynamics"].append({"name": "tiny time constant is floored at 1 ms", "current": 0.0, "target": 0.3,
                                "dt": 0.0005, "params": {"max_steer_angle_rad": 0.4, "time_constant_s": 0.0},
                                "expect": steer_dynamics(0.0, 0.3, 0.0005, {"max_steer_angle_rad": 0.4, "time_constant_s": 0.0})})

    cases = [
        ("accelerate from rest", state(), 0.01, 2.0, 0.0, 0.0, False),
        ("cruise with drag", state(v=1.0, x=1.0, t=1.0), 0.01, 0.0, 0.0, 0.0, False),
        ("braking stops at zero (no reverse)", state(v=0.01), 0.01, 0.0, 4.0, 0.0, False),
        ("speed is capped", state(v=2.999), 0.01, 2.0, 0.0, 0.0, False),
        ("estop adds its deceleration", state(v=2.0), 0.01, 0.0, 0.0, 0.0, True),
        ("left turn below the grip limit", state(v=1.0), 0.01, 0.15, 0.0, 0.3, False),
        ("right turn below the grip limit", state(v=1.0, yaw=0.5), 0.01, 0.15, 0.0, -0.3, False),
        ("grip limits steering above the critical speed", state(v=2.5), 0.01, 0.375, 0.0, 0.4, False),
        ("just above the critical speed", state(v=crit + 0.05), 0.01, 0.3, 0.0, 0.4, False),
        ("standing still does not turn", state(), 0.01, 0.0, 0.0, 0.4, False),
        ("heading along +y", state(v=1.0, yaw=math.pi / 2), 0.01, 0.15, 0.0, 0.0, False),
        # Backwards (ADR-0007)
        ("reverse from rest", state(), 0.01, -2.0, 0.0, 0.0, False),
        ("reversing with drag", state(v=-1.0, x=-1.0, t=1.0), 0.01, 0.0, 0.0, 0.0, False),
        ("braking while reversing stops at zero", state(v=-0.01), 0.01, 0.0, 4.0, 0.0, False),
        ("brake stronger than the reverse drive keeps the car still", state(), 0.01, -2.0, 4.0, 0.0, False),
        ("reverse speed is capped", state(v=-2.999), 0.01, -2.0, 0.0, 0.0, False),
        ("estop while reversing decelerates towards zero", state(v=-2.0), 0.01, 0.0, 0.0, 0.0, True),
        ("backwards with the wheels left turns the heading right", state(v=-1.0), 0.01, -0.15, 0.0, 0.3, False),
        ("grip limits steering backwards too", state(v=-2.5), 0.01, -0.375, 0.0, 0.4, False),
        ("reverse drive while rolling forwards only slows to zero", state(v=0.01), 0.01, -2.0, 0.0, 0.0, False),
        ("forward drive while rolling backwards only slows to zero", state(v=-0.01), 0.01, 2.0, 0.0, 0.0, False),
    ]
    v["vehicle_step"] = [{"name": n, "state": s, "dt": dt, "drive": d, "brake": b, "steer": st, "estop": e,
                          "params": VEHICLE, "expect": step_vehicle(s, dt, d, b, st, e, VEHICLE)}
                         for n, s, dt, d, b, st, e in cases]

    g = lambda gear, stopped=0.0: {"gear": gear, "stopped_for_s": stopped}
    gear_cases = [
        ("N at once", g("D"), "N", 1.0, False, 0.01),
        ("estop puts it in N", g("R"), "R", -0.5, True, 0.01),
        ("same gear stays", g("D", 0.2), "D", 1.0, False, 0.01),
        ("N to D at once when standing", g("N"), "D", 0.0, False, 0.01),
        ("N to R at once when rolling back slowly", g("N"), "R", -0.5, False, 0.01),
        ("N to D waits while rolling back", g("N"), "D", -0.5, False, 0.01),
        ("D to R waits while moving", g("D", 0.3), "R", 0.5, False, 0.01),
        ("D to R counts the standing time", g("D", 0.2), "R", 0.0, False, 0.01),
        ("D to R after standing for the hold", g("D", 0.49), "R", 0.01, False, 0.01),
        ("R to D after standing for the hold", g("R", 0.495), "D", -0.015, False, 0.01),
        ("negative dt does not count", g("D", 0.2), "R", 0.0, False, -0.01),
    ]
    v["gear"] = [{"name": n, "state": st, "request": rq, "v": sp, "estop": e, "dt": dt, "params": GEAR,
                  "expect": step_gear(st, rq, sp, e, dt, GEAR)} for n, st, rq, sp, e, dt in gear_cases]
    v["geared_drive"] = [{"name": n, "drive": d, "gear": gr, "request": rq, "expect": geared_drive(d, gr, rq)}
                         for n, d, gr, rq in [("D drives forwards", 1.2, "D", "D"), ("R drives backwards", 1.2, "R", "R"),
                                              ("N does not drive", 1.2, "N", "N"),
                                              ("waiting for the change does not drive", 1.2, "D", "R")]]

    speeds = [("standing", 0.0), ("negative speed", -1.0), ("backwards above critical", -(crit + 0.05)), ("slow: full lock", 0.5), ("below critical", crit - 0.05),
              ("above critical", crit + 0.05), ("fast", 3.0)]
    v["tire_limit"] = [{"name": n, "v": sp, "spec": SPEC, "physics": PHYS,
                        "expect": {"max_steer_rad": max_steer_at_speed(sp, SPEC, PHYS),
                                   "yaw_rate_at_full_lock": yaw_rate_at_full_lock(sp, SPEC, PHYS)}} for n, sp in speeds]
    ice = {"gravity_mps2": 9.81, "tire_friction_mu": 0.1}
    v["tire_limit"].append({"name": "ice limits already at 1 m/s", "v": 1.0, "spec": SPEC, "physics": ice,
                            "expect": {"max_steer_rad": max_steer_at_speed(1.0, SPEC, ice),
                                       "yaw_rate_at_full_lock": yaw_rate_at_full_lock(1.0, SPEC, ice)}})
    v["derive"] = [{"name": "default", "spec": SPEC, "physics": PHYS, "expect": derive(SPEC, PHYS)},
                   {"name": "ice", "spec": SPEC, "physics": ice, "expect": derive(SPEC, ice)},
                   {"name": "longer car", "spec": {"wheelbase_m": 0.3, "max_steer_angle_rad": 0.5}, "physics": PHYS,
                    "expect": derive({"wheelbase_m": 0.3, "max_steer_angle_rad": 0.5}, PHYS)}]

    # Watchdog: each step is (alive counter, dt ms) -> (alive?, silence ms after the step)
    steps, last, silent, out = [(1, 100), (2, 100)] + [(2, 100)] * 11 + [(3, 100), (3, 100)], 0, 0, []
    for count, dt in steps:
        if count != last:
            last, silent = count, 0
        else:
            silent += dt
        out.append({"count": count, "dt_ms": dt, "alive": silent <= 1000, "silent_ms": silent})
    v["heartbeat"] = [{"name": "silent for exactly the timeout is still alive, one step more is dead, a new count revives",
                       "timeout_ms": 1000, "steps": out}]
    names = ["normal", "degraded", "estop"]
    combos = [[True] * 4, [False, True, True, True], [True, True, True, False], [False, False, True, True],
              [True, False, True, False], [False] * 4]
    v["safety_state"] = [{"ok": c, "expect": names[min(c.count(False), 2)]} for c in combos]

    # 12 significant digits: far below the tolerance, and the same on every platform (libm may differ in
    # the last bit of atan/exp/tan, which would make the CI freshness check flaky).
    OUT.write_text(json.dumps(round_floats(v), indent=1, sort_keys=True) + "\n")
    print(f"wrote {OUT}")


if __name__ == "__main__":
    main()
