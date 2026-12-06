//! Async HTTP client for OBSBOT Tail 2 `/camera/sdk/*` and `/camera/test/status`.
//!
//! Hardware safety: this client intentionally omits destructive and
//! mode-changing endpoints (factory reset, firmware upload, SD format, network
//! reconfiguration, USB mode changes). `power_off` / `power_on` (Ethernet
//! hibernate/wake) should only be invoked when explicitly requested by the user.

use std::net::IpAddr;
use std::time::Duration;

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result};

/// Minimum and maximum roll trim accepted by Tail 2 firmware (`[-10.0, 10.0]`).
pub const ROLL_BIAS_MIN: f64 = -10.0;
/// Maximum roll trim accepted by Tail 2 firmware.
pub const ROLL_BIAS_MAX: f64 = 10.0;

/// Minimum zoom ratio supported by Tail 2.
pub const ZOOM_MIN: f64 = 1.0;
/// Maximum zoom ratio supported by Tail 2.
pub const ZOOM_MAX: f64 = 12.0;

/// Maximum speed accepted by `PUT /camera/sdk/ptz/zoom` (`0..=10`).
pub const HTTP_ZOOM_MAX_SPEED: u8 = 10;

/// Default timeout for general camera HTTP requests.
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// Shorter timeout for jog / stop control packets so stop retries happen quickly.
const CONTROL_HTTP_TIMEOUT: Duration = Duration::from_secs(2);

/// Format an `IpAddr` for use inside an HTTP or WebSocket URL authority (bracketing IPv6).
pub fn format_url_host(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

/// Basic device identity returned by `GET /camera/sdk/device_info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// Advertised camera name.
    pub device_name: String,
    /// Wired Ethernet IPv4 address string.
    #[serde(default)]
    pub wired_ip: String,
    /// Wireless IPv4 address string.
    #[serde(default)]
    pub wireless_ip: String,
    /// Camera MAC address.
    #[serde(default)]
    pub mac: String,
}

/// A camera-stored preset entry returned by `GET /camera/sdk/ptz/preset`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CameraPreset {
    /// Hardware slot index (`0..=2`).
    pub id: u8,
    /// Saved pitch angle in degrees.
    pub pitch: f64,
    /// Saved yaw angle in degrees.
    pub yaw: f64,
    /// Coupled mechanical roll joint angle reported by the camera.
    pub roll: f64,
    /// Saved zoom ratio.
    pub ratio: f64,
    /// Base64-encoded preset name as stored by firmware.
    pub name: String,
}

impl CameraPreset {
    /// Decode the base64 preset name as UTF-8, falling back to the raw string.
    pub fn decoded_name(&self) -> String {
        base64::engine::general_purpose::STANDARD
            .decode(&self.name)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_else(|| self.name.clone())
    }
}

/// Exposure settings mirroring `/camera/sdk/image` (`exposure` object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExposureSettings {
    /// Whether auto-exposure is enabled.
    pub auto: bool,
    /// Exposure mode index.
    #[serde(default)]
    pub mode: i32,
    /// Exposure compensation EV.
    #[serde(default)]
    pub compensate: f64,
    /// Auto-exposure ISO floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso_min: Option<u32>,
    /// Auto-exposure ISO ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso_max: Option<u32>,
    /// Auto-exposure slowest shutter index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutter_max: Option<u32>,
    /// Manual shutter index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutter_value: Option<u32>,
    /// Manual ISO value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso: Option<u32>,
}

/// White balance settings mirroring `/camera/sdk/image` (`balance` object).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhiteBalanceSettings {
    /// White balance mode (`0` = auto, manual kelvin mode otherwise).
    pub mode: i32,
    /// Color temperature in Kelvin (`2000..=10000`).
    pub color: u32,
}

