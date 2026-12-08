//! Speed estimate for the PiCar-X from what it was told to do and what its ultrasonic sensor sees
//! (issue #161, option A: no extra hardware).
//!
//! The PiCar-X has no wheel encoder. Two sources are combined:
//!
//! - **Prediction**: a first-order lag from the commanded drive towards
//!   `max_speed_mps * drive` (the same model the car agent used before). The drive is signed: the
//!   throttle times the gear's direction, so reversing predicts a negative speed (ADR-0007). It never knows whether
//!   the car really moves: with the tyres off the ground it predicts motion while the car stands.
//! - **Measurement**: the front ultrasonic sensor gives the distance to whatever is ahead. While
//!   driving straight towards something within range, the distance falls at the car's speed over the
//!   ground. A least-squares line through the last samples gives that closing speed. Reversing away
//!   from it, the distance grows and the measured speed is negative.
//!
//! When a fresh measurement exists it dominates, and the prediction is pulled towards it so it does
//! not drift. Otherwise the prediction is reported as such. Callers must show the source: a
//! predicted speed is not evidence that the car stands still or moves.
//!
//! What the measurement cannot see: turning (the distance changes because the car rotates), nothing
//! within range ahead, or an obstacle that moves. Those samples are not used.

use std::collections::VecDeque;

/// One ultrasonic reading: when it was taken (monotonic ns) and the distance to the target (m).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RangeSample {
    pub at_ns: u64,
    pub distance_m: f32,
}

/// Where a speed value comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeedSource {
    /// A fresh ultrasonic measurement was used.
    Measured,
    /// Only the model of the commands was available.
    Predicted,
}

impl SpeedSource {
    pub fn name(self) -> &'static str {
        match self {
            SpeedSource::Measured => "measured",
            SpeedSource::Predicted => "predicted",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpeedParams {
    /// Speed at full throttle (m/s) for the prediction.
    pub max_speed_mps: f32,
    /// Time constant of the prediction (s).
    pub time_constant_s: f32,
    /// Samples older than this (s) leave the regression window.
    pub window_s: f32,
    /// Fewest samples, and shortest time span (s), for a measurement.
    pub min_samples: usize,
    pub min_span_s: f32,
    /// Readings outside this range are ignored (no target, or too close to trust).
    pub min_range_m: f32,
    pub max_range_m: f32,
    /// A jump larger than this between consecutive readings means another target: start over.
    pub max_jump_m: f32,
    /// Above this |steer| (normalised driver input) the distance also changes by turning.
    pub max_steer_for_measurement: f32,
    /// A measurement older than this (s) is no longer used.
    pub measurement_stale_s: f32,
    /// Weight of the measurement in the fused value (0..1).
    pub measurement_weight: f32,
}

impl Default for SpeedParams {
    fn default() -> Self {
        Self {
            max_speed_mps: 0.5,
            time_constant_s: 0.5,
            window_s: 0.5,
            min_samples: 4,
            min_span_s: 0.15,
            min_range_m: 0.03,
            max_range_m: 2.0,
            max_jump_m: 0.15,
            max_steer_for_measurement: 0.25,
            measurement_stale_s: 0.3,
            measurement_weight: 0.8,
        }
    }
}

/// The current estimate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpeedEstimate {
    /// Speed over the ground (m/s), negative while reversing.
    pub speed_mps: f32,
    pub source: SpeedSource,
    /// The last measured closing speed (m/s) while it is fresh: negative while reversing (or, near
    /// standstill, from noise).
    pub measured_mps: Option<f32>,
    /// The last distance ahead (m) while it is fresh.
    pub range_m: Option<f32>,
}

pub struct SpeedEstimator {
    params: SpeedParams,
    predicted: f32,
    window: VecDeque<RangeSample>,
    measured: Option<(f32, u64)>,
    last_range: Option<RangeSample>,
}

impl SpeedEstimator {
    pub fn new(params: SpeedParams) -> Self {
        Self {
            params,
            predicted: 0.0,
            window: VecDeque::new(),
            measured: None,
            last_range: None,
        }
    }

