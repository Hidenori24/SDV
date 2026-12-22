//! The signed packages in `web/sim-packages/*.sdvf`: the scenario cases and the FOTA demo page use the same
//! files.
//!
//! Committed because neither the runners nor a browser can sign. After a change of the package format or of
//! the list below, write them again with
//! `SDV_WRITE_PACKAGES=1 cargo test --test fota_packages`.

mod common;
use common::*;
use std::path::PathBuf;

fn packages() -> Vec<(&'static str, Vec<u8>)> {
    let base = PackageSpec::steering("1.1.0", GOOD_IMAGE);
    let mut bad_hash = PackageSpec::steering("1.9.0", GOOD_IMAGE).build();
    // the last byte of the payload is padding: only the hash can tell
    *bad_hash.last_mut().unwrap() = b'\n';
    vec![
        ("steering_1_1_0", base.build()),
        (
            "engine_1_1_0",
            PackageSpec::engine("1.1.0", GOOD_IMAGE).build(),
        ),
        // other logic instead of another constant
        (
            "steering_1_2_0",
            PackageSpec::steering("1.2.0", DEAD_ZONE_IMAGE).build(),
        ),
        (
            "no_boot",
            PackageSpec::steering("1.9.0", NO_BOOT_IMAGE).build(),
        ),
        (
            "no_alive",
            PackageSpec::steering("1.9.0", NO_ALIVE_IMAGE).build(),
        ),
        ("bad_hash", bad_hash),
        (
            "bad_signature",
            PackageSpec {
                seed: [7; 32],
                ..base.clone()
            }
            .build(),
        ),
        (
            "unknown_key",
            PackageSpec {
                key_id: "someone-else",
                ..base.clone()
            }
            .build(),
        ),
        (
            "incompatible",
            PackageSpec {
                config_schema: 1,
                ..base.clone()
            }
            .build(),
        ),
        (
            "downgrade",
            PackageSpec::steering("0.9.0", GOOD_IMAGE).build(),
        ),
        (
            "security_rollback",
            PackageSpec {
                security_version: 0,
                ..base
            }
            .build(),
        ),
    ]
}

#[test]
fn the_committed_packages_are_up_to_date() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../web/sim-packages");
    let write = std::env::var_os("SDV_WRITE_PACKAGES").is_some();
    if write {
        std::fs::create_dir_all(&dir).unwrap();
    }
    let mut names = Vec::new();
    for (name, bytes) in packages() {
        let path = dir.join(format!("{name}.sdvf"));
        if write {
            std::fs::write(&path, &bytes).unwrap();
        }
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "{name}");
        names.push(name);
    }
    for file in std::fs::read_dir(&dir).unwrap() {
        let path = file.unwrap().path();
        let name = path.file_stem().unwrap().to_str().unwrap();
        assert!(names.contains(&name), "{name}: not made by this test");
    }
}