/// Focus settings mirroring `/camera/sdk/image` (`focus` object).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusSettings {
    /// Focus mode string (e.g. `"afs"`, `"afc"`, `"mf"`).
    pub focus_mode: String,
    /// Auto-focus region mode (e.g. `"global"`, `"face"`).
    #[serde(default)]
    pub auto_focus_mode: String,
    /// Manual focus position (`1..=100`).
    #[serde(default)]
    pub focus_position: u32,
}

/// Picture / color tuning settings mirroring `/camera/sdk/image` (`screen` object).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenSettings {
    /// Image style mode index (`0` = standard).
    #[serde(default)]
    pub mode: u32,
    /// Brightness (`luma`, `0..=100`).
    #[serde(default)]
    pub luma: u32,
    /// Contrast (`0..=100`).
    #[serde(default)]
    pub contrast: u32,
    /// Saturation (`0..=100`).
    #[serde(default)]
    pub saturation: u32,
    /// Sharpness (`0..=100`).
    #[serde(default)]
    pub sharpness: u32,
    /// Hue (`tone`, `0..=100`).
    #[serde(default)]
    pub tone: u32,
}

/// Full image configuration snapshot returned by `GET /camera/sdk/image`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageSettings {
    /// Exposure parameters.
    pub exposure: ExposureSettings,
    /// White balance parameters.
    pub balance: WhiteBalanceSettings,
    /// Focus parameters.
    pub focus: FocusSettings,
    /// Picture and color tuning parameters (`screen`), when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<ScreenSettings>,
    /// Horizontal mirror state, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<bool>,
    /// Anti-flicker mode integer, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anti_flicker: Option<i32>,
    /// HDR enabled flag, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdr: Option<bool>,
    /// Night mode enabled flag, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub night_mode: Option<bool>,
}

/// Live gimbal IMU and motor-encoder telemetry from `GET /camera/test/status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GimbalTelemetry {
    /// World roll angle relative to gravity in degrees (`x_euler_angle`).
    pub x_euler_deg: f64,
    /// World pitch angle relative to gravity in degrees (`y_euler_angle`).
    pub y_euler_deg: f64,
    /// World yaw angle in degrees (`z_euler_angle`).
    pub z_euler_deg: f64,
    /// Physical roll motor encoder angle in degrees (`x_joint_angle`).
    pub x_joint_deg: f64,
    /// Physical pitch motor encoder angle in degrees (`y_joint_angle`).
    pub y_joint_deg: f64,
    /// Physical yaw motor encoder angle in degrees (`z_joint_angle`).
    pub z_joint_deg: f64,
    /// Roll angular velocity in deg/s (`x_velo`).
    pub x_velo: f64,
    /// Pitch angular velocity in deg/s (`y_velo`).
    pub y_velo: f64,
    /// Yaw angular velocity in deg/s (`z_velo`).
    pub z_velo: f64,
    /// Firmware gimbal warning flag (`0` = clear).
    pub warn_flag: i64,
    /// Firmware gimbal error flag (`0` = clear).
    pub error_flag: i64,
    /// Power state string (e.g. `"REMO_CAMERA_POWER_STATUS_READY"`).
    pub power_status: String,
    /// Mounting attitude string (e.g. `"REMO_BASE_HOOKS"`).
    pub attitude: String,
}

impl GimbalTelemetry {
    /// Returns `true` when all three gimbal axis velocities are within `threshold_dps`.
    pub fn is_still(&self, threshold_dps: f64) -> bool {
        self.x_velo.abs() <= threshold_dps
            && self.y_velo.abs() <= threshold_dps
            && self.z_velo.abs() <= threshold_dps
    }

    /// Returns `true` when the lens is pointing dangerously close to the `-90°` gravity pole.
    pub fn near_gravity_singularity(&self) -> bool {
        self.y_euler_deg.abs() >= 82.5
    }
}

/// High-level reachability and power state of the Tail 2 over Ethernet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerState {
    /// Camera daemon is awake and serving SDK endpoints.
    Awake,
    /// Camera is in Ethernet soft-hibernate (SDK returns `405`).
    Hibernating,
    /// Camera is unreachable over the network.
    Unreachable,
}

