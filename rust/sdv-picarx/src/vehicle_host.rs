//! The platform wrapper of the vehicle host: it reports health, keeps a FOTA trial's outputs at
//! zero, and plays the demo greeting and LED around the real (or simulated) platform.

use std::sync::Arc;

use sdv_core::platform::{PlatformInputs, VehiclePlatform};
use sdv_core::rte::ActuatorCmd;
use sdv_core::runtime::VehicleActuation;

use crate::demo::Greeting;
use crate::health::RuntimeHealth;
use crate::linux_led::BlinkingLed;
use crate::output_hold::StickyOutputHold;

pub struct HealthReportingPlatform<P> {
    platform: P,
    health: Arc<RuntimeHealth>,
    trial_mode: bool,
    output_hold: StickyOutputHold,
    greeting: Option<Greeting>,
    led: Option<BlinkingLed>,
}

impl<P: VehiclePlatform> HealthReportingPlatform<P> {
    pub fn new(
        platform: P,
        health: Arc<RuntimeHealth>,
        trial_mode: bool,
        output_hold: StickyOutputHold,
        greeting: Option<Greeting>,
        led: Option<BlinkingLed>,
    ) -> Self {
        Self {
            platform,
            health,
            trial_mode,
            output_hold,
            greeting,
            led,
        }
    }
}

impl<P: VehiclePlatform> VehiclePlatform for HealthReportingPlatform<P> {
    type Error = P::Error;

    fn sample(&mut self) -> Result<PlatformInputs, Self::Error> {
        match self.platform.sample() {
            Ok(inputs) => {
                self.health.record_sample(Some(&inputs));
                Ok(inputs)
            }
            Err(error) => {
                self.health.record_sample(None);
                Err(error)
            }
        }
    }

    fn apply(&mut self, actuation: VehicleActuation) -> Result<(), Self::Error> {
        // What the ECUs asked for, before a trial or a hold replaces it with zero.
        self.health.record_actuation(&actuation);
        let greeting_angle = self.greeting.as_mut().and_then(Greeting::next_angle);
        if self.greeting.as_ref().is_some_and(Greeting::is_done) {
            self.greeting = None;
        }
        if let Some(led) = &mut self.led {
            led.tick();
        }
        self.output_hold.apply(
            &mut self.platform,
            demo_actuation(
                actuation,
                self.trial_mode,
                greeting_angle,
                self.health.is_stationary(),
            ),
        )?;
        self.health.mark_cycle();
        Ok(())
    }

    fn stop(&mut self) -> Result<(), Self::Error> {
        self.platform.stop()
    }
}

/// The demo greeting may move only the steering, only while E-stop is clear and the car is
/// stationary, and it is the one exception to the trial-mode output suppression. Drive stays zero.
pub fn demo_actuation(
    actuation: VehicleActuation,
    trial_mode: bool,
    greeting_angle: Option<f32>,
    stationary: bool,
) -> VehicleActuation {
    match greeting_angle {
        Some(angle) if !actuation.safety.estop && stationary => VehicleActuation {
            command: ActuatorCmd {
                steer_angle_cmd: angle,
                ..ActuatorCmd::default()
            },
            safety: actuation.safety,
        },
        _ if trial_mode => trial_safe_actuation(actuation),
        _ => actuation,
    }
}

pub fn trial_safe_actuation(actuation: VehicleActuation) -> VehicleActuation {
    VehicleActuation {
        command: ActuatorCmd::default(),
        safety: actuation.safety,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trial_actuation_suppresses_commands_and_preserves_safety_state() {
        let actuation = VehicleActuation {
            command: ActuatorCmd {
                drive_accel_cmd: 1.0,
                brake_decel_cmd: 0.5,
                steer_angle_cmd: 0.25,
            },
            safety: sdv_core::rte::Safety {
                estop: true,
                ..Default::default()
            },
        };

        let safe = trial_safe_actuation(actuation);

        assert_eq!(safe.command, ActuatorCmd::default());
        assert_eq!(safe.safety, actuation.safety);
    }

    #[test]
    fn greeting_overrides_steering_even_in_trial_but_never_drive() {
        let actuation = VehicleActuation {
            command: ActuatorCmd {
                drive_accel_cmd: 1.0,
                brake_decel_cmd: 0.0,
                steer_angle_cmd: -0.1,
            },
            safety: sdv_core::rte::Safety::default(),
        };
        let greeted = demo_actuation(actuation, true, Some(0.3), true);
        assert_eq!(greeted.command.steer_angle_cmd, 0.3);
        assert_eq!(greeted.command.drive_accel_cmd, 0.0);
        assert_eq!(greeted.command.brake_decel_cmd, 0.0);
        assert_eq!(
            demo_actuation(actuation, true, None, true).command,
            ActuatorCmd::default()
        );
        assert_eq!(
            demo_actuation(actuation, false, None, true).command,
            actuation.command
        );
    }

    #[test]
    fn greeting_is_suppressed_by_estop_or_motion() {
        let estop = VehicleActuation {
            command: ActuatorCmd::default(),
            safety: sdv_core::rte::Safety {
                estop: true,
                ..Default::default()
            },
        };
        assert_eq!(
            demo_actuation(estop, true, Some(0.3), true).command,
            ActuatorCmd::default()
        );
        let normal = VehicleActuation {
            command: ActuatorCmd {
                drive_accel_cmd: 0.5,
                brake_decel_cmd: 0.0,
                steer_angle_cmd: 0.1,
            },
            safety: sdv_core::rte::Safety::default(),
        };
        assert_eq!(
            demo_actuation(normal, false, Some(0.3), false).command,
            normal.command
        );
    }
}
