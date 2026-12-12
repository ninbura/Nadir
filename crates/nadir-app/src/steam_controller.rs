//! Direct HIDAPI support for Valve Steam Controllers (Triton: USB, BLE, and wireless dongles)
//! without requiring the Steam client to be installed or running.
//!
//! Steam Controllers do not expose a standard HID Gamepad usage on macOS (or Windows/Linux
//! without a kernel/Steam driver); they expose Mouse/Keyboard ("lizard mode") plus a vendor-
//! defined HID interface (`0xFF00`). This module opens that vendor HID interface via `hidapi`,
//! parses Triton input reports into [`GamepadInputEvent`]s, and periodically suppresses lizard
//! mode while Nadir gamepad input is active.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::time::{Duration, Instant};

use hidapi::{DeviceInfo, HidApi, HidDevice};

use crate::gamepad::{GamepadAxis, GamepadButton, GamepadInputEvent};

/// Valve Corporation USB/Bluetooth Vendor ID.
pub const VALVE_VENDOR_ID: u16 = 0x28DE;
/// Valve Steam Controller (Triton, USB wired).
pub const PID_STEAM_TRITON_USB: u16 = 0x1302;
/// Valve Steam Controller (Triton, Bluetooth LE).
pub const PID_STEAM_TRITON_BLE: u16 = 0x1303;
/// Valve Steam Proteus wireless dongle.
pub const PID_STEAM_PROTEUS_DONGLE: u16 = 0x1304;
/// Valve Steam Nereid wireless dongle.
pub const PID_STEAM_NEREID_DONGLE: u16 = 0x1305;

/// HID Vendor-Defined Usage Page used by Valve's proprietary controller reports.
const VENDOR_USAGE_PAGE: u16 = 0xFF00;

/// Disjoint ID base so HID-backed Steam Controllers never collide with `gilrs` gamepad IDs.
pub const STEAM_GAMEPAD_ID_BASE: usize = 1_000_000;

/// How often to re-enumerate HID devices for newly plugged/paired Steam Controllers.
const ENUMERATE_INTERVAL: Duration = Duration::from_secs(1);
/// Backoff before retrying a path whose previous `open_path` failed.
const OPEN_RETRY_BACKOFF: Duration = Duration::from_secs(5);
/// How often to refresh `SETTING_LIZARD_MODE = OFF` (hardware watchdog re-enables lizard mode
/// automatically a few seconds after refreshes stop).
const LIZARD_REFRESH_INTERVAL: Duration = Duration::from_secs(3);
/// Maximum number of HID input reports drained per device per poll tick.
const MAX_REPORTS_PER_DEVICE_PER_TICK: usize = 64;

// Triton input report IDs (matching SDL3 `SDL_hidapi_steam_triton.c`).
const REPORT_ID_STATE_USB: u8 = 0x42;
const REPORT_ID_STATE_BLE: u8 = 0x45;
const REPORT_ID_WIRELESS_STATUS_X: u8 = 0x46;
const REPORT_ID_STATE_TIMESTAMP: u8 = 0x47;
const REPORT_ID_WIRELESS_STATUS: u8 = 0x79;

const WIRELESS_STATE_DISCONNECT: u8 = 1;
const WIRELESS_STATE_CONNECT: u8 = 2;

/// Minimum length of a Triton controller state report containing report ID, sequence number,
/// 32-bit button bitmask, 2 analog triggers, and 4 analog stick axes.
const MIN_STATE_REPORT_LEN: usize = 18;

// Triton 32-bit button bitmask definitions (matching SDL3 `SDL_hidapi_steam_triton.c`).
const TRITON_BTN_A: u32 = 0x0000_0001;
const TRITON_BTN_B: u32 = 0x0000_0002;
const TRITON_BTN_X: u32 = 0x0000_0004;
const TRITON_BTN_Y: u32 = 0x0000_0008;
const TRITON_BTN_R3: u32 = 0x0000_0020;
const TRITON_BTN_VIEW: u32 = 0x0000_0040; // Mapped to Start in SDL3
const TRITON_BTN_R1: u32 = 0x0000_0200;
const TRITON_BTN_DPAD_DOWN: u32 = 0x0000_0400;
const TRITON_BTN_DPAD_RIGHT: u32 = 0x0000_0800;
const TRITON_BTN_DPAD_LEFT: u32 = 0x0000_1000;
const TRITON_BTN_DPAD_UP: u32 = 0x0000_2000;
const TRITON_BTN_MENU: u32 = 0x0000_4000; // Mapped to Select/Back in SDL3
const TRITON_BTN_L3: u32 = 0x0000_8000;
const TRITON_BTN_L1: u32 = 0x0008_0000;

