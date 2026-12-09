//! State source that runs `sdv-core`'s simulation on the relay host, so the whole path from the
//! Pi to the browser can be tried without the vehicle.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use sdv_core::rte::DriverInput;
use sdv_core::sim::{Row, Sim};

use crate::control::{Control, Input};
use crate::protocol::StateFrame;
use crate::Hub;

const CYCLE: Duration = Duration::from_millis(10);
/// The built-in demo scenario ends at 7 s; restart a little after the car has stopped.
pub const LOOP_AFTER_S: f32 = 10.0;

/// Ticks between published frames for a requested rate (at least 1, at most every tick).
pub fn publish_every(rate_hz: u32) -> u64 {
    (100 / u64::from(rate_hz.clamp(1, 100))).max(1)
}

fn new_sim() -> Sim {
    let mut sim = Sim::new();
    sim.set_use_scenario(true);
    sim
}

/// Run the demo scenario in a loop in real time and publish frames to `hub` until `stop` is set.
pub fn run(hub: &Hub, rate_hz: u32, stop: &AtomicBool) {
    run_with_control(hub, rate_hz, stop, None);
}

/// Like [`run`], but a browser holding control (ADR-0006) drives the simulation:
/// - until the first claim, the demo scenario loops as in [`run`];
/// - every claim resets the simulation, so the browser's and this one start from the same state,
///   and holds it at t = 0 until the holder's first driving request: the browser starts its clock
///   when it sends that request, so each later request lands at about the same simulated time on
///   both sides (only the link's jitter remains, not the claim's round trip);
/// - while the holder's latest request is fresh, it is the driver input (and E-stop request);
/// - otherwise (released, disconnected, deadman) the input is zero and E-stop is requested.
pub fn run_with_control(hub: &Hub, rate_hz: u32, stop: &AtomicBool, control: Option<&Control>) {
    let every = publish_every(rate_hz);
    let mut sim = new_sim();
    let (mut tick, mut seq, mut epoch) = (0u64, 0u64, 0u64);
    // After a claim, the reset state is held (not stepped) until the first driving request.
    let mut held: Option<Row> = None;
    let start = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        let (input, claim_epoch) =
            control.map_or((Input::Unclaimed, 0), |c| c.input(Instant::now()));
        if claim_epoch != epoch {
            epoch = claim_epoch;
            sim = Sim::new(); // driven from now on: no scenario
            held = Some(sim.step_10ms());
        }
        if matches!(input, Input::Active { .. }) {
            held = None;
        }
        let used = match input {
            Input::Unclaimed => None,
            Input::Active { command, seq } => {
                *sim.input_mut() = DriverInput {
                    throttle: command.throttle,
                    brake: command.brake,
                    steer: command.steer,
                    gear: command.gear_or_d(),
                };
                sim.set_estop_request(command.estop);
                Some(seq)
            }
            Input::Stop => {
                *sim.input_mut() = DriverInput::default();
                sim.set_estop_request(true);
                None
            }
        };
        let row = match held {
            Some(row) => row, // t stays at the start until the browser drives
            None => sim.step_10ms(),
        };
        tick += 1;
        if tick % every == 0 {
            seq += 1;
            hub.publish(
                StateFrame::from_row(seq, tick, &row)
                    .with_control_seq(used)
                    .to_json(),
            );
        }
        if input == Input::Unclaimed && row.state.t >= LOOP_AFTER_S {
            sim = new_sim();
        }
        // Absolute schedule: a late cycle does not shift the following ones.
        let next = start + CYCLE * u32::try_from(tick).unwrap_or(u32::MAX);
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            thread::sleep(wait);
        }
    }
}

/// Start [`run_with_control`] on its own thread.
pub fn spawn(
    hub: Arc<Hub>,
    rate_hz: u32,
    stop: Arc<AtomicBool>,
    control: Option<Arc<Control>>,
) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("sdv-twin-sim".into())
        .spawn(move || run_with_control(&hub, rate_hz, &stop, control.as_deref()))
}