    pub fn params(&self) -> &SpeedParams {
        &self.params
    }

    /// Advance the prediction by `dt_s` with the drive actually sent, in -1..=1: the throttle times
    /// the gear's direction (negative backwards), 0 while stopped or in N.
    pub fn predict(&mut self, dt_s: f32, drive: f32, now_ns: u64) {
        let target = self.params.max_speed_mps * drive.clamp(-1.0, 1.0);
        let alpha = (dt_s / self.params.time_constant_s.max(1e-3)).clamp(0.0, 1.0);
        self.predicted += (target - self.predicted) * alpha;
        // A fresh measurement keeps the prediction honest (no drift while the tyres spin in the air).
        if let Some((measured, _)) = self.fresh_measurement(now_ns) {
            let w = self.params.measurement_weight;
            self.predicted =
                w * same_direction(measured, self.predicted) + (1.0 - w) * self.predicted;
        }
    }

    /// Add an ultrasonic reading. `steer` is the normalised steering command at that time.
    /// Returns whether the reading was used.
    pub fn add_range(&mut self, sample: RangeSample, steer: f32) -> bool {
        let p = self.params;
        let usable = sample.distance_m.is_finite()
            && sample.distance_m >= p.min_range_m
            && sample.distance_m <= p.max_range_m
            && steer.abs() <= p.max_steer_for_measurement;
        if !usable {
            self.window.clear();
            return false;
        }
        if let Some(prev) = self.window.back() {
            if sample.at_ns <= prev.at_ns
                || (sample.distance_m - prev.distance_m).abs() > p.max_jump_m
            {
                self.window.clear();
            }
        }
        self.window.push_back(sample);
        self.last_range = Some(sample);
        let oldest_allowed = sample.at_ns.saturating_sub(secs_to_ns(p.window_s));
        while self
            .window
            .front()
            .is_some_and(|s| s.at_ns < oldest_allowed)
        {
            self.window.pop_front();
        }
        if let Some(slope) = self.slope() {
            // The distance falls while the car moves forward: speed = -d(distance)/dt.
            self.measured = Some((-slope, sample.at_ns));
        }
        true
    }

    /// Rate of change of the distance (m/s) at the newest sample, if the window is long enough.
    ///
    /// A straight line through the window gives the average over the window, which lags while the
    /// car speeds up or brakes. With enough samples a parabola is fitted instead and its slope is
    /// taken at the newest sample; with few samples the straight line is used.
    fn slope(&self) -> Option<f32> {
        let p = &self.params;
        let n = self.window.len();
        if n < p.min_samples {
            return None;
        }
        let t0 = self.window.front()?.at_ns;
        let t_end = (self.window.back()?.at_ns - t0) as f64 / 1e9;
        if t_end < f64::from(p.min_span_s) {
            return None;
        }
        // Times relative to the newest sample (<= 0), so the slope at 0 is the coefficient b.
        let points: Vec<(f64, f64)> = self
            .window
            .iter()
            .map(|s| ((s.at_ns - t0) as f64 / 1e9 - t_end, f64::from(s.distance_m)))
            .collect();
        if n >= QUADRATIC_MIN_SAMPLES {
            if let Some((_, b, _)) = fit_quadratic(&points) {
                return Some(b as f32);
            }
        }
        fit_line(&points).map(|(_, b)| b as f32)
    }

    fn fresh_measurement(&self, now_ns: u64) -> Option<(f32, u64)> {
        self.measured.filter(|(_, at)| {
            now_ns.saturating_sub(*at) <= secs_to_ns(self.params.measurement_stale_s)
        })
    }

