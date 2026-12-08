//! Live FOTA demo (`docs/design/fota-live-demo.md`).
//!
//! The update server runs on a PC on the same network; the car agent runs on the Pi. Every
//! command to the car carries an HMAC and an increasing counter (`protocol`).

pub mod agent;
pub mod protocol;
pub mod relay;
pub mod server;
