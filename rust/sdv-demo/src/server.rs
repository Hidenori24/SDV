//! The update server's decisions, kept apart from its sockets so they can be tested.

use std::time::{Duration, Instant};

/// What the screen may ask for. Nothing else reaches the signer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variant {
    V1_0,
    V1_1,
    Broken,
    /// v1.1, signed, then one byte changed: the car must refuse it.
    Tampered,
}

impl Variant {
    pub fn parse(text: &str) -> Option<Variant> {
        match text {
            "1.0" => Some(Variant::V1_0),
            "1.1" => Some(Variant::V1_1),
            "broken" => Some(Variant::Broken),
            "tampered" => Some(Variant::Tampered),
            _ => None,
        }
    }

    /// File in the server's `images_dir`, built on the Pi with `SDV_DEMO_VARIANT`.
    pub fn image_name(self) -> &'static str {
        match self {
            Variant::V1_0 => "sdv-picarx-1.0",
            Variant::V1_1 | Variant::Tampered => "sdv-picarx-1.1",
            Variant::Broken => "sdv-picarx-broken",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Variant::V1_0 => "v1.0（ゆっくり点滅・振り 1 回）",
            Variant::V1_1 => "v1.1（速い点滅・振り 2 回）",
            Variant::Broken => "壊れた版（health に合格しない）",
            Variant::Tampered => "改ざんした更新（署名のあとに 1 バイト変更）",
        }
    }
}

/// FOTA versions only go up (the car refuses a downgrade), so every install gets `1.<n>.0` with
/// `n` above both the car's active version and anything issued before.
#[derive(Default)]
pub struct VersionCounter {
    last_issued: u32,
}

impl VersionCounter {
    pub fn next(&mut self, car_active: Option<&str>) -> String {
        let active_minor = car_active
            .and_then(|version| version.split('.').nth(1))
            .and_then(|minor| minor.parse::<u32>().ok())
            .unwrap_or(0);
        self.last_issued = self.last_issued.max(active_minor) + 1;
        format!("1.{}.0", self.last_issued)
    }
}

/// One update at a time. A car that never answers releases the gate after `timeout`.
pub struct UpdateGate {
    timeout: Duration,
    started: Option<Instant>,
}

impl UpdateGate {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            started: None,
        }
    }

    pub fn try_begin(&mut self, now: Instant) -> bool {
        match self.started {
            Some(at) if now.duration_since(at) < self.timeout => false,
            _ => {
                self.started = Some(now);
                true
            }
        }
    }

    pub fn finish(&mut self) {
        self.started = None;
    }

    pub fn busy(&self, now: Instant) -> bool {
        self.started
            .is_some_and(|at| now.duration_since(at) < self.timeout)
    }
}

/// The Config the screen's number becomes (ADR-0003, schema 1). Checked with the car's own rules.
pub fn config_for_steer(max_steer_angle_rad: f32) -> Result<String, String> {
    if !max_steer_angle_rad.is_finite() {
        return Err("数字ではありません".into());
    }
    let json = serde_json::json!({
        "schema": 1,
        "steering": {"max_steer_angle_rad": max_steer_angle_rad},
    })
    .to_string();
    match sdv_core::config::parse(&json) {
        Ok(_) => Ok(json),
        Err(errors) => Err(errors
            .iter()
            .map(|e| format!("{}: {}", e.path, e.reason))
            .collect::<Vec<_>>()
            .join("; ")),
    }
}

/// The signed message for a drive power limit (`SetDrivePower`). The car checks the value against
/// its own ceiling; here only that it is a number in (0, 1].
pub fn drive_power_limits(max_forward_power: f64) -> Result<String, String> {
    if !max_forward_power.is_finite() || max_forward_power <= 0.0 || max_forward_power > 1.0 {
        return Err(format!(
            "出力の上限は 0 より大きく 1 以下です（{max_forward_power}）"
        ));
    }
    Ok(serde_json::json!({"max_forward_power": max_forward_power}).to_string())
}

/// The signed message for a calibration (`SetCalibration`): exactly the fields of
/// [`crate::agent::CALIBRATION_FIELDS`], numbers or booleans as the car expects. The car checks
/// the ranges the way the vehicle host does; here only the shape, so the screen hears early.
pub fn calibration_payload(op: &serde_json::Value) -> Result<String, String> {
    let mut out = serde_json::Map::new();
    for (section, field) in crate::agent::CALIBRATION_FIELDS {
        let value = &op[field];
        let ok = if section == "motor" {
            value.is_boolean()
        } else {
            value.as_f64().is_some_and(f64::is_finite)
        };
        if !ok {
            return Err(format!("{field} がありません、または型が違います"));
        }
        out.insert(field.into(), value.clone());
    }
    let direction = op["steering_direction"].as_f64().unwrap_or(0.0);
    if direction != 1.0 && direction != -1.0 {
        return Err(format!("ステアの向きは 1 か -1 です（{direction}）"));
    }
    Ok(serde_json::Value::Object(out).to_string())
}

