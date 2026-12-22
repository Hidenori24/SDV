//! Authentication of UpdateCtrl (ADR-0005, open question A): MAC + freshness counter, so that a
//! node on the bus that is not the VCU can neither activate, commit nor abort an update.
//!
//! The same data in another frame type, for another ECU or a second time is not accepted. A frame
//! that fails the check leaves the counter alone, otherwise a forger could lock the VCU out.

use super::ecu::{CtrlCommand, UpdateCtrl};
use sdv_fota::Ecu;
use sdv_sec::{frame_mac, frame_mac_verify, Freshness, FRAME_MAC_LEN};

/// Ties the MAC to this frame type.
pub const DATA_ID_UPDATE_CTRL: u16 = 0x0701;

pub type CtrlKey = [u8; 32];

/// UpdateCtrl as it is on the bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthenticatedCtrl {
    pub ctrl: UpdateCtrl,
    pub freshness: u32,
    pub mac: [u8; FRAME_MAC_LEN],
}

impl AuthenticatedCtrl {
    pub fn new(ctrl: UpdateCtrl, freshness: u32, key: &CtrlKey) -> Self {
        Self {
            ctrl,
            freshness,
            mac: frame_mac(key, DATA_ID_UPDATE_CTRL, freshness, &mac_input(&ctrl)),
        }
    }
}

/// Every field of the command: ecu, command, session, package size.
fn mac_input(ctrl: &UpdateCtrl) -> [u8; 10] {
    let ecu = match ctrl.ecu {
        Ecu::Engine => 0,
        Ecu::Brake => 1,
        Ecu::Steering => 2,
        Ecu::Vehicle => 3,
    };
    let (command, package_bytes) = match ctrl.command {
        CtrlCommand::Request { package_bytes } => (0, package_bytes),
        CtrlCommand::Activate => (1, 0),
        CtrlCommand::Commit => (2, 0),
        CtrlCommand::Abort => (3, 0),
    };
    let mut bytes = [0; 10];
    bytes[0] = ecu;
    bytes[1] = command;
    bytes[2..6].copy_from_slice(&ctrl.session.to_be_bytes());
    bytes[6..].copy_from_slice(&package_bytes.to_be_bytes());
    bytes
}

/// Receiving side: one per ECU, kept across restarts of the ECU.
pub struct CtrlReceiver {
    key: CtrlKey,
    freshness: Freshness,
}

impl CtrlReceiver {
    pub fn new(key: CtrlKey) -> Self {
        Self {
            key,
            freshness: Freshness::default(),
        }
    }

    /// The command, if the frame is authentic and new.
    pub fn accept(&mut self, frame: &AuthenticatedCtrl) -> Option<UpdateCtrl> {
        let authentic = frame_mac_verify(
            &self.key,
            DATA_ID_UPDATE_CTRL,
            frame.freshness,
            &mac_input(&frame.ctrl),
            &frame.mac,
        )
        .is_ok();
        (authentic && self.freshness.accept(frame.freshness)).then_some(frame.ctrl)
    }
}
