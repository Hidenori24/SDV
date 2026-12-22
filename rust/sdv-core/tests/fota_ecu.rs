//! ECU side of the simulated FOTA (ADR-0005): receive -> verify -> trial -> commit or roll back.
//! The active image must survive everything that can go wrong before a Commit.

mod common;
use common::*;
use sdv_core::fota::ecu::*;
use sdv_core::fota::image::LogicalImage;
use sdv_fota::Ecu;

const DT: u32 = 10;

fn ecu() -> EcuUpdater {
    EcuUpdater::new(Ecu::Steering, 2)
}

fn ctrl(session: u32, command: CtrlCommand) -> UpdateCtrl {
    UpdateCtrl {
        ecu: Ecu::Steering,
        session,
        command,
    }
}

fn request(e: &mut EcuUpdater, session: u32, package: &[u8]) {
    let package_bytes = package.len() as u32;
    e.on_ctrl(ctrl(session, CtrlCommand::Request { package_bytes }));
}

fn block(session: u32, package: &[u8], index: u32) -> UpdateBlock {
    let start = index as usize * BLOCK_BYTES;
    let end = package.len().min(start + BLOCK_BYTES);
    UpdateBlock::new(Ecu::Steering, session, index, &package[start..end])
}

fn send_all(e: &mut EcuUpdater, session: u32, package: &[u8]) {
    request(e, session, package);
    for i in 0..package.len().div_ceil(BLOCK_BYTES) as u32 {
        e.on_block(&block(session, package, i));
    }
}

fn run_ms(e: &mut EcuUpdater, ms: u32) {
    for _ in 0..ms / DT {
        e.tick(DT);
    }
}

fn good() -> Vec<u8> {
    PackageSpec::steering("1.1.0", GOOD_IMAGE).build()
}

fn state(e: &EcuUpdater) -> (UpdateState, UpdateError) {
    (e.status().state, e.status().error)
}

#[test]
fn a_new_ecu_runs_the_factory_image() {
    let e = ecu();
    assert_eq!(e.app(), Some(&LogicalImage::default()));
    assert_eq!(e.active_version(), FACTORY_VERSION);
    assert_eq!(state(&e), (UpdateState::Idle, UpdateError::None));
}

#[test]
fn a_committed_update_replaces_the_active_image() {
    let mut e = ecu();
    let package = good();
    send_all(&mut e, 1, &package);
    assert_eq!(state(&e), (UpdateState::Staged, UpdateError::None));
    assert_eq!(e.app(), Some(&LogicalImage::default()), "still the old one");

    e.on_ctrl(ctrl(1, CtrlCommand::Activate));
    assert_eq!(e.app(), None, "nothing runs while the ECU reboots");
    run_ms(&mut e, REBOOT_MS);
    assert_eq!(state(&e), (UpdateState::Trial, UpdateError::None));
    assert_eq!(e.app().unwrap().output_limit, Some(0.1));
    assert_eq!(e.active_version(), FACTORY_VERSION, "a trial is not active");

    e.on_ctrl(ctrl(1, CtrlCommand::Commit));
    assert_eq!(state(&e), (UpdateState::Committed, UpdateError::None));
    assert_eq!(e.active_version(), "1.1.0");
    run_ms(&mut e, 10_000);
    assert_eq!(e.app().unwrap().output_limit, Some(0.1));
}

#[test]
fn blocks_are_accepted_in_order_and_acknowledged() {
    let mut e = ecu();
    let package = good();
    assert!(package.len() > 2 * BLOCK_BYTES, "the test needs 3 blocks");
    request(&mut e, 1, &package);
    let next = |ack: Option<BlockAck>| ack.map(|a| a.next);

    assert_eq!(next(e.on_block(&block(1, &package, 0))), Some(1));
    assert_eq!(next(e.on_block(&block(1, &package, 0))), Some(1), "repeat");
    assert_eq!(next(e.on_block(&block(1, &package, 2))), Some(1), "a gap");
    assert_eq!(next(e.on_block(&block(9, &package, 1))), None, "session");
    let mut damaged = block(1, &package, 1);
    damaged.data[0] ^= 1;
    assert_eq!(next(e.on_block(&damaged)), None, "CRC");
    assert_eq!(e.status().received_blocks, 1);
}

#[test]
fn a_repeated_request_resumes_after_the_last_block() {
    let mut e = ecu();
    let package = good();
    request(&mut e, 1, &package);
    e.on_block(&block(1, &package, 0));
    e.on_block(&block(1, &package, 1));
    request(&mut e, 1, &package);
    assert_eq!(state(&e).0, UpdateState::Receiving);
    assert_eq!(e.status().received_blocks, 2);
}

