//! A FOTA trial with the real launcher and the real `sdv-picarx-health`: a good image is kept, a
//! bad one rolls back to the version before it. Only the Robot HAT is replaced.
#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sdv_core::config::Config;
use sdv_core::platform::{PlatformInputs, VehicleExecutor, VehiclePlatform};
use sdv_core::runtime::{VehicleActuation, VehicleRuntime, VirtualEcuId};
use sdv_core::runtime_host::ECU_PERIOD;
use sdv_fota::linux::{run_selected_image, FileBootControl, FileSlotStorage};
use sdv_fota::{BootControl, Slot, TrialImage, TrialOutcome, VersionString};
use sdv_picarx::demo::Variant;
use sdv_picarx::health::{observation_for, HealthServer, RuntimeHealth};
use sdv_picarx::output_hold::StickyOutputHold;
use sdv_picarx::vehicle_host::HealthReportingPlatform;

const FAULT: &str = "SDV_TEST_FAULT";
const SOCKET: &str = "SDV_TEST_HEALTH_SOCKET";

/// A stationary car that nobody drives.
struct ParkedCar;

impl VehiclePlatform for ParkedCar {
    type Error = ();
    fn sample(&mut self) -> Result<PlatformInputs, ()> {
        Ok(PlatformInputs::default())
    }
    fn apply(&mut self, _: VehicleActuation) -> Result<(), ()> {
        Ok(())
    }
    fn stop(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

/// Not a test of its own: the slot image below re-executes this test binary to become a vehicle
/// process. It does nothing in a normal test run, where the variables are not set.
#[test]
fn vehicle_image_process() {
    let (Ok(fault), Ok(socket)) = (std::env::var(FAULT), std::env::var(SOCKET)) else {
        return;
    };
    let config = Config::default();
    let health = Arc::new(RuntimeHealth::new(
        Duration::from_secs(1),
        0.02,
        0.0,
        observation_for(&config),
    ));
    let mut runtime = VehicleRuntime::new(config);
    match fault.as_str() {
        "none" => {}
        // The demo's v1.2.0, exactly as `sdv-picarx` applies it.
        "broken" => {
            let ecu = Variant::from_label(Some("broken")).stopped_ecu().unwrap();
            runtime.set_ecu_enabled(ecu, false);
        }
        // Two silent ECUs: the watchdog latches an E-stop.
        "estop" => {
            runtime.set_ecu_enabled(VirtualEcuId::Engine, false);
            runtime.set_ecu_enabled(VirtualEcuId::Brake, false);
        }
        other => panic!("unknown fault {other}"),
    }
    let _server = HealthServer::bind(PathBuf::from(socket), Arc::clone(&health)).unwrap();
    let platform = HealthReportingPlatform::new(
        ParkedCar,
        health,
        true,
        StickyOutputHold::new(false),
        None,
        None,
    );
    let mut executor = VehicleExecutor::new(runtime, platform);
    // No deadline check here: a busy CI machine must not look like a broken image.
    loop {
        executor.cycle().unwrap();
        std::thread::sleep(ECU_PERIOD);
    }
}

struct Car {
    root: PathBuf,
    boot: FileBootControl,
}

impl Car {
    /// v1.1.0 is active in slot A and `image` waits in slot B as v1.2.0.
    fn with_trial(name: &str, image: &str, trial_window_ms: u32) -> Car {
        let root = std::env::temp_dir().join(format!("sdv-health-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut boot = FileBootControl::new(&root);
        boot.initialize(Slot::A, "1.1.0", 1).unwrap();
        write_image(
            &root,
            Slot::A,
            "#!/bin/sh\necho previous > \"$0.started\"\n",
        );
        write_image(&root, Slot::B, image);
        boot.schedule_trial(TrialImage {
            slot: Slot::B,
            version: VersionString::try_from_str("1.2.0").unwrap(),
            security_version: 1,
            boots_left: 2,
            trial_window_ms,
        })
        .unwrap();
        Car { root, boot }
    }

    /// One start of the launcher service. Returns what the health command said last.
    fn start(&self) -> (bool, String) {
        let log = self.root.join("health.log");
        let _ = fs::remove_file(self.root.join("health.sock"));
        let health = self.root.join("health");
        write_executable(
            &health,
            &format!(
                "#!/bin/sh\nexec {} \"$@\" 2>> {}\n",
                env!("CARGO_BIN_EXE_sdv-picarx-health"),
                log.display()
            ),
        );
        let args = [
            OsString::from("--socket"),
            self.root.join("health.sock").into(),
        ];
        let started = run_selected_image(&self.root, &health, &args).is_ok();
        let said = fs::read_to_string(log).unwrap_or_default();
        (started, said.lines().last().unwrap_or_default().to_owned())
    }

    fn assert_rolled_back(&self) {
        let state = self.boot.state().unwrap();
        assert_eq!(state.active, Slot::A);
        assert_eq!(state.active_version, "1.1.0");
        assert!(state.trial.is_none());
        assert_eq!(state.last_trial.unwrap().outcome, TrialOutcome::RolledBack);
        // systemd starts the launcher again: the version before the update runs.
        let previous = FileSlotStorage::new(&self.root).image_path(Slot::A);
        let mark = PathBuf::from(format!("{}.started", previous.display()));
        assert!(!mark.exists());
        assert!(self.start().0);
        assert!(mark.exists());
    }
}

impl Drop for Car {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_executable(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_image(root: &Path, slot: Slot, contents: &str) {
    let storage = FileSlotStorage::new(root);
    let path = storage.image_path(slot);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    write_executable(&path, contents);
    storage.record_image_integrity(slot).unwrap();
}

fn vehicle_image(fault: &str) -> String {
    format!(
        "#!/bin/sh\nroot=$(dirname \"$0\")\nwhile [ ! -e \"$root/health\" ]; do root=$(dirname \"$root\"); done\n\
         export {FAULT}={fault} {SOCKET}=\"$root/health.sock\"\n\
         exec {} --exact vehicle_image_process --nocapture\n",
        std::env::current_exe().unwrap().display()
    )
}

#[test]
fn a_good_image_is_committed() {
    let car = Car::with_trial("good", &vehicle_image("none"), 20_000);
    car.start();
    let state = car.boot.state().unwrap();
    assert_eq!(state.last_trial.unwrap().outcome, TrialOutcome::Committed);
    assert_eq!(state.active, Slot::B);
    assert_eq!(state.active_version, "1.2.0");
}

#[test]
fn an_image_that_does_not_start_rolls_back() {
    let car = Car::with_trial("noboot", "#!/bin/sh\nexit 1\n", 5_000);
    car.start();
    car.assert_rolled_back();
}

#[test]
fn the_broken_demo_version_whose_steering_sends_no_alive_rolls_back() {
    let car = Car::with_trial("broken", &vehicle_image("broken"), 5_000);
    let (_, said) = car.start();
    assert!(said.contains("degraded"), "health said: {said}");
    car.assert_rolled_back();
}

#[test]
fn an_image_that_causes_an_estop_rolls_back() {
    let car = Car::with_trial("estop", &vehicle_image("estop"), 5_000);
    let (_, said) = car.start();
    assert!(said.contains("E-stop"), "health said: {said}");
    car.assert_rolled_back();
}
