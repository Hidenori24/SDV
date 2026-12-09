//! The car agent's update steps (FW through `sdv-fota`, Config through the vehicle host's
//! `core_config`), with every outside command behind [`System`] so the steps can be tested.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::protocol::{from_hex, CarEvent, Diagnostics, Step};

/// Everything the update steps do outside this process.
pub trait System {
    /// Run a program; returns its exit code and its stdout and stderr together.
    fn run(&mut self, program: &str, args: &[String]) -> io::Result<(i32, String)>;
    fn fetch(&mut self, url: &str, dest: &Path) -> io::Result<()>;
    fn read(&mut self, path: &Path) -> io::Result<String>;
    /// Replace the file in one step (write a temporary file, then rename).
    fn write(&mut self, path: &Path, text: &str) -> io::Result<()>;
    fn sleep(&mut self, duration: Duration);
}

pub struct UpdateSettings {
    pub fota_program: String,
    pub fota_state_root: PathBuf,
    pub launcher_service: String,
    pub health_program: String,
    pub health_socket: PathBuf,
    pub core_config: PathBuf,
    pub config_public_key: [u8; 32],
    pub config_schema: u32,
    pub signal_if_version: u32,
    pub download_path: PathBuf,
    pub trial_timeout: Duration,
    pub config_health_timeout: Duration,
    /// The vehicle host's configuration (`sdv-picarx`), which holds the drive power limit.
    pub vehicle_config: PathBuf,
    /// The calibration file the vehicle host's configuration is made from (`~/picarx-calib.json`);
    /// a calibration changed from the screen is written there too (#235).
    pub calibration_file: Option<PathBuf>,
    /// The highest `max_forward_power` the screen may set (ADR-0006). Set when the car is provisioned.
    pub max_forward_power_ceiling: f32,
}

/// Sends input datagrams to the vehicle host. The host's socket disappears while it restarts
/// (an update), so a failed send is counted, never fatal.
pub struct InputSender {
    socket: std::os::unix::net::UnixDatagram,
    path: PathBuf,
    errors: u64,
}

impl InputSender {
    pub fn new(path: &Path) -> io::Result<Self> {
        Ok(Self {
            socket: std::os::unix::net::UnixDatagram::unbound()?,
            path: path.to_path_buf(),
            errors: 0,
        })
    }

    pub fn send(&mut self, packet: &str) {
        if self.socket.send_to(packet.as_bytes(), &self.path).is_err() {
            self.errors += 1;
        }
    }

    pub fn errors(&self) -> u64 {
        self.errors
    }
}

const POLL: Duration = Duration::from_millis(500);

fn progress(sink: &mut dyn FnMut(CarEvent), step: Step, detail: impl Into<String>) {
    sink(CarEvent::Progress {
        step,
        detail: detail.into(),
    });
}

fn reject(sink: &mut dyn FnMut(CarEvent), detail: impl Into<String>) -> Step {
    progress(sink, Step::Rejected, detail);
    Step::Rejected
}

/// `active_version` and `trial_version` from `sdv-fota status`.
pub fn parse_status(text: &str) -> (Option<String>, Option<String>) {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .map(|value| value.trim().to_owned())
    };
    (field("active_version:"), field("trial_version:"))
}

fn last_line(text: &str) -> String {
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_owned()
}

fn restart(system: &mut dyn System, settings: &UpdateSettings) -> io::Result<(i32, String)> {
    system.run(
        "systemctl",
        &["restart".into(), settings.launcher_service.clone()],
    )
}

/// Log lines systemd writes on every restart; they would push the reason off the screen.
const ROUTINE_LOG: [&str; 6] = [
    "Scheduled restart job",
    "Starting ",
    "Started ",
    "Stopped ",
    "Deactivated successfully",
    "Consumed ",
];
const LOG_LINES: usize = 6;
const LOG_LINE_CHARS: usize = 200;

/// Look at the launcher, the vehicle host and their directories with the system's own tools (#233).
/// Every check is independent: one that cannot run leaves only its own field empty.
pub fn diagnostics(system: &mut dyn System, settings: &UpdateSettings) -> Diagnostics {
    let mut run = |program: &str, args: &[&str]| {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        system.run(program, &args).ok()
    };
    let unit = settings.launcher_service.as_str();
    let first_line = |text: &str| text.lines().next().unwrap_or("").trim().to_owned();
    // `is-active` exits non-zero for every state but active; its output is the state either way.
    let launcher = run("systemctl", &["is-active", unit])
        .map(|(_, text)| first_line(&text))
        .filter(|state| !state.is_empty());
    let launcher_restarts = run("systemctl", &["show", "-p", "NRestarts", "--value", unit])
        .filter(|(code, _)| *code == 0)
        .and_then(|(_, text)| first_line(&text).parse().ok());
    let launcher_log = run(
        "journalctl",
        &["-u", unit, "-n", "40", "--no-pager", "-o", "cat"],
    )
    .filter(|(code, _)| *code == 0)
    .map(|(_, text)| {
        let lines: Vec<String> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !ROUTINE_LOG.iter().any(|r| line.contains(r)))
            .map(|line| line.chars().take(LOG_LINE_CHARS).collect())
            .collect();
        lines[lines.len().saturating_sub(LOG_LINES)..].to_vec()
    })
    .unwrap_or_default();
    let health_socket = settings.health_socket.display().to_string();
    let vehicle_ready =
        run(&settings.health_program, &["--socket", &health_socket]).map(|(code, _)| code == 0);
    let root = settings.fota_state_root.display().to_string();
    let data_volume = run("findmnt", &["-n", "-o", "SOURCE", "--mountpoint", &root])
        .filter(|(code, _)| *code == 0)
        .map(|(_, text)| first_line(&text))
        .filter(|source| !source.is_empty());
    let socket_dir = settings
        .health_socket
        .parent()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    let socket_dir_owner = run("stat", &["-c", "%U", &socket_dir])
        .filter(|(code, _)| *code == 0)
        .map(|(_, text)| first_line(&text));
    let socket_dir_entries = run("ls", &["-A", &socket_dir])
        .filter(|(code, _)| *code == 0)
        .map(|(_, text)| text.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();
    Diagnostics {
        launcher,
        launcher_restarts,
        launcher_log,
        vehicle_ready,
        data_volume,
        socket_dir_owner,
        socket_dir_entries,
    }
}

