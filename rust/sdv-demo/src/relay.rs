//! Driver input relay on the car: dead-man timeout, latched E-stop, and the speed estimate.

use std::time::{Duration, Instant};

/// Speed below which the car counts as standing still (m/s).
pub const STATIONARY_SPEED_MPS: f32 = 0.02;
/// Zero throttle must last this long before an update may start.
pub const STATIONARY_HOLD: Duration = Duration::from_secs(2);
/// Time constant of the open-loop speed estimate (s).
const SPEED_TIME_CONSTANT_S: f32 = 0.5;

/// What the relay sends to the vehicle host this cycle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DriveFrame {
    pub throttle: f32,
    pub steer: f32,
    pub estop: bool,
}

/// Open-loop speed estimate from the commanded throttle. The PiCar-X has no wheel encoder:
/// this is a model, not a measurement.
pub struct SpeedEstimate {
    max_speed_mps: f32,
    speed: f32,
}

impl SpeedEstimate {
    pub fn new(max_speed_mps: f32) -> Self {
        Self {
            max_speed_mps,
            speed: 0.0,
        }
    }

    pub fn step(&mut self, dt_s: f32, throttle: f32) -> f32 {
        let target = self.max_speed_mps * throttle.clamp(0.0, 1.0);
        let alpha = (dt_s / SPEED_TIME_CONSTANT_S).clamp(0.0, 1.0);
        self.speed += (target - self.speed) * alpha;
        self.speed
    }

    pub fn speed(&self) -> f32 {
        self.speed
    }
}

/// Keeps the latest driver command for the dead-man time, latches E-stop until it is released,
/// and estimates the speed from what it sends.
pub struct DriveRelay {
    deadman: Duration,
    last: Option<(Instant, f32, f32)>,
    estop: bool,
    estimate: SpeedEstimate,
    last_frame_at: Option<Instant>,
    zero_throttle_since: Option<Instant>,
}

impl DriveRelay {
    pub fn new(deadman: Duration, max_speed_mps: f32) -> Self {
        Self {
            deadman,
            last: None,
            estop: false,
            estimate: SpeedEstimate::new(max_speed_mps),
            last_frame_at: None,
            zero_throttle_since: None,
        }
    }

    pub fn command(&mut self, now: Instant, throttle: f32, steer: f32, estop: bool) {
        self.estop = estop;
        self.last = Some((now, throttle, steer));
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
        self.estimate.step(dt, throttle);
        if throttle > 0.0 {
            self.zero_throttle_since = None;
        } else if self.zero_throttle_since.is_none() {
            self.zero_throttle_since = Some(now);
        }
        DriveFrame {
            throttle,
            steer,
            estop: self.estop,
        }
    }

    pub fn speed(&self) -> f32 {
        self.estimate.speed()
    }

    pub fn estop(&self) -> bool {
        self.estop
    }

    pub fn is_driving(&self) -> bool {
        self.zero_throttle_since.is_none()
    }

    pub fn is_stationary(&self, now: Instant) -> bool {
        self.zero_throttle_since
            .is_some_and(|since| now.duration_since(since) >= STATIONARY_HOLD)
            && self.speed() <= STATIONARY_SPEED_MPS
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
        relay.command(t0, 0.3, 0.5, false);
        let held = relay.frame(t0 + Duration::from_millis(290));
        assert_eq!((held.throttle, held.steer), (0.3, 0.5));
        let expired = relay.frame(t0 + Duration::from_millis(310));
        assert_eq!((expired.throttle, expired.steer), (0.0, 0.0));
    }

    #[test]
    fn estop_latches_until_released() {
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        relay.command(t0, 0.3, 0.0, true);
        let frame = relay.frame(t0);
        assert!(frame.estop);
        assert_eq!(frame.throttle, 0.0);
        assert!(
            relay.frame(t0 + Duration::from_secs(5)).estop,
            "latched past the dead-man time"
        );
        relay.command(t0 + Duration::from_secs(5), 0.0, 0.0, false);
        assert!(!relay.frame(t0 + Duration::from_secs(5)).estop);
    }

    #[test]
    fn speed_estimate_decays_to_zero() {
        let mut estimate = SpeedEstimate::new(1.0);
        for _ in 0..200 {
            estimate.step(0.02, 0.5);
        }
        assert!(
            (estimate.speed() - 0.5).abs() < 0.01,
            "{}",
            estimate.speed()
        );
        for _ in 0..200 {
            estimate.step(0.02, 0.0);
        }
        assert!(estimate.speed() < 0.001);
    }

    #[test]
    fn update_refused_while_moving() {
        let t0 = Instant::now();
        let mut relay = DriveRelay::new(DEADMAN, 1.0);
        let mut now = t0;
        for _ in 0..50 {
            relay.command(now, 0.3, 0.0, false);
            relay.frame(now);
            now += Duration::from_millis(20);
        }
        assert!(!relay.is_stationary(now));
        let stop = now;
        relay.command(stop, 0.0, 0.0, false); // the driver lets go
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
        assert_eq!(value["vehicle"]["v"], 0.4f32 as f64);
    }
}
