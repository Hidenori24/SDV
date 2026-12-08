//! Driver input relay on the car: dead-man timeout, latched E-stop, the gear, and the speed estimate.
//!
//! The speed comes from `sdv_picarx::speed` (#161): a prediction from the commanded throttle,
//! corrected by the front ultrasonic sensor whenever it measures (`add_range`).
//!
//! The gear (ADR-0007): the relay starts in N and returns to N on E-stop; after an E-stop it
//! accepts D or R only once the driver has asked for N again. It passes the requested gear on to
//! the vehicle host, whose VCU engages it. To report the engaged gear and to predict the speed in
//! the right direction, the relay runs the same `step_gear` with the same inputs (the speed it
//! sends and the E-stop).

use std::time::{Duration, Instant};

use sdv_core::model::{step_gear, Gear, GearParams, GearState};
use sdv_picarx::speed::{RangeSample, SpeedEstimate, SpeedEstimator, SpeedParams, SpeedSource};

/// Speed below which the car counts as standing still (m/s).
pub const STATIONARY_SPEED_MPS: f32 = 0.02;
/// Zero throttle must last this long before an update may start.
pub const STATIONARY_HOLD: Duration = Duration::from_secs(2);
/// A fresh measurement within this many m/s of zero counts as standing still (sensor noise).
pub const MEASURED_STATIONARY_MPS: f32 = 0.03;

/// What the relay sends to the vehicle host this cycle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DriveFrame {
    pub throttle: f32,
    pub steer: f32,
    pub estop: bool,
    /// The requested gear; the vehicle host's VCU decides when it engages.
    pub gear: Gear,
}

/// CLOCK_MONOTONIC in nanoseconds (the clock of the sensor's edge timestamps and of the vehicle
/// host's input check).
pub fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes into the provided, valid timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

/// Keeps the latest driver command for the dead-man time, latches E-stop until it is released,
/// and estimates the speed from what it sends.
pub struct DriveRelay {
    deadman: Duration,
    last: Option<(Instant, f32, f32)>,
    estop: bool,
    estimator: SpeedEstimator,
    estimate: SpeedEstimate,
    steer: f32,
    /// The same moment as an `Instant` and as CLOCK_MONOTONIC ns, to place sensor readings.
    anchor: (Instant, u64),
    last_frame_at: Option<Instant>,
    zero_throttle_since: Option<Instant>,
    /// The gear the driver asked for (N at start and after an E-stop).
    requested: Gear,
    /// Set by an E-stop: D or R are refused until the driver asks for N.
    needs_neutral: bool,
    /// The engaged gear, mirrored from the VCU's selection.
    gear: GearState,
}

impl DriveRelay {
    pub fn new(deadman: Duration, max_speed_mps: f32) -> Self {
        Self {
            deadman,
            last: None,
            estop: false,
            estimator: SpeedEstimator::new(SpeedParams {
                max_speed_mps,
                ..SpeedParams::default()
            }),
            estimate: SpeedEstimate {
                speed_mps: 0.0,
                source: SpeedSource::Predicted,
                measured_mps: None,
                range_m: None,
            },
            steer: 0.0,
            anchor: (Instant::now(), monotonic_ns()),
            last_frame_at: None,
            zero_throttle_since: None,
            requested: Gear::N,
            needs_neutral: false,
            gear: GearState::default(),
        }
    }

    /// `at` on the CLOCK_MONOTONIC ns scale of the sensor readings.
    pub fn ns_at(&self, at: Instant) -> u64 {
        let (instant, ns) = self.anchor;
        match at.checked_duration_since(instant) {
            Some(after) => ns + after.as_nanos() as u64,
            None => ns.saturating_sub(instant.duration_since(at).as_nanos() as u64),
        }
    }

    /// An ultrasonic reading (front sensor). Used only while the steering is near straight.
    pub fn add_range(&mut self, sample: RangeSample) -> bool {
        self.estimator.add_range(sample, self.steer)
    }

