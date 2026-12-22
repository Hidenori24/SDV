//! Simulated FOTA of the Engine / Brake / Steering ECUs (ADR-0005).
//!
//! ```text
//! VCU: vcu::UpdateManager --- UpdateCtrl (control bus, MAC) ---> ECU: ecu::EcuUpdater
//!        (CampaignManager) <-- UpdateStatus (control bus) ------       (FotaInstaller,
//!                          --- blocks / acks (channel) --------         A/B slots, trial)
//! ```
//!
//! Policy, package format and verification are those of `sdv-fota`. For a Classic target the
//! `CampaignTransport` port (here `vcu`) and the receiving side (here `ecu`, `channel`) are what a
//! DCM / DoIP / CAN FD integration replaces.

pub mod auth;
pub mod channel;
pub mod ecu;
pub mod image;
pub mod keys;
pub mod log;
pub mod store;
pub mod vcu;
