//! Fixed-step scheduler + minimal RTE, mirroring the C++ `main.cpp` task order:
//! 10 ms: Engine -> Brake -> Steering -> VehicleDynamics -> log,
//! then 20 ms: DriverInput, 100 ms: Safety.

use crate::bus::{Bus, Frame, Node};
use crate::config::Config;
use crate::failsafe::{self, FailsafeParams, FailsafeStatus};
use crate::fota::auth::AuthenticatedCtrl;
use crate::fota::channel::{ChannelMessage, UpdateChannel};
use crate::fota::ecu::{EcuUpdater, EcuView, PackageCheck, UpdateStatus};
use crate::fota::image::LogicalImage;
use crate::fota::log::{ecu_name, Entry, UpdateLog};
use crate::fota::vcu::{UpdateManager, UpdateOrder, UpdateRefusal};
use crate::model::*;
use crate::rte::Rte;
use crate::safety::SwcStatus;
use crate::scenario::{Action, Event, Scenario, Target};
use crate::swc::*;
use sdv_fota::{CampaignState, Ecu as UpdateTarget, VehicleConditions, VehicleSafety};
use serde::Serialize;
use std::collections::BTreeMap;

pub use crate::rte::{ActuatorCmd, DriverInput, Safety, SystemState};

/// One row of the simulation log (same columns as the C++ CSV).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Row {
    pub input: DriverInput,
    pub cmd: ActuatorCmd,
    pub state: VehicleState,
    pub safety: Safety,
}

impl Row {
    pub const CSV_HEADER: &'static str = "t,throttle,brake,steer,drive_accel_cmd,brake_decel_cmd,steer_angle_cmd,x,y,yaw,v,yaw_rate,wheel_omega,estop,system_state";

    pub fn to_csv(&self) -> String {
        format!(
            "{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.6},{:.3},{:.3},{:.6},{:.3},{:.6},{:.3},{},{}",
            self.state.t,
            self.input.throttle,
            self.input.brake,
            self.input.steer,
            self.cmd.drive_accel_cmd,
            self.cmd.brake_decel_cmd,
            self.cmd.steer_angle_cmd,
            self.state.x,
            self.state.y,
            self.state.yaw,
            self.state.v,
            self.state.yaw_rate,
            self.state.wheel_omega,
            self.safety.estop as u8,
            self.safety.system_state as u8,
        )
    }
}

/// SWCs supervised by the watchdog (index = position in the alive-counter array).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Component {
    Engine = 0,
    Brake = 1,
    Steering = 2,
    VehicleDynamics = 3,
}

pub const DT_10MS: f32 = 0.010;
pub const DT_100MS_MS: u32 = 100;
const DT_10MS_MS: u32 = 10;
/// Speed below which the VCU takes the car as stopped (precondition of an update).
pub const STOPPED_SPEED_EPSILON_MPS: f32 = 0.01;

/// An ECU = its own RTE + the SWCs allocated to it + alive counter + fault-injection flag.
struct Ecu<S> {
    rte: Rte,
    swc: S,
    alive: u64,
    stalled: bool,
}

impl<S> Ecu<S> {
    fn with_swc(swc: S) -> Self {
        Self {
            rte: Rte::default(),
            swc,
            alive: 0,
            stalled: false,
        }
    }
}

/// VCU / gateway ECU: DriverInput + Safety (watchdog) + update manager.
struct Vcu {
    rte: Rte,
    safety_swc: SafetySwc,
    updates: UpdateManager,
    stalled: bool,
}

/// See [`Sim::update_view`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UpdateView {
    pub in_progress: bool,
    /// Blocks that the ECU has acknowledged, and blocks of the package; none without an update.
    pub blocks: Option<(u32, u32)>,
    pub ecus: [EcuView; 3],
}

/// The resident updater of an ECU and what it last reported.
struct Updater {
    ecu: EcuUpdater,
    reported: UpdateStatus,
    /// Active version when the update began (for the log).
    from_version: String,
}