#[test]
fn a_transfer_that_stops_is_given_up() {
    let mut e = ecu();
    let package = good();
    request(&mut e, 1, &package);
    e.on_block(&block(1, &package, 0));
    run_ms(&mut e, RECEIVE_TIMEOUT_MS - DT);
    assert_eq!(state(&e).0, UpdateState::Receiving);
    run_ms(&mut e, DT);
    assert_eq!(state(&e), (UpdateState::Rejected, UpdateError::Timeout));
    assert_eq!(e.app(), Some(&LogicalImage::default()));
}

#[test]
fn a_package_size_that_cannot_be_stored_is_refused() {
    for (size, error) in [
        (0, UpdateError::BadSize),
        (MAX_PACKAGE_BYTES + 1, UpdateError::NoSpace),
    ] {
        let mut e = ecu();
        let package_bytes = size;
        e.on_ctrl(ctrl(1, CtrlCommand::Request { package_bytes }));
        assert_eq!(state(&e), (UpdateState::Rejected, error));
    }
}

#[test]
fn packages_that_fail_verification_are_rejected_with_the_reason() {
    let base = PackageSpec::steering("1.1.0", GOOD_IMAGE);
    let mut damaged_payload = base.build();
    *damaged_payload.last_mut().unwrap() ^= 1;
    let mut damaged_manifest = base.build();
    let version_at = damaged_manifest
        .windows(5)
        .position(|w| w == b"1.1.0")
        .unwrap();
    damaged_manifest[version_at] = b'9';
    let cases: Vec<(&str, Vec<u8>, UpdateError)> = vec![
        ("payload", damaged_payload, UpdateError::HashMismatch),
        ("manifest", damaged_manifest, UpdateError::SignatureInvalid),
        (
            "other key",
            PackageSpec {
                seed: [7; 32],
                ..base.clone()
            }
            .build(),
            UpdateError::SignatureInvalid,
        ),
        (
            "unknown key id",
            PackageSpec {
                key_id: "someone-else",
                ..base.clone()
            }
            .build(),
            UpdateError::UnknownKey,
        ),
        (
            "downgrade",
            PackageSpec::steering("0.9.0", GOOD_IMAGE).build(),
            UpdateError::Downgrade,
        ),
        (
            "security version",
            PackageSpec {
                security_version: 0,
                ..base.clone()
            }
            .build(),
            UpdateError::RollbackBlocked,
        ),
        (
            "config schema",
            PackageSpec {
                config_schema: 1,
                ..base.clone()
            }
            .build(),
            UpdateError::Incompatible,
        ),
        (
            "another ECU",
            PackageSpec::engine("1.1.0", GOOD_IMAGE).build(),
            UpdateError::Incompatible,
        ),
        ("garbage", vec![0; 300], UpdateError::BadPackage),
    ];
    for (name, package, error) in cases {
        let mut e = ecu();
        send_all(&mut e, 1, &package);
        assert_eq!(state(&e), (UpdateState::Rejected, error), "{name}");
        e.on_ctrl(ctrl(1, CtrlCommand::Activate));
        assert_eq!(e.app(), Some(&LogicalImage::default()), "{name}");
        assert_eq!(e.active_version(), FACTORY_VERSION, "{name}");
    }
}

#[test]
fn an_image_that_does_not_boot_is_rolled_back_when_the_attempts_run_out() {
    let mut e = ecu();
    send_all(
        &mut e,
        1,
        &PackageSpec::steering("1.1.0", NO_BOOT_IMAGE).build(),
    );
    e.on_ctrl(ctrl(1, CtrlCommand::Activate));
    // two attempts, then the boot of the previous image
    run_ms(&mut e, (TRIAL_BOOTS + 1) * REBOOT_MS - DT);
    assert_eq!(e.app(), None);
    run_ms(&mut e, DT);
    assert_eq!(e.app(), Some(&LogicalImage::default()));
    assert_eq!(
        state(&e),
        (UpdateState::RolledBack, UpdateError::BootFailed)
    );
    assert_eq!(e.active_version(), FACTORY_VERSION);
}

#[test]
fn a_payload_that_is_not_an_image_does_not_boot() {
    let mut e = ecu();
    send_all(
        &mut e,
        1,
        &PackageSpec::steering("1.1.0", "not an image").build(),
    );
    e.on_ctrl(ctrl(1, CtrlCommand::Activate));
    run_ms(&mut e, (TRIAL_BOOTS + 1) * REBOOT_MS);
    assert_eq!(
        state(&e),
        (UpdateState::RolledBack, UpdateError::BootFailed)
    );
}

