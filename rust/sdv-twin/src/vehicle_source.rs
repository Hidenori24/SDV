//! State source that receives [`VehicleTelemetry`] datagrams from the vehicle host
//! (`sdv-picarx` with `telemetry_socket` set) on the same machine.
//!
//! The relay owns the socket: the host only sends to it and keeps working when the relay is not
//! running. Datagrams that do not parse, or carry an unknown version, are counted and skipped.

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sdv_core::telemetry::{VehicleTelemetry, TELEMETRY_MAX_BYTES, TELEMETRY_VERSION};

use crate::protocol::StateFrame;
use crate::Hub;

/// Nominal rate of the vehicle host (`sdv-picarx` sends every fifth 10 ms cycle).
pub const NOMINAL_RATE_HZ: u32 = 20;

/// Bind the socket the vehicle host sends to. A stale socket from an earlier run is replaced;
/// any other file at `path` is refused. The socket is made writable by its group (mode 0660) so
/// the vehicle host can run as another user in that group.
pub fn bind(path: &Path) -> io::Result<UnixDatagram> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(path)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let socket = UnixDatagram::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
    Ok(socket)
}

/// Counters for what arrived on the socket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Received {
    pub forwarded: u64,
    /// Not JSON, not a telemetry object, or too large.
    pub malformed: u64,
    /// A `version` this relay does not know.
    pub unknown_version: u64,
}

/// Forward every valid datagram to `hub` until `stop` is set.
pub fn run(socket: &UnixDatagram, hub: &Hub, stop: &AtomicBool) -> io::Result<Received> {
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    // One byte more than the limit, so an oversized datagram is recognised instead of truncated.
    let mut buf = vec![0u8; TELEMETRY_MAX_BYTES + 1];
    let mut received = Received::default();
    let mut warned_version = false;
    while !stop.load(Ordering::SeqCst) {
        let len = match socket.recv(&mut buf) {
            Ok(len) => len,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        if len > TELEMETRY_MAX_BYTES {
            received.malformed += 1;
            continue;
        }
        let telemetry: VehicleTelemetry = match serde_json::from_slice(&buf[..len]) {
            Ok(telemetry) => telemetry,
            Err(_) => {
                received.malformed += 1;
                continue;
            }
        };
        if telemetry.version != TELEMETRY_VERSION {
            received.unknown_version += 1;
            if !warned_version {
                eprintln!(
                    "sdv-twin: vehicle telemetry version {} is not supported (this relay: {}); \
                     update sdv-twin and sdv-picarx together",
                    telemetry.version, TELEMETRY_VERSION
                );
                warned_version = true;
            }
            continue;
        }
        received.forwarded += 1;
        hub.publish(StateFrame::from_vehicle(received.forwarded, &telemetry).to_json());
    }
    Ok(received)
}
