//! ECU side of an update (ADR-0005): the resident updater of a simulated Engine / Brake / Steering
//! ECU. It receives a signed package, verifies it itself (the VCU is not trusted), writes it to the
//! inactive slot and tries it. Only a Commit makes it the active image; without one the ECU goes
//! back on its own.
//!
//! The updater is not part of the application: it keeps running when the new image does not.

use super::auth::{AuthenticatedCtrl, CtrlReceiver};
use super::image::LogicalImage;
use super::keys::{ctrl_key, TRUST_KEYS};
use super::log::ecu_name;
use super::store::{MemBoot, MemImages, StoreError};
use crate::nvm::crc32;
use sdv_fota::{
    parse_package, validate_package, BootControl, BootState, Ecu, FotaInstaller, InstallError,
    Slot, ValidationContext, ValidationError, SIGNAL_IF_VERSION,
};
use serde::Serialize;

/// Payload bytes of one block on the update channel.
pub const BLOCK_BYTES: usize = 256;
pub const MAX_PACKAGE_BYTES: u32 = 64 * 1024;
/// Time an ECU is silent while it restarts. A failed trial restarts `TRIAL_BOOTS + 1` times in a
/// row, and even that stays below the default `heartbeat_timeout_ms` (1000 ms) of the Watchdog.
pub const REBOOT_MS: u32 = 300;
pub const TRIAL_BOOTS: u32 = 2;
/// A transfer without progress for this long is given up by the ECU.
pub const RECEIVE_TIMEOUT_MS: u32 = 15_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtrlCommand {
    /// Start (or, for the session that is being received, continue) a transfer.
    Request {
        package_bytes: u32,
    },
    Activate,
    Commit,
    Abort,
}

/// VCU -> ECU command. `session` numbers the attempts (ascending from 1), so that a late frame of an
/// earlier attempt has no effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateCtrl {
    pub ecu: Ecu,
    pub session: u32,
    pub command: CtrlCommand,
}

/// Where the ECU is in `session`. The last five are final for that session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdateState {
    #[default]
    Idle,
    Receiving,
    Staged,
    Trial,
    Committed,
    /// The new image was started, and the previous one is running again.
    RolledBack,
    /// The package was not accepted; the active image was never left.
    Rejected,
    /// Stopped by the VCU before the new image was started.
    Aborted,
}

/// `error_code` of ADR-0005.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdateError {
    #[default]
    None,
    BadPackage,
    BadSize,
    HashMismatch,
    SignatureInvalid,
    UnknownKey,
    RollbackBlocked,
    Incompatible,
    Downgrade,
    NoSpace,
    BootFailed,
    Timeout,
    Aborted,
}

impl UpdateState {
    /// Name of the event in the update log when an ECU gets here.
    pub fn event(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Receiving => "receiving",
            Self::Staged => "staged",
            Self::Trial => "trial_started",
            Self::Committed => "committed",
            Self::RolledBack => "rolled_back",
            Self::Rejected => "rejected",
            Self::Aborted => "aborted",
        }
    }
}

impl UpdateError {
    pub fn code(self) -> &'static str {
        match self {
            Self::None => "",
            Self::BadPackage => "BAD_PACKAGE",
            Self::BadSize => "BAD_SIZE",
            Self::HashMismatch => "HASH_MISMATCH",
            Self::SignatureInvalid => "SIGNATURE_INVALID",
            Self::UnknownKey => "UNKNOWN_KEY",
            Self::RollbackBlocked => "ROLLBACK_BLOCKED",
            Self::Incompatible => "INCOMPATIBLE",
            Self::Downgrade => "DOWNGRADE",
            Self::NoSpace => "NO_SPACE",
            Self::BootFailed => "BOOT_FAILED",
            Self::Timeout => "TIMEOUT",
            Self::Aborted => "ABORTED",
        }
    }
}

/// ECU -> VCU report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateStatus {
    pub ecu: Ecu,
    pub session: u32,
    pub state: UpdateState,
    pub received_blocks: u32,
    pub error: UpdateError,
}

/// VCU -> ECU data on the update channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateBlock {
    pub ecu: Ecu,
    pub session: u32,
    pub index: u32,
    pub data: Vec<u8>,
    pub crc32: u32,
}

impl UpdateBlock {
    pub fn new(ecu: Ecu, session: u32, index: u32, data: &[u8]) -> Self {
        Self {
            ecu,
            session,
            index,
            data: data.to_vec(),
            crc32: crc32(data),
        }
    }
}

