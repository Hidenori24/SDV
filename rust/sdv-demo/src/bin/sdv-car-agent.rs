//! Car agent for the live FOTA demo (runs on the Pi as root).
//!
//! - Connects to the update server's WebSocket (`ws://<pc>:8090/`) and reconnects every second.
//! - Every command must carry a valid MAC and a newer counter (`sdv_demo::protocol::open`).
//! - Sends the vehicle host an input datagram every 20 ms: the driver's latest command for 0.3 s,
//!   otherwise "stop". While an update runs, driver commands are ignored.
//! - Runs FW updates (`sdv-fota install`, launcher restart, watch the trial) and Config updates.
//!
//!     sdv-car-agent --config /etc/sdv-demo/agent.json

use std::fs;
use std::io::{self, ErrorKind, Read};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use sdv_demo::agent::{self, InputSender, System, UpdateSettings};
use sdv_demo::protocol::{self, CarCommand, CarEvent, Diagnostics, Envelope, KeyFingerprints};
use sdv_demo::relay::{input_packet, monotonic_ns, DriveRelay};
use sdv_picarx::linux_ultrasonic::LinuxUltrasonic;
use serde::Deserialize;
use tungstenite::{Message, WebSocket};

const DEADMAN: Duration = Duration::from_millis(300);
const INPUT_PERIOD: Duration = Duration::from_millis(20);
const STATUS_PERIOD: Duration = Duration::from_millis(500);
const FOTA_STATUS_PERIOD: Duration = Duration::from_secs(5);
const DIAGNOSTICS_PERIOD: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentConfig {
    server_ws: String,
    mac_key_file: PathBuf,
    input_socket: PathBuf,
    fota_program: String,
    fota_state_root: PathBuf,
    launcher_service: String,
    health_program: String,
    health_socket: PathBuf,
    core_config: PathBuf,
    config_public_key_hex: String,
    max_speed_mps: f32,
    config_schema: u32,
    signal_if_version: u32,
    /// The vehicle host's configuration, which holds the drive power limit.
    #[serde(default = "default_vehicle_config")]
    vehicle_config: PathBuf,
    /// The highest drive power limit the screen may set (ADR-0006). Without it, the screen cannot
    /// raise the limit above 0.3.
    #[serde(default = "default_power_ceiling")]
    max_forward_power_ceiling: f32,
    /// The calibration file the provisioning read (`~/picarx-calib.json`). A calibration set from
    /// the screen is written back to it, so provisioning again keeps it (#235).
    #[serde(default)]
    calibration_file: Option<PathBuf>,
    /// The front ultrasonic sensor (#161). Without it, the speed is predicted from the commands only.
    #[serde(default)]
    ultrasonic: Option<UltrasonicConfig>,
    /// sdv-fota's trust store, read only to show its keys' fingerprints on the screen (#232).
    #[serde(default = "default_trusted_keys")]
    fota_trusted_keys: PathBuf,
}

fn default_trusted_keys() -> PathBuf {
    PathBuf::from("/etc/sdv-fota/trusted-keys")
}

#[derive(Deserialize)]
struct UltrasonicConfig {
    #[serde(default = "default_gpio_chip")]
    gpio_chip: PathBuf,
    trigger_line: u32,
    echo_line: u32,
}

fn default_gpio_chip() -> PathBuf {
    PathBuf::from("/dev/gpiochip0")
}

/// Readings per second from the ultrasonic sensor.
const ULTRASONIC_PERIOD: Duration = Duration::from_millis(66);

fn default_vehicle_config() -> PathBuf {
    PathBuf::from("/etc/sdv-picarx/vehicle.json")
}

fn default_power_ceiling() -> f32 {
    0.3
}

struct Shared {
    relay: DriveRelay,
    updating: bool,
    active_version: String,
    trial_version: Option<String>,
    config_generation: u32,
    max_forward_power: Option<f32>,
    max_forward_power_ceiling: f32,
    calibration: Option<serde_json::Value>,
    /// Fingerprints of the keys this agent uses, for the screen (#232). Read once at start:
    /// fota_provision.sh restarts the agent when it changes them.
    keys: KeyFingerprints,
    /// The latest look at the services under the agent (#233), refreshed by its own thread.
    diagnostics: Option<Diagnostics>,
}

struct RealSystem;

