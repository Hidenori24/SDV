#pragma once
#include <algorithm>
#include <cmath>

namespace Model {

/**
 * @brief Vehicle Model Parameters
 *
 * Defaults are the values the VehicleDynamics SWC runs with (toy-scale placeholders).
 */
struct VehicleParams {
  float wheel_radius_m = 0.03f;    ///< 3 cm
  float wheelbase_m = 0.20f;       ///< 20 cm (kinematic bicycle model)
  float linear_drag = 0.15f;       ///< simple resistance coefficient (1/s)
  float max_speed_mps = 3.0f;      ///< speed cap
  float estop_decel_mps2 = 6.0f;   ///< extra forced deceleration while E-Stop
  float tire_friction_mu = 0.6f;   ///< tyre-road friction coefficient (limits lateral acceleration to mu * g)
  float gravity_mps2 = 9.81f;      ///< g
};

/**
 * @brief Vehicle state
 *
 * Sign convention: yaw / yaw_rate are positive counter-clockwise (a LEFT turn);
 * the vehicle faces +x at yaw = 0.
 */
struct VehicleState {
  float t = 0.0f;
  float x = 0.0f;           // m
  float y = 0.0f;           // m
  float yaw = 0.0f;         // rad
  float v = 0.0f;           // m/s
  float yaw_rate = 0.0f;    // rad/s
  float wheel_omega = 0.0f; // rad/s
};

inline float Resist(float v, const VehicleParams& p) {
  return p.linear_drag * v;
}

/**
 * @brief Longitudinal dynamics: speed, wheel speed and time (pure function)
 *
 * v is signed (ADR-0007): negative is backwards, clamped to [-max_speed, max_speed]. The brake and,
 * while estop is true, an extra forced deceleration act against the motion and stop at zero; they
 * never push the car the other way. Forward-only inputs take exactly the old path ([0, max_speed]).
 */
inline VehicleState StepLongitudinal(
    const VehicleState& s,
    float dt,
    float drive_accel_cmd,
    float brake_decel_cmd,
    bool estop,
    const VehicleParams& p)
{
  VehicleState out = s;

  const bool forward = out.v > 0.0f || (out.v == 0.0f && drive_accel_cmd >= 0.0f);
  if (forward) {
    float accel = drive_accel_cmd - brake_decel_cmd - Resist(out.v, p);
    if (estop) accel -= p.estop_decel_mps2;
    out.v = std::clamp(out.v + accel * dt, 0.0f, p.max_speed_mps);
  } else {
    float accel = drive_accel_cmd + brake_decel_cmd - Resist(out.v, p);
    if (estop) accel += p.estop_decel_mps2;
    out.v = std::clamp(out.v + accel * dt, -p.max_speed_mps, 0.0f);
  }

  float r = std::max(p.wheel_radius_m, 1e-4f);
  out.wheel_omega = out.v / r;

  out.t += dt;
  return out;
}

/**
 * @brief Lateral dynamics: kinematic bicycle model with a grip limit (pure function)
 *
 * yaw_rate = v / L * tan(steer); yaw and position are integrated with the (already updated) v.
 * A positive steer angle turns LEFT. A stationary vehicle neither turns nor moves.
 *
 * Grip limit: the lateral acceleration |v * yaw_rate| cannot exceed mu * g. The steering angle that
 * takes effect is therefore limited to atan(L * mu * g / v^2): the car understeers instead of turning
 * ever harder as it gets faster. Below the critical speed this has no effect.
 *
 * Only yaw_rate, yaw, x and y are written.
 */
inline VehicleState StepLateral(
    const VehicleState& s,
    float dt,
    float steer_angle_cmd,
    const VehicleParams& p)
{
  VehicleState out = s;

  const float L = std::max(p.wheelbase_m, 1e-3f);

  // Backwards, the same limit holds for |v|; yaw_rate has the sign of v (ADR-0007).
  float steer = steer_angle_cmd;
  if (out.v != 0.0f) {
    const float a_lat_max = std::max(p.tire_friction_mu * p.gravity_mps2, 1e-3f);
    const float limit = std::atan(L * a_lat_max / (out.v * out.v));
    steer = std::clamp(steer, -limit, limit);  // yields steer itself while it is within the limit
  }

  out.yaw_rate = (out.v / L) * std::tan(steer);
  out.yaw = out.yaw + out.yaw_rate * dt;

  out.x = out.x + out.v * std::cos(out.yaw) * dt;
  out.y = out.y + out.v * std::sin(out.yaw) * dt;
  return out;
}

/**
 * @brief One full vehicle step: longitudinal, then lateral (what the SWC calls every 10 ms)
 */
inline VehicleState StepVehicle(
    const VehicleState& s,
    float dt,
    float drive_accel_cmd,
    float brake_decel_cmd,
    float steer_angle_cmd,
    bool estop,
    const VehicleParams& p)
{
  return StepLateral(StepLongitudinal(s, dt, drive_accel_cmd, brake_decel_cmd, estop, p), dt, steer_angle_cmd, p);
}

} // namespace Model