/// ECU -> VCU answer on the update channel: `next` is the first block that is still missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockAck {
    pub ecu: Ecu,
    pub session: u32,
    pub next: u32,
}

/// Verdict of an ECU on a package, see [`EcuUpdater::check`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PackageCheck {
    /// Error code of ADR-0005, empty when the ECU would take the package.
    pub error: &'static str,
    /// Only for a package that verifies: nothing in another one can be trusted.
    pub version: Option<String>,
    pub image: Option<LogicalImage>,
}

/// An ECU's software for a display.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EcuView {
    pub ecu: &'static str,
    /// Name of the last event (`UpdateState::event`), `idle` before the first update.
    pub state: &'static str,
    pub error: &'static str,
    pub active_slot: &'static str,
    pub active_version: String,
    pub trial_version: Option<String>,
}

enum Phase {
    Ready,
    Receiving {
        package_bytes: usize,
        data: Vec<u8>,
        idle_ms: u32,
    },
    Staged,
    Rebooting {
        left_ms: u32,
    },
    Trial {
        left_ms: u32,
    },
}

pub struct EcuUpdater {
    ecu: Ecu,
    config_schema: u32,
    receiver: CtrlReceiver,
    installer: FotaInstaller<MemImages, MemBoot>,
    phase: Phase,
    status: UpdateStatus,
    running: LogicalImage,
}

impl EcuUpdater {
    pub fn new(ecu: Ecu, config_schema: u32) -> Self {
        Self {
            ecu,
            config_schema,
            receiver: CtrlReceiver::new(ctrl_key(ecu)),
            installer: FotaInstaller {
                storage: MemImages::factory(),
                boot_control: MemBoot::factory(),
                trial_boots: TRIAL_BOOTS,
            },
            phase: Phase::Ready,
            status: UpdateStatus {
                ecu,
                session: 0,
                state: UpdateState::Idle,
                received_blocks: 0,
                error: UpdateError::None,
            },
            running: LogicalImage::default(),
        }
    }

    /// The software that runs now; `None` while the ECU restarts.
    pub fn app(&self) -> Option<&LogicalImage> {
        (!self.rebooting()).then_some(&self.running)
    }

    /// While restarting, an ECU neither runs nor hears anything.
    pub fn rebooting(&self) -> bool {
        matches!(self.phase, Phase::Rebooting { .. })
    }

    pub fn active_version(&self) -> &str {
        &self.installer.boot_control.boot_state().active_version
    }

    /// Version of the package of this session, once verified.
    pub fn new_version(&self) -> Option<&str> {
        let boot = self.installer.boot_control.boot_state();
        match self.status.state {
            UpdateState::Staged | UpdateState::Trial => boot.trial.as_ref().map(|t| &*t.version),
            UpdateState::Committed | UpdateState::RolledBack => {
                boot.last_trial.as_ref().map(|t| &*t.version)
            }
            _ => None,
        }
    }

    pub fn status(&self) -> UpdateStatus {
        self.status
    }

    /// A command from the bus. One that is not authentic or not new has no effect.
    pub fn on_frame(&mut self, frame: &AuthenticatedCtrl) {
        if self.rebooting() {
            return;
        }
        if let Some(ctrl) = self.receiver.accept(frame) {
            self.on_ctrl(ctrl);
        }
    }

    /// Carry out a command that is known to come from the VCU.
    pub fn on_ctrl(&mut self, ctrl: UpdateCtrl) {
        if ctrl.ecu != self.ecu || self.rebooting() {
            return;
        }
        let known = ctrl.session == self.status.session;
        let newer = ctrl.session > self.status.session;
        let free = matches!(self.phase, Phase::Ready | Phase::Receiving { .. });
        match ctrl.command {
            CtrlCommand::Request { package_bytes } if newer && free => {
                self.begin(ctrl.session, package_bytes);
            }
            CtrlCommand::Activate if known && matches!(self.phase, Phase::Staged) => {
                self.reboot();
            }
            CtrlCommand::Commit if known && matches!(self.phase, Phase::Trial { .. }) => {
                self.commit();
            }
            CtrlCommand::Abort if known || (newer && matches!(self.phase, Phase::Ready)) => {
                self.abort(ctrl.session);
            }
            _ => {}
        }
    }

