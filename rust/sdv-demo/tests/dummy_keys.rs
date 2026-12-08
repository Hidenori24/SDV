//! The bench keys in deploy/demo/dummy-keys.json (server_setup.sh / fota_provision.sh --dummy-keys)
//! must be a matching pair: the public key the Pi trusts is the one the PC's seed signs with.

use serde_json::Value;

fn dummy_keys() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../deploy/demo/dummy-keys.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn hex(keys: &Value, name: &str) -> Vec<u8> {
    sdv_demo::protocol::from_hex(keys[name].as_str().unwrap()).unwrap()
}

#[test]
fn the_dummy_public_key_belongs_to_the_dummy_seed() {
    let keys = dummy_keys();
    let seed: [u8; 32] = hex(&keys, "seed_hex").try_into().unwrap();
    assert_eq!(
        sdv_sec::ed25519_public_key(&seed).to_vec(),
        hex(&keys, "public_key_hex")
    );
}

#[test]
fn the_dummy_mac_key_is_long_enough_for_the_car() {
    // sdv-car-agent refuses MAC keys under 16 bytes; fota_provision.sh wants at least 32 hex digits.
    assert_eq!(hex(&dummy_keys(), "mac_key_hex").len(), 32);
}
