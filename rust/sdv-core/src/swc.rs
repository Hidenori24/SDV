//! Software components. Each SWC reads and writes only the `Rte` it is given
//! (mirrors `src/swc/*.cpp`).

use crate::model::*;
use crate::rte::Rte;
use crate::safety::SafetySupervisor;
use crate::scenario::Scenario;

#[derive(Default)]
pub struct EngineSwc {
    pub params: EngineParams,
}
impl EngineSwc {
    pub fn new(params: EngineParams) -> Self {
        Self { params }
    }
    pub fn main_10ms(&self, rte: &mut Rte) {
        let estop = rte.estop_active();
        // `input.gear` is the gear the VCU lets drive: N while a change waits (ADR-0007).
        rte.cmd.drive_accel_cmd = compute_drive_accel(rte.input.throttle, estop, &self.params)
            * rte.input.gear.direction();
    }
}

#[derive(Default)]
pub struct BrakeSwc {
    pub params: BrakeParams,
}
impl BrakeSwc {
    pub fn new(params: BrakeParams) -> Self {
        Self { params }
    }
    pub fn main_10ms(&self, rte: &mut Rte) {
        let estop = rte.estop_active();
        rte.cmd.brake_decel_cmd = compute_brake_decel(rte.input.brake, estop, &self.params);
    }
}

#[derive(Default)]
pub struct SteeringSwc {
    pub params: SteeringParams,
    angle: f32,
}
impl SteeringSwc {
    pub fn new(params: SteeringParams) -> Self {
        Self { params, angle: 0.0 }
    }
    pub fn main_10ms(&mut self, rte: &mut Rte, dt_s: f32) {
        let target = compute_steer_target(rte.input.steer, rte.estop_active(), &self.params);
        self.angle = step_steering_dynamics(self.angle, target, dt_s, &self.params);
        rte.cmd.steer_angle_cmd = self.angle;
    }
}

/// The plant (physical world). Not an ECU.
#[derive(Default)]
pub struct VehicleDynamicsSwc {
    pub params: VehicleParams,
}
impl VehicleDynamicsSwc {
    pub fn new(params: VehicleParams) -> Self {
        Self { params }
    }
    pub fn step_10ms(&self, rte: &mut Rte, dt_s: f32) {
        rte.state = step_vehicle(
            &rte.state,
            dt_s,
            rte.cmd.drive_accel_cmd,
            rte.cmd.brake_decel_cmd,
            rte.cmd.steer_angle_cmd,
            rte.estop_active(),
            &self.params,
        );
    }
}

/// Driver input from a scenario (the built-in demo scenario is the C++ DriverInputSWC).
pub struct DriverInputSwc;
impl DriverInputSwc {
    /// 20 ms task, scenario mode: drive the inputs from the simulated time.
    pub fn main_20ms_scenario(rte: &mut Rte, scenario: &Scenario) {
        rte.input = scenario.input_at(rte.state.t);
    }
}

#[derive(Default)]
pub struct SafetySwc {
    pub supervisor: SafetySupervisor,
}
impl SafetySwc {
    pub fn new(params: SafetyParams) -> Self {
        Self {
            supervisor: SafetySupervisor::with_params(params),
        }
    }
    /// 100 ms task. `rte.safety.estop` holds the external request; the watchdog latch is OR-ed in.
    pub fn main_100ms(&mut self, rte: &mut Rte, dt_ms: u32) {
        let (estop, state) = self
            .supervisor
            .main_100ms(rte.alive_rx, dt_ms, rte.safety.estop);
        rte.safety.estop = estop;
        rte.safety.system_state = state;
    }
}
