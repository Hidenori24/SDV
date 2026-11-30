//! `sdv-twin`: stream SDV vehicle state to browsers on the same network (read-only).

use std::net::TcpListener;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use sdv_twin::protocol::{Hello, Source};
use sdv_twin::{sim_source, Hub, Server};

const USAGE: &str = "\
usage: sdv-twin --source sim [--listen ADDR:PORT] [--rate-hz N]

Streams vehicle state to browsers over WebSocket. Read-only: nothing a browser sends is acted on.

  --source sim        run sdv-core's simulation here (no vehicle needed)
  --listen ADDR:PORT  where to accept browsers (default 127.0.0.1:8765, this machine only;
                      use 0.0.0.0:8765 to accept PCs on the same network)
  --rate-hz N         state frames per second, 1..100 (default 20)";

#[derive(Debug)]
struct Args {
    listen: String,
    rate_hz: u32,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut parsed = Args {
        listen: "127.0.0.1:8765".into(),
        rate_hz: 20,
    };
    let mut source = None;
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--source" => source = Some(value()?),
            "--listen" => parsed.listen = value()?,
            "--rate-hz" => {
                let v = value()?;
                parsed.rate_hz = v
                    .parse()
                    .ok()
                    .filter(|r| (1..=100).contains(r))
                    .ok_or_else(|| format!("--rate-hz must be 1..100, got {v}"))?;
            }
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    match source.as_deref() {
        Some("sim") => Ok(parsed),
        Some(other) => Err(format!(
            "unknown --source {other} (only `sim` exists so far; the vehicle source is issue #193)"
        )),
        None => Err("--source is required".into()),
    }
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
    let listener = match TcpListener::bind(&args.listen) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("sdv-twin: cannot listen on {}: {error}", args.listen);
            return ExitCode::FAILURE;
        }
    };
    let hub = Hub::new();
    let hello = Hello::new(Source::Sim, args.rate_hz).to_json();
    let server = match Server::start(listener, hub.clone(), hello) {
        Ok(server) => server,
        Err(error) => {
            eprintln!("sdv-twin: cannot start: {error}");
            return ExitCode::FAILURE;
        }
    };
    let addr = server.local_addr();
    println!("sdv-twin: source sim, {} frames/s, read-only", args.rate_hz);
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
    // Runs until the process is stopped (Ctrl+C / systemd).
    sim_source::run(&hub, args.rate_hz, &AtomicBool::new(false));
    drop(server);
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::parse_args;

    fn parse(args: &[&str]) -> Result<super::Args, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn source_is_required_and_only_sim_is_known() {
        assert!(parse(&[]).is_err());
        assert!(parse(&["--source", "vehicle"])
            .unwrap_err()
            .contains("#193"));
        let args = parse(&["--source", "sim"]).unwrap();
        assert_eq!(args.listen, "127.0.0.1:8765");
        assert_eq!(args.rate_hz, 20);
    }

    #[test]
    fn rate_is_bounded() {
        assert!(parse(&["--source", "sim", "--rate-hz", "0"]).is_err());
        assert!(parse(&["--source", "sim", "--rate-hz", "101"]).is_err());
        assert_eq!(
            parse(&["--source", "sim", "--rate-hz", "50"])
                .unwrap()
                .rate_hz,
            50
        );
    }
}