impl Updater {
    fn new(target: UpdateTarget, config: &Config) -> Self {
        let ecu = EcuUpdater::new(target, config.schema);
        Self {
            reported: ecu.status(),
            from_version: ecu.active_version().into(),
            ecu,
        }
    }
}

/// Fixed ECU layout of ADR-0002 plan A:
/// VCU, Engine ECU, Brake ECU, Steering ECU, and the Plant (VehicleDynamics), joined by a virtual bus.
pub struct Sim {
    config: Config,
    vcu: Vcu,
    engine: Ecu<EngineSwc>,
    brake: Ecu<BrakeSwc>,
    steering: Ecu<SteeringSwc>,
    plant: Ecu<VehicleDynamicsSwc>,
    bus: Bus,
    /// [engine, brake, steering]
    updaters: [Updater; 3],
    update_channel: UpdateChannel,
    update_log: UpdateLog,
    /// Packages that scenario events refer to by name. They survive a reset, like the scenario.
    packages: BTreeMap<String, Vec<u8>>,
    failsafe: FailsafeParams,
    /// true: DriverInput follows the built-in demo scenario (like the C++ app);
    /// false: the input is controlled from outside (GUI).
    use_scenario: bool,
    /// The external E-Stop request as last set (UI / scenario). `rte.safety.estop` cannot tell it from the
    /// watchdog latch, because the Safety SWC writes its output into the same signal.
    driver_estop: bool,
    scenario: Scenario,
    /// Scenario events sorted by time, and how many have fired already.
    events: Vec<Event>,
    next_event: usize,
    tick: u64,
}

impl Sim {
    pub fn new() -> Self {
        Self::with_config(Config::default())
    }

