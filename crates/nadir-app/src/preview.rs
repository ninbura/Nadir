//! Cooperative hardware-accelerated UVC live camera preview and virtual-camera worker for `nadir-app`.
//!
//! On macOS, delegates to the bundled native Swift helper (`nadir-mac-capture`) for exact
//! AVFoundation `activeFormat` selection (up to 4K), locked constant FPS (`min == max`),
//! cooperative/strict lock ownership, VideoToolbox hardware scaling, and multi-virtual-camera
//! `CMIOExtension` output — keeping Rust 100% free of `unsafe`.
//!
//! On Windows and Linux (and on macOS if the Swift helper binary has not been built yet), falls
//! back cleanly to `ccap-rs`.

use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ccap::{PixelFormat, Provider};
use gpui_kit::RenderImage;
use image::{Frame, RgbaImage};
use nadir_core::VirtualCameraConfig;

#[cfg(target_os = "macos")]
use crate::mac_capture::{MacCaptureHelper, locate_helper_binary};

/// Standard selectable preview render resolutions (width × height).
pub const STANDARD_PREVIEW_RESOLUTIONS: [(u32, u32); 5] = [
    (640, 360),
    (1280, 720),
    (1920, 1080),
    (2560, 1440),
    (3840, 2160),
];

/// Standard selectable hardware capture target resolutions (width × height).
pub const STANDARD_CAPTURE_RESOLUTIONS: [(u32, u32); 4] =
    [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)];

/// Standard selectable hardware locked frame rates (fps).
pub const STANDARD_CAPTURE_FPS: [u32; 4] = [24, 30, 60, 120];

/// Standard selectable per-virtual-camera output resolutions (width × height).
pub const STANDARD_VCAM_RESOLUTIONS: [(u32, u32); 4] =
    [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)];

/// Resolution + frame-rate capability entry advertised by a UVC capture device.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureModeInfo {
    pub width: u32,
    pub height: u32,
    pub min_fps: f32,
    pub max_fps: f32,
}

/// Effective AVFoundation device-configuration lock state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CaptureLockState {
    #[default]
    Idle,
    /// Nadir configured format/FPS, started the session, and released the lock.
    Cooperative,
    /// Nadir retains exclusive AVFoundation configuration ownership while capturing.
    Locked,
    /// Another application (e.g. OBS) holds the lock; Nadir is reading the active feed.
    ExternalLock,
}

impl CaptureLockState {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Cooperative => "Cooperative",
            Self::Locked => "Locked",
            Self::ExternalLock => "External Lock",
        }
    }
}

/// Lifecycle state of Nadir's macOS `CMIOExtension`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExtensionState {
    #[default]
    Unknown,
    NotInstalled,
    Installing,
    NeedsApproval,
    Active,
    Error,
}

/// Snapshot of Nadir's macOS `CMIOExtension` status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionStatus {
    pub state: ExtensionState,
    pub message: Option<String>,
    pub registered_device_count: usize,
}

/// Full parameters used to start or reconfigure capture + preview + virtual cameras.
#[derive(Debug, Clone)]
pub struct CaptureStartParams {
    pub device: Option<String>,
    pub capture_resolution: Option<(u32, u32)>,
    pub capture_fps: Option<u32>,
    pub lock_config: bool,
    pub preview_enabled: bool,
    pub preview_resolution: Option<(u32, u32)>,
    pub virtual_cameras: Vec<VirtualCameraConfig>,
}

/// Snapshot of live capture, preview, and virtual camera status.
#[derive(Clone)]
pub struct PreviewSnapshot {
    /// Whether live capture is currently running.
    pub running: bool,
    /// `true` when backed by macOS native `nadir-mac-capture` (AVFoundation + CMIOExtension).
    pub using_native_mac_helper: bool,
    /// Discovered local UVC / video capture device names.
    pub devices: Vec<String>,
    /// Currently selected device name, if any.
    pub selected_device: Option<String>,
    /// Resolutions advertised by the selected/opened device.
    pub supported_resolutions: Vec<(u32, u32)>,
    /// Detailed resolution + FPS capabilities reported by the native macOS helper.
    pub supported_modes: Vec<CaptureModeInfo>,
    /// Requested hardware capture resolution (`None` = Auto / highest).
    pub capture_resolution: Option<(u32, u32)>,
    /// Requested locked hardware frame rate (`None` = Auto).
    pub target_fps: Option<u32>,
    /// Whether the user requested strict AVFoundation lock retention (`false` = Cooperative).
    pub lock_capture_config: bool,
    /// Effective AVFoundation lock state reported by the capture engine.
    pub lock_state: CaptureLockState,
    /// Whether an external app modified format/FPS while in cooperative mode.
    pub external_format_change: bool,
    /// User-selected GPUI preview render resolution (`None` = Native / match capture).
    pub target_resolution: Option<(u32, u32)>,
    /// Actual resolution delivered by the capture device.
    pub source_resolution: Option<(u32, u32)>,
    /// Actual native pixel format FourCC (e.g. `"420v"`), when known.
    pub source_pixel_format: Option<String>,
    /// Device's configured target frame rate from AVFoundation, when known.
    pub configured_fps: Option<f32>,
    /// Actual resolution rendered to GPUI after optional preview downscaling.
    pub render_resolution: Option<(u32, u32)>,
    /// Measured capture/preview frame rate.
    pub fps: f32,
    /// Monotonic frame counter incremented on every delivered preview frame.
    pub frame_seq: u64,
    /// Monotonic metadata counter incremented on device/status/extension updates.
    pub meta_seq: u64,
    /// Latest BGRA [`RenderImage`] ready for `gpui::img(...)`.
    pub latest_frame: Option<Arc<RenderImage>>,
    /// Non-fatal capture warning (e.g. external lock fallback).
    pub warning: Option<String>,
    /// Last capture/open error, if any.
    pub error: Option<String>,
    /// Current macOS `CMIOExtension` installation / activation status.
    pub extension_status: ExtensionStatus,
    /// Uppercased UUID strings of virtual cameras actively receiving frames.
    pub active_virtual_cameras: Vec<String>,
}

