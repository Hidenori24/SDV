use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use sdv_core::platform::{PlatformInputs, VehicleExecutor, VehiclePlatform};
use sdv_core::rte::ActuatorCmd;
use sdv_core::runtime::VehicleActuation;
use sdv_core::runtime::{VehicleRuntime, VirtualEcuId};
use sdv_core::runtime_host::{self, SystemClock, ECU_PERIOD};
use sdv_picarx::demo::{Greeting, Variant};
use sdv_picarx::ecu_process_coordinator::{
    CandidateRouteOperation, CandidateRouteRequest, EcuProcessCoordinator,
    EcuProcessVehicleExecutor,
};
use sdv_picarx::linux_gpio::LinuxMotorDirections;
use sdv_picarx::linux_i2c::I2cTransport;
use sdv_picarx::linux_input::{Error as InputError, UnixDatagramInputSource};
use sdv_picarx::output_hold::StickyOutputHold;
use sdv_picarx::robothat::{Actuators, MotorCalibration};
use sdv_picarx::telemetry::{TelemetryPlatform, TelemetrySender};
use sdv_picarx::{Calibration, InputSource, PiCarX, RobotHat};
use serde::Deserialize;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::flag;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostConfig {
    i2c_device: PathBuf,
    robot_hat_address: u16,
    gpio_chip: PathBuf,
    left_direction_line: u32,
    right_direction_line: u32,
    input_socket: PathBuf,
    health_socket: PathBuf,
    /// Optional local consumer (`sdv-twin --source vehicle`) for applied-state telemetry.
    #[serde(default)]
    telemetry_socket: Option<PathBuf>,
    input_max_age_ms: u64,
    trial_stationary_speed_tolerance_mps: f32,
    trial_stationary_throttle_tolerance: f32,
    #[serde(default)]
    virtual_ecu_workers: Option<VirtualEcuWorkerConfig>,
    /// Optional ADR-0003 Config JSON for the virtual ECUs. Without it the built-in defaults apply.
    #[serde(default)]
    core_config: Option<PathBuf>,
    /// Optional GPIO line (on `gpio_chip`) of an LED that a demo build blinks.
    #[serde(default)]
    led_line: Option<u32>,
    motor: MotorConfig,
    vehicle: VehicleConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VirtualEcuWorkerConfig {
    #[serde(default)]
    mode: VirtualEcuWorkerMode,
    #[serde(default)]
    binary: Option<PathBuf>,
    socket_directory: PathBuf,
    #[serde(default)]
    candidate_socket_directory: Option<PathBuf>,
}

#[derive(Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum VirtualEcuWorkerMode {
    #[default]
    Spawn,
    External,
}

impl VirtualEcuWorkerConfig {
    fn is_valid(&self) -> bool {
        let safe_path = |path: &PathBuf| {
            path.is_absolute()
                && !path
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
        };
        let mode_matches_binary = match self.mode {
            VirtualEcuWorkerMode::Spawn => {
                self.binary.as_ref().is_some_and(safe_path)
                    && self.candidate_socket_directory.is_none()
            }
            VirtualEcuWorkerMode::External => self.binary.is_none(),
        };
        mode_matches_binary
            && safe_path(&self.socket_directory)
            && self
                .candidate_socket_directory
                .as_ref()
                .map_or(true, |candidate| {
                    safe_path(candidate) && candidate != &self.socket_directory
                })
            && self
                .binary
                .as_ref()
                .map_or(true, |binary| !binary.starts_with(&self.socket_directory))
    }
}

impl HostConfig {
    fn calibrations(&self) -> Result<(MotorCalibration, Calibration), &'static str> {
        let motor = MotorCalibration::from(self.motor);
        let vehicle = Calibration::from(self.vehicle);
        if self.input_max_age_ms == 0
            || !self.trial_stationary_speed_tolerance_mps.is_finite()
            || self.trial_stationary_speed_tolerance_mps < 0.0
            || !self.trial_stationary_throttle_tolerance.is_finite()
            || self.trial_stationary_throttle_tolerance < 0.0
            || self.left_direction_line == self.right_direction_line
            || self.input_socket == self.health_socket
            || self.telemetry_socket.as_ref().is_some_and(|telemetry| {
                telemetry == &self.input_socket || telemetry == &self.health_socket
            })
            || self
                .virtual_ecu_workers
                .as_ref()
                .is_some_and(|workers| !workers.is_valid())
            || !motor.is_valid()
            || !vehicle.is_valid()
        {
            return Err("invalid input, GPIO, or actuator calibration settings");
        }
        Ok((motor, vehicle))
    }
}

#[derive(Deserialize, Clone, Copy)]
#[serde(deny_unknown_fields)]
struct MotorConfig {
    left_forward_high: bool,
    right_forward_high: bool,
    minimum_duty: f32,
    maximum_duty: f32,
}

impl From<MotorConfig> for MotorCalibration {
    fn from(config: MotorConfig) -> Self {
        Self {
            left_forward_high: config.left_forward_high,
            right_forward_high: config.right_forward_high,
            minimum_duty: config.minimum_duty,
            maximum_duty: config.maximum_duty,
        }
    }
}

#[derive(Deserialize, Clone, Copy)]
#[serde(deny_unknown_fields)]
struct VehicleConfig {
    max_drive_accel_mps2: f32,
    max_steering_rad: f32,
    max_steering_servo_degrees: f32,
    steering_center_degrees: f32,
    steering_direction: f32,
    max_forward_power: f32,
}

struct RuntimeHealth {
    started_at: Instant,
    last_cycle_ms: std::sync::atomic::AtomicU64,
    saw_cycle: AtomicBool,
    stationary: AtomicBool,
    max_age: Duration,
    stationary_speed_tolerance_mps: f32,
    stationary_throttle_tolerance: f32,
    never_ready: bool,
}

impl RuntimeHealth {
    /// A deliberately broken demo build: it runs, but never reports healthy (its FOTA trial fails).
    fn with_never_ready(mut self, never_ready: bool) -> Self {
        self.never_ready = never_ready;
        self
    }

    fn is_stationary(&self) -> bool {
        self.stationary.load(Ordering::Acquire)
    }

    fn new(
        max_age: Duration,
        stationary_speed_tolerance_mps: f32,
        stationary_throttle_tolerance: f32,
    ) -> Self {
        Self {
            started_at: Instant::now(),
            last_cycle_ms: std::sync::atomic::AtomicU64::new(0),
            saw_cycle: AtomicBool::new(false),
            stationary: AtomicBool::new(false),
            max_age,
            stationary_speed_tolerance_mps,
            stationary_throttle_tolerance,
            never_ready: false,
        }
    }

    fn record_sample(&self, inputs: Option<&PlatformInputs>) {
        let stationary = inputs.is_some_and(|inputs| {
            inputs.vehicle.v.abs() <= self.stationary_speed_tolerance_mps
                && inputs.driver.throttle.abs() <= self.stationary_throttle_tolerance
        });
        self.stationary.store(stationary, Ordering::Release);
    }

