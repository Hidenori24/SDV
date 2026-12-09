//! Optional state output from the vehicle host to a local telemetry consumer (`sdv-twin`).
//!
//! [`TelemetryPlatform`] wraps the platform that drives the actuators. After every apply it
//! knows the inputs sampled in that cycle and the actuation that actually reached the platform
//! (after output holds and trial limits), and every `every`-th cycle it sends one
//! [`VehicleTelemetry`] datagram to a Unix socket.
//!
//! Sending must never affect control: the socket is non-blocking, and every failure (no
//! consumer, consumer too slow, socket missing) only increments a counter. The host keeps no
//! network socket; the consumer is a separate process.

use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};

use sdv_core::platform::{PlatformInputs, VehiclePlatform};
use sdv_core::runtime::VehicleActuation;
use sdv_core::telemetry::VehicleTelemetry;

/// Fire-and-forget sender to a Unix datagram socket.
pub struct TelemetrySender {
    socket: UnixDatagram,
    target: PathBuf,
    sent: u64,
    dropped: u64,
}

impl TelemetrySender {
    pub fn new(target: impl Into<PathBuf>) -> std::io::Result<Self> {
        let socket = UnixDatagram::unbound()?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            target: target.into(),
            sent: 0,
            dropped: 0,
        })
    }

    pub fn target(&self) -> &Path {
        &self.target
    }

    /// Send one datagram without waiting. Returns whether it was handed to the kernel.
    pub fn send(&mut self, datagram: &[u8]) -> bool {
        match self.socket.send_to(datagram, &self.target) {
            Ok(_) => {
                self.sent += 1;
                true
            }
            Err(_) => {
                self.dropped += 1;
                false
            }
        }
    }

    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// Datagrams that could not be sent (no consumer, consumer behind, socket missing).
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// Platform wrapper that reports what was applied. Without a sender it only forwards.
pub struct TelemetryPlatform<P> {
    platform: P,
    sender: Option<TelemetrySender>,
    every: u64,
    cycle: u64,
    last_inputs: Option<PlatformInputs>,
}

impl<P> TelemetryPlatform<P> {
    /// `every` is the number of applied cycles per datagram (5 = 20 per second at 10 ms).
    pub fn new(platform: P, sender: Option<TelemetrySender>, every: u64) -> Self {
        Self {
            platform,
            sender,
            every: every.max(1),
            cycle: 0,
            last_inputs: None,
        }
    }

    pub fn sender(&self) -> Option<&TelemetrySender> {
        self.sender.as_ref()
    }

    pub fn inner(&self) -> &P {
        &self.platform
    }
}

impl<P: VehiclePlatform> VehiclePlatform for TelemetryPlatform<P> {
    type Error = P::Error;

    fn sample(&mut self) -> Result<PlatformInputs, Self::Error> {
        let sampled = self.platform.sample();
        // A failed sample leaves no inputs to report: the executor then stops the platform.
        self.last_inputs = sampled.as_ref().ok().copied();
        sampled
    }

    fn apply(&mut self, actuation: VehicleActuation) -> Result<(), Self::Error> {
        let result = self.platform.apply(actuation);
        self.cycle += 1;
        if let (Some(sender), Some(inputs)) = (self.sender.as_mut(), self.last_inputs.as_ref()) {
            if self.cycle.is_multiple_of(self.every) {
                let telemetry =
                    VehicleTelemetry::new(self.cycle, inputs, &actuation, result.is_ok());
                sender.send(&telemetry.to_json());
            }
        }
        result
    }

    fn stop(&mut self) -> Result<(), Self::Error> {
        self.platform.stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdv_core::rte::{ActuatorCmd, DriverInput, Safety, SystemState};
    use sdv_core::telemetry::{TelemetrySystemState, TELEMETRY_MAX_BYTES, TELEMETRY_VERSION};
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "sdv-picarx-telemetry-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct FakePlatform {
        applied: Vec<VehicleActuation>,
    }

    impl VehiclePlatform for FakePlatform {
        type Error = Infallible;