    /// Boot with a given (already validated) config.
    pub fn with_config(config: Config) -> Self {
        Self {
            vcu: Vcu {
                rte: Rte::default(),
                safety_swc: SafetySwc::new(config.safety_params()),
                updates: UpdateManager::default(),
                stalled: false,
            },
            engine: Ecu::with_swc(EngineSwc::new(config.engine_params())),
            brake: Ecu::with_swc(BrakeSwc::new(config.brake_params())),
            steering: Ecu::with_swc(SteeringSwc::new(config.steering_params())),
            plant: Ecu::with_swc(VehicleDynamicsSwc::new(config.vehicle_params())),
            bus: Bus::new(0),
            updaters: [
                UpdateTarget::Engine,
                UpdateTarget::Brake,
                UpdateTarget::Steering,
            ]
            .map(|target| Updater::new(target, &config)),
            update_channel: UpdateChannel::default(),
            update_log: UpdateLog::default(),
            packages: BTreeMap::new(),
            failsafe: config.failsafe_params(),
            config,
            use_scenario: false,
            driver_estop: false,
            scenario: Scenario::demo(),
            events: Vec::new(),
            next_event: 0,
            tick: 0,
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Install a new config and restart (a config update takes effect on reboot, like on a real ECU).
    /// The demo-scenario flag is kept; injected faults are cleared.
    pub fn set_config(&mut self, config: Config) {
        let use_scenario = self.use_scenario;
        let scenario = std::mem::take(&mut self.scenario);
        let packages = std::mem::take(&mut self.packages);
        *self = Self::with_config(config);
        self.packages = packages;
        self.use_scenario = use_scenario;
        self.set_scenario(scenario);
    }

    /// Install the scenario used in scenario mode (inputs + events). Events restart from the beginning.
    pub fn set_scenario(&mut self, scenario: Scenario) {
        self.events = scenario.sorted_events();
        self.scenario = scenario;
        self.next_event = 0;
    }

    pub fn scenario(&self) -> &Scenario {
        &self.scenario
    }

    fn apply_event(&mut self, ev: Event) {
        let comp = |t: Option<Target>| match t {
            Some(Target::Engine) => Some(Component::Engine),
            Some(Target::Brake) => Some(Component::Brake),
            Some(Target::Steering) => Some(Component::Steering),
            Some(Target::Vehicledynamics) => Some(Component::VehicleDynamics),
            None => None,
        };
        match ev.action {
            Action::Stall | Action::Resume => {
                if let Some(c) = comp(ev.target) {
                    self.set_stall(c, ev.action == Action::Stall);
                }
            }
            Action::Estop => self.set_estop_request(true),
            Action::EstopRelease => self.set_estop_request(false),
            Action::BusDown => self.set_bus_down(true),
            Action::BusUp => self.set_bus_down(false),
            Action::VcuStall => self.set_vcu_stall(true),
            Action::VcuResume => self.set_vcu_stall(false),
            Action::Update => self.update_from_event(ev),
            Action::UpdateChannelDown => self.set_update_channel_down(true),
            Action::UpdateChannelUp => self.set_update_channel_down(false),
        }
    }

    // ---- signal access (the GUI / tests see the system through these) ----
    pub fn input(&self) -> DriverInput {
        self.vcu.rte.input
    }
    /// The driver's request lives on the VCU; it reaches the ECUs through the bus.
    pub fn input_mut(&mut self) -> &mut DriverInput {
        &mut self.vcu.rte.input
    }
    /// Actuator commands as received by the plant.
    pub fn cmd(&self) -> ActuatorCmd {
        self.plant.rte.cmd
    }
    pub fn state(&self) -> VehicleState {
        self.plant.rte.state
    }
    pub fn safety(&self) -> Safety {
        self.vcu.rte.safety
    }
    /// The engaged gear as selected by the VCU (ADR-0007); `input().gear` is the requested one.
    pub fn gear(&self) -> Gear {
        self.vcu.rte.gear.gear
    }
    pub fn set_use_scenario(&mut self, on: bool) {
        self.use_scenario = on;
    }

    /// RTE of a node (for inspection).
    pub fn rte(&self, node: Node) -> &Rte {
        match node {
            Node::Vcu => &self.vcu.rte,
            Node::Engine => &self.engine.rte,
            Node::Brake => &self.brake.rte,
            Node::Steering => &self.steering.rte,
            Node::Plant => &self.plant.rte,
        }
    }

    fn rte_mut(&mut self, node: Node) -> &mut Rte {
        match node {
            Node::Vcu => &mut self.vcu.rte,
            Node::Engine => &mut self.engine.rte,
            Node::Brake => &mut self.brake.rte,
            Node::Steering => &mut self.steering.rte,
            Node::Plant => &mut self.plant.rte,
        }
    }

    /// Fault injection (like `sdv_sim --stall`): stop (`true`) or resume (`false`) a node.
    /// A stalled node runs nothing and sends no frames (so its alive counter stops too).
    pub fn set_stall(&mut self, c: Component, stalled: bool) {
        match c {
            Component::Engine => self.engine.stalled = stalled,
            Component::Brake => self.brake.stalled = stalled,
            Component::Steering => self.steering.stalled = stalled,
            Component::VehicleDynamics => self.plant.stalled = stalled,
        }
    }

    pub fn is_stalled(&self, c: Component) -> bool {
        match c {
            Component::Engine => self.engine.stalled,
            Component::Brake => self.brake.stalled,
            Component::Steering => self.steering.stalled,
            Component::VehicleDynamics => self.plant.stalled,
        }
    }

    pub fn vcu_stalled(&self) -> bool {
        self.vcu.stalled
    }
    pub fn bus_is_down(&self) -> bool {
        self.bus.is_down()
    }

    /// Stall the VCU (DriverInput + Safety): it neither runs nor sends frames.
    pub fn set_vcu_stall(&mut self, stalled: bool) {
        self.vcu.stalled = stalled;
    }

    /// Vehicle-bus faults (they do not affect the direct ECU -> plant links).
    pub fn set_bus_delay_ticks(&mut self, ticks: u64) {
        self.bus.set_delay_ticks(ticks);
    }
    pub fn set_bus_loss_permille(&mut self, permille: u32) {
        self.bus.set_loss_permille(permille);
    }
    pub fn set_bus_down(&mut self, down: bool) {
        self.bus.set_down(down);
    }

    /// Receiving-side fail-safe state of an ECU (always clear for the VCU and the plant).
    pub fn ecu_failsafe(&self, node: Node) -> FailsafeStatus {
        match node {
            Node::Engine | Node::Brake | Node::Steering => {
                failsafe::status(self.rte(node), &self.failsafe)
            }
            Node::Vcu | Node::Plant => FailsafeStatus::default(),
        }
    }

    /// External E-Stop request (UI / hardware); enters on the VCU and reaches the ECUs via the Safety frame.
    pub fn set_estop_request(&mut self, on: bool) {
        self.driver_estop = on;
        self.vcu.rte.safety.estop = on;
    }

    /// Whether an external E-Stop is being requested right now (as opposed to a watchdog latch).
    pub fn estop_requested(&self) -> bool {
        self.driver_estop
    }

    /// Watchdog view of each supervised node: [engine, brake, steering, vehicledynamics].
    pub fn swc_status(&self) -> [SwcStatus; 4] {
        self.vcu.safety_swc.supervisor.status()
    }

    /// Reset everything (this releases a latched watchdog EStop and clears injected stalls).
    pub fn reset(&mut self) {
        let config = self.config.clone();
        self.set_config(config);
    }

    // ---- software update (ADR-0005) ----

    /// Hand packages to the VCU, which updates the ECUs one after the other.
    pub fn start_update(&mut self, orders: Vec<UpdateOrder>) -> Result<(), UpdateRefusal> {
        let targets: Vec<UpdateTarget> = orders.iter().map(|order| order.ecu).collect();
        let result = if self.vcu.stalled {
            Err(UpdateRefusal::VcuStopped)
        } else {
            let conditions = self.update_conditions();
            self.vcu.updates.start(orders, conditions)
        };
        for ecu in targets {
            self.log_request(ecu, result.err());
        }
        result
    }

    fn update_from_event(&mut self, ev: Event) {
        let ecu = match ev.target {
            Some(Target::Engine) => UpdateTarget::Engine,
            Some(Target::Brake) => UpdateTarget::Brake,
            Some(Target::Steering) => UpdateTarget::Steering,
            // not possible in a validated scenario
            Some(Target::Vehicledynamics) | None => return,
        };
        // A refusal is in the log.
        let _ = self.start_named_update(ecu, &ev.package.unwrap_or_default());
    }

    /// Update an ECU with a package from `add_update_package`.
    pub fn start_named_update(
        &mut self,
        ecu: UpdateTarget,
        name: &str,
    ) -> Result<(), UpdateRefusal> {
        match self.packages.get(name).cloned() {
            Some(package) => self.start_update(vec![UpdateOrder { ecu, package }]),
            None => {
                self.log_request(ecu, Some(UpdateRefusal::UnknownPackage));
                Err(UpdateRefusal::UnknownPackage)
            }
        }
    }

    /// What the ECU would say about a loaded package now, without sending it. `None`: not loaded, or
    /// not an ECU that can be updated.
    pub fn check_update_package(&self, node: Node, name: &str) -> Option<PackageCheck> {
        let package = self.packages.get(name)?;
        Some(self.updaters[ecu_index(node)?].ecu.check(package))
    }

    /// State of the updates for a display: the transfer under way and every ECU.
    pub fn update_view(&self) -> UpdateView {
        UpdateView {
            in_progress: self.update_in_progress(),
            blocks: self.vcu.updates.blocks(),
            ecus: self.updaters.each_ref().map(|u| u.ecu.view()),
        }
    }

    /// Load a package under the name that scenario events use.
    pub fn add_update_package(&mut self, name: &str, package: Vec<u8>) {
        self.packages.insert(name.into(), package);
    }

    pub fn update_log(&self) -> &UpdateLog {
        &self.update_log
    }

    fn log_request(&mut self, ecu: UpdateTarget, refusal: Option<UpdateRefusal>) {
        let updater = self.updaters.iter().find(|u| u.reported.ecu == ecu);
        self.update_log.push(Entry {
            t: self.plant.rte.state.t,
            ecu: ecu_name(ecu),
            event: match refusal {
                None => "requested",
                Some(_) => "refused",
            },
            from_version: updater.map_or("", |u| u.ecu.active_version()).into(),
            to_version: None,
            detail: refusal.map_or("", UpdateRefusal::code),
        });
    }

    pub fn cancel_update(&mut self) {
        self.vcu.updates.cancel();
    }

    pub fn update_state(&self) -> CampaignState {
        self.vcu.updates.state()
    }

    /// True until every ECU involved has settled, also after an abort. The driver's input is zero
    /// for that time.
    pub fn update_in_progress(&self) -> bool {
        self.vcu.updates.in_progress()
    }

    /// Update status of an ECU as the ECU itself sees it.
    pub fn update_status(&self, node: Node) -> Option<UpdateStatus> {
        Some(self.updaters[ecu_index(node)?].ecu.status())
    }

    /// Version of the active (committed) software of an ECU.
    pub fn ecu_version(&self, node: Node) -> Option<&str> {
        Some(self.updaters[ecu_index(node)?].ecu.active_version())
    }

    pub fn set_update_channel_delay_ticks(&mut self, ticks: u64) {
        self.update_channel.faults.delay_ticks = ticks;
    }
    pub fn set_update_channel_loss_permille(&mut self, permille: u32) {
        self.update_channel.faults.set_loss_permille(permille);
    }
    pub fn set_update_channel_down(&mut self, down: bool) {
        self.update_channel.faults.down = down;
    }

    /// Fault injection: a frame that somebody else puts on the vehicle bus.
    pub fn inject_update_ctrl(&mut self, frame: AuthenticatedCtrl) {
        self.bus.send(self.tick, Frame::UpdateCtrl(frame));
    }

    /// The preconditions of an update, from the signals that the VCU has.
    fn update_conditions(&self) -> VehicleConditions {
        let rte = &self.vcu.rte;
        VehicleConditions {
            stopped: rte.state.v.abs() <= STOPPED_SPEED_EPSILON_MPS,
            safety: if rte.estop_active() {
                VehicleSafety::EStop
            } else if rte.safety.system_state == SystemState::Degraded {
                VehicleSafety::Degraded
            } else {
                VehicleSafety::Normal
            },
            other_update_active: false,
        }
    }

    /// VCU, every 10 ms: take the answers of the ECUs, check the preconditions again, send.
    fn step_update_manager(&mut self) {
        let conditions = self.update_conditions();
        for status in std::mem::take(&mut self.vcu.rte.update_status)
            .into_iter()
            .flatten()
        {
            self.vcu.updates.on_status(status, conditions);
        }
        let [engine, brake, steering, _] = self.swc_status().map(|s| s.silent_ms);
        let out = self
            .vcu
            .updates
            .step(DT_10MS_MS, conditions, [engine, brake, steering]);
        if let Some(ctrl) = out.ctrl {
            self.bus.send(self.tick, Frame::UpdateCtrl(ctrl));
        }
        if let Some(block) = out.block {
            self.update_channel
                .send(self.tick, ChannelMessage::Block(block));
        }
    }

    fn deliver_update_channel(&mut self) {
        for message in self.update_channel.deliver(self.tick) {
            match message {
                ChannelMessage::Block(block) => {
                    let ack = self
                        .updaters
                        .iter_mut()
                        .zip([
                            self.engine.stalled,
                            self.brake.stalled,
                            self.steering.stalled,
                        ])
                        .filter(|(_, stalled)| !stalled)
                        .find_map(|(updater, _)| updater.ecu.on_block(&block));
                    if let Some(ack) = ack {
                        self.update_channel
                            .send(self.tick, ChannelMessage::Ack(ack));
                    }
                }
                ChannelMessage::Ack(ack) => {
                    if !self.vcu.stalled {
                        self.vcu.updates.on_ack(ack);
                    }
                }
            }
        }
    }

    /// Run the resident updater of a powered ECU for one tick. Returns the software that the ECU
    /// executes now, or `None` when it executes none (it restarts, or the software ran away).
    fn step_updater(&mut self, node: Node) -> Option<LogicalImage> {
        let updater = &mut self.updaters[ecu_index(node)?];
        let rte = match node {
            Node::Engine => &mut self.engine.rte,
            Node::Brake => &mut self.brake.rte,
            _ => &mut self.steering.rte,
        };
        let received = rte.update_ctrl.take();
        if let Some(frame) = received {
            updater.ecu.on_frame(&frame);
        }
        if updater.ecu.tick(DT_10MS_MS) {
            // Restarted: no signal of the time before survives.
            *rte = Rte::default();
            if node == Node::Steering {
                self.steering.swc = SteeringSwc::new(self.config.steering_params());
            }
        }
        let status = updater.ecu.status();
        let app = updater.ecu.app().copied();
        if status.session != updater.reported.session {
            updater.from_version = updater.ecu.active_version().into();
        }
        if (status.session, status.state) != (updater.reported.session, updater.reported.state) {
            self.update_log.push(Entry {
                t: self.plant.rte.state.t,
                ecu: ecu_name(status.ecu),
                event: status.state.event(),
                from_version: updater.from_version.clone(),
                to_version: updater.ecu.new_version().map(String::from),
                detail: status.error.code(),
            });
        }
        if !updater.ecu.rebooting() && (received.is_some() || status != updater.reported) {
            updater.reported = status;
            self.bus.send(self.tick, Frame::UpdateStatus(status));
        }
        app.filter(|image| image.sends_alive)
    }

    fn deliver(&mut self) {
        for (to, frame) in self.bus.deliver(self.tick) {
            frame.apply(self.rte_mut(to));
        }
    }

    /// Advance one 10 ms tick and return the log row.
    ///
    /// Order: VCU transmits -> ECUs run and transmit -> plant runs and transmits -> VCU tasks.
    /// The bus delivers between the phases, so with zero delay every value is seen in the same
    /// tick as in the single-process version.
    pub fn step_10ms(&mut self) -> Row {
        let i = self.tick;
        let dt = DT_10MS;

        // Scenario events fire when the simulated time (the plant's clock) reaches them.
        if self.use_scenario {
            while self.next_event < self.events.len()
                && self.plant.rte.state.t >= self.events[self.next_event].at_s
            {
                let ev = self.events[self.next_event].clone();
                self.next_event += 1;
                self.apply_event(ev);
            }
        }

        // Phase 0: VCU transmits (Safety every 10 ms, DriverInput every 20 ms)
        for ecu_rte in [
            &mut self.engine.rte,
            &mut self.brake.rte,
            &mut self.steering.rte,
        ] {
            ecu_rte.rx_age.driver = ecu_rte.rx_age.driver.saturating_add(1);
            ecu_rte.rx_age.safety = ecu_rte.rx_age.safety.saturating_add(1);
        }
        if !self.vcu.stalled {
            let mut input = self.vcu.rte.select_gear(dt, &GearParams::default());
            if self.vcu.updates.holds_input(input.throttle) {
                input = DriverInput {
                    gear: input.gear,
                    ..DriverInput::default()
                };
            }
            self.bus.send(i, Frame::Safety(self.vcu.rte.safety));
            if i % 2 == 1 {
                self.bus.send(i, Frame::DriverInput(input));
            }
            self.step_update_manager();
        }
        self.deliver();
        self.deliver_update_channel();

        // Phase 1: ECUs
        let image = (!self.engine.stalled)
            .then(|| self.step_updater(Node::Engine))
            .flatten();
        if let Some(image) = image {
            failsafe::apply(&mut self.engine.rte, &self.failsafe);
            self.engine.swc.main_10ms(&mut self.engine.rte);
            let cmd = &mut self.engine.rte.cmd.drive_accel_cmd;
            *cmd = image.shape(*cmd);
            self.engine.alive += 1;
            self.bus
                .send(i, Frame::CmdDrive(self.engine.rte.cmd.drive_accel_cmd));
            self.bus.send(
                i,
                Frame::Alive {
                    index: Component::Engine as usize,
                    counter: self.engine.alive,
                },
            );
        }
        let image = (!self.brake.stalled)
            .then(|| self.step_updater(Node::Brake))
            .flatten();
        if let Some(image) = image {
            failsafe::apply(&mut self.brake.rte, &self.failsafe);
            self.brake.swc.main_10ms(&mut self.brake.rte);
            let cmd = &mut self.brake.rte.cmd.brake_decel_cmd;
            *cmd = image.shape(*cmd);
            self.brake.alive += 1;
            self.bus
                .send(i, Frame::CmdBrake(self.brake.rte.cmd.brake_decel_cmd));
            self.bus.send(
                i,
                Frame::Alive {
                    index: Component::Brake as usize,
                    counter: self.brake.alive,
                },
            );
        }
        let image = (!self.steering.stalled)
            .then(|| self.step_updater(Node::Steering))
            .flatten();
        if let Some(image) = image {
            failsafe::apply(&mut self.steering.rte, &self.failsafe);
            self.steering.swc.main_10ms(&mut self.steering.rte, dt);
            let cmd = &mut self.steering.rte.cmd.steer_angle_cmd;
            *cmd = image.shape(*cmd);
            self.steering.alive += 1;
            self.bus
                .send(i, Frame::CmdSteer(self.steering.rte.cmd.steer_angle_cmd));
            self.bus.send(
                i,
                Frame::Alive {
                    index: Component::Steering as usize,
                    counter: self.steering.alive,
                },
            );
        }
        self.deliver();

        // Phase 2: plant (a stalled plant also freezes simulated time, as in C++)
        if !self.plant.stalled {
            self.plant.swc.step_10ms(&mut self.plant.rte, dt);
            self.plant.alive += 1;
            self.bus.send(i, Frame::VehicleState(self.plant.rte.state));
            self.bus.send(
                i,
                Frame::Alive {
                    index: Component::VehicleDynamics as usize,
                    counter: self.plant.alive,
                },
            );
        }

        let row = Row {
            input: self.vcu.rte.input,
            cmd: self.plant.rte.cmd,
            state: self.plant.rte.state,
            safety: self.vcu.rte.safety,
        };
        self.deliver();

        // Phase 3: VCU tasks (see the sensor values and alive counters of this tick)
        if !self.vcu.stalled {
            if i.is_multiple_of(2) && self.use_scenario {
                DriverInputSwc::main_20ms_scenario(&mut self.vcu.rte, &self.scenario);
            }
            if i.is_multiple_of(10) {
                self.vcu
                    .safety_swc
                    .main_100ms(&mut self.vcu.rte, DT_100MS_MS);
            }
        }
        self.tick += 1;
        row
    }
}

/// Position of an updatable ECU in the per-ECU arrays.
fn ecu_index(node: Node) -> Option<usize> {
    match node {
        Node::Engine => Some(0),
        Node::Brake => Some(1),
        Node::Steering => Some(2),
        Node::Vcu | Node::Plant => None,
    }
}

impl Default for Sim {
    fn default() -> Self {
        Self::new()
    }
}
