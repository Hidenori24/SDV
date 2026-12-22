//! Whether the running vehicle image is good enough to keep (FOTA trial, Config change).
//!
//! `sdv-picarx-health` asks over a Unix socket. The answer is `READY` only after the virtual ECUs
//! have run without a fault for the whole observation time, which is longer than the VCU watchdog
//! needs to notice an ECU that stopped sending Alive.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use sdv_core::config::Config;
use sdv_core::platform::PlatformInputs;
use sdv_core::rte::SystemState;
use sdv_core::runtime::VehicleActuation;
use sdv_core::runtime_host::ECU_PERIOD;

/// Why the image may not be kept yet. Shown by `sdv-picarx-health` and in the launcher's journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotReady {
    /// No control cycle has completed, or the last one is too old.
    NoRecentCycle,
    /// The car moves (estimated), throttle is requested, or the input could not be read.
    NotStationary,
    EStop,
    /// The VCU watchdog lost the Alive of one ECU.
    Degraded,
    /// An ECU asked for a command that is not a finite number.
    InvalidCommand,
    /// Drive was commanded although nobody asked for it.
    UnrequestedDrive,
    /// Steering was commanded away from neutral although nobody asked for it.
    UnrequestedSteering,
    /// No fault so far, but not observed for long enough.
    Observing {
        cycles: u32,
        needed: u32,
    },
}

impl std::fmt::Display for NotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoRecentCycle => write!(f, "no recent control cycle"),
            Self::NotStationary => write!(f, "the car is not stationary with zero throttle"),
            Self::EStop => write!(f, "E-stop"),
            Self::Degraded => write!(f, "degraded: an ECU stopped sending Alive"),
            Self::InvalidCommand => write!(f, "an ECU command is not a finite number"),
            Self::UnrequestedDrive => write!(f, "drive commanded without a throttle request"),
            Self::UnrequestedSteering => write!(f, "steering commanded without a steering request"),
            Self::Observing { cycles, needed } => {
                write!(f, "observing: {cycles} of {needed} fault-free cycles")
            }
        }
    }
}

/// How long an image must run without a fault: the VCU watchdog's timeout plus two of its 100 ms
/// periods, so that an ECU that never sends Alive is noticed before the image can be ready.
pub fn observation_for(config: &Config) -> Duration {
    Duration::from_millis(u64::from(config.safety_params().heartbeat_timeout_ms) + 200)
}

/// Largest command taken as "nothing commanded" (m/s^2 and rad).
const NEUTRAL_TOLERANCE: f32 = 0.01;

/// `progress` holds the number of fault-free cycles in a row, or this bit and a fault's index.
const FAULT_BIT: u32 = 1 << 31;
const FAULTS: [NotReady; 5] = [
    NotReady::EStop,
    NotReady::Degraded,
    NotReady::InvalidCommand,
    NotReady::UnrequestedDrive,
    NotReady::UnrequestedSteering,
];

pub struct RuntimeHealth {
    started_at: Instant,
    last_cycle_ms: AtomicU64,
    saw_cycle: AtomicBool,
    stationary: AtomicBool,
    max_age: Duration,
    stationary_speed_tolerance_mps: f32,
    stationary_throttle_tolerance: f32,
    drive_requested: AtomicBool,
    steering_requested: AtomicBool,
    needed_cycles: u32,
    progress: AtomicU32,
}

impl RuntimeHealth {
    pub fn new(
        max_age: Duration,
        stationary_speed_tolerance_mps: f32,
        stationary_throttle_tolerance: f32,
        observation: Duration,
    ) -> Self {
        Self {
            started_at: Instant::now(),
            last_cycle_ms: AtomicU64::new(0),
            saw_cycle: AtomicBool::new(false),
            stationary: AtomicBool::new(false),
            max_age,
            stationary_speed_tolerance_mps,
            stationary_throttle_tolerance,
            drive_requested: AtomicBool::new(false),
            steering_requested: AtomicBool::new(false),
            needed_cycles: observation.as_millis().div_ceil(ECU_PERIOD.as_millis()) as u32,
            progress: AtomicU32::new(0),
        }
    }

    pub fn is_stationary(&self) -> bool {
        self.stationary.load(Ordering::Acquire)
    }

    pub fn record_sample(&self, inputs: Option<&PlatformInputs>) {
        let stationary = inputs.is_some_and(|inputs| {
            inputs.vehicle.v.abs() <= self.stationary_speed_tolerance_mps
                && inputs.driver.throttle.abs() <= self.stationary_throttle_tolerance
        });
        self.stationary.store(stationary, Ordering::Release);
        if let Some(PlatformInputs { driver, .. }) = inputs {
            self.drive_requested
                .store(driver.throttle != 0.0, Ordering::Relaxed);
            self.steering_requested
                .store(driver.steer != 0.0, Ordering::Relaxed);
        }
    }