impl System for RealSystem {
    fn run(&mut self, program: &str, args: &[String]) -> io::Result<(i32, String)> {
        let output = Command::new(program).args(args).output()?;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Ok((output.status.code().unwrap_or(-1), text))
    }
    fn fetch(&mut self, url: &str, dest: &Path) -> io::Result<()> {
        let status = Command::new("curl")
            .args(["-fsS", "--max-time", "30", "-o"])
            .arg(dest)
            .arg(url)
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("curl failed: {status}")))
        }
    }
    fn read(&mut self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }
    /// Replace the file in one rename. The new file keeps the old one's owner and mode: the agent
    /// runs as root, and the calibration file in the user's home must stay the user's.
    fn write(&mut self, path: &Path, text: &str) -> io::Result<()> {
        use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
        let tmp = PathBuf::from(format!("{}.tmp", path.display()));
        std::fs::write(&tmp, text)?;
        if let Ok(old) = std::fs::metadata(path) {
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(old.mode() & 0o7777))?;
            chown(&tmp, Some(old.uid()), Some(old.gid()))?;
        }
        std::fs::rename(tmp, path)
    }
    fn sleep(&mut self, duration: Duration) {
        thread::sleep(duration);
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("sdv-car-agent: {error}");
        std::process::exit(1);
    }
}

fn config_path() -> Result<PathBuf, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [flag, path] if flag == "--config" => Ok(PathBuf::from(path)),
        _ => Err("usage: sdv-car-agent --config <agent.json>".into()),
    }
}

fn read_key(path: &Path) -> Result<Vec<u8>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let key = protocol::from_hex(text.trim()).ok_or("the MAC key file must hold hex")?;
    if key.len() < 16 {
        return Err("the MAC key must be at least 16 bytes".into());
    }
    Ok(key)
}

fn run() -> Result<(), String> {
    let path = config_path()?;
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut config: AgentConfig =
        serde_json::from_str(&text).map_err(|e| format!("invalid config: {e}"))?;
    let key = read_key(&config.mac_key_file)?;
    let public_key: [u8; 32] = protocol::from_hex(&config.config_public_key_hex)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or("config_public_key_hex must be 32 bytes of hex")?;
    let settings = Arc::new(UpdateSettings {
        fota_program: config.fota_program.clone(),
        fota_state_root: config.fota_state_root.clone(),
        launcher_service: config.launcher_service.clone(),
        health_program: config.health_program.clone(),
        health_socket: config.health_socket.clone(),
        core_config: config.core_config.clone(),
        config_public_key: public_key,
        config_schema: config.config_schema,
        signal_if_version: config.signal_if_version,
        download_path: config.fota_state_root.join("incoming.sdvf"),
        trial_timeout: Duration::from_secs(30),
        config_health_timeout: Duration::from_secs(5),
        vehicle_config: config.vehicle_config.clone(),
        max_forward_power_ceiling: config.max_forward_power_ceiling,
        calibration_file: config.calibration_file.clone(),
    });
    let (active, trial) = agent::fota_status(&mut RealSystem, &settings);
    let shared = Arc::new(Mutex::new(Shared {
        relay: DriveRelay::new(DEADMAN, config.max_speed_mps),
        updating: false,
        active_version: active.unwrap_or_else(|| "unknown".into()),
        trial_version: trial,
        config_generation: 0,
        max_forward_power: agent::read_drive_power(&mut RealSystem, &settings),
        max_forward_power_ceiling: settings.max_forward_power_ceiling,
        calibration: agent::read_calibration(&mut RealSystem, &settings),
        keys: KeyFingerprints {
            mac: protocol::fingerprint(&key),
            config_public: protocol::fingerprint(&public_key),
            // Unreadable (not provisioned yet): shown as no trusted key.
            fota_trusted: std::fs::read_to_string(&config.fota_trusted_keys)
                .map(|text| protocol::trusted_key_fingerprints(&text))
                .unwrap_or_default(),
        },
        diagnostics: None,
    }));
    spawn_input_loop(Arc::clone(&shared), &config.input_socket)?;
    spawn_diagnostics_loop(Arc::clone(&shared), Arc::clone(&settings));
    match config.ultrasonic.take() {
        Some(ultrasonic) => spawn_ultrasonic_loop(Arc::clone(&shared), ultrasonic),
        None => eprintln!("sdv-car-agent: no ultrasonic sensor configured; the speed is predicted from the commands only"),
    }
    let (events_tx, events_rx) = mpsc::channel::<CarEvent>();
    loop {
        match connect(&config.server_ws) {
            Ok(mut socket) => {
                eprintln!("sdv-car-agent: connected to {}", config.server_ws);
                serve(
                    &mut socket,
                    &key,
                    &shared,
                    &settings,
                    &events_tx,
                    &events_rx,
                );
                eprintln!("sdv-car-agent: disconnected; the car keeps sending \"stop\"");
            }
            Err(error) => eprintln!(
                "sdv-car-agent: cannot connect to {}: {error}",
                config.server_ws
            ),
        }
        if let Ok(mut state) = shared.lock() {
            state.relay.release();
        }
        thread::sleep(Duration::from_secs(1));
    }
}

