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
