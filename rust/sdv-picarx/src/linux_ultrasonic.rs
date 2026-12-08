//! The PiCar-X front ultrasonic sensor (HC-SR04 style) on two GPIO lines: a trigger output and an
//! echo input. One measurement: a short trigger pulse, then the width of the echo pulse, timed by
//! the kernel's edge-event timestamps (CLOCK_MONOTONIC), not by this process's scheduling.
//!
//! The lines are configuration (`--trigger`/`--echo`, or the agent's config): on SunFounder's Robot
//! HAT the sensor is wired to D2 (trigger) and D3 (echo). Their GPIO numbers must be checked on the
//! car (`sdv-picarx-ultrasonic` prints readings); nothing here assumes a board.

use std::path::Path;
use std::thread;
use std::time::Duration;

use gpiocdev::line::{EdgeDetection, EdgeKind, Value};
use gpiocdev::Request;

use crate::speed::{echo_to_distance_m, RangeSample};

/// The echo starts within this time after the trigger, or there is no sensor answering.
const ECHO_START_TIMEOUT: Duration = Duration::from_millis(10);
/// About 5 m there and back; longer echoes mean nothing in range.
const ECHO_WIDTH_TIMEOUT: Duration = Duration::from_millis(30);
const TRIGGER_PULSE: Duration = Duration::from_micros(12);

#[derive(Debug)]
pub enum Error {
    Gpio(gpiocdev::Error),
    /// The echo line never rose after the trigger: no sensor, wrong lines, or no power.
    NoEcho,
    /// Trigger and echo must be different lines.
    SameLine,
}

impl From<gpiocdev::Error> for Error {
    fn from(error: gpiocdev::Error) -> Self {
        Error::Gpio(error)
    }
}

pub struct LinuxUltrasonic {
    request: Request,
    trigger: u32,
}

impl LinuxUltrasonic {
    pub fn open(chip: impl AsRef<Path>, trigger: u32, echo: u32) -> Result<Self, Error> {
        if trigger == echo {
            return Err(Error::SameLine);
        }
        let mut builder = Request::builder();
        builder
            .on_chip(chip.as_ref())
            .with_consumer("sdv-ultrasonic")
            .with_line(trigger)
            .as_output(Value::Inactive)
            .with_line(echo)
            .as_input()
            .with_edge_detection(EdgeDetection::BothEdges);
        Ok(Self {
            request: builder.request()?,
            trigger,
        })
    }

    /// One reading. `Ok(None)` when the echo was too long (nothing in range).
    pub fn measure(&mut self) -> Result<Option<RangeSample>, Error> {
        // Drop edges left from an earlier, interrupted measurement.
        while self.request.has_edge_event()? {
            self.request.read_edge_event()?;
        }
        self.request.set_value(self.trigger, Value::Active)?;
        thread::sleep(TRIGGER_PULSE);
        self.request.set_value(self.trigger, Value::Inactive)?;

        let mut edges = Vec::with_capacity(2);
        let mut timeout = ECHO_START_TIMEOUT;
        while edges.len() < 2 {
            if !self.request.wait_edge_event(timeout)? {
                if edges.is_empty() {
                    return Err(Error::NoEcho);
                }
                return Ok(None);
            }
            let event = self.request.read_edge_event()?;
            edges.push((event.kind, event.timestamp_ns));
            timeout = ECHO_WIDTH_TIMEOUT;
        }
        Ok(sample_from_edges(&edges))
    }
}

/// A reading from the echo's rising and falling edges (in that order), at the falling edge.
pub fn sample_from_edges(edges: &[(EdgeKind, u64)]) -> Option<RangeSample> {
    let rise = edges.iter().find(|(kind, _)| *kind == EdgeKind::Rising)?.1;
    let fall = edges
        .iter()
        .find(|(kind, at)| *kind == EdgeKind::Falling && *at > rise)?
        .1;
    let distance_m = echo_to_distance_m(rise, fall)?;
    Some(RangeSample {
        at_ns: fall,
        distance_m,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rising_then_falling_echo_is_a_reading() {
        let s = sample_from_edges(&[
            (EdgeKind::Rising, 1_000),
            (EdgeKind::Falling, 1_000 + 2_915_500),
        ])
        .unwrap();
        assert!((s.distance_m - 0.5).abs() < 0.001, "{s:?}");
        assert_eq!(s.at_ns, 2_916_500);
    }

    #[test]
    fn edges_out_of_order_or_missing_are_not_a_reading() {
        assert_eq!(
            sample_from_edges(&[(EdgeKind::Falling, 10), (EdgeKind::Falling, 20)]),
            None
        );
        assert_eq!(sample_from_edges(&[(EdgeKind::Rising, 10)]), None);
        // A stale falling edge before the rise is skipped, the real one is used.
        let s = sample_from_edges(&[
            (EdgeKind::Falling, 5),
            (EdgeKind::Rising, 100),
            (EdgeKind::Falling, 100 + 5_831_000),
        ])
        .unwrap();
        assert!((s.distance_m - 1.0).abs() < 0.001);
    }
}
