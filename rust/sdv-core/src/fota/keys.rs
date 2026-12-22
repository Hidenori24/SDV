//! Keys of the simulated ECUs (ADR-0005, open question B).
//!
//! They stand for the provisioned area of an ECU: written at the factory, not part of the Config or
//! image slots, and not changed by an update. The matching private key is public (it is the test
//! seed in `tests/common`), so these keys protect nothing outside the simulator.

use super::auth::CtrlKey;
use sdv_fota::{Ecu, TrustKey};

/// Public half of the simulator's demo signing key.
pub const DEMO_PUBLIC_KEY: [u8; 32] = [
    33, 82, 248, 209, 155, 121, 29, 36, 69, 50, 66, 225, 95, 46, 171, 108, 183, 207, 250, 123, 106,
    94, 211, 0, 151, 150, 14, 6, 152, 129, 219, 18,
];

/// Keys whose packages a simulated ECU accepts.
pub const TRUST_KEYS: [TrustKey<'static>; 1] = [TrustKey {
    key_id: "sdv-sim-demo",
    public_key: &DEMO_PUBLIC_KEY,
}];

/// Key that the VCU shares with one ECU for UpdateCtrl. Each ECU has its own, so that a key taken
/// from one of them does not command the others.
pub fn ctrl_key(ecu: Ecu) -> CtrlKey {
    match ecu {
        Ecu::Engine => [0xE1; 32],
        Ecu::Brake => [0xB2; 32],
        Ecu::Steering => [0x53; 32],
        Ecu::Vehicle => [0xC4; 32],
    }
}