pub fn fota_status(
    system: &mut dyn System,
    settings: &UpdateSettings,
) -> (Option<String>, Option<String>) {
    let args = vec![
        "status".into(),
        "--state-root".into(),
        settings.fota_state_root.display().to_string(),
    ];
    match system.run(&settings.fota_program, &args) {
        Ok((0, text)) => parse_status(&text),
        _ => (None, None),
    }
}

/// Fetch, install into the inactive slot, restart into the trial, and watch until the launcher
/// commits or rolls back. Refused unless the car is stationary.
pub fn install_fw(
    system: &mut dyn System,
    settings: &UpdateSettings,
    stationary: bool,
    package_url: &str,
    version: &str,
    sink: &mut dyn FnMut(CarEvent),
) -> Step {
    if !stationary {
        return reject(
            sink,
            "車が止まってから更新します（スロットル 0 が 2 秒、推定速度 0）",
        );
    }
    progress(sink, Step::Fetch, package_url);
    if let Err(error) = system.fetch(package_url, &settings.download_path) {
        return reject(sink, format!("パッケージを取れません: {error}"));
    }
    progress(
        sink,
        Step::Verify,
        "署名・版・互換の検査（sdv-fota install）",
    );
    let args: Vec<String> = [
        "install",
        "--state-root",
        &settings.fota_state_root.display().to_string(),
        "--package",
        &settings.download_path.display().to_string(),
        "--target",
        "vehicle",
        "--config-schema",
        &settings.config_schema.to_string(),
        "--signal-if-version",
        &settings.signal_if_version.to_string(),
        "--trial-boots",
        "1",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect();
    match system.run(&settings.fota_program, &args) {
        Ok((0, _)) => progress(
            sink,
            Step::Write,
            format!("{version} を空いている面に書き込みました"),
        ),
        Ok((_, text)) => return reject(sink, last_line(&text)),
        Err(error) => return reject(sink, format!("sdv-fota を実行できません: {error}")),
    }
    progress(sink, Step::Restart, "試験起動のために再起動します");
    if !matches!(restart(system, settings), Ok((0, _))) {
        return reject(sink, "launcher を再起動できません");
    }
    let mut waited = Duration::ZERO;
    let mut saw_trial = false;
    while waited <= settings.trial_timeout {
        match fota_status(system, settings) {
            (_, Some(trial)) if !saw_trial => {
                saw_trial = true;
                progress(
                    sink,
                    Step::Trial,
                    format!("{trial} を試験起動中（health を待っています）"),
                );
            }
            (Some(active), None) => {
                if active == version {
                    progress(sink, Step::Healthy, "health に合格");
                    progress(sink, Step::Committed, format!("{version} に確定"));
                    return Step::Committed;
                }
                progress(
                    sink,
                    Step::RolledBack,
                    format!("{version} は不合格。{active} に戻りました"),
                );
                return Step::RolledBack;
            }
            _ => {}
        }
        system.sleep(POLL);
        waited += POLL;
    }
    reject(sink, "試験起動の結果が時間内に出ませんでした")
}

fn healthy_within(system: &mut dyn System, settings: &UpdateSettings) -> bool {
    let args = vec![
        "--socket".into(),
        settings.health_socket.display().to_string(),
    ];
    let mut waited = Duration::ZERO;
    while waited <= settings.config_health_timeout {
        if matches!(system.run(&settings.health_program, &args), Ok((0, _))) {
            return true;
        }
        system.sleep(Duration::from_millis(250));
        waited += Duration::from_millis(250);
    }
    false
}

/// Verify the signature first, then the values (ADR-0003), then swap the file, restart, and keep
/// it only if the vehicle host reports healthy in time. Otherwise the previous file comes back.
pub fn apply_config(
    system: &mut dyn System,
    settings: &UpdateSettings,
    stationary: bool,
    config_json: &str,
    signature_hex: &str,
    sink: &mut dyn FnMut(CarEvent),
) -> Step {
    if !stationary {
        return reject(
            sink,
            "車が止まってから更新します（スロットル 0 が 2 秒、推定速度 0）",
        );
    }
    progress(sink, Step::Verify, "Config の署名と値の検査");
    let signature: Option<[u8; 64]> =
        from_hex(signature_hex).and_then(|bytes| bytes.try_into().ok());
    let verified = signature.is_some_and(|signature| {
        sdv_sec::ed25519_verify(
            &settings.config_public_key,
            config_json.as_bytes(),
            &signature,
        )
        .is_ok()
    });
    if !verified {
        return reject(sink, "Config の署名が合いません");
    }
    if let Err(errors) = sdv_core::config::parse(config_json) {
        let reasons: Vec<String> = errors
            .iter()
            .map(|e| format!("{}: {}", e.path, e.reason))
            .collect();
        return reject(
            sink,
            format!("Config の値が範囲外です: {}", reasons.join("; ")),
        );
    }
    let previous = system.read(&settings.core_config).ok();
    let backup = PathBuf::from(format!("{}.prev", settings.core_config.display()));
    if let Some(previous) = &previous {
        if let Err(error) = system.write(&backup, previous) {
            return reject(sink, format!("前の Config を残せません: {error}"));
        }
    }
    if let Err(error) = system.write(&settings.core_config, config_json) {
        return reject(sink, format!("Config を書けません: {error}"));
    }
    progress(sink, Step::Write, "Config を置き換えました");
    progress(sink, Step::Restart, "新しい Config で再起動します");
    let _ = restart(system, settings);
    // Give the old process time to go away, so its READY is not taken for the new one's.
    system.sleep(Duration::from_secs(1));
    progress(sink, Step::Trial, "health を待っています");
    if healthy_within(system, settings) {
        progress(sink, Step::Healthy, "health に合格");
        progress(sink, Step::Committed, "新しい Config に確定");
        return Step::Committed;
    }
    if let Some(previous) = previous {
        let _ = system.write(&settings.core_config, &previous);
    }
    let _ = restart(system, settings);
    progress(
        sink,
        Step::RolledBack,
        "health が合格しないので、前の Config に戻しました",
    );
    Step::RolledBack
}

/// `vehicle.max_forward_power` of the vehicle host's configuration, if it can be read.
pub fn read_drive_power(system: &mut dyn System, settings: &UpdateSettings) -> Option<f32> {
    let text = system.read(&settings.vehicle_config).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value["vehicle"]["max_forward_power"]
        .as_f64()
        .map(|v| v as f32)
}

/// Change the drive power limit: verify the signature, then the value (0 < value <= ceiling), then
/// rewrite `vehicle.max_forward_power` in the vehicle host's configuration, restart, and keep it
/// only if health comes back. Refused unless the car is stationary, like the other updates.
pub fn apply_drive_power(
    system: &mut dyn System,
    settings: &UpdateSettings,
    stationary: bool,
    limits_json: &str,
    signature_hex: &str,
    sink: &mut dyn FnMut(CarEvent),
) -> Step {
    let ceiling = settings.max_forward_power_ceiling;
    let change = SignedVehicleChange {
        what: "出力の上限",
        payload_json: limits_json,
        signature_hex,
        calibration_file: None,
    };
    apply_signed_vehicle_change(
        system,
        settings,
        stationary,
        change,
        sink,
        |payload, config| {
            let requested = payload["max_forward_power"].as_f64().map(|v| v as f32);
            let value = match requested {
                Some(v) if v.is_finite() && v > 0.0 && v <= ceiling => v,
                Some(v) => {
                    return Err(format!(
                        "出力の上限 {v} は範囲外です（0 より大きく、この車の天井 {ceiling} 以下）"
                    ))
                }
                None => return Err("出力の上限の値が読めません".into()),
            };
            config["vehicle"]["max_forward_power"] = serde_json::json!(value);
            Ok(format!("出力の上限 {value}"))
        },
    )
}

/// The calibration the screen may change (#235): the steering and the motors' direction. The duty
/// range is left out on purpose: raising it would raise the power behind the drive power limit's
/// back (ADR-0006), so it stays with the calibration tools on the Pi.
pub const CALIBRATION_FIELDS: [(&str, &str); 5] = [
    ("vehicle", "steering_center_degrees"),
    ("vehicle", "max_steering_servo_degrees"),
    ("vehicle", "steering_direction"),
    ("motor", "left_forward_high"),
    ("motor", "right_forward_high"),
];

/// The screen-adjustable calibration in the vehicle host's configuration, if it can be read.
pub fn read_calibration(
    system: &mut dyn System,
    settings: &UpdateSettings,
) -> Option<serde_json::Value> {
    let text = system.read(&settings.vehicle_config).ok()?;
    let config: serde_json::Value = serde_json::from_str(&text).ok()?;
    let mut out = serde_json::Map::new();
    for (section, field) in CALIBRATION_FIELDS {
        out.insert(field.into(), config[section][field].clone());
    }
    Some(serde_json::Value::Object(out))
}

/// Change the steering and motor-direction calibration (#235), signed like a drive power limit:
/// verify, check the result the way the vehicle host does, rewrite, restart, keep it only if health
/// comes back. After the commit, the same values go into the calibration file the configuration
/// is made from (`calibration_file`, `~/picarx-calib.json`), so provisioning again keeps them.
pub fn apply_calibration(
    system: &mut dyn System,
    settings: &UpdateSettings,
    stationary: bool,
    calibration_json: &str,
    signature_hex: &str,
    sink: &mut dyn FnMut(CarEvent),
) -> Step {
    let change = SignedVehicleChange {
        what: "較正",
        payload_json: calibration_json,
        signature_hex,
        calibration_file: settings.calibration_file.as_deref(),
    };
    apply_signed_vehicle_change(
        system,
        settings,
        stationary,
        change,
        sink,
        |payload, config| {
            set_calibration(config, payload)?;
            check_calibration(config)?;
            Ok(describe_calibration(payload))
        },
    )
}

/// Copy the calibration fields of `payload` (flat, as the screen sends them) into a configuration
/// or a calibration file. Every field must be there, with the right type.
fn set_calibration(
    config: &mut serde_json::Value,
    payload: &serde_json::Value,
) -> Result<(), String> {
    for (section, field) in CALIBRATION_FIELDS {
        let value = &payload[field];
        let typed = if section == "motor" {
            value.is_boolean()
        } else {
            value.as_f64().is_some_and(f64::is_finite)
        };
        if !typed {
            return Err(format!("較正の {field} がありません、または型が違います"));
        }
        if !config[section].is_object() {
            return Err(format!("設定に {section} がありません"));
        }
        config[section][field] = value.clone();
    }
    Ok(())
}

/// The vehicle host's own checks (sdv-picarx refuses to start otherwise), so a bad value is refused
/// here instead of leaving the car without its vehicle host until the rollback.
fn check_calibration(config: &serde_json::Value) -> Result<(), String> {
    let number = |section: &str, field: &str| config[section][field].as_f64().map(|v| v as f32);
    let vehicle = (|| {
        Some(sdv_picarx::Calibration {
            max_drive_accel_mps2: number("vehicle", "max_drive_accel_mps2")?,
            max_steering_rad: number("vehicle", "max_steering_rad")?,
            max_steering_servo_degrees: number("vehicle", "max_steering_servo_degrees")?,
            steering_center_degrees: number("vehicle", "steering_center_degrees")?,
            steering_direction: number("vehicle", "steering_direction")?,
            max_forward_power: number("vehicle", "max_forward_power")?,
        })
    })();
    match vehicle {
        Some(calibration) if calibration.is_valid() => Ok(()),
        Some(_) => Err("較正が範囲外です（ステアの向きは 1 か -1、振れ幅は 0 より大きく、中立の絶対値と振れ幅の和は 90° まで）".into()),
        None => Err("車両アプリの設定の vehicle が足りません".into()),
    }
}

fn describe_calibration(payload: &serde_json::Value) -> String {
    let forward = |field: &str| match payload[field].as_bool() {
        Some(true) => "High",
        _ => "Low",
    };
    format!(
        "較正（ステア 中立 {}°・振れ幅 {}°・向き {}、前進 左 {}・右 {}）",
        payload["steering_center_degrees"],
        payload["max_steering_servo_degrees"],
        payload["steering_direction"],
        forward("left_forward_high"),
        forward("right_forward_high"),
    )
}

struct SignedVehicleChange<'a> {
    /// What is changed, for the screen: "出力の上限", "較正".
    what: &'a str,
    payload_json: &'a str,
    signature_hex: &'a str,
    /// Also write the committed payload's calibration fields here (only for the calibration).
    calibration_file: Option<&'a Path>,
}

