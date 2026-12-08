//! Remote driving requests from a browser (digital twin stage B-1, ADR-0006, issue #203).
//!
//! Only enabled when the relay is started with a control key. A browser sends driver input and an
//! E-stop request, never actuator commands; the state source treats them like a steering wheel and
//! pedals, so the usual safety logic still decides.
//!
//! Authentication (ADR-0006 §2): per connection the relay sends a random nonce, both sides derive
//! `session_key = HMAC-SHA256(key, "sdv-twin/1 control" || nonce)`, and every message carries
//! `sdv-sec`'s `frame_mac(session_key, data_id, seq, payload)`. `seq` must increase within the
//! connection, so a message cannot be replayed in the same connection, and a message recorded in
//! another connection fails the MAC.
//!
//! One connection at a time holds control (claim / release). A command expires [`DEADMAN`] after
//! it was accepted; the holder must keep sending.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sdv_core::model::Gear;
use sdv_sec::{frame_mac_verify, hmac_sha256, Freshness, FRAME_MAC_LEN};
use serde::Deserialize;

/// A command older than this is no longer used (the holder sends every 20 ms).
pub const DEADMAN: Duration = Duration::from_millis(200);
/// Consecutive messages that fail authentication before the relay closes the connection.
pub const MAX_BAD_MESSAGES: u32 = 10;

pub const DATA_ID_CLAIM: u16 = 0x5401;
pub const DATA_ID_DRIVE: u16 = 0x5402;
pub const DATA_ID_RELEASE: u16 = 0x5403;

pub const KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 16;
const SESSION_LABEL: &[u8] = b"sdv-twin/1 control";

/// The shared key (32 bytes) that a browser needs to drive.
#[derive(Clone)]
pub struct ControlKey([u8; KEY_LEN]);

impl std::fmt::Debug for ControlKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ControlKey(..)") // never print the key
    }
}

impl ControlKey {
    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// 64 hex digits; surrounding whitespace (a trailing newline) is allowed.
    pub fn from_hex(text: &str) -> Result<Self, String> {
        let bytes = decode_hex(text.trim())
            .filter(|b| b.len() == KEY_LEN)
            .ok_or("the control key must be 64 hex digits (32 bytes)")?;
        let mut key = [0u8; KEY_LEN];
        key.copy_from_slice(&bytes);
        Ok(Self(key))
    }

    /// Load a key file. Like a private key, it must be a regular file owned by this user that
    /// nobody else can read or write (mode 0600 or stricter).
    pub fn load(path: &Path) -> Result<Self, String> {
        let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(format!(
                "{} is owned by uid {}, not by this user (uid {euid})",
                path.display(),
                meta.uid()
            ));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "{} can be read or written by others (mode {:o}); run: chmod 600 {}",
                path.display(),
                meta.permissions().mode() & 0o777,
                path.display()
            ));
        }
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::from_hex(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn session_key(&self, nonce: &[u8; NONCE_LEN]) -> [u8; 32] {
        let mut msg = [0u8; SESSION_LABEL.len() + NONCE_LEN];
        msg[..SESSION_LABEL.len()].copy_from_slice(SESSION_LABEL);
        msg[SESSION_LABEL.len()..].copy_from_slice(nonce);
        hmac_sha256(&self.0, &msg)
    }
}

/// A fresh random nonce from the kernel.
pub fn random_nonce() -> io::Result<[u8; NONCE_LEN]> {
    let mut nonce = [0u8; NONCE_LEN];
    fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    Ok(nonce)
}

/// Driver input requested by the browser. Values are checked by [`DriveCommand::new`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DriveCommand {
    pub throttle: f32,
    pub brake: f32,
    pub steer: f32,
    pub estop: bool,
    /// Requested gear (ADR-0007). `None`: a page from before the gear, which drives forward (D)
    /// and whose MAC covers no gear byte.
    pub gear: Option<Gear>,
}

impl DriveCommand {
    /// Refuse values outside the driver-input ranges (and NaN): the relay does not trust the page.
    pub fn new(throttle: f32, brake: f32, steer: f32, estop: bool) -> Option<Self> {
        ((0.0..=1.0).contains(&throttle)
            && (0.0..=1.0).contains(&brake)
            && (-1.0..=1.0).contains(&steer))
        .then_some(Self {
            throttle,
            brake,
            steer,
            estop,
            gear: None,
        })
    }

    pub fn with_gear(self, gear: Gear) -> Self {
        Self {
            gear: Some(gear),
            ..self
        }
    }

    /// The gear to drive in: D for a page that sends none.
    pub fn gear_or_d(&self) -> Gear {
        self.gear.unwrap_or(Gear::D)
    }

    /// Bytes covered by the MAC: throttle, brake, steer as big-endian f32, then estop as u8, then
    /// (only when the page sent one) the gear as u8: 0 N, 1 D, 2 R.
    pub fn payload(&self) -> Vec<u8> {
        let mut p = Vec::with_capacity(14);
        p.extend_from_slice(&self.throttle.to_be_bytes());
        p.extend_from_slice(&self.brake.to_be_bytes());
        p.extend_from_slice(&self.steer.to_be_bytes());
        p.push(u8::from(self.estop));
        if let Some(gear) = self.gear {
            p.push(gear as u8);
        }
        p
    }
}

