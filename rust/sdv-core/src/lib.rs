//! SDV core: Model layer + fixed-step simulation, usable natively and from
//! the browser (WebAssembly, plain C ABI - no wasm-bindgen required).

pub mod bus;
pub mod config;
pub mod config_log;
pub mod failsafe;
pub mod fota;
pub mod model;
pub mod nvm;
pub mod platform;
pub mod platform_sim;
pub mod rte;
pub mod runtime;
pub mod runtime_host;
pub mod safety;
pub mod scenario;
pub mod sim;
pub mod swc;
pub mod telemetry;
pub mod trial;

use bus::Node;
use config_log::ConfigLog;
use nvm::{MemStorage, Nvm, Slot, SlotStatus, Source};
use sim::{Component, Row, Sim};
use std::sync::Mutex;
use trial::{ConfigTrial, FailReason, TrialEvent, TrialState};

static SIM: Mutex<Option<Sim>> = Mutex::new(None);
static OUT: Mutex<[f32; 40]> = Mutex::new([0.0; 40]);

static NVM: Mutex<Option<Nvm<MemStorage>>> = Mutex::new(None);
/// Trial application of the config that was just booted (ADR-0003 §5), and the log of the config lifecycle.
static TRIAL: Mutex<ConfigTrial> = Mutex::new(ConfigTrial::new());
static CONFIG_LOG: Mutex<ConfigLog> = Mutex::new(ConfigLog::new());
/// Scratch buffer the host reads after calls that return text / bytes (`sdv_buf_ptr` / `sdv_buf_len`).
static BUF: Mutex<Vec<u8>> = Mutex::new(Vec::new());

fn with_nvm<R>(f: impl FnOnce(&mut Nvm<MemStorage>) -> R) -> R {
    let mut g = NVM.lock().unwrap();
    f(g.get_or_insert_with(|| Nvm::new(MemStorage::default())))
}

fn set_buf(bytes: Vec<u8>) {
    *BUF.lock().unwrap() = bytes;
}

fn slot_of(i: i32) -> Slot {
    if i == 0 {
        Slot::Active
    } else {
        Slot::Backup
    }
}

fn with_sim<R>(f: impl FnOnce(&mut Sim) -> R) -> R {
    let mut g = SIM.lock().unwrap();
    f(g.get_or_insert_with(Sim::new))
}

/// Layout of the buffer returned by `sdv_out_ptr`:
/// [t, x, y, yaw, v, yaw_rate, wheel_omega, throttle, brake, steer,
///  drive_accel_cmd, brake_decel_cmd, steer_angle_cmd, estop, system_state,
///  silent_ms[engine, brake, steering, vehicledynamics],
///  failsafe[engine ECU, brake ECU, steering ECU],  (bit0: DriverInput timeout, bit1: Safety timeout)
///  injected faults: stalled[engine, brake, steering, plant, vcu], bus_down]  (1.0 = active)
///  config trial (ADR-0003 §5): [28] state (0 none, 1 running, 2 passed, 3 rolled back), [29] remaining ms while
///  running, [30] why it was rolled back (1 degraded, 2 estop), [31] generation of the running config (0 = factory defaults)
pub const OUT_LEN: usize = 32;

fn publish(
    row: &Row,
    status: &[safety::SwcStatus; 4],
    failsafe: &[failsafe::FailsafeStatus; 3],
    faults: &[f32; 6],
) {
    let mut o = OUT.lock().unwrap();
    o[..15].copy_from_slice(&[
        row.state.t,
        row.state.x,
        row.state.y,
        row.state.yaw,
        row.state.v,
        row.state.yaw_rate,
        row.state.wheel_omega,
        row.input.throttle,
        row.input.brake,
        row.input.steer,
        row.cmd.drive_accel_cmd,
        row.cmd.brake_decel_cmd,
        row.cmd.steer_angle_cmd,
        row.safety.estop as u8 as f32,
        row.safety.system_state as u8 as f32,
    ]);
    for (i, st) in status.iter().enumerate() {
        o[15 + i] = st.silent_ms as f32;
    }
    for (i, f) in failsafe.iter().enumerate() {
        o[19 + i] = (f.driver_timeout as u8 | (f.safety_timeout as u8) << 1) as f32;
    }
    o[22..28].copy_from_slice(faults);
}

#[no_mangle]
pub extern "C" fn sdv_reset() {
    with_sim(|s| s.reset());
}

