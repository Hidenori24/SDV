//! Logical ECU image (ADR-0005, plan A): instead of machine code the payload of a package is a
//! small JSON description of how the new software behaves. Signature, hash, transfer, A/B slots and
//! trial are the real thing; only "the code that runs" is modelled. A faulty image is therefore a
//! correctly signed package whose description says that it misbehaves.

use serde::{Deserialize, Serialize};

/// Longest boot an image may ask for, so that a bad description cannot stop an ECU for good.
pub const MAX_BOOT_MS: u32 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogicalImage {
    /// false: the ECU never gets the software running (the boot attempt fails).
    pub boots: bool,
    /// How long this software needs to start.
    pub boot_ms: u32,
    /// false: the software runs away right after the start: no output and no Alive.
    pub sends_alive: bool,
    /// Largest magnitude of the ECU's command (steering [rad], engine and brake [m/s^2]).
    pub output_limit: Option<f32>,
}

impl Default for LogicalImage {
    /// The factory image: exactly the SWC as built in.
    fn default() -> Self {
        Self {
            boots: true,
            boot_ms: super::ecu::REBOOT_MS,
            sends_alive: true,
            output_limit: None,
        }
    }
}

impl LogicalImage {
    /// The image in a payload, or `None` when it is not one (such an ECU does not boot).
    pub fn from_payload(payload: &[u8]) -> Option<Self> {
        let image: Self = serde_json::from_slice(payload).ok()?;
        let limit_ok = image.output_limit.is_none_or(|l| l.is_finite() && l >= 0.0);
        (image.boot_ms <= MAX_BOOT_MS && limit_ok).then_some(image)
    }

    pub fn to_payload(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("an image is always serializable")
    }

    pub fn limit(&self, command: f32) -> f32 {
        match self.output_limit {
            Some(limit) => command.clamp(-limit, limit),
            None => command,
        }
    }
}
