//! Signal store ("RTE") shared by the SWCs that run on the same ECU.
//!
//! One `Rte` instance per ECU; SWCs only talk to each other through it
//! (`Rte_Read_*` / `Rte_Write_*` in the C++ code base).

use crate::fota::auth::AuthenticatedCtrl;
use crate::fota::ecu::UpdateStatus;
use crate::model::{step_gear, Gear, GearParams, GearState, VehicleState};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DriverInput {
    pub throttle: f32,
    pub brake: f32,
    pub steer: f32,
    /// The gear (ADR-0007). From the driver it is the requested gear; on the bus (VCU ->
    /// Engine) it is the gear that drives, which the VCU sets to N while a change waits.
    pub gear: Gear,
}

impl Default for DriverInput {
    /// D, so that scenarios and inputs written before the gear existed drive forward as before.
    fn default() -> Self {
        Self {
            throttle: 0.0,
            brake: 0.0,
            steer: 0.0,
            gear: Gear::D,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ActuatorCmd {
    pub drive_accel_cmd: f32,
    pub brake_decel_cmd: f32,
    pub steer_angle_cmd: f32,
}

/// Same values as `model::SafetyState`.
pub use crate::model::SafetyState as SystemState;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Safety {
    pub estop: bool,
    pub system_state: SystemState,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rte {
    pub input: DriverInput,
    pub cmd: ActuatorCmd,
    pub state: VehicleState,
    pub safety: Safety,
    /// Alive counters received over the bus: [engine, brake, steering, vehicledynamics].
    /// Only the node that supervises them (VCU) uses this.
    pub alive_rx: [u64; 4],
    /// Ticks (10 ms) since the last DriverInput / Safety frame was received (for the fail-safe).
    pub rx_age: RxAge,
    /// The engaged gear. Only the VCU, which selects it (ADR-0007), uses this.
    pub gear: GearState,
    /// Received UpdateCtrl that the ECU's updater has not taken yet.
    pub update_ctrl: Option<AuthenticatedCtrl>,
    /// Received UpdateStatus that the VCU has not taken yet: [engine, brake, steering].
    pub update_status: [Option<UpdateStatus>; 3],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RxAge {
    pub driver: u32,
    pub safety: u32,
}

impl Rte {
    /// E-Stop is active when requested externally or when the system state says so.
    pub fn estop_active(&self) -> bool {
        self.safety.estop || self.safety.system_state == SystemState::EStop
    }

    /// VCU, every 10 ms: step the gear selection (ADR-0007) towards the requested gear in
    /// `input`, and return the input to send on the bus. Its gear is the one that may drive: the
    /// requested gear once engaged, N while a change waits.
    pub fn select_gear(&mut self, dt_s: f32, params: &GearParams) -> DriverInput {
        self.gear = step_gear(
            &self.gear,
            self.input.gear,
            self.state.v,
            self.estop_active(),
            dt_s,
            params,
        );
        let mut out = self.input;
        if self.gear.gear != self.input.gear {
            out.gear = Gear::N;
        }
        out
    }
}