impl Default for PreviewSnapshot {
    fn default() -> Self {
        Self {
            running: false,
            using_native_mac_helper: false,
            devices: Vec::new(),
            selected_device: None,
            supported_resolutions: Vec::new(),
            supported_modes: Vec::new(),
            capture_resolution: None,
            target_fps: Some(60),
            lock_capture_config: false,
            lock_state: CaptureLockState::Idle,
            external_format_change: false,
            target_resolution: Some((1280, 720)),
            source_resolution: None,
            source_pixel_format: None,
            configured_fps: None,
            render_resolution: None,
            fps: 0.0,
            frame_seq: 0,
            meta_seq: 0,
            latest_frame: None,
            warning: None,
            error: None,
            extension_status: ExtensionStatus::default(),
            active_virtual_cameras: Vec::new(),
        }
    }
}

pub(crate) enum PreviewCmd {
    RefreshDevices,
    Start(CaptureStartParams),
    UpdateOutputs {
        preview_enabled: bool,
        preview_resolution: Option<(u32, u32)>,
        virtual_cameras: Vec<VirtualCameraConfig>,
    },
    SyncVirtualCameras(Vec<VirtualCameraConfig>),
    SetLockConfig(bool),
    RefreshExtensionStatus,
    RespawnForExtension,
    InstallExtension,
    Stop,
    Shutdown,
}

pub(crate) struct SharedPreviewState {
    pub(crate) snapshot: PreviewSnapshot,
}

/// Cloneable handle used by both the main window and the popped-out preview window.
#[derive(Clone)]
pub struct PreviewHandle {
    tx: mpsc::Sender<PreviewCmd>,
    shared: Arc<Mutex<SharedPreviewState>>,
}

impl PreviewHandle {
    /// Read a cheap clone of the current preview snapshot (frames are `Arc`-shared).
    pub fn snapshot(&self) -> PreviewSnapshot {
        self.shared
            .lock()
            .map(|s| s.snapshot.clone())
            .unwrap_or_default()
    }

    /// Request an asynchronous refresh of local capture devices.
    pub fn refresh_devices(&self) {
        let _ = self.tx.send(PreviewCmd::RefreshDevices);
    }

    /// Start (or reconfigure) live UVC capture, preview streaming, and virtual camera outputs.
    pub fn start_capture(&self, params: CaptureStartParams) {
        let _ = self.tx.send(PreviewCmd::Start(params));
    }

    /// Hot-update preview visibility/scale and virtual camera targets without restarting capture.
    pub fn update_outputs(
        &self,
        preview_enabled: bool,
        preview_resolution: Option<(u32, u32)>,
        virtual_cameras: Vec<VirtualCameraConfig>,
    ) {
        let _ = self.tx.send(PreviewCmd::UpdateOutputs {
            preview_enabled,
            preview_resolution,
            virtual_cameras,
        });
    }

    /// Push the dynamic virtual camera roster (add/rename/remove) to the macOS `CMIOExtension`.
    pub fn sync_virtual_cameras(&self, roster: Vec<VirtualCameraConfig>) {
        let _ = self.tx.send(PreviewCmd::SyncVirtualCameras(roster));
    }

    /// Live-toggle exclusive AVFoundation lock retention (`false` = Cooperative, `true` = Locked).
    pub fn set_lock_config(&self, lock_config: bool) {
        let _ = self.tx.send(PreviewCmd::SetLockConfig(lock_config));
    }

    /// Query current macOS `CMIOExtension` activation status.
    pub fn refresh_extension_status(&self) {
        let _ = self.tx.send(PreviewCmd::RefreshExtensionStatus);
    }

    /// Request macOS `OSSystemExtensionManager` activation of `NadirCameraExtension`.
    pub fn install_extension(&self) {
        let _ = self.tx.send(PreviewCmd::InstallExtension);
    }

    /// Stop live capture and release the camera device immediately.
    pub fn stop(&self) {
        let _ = self.tx.send(PreviewCmd::Stop);
    }

    /// Ask the preview worker thread to exit cleanly.
    pub fn shutdown(&self) {
        let _ = self.tx.send(PreviewCmd::Shutdown);
    }
}

/// Owning runtime guard for the dedicated `nadir-preview` capture OS thread.
pub struct PreviewRuntime {
    handle: PreviewHandle,
    thread: Option<JoinHandle<()>>,
}