    fn mark_cycle(&self) {
        let elapsed_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_cycle_ms.store(elapsed_ms, Ordering::Relaxed);
        self.saw_cycle.store(true, Ordering::Release);
    }

    fn is_healthy(&self) -> bool {
        if self.never_ready {
            return false;
        }
        if !self.saw_cycle.load(Ordering::Acquire) || !self.stationary.load(Ordering::Acquire) {
            return false;
        }
        let now_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let last_cycle_ms = self.last_cycle_ms.load(Ordering::Relaxed);
        now_ms.saturating_sub(last_cycle_ms) <= self.max_age.as_millis() as u64
    }
}

struct HealthServer {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    socket_path: PathBuf,
    socket_identity: (u64, u64),
}

/// Applied cycles per telemetry datagram: 20 per second at the 10 ms ECU period.
const TELEMETRY_EVERY_CYCLES: u64 = 5;
const HOLD_REQUEST: &[u8] = b"SDVHOLD1\n";
const HOLD_ACK: &[u8] = b"SDVHELD1\n";
const HOLD_NOT_READY: &[u8] = b"SDVNOTREADY\n";
const HOLD_ACK_TIMEOUT: Duration = Duration::from_secs(2);
const PROMOTION_REQUEST_PREFIX: &[u8] = b"SDVPROMOTE1 ";
const CANDIDATE_VERIFY_REQUEST_PREFIX: &[u8] = b"SDVVERIFY1 ";
const ROUTE_CHANGE_REQUEST_DEADLINE: Duration = Duration::from_secs(4);
const ROUTE_CHANGE_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const HOLD_LISTENER_FD_ENV: &str = "SDV_FOTA_HOLD_LISTENER_FD";

struct HoldControlServer {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl HoldControlServer {
    fn from_inherited_fd(
        fd: i32,
        hold: StickyOutputHold,
        health: Arc<RuntimeHealth>,
        route_requests: Option<SyncSender<CandidateRouteRequest>>,
    ) -> io::Result<Self> {
        if fd < 3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid inherited hold listener descriptor",
            ));
        }
        let mut socket_type: libc::c_int = 0;
        let mut socket_type_length = std::mem::size_of_val(&socket_type) as libc::socklen_t;
        // SAFETY: `socket_type` is writable and the supplied length is its exact size.
        let type_result = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&mut socket_type as *mut libc::c_int).cast(),
                &mut socket_type_length,
            )
        };
        let mut socket_domain: libc::c_int = 0;
        let mut socket_domain_length = std::mem::size_of_val(&socket_domain) as libc::socklen_t;
        // SAFETY: `socket_domain` is writable and the supplied length is its exact size.
        let domain_result = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_DOMAIN,
                (&mut socket_domain as *mut libc::c_int).cast(),
                &mut socket_domain_length,
            )
        };
        let mut accepting: libc::c_int = 0;
        let mut accepting_length = std::mem::size_of_val(&accepting) as libc::socklen_t;
        // SAFETY: `accepting` is writable and the supplied length is its exact size.
        let accepting_result = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ACCEPTCONN,
                (&mut accepting as *mut libc::c_int).cast(),
                &mut accepting_length,
            )
        };
        if type_result != 0
            || domain_result != 0
            || accepting_result != 0
            || socket_domain != libc::AF_UNIX
            || socket_type != libc::SOCK_STREAM
            || accepting != 1
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "inherited hold descriptor is not a listening stream socket",
            ));
        }
        // SAFETY: the root FOTA launcher passes a listening Unix stream socket descriptor and
        // transfers its child-side ownership to this application process.
        let listener = unsafe { UnixListener::from_raw_fd(fd) };
        // SAFETY: `fd` is an open descriptor owned by `listener`; the calls only inspect and
        // update its descriptor flags.
        let descriptor_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if descriptor_flags == -1
            || unsafe { libc::fcntl(fd, libc::F_SETFD, descriptor_flags | libc::FD_CLOEXEC) } == -1
        {
            return Err(io::Error::last_os_error());
        }
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_health = Arc::clone(&health);
        let thread_route_requests = route_requests;
        let worker = thread::Builder::new()
            .name("sdv-output-hold-control".into())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if let Err(error) = handle_control_client(
                                stream,
                                &hold,
                                &thread_health,
                                thread_route_requests.as_ref(),
                            ) {
                                eprintln!("sdv-picarx: output hold request rejected: {error}");
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(worker),
        })
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for HoldControlServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn handle_control_client(
    stream: UnixStream,
    hold: &StickyOutputHold,
    health: &RuntimeHealth,
    route_requests: Option<&SyncSender<CandidateRouteRequest>>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let uid = peer_uid(stream.as_raw_fd())?;
    handle_control_client_with_uid(stream, uid, hold, health, route_requests)
}

#[cfg(test)]
fn handle_hold_client_with_uid(
    stream: UnixStream,
    uid: u32,
    hold: &StickyOutputHold,
    health: &RuntimeHealth,
) -> io::Result<()> {
    handle_control_client_with_uid(stream, uid, hold, health, None)
}

fn handle_control_client_with_uid(
    mut stream: UnixStream,
    uid: u32,
    hold: &StickyOutputHold,
    health: &RuntimeHealth,
    route_requests: Option<&SyncSender<CandidateRouteRequest>>,
) -> io::Result<()> {
    if uid != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "hold control is restricted to root",
        ));
    }
    let mut request = Vec::with_capacity(32);
    if let Err(error) = (&mut stream).take(65).read_to_end(&mut request) {
        let _ = hold.request_and_wait(Duration::ZERO);
        return Err(error);
    }
    if request.len() > 64 {
        let _ = hold.request_and_wait(Duration::ZERO);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control request is too long",
        ));
    }
    if request.as_slice() == HOLD_REQUEST {
        return handle_hold_request(&mut stream, hold, health);
    }
    let Some((target, operation)) = parse_route_change_request(&request) else {
        let _ = hold.request_and_wait(Duration::ZERO);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unknown hold control request",
        ));
    };
    if operation == CandidateRouteOperation::Promote && route_requests.is_none() {
        return write_route_change_failure(
            &mut stream,
            "external candidate routing is unavailable",
        );
    }
    if operation == CandidateRouteOperation::Promote {
        if !health.is_healthy() {
            stream.write_all(HOLD_NOT_READY)?;
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "vehicle runtime is not ready for candidate promotion",
            ));
        }
        if !hold.request_and_wait(HOLD_ACK_TIMEOUT) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "zero actuator output was not applied before promotion",
            ));
        }
    } else {
        // Reversion and verification are recovery/health operations. Latch and confirm the hold
        // before checking runtime health so even a rejected request leaves output held.
        if !hold.request_and_wait(HOLD_ACK_TIMEOUT) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "zero actuator output was not applied before candidate route check",
            ));
        }
        if !health.is_healthy() {
            stream.write_all(HOLD_NOT_READY)?;
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "vehicle runtime is not ready for candidate route check",
            ));
        }
    }
    let Some(route_requests) = route_requests else {
        return write_route_change_failure(
            &mut stream,
            "external candidate routing is unavailable",
        );
    };
    let (completion, response) = mpsc::sync_channel(1);
    match route_requests.try_send(CandidateRouteRequest {
        ecu: target,
        operation,
        // Leave the control thread a full second to return a result after the host stops
        // accepting new shadow snapshots at the request deadline.
        deadline: Instant::now() + ROUTE_CHANGE_REQUEST_DEADLINE,
        completion,
    }) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            return write_route_change_failure(&mut stream, "another route change is pending")
        }
        Err(TrySendError::Disconnected(_)) => {
            return write_route_change_failure(&mut stream, "vehicle cycle is unavailable")
        }
    }
    match response.recv_timeout(ROUTE_CHANGE_ACK_TIMEOUT) {
        Ok(Ok(())) => stream.write_all(route_change_ack(target, operation).as_bytes()),
        Ok(Err(error)) => write_route_change_failure(&mut stream, &error),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            write_route_change_failure(&mut stream, "route change cycle timed out")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            write_route_change_failure(&mut stream, "vehicle cycle is unavailable")
        }
    }
}

