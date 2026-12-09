//! Commands to the car, events from the car, and the MAC envelope around commands.

use sdv_core::model::Gear;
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
        /// Requested gear (ADR-0007). N when absent, so a screen that does not know gears cannot
        /// make the car move.
        #[serde(default)]
        gear: Gear,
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
    /// Change the drive power limit (`vehicle.max_forward_power` of the vehicle host), signed with
    /// Ed25519 like a Config. `limits_json` is `{"max_forward_power": <0..1>}`. The car refuses a
    /// value above the ceiling set when it was provisioned (ADR-0006).
    SetDrivePower {
        limits_json: String,
        signature_hex: String,
    },
    /// Change the steering and motor direction calibration (#235), signed with Ed25519 like a
    /// Config. `calibration_json` holds the fields of [`crate::agent::CALIBRATION_FIELDS`] by
    /// name, e.g. `{"steering_center_degrees": -2.0, ...}`. The motor duty is not among them: it
    /// would bypass the power limit (ADR-0006).
    SetCalibration {
        calibration_json: String,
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
    /// The car's first message on every connection: a fresh random nonce (hex). Both sides then
    /// seal and open commands with [`session_key`] for that nonce, so a command recorded on an
    /// earlier connection fails the MAC, whichever side restarted in between (#223).
    Session {
        nonce: String,
    },
    Status {
        active_version: String,
        trial_version: Option<String>,
        driving: bool,
        speed_estimate: f32,
        estop: bool,
        config_generation: u32,
        updating: bool,
        /// The vehicle host's current drive power limit, if the car could read it.
        #[serde(default)]
        max_forward_power: Option<f32>,
        /// The highest limit the car accepts from the screen.
        #[serde(default)]
        max_forward_power_ceiling: Option<f32>,
        /// Where `speed_estimate` comes from: `measured` (front ultrasonic sensor) or `predicted`
        /// (from the commands only). Absent from older cars.
        #[serde(default)]
        speed_source: Option<String>,
        /// The distance to whatever is ahead (m), while the sensor has a fresh reading.
        #[serde(default)]
        range_m: Option<f32>,
        /// The gear the driver asked for, and the gear that is engaged (ADR-0007). They differ
        /// while a change between D and R waits for the car to stand still. Absent from older cars.
        #[serde(default)]
        gear: Option<Gear>,
        #[serde(default)]
        gear_engaged: Option<Gear>,
        /// The steering and motor direction calibration the vehicle host runs with, if the car
        /// could read it (the fields of `SetCalibration`).
        #[serde(default)]
        calibration: Option<serde_json::Value>,
        /// Fingerprints of the keys the car uses (#232). Absent from older cars.
        #[serde(default)]
        keys: Option<KeyFingerprints>,
        /// What the car sees of its own services, refreshed every few seconds (#233).
        #[serde(default)]
        diagnostics: Option<Diagnostics>,
    },
    Progress {
        step: Step,
        detail: String,
    },
}

/// Short fingerprints of the keys one side uses, so the screen can show whether the PC and the car
/// hold the same ones (#232). Never the keys themselves: the first 4 bytes of a labelled SHA-256.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeyFingerprints {
    /// The MAC key for commands.
    pub mac: String,
    /// The Ed25519 public key for Config and drive power limits: the one the car checks against,
    /// or the one the server signs with.
    pub config_public: String,
    /// The public keys sdv-fota trusts for packages (`/etc/sdv-fota/trusted-keys`). The server
    /// signs packages with the same key as Config, so it reports that one here.
    #[serde(default)]
    pub fota_trusted: Vec<String>,
}

/// The car's view of the services under the agent (#233), so the screen shows why the car does not
/// drive without anyone logging in to the Pi. `None` means the check itself could not run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Diagnostics {
    /// `systemctl is-active` of the launcher: `active`, `activating`, `failed`, ...
    pub launcher: Option<String>,
    /// How often systemd has restarted the launcher since it was started.
    pub launcher_restarts: Option<u32>,
    /// The launcher's last log lines (systemd's routine lines left out), oldest first.
    pub launcher_log: Vec<String>,
    /// Whether the vehicle host answers READY on its health socket.
    pub vehicle_ready: Option<bool>,
    /// What is mounted on the FOTA data volume's directory; `None` when nothing is.
    pub data_volume: Option<String>,
    /// The owner of the vehicle host's socket directory (should be `sdv-app`).
    pub socket_dir_owner: Option<String>,
    /// The entries of that directory (`health.sock`, `input.sock`, ...).
    pub socket_dir_entries: Vec<String>,
}

const FINGERPRINT_LABEL: &[u8] = b"sdv-demo/1 fingerprint";

/// The fingerprint of one key: hex of the first 4 bytes of `SHA-256(label || key)`.
pub fn fingerprint(key: &[u8]) -> String {
    let mut message = FINGERPRINT_LABEL.to_vec();
    message.extend_from_slice(key);
    to_hex(&sdv_sec::sha256(&message)[..4])
}

/// The fingerprints of the bench keys in `deploy/demo/dummy-keys.json` (`--dummy-keys`), so the
/// screen can say when either side uses them.
pub fn dummy_key_fingerprints() -> KeyFingerprints {
    let keys: serde_json::Value =
        serde_json::from_str(include_str!("../../../deploy/demo/dummy-keys.json"))
            .expect("dummy-keys.json is valid JSON");
    let hex = |name: &str| {
        keys[name]
            .as_str()
            .and_then(from_hex)
            .expect("dummy-keys.json holds hex keys")
    };
    let public = fingerprint(&hex("public_key_hex"));
    KeyFingerprints {
        mac: fingerprint(&hex("mac_key_hex")),
        config_public: public.clone(),
        fota_trusted: vec![public],
    }
}

