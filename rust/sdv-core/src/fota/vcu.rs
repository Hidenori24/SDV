//! VCU side of an update (ADR-0005): the update manager. `CampaignManager` (sdv-fota) decides what
//! is allowed and in which order; this module carries its commands to the ECUs, sends the packages
//! and judges the trial.
//!
//! Both links may lose frames, so nothing is sent only once: the current command is repeated until
//! the ECU's status shows its effect, and a block until it is acknowledged. ECUs ignore repeats.

use super::auth::AuthenticatedCtrl;
use super::ecu::BLOCK_BYTES;
use super::ecu::{BlockAck, CtrlCommand, UpdateBlock, UpdateCtrl, UpdateState, UpdateStatus};
use super::keys::ctrl_key;
use sdv_fota::{
    dispatch_campaign_command, CampaignCommand, CampaignError, CampaignManager, CampaignPlan,
    CampaignState, CampaignTransport, Ecu, EcuUpdateStatus, VehicleConditions,
};
use std::convert::Infallible;

/// Repeat interval of a command or block without an answer.
pub const RETRY_MS: u32 = 100;
/// How long a new image must run without trouble before it is committed. Longer than the Watchdog
/// needs to notice a silent ECU (1000 ms by default), shorter than the ECU waits (`trial_ms`).
pub const HEALTH_CHECK_MS: u32 = 2_000;
/// Without any progress for this long the VCU gives the update up.
pub const NO_PROGRESS_TIMEOUT_MS: u32 = 10_000;

/// One package for one ECU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateOrder {
    pub ecu: Ecu,
    pub package: Vec<u8>,
}

/// Why an update was not started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateRefusal {
    NotStopped,
    SafetyNotNormal,
    Busy,
    /// Nothing to do, an ECU twice, or an ECU that the VCU cannot update.
    BadPlan,
    VcuStopped,
    /// A scenario names a package that nobody has loaded.
    UnknownPackage,
}

impl UpdateRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::NotStopped => "NOT_STOPPED",
            Self::SafetyNotNormal => "SAFETY_NOT_NORMAL",
            Self::Busy => "BUSY",
            Self::BadPlan => "BAD_PLAN",
            Self::VcuStopped => "VCU_STOPPED",
            Self::UnknownPackage => "UNKNOWN_PACKAGE",
        }
    }
}

impl From<CampaignError> for UpdateRefusal {
    fn from(error: CampaignError) -> Self {
        match error {
            CampaignError::VehicleMoving => Self::NotStopped,
            CampaignError::SafetyNotNormal => Self::SafetyNotNormal,
            CampaignError::CampaignInProgress | CampaignError::AnotherUpdateActive => Self::Busy,
            _ => Self::BadPlan,
        }
    }
}

/// What the VCU sends in one cycle.
#[derive(Default)]
pub struct Outgoing {
    /// On the control bus.
    pub ctrl: Option<AuthenticatedCtrl>,
    /// On the update channel.
    pub block: Option<UpdateBlock>,
}

/// The update of one ECU, from the Request until the ECU says how it ended.
struct Attempt {
    order: UpdateOrder,
    session: u32,
    command: CtrlCommand,
    command_retry_ms: u32,
    block_retry_ms: u32,
    /// Last known state of the ECU and number of blocks it has.
    state: UpdateState,
    acked: u32,
    trial_ms: u32,
    no_progress_ms: u32,
}

impl Attempt {
    fn command(&mut self, command: CtrlCommand) {
        if self.command != command {
            self.command = command;
            self.command_retry_ms = 0;
            self.no_progress_ms = 0;
        }
    }

    fn progress(&mut self, state: UpdateState, blocks: u32) {
        if blocks > self.acked {
            self.acked = blocks;
            self.block_retry_ms = 0;
            self.no_progress_ms = 0;
        }
        if state != self.state {
            self.state = state;
            self.no_progress_ms = 0;
        }
    }