const BUTTON_MAP: &[(u32, GamepadButton)] = &[
    (TRITON_BTN_A, GamepadButton::South),
    (TRITON_BTN_B, GamepadButton::East),
    (TRITON_BTN_X, GamepadButton::West),
    (TRITON_BTN_Y, GamepadButton::North),
    (TRITON_BTN_L1, GamepadButton::LeftBumper),
    (TRITON_BTN_R1, GamepadButton::RightBumper),
    (TRITON_BTN_MENU, GamepadButton::Select),
    (TRITON_BTN_VIEW, GamepadButton::Start),
    (TRITON_BTN_L3, GamepadButton::LeftThumb),
    (TRITON_BTN_R3, GamepadButton::RightThumb),
    (TRITON_BTN_DPAD_UP, GamepadButton::DPadUp),
    (TRITON_BTN_DPAD_DOWN, GamepadButton::DPadDown),
    (TRITON_BTN_DPAD_LEFT, GamepadButton::DPadLeft),
    (TRITON_BTN_DPAD_RIGHT, GamepadButton::DPadRight),
];

// Feature report constants for disabling lizard mode (`SDL_hidapi_steam_triton.c`).
const HID_FEATURE_REPORT_BYTES: usize = 64;
const FEATURE_REPORT_ID: u8 = 0x01;
const ID_SET_SETTINGS_VALUES: u8 = 0x87;
const SETTING_LIZARD_MODE: u8 = 9;
const LIZARD_MODE_OFF: u16 = 0;

/// Build the 64-byte HID feature report that disables Steam Controller lizard mode.
pub fn build_disable_lizard_mode_report() -> [u8; HID_FEATURE_REPORT_BYTES] {
    let mut buf = [0u8; HID_FEATURE_REPORT_BYTES];
    buf[0] = FEATURE_REPORT_ID;
    buf[1] = ID_SET_SETTINGS_VALUES;
    buf[2] = 3; // sizeof(ControllerSetting) = 1 byte settingNum + 2 bytes settingValue
    buf[3] = SETTING_LIZARD_MODE;
    let val = LIZARD_MODE_OFF.to_le_bytes();
    buf[4] = val[0];
    buf[5] = val[1];
    buf
}

/// Returns true if `(vendor_id, product_id)` is a Steam Controller wireless dongle.
pub fn is_triton_dongle(vendor_id: u16, product_id: u16) -> bool {
    vendor_id == VALVE_VENDOR_ID
        && matches!(
            product_id,
            PID_STEAM_PROTEUS_DONGLE | PID_STEAM_NEREID_DONGLE
        )
}

/// Returns true if `(vendor_id, product_id)` is a directly connected Steam Controller (USB/BLE).
pub fn is_triton_direct(vendor_id: u16, product_id: u16) -> bool {
    vendor_id == VALVE_VENDOR_ID
        && matches!(product_id, PID_STEAM_TRITON_USB | PID_STEAM_TRITON_BLE)
}

/// Returns true if `(vendor_id, product_id)` is any supported Triton Steam Controller or dongle.
pub fn is_triton_product(vendor_id: u16, product_id: u16) -> bool {
    is_triton_direct(vendor_id, product_id) || is_triton_dongle(vendor_id, product_id)
}

/// Returns true if a HID interface belongs to a supported Steam Controller.
pub fn is_supported_triton_interface(
    vendor_id: u16,
    product_id: u16,
    usage_page: u16,
    interface_number: i32,
) -> bool {
    if is_triton_dongle(vendor_id, product_id) {
        let iface_ok = interface_number < 0 || (2..=5).contains(&interface_number);
        let usage_ok = usage_page == 0 || usage_page == VENDOR_USAGE_PAGE;
        // Require at least one positive match so mouse/keyboard interfaces on the dongle are skipped.
        iface_ok && usage_ok && (interface_number >= 0 || usage_page == VENDOR_USAGE_PAGE)
    } else if is_triton_direct(vendor_id, product_id) {
        if usage_page != 0 {
            usage_page == VENDOR_USAGE_PAGE
        } else {
            // On Linux hidraw when usage_page is unavailable, USB Triton exposes controller
            // reports on interface 2 while BLE reports interface_number == -1.
            interface_number < 0 || interface_number == 2
        }
    } else {
        false
    }
}

/// Decoded Steam Controller Triton input report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TritonPacket {
    State(TritonState),
    WirelessConnected,
    WirelessDisconnected,
}

/// Core gamepad state extracted from a Triton state report (`0x42`, `0x45`, `0x47`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TritonState {
    pub buttons: u32,
    pub trigger_left: i16,
    pub trigger_right: i16,
    pub left_stick_x: i16,
    pub left_stick_y: i16,
    pub right_stick_x: i16,
    pub right_stick_y: i16,
}

