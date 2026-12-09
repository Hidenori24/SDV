//! Wire format `sdv-twin` v1: JSON text messages over WebSocket.
//!
//! On connect the relay sends one [`Hello`]; afterwards it sends [`StateFrame`]s at the source's
//! publish rate. A viewer must check `proto` and refuse a version it does not know, because the
//! browser page and the Pi software can be updated separately (for example the car by FOTA).
//! Adding fields is not a version change; viewers ignore fields they do not know. Renaming,
//! removing, or changing the meaning or unit of a field is.

use sdv_core::model::Gear;
use sdv_core::rte::SystemState;
use sdv_core::sim::Row;
use sdv_core::telemetry::{TelemetrySystemState, VehicleTelemetry};
use serde::Serialize;

/// Protocol version carried in [`Hello::proto`].
pub const PROTOCOL_VERSION: u32 = 1;

/// Where the state comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// `sdv-core`'s simulation running on the relay host (no vehicle needed).
    Sim,
    /// The vehicle host (`sdv-picarx`) on the same machine, over a local Unix datagram socket.
    Vehicle,
}

/// First message on every connection.
#[derive(Clone, Debug, Serialize)]
pub struct Hello {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub proto: u32,
    /// Relay software name and version, e.g. `sdv-twin 0.1.0`.
    pub software: String,
    pub source: Source,
    /// Nominal state frames per second.
    pub rate_hz: u32,
    /// Always true in stage A: the relay ignores everything a viewer sends.
    pub read_only: bool,
}

impl Hello {
    pub fn new(source: Source, rate_hz: u32) -> Self {
        Self {
            kind: "hello",
            proto: PROTOCOL_VERSION,
            software: concat!("sdv-twin ", env!("CARGO_PKG_VERSION")).into(),
            source,
            rate_hz,
            read_only: true,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("hello serializes")
    }
}

/// One snapshot of the vehicle. Units follow `sdv-core`: SI units, radians, and +yaw to the left.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StateFrame {
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// Increments by one per published frame; a gap means the viewer missed frames.
    pub seq: u64,
    /// 10 ms control cycles since the source started.
    pub tick: u64,
    /// Source time in seconds.
    pub t: f32,
    pub input: Input,
    pub cmd: Cmd,
    pub state: State,
    pub safety: SafetyView,
    /// Only from the vehicle source: what the host saw while applying the command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<HostView>,
    /// Only while a browser drives (ADR-0006): the `seq` of the driving request used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control: Option<ControlView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct ControlView {
    pub seq: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct HostView {
    /// E-stop request from the input peer.
    pub estop_input: bool,
    /// Whether the platform accepted the command (false: the actuator write failed).
    pub apply_ok: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Input {
    /// 0..1
    pub throttle: f32,
    /// 0..1
    pub brake: f32,
    /// -1..1, positive to the left (the model's sign; the page's slider is the opposite)
    pub steer: f32,
    /// Requested gear (ADR-0007), where the source knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gear: Option<Gear>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Cmd {
    /// m/s^2
    pub drive_accel: f32,
    /// m/s^2
    pub brake_decel: f32,
    /// rad, positive to the left
    pub steer_angle: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct State {
    /// m
    pub x: f32,
    /// m
    pub y: f32,
    /// rad, positive counter-clockwise
    pub yaw: f32,
    /// m/s
    pub v: f32,
    /// rad/s
    pub yaw_rate: f32,
    /// rad/s
    pub wheel_omega: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct SafetyView {
    pub estop: bool,
    /// `normal`, `degraded`, or `estop`
    pub system_state: &'static str,
}

pub fn system_state_name(state: SystemState) -> &'static str {
    match state {
        SystemState::Normal => "normal",
        SystemState::Degraded => "degraded",
        SystemState::EStop => "estop",
    }
}

impl StateFrame {
    pub fn from_row(seq: u64, tick: u64, row: &Row) -> Self {
        Self {
            kind: "state",
            seq,
            tick,
            t: row.state.t,
            input: Input {
                throttle: row.input.throttle,
                brake: row.input.brake,
                steer: row.input.steer,
                gear: Some(row.input.gear),
            },
            cmd: Cmd {
                drive_accel: row.cmd.drive_accel_cmd,
                brake_decel: row.cmd.brake_decel_cmd,
                steer_angle: row.cmd.steer_angle_cmd,
            },
            state: State {
                x: row.state.x,
                y: row.state.y,
                yaw: row.state.yaw,
                v: row.state.v,
                yaw_rate: row.state.yaw_rate,
                wheel_omega: row.state.wheel_omega,
            },
            safety: SafetyView {
                estop: row.safety.estop,
                system_state: system_state_name(row.safety.system_state),
            },
            host: None,
            control: None,
        }
    }

    /// Frame for a vehicle-host snapshot. `tick` is the host's applied-cycle count and `t` is that
    /// count in seconds; `cmd` is what reached the actuators (after holds and trial limits).
    pub fn from_vehicle(seq: u64, telemetry: &VehicleTelemetry) -> Self {
        Self {
            kind: "state",
            seq,
            tick: telemetry.cycle,
            t: telemetry.cycle as f32 * 0.01,
            input: Input {
                throttle: telemetry.input.throttle,
                brake: telemetry.input.brake,
                steer: telemetry.input.steer,
                gear: None,
            },
            cmd: Cmd {
                drive_accel: telemetry.command.drive_accel,
                brake_decel: telemetry.command.brake_decel,
                steer_angle: telemetry.command.steer_angle,
            },
            state: State {
                x: telemetry.vehicle.x,
                y: telemetry.vehicle.y,
                yaw: telemetry.vehicle.yaw,
                v: telemetry.vehicle.v,
                yaw_rate: telemetry.vehicle.yaw_rate,
                wheel_omega: telemetry.vehicle.wheel_omega,
            },
            safety: SafetyView {
                estop: telemetry.safety.estop,
                system_state: match telemetry.safety.system_state {
                    TelemetrySystemState::Normal => "normal",
                    TelemetrySystemState::Degraded => "degraded",
                    TelemetrySystemState::Estop => "estop",
                },
            },
            host: Some(HostView {
                estop_input: telemetry.estop_input,
                apply_ok: telemetry.apply_ok,
            }),
            control: None,
        }
    }

    /// Record which driving request (if any) produced this state.
    pub fn with_control_seq(mut self, seq: Option<u32>) -> Self {
        self.control = seq.map(|seq| ControlView { seq });
        self
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("state frame serializes")
    }
}

/// The `hello` of one connection when driving is enabled: `read_only` false, plus this
/// connection's nonce and the deadman time (ADR-0006).
pub fn hello_with_control(hello: &str, nonce: &[u8], deadman: std::time::Duration) -> String {
    let mut value: serde_json::Value = serde_json::from_str(hello).expect("hello is JSON");
    value["read_only"] = false.into();
    value["control"] = serde_json::json!({
        "nonce": crate::control::encode_hex(nonce),
        "deadman_ms": deadman.as_millis() as u64,
    });
    value.to_string()
}

/// Who holds control, for one connection. `reason` says what just happened, if anything
/// (`claimed`, `busy`, `released`).
pub fn control_status(holder: crate::control::Holder, reason: Option<&str>) -> String {
    let mut value = serde_json::json!({"type": "control_status", "holder": holder.name()});
    if let Some(reason) = reason {
        value["reason"] = reason.into();
    }
    value.to_string()
}

/// A driving request that was not accepted (`bad_tag`, `stale`, `invalid`).
pub fn control_error(reason: &str) -> String {
    serde_json::json!({"type": "control_error", "reason": reason}).to_string()
}