fn spawn_input_loop(shared: Arc<Mutex<Shared>>, input_socket: &Path) -> Result<(), String> {
    let mut sender = InputSender::new(input_socket)
        .map_err(|e| format!("cannot create a datagram socket: {e}"))?;
    thread::spawn(move || {
        let mut sequence = 0u64;
        let mut next = Instant::now();
        loop {
            let now = Instant::now();
            let packet = {
                let mut state = shared.lock().expect("state lock");
                if state.updating {
                    state.relay.release();
                }
                let frame = state.relay.frame(now);
                sequence += 1;
                input_packet(sequence, monotonic_ns(), frame, state.relay.speed())
            };
            sender.send(&packet);
            next += INPUT_PERIOD;
            let wait = next.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                next = Instant::now();
            }
            thread::sleep(wait);
        }
    });
    Ok(())
}

fn connect(url: &str) -> Result<WebSocket<TcpStream>, String> {
    let address = url
        .strip_prefix("ws://")
        .ok_or("server_ws must start with ws://")?
        .split('/')
        .next()
        .unwrap_or_default()
        .to_owned();
    let stream = TcpStream::connect(&address).map_err(|e| e.to_string())?;
    stream.set_nodelay(true).ok();
    let (mut socket, _) = tungstenite::client(url, stream).map_err(|e| e.to_string())?;
    socket
        .send(Message::text(r#"{"role":"car"}"#))
        .map_err(|e| e.to_string())?;
    socket
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(50)))
        .map_err(|e| e.to_string())?;
    Ok(socket)
}

fn status_event(state: &Shared) -> CarEvent {
    CarEvent::Status {
        active_version: state.active_version.clone(),
        trial_version: state.trial_version.clone(),
        driving: state.relay.is_driving(),
        speed_estimate: state.relay.speed(),
        estop: state.relay.estop(),
        config_generation: state.config_generation,
        updating: state.updating,
        max_forward_power: state.max_forward_power,
        max_forward_power_ceiling: Some(state.max_forward_power_ceiling),
        speed_source: Some(state.relay.speed_estimate().source.name().into()),
        range_m: state.relay.speed_estimate().range_m,
        gear: Some(state.relay.requested_gear()),
        gear_engaged: Some(state.relay.engaged_gear()),
        calibration: state.calibration.clone(),
        keys: Some(state.keys.clone()),
        diagnostics: state.diagnostics.clone(),
    }
}

/// Look at the launcher and the vehicle host every few seconds (#233), off the connection's thread:
/// journalctl and the health check can take a moment, and driving must not wait for them.
fn spawn_diagnostics_loop(shared: Arc<Mutex<Shared>>, settings: Arc<UpdateSettings>) {
    thread::spawn(move || loop {
        let found = agent::diagnostics(&mut RealSystem, &settings);
        match shared.lock() {
            Ok(mut state) => state.diagnostics = Some(found),
            Err(_) => return,
        }
        thread::sleep(DIAGNOSTICS_PERIOD);
    });
}