/// Parse a raw HID input report from a Triton Steam Controller.
pub fn parse_triton_report(data: &[u8]) -> Option<TritonPacket> {
    let &report_id = data.first()?;
    match report_id {
        REPORT_ID_STATE_USB | REPORT_ID_STATE_BLE | REPORT_ID_STATE_TIMESTAMP => {
            if data.len() < MIN_STATE_REPORT_LEN {
                return None;
            }
            let buttons = u32::from_le_bytes([data[2], data[3], data[4], data[5]]);
            let trigger_left = i16::from_le_bytes([data[6], data[7]]);
            let trigger_right = i16::from_le_bytes([data[8], data[9]]);
            let left_stick_x = i16::from_le_bytes([data[10], data[11]]);
            let left_stick_y = i16::from_le_bytes([data[12], data[13]]);
            let right_stick_x = i16::from_le_bytes([data[14], data[15]]);
            let right_stick_y = i16::from_le_bytes([data[16], data[17]]);
            Some(TritonPacket::State(TritonState {
                buttons,
                trigger_left,
                trigger_right,
                left_stick_x,
                left_stick_y,
                right_stick_x,
                right_stick_y,
            }))
        }
        REPORT_ID_WIRELESS_STATUS | REPORT_ID_WIRELESS_STATUS_X => {
            let &state = data.get(1)?;
            match state {
                WIRELESS_STATE_CONNECT => Some(TritonPacket::WirelessConnected),
                WIRELESS_STATE_DISCONNECT => Some(TritonPacket::WirelessDisconnected),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Normalize a signed 16-bit stick axis (`-32768..=32767`) into `-1.0..=1.0`.
pub fn normalize_stick_i16(raw: i16) -> f64 {
    (f64::from(raw) / 32767.0).clamp(-1.0, 1.0)
}

/// Normalize a Triton trigger (`0..=32767`) into `0.0..=1.0`.
pub fn normalize_trigger_i16(raw: i16) -> f64 {
    (f64::from(raw.max(0)) / 32767.0).clamp(0.0, 1.0)
}

/// Pure per-controller state differ translating [`TritonState`] updates into
/// [`GamepadInputEvent`]s without emitting duplicate unchanged events.
#[derive(Debug, Default)]
pub struct TritonStateTracker {
    initialized: bool,
    last: TritonState,
}

impl TritonStateTracker {
    /// Diff `next` against the previous state and append events for any changed buttons or axes.
    pub fn update(&mut self, id: usize, next: TritonState, out: &mut Vec<GamepadInputEvent>) {
        if !self.initialized {
            self.initialized = true;
            self.last = TritonState::default();
        }

        let changed_buttons = self.last.buttons ^ next.buttons;
        if changed_buttons != 0 {
            for &(mask, button) in BUTTON_MAP {
                if (changed_buttons & mask) != 0 {
                    if (next.buttons & mask) != 0 {
                        out.push(GamepadInputEvent::ButtonPressed { id, button });
                    } else {
                        out.push(GamepadInputEvent::ButtonReleased { id, button });
                    }
                }
            }
        }

        if next.left_stick_x != self.last.left_stick_x {
            out.push(GamepadInputEvent::AxisChanged {
                id,
                axis: GamepadAxis::LeftStickX,
                value: normalize_stick_i16(next.left_stick_x),
            });
        }
        if next.left_stick_y != self.last.left_stick_y {
            out.push(GamepadInputEvent::AxisChanged {
                id,
                axis: GamepadAxis::LeftStickY,
                value: normalize_stick_i16(next.left_stick_y),
            });
        }
        if next.right_stick_x != self.last.right_stick_x {
            out.push(GamepadInputEvent::AxisChanged {
                id,
                axis: GamepadAxis::RightStickX,
                value: normalize_stick_i16(next.right_stick_x),
            });
        }
        if next.trigger_left != self.last.trigger_left {
            out.push(GamepadInputEvent::ButtonChanged {
                id,
                button: GamepadButton::LeftTrigger,
                value: normalize_trigger_i16(next.trigger_left),
            });
        }
        if next.trigger_right != self.last.trigger_right {
            out.push(GamepadInputEvent::ButtonChanged {
                id,
                button: GamepadButton::RightTrigger,
                value: normalize_trigger_i16(next.trigger_right),
            });
        }

        self.last = next;
    }

    /// Reset tracked state (e.g. when a dongle controller disconnects and later reconnects).
    pub fn reset(&mut self) {
        self.initialized = false;
        self.last = TritonState::default();
    }
}

/// Apply a decoded [`TritonPacket`] to a device's connection state and input tracker,
/// appending resulting [`GamepadInputEvent`]s into `out`.
pub fn apply_triton_packet(
    id: usize,
    name: &str,
    connected: &mut bool,
    tracker: &mut TritonStateTracker,
    packet: TritonPacket,
    out: &mut Vec<GamepadInputEvent>,
) {
    match packet {
        TritonPacket::State(state) => {
            if !*connected {
                *connected = true;
                out.push(GamepadInputEvent::Connected {
                    id,
                    name: name.to_owned(),
                });
            }
            tracker.update(id, state, out);
        }
        TritonPacket::WirelessConnected => {
            if !*connected {
                *connected = true;
                tracker.reset();
                out.push(GamepadInputEvent::Connected {
                    id,
                    name: name.to_owned(),
                });
            }
        }
        TritonPacket::WirelessDisconnected => {
            if *connected {
                *connected = false;
                tracker.reset();
                out.push(GamepadInputEvent::Disconnected { id });
            }
        }
    }
}

struct OpenSteamDevice {
    id: usize,
    name: String,
    device: HidDevice,
    connected: bool,
    tracker: TritonStateTracker,
    last_lizard_refresh: Option<Instant>,
}

struct FailedOpen {
    last_attempt: Instant,
    permission_denied: bool,
}

/// Manages hot-plug enumeration, non-blocking report reads, and lizard-mode suppression
/// for Valve Steam Controllers via `hidapi`.
pub struct SteamControllerManager {
    api: HidApi,
    devices: HashMap<CString, OpenSteamDevice>,
    failed_opens: HashMap<CString, FailedOpen>,
    next_id: usize,
    last_enumerate: Option<Instant>,
}

impl SteamControllerManager {
    /// Initialize `hidapi` for Steam Controller discovery. Returns `Err` if HID access is
    /// unavailable on this host (callers should degrade gracefully and keep `gilrs` working).
    pub fn new() -> Result<Self, hidapi::HidError> {
        let api = HidApi::new()?;
        Ok(Self {
            api,
            devices: HashMap::new(),
            failed_opens: HashMap::new(),
            next_id: STEAM_GAMEPAD_ID_BASE,
            last_enumerate: None,
        })
    }

    /// Returns true if at least one Steam Controller is actively connected (ignoring idle dongles).
    pub fn has_connected_devices(&self) -> bool {
        self.devices.values().any(|d| d.connected)
    }

    /// Actionable OS permission hint if a Steam Controller is connected but could not be opened
    /// due to OS HID/Input Monitoring restrictions.
    pub fn permission_hint(&self) -> Option<&'static str> {
        if self.failed_opens.values().any(|f| f.permission_denied) {
            Some(permission_hint_text())
        } else {
            None
        }
    }

    /// Poll for hot-plug changes and drain pending HID reports into `out`.
    ///
    /// When `suppress_lizard_mode` is true, periodically sends the lizard-mode-off feature
    /// report so controller input does not also move the OS mouse cursor or type keys.
    pub fn poll(
        &mut self,
        now: Instant,
        suppress_lizard_mode: bool,
        out: &mut Vec<GamepadInputEvent>,
    ) {
        let should_enumerate = match self.last_enumerate {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= ENUMERATE_INTERVAL,
        };
        if should_enumerate {
            self.last_enumerate = Some(now);
            self.refresh_devices(now, out);
        }

        let mut failed_paths: Vec<CString> = Vec::new();
        let lizard_report = build_disable_lizard_mode_report();

        for (path, entry) in &mut self.devices {
            if suppress_lizard_mode && entry.connected {
                let needs_refresh = match entry.last_lizard_refresh {
                    None => true,
                    Some(last) => now.saturating_duration_since(last) >= LIZARD_REFRESH_INTERVAL,
                };
                if needs_refresh {
                    if let Err(err) = entry.device.send_feature_report(&lizard_report) {
                        tracing::warn!(
                            "steam controller lizard-mode feature report failed for {}: {err}",
                            entry.name
                        );
                    }
                    entry.last_lizard_refresh = Some(now);
                }
            } else {
                // Reset timer so re-focusing/enabling immediately suppresses lizard mode again.
                entry.last_lizard_refresh = None;
            }

            let mut buf = [0u8; 64];
            for _ in 0..MAX_REPORTS_PER_DEVICE_PER_TICK {
                match entry.device.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Some(packet) = parse_triton_report(&buf[..n]) {
                            apply_triton_packet(
                                entry.id,
                                &entry.name,
                                &mut entry.connected,
                                &mut entry.tracker,
                                packet,
                                out,
                            );
                        }
                    }
                    Err(err) => {
                        tracing::info!("steam controller HID read ended ({}): {err}", entry.name);
                        failed_paths.push(path.clone());
                        break;
                    }
                }
            }
        }

        for path in failed_paths {
            if let Some(removed) = self.devices.remove(&path)
                && removed.connected
            {
                out.push(GamepadInputEvent::Disconnected { id: removed.id });
            }
            // Apply retry backoff so a wedged HID handle does not flap Connected/Disconnected
            // every enumeration tick; physically unplugged devices clear on the next refresh.
            self.failed_opens.insert(
                path,
                FailedOpen {
                    last_attempt: now,
                    permission_denied: false,
                },
            );
        }
    }

    fn refresh_devices(&mut self, now: Instant, out: &mut Vec<GamepadInputEvent>) {
        if let Err(err) = self.api.refresh_devices() {
            tracing::debug!("hidapi refresh_devices failed: {err}");
            return;
        }

        let mut present_paths: HashSet<CString> = HashSet::new();
        let candidates: Vec<(CString, u16, u16, String)> = self
            .api
            .device_list()
            .filter(|info| {
                is_supported_triton_interface(
                    info.vendor_id(),
                    info.product_id(),
                    info.usage_page(),
                    info.interface_number(),
                )
            })
            .map(|info| {
                let path = info.path().to_owned();
                let name = display_name(info);
                (path, info.vendor_id(), info.product_id(), name)
            })
            .collect();

        for (path, vid, pid, name) in candidates {
            if !present_paths.insert(path.clone()) {
                // Multiple usage pairs on the same macOS IOHIDDevice share one path.
                continue;
            }
            if self.devices.contains_key(&path) {
                continue;
            }
            if let Some(prev_fail) = self.failed_opens.get(&path)
                && now.saturating_duration_since(prev_fail.last_attempt) < OPEN_RETRY_BACKOFF
            {
                continue;
            }
            match self.api.open_path(path.as_c_str()) {
                Ok(device) => {
                    if let Err(err) = device.set_blocking_mode(false) {
                        tracing::warn!(
                            "failed to set non-blocking mode on Steam Controller {name}: {err}"
                        );
                        self.failed_opens.insert(
                            path,
                            FailedOpen {
                                last_attempt: now,
                                permission_denied: false,
                            },
                        );
                        continue;
                    }
                    self.failed_opens.remove(&path);
                    let id = self.next_id;
                    self.next_id += 1;
                    let is_dongle = is_triton_dongle(vid, pid);
                    let connected = !is_dongle;
                    if connected {
                        out.push(GamepadInputEvent::Connected {
                            id,
                            name: name.clone(),
                        });
                    }
                    self.devices.insert(
                        path,
                        OpenSteamDevice {
                            id,
                            name,
                            device,
                            connected,
                            tracker: TritonStateTracker::default(),
                            last_lizard_refresh: None,
                        },
                    );
                }
                Err(err) => {
                    let msg = err.to_string();
                    let permission_denied = is_permission_error(&msg);
                    if permission_denied {
                        tracing::warn!(
                            "Steam Controller detected ({name}) but HID open was denied: {msg}"
                        );
                    } else {
                        tracing::debug!("failed to open Steam Controller HID device {name}: {msg}");
                    }
                    self.failed_opens.insert(
                        path,
                        FailedOpen {
                            last_attempt: now,
                            permission_denied,
                        },
                    );
                }
            }
        }

        self.failed_opens
            .retain(|path, _| present_paths.contains(path));

        let disappeared: Vec<CString> = self
            .devices
            .keys()
            .filter(|path| !present_paths.contains(*path))
            .cloned()
            .collect();
        for path in disappeared {
            if let Some(removed) = self.devices.remove(&path)
                && removed.connected
            {
                out.push(GamepadInputEvent::Disconnected { id: removed.id });
            }
        }
    }
}

fn display_name(info: &DeviceInfo) -> String {
    match info.product_string().map(str::trim) {
        Some(s) if !s.is_empty() => s.to_owned(),
        _ => "Steam Controller".to_owned(),
    }
}

fn is_permission_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("not permitted")
        || lower.contains("0xe00002e2")
        || lower.contains("permission denied")
        || lower.contains("access denied")
        || lower.contains("eacces")
}