/// Async HTTP client for an OBSBOT Tail 2 camera.
#[derive(Debug, Clone)]
pub struct HttpClient {
    base_url: String,
    client: reqwest::Client,
    control_client: reqwest::Client,
}

impl HttpClient {
    /// Create a new HTTP client targeting `ip` on port 80.
    pub fn new(ip: IpAddr) -> Result<Self> {
        Self::with_base_url(format!("http://{}", format_url_host(ip)))
    }

    /// Create a new HTTP client targeting an explicit base URL (useful for tests).
    pub fn with_base_url(base_url: impl Into<String>) -> Result<Self> {
        // Bypass environment HTTP proxies so LAN camera control and emergency stops are never intercepted.
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .build()
            .map_err(|source| Error::Http {
                endpoint: "client init".to_owned(),
                source,
            })?;
        let control_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(CONTROL_HTTP_TIMEOUT)
            .build()
            .map_err(|source| Error::Http {
                endpoint: "control client init".to_owned(),
                source,
            })?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            client,
            control_client,
        })
    }

    /// Base URL configured on this client.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let resp = self
            .client
            .get(self.url(path))
            .send()
            .await
            .map_err(|source| Error::Http {
                endpoint: format!("GET {path}"),
                source,
            })?;
        let status = resp.status();
        if status.as_u16() == 405 {
            return Err(Error::CameraHibernating);
        }
        let body = resp.text().await.map_err(|source| Error::Http {
            endpoint: format!("GET {path}"),
            source,
        })?;
        if !status.is_success() {
            return Err(Error::HttpStatus {
                endpoint: format!("GET {path}"),
                status: status.as_u16(),
                body: truncate(&body, 256),
            });
        }
        serde_json::from_str(&body).map_err(|source| Error::Json {
            context: format!("parsing GET {path}"),
            source,
        })
    }

    async fn put_json(&self, path: &str, payload: &impl Serialize) -> Result<String> {
        let resp = self
            .client
            .put(self.url(path))
            .json(payload)
            .send()
            .await
            .map_err(|source| Error::Http {
                endpoint: format!("PUT {path}"),
                source,
            })?;
        let status = resp.status();
        if status.as_u16() == 405 {
            return Err(Error::CameraHibernating);
        }
        let body = resp.text().await.map_err(|source| Error::Http {
            endpoint: format!("PUT {path}"),
            source,
        })?;
        if !status.is_success() {
            return Err(Error::HttpStatus {
                endpoint: format!("PUT {path}"),
                status: status.as_u16(),
                body: truncate(&body, 256),
            });
        }
        Ok(body)
    }

    async fn post_json_with(
        &self,
        client: &reqwest::Client,
        path: &str,
        payload: &impl Serialize,
    ) -> Result<String> {
        let resp = client
            .post(self.url(path))
            .json(payload)
            .send()
            .await
            .map_err(|source| Error::Http {
                endpoint: format!("POST {path}"),
                source,
            })?;
        let status = resp.status();
        if status.as_u16() == 405 {
            return Err(Error::CameraHibernating);
        }
        let body = resp.text().await.map_err(|source| Error::Http {
            endpoint: format!("POST {path}"),
            source,
        })?;
        if !status.is_success() {
            return Err(Error::HttpStatus {
                endpoint: format!("POST {path}"),
                status: status.as_u16(),
                body: truncate(&body, 256),
            });
        }
        Ok(body)
    }

    async fn post_empty(&self, path: &str) -> Result<String> {
        // Tail 2's embedded lighttpd returns HTTP 411 Length Required if POST omits Content-Length.
        let resp = self
            .client
            .post(self.url(path))
            .header(reqwest::header::CONTENT_LENGTH, 0)
            .body(Vec::new())
            .send()
            .await
            .map_err(|source| Error::Http {
                endpoint: format!("POST {path}"),
                source,
            })?;
        let status = resp.status();
        let body = resp.text().await.map_err(|source| Error::Http {
            endpoint: format!("POST {path}"),
            source,
        })?;
        if !status.is_success() {
            return Err(Error::HttpStatus {
                endpoint: format!("POST {path}"),
                status: status.as_u16(),
                body: truncate(&body, 256),
            });
        }
        Ok(body)
    }

    /// Fetch device identity (`GET /camera/sdk/device_info`).
    pub async fn device_info(&self) -> Result<DeviceInfo> {
        self.get_json("/camera/sdk/device_info").await
    }

    /// Fetch firmware and general settings info (`GET /camera/sdk/setting_info`).
    pub async fn setting_info(&self) -> Result<Value> {
        self.get_json("/camera/sdk/setting_info").await
    }

    /// Fetch supported parameter ranges (`GET /camera/sdk/range`).
    pub async fn ranges(&self) -> Result<Value> {
        self.get_json("/camera/sdk/range").await
    }

    /// Read the current global roll trim angle in degrees (`GET /camera/sdk/ptz/rollbias`).
    pub async fn get_roll_bias(&self) -> Result<f64> {
        let json: Value = self.get_json("/camera/sdk/ptz/rollbias").await?;
        json.get("angle")
            .and_then(Value::as_f64)
            .ok_or_else(|| Error::InvalidParameter("missing angle in rollbias response".to_owned()))
    }

    /// Set the global roll trim angle, clamped to `[-10.0, 10.0]` and rounded to `0.1°`.
    ///
    /// Rejects non-finite (`NaN`/`Infinity`) values before hitting the wire.
    pub async fn set_roll_bias(&self, angle: f64) -> Result<f64> {
        let clamped = clamp_roll_bias(angle)?;
        self.put_json("/camera/sdk/ptz/rollbias", &json!({ "angle": clamped }))
            .await?;
        Ok(clamped)
    }

    /// Read the current zoom ratio (`GET /camera/sdk/ptz/zoom`).
    pub async fn get_zoom(&self) -> Result<f64> {
        let json: Value = self.get_json("/camera/sdk/ptz/zoom").await?;
        json.get("ratio")
            .and_then(Value::as_f64)
            .ok_or_else(|| Error::InvalidParameter("missing ratio in zoom response".to_owned()))
    }

    /// Set zoom ratio over HTTP (`PUT /camera/sdk/ptz/zoom`) with speed `0..=10`.
    ///
    /// Rejects non-finite ratios. Sending a VISCA pan/tilt command *after* this call cancels zoom.
    pub async fn set_zoom(&self, ratio: f64, speed: u8) -> Result<f64> {
        let ratio = clamp_zoom(ratio)?;
        let speed = speed.min(HTTP_ZOOM_MAX_SPEED);
        self.put_json(
            "/camera/sdk/ptz/zoom",
            &json!({ "ratio": ratio, "speed": speed }),
        )
        .await?;
        Ok(ratio)
    }

    /// Send a continuous gimbal velocity command (`POST /camera/sdk/ptz/gimbalcontrol`).
    ///
    /// Restricted to crate internals so external callers always go through [`crate::motion::JogSession`]
    /// and its guaranteed-stop cleanup.
    pub(crate) async fn gimbal_control(&self, pitch: i32, roll: i32, yaw: i32) -> Result<()> {
        let pitch = pitch.clamp(-100, 100);
        let roll = roll.clamp(-100, 100);
        let yaw = yaw.clamp(-100, 100);
        let stop = pitch == 0 && roll == 0 && yaw == 0;
        self.post_json_with(
            &self.control_client,
            "/camera/sdk/ptz/gimbalcontrol",
            &json!({
                "pitch": pitch,
                "roll": roll,
                "yaw": yaw,
                "stop": stop,
            }),
        )
        .await?;
        Ok(())
    }

    /// Immediately stop all continuous gimbal motion (`POST /camera/sdk/ptz/gimbalcontrol`).
    pub async fn gimbal_stop(&self) -> Result<()> {
        self.gimbal_control(0, 0, 0).await
    }

    /// Read camera hardware preset slots (`GET /camera/sdk/ptz/preset`).
    pub async fn get_presets(&self) -> Result<Vec<CameraPreset>> {
        #[derive(Deserialize)]
        struct PresetListResponse {
            #[serde(rename = "presetList", default)]
            preset_list: Vec<CameraPreset>,
        }
        let resp: PresetListResponse = self.get_json("/camera/sdk/ptz/preset").await?;
        Ok(resp.preset_list)
    }

    /// Save the camera's current pose into hardware preset slot `id` (`0..=2`).
    pub async fn set_preset(&self, id: u8, name: &str) -> Result<()> {
        validate_preset_slot(id)?;
        let encoded_name = base64::engine::general_purpose::STANDARD.encode(name.as_bytes());
        self.put_json(
            "/camera/sdk/ptz/preset",
            &json!({
                "operation": "set",
                "id": id,
                "name": encoded_name,
            }),
        )
        .await?;
        Ok(())
    }

    /// Promote hardware preset slot `id` (`0..=2`) to the camera's boot-up Initial State.
    pub async fn set_preset_as_initial_state(&self, id: u8, name: &str) -> Result<()> {
        validate_preset_slot(id)?;
        let encoded_name = base64::engine::general_purpose::STANDARD.encode(name.as_bytes());
        self.put_json(
            "/camera/sdk/ptz/preset",
            &json!({
                "operation": "asInitialState",
                "id": id,
                "name": encoded_name,
            }),
        )
        .await?;
        Ok(())
    }

    /// Read full exposure, white balance, and focus settings (`GET /camera/sdk/image`).
    pub async fn get_image(&self) -> Result<ImageSettings> {
        self.get_json("/camera/sdk/image").await
    }

    /// Apply exposure settings (`PUT /camera/sdk/image_exposure`).
    pub async fn set_exposure(&self, settings: &ExposureSettings) -> Result<()> {
        if !settings.compensate.is_finite() {
            return Err(Error::InvalidParameter(
                "exposure compensate must be finite".to_owned(),
            ));
        }
        self.put_json("/camera/sdk/image_exposure", settings)
            .await?;
        Ok(())
    }

    /// Apply white balance settings (`PUT /camera/sdk/image_balance`).
    pub async fn set_white_balance(&self, settings: &WhiteBalanceSettings) -> Result<()> {
        self.put_json("/camera/sdk/image_balance", settings).await?;
        Ok(())
    }

    /// Apply focus settings (`PUT /camera/sdk/image_af`).
    pub async fn set_focus(&self, settings: &FocusSettings) -> Result<()> {
        self.put_json("/camera/sdk/image_af", settings).await?;
        Ok(())
    }

    /// Apply picture / color tuning settings (`PUT /camera/sdk/image_screen`).
    pub async fn set_screen(&self, settings: &ScreenSettings) -> Result<()> {
        self.put_json("/camera/sdk/image_screen", settings).await?;
        Ok(())
    }

    /// Toggle horizontal mirror (`PUT /camera/sdk/image_mirror`).
    pub async fn set_mirror(&self, enable: bool) -> Result<()> {
        self.put_json("/camera/sdk/image_mirror", &json!({ "enable": enable }))
            .await?;
        Ok(())
    }

    /// Set anti-flicker mode (`PUT /camera/sdk/image/exposure/antiflick/mode`).
    pub async fn set_anti_flicker(&self, mode: &str) -> Result<()> {
        self.put_json(
            "/camera/sdk/image/exposure/antiflick/mode",
            &json!({ "mode": mode }),
        )
        .await?;
        Ok(())
    }

    /// Toggle HDR (`PUT /camera/sdk/image/hdr/control`).
    pub async fn set_hdr(&self, enable: bool) -> Result<()> {
        let control = if enable { "on" } else { "off" };
        self.put_json(
            "/camera/sdk/image/hdr/control",
            &json!({ "control": control }),
        )
        .await?;
        Ok(())
    }

    /// Rotate the Tail 2's motorized lens barrel 90° between landscape and portrait (`POST /camera/sdk/switch_portrait`).
    pub async fn set_portrait(&self, portrait: bool) -> Result<()> {
        self.post_json_with(
            &self.client,
            "/camera/sdk/switch_portrait",
            &json!({ "enable": portrait }),
        )
        .await?;
        Ok(())
    }

    /// Set the camera's AI tracking workmode (`PUT /camera/sdk/ai/workmode`).
    pub async fn set_ai_mode(&self, mode: &str) -> Result<()> {
        let trimmed = mode.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidParameter(
                "ai mode must not be empty".to_owned(),
            ));
        }
        self.put_json("/camera/sdk/ai/workmode", &json!({ "mode": trimmed }))
            .await?;
        Ok(())
    }

    /// Read live IMU, motor-encoder angles, velocities, and power status (`GET /camera/test/status`).
    pub async fn get_gimbal_telemetry(&self) -> Result<GimbalTelemetry> {
        let root: Value = self.get_json("/camera/test/status").await?;
        parse_gimbal_telemetry(&root)
    }

    /// Put the camera into Ethernet soft-hibernate (`POST /camera/sdk/poweroff`).
    ///
    /// The embedded web server stays reachable so [`Self::power_on`] can wake the unit later.
    /// Only call when explicitly requested by the user.
    pub async fn power_off(&self) -> Result<()> {
        self.post_empty("/camera/sdk/poweroff").await?;
        Ok(())
    }

    /// Wake the camera from Ethernet soft-hibernate (`POST /camera/sdk/poweron`).
    ///
    /// Only call when explicitly requested by the user.
    pub async fn power_on(&self) -> Result<()> {
        self.post_empty("/camera/sdk/poweron").await?;
        Ok(())
    }

    /// Probe whether the camera is awake, hibernating, or unreachable.
    ///
    /// Firmware in soft-hibernate returns HTTP `405` on `/camera/sdk/device_info`.
    pub async fn probe_power_state(&self) -> PowerState {
        match self
            .client
            .get(self.url("/camera/sdk/device_info"))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => PowerState::Awake,
            Ok(resp) if resp.status().as_u16() == 405 => PowerState::Hibernating,
            _ => PowerState::Unreachable,
        }
    }
}

