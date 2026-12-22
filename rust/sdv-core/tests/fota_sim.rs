//! Updates in the running simulator (ADR-0005): the VCU's update manager, the update channel and the
//! ECUs, together with the Watchdog, the E-Stop and the bus faults.

mod common;
use common::*;
use sdv_core::bus::Node;
use sdv_core::fota::auth::{AuthenticatedCtrl, CtrlReceiver};
use sdv_core::fota::ecu::{CtrlCommand, UpdateCtrl, UpdateError, UpdateState};
use sdv_core::fota::vcu::{UpdateOrder, UpdateRefusal, NO_PROGRESS_TIMEOUT_MS};
use sdv_core::sim::{Component, Row, Sim, SystemState};
use sdv_fota::{CampaignState, Ecu};

fn order(ecu: Ecu, spec: &PackageSpec) -> UpdateOrder {
    UpdateOrder {
        ecu,
        package: spec.build(),
    }
}

fn steering(version: &'static str, image: &str) -> UpdateOrder {
    order(Ecu::Steering, &PackageSpec::steering(version, image))
}

/// A stopped car whose first Watchdog cycles have passed.
fn parked() -> Sim {
    let mut sim = Sim::new();
    run_s(&mut sim, 0.5);
    sim
}

fn run_s(sim: &mut Sim, seconds: f32) -> Vec<Row> {
    (0..(seconds * 100.0).round() as u32)
        .map(|_| sim.step_10ms())
        .collect()
}

/// Run until the update is over; the rows of that time.
fn run_update(sim: &mut Sim) -> Vec<Row> {
    let mut rows = Vec::new();
    while sim.update_in_progress() {
        rows.push(sim.step_10ms());
        assert!(rows.len() < 6000, "the update never ends");
    }
    rows
}

/// Runs until the ECU reports `state`.
fn run_until(sim: &mut Sim, node: Node, state: UpdateState) {
    for _ in 0..6000 {
        if sim.update_status(node).unwrap().state == state {
            return;
        }
        sim.step_10ms();
    }
    panic!("{node:?} never got to {state:?}");
}

fn outcome(sim: &Sim, node: Node) -> (UpdateState, UpdateError) {
    let status = sim.update_status(node).unwrap();
    (status.state, status.error)
}

fn max_steer(sim: &mut Sim) -> f32 {
    sim.input_mut().steer = 1.0;
    run_s(sim, 3.0);
    sim.cmd().steer_angle_cmd
}

#[test]
fn a_steering_update_changes_the_behaviour_after_the_commit() {
    let mut sim = parked();
    assert!(max_steer(&mut sim) > 0.2);
    sim.input_mut().steer = 0.0;
    run_s(&mut sim, 3.0);

    sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    let rows = run_update(&mut sim);
    assert_eq!(sim.update_state(), CampaignState::Completed);
    assert_eq!(sim.ecu_version(Node::Steering), Some("1.1.0"));
    assert_eq!(sim.ecu_version(Node::Engine), Some(FACTORY_VERSION));
    assert!(rows
        .iter()
        .all(|r| r.safety.system_state == SystemState::Normal));
    assert!((max_steer(&mut sim) - 0.1).abs() < 1e-6);
}

#[test]
fn an_update_is_refused_unless_the_car_is_stopped_and_safe() {
    let mut sim = parked();
    sim.input_mut().throttle = 1.0;
    run_s(&mut sim, 1.0);
    assert_eq!(
        sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)]),
        Err(UpdateRefusal::NotStopped)
    );

    let mut sim = parked();
    sim.set_estop_request(true);
    run_s(&mut sim, 0.2);
    assert_eq!(
        sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)]),
        Err(UpdateRefusal::SafetyNotNormal)
    );

    let mut sim = parked();
    sim.set_vcu_stall(true);
    assert_eq!(
        sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)]),
        Err(UpdateRefusal::VcuStopped)
    );
}