fn permission_hint_text() -> &'static str {
    if cfg!(target_os = "macos") {
        "Steam Controller detected — allow Input Monitoring in System Settings"
    } else if cfg!(target_os = "linux") {
        "Steam Controller detected — HID access denied (check hidraw udev rules)"
    } else {
        "Steam Controller detected — HID access denied"
    }
}

#[cfg(test)]
mod tests {
    use nadir_protocol::AxisLock;

    use super::*;
    use crate::gamepad::{GamepadAction, GamepadProcessor, StickConfig};

    fn make_triton_report(report_id: u8, state: TritonState) -> [u8; 54] {
        let mut buf = [0u8; 54];
        buf[0] = report_id;
        buf[1] = 7; // seq_num
        buf[2..6].copy_from_slice(&state.buttons.to_le_bytes());
        buf[6..8].copy_from_slice(&state.trigger_left.to_le_bytes());
        buf[8..10].copy_from_slice(&state.trigger_right.to_le_bytes());
        buf[10..12].copy_from_slice(&state.left_stick_x.to_le_bytes());
        buf[12..14].copy_from_slice(&state.left_stick_y.to_le_bytes());
        buf[14..16].copy_from_slice(&state.right_stick_x.to_le_bytes());
        buf[16..18].copy_from_slice(&state.right_stick_y.to_le_bytes());
        buf
    }