    pub fn command(&mut self, now: Instant, throttle: f32, steer: f32, estop: bool, gear: Gear) {
        self.estop = estop;
        self.last = Some((now, throttle, steer));
        if estop {
            self.requested = Gear::N;
            self.needs_neutral = true;
        } else if gear == Gear::N {
            self.requested = Gear::N;
            self.needs_neutral = false;
        } else if !self.needs_neutral {
            self.requested = gear;
        }
    }

    /// Forget the driver (for example while an update runs). E-stop stays as it is.
    pub fn release(&mut self) {
        self.last = None;
    }

    pub fn frame(&mut self, now: Instant) -> DriveFrame {
        let (throttle, steer) = match self.last {
            Some((at, throttle, steer))
                if !self.estop && now.duration_since(at) <= self.deadman =>
            {
                (throttle, steer)
            }
            _ => (0.0, 0.0),
        };
        let dt = self
            .last_frame_at
            .map_or(0.0, |at| now.duration_since(at).as_secs_f32());
        self.last_frame_at = Some(now);
        self.steer = steer;
        // The same selection as the VCU, from the speed sent with the previous frame.
        self.gear = step_gear(
            &self.gear,
            self.requested,
            self.estimate.speed_mps,
            self.estop,
            dt,
            &GearParams::default(),
        );
        let direction = if self.gear.gear == self.requested {
            self.gear.gear.direction()
        } else {
            0.0
        };
        let now_ns = self.ns_at(now);
        self.estimator.predict(dt, throttle * direction, now_ns);
        self.estimate = self.estimator.estimate(now_ns);
        if throttle > 0.0 {
            self.zero_throttle_since = None;
        } else if self.zero_throttle_since.is_none() {
            self.zero_throttle_since = Some(now);
        }
        DriveFrame {
            throttle,
            steer,
            estop: self.estop,
            gear: self.requested,
        }
    }

    /// The gear the driver asked for.
    pub fn requested_gear(&self) -> Gear {
        self.requested
    }

    /// The engaged gear. It differs from the requested one while a change waits.
    pub fn engaged_gear(&self) -> Gear {
        self.gear.gear
    }

    pub fn speed(&self) -> f32 {
        self.estimate.speed_mps
    }

    /// The speed with where it came from (measured or predicted) and the distance ahead.
    pub fn speed_estimate(&self) -> SpeedEstimate {
        self.estimate
    }

    pub fn estop(&self) -> bool {
        self.estop
    }

    pub fn is_driving(&self) -> bool {
        self.zero_throttle_since.is_none()
    }

    /// No throttle for [`STATIONARY_HOLD`], and the car stands: by the sensor when it measures (a
    /// measured motion blocks an update even if the prediction says zero), else by the prediction.
    pub fn is_stationary(&self, now: Instant) -> bool {
        let held = self
            .zero_throttle_since
            .is_some_and(|since| now.duration_since(since) >= STATIONARY_HOLD);
        let standing = match self
            .estimator
            .measured_stationary(self.ns_at(now), MEASURED_STATIONARY_MPS)
        {
            Some(measured) => measured,
            None => self.speed() <= STATIONARY_SPEED_MPS,
        };
        held && standing
    }
}