#[test]
fn a_second_update_is_refused_until_the_first_is_over() {
    let mut sim = parked();
    sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    let engine = || order(Ecu::Engine, &PackageSpec::engine("1.1.0", GOOD_IMAGE));
    assert_eq!(sim.start_update(vec![engine()]), Err(UpdateRefusal::Busy));
    // also while the ECU of an aborted update still restarts
    run_until(&mut sim, Node::Steering, UpdateState::Trial);
    sim.cancel_update();
    run_s(&mut sim, 0.05);
    assert_eq!(sim.start_update(vec![engine()]), Err(UpdateRefusal::Busy));
    run_update(&mut sim);
    assert_eq!(sim.start_update(vec![engine()]), Ok(()));
}

#[test]
fn a_plan_the_vcu_cannot_carry_out_is_refused() {
    let steering = || steering("1.1.0", GOOD_IMAGE);
    let vehicle = UpdateOrder {
        ecu: Ecu::Vehicle,
        package: vec![1],
    };
    for orders in [vec![], vec![steering(), steering()], vec![vehicle]] {
        let mut sim = parked();
        assert_eq!(sim.start_update(orders), Err(UpdateRefusal::BadPlan));
        assert!(!sim.update_in_progress());
    }
}

#[test]
fn the_car_does_not_move_during_an_update_nor_when_it_ends_under_throttle() {
    let mut sim = parked();
    sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    sim.input_mut().throttle = 1.0;
    run_update(&mut sim);
    assert_eq!(sim.update_state(), CampaignState::Completed);
    run_s(&mut sim, 1.0);
    assert_eq!(sim.state().v, 0.0, "the pedal was never released");

    sim.input_mut().throttle = 0.0;
    run_s(&mut sim, 0.1);
    sim.input_mut().throttle = 1.0;
    run_s(&mut sim, 1.0);
    assert!(sim.state().v > 0.1);
}

#[test]
fn the_estop_works_during_an_update_and_ends_it() {
    let mut sim = parked();
    sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    run_until(&mut sim, Node::Steering, UpdateState::Trial);
    sim.set_estop_request(true);
    let rows = run_s(&mut sim, 0.2);
    assert_eq!(rows.last().unwrap().safety.system_state, SystemState::EStop);
    assert!(sim.rte(Node::Brake).estop_active());
    run_update(&mut sim);
    assert_eq!(
        sim.update_state(),
        CampaignState::Failed { ecu: Ecu::Steering }
    );
    assert_eq!(
        outcome(&sim, Node::Steering),
        (UpdateState::RolledBack, UpdateError::Aborted)
    );
    assert_eq!(sim.ecu_version(Node::Steering), Some(FACTORY_VERSION));

    sim.set_estop_request(false);
    run_s(&mut sim, 0.2);
    sim.input_mut().throttle = 1.0;
    run_s(&mut sim, 1.0);
    assert!(sim.state().v > 0.1, "drives again on the old software");
}

#[test]
fn a_dead_bus_still_puts_the_ecus_into_their_failsafe_during_an_update() {
    let mut sim = parked();
    sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    run_until(&mut sim, Node::Steering, UpdateState::Trial);
    sim.set_bus_down(true);
    run_s(&mut sim, 0.5);
    for node in [Node::Engine, Node::Brake, Node::Steering] {
        assert!(sim.ecu_failsafe(node).safety_timeout, "{node:?}");
    }
    run_s(&mut sim, 1.0);
    assert_eq!(sim.safety().system_state, SystemState::EStop);
    // the Abort cannot reach the ECU, which goes back when no Commit comes
    run_s(&mut sim, 6.0);
    assert_eq!(
        outcome(&sim, Node::Steering),
        (UpdateState::RolledBack, UpdateError::Timeout)
    );
}

#[test]
fn a_broken_transfer_resumes_where_it_stopped() {
    let mut sim = parked();
    sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    while sim.update_status(Node::Steering).unwrap().received_blocks < 2 {
        sim.step_10ms();
    }
    sim.set_update_channel_down(true);
    run_s(&mut sim, 5.0);
    let status = sim.update_status(Node::Steering).unwrap();
    assert_eq!(
        (status.state, status.received_blocks),
        (UpdateState::Receiving, 2)
    );

    sim.set_update_channel_down(false);
    run_s(&mut sim, 0.2);
    assert_ne!(outcome(&sim, Node::Steering).0, UpdateState::Receiving);
    run_update(&mut sim);
    assert_eq!(sim.ecu_version(Node::Steering), Some("1.1.0"));
}