    /// What the ECUs commanded this cycle, before a trial or an output hold replaces it with zero.
    /// Any fault starts the observation again. Call after [`Self::record_sample`], once per cycle.
    pub fn record_actuation(&self, actuation: &VehicleActuation) {
        let fault = self.fault(actuation);
        let index = FAULTS.iter().position(|known| Some(*known) == fault);
        let progress = match index {
            Some(index) => FAULT_BIT | index as u32,
            None => match self.progress.load(Ordering::Relaxed) {
                previous if previous & FAULT_BIT != 0 => 1,
                previous => (previous + 1).min(self.needed_cycles),
            },
        };
        self.progress.store(progress, Ordering::Release);
    }

    fn fault(&self, actuation: &VehicleActuation) -> Option<NotReady> {
        let command = &actuation.command;
        let commands = [
            command.drive_accel_cmd,
            command.brake_decel_cmd,
            command.steer_angle_cmd,
        ];
        if actuation.safety.estop || actuation.safety.system_state == SystemState::EStop {
            Some(NotReady::EStop)
        } else if actuation.safety.system_state != SystemState::Normal {
            Some(NotReady::Degraded)
        } else if commands.iter().any(|value| !value.is_finite()) {
            Some(NotReady::InvalidCommand)
        } else if !self.drive_requested.load(Ordering::Relaxed)
            && command.drive_accel_cmd.abs() > NEUTRAL_TOLERANCE
        {
            Some(NotReady::UnrequestedDrive)
        } else if !self.steering_requested.load(Ordering::Relaxed)
            && command.steer_angle_cmd.abs() > NEUTRAL_TOLERANCE
        {
            Some(NotReady::UnrequestedSteering)
        } else {
            None
        }
    }

    pub fn mark_cycle(&self) {
        let elapsed_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_cycle_ms.store(elapsed_ms, Ordering::Relaxed);
        self.saw_cycle.store(true, Ordering::Release);
    }

    fn has_recent_cycle(&self) -> bool {
        if !self.saw_cycle.load(Ordering::Acquire) {
            return false;
        }
        let now_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let last_cycle_ms = self.last_cycle_ms.load(Ordering::Relaxed);
        now_ms.saturating_sub(last_cycle_ms) <= self.max_age.as_millis() as u64
    }

    /// The condition for the root output hold and ECU route changes. Weaker than [`Self::check`]
    /// on purpose: holding the output at zero must also work during an E-stop.
    pub fn is_cycling_while_stationary(&self) -> bool {
        self.has_recent_cycle() && self.is_stationary()
    }

    /// Whether this image may be kept.
    pub fn check(&self) -> Result<(), NotReady> {
        if !self.has_recent_cycle() {
            return Err(NotReady::NoRecentCycle);
        }
        if !self.is_stationary() {
            return Err(NotReady::NotStationary);
        }
        let progress = self.progress.load(Ordering::Acquire);
        if progress & FAULT_BIT != 0 {
            return Err(FAULTS[(progress & !FAULT_BIT) as usize]);
        }
        if progress < self.needed_cycles {
            return Err(NotReady::Observing {
                cycles: progress,
                needed: self.needed_cycles,
            });
        }
        Ok(())
    }
}
pub struct HealthServer {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    socket_path: PathBuf,
    socket_identity: (u64, u64),
}

impl HealthServer {
    pub fn bind(path: PathBuf, health: Arc<RuntimeHealth>) -> io::Result<Self> {
        let listener = UnixListener::bind(&path)?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "health endpoint is not a socket",
            ));
        }
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("sdv-picarx-health".into())
            .spawn(move || {
                while !worker_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let answer = match health.check() {
                                Ok(()) => "READY\n".to_owned(),
                                Err(reason) => format!("NOT_READY {reason}\n"),
                            };
                            let _ = stream.write_all(answer.as_bytes());
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(ECU_PERIOD);
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(worker),
            socket_path: path,
            socket_identity: (metadata.dev(), metadata.ino()),
        })
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
        if let Ok(metadata) = fs::symlink_metadata(&self.socket_path) {
            if metadata.file_type().is_socket()
                && (metadata.dev(), metadata.ino()) == self.socket_identity
            {
                let _ = fs::remove_file(&self.socket_path);
            }
        }
    }
}

