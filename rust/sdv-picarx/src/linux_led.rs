//! Linux GPIO character-device port for a demo LED (one output line).

use std::path::Path;

use gpiocdev::line::Value;
use gpiocdev::Request;

/// Owns one requested output line. The line starts off as part of the kernel request.
pub struct LinuxLed {
    request: Request,
    offset: u32,
}

impl LinuxLed {
    pub fn open(chip_path: impl AsRef<Path>, offset: u32) -> Result<Self, gpiocdev::Error> {
        let mut builder = Request::builder();
        builder
            .on_chip(chip_path.as_ref())
            .with_line(offset)
            .as_output(Value::Inactive)
            .with_consumer("sdv-picarx-led");
        Ok(Self {
            request: builder.request()?,
            offset,
        })
    }

    pub fn set(&mut self, on: bool) -> Result<(), gpiocdev::Error> {
        let value = if on { Value::Active } else { Value::Inactive };
        self.request.set_value(self.offset, value).map(|_| ())
    }
}

/// Blinks a demo LED from the control cycle count. Failures are reported once and ignored.
pub struct BlinkingLed {
    led: LinuxLed,
    half_period_cycles: u64,
    cycle: u64,
    warned: bool,
}

impl BlinkingLed {
    pub fn new(led: LinuxLed, period_ms: u32) -> Self {
        Self {
            led,
            half_period_cycles: (u64::from(period_ms) / 2 / 10).max(1),
            cycle: 0,
            warned: false,
        }
    }

    pub fn tick(&mut self) {
        let on = (self.cycle / self.half_period_cycles).is_multiple_of(2);
        self.cycle += 1;
        if let Err(error) = self.led.set(on) {
            if !self.warned {
                eprintln!("sdv-picarx: demo LED write failed (ignored): {error}");
                self.warned = true;
            }
        }
    }
}
