//! Conversions between `nadir-core` domain types and `nadir-protocol` v1 wire DTOs.

use nadir_core::{
    AxisLock as CoreAxisLock, Error as CoreError, ExposureSettings as CoreExposure,
    FocusSettings as CoreFocus, GimbalTelemetry as CoreTelemetry, ImageSettings as CoreImage,
    LinkedCameraPose as CoreLinkedPose, PowerState as CorePowerState,
    RecallReport as CoreRecallReport, ScreenSettings as CoreScreen, Shot as CoreShot,
    WhiteBalanceSettings as CoreWhiteBalance,
};
use nadir_protocol::{
    AntiFlickerMode, AxisLock, ErrorCode, ExposureSettings, FocusSettings, GimbalTelemetry,
    ImageSettings, LinkedCameraPose, PictureSettings, PowerState, RecallSummary, Shot,
    WhiteBalanceSettings,
};

pub fn axis_lock_from_wire(v: AxisLock) -> CoreAxisLock {
    match v {
        AxisLock::Free => CoreAxisLock::Free,
        AxisLock::PanOnly => CoreAxisLock::PanOnly,
        AxisLock::TiltOnly => CoreAxisLock::TiltOnly,
    }
}

pub fn power_state_to_wire(v: CorePowerState) -> PowerState {
    match v {
        CorePowerState::Awake => PowerState::Awake,
        CorePowerState::Hibernating => PowerState::Hibernating,
        CorePowerState::Unreachable => PowerState::Unreachable,
    }
}

pub fn exposure_to_wire(v: &CoreExposure) -> ExposureSettings {
    ExposureSettings {
        auto: v.auto,
        mode: v.mode,
        compensate: v.compensate,
        iso_min: v.iso_min,
        iso_max: v.iso_max,
        shutter_max: v.shutter_max,
        shutter_value: v.shutter_value,
        iso: v.iso,
    }
}

pub fn exposure_from_wire(v: &ExposureSettings) -> CoreExposure {
    CoreExposure {
        auto: v.auto,
        mode: v.mode,
        compensate: v.compensate,
        iso_min: v.iso_min,
        iso_max: v.iso_max,
        shutter_max: v.shutter_max,
        shutter_value: v.shutter_value,
        iso: v.iso,
    }
}

pub fn white_balance_to_wire(v: &CoreWhiteBalance) -> WhiteBalanceSettings {
    WhiteBalanceSettings {
        mode: v.mode,
        color: v.color,
    }
}

pub fn white_balance_from_wire(v: &WhiteBalanceSettings) -> CoreWhiteBalance {
    CoreWhiteBalance {
        mode: v.mode,
        color: v.color,
    }
}

pub fn focus_to_wire(v: &CoreFocus) -> FocusSettings {
    FocusSettings {
        focus_mode: v.focus_mode.clone(),
        auto_focus_mode: v.auto_focus_mode.clone(),
        focus_position: v.focus_position,
    }
}

pub fn focus_from_wire(v: &FocusSettings) -> CoreFocus {
    CoreFocus {
        focus_mode: v.focus_mode.clone(),
        auto_focus_mode: v.auto_focus_mode.clone(),
        focus_position: v.focus_position,
    }
}

pub fn picture_to_wire(v: &CoreScreen) -> PictureSettings {
    PictureSettings {
        mode: v.mode.min(100),
        luma: v.luma.min(100),
        contrast: v.contrast.min(100),
        saturation: v.saturation.min(100),
        sharpness: v.sharpness.min(100),
        tone: v.tone.min(100),
    }
}

pub fn picture_from_wire(v: &PictureSettings) -> CoreScreen {
    CoreScreen {
        mode: v.mode,
        luma: v.luma,
        contrast: v.contrast,
        saturation: v.saturation,
        sharpness: v.sharpness,
        tone: v.tone,
    }
}

/// Map firmware integer anti-flicker code (`0` = off, `1` = 50 Hz, `2` = 60 Hz) to wire enum.
/// Unknown firmware codes return `None` rather than fabricating `"off"`.
pub fn anti_flicker_from_firmware(code: i32) -> Option<AntiFlickerMode> {
    match code {
        0 => Some(AntiFlickerMode::Off),
        1 => Some(AntiFlickerMode::Hz50),
        2 => Some(AntiFlickerMode::Hz60),
        _ => None,
    }
}

/// Map wire [`AntiFlickerMode`] to the Tail 2 REST mode string (`"off"`, `"50hz"`, `"60hz"`).
pub fn anti_flicker_to_firmware_str(mode: AntiFlickerMode) -> &'static str {
    match mode {
        AntiFlickerMode::Off => "off",
        AntiFlickerMode::Hz50 => "50hz",
        AntiFlickerMode::Hz60 => "60hz",
    }
}

pub fn image_to_wire(v: &CoreImage) -> ImageSettings {
    ImageSettings {
        exposure: exposure_to_wire(&v.exposure),
        balance: white_balance_to_wire(&v.balance),
        focus: focus_to_wire(&v.focus),
        picture: v.screen.as_ref().map(picture_to_wire),
        mirror: v.mirror,
        anti_flicker: v.anti_flicker.and_then(anti_flicker_from_firmware),
        hdr: v.hdr,
        night_mode: v.night_mode,
    }
}