    fn begin(&mut self, session: u32, package_bytes: u32) {
        self.status = UpdateStatus {
            session,
            state: UpdateState::Receiving,
            received_blocks: 0,
            error: UpdateError::None,
            ..self.status
        };
        self.phase = Phase::Receiving {
            package_bytes: package_bytes as usize,
            data: Vec::new(),
            idle_ms: 0,
        };
        if package_bytes == 0 {
            self.finish(UpdateState::Rejected, UpdateError::BadSize);
        } else if package_bytes > MAX_PACKAGE_BYTES {
            self.finish(UpdateState::Rejected, UpdateError::NoSpace);
        }
    }

    fn commit(&mut self) {
        match self.installer.boot_control.commit_trial() {
            Ok(()) => self.finish(UpdateState::Committed, UpdateError::None),
            Err(_) => self.roll_back(UpdateError::BootFailed),
        }
    }

    fn abort(&mut self, session: u32) {
        match self.phase {
            Phase::Trial { .. } => self.roll_back(UpdateError::Aborted),
            // Already final: the VCU only repeats itself.
            Phase::Ready if session == self.status.session => {}
            _ => {
                // Without a scheduled trial there is nothing to cancel.
                let _ = self.installer.boot_control.rollback_trial();
                self.status.session = session;
                self.finish(UpdateState::Aborted, UpdateError::Aborted);
            }
        }
    }

    fn finish(&mut self, state: UpdateState, error: UpdateError) {
        self.phase = Phase::Ready;
        self.status.state = state;
        self.status.error = error;
    }

    fn reboot(&mut self) {
        let state = self.installer.boot_control.boot_state();
        let slot = match &state.trial {
            Some(trial) if trial.boots_left > 0 => trial.slot,
            _ => state.active,
        };
        let next = LogicalImage::from_payload(self.installer.storage.image(slot));
        self.phase = Phase::Rebooting {
            left_ms: next.map_or(REBOOT_MS, |image| image.boot_ms),
        };
    }

    /// Leave the new image: the next boot takes the previous one.
    fn roll_back(&mut self, error: UpdateError) {
        // A trial whose attempts ran out was already ended by the boot control.
        let _ = self.installer.boot_control.rollback_trial();
        self.status.error = error;
        self.reboot();
    }

    /// Take a block. The answer tells the sender where to go on; damaged or foreign blocks get none.
    pub fn on_block(&mut self, block: &UpdateBlock) -> Option<BlockAck> {
        if block.ecu != self.ecu
            || block.session != self.status.session
            || crc32(&block.data) != block.crc32
            || self.rebooting()
        {
            return None;
        }
        if let Phase::Receiving {
            package_bytes,
            data,
            idle_ms,
        } = &mut self.phase
        {
            let expected = (*package_bytes - data.len()).min(BLOCK_BYTES);
            if block.index == self.status.received_blocks && block.data.len() == expected {
                data.extend_from_slice(&block.data);
                *idle_ms = 0;
                self.status.received_blocks += 1;
                if data.len() == *package_bytes {
                    let package = std::mem::take(data);
                    self.verify(&package);
                }
            }
        }
        Some(BlockAck {
            ecu: self.ecu,
            session: self.status.session,
            next: self.status.received_blocks,
        })
    }