    fn next_block(&mut self, dt_ms: u32) -> Option<UpdateBlock> {
        if self.state != UpdateState::Receiving || self.command == CtrlCommand::Abort {
            return None;
        }
        let start = self.acked as usize * BLOCK_BYTES;
        let rest = self.order.package.get(start..).filter(|r| !r.is_empty())?;
        due(&mut self.block_retry_ms, dt_ms).then(|| {
            let data = &rest[..rest.len().min(BLOCK_BYTES)];
            UpdateBlock::new(self.order.ecu, self.session, self.acked, data)
        })
    }
}

/// Count a retry timer down; true when it is time to send (again).
fn due(timer_ms: &mut u32, dt_ms: u32) -> bool {
    let now = *timer_ms == 0;
    *timer_ms = if now { RETRY_MS } else { *timer_ms }.saturating_sub(dt_ms);
    now
}

/// Turns the logical commands of the campaign into sessions, frames and blocks.
#[derive(Default)]
struct SimTransport {
    waiting: Vec<UpdateOrder>,
    attempt: Option<Attempt>,
    last_session: u32,
    freshness: u32,
}

impl SimTransport {
    fn command(&mut self, ecu: Ecu, command: CtrlCommand) {
        if let Some(attempt) = self.attempt.as_mut().filter(|a| a.order.ecu == ecu) {
            attempt.command(command);
        }
    }
}

impl CampaignTransport for SimTransport {
    type Error = Infallible;

    fn request_update(&mut self, ecu: Ecu) -> Result<(), Infallible> {
        let Some(index) = self.waiting.iter().position(|order| order.ecu == ecu) else {
            return Ok(());
        };
        let order = self.waiting.remove(index);
        self.last_session += 1;
        self.attempt = Some(Attempt {
            command: CtrlCommand::Request {
                package_bytes: u32::try_from(order.package.len()).unwrap_or(u32::MAX),
            },
            order,
            session: self.last_session,
            command_retry_ms: 0,
            block_retry_ms: 0,
            state: UpdateState::Idle,
            acked: 0,
            trial_ms: 0,
            no_progress_ms: 0,
        });
        Ok(())
    }

    fn activate_trial(&mut self, ecu: Ecu) -> Result<(), Infallible> {
        self.command(ecu, CtrlCommand::Activate);
        Ok(())
    }

    fn commit_trial(&mut self, ecu: Ecu) -> Result<(), Infallible> {
        self.command(ecu, CtrlCommand::Commit);
        Ok(())
    }

    fn abort_update(&mut self, ecu: Ecu) -> Result<(), Infallible> {
        self.command(ecu, CtrlCommand::Abort);
        self.waiting.clear();
        Ok(())
    }
}

#[derive(Default)]
pub struct UpdateManager {
    campaign: CampaignManager,
    transport: SimTransport,
    /// The driver's input stays cut off until the throttle has been released after an update.
    hold_input: bool,
}

impl UpdateManager {
    pub fn state(&self) -> CampaignState {
        self.campaign.state()
    }

    /// True until the last ECU has settled, also after an abort.
    pub fn in_progress(&self) -> bool {
        self.transport.attempt.is_some()
    }

    /// Blocks of the package that the ECU has, and that it needs.
    pub fn blocks(&self) -> Option<(u32, u32)> {
        let attempt = self.transport.attempt.as_ref()?;
        let all = attempt.order.package.len().div_ceil(BLOCK_BYTES);
        Some((attempt.acked, all as u32))
    }

    /// Whether the driver's input must be treated as zero (maintenance state). It does not end while
    /// the pedal is down: the car must not drive off by itself because an update is finished.
    pub fn holds_input(&mut self, throttle: f32) -> bool {
        self.hold_input = self.in_progress() || (self.hold_input && throttle > 0.0);
        self.hold_input
    }

    pub fn start(
        &mut self,
        orders: Vec<UpdateOrder>,
        conditions: VehicleConditions,
    ) -> Result<(), UpdateRefusal> {
        if orders.iter().any(|order| order.ecu == Ecu::Vehicle) {
            return Err(UpdateRefusal::BadPlan);
        }
        let targets: Vec<Ecu> = orders.iter().map(|order| order.ecu).collect();
        let command = self.campaign.start(
            CampaignPlan::new(&targets)?,
            VehicleConditions {
                other_update_active: self.in_progress(),
                ..conditions
            },
        )?;
        self.transport.waiting = orders;
        self.dispatch(Some(command));
        Ok(())
    }