fn handle_hold_request(
    stream: &mut UnixStream,
    hold: &StickyOutputHold,
    health: &RuntimeHealth,
) -> io::Result<()> {
    if !health.is_healthy() {
        stream.write_all(HOLD_NOT_READY)?;
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "vehicle runtime is not ready for an output hold",
        ));
    }
    if !hold.request_and_wait(HOLD_ACK_TIMEOUT) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "zero actuator output was not applied before timeout",
        ));
    }
    stream.write_all(HOLD_ACK)
}

fn parse_route_change_request(request: &[u8]) -> Option<(VirtualEcuId, CandidateRouteOperation)> {
    let (target, operation) = if let Some(target) = request.strip_prefix(PROMOTION_REQUEST_PREFIX) {
        (target, CandidateRouteOperation::Promote)
    } else if let Some(target) = request.strip_prefix(b"SDVREVERT1 ") {
        (target, CandidateRouteOperation::ReturnToActive)
    } else if let Some(target) = request.strip_prefix(CANDIDATE_VERIFY_REQUEST_PREFIX) {
        (target, CandidateRouteOperation::VerifyCandidate)
    } else {
        return None;
    };
    let ecu = match target {
        b"engine\n" => VirtualEcuId::Engine,
        b"brake\n" => VirtualEcuId::Brake,
        b"steering\n" => VirtualEcuId::Steering,
        _ => return None,
    };
    Some((ecu, operation))
}

fn route_change_ack(target: VirtualEcuId, operation: CandidateRouteOperation) -> String {
    match operation {
        CandidateRouteOperation::Promote => format!("SDVPROMOTED {}\n", ecu_name(target)),
        CandidateRouteOperation::ReturnToActive => {
            format!("SDVREVERTED {}\n", ecu_name(target))
        }
        CandidateRouteOperation::VerifyCandidate => {
            format!("SDVVERIFIED {}\n", ecu_name(target))
        }
    }
}

fn ecu_name(target: VirtualEcuId) -> &'static str {
    match target {
        VirtualEcuId::Engine => "engine",
        VirtualEcuId::Brake => "brake",
        VirtualEcuId::Steering => "steering",
    }
}

fn write_route_change_failure(stream: &mut UnixStream, reason: &str) -> io::Result<()> {
    let sanitized = reason.replace(['\n', '\r'], " ");
    stream.write_all(format!("SDVROUTE_FAILED {sanitized}\n").as_bytes())?;
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "candidate route change was rejected",
    ))
}

fn peer_uid(fd: std::os::fd::RawFd) -> io::Result<u32> {
    let mut credentials = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `credentials` is a writable buffer of the size supplied to getsockopt.
    let result = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            credentials.as_mut_ptr().cast(),
            &mut length,
        )
    };
    if result != 0 || length as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: getsockopt succeeded and returned a complete `ucred` structure.
    Ok(unsafe { credentials.assume_init() }.uid)
}