    #[test]
    fn interface_matching_covers_usb_ble_dongles_and_rejects_others() {
        // BLE Triton on macOS exposes multiple usage pairs on the same device; only 0xFF00 matches.
        assert!(is_supported_triton_interface(
            VALVE_VENDOR_ID,
            PID_STEAM_TRITON_BLE,
            0xFF00,
            -1
        ));
        assert!(!is_supported_triton_interface(
            VALVE_VENDOR_ID,
            PID_STEAM_TRITON_BLE,
            0x0001,
            -1
        ));

        // USB wired Triton: vendor page on macOS/Windows, interface 2 fallback on Linux hidraw.
        assert!(is_supported_triton_interface(
            VALVE_VENDOR_ID,
            PID_STEAM_TRITON_USB,
            0xFF00,
            2
        ));
        assert!(is_supported_triton_interface(
            VALVE_VENDOR_ID,
            PID_STEAM_TRITON_USB,
            0,
            2
        ));
        assert!(!is_supported_triton_interface(
            VALVE_VENDOR_ID,
            PID_STEAM_TRITON_USB,
            0,
            0
        ));

        // Proteus and Nereid dongles expose controller interfaces 2..=5.
        for pid in [PID_STEAM_PROTEUS_DONGLE, PID_STEAM_NEREID_DONGLE] {
            assert!(is_supported_triton_interface(
                VALVE_VENDOR_ID,
                pid,
                0xFF00,
                2
            ));
            assert!(is_supported_triton_interface(VALVE_VENDOR_ID, pid, 0, 5));
            assert!(!is_supported_triton_interface(
                VALVE_VENDOR_ID,
                pid,
                0xFF00,
                0
            ));
            assert!(!is_supported_triton_interface(
                VALVE_VENDOR_ID,
                pid,
                0x0001,
                2
            ));
        }

        // Non-Valve or unsupported Valve PIDs are rejected.
        assert!(!is_supported_triton_interface(0x045E, 0x02EA, 0xFF00, 2));
        assert!(!is_supported_triton_interface(
            VALVE_VENDOR_ID,
            0x11FF,
            0xFF00,
            2
        ));
    }