    /// What makes a package fit this ECU, given its boot state.
    fn requirements<'a>(&self, state: &'a BootState) -> ValidationContext<'a> {
        ValidationContext {
            target_ecu: self.ecu,
            current_version: &state.active_version,
            highest_security_version: state.highest_security_version,
            config_schema: self.config_schema,
            signal_if_version: SIGNAL_IF_VERSION,
        }
    }

    /// Verify a package like a received one, but keep nothing.
    pub fn check(&self, package: &[u8]) -> PackageCheck {
        let state = self.installer.boot_control.boot_state();
        let validated = parse_package(package)
            .and_then(|p| validate_package(&p, &TRUST_KEYS, &self.requirements(state)));
        match validated {
            Ok(package) => PackageCheck {
                error: UpdateError::None.code(),
                version: Some(package.manifest().image.version.as_str().into()),
                image: LogicalImage::from_payload(package.payload()),
            },
            Err(error) => PackageCheck {
                error: validation_error(error).code(),
                version: None,
                image: None,
            },
        }
    }

    pub fn view(&self) -> EcuView {
        let boot = self.installer.boot_control.boot_state();
        EcuView {
            ecu: ecu_name(self.ecu),
            state: self.status.state.event(),
            error: self.status.error.code(),
            active_slot: match boot.active {
                Slot::A => "A",
                Slot::B => "B",
            },
            active_version: boot.active_version.as_str().into(),
            trial_version: boot.trial.map(|trial| trial.version.as_str().into()),
        }
    }

    fn verify(&mut self, package: &[u8]) {
        let state = *self.installer.boot_control.boot_state();
        let context = self.requirements(&state);
        match self.installer.stage_package(package, &TRUST_KEYS, &context) {
            Ok(_) => {
                self.phase = Phase::Staged;
                self.status.state = UpdateState::Staged;
            }
            Err(error) => self.finish(UpdateState::Rejected, install_error(error)),
        }
    }

    /// Let `dt_ms` pass. Returns true when the ECU has just started (with fresh application state).
    pub fn tick(&mut self, dt_ms: u32) -> bool {
        match &mut self.phase {
            Phase::Receiving { idle_ms, .. } => {
                *idle_ms += dt_ms;
                if *idle_ms >= RECEIVE_TIMEOUT_MS {
                    self.finish(UpdateState::Rejected, UpdateError::Timeout);
                }
                false
            }
            Phase::Rebooting { left_ms } => {
                *left_ms = left_ms.saturating_sub(dt_ms);
                *left_ms == 0 && self.boot()
            }
            Phase::Trial { left_ms } => {
                *left_ms = left_ms.saturating_sub(dt_ms);
                if *left_ms == 0 {
                    self.roll_back(UpdateError::Timeout);
                }
                false
            }
            Phase::Ready | Phase::Staged => false,
        }
    }

    fn boot(&mut self) -> bool {
        let boot = &mut self.installer.boot_control;
        let window_ms = boot.boot_state().trial.map(|trial| trial.trial_window_ms);
        let decision = boot
            .select_for_boot()
            .expect("the memory boot control always has an active image");
        let image = LogicalImage::from_payload(self.installer.storage.image(decision.slot))
            .filter(|image| image.boots);
        match (image, decision.trial) {
            (Some(image), true) => {
                self.running = image;
                self.phase = Phase::Trial {
                    left_ms: window_ms.unwrap_or(0),
                };
                self.status.state = UpdateState::Trial;
                true
            }
            (None, true) => {
                self.status.error = UpdateError::BootFailed;
                self.reboot();
                false
            }
            (image, false) => {
                // The active image booted before, so it is readable.
                self.running = image.unwrap_or_default();
                self.finish(UpdateState::RolledBack, self.status.error);
                true
            }
        }
    }
}

fn install_error(error: InstallError<StoreError, StoreError>) -> UpdateError {
    match error {
        InstallError::Validation(error) => validation_error(error),
        InstallError::ImageTooLarge | InstallError::Storage(_) => UpdateError::NoSpace,
        InstallError::Downgrade => UpdateError::Downgrade,
        InstallError::SecurityVersionRollback => UpdateError::RollbackBlocked,
        InstallError::ReadbackMismatch => UpdateError::HashMismatch,
        InstallError::BootControl(_)
        | InstallError::TrialAlreadyPending
        | InstallError::StorageSlotMismatch => UpdateError::BootFailed,
    }
}

fn validation_error(error: ValidationError) -> UpdateError {
    use ValidationError as V;
    match error {
        V::UnknownKey => UpdateError::UnknownKey,
        V::InvalidSignature => UpdateError::SignatureInvalid,
        V::Downgrade => UpdateError::Downgrade,
        V::SecurityVersionRollback => UpdateError::RollbackBlocked,
        V::PayloadHashMismatch => UpdateError::HashMismatch,
        V::PayloadSizeMismatch | V::InvalidImageSize => UpdateError::BadSize,
        V::WrongTarget | V::IncompatibleSignalInterface | V::IncompatibleConfigSchema => {
            UpdateError::Incompatible
        }
        V::InvalidPackageHeader
        | V::UnsupportedPackageFormat
        | V::PackageLengthMismatch
        | V::InvalidKeyId
        | V::InvalidSignatureLength
        | V::ManifestTooLarge
        | V::InvalidManifest
        | V::UnsupportedManifestSchema
        | V::InvalidVersion
        | V::InvalidSha256
        | V::InvalidPolicy => UpdateError::BadPackage,
    }
}