pub fn linked_pose_to_wire(v: &CoreLinkedPose) -> LinkedCameraPose {
    LinkedCameraPose {
        camera_id: v.camera_id,
        pan_deg: v.pan_deg,
        tilt_deg: v.tilt_deg,
        zoom: v.zoom,
        roll_bias: v.roll_bias,
        roll_joint_deg: v.roll_joint_deg,
        roll_encoder_trim: v.roll_encoder_trim,
        exposure: v.exposure.as_ref().map(exposure_to_wire),
        white_balance: v.white_balance.as_ref().map(white_balance_to_wire),
        focus: v.focus.as_ref().map(focus_to_wire),
    }
}

pub fn shot_to_wire(v: &CoreShot) -> Shot {
    Shot {
        id: v.id,
        name: v.name.clone(),
        camera_id: v.camera_id,
        pan_deg: v.pan_deg,
        tilt_deg: v.tilt_deg,
        zoom: v.zoom,
        roll_bias: v.roll_bias,
        roll_joint_deg: v.roll_joint_deg,
        roll_encoder_trim: v.roll_encoder_trim,
        exposure: v.exposure.as_ref().map(exposure_to_wire),
        white_balance: v.white_balance.as_ref().map(white_balance_to_wire),
        focus: v.focus.as_ref().map(focus_to_wire),
        linked_poses: v.linked_poses.iter().map(linked_pose_to_wire).collect(),
    }
}

pub fn telemetry_to_wire(v: &CoreTelemetry) -> GimbalTelemetry {
    GimbalTelemetry {
        x_euler_deg: v.x_euler_deg,
        y_euler_deg: v.y_euler_deg,
        z_euler_deg: v.z_euler_deg,
        x_joint_deg: v.x_joint_deg,
        y_joint_deg: v.y_joint_deg,
        z_joint_deg: v.z_joint_deg,
        x_velo: v.x_velo,
        y_velo: v.y_velo,
        z_velo: v.z_velo,
        near_gravity_singularity: v.near_gravity_singularity(),
        warn_flag: v.warn_flag,
        error_flag: v.error_flag,
        power_status: v.power_status.clone(),
        attitude: v.attitude.clone(),
    }
}

pub fn recall_report_to_wire(v: &CoreRecallReport) -> RecallSummary {
    RecallSummary {
        elapsed_ms: u64::try_from(v.elapsed.as_millis()).unwrap_or(u64::MAX),
        arced: v.arced,
        pan_deg: v.pan_deg,
        tilt_deg: v.tilt_deg,
        zoom: v.zoom,
        roll_bias: v.roll_bias,
        roll_joint_deg: v.roll_joint_deg,
        roll_trim_steps: v.roll_trim_steps,
    }
}

pub fn core_error_to_code(err: &CoreError) -> ErrorCode {
    match err {
        CoreError::InvalidParameter(_) => ErrorCode::InvalidParameter,
        CoreError::ShotNotFound(_) => ErrorCode::ShotNotFound,
        CoreError::CameraHibernating => ErrorCode::CameraHibernating,
        CoreError::Timeout(_) => ErrorCode::Timeout,
        CoreError::Http { .. }
        | CoreError::HttpStatus { .. }
        | CoreError::ViscaReply { .. }
        | CoreError::InvalidViscaFrame(_)
        | CoreError::WebSocket(_)
        | CoreError::VerificationFailed { .. } => ErrorCode::CameraError,
        CoreError::Io { .. }
        | CoreError::Json { .. }
        | CoreError::ConfigToml { .. }
        | CoreError::MissingAppDirs => ErrorCode::Internal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use uuid::Uuid;

    #[test]
    fn roundtrips_shot_and_image_conversions() {
        let shot = CoreShot {
            id: Uuid::new_v4(),
            name: "Desk".to_owned(),
            camera_id: None,
            pan_deg: 2.25,
            tilt_deg: -78.0,
            zoom: 2.4,
            roll_bias: -1.5,
            roll_joint_deg: Some(-2.0),
            roll_encoder_trim: Some(false),
            exposure: Some(CoreExposure {
                auto: true,
                mode: 0,
                compensate: -0.3,
                iso_min: Some(100),
                iso_max: Some(3200),
                shutter_max: Some(30),
                shutter_value: None,
                iso: None,
            }),
            white_balance: Some(CoreWhiteBalance {
                mode: 1,
                color: 5000,
            }),
            focus: Some(CoreFocus {
                focus_mode: "mf".to_owned(),
                auto_focus_mode: "global".to_owned(),
                focus_position: 75,
            }),
            linked_poses: Vec::new(),
        };
        let wire = shot_to_wire(&shot);
        assert!(wire.validate().is_ok());
        assert_eq!(wire.id, shot.id);
        assert_eq!(wire.tilt_deg, -78.0);
        assert_eq!(wire.roll_encoder_trim, Some(false));

        assert_eq!(anti_flicker_from_firmware(0), Some(AntiFlickerMode::Off));
        assert_eq!(anti_flicker_from_firmware(1), Some(AntiFlickerMode::Hz50));
        assert_eq!(anti_flicker_from_firmware(2), Some(AntiFlickerMode::Hz60));
        assert_eq!(anti_flicker_from_firmware(99), None);

        let report = CoreRecallReport {
            elapsed: Duration::from_millis(1234),
            arced: true,
            pan_deg: 0.0,
            tilt_deg: -78.0,
            zoom: 2.4,
            roll_bias: -1.5,
            roll_joint_deg: Some(-2.1),
            roll_trim_steps: 2,
        };
        let summary = recall_report_to_wire(&report);
        assert_eq!(summary.elapsed_ms, 1234);
        assert!(summary.arced);
        assert_eq!(summary.roll_trim_steps, 2);
    }
}