    /// The estimate at `now_ns`.
    pub fn estimate(&self, now_ns: u64) -> SpeedEstimate {
        let fresh_range = self.last_range.filter(|r| {
            now_ns.saturating_sub(r.at_ns) <= secs_to_ns(self.params.measurement_stale_s)
        });
        match self.fresh_measurement(now_ns) {
            Some((measured, _)) => {
                let w = self.params.measurement_weight;
                SpeedEstimate {
                    speed_mps: same_direction(
                        w * measured + (1.0 - w) * self.predicted,
                        self.predicted,
                    ),
                    source: SpeedSource::Measured,
                    measured_mps: Some(measured),
                    range_m: fresh_range.map(|r| r.distance_m),
                }
            }
            None => SpeedEstimate {
                speed_mps: self.predicted,
                source: SpeedSource::Predicted,
                measured_mps: None,
                range_m: fresh_range.map(|r| r.distance_m),
            },
        }
    }

    /// Whether a fresh measurement says the car stands still (|closing speed| <= `threshold`).
    /// `None` when there is no fresh measurement: then nothing is known.
    pub fn measured_stationary(&self, now_ns: u64, threshold_mps: f32) -> Option<bool> {
        self.fresh_measurement(now_ns)
            .map(|(measured, _)| measured.abs() <= threshold_mps)
    }
}

/// `value` limited to the direction the car was driven in (that of `reference`): noise near
/// standstill must not read as moving the other way. Reversing (`reference` < 0) keeps it <= 0.
fn same_direction(value: f32, reference: f32) -> f32 {
    if reference < 0.0 {
        value.min(0.0)
    } else {
        value.max(0.0)
    }
}

/// From this many samples on, the slope comes from a parabola (less lag while accelerating).
const QUADRATIC_MIN_SAMPLES: usize = 6;

/// Least squares `y = a + b x`.
fn fit_line(points: &[(f64, f64)]) -> Option<(f64, f64)> {
    let n = points.len() as f64;
    let (mx, my) = points
        .iter()
        .fold((0.0, 0.0), |(sx, sy), (x, y)| (sx + x, sy + y));
    let (mx, my) = (mx / n, my / n);
    let (mut num, mut den) = (0.0, 0.0);
    for (x, y) in points {
        num += (x - mx) * (y - my);
        den += (x - mx) * (x - mx);
    }
    (den > 0.0).then(|| (my - num / den * mx, num / den))
}

/// Least squares `y = a + b x + c x^2` (normal equations, Cramer's rule).
fn fit_quadratic(points: &[(f64, f64)]) -> Option<(f64, f64, f64)> {
    let (mut s, mut sy) = ([0.0f64; 5], [0.0f64; 3]);
    for (x, y) in points {
        let mut xp = 1.0;
        for (k, sk) in s.iter_mut().enumerate() {
            *sk += xp;
            if k < 3 {
                sy[k] += xp * y;
            }
            xp *= x;
        }
    }
    let m = [[s[0], s[1], s[2]], [s[1], s[2], s[3]], [s[2], s[3], s[4]]];
    let det = |m: &[[f64; 3]; 3]| {
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    };
    let d = det(&m);
    if d.abs() < 1e-18 {
        return None;
    }
    let with = |col: usize| {
        let mut r = m;
        for (row, value) in r.iter_mut().zip(sy) {
            row[col] = value;
        }
        det(&r) / d
    };
    Some((with(0), with(1), with(2)))
}

fn secs_to_ns(s: f32) -> u64 {
    (f64::from(s.max(0.0)) * 1e9) as u64
}

/// Distance (m) from the echo pulse width of an HC-SR04-style sensor: sound travels there and back.
pub fn echo_to_distance_m(rise_ns: u64, fall_ns: u64) -> Option<f32> {
    const SPEED_OF_SOUND_MPS: f64 = 343.0; // at about 20 °C
    let width = fall_ns.checked_sub(rise_ns)?;
    Some((width as f64 / 1e9 * SPEED_OF_SOUND_MPS / 2.0) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    fn feed_wall(e: &mut SpeedEstimator, start_m: f32, speed: f32, from_ms: u64, to_ms: u64) {
        let mut t = from_ms;
        while t <= to_ms {
            let d = start_m - speed * ((t - from_ms) as f32 / 1000.0);
            e.add_range(
                RangeSample {
                    at_ns: t * MS,
                    distance_m: d,
                },
                0.0,
            );
            t += 50;
        }
    }

    #[test]
    fn echo_width_gives_distance() {
        // 5.831 ms there and back at 343 m/s is 1.0 m.
        let d = echo_to_distance_m(0, 5_831_000).unwrap();
        assert!((d - 1.0).abs() < 0.001, "{d}");
        assert_eq!(echo_to_distance_m(10, 5), None);
    }

    #[test]
    fn approaching_a_wall_is_measured() {
        let mut e = SpeedEstimator::new(SpeedParams::default());
        feed_wall(&mut e, 1.5, 0.4, 0, 500);
        let est = e.estimate(500 * MS);
        assert_eq!(est.source, SpeedSource::Measured);
        assert!((est.measured_mps.unwrap() - 0.4).abs() < 0.01, "{est:?}");
    }

    #[test]
    fn spinning_in_the_air_is_seen_as_standing() {
        // Throttle says 0.5 m/s, but the distance ahead does not change.
        let mut e = SpeedEstimator::new(SpeedParams::default());
        let mut t = 0;
        while t <= 2000 {
            e.predict(0.05, 1.0, t * MS);
            e.add_range(
                RangeSample {
                    at_ns: t * MS,
                    distance_m: 0.8,
                },
                0.0,
            );
            t += 50;
        }
        let est = e.estimate(2000 * MS);
        assert_eq!(est.source, SpeedSource::Measured);
        assert!(est.speed_mps < 0.02, "{est:?}");
        assert_eq!(e.measured_stationary(2000 * MS, 0.03), Some(true));
    }

    #[test]
    fn without_a_target_only_the_prediction_is_reported() {
        let mut e = SpeedEstimator::new(SpeedParams::default());
        let mut t = 0;
        while t <= 2000 {
            e.predict(0.05, 1.0, t * MS);
            assert!(!e.add_range(
                RangeSample {
                    at_ns: t * MS,
                    distance_m: 3.5
                },
                0.0
            ));
            t += 50;
        }
        let est = e.estimate(2000 * MS);
        assert_eq!(est.source, SpeedSource::Predicted);
        assert!(est.speed_mps > 0.45, "{est:?}");
        assert_eq!(e.measured_stationary(2000 * MS, 0.03), None);
    }

    #[test]
    fn turning_and_jumps_do_not_count_as_speed() {
        let mut e = SpeedEstimator::new(SpeedParams::default());
        for i in 0..10u64 {
            assert!(!e.add_range(
                RangeSample {
                    at_ns: i * 50 * MS,
                    distance_m: 1.0 - 0.02 * i as f32
                },
                0.8
            ));
        }
        assert_eq!(e.estimate(450 * MS).source, SpeedSource::Predicted);
        // Another object comes into view: the window starts over instead of reporting 6 m/s.
        feed_wall(&mut e, 1.0, 0.0, 500, 800);
        e.add_range(
            RangeSample {
                at_ns: 850 * MS,
                distance_m: 0.7,
            },
            0.0,
        );
        let measured = e.estimate(850 * MS).measured_mps.unwrap_or(0.0);
        assert!(measured.abs() < 0.05, "{measured}");
    }

    #[test]
    fn a_measurement_goes_stale() {
        let mut e = SpeedEstimator::new(SpeedParams::default());
        feed_wall(&mut e, 1.5, 0.3, 0, 500);
        assert_eq!(e.estimate(700 * MS).source, SpeedSource::Measured);
        assert_eq!(e.estimate(900 * MS).source, SpeedSource::Predicted);
    }
}
