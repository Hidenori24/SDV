//! What a logical image may do to the command of its ECU (`fota::image`).

use sdv_core::fota::image::LogicalImage;

fn image(json: &str) -> Option<LogicalImage> {
    LogicalImage::from_payload(json.as_bytes())
}

#[test]
fn the_factory_image_leaves_the_command_alone() {
    let factory = LogicalImage::default();
    for command in [-0.6, -0.01, 0.0, 0.01, 0.6] {
        assert_eq!(factory.shape(command), command);
    }
}

#[test]
fn a_dead_zone_ignores_small_commands_and_starts_from_zero_at_its_edge() {
    let image = image(r#"{"dead_zone":0.05}"#).unwrap();
    for (command, expected) in [
        (0.0, 0.0),
        (0.05, 0.0),
        (-0.05, 0.0),
        (0.15, 0.1),
        (-0.15, -0.1),
    ] {
        assert!((image.shape(command) - expected).abs() < 1e-6, "{command}");
    }
}

#[test]
fn an_image_can_only_reduce_a_command() {
    // The limits of the SWC (mechanical, tyre grip) come before the image, so it must not undo them.
    let image = image(r#"{"dead_zone":0.05,"output_limit":0.2}"#).unwrap();
    assert!((image.shape(0.6) - 0.2).abs() < 1e-6);
    for i in -60..=60 {
        let command = i as f32 / 100.0;
        assert!(image.shape(command).abs() <= command.abs());
    }
    for bad in ["-0.1", "1e99", "\"x\""] {
        assert_eq!(
            image_with("dead_zone", bad),
            None,
            "dead_zone {bad} is not an image"
        );
    }
}

fn image_with(key: &str, value: &str) -> Option<LogicalImage> {
    image(&format!(r#"{{"{key}":{value}}}"#))
}
