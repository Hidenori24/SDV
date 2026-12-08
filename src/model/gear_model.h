#pragma once
#include <algorithm>
#include <cmath>
#include <cstdint>

namespace Model {

/**
 * @brief Gear (ADR-0007): which way the drive pushes. N drives neither way.
 */
enum class Gear : uint8_t {
  N = 0,
  D = 1,
  R = 2
};

/// +1 forwards (D), -1 backwards (R), 0 for N.
inline float GearDirection(Gear g) {
  return g == Gear::D ? 1.0f : g == Gear::R ? -1.0f : 0.0f;
}

struct GearParams {
  float switch_hold_s = 0.5f;       ///< D <-> R waits until the car has stood still this long
  float stopped_speed_mps = 0.02f;  ///< |v| at or below this counts as standing still
};

struct GearState {
  Gear gear = Gear::N;
  float stopped_for_s = 0.0f;  ///< how long the car has stood still while a change waits
};

/**
 * @brief One step of the gear selection (pure function)
 *
 * N at once (and on E-Stop). From N into D or R at once, unless the car rolls the other way.
 * Between D and R (or against the rolling direction) only after standing still for switch_hold_s.
 */
inline GearState StepGear(const GearState& s, Gear request, float v, bool estop, float dt, const GearParams& p)
{
  if (estop || request == Gear::N) return GearState{Gear::N, 0.0f};
  if (request == s.gear) return GearState{s.gear, 0.0f};
  const bool rolling_against = v * GearDirection(request) < -p.stopped_speed_mps;
  if (s.gear == Gear::N && !rolling_against) return GearState{request, 0.0f};
  if (std::fabs(v) > p.stopped_speed_mps) return GearState{s.gear, 0.0f};
  const float stopped_for = s.stopped_for_s + std::max(dt, 0.0f);
  if (stopped_for >= p.switch_hold_s - 1e-6f) return GearState{request, 0.0f};
  return GearState{s.gear, stopped_for};
}

/**
 * @brief The drive with its direction: the magnitude (from the throttle) in the gear's direction,
 * and 0 while the requested gear is not engaged yet (N, or waiting to stand still).
 */
inline float GearedDriveAccel(float drive_mag, Gear gear, Gear request) {
  if (gear != request) return 0.0f;
  return drive_mag * GearDirection(gear);
}

} // namespace Model
