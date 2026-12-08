//! Driving the Pi simulation from a "browser" (ADR-0006, issue #203). The client here computes
//! the MACs itself, like the page will with WebCrypto.

use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use sdv_core::model::Gear;
use sdv_sec::frame_mac;
use sdv_twin::control::{
    decode_hex, encode_hex, Control, ControlKey, DriveCommand, DATA_ID_CLAIM, DATA_ID_DRIVE,
    DATA_ID_RELEASE, NONCE_LEN,
};
use sdv_twin::protocol::{Hello, Source};
use sdv_twin::{sim_source, ControlSetup, Hub, Server};
use serde_json::{json, Value};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

const KEY: [u8; 32] = [7; 32];

struct Relay {
    server: Server,
    stop: Arc<AtomicBool>,
    sim: Option<thread::JoinHandle<()>>,
}

impl Relay {
    fn start() -> Self {
        Self::start_with(Control::new())
    }

    fn start_with(control: Control) -> Self {
        let hub = Hub::new();
        let control = Arc::new(control);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hello = Hello::new(Source::Sim, 50).to_json();
        let setup = ControlSetup {
            key: ControlKey::from_bytes(KEY),
            control: control.clone(),
        };
        let server = Server::start_with_control(listener, hub.clone(), hello, setup).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let sim = sim_source::spawn(hub, 50, stop.clone(), Some(control)).unwrap();
        Self {
            server,
            stop,
            sim: Some(sim),
        }
    }

    fn browser(&self, key: [u8; 32]) -> Browser {
        let (ws, _) = tungstenite::connect(format!("ws://{}/", self.server.local_addr())).unwrap();
        if let MaybeTlsStream::Plain(stream) = ws.get_ref() {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
        }
        let mut browser = Browser {
            ws,
            session: [0; 32],
            seq: 0,
            hello: Value::Null,
            gear: None,
        };
        let hello = browser.next_of("hello");
        let nonce: [u8; NONCE_LEN] = decode_hex(hello["control"]["nonce"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        browser.session = ControlKey::from_bytes(key).session_key(&nonce);
        browser.hello = hello;
        browser
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(sim) = self.sim.take() {
            sim.join().unwrap();
        }
    }
}

struct Browser {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    session: [u8; 32],
    seq: u32,
    hello: Value,
    /// Sent with every drive request when set (ADR-0007); `None` is a page from before the gear.
    gear: Option<Gear>,
}

impl Browser {
    fn send(&mut self, message: Value) {
        self.ws.send(Message::text(message.to_string())).unwrap();
    }

    fn signed(&mut self, kind: &str, data_id: u16, payload: &[u8], extra: Value) -> Value {
        self.seq += 1;
        let tag = frame_mac(&self.session, data_id, self.seq, payload);
        let mut message = json!({"type": kind, "seq": self.seq, "tag": encode_hex(&tag)});
        if let Value::Object(fields) = extra {
            for (k, v) in fields {
                message[k] = v;
            }
        }
        message
    }

    fn claim(&mut self) {
        let m = self.signed("claim", DATA_ID_CLAIM, &[], json!({}));
        self.send(m);
    }

    fn release(&mut self) {
        let m = self.signed("release", DATA_ID_RELEASE, &[], json!({}));
        self.send(m);
    }

    fn drive_message(&mut self, throttle: f32, brake: f32, steer: f32, estop: bool) -> Value {
        let mut command = DriveCommand::new(throttle, brake, steer, estop).unwrap();
        let mut fields =
            json!({"throttle": throttle, "brake": brake, "steer": steer, "estop": estop});
        if let Some(gear) = self.gear {
            command = command.with_gear(gear);
            fields["gear"] = json!(gear);
        }
        self.signed("drive", DATA_ID_DRIVE, &command.payload(), fields)
    }

    fn drive(&mut self, throttle: f32, brake: f32, steer: f32, estop: bool) {
        let m = self.drive_message(throttle, brake, steer, estop);
        self.send(m);
    }

    fn next(&mut self) -> Value {
        loop {
            if let Message::Text(text) = self.ws.read().expect("relay message") {
                return serde_json::from_str(text.as_str()).unwrap();
            }
        }
    }

    /// The next message of one type (state frames in between are skipped).
    fn next_of(&mut self, kind: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let m = self.next();
            if m["type"] == kind {
                return m;
            }
            assert!(Instant::now() < deadline, "no {kind} message");
        }
    }

    /// Keep driving every 20 ms (like the page) for `duration`; return the last state frame.
    fn drive_for(&mut self, duration: Duration, throttle: f32, steer: f32) -> Value {
        let until = Instant::now() + duration;
        let mut last = Value::Null;
        while Instant::now() < until {
            self.drive(throttle, 0.0, steer, false);
            let sent = Instant::now();
            while sent.elapsed() < Duration::from_millis(20) {
                if let MaybeTlsStream::Plain(s) = self.ws.get_ref() {
                    s.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
                }
                match self.ws.read() {
                    Ok(Message::Text(text)) => {
                        let m: Value = serde_json::from_str(text.as_str()).unwrap();
                        if m["type"] == "state" {
                            last = m;
                        }
                    }
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(e))
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(e) => panic!("connection failed: {e}"),
                }
            }
        }
        if let MaybeTlsStream::Plain(s) = self.ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        }
        last
    }

    /// State frames until one satisfies `ok`.
    fn state_until(&mut self, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let m = self.next();
            if m["type"] == "state" && ok(&m) {
                return m;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
        }
    }
}