/// An authenticated request from one connection.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Request {
    Claim,
    Drive(DriveCommand),
    Release,
}

/// Why a message from a browser was not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejected {
    /// Not a control message this relay understands (ignored, like in stage A).
    NotControl,
    /// Malformed fields, or values out of range.
    Invalid,
    /// The MAC does not match (wrong key, tampered, or from another connection).
    BadTag,
    /// `seq` not newer than the last accepted one (a replay).
    Stale,
}

#[derive(Deserialize)]
struct Wire {
    #[serde(rename = "type")]
    kind: String,
    seq: Option<u32>,
    tag: Option<String>,
    throttle: Option<f32>,
    brake: Option<f32>,
    steer: Option<f32>,
    estop: Option<bool>,
    gear: Option<String>,
}

/// Per-connection authentication state.
pub struct Session {
    key: [u8; 32],
    freshness: Freshness,
    bad_in_a_row: u32,
}

impl Session {
    pub fn new(key: &ControlKey, nonce: &[u8; NONCE_LEN]) -> Self {
        Self {
            key: key.session_key(nonce),
            freshness: Freshness::new(0),
            bad_in_a_row: 0,
        }
    }

    /// Messages that failed authentication since the last accepted one.
    pub fn bad_in_a_row(&self) -> u32 {
        self.bad_in_a_row
    }

    /// Parse and authenticate one text message. The MAC is checked before the counter moves.
    pub fn verify(&mut self, text: &str) -> Result<(u32, Request), Rejected> {
        let wire: Wire = serde_json::from_str(text).map_err(|_| Rejected::NotControl)?;
        let data_id = match wire.kind.as_str() {
            "claim" => DATA_ID_CLAIM,
            "drive" => DATA_ID_DRIVE,
            "release" => DATA_ID_RELEASE,
            _ => return Err(Rejected::NotControl),
        };
        let result = self.authenticate(data_id, &wire);
        match result {
            Ok(_) => self.bad_in_a_row = 0,
            Err(Rejected::BadTag | Rejected::Invalid) => self.bad_in_a_row += 1,
            Err(_) => {}
        }
        result
    }

    fn authenticate(&mut self, data_id: u16, wire: &Wire) -> Result<(u32, Request), Rejected> {
        let seq = wire.seq.ok_or(Rejected::Invalid)?;
        let tag: [u8; FRAME_MAC_LEN] = wire
            .tag
            .as_deref()
            .and_then(decode_hex)
            .and_then(|t| t.try_into().ok())
            .ok_or(Rejected::Invalid)?;
        let request = match data_id {
            DATA_ID_DRIVE => {
                let mut command = match (wire.throttle, wire.brake, wire.steer, wire.estop) {
                    (Some(t), Some(b), Some(s), Some(e)) => DriveCommand::new(t, b, s, e),
                    _ => None,
                }
                .ok_or(Rejected::Invalid)?;
                if let Some(gear) = wire.gear.as_deref() {
                    command = command.with_gear(match gear {
                        "N" => Gear::N,
                        "D" => Gear::D,
                        "R" => Gear::R,
                        _ => return Err(Rejected::Invalid),
                    });
                }
                Request::Drive(command)
            }
            DATA_ID_CLAIM => Request::Claim,
            _ => Request::Release,
        };
        let payload = match &request {
            Request::Drive(command) => command.payload(),
            _ => Vec::new(),
        };
        frame_mac_verify(&self.key, data_id, seq, &payload, &tag).map_err(|_| Rejected::BadTag)?;
        if !self.freshness.accept(seq) {
            return Err(Rejected::Stale);
        }
        Ok((seq, request))
    }
}

/// Who holds control, as seen by one connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    You,
    Other,
    None,
}

impl Holder {
    pub fn name(self) -> &'static str {
        match self {
            Holder::You => "you",
            Holder::Other => "other",
            Holder::None => "none",
        }
    }
}

/// What a state source should do this cycle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input {
    /// Nobody has ever claimed control in this process: keep the source's own behaviour.
    Unclaimed,
    /// The holder's latest command, still within the deadman time.
    Active { command: DriveCommand, seq: u32 },
    /// Control was claimed at some point, but there is no fresh command now (released,
    /// disconnected, or the deadman expired): stop.
    Stop,
}

#[derive(Default)]
struct State {
    holder: Option<u64>,
    latest: Option<(DriveCommand, u32, Instant)>,
    /// Last claim or accepted command of the holder; the deadman counts from here.
    last_seen: Option<Instant>,
    /// Increments on every successful claim; a source resets when it changes.
    epoch: u64,
}

/// Control state shared by the connections and the state source.
pub struct Control {
    state: Mutex<State>,
    deadman: Duration,
}

impl Default for Control {
    fn default() -> Self {
        Self::new()
    }
}

impl Control {
    pub fn new() -> Self {
        Self::with_deadman(DEADMAN)
    }