/// The steps shared by the signed changes to the vehicle host's configuration: refuse while moving,
/// verify the Ed25519 signature, let `edit` check the payload and change the configuration (it
/// returns what the change is, for the screen), back up, write, restart, and keep the change only
/// if health comes back; otherwise put the previous configuration back.
fn apply_signed_vehicle_change(
    system: &mut dyn System,
    settings: &UpdateSettings,
    stationary: bool,
    change: SignedVehicleChange,
    sink: &mut dyn FnMut(CarEvent),
    edit: impl FnOnce(&serde_json::Value, &mut serde_json::Value) -> Result<String, String>,
) -> Step {
    let what = change.what;
    if !stationary {
        return reject(
            sink,
            "車が止まってから変えます（スロットル 0 が 2 秒、推定速度 0）",
        );
    }
    progress(sink, Step::Verify, format!("{what}の署名と値の検査"));
    let signature: Option<[u8; 64]> =
        from_hex(change.signature_hex).and_then(|bytes| bytes.try_into().ok());
    let verified = signature.is_some_and(|signature| {
        sdv_sec::ed25519_verify(
            &settings.config_public_key,
            change.payload_json.as_bytes(),
            &signature,
        )
        .is_ok()
    });
    if !verified {
        return reject(sink, format!("{what}の署名が合いません"));
    }
    let Ok(payload) = serde_json::from_str::<serde_json::Value>(change.payload_json) else {
        return reject(sink, format!("{what}の値が読めません"));
    };
    let previous = match system.read(&settings.vehicle_config) {
        Ok(text) => text,
        Err(error) => return reject(sink, format!("車両アプリの設定を読めません: {error}")),
    };
    let mut config: serde_json::Value = match serde_json::from_str(&previous) {
        Ok(value) => value,
        Err(error) => {
            return reject(
                sink,
                format!("車両アプリの設定が JSON ではありません: {error}"),
            )
        }
    };
    if !config["vehicle"].is_object() {
        return reject(sink, "車両アプリの設定に vehicle がありません");
    }
    let described = match edit(&payload, &mut config) {
        Ok(described) => described,
        Err(reason) => return reject(sink, reason),
    };
    let updated = serde_json::to_string_pretty(&config).expect("JSON values serialize");
    let backup = PathBuf::from(format!("{}.prev", settings.vehicle_config.display()));
    if let Err(error) = system.write(&backup, &previous) {
        return reject(sink, format!("前の設定を残せません: {error}"));
    }
    if let Err(error) = system.write(&settings.vehicle_config, &updated) {
        return reject(sink, format!("設定を書けません: {error}"));
    }
    progress(sink, Step::Write, format!("{described} にしました"));
    progress(sink, Step::Restart, format!("新しい{what}で再起動します"));
    let _ = restart(system, settings);
    system.sleep(Duration::from_secs(1));
    progress(sink, Step::Trial, "health を待っています");
    if healthy_within(system, settings) {
        progress(sink, Step::Healthy, "health に合格");
        let note = match change.calibration_file {
            Some(path) => match save_calibration_file(system, path, &payload) {
                Ok(()) => format!("（{} にも書きました）", path.display()),
                Err(reason) => format!("（ただし {} には書けません: {reason}）", path.display()),
            },
            None => String::new(),
        };
        progress(sink, Step::Committed, format!("{described} に確定{note}"));
        return Step::Committed;
    }
    let _ = system.write(&settings.vehicle_config, &previous);
    let _ = restart(system, settings);
    progress(
        sink,
        Step::RolledBack,
        format!("health が合格しないので、前の{what}に戻しました"),
    );
    Step::RolledBack
}

