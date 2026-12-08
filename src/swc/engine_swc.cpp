#include "swc/engine_swc.h"
#include "rte/rte.h"
#include <algorithm>

#include "model/engine_model.h"
#include "model/gear_model.h"
#include "bsw/diag.h"

namespace Swc::Engine {

static Model::EngineParams g_params{};
static Model::GearParams g_gear_params{};
static Model::GearState g_gear{};

void Init() { g_gear = Model::GearState{}; }

const char* Version() { return "EngineSWC-v0.0.1"; }

void Main10ms(double dt_s)
{
    const auto in = Rte::Rte_Read_DriverInput();
    const auto sf = Rte::Rte_Read_Safety();
    const auto vs = Rte::Rte_Read_VehicleState();

    auto cmd = Rte::Rte_Read_ActuatorCmd();

    bool estop = sf.estop || sf.system_state == Rte::SystemState::EStop;

    // Gear selection (ADR-0007). The Rust ECU layout does this on the VCU, which has the
    // vehicle state; this single-RTE app has no VCU, so the Engine SWC does it.
    g_gear = Model::StepGear(g_gear, in.gear, vs.v, estop, static_cast<float>(dt_s), g_gear_params);
    cmd.drive_accel_cmd = Model::GearedDriveAccel(
        Model::ComputeDriveAccel(in.throttle, estop, g_params), g_gear.gear, in.gear);

    Rte::Rte_Write_ActuatorCmd(cmd);
    Bsw::Diag::ReportAlive(Bsw::Diag::Component::Engine);
}

} // namespace Swc::Engine