        fn sample(&mut self) -> Result<PlatformInputs, Self::Error> {
            Ok(PlatformInputs {
                driver: DriverInput {
                    throttle: 0.3,
                    brake: 0.0,
                    steer: 0.5,
                    ..DriverInput::default()
                },
                vehicle: Default::default(),
                estop: false,
            })
        }

        fn apply(&mut self, actuation: VehicleActuation) -> Result<(), Self::Error> {
            self.applied.push(actuation);
            Ok(())
        }

        fn stop(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    fn actuation(accel: f32) -> VehicleActuation {
        VehicleActuation {
            command: ActuatorCmd {
                drive_accel_cmd: accel,
                brake_decel_cmd: 0.0,
                steer_angle_cmd: -0.1,
            },
            safety: Safety {
                estop: false,
                system_state: SystemState::Normal,
            },
        }
    }

    fn cycle<P: VehiclePlatform>(platform: &mut P, accel: f32)
    where
        P::Error: std::fmt::Debug,
    {
        platform.sample().unwrap();
        platform.apply(actuation(accel)).unwrap();
    }

    #[test]
    fn sends_what_was_applied_every_nth_cycle() {
        let dir = TempDir::new();
        let path = dir.0.join("telemetry.sock");
        let consumer = UnixDatagram::bind(&path).unwrap();
        consumer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let sender = TelemetrySender::new(&path).unwrap();
        let mut platform = TelemetryPlatform::new(FakePlatform::default(), Some(sender), 5);

        for i in 0..10 {
            cycle(&mut platform, i as f32);
        }
        assert_eq!(
            platform.inner().applied.len(),
            10,
            "every apply reaches the platform"
        );
        assert_eq!(platform.sender().unwrap().sent(), 2);

        let mut buf = [0u8; TELEMETRY_MAX_BYTES];
        let n = consumer.recv(&mut buf).unwrap();
        let first: VehicleTelemetry = serde_json::from_slice(&buf[..n]).unwrap();
        assert_eq!(first.version, TELEMETRY_VERSION);
        assert_eq!(first.cycle, 5);
        assert_eq!(first.command.drive_accel, 4.0, "the fifth applied command");
        assert_eq!(first.command.steer_angle, -0.1);
        assert_eq!(first.input.steer, 0.5);
        assert_eq!(first.safety.system_state, TelemetrySystemState::Normal);
        assert!(first.apply_ok);
        let n = consumer.recv(&mut buf).unwrap();
        let second: VehicleTelemetry = serde_json::from_slice(&buf[..n]).unwrap();
        assert_eq!(second.cycle, 10);
    }

    #[test]
    fn a_missing_consumer_only_counts_drops() {
        let dir = TempDir::new();
        let sender = TelemetrySender::new(dir.0.join("nobody-listens.sock")).unwrap();
        let mut platform = TelemetryPlatform::new(FakePlatform::default(), Some(sender), 1);
        for _ in 0..20 {
            cycle(&mut platform, 1.0);
        }
        assert_eq!(platform.inner().applied.len(), 20);
        assert_eq!(platform.sender().unwrap().dropped(), 20);
    }

    #[test]
    fn a_consumer_that_never_reads_does_not_slow_the_control_cycle() {
        let dir = TempDir::new();
        let path = dir.0.join("stalled.sock");
        let _consumer = UnixDatagram::bind(&path).unwrap(); // bound, never read
        let sender = TelemetrySender::new(&path).unwrap();
        let mut platform = TelemetryPlatform::new(FakePlatform::default(), Some(sender), 1);

        let started = Instant::now();
        for _ in 0..5_000 {
            cycle(&mut platform, 1.0);
        }
        // The receive queue fills after a few hundred datagrams; later sends fail at once.
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "sending must not wait"
        );
        let sender = platform.sender().unwrap();
        assert!(sender.dropped() > 0, "the full queue was reached");
        assert_eq!(sender.sent() + sender.dropped(), 5_000);
    }

    #[test]
    fn without_a_sender_it_only_forwards() {
        let mut platform = TelemetryPlatform::new(FakePlatform::default(), None, 1);
        cycle(&mut platform, 2.0);
        assert_eq!(platform.inner().applied, vec![actuation(2.0)]);
    }
}
