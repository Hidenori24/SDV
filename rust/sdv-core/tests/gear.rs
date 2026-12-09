//! Reversing through the whole bus (ADR-0007): the VCU selects the gear, the Engine ECU drives
//! in that direction, and the plant moves backwards.

use sdv_core::bus::Frame;
use sdv_core::model::Gear;
use sdv_core::rte::DriverInput;
use sdv_core::scenario;
use sdv_core::sim::Sim;

fn run(sim: &mut Sim, ticks: usize) {
    for _ in 0..ticks {
        sim.step_10ms();
    }
}

fn drive(sim: &mut Sim, gear: Gear, throttle: f32, brake: f32) {
    let input = sim.input_mut();
    input.gear = gear;
    input.throttle = throttle;
    input.brake = brake;
}

#[test]
fn reverse_from_standstill_drives_backwards() {
    let mut sim = Sim::new();
    drive(&mut sim, Gear::R, 0.5, 0.0);
    run(&mut sim, 100);
    assert_eq!(sim.gear(), Gear::R);
    assert!(sim.cmd().drive_accel_cmd < 0.0);
    assert!(sim.state().v < -0.1, "v = {}", sim.state().v);
    assert!(sim.state().x < 0.0);
}

#[test]
fn neutral_does_not_drive() {
    let mut sim = Sim::new();
    drive(&mut sim, Gear::N, 1.0, 0.0);
    run(&mut sim, 100);
    assert_eq!(sim.gear(), Gear::N);
    assert_eq!(sim.cmd().drive_accel_cmd, 0.0);
    assert_eq!(sim.state().v, 0.0);
}

#[test]
fn d_to_r_waits_until_stopped_and_drives_nothing_meanwhile() {
    let mut sim = Sim::new();
    drive(&mut sim, Gear::D, 0.6, 0.0);
    run(&mut sim, 150);
    assert!(sim.state().v > 0.3);

    // Ask for R while rolling forwards: D stays engaged but no longer drives.
    drive(&mut sim, Gear::R, 0.6, 0.0);
    run(&mut sim, 5);
    assert_eq!(sim.gear(), Gear::D);
    assert_eq!(sim.cmd().drive_accel_cmd, 0.0);

    // Brake to a stop; R engages only after standing still for the hold time.
    drive(&mut sim, Gear::R, 0.6, 1.0);
    let mut stopped_at = None;
    let mut engaged_at = None;
    for tick in 0..400 {
        sim.step_10ms();
        if stopped_at.is_none() && sim.state().v.abs() <= 0.02 {
            stopped_at = Some(tick);
        }
        if sim.gear() == Gear::R {
            engaged_at = Some(tick);
            break;
        }
        assert!(
            sim.state().v >= 0.0,
            "must not roll backwards before R engages"
        );
    }
    let (stopped_at, engaged_at) = (stopped_at.unwrap(), engaged_at.expect("R engages"));
    assert!(
        engaged_at - stopped_at >= 49,
        "stopped at {stopped_at}, R at {engaged_at}"
    );

    drive(&mut sim, Gear::R, 0.6, 0.0);
    run(&mut sim, 100);
    assert!(sim.state().v < -0.1);
}

#[test]
fn estop_puts_the_gear_in_neutral() {
    let mut sim = Sim::new();
    drive(&mut sim, Gear::R, 0.5, 0.0);
    run(&mut sim, 50);
    assert_eq!(sim.gear(), Gear::R);
    sim.set_estop_request(true);
    run(&mut sim, 2);
    assert_eq!(sim.gear(), Gear::N);
    assert_eq!(sim.cmd().drive_accel_cmd, 0.0);
}

#[test]
fn the_bus_carries_the_gear() {
    let mut buf = [0u8; sdv_core::bus::FRAME_WIRE_MAX_SIZE];
    let frame = Frame::DriverInput(DriverInput {
        throttle: 0.25,
        brake: 0.0,
        steer: 0.0,
        gear: Gear::R,
    });
    let n = frame.encode_wire(&mut buf).unwrap();
    assert_eq!(Frame::decode_wire(&buf[..n]), Ok(frame));
}

#[test]
fn scenarios_default_to_d_and_may_reverse() {
    let s = scenario::parse(
        r#"{"schema":1,"steps":[{"until_s":1.0,"throttle":0.5},{"until_s":2.0,"throttle":0.5,"gear":"R"}],"after":{"gear":"N"}}"#,
    )
    .unwrap();
    assert_eq!(s.input_at(0.5).gear, Gear::D);
    assert_eq!(s.input_at(1.5).gear, Gear::R);
    assert_eq!(s.input_at(3.0).gear, Gear::N);
    assert!(scenario::parse(r#"{"schema":1,"after":{"gear":"P"}}"#).is_err());
    // Gear D is left out when written, so older readers still accept the JSON.
    assert!(!scenario::to_json(&scenario::Scenario::demo()).contains("gear"));
}