    pub fn cancel(&mut self) {
        let command = self.campaign.cancel().ok();
        self.dispatch(command);
    }

    fn dispatch(&mut self, command: Option<CampaignCommand>) {
        let Ok(()) = dispatch_campaign_command(&mut self.transport, command);
    }

    pub fn on_ack(&mut self, ack: BlockAck) {
        if let Some(attempt) = &mut self.transport.attempt {
            if (ack.ecu, ack.session) == (attempt.order.ecu, attempt.session) {
                attempt.progress(attempt.state, ack.next);
            }
        }
    }

    pub fn on_status(&mut self, status: UpdateStatus, conditions: VehicleConditions) {
        let Some(attempt) = &mut self.transport.attempt else {
            return;
        };
        if (status.ecu, status.session) != (attempt.order.ecu, attempt.session) {
            return;
        }
        attempt.progress(status.state, status.received_blocks);
        let (report, settled) = match status.state {
            UpdateState::Idle | UpdateState::Receiving | UpdateState::Trial => return,
            UpdateState::Staged => (EcuUpdateStatus::Staged, false),
            UpdateState::Committed => (EcuUpdateStatus::Committed, true),
            UpdateState::RolledBack => (EcuUpdateStatus::RolledBack, true),
            UpdateState::Rejected => (EcuUpdateStatus::Rejected, true),
            UpdateState::Aborted => (EcuUpdateStatus::Failed, true),
        };
        if settled {
            self.transport.attempt = None;
        }
        self.report(status.ecu, report, conditions);
    }

    /// Status that does not fit the campaign (it was aborted meanwhile) changes nothing.
    fn report(&mut self, ecu: Ecu, status: EcuUpdateStatus, conditions: VehicleConditions) {
        let command = self.campaign.report(ecu, status, conditions).ok().flatten();
        self.dispatch(command);
    }

    /// One VCU cycle. `silent_ms` is the Watchdog's view of the ECUs in the order of
    /// `bus::ALIVE_NODES`.
    pub fn step(
        &mut self,
        dt_ms: u32,
        conditions: VehicleConditions,
        silent_ms: [u32; 3],
    ) -> Outgoing {
        let abort = self.campaign.recheck(conditions);
        self.dispatch(abort);

        let Some(attempt) = &mut self.transport.attempt else {
            return Outgoing::default();
        };
        let ecu = attempt.order.ecu;
        let silent = match ecu {
            Ecu::Engine => silent_ms[0],
            Ecu::Brake => silent_ms[1],
            Ecu::Steering | Ecu::Vehicle => silent_ms[2],
        };
        if attempt.state == UpdateState::Trial {
            attempt.trial_ms += dt_ms;
            if attempt.trial_ms >= HEALTH_CHECK_MS && silent == 0 {
                self.report(ecu, EcuUpdateStatus::TrialHealthy, conditions);
            }
        }
        self.give_up_without_progress(dt_ms);

        let Some(attempt) = &mut self.transport.attempt else {
            return Outgoing::default();
        };
        let ctrl = due(&mut attempt.command_retry_ms, dt_ms).then(|| {
            self.transport.freshness += 1;
            let ctrl = UpdateCtrl {
                ecu,
                session: attempt.session,
                command: attempt.command,
            };
            AuthenticatedCtrl::new(ctrl, self.transport.freshness, &ctrl_key(ecu))
        });
        Outgoing {
            ctrl,
            block: attempt.next_block(dt_ms),
        }
    }

    fn give_up_without_progress(&mut self, dt_ms: u32) {
        let Some(attempt) = &mut self.transport.attempt else {
            return;
        };
        attempt.no_progress_ms += dt_ms;
        if attempt.no_progress_ms < NO_PROGRESS_TIMEOUT_MS {
            return;
        }
        if attempt.command == CtrlCommand::Abort {
            // The ECU does not answer any more. It goes back by itself without a Commit.
            self.transport.attempt = None;
        } else {
            self.cancel();
        }
    }
}