/// Read the front ultrasonic sensor and hand every reading to the relay. A sensor that cannot be
/// opened or does not answer only leaves the speed predicted; it never stops the agent.
fn spawn_ultrasonic_loop(shared: Arc<Mutex<Shared>>, config: UltrasonicConfig) {
    thread::spawn(move || {
        let mut sensor = match LinuxUltrasonic::open(
            &config.gpio_chip,
            config.trigger_line,
            config.echo_line,
        ) {
            Ok(sensor) => sensor,
            Err(error) => {
                eprintln!(
                    "sdv-car-agent: cannot open the ultrasonic sensor on {} lines {}/{}: {error:?}; the speed stays predicted",
                    config.gpio_chip.display(),
                    config.trigger_line,
                    config.echo_line
                );
                return;
            }
        };
        let mut failing = false;
        loop {
            let started = Instant::now();
            match sensor.measure() {
                Ok(Some(sample)) => {
                    failing = false;
                    if let Ok(mut state) = shared.lock() {
                        state.relay.add_range(sample);
                    }
                }
                Ok(None) => failing = false, // nothing in range ahead
                Err(error) => {
                    if !failing {
                        eprintln!("sdv-car-agent: ultrasonic: {error:?} (the speed is predicted while this lasts)");
                        failing = true;
                    }
                }
            }
            thread::sleep(ULTRASONIC_PERIOD.saturating_sub(started.elapsed()));
        }
    });
}

fn random_nonce() -> io::Result<[u8; protocol::NONCE_LEN]> {
    let mut nonce = [0u8; protocol::NONCE_LEN];
    fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    Ok(nonce)
}

fn send_event(socket: &mut WebSocket<TcpStream>, event: &CarEvent) -> bool {
    let text = serde_json::to_string(event).expect("events always serialize");
    socket.send(Message::text(text)).is_ok()
}

