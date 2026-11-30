//! `sdv-twin`: stream SDV vehicle state to browsers on the same network (read-only).

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use sdv_twin::protocol::{Hello, Source};
use sdv_twin::{sim_source, vehicle_source, Hub, Server};

const USAGE: &str = "\
usage: sdv-twin --source sim [--rate-hz N] [--listen ADDR:PORT]
       sdv-twin --source vehicle --vehicle-socket PATH [--listen ADDR:PORT]

Streams vehicle state to browsers over WebSocket. Read-only: nothing a browser sends is acted on.

  --source sim            run sdv-core's simulation here (no vehicle needed)
  --source vehicle        forward what the vehicle host (sdv-picarx) sends to --vehicle-socket
  --vehicle-socket PATH   Unix datagram socket to create; set the same path as telemetry_socket
                          in the sdv-picarx configuration
  --listen ADDR:PORT      where to accept browsers (default 127.0.0.1:8765, this machine only;
                          use 0.0.0.0:8765 to accept PCs on the same network)
  --rate-hz N             simulation frames per second, 1..100 (default 20)";

#[derive(Debug, PartialEq)]
enum SourceArg {
    Sim { rate_hz: u32 },
    Vehicle { socket: PathBuf },
}

#[derive(Debug)]
struct Args {
    listen: String,
    source: SourceArg,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut listen = "127.0.0.1:8765".to_string();
    let (mut source, mut rate_hz, mut socket) = (None, None, None);
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--source" => source = Some(value()?),
            "--listen" => listen = value()?,
            "--vehicle-socket" => socket = Some(PathBuf::from(value()?)),
            "--rate-hz" => {
                let v = value()?;
                rate_hz = Some(
                    v.parse()
                        .ok()
                        .filter(|r| (1..=100).contains(r))
                        .ok_or_else(|| format!("--rate-hz must be 1..100, got {v}"))?,
                );
            }
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let source = match (source.as_deref(), socket, rate_hz) {
        (Some("sim"), None, rate_hz) => SourceArg::Sim {
            rate_hz: rate_hz.unwrap_or(20),
        },
        (Some("sim"), Some(_), _) => return Err("--vehicle-socket is for --source vehicle".into()),
        (Some("vehicle"), Some(socket), None) => SourceArg::Vehicle { socket },
        (Some("vehicle"), None, _) => return Err("--source vehicle needs --vehicle-socket".into()),
        (Some("vehicle"), Some(_), Some(_)) => {
            return Err("--rate-hz is for --source sim (the vehicle host sets its own rate)".into())
        }
        (Some(other), _, _) => return Err(format!("unknown --source {other} (sim or vehicle)")),
        (None, _, _) => return Err("--source is required".into()),
    };
    Ok(Args { listen, source })
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            if !message.is_empty() {
                eprintln!("sdv-twin: {message}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    // Bind the vehicle socket first, so a bad path fails before anything listens on the network.
    let vehicle_socket = match &args.source {
        SourceArg::Vehicle { socket } => match vehicle_source::bind(socket) {
            Ok(bound) => Some(bound),
            Err(error) => {
                eprintln!(
                    "sdv-twin: cannot create the vehicle socket {}: {error}",
                    socket.display()
                );
                return ExitCode::FAILURE;
            }
        },
        SourceArg::Sim { .. } => None,
    };
    let listener = match TcpListener::bind(&args.listen) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("sdv-twin: cannot listen on {}: {error}", args.listen);
            return ExitCode::FAILURE;
        }
    };
    let hub = Hub::new();
    let hello = match &args.source {
        SourceArg::Sim { rate_hz } => Hello::new(Source::Sim, *rate_hz),
        SourceArg::Vehicle { .. } => Hello::new(Source::Vehicle, vehicle_source::NOMINAL_RATE_HZ),
    };
    let server = match Server::start(listener, hub.clone(), hello.to_json()) {
        Ok(server) => server,
        Err(error) => {
            eprintln!("sdv-twin: cannot start: {error}");
            return ExitCode::FAILURE;
        }
    };
    let addr = server.local_addr();
    match &args.source {
        SourceArg::Sim { rate_hz } => {
            println!("sdv-twin: source sim, {rate_hz} frames/s, read-only")
        }
        SourceArg::Vehicle { socket } => println!(
            "sdv-twin: source vehicle (receiving on {}), read-only",
            socket.display()
        ),
    }
    println!("sdv-twin: listening on ws://{addr}/");
    if addr.ip().is_unspecified() {
        if let Ok(host) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
            println!(
                "sdv-twin: from a PC on the same network: ws://{}.local:{}/",
                host.trim(),
                addr.port()
            );
        }
    } else if addr.ip().is_loopback() {
        println!(
            "sdv-twin: only this machine can connect (use --listen 0.0.0.0:{} for other PCs)",
            addr.port()
        );
    }
    // Both sources run until the process is stopped (Ctrl+C / systemd).
    let running = AtomicBool::new(false);
    let status = match (&args.source, vehicle_socket) {
        (SourceArg::Sim { rate_hz }, _) => {
            sim_source::run(&hub, *rate_hz, &running);
            ExitCode::SUCCESS
        }
        (SourceArg::Vehicle { .. }, Some(socket)) => {
            match vehicle_source::run(&socket, &hub, &running) {
                Ok(_) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("sdv-twin: vehicle socket failed: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        (SourceArg::Vehicle { .. }, None) => unreachable!("bound above"),
    };
    drop(server);
    status
}

#[cfg(test)]
mod tests {
    use super::{parse_args, SourceArg};
    use std::path::PathBuf;

    fn parse(args: &[&str]) -> Result<super::Args, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn sim_source_defaults() {
        assert!(parse(&[]).is_err());
        let args = parse(&["--source", "sim"]).unwrap();
        assert_eq!(args.listen, "127.0.0.1:8765");
        assert_eq!(args.source, SourceArg::Sim { rate_hz: 20 });
        assert!(parse(&["--source", "replay"]).is_err());
    }

    #[test]
    fn vehicle_source_needs_its_socket_and_takes_no_rate() {
        assert!(parse(&["--source", "vehicle"])
            .unwrap_err()
            .contains("--vehicle-socket"));
        let args = parse(&["--source", "vehicle", "--vehicle-socket", "/run/x.sock"]).unwrap();
        assert_eq!(
            args.source,
            SourceArg::Vehicle {
                socket: PathBuf::from("/run/x.sock")
            }
        );
        assert!(parse(&[
            "--source",
            "vehicle",
            "--vehicle-socket",
            "/s",
            "--rate-hz",
            "5"
        ])
        .is_err());
        assert!(parse(&["--source", "sim", "--vehicle-socket", "/s"]).is_err());
    }

    #[test]
    fn rate_is_bounded() {
        assert!(parse(&["--source", "sim", "--rate-hz", "0"]).is_err());
        assert!(parse(&["--source", "sim", "--rate-hz", "101"]).is_err());
        assert_eq!(
            parse(&["--source", "sim", "--rate-hz", "50"])
                .unwrap()
                .source,
            SourceArg::Sim { rate_hz: 50 }
        );
    }
}
