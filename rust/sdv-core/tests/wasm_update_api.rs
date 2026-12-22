//! Software update through the C ABI, as the FOTA demo page uses it (global state => one sequential
//! test per binary).

mod common;
use common::*;
use sdv_core::*;
use serde_json::Value;

const STEERING: i32 = 2;

fn buf() -> String {
    let n = sdv_buf_len() as usize;
    String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(sdv_buf_ptr(), n) }).to_string()
}

fn json() -> Value {
    serde_json::from_str(&buf()).unwrap()
}

fn status() -> Value {
    sdv_update_status_json();
    json()
}

fn steering() -> Value {
    status()["ecus"][STEERING as usize].clone()
}

fn add(name: &str, package: &[u8]) {
    let (n, p) = (name.as_bytes(), package);
    assert_eq!(
        sdv_update_add_package(n.as_ptr(), n.len() as i32, p.as_ptr(), p.len() as i32),
        0
    );
}

fn start(ecu: i32, name: &str) -> i32 {
    sdv_update_start(ecu, name.as_ptr(), name.len() as i32)
}

fn check(ecu: i32, name: &str) -> Value {
    assert_eq!(sdv_update_check(ecu, name.as_ptr(), name.len() as i32), 0);
    json()
}

fn step_until_over() {
    for _ in 0..2000 {
        sdv_step(1);
        if status()["in_progress"] == false {
            return;
        }
    }
    panic!("the update never ends: {}", status());
}

fn last_event() -> Value {
    sdv_update_log_jsonl();
    serde_json::from_str(buf().lines().last().unwrap()).unwrap()
}

#[test]
fn update_through_the_c_api() {
    let good = PackageSpec::steering("1.1.0", GOOD_IMAGE);
    add("good", &good.build());
    add(
        "no_boot",
        &PackageSpec::steering("1.9.0", NO_BOOT_IMAGE).build(),
    );
    add(
        "forged",
        &PackageSpec {
            seed: [7; 32],
            ..good.clone()
        }
        .build(),
    );
    add(
        "old",
        &PackageSpec {
            version: "0.9.0",
            ..good
        }
        .build(),
    );
    add("engine", &PackageSpec::engine("1.1.0", GOOD_IMAGE).build());
    sdv_reset();
    sdv_use_scenario(0);
    sdv_step(10);

    // the factory state
    let ecu = steering();
    assert_eq!(ecu["ecu"], "steering");
    assert_eq!(ecu["state"], "idle");
    assert_eq!(ecu["active_slot"], "A");
    assert_eq!(ecu["active_version"], "1.0.0");
    assert_eq!(ecu["trial_version"], Value::Null);
    assert_eq!(status()["blocks"], Value::Null);

    // a check says what the ECU would say, and changes nothing
    let before = status();
    let ok = check(STEERING, "good");
    assert_eq!(
        (&ok["error"], &ok["version"]),
        (&"".into(), &"1.1.0".into())
    );
    assert!((ok["image"]["output_limit"].as_f64().unwrap() - 0.1).abs() < 1e-6);
    assert_eq!(check(STEERING, "forged")["error"], "SIGNATURE_INVALID");
    assert_eq!(check(STEERING, "forged")["version"], Value::Null);
    assert_eq!(check(STEERING, "old")["error"], "DOWNGRADE");
    assert_eq!(check(STEERING, "engine")["error"], "INCOMPATIBLE");
    assert_eq!(check(0, "engine")["error"], "");
    assert_eq!(status(), before);
    sdv_update_log_jsonl();
    assert_eq!(buf(), "", "a check is not an update");

    // unknown names and ECUs
    assert_eq!(sdv_update_check(STEERING, "nope".as_ptr(), 4), 1);
    assert_eq!(sdv_update_check(3, "good".as_ptr(), 4), 2);
    assert_eq!(start(3, "good"), 2);
    assert_eq!(start(STEERING, "nope"), 1);
    assert_eq!(buf(), "UNKNOWN_PACKAGE");

    // refused while driving, with the reason of the VCU
    sdv_set_gear(1);
    sdv_set_input(1.0, 0.0, 0.0);
    sdv_step(100);
    assert_eq!(start(STEERING, "good"), 1);
    assert_eq!(buf(), "NOT_STOPPED");
    sdv_set_input(0.0, 1.0, 0.0);
    sdv_step(500);

    // a good update; the transfer can be watched, and a second one has to wait
    sdv_set_update_channel(10, 0, 0);
    assert_eq!(start(STEERING, "good"), 0);
    assert_eq!(start(0, "engine"), 1);
    assert_eq!(buf(), "BUSY");
    sdv_step(25); // 4 blocks, 10 ticks each: the status on the bus also tells the VCU what arrived
    let s = status();
    assert_eq!(s["in_progress"], true);
    assert_eq!(s["ecus"][2]["state"], "receiving");
    let (got, all) = (
        s["blocks"][0].as_i64().unwrap(),
        s["blocks"][1].as_i64().unwrap(),
    );
    assert!(0 < got && got < all, "{got} of {all}");

    // the channel breaks: no progress; it comes back: the update goes on
    sdv_set_update_channel(10, 0, 1);
    sdv_step(20); // what was under way
    let stuck = status()["blocks"].clone();
    sdv_step(100);
    assert_eq!(status()["blocks"], stuck);
    sdv_set_update_channel(10, 0, 0);
    while steering()["state"] != "trial_started" {
        sdv_step(1);
    }
    assert_eq!(steering()["trial_version"], "1.1.0");
    assert_eq!(steering()["active_version"], "1.0.0");
    step_until_over();
    assert_eq!(last_event()["event"], "committed");
    let ecu = steering();
    assert_eq!(ecu["state"], "committed");
    assert_eq!(
        (&ecu["active_slot"], &ecu["active_version"]),
        (&"B".into(), &"1.1.0".into())
    );

    // software that does not start: back to the previous one
    assert_eq!(start(STEERING, "no_boot"), 0);
    step_until_over();
    assert_eq!(last_event()["event"], "rolled_back");
    let ecu = steering();
    assert_eq!(
        (&ecu["state"], &ecu["error"]),
        (&"rolled_back".into(), &"BOOT_FAILED".into())
    );
    assert_eq!(
        (&ecu["active_slot"], &ecu["active_version"]),
        (&"B".into(), &"1.1.0".into())
    );

    // cancelled by the operator
    assert_eq!(start(STEERING, "no_boot"), 0);
    sdv_step(20);
    sdv_update_cancel();
    step_until_over();
    assert_eq!(last_event()["event"], "aborted");

    // a reset is a car with factory software
    sdv_reset();
    assert_eq!(steering()["active_version"], "1.0.0");
}