    /// A different deadman time (tests; the relay uses [`DEADMAN`]).
    pub fn with_deadman(deadman: Duration) -> Self {
        Self {
            state: Mutex::default(),
            deadman,
        }
    }

    pub fn deadman(&self) -> Duration {
        self.deadman
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Give control to `client` if nobody (else) holds it.
    pub fn claim(&self, client: u64, now: Instant) -> bool {
        self.expire(now);
        let mut s = self.lock();
        match s.holder {
            Some(holder) if holder != client => false,
            _ => {
                s.holder = Some(client);
                s.latest = None;
                s.last_seen = Some(now);
                s.epoch += 1;
                true
            }
        }
    }

    /// Release control if `client` holds it (also called when the connection ends).
    pub fn release(&self, client: u64) {
        let mut s = self.lock();
        if s.holder == Some(client) {
            s.holder = None;
            s.latest = None;
            s.last_seen = None;
        }
    }

    /// Accept a command from the holder; ignored from anyone else.
    pub fn drive(&self, client: u64, command: DriveCommand, seq: u32, now: Instant) -> bool {
        let mut s = self.lock();
        if s.holder != Some(client) {
            return false;
        }
        s.latest = Some((command, seq, now));
        s.last_seen = Some(now);
        true
    }

    /// Drop control when its holder stopped sending (deadman). Returns whether it did.
    pub fn expire(&self, now: Instant) -> bool {
        let mut s = self.lock();
        // A holder that claimed and then went silent loses control the same way.
        let stale = s.holder.is_some()
            && s.last_seen
                .is_none_or(|at| now.saturating_duration_since(at) > self.deadman);
        if stale {
            s.holder = None;
            s.latest = None;
            s.last_seen = None;
        }
        stale
    }

    pub fn holder_for(&self, client: u64) -> Holder {
        match self.lock().holder {
            Some(holder) if holder == client => Holder::You,
            Some(_) => Holder::Other,
            None => Holder::None,
        }
    }

    /// The input for this cycle and the claim epoch (a change means: reset to a common start).
    pub fn input(&self, now: Instant) -> (Input, u64) {
        self.expire(now);
        let s = self.lock();
        let input = match (s.epoch, s.holder, s.latest) {
            (0, _, _) => Input::Unclaimed,
            (_, Some(_), Some((command, seq, at)))
                if now.saturating_duration_since(at) <= self.deadman =>
            {
                Input::Active { command, seq }
            }
            _ => Input::Stop,
        };
        (input, s.epoch)
    }
}

pub fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

pub fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_holder_that_claims_and_sends_nothing_loses_control() {
        let control = Control::new();
        let t0 = Instant::now();
        assert!(control.claim(1, t0));
        assert_eq!(
            control.input(t0).0,
            Input::Stop,
            "no command yet: stand still"
        );
        assert!(!control.expire(t0 + Duration::from_millis(150)));
        assert!(control.expire(t0 + Duration::from_millis(250)));
        assert_eq!(control.holder_for(1), Holder::None);
    }

    #[test]
    fn deadman_releases_the_holder() {
        let control = Control::new();
        let t0 = Instant::now();
        let cmd = DriveCommand::new(0.5, 0.0, 0.0, false).unwrap();
        assert!(control.claim(1, t0));
        assert!(control.drive(1, cmd, 2, t0));
        assert_eq!(
            control.input(t0 + Duration::from_millis(150)).0,
            Input::Active {
                command: cmd,
                seq: 2
            }
        );
        assert_eq!(
            control.input(t0 + Duration::from_millis(250)).0,
            Input::Stop
        );
        assert_eq!(control.holder_for(1), Holder::None, "control is free again");
        assert!(control.claim(2, t0 + Duration::from_millis(260)));
    }

    #[test]
    fn only_the_holder_drives_and_one_holder_at_a_time() {
        let control = Control::new();
        let now = Instant::now();
        let cmd = DriveCommand::new(0.1, 0.0, 0.0, false).unwrap();
        assert!(control.claim(1, now));
        assert!(!control.claim(2, now));
        assert!(!control.drive(2, cmd, 5, now));
        assert_eq!(control.holder_for(2), Holder::Other);
        control.release(2); // not the holder: no effect
        assert_eq!(control.holder_for(1), Holder::You);
        control.release(1);
        assert!(control.claim(2, now));
    }

    #[test]
    fn values_outside_driver_ranges_are_refused() {
        assert!(DriveCommand::new(1.01, 0.0, 0.0, false).is_none());
        assert!(DriveCommand::new(0.0, -0.1, 0.0, false).is_none());
        assert!(DriveCommand::new(0.0, 0.0, 1.5, false).is_none());
        assert!(DriveCommand::new(f32::NAN, 0.0, 0.0, false).is_none());
        assert!(DriveCommand::new(1.0, 1.0, -1.0, true).is_some());
    }

    #[test]
    fn key_debug_does_not_print_the_key() {
        let key = ControlKey::from_bytes([0xab; 32]);
        assert_eq!(format!("{key:?}"), "ControlKey(..)");
    }
}
