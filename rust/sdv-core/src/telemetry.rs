//! Snapshot that a vehicle host sends to a local telemetry consumer (for example `sdv-twin`,
//! which shows it in a browser). One JSON object per Unix datagram.
//!
//! The host fills it after each actuation it actually applied, so `command` is what reached the
//! platform (after output holds and trial limits), not what the ECU tasks requested. A consumer
//! must ignore fields it does not know and refuse a `version` it does not know.

use crate::model::{SafetyState, VehicleState};
use crate::platform::PlatformInputs;
use crate::runtime::VehicleActuation;
use serde::{Deserialize, Serialize};

/// Format version carried in [`VehicleTelemetry::version`].
pub const TELEMETRY_VERSION: u32 = 1;

/// Largest datagram a consumer needs to accept (the encoding is a few hundred bytes).
pub const TELEMETRY_MAX_BYTES: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct VehicleTelemetry {
    pub version: u32,
    /// Actuation cycles (10 ms) since the host started.
    pub cycle: u64,
    /// Driver input as sampled by the host.
    pub input: TelemetryInput,
    /// E-stop request from the input peer.
    pub estop_input: bool,
    /// Vehicle state as supplied by the sensor/estimator peer.
    pub vehicle: TelemetryVehicle,
    /// Command applied to the platform.
    pub command: TelemetryCommand,
    /// Safety state sent with the applied command.
    pub safety: TelemetrySafety,
    /// Whether the platform accepted the command.
    pub apply_ok: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TelemetryInput {
    pub throttle: f32,
    pub brake: f32,
    pub steer: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TelemetryVehicle {
    pub t: f32,
    pub x: f32,
    pub y: f32,
    pub yaw: f32,
    pub v: f32,
    pub yaw_rate: f32,
    pub wheel_omega: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TelemetryCommand {
    pub drive_accel: f32,
    pub brake_decel: f32,
    pub steer_angle: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySafety {
    pub estop: bool,
    /// `normal`, `degraded`, or `estop`.
    pub system_state: TelemetrySystemState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetrySystemState {
    Normal,
    Degraded,
    Estop,
}

impl From<SafetyState> for TelemetrySystemState {
    fn from(state: SafetyState) -> Self {
        match state {
            SafetyState::Normal => Self::Normal,
            SafetyState::Degraded => Self::Degraded,
            SafetyState::EStop => Self::Estop,
        }
    }
}

impl From<VehicleState> for TelemetryVehicle {
    fn from(s: VehicleState) -> Self {
        Self {
            t: s.t,
            x: s.x,
            y: s.y,
            yaw: s.yaw,
            v: s.v,
            yaw_rate: s.yaw_rate,
            wheel_omega: s.wheel_omega,
        }
    }
}

impl VehicleTelemetry {
    /// Build a snapshot from the inputs sampled in this cycle and the actuation applied.
    pub fn new(
        cycle: u64,
        inputs: &PlatformInputs,
        applied: &VehicleActuation,
        apply_ok: bool,
    ) -> Self {
        Self {
            version: TELEMETRY_VERSION,
            cycle,
            input: TelemetryInput {
                throttle: inputs.driver.throttle,
                brake: inputs.driver.brake,
                steer: inputs.driver.steer,
            },
            estop_input: inputs.estop,
            vehicle: inputs.vehicle.into(),
            command: TelemetryCommand {
                drive_accel: applied.command.drive_accel_cmd,
                brake_decel: applied.command.brake_decel_cmd,
                steer_angle: applied.command.steer_angle_cmd,
            },
            safety: TelemetrySafety {
                estop: applied.safety.estop,
                system_state: applied.safety.system_state.into(),
            },
            apply_ok,
        }
    }

    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("telemetry serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rte::{ActuatorCmd, DriverInput, Safety};

    fn sample() -> VehicleTelemetry {
        let inputs = PlatformInputs {
            driver: DriverInput {
                throttle: 0.4,
                brake: 0.0,
                steer: -0.25,
                ..DriverInput::default()
            },
            vehicle: VehicleState {
                t: 1.5,
                x: 2.0,
                y: -0.5,
                yaw: 0.1,
                v: 1.2,
                yaw_rate: 0.05,
                wheel_omega: 12.0,
            },
            estop: false,
        };
        let applied = VehicleActuation {
            command: ActuatorCmd {
                drive_accel_cmd: 0.8,
                brake_decel_cmd: 0.0,
                steer_angle_cmd: 0.07,
            },
            safety: Safety {
                estop: false,
                system_state: SafetyState::Degraded,
            },
        };
        VehicleTelemetry::new(150, &inputs, &applied, true)
    }

    #[test]
    fn round_trips_through_json_within_the_datagram_limit() {
        let telemetry = sample();
        let json = telemetry.to_json();
        assert!(json.len() < TELEMETRY_MAX_BYTES);
        let decoded: VehicleTelemetry = serde_json::from_slice(&json).unwrap();
        assert_eq!(decoded, telemetry);
        let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(value["version"], TELEMETRY_VERSION);
        assert_eq!(value["safety"]["system_state"], "degraded");
        assert_eq!(value["command"]["steer_angle"], 0.07); // f32 written in its shortest form
    }

    #[test]
    fn consumers_ignore_fields_added_later() {
        let mut value = serde_json::to_value(sample()).unwrap();
        value["added_in_a_later_host"] = serde_json::json!({"x": 1});
        let decoded: VehicleTelemetry = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, sample());
    }

    #[test]
    fn estop_state_is_spelled_estop() {
        let s: TelemetrySystemState = SafetyState::EStop.into();
        assert_eq!(serde_json::to_string(&s).unwrap(), "\"estop\"");
    }
}
