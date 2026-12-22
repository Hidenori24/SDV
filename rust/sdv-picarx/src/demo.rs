//! Demo-only visible behaviour per build: an LED blink period and a steering "greeting" at start-up.
//!
//! The variant is fixed when the image is built (`SDV_DEMO_VARIANT`), so a FOTA update that swaps
//! the image also changes what people see. A build without the variable behaves exactly as before.

use sdv_core::runtime::VirtualEcuId;

/// What a build shows. Chosen with `SDV_DEMO_VARIANT` when the image is compiled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variant {
    /// Not a demo build: no greeting, no LED, normal health.
    None,
    V1_0,
    V1_1,
    /// Really broken: its Steering ECU never runs, so the VCU watchdog degrades the vehicle, the
    /// health check fails, and a FOTA trial of it rolls back.
    Broken,
}

impl Variant {
    pub fn from_build() -> Variant {
        Variant::from_label(option_env!("SDV_DEMO_VARIANT"))
    }

    pub fn from_label(label: Option<&str>) -> Variant {
        match label {
            Some("1.0") => Variant::V1_0,
            Some("1.1") => Variant::V1_1,
            Some("broken") => Variant::Broken,
            _ => Variant::None,
        }
    }

    pub fn blink_period_ms(self) -> Option<u32> {
        match self {
            Variant::None => None,
            Variant::V1_0 | Variant::Broken => Some(1000),
            Variant::V1_1 => Some(250),
        }
    }

    pub fn swings(self) -> u32 {
        match self {
            Variant::None => 0,
            Variant::V1_0 | Variant::Broken => 1,
            Variant::V1_1 => 2,
        }
    }

    /// The virtual ECU that this build fails to run.
    pub fn stopped_ecu(self) -> Option<VirtualEcuId> {
        (self == Variant::Broken).then_some(VirtualEcuId::Steering)
    }
}

/// Cycles (10 ms each) spent in every position of the greeting.
const SEGMENT_CYCLES: u32 = 30;

/// Steering greeting at start-up: center, then right/left `swings` times, then center.
pub struct Greeting {
    angles: Vec<f32>,
    cycle: u32,
}

impl Greeting {
    pub fn new(swings: u32, max_steer_rad: f32) -> Greeting {
        let mut angles = Vec::new();
        if swings > 0 {
            angles.push(0.0);
            for _ in 0..swings {
                angles.push(max_steer_rad);
                angles.push(-max_steer_rad);
            }
            angles.push(0.0);
        }
        Greeting { angles, cycle: 0 }
    }

    /// Steering angle for this 10 ms cycle, or `None` once the greeting is over.
    pub fn next_angle(&mut self) -> Option<f32> {
        let index = (self.cycle / SEGMENT_CYCLES) as usize;
        let angle = *self.angles.get(index)?;
        self.cycle += 1;
        Some(angle)
    }

    pub fn is_done(&self) -> bool {
        (self.cycle / SEGMENT_CYCLES) as usize >= self.angles.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_labels() {
        assert_eq!(Variant::from_label(None), Variant::None);
        assert_eq!(Variant::from_label(Some("1.0")), Variant::V1_0);
        assert_eq!(Variant::from_label(Some("1.1")), Variant::V1_1);
        assert_eq!(Variant::from_label(Some("broken")), Variant::Broken);
        assert_eq!(Variant::from_label(Some("x")), Variant::None);
    }

    #[test]
    fn variant_behaviour() {
        assert_eq!(Variant::None.blink_period_ms(), None);
        assert_eq!(Variant::V1_0.blink_period_ms(), Some(1000));
        assert_eq!(Variant::V1_1.blink_period_ms(), Some(250));
        assert_eq!(Variant::None.swings(), 0);
        assert_eq!(Variant::V1_0.swings(), 1);
        assert_eq!(Variant::V1_1.swings(), 2);
        assert_eq!(Variant::Broken.stopped_ecu(), Some(VirtualEcuId::Steering));
        assert_eq!(Variant::V1_1.stopped_ecu(), None);
    }

    fn collect(mut greeting: Greeting) -> Vec<f32> {
        let mut out = Vec::new();
        while let Some(angle) = greeting.next_angle() {
            out.push(angle);
            assert!(out.len() < 10_000);
        }
        assert!(greeting.is_done());
        out
    }

    #[test]
    fn greeting_sequence() {
        let one = collect(Greeting::new(1, 0.3));
        let mut expected = vec![0.0; 30];
        expected.extend(vec![0.3; 30]);
        expected.extend(vec![-0.3; 30]);
        expected.extend(vec![0.0; 30]);
        assert_eq!(one, expected);

        let two = collect(Greeting::new(2, 0.3));
        assert_eq!(two.len(), 180);
        assert_eq!(&two[30..60], &[0.3; 30][..]);
        assert_eq!(&two[90..120], &[0.3; 30][..]);
        assert_eq!(&two[150..180], &[0.0; 30][..]);
    }

    #[test]
    fn no_greeting_when_zero_swings() {
        let mut greeting = Greeting::new(0, 0.3);
        assert_eq!(greeting.next_angle(), None);
        assert!(greeting.is_done());
    }
}
