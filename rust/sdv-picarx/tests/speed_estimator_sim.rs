//! The speed estimator against `sdv-core`'s vehicle model (issue #161: a simulator-side check that
//! runs in CI). The car drives straight at a wall; a simulated ultrasonic sensor reads the distance
//! every 50 ms with ±1 cm noise. The estimator's own prediction is deliberately wrong (it thinks
//! full throttle gives 0.5 m/s), so the tests show what the measurement adds.

use sdv_core::model::{
    compute_brake_decel, compute_drive_accel, step_vehicle, BrakeParams, EngineParams,
    VehicleParams, VehicleState,
};
use sdv_picarx::speed::{RangeSample, SpeedEstimator, SpeedParams, SpeedSource};

const DT: f32 = 0.01;
const WALL_X_M: f32 = 1.8;

/// Deterministic noise in [-amplitude, amplitude] (no external crates, same every run).
struct Noise(u64);
impl Noise {
    fn next(&mut self, amplitude: f32) -> f32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let unit = ((self.0 >> 33) as f32) / ((1u64 << 31) as f32); // 0..1
        (unit * 2.0 - 1.0) * amplitude
    }
}

struct Run {
    true_v: Vec<f32>,
    estimate: Vec<(f32, SpeedSource)>,
    stationary: Vec<Option<bool>>,
}

/// Drive with `throttle(t)`. `wheels_on_ground` false: the plant does not move (tyres in the air)
/// while the commands and the prediction behave as if it did.
fn run(seconds: f32, throttle: impl Fn(f32) -> f32, wheels_on_ground: bool) -> Run {
    run_from(0.0, seconds, throttle, wheels_on_ground)
}

/// Like `run`, starting at `start_x`. A negative throttle reverses (gear R, ADR-0007).
fn run_from(
    start_x: f32,
    seconds: f32,
    throttle: impl Fn(f32) -> f32,
    wheels_on_ground: bool,
) -> Run {
    let (engine, brake, vehicle) = (
        EngineParams::default(),
        BrakeParams::default(),
        VehicleParams {
            max_speed_mps: 1.0,
            ..VehicleParams::default()
        },
    );
    let mut s = VehicleState {
        x: start_x,
        ..VehicleState::default()
    };
    let mut est = SpeedEstimator::new(SpeedParams::default());
    let mut noise = Noise(7);
    let mut out = Run {
        true_v: vec![],
        estimate: vec![],
        stationary: vec![],
    };
    let steps = (seconds / DT) as u64;
    for i in 0..steps {
        let t = i as f32 * DT;
        let th = throttle(t);
        if wheels_on_ground {
            let drive = compute_drive_accel(th.abs(), false, &engine) * th.signum();
            let br = compute_brake_decel(if th != 0.0 { 0.0 } else { 0.3 }, false, &brake);
            s = step_vehicle(&s, DT, drive, br, 0.0, false, &vehicle);
        }
        let now_ns = (t * 1e9) as u64;
        est.predict(DT, th, now_ns);
        if i % 5 == 0 {
            let distance = WALL_X_M - s.x + noise.next(0.01);
            est.add_range(
                RangeSample {
                    at_ns: now_ns,
                    distance_m: (distance * 1000.0).round() / 1000.0,
                },
                0.0,
            );
        }
        let e = est.estimate(now_ns);
        out.true_v.push(s.v);
        out.estimate.push((e.speed_mps, e.source));
        out.stationary.push(est.measured_stationary(now_ns, 0.05));
    }
    out
}

#[test]
fn the_measurement_tracks_the_real_speed_although_the_model_is_wrong() {
    // Accelerate, hold, coast to a stop well before the wall.
    let r = run(4.0, |t| if t < 1.5 { 0.3 } else { 0.0 }, true);
    // Right after the throttle is cut (1.5 s) the car goes from speeding up to braking at once.
    // No fit over past samples can follow that kink immediately: allow more there, and measure it.
    let cut = (1.5 / DT) as usize;
    let after_cut = cut..cut + (0.4 / DT) as usize;
    let (mut worst_steady, mut worst_cut, mut sum) = (0.0f32, 0.0f32, 0.0f32);
    for i in 100..r.true_v.len() {
        let (v, source) = r.estimate[i];
        assert_eq!(
            source,
            SpeedSource::Measured,
            "step {i}: the wall is in range"
        );
        let err = (v - r.true_v[i]).abs();
        if after_cut.contains(&i) {
            worst_cut = worst_cut.max(err);
        } else {
            worst_steady = worst_steady.max(err);
        }
        sum += err;
    }
    let mean = sum / (r.true_v.len() - 100) as f32;
    eprintln!("worst {worst_steady:.3} (0.4 s after the cut: {worst_cut:.3}), mean {mean:.3}");
    // The prediction alone would be 0.15 m/s (it thinks full throttle is 0.5 m/s), the plant ~0.8.
    assert!(mean < 0.06, "mean error {mean}");
    assert!(
        worst_steady < 0.15,
        "away from the cut, worst {worst_steady}"
    );
    assert!(worst_cut < 0.3, "just after the cut, worst {worst_cut}");
    let peak = r.true_v.iter().cloned().fold(0.0, f32::max);
    assert!(peak > 0.5, "the plant really moved: {peak}");
}

#[test]
fn spinning_in_the_air_is_reported_as_standing_still() {
    // Full throttle for 2 s, but the plant does not move: the distance stays the same.
    let r = run(2.0, |_| 1.0, false);
    let (v, source) = *r.estimate.last().unwrap();
    assert_eq!(source, SpeedSource::Measured);
    assert!(v < 0.05, "measured, not predicted: {v}");
    assert_eq!(*r.stationary.last().unwrap(), Some(true));
}

#[test]
fn moving_is_not_called_standing_still() {
    let r = run(2.0, |_| 0.4, true);
    let moving_steps = r
        .stationary
        .iter()
        .zip(&r.true_v)
        .filter(|(_, v)| **v > 0.2)
        .collect::<Vec<_>>();
    assert!(!moving_steps.is_empty());
    for (stationary, v) in moving_steps {
        assert_ne!(
            *stationary,
            Some(true),
            "at {v} m/s the car must not count as standing"
        );
    }
}

#[test]
fn reversing_away_from_the_wall_reads_negative() {
    // Start 0.6 m from the wall and reverse: the distance grows.
    let r = run_from(WALL_X_M - 0.6, 1.5, |_| -0.3, true);
    let (v, source) = *r.estimate.last().unwrap();
    let true_v = *r.true_v.last().unwrap();
    assert!(true_v < -0.3, "the plant reversed: {true_v}");
    assert_eq!(source, SpeedSource::Measured);
    assert!((v - true_v).abs() < 0.1, "estimate {v}, true {true_v}");
    // Never reads as moving forwards while reversing.
    assert!(r.estimate.iter().all(|(v, _)| *v <= 0.0));
}