fn validate_preset_slot(id: u8) -> Result<()> {
    if id > 2 {
        return Err(Error::InvalidParameter(format!(
            "hardware preset slot must be 0..=2, got {id}"
        )));
    }
    Ok(())
}

/// Validate finite roll bias, clamp to `[-10.0, 10.0]`, and round to `0.1°`.
pub fn clamp_roll_bias(angle: f64) -> Result<f64> {
    if !angle.is_finite() {
        return Err(Error::InvalidParameter(format!(
            "roll_bias must be finite, got {angle}"
        )));
    }
    Ok((angle.clamp(ROLL_BIAS_MIN, ROLL_BIAS_MAX) * 10.0).round() / 10.0)
}

/// Validate finite zoom ratio, clamp to `[1.0, 12.0]`, and round to `0.01x`.
pub fn clamp_zoom(ratio: f64) -> Result<f64> {
    if !ratio.is_finite() {
        return Err(Error::InvalidParameter(format!(
            "zoom ratio must be finite, got {ratio}"
        )));
    }
    Ok((ratio.clamp(ZOOM_MIN, ZOOM_MAX) * 100.0).round() / 100.0)
}

fn parse_gimbal_telemetry(root: &Value) -> Result<GimbalTelemetry> {
    let gs = root
        .pointer("/status/device/gimbal_status")
        .ok_or_else(|| {
            Error::InvalidParameter("missing gimbal_status in /camera/test/status".to_owned())
        })?;
    let st = gs
        .get("status")
        .ok_or_else(|| Error::InvalidParameter("missing gimbal_status.status".to_owned()))?;

    let f = |key: &str| -> Result<f64> {
        st.get(key)
            .and_then(Value::as_f64)
            .ok_or_else(|| Error::InvalidParameter(format!("missing gimbal_status.status.{key}")))
    };

    let power_status = root
        .pointer("/status/sync_push/dev_status/system/power_status")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN")
        .to_owned();

    let attitude = gs
        .get("attitude")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN")
        .to_owned();

    Ok(GimbalTelemetry {
        x_euler_deg: f("x_euler_angle")?,
        y_euler_deg: f("y_euler_angle")?,
        z_euler_deg: f("z_euler_angle")?,
        x_joint_deg: f("x_joint_angle")?,
        y_joint_deg: f("y_joint_angle")?,
        z_joint_deg: f("z_joint_angle")?,
        x_velo: f("x_velo")?,
        y_velo: f("y_velo")?,
        z_velo: f("z_velo")?,
        warn_flag: st.get("warn_flag").and_then(Value::as_i64).unwrap_or(0),
        error_flag: st.get("error_flag").and_then(Value::as_i64).unwrap_or(0),
        power_status,
        attitude,
    })
}