#[test]
fn a_transfer_that_stays_broken_is_given_up_without_touching_the_active_image() {
    let mut sim = parked();
    sim.set_update_channel_down(true);
    sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    let rows = run_update(&mut sim);
    assert!(rows.len() as u32 * 10 >= NO_PROGRESS_TIMEOUT_MS);
    assert_eq!(
        outcome(&sim, Node::Steering),
        (UpdateState::Aborted, UpdateError::Aborted)
    );
    assert_eq!(sim.ecu_version(Node::Steering), Some(FACTORY_VERSION));
}

#[test]
fn an_update_gets_through_delay_and_loss_on_both_links() {
    let mut sim = parked();
    sim.set_bus_delay_ticks(3);
    sim.set_bus_loss_permille(200);
    sim.set_update_channel_delay_ticks(5);
    sim.set_update_channel_loss_permille(400);
    sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    run_update(&mut sim);
    assert_eq!(sim.update_state(), CampaignState::Completed);
    assert_eq!(sim.ecu_version(Node::Steering), Some("1.1.0"));
}

#[test]
fn a_transfer_does_not_disturb_the_periodic_frames() {
    let mut idle = parked();
    let mut updating = parked();
    updating
        .start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    while updating.update_in_progress() {
        assert_eq!(updating.step_10ms(), idle.step_10ms());
        for node in [Node::Engine, Node::Brake] {
            assert_eq!(updating.rte(node).rx_age, idle.rte(node).rx_age);
        }
    }
}

#[test]
fn an_image_that_does_not_boot_goes_back_before_the_watchdog_notices() {
    let mut sim = parked();
    sim.start_update(vec![steering("1.1.0", NO_BOOT_IMAGE)])
        .unwrap();
    let rows = run_update(&mut sim);
    assert_eq!(
        outcome(&sim, Node::Steering),
        (UpdateState::RolledBack, UpdateError::BootFailed)
    );
    assert!(rows
        .iter()
        .all(|r| r.safety.system_state == SystemState::Normal));
    assert_eq!(
        sim.update_state(),
        CampaignState::Failed { ecu: Ecu::Steering }
    );
}

#[test]
fn the_watchdog_is_not_relaxed_for_an_ecu_that_stays_silent() {
    for image in [NO_ALIVE_IMAGE, r#"{"boot_ms":1500}"#] {
        let mut sim = parked();
        sim.start_update(vec![steering("1.1.0", image)]).unwrap();
        let rows = run_update(&mut sim);
        assert!(
            rows.iter()
                .any(|r| r.safety.system_state == SystemState::Degraded),
            "{image}"
        );
        assert_eq!(
            outcome(&sim, Node::Steering),
            (UpdateState::RolledBack, UpdateError::Aborted),
            "{image}"
        );
        run_s(&mut sim, 0.5);
        assert_eq!(sim.safety().system_state, SystemState::Normal, "{image}");
        assert_eq!(sim.ecu_version(Node::Steering), Some(FACTORY_VERSION));
    }
}

#[test]
fn without_the_vcu_the_ecu_goes_back_by_itself() {
    let mut sim = parked();
    sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    run_until(&mut sim, Node::Steering, UpdateState::Trial);
    sim.set_vcu_stall(true);
    run_s(&mut sim, 6.0);
    assert_eq!(
        outcome(&sim, Node::Steering),
        (UpdateState::RolledBack, UpdateError::Timeout)
    );
}

