//! Signed update packages for the FOTA tests. The seed is the simulator's public demo key pair
//! (`fota::keys`): it protects nothing and must never be used for a real vehicle.
#![allow(dead_code)]

use sdv_fota::encode_package;
use sdv_sec::{ed25519_sign, sha256};

pub const DEMO_SEED: [u8; 32] = [0x42; 32];
pub const FACTORY_VERSION: &str = "1.0.0";

#[derive(Clone)]
pub struct PackageSpec {
    pub target: &'static str,
    pub swc: &'static str,
    pub version: &'static str,
    pub security_version: u64,
    pub payload: String,
    pub config_schema: u32,
    pub trial_ms: u32,
    pub seed: [u8; 32],
    pub key_id: &'static str,
}

impl PackageSpec {
    pub fn steering(version: &'static str, payload: &str) -> Self {
        Self {
            target: "steering",
            swc: "SteeringSWC",
            version,
            security_version: 1,
            payload: payload.into(),
            config_schema: 2,
            trial_ms: 5000,
            seed: DEMO_SEED,
            key_id: "sdv-sim-demo",
        }
    }

    pub fn engine(version: &'static str, payload: &str) -> Self {
        Self {
            target: "engine",
            swc: "EngineSWC",
            ..Self::steering(version, payload)
        }
    }

    /// The payload is padded to a size that needs several blocks (white space is fine in JSON).
    pub fn build(&self) -> Vec<u8> {
        let payload = format!("{:<600}", self.payload);
        let digest: String = sha256(payload.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let manifest = format!(
            r#"{{"manifest_schema":1,"image":{{"target_ecu":"{}","swc":"{}","version":"{}","security_version":{},"size_bytes":{},"sha256":"{digest}"}},"requires":{{"signal_if_version":1,"config_schema":[{}]}},"policy":{{"allow_downgrade":false,"trial_ms":{}}}}}"#,
            self.target,
            self.swc,
            self.version,
            self.security_version,
            payload.len(),
            self.config_schema,
            self.trial_ms,
        );
        let signature = ed25519_sign(&self.seed, manifest.as_bytes());
        encode_package(
            self.key_id,
            &signature,
            manifest.as_bytes(),
            payload.as_bytes(),
        )
        .unwrap()
    }
}

/// An image that boots, stays alive and limits the steering angle to 0.1 rad.
pub const GOOD_IMAGE: &str = r#"{"output_limit":0.1}"#;
/// An image that ignores small steering angles, up to 0.05 rad.
pub const DEAD_ZONE_IMAGE: &str = r#"{"dead_zone":0.05}"#;
pub const NO_BOOT_IMAGE: &str = r#"{"boots":false}"#;
pub const NO_ALIVE_IMAGE: &str = r#"{"sends_alive":false}"#;