/// Change the last byte (inside the signed image), so the signature no longer matches.
pub fn tamper(package: &[u8]) -> Vec<u8> {
    let mut out = package.to_vec();
    if let Some(last) = out.last_mut() {
        *last ^= 0x01;
    }
    out
}

/// Drive commands to the car at most once per `interval`, whatever the screen sends.
pub struct DriveLimiter {
    interval: Duration,
    last: Option<Instant>,
}

impl DriveLimiter {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: None,
        }
    }

    pub fn allow(&mut self, now: Instant) -> bool {
        match self.last {
            Some(at) if now.duration_since(at) < self.interval => false,
            _ => {
                self.last = Some(now);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn calibration_payload_keeps_only_the_calibration_fields() {
        let op = serde_json::json!({
            "op": "calibration",
            "steering_center_degrees": -3.0,
            "max_steering_servo_degrees": 25.0,
            "steering_direction": 1.0,
            "left_forward_high": false,
            "right_forward_high": true,
            "maximum_duty": 1.0,
        });
        let payload: serde_json::Value =
            serde_json::from_str(&calibration_payload(&op).unwrap()).unwrap();
        assert_eq!(payload.as_object().unwrap().len(), 5);
        assert_eq!(payload["steering_center_degrees"], -3.0);
        assert_eq!(payload["right_forward_high"], true);

        let mut bad = op.clone();
        bad["left_forward_high"] = serde_json::json!(1);
        assert!(calibration_payload(&bad).is_err());
        let mut bad = op.clone();
        bad["steering_direction"] = serde_json::json!(0.5);
        assert!(calibration_payload(&bad).is_err());
        let mut bad = op;
        bad.as_object_mut()
            .unwrap()
            .remove("max_steering_servo_degrees");
        assert!(calibration_payload(&bad).is_err());
    }

    #[test]
    fn drive_power_limits_are_a_number_in_zero_to_one() {
        assert_eq!(
            drive_power_limits(0.45).unwrap(),
            r#"{"max_forward_power":0.45}"#
        );
        assert!(drive_power_limits(1.0).is_ok());
        for bad in [0.0, -0.2, 1.01, f64::NAN, f64::INFINITY] {
            assert!(drive_power_limits(bad).is_err(), "{bad}");
        }
    }
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn next_version_increases_from_car_status() {
        let mut versions = VersionCounter::default();
        assert_eq!(versions.next(Some("1.4.0")), "1.5.0");
        assert_eq!(
            versions.next(Some("1.4.0")),
            "1.6.0",
            "never reuse an issued version"
        );
        assert_eq!(versions.next(Some("1.9.0")), "1.10.0");
        assert_eq!(versions.next(None), "1.11.0");
        assert_eq!(VersionCounter::default().next(Some("unknown")), "1.1.0");
    }

    #[test]
    fn only_one_update_at_a_time() {
        let t0 = Instant::now();
        let mut gate = UpdateGate::new(Duration::from_secs(60));
        assert!(gate.try_begin(t0));
        assert!(!gate.try_begin(t0 + Duration::from_secs(1)));
        gate.finish();
        assert!(gate.try_begin(t0 + Duration::from_secs(2)));
        assert!(
            gate.try_begin(t0 + Duration::from_secs(63)),
            "a lost car must not block forever"
        );
    }

    #[test]
    fn config_out_of_range_is_rejected() {
        assert!(config_for_steer(5.0).is_err());
        assert!(config_for_steer(f32::NAN).is_err());
        let json = config_for_steer(0.3).unwrap();
        let config = sdv_core::config::parse(&json).unwrap();
        assert_eq!(config.steering_params().max_steer_angle_rad, 0.3);
    }

    #[test]
    fn tampered_package_differs_after_signing() {
        let original = vec![1u8, 2, 3, 4];
        let tampered = tamper(&original);
        assert_eq!(tampered.len(), original.len());
        assert_ne!(tampered, original);
        assert_eq!(&tampered[..3], &original[..3], "only the last byte changes");
    }

    #[test]
    fn drive_rate_limit_drops_excess() {
        let t0 = Instant::now();
        let mut limiter = DriveLimiter::new(Duration::from_millis(20));
        let sent = (0..100)
            .filter(|i| limiter.allow(t0 + Duration::from_millis(*i * 10)))
            .count();
        assert_eq!(sent, 50);
    }

    #[test]
    fn variants_map_to_image_files() {
        assert_eq!(
            Variant::parse("1.0").map(Variant::image_name),
            Some("sdv-picarx-1.0")
        );
        assert_eq!(
            Variant::parse("tampered").map(Variant::image_name),
            Some("sdv-picarx-1.1")
        );
        assert_eq!(Variant::parse("../etc/passwd"), None);
    }
}
