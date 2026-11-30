//! Commands to the car, events from the car, and the MAC envelope around commands.

use serde::{Deserialize, Serialize};

/// Highest throttle the screen may request (the car's own calibration caps the real power).
pub const MAX_THROTTLE: f32 = 0.5;

/// A command from the update server to the car. Always sent inside an [`Envelope`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CarCommand {
    /// Driver input. The car keeps it for the dead-man time only.
    Drive {
        throttle: f32,
        steer: f32,
        estop: bool,
    },
    /// Fetch a signed FOTA package and install it.
    InstallFw {
        package_url: String,
        label: String,
        version: String,
    },
    /// Apply an ADR-0003 Config JSON, signed with Ed25519 (hex of the 64-byte signature).
    ApplyConfig {
        config_json: String,
        signature_hex: String,
    },
    /// Sent once after connecting, so the car reports its status.
    Hello,
}

/// A command with its counter and MAC: `HMAC-SHA256(key, counter_be || body)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub counter: u64,
    pub body: String,
    pub mac_hex: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    BadMac,
    Replay,
    Malformed,
    OutOfRange,
}

/// Steps of an update, as shown on the screen's timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Fetch,
    Verify,
    Write,
    Restart,
    Trial,
    Healthy,
    Committed,
    RolledBack,
    Rejected,
}

/// What the car tells the server. Display only, so it carries no MAC.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CarEvent {
    Status {
        active_version: String,
        trial_version: Option<String>,
        driving: bool,
        speed_estimate: f32,
        estop: bool,
        config_generation: u32,
        updating: bool,
    },
    Progress {
        step: Step,
        detail: String,
    },
}

fn mac(key: &[u8], counter: u64, body: &str) -> [u8; 32] {
    let mut message = counter.to_be_bytes().to_vec();
    message.extend_from_slice(body.as_bytes());
    sdv_sec::hmac_sha256(key, &message)
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

pub fn seal(key: &[u8], counter: u64, command: &CarCommand) -> Envelope {
    let body = serde_json::to_string(command).expect("commands always serialize");
    let mac_hex = to_hex(&mac(key, counter, &body));
    Envelope {
        counter,
        body,
        mac_hex,
    }
}

/// Check the MAC and the counter, then parse and range-check the command.
/// `last` advances only for a command that passes every check.
pub fn open(key: &[u8], last: &mut u64, envelope: &Envelope) -> Result<CarCommand, ProtocolError> {
    let expected = mac(key, envelope.counter, &envelope.body);
    let given = from_hex(&envelope.mac_hex).ok_or(ProtocolError::BadMac)?;
    if !sdv_sec::ct_eq(&expected, &given) {
        return Err(ProtocolError::BadMac);
    }
    if envelope.counter <= *last {
        return Err(ProtocolError::Replay);
    }
    let command: CarCommand =
        serde_json::from_str(&envelope.body).map_err(|_| ProtocolError::Malformed)?;
    if let CarCommand::Drive {
        throttle, steer, ..
    } = command
    {
        if !(0.0..=MAX_THROTTLE).contains(&throttle) || !(-1.0..=1.0).contains(&steer) {
            return Err(ProtocolError::OutOfRange);
        }
    }
    *last = envelope.counter;
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

    fn drive(throttle: f32, steer: f32) -> CarCommand {
        CarCommand::Drive {
            throttle,
            steer,
            estop: false,
        }
    }

    #[test]
    fn seal_then_open_round_trips() {
        let mut last = 0;
        let sealed = seal(KEY, 1, &drive(0.2, -0.5));
        assert_eq!(open(KEY, &mut last, &sealed).unwrap(), drive(0.2, -0.5));
        assert_eq!(last, 1);
    }

    #[test]
    fn tampered_body_is_rejected() {
        let mut last = 0;
        let mut sealed = seal(KEY, 1, &drive(0.2, 0.0));
        sealed.body = sealed.body.replace("0.2", "0.4");
        assert_eq!(open(KEY, &mut last, &sealed), Err(ProtocolError::BadMac));
        let sealed = seal(b"another key", 1, &drive(0.2, 0.0));
        assert_eq!(open(KEY, &mut last, &sealed), Err(ProtocolError::BadMac));
        assert_eq!(last, 0);
    }

    #[test]
    fn replayed_counter_is_rejected() {
        let mut last = 0;
        let sealed = seal(KEY, 5, &CarCommand::Hello);
        assert!(open(KEY, &mut last, &sealed).is_ok());
        assert_eq!(open(KEY, &mut last, &sealed), Err(ProtocolError::Replay));
        let older = seal(KEY, 4, &CarCommand::Hello);
        assert_eq!(open(KEY, &mut last, &older), Err(ProtocolError::Replay));
        assert_eq!(last, 5);
    }

    #[test]
    fn drive_values_are_checked_by_open() {
        let mut last = 0;
        assert_eq!(
            open(KEY, &mut last, &seal(KEY, 1, &drive(0.9, 0.0))),
            Err(ProtocolError::OutOfRange)
        );
        assert_eq!(
            open(KEY, &mut last, &seal(KEY, 2, &drive(0.1, 1.5))),
            Err(ProtocolError::OutOfRange)
        );
        // NaN is written as JSON null, so the body no longer parses as a command.
        assert!(open(KEY, &mut last, &seal(KEY, 3, &drive(f32::NAN, 0.0))).is_err());
    }

    #[test]
    fn events_serialize_with_a_type_tag() {
        let event = CarEvent::Progress {
            step: Step::Trial,
            detail: "1.5.0".into(),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains(r#""type":"progress""#), "{json}");
        assert!(json.contains(r#""step":"trial""#), "{json}");
        assert_eq!(serde_json::from_str::<CarEvent>(&json).unwrap(), event);
    }
}