    #[test]
    fn parse_triton_state_reports_across_usb_ble_and_timestamp_ids() {
        let expected = TritonState {
            buttons: TRITON_BTN_A | TRITON_BTN_L1 | TRITON_BTN_DPAD_UP,
            trigger_left: 16384,
            trigger_right: 32767,
            left_stick_x: -16384,
            left_stick_y: 24576,
            right_stick_x: 12000,
            right_stick_y: -8000,
        };

        for report_id in [
            REPORT_ID_STATE_USB,
            REPORT_ID_STATE_BLE,
            REPORT_ID_STATE_TIMESTAMP,
        ] {
            let raw = make_triton_report(report_id, expected);
            assert_eq!(
                parse_triton_report(&raw),
                Some(TritonPacket::State(expected))
            );
        }

        // Truncated state reports and unknown IDs are safely ignored.
        assert_eq!(parse_triton_report(&[REPORT_ID_STATE_BLE; 17]), None);
        assert_eq!(parse_triton_report(&[0x43, 1, 80, 0, 0, 0]), None);
        assert_eq!(parse_triton_report(&[]), None);
    }

    #[test]
    fn parse_wireless_dongle_status_reports() {
        assert_eq!(
            parse_triton_report(&[REPORT_ID_WIRELESS_STATUS, WIRELESS_STATE_CONNECT]),
            Some(TritonPacket::WirelessConnected)
        );
        assert_eq!(
            parse_triton_report(&[REPORT_ID_WIRELESS_STATUS_X, WIRELESS_STATE_DISCONNECT]),
            Some(TritonPacket::WirelessDisconnected)
        );
        assert_eq!(parse_triton_report(&[REPORT_ID_WIRELESS_STATUS, 99]), None);
        assert_eq!(parse_triton_report(&[REPORT_ID_WIRELESS_STATUS]), None);
    }