#[test]
fn a_campaign_updates_one_ecu_at_a_time() {
    let mut sim = parked();
    sim.start_update(vec![
        order(Ecu::Engine, &PackageSpec::engine("1.1.0", GOOD_IMAGE)),
        steering("1.1.0", GOOD_IMAGE),
    ])
    .unwrap();
    while sim.update_in_progress() {
        sim.step_10ms();
        let busy = [Node::Engine, Node::Steering].map(|n| {
            matches!(
                sim.update_status(n).unwrap().state,
                UpdateState::Receiving | UpdateState::Staged | UpdateState::Trial
            )
        });
        assert_ne!(busy, [true, true]);
    }
    assert_eq!(sim.update_state(), CampaignState::Completed);
    for node in [Node::Engine, Node::Steering] {
        assert_eq!(sim.ecu_version(node), Some("1.1.0"));
    }
}

#[test]
fn an_ecu_that_is_stopped_during_the_transfer_ends_the_update() {
    let mut sim = parked();
    sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    sim.set_stall(Component::Steering, true);
    run_update(&mut sim);
    assert_eq!(
        sim.update_state(),
        CampaignState::Failed { ecu: Ecu::Steering }
    );
    assert_eq!(sim.safety().system_state, SystemState::Degraded);
}

// ---- authentication of UpdateCtrl (issue #155) ----

const KEY: [u8; 32] = [9; 32];

fn commit(session: u32) -> UpdateCtrl {
    UpdateCtrl {
        ecu: Ecu::Steering,
        session,
        command: CtrlCommand::Commit,
    }
}

#[test]
fn an_authentic_command_is_accepted_once() {
    let mut receiver = CtrlReceiver::new(KEY);
    let frame = AuthenticatedCtrl::new(commit(1), 1, &KEY);
    assert_eq!(receiver.accept(&frame), Some(commit(1)));
    assert_eq!(receiver.accept(&frame), None, "a replay");
    let older = AuthenticatedCtrl::new(commit(1), 1, &KEY);
    assert_eq!(receiver.accept(&older), None);
    let next = AuthenticatedCtrl::new(commit(1), 2, &KEY);
    assert_eq!(receiver.accept(&next), Some(commit(1)));
}

#[test]
fn a_changed_command_target_session_or_counter_is_refused() {
    let genuine = AuthenticatedCtrl::new(commit(1), 5, &KEY);
    let forged = [
        AuthenticatedCtrl {
            ctrl: UpdateCtrl {
                command: CtrlCommand::Abort,
                ..genuine.ctrl
            },
            ..genuine
        },
        AuthenticatedCtrl {
            ctrl: UpdateCtrl {
                ecu: Ecu::Brake,
                ..genuine.ctrl
            },
            ..genuine
        },
        AuthenticatedCtrl {
            ctrl: commit(2),
            ..genuine
        },
        AuthenticatedCtrl {
            freshness: 6,
            ..genuine
        },
        AuthenticatedCtrl::new(commit(1), 5, &[8; 32]),
    ];
    let mut receiver = CtrlReceiver::new(KEY);
    for frame in forged {
        assert_eq!(receiver.accept(&frame), None, "{frame:?}");
    }
    // a forged frame must not use up the counter
    assert_eq!(receiver.accept(&genuine), Some(commit(1)));
}

#[test]
fn a_forged_commit_on_the_bus_does_not_make_the_image_active() {
    let mut sim = parked();
    sim.start_update(vec![steering("1.1.0", GOOD_IMAGE)])
        .unwrap();
    run_until(&mut sim, Node::Steering, UpdateState::Trial);
    let session = sim.update_status(Node::Steering).unwrap().session;
    // several cycles: in one of them a genuine frame may follow and replace the forged one
    for freshness in 1_000..1_005 {
        sim.inject_update_ctrl(AuthenticatedCtrl::new(commit(session), freshness, &KEY));
        sim.step_10ms();
        assert_eq!(outcome(&sim, Node::Steering).0, UpdateState::Trial);
    }
    assert_eq!(sim.ecu_version(Node::Steering), Some(FACTORY_VERSION));
    // and the genuine one still works
    run_update(&mut sim);
    assert_eq!(sim.ecu_version(Node::Steering), Some("1.1.0"));
}