impl HealthServer {
    fn bind(path: PathBuf, health: Arc<RuntimeHealth>) -> io::Result<Self> {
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
                            let status = if health.is_healthy() {
                                b"READY\n".as_slice()
                            } else {
                                b"NOT_READY\n".as_slice()
                            };
                            let _ = stream.write_all(status);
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

    fn shutdown(&mut self) {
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

struct HealthReportingPlatform<P> {
    platform: P,
    health: Arc<RuntimeHealth>,
    trial_mode: bool,
    output_hold: StickyOutputHold,
    greeting: Option<Greeting>,
    led: Option<BlinkingLed>,
}

impl<P: VehiclePlatform> VehiclePlatform for HealthReportingPlatform<P> {
    type Error = P::Error;

    fn sample(&mut self) -> Result<PlatformInputs, Self::Error> {
        match self.platform.sample() {
            Ok(inputs) => {
                self.health.record_sample(Some(&inputs));
                Ok(inputs)
            }
            Err(error) => {
                self.health.record_sample(None);
                Err(error)
            }
        }
    }

    fn apply(&mut self, actuation: VehicleActuation) -> Result<(), Self::Error> {
        let greeting_angle = self.greeting.as_mut().and_then(Greeting::next_angle);
        if self.greeting.as_ref().is_some_and(Greeting::is_done) {
            self.greeting = None;
        }
        if let Some(led) = &mut self.led {
            led.tick();
        }
        self.output_hold.apply(
            &mut self.platform,
            demo_actuation(
                actuation,
                self.trial_mode,
                greeting_angle,
                self.health.is_stationary(),
            ),
        )?;
        self.health.mark_cycle();
        Ok(())
    }

    fn stop(&mut self) -> Result<(), Self::Error> {
        self.platform.stop()
    }
}

/// The demo greeting may move only the steering, only while E-stop is clear and the car is
/// stationary, and it is the one exception to the trial-mode output suppression. Drive stays zero.
fn demo_actuation(
    actuation: VehicleActuation,
    trial_mode: bool,
    greeting_angle: Option<f32>,
    stationary: bool,
) -> VehicleActuation {
    match greeting_angle {
        Some(angle) if !actuation.safety.estop && stationary => VehicleActuation {
            command: ActuatorCmd {
                steer_angle_cmd: angle,
                ..ActuatorCmd::default()
            },
            safety: actuation.safety,
        },
        _ if trial_mode => trial_safe_actuation(actuation),
        _ => actuation,
    }
}

fn load_core_config(path: &std::path::Path) -> Result<sdv_core::config::Config, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("cannot read core config {}: {error}", path.display()))?;
    sdv_core::config::parse(&text).map_err(|errors| {
        let reasons: Vec<String> = errors
            .iter()
            .map(|error| format!("{}: {}", error.path, error.reason))
            .collect();
        format!(
            "invalid core config {}: {}",
            path.display(),
            reasons.join("; ")
        )
    })
}

/// Blinks a demo LED from the control cycle count. Failures are reported once and ignored.
struct BlinkingLed {
    led: sdv_picarx::linux_led::LinuxLed,
    half_period_cycles: u64,
    cycle: u64,
    warned: bool,
}

impl BlinkingLed {
    fn tick(&mut self) {
        let on = (self.cycle / self.half_period_cycles).is_multiple_of(2);
        self.cycle += 1;
        if let Err(error) = self.led.set(on) {
            if !self.warned {
                eprintln!("sdv-picarx: demo LED write failed (ignored): {error}");
                self.warned = true;
            }
        }
    }
}

fn trial_safe_actuation(actuation: VehicleActuation) -> VehicleActuation {
    VehicleActuation {
        command: ActuatorCmd::default(),
        safety: actuation.safety,
    }
}

fn trial_mode_from_env() -> Result<bool, String> {
    match env::var_os("SDV_TRIAL_SLOT") {
        None => Ok(false),
        Some(slot) if slot == "a" || slot == "b" => Ok(true),
        Some(_) => Err("SDV_TRIAL_SLOT must be `a` or `b`".into()),
    }
}

fn ecu_trial_hold_from_env() -> Result<bool, String> {
    match env::var_os("SDV_FOTA_PENDING_ECU_TRIAL") {
        None => Ok(false),
        Some(value) if value == "1" => Ok(true),
        Some(_) => Err("SDV_FOTA_PENDING_ECU_TRIAL must be `1` when set".into()),
    }
}

fn hold_listener_from_env() -> Result<Option<i32>, String> {
    let value = match env::var(HOLD_LISTENER_FD_ENV) {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(format!("cannot read {HOLD_LISTENER_FD_ENV}: {error}")),
    };
    parse_hold_listener_fd(value.as_deref())
}

fn parse_hold_listener_fd(value: Option<&str>) -> Result<Option<i32>, String> {
    match value {
        None => Ok(None),
        Some(value) => value
            .parse::<i32>()
            .ok()
            .filter(|fd| *fd >= 3)
            .map(Some)
            .ok_or_else(|| format!("{HOLD_LISTENER_FD_ENV} must identify an inherited descriptor")),
    }
}

impl From<VehicleConfig> for Calibration {
    fn from(config: VehicleConfig) -> Self {
        Self {
            max_drive_accel_mps2: config.max_drive_accel_mps2,
            max_steering_rad: config.max_steering_rad,
            max_steering_servo_degrees: config.max_steering_servo_degrees,
            steering_center_degrees: config.steering_center_degrees,
            steering_direction: config.steering_direction,
            max_forward_power: config.max_forward_power,
        }
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("sdv-picarx: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let trial_mode = trial_mode_from_env()?;
    let ecu_trial_hold = ecu_trial_hold_from_env()?;
    let hold_listener_fd = hold_listener_from_env()?;
    env::remove_var(HOLD_LISTENER_FD_ENV);
    env::remove_var("SDV_FOTA_HOLD_SOCKET");
    let config_path = config_path()?;
    let config_data = fs::read(&config_path)
        .map_err(|error| format!("cannot read {}: {error}", config_path.display()))?;
    let config: HostConfig = serde_json::from_slice(&config_data)
        .map_err(|error| format!("invalid configuration: {error}"))?;
    let (motor_calibration, vehicle_calibration) = config.calibrations().map_err(str::to_owned)?;
    let core_config = match &config.core_config {
        Some(path) => load_core_config(path)?,
        None => sdv_core::config::Config::default(),
    };
    let variant = Variant::from_build();
    let candidate_promotion_enabled = config.virtual_ecu_workers.as_ref().is_some_and(|workers| {
        workers.mode == VirtualEcuWorkerMode::External
            && workers.candidate_socket_directory.is_some()
    });
    let output_hold = StickyOutputHold::new(ecu_trial_hold);

    let shutdown = Arc::new(AtomicBool::new(false));
    flag::register(SIGINT, Arc::clone(&shutdown))
        .map_err(|error| format!("cannot register SIGINT handler: {error}"))?;
    flag::register(SIGTERM, Arc::clone(&shutdown))
        .map_err(|error| format!("cannot register SIGTERM handler: {error}"))?;

    let i2c = I2cTransport::open(&config.i2c_device, config.robot_hat_address)
        .map_err(|error| format!("cannot open Robot HAT I2C: {error}"))?;
    let directions = LinuxMotorDirections::open(
        &config.gpio_chip,
        config.left_direction_line,
        config.right_direction_line,
    )
    .map_err(|error| format!("cannot open motor direction GPIO lines: {error:?}"))?;
    let mut actuators = Actuators::initialize(i2c, directions, motor_calibration)
        .map_err(|error| format!("cannot initialize Robot HAT actuators: {error:?}"))?;

    let health = Arc::new(
        RuntimeHealth::new(
            Duration::from_millis(config.input_max_age_ms),
            config.trial_stationary_speed_tolerance_mps,
            config.trial_stationary_throttle_tolerance,
        )
        .with_never_ready(variant.health_never_ready()),
    );
    let led = match (config.led_line, variant.blink_period_ms()) {
        (Some(line), Some(period_ms)) => Some(BlinkingLed {
            led: sdv_picarx::linux_led::LinuxLed::open(&config.gpio_chip, line)
                .map_err(|error| format!("cannot open the demo LED line: {error:?}"))?,
            half_period_cycles: (u64::from(period_ms) / 2 / 10).max(1),
            cycle: 0,
            warned: false,
        }),
        _ => None,
    };
    let greeting = (variant.swings() > 0).then(|| {
        Greeting::new(
            variant.swings(),
            core_config.steering_params().max_steer_angle_rad,
        )
    });
    let mut health_server = HealthServer::bind(config.health_socket, Arc::clone(&health))
        .map_err(|error| format!("cannot bind vehicle health socket: {error}"))?;
    let (route_request_sender, route_request_receiver) = mpsc::sync_channel(1);
    let route_request_sender = candidate_promotion_enabled.then_some(route_request_sender);
    let mut hold_server = hold_listener_fd
        .map(|fd| {
            HoldControlServer::from_inherited_fd(
                fd,
                output_hold.clone(),
                Arc::clone(&health),
                route_request_sender.clone(),
            )
        })
        .transpose()
        .map_err(|error| format!("cannot accept inherited output hold socket: {error}"))?;

    let mut inputs = UnixDatagramInputSource::bind(
        &config.input_socket,
        Duration::from_millis(config.input_max_age_ms),
    )
    .map_err(|error| format!("cannot bind vehicle input socket: {error:?}"))?;
    while !shutdown.load(Ordering::Relaxed) {
        match inputs.sample() {
            Ok(_) => break,
            Err(InputError::NoInput) => thread::sleep(ECU_PERIOD),
            Err(error) => {
                let _ = actuators.stop_motors();
                return Err(format!("invalid vehicle input during startup: {error:?}"));
            }
        }
    }
    if shutdown.load(Ordering::Relaxed) {
        return actuators
            .stop_motors()
            .map_err(|error| format!("shutdown motor stop failed: {error:?}"));
    }

    let telemetry = config
        .telemetry_socket
        .as_ref()
        .map(TelemetrySender::new)
        .transpose()
        .map_err(|error| format!("cannot create the telemetry socket: {error}"))?;
    let platform = TelemetryPlatform::new(
        PiCarX::new(inputs, actuators, vehicle_calibration)
            .map_err(|error| format!("cannot initialize PiCar-X platform: {error}"))?,
        telemetry,
        TELEMETRY_EVERY_CYCLES,
    );
    let mut reporting_platform = HealthReportingPlatform {
        platform,
        health,
        trial_mode,
        output_hold: output_hold.clone(),
        greeting,
        led,
    };
    let result = match config.virtual_ecu_workers {
        Some(worker_config) => {
            let coordinator_result = match worker_config.mode {
                VirtualEcuWorkerMode::External => match worker_config.candidate_socket_directory {
                    Some(candidate_directory) => {
                        EcuProcessCoordinator::connect_external_with_candidates(
                            worker_config.socket_directory,
                            candidate_directory,
                        )
                    }
                    None => EcuProcessCoordinator::connect_external(worker_config.socket_directory),
                },
                VirtualEcuWorkerMode::Spawn => EcuProcessCoordinator::spawn(
                    worker_config
                        .binary
                        .expect("spawn binary validated before runtime"),
                    worker_config.socket_directory,
                ),
            };
            let coordinator = match coordinator_result {
                Ok(coordinator) => coordinator,
                Err(error) => {
                    let stop_error = reporting_platform.stop().err();
                    return Err(format!(
                        "cannot connect virtual ECU workers: {error}; motor stop result: {stop_error:?}"
                    ));
                }
            };
            let mut executor = EcuProcessVehicleExecutor::new(
                VehicleRuntime::new(core_config.clone()),
                reporting_platform,
                coordinator,
            );
            if candidate_promotion_enabled {
                executor = executor.with_route_control(output_hold.clone(), route_request_receiver);
            }
            runtime_host::run(&mut executor, &mut SystemClock::default(), || {
                shutdown.load(Ordering::Relaxed)
            })
            .map_err(|error| format!("vehicle worker runtime stopped: {error:?}"))
        }
        None => {
            let mut executor =
                VehicleExecutor::new(VehicleRuntime::new(core_config), reporting_platform);
            runtime_host::run(&mut executor, &mut SystemClock::default(), || {
                shutdown.load(Ordering::Relaxed)
            })
            .map_err(|error| format!("vehicle runtime stopped: {error:?}"))
        }
    };
    health_server.shutdown();
    if let Some(server) = &mut hold_server {
        server.shutdown();
    }
    result
}

fn config_path() -> Result<PathBuf, String> {
    let mut args = env::args_os();
    let program = args.next().unwrap_or_default();
    config_path_from_args(program, args, env::var_os("SDV_PICARX_CONFIG"))
}

fn config_path_from_args(
    program: std::ffi::OsString,
    mut args: impl Iterator<Item = std::ffi::OsString>,
    environment_path: Option<std::ffi::OsString>,
) -> Result<PathBuf, String> {
    match (args.next(), args.next(), args.next()) {
        (Some(flag), Some(path), None) if flag == "--config" => Ok(PathBuf::from(path)),
        (None, None, None) => environment_path
            .map(PathBuf::from)
            .ok_or_else(|| "set SDV_PICARX_CONFIG or pass --config <file.json>".into()),
        _ => Err(format!(
            "usage: {} --config <file.json>",
            PathBuf::from(program).display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdv_core::rte::{Safety, SystemState};
    use std::io::BufRead;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);

    const VALID_CONFIG: &str = include_str!("../config/pi5.disabled.example.json");

    #[derive(Default)]
    struct HoldTestPlatform {
        applied: Option<VehicleActuation>,
    }

    impl VehiclePlatform for HoldTestPlatform {
        type Error = std::convert::Infallible;

        fn sample(&mut self) -> Result<PlatformInputs, Self::Error> {
            Ok(PlatformInputs::default())
        }

        fn apply(&mut self, actuation: VehicleActuation) -> Result<(), Self::Error> {
            self.applied = Some(actuation);
            Ok(())
        }

        fn stop(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[test]
    fn telemetry_socket_is_optional_and_must_not_reuse_another_socket() {
        let config: HostConfig = serde_json::from_str(VALID_CONFIG).unwrap();
        assert!(
            config.telemetry_socket.is_none(),
            "existing configs keep working"
        );

        let with = |path: &str| -> HostConfig {
            let mut value: serde_json::Value = serde_json::from_str(VALID_CONFIG).unwrap();
            value["telemetry_socket"] = path.into();
            serde_json::from_value(value).unwrap()
        };
        let config = with("/run/sdv-twin/vehicle.sock");
        assert_eq!(
            config.telemetry_socket,
            Some(PathBuf::from("/run/sdv-twin/vehicle.sock"))
        );
        assert!(config.calibrations().is_ok());

        let input = config.input_socket.to_str().unwrap().to_owned();
        let health = config.health_socket.to_str().unwrap().to_owned();
        assert!(with(&input).calibrations().is_err());
        assert!(with(&health).calibrations().is_err());
    }

    #[test]
    fn accepts_named_disabled_commissioning_configuration() {
        let config: HostConfig = serde_json::from_str(VALID_CONFIG).unwrap();
        let (motor, vehicle) = config.calibrations().unwrap();
        assert_eq!(motor.maximum_duty, 0.0);
        assert_eq!(vehicle.max_forward_power, 0.0);

        let fota_config: HostConfig =
            serde_json::from_str(include_str!("../config/pi5.fota.disabled.example.json")).unwrap();
        assert!(fota_config.calibrations().is_ok());
        assert!(fota_config.virtual_ecu_workers.is_none());

        let worker_config: HostConfig = serde_json::from_str(include_str!(
            "../config/pi5.worker-processes.disabled.example.json"
        ))
        .unwrap();
        assert!(worker_config.calibrations().is_ok());
        assert!(worker_config
            .virtual_ecu_workers
            .as_ref()
            .is_some_and(|workers| {
                workers.mode == VirtualEcuWorkerMode::Spawn && workers.binary.is_some()
            }));
        let unsafe_worker_path =
            include_str!("../config/pi5.worker-processes.disabled.example.json")
                .replace("/usr/bin/sdv-picarx-ecu-worker", "../sdv-picarx-ecu-worker");
        let unsafe_worker_config: HostConfig = serde_json::from_str(&unsafe_worker_path).unwrap();
        assert!(unsafe_worker_config.calibrations().is_err());

        let external_config: HostConfig = serde_json::from_str(include_str!(
            "../config/pi5.external-workers.disabled.example.json"
        ))
        .unwrap();
        assert!(external_config.calibrations().is_ok());
        assert!(external_config
            .virtual_ecu_workers
            .as_ref()
            .is_some_and(|workers| {
                workers.mode == VirtualEcuWorkerMode::External
                    && workers.binary.is_none()
                    && workers.candidate_socket_directory
                        == Some(PathBuf::from("/run/sdv-picarx/candidates"))
            }));

        let implicit_spawn_without_binary =
            include_str!("../config/pi5.external-workers.disabled.example.json")
                .replace("\"mode\": \"external\",", "");
        let implicit_spawn_config: HostConfig =
            serde_json::from_str(&implicit_spawn_without_binary).unwrap();
        assert!(implicit_spawn_config.calibrations().is_err());

        let candidate_spawn_config = include_str!("../config/pi5.worker-processes.disabled.example.json")
            .replace(
                "\"socket_directory\": \"/run/sdv-picarx/workers\"",
                "\"socket_directory\": \"/run/sdv-picarx/workers\", \"candidate_socket_directory\": \"/run/sdv-picarx/candidates\"",
            );
        let invalid_candidate_spawn: HostConfig =
            serde_json::from_str(&candidate_spawn_config).unwrap();
        assert!(invalid_candidate_spawn.calibrations().is_err());

        let legacy_spawn_config: HostConfig = serde_json::from_str(include_str!(
            "../config/pi5.worker-processes.disabled.example.json"
        ))
        .unwrap();
        assert!(legacy_spawn_config.calibrations().is_ok());

        let invalid_external_with_binary =
            include_str!("../config/pi5.worker-processes.disabled.example.json").replace(
                "\"virtual_ecu_workers\": {",
                r#""virtual_ecu_workers": { "mode": "external","#,
            );
        let invalid_external_config: HostConfig =
            serde_json::from_str(&invalid_external_with_binary).unwrap();
        assert!(invalid_external_config.calibrations().is_err());
    }

    #[test]
    fn rejects_unknown_settings_and_duplicate_direction_lines() {
        let unknown = VALID_CONFIG.replace("\"robot_hat_address\": 20,", "\"arg2\": 20,");
        assert!(serde_json::from_str::<HostConfig>(&unknown).is_err());

        let duplicate = VALID_CONFIG.replace(
            "\"right_direction_line\": 24",
            "\"right_direction_line\": 23",
        );
        let config: HostConfig = serde_json::from_str(&duplicate).unwrap();
        assert!(config.calibrations().is_err());

        let invalid_stationary_limit = VALID_CONFIG.replace(
            "\"trial_stationary_speed_tolerance_mps\": 0.02",
            "\"trial_stationary_speed_tolerance_mps\": -0.02",
        );
        let config: HostConfig = serde_json::from_str(&invalid_stationary_limit).unwrap();
        assert!(config.calibrations().is_err());
    }

    #[test]
    fn fota_environment_supplies_config_when_image_has_no_arguments() {
        let path = config_path_from_args(
            "sdv-picarx".into(),
            std::iter::empty(),
            Some("/etc/sdv-picarx/vehicle.json".into()),
        )
        .unwrap();
        assert_eq!(path, PathBuf::from("/etc/sdv-picarx/vehicle.json"));
    }

    #[test]
    fn inherited_hold_descriptor_requires_a_valid_nonstandard_fd() {
        assert_eq!(parse_hold_listener_fd(None).unwrap(), None);
        assert_eq!(parse_hold_listener_fd(Some("32")).unwrap(), Some(32));
        assert!(parse_hold_listener_fd(Some("0")).is_err());
        assert!(parse_hold_listener_fd(Some("3x")).is_err());
    }

    #[test]
    fn inherited_hold_server_takes_ownership_of_only_a_listening_stream_socket() {
        let path = std::env::temp_dir().join(format!(
            "sdv-picarx-inherited-hold-{}-{}.sock",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let fd = listener.as_raw_fd();
        std::mem::forget(listener);
        let health = Arc::new(RuntimeHealth::new(Duration::from_secs(1), 0.02, 0.0));
        let mut server = HoldControlServer::from_inherited_fd(
            fd,
            StickyOutputHold::new(false),
            health.clone(),
            None,
        )
        .unwrap();
        // SAFETY: `fd` remains owned by the inherited-listener server thread.
        let descriptor_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_ne!(descriptor_flags & libc::FD_CLOEXEC, 0);
        server.shutdown();
        assert!(
            path.exists(),
            "the app must not unlink the root-owned socket path"
        );
        fs::remove_file(path).unwrap();

        let (stream, _peer) = UnixStream::pair().unwrap();
        let error = HoldControlServer::from_inherited_fd(
            stream.as_raw_fd(),
            StickyOutputHold::new(false),
            health,
            None,
        )
        .err()
        .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn health_socket_requires_a_recent_successful_control_cycle() {
        let path = std::env::temp_dir().join(format!(
            "sdv-picarx-health-{}-{}.sock",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        ));
        let health = Arc::new(RuntimeHealth::new(Duration::from_secs(1), 0.02, 0.0));
        let mut server = HealthServer::bind(path.clone(), Arc::clone(&health)).unwrap();

        let mut response = String::new();
        let mut stream = std::io::BufReader::new(UnixStream::connect(&path).unwrap());
        stream.read_line(&mut response).unwrap();
        assert_eq!(response, "NOT_READY\n");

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
        assert_eq!(response, "NOT_READY\n");

        health.record_sample(Some(&PlatformInputs::default()));

        server.shutdown();
        assert!(!path.exists());
    }

    #[test]
    fn health_expires_when_control_cycles_stop() {
        let health = RuntimeHealth::new(Duration::from_nanos(1), 0.02, 0.0);
        health.record_sample(Some(&PlatformInputs::default()));
        health.mark_cycle();
        thread::sleep(Duration::from_millis(2));
        assert!(!health.is_healthy());
    }

    #[test]
    fn health_rejects_nonzero_throttle_even_when_estimated_speed_is_zero() {
        let health = RuntimeHealth::new(Duration::from_secs(1), 0.02, 0.0);
        health.record_sample(Some(&PlatformInputs {
            driver: sdv_core::rte::DriverInput {
                throttle: 0.1,
                ..Default::default()
            },
            ..Default::default()
        }));
        health.mark_cycle();
        assert!(!health.is_healthy());
    }

    fn ready_runtime_health() -> RuntimeHealth {
        let health = RuntimeHealth::new(Duration::from_secs(1), 0.02, 0.0);
        health.record_sample(Some(&PlatformInputs::default()));
        health.mark_cycle();
        health
    }

    #[test]
    fn root_hold_request_before_runtime_ready_returns_not_ready_without_latching() {
        let hold = StickyOutputHold::new(false);
        let server_hold = hold.clone();
        let health = Arc::new(RuntimeHealth::new(Duration::from_secs(1), 0.02, 0.0));
        let thread_health = Arc::clone(&health);
        let (mut client, server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            handle_hold_client_with_uid(server, 0, &server_hold, &thread_health)
        });
        client.write_all(HOLD_REQUEST).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();

        let mut response = String::new();
        std::io::BufReader::new(client)
            .read_line(&mut response)
            .unwrap();
        assert_eq!(response.as_bytes(), HOLD_NOT_READY);
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(!hold.is_held());
    }

    #[test]
    fn root_hold_control_ack_waits_for_successful_zero_apply() {
        let hold = StickyOutputHold::new(false);
        let server_hold = hold.clone();
        let health = Arc::new(ready_runtime_health());
        let thread_health = Arc::clone(&health);
        let (mut client, server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            handle_hold_client_with_uid(server, 0, &server_hold, &thread_health).unwrap();
        });
        client.write_all(HOLD_REQUEST).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let mut ack = [0u8; HOLD_ACK.len()];
        assert!(client.read_exact(&mut ack).is_err());
        assert!(hold.is_held());

        let mut platform = HoldTestPlatform::default();
        hold.apply(
            &mut platform,
            VehicleActuation {
                command: ActuatorCmd {
                    drive_accel_cmd: 1.0,
                    brake_decel_cmd: 0.0,
                    steer_angle_cmd: 0.2,
                },
                safety: Safety {
                    estop: false,
                    system_state: SystemState::Normal,
                },
            },
        )
        .unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        client.read_exact(&mut ack).unwrap();
        assert_eq!(&ack, HOLD_ACK);
        assert_eq!(platform.applied.unwrap().command, ActuatorCmd::default());
        worker.join().unwrap();
    }

    #[test]
    fn root_promotion_request_waits_for_cycle_ack_after_latching_hold() {
        let hold = StickyOutputHold::new(false);
        let server_hold = hold.clone();
        let health = Arc::new(ready_runtime_health());
        let thread_health = Arc::clone(&health);
        let (route_sender, route_receiver) = mpsc::sync_channel(1);
        let (mut client, server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            handle_control_client_with_uid(
                server,
                0,
                &server_hold,
                &thread_health,
                Some(&route_sender),
            )
        });
        client.write_all(b"SDVPROMOTE1 engine\n").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        while !hold.is_held() {
            thread::sleep(Duration::from_millis(1));
        }
        let mut platform = HoldTestPlatform::default();
        hold.apply(&mut platform, VehicleActuation::default())
            .unwrap();
        let promotion = route_receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(promotion.ecu, VirtualEcuId::Engine);
        assert_eq!(promotion.operation, CandidateRouteOperation::Promote);
        assert!(promotion.deadline > Instant::now());
        assert!(hold.has_zero_apply_acknowledgement());
        assert_eq!(platform.applied.unwrap().command, ActuatorCmd::default());
        promotion.completion.send(Ok(())).unwrap();

        let mut response = String::new();
        std::io::BufReader::new(client)
            .read_line(&mut response)
            .unwrap();
        assert_eq!(response, "SDVPROMOTED engine\n");
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn promotion_control_is_unavailable_without_external_candidate_routing() {
        let hold = StickyOutputHold::new(false);
        let health = ready_runtime_health();
        let (mut client, server) = UnixStream::pair().unwrap();
        let server_hold = hold.clone();
        let worker = thread::spawn(move || {
            handle_control_client_with_uid(server, 0, &server_hold, &health, None)
        });
        client.write_all(b"SDVPROMOTE1 engine\n").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = String::new();
        std::io::BufReader::new(client)
            .read_line(&mut response)
            .unwrap();
        assert_eq!(
            response,
            "SDVROUTE_FAILED external candidate routing is unavailable\n"
        );
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(!hold.is_held());
    }

    #[test]
    fn promotion_protocol_accepts_only_named_ecu_targets() {
        assert_eq!(
            parse_route_change_request(b"SDVPROMOTE1 engine\n"),
            Some((VirtualEcuId::Engine, CandidateRouteOperation::Promote))
        );
        assert_eq!(
            parse_route_change_request(b"SDVPROMOTE1 steering\n"),
            Some((VirtualEcuId::Steering, CandidateRouteOperation::Promote))
        );
        assert_eq!(
            parse_route_change_request(b"SDVREVERT1 brake\n"),
            Some((VirtualEcuId::Brake, CandidateRouteOperation::ReturnToActive))
        );
        assert_eq!(
            parse_route_change_request(b"SDVVERIFY1 steering\n"),
            Some((
                VirtualEcuId::Steering,
                CandidateRouteOperation::VerifyCandidate
            ))
        );
        assert_eq!(parse_route_change_request(b"SDVPROMOTE1 vehicle\n"), None);
        assert_eq!(parse_route_change_request(b"SDVREVERT1 vehicle\n"), None);
        assert_eq!(
            parse_route_change_request(b"SDVPROMOTE1 engine extra\n"),
            None
        );
        assert_eq!(
            parse_route_change_request(b"SDVREVERT1 brake extra\n"),
            None
        );
    }

    #[test]
    fn root_route_reversion_latches_hold_before_waiting_for_active_cycle_ack() {
        let hold = StickyOutputHold::new(false);
        let server_hold = hold.clone();
        let health = Arc::new(ready_runtime_health());
        let thread_health = Arc::clone(&health);
        let (route_sender, route_receiver) = mpsc::sync_channel(1);
        let (mut client, server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            handle_control_client_with_uid(
                server,
                0,
                &server_hold,
                &thread_health,
                Some(&route_sender),
            )
        });
        client.write_all(b"SDVREVERT1 engine\n").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        while !hold.is_held() {
            thread::sleep(Duration::from_millis(1));
        }
        let mut platform = HoldTestPlatform::default();
        hold.apply(&mut platform, VehicleActuation::default())
            .unwrap();
        let reversion = route_receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(reversion.ecu, VirtualEcuId::Engine);
        assert_eq!(reversion.operation, CandidateRouteOperation::ReturnToActive);
        assert!(reversion.deadline > Instant::now());
        assert!(hold.has_zero_apply_acknowledgement());
        reversion.completion.send(Ok(())).unwrap();

        let mut response = String::new();
        std::io::BufReader::new(client)
            .read_line(&mut response)
            .unwrap();
        assert_eq!(response, "SDVREVERTED engine\n");
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn root_candidate_verification_latches_hold_and_waits_for_candidate_cycle_ack() {
        let hold = StickyOutputHold::new(false);
        let server_hold = hold.clone();
        let health = Arc::new(ready_runtime_health());
        let thread_health = Arc::clone(&health);
        let (route_sender, route_receiver) = mpsc::sync_channel(1);
        let (mut client, server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            handle_control_client_with_uid(
                server,
                0,
                &server_hold,
                &thread_health,
                Some(&route_sender),
            )
        });
        client.write_all(b"SDVVERIFY1 engine\n").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        while !hold.is_held() {
            thread::sleep(Duration::from_millis(1));
        }
        let mut platform = HoldTestPlatform::default();
        hold.apply(&mut platform, VehicleActuation::default())
            .unwrap();
        let verification = route_receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(verification.ecu, VirtualEcuId::Engine);
        assert_eq!(
            verification.operation,
            CandidateRouteOperation::VerifyCandidate
        );
        verification.completion.send(Ok(())).unwrap();

        let mut response = String::new();
        std::io::BufReader::new(client)
            .read_line(&mut response)
            .unwrap();
        assert_eq!(response, "SDVVERIFIED engine\n");
        assert!(hold.is_held());
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn rejected_route_reversion_still_leaves_a_confirmed_output_hold() {
        let hold = StickyOutputHold::new(false);
        let server_hold = hold.clone();
        let health = Arc::new(RuntimeHealth::new(Duration::from_millis(10), 0.02, 0.02));
        let thread_health = Arc::clone(&health);
        let (route_sender, _route_receiver) = mpsc::sync_channel(1);
        let (mut client, server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            handle_control_client_with_uid(
                server,
                0,
                &server_hold,
                &thread_health,
                Some(&route_sender),
            )
        });
        client.write_all(b"SDVREVERT1 engine\n").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        while !hold.is_held() {
            thread::sleep(Duration::from_millis(1));
        }
        let mut platform = HoldTestPlatform::default();
        hold.apply(&mut platform, VehicleActuation::default())
            .unwrap();

        let mut response = String::new();
        std::io::BufReader::new(client)
            .read_line(&mut response)
            .unwrap();
        assert_eq!(response.as_bytes(), HOLD_NOT_READY);
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(hold.is_held());
        assert!(hold.has_zero_apply_acknowledgement());
        assert_eq!(platform.applied.unwrap().command, ActuatorCmd::default());
    }

    #[test]
    fn unavailable_route_reversion_still_latches_the_output_hold() {
        let hold = StickyOutputHold::new(false);
        let health = ready_runtime_health();
        let server_hold = hold.clone();
        let (mut client, server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            handle_control_client_with_uid(server, 0, &server_hold, &health, None)
        });
        client.write_all(b"SDVREVERT1 engine\n").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        while !hold.is_held() {
            thread::sleep(Duration::from_millis(1));
        }
        let mut platform = HoldTestPlatform::default();
        hold.apply(&mut platform, VehicleActuation::default())
            .unwrap();

        let mut response = String::new();
        std::io::BufReader::new(client)
            .read_line(&mut response)
            .unwrap();
        assert_eq!(
            response,
            "SDVROUTE_FAILED external candidate routing is unavailable\n"
        );
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(hold.has_zero_apply_acknowledgement());
        assert_eq!(platform.applied.unwrap().command, ActuatorCmd::default());
    }

    #[test]
    fn unauthorized_hold_request_does_not_latch_and_malformed_root_request_does() {
        let hold = StickyOutputHold::new(false);
        let health = ready_runtime_health();
        let (client, server) = UnixStream::pair().unwrap();
        assert_eq!(
            handle_hold_client_with_uid(server, 1000, &hold, &health)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        drop(client);
        assert!(!hold.is_held());

        let (mut client, server) = UnixStream::pair().unwrap();
        let handler_hold = hold.clone();
        let worker =
            thread::spawn(move || handle_hold_client_with_uid(server, 0, &handler_hold, &health));
        client.write_all(b"UNKNOWN!!").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(hold.is_held());
    }

    #[test]
    fn trial_actuation_suppresses_commands_and_preserves_safety_state() {
        let actuation = VehicleActuation {
            command: ActuatorCmd {
                drive_accel_cmd: 1.0,
                brake_decel_cmd: 0.5,
                steer_angle_cmd: 0.25,
            },
            safety: sdv_core::rte::Safety {
                estop: true,
                ..Default::default()
            },
        };

        let safe = trial_safe_actuation(actuation);

        assert_eq!(safe.command, ActuatorCmd::default());
        assert_eq!(safe.safety, actuation.safety);
    }

    #[test]
    fn greeting_overrides_steering_even_in_trial_but_never_drive() {
        let actuation = VehicleActuation {
            command: ActuatorCmd {
                drive_accel_cmd: 1.0,
                brake_decel_cmd: 0.0,
                steer_angle_cmd: -0.1,
            },
            safety: sdv_core::rte::Safety::default(),
        };
        let greeted = demo_actuation(actuation, true, Some(0.3), true);
        assert_eq!(greeted.command.steer_angle_cmd, 0.3);
        assert_eq!(greeted.command.drive_accel_cmd, 0.0);
        assert_eq!(greeted.command.brake_decel_cmd, 0.0);
        assert_eq!(
            demo_actuation(actuation, true, None, true).command,
            ActuatorCmd::default()
        );
        assert_eq!(
            demo_actuation(actuation, false, None, true).command,
            actuation.command
        );
    }

    #[test]
    fn greeting_is_suppressed_by_estop_or_motion() {
        let estop = VehicleActuation {
            command: ActuatorCmd::default(),
            safety: sdv_core::rte::Safety {
                estop: true,
                ..Default::default()
            },
        };
        assert_eq!(
            demo_actuation(estop, true, Some(0.3), true).command,
            ActuatorCmd::default()
        );
        let normal = VehicleActuation {
            command: ActuatorCmd {
                drive_accel_cmd: 0.5,
                brake_decel_cmd: 0.0,
                steer_angle_cmd: 0.1,
            },
            safety: sdv_core::rte::Safety::default(),
        };
        assert_eq!(
            demo_actuation(normal, false, Some(0.3), false).command,
            normal.command
        );
    }

    #[test]
    fn broken_variant_is_never_healthy() {
        let health = RuntimeHealth::new(Duration::from_secs(1), 0.02, 0.0).with_never_ready(true);
        health.record_sample(Some(&PlatformInputs::default()));
        health.mark_cycle();
        assert!(!health.is_healthy());
        let normal = RuntimeHealth::new(Duration::from_secs(1), 0.02, 0.0);
        normal.record_sample(Some(&PlatformInputs::default()));
        normal.mark_cycle();
        assert!(normal.is_healthy());
    }

    #[test]
    fn core_config_is_validated_before_start() {
        let dir = std::env::temp_dir().join(format!(
            "sdv-picarx-core-config-{}-{}",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("bad.json");
        fs::write(
            &bad,
            r#"{"schema":1,"steering":{"max_steer_angle_rad":5.0}}"#,
        )
        .unwrap();
        assert!(load_core_config(&bad).is_err());
        let good = dir.join("good.json");
        fs::write(
            &good,
            r#"{"schema":1,"steering":{"max_steer_angle_rad":0.3}}"#,
        )
        .unwrap();
        let config = load_core_config(&good).unwrap();
        assert_eq!(config.steering_params().max_steer_angle_rad, 0.3);
        assert!(load_core_config(&dir.join("missing.json")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