/// 1: follow the built-in demo scenario, 0: external (GUI) input.
#[no_mangle]
pub extern "C" fn sdv_use_scenario(on: i32) {
    with_sim(|s| s.set_use_scenario(on != 0));
}

#[no_mangle]
pub extern "C" fn sdv_set_input(throttle: f32, brake: f32, steer: f32) {
    with_sim(|s| {
        s.input_mut().throttle = throttle.clamp(0.0, 1.0);
        s.input_mut().brake = brake.clamp(0.0, 1.0);
        s.input_mut().steer = steer.clamp(-1.0, 1.0);
    });
}

/// Requested gear (ADR-0007): 0 N, 1 D, 2 R. Anything else is ignored.
#[no_mangle]
pub extern "C" fn sdv_set_gear(gear: i32) {
    let gear = match gear {
        0 => model::Gear::N,
        1 => model::Gear::D,
        2 => model::Gear::R,
        _ => return,
    };
    with_sim(|s| s.input_mut().gear = gear);
}

/// Engaged gear (0 N, 1 D, 2 R); it differs from the requested one while a change waits.
#[no_mangle]
pub extern "C" fn sdv_gear() -> i32 {
    with_sim(|s| s.gear() as i32)
}

#[no_mangle]
pub extern "C" fn sdv_set_estop(on: i32) {
    with_sim(|s| s.set_estop_request(on != 0));
}

/// Fault injection: stall (1) / resume (0) a SWC. `component`: 0 engine, 1 brake, 2 steering, 3 vehicledynamics.
#[no_mangle]
pub extern "C" fn sdv_set_stall(component: i32, on: i32) {
    let c = match component {
        0 => Component::Engine,
        1 => Component::Brake,
        2 => Component::Steering,
        3 => Component::VehicleDynamics,
        _ => return,
    };
    with_sim(|s| s.set_stall(c, on != 0));
}

/// Vehicle-bus faults: delay in ticks (10 ms), frame loss in per mille, `down` = 1 loses every frame.
/// The direct ECU -> plant links are not affected.
#[no_mangle]
pub extern "C" fn sdv_set_bus(delay_ticks: i32, loss_permille: i32, down: i32) {
    with_sim(|s| {
        s.set_bus_delay_ticks(delay_ticks.max(0) as u64);
        s.set_bus_loss_permille(loss_permille.max(0) as u32);
        s.set_bus_down(down != 0);
    });
}

/// Stall (1) / resume (0) the VCU (DriverInput + Safety).
#[no_mangle]
pub extern "C" fn sdv_set_vcu_stall(on: i32) {
    with_sim(|s| s.set_vcu_stall(on != 0));
}

/// Advance `n` 10 ms ticks; the last row is readable via `sdv_out_ptr`.
///
/// While a config trial runs (`sdv_trial_start`) every tick is judged; if the new config makes the system Degraded
/// or EStop, the update is abandoned and the previous config is booted before the next tick.
#[no_mangle]
pub extern "C" fn sdv_step(n: i32) {
    let mut last: Option<Row> = None;
    for _ in 0..n.max(0) {
        let (row, driver_estop) = with_sim(|s| {
            let row = s.step_10ms();
            (row, s.estop_requested())
        });
        let event = TRIAL
            .lock()
            .unwrap()
            .tick(10, row.safety.system_state, driver_estop);
        match event {
            TrialEvent::None => {}
            TrialEvent::Passed => {
                log_event(row.state.t, "trial_passed", String::new());
            }
            TrialEvent::Failed(reason) => abandon_failed_update(reason, row.state.t),
        }
        last = Some(row);
    }
    let Some(row) = last else { return };
    let (status, fs, faults) = with_sim(|s| {
        let fs = [Node::Engine, Node::Brake, Node::Steering].map(|n| s.ecu_failsafe(n));
        let f = |b: bool| b as u8 as f32;
        let faults = [
            f(s.is_stalled(Component::Engine)),
            f(s.is_stalled(Component::Brake)),
            f(s.is_stalled(Component::Steering)),
            f(s.is_stalled(Component::VehicleDynamics)),
            f(s.vcu_stalled()),
            f(s.bus_is_down()),
        ];
        (s.swc_status(), fs, faults)
    });
    publish(&row, &status, &fs, &faults);
    publish_trial();
}

