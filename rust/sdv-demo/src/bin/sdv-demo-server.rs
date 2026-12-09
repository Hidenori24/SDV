//! Update server for the live FOTA demo (runs on a PC on the same network as the car).
//!
//! - HTTP (`listen_http`): the screen (`web/`) and the signed packages (`/packages/...`).
//! - WebSocket (`listen_ws`): screens send `{"role":"ui"}`, the car agent `{"role":"car"}`.
//! - Signs FW images with `sdv-fota-sign` and Config with the same seed. The seed stays here.
//!
//!     sdv-demo-server --config server.json

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use sdv_demo::protocol::{self, CarCommand, CarEvent, KeyFingerprints, Step};
use sdv_demo::server::{
    calibration_payload, config_for_steer, drive_power_limits, tamper, DriveLimiter, UpdateGate,
    Variant, VersionCounter,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tungstenite::{Message, WebSocket};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerConfig {
    web_dir: PathBuf,
    images_dir: PathBuf,
    packages_dir: PathBuf,
    sign_program: PathBuf,
    seed_file: PathBuf,
    key_id: String,
    mac_key_file: PathBuf,
    listen_http: String,
    listen_ws: String,
    /// How the car reaches this server's HTTP, e.g. `http://192.168.0.10:8080`.
    public_base_url: String,
    config_schema: u32,
    signal_if_version: u32,
    trial_ms: u32,
}

enum HubIn {
    UiJoin(u64, Sender<String>),
    UiLeave(u64),
    UiOp(u64, Value),
    CarJoin(Sender<String>),
    CarLeave,
    CarEvent(String),
    Signed(Result<CarCommand, String>),
}

fn main() {
    if let Err(error) = run() {
        eprintln!("sdv-demo-server: {error}");
        std::process::exit(1);
    }
}

fn read_hex_file(path: &Path) -> Result<Vec<u8>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    protocol::from_hex(text.trim()).ok_or_else(|| format!("{} must hold hex", path.display()))
}

/// The bench seed in deploy/demo/dummy-keys.json (`server_setup.sh --dummy-keys`).
fn uses_dummy_seed(seed: &[u8; 32]) -> bool {
    let keys: Value = serde_json::from_str(include_str!("../../../../deploy/demo/dummy-keys.json"))
        .expect("dummy-keys.json is valid JSON");
    keys["seed_hex"]
        .as_str()
        .and_then(protocol::from_hex)
        .as_deref()
        == Some(seed.as_slice())
}

/// The car downloads packages from `public_base_url`; a loopback address there points at the car itself.
fn unreachable_base_url(url: &str) -> Option<String> {
    let authority = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = authority.split('/').next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .unwrap_or("")
            .trim_start_matches('[')
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let loopback =
        host.eq_ignore_ascii_case("localhost") || host.starts_with("127.") || host == "::1";
    loopback.then(|| {
        format!(
            "が {url} です。車からは自分自身を指すので、パッケージを取れません（curl exit 7）。この PC の IP にしてください（server_setup.sh --address <IP>）"
        )
    })
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (path, print_keys) = match args.as_slice() {
        [flag, path] if flag == "--config" => (PathBuf::from(path), false),
        [flag, path, keys] if flag == "--config" && keys == "--print-keys" => {
            (PathBuf::from(path), true)
        }
        _ => return Err("usage: sdv-demo-server --config <server.json> [--print-keys]".into()),
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let config: ServerConfig =
        serde_json::from_str(&text).map_err(|e| format!("invalid config: {e}"))?;
    let seed: [u8; 32] = read_hex_file(&config.seed_file)?
        .try_into()
        .map_err(|_| "the seed must be 32 bytes")?;
    let mac_key = read_hex_file(&config.mac_key_file)?;
    if print_keys {
        // For tools/pi/fota_provision.sh on the Pi: the public half and the MAC key, never the seed.
        println!(
            "public_key {}",
            protocol::to_hex(&sdv_sec::ed25519_public_key(&seed))
        );
        println!("mac_key {}", protocol::to_hex(&mac_key));
        return Ok(());
    }
    std::fs::create_dir_all(&config.packages_dir).map_err(|e| e.to_string())?;
    if uses_dummy_seed(&seed) {
        eprintln!(
            "sdv-demo-server: 注意: リポジトリに載っているダミーの鍵で動いています（だれでも署名・運転できます）。タイヤを浮かせた台の上だけで使ってください"
        );
    }
    if let Some(problem) = unreachable_base_url(&config.public_base_url) {
        eprintln!("sdv-demo-server: 注意: public_base_url {problem}");
    }
    println!(
        "Config の公開鍵（車の agent.json の config_public_key_hex に書く）: {}",
        protocol::to_hex(&sdv_sec::ed25519_public_key(&seed))
    );
    for variant in ["1.0", "1.1", "broken"] {
        let image = config.images_dir.join(format!("sdv-picarx-{variant}"));
        if !image.exists() {
            eprintln!(
                "sdv-demo-server: 注意: {} がありません（その版のボタンは失敗します）",
                image.display()
            );
        }
    }

    let (hub_tx, hub_rx) = mpsc::channel::<HubIn>();
    spawn_http(&config)?;
    spawn_ws(&config.listen_ws, hub_tx.clone())?;
    println!("画面: http://{}/fota-live.html", config.listen_http);
    hub(config, seed, mac_key, hub_tx, hub_rx);
    Ok(())
}

fn safe_relative(path: &str) -> Option<PathBuf> {
    let relative = PathBuf::from(path.trim_start_matches('/'));
    relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
        .then_some(relative)
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    }
}