    #[test]
    fn lizard_mode_feature_report_matches_sdl3_layout() {
        let report = build_disable_lizard_mode_report();
        assert_eq!(report.len(), 64);
        assert_eq!(report[0], 0x01); // Report ID 1
        assert_eq!(report[1], 0x87); // ID_SET_SETTINGS_VALUES
        assert_eq!(report[2], 3); // 1 * sizeof(ControllerSetting)
        assert_eq!(report[3], 9); // SETTING_LIZARD_MODE
        assert_eq!(report[4], 0); // LIZARD_MODE_OFF (lo)
        assert_eq!(report[5], 0); // LIZARD_MODE_OFF (hi)
        assert!(report[6..].iter().all(|&b| b == 0));
    }

    #[test]
    fn normalization_bounds_are_clamped_and_accurate() {
        assert_eq!(normalize_stick_i16(0), 0.0);
        assert_eq!(normalize_stick_i16(32767), 1.0);
        assert_eq!(normalize_stick_i16(-32768), -1.0);
        assert_eq!(normalize_trigger_i16(0), 0.0);
        assert_eq!(normalize_trigger_i16(-100), 0.0);
        assert_eq!(normalize_trigger_i16(32767), 1.0);
    }

    #[test]
    fn state_tracker_emits_only_diffs_and_drives_gamepad_processor() {
        let id = STEAM_GAMEPAD_ID_BASE;
        let mut tracker = TritonStateTracker::default();
        let mut proc = GamepadProcessor::new(StickConfig::default());
        let t0 = Instant::now();

        let _ = proc.handle_event(
            GamepadInputEvent::Connected {
                id,
                name: "Steam Ctrl (BT)".to_owned(),
            },
            AxisLock::Free,
        );

        // Press A + hold L1 + deflect left stick right/up + pull right trigger.
        let mut events = Vec::new();
        let s1 = TritonState {
            buttons: TRITON_BTN_A | TRITON_BTN_L1,
            trigger_right: 32767,
            left_stick_x: 32767,
            left_stick_y: 16384,
            ..TritonState::default()
        };
        tracker.update(id, s1, &mut events);
        assert!(events.contains(&GamepadInputEvent::ButtonPressed {
            id,
            button: GamepadButton::South,
        }));
        assert!(events.contains(&GamepadInputEvent::ButtonPressed {
            id,
            button: GamepadButton::LeftBumper,
        }));

        let mut immediate = Vec::new();
        for ev in events {
            immediate.extend(proc.handle_event(ev, AxisLock::Free));
        }
        assert!(immediate.contains(&GamepadAction::RecallNextShot));

        // L1 bumper locks to PanOnly; stick jog + full-speed trigger zoom emit on tick.
        let tick_actions = proc.tick(t0, AxisLock::Free, false, false);
        assert!(tick_actions.iter().any(|a| matches!(
            a,
            GamepadAction::Jog {
                pan,
                tilt,
                axis_lock: AxisLock::PanOnly
            } if *pan > 0.9 && *tilt == 0.0
        )));
        assert!(tick_actions.iter().any(|a| matches!(
            a,
            GamepadAction::ZoomNudge { delta, speed } if *delta > 0.0 && *speed == 10
        )));

        // Identical state produces zero duplicate events.
        let mut dup_events = Vec::new();
        tracker.update(id, s1, &mut dup_events);
        assert!(dup_events.is_empty());

        // Returning to neutral releases buttons and stops jog.
        let mut release_events = Vec::new();
        tracker.update(id, TritonState::default(), &mut release_events);
        assert!(release_events.contains(&GamepadInputEvent::ButtonReleased {
            id,
            button: GamepadButton::LeftBumper,
        }));
        for ev in release_events {
            let _ = proc.handle_event(ev, AxisLock::Free);
        }
        let stop_actions = proc.tick(t0 + Duration::from_millis(50), AxisLock::Free, false, false);
        assert!(stop_actions.contains(&GamepadAction::StopJogIfOwner));
    }