/// One datagram for the vehicle host's input socket (`sdv-picarx` `linux_input`). Only the
/// estimated speed is filled in; position and the rest stay zero.
pub fn input_packet(sequence: u64, sampled_at_ns: u64, frame: DriveFrame, speed: f32) -> String {
    serde_json::json!({
        "sequence": sequence,
        "sampled_at_monotonic_ns": sampled_at_ns,
        "throttle": frame.throttle,
        "brake": 0.0,
        "steer": frame.steer,
        "gear": frame.gear,
        "estop": frame.estop,
        "vehicle": {"t": 0.0, "x": 0.0, "y": 0.0, "yaw": 0.0, "v": speed, "yaw_rate": 0.0, "wheel_omega": 0.0},
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const DEADMAN: Duration = Duration::from_millis(300);

    #[test]
    fn drive_command_expires_after_deadman() {
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        relay.command(t0, 0.3, 0.5, false, Gear::D);
        let held = relay.frame(t0 + Duration::from_millis(290));
        assert_eq!((held.throttle, held.steer), (0.3, 0.5));
        let expired = relay.frame(t0 + Duration::from_millis(310));
        assert_eq!((expired.throttle, expired.steer), (0.0, 0.0));
    }

    #[test]
    fn estop_latches_until_released() {
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        relay.command(t0, 0.3, 0.0, true, Gear::D);
        let frame = relay.frame(t0);
        assert!(frame.estop);
        assert_eq!(frame.throttle, 0.0);
        assert!(
            relay.frame(t0 + Duration::from_secs(5)).estop,
            "latched past the dead-man time"
        );
        relay.command(t0 + Duration::from_secs(5), 0.0, 0.0, false, Gear::D);
        assert!(!relay.frame(t0 + Duration::from_secs(5)).estop);
    }

    /// Hold `throttle` in `gear` for `ms`, one frame every 20 ms.
    fn hold(relay: &mut DriveRelay, from: Instant, ms: u64, throttle: f32, gear: Gear) -> Instant {
        let mut now = from;
        while now < from + Duration::from_millis(ms) {
            relay.command(now, throttle, 0.0, false, gear);
            relay.frame(now);
            now += Duration::from_millis(20);
        }
        now
    }

    #[test]
    fn starts_in_n_and_n_does_not_move() {
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        assert_eq!(relay.requested_gear(), Gear::N);
        hold(&mut relay, t0, 1000, 0.5, Gear::N);
        assert_eq!(relay.engaged_gear(), Gear::N);
        assert_eq!(relay.speed(), 0.0);
    }

    #[test]
    fn reverse_predicts_a_negative_speed() {
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        hold(&mut relay, t0, 2000, 0.4, Gear::R);
        assert_eq!(relay.engaged_gear(), Gear::R);
        assert!((relay.speed() + 0.4).abs() < 0.02, "{}", relay.speed());
    }

    #[test]
    fn d_to_r_waits_for_standstill() {
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        let now = hold(&mut relay, t0, 2000, 0.4, Gear::D);
        // R requested while rolling: D stays engaged, nothing drives, the speed decays.
        let now = hold(&mut relay, now, 300, 0.4, Gear::R);
        assert_eq!(relay.requested_gear(), Gear::R);
        assert_eq!(relay.engaged_gear(), Gear::D);
        assert!(relay.speed() > 0.02);
        let now = hold(&mut relay, now, 4000, 0.4, Gear::R);
        assert_eq!(relay.engaged_gear(), Gear::R);
        hold(&mut relay, now, 2000, 0.4, Gear::R);
        assert!(relay.speed() < -0.3, "{}", relay.speed());
    }

    #[test]
    fn after_an_estop_d_or_r_needs_n_first() {
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        let now = hold(&mut relay, t0, 200, 0.3, Gear::R);
        assert_eq!(relay.engaged_gear(), Gear::R);
        relay.command(now, 0.3, 0.0, true, Gear::R);
        let frame = relay.frame(now);
        assert_eq!((frame.gear, relay.engaged_gear()), (Gear::N, Gear::N));
        // Released, but the screen still asks for R: refused.
        let now = hold(&mut relay, now, 200, 0.3, Gear::R);
        assert_eq!(relay.requested_gear(), Gear::N);
        // N, then R again: accepted.
        let now = hold(&mut relay, now, 40, 0.0, Gear::N);
        hold(&mut relay, now, 200, 0.3, Gear::R);
        assert_eq!(relay.requested_gear(), Gear::R);
        assert_eq!(relay.engaged_gear(), Gear::R);
    }

    #[test]
    fn predicted_speed_follows_the_throttle_and_decays() {
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        let mut now = t0;
        for _ in 0..200 {
            relay.command(now, 0.5, 0.0, false, Gear::D);
            relay.frame(now);
            now += Duration::from_millis(20);
        }
        assert!((relay.speed() - 0.5).abs() < 0.01, "{}", relay.speed());
        assert_eq!(relay.speed_estimate().source, SpeedSource::Predicted);
        for _ in 0..200 {
            relay.frame(now);
            now += Duration::from_millis(20);
        }
        assert!(relay.speed() < 0.001);
    }

    /// Readings of a target `distance(t)` metres ahead every 50 ms, while the driver holds `throttle`.
    fn drive_with_sensor(
        relay: &mut DriveRelay,
        from: Instant,
        ms: u64,
        throttle: f32,
        distance: impl Fn(f32) -> f32,
    ) -> Instant {
        let mut now = from;
        let mut k = 0u64;
        while now < from + Duration::from_millis(ms) {
            relay.command(now, throttle, 0.0, false, Gear::D);
            if k.is_multiple_of(5) {
                let t = now.duration_since(from).as_secs_f32();
                relay.add_range(RangeSample {
                    at_ns: relay.ns_at(now),
                    distance_m: distance(t),
                });
            }
            relay.frame(now);
            now += Duration::from_millis(10);
            k += 1;
        }
        now
    }

    #[test]
    fn a_car_spinning_in_the_air_is_measured_as_standing() {
        // Full throttle, but the distance ahead stays 0.8 m: the tyres turn, the car does not move.
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        let now = drive_with_sensor(&mut relay, t0, 1500, 1.0, |_| 0.8);
        let e = relay.speed_estimate();
        assert_eq!(e.source, SpeedSource::Measured);
        assert!(e.speed_mps < 0.05, "{e:?}");
        assert_eq!(e.range_m, Some(0.8));
        // The driver lets go: after the hold time an update may start (the sensor confirms it).
        let stop = drive_with_sensor(&mut relay, now, 2100, 0.0, |_| 0.8);
        assert!(relay.is_stationary(stop));
    }

    #[test]
    fn measured_motion_blocks_an_update_although_the_prediction_says_zero() {
        // No throttle, but the target comes closer at 0.3 m/s (the car rolls, or is pushed).
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        let now = drive_with_sensor(&mut relay, t0, 2500, 0.0, |t| 1.5 - 0.3 * t);
        assert_eq!(relay.speed_estimate().source, SpeedSource::Measured);
        assert!(!relay.is_stationary(now), "{:?}", relay.speed_estimate());
    }

    #[test]
    fn update_refused_while_moving() {
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        let mut now = t0;
        for _ in 0..50 {
            relay.command(now, 0.3, 0.0, false, Gear::D);
            relay.frame(now);
            now += Duration::from_millis(20);
        }
        assert!(!relay.is_stationary(now));
        let stop = now;
        relay.command(stop, 0.0, 0.0, false, Gear::D); // the driver lets go
        while now < stop + Duration::from_millis(2100) {
            relay.frame(now);
            now += Duration::from_millis(20);
        }
        assert!(relay.speed() <= 0.02, "{}", relay.speed());
        assert!(relay.is_stationary(now));
    }

    #[test]
    fn input_packet_matches_linux_input_schema() {
        let frame = DriveFrame {
            throttle: 0.2,
            steer: -0.1,
            estop: false,
            gear: Gear::R,
        };
        let value: serde_json::Value =
            serde_json::from_str(&input_packet(7, 123, frame, 0.4)).unwrap();
        let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "brake",
                "estop",
                "gear",
                "sampled_at_monotonic_ns",
                "sequence",
                "steer",
                "throttle",
                "vehicle"
            ]
        );
        let mut vehicle: Vec<_> = value["vehicle"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        vehicle.sort();
        assert_eq!(
            vehicle,
            ["t", "v", "wheel_omega", "x", "y", "yaw", "yaw_rate"]
        );
        assert_eq!(value["sequence"], 7);
        assert_eq!(value["gear"], "R");
        assert_eq!(value["vehicle"]["v"], 0.4f32 as f64);
    }
}
