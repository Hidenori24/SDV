//! Read the front ultrasonic sensor and print the distance and the measured speed (#161).
//! Use it to check the wiring before the car agent uses the sensor:
//!
//!   sdv-picarx-ultrasonic --trigger 27 --echo 22              # 10 readings per second until Ctrl+C
//!   sdv-picarx-ultrasonic --trigger 27 --echo 22 --count 20
//!
//! Hold a hand or a box in front of the sensor and move it: the distance should follow, and the
//! speed should be positive while it comes closer. The lines are the GPIO offsets on --chip
//! (default /dev/gpiochip0, the Pi 5 header). Requests only these two lines; nothing else moves.

#[cfg(target_os = "linux")]
fn main() {
    if let Err(message) = run() {
        eprintln!("sdv-picarx-ultrasonic: {message}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("sdv-picarx-ultrasonic: Linux only");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
fn run() -> Result<(), String> {
    use sdv_picarx::linux_ultrasonic::{Error, LinuxUltrasonic};
    use sdv_picarx::speed::{SpeedEstimator, SpeedParams};
    use std::time::{Duration, Instant};

    let mut args = std::env::args().skip(1);
    let (mut chip, mut trigger, mut echo, mut hz, mut count) =
        ("/dev/gpiochip0".to_string(), None, None, 10u32, 0u64);
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--chip" => chip = value()?,
            "--trigger" => trigger = Some(value()?.parse::<u32>().map_err(|e| e.to_string())?),
            "--echo" => echo = Some(value()?.parse::<u32>().map_err(|e| e.to_string())?),
            "--hz" => hz = value()?.parse().map_err(|e| format!("--hz: {e}"))?,
            "--count" => count = value()?.parse().map_err(|e| format!("--count: {e}"))?,
            "-h" | "--help" => {
                println!("usage: sdv-picarx-ultrasonic --trigger N --echo N [--chip PATH] [--hz 1..20] [--count N]");
                return Ok(());
            }
            other => return Err(format!("unknown argument {other} (see --help)")),
        }
    }
    let (trigger, echo) = match (trigger, echo) {
        (Some(t), Some(e)) => (t, e),
        _ => return Err("--trigger and --echo are required (GPIO offsets, see --help)".into()),
    };
    let hz = hz.clamp(1, 20);
    let mut sensor = LinuxUltrasonic::open(&chip, trigger, echo)
        .map_err(|e| format!("cannot open lines {trigger}/{echo} on {chip}: {e:?}"))?;
    let mut estimator = SpeedEstimator::new(SpeedParams::default());
    let start = Instant::now();
    let period = Duration::from_secs_f64(1.0 / f64::from(hz));
    let mut n = 0u64;
    println!("time_s  distance_cm  speed_m_s  source");
    while count == 0 || n < count {
        n += 1;
        let at = Instant::now();
        match sensor.measure() {
            Ok(Some(sample)) => {
                estimator.add_range(sample, 0.0);
                let est = estimator.estimate(sample.at_ns);
                let speed = est
                    .measured_mps
                    .map_or("-".to_string(), |v| format!("{v:+.3}"));
                println!(
                    "{:6.2}  {:11.1}  {speed:>9}  {}",
                    start.elapsed().as_secs_f32(),
                    sample.distance_m * 100.0,
                    est.source.name()
                );
            }
            Ok(None) => println!("{:6.2}  {:>11}", start.elapsed().as_secs_f32(), "out of range"),
            Err(Error::NoEcho) => {
                return Err(format!(
                    "no echo on line {echo} after a trigger on line {trigger}: check the lines (Robot HAT D2/D3), the sensor's cable and power"
                ))
            }
            Err(e) => return Err(format!("{e:?}")),
        }
        if let Some(rest) = period.checked_sub(at.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    Ok(())
}