/// Put the trial verdict and the config generation into the tail of the output buffer.
fn publish_trial() {
    let seq = with_nvm(|n| n.active_seq());
    let state = TRIAL.lock().unwrap().state();
    let mut o = OUT.lock().unwrap();
    o[28] = state.code() as f32;
    o[29] = match state {
        TrialState::Running { remaining_ms, .. } => remaining_ms as f32,
        _ => 0.0,
    };
    o[30] = match state {
        TrialState::RolledBack(reason) => reason.code() as f32,
        _ => 0.0,
    };
    o[31] = seq as f32;
}

fn log_event(t_s: f32, event: &'static str, detail: String) {
    let seq = with_nvm(|n| n.active_seq());
    CONFIG_LOG.lock().unwrap().push(t_s, event, seq, detail);
}

/// The trial failed: give up on the new config, boot the previous one, and say so in the log.
fn abandon_failed_update(reason: FailReason, t_s: f32) {
    log_event(t_s, "trial_failed", reason.name().to_string());
    let went_back_to_defaults = with_nvm(|n| {
        let had_backup = n.load().slots[Slot::Backup as usize] != SlotStatus::Empty;
        n.abandon_update().ok();
        !had_backup
    });
    boot_from_nvm();
    log_event(
        0.0,
        "rolled_back",
        if went_back_to_defaults {
            "factory defaults".to_string()
        } else {
            "previous config".to_string()
        },
    );
}

#[no_mangle]
pub extern "C" fn sdv_out_ptr() -> *const f32 {
    // The buffer lives in a static, so the pointer stays valid.
    let g = OUT.lock().unwrap();
    g.as_ptr()
}

#[no_mangle]
pub extern "C" fn sdv_out_len() -> i32 {
    OUT_LEN as i32
}

// ---------------------------------------------------------------------------
// Config / NVM (ADR-0003). Text and bytes go through host-allocated memory and
// the scratch buffer.
// ---------------------------------------------------------------------------