fn spawn_http(config: &ServerConfig) -> Result<(), String> {
    let server = tiny_http::Server::http(&config.listen_http).map_err(|e| e.to_string())?;
    let (web_dir, packages_dir) = (config.web_dir.clone(), config.packages_dir.clone());
    thread::spawn(move || {
        for request in server.incoming_requests() {
            let url = request.url().split('?').next().unwrap_or("/").to_owned();
            let file = if url == "/" {
                Some(web_dir.join("fota-live.html"))
            } else if let Some(name) = url.strip_prefix("/packages/") {
                safe_relative(name).map(|name| packages_dir.join(name))
            } else {
                safe_relative(&url).map(|name| web_dir.join(name))
            };
            let response = match file
                .and_then(|file| std::fs::read(&file).ok().map(|body| (file, body)))
            {
                Some((file, body)) => {
                    let header =
                        tiny_http::Header::from_bytes("Content-Type", content_type(&file)).unwrap();
                    tiny_http::Response::from_data(body)
                        .with_header(header)
                        .boxed()
                }
                None => tiny_http::Response::from_string("not found")
                    .with_status_code(404)
                    .boxed(),
            };
            let _ = request.respond(response);
        }
    });
    Ok(())
}

fn spawn_ws(listen: &str, hub: Sender<HubIn>) -> Result<(), String> {
    let listener =
        TcpListener::bind(listen).map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    thread::spawn(move || {
        let mut next_id = 0u64;
        for stream in listener.incoming().flatten() {
            next_id += 1;
            let (hub, id) = (hub.clone(), next_id);
            thread::spawn(move || {
                let _ = stream.set_nodelay(true);
                if let Ok(socket) = tungstenite::accept(stream) {
                    connection(socket, id, hub);
                }
            });
        }
    });
    Ok(())
}