impl PreviewRuntime {
    /// Spawn the idle capture/preview worker thread (does not open any camera until started).
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Mutex::new(SharedPreviewState {
            snapshot: PreviewSnapshot::default(),
        }));
        let worker_shared = Arc::clone(&shared);
        let worker_tx = tx.clone();
        let thread = std::thread::Builder::new()
            .name("nadir-preview".to_owned())
            .spawn(move || run_preview_worker(rx, worker_tx, worker_shared))
            .ok();

        let handle = PreviewHandle { tx, shared };
        Self { handle, thread }
    }

    /// Borrow a cloneable [`PreviewHandle`].
    pub fn handle(&self) -> PreviewHandle {
        self.handle.clone()
    }

    /// Stop any running preview and join the worker thread cleanly.
    pub fn shutdown(mut self) {
        self.handle.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for PreviewRuntime {
    fn drop(&mut self) {
        self.handle.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Prefer a physical OBSBOT / Tail 2 device when auto-selecting among available UVC devices.
pub fn pick_preferred_device(devices: &[String]) -> Option<String> {
    if let Some(d) = devices.iter().find(|n| {
        let lower = n.to_ascii_lowercase();
        (lower.contains("tail 2") || lower.contains("tail2"))
            && !lower.contains("virtual")
            && !lower.contains("nadir")
    }) {
        return Some(d.clone());
    }
    if let Some(d) = devices.iter().find(|n| {
        let lower = n.to_ascii_lowercase();
        lower.contains("obsbot") && !lower.contains("virtual")
    }) {
        return Some(d.clone());
    }
    if let Some(d) = devices
        .iter()
        .find(|n| n.to_ascii_lowercase().contains("obsbot"))
    {
        return Some(d.clone());
    }
    devices
        .iter()
        .find(|n| !n.to_ascii_lowercase().contains("nadir"))
        .or_else(|| devices.first())
        .cloned()
}

/// Build a deduplicated, ascending list of selectable preview resolutions combining
/// standard presets with device-advertised resolutions.
pub fn build_resolution_choices(supported: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = STANDARD_PREVIEW_RESOLUTIONS.to_vec();
    for &(w, h) in supported {
        if w >= 320 && h >= 180 && !out.contains(&(w, h)) {
            out.push((w, h));
        }
    }
    out.sort_by_key(|&(w, h)| (u64::from(w) * u64::from(h), w, h));
    out
}

/// Build a deduplicated, ascending list of selectable capture resolutions.
pub fn build_capture_resolution_choices(supported: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = STANDARD_CAPTURE_RESOLUTIONS.to_vec();
    for &(w, h) in supported {
        if w >= 640 && h >= 360 && !out.contains(&(w, h)) {
            out.push((w, h));
        }
    }
    out.sort_by_key(|&(w, h)| (u64::from(w) * u64::from(h), w, h));
    out
}

/// Short button label for a resolution pair (e.g. `"4K"`, `"1080p"`).
pub fn short_resolution_label(res: (u32, u32)) -> String {
    match res {
        (640, 360) => "360p".to_owned(),
        (1280, 720) => "720p".to_owned(),
        (1920, 1080) => "1080p".to_owned(),
        (2560, 1440) => "1440p".to_owned(),
        (3840, 2160) => "4K".to_owned(),
        (w, h) => format!("{w}×{h}"),
    }
}

/// Format a resolution option label (e.g. `"1280×720 (720p)"`).
pub fn format_resolution_label(res: Option<(u32, u32)>) -> String {
    match res {
        None => "Native".to_owned(),
        Some((640, 360)) => "360p (640×360)".to_owned(),
        Some((1280, 720)) => "720p (1280×720)".to_owned(),
        Some((1920, 1080)) => "1080p (1920×1080)".to_owned(),
        Some((2560, 1440)) => "1440p (2560×1440)".to_owned(),
        Some((3840, 2160)) => "4K (3840×2160)".to_owned(),
        Some((w, h)) => format!("{w}×{h}"),
    }
}

/// Unpack a possibly row-padded BGRA32 buffer into tightly packed `width * height * 4` bytes.
fn unpack_bgra_rows(raw: &[u8], width: u32, height: u32, stride: u32) -> Option<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w.checked_mul(4)?;
    let total_bytes = row_bytes.checked_mul(h)?;
    let effective_stride = if (stride as usize) >= row_bytes {
        stride as usize
    } else {
        row_bytes
    };
    if raw.len() < effective_stride.checked_mul(h.saturating_sub(1))? + row_bytes {
        return None;
    }
    if effective_stride == row_bytes && raw.len() >= total_bytes {
        return Some(raw[..total_bytes].to_vec());
    }
    let mut out = vec![0u8; total_bytes];
    for y in 0..h {
        let src_start = y * effective_stride;
        let dst_start = y * row_bytes;
        out[dst_start..dst_start + row_bytes]
            .copy_from_slice(&raw[src_start..src_start + row_bytes]);
    }
    Some(out)
}

/// Compute aspect-preserving target dimensions bounded by `(max_w, max_h)` without upscaling.
fn fit_downscale_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || (src_w <= max_w && src_h <= max_h) {
        return (src_w, src_h);
    }
    let scale = (f64::from(max_w) / f64::from(src_w)).min(f64::from(max_h) / f64::from(src_h));
    let dst_w = ((f64::from(src_w) * scale).round() as u32)
        .max(2)
        .min(max_w);
    let dst_h = ((f64::from(src_h) * scale).round() as u32)
        .max(2)
        .min(max_h);
    (dst_w, dst_h)
}

/// Fast bilinear downscale for packed 4-byte-per-pixel BGRA buffers (used by the `ccap-rs` fallback).
fn downscale_bgra(
    src: Vec<u8>,
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
) -> (Vec<u8>, u32, u32) {
    let (dst_w, dst_h) = fit_downscale_size(src_w, src_h, target_w, target_h);
    if dst_w == src_w && dst_h == src_h {
        return (src, src_w, src_h);
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let mut dst = vec![0u8; dw * dh * 4];

    let mut x_map: Vec<(usize, usize, u32)> = Vec::with_capacity(dw);
    for dx in 0..dw {
        let fx = ((dx as f64 + 0.5) * (sw as f64) / (dw as f64) - 0.5).clamp(0.0, (sw - 1) as f64);
        let x0 = fx.floor() as usize;
        let x1 = (x0 + 1).min(sw - 1);
        let wx = ((fx - x0 as f64) * 256.0).round() as u32;
        x_map.push((x0 * 4, x1 * 4, wx));
    }

    let src_row_stride = sw * 4;
    for dy in 0..dh {
        let fy = ((dy as f64 + 0.5) * (sh as f64) / (dh as f64) - 0.5).clamp(0.0, (sh - 1) as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = ((fy - y0 as f64) * 256.0).round() as u32;
        let inv_wy = 256 - wy;

        let row0 = &src[y0 * src_row_stride..(y0 + 1) * src_row_stride];
        let row1 = &src[y1 * src_row_stride..(y1 + 1) * src_row_stride];
        let dst_row = &mut dst[dy * dw * 4..(dy + 1) * dw * 4];

        for (dx, &(x0, x1, wx)) in x_map.iter().enumerate() {
            let inv_wx = 256 - wx;
            let out_off = dx * 4;
            for c in 0..4 {
                let top = u32::from(row0[x0 + c]) * inv_wx + u32::from(row0[x1 + c]) * wx;
                let bot = u32::from(row1[x0 + c]) * inv_wx + u32::from(row1[x1 + c]) * wx;
                let val = (top * inv_wy + bot * wy + 32_768) >> 16;
                dst_row[out_off + c] = val as u8;
            }
        }
    }

    (dst, dst_w, dst_h)
}

fn run_preview_worker(
    rx: mpsc::Receiver<PreviewCmd>,
    cmd_tx: mpsc::Sender<PreviewCmd>,
    shared: Arc<Mutex<SharedPreviewState>>,
) {
    #[cfg(target_os = "macos")]
    {
        if let Some(helper_path) = locate_helper_binary() {
            match MacCaptureHelper::spawn(&helper_path, Arc::clone(&shared), cmd_tx.clone()) {
                Ok(helper) => {
                    tracing::info!(
                        "using native macOS capture helper at {}",
                        helper_path.display()
                    );
                    run_macos_helper_worker(rx, cmd_tx, shared, helper, helper_path);
                    return;
                }
                Err(err) => {
                    tracing::warn!(
                        "native macOS capture helper failed to start, falling back to ccap-rs: {err}"
                    );
                    if let Ok(mut s) = shared.lock() {
                        s.snapshot.warning = Some(format!(
                            "Native macOS helper unavailable ({err}); using fallback preview"
                        ));
                        s.snapshot.meta_seq = s.snapshot.meta_seq.wrapping_add(1);
                    }
                }
            }
        }
    }
    drop(cmd_tx);
    run_ccap_worker(rx, shared);
}

#[cfg(target_os = "macos")]
fn respawn_macos_helper(
    helper: &mut MacCaptureHelper,
    helper_path: &std::path::Path,
    shared: &Arc<Mutex<SharedPreviewState>>,
    cmd_tx: &mpsc::Sender<PreviewCmd>,
    last_start: &mut Option<CaptureStartParams>,
    last_roster: Option<&[VirtualCameraConfig]>,
) -> Result<(), String> {
    let fresh = MacCaptureHelper::spawn(helper_path, Arc::clone(shared), cmd_tx.clone())?;
    // Replace and shut down the old helper before restarting capture so AVFoundation locks release cleanly.
    let old = std::mem::replace(helper, fresh);
    old.shutdown();

    let _ = helper.list_devices();
    if let Some(roster) = last_roster {
        let _ = helper.sync_virtual_cameras(roster);
    }
    let _ = helper.extension_status();
    if let Some(params) = last_start.as_ref()
        && let Err(err) = helper.start(params)
    {
        *last_start = None;
        return Err(err);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn run_macos_helper_worker(
    rx: mpsc::Receiver<PreviewCmd>,
    cmd_tx: mpsc::Sender<PreviewCmd>,
    shared: Arc<Mutex<SharedPreviewState>>,
    mut helper: MacCaptureHelper,
    helper_path: std::path::PathBuf,
) {
    let mut last_start: Option<CaptureStartParams> = None;
    let mut last_roster: Option<Vec<VirtualCameraConfig>> = None;
    let mut last_auto_ext_respawn: Option<Instant> = None;
    let mut ext_discovery_retries: u8 = 0;

    loop {
        let cmd = if ext_discovery_retries > 0 {
            match rx.recv_timeout(Duration::from_millis(1500)) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let count = shared
                        .lock()
                        .ok()
                        .map(|s| s.snapshot.extension_status.registered_device_count)
                        .unwrap_or(0);
                    if count > 0 {
                        ext_discovery_retries = 0;
                        if let Some(roster) = last_roster.as_deref() {
                            let _ = helper.sync_virtual_cameras(roster);
                        }
                    } else {
                        ext_discovery_retries = ext_discovery_retries.saturating_sub(1);
                        let _ = helper.extension_status();
                        if let Some(roster) = last_roster.as_deref() {
                            let _ = helper.sync_virtual_cameras(roster);
                        }
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(cmd) => cmd,
                Err(_) => break,
            }
        };

        // Drop stale saved start params if the previous start failed asynchronously.
        if let Ok(s) = shared.lock()
            && !s.snapshot.running
            && s.snapshot.error.is_some()
        {
            last_start = None;
        }

        let mut already_respawned = false;
        let res = match &cmd {
            PreviewCmd::Shutdown => {
                helper.shutdown();
                return;
            }
            PreviewCmd::RefreshDevices => helper.list_devices(),
            PreviewCmd::Start(params) => {
                last_start = Some(params.clone());
                last_roster = Some(params.virtual_cameras.clone());
                if let Ok(mut s) = shared.lock() {
                    s.snapshot.capture_resolution = params.capture_resolution;
                    s.snapshot.target_fps = params.capture_fps;
                    s.snapshot.lock_capture_config = params.lock_config;
                    s.snapshot.target_resolution = params.preview_resolution;
                    s.snapshot.error = None;
                    s.snapshot.meta_seq = s.snapshot.meta_seq.wrapping_add(1);
                }
                helper.start(params)
            }
            PreviewCmd::UpdateOutputs {
                preview_enabled,
                preview_resolution,
                virtual_cameras,
            } => {
                last_roster = Some(virtual_cameras.clone());
                if let Some(params) = last_start.as_mut() {
                    params.preview_enabled = *preview_enabled;
                    params.preview_resolution = *preview_resolution;
                    params.virtual_cameras = virtual_cameras.clone();
                }
                if let Ok(mut s) = shared.lock() {
                    s.snapshot.target_resolution = *preview_resolution;
                    if !*preview_enabled {
                        s.snapshot.latest_frame = None;
                    }
                    s.snapshot.meta_seq = s.snapshot.meta_seq.wrapping_add(1);
                }
                helper.update_outputs(*preview_enabled, *preview_resolution, virtual_cameras)
            }
            PreviewCmd::SyncVirtualCameras(roster) => {
                last_roster = Some(roster.clone());
                if let Some(params) = last_start.as_mut() {
                    params.virtual_cameras = roster.clone();
                }
                helper.sync_virtual_cameras(roster)
            }
            PreviewCmd::SetLockConfig(lock_config) => {
                if let Some(params) = last_start.as_mut() {
                    params.lock_config = *lock_config;
                }
                if let Ok(mut s) = shared.lock() {
                    s.snapshot.lock_capture_config = *lock_config;
                    s.snapshot.meta_seq = s.snapshot.meta_seq.wrapping_add(1);
                }
                helper.set_lock_config(*lock_config)
            }
            PreviewCmd::RefreshExtensionStatus => {
                // CoreMediaIO inside an already-running helper may not discover a newly approved
                // CMIOExtension until the helper process respawns. Never kill the helper while
                // activation or System Settings approval is pending.
                let should_respawn = shared.lock().ok().is_some_and(|s| {
                    s.snapshot.extension_status.registered_device_count == 0
                        && !matches!(
                            s.snapshot.extension_status.state,
                            ExtensionState::Installing | ExtensionState::NeedsApproval
                        )
                });
                if should_respawn {
                    tracing::info!(
                        "respawning macOS capture helper to refresh CoreMediaIO extension discovery"
                    );
                    already_respawned = true;
                    ext_discovery_retries = 2;
                    respawn_macos_helper(
                        &mut helper,
                        &helper_path,
                        &shared,
                        &cmd_tx,
                        &mut last_start,
                        last_roster.as_deref(),
                    )
                } else {
                    helper.extension_status()
                }
            }
            PreviewCmd::RespawnForExtension => {
                let on_cooldown =
                    last_auto_ext_respawn.is_some_and(|t| t.elapsed() < Duration::from_secs(3));
                if on_cooldown {
                    ext_discovery_retries = ext_discovery_retries.max(3);
                    Ok(())
                } else {
                    tracing::info!(
                        "extension activated; respawning macOS capture helper so CoreMediaIO discovers virtual cameras"
                    );
                    last_auto_ext_respawn = Some(Instant::now());
                    already_respawned = true;
                    ext_discovery_retries = 3;
                    if let Ok(mut s) = shared.lock() {
                        s.snapshot.extension_status.state = ExtensionState::Installing;
                        s.snapshot.extension_status.message =
                            Some("Activating virtual camera extension…".to_owned());
                        s.snapshot.meta_seq = s.snapshot.meta_seq.wrapping_add(1);
                    }
                    respawn_macos_helper(
                        &mut helper,
                        &helper_path,
                        &shared,
                        &cmd_tx,
                        &mut last_start,
                        last_roster.as_deref(),
                    )
                }
            }
            PreviewCmd::InstallExtension => {
                ext_discovery_retries = 0;
                helper.install_extension()
            }
            PreviewCmd::Stop => {
                last_start = None;
                if let Ok(mut s) = shared.lock() {
                    s.snapshot.running = false;
                    s.snapshot.fps = 0.0;
                    s.snapshot.lock_state = CaptureLockState::Idle;
                    s.snapshot.latest_frame = None;
                    s.snapshot.source_resolution = None;
                    s.snapshot.render_resolution = None;
                    s.snapshot.active_virtual_cameras.clear();
                    s.snapshot.meta_seq = s.snapshot.meta_seq.wrapping_add(1);
                }
                helper.stop()
            }
        };
        if let Err(err) = res {
            if already_respawned {
                if let Ok(mut s) = shared.lock() {
                    s.snapshot.error = Some(err);
                    s.snapshot.meta_seq = s.snapshot.meta_seq.wrapping_add(1);
                }
                continue;
            }
            tracing::warn!("macOS capture helper command failed ({err}); attempting respawn");
            match MacCaptureHelper::spawn(&helper_path, Arc::clone(&shared), cmd_tx.clone()) {
                Ok(fresh) => {
                    let old = std::mem::replace(&mut helper, fresh);
                    old.shutdown();
                    if let Some(roster) = last_roster.as_deref() {
                        let _ = helper.sync_virtual_cameras(roster);
                    }
                    let retry = match &cmd {
                        PreviewCmd::RefreshDevices => helper.list_devices(),
                        PreviewCmd::Start(params) => helper.start(params),
                        PreviewCmd::UpdateOutputs {
                            preview_enabled,
                            preview_resolution,
                            virtual_cameras,
                        } => helper.update_outputs(
                            *preview_enabled,
                            *preview_resolution,
                            virtual_cameras,
                        ),
                        PreviewCmd::SyncVirtualCameras(roster) => {
                            helper.sync_virtual_cameras(roster)
                        }
                        PreviewCmd::SetLockConfig(lock) => helper.set_lock_config(*lock),
                        PreviewCmd::RefreshExtensionStatus | PreviewCmd::RespawnForExtension => {
                            helper.extension_status()
                        }
                        PreviewCmd::InstallExtension => helper.install_extension(),
                        PreviewCmd::Stop => helper.stop(),
                        PreviewCmd::Shutdown => Ok(()),
                    };
                    if let Err(retry_err) = retry
                        && let Ok(mut s) = shared.lock()
                    {
                        s.snapshot.error = Some(retry_err);
                        s.snapshot.meta_seq = s.snapshot.meta_seq.wrapping_add(1);
                    }
                }
                Err(spawn_err) => {
                    if let Ok(mut s) = shared.lock() {
                        s.snapshot.error = Some(format!("{err} (respawn failed: {spawn_err})"));
                        s.snapshot.meta_seq = s.snapshot.meta_seq.wrapping_add(1);
                    }
                }
            }
        }
    }
    helper.shutdown();
}

fn push_frame_to_shared(
    shared: &Arc<Mutex<SharedPreviewState>>,
    image: Arc<RenderImage>,
    src_res: (u32, u32),
    render_res: (u32, u32),
    fps: f32,
) {
    if let Ok(mut state) = shared.lock() {
        state.snapshot.latest_frame = Some(image);
        state.snapshot.source_resolution = Some(src_res);
        state.snapshot.render_resolution = Some(render_res);
        state.snapshot.fps = fps;
        state.snapshot.frame_seq = state.snapshot.frame_seq.wrapping_add(1);
        state.snapshot.error = None;
    }
}

fn stop_active_provider(
    provider: &mut Option<Provider>,
    shared: &Arc<Mutex<SharedPreviewState>>,
    clear_frame: bool,
) {
    if let Some(mut p) = provider.take() {
        let _ = p.stop();
    }
    if let Ok(mut state) = shared.lock() {
        state.snapshot.running = false;
        state.snapshot.fps = 0.0;
        state.snapshot.lock_state = CaptureLockState::Idle;
        if clear_frame {
            state.snapshot.latest_frame = None;
        }
        state.snapshot.meta_seq = state.snapshot.meta_seq.wrapping_add(1);
    }
}

fn refresh_device_list_ccap(shared: &Arc<Mutex<SharedPreviewState>>) -> Vec<String> {
    let devices = Provider::new()
        .and_then(|p| p.list_devices())
        .unwrap_or_default();
    if let Ok(mut state) = shared.lock() {
        state.snapshot.devices = devices.clone();
        let still_present = state
            .snapshot
            .selected_device
            .as_ref()
            .is_some_and(|d| devices.contains(d));
        if !still_present {
            state.snapshot.selected_device = pick_preferred_device(&devices);
        }
        state.snapshot.meta_seq = state.snapshot.meta_seq.wrapping_add(1);
    }
    devices
}

fn format_capture_error(
    context: &str,
    err: impl std::fmt::Display,
    last_ccap_error: &Arc<Mutex<Option<String>>>,
) -> String {
    let detail = last_ccap_error
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default();
    if detail.to_ascii_lowercase().contains("not authorized") {
        return "Camera access not authorized — grant Camera permission in System Settings > Privacy & Security > Camera (or launch Nadir.app)".to_owned();
    }
    if !detail.is_empty() {
        format!("{context}: {detail} ({err})")
    } else {
        format!("{context}: {err}")
    }
}

fn open_provider_ccap(
    params: &CaptureStartParams,
    shared: &Arc<Mutex<SharedPreviewState>>,
    last_ccap_error: &Arc<Mutex<Option<String>>>,
) -> Result<Provider, String> {
    if let Ok(mut guard) = last_ccap_error.lock() {
        *guard = None;
    }
    let devices = refresh_device_list_ccap(shared);
    let chosen = params
        .device
        .as_ref()
        .filter(|d| !d.trim().is_empty())
        .cloned()
        .or_else(|| pick_preferred_device(&devices));

    let Some(device_name) = chosen else {
        return Err("No local UVC camera devices found".to_owned());
    };

    let mut provider =
        Provider::new().map_err(|e| format!("failed to create capture provider: {e}"))?;
    provider
        .set_pixel_format(PixelFormat::Bgra32)
        .map_err(|e| format!("failed to set BGRA32 output format: {e}"))?;
    if let Some((w, h)) = params.capture_resolution.or(params.preview_resolution) {
        let _ = provider.set_resolution(w, h);
    }
    provider
        .open_device(Some(&device_name), false)
        .map_err(|e| {
            format_capture_error(
                &format!("failed to open camera {device_name:?}"),
                e,
                last_ccap_error,
            )
        })?;
    let _ = provider.set_pixel_format(PixelFormat::Bgra32);

    let supported_resolutions: Vec<(u32, u32)> = provider
        .device_info()
        .map(|info| {
            info.supported_resolutions
                .into_iter()
                .map(|r| (r.width, r.height))
                .collect()
        })
        .unwrap_or_default();

    provider.start().map_err(|e| {
        format_capture_error(
            &format!("failed to start capture on {device_name:?}"),
            e,
            last_ccap_error,
        )
    })?;

    if let Ok(mut state) = shared.lock() {
        state.snapshot.running = true;
        state.snapshot.selected_device = Some(device_name);
        state.snapshot.supported_resolutions = supported_resolutions;
        state.snapshot.capture_resolution = params.capture_resolution;
        state.snapshot.target_fps = params.capture_fps;
        state.snapshot.lock_capture_config = params.lock_config;
        state.snapshot.target_resolution = params.preview_resolution;
        state.snapshot.lock_state = CaptureLockState::Cooperative;
        state.snapshot.error = None;
        state.snapshot.meta_seq = state.snapshot.meta_seq.wrapping_add(1);
    }

    Ok(provider)
}

fn run_ccap_worker(rx: mpsc::Receiver<PreviewCmd>, shared: Arc<Mutex<SharedPreviewState>>) {
    let last_ccap_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let err_slot = Arc::clone(&last_ccap_error);
    Provider::set_global_error_callback(move |_code, msg| {
        if let Ok(mut guard) = err_slot.lock() {
            let already_auth = guard
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains("not authorized"));
            if !already_auth {
                *guard = Some(msg.to_owned());
            }
        }
    });

    let mut provider: Option<Provider> = None;
    let mut target_res: Option<(u32, u32)> = Some((1280, 720));
    let mut fps_window_start = Instant::now();
    let mut fps_frames: u32 = 0;
    let mut measured_fps: f32 = 0.0;

    loop {
        let pending_cmd = if provider.is_none() {
            match rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            }
        } else {
            match rx.try_recv() {
                Ok(cmd) => Some(cmd),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        };

        if let Some(cmd) = pending_cmd {
            match cmd {
                PreviewCmd::Shutdown => {
                    stop_active_provider(&mut provider, &shared, true);
                    break;
                }
                PreviewCmd::RefreshDevices => {
                    refresh_device_list_ccap(&shared);
                }
                PreviewCmd::Stop => {
                    stop_active_provider(&mut provider, &shared, true);
                }
                PreviewCmd::Start(params) => {
                    stop_active_provider(&mut provider, &shared, false);
                    target_res = params.preview_resolution;
                    fps_window_start = Instant::now();
                    fps_frames = 0;
                    measured_fps = 0.0;
                    match open_provider_ccap(&params, &shared, &last_ccap_error) {
                        Ok(p) => provider = Some(p),
                        Err(err) => {
                            tracing::warn!("preview start failed: {err}");
                            if let Ok(mut state) = shared.lock() {
                                state.snapshot.running = false;
                                state.snapshot.target_resolution = params.preview_resolution;
                                state.snapshot.error = Some(err);
                                state.snapshot.meta_seq = state.snapshot.meta_seq.wrapping_add(1);
                            }
                        }
                    }
                }
                PreviewCmd::UpdateOutputs {
                    preview_resolution, ..
                } => {
                    target_res = preview_resolution;
                    if let Ok(mut state) = shared.lock() {
                        state.snapshot.target_resolution = preview_resolution;
                        state.snapshot.meta_seq = state.snapshot.meta_seq.wrapping_add(1);
                    }
                }
                PreviewCmd::SetLockConfig(lock_config) => {
                    if let Ok(mut state) = shared.lock() {
                        state.snapshot.lock_capture_config = lock_config;
                        state.snapshot.meta_seq = state.snapshot.meta_seq.wrapping_add(1);
                    }
                }
                PreviewCmd::SyncVirtualCameras(_)
                | PreviewCmd::RefreshExtensionStatus
                | PreviewCmd::RespawnForExtension => {}
                PreviewCmd::InstallExtension => {
                    if let Ok(mut state) = shared.lock() {
                        state.snapshot.extension_status = ExtensionStatus {
                            state: ExtensionState::NotInstalled,
                            message: Some(
                                "Build and launch Nadir.app (via macos/package.sh) to activate virtual cameras"
                                    .to_owned(),
                            ),
                            registered_device_count: 0,
                        };
                        state.snapshot.meta_seq = state.snapshot.meta_seq.wrapping_add(1);
                    }
                }
            }
            continue;
        }

        let Some(active) = provider.as_mut() else {
            continue;
        };

        match active.grab_frame(120) {
            Ok(Some(frame)) => {
                let src_w = frame.width();
                let src_h = frame.height();
                if src_w == 0 || src_h == 0 {
                    continue;
                }
                let stride = frame.info().map(|i| i.strides[0]).unwrap_or(src_w * 4);
                let Ok(raw) = frame.data() else {
                    continue;
                };
                let Some(packed) = unpack_bgra_rows(raw, src_w, src_h, stride) else {
                    continue;
                };

                let (final_bytes, render_w, render_h) = match target_res {
                    Some((tw, th)) => downscale_bgra(packed, src_w, src_h, tw, th),
                    None => (packed, src_w, src_h),
                };

                let Some(rgba_buf) = RgbaImage::from_raw(render_w, render_h, final_bytes) else {
                    continue;
                };
                let render_image = Arc::new(RenderImage::new(vec![Frame::new(rgba_buf)]));

                fps_frames += 1;
                let elapsed = fps_window_start.elapsed();
                if elapsed >= Duration::from_millis(500) {
                    measured_fps = (fps_frames as f32) / elapsed.as_secs_f32();
                    fps_window_start = Instant::now();
                    fps_frames = 0;
                }

                push_frame_to_shared(
                    &shared,
                    render_image,
                    (src_w, src_h),
                    (render_w, render_h),
                    measured_fps,
                );
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!("preview grab_frame failed: {err}");
                if let Ok(mut state) = shared.lock() {
                    state.snapshot.error = Some(format!("Capture interrupted: {err}"));
                }
                stop_active_provider(&mut provider, &shared, false);
            }
        }
    }
    Provider::clear_error_callback();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_tail2_then_obsbot_then_first_device() {
        let list = vec![
            "FaceTime HD Camera".to_owned(),
            "Nadir Camera 1".to_owned(),
            "OBS Virtual Camera".to_owned(),
            "OBSBOT Tail 2 Camera".to_owned(),
        ];
        assert_eq!(
            pick_preferred_device(&list),
            Some("OBSBOT Tail 2 Camera".to_owned())
        );

        let fallback = vec![
            "Nadir Camera 1".to_owned(),
            "FaceTime HD Camera".to_owned(),
            "OBSBOT Tiny".to_owned(),
        ];
        assert_eq!(
            pick_preferred_device(&fallback),
            Some("OBSBOT Tiny".to_owned())
        );

        assert_eq!(pick_preferred_device(&[]), None);
    }

    #[test]
    fn unpack_bgra_strips_row_padding() {
        let raw = vec![
            1, 2, 3, 255, 4, 5, 6, 255, 99, 99, 99, 99, // row 0 + pad
            7, 8, 9, 255, 10, 11, 12, 255, 88, 88, 88, 88, // row 1 + pad
        ];
        let packed = unpack_bgra_rows(&raw, 2, 2, 12).unwrap();
        assert_eq!(
            packed,
            vec![
                1, 2, 3, 255, 4, 5, 6, 255, //
                7, 8, 9, 255, 10, 11, 12, 255,
            ]
        );
    }

    #[test]
    fn downscale_preserves_aspect_and_never_upscales() {
        assert_eq!(fit_downscale_size(3840, 2160, 1280, 720), (1280, 720));
        assert_eq!(fit_downscale_size(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(fit_downscale_size(1080, 1920, 1280, 720), (405, 720));

        let mut src = Vec::with_capacity(4 * 4 * 4);
        for _ in 0..16 {
            src.extend_from_slice(&[10, 20, 30, 255]);
        }
        let (out, w, h) = downscale_bgra(src, 4, 4, 2, 2);
        assert_eq!((w, h), (2, 2));
        assert_eq!(out.len(), 2 * 2 * 4);
        for px in out.as_chunks::<4>().0 {
            assert_eq!(px, &[10, 20, 30, 255]);
        }
    }

    #[test]
    fn resolution_choices_merge_dedup_and_sort() {
        let choices = build_resolution_choices(&[(1920, 1080), (1600, 900), (100, 100)]);
        assert!(choices.contains(&(1600, 900)));
        assert!(!choices.contains(&(100, 100)));
        assert_eq!(choices.iter().filter(|&&r| r == (1920, 1080)).count(), 1);
        assert_eq!(choices.first(), Some(&(640, 360)));
        assert_eq!(choices.last(), Some(&(3840, 2160)));
    }

    #[test]
    fn capture_resolutions_and_labels_format_cleanly() {
        let choices = build_capture_resolution_choices(&[(3840, 2160), (320, 240)]);
        assert!(!choices.contains(&(320, 240)));
        assert_eq!(choices.last(), Some(&(3840, 2160)));
        assert_eq!(short_resolution_label((3840, 2160)), "4K");
        assert_eq!(short_resolution_label((1920, 1080)), "1080p");
        assert_eq!(CaptureLockState::Cooperative.short_label(), "Cooperative");
        assert_eq!(
            CaptureLockState::ExternalLock.short_label(),
            "External Lock"
        );
    }
}