#[test]
fn known_answer_vectors_match_the_python_reference() {
    let vectors: Value = serde_json::from_str(include_str!("vectors/control_mac.json")).unwrap();
    let key: [u8; 32] = decode_hex(vectors["key"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let nonce: [u8; NONCE_LEN] = decode_hex(vectors["nonce"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let session = ControlKey::from_bytes(key).session_key(&nonce);
    assert_eq!(encode_hex(&session), vectors["session_key"]);
    for m in vectors["messages"].as_array().unwrap() {
        let payload = match m["type"].as_str().unwrap() {
            "drive" => {
                let command = DriveCommand::new(
                    m["throttle"].as_f64().unwrap() as f32,
                    m["brake"].as_f64().unwrap() as f32,
                    m["steer"].as_f64().unwrap() as f32,
                    m["estop"].as_bool().unwrap(),
                )
                .unwrap();
                match m["gear"].as_str() {
                    Some("N") => command.with_gear(Gear::N),
                    Some("D") => command.with_gear(Gear::D),
                    Some("R") => command.with_gear(Gear::R),
                    _ => command,
                }
                .payload()
            }
            _ => Vec::new(),
        };
        assert_eq!(encode_hex(&payload), m["payload"], "{m}");
        let tag = frame_mac(
            &session,
            m["data_id"].as_u64().unwrap() as u16,
            m["seq"].as_u64().unwrap() as u32,
            &payload,
        );
        assert_eq!(encode_hex(&tag), m["tag"], "{m}");
    }
}

#[test]
fn a_browser_with_the_key_drives_the_pi_simulation_and_release_stops_it() {
    let relay = Relay::start();
    let mut b = relay.browser(KEY);
    assert_eq!(b.hello["read_only"], false);
    assert_eq!(b.hello["control"]["deadman_ms"], 200);
    assert_eq!(b.next_of("control_status")["holder"], "none");

    b.claim();
    let status = b.next_of("control_status");
    assert_eq!(
        (status["holder"].as_str(), status["reason"].as_str()),
        (Some("you"), Some("claimed"))
    );

    let last = b.drive_for(Duration::from_millis(1500), 0.6, 0.0);
    assert_eq!(
        last["input"]["throttle"], 0.6,
        "the sim uses the browser's input"
    );
    assert!(
        last["control"]["seq"].as_u64().unwrap() > 1,
        "frames name the request used"
    );
    assert_eq!(last["safety"]["system_state"], "normal");
    assert!(
        last["state"]["v"].as_f64().unwrap() > 0.5,
        "the car accelerates: {last}"
    );
    // The claim reset the simulation: its clock restarted at the claim.
    assert!(last["t"].as_f64().unwrap() < 2.0, "{last}");

    b.release();
    let status = b.next_of("control_status");
    assert_eq!(
        (status["holder"].as_str(), status["reason"].as_str()),
        (Some("none"), Some("released"))
    );
    let stopped = b.state_until("an E-stop after release", |m| m["safety"]["estop"] == true);
    assert!(stopped.get("control").is_none());
    assert_eq!(stopped["input"]["throttle"], 0.0);
}

#[test]
fn reverse_drives_the_pi_simulation_backwards_and_a_gear_outside_n_d_r_is_refused() {
    let relay = Relay::start();
    let mut b = relay.browser(KEY);
    b.next_of("control_status");
    b.claim();
    b.next_of("control_status");
    b.gear = Some(Gear::R);
    let last = b.drive_for(Duration::from_millis(1500), 0.6, 0.0);
    assert_eq!(last["input"]["gear"], "R");
    assert!(
        last["state"]["v"].as_f64().unwrap() < -0.5,
        "the car reverses: {last}"
    );

    // A correct MAC over a gear byte the relay does not know (3): refused before it is used.
    b.seq += 1;
    let mut payload = DriveCommand::new(0.1, 0.0, 0.0, false)
        .unwrap()
        .with_gear(Gear::R)
        .payload();
    *payload.last_mut().unwrap() = 3;
    let tag = frame_mac(&b.session, DATA_ID_DRIVE, b.seq, &payload);
    b.send(
        json!({"type": "drive", "seq": b.seq, "tag": encode_hex(&tag),
                  "throttle": 0.1, "brake": 0.0, "steer": 0.0, "estop": false, "gear": "P"}),
    );
    assert_eq!(b.next_of("control_error")["reason"], "invalid");
}

#[test]
fn after_a_claim_the_pi_clock_waits_for_the_first_driving_request() {
    let relay = Relay::start_with(Control::with_deadman(Duration::from_secs(30)));
    let mut b = relay.browser(KEY);
    b.next_of("control_status");
    b.claim();
    assert_eq!(b.next_of("control_status")["holder"], "you");
    // The simulation may still publish a frame from before the claim (the demo) after our
    // status arrives: the reset happens on its next cycle. From the first reset frame on,
    // with no driving request yet, the time must not move.
    b.state_until("the reset state", |m| m["t"].as_f64().unwrap() < 0.015);
    let held = Instant::now();
    while held.elapsed() < Duration::from_millis(300) {
        let m = b.next_of("state");
        assert!(m["t"].as_f64().unwrap() < 0.015, "held at the start: {m}");
    }
    // The first request starts the clock.
    let last = b.drive_for(Duration::from_millis(400), 0.0, 0.0);
    assert!(
        last["t"].as_f64().unwrap() > 0.2,
        "running after the first request: {last}"
    );
}

#[test]
fn only_one_browser_drives() {
    // A long deadman, so that only the disconnect itself can free control below.
    let relay = Relay::start_with(Control::with_deadman(Duration::from_secs(30)));
    let mut a = relay.browser(KEY);
    let mut b = relay.browser(KEY);
    a.claim();
    assert_eq!(a.next_of("control_status")["holder"], "none"); // initial
    assert_eq!(a.next_of("control_status")["holder"], "you");
    assert_eq!(b.next_of("control_status")["holder"], "none"); // initial
    assert_eq!(b.next_of("control_status")["holder"], "other"); // a claimed

    b.claim();
    let busy = b.next_of("control_status");
    assert_eq!(
        (busy["holder"].as_str(), busy["reason"].as_str()),
        (Some("other"), Some("busy"))
    );

    a.drive_for(Duration::from_millis(300), 0.2, 0.0);
    b.drive(1.0, 0.0, 0.0, false); // not the holder: ignored
    let frame = a.drive_for(Duration::from_millis(200), 0.2, 0.0);
    assert_eq!(frame["input"]["throttle"], 0.2);

    // The holder disconnects: control is free again at once (not only after the deadman).
    drop(a);
    let released = Instant::now();
    assert_eq!(b.next_of("control_status")["holder"], "none");
    assert!(released.elapsed() < Duration::from_secs(5));
    b.claim();
    assert_eq!(b.next_of("control_status")["holder"], "you");
}

#[test]
fn deadman_stops_the_car_and_frees_control_when_the_browser_goes_quiet() {
    let relay = Relay::start();
    let mut b = relay.browser(KEY);
    b.claim();
    b.next_of("control_status");
    assert_eq!(b.next_of("control_status")["holder"], "you");
    b.drive_for(Duration::from_millis(800), 0.8, 0.0);

    let quiet = Instant::now();
    let status = b.next_of("control_status");
    assert_eq!(status["holder"], "none");
    let waited = quiet.elapsed();
    assert!(
        waited >= Duration::from_millis(150),
        "not before the deadman: {waited:?}"
    );
    assert!(
        waited < Duration::from_millis(600),
        "soon after the deadman: {waited:?}"
    );
    b.state_until("an E-stop after the deadman", |m| {
        m["safety"]["estop"] == true && m["input"]["throttle"] == 0.0
    });
}

#[test]
fn a_wrong_key_is_refused_and_the_connection_closed_after_repeated_failures() {
    let relay = Relay::start();
    let mut intruder = relay.browser([9; 32]);
    assert_eq!(intruder.next_of("control_status")["holder"], "none");
    intruder.claim();
    assert_eq!(intruder.next_of("control_error")["reason"], "bad_tag");

    let mut owner = relay.browser(KEY);
    owner.claim();
    assert_eq!(owner.next_of("control_status")["holder"], "none");
    assert_eq!(
        owner.next_of("control_status")["holder"],
        "you",
        "the intruder got nothing"
    );

    for _ in 1..sdv_twin::control::MAX_BAD_MESSAGES {
        intruder.drive(1.0, 0.0, 0.0, false);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match intruder.ws.read() {
            Ok(Message::Close(Some(frame))) => {
                assert_eq!(frame.code, CloseCode::Policy);
                break;
            }
            Ok(_) => assert!(Instant::now() < deadline, "not closed"),
            Err(e) => panic!("expected a close frame, got {e}"),
        }
    }
}

#[test]
fn replays_old_counters_and_messages_from_another_connection_are_refused() {
    let relay = Relay::start();
    let mut a = relay.browser(KEY);
    a.claim();
    a.next_of("control_status");
    assert_eq!(a.next_of("control_status")["holder"], "you");

    let message = a.drive_message(0.3, 0.0, 0.0, false);
    a.send(message.clone());
    a.send(message.clone()); // the same message again
    assert_eq!(a.next_of("control_error")["reason"], "stale");
    let mut older = message.clone();
    older["seq"] = (message["seq"].as_u64().unwrap() - 1).into();
    a.send(older); // changing seq breaks the MAC
    assert_eq!(a.next_of("control_error")["reason"], "bad_tag");

    // Recorded on connection a, replayed on connection b: b has another nonce.
    let mut b = relay.browser(KEY);
    b.next_of("control_status");
    b.send(message);
    assert_eq!(b.next_of("control_error")["reason"], "bad_tag");
}

#[test]
fn values_outside_driver_ranges_are_refused() {
    let relay = Relay::start();
    let mut b = relay.browser(KEY);
    b.next_of("control_status");
    // Correct MAC over a payload the relay would never build: 1.5 is out of range.
    b.seq += 1;
    let payload = {
        let mut p = [0u8; 13];
        p[0..4].copy_from_slice(&1.5f32.to_be_bytes());
        p
    };
    let tag = frame_mac(&b.session, DATA_ID_DRIVE, b.seq, &payload);
    let m = json!({"type": "drive", "seq": b.seq, "tag": encode_hex(&tag),
                   "throttle": 1.5, "brake": 0.0, "steer": 0.0, "estop": false});
    b.send(m);
    assert_eq!(b.next_of("control_error")["reason"], "invalid");
}

static NEXT: AtomicU64 = AtomicU64::new(0);

#[test]
fn key_files_must_be_private_and_64_hex_digits() {
    let dir = std::env::temp_dir().join(format!(
        "sdv-twin-key-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("control.key");
    std::fs::write(&path, format!("{}\n", encode_hex(&KEY))).unwrap();

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(ControlKey::load(&path).unwrap_err().contains("chmod 600"));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let key = ControlKey::load(&path).unwrap();
    assert_eq!(
        key.session_key(&[0; 16]),
        ControlKey::from_bytes(KEY).session_key(&[0; 16])
    );

    std::fs::write(&path, "abcd").unwrap();
    assert!(ControlKey::load(&path).is_err());
    assert!(ControlKey::load(&dir).is_err(), "not a regular file");
    let _ = std::fs::remove_dir_all(&dir);
}