/// Keep the committed calibration in the file fota_provision.sh makes the configuration from.
fn save_calibration_file(
    system: &mut dyn System,
    path: &Path,
    payload: &serde_json::Value,
) -> Result<(), String> {
    let text = system.read(path).map_err(|error| error.to_string())?;
    let mut calibration: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| error.to_string())?;
    set_calibration(&mut calibration, payload)?;
    let updated = serde_json::to_string_pretty(&calibration).expect("JSON values serialize");
    system
        .write(path, &format!("{updated}\n"))
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{CarEvent, Step};
    use std::collections::VecDeque;

    #[derive(Default)]
    struct FakeSystem {
        calls: Vec<String>,
        /// Replies to `run`, in order; missing replies are `(0, "")`.
        replies: VecDeque<(i32, String)>,
        files: std::collections::BTreeMap<PathBuf, String>,
        health_ok: VecDeque<bool>,
    }

    impl System for FakeSystem {
        fn run(&mut self, program: &str, args: &[String]) -> io::Result<(i32, String)> {
            let line = format!("{program} {}", args.join(" "));
            self.calls.push(line.clone());
            if program.ends_with("health") {
                let ok = self.health_ok.pop_front().unwrap_or(false);
                return Ok((if ok { 0 } else { 1 }, String::new()));
            }
            Ok(self.replies.pop_front().unwrap_or((0, String::new())))
        }
        fn fetch(&mut self, url: &str, dest: &Path) -> io::Result<()> {
            self.calls
                .push(format!("fetch {url} -> {}", dest.display()));
            Ok(())
        }
        fn read(&mut self, path: &Path) -> io::Result<String> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        }
        fn write(&mut self, path: &Path, text: &str) -> io::Result<()> {
            self.files.insert(path.to_path_buf(), text.to_owned());
            Ok(())
        }
        fn sleep(&mut self, _: Duration) {}
    }

    const SEED: [u8; 32] = [7; 32];

    fn settings() -> UpdateSettings {
        UpdateSettings {
            fota_program: "sdv-fota".into(),
            fota_state_root: "/var/lib/sdv-fota".into(),
            launcher_service: "sdv-fota-launcher.service".into(),
            health_program: "sdv-picarx-health".into(),
            health_socket: "/run/sdv-picarx/health.sock".into(),
            core_config: "/etc/sdv-picarx/core.json".into(),
            config_public_key: sdv_sec::ed25519_public_key(&SEED),
            config_schema: 1,
            signal_if_version: 1,
            download_path: "/var/lib/sdv-fota/incoming.sdvf".into(),
            trial_timeout: Duration::from_secs(30),
            config_health_timeout: Duration::from_secs(5),
            vehicle_config: "/etc/sdv-picarx/vehicle.json".into(),
            calibration_file: Some("/home/pi/picarx-calib.json".into()),
            max_forward_power_ceiling: 0.6,
        }
    }

    #[test]
    fn diagnostics_show_a_failing_launcher_and_its_reason() {
        // 2026-12-08 on the Pi: the launcher kept restarting because the app could not bind its
        // health socket in a directory systemd had handed back to root.
        let mut system = FakeSystem::default();
        system.replies = VecDeque::from([
            (3, "activating\n".into()),
            (0, "17\n".into()),
            (
                0,
                "Scheduled restart job, restart counter is at 17.\n\
                 Starting sdv-fota-launcher.service - SDV A/B application slot launcher...\n\
                 sdv-picarx: cannot bind vehicle health socket: Permission denied (os error 13)\n\
                 Main process exited, code=exited, status=1/FAILURE\n"
                    .into(),
            ),
            (0, "/dev/loop0\n".into()),
            (0, "root\n".into()),
            (0, "".into()),
        ]);
        system.health_ok = VecDeque::from([false]);
        let found = diagnostics(&mut system, &settings());
        assert_eq!(found.launcher.as_deref(), Some("activating"));
        assert_eq!(found.launcher_restarts, Some(17));
        assert_eq!(
            found.launcher_log,
            vec![
                "sdv-picarx: cannot bind vehicle health socket: Permission denied (os error 13)",
                "Main process exited, code=exited, status=1/FAILURE",
            ]
        );
        assert_eq!(found.vehicle_ready, Some(false));
        assert_eq!(found.data_volume.as_deref(), Some("/dev/loop0"));
        assert_eq!(found.socket_dir_owner.as_deref(), Some("root"));
        assert!(found.socket_dir_entries.is_empty());
        assert_eq!(
            system.calls,
            vec![
                "systemctl is-active sdv-fota-launcher.service",
                "systemctl show -p NRestarts --value sdv-fota-launcher.service",
                "journalctl -u sdv-fota-launcher.service -n 40 --no-pager -o cat",
                "sdv-picarx-health --socket /run/sdv-picarx/health.sock",
                "findmnt -n -o SOURCE --mountpoint /var/lib/sdv-fota",
                "stat -c %U /run/sdv-picarx",
                "ls -A /run/sdv-picarx",
            ]
        );
    }

    #[test]
    fn diagnostics_of_a_healthy_car_and_of_checks_that_fail() {
        let mut system = FakeSystem::default();
        system.replies = VecDeque::from([
            (0, "active\n".into()),
            (0, "0\n".into()),
            (0, "a\nb\nc\nd\ne\nf\ng\nh\n".into()),
            (1, "".into()), // findmnt: nothing mounted
            (1, "stat: cannot statx\n".into()),
            (0, "candidates\nhealth.sock\ninput.sock\nworkers\n".into()),
        ]);
        system.health_ok = VecDeque::from([true]);
        let found = diagnostics(&mut system, &settings());
        assert_eq!(found.launcher.as_deref(), Some("active"));
        assert_eq!(
            found.launcher_log,
            vec!["c", "d", "e", "f", "g", "h"],
            "the last lines only"
        );
        assert_eq!(found.vehicle_ready, Some(true));
        assert_eq!(found.data_volume, None);
        assert_eq!(found.socket_dir_owner, None);
        assert_eq!(
            found.socket_dir_entries,
            vec!["candidates", "health.sock", "input.sock", "workers"]
        );
    }

    const VEHICLE: &str =
        r#"{"i2c_device":"/dev/i2c-1","vehicle":{"max_forward_power":0.3,"max_steer_rad":0.4}}"#;

    fn power(value: f32) -> String {
        serde_json::json!({"max_forward_power": value}).to_string()
    }

    fn power_system() -> FakeSystem {
        let mut system = FakeSystem::default();
        system
            .files
            .insert("/etc/sdv-picarx/vehicle.json".into(), VEHICLE.into());
        system
    }

    #[test]
    fn drive_power_committed_keeps_other_settings() {
        let mut system = power_system();
        system.health_ok = VecDeque::from([true]);
        let json = power(0.45);
        let mut events = Vec::new();
        let outcome = apply_drive_power(
            &mut system,
            &settings(),
            true,
            &json,
            &signed(&json),
            &mut |e| events.push(e),
        );
        assert_eq!(outcome, Step::Committed);
        assert_eq!(read_drive_power(&mut system, &settings()), Some(0.45));
        let written: serde_json::Value =
            serde_json::from_str(&system.files[Path::new("/etc/sdv-picarx/vehicle.json")]).unwrap();
        assert_eq!(
            written["i2c_device"], "/dev/i2c-1",
            "only the limit changes"
        );
        assert_eq!(written["vehicle"]["max_steer_rad"], 0.4);
        assert_eq!(
            system.files[Path::new("/etc/sdv-picarx/vehicle.json.prev")],
            VEHICLE
        );
    }

    #[test]
    fn drive_power_above_the_ceiling_or_not_positive_is_refused() {
        for value in [0.61, 1.0, 0.0, -0.1] {
            let mut system = power_system();
            let json = power(value);
            let outcome = apply_drive_power(
                &mut system,
                &settings(),
                true,
                &json,
                &signed(&json),
                &mut |_| {},
            );
            assert_eq!(outcome, Step::Rejected, "{value}");
            assert_eq!(
                system.files[Path::new("/etc/sdv-picarx/vehicle.json")],
                VEHICLE
            );
            assert!(system.calls.is_empty(), "nothing restarted for {value}");
        }
    }

    #[test]
    fn drive_power_with_a_bad_signature_or_while_moving_is_refused() {
        let json = power(0.4);
        let mut system = power_system();
        let other = sdv_sec::ed25519_sign(&[9; 32], json.as_bytes());
        let outcome = apply_drive_power(
            &mut system,
            &settings(),
            true,
            &json,
            &crate::protocol::to_hex(&other),
            &mut |_| {},
        );
        assert_eq!(outcome, Step::Rejected);
        let outcome = apply_drive_power(
            &mut system,
            &settings(),
            false,
            &json,
            &signed(&json),
            &mut |_| {},
        );
        assert_eq!(outcome, Step::Rejected);
        assert_eq!(
            system.files[Path::new("/etc/sdv-picarx/vehicle.json")],
            VEHICLE
        );
    }

    #[test]
    fn drive_power_restored_when_health_fails() {
        let mut system = power_system();
        let json = power(0.5);
        let outcome = apply_drive_power(
            &mut system,
            &settings(),
            true,
            &json,
            &signed(&json),
            &mut |_| {},
        );
        assert_eq!(outcome, Step::RolledBack);
        assert_eq!(
            system.files[Path::new("/etc/sdv-picarx/vehicle.json")],
            VEHICLE
        );
        assert_eq!(read_drive_power(&mut system, &settings()), Some(0.3));
    }

    const CAL_VEHICLE: &str = r#"{
  "i2c_device": "/dev/i2c-1",
  "motor": {"left_forward_high": true, "right_forward_high": true, "maximum_duty": 0.6},
  "vehicle": {"max_drive_accel_mps2": 1.0, "max_steering_rad": 0.5,
    "max_steering_servo_degrees": 30.0, "steering_center_degrees": 0.0,
    "steering_direction": 1.0, "max_forward_power": 0.3}
}"#;
    const CAL_FILE: &str = r#"{"motor": {"left_forward_high": true, "right_forward_high": true, "maximum_duty": 0.6},
  "vehicle": {"steering_center_degrees": 0.0, "max_steering_servo_degrees": 30.0, "steering_direction": 1.0, "max_forward_power": 1.0},
  "note": "measured on the bench"}"#;

    fn calibration(center: f64, direction: f64) -> String {
        serde_json::json!({
            "steering_center_degrees": center,
            "max_steering_servo_degrees": 25.0,
            "steering_direction": direction,
            "left_forward_high": false,
            "right_forward_high": true,
        })
        .to_string()
    }

    fn calibration_system() -> FakeSystem {
        let mut system = FakeSystem::default();
        system
            .files
            .insert("/etc/sdv-picarx/vehicle.json".into(), CAL_VEHICLE.into());
        system
            .files
            .insert("/home/pi/picarx-calib.json".into(), CAL_FILE.into());
        system
    }

    #[test]
    fn calibration_committed_goes_to_the_vehicle_host_and_the_calibration_file() {
        let mut system = calibration_system();
        system.health_ok = VecDeque::from([true]);
        let json = calibration(-4.0, 1.0);
        let mut events = Vec::new();
        let outcome = apply_calibration(
            &mut system,
            &settings(),
            true,
            &json,
            &signed(&json),
            &mut |e| events.push(e),
        );
        assert_eq!(outcome, Step::Committed);
        let read = read_calibration(&mut system, &settings()).unwrap();
        assert_eq!(read["steering_center_degrees"], -4.0);
        assert_eq!(read["max_steering_servo_degrees"], 25.0);
        assert_eq!(read["left_forward_high"], false);
        let vehicle: serde_json::Value =
            serde_json::from_str(&system.files[Path::new("/etc/sdv-picarx/vehicle.json")]).unwrap();
        assert_eq!(
            vehicle["motor"]["maximum_duty"], 0.6,
            "the duty is not touched"
        );
        assert_eq!(vehicle["vehicle"]["max_forward_power"], 0.3);
        let file: serde_json::Value =
            serde_json::from_str(&system.files[Path::new("/home/pi/picarx-calib.json")]).unwrap();
        assert_eq!(file["vehicle"]["steering_center_degrees"], -4.0);
        assert_eq!(file["motor"]["right_forward_high"], true);
        assert_eq!(file["motor"]["left_forward_high"], false);
        assert_eq!(
            file["vehicle"]["max_forward_power"], 1.0,
            "the rest of the file stays"
        );
        assert_eq!(file["note"], "measured on the bench");
        let last = events.last().unwrap();
        assert!(
            matches!(last, CarEvent::Progress { step: Step::Committed, detail } if detail.contains("picarx-calib.json にも書きました")),
            "{last:?}"
        );
    }

    #[test]
    fn calibration_out_of_range_or_badly_typed_is_refused() {
        let wrong_type = calibration(0.0, 1.0).replace("false", "0");
        for json in [
            calibration(0.0, 0.5),
            calibration(70.0, 1.0),
            calibration(f64::from(f32::MAX), 1.0),
            wrong_type,
        ] {
            let mut system = calibration_system();
            let outcome = apply_calibration(
                &mut system,
                &settings(),
                true,
                &json,
                &signed(&json),
                &mut |_| {},
            );
            assert_eq!(outcome, Step::Rejected, "{json}");
            assert_eq!(
                system.files[Path::new("/etc/sdv-picarx/vehicle.json")],
                CAL_VEHICLE
            );
            assert_eq!(
                system.files[Path::new("/home/pi/picarx-calib.json")],
                CAL_FILE
            );
            assert!(system.calls.is_empty(), "nothing restarted for {json}");
        }
    }

    #[test]
    fn calibration_with_a_bad_signature_or_while_moving_is_refused() {
        let json = calibration(-2.0, 1.0);
        let mut system = calibration_system();
        let other = sdv_sec::ed25519_sign(&[9; 32], json.as_bytes());
        let outcome = apply_calibration(
            &mut system,
            &settings(),
            true,
            &json,
            &crate::protocol::to_hex(&other),
            &mut |_| {},
        );
        assert_eq!(outcome, Step::Rejected);
        let outcome = apply_calibration(
            &mut system,
            &settings(),
            false,
            &json,
            &signed(&json),
            &mut |_| {},
        );
        assert_eq!(outcome, Step::Rejected);
        assert_eq!(
            system.files[Path::new("/etc/sdv-picarx/vehicle.json")],
            CAL_VEHICLE
        );
    }

    #[test]
    fn calibration_restored_when_health_fails_and_the_file_is_left_alone() {
        let mut system = calibration_system();
        let json = calibration(-2.0, -1.0);
        let outcome = apply_calibration(
            &mut system,
            &settings(),
            true,
            &json,
            &signed(&json),
            &mut |_| {},
        );
        assert_eq!(outcome, Step::RolledBack);
        assert_eq!(
            system.files[Path::new("/etc/sdv-picarx/vehicle.json")],
            CAL_VEHICLE
        );
        assert_eq!(
            system.files[Path::new("/home/pi/picarx-calib.json")],
            CAL_FILE
        );
    }

    #[test]
    fn calibration_kept_when_the_calibration_file_cannot_be_written() {
        let mut system = calibration_system();
        system.files.remove(Path::new("/home/pi/picarx-calib.json"));
        system.health_ok = VecDeque::from([true]);
        let json = calibration(1.5, 1.0);
        let mut events = Vec::new();
        let outcome = apply_calibration(
            &mut system,
            &settings(),
            true,
            &json,
            &signed(&json),
            &mut |e| events.push(e),
        );
        assert_eq!(outcome, Step::Committed);
        let last = events.last().unwrap();
        assert!(
            matches!(last, CarEvent::Progress { detail, .. } if detail.contains("には書けません")),
            "{last:?}"
        );
    }

    fn steps(events: &[CarEvent]) -> Vec<Step> {
        events
            .iter()
            .filter_map(|event| match event {
                CarEvent::Progress { step, .. } => Some(*step),
                _ => None,
            })
            .collect()
    }

    fn status(active: &str, trial: Option<&str>) -> (i32, String) {
        let trial = trial.map_or("trial: none".to_owned(), |v| format!("trial_version: {v}"));
        (
            0,
            format!("active_slot: a\nactive_version: {active}\n{trial}\n"),
        )
    }

    #[test]
    fn missing_input_socket_does_not_stop_relay() {
        let path =
            std::env::temp_dir().join(format!("sdv-demo-missing-{}.sock", std::process::id()));
        let mut sender = InputSender::new(&path).unwrap();
        sender.send("{}");
        sender.send("{}");
        assert_eq!(sender.errors(), 2);
        let receiver = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        sender.send("{\"a\":1}");
        let mut buffer = [0u8; 64];
        let n = receiver.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..n], b"{\"a\":1}");
        assert_eq!(sender.errors(), 2);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn status_lines_are_parsed() {
        let (active, trial) =
            parse_status("active_slot: b\nactive_version: 1.4.0\ntrial_version: 1.5.0\n");
        assert_eq!(active.as_deref(), Some("1.4.0"));
        assert_eq!(trial.as_deref(), Some("1.5.0"));
        assert_eq!(parse_status("active_version: 1.0.0\ntrial: none\n").1, None);
    }

    #[test]
    fn fw_update_commits_when_status_shows_new_version() {
        let mut system = FakeSystem::default();
        system.replies = VecDeque::from([
            (0, "installed".into()),        // sdv-fota install
            (0, String::new()),             // systemctl restart
            status("1.4.0", Some("1.5.0")), // trial running
            status("1.5.0", None),          // committed
        ]);
        let mut events = Vec::new();
        let outcome = install_fw(
            &mut system,
            &settings(),
            true,
            "http://pc/p.sdvf",
            "1.5.0",
            &mut |e| events.push(e),
        );
        assert_eq!(outcome, Step::Committed);
        assert_eq!(
            steps(&events),
            [
                Step::Fetch,
                Step::Verify,
                Step::Write,
                Step::Restart,
                Step::Trial,
                Step::Healthy,
                Step::Committed
            ]
        );
        assert!(system.calls.iter().any(|c| c.starts_with("sdv-fota install --state-root /var/lib/sdv-fota --package /var/lib/sdv-fota/incoming.sdvf --target vehicle --config-schema 1 --signal-if-version 1 --trial-boots 1")));
        assert!(system
            .calls
            .iter()
            .any(|c| c == "systemctl restart sdv-fota-launcher.service"));
    }

    #[test]
    fn fw_update_reports_rollback_when_version_stays() {
        let mut system = FakeSystem::default();
        system.replies = VecDeque::from([
            (0, String::new()),
            (0, String::new()),
            status("1.4.0", Some("1.5.0")),
            status("1.4.0", None),
        ]);
        let mut events = Vec::new();
        let outcome = install_fw(
            &mut system,
            &settings(),
            true,
            "http://pc/p.sdvf",
            "1.5.0",
            &mut |e| events.push(e),
        );
        assert_eq!(outcome, Step::RolledBack);
        assert_eq!(steps(&events).last(), Some(&Step::RolledBack));
    }

    #[test]
    fn install_failure_is_reported_as_rejected() {
        let mut system = FakeSystem::default();
        system.replies = VecDeque::from([(1, "sdv-fota: package signature rejected\n".into())]);
        let mut events = Vec::new();
        let outcome = install_fw(
            &mut system,
            &settings(),
            true,
            "http://pc/p.sdvf",
            "1.5.0",
            &mut |e| events.push(e),
        );
        assert_eq!(outcome, Step::Rejected);
        match events.last() {
            Some(CarEvent::Progress {
                step: Step::Rejected,
                detail,
            }) => {
                assert!(detail.contains("signature rejected"), "{detail}")
            }
            other => panic!("{other:?}"),
        }
        assert!(!system.calls.iter().any(|c| c.starts_with("systemctl")));
    }

    #[test]
    fn update_refused_while_not_stationary() {
        let mut system = FakeSystem::default();
        let mut events = Vec::new();
        let outcome = install_fw(
            &mut system,
            &settings(),
            false,
            "http://pc/p.sdvf",
            "1.5.0",
            &mut |e| events.push(e),
        );
        assert_eq!(outcome, Step::Rejected);
        assert!(system.calls.is_empty());
    }

    fn signed(json: &str) -> String {
        crate::protocol::to_hex(&sdv_sec::ed25519_sign(&SEED, json.as_bytes()))
    }

    #[test]
    fn config_with_bad_signature_is_rejected() {
        let json = r#"{"schema":1,"steering":{"max_steer_angle_rad":0.3}}"#;
        let mut system = FakeSystem::default();
        let mut events = Vec::new();
        let outcome = apply_config(
            &mut system,
            &settings(),
            true,
            json,
            &signed("other"),
            &mut |e| events.push(e),
        );
        assert_eq!(outcome, Step::Rejected);
        assert!(system.files.is_empty());
    }

    #[test]
    fn config_out_of_range_is_rejected() {
        let json = r#"{"schema":1,"steering":{"max_steer_angle_rad":5.0}}"#;
        let mut system = FakeSystem::default();
        let mut events = Vec::new();
        let outcome = apply_config(
            &mut system,
            &settings(),
            true,
            json,
            &signed(json),
            &mut |e| events.push(e),
        );
        assert_eq!(outcome, Step::Rejected);
        assert!(system.files.is_empty());
    }

    #[test]
    fn config_committed_when_healthy() {
        let json = r#"{"schema":1,"steering":{"max_steer_angle_rad":0.3}}"#;
        let mut system = FakeSystem::default();
        system
            .files
            .insert("/etc/sdv-picarx/core.json".into(), "old".into());
        system.health_ok = VecDeque::from([false, true]);
        let mut events = Vec::new();
        let outcome = apply_config(
            &mut system,
            &settings(),
            true,
            json,
            &signed(json),
            &mut |e| events.push(e),
        );
        assert_eq!(outcome, Step::Committed);
        assert_eq!(system.files[Path::new("/etc/sdv-picarx/core.json")], json);
        assert_eq!(
            system.files[Path::new("/etc/sdv-picarx/core.json.prev")],
            "old"
        );
    }

    #[test]
    fn config_restored_when_health_fails() {
        let json = r#"{"schema":1,"steering":{"max_steer_angle_rad":0.3}}"#;
        let mut system = FakeSystem::default();
        system
            .files
            .insert("/etc/sdv-picarx/core.json".into(), "old".into());
        let mut events = Vec::new();
        let outcome = apply_config(
            &mut system,
            &settings(),
            true,
            json,
            &signed(json),
            &mut |e| events.push(e),
        );
        assert_eq!(outcome, Step::RolledBack);
        assert_eq!(system.files[Path::new("/etc/sdv-picarx/core.json")], "old");
        assert_eq!(
            system
                .calls
                .iter()
                .filter(|c| c.starts_with("systemctl restart"))
                .count(),
            2
        );
    }
}
