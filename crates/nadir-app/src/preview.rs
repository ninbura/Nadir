//! Cooperative hardware-accelerated UVC live camera preview worker for `nadir-app`.
//!
//! Uses `ccap-rs` (AVFoundation + Apple Accelerate/CoreVideo on macOS, DirectShow on Windows,
//! V4L2 on Linux) on a dedicated background OS thread so capture never blocks GPUI or Tokio.
//! On macOS, `ccap-rs` degrades gracefully when another app (such as OBS) holds the exclusive
//! AVFoundation device configuration lock, and this worker downscales to the user's selected
//! preview render resolution when the underlying hardware feed is locked higher.

use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ccap::{PixelFormat, Provider};
use gpui_kit::RenderImage;
use image::{Frame, RgbaImage};

/// Standard selectable preview render resolutions (width × height).
pub const STANDARD_PREVIEW_RESOLUTIONS: [(u32, u32); 5] = [
    (640, 360),
    (1280, 720),
    (1920, 1080),
    (2560, 1440),
    (3840, 2160),
];

/// Snapshot of live preview status and the latest decoded frame.
#[derive(Clone)]
pub struct PreviewSnapshot {
    /// Whether live capture is currently running.
    pub running: bool,
    /// Discovered local UVC / video capture device names.
    pub devices: Vec<String>,
    /// Currently selected device name, if any.
    pub selected_device: Option<String>,
    /// Resolutions advertised by the opened device (empty before first open).
    pub supported_resolutions: Vec<(u32, u32)>,
    /// User-selected target render resolution (`None` = Native / Auto).
    pub target_resolution: Option<(u32, u32)>,
    /// Actual resolution delivered by the capture device.
    pub source_resolution: Option<(u32, u32)>,
    /// Actual resolution rendered to GPUI after optional preview downscaling.
    pub render_resolution: Option<(u32, u32)>,
    /// Measured preview frame rate.
    pub fps: f32,
    /// Monotonic frame counter incremented on every delivered frame.
    pub frame_seq: u64,
    /// Latest BGRA [`RenderImage`] ready for `gpui::img(...)`.
    pub latest_frame: Option<Arc<RenderImage>>,
    /// Last capture/open error, if any.
    pub error: Option<String>,
}

impl Default for PreviewSnapshot {
    fn default() -> Self {
        Self {
            running: false,
            devices: Vec::new(),
            selected_device: None,
            supported_resolutions: Vec::new(),
            target_resolution: Some((1280, 720)),
            source_resolution: None,
            render_resolution: None,
            fps: 0.0,
            frame_seq: 0,
            latest_frame: None,
            error: None,
        }
    }
}

enum PreviewCmd {
    RefreshDevices,
    Start {
        device: Option<String>,
        target_resolution: Option<(u32, u32)>,
    },
    Stop,
    Shutdown,
}

struct SharedPreviewState {
    snapshot: PreviewSnapshot,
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

    /// Start (or restart with new device/resolution) live UVC camera preview.
    pub fn start(&self, device: Option<String>, target_resolution: Option<(u32, u32)>) {
        let _ = self.tx.send(PreviewCmd::Start {
            device,
            target_resolution,
        });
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
    /// Spawn the idle preview worker thread (does not open any camera until [`PreviewHandle::start`]).
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Mutex::new(SharedPreviewState {
            snapshot: PreviewSnapshot::default(),
        }));
        let worker_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("nadir-preview".to_owned())
            .spawn(move || run_preview_worker(rx, worker_shared))
            .ok();