#[allow(clippy::too_many_arguments)]
fn serve(
    socket: &mut WebSocket<TcpStream>,
    mac_key: &[u8],
    shared: &Arc<Mutex<Shared>>,
    settings: &Arc<UpdateSettings>,
    events_tx: &Sender<CarEvent>,
    events_rx: &Receiver<CarEvent>,
) {
    // A fresh key for this connection (#223): commands recorded on an earlier connection, before
    // this agent or the server restarted, fail the MAC instead of passing a reset counter.
    let nonce = match random_nonce() {
        Ok(nonce) => nonce,
        Err(error) => {
            eprintln!("sdv-car-agent: no random nonce: {error}");
            return;
        }
    };
    let session = protocol::session_key(mac_key, &nonce);
    let mut last_counter = 0u64;
    if !send_event(
        socket,
        &CarEvent::Session {
            nonce: protocol::to_hex(&nonce),
        },
    ) {
        return;
    }
    let mut last_status = Instant::now() - STATUS_PERIOD;
    let mut last_fota_status = Instant::now();
    loop {
        while let Ok(event) = events_rx.try_recv() {
            if !send_event(socket, &event) {
                return;
            }
        }
        let now = Instant::now();
        if now.duration_since(last_fota_status) >= FOTA_STATUS_PERIOD {
            last_fota_status = now;
            let updating = shared.lock().map(|s| s.updating).unwrap_or(true);
            if !updating {
                let (active, trial) = agent::fota_status(&mut RealSystem, settings);
                let power = agent::read_drive_power(&mut RealSystem, settings);
                let calibration = agent::read_calibration(&mut RealSystem, settings);
                if let Ok(mut state) = shared.lock() {
                    if let Some(active) = active {
                        state.active_version = active;
                    }
                    state.trial_version = trial;
                    state.max_forward_power = power;
                    state.calibration = calibration;
                }
            }
        }
        if now.duration_since(last_status) >= STATUS_PERIOD {
            last_status = now;
            let event = shared.lock().map(|state| status_event(&state));
            if let Ok(event) = event {
                if !send_event(socket, &event) {
                    return;
                }
            }
        }
        match socket.read() {
            Ok(Message::Text(text)) => {
                let Ok(envelope) = serde_json::from_str::<Envelope>(text.as_str()) else {
                    continue;
                };
                match protocol::open(&session, &mut last_counter, &envelope) {
                    Ok(command) => handle(command, shared, settings, events_tx),
                    Err(error) => {
                        let _ = events_tx.send(CarEvent::Progress {
                            step: protocol::Step::Rejected,
                            detail: format!("指示を拒否しました（{error:?}）"),
                        });
                    }
                }
            }
            Ok(Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if error.kind() == ErrorKind::WouldBlock || error.kind() == ErrorKind::TimedOut => {
            }
            Err(_) => return,
        }
    }
}

fn handle(
    command: CarCommand,
    shared: &Arc<Mutex<Shared>>,
    settings: &Arc<UpdateSettings>,
    events_tx: &Sender<CarEvent>,
) {
    let now = Instant::now();
    match command {
        CarCommand::Drive {
            throttle,
            steer,
            estop,
            gear,
        } => {
            if let Ok(mut state) = shared.lock() {
                if !state.updating || estop {
                    state.relay.command(now, throttle, steer, estop, gear);
                }
            }
        }
        CarCommand::Hello => {}
        CarCommand::InstallFw {
            package_url,
            label,
            version,
        } => {
            let Some(stationary) = begin_update(shared, events_tx) else {
                return;
            };
            let (shared, settings, events) =
                (Arc::clone(shared), Arc::clone(settings), events_tx.clone());
            thread::spawn(move || {
                let mut sink = |event: CarEvent| {
                    let _ = events.send(event);
                };
                eprintln!("sdv-car-agent: installing {label} as {version}");
                agent::install_fw(
                    &mut RealSystem,
                    &settings,
                    stationary,
                    &package_url,
                    &version,
                    &mut sink,
                );
                finish_update(&shared, &settings, false);
            });
        }
        CarCommand::SetDrivePower {
            limits_json,
            signature_hex,
        } => {
            let Some(stationary) = begin_update(shared, events_tx) else {
                return;
            };
            let (shared, settings, events) =
                (Arc::clone(shared), Arc::clone(settings), events_tx.clone());
            thread::spawn(move || {
                let mut sink = |event: CarEvent| {
                    let _ = events.send(event);
                };
                agent::apply_drive_power(
                    &mut RealSystem,
                    &settings,
                    stationary,
                    &limits_json,
                    &signature_hex,
                    &mut sink,
                );
                finish_update(&shared, &settings, false);
            });
        }
        CarCommand::SetCalibration {
            calibration_json,
            signature_hex,
        } => {
            let Some(stationary) = begin_update(shared, events_tx) else {
                return;
            };
            let (shared, settings, events) =
                (Arc::clone(shared), Arc::clone(settings), events_tx.clone());
            thread::spawn(move || {
                let mut sink = |event: CarEvent| {
                    let _ = events.send(event);
                };
                agent::apply_calibration(
                    &mut RealSystem,
                    &settings,
                    stationary,
                    &calibration_json,
                    &signature_hex,
                    &mut sink,
                );
                finish_update(&shared, &settings, false);
            });
        }
        CarCommand::ApplyConfig {
            config_json,
            signature_hex,
        } => {
            let Some(stationary) = begin_update(shared, events_tx) else {
                return;
            };
            let (shared, settings, events) =
                (Arc::clone(shared), Arc::clone(settings), events_tx.clone());
            thread::spawn(move || {
                let mut sink = |event: CarEvent| {
                    let _ = events.send(event);
                };
                let outcome = agent::apply_config(
                    &mut RealSystem,
                    &settings,
                    stationary,
                    &config_json,
                    &signature_hex,
                    &mut sink,
                );
                finish_update(&shared, &settings, outcome == protocol::Step::Committed);
            });
        }
    }
}

/// Mark an update as running. Returns whether the car was stationary, or None if one already runs.
fn begin_update(shared: &Arc<Mutex<Shared>>, events_tx: &Sender<CarEvent>) -> Option<bool> {
    let mut state = shared.lock().ok()?;
    if state.updating {
        let _ = events_tx.send(CarEvent::Progress {
            step: protocol::Step::Rejected,
            detail: "ほかの更新が進行中です".into(),
        });
        return None;
    }
    let stationary = state.relay.is_stationary(Instant::now());
    state.updating = stationary;
    Some(stationary)
}

fn finish_update(shared: &Arc<Mutex<Shared>>, settings: &UpdateSettings, config_committed: bool) {
    let (active, trial) = agent::fota_status(&mut RealSystem, settings);
    if let Ok(mut state) = shared.lock() {
        state.updating = false;
        if let Some(active) = active {
            state.active_version = active;
        }
        state.trial_version = trial;
        state.max_forward_power = agent::read_drive_power(&mut RealSystem, settings);
        state.calibration = agent::read_calibration(&mut RealSystem, settings);
        if config_committed {
            state.config_generation += 1;
        }
    }
}