/// Allocate `n` bytes of WASM memory for the host to write into. Release with `sdv_free`.
#[no_mangle]
pub extern "C" fn sdv_alloc(n: i32) -> *mut u8 {
    let mut v = vec![0u8; n.max(0) as usize];
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

/// # Safety
/// `ptr` / `n` must be a pair previously returned by / passed to `sdv_alloc` (or `ptr` null), and not freed twice.
/// The WASM host calls this through the C ABI, where the signature is the same either way.
#[no_mangle]
pub unsafe extern "C" fn sdv_free(ptr: *mut u8, n: i32) {
    if !ptr.is_null() && n >= 0 {
        // SAFETY: the pair comes from `sdv_alloc`, which leaked a Vec of exactly this length/capacity.
        unsafe { drop(Vec::from_raw_parts(ptr, n as usize, n as usize)) }
    }
}

fn host_bytes<'a>(ptr: *const u8, n: i32) -> &'a [u8] {
    if ptr.is_null() || n <= 0 {
        return &[];
    }
    // SAFETY: the host passes a region it allocated with `sdv_alloc` and filled.
    unsafe { std::slice::from_raw_parts(ptr, n as usize) }
}

#[no_mangle]
pub extern "C" fn sdv_buf_ptr() -> *const u8 {
    BUF.lock().unwrap().as_ptr()
}

#[no_mangle]
pub extern "C" fn sdv_buf_len() -> i32 {
    BUF.lock().unwrap().len() as i32
}

/// Boot: load the config from the NVM (Active, else Backup, else defaults) and restart the sim with it.
/// Returns the source: 0 active, 1 backup, 2 defaults.
#[no_mangle]
pub extern "C" fn sdv_boot() -> i32 {
    let source = boot_from_nvm();
    // a plain boot has no trial: the host asks for one afterwards with `sdv_trial_start`
    TRIAL.lock().unwrap().cancel();
    source
}

/// Load the config from the NVM, restart the sim with it and log the boot. Returns the source code of `sdv_boot`.
fn boot_from_nvm() -> i32 {
    let loaded = with_nvm(|n| n.load());
    let seq = with_nvm(|n| n.active_seq());
    with_sim(|s| s.set_config(loaded.config));
    let (code, name) = match loaded.source {
        Source::Active => (0, "active"),
        Source::Backup => (1, "backup"),
        Source::Defaults => (2, "defaults"),
    };
    let mut log = CONFIG_LOG.lock().unwrap();
    log.next_boot();
    log.push(0.0, "boot", seq, name);
    code
}

/// Put the JSON of the running config into the buffer.
#[no_mangle]
pub extern "C" fn sdv_config_json() {
    let json = with_sim(|s| config::to_json(s.config()));
    set_buf(json.into_bytes());
}

/// Put the derived values of the running config (minimum turn radius, lateral acceleration limit,
/// critical speed, and the full-lock turn curve over the speed range) into the buffer as JSON.
#[no_mangle]
pub extern "C" fn sdv_derived_json() {
    let json = with_sim(|s| s.config().derived_json());
    set_buf(json.into_bytes());
}

/// Largest steering angle [rad] that takes effect at speed `v` [m/s] on the running config (tyre grip limit).
/// The host uses it to shape driver input (e.g. keyboard steering) without duplicating the formula.
#[no_mangle]
pub extern "C" fn sdv_max_steer_at_speed(v: f32) -> f32 {
    with_sim(|s| s.config().max_steer_at_speed(v))
}

/// Same as `sdv_derived_json`, but for a config JSON being edited (not stored, not applied): lets the host show
/// the derived values live. 0 ok (report in the buffer), 1 invalid (the problems, one `path: reason` per line,
/// are in the buffer), 2 not UTF-8.
#[no_mangle]
pub extern "C" fn sdv_derived_json_for(ptr: *const u8, n: i32) -> i32 {
    let Ok(json) = std::str::from_utf8(host_bytes(ptr, n)) else {
        return 2;
    };
    match config::parse(json) {
        Ok(c) => {
            set_buf(c.derived_json().into_bytes());
            0
        }
        Err(errors) => {
            set_buf(
                errors
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .into_bytes(),
            );
            1
        }
    }
}

/// Put the JSON of the built-in default config into the buffer.
#[no_mangle]
pub extern "C" fn sdv_default_config_json() {
    set_buf(config::to_json(&config::Config::default()).into_bytes());
}

/// Validate and store a config JSON. 0 ok, 1 invalid (the problems, one `path: reason` per line, are in the buffer),
/// 2 not UTF-8. Nothing is stored unless 0. It takes effect on the next `sdv_boot`.
#[no_mangle]
pub extern "C" fn sdv_nvm_commit(ptr: *const u8, n: i32) -> i32 {
    let Ok(json) = std::str::from_utf8(host_bytes(ptr, n)) else {
        return 2;
    };
    match with_nvm(|nvm| nvm.commit(json)) {
        Ok(seq) => {
            let t_s = with_sim(|s| s.state().t);
            CONFIG_LOG.lock().unwrap().push(
                t_s,
                "commit",
                seq,
                "stored; takes effect at the next boot",
            );
            0
        }
        Err(nvm::NvmError::Invalid(errors)) => {
            let text = errors
                .iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            set_buf(text.into_bytes());
            1
        }
        Err(nvm::NvmError::NoBackup) => 1,
    }
}

/// `Active <- Backup`. 0 ok, 1 no valid backup. Takes effect on the next `sdv_boot`.
#[no_mangle]
pub extern "C" fn sdv_nvm_rollback() -> i32 {
    match with_nvm(|nvm| nvm.rollback()) {
        Ok(seq) => {
            let t_s = with_sim(|s| s.state().t);
            CONFIG_LOG.lock().unwrap().push(
                t_s,
                "rollback",
                seq,
                "manual; takes effect at the next boot",
            );
            0
        }
        Err(_) => 1,
    }
}

/// Trial window limits [ms]: the Watchdog runs every 100 ms, so a shorter window cannot judge anything.
const TRIAL_MIN_MS: i32 = 100;
const TRIAL_MAX_MS: i32 = 60_000;

/// Put the config that was just booted on probation for `window_ms` of simulated time (ADR-0003 §5). If the system
/// goes Degraded or EStop in that time (an E-Stop the driver asked for does not count), `sdv_step` abandons the update
/// by itself: the NVM goes back to the previous config (or the factory defaults when there was none) and the sim
/// reboots with it. The verdict is in the output buffer (see `OUT_LEN`) and the config log.
/// 0 ok, 1 the window is outside 100..=60000 ms (nothing changes). A boot (`sdv_boot`) ends any trial.
#[no_mangle]
pub extern "C" fn sdv_trial_start(window_ms: i32) -> i32 {
    if !(TRIAL_MIN_MS..=TRIAL_MAX_MS).contains(&window_ms) {
        return 1;
    }
    TRIAL.lock().unwrap().start(window_ms as u32);
    let t_s = with_sim(|s| s.state().t);
    log_event(t_s, "trial_started", format!("{window_ms} ms"));
    0
}

/// End a running trial without a verdict (the config stays).
#[no_mangle]
pub extern "C" fn sdv_trial_cancel() {
    let was_running = matches!(TRIAL.lock().unwrap().state(), TrialState::Running { .. });
    TRIAL.lock().unwrap().cancel();
    if was_running {
        let t_s = with_sim(|s| s.state().t);
        log_event(t_s, "trial_cancelled", String::new());
    }
}

/// Put the log of the config lifecycle (boots, commits, trials and their verdicts) into the buffer as a JSON array:
/// `{boot, t_s, event, seq, detail}`. `t_s` is simulated time since that boot; `seq` is the generation of the
/// Active config (0 = the factory defaults).
#[no_mangle]
pub extern "C" fn sdv_config_log_json() {
    let json = CONFIG_LOG.lock().unwrap().to_json();
    set_buf(json.into_bytes());
}

/// Slot status: -1 empty, -2 corrupt, otherwise the sequence number. `slot`: 0 active, 1 backup.
#[no_mangle]
pub extern "C" fn sdv_nvm_slot_status(slot: i32) -> i32 {
    match with_nvm(|nvm| nvm.load().slots[slot_of(slot) as usize]) {
        SlotStatus::Empty => -1,
        SlotStatus::Corrupt => -2,
        SlotStatus::Valid { seq } => seq as i32,
    }
}

/// Copy the raw bytes of a slot into the buffer (to persist them). 1 if the slot has data, 0 if empty.
#[no_mangle]
pub extern "C" fn sdv_nvm_read(slot: i32) -> i32 {
    match with_nvm(|nvm| nvm.storage().read(slot_of(slot))) {
        Some(bytes) => {
            set_buf(bytes);
            1
        }
        None => {
            set_buf(Vec::new());
            0
        }
    }
}

/// Restore the raw bytes of a slot (previously saved with `sdv_nvm_read`).
#[no_mangle]
pub extern "C" fn sdv_nvm_write(slot: i32, ptr: *const u8, n: i32) {
    let bytes = host_bytes(ptr, n).to_vec();
    with_nvm(|nvm| nvm.storage_mut().write(slot_of(slot), bytes));
}

#[no_mangle]
pub extern "C" fn sdv_nvm_erase(slot: i32) {
    with_nvm(|nvm| nvm.storage_mut().erase(slot_of(slot)));
}

/// Fault injection: flip a byte in the middle of a slot.
#[no_mangle]
pub extern "C" fn sdv_nvm_corrupt(slot: i32) {
    with_nvm(|nvm| {
        let slot = slot_of(slot);
        if let Some(mut bytes) = nvm.storage().read(slot) {
            let mid = bytes.len() / 2;
            if let Some(b) = bytes.get_mut(mid) {
                *b ^= 0xFF;
            }
            nvm.storage_mut().write(slot, bytes);
        }
    });
}

/// Validate and install a scenario JSON (inputs + timed events). 0 ok, 1 invalid (the problems, one
/// `path: reason` per line, are in the buffer; the running scenario is unchanged), 2 not UTF-8.
/// Scenario mode is switched with `sdv_use_scenario`; `sdv_reset` replays the scenario from the start.
#[no_mangle]
pub extern "C" fn sdv_set_scenario(ptr: *const u8, n: i32) -> i32 {
    let Ok(json) = std::str::from_utf8(host_bytes(ptr, n)) else {
        return 2;
    };
    match scenario::parse(json) {
        Ok(sc) => {
            with_sim(|s| s.set_scenario(sc));
            0
        }
        Err(errors) => {
            let text = errors
                .iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            set_buf(text.into_bytes());
            1
        }
    }
}

/// Put the JSON of the running scenario into the buffer.
#[no_mangle]
pub extern "C" fn sdv_scenario_json() {
    let json = with_sim(|s| scenario::to_json(s.scenario()));
    set_buf(json.into_bytes());
}

/// Put the JSON of the built-in demo scenario into the buffer.
#[no_mangle]
pub extern "C" fn sdv_demo_scenario_json() {
    set_buf(scenario::to_json(&scenario::Scenario::demo()).into_bytes());
}

/// Load a signed update package (SDVF, ADR-0005) under the UTF-8 name that `update` events of a scenario
/// use. It stays loaded across resets. The ECU verifies it when it is sent, not here. 0 ok, 2 name not UTF-8.
#[no_mangle]
pub extern "C" fn sdv_update_add_package(
    name_ptr: *const u8,
    name_len: i32,
    package_ptr: *const u8,
    package_len: i32,
) -> i32 {
    let Ok(name) = std::str::from_utf8(host_bytes(name_ptr, name_len)) else {
        return 2;
    };
    let package = host_bytes(package_ptr, package_len).to_vec();
    with_sim(|s| s.add_update_package(name, package));
    0
}

/// Put the log of the software updates since the last reset into the buffer, one JSON object per line:
/// `{t, ecu, event, from_version, to_version, detail}` (see `fota::log`).
#[no_mangle]
pub extern "C" fn sdv_update_log_jsonl() {
    let log = with_sim(|s| s.update_log().to_jsonl());
    set_buf(log.into_bytes());
}

/// ECU numbers of the update functions: 0 engine, 1 brake, 2 steering.
fn update_node(ecu: i32) -> Option<Node> {
    match ecu {
        0 => Some(Node::Engine),
        1 => Some(Node::Brake),
        2 => Some(Node::Steering),
        _ => None,
    }
}

fn set_json(value: &impl serde::Serialize) {
    set_buf(serde_json::to_vec(value).expect("plain data is always serializable"));
}

/// Update an ECU (0 engine, 1 brake, 2 steering) with a package from `sdv_update_add_package`.
/// 0 started, 1 refused (the code, e.g. `NOT_STOPPED`, is in the buffer), 2 no such ECU or name not UTF-8.
/// How it goes on is in `sdv_update_status_json` and `sdv_update_log_jsonl`.
#[no_mangle]
pub extern "C" fn sdv_update_start(ecu: i32, name_ptr: *const u8, name_len: i32) -> i32 {
    let ecu = match update_node(ecu) {
        Some(Node::Engine) => sdv_fota::Ecu::Engine,
        Some(Node::Brake) => sdv_fota::Ecu::Brake,
        Some(Node::Steering) => sdv_fota::Ecu::Steering,
        _ => return 2,
    };
    let Ok(name) = std::str::from_utf8(host_bytes(name_ptr, name_len)) else {
        return 2;
    };
    match with_sim(|s| s.start_named_update(ecu, name)) {
        Ok(()) => 0,
        Err(refusal) => {
            set_buf(refusal.code().into());
            1
        }
    }
}

/// Let the ECU's checks (signature, hash, compatibility, version) judge a loaded package without sending
/// or keeping it: `{error, version, image}` in the buffer, `error` empty when the ECU would take it.
/// 0 ok, 1 no package of this name, 2 no such ECU or name not UTF-8.
#[no_mangle]
pub extern "C" fn sdv_update_check(ecu: i32, name_ptr: *const u8, name_len: i32) -> i32 {
    let (Some(node), Ok(name)) = (
        update_node(ecu),
        std::str::from_utf8(host_bytes(name_ptr, name_len)),
    ) else {
        return 2;
    };
    match with_sim(|s| s.check_update_package(node, name)) {
        Some(check) => {
            set_json(&check);
            0
        }
        None => 1,
    }
}

/// Give up the update under way; the ECU keeps or returns to its previous software.
#[no_mangle]
pub extern "C" fn sdv_update_cancel() {
    with_sim(|s| s.cancel_update());
}

/// Put the state of the updates into the buffer: `{in_progress, blocks: [acknowledged, all] | null, ecus:
/// [engine, brake, steering]}`, an ECU being `{ecu, state, error, active_slot, active_version, trial_version}`.
#[no_mangle]
pub extern "C" fn sdv_update_status_json() {
    let view = with_sim(|s| s.update_view());
    set_json(&view);
}

/// Faults of the update channel, which is separate from the vehicle bus; same parameters as `sdv_set_bus`.
/// A reset clears them.
#[no_mangle]
pub extern "C" fn sdv_set_update_channel(delay_ticks: i32, loss_permille: i32, down: i32) {
    with_sim(|s| {
        s.set_update_channel_delay_ticks(delay_ticks.max(0) as u64);
        s.set_update_channel_loss_permille(loss_permille.max(0) as u32);
        s.set_update_channel_down(down != 0);
    });
}