/// The public keys in an sdv-fota trust store (`<key id> <64 hex digits>` per line; `#` comments).
/// Lines that do not parse are skipped: this is for display only, sdv-fota checks the file itself.
pub fn trusted_key_fingerprints(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter_map(from_hex)
        .filter(|key| key.len() == 32)
        .map(|key| fingerprint(&key))
        .collect()
}

/// Bytes of the nonce the car sends in [`CarEvent::Session`].
pub const NONCE_LEN: usize = 16;
const SESSION_LABEL: &[u8] = b"sdv-demo/1 session";

/// The key for one connection: `HMAC-SHA256(mac key, "sdv-demo/1 session" || nonce)`.
pub fn session_key(mac_key: &[u8], nonce: &[u8]) -> [u8; 32] {
    let mut message = SESSION_LABEL.to_vec();
    message.extend_from_slice(nonce);
    sdv_sec::hmac_sha256(mac_key, &message)
}

/// A nonce from [`CarEvent::Session`], if it is well formed.
pub fn parse_nonce(hex: &str) -> Option<Vec<u8>> {
    from_hex(hex).filter(|nonce| nonce.len() == NONCE_LEN)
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
/// `last` advances only for a command that passes every check. `key` is the connection's
/// [`session_key`]; `last` starts at 0 on every connection.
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

    #[test]
    fn fingerprints_are_short_labelled_hashes_and_differ_per_key() {
        let a = fingerprint(&[1; 32]);
        assert_eq!(a.len(), 8);
        assert_ne!(a, fingerprint(&[2; 32]));
        // Labelled: not simply the start of SHA-256 of the key.
        assert_ne!(a, to_hex(&sdv_sec::sha256(&[1; 32])[..4]));
    }

    #[test]
    fn the_trust_store_is_read_like_sdv_fota_writes_it() {
        let key = [9u8; 32];
        let text = format!(
            "# trusted\ndemo {}\n\nbroken zz\nshort abcd\n",
            to_hex(&key)
        );
        assert_eq!(trusted_key_fingerprints(&text), vec![fingerprint(&key)]);
    }

    #[test]
    fn the_dummy_fingerprints_match_the_dummy_key_file() {
        let dummy = dummy_key_fingerprints();
        assert_eq!(dummy.config_public, dummy.fota_trusted[0]);
        assert_ne!(dummy.mac, dummy.config_public);
    }

    #[test]
    fn a_command_recorded_on_an_earlier_connection_fails_on_a_new_one() {
        // #223: the car restarts (its counter state starts again at 0), and a recorded drive
        // command is sent again. With a per-connection key it no longer opens.
        let mac_key = [7u8; 32];
        let first = session_key(&mac_key, &[1; NONCE_LEN]);
        let recorded = seal(&first, 9, &drive(0.4, 0.0));
        let mut last = 0;
        assert!(open(&first, &mut last, &recorded).is_ok());

        let second = session_key(&mac_key, &[2; NONCE_LEN]);
        let mut last_after_restart = 0;
        assert_eq!(
            open(&second, &mut last_after_restart, &recorded),
            Err(ProtocolError::BadMac)
        );
        assert_eq!(last_after_restart, 0);
    }

    #[test]
    fn session_keys_depend_on_key_and_nonce_and_match_a_reference() {
        let nonce: Vec<u8> = (0xa0..0xb0).collect();
        let key: Vec<u8> = (0..32).collect();
        // Python: hmac.new(bytes(range(32)), b"sdv-demo/1 session" + bytes(range(0xa0, 0xb0)), "sha256")
        assert_eq!(
            to_hex(&session_key(&key, &nonce)),
            "13047305ba595ea05fbbed03a12c13b67e6e8a0fc10563e6548c9baa8ed85f32"
        );
        assert_ne!(
            session_key(&key, &nonce),
            session_key(&key, &[0; NONCE_LEN])
        );
        assert_ne!(session_key(&key, &nonce), session_key(&[1; 32], &nonce));
        assert!(parse_nonce(&to_hex(&nonce)).is_some());
        assert!(parse_nonce("abcd").is_none(), "too short");
        assert!(
            parse_nonce("zz".repeat(NONCE_LEN).as_str()).is_none(),
            "not hex"
        );
    }

    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

    fn drive(throttle: f32, steer: f32) -> CarCommand {
        CarCommand::Drive {
            throttle,
            steer,
            estop: false,
            gear: Gear::D,
        }
    }

    #[test]
    fn the_gear_travels_inside_the_mac_and_defaults_to_n() {
        let mut last = 0;
        let mut reverse = drive(0.2, 0.0);
        if let CarCommand::Drive { gear, .. } = &mut reverse {
            *gear = Gear::R;
        }
        assert_eq!(open(KEY, &mut last, &seal(KEY, 1, &reverse)), Ok(reverse));

        // A body without a gear (an older screen) asks for N.
        let body = r#"{"type":"drive","throttle":0.2,"steer":0.0,"estop":false}"#;
        let envelope = Envelope {
            counter: 2,
            body: body.into(),
            mac_hex: to_hex(&mac(KEY, 2, body)),
        };
        assert!(matches!(
            open(KEY, &mut last, &envelope),
            Ok(CarCommand::Drive { gear: Gear::N, .. })
        ));

        // Changing the gear in a recorded body breaks the MAC.
        let mut tampered = seal(KEY, 3, &drive(0.2, 0.0));
        tampered.body = tampered.body.replace("\"D\"", "\"R\"");
        assert_eq!(open(KEY, &mut last, &tampered), Err(ProtocolError::BadMac));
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
