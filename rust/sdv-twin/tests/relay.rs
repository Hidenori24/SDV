use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sdv_twin::protocol::{Hello, Source, PROTOCOL_VERSION};
use sdv_twin::{sim_source, Hub, Server, MAX_CLIENTS};
use serde_json::Value;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

type Client = WebSocket<MaybeTlsStream<TcpStream>>;

fn start(hub: &Arc<Hub>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    Server::start(listener, hub.clone(), Hello::new(Source::Sim, 50).to_json()).unwrap()
}

fn connect(server: &Server) -> Client {
    let (ws, _) = tungstenite::connect(format!("ws://{}/", server.local_addr())).unwrap();
    if let MaybeTlsStream::Plain(stream) = ws.get_ref() {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
    }
    ws
}

fn next_json(ws: &mut Client) -> Value {
    loop {
        match ws.read().expect("relay message") {
            Message::Text(text) => return serde_json::from_str(text.as_str()).unwrap(),
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("unexpected message: {other:?}"),
        }
    }
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn viewer_gets_hello_then_live_simulation_state() {
    let hub = Hub::new();
    let server = start(&hub);
    let stop = Arc::new(AtomicBool::new(false));
    let sim = sim_source::spawn(hub.clone(), 50, stop.clone(), None).unwrap();

    let mut ws = connect(&server);
    let hello = next_json(&mut ws);
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["proto"], PROTOCOL_VERSION);
    assert_eq!(hello["source"], "sim");
    assert_eq!(hello["read_only"], true);
    assert!(hello["software"].as_str().unwrap().starts_with("sdv-twin "));

    let first = next_json(&mut ws);
    let mut last = first.clone();
    for _ in 0..10 {
        last = next_json(&mut ws);
    }
    stop.store(true, Ordering::SeqCst);
    sim.join().unwrap();

    for frame in [&first, &last] {
        assert_eq!(frame["type"], "state");
        for key in ["throttle", "brake", "steer"] {
            assert!(frame["input"][key].is_number(), "input.{key}");
        }
        for key in ["drive_accel", "brake_decel", "steer_angle"] {
            assert!(frame["cmd"][key].is_number(), "cmd.{key}");
        }
        for key in ["x", "y", "yaw", "v", "yaw_rate", "wheel_omega"] {
            assert!(frame["state"][key].is_number(), "state.{key}");
        }
        assert_eq!(frame["safety"]["estop"], false);
        assert_eq!(frame["safety"]["system_state"], "normal");
    }
    assert!(last["seq"].as_u64() > first["seq"].as_u64());
    assert!(last["tick"].as_u64() > first["tick"].as_u64());
    assert!(
        last["t"].as_f64() > first["t"].as_f64(),
        "simulated time advances"
    );
    // The demo scenario starts with throttle 0.6 for two seconds, so the car is moving.
    assert!(last["state"]["v"].as_f64().unwrap() > 0.0);
}

#[test]
fn messages_from_a_viewer_change_nothing_and_do_not_drop_the_connection() {
    let hub = Hub::new();
    let server = start(&hub);
    let mut ws = connect(&server);
    assert_eq!(next_json(&mut ws)["type"], "hello");

    ws.send(Message::text(
        r#"{"type":"cmd","throttle":1.0,"estop":false}"#,
    ))
    .unwrap();
    ws.send(Message::binary(vec![0u8; 64])).unwrap();
    hub.publish(r#"{"type":"state","seq":1}"#.into());
    assert_eq!(next_json(&mut ws)["seq"], 1);
    hub.publish(r#"{"type":"state","seq":2}"#.into());
    assert_eq!(next_json(&mut ws)["seq"], 2);
}

#[test]
fn a_viewer_that_never_reads_does_not_block_the_source_or_other_viewers() {
    let hub = Hub::new();
    let server = start(&hub);
    let _stalled = connect(&server); // never reads
    let mut live = connect(&server);
    assert_eq!(next_json(&mut live)["type"], "hello");
    wait_until("both viewers", || server.client_count() == 2);

    // Far more data than the socket buffers of the stalled viewer can hold.
    let padding = "x".repeat(16 * 1024);
    let frames: Vec<String> = (1..=2_000u64)
        .map(|seq| format!(r#"{{"type":"state","seq":{seq},"pad":"{padding}"}}"#))
        .collect();
    // Only the publishing is timed (formatting is slow under emulation in the aarch64 job).
    let started = Instant::now();
    for frame in frames {
        hub.publish(frame);
    }
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "publishing must not wait for viewers"
    );

    // The live viewer catches up to the newest frame (older ones may be skipped).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let seq = next_json(&mut live)["seq"].as_u64().unwrap();
        if seq == 2_000 {
            break;
        }
        assert!(Instant::now() < deadline, "live viewer stuck at {seq}");
    }
}

#[test]
fn viewers_beyond_the_limit_are_turned_away() {
    let hub = Hub::new();
    let server = start(&hub);
    let mut viewers: Vec<Client> = (0..MAX_CLIENTS).map(|_| connect(&server)).collect();
    for ws in &mut viewers {
        assert_eq!(next_json(ws)["type"], "hello");
    }
    let mut extra = connect(&server);
    match extra.read() {
        Ok(Message::Close(Some(frame))) => assert_eq!(frame.code, CloseCode::Again),
        other => panic!("expected a close frame, got {other:?}"),
    }

    drop(viewers.pop());
    wait_until("a free slot", || server.client_count() < MAX_CLIENTS);
    let mut again = connect(&server);
    assert_eq!(next_json(&mut again)["type"], "hello");
}

#[test]
fn shutdown_closes_viewers() {
    let hub = Hub::new();
    let server = start(&hub);
    let mut ws = connect(&server);
    assert_eq!(next_json(&mut ws)["type"], "hello");
    server.shutdown();
    match ws.read() {
        Ok(Message::Close(Some(frame))) => assert_eq!(frame.code, CloseCode::Away),
        other => panic!("expected a close frame, got {other:?}"),
    }
}

#[test]
fn hub_hands_out_only_the_newest_frame() {
    let hub = Hub::new();
    assert!(hub.wait_newer(0, Duration::from_millis(1)).is_none());
    hub.publish("a".into());
    hub.publish("b".into());
    let (seq, frame) = hub.wait_newer(0, Duration::from_millis(1)).unwrap();
    assert_eq!((seq, &*frame), (2, "b"));
    assert!(hub.wait_newer(seq, Duration::from_millis(1)).is_none());
    hub.close();
    hub.publish("c".into());
    assert!(hub.wait_newer(seq, Duration::from_secs(1)).is_none());
}

#[test]
fn publish_rate_maps_to_whole_ticks() {
    assert_eq!(sim_source::publish_every(20), 5);
    assert_eq!(sim_source::publish_every(100), 1);
    assert_eq!(sim_source::publish_every(1), 100);
    assert_eq!(sim_source::publish_every(0), 100);
    assert_eq!(sim_source::publish_every(1_000), 1);
}