        let handle = PreviewHandle { tx, shared };
        // Keep AVFoundation / UVC untouched until the user opens or refreshes live preview.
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
        (lower.contains("tail 2") || lower.contains("tail2")) && !lower.contains("virtual")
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
    devices.first().cloned()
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

/// Fast bilinear downscale for packed 4-byte-per-pixel BGRA buffers.
///
/// Keeps preview rendering lightweight when another app (like OBS) has locked the UVC hardware
/// format to 4K while the user selected a 720p or 1080p preview resolution.
fn downscale_bgra(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
) -> (Vec<u8>, u32, u32) {
    let (dst_w, dst_h) = fit_downscale_size(src_w, src_h, target_w, target_h);
    if dst_w == src_w && dst_h == src_h {
        return (src.to_vec(), src_w, src_h);
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let mut dst = vec![0u8; dw * dh * 4];

    // Precompute source X coordinates and 8-bit fractional weights for speed.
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
        if clear_frame {
            state.snapshot.latest_frame = None;
        }
    }
}

fn refresh_device_list(shared: &Arc<Mutex<SharedPreviewState>>) -> Vec<String> {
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

fn open_provider(
    requested_device: Option<String>,
    target_resolution: Option<(u32, u32)>,
    shared: &Arc<Mutex<SharedPreviewState>>,
    last_ccap_error: &Arc<Mutex<Option<String>>>,
) -> Result<Provider, String> {
    if let Ok(mut guard) = last_ccap_error.lock() {
        *guard = None;
    }
    let devices = refresh_device_list(shared);
    let chosen = requested_device
        .filter(|d| !d.trim().is_empty())
        .or_else(|| pick_preferred_device(&devices));

    let Some(device_name) = chosen else {
        return Err("No local UVC camera devices found".to_owned());
    };

    let mut provider =
        Provider::new().map_err(|e| format!("failed to create capture provider: {e}"))?;
    provider
        .set_pixel_format(PixelFormat::Bgra32)
        .map_err(|e| format!("failed to set BGRA32 output format: {e}"))?;
    if let Some((w, h)) = target_resolution {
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
    // `ccap-rs` recreates the underlying provider handle inside `open_device(Some(_), _)`,
    // so reapply BGRA32 output format afterwards (keeps Windows/Linux consistent with macOS).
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
        state.snapshot.target_resolution = target_resolution;
        state.snapshot.error = None;
    }

    Ok(provider)
}

fn run_preview_worker(rx: mpsc::Receiver<PreviewCmd>, shared: Arc<Mutex<SharedPreviewState>>) {
    let last_ccap_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let err_slot = Arc::clone(&last_ccap_error);
    Provider::set_global_error_callback(move |_code, msg| {
        if let Ok(mut guard) = err_slot.lock() {
            // Preserve an authorization failure instead of letting follow-up errors overwrite it.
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
        // When idle, block until a command arrives (zero CPU usage).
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
                    refresh_device_list(&shared);
                }
                PreviewCmd::Stop => {
                    stop_active_provider(&mut provider, &shared, false);
                }
                PreviewCmd::Start {
                    device,
                    target_resolution,
                } => {
                    stop_active_provider(&mut provider, &shared, false);
                    target_res = target_resolution;
                    fps_window_start = Instant::now();
                    fps_frames = 0;
                    measured_fps = 0.0;
                    match open_provider(device, target_resolution, &shared, &last_ccap_error) {
                        Ok(p) => provider = Some(p),
                        Err(err) => {
                            tracing::warn!("preview start failed: {err}");
                            if let Ok(mut state) = shared.lock() {
                                state.snapshot.running = false;
                                state.snapshot.target_resolution = target_resolution;
                                state.snapshot.error = Some(err);
                            }
                        }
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
                    Some((tw, th)) => downscale_bgra(&packed, src_w, src_h, tw, th),
                    None => (packed, src_w, src_h),
                };

                let Some(rgba_buf) = RgbaImage::from_raw(render_w, render_h, final_bytes) else {
                    continue;
                };
                // GPUI RenderImage expects BGRA byte order stored inside `image::Frame(RgbaImage)`.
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
            "OBS Virtual Camera".to_owned(),
            "OBSBOT Tail 2 Camera".to_owned(),
        ];
        assert_eq!(
            pick_preferred_device(&list),
            Some("OBSBOT Tail 2 Camera".to_owned())
        );

        let fallback = vec!["FaceTime HD Camera".to_owned(), "OBSBOT Tiny".to_owned()];
        assert_eq!(
            pick_preferred_device(&fallback),
            Some("OBSBOT Tiny".to_owned())
        );

        assert_eq!(pick_preferred_device(&[]), None);
    }

    #[test]
    fn unpack_bgra_strips_row_padding() {
        // 2x2 BGRA image with stride = 12 bytes (4 bytes padding per row).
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

        // Solid BGRA color downscale stays exact.
        let mut src = Vec::with_capacity(4 * 4 * 4);
        for _ in 0..16 {
            src.extend_from_slice(&[10, 20, 30, 255]);
        }
        let (out, w, h) = downscale_bgra(&src, 4, 4, 2, 2);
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
}
