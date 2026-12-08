use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use sdv_core::model::{SafetyState, VehicleState};
use sdv_core::platform::PlatformInputs;
use sdv_core::rte::{ActuatorCmd, DriverInput, Safety};
use sdv_core::runtime::VehicleActuation;
use sdv_core::telemetry::{VehicleTelemetry, TELEMETRY_MAX_BYTES};
use sdv_twin::protocol::{Hello, Source};
use sdv_twin::vehicle_source::{self, Received};
use sdv_twin::{Hub, Server};
use serde_json::Value;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "sdv-twin-vehicle-{}-{}",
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

fn telemetry(cycle: u64, apply_ok: bool) -> VehicleTelemetry {
    let inputs = PlatformInputs {
        driver: DriverInput {
            throttle: 0.25,
            brake: 0.0,
            steer: -0.5,
            ..DriverInput::default()
        },
        vehicle: VehicleState {
            t: 0.0,
            x: 1.5,
            y: 0.25,
            yaw: 0.125,
            v: 0.75,
            yaw_rate: 0.0625,
            wheel_omega: 7.5,
        },
        estop: true,
    };
    let applied = VehicleActuation {
        command: ActuatorCmd {
            drive_accel_cmd: 0.5,
            brake_decel_cmd: 0.0,
            steer_angle_cmd: 0.25,
        },
        safety: Safety {
            estop: true,
            system_state: SafetyState::EStop,
        },
    };
    VehicleTelemetry::new(cycle, &inputs, &applied, apply_ok)
}

struct Relay {
    _dir: TempDir,
    path: PathBuf,
    server: Server,
    stop: Arc<AtomicBool>,
    source: Option<thread::JoinHandle<Received>>,
}

impl Relay {
    fn start() -> Self {
        let dir = TempDir::new();
        let path = dir.0.join("vehicle.sock");
        let socket = vehicle_source::bind(&path).unwrap();
        let hub = Hub::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hello = Hello::new(Source::Vehicle, vehicle_source::NOMINAL_RATE_HZ).to_json();
        let server = Server::start(listener, hub.clone(), hello).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let source = {
            let stop = stop.clone();
            thread::spawn(move || vehicle_source::run(&socket, &hub, &stop).unwrap())
        };
        Self {
            _dir: dir,
            path,
            server,
            stop,
            source: Some(source),
        }
    }

    fn viewer(&self) -> WebSocket<MaybeTlsStream<TcpStream>> {
        let (ws, _) = tungstenite::connect(format!("ws://{}/", self.server.local_addr())).unwrap();
        if let MaybeTlsStream::Plain(stream) = ws.get_ref() {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
        }
        ws
    }

    fn send(&self, datagram: &[u8]) {
        let host = UnixDatagram::unbound().unwrap();
        host.send_to(datagram, &self.path).unwrap();
    }

    fn stop(mut self) -> Received {
        self.stop.store(true, Ordering::SeqCst);
        self.source.take().unwrap().join().unwrap()
    }
}

fn next_json(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>) -> Value {
    loop {
        if let Message::Text(text) = ws.read().expect("relay message") {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

#[test]
fn vehicle_host_snapshots_reach_the_browser() {
    let relay = Relay::start();
    let mut ws = relay.viewer();
    let hello = next_json(&mut ws);
    assert_eq!(hello["source"], "vehicle");
    assert_eq!(hello["rate_hz"], 20);

    relay.send(&telemetry(250, false).to_json());
    let frame = next_json(&mut ws);
    assert_eq!(frame["type"], "state");
    assert_eq!(frame["seq"], 1);
    assert_eq!(frame["tick"], 250);
    assert_eq!(frame["t"], 2.5, "applied cycles in seconds");
    assert_eq!(frame["input"]["steer"], -0.5);
    assert_eq!(frame["cmd"]["drive_accel"], 0.5);
    assert_eq!(frame["cmd"]["steer_angle"], 0.25);
    assert_eq!(frame["state"]["x"], 1.5);
    assert_eq!(frame["state"]["v"], 0.75);
    assert_eq!(frame["safety"]["estop"], true);
    assert_eq!(frame["safety"]["system_state"], "estop");
    assert_eq!(frame["host"]["estop_input"], true);
    assert_eq!(
        frame["host"]["apply_ok"], false,
        "a failed actuator write is visible"
    );

    let received = relay.stop();
    assert_eq!(received.forwarded, 1);
}

#[test]
fn malformed_unknown_and_oversized_datagrams_are_skipped() {
    let relay = Relay::start();
    let mut ws = relay.viewer();
    assert_eq!(next_json(&mut ws)["type"], "hello");

    relay.send(b"not json");
    relay.send(br#"{"version":1}"#);
    let mut future = serde_json::to_value(telemetry(10, true)).unwrap();
    future["version"] = 2.into();
    relay.send(&serde_json::to_vec(&future).unwrap());
    let mut oversized = serde_json::to_value(telemetry(20, true)).unwrap();
    oversized["padding"] = "x".repeat(TELEMETRY_MAX_BYTES).into();
    relay.send(&serde_json::to_vec(&oversized).unwrap());
    relay.send(&telemetry(30, true).to_json());

    let frame = next_json(&mut ws);
    assert_eq!(frame["tick"], 30, "only the valid snapshot is forwarded");
    assert_eq!(frame["seq"], 1);

    let received = relay.stop();
    assert_eq!(
        received,
        Received {
            forwarded: 1,
            malformed: 3,
            unknown_version: 1,
        }
    );
}

#[test]
fn bind_replaces_a_stale_socket_but_never_another_file() {
    let dir = TempDir::new();
    let path = dir.0.join("vehicle.sock");
    drop(vehicle_source::bind(&path).unwrap());
    // a socket left by an earlier run is replaced
    let socket = vehicle_source::bind(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o660, "the vehicle host's group can send");
    drop(socket);

    let file = dir.0.join("config.json");
    std::fs::write(&file, b"{}").unwrap();
    assert!(vehicle_source::bind(&file).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"{}", "untouched");
}