#[test]
fn without_a_commit_the_ecu_goes_back_by_itself() {
    let mut e = ecu();
    send_all(&mut e, 1, &good());
    e.on_ctrl(ctrl(1, CtrlCommand::Activate));
    run_ms(&mut e, REBOOT_MS + 5000 - DT);
    assert_eq!(state(&e).0, UpdateState::Trial);
    run_ms(&mut e, DT + REBOOT_MS);
    assert_eq!(state(&e), (UpdateState::RolledBack, UpdateError::Timeout));
    assert_eq!(e.app(), Some(&LogicalImage::default()));
}

#[test]
fn abort_leaves_the_active_image_as_it_was_in_every_phase() {
    let package = good();
    // before the ECU has even seen the Request
    let mut e = ecu();
    e.on_ctrl(ctrl(1, CtrlCommand::Abort));
    assert_eq!(state(&e), (UpdateState::Aborted, UpdateError::Aborted));
    request(&mut e, 1, &package);
    assert_eq!(state(&e).0, UpdateState::Aborted, "a late Request is stale");

    // while receiving
    let mut e = ecu();
    request(&mut e, 1, &package);
    e.on_block(&block(1, &package, 0));
    e.on_ctrl(ctrl(1, CtrlCommand::Abort));
    assert_eq!(state(&e), (UpdateState::Aborted, UpdateError::Aborted));

    // staged: the next boot must not try the new image
    let mut e = ecu();
    send_all(&mut e, 1, &package);
    e.on_ctrl(ctrl(1, CtrlCommand::Abort));
    assert_eq!(state(&e), (UpdateState::Aborted, UpdateError::Aborted));
    send_all(&mut e, 2, &package);
    assert_eq!(state(&e).0, UpdateState::Staged, "can be tried again");

    // on trial: back to the previous image, through a reboot
    let mut e = ecu();
    send_all(&mut e, 1, &package);
    e.on_ctrl(ctrl(1, CtrlCommand::Activate));
    run_ms(&mut e, REBOOT_MS);
    e.on_ctrl(ctrl(1, CtrlCommand::Abort));
    assert_eq!(e.app(), None);
    run_ms(&mut e, REBOOT_MS);
    assert_eq!(state(&e), (UpdateState::RolledBack, UpdateError::Aborted));
    assert_eq!(e.app(), Some(&LogicalImage::default()));
}

#[test]
fn commands_of_another_session_or_phase_are_ignored() {
    let mut e = ecu();
    send_all(&mut e, 5, &good());
    for (session, command) in [
        (4, CtrlCommand::Activate),
        (4, CtrlCommand::Abort),
        (5, CtrlCommand::Commit),
        (6, CtrlCommand::Request { package_bytes: 10 }),
        (4, CtrlCommand::Request { package_bytes: 10 }),
    ] {
        e.on_ctrl(ctrl(session, command));
        assert_eq!(state(&e).0, UpdateState::Staged, "{command:?}");
        assert_eq!(e.status().session, 5);
    }
}

#[test]
fn late_frames_of_an_earlier_session_do_not_touch_the_result() {
    let mut e = ecu();
    request(&mut e, 5, &good());
    e.on_ctrl(ctrl(5, CtrlCommand::Abort));
    for command in [
        CtrlCommand::Abort,
        CtrlCommand::Request { package_bytes: 10 },
    ] {
        e.on_ctrl(ctrl(4, command));
        assert_eq!((e.status().session, state(&e).0), (5, UpdateState::Aborted));
    }
}

#[test]
fn a_higher_security_version_blocks_older_ones_for_good() {
    let mut e = ecu();
    let newer = PackageSpec {
        security_version: 3,
        ..PackageSpec::steering("1.1.0", GOOD_IMAGE)
    };
    send_all(&mut e, 1, &newer.build());
    e.on_ctrl(ctrl(1, CtrlCommand::Activate));
    run_ms(&mut e, REBOOT_MS);
    e.on_ctrl(ctrl(1, CtrlCommand::Commit));

    let older = PackageSpec {
        security_version: 2,
        ..PackageSpec::steering("1.2.0", GOOD_IMAGE)
    };
    send_all(&mut e, 2, &older.build());
    assert_eq!(
        state(&e),
        (UpdateState::Rejected, UpdateError::RollbackBlocked)
    );
}

#[test]
fn the_built_in_trust_key_is_the_public_half_of_the_demo_seed() {
    assert_eq!(
        sdv_core::fota::keys::DEMO_PUBLIC_KEY,
        sdv_sec::ed25519_public_key(&DEMO_SEED)
    );
}