/// One WebSocket: the first message says who it is; then messages go to the hub, and whatever
/// the hub queues for it goes out.
fn connection(mut socket: WebSocket<TcpStream>, id: u64, hub: Sender<HubIn>) {
    let role = match socket.read() {
        Ok(Message::Text(text)) => serde_json::from_str::<Value>(text.as_str())
            .ok()
            .and_then(|v| v.get("role").and_then(Value::as_str).map(str::to_owned)),
        _ => None,
    };
    let is_car = match role.as_deref() {
        Some("car") => true,
        Some("ui") => false,
        _ => return,
    };
    let (tx, rx) = mpsc::channel::<String>();
    let _ = hub.send(if is_car {
        HubIn::CarJoin(tx)
    } else {
        HubIn::UiJoin(id, tx)
    });
    let _ = socket
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(20)));
    loop {
        while let Ok(text) = rx.try_recv() {
            if socket.send(Message::text(text)).is_err() {
                break;
            }
        }
        match socket.read() {
            Ok(Message::Text(text)) => {
                let text = text.as_str().to_owned();
                let message = if is_car {
                    HubIn::CarEvent(text)
                } else {
                    match serde_json::from_str::<Value>(&text) {
                        Ok(value) => HubIn::UiOp(id, value),
                        Err(_) => continue,
                    }
                };
                if hub.send(message).is_err() {
                    break;
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if error.kind() == ErrorKind::WouldBlock || error.kind() == ErrorKind::TimedOut => {
            }
            Err(_) => break,
        }
    }
    let _ = hub.send(if is_car {
        HubIn::CarLeave
    } else {
        HubIn::UiLeave(id)
    });
}

fn initial_counter() -> u64 {
    // Above anything a previous run of the server sent, so a restarted server is not a replay.
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(1, |d| d.as_micros() as u64)
}

#[allow(clippy::too_many_lines)]
fn hub(
    config: ServerConfig,
    seed: [u8; 32],
    mac_key: Vec<u8>,
    hub_tx: Sender<HubIn>,
    hub_rx: Receiver<HubIn>,
) {
    let mut uis: BTreeMap<u64, (Sender<String>, DriveLimiter)> = BTreeMap::new();
    let mut car: Option<Sender<String>> = None;
    // The car's key for its current connection, from its first message (#223). Until then the
    // car counts as not connected: nothing is sent to it, and the screens do not see it.
    let mut session: Option<[u8; 32]> = None;
    let mut counter = initial_counter();
    let mut versions = VersionCounter::default();
    let mut gate = UpdateGate::new(Duration::from_secs(90));
    let mut car_active: Option<String> = None;
    let mut last_status: Option<String> = None;
    // #232: what the screens compare with the car's own fingerprints. One Ed25519 key signs both
    // Config and packages, so it stands for the car's Config key and its FOTA trust store alike.
    let public = protocol::fingerprint(&sdv_sec::ed25519_public_key(&seed));
    let keys = json!({
        "type": "keys",
        "server": KeyFingerprints {
            mac: protocol::fingerprint(&mac_key),
            config_public: public.clone(),
            fota_trusted: vec![public],
        },
        "dummy": protocol::dummy_key_fingerprints(),
    })
    .to_string();
    let broadcast = |uis: &BTreeMap<u64, (Sender<String>, DriveLimiter)>, text: &str| {
        for (tx, _) in uis.values() {
            let _ = tx.send(text.to_owned());
        }
    };
    let notice = |text: &str| json!({"type": "notice", "text": text}).to_string();
    let mut send_car =
        |car: &Option<Sender<String>>, session: &Option<[u8; 32]>, command: &CarCommand| -> bool {
            let (Some(tx), Some(key)) = (car, session) else {
                return false;
            };
            counter += 1;
            let envelope = protocol::seal(key, counter, command);
            tx.send(serde_json::to_string(&envelope).unwrap()).is_ok()
        };
    while let Ok(message) = hub_rx.recv() {
        let now = Instant::now();
        match message {
            HubIn::UiJoin(id, tx) => {
                let _ = tx.send(json!({"type": "car", "connected": session.is_some()}).to_string());
                let _ = tx.send(json!({"type": "queue", "busy": gate.busy(now)}).to_string());
                let _ = tx.send(keys.clone());
                if let Some(status) = &last_status {
                    let _ = tx.send(status.clone());
                }
                uis.insert(id, (tx, DriveLimiter::new(Duration::from_millis(20))));
            }
            HubIn::UiLeave(id) => {
                uis.remove(&id);
            }
            HubIn::CarJoin(tx) => {
                // Wait for the car's session nonce before saying it is connected.
                car = Some(tx);
                session = None;
            }
            HubIn::CarLeave => {
                car = None;
                session = None;
                broadcast(
                    &uis,
                    &json!({"type": "car", "connected": false}).to_string(),
                );
            }
            HubIn::CarEvent(text) => {
                match serde_json::from_str::<CarEvent>(&text) {
                    Ok(CarEvent::Session { ref nonce }) => {
                        match protocol::parse_nonce(nonce) {
                            Some(nonce) => {
                                session = Some(protocol::session_key(&mac_key, &nonce));
                                send_car(&car, &session, &CarCommand::Hello);
                                broadcast(
                                    &uis,
                                    &json!({"type": "car", "connected": true}).to_string(),
                                );
                            }
                            None => eprintln!("sdv-demo-server: the car sent a malformed nonce"),
                        }
                        continue; // not for the screens
                    }
                    Ok(CarEvent::Status {
                        ref active_version, ..
                    }) => {
                        car_active = Some(active_version.clone());
                        last_status = Some(text.clone());
                    }
                    Ok(CarEvent::Progress { step, .. })
                        if matches!(step, Step::Committed | Step::RolledBack | Step::Rejected) =>
                    {
                        gate.finish();
                        broadcast(&uis, &json!({"type": "queue", "busy": false}).to_string());
                    }
                    _ => {}
                }
                broadcast(&uis, &text);
            }
            HubIn::Signed(Ok(command)) => {
                if !send_car(&car, &session, &command) {
                    gate.finish();
                    broadcast(&uis, &notice("車がつながっていません"));
                    broadcast(&uis, &json!({"type": "queue", "busy": false}).to_string());
                }
            }
            HubIn::Signed(Err(reason)) => {
                gate.finish();
                broadcast(&uis, &notice(&format!("署名できません: {reason}")));
                broadcast(&uis, &json!({"type": "queue", "busy": false}).to_string());
            }
            HubIn::UiOp(id, op) => {
                let kind = op.get("op").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "drive" => {
                        let throttle =
                            op.get("throttle").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                        let steer = op.get("steer").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                        let estop = op.get("estop").and_then(Value::as_bool).unwrap_or(false);
                        // "N", "D" or "R" (ADR-0007); anything else asks for N.
                        let gear = op
                            .get("gear")
                            .and_then(|gear| serde_json::from_value(gear.clone()).ok())
                            .unwrap_or_default();
                        let allowed = uis
                            .get_mut(&id)
                            .is_some_and(|(_, limiter)| limiter.allow(now));
                        if allowed || estop {
                            let throttle = throttle.clamp(0.0, protocol::MAX_THROTTLE);
                            let steer = steer.clamp(-1.0, 1.0);
                            send_car(
                                &car,
                                &session,
                                &CarCommand::Drive {
                                    throttle,
                                    steer,
                                    estop,
                                    gear,
                                },
                            );
                        }
                    }
                    "install" | "config" | "power" | "calibration" => {
                        if car.is_none() {
                            if let Some((tx, _)) = uis.get(&id) {
                                let _ = tx.send(notice("車がつながっていません"));
                            }
                            continue;
                        }
                        if !gate.try_begin(now) {
                            if let Some((tx, _)) = uis.get(&id) {
                                let _ = tx.send(notice("ほかの人の更新が進行中です。順番待ちです"));
                            }
                            continue;
                        }
                        broadcast(&uis, &json!({"type": "queue", "busy": true}).to_string());
                        if kind == "install" {
                            let Some(variant) = op
                                .get("variant")
                                .and_then(Value::as_str)
                                .and_then(Variant::parse)
                            else {
                                gate.finish();
                                broadcast(
                                    &uis,
                                    &json!({"type": "queue", "busy": false}).to_string(),
                                );
                                continue;
                            };
                            let version = versions.next(car_active.as_deref());
                            broadcast(
                                &uis,
                                &json!({"type": "progress", "step": "fetch", "detail": format!("{} を版番号 {version} で署名します", variant.label())}).to_string(),
                            );
                            let job = SignJob::from(&config, variant, version);
                            let tx = hub_tx.clone();
                            thread::spawn(move || {
                                let _ = tx.send(HubIn::Signed(job.run()));
                            });
                        } else if kind == "calibration" {
                            match calibration_payload(&op) {
                                Ok(calibration_json) => {
                                    let signature =
                                        sdv_sec::ed25519_sign(&seed, calibration_json.as_bytes());
                                    let command = CarCommand::SetCalibration {
                                        calibration_json,
                                        signature_hex: protocol::to_hex(&signature),
                                    };
                                    let _ = hub_tx.send(HubIn::Signed(Ok(command)));
                                }
                                Err(reason) => {
                                    gate.finish();
                                    broadcast(&uis, &notice(&format!("送りません: {reason}")));
                                    broadcast(
                                        &uis,
                                        &json!({"type": "queue", "busy": false}).to_string(),
                                    );
                                }
                            }
                        } else if kind == "power" {
                            let value = op
                                .get("max_forward_power")
                                .and_then(Value::as_f64)
                                .unwrap_or(f64::NAN);
                            match drive_power_limits(value) {
                                Ok(limits_json) => {
                                    let signature =
                                        sdv_sec::ed25519_sign(&seed, limits_json.as_bytes());
                                    let command = CarCommand::SetDrivePower {
                                        limits_json,
                                        signature_hex: protocol::to_hex(&signature),
                                    };
                                    let _ = hub_tx.send(HubIn::Signed(Ok(command)));
                                }
                                Err(reason) => {
                                    gate.finish();
                                    broadcast(&uis, &notice(&format!("送りません: {reason}")));
                                    broadcast(
                                        &uis,
                                        &json!({"type": "queue", "busy": false}).to_string(),
                                    );
                                }
                            }
                        } else {
                            let angle = op
                                .get("max_steer_angle_rad")
                                .and_then(Value::as_f64)
                                .unwrap_or(f64::NAN) as f32;
                            match config_for_steer(angle) {
                                Ok(config_json) => {
                                    let signature =
                                        sdv_sec::ed25519_sign(&seed, config_json.as_bytes());
                                    let command = CarCommand::ApplyConfig {
                                        config_json,
                                        signature_hex: protocol::to_hex(&signature),
                                    };
                                    let _ = hub_tx.send(HubIn::Signed(Ok(command)));
                                }
                                Err(reason) => {
                                    gate.finish();
                                    broadcast(
                                        &uis,
                                        &notice(&format!("範囲外の値なので送りません: {reason}")),
                                    );
                                    broadcast(
                                        &uis,
                                        &json!({"type": "queue", "busy": false}).to_string(),
                                    );
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

struct SignJob {
    sign_program: PathBuf,
    seed_file: PathBuf,
    key_id: String,
    image: PathBuf,
    output: PathBuf,
    url: String,
    variant: Variant,
    version: String,
    config_schema: u32,
    signal_if_version: u32,
    trial_ms: u32,
}

impl SignJob {
    fn from(config: &ServerConfig, variant: Variant, version: String) -> SignJob {
        let name = format!("pkg-{version}.sdvf");
        SignJob {
            sign_program: config.sign_program.clone(),
            seed_file: config.seed_file.clone(),
            key_id: config.key_id.clone(),
            image: config.images_dir.join(variant.image_name()),
            output: config.packages_dir.join(&name),
            url: format!(
                "{}/packages/{name}",
                config.public_base_url.trim_end_matches('/')
            ),
            variant,
            version,
            config_schema: config.config_schema,
            signal_if_version: config.signal_if_version,
            trial_ms: config.trial_ms,
        }
    }

    fn run(self) -> Result<CarCommand, String> {
        if !self.image.exists() {
            return Err(format!(
                "{} がありません。Pi で tools/pi/build_demo_images.sh のあと、scp で持ってきてください",
                self.image.display()
            ));
        }
        let output = Command::new(&self.sign_program)
            .arg("--seed")
            .arg(&self.seed_file)
            .args([
                "--key-id",
                &self.key_id,
                "--target",
                "vehicle",
                "--version",
                &self.version,
                "--security-version",
                "1",
            ])
            .args(["--trial-ms", &self.trial_ms.to_string()])
            .args(["--config-schema", &self.config_schema.to_string()])
            .args(["--signal-if-version", &self.signal_if_version.to_string()])
            .arg("--image")
            .arg(&self.image)
            .arg("--output")
            .arg(&self.output)
            .output()
            .map_err(|e| format!("{}: {e}", self.sign_program.display()))?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
        if self.variant == Variant::Tampered {
            let package = std::fs::read(&self.output).map_err(|e| e.to_string())?;
            std::fs::write(&self.output, tamper(&package)).map_err(|e| e.to_string())?;
        }
        Ok(CarCommand::InstallFw {
            package_url: self.url,
            label: self.variant.label().to_owned(),
            version: self.version,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loopback_base_url_is_reported_and_a_lan_address_is_not() {
        for url in [
            "http://localhost:8080",
            "http://127.0.0.1:8080/",
            "http://[::1]:8080",
            "http://LOCALHOST",
        ] {
            assert!(unreachable_base_url(url).is_some(), "{url}");
        }
        for url in [
            "http://192.168.0.10:8080",
            "http://aorus.local:8080",
            "http://10.143.81.20",
        ] {
            assert!(unreachable_base_url(url).is_none(), "{url}");
        }
    }

    #[test]
    fn the_dummy_seed_is_recognised() {
        let keys: Value =
            serde_json::from_str(include_str!("../../../../deploy/demo/dummy-keys.json")).unwrap();
        let seed: [u8; 32] = protocol::from_hex(keys["seed_hex"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        assert!(uses_dummy_seed(&seed));
        assert!(!uses_dummy_seed(&[7; 32]));
    }
}