impl Drop for HealthServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdv_core::rte::{ActuatorCmd, DriverInput, Safety, SystemState};
    use std::io::BufRead;
    use std::os::unix::net::UnixStream;

    static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn health_socket_requires_a_recent_successful_control_cycle() {
        let path = std::env::temp_dir().join(format!(
            "sdv-picarx-health-{}-{}.sock",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        ));
        let health = Arc::new(RuntimeHealth::new(
            Duration::from_secs(1),
            0.02,
            0.0,
            Duration::ZERO,
        ));
        let mut server = HealthServer::bind(path.clone(), Arc::clone(&health)).unwrap();

        let mut response = String::new();
        let mut stream = std::io::BufReader::new(UnixStream::connect(&path).unwrap());
        stream.read_line(&mut response).unwrap();
        assert_eq!(response, "NOT_READY no recent control cycle\n");

        health.record_sample(Some(&PlatformInputs::default()));
        health.mark_cycle();
        response.clear();
        let mut stream = std::io::BufReader::new(UnixStream::connect(&path).unwrap());
        stream.read_line(&mut response).unwrap();
        assert_eq!(response, "READY\n");

        let moving = PlatformInputs {
            vehicle: sdv_core::model::VehicleState {
                v: 0.1,
                ..Default::default()
            },
            ..Default::default()
        };
        health.record_sample(Some(&moving));
        response.clear();
        let mut stream = std::io::BufReader::new(UnixStream::connect(&path).unwrap());
        stream.read_line(&mut response).unwrap();
        assert_eq!(
            response,
            "NOT_READY the car is not stationary with zero throttle\n"
        );

        health.record_sample(Some(&PlatformInputs::default()));

        server.shutdown();
        assert!(!path.exists());
    }

    #[test]
    fn health_expires_when_control_cycles_stop() {
        let health = RuntimeHealth::new(Duration::from_nanos(1), 0.02, 0.0, Duration::ZERO);
        health.record_sample(Some(&PlatformInputs::default()));
        health.mark_cycle();
        thread::sleep(Duration::from_millis(2));
        assert!(health.check().is_err());
    }

    #[test]
    fn health_rejects_nonzero_throttle_even_when_estimated_speed_is_zero() {
        let health = RuntimeHealth::new(Duration::from_secs(1), 0.02, 0.0, Duration::ZERO);
        health.record_sample(Some(&PlatformInputs {
            driver: sdv_core::rte::DriverInput {
                throttle: 0.1,
                ..Default::default()
            },
            ..Default::default()
        }));
        health.mark_cycle();
        assert!(health.check().is_err());
    }

    const NEEDED: u32 = 120;

    fn observed_health() -> RuntimeHealth {
        let observation = observation_for(&Config::default());
        assert_eq!(observation, ECU_PERIOD * NEEDED);
        RuntimeHealth::new(Duration::from_secs(5), 0.02, 0.0, observation)
    }

    fn inputs(throttle: f32, steer: f32) -> PlatformInputs {
        PlatformInputs {
            driver: DriverInput {
                throttle,
                steer,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn cycle(health: &RuntimeHealth, inputs: PlatformInputs, actuation: VehicleActuation) {
        health.record_sample(Some(&inputs));
        health.record_actuation(&actuation);
        health.mark_cycle();
    }

    fn quiet_cycles(health: &RuntimeHealth, count: u32) {
        for _ in 0..count {
            cycle(health, inputs(0.0, 0.0), VehicleActuation::default());
        }
    }

    fn command(drive: f32, steer: f32) -> VehicleActuation {
        VehicleActuation {
            command: ActuatorCmd {
                drive_accel_cmd: drive,
                brake_decel_cmd: 0.0,
                steer_angle_cmd: steer,
            },
            ..Default::default()
        }
    }

    #[test]
    fn ready_only_after_the_whole_observation() {
        let health = observed_health();
        quiet_cycles(&health, NEEDED - 1);
        assert_eq!(
            health.check(),
            Err(NotReady::Observing {
                cycles: NEEDED - 1,
                needed: NEEDED
            })
        );
        quiet_cycles(&health, 1);
        assert_eq!(health.check(), Ok(()));
    }

    #[test]
    fn a_fault_is_reported_and_starts_the_observation_again() {
        let safety = |estop, system_state| VehicleActuation {
            safety: Safety {
                estop,
                system_state,
            },
            ..Default::default()
        };
        for (actuation, expected) in [
            (safety(true, SystemState::EStop), NotReady::EStop),
            (safety(true, SystemState::Normal), NotReady::EStop),
            (safety(false, SystemState::Degraded), NotReady::Degraded),
            (command(0.5, 0.0), NotReady::UnrequestedDrive),
            (command(-0.5, 0.0), NotReady::UnrequestedDrive),
            (command(0.0, 0.2), NotReady::UnrequestedSteering),
            (command(f32::NAN, 0.0), NotReady::InvalidCommand),
            (command(0.0, f32::INFINITY), NotReady::InvalidCommand),
        ] {
            let health = observed_health();
            quiet_cycles(&health, NEEDED);
            assert_eq!(health.check(), Ok(()));
            cycle(&health, inputs(0.0, 0.0), actuation);
            assert_eq!(health.check(), Err(expected));
            quiet_cycles(&health, NEEDED - 1);
            assert!(health.check().is_err(), "{expected:?} must restart it");
            quiet_cycles(&health, 1);
            assert_eq!(health.check(), Ok(()));
        }
    }

    #[test]
    fn requested_steering_is_not_a_fault() {
        let health = observed_health();
        for _ in 0..NEEDED {
            cycle(&health, inputs(0.0, 0.5), command(0.0, 0.2));
        }
        assert_eq!(health.check(), Ok(()));
    }

    #[test]
    fn the_output_hold_condition_ignores_estop_and_observation() {
        let health = observed_health();
        cycle(
            &health,
            inputs(0.0, 0.0),
            VehicleActuation {
                safety: Safety {
                    estop: true,
                    system_state: SystemState::EStop,
                },
                ..Default::default()
            },
        );
        assert!(health.is_cycling_while_stationary());
        assert_eq!(health.check(), Err(NotReady::EStop));
    }
}