    #[test]
    fn dongle_packet_handler_tracks_connect_state_and_disconnect() {
        let id = STEAM_GAMEPAD_ID_BASE + 3;
        let mut connected = false;
        let mut tracker = TritonStateTracker::default();
        let mut events = Vec::new();

        // Duplicate disconnect while already disconnected is a no-op.
        apply_triton_packet(
            id,
            "Steam Controller",
            &mut connected,
            &mut tracker,
            TritonPacket::WirelessDisconnected,
            &mut events,
        );
        assert!(events.is_empty());
        assert!(!connected);

        // Wireless connect emits Connected once; duplicate connect is ignored.
        apply_triton_packet(
            id,
            "Steam Controller",
            &mut connected,
            &mut tracker,
            TritonPacket::WirelessConnected,
            &mut events,
        );
        apply_triton_packet(
            id,
            "Steam Controller",
            &mut connected,
            &mut tracker,
            TritonPacket::WirelessConnected,
            &mut events,
        );
        assert!(connected);
        assert_eq!(
            events,
            vec![GamepadInputEvent::Connected {
                id,
                name: "Steam Controller".to_owned(),
            }]
        );
        events.clear();

        // State packet emits button press; wireless disconnect clears state and emits Disconnected.
        apply_triton_packet(
            id,
            "Steam Controller",
            &mut connected,
            &mut tracker,
            TritonPacket::State(TritonState {
                buttons: TRITON_BTN_A,
                ..TritonState::default()
            }),
            &mut events,
        );
        assert_eq!(
            events,
            vec![GamepadInputEvent::ButtonPressed {
                id,
                button: GamepadButton::South,
            }]
        );
        events.clear();

        apply_triton_packet(
            id,
            "Steam Controller",
            &mut connected,
            &mut tracker,
            TritonPacket::WirelessDisconnected,
            &mut events,
        );
        assert!(!connected);
        assert_eq!(events, vec![GamepadInputEvent::Disconnected { id }]);
        events.clear();

        // Receiving a state packet after disconnect auto-connects and re-emits held buttons.
        apply_triton_packet(
            id,
            "Steam Controller",
            &mut connected,
            &mut tracker,
            TritonPacket::State(TritonState {
                buttons: TRITON_BTN_A,
                ..TritonState::default()
            }),
            &mut events,
        );
        assert!(connected);
        assert_eq!(
            events,
            vec![
                GamepadInputEvent::Connected {
                    id,
                    name: "Steam Controller".to_owned(),
                },
                GamepadInputEvent::ButtonPressed {
                    id,
                    button: GamepadButton::South,
                },
            ]
        );
    }

    #[test]
    fn permission_error_classifier_matches_macos_and_linux_messages() {
        assert!(is_permission_error(
            "hid_open_path: failed to open IOHIDDevice: (0xE00002E2) (iokit/common) not permitted"
        ));
        assert!(is_permission_error("Permission denied"));
        assert!(!is_permission_error("Device is disconnected"));
    }

    #[test]
    #[ignore]
    fn live_hid_probe() {
        let api = HidApi::new().expect("HidApi::new");
        println!("=== Valve HID devices ===");
        let mut found = Vec::new();
        for info in api.device_list() {
            if info.vendor_id() == VALVE_VENDOR_ID {
                println!(
                    "vid=0x{:04x} pid=0x{:04x} usage_page=0x{:04x} usage=0x{:04x} iface={} matched={} product={:?} path={:?}",
                    info.vendor_id(),
                    info.product_id(),
                    info.usage_page(),
                    info.usage(),
                    info.interface_number(),
                    is_supported_triton_interface(
                        info.vendor_id(),
                        info.product_id(),
                        info.usage_page(),
                        info.interface_number(),
                    ),
                    info.product_string(),
                    info.path(),
                );
                if is_supported_triton_interface(
                    info.vendor_id(),
                    info.product_id(),
                    info.usage_page(),
                    info.interface_number(),
                ) {
                    found.push(info.path().to_owned());
                }
            }
        }
        assert!(
            !found.is_empty(),
            "No Valve Steam Controller HID devices found"
        );
        for path in found {
            println!("Opening {:?}...", path);
            match api.open_path(path.as_c_str()) {
                Ok(dev) => {
                    println!("  Opened OK!");
                    let report = build_disable_lizard_mode_report();
                    match dev.send_feature_report(&report) {
                        Ok(()) => println!("  send_feature_report OK!"),
                        Err(e) => println!("  send_feature_report error: {e}"),
                    }
                    let mut buf = [0u8; 64];
                    match dev.read_timeout(&mut buf, 1000) {
                        Ok(n) => {
                            println!("  Read {n} bytes: {:02x?}", &buf[..n]);
                            if let Some(pkt) = parse_triton_report(&buf[..n]) {
                                println!("  Parsed: {pkt:?}");
                            }
                        }
                        Err(e) => println!("  Read error: {e}"),
                    }
                }
                Err(e) => println!("  Open failed: {e}"),
            }
        }
    }
}