fn truncate(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_owned()
    } else {
        let mut end = max_len;
        while !s.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        format!("{}...", &s[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn clamps_and_rounds_roll_and_zoom_and_rejects_non_finite() {
        assert_eq!(clamp_roll_bias(15.0).unwrap(), 10.0);
        assert_eq!(clamp_roll_bias(-12.4).unwrap(), -10.0);
        assert_eq!(clamp_roll_bias(-9.16).unwrap(), -9.2);
        assert!(clamp_roll_bias(f64::NAN).is_err());
        assert!(clamp_roll_bias(f64::INFINITY).is_err());

        assert_eq!(clamp_zoom(0.5).unwrap(), 1.0);
        assert_eq!(clamp_zoom(14.0).unwrap(), 12.0);
        assert_eq!(clamp_zoom(2.346).unwrap(), 2.35);
        assert!(clamp_zoom(f64::NAN).is_err());
        assert!(clamp_zoom(f64::NEG_INFINITY).is_err());
    }

    #[test]
    fn formats_ipv4_and_bracketed_ipv6_hosts() {
        assert_eq!(
            format_url_host(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))),
            "192.0.2.10"
        );
        assert_eq!(format_url_host(IpAddr::V6(Ipv6Addr::LOCALHOST)), "[::1]");
        let client = HttpClient::new(IpAddr::V6(Ipv6Addr::LOCALHOST)).unwrap();
        assert_eq!(client.base_url(), "http://[::1]");
    }

    #[test]
    fn decodes_preset_name_from_base64() {
        let preset = CameraPreset {
            id: 0,
            pitch: -21.1,
            yaw: 4.65,
            roll: -3.22,
            ratio: 2.3,
            name: "SGFuZA==".to_owned(),
        };
        assert_eq!(preset.decoded_name(), "Hand");
    }

    #[test]
    fn parses_gimbal_telemetry_payload() {
        let sample = json!({
            "status": {
                "device": {
                    "gimbal_status": {
                        "attitude": "REMO_BASE_HOOKS",
                        "status": {
                            "x_euler_angle": -9.2,
                            "y_euler_angle": -72.7,
                            "z_euler_angle": 164.6,
                            "x_joint_angle": -2.54,
                            "y_joint_angle": -21.06,
                            "z_joint_angle": 4.64,
                            "x_velo": 0.01,
                            "y_velo": 0.0,
                            "z_velo": -0.01,
                            "warn_flag": 0,
                            "error_flag": 0
                        }
                    }
                },
                "sync_push": {
                    "dev_status": {
                        "system": {
                            "power_status": "REMO_CAMERA_POWER_STATUS_READY"
                        }
                    }
                }
            }
        });
        let t = parse_gimbal_telemetry(&sample).unwrap();
        assert_eq!(t.x_joint_deg, -2.54);
        assert_eq!(t.power_status, "REMO_CAMERA_POWER_STATUS_READY");
        assert!(t.is_still(0.1));
        assert!(!t.near_gravity_singularity());
    }
}
