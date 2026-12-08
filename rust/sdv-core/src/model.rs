//! Pure-function Model layer. Mirrors `src/model/*.h` of the C++ implementation.

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EngineParams {
    pub max_accel_mps2: f32,
}
impl Default for EngineParams {
    fn default() -> Self {
        Self {
            max_accel_mps2: 2.0,
        }
    }
}

pub fn compute_drive_accel(throttle_0_1: f32, estop: bool, p: &EngineParams) -> f32 {
    if estop {
        return 0.0;
    }
    throttle_0_1.clamp(0.0, 1.0) * p.max_accel_mps2
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrakeParams {
    pub max_decel_mps2: f32,
    pub estop_max_decel_mps2: f32,
}
impl Default for BrakeParams {
    fn default() -> Self {
        Self {
            max_decel_mps2: 4.0,
            estop_max_decel_mps2: 4.0,
        }
    }
}

pub fn compute_brake_decel(brake_0_1: f32, estop: bool, p: &BrakeParams) -> f32 {
    if estop {
        return p.estop_max_decel_mps2;
    }
    brake_0_1.clamp(0.0, 1.0) * p.max_decel_mps2
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SteeringParams {
    pub max_steer_angle_rad: f32,
    pub time_constant_s: f32,
}
impl Default for SteeringParams {
    fn default() -> Self {
        Self {
            max_steer_angle_rad: 0.40,
            time_constant_s: 0.15,
        }
    }
}

pub fn compute_steer_target(steer_norm: f32, estop: bool, p: &SteeringParams) -> f32 {
    if estop {
        return 0.0;
    }
    let steer = steer_norm.clamp(-1.0, 1.0);
    (steer * p.max_steer_angle_rad).clamp(-p.max_steer_angle_rad, p.max_steer_angle_rad)
}

/// First-order lag, exact discretization (no overshoot for any dt).
pub fn step_steering_dynamics(current: f32, target: f32, dt_s: f32, p: &SteeringParams) -> f32 {
    let target = target.clamp(-p.max_steer_angle_rad, p.max_steer_angle_rad);
    if dt_s <= 0.0 {
        return current;
    }
    let tau = p.time_constant_s.max(1e-3);
    let alpha = 1.0 - (-dt_s / tau).exp();
    current + alpha * (target - current)
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VehicleParams {
    pub wheel_radius_m: f32,
    pub wheelbase_m: f32,
    pub linear_drag: f32,
    pub max_speed_mps: f32,
    pub estop_decel_mps2: f32,
    /// Tyre-road friction coefficient: the lateral acceleration is limited to `mu * g`.
    pub tire_friction_mu: f32,
    pub gravity_mps2: f32,
}
impl Default for VehicleParams {
    // Matches the parameters actually used by the C++ VehicleDynamicsSWC.
    fn default() -> Self {
        Self {
            wheel_radius_m: 0.03,
            wheelbase_m: 0.20,
            linear_drag: 0.15,
            max_speed_mps: 3.0,
            estop_decel_mps2: 6.0,
            tire_friction_mu: 0.6,
            gravity_mps2: 9.81,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VehicleState {
    pub t: f32,
    pub x: f32,
    pub y: f32,
    pub yaw: f32,
    pub v: f32,
    pub yaw_rate: f32,
    pub wheel_omega: f32,
}

/// Longitudinal dynamics + kinematic bicycle model for one step.
pub fn step_vehicle(
    s: &VehicleState,
    dt: f32,
    drive_accel_cmd: f32,
    brake_decel_cmd: f32,
    steer_angle_cmd: f32,
    estop: bool,
    p: &VehicleParams,
) -> VehicleState {
    let mut o = *s;

    // Signed speed (ADR-0007): negative is backwards. The brake and the E-Stop deceleration act
    // against the motion and stop at zero; they never push the car the other way. Forward-only
    // inputs take exactly the old path (speed clamped to [0, max]).
    let forward = o.v > 0.0 || (o.v == 0.0 && drive_accel_cmd >= 0.0);
    if forward {
        let mut accel = drive_accel_cmd - brake_decel_cmd - p.linear_drag * o.v;
        if estop {
            accel -= p.estop_decel_mps2;
        }
        o.v = (o.v + accel * dt).clamp(0.0, p.max_speed_mps);
    } else {
        let mut accel = drive_accel_cmd + brake_decel_cmd - p.linear_drag * o.v;
        if estop {
            accel += p.estop_decel_mps2;
        }
        o.v = (o.v + accel * dt).clamp(-p.max_speed_mps, 0.0);
    }

    let l = p.wheelbase_m.max(1e-3);

    // Grip limit (same as the C++ Model): |v * yaw_rate| <= mu * g, i.e. the steering angle that takes
    // effect is at most atan(L * mu * g / v^2). Within the limit the angle is unchanged.
    // Backwards, the same limit holds for |v|; a positive angle still turns the wheels left, so the
    // car's heading turns the other way (yaw_rate has the sign of v).
    let mut steer = steer_angle_cmd;
    if o.v != 0.0 {
        let a_lat_max = (p.tire_friction_mu * p.gravity_mps2).max(1e-3);
        let limit = (l * a_lat_max / (o.v * o.v)).atan();
        steer = steer.clamp(-limit, limit);
    }
    o.yaw_rate = (o.v / l) * steer.tan();
    o.yaw += o.yaw_rate * dt;

    o.x += o.v * o.yaw.cos() * dt;
    o.y += o.v * o.yaw.sin() * dt;

    o.wheel_omega = o.v / p.wheel_radius_m.max(1e-4);
    o.t += dt;
    o
}

// ---- Gear (mirrors `src/model/gear_model.h`, ADR-0007) ----

/// The gear: which way the drive pushes. N drives neither way.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[repr(u8)]
pub enum Gear {
    #[default]
    N = 0,
    D = 1,
    R = 2,
}

impl Gear {
    /// +1 forwards (D), -1 backwards (R), 0 for N.
    pub fn direction(self) -> f32 {
        match self {
            Gear::N => 0.0,
            Gear::D => 1.0,
            Gear::R => -1.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GearParams {
    /// Changing between D and R waits until the car has stood still this long.
    pub switch_hold_s: f32,
    /// |v| at or below this counts as standing still.
    pub stopped_speed_mps: f32,
}
impl Default for GearParams {
    fn default() -> Self {
        Self {
            switch_hold_s: 0.5,
            stopped_speed_mps: 0.02,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GearState {
    pub gear: Gear,
    /// How long the car has stood still while a change waits.
    pub stopped_for_s: f32,
}

/// One step of the gear selection (ADR-0007): N at once (and on E-Stop); from N into D or R at once
/// unless the car rolls the other way; between D and R (or against the rolling direction) only
/// after standing still for `switch_hold_s`.
pub fn step_gear(
    s: &GearState,
    request: Gear,
    v: f32,
    estop: bool,
    dt: f32,
    p: &GearParams,
) -> GearState {
    let settled = |gear| GearState {
        gear,
        stopped_for_s: 0.0,
    };
    if estop || request == Gear::N {
        return settled(Gear::N);
    }
    if request == s.gear {
        return settled(s.gear);
    }
    let rolling_against = v * request.direction() < -p.stopped_speed_mps;
    if s.gear == Gear::N && !rolling_against {
        return settled(request);
    }
    if v.abs() > p.stopped_speed_mps {
        return GearState {
            gear: s.gear,
            stopped_for_s: 0.0,
        };
    }
    let stopped_for_s = s.stopped_for_s + dt.max(0.0);
    if stopped_for_s >= p.switch_hold_s - 1e-6 {
        return settled(request);
    }
    GearState {
        gear: s.gear,
        stopped_for_s,
    }
}

/// The drive with its direction: the magnitude (from the throttle) in the gear's direction, and 0
/// while the requested gear is not engaged yet (N, or waiting to stand still).
pub fn geared_drive_accel(drive_mag: f32, gear: Gear, request: Gear) -> f32 {
    if gear != request {
        return 0.0;
    }
    drive_mag * gear.direction()
}

// ---- Safety logic (mirrors `src/model/safety_logic.h`) ----

/// Safety state (values match the system_state signal).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum SafetyState {
    #[default]
    Normal = 0,
    Degraded = 1,
    EStop = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SafetyParams {
    /// A monitored SWC is "dead" when silent for longer than this.
    pub heartbeat_timeout_ms: u32,
}
impl Default for SafetyParams {
    fn default() -> Self {
        Self {
            heartbeat_timeout_ms: 1000,
        }
    }
}

/// Per-SWC liveness verdict (true = alive).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeartbeatStatus {
    pub engine_ok: bool,
    pub brake_ok: bool,
    pub steering_ok: bool,
    pub vehicledynamics_ok: bool,
}
impl Default for HeartbeatStatus {
    fn default() -> Self {
        Self {
            engine_ok: true,
            brake_ok: true,
            steering_ok: true,
            vehicledynamics_ok: true,
        }
    }
}

/// Watchdog state for one monitored SWC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeartbeatMonitor {
    /// Alive counter observed at the previous check.
    pub last_count: u64,
    /// Time during which the counter did not advance.
    pub silent_ms: u32,
}

/// The counter advancing resets the silence timer; otherwise silence grows by `dt_ms`.
/// Returns true while the SWC is considered alive (`silent_ms <= timeout`).
pub fn update_heartbeat(
    m: &mut HeartbeatMonitor,
    alive_count: u64,
    dt_ms: u32,
    p: &SafetyParams,
) -> bool {
    if alive_count != m.last_count {
        m.last_count = alive_count;
        m.silent_ms = 0;
    } else {
        m.silent_ms += dt_ms;
    }
    m.silent_ms <= p.heartbeat_timeout_ms
}

pub fn count_failed(hb: &HeartbeatStatus) -> u32 {
    [
        hb.engine_ok,
        hb.brake_ok,
        hb.steering_ok,
        hb.vehicledynamics_ok,
    ]
    .iter()
    .filter(|ok| !**ok)
    .count() as u32
}

/// 0 dead -> Normal, 1 dead -> Degraded, 2 or more dead -> EStop.
pub fn compute_safety_state(hb: &HeartbeatStatus) -> SafetyState {
    match count_failed(hb) {
        0 => SafetyState::Normal,
        1 => SafetyState::Degraded,
        _ => SafetyState::EStop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run the gear and the vehicle together, 10 ms steps, and return (gear, speed) after each.
    fn drive(
        mut gear: GearState,
        mut car: VehicleState,
        request: Gear,
        throttle: f32,
        brake: f32,
        steps: usize,
    ) -> Vec<(Gear, f32, f32)> {
        let (gp, ep, bp, vp) = (
            GearParams::default(),
            EngineParams::default(),
            BrakeParams::default(),
            VehicleParams::default(),
        );
        let mut out = Vec::new();
        for _ in 0..steps {
            gear = step_gear(&gear, request, car.v, false, 0.01, &gp);
            let drive = geared_drive_accel(
                compute_drive_accel(throttle, false, &ep),
                gear.gear,
                request,
            );
            let brake = compute_brake_decel(brake, false, &bp);
            car = step_vehicle(&car, 0.01, drive, brake, 0.0, false, &vp);
            out.push((gear.gear, drive, car.v));
        }
        out
    }

    #[test]
    fn d_to_r_while_moving_waits_for_a_stop_and_then_half_a_second() {
        let moving = VehicleState {
            v: 1.0,
            ..VehicleState::default()
        };
        let d = GearState {
            gear: Gear::D,
            stopped_for_s: 0.0,
        };
        // R requested with the throttle held and the brake on: no drive until R is engaged.
        let run = drive(d, moving, Gear::R, 0.5, 1.0, 200);
        let engaged = run.iter().position(|(g, _, _)| *g == Gear::R).unwrap();
        let stopped = run.iter().position(|(_, _, v)| *v <= 0.02).unwrap();
        assert!(run[..engaged].iter().all(|(_, drive, _)| *drive == 0.0));
        assert!(
            run[..engaged].iter().all(|(_, _, v)| *v >= 0.0),
            "never pushed backwards before R"
        );
        let waited = (engaged - stopped) as f32 * 0.01;
        assert!(
            (0.48..=0.52).contains(&waited),
            "waited {waited} s after stopping"
        );
        // With the brake held after engaging R, the car stays still; with it released it reverses.
        let after = drive(
            GearState {
                gear: Gear::R,
                stopped_for_s: 0.0,
            },
            VehicleState::default(),
            Gear::R,
            0.5,
            0.0,
            100,
        );
        assert!(
            after.last().unwrap().2 < -0.5,
            "reverses: {:?}",
            after.last()
        );
    }

    #[test]
    fn n_does_not_drive_and_forward_only_runs_are_unchanged() {
        let n = drive(
            GearState::default(),
            VehicleState::default(),
            Gear::N,
            1.0,
            0.0,
            50,
        );
        assert!(n
            .iter()
            .all(|(g, drive, v)| *g == Gear::N && *drive == 0.0 && *v == 0.0));
        // From N at rest, D engages on the first step: the same drive as without a gear.
        let d = drive(
            GearState::default(),
            VehicleState::default(),
            Gear::D,
            0.6,
            0.0,
            10,
        );
        assert!(d
            .iter()
            .all(|(g, drive, _)| *g == Gear::D && *drive == 0.6 * 2.0));
    }
}
