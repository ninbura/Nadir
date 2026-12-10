//! Safe Rust IPC bridge to the bundled native macOS Swift helper (`nadir-mac-capture`).
//!
//! Keeps `nadir-app` 100% free of `unsafe` (`unsafe_code = "forbid"`) while delegating
//! AVFoundation cooperative 4K/locked-FPS capture, VideoToolbox hardware scaling,
//! CoreMediaIO multi-virtual-camera sink publishing, and `OSSystemExtensionManager`
//! lifecycle calls to native macOS frameworks.

#![cfg(target_os = "macos")]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use gpui_kit::RenderImage;
use image::{Frame, RgbaImage};
use nadir_core::VirtualCameraConfig;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::preview::{
    CaptureLockState, CaptureModeInfo, CaptureStartParams, ExtensionState, ExtensionStatus,
    PreviewCmd, SharedPreviewState, pick_preferred_device,
};

const FRAME_MAGIC: u32 = 0x4E44_5246; // "NDRF"
const MAX_FRAME_BYTES: usize = 3840 * 2160 * 4 * 2;
/// macOS `sockaddr_un.sun_path` is 104 bytes including the trailing NUL byte.
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireVirtualCameraTarget<'a> {
    id: String,
    source_stream_id: String,
    sink_stream_id: String,
    name: &'a str,
    enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_resolution: Option<[u32; 2]>,
    constant_fps: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireRosterEntry<'a> {
    id: String,
    source_stream_id: String,
    sink_stream_id: String,
    name: &'a str,
    constant_fps: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireCommand<'a> {
    cmd: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capture_resolution: Option<[u32; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capture_fps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lock_config: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview_resolution: Option<[u32; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clear_preview_resolution: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    virtual_cameras: Option<Vec<WireVirtualCameraTarget<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    roster: Option<Vec<WireRosterEntry<'a>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireDeviceMode {
    width: u32,
    height: u32,
    min_fps: f32,
    max_fps: f32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireDeviceInfo {
    name: String,
    #[allow(dead_code)]
    unique_id: String,
    is_virtual: bool,
    modes: Vec<WireDeviceMode>,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum WireEvent {
    Devices {
        devices: Vec<WireDeviceInfo>,
    },
    #[serde(rename_all = "camelCase")]
    Status {
        running: bool,
        device: Option<String>,
        source_width: Option<u32>,
        source_height: Option<u32>,
        source_pixel_format: Option<String>,
        configured_fps: Option<f32>,
        measured_fps: f32,
        lock_state: String,
        external_change: bool,
        warning: Option<String>,
        error: Option<String>,
        active_virtual_cameras: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    ExtensionStatus {
        state: String,
        message: Option<String>,
        registered_device_count: usize,
    },
}

/// Build a short, private (`0700`) Unix socket path guaranteed to fit inside macOS's 104-byte
/// `sockaddr_un.sun_path` limit (macOS `$TMPDIR` under `/var/folders/.../T/` can exceed 49 bytes).
fn build_frame_socket_path() -> Result<(PathBuf, PathBuf), String> {
    let tag = &Uuid::new_v4().simple().to_string()[..8];
    let dir = PathBuf::from(format!("/tmp/nadir-ipc-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| {
        format!(
            "failed to create private IPC directory {}: {e}",
            dir.display()
        )
    })?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| {
        format!(
            "failed to chmod private IPC directory {}: {e}",
            dir.display()
        )
    })?;
    let sock = dir.join("f.sock");
    let len = sock.as_os_str().as_encoded_bytes().len();
    if len > MAX_UNIX_SOCKET_PATH_BYTES {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(format!(
            "preview socket path too long ({len} > {MAX_UNIX_SOCKET_PATH_BYTES} bytes)"
        ));
    }
    Ok((dir, sock))
}

/// Locate the bundled `nadir-mac-capture` Swift helper binary, if built/packaged.
pub fn locate_helper_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("NADIR_MAC_CAPTURE_BIN") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        // Bundled inside Nadir.app/Contents/MacOS/nadir-mac-capture
        let sibling = dir.join("nadir-mac-capture");
        if sibling.is_file() {
            return Some(sibling);
        }
        // Local dev builds via `macos/package.sh` or `target/macos/nadir-mac-capture`
        for candidate in [
            dir.join("../macos/nadir-mac-capture"),
            dir.join("../../macos/nadir-mac-capture"),
            dir.join("../Nadir.app/Contents/MacOS/nadir-mac-capture"),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Running handle to the child `nadir-mac-capture` Swift process.
pub struct MacCaptureHelper {
    child: Child,
    stdin: Option<ChildStdin>,
    socket_dir: PathBuf,
    socket_path: PathBuf,
    stop_flag: Arc<AtomicBool>,
    already_shutdown: bool,
    stdout_thread: Option<JoinHandle<()>>,
    frame_thread: Option<JoinHandle<()>>,
}

impl MacCaptureHelper {
    /// Spawn `nadir-mac-capture` wired to `shared` preview state.
    pub(crate) fn spawn(
        helper_path: &Path,
        shared: Arc<Mutex<SharedPreviewState>>,
        cmd_tx: mpsc::Sender<PreviewCmd>,
    ) -> Result<Self, String> {
        let (socket_dir, socket_path) = build_frame_socket_path()?;
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            let _ = std::fs::remove_dir_all(&socket_dir);
            format!("failed to bind preview frame socket: {e}")
        })?;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
        let _ = listener.set_nonblocking(true);

        let mut child = Command::new(helper_path)
            .arg("--frame-socket")
            .arg(&socket_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                let _ = std::fs::remove_dir_all(&socket_dir);
                format!("failed to spawn {}: {e}", helper_path.display())
            })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "nadir-mac-capture stdin unavailable".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "nadir-mac-capture stdout unavailable".to_owned())?;

        let stop_flag = Arc::new(AtomicBool::new(false));

        let shared_events = Arc::clone(&shared);
        let stop_events = Arc::clone(&stop_flag);
        let stdout_thread = std::thread::Builder::new()
            .name("nadir-mac-events".to_owned())
            .spawn(move || read_event_loop(stdout, shared_events, stop_events, cmd_tx))
            .ok();

        let shared_frames = Arc::clone(&shared);
        let stop_frames = Arc::clone(&stop_flag);
        let frame_thread = std::thread::Builder::new()
            .name("nadir-mac-frames".to_owned())
            .spawn(move || read_frame_socket_loop(listener, shared_frames, stop_frames))
            .ok();

        if let Ok(mut s) = shared.lock() {
            s.snapshot.using_native_mac_helper = true;
            s.snapshot.meta_seq = s.snapshot.meta_seq.wrapping_add(1);
        }

        Ok(Self {
            child,
            stdin: Some(stdin),
            socket_dir,
            socket_path,
            stop_flag,
            already_shutdown: false,
            stdout_thread,
            frame_thread,
        })
    }

    fn send_cmd(&mut self, cmd: &WireCommand<'_>) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("native macOS capture helper is closed".to_owned());
        };
        let mut line =
            serde_json::to_string(cmd).map_err(|e| format!("serialize helper command: {e}"))?;
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("write helper command: {e}"))
    }

    pub fn list_devices(&mut self) -> Result<(), String> {
        self.send_cmd(&WireCommand {
            cmd: "list_devices",
            device: None,
            capture_resolution: None,
            capture_fps: None,
            lock_config: None,
            preview_enabled: None,
            preview_resolution: None,
            clear_preview_resolution: None,
            virtual_cameras: None,
            roster: None,
        })
    }

    pub fn start(&mut self, params: &CaptureStartParams) -> Result<(), String> {
        let vcams: Vec<WireVirtualCameraTarget<'_>> = params
            .virtual_cameras
            .iter()
            .map(|vc| WireVirtualCameraTarget {
                id: vc.id.to_string().to_uppercase(),
                source_stream_id: vc.source_stream_id.to_string().to_uppercase(),
                sink_stream_id: vc.sink_stream_id.to_string().to_uppercase(),
                name: &vc.name,
                enabled: vc.enabled,
                output_resolution: vc.output_resolution.map(|(w, h)| [w, h]),
                constant_fps: vc.constant_fps,
            })
            .collect();

        self.send_cmd(&WireCommand {
            cmd: "start",
            device: params.device.as_deref(),
            capture_resolution: params.capture_resolution.map(|(w, h)| [w, h]),
            capture_fps: params.capture_fps,
            lock_config: Some(params.lock_config),
            preview_enabled: Some(params.preview_enabled),
            preview_resolution: params.preview_resolution.map(|(w, h)| [w, h]),
            clear_preview_resolution: None,
            virtual_cameras: Some(vcams),
            roster: None,
        })
    }

    pub fn update_outputs(
        &mut self,
        preview_enabled: bool,
        preview_resolution: Option<(u32, u32)>,
        virtual_cameras: &[VirtualCameraConfig],
    ) -> Result<(), String> {
        let vcams: Vec<WireVirtualCameraTarget<'_>> = virtual_cameras
            .iter()
            .map(|vc| WireVirtualCameraTarget {
                id: vc.id.to_string().to_uppercase(),
                source_stream_id: vc.source_stream_id.to_string().to_uppercase(),
                sink_stream_id: vc.sink_stream_id.to_string().to_uppercase(),
                name: &vc.name,
                enabled: vc.enabled,
                output_resolution: vc.output_resolution.map(|(w, h)| [w, h]),
                constant_fps: vc.constant_fps,
            })
            .collect();

        self.send_cmd(&WireCommand {
            cmd: "update_outputs",
            device: None,
            capture_resolution: None,
            capture_fps: None,
            lock_config: None,
            preview_enabled: Some(preview_enabled),
            preview_resolution: preview_resolution.map(|(w, h)| [w, h]),
            clear_preview_resolution: if preview_resolution.is_none() {
                Some(true)
            } else {
                None
            },
            virtual_cameras: Some(vcams),
            roster: None,
        })
    }

    pub fn sync_virtual_cameras(&mut self, roster: &[VirtualCameraConfig]) -> Result<(), String> {
        let entries: Vec<WireRosterEntry<'_>> = roster
            .iter()
            .map(|vc| WireRosterEntry {
                id: vc.id.to_string().to_uppercase(),
                source_stream_id: vc.source_stream_id.to_string().to_uppercase(),
                sink_stream_id: vc.sink_stream_id.to_string().to_uppercase(),
                name: &vc.name,
                constant_fps: vc.constant_fps,
            })
            .collect();

        self.send_cmd(&WireCommand {
            cmd: "sync_virtual_cameras",
            device: None,
            capture_resolution: None,
            capture_fps: None,
            lock_config: None,
            preview_enabled: None,
            preview_resolution: None,
            clear_preview_resolution: None,
            virtual_cameras: None,
            roster: Some(entries),
        })
    }

    pub fn set_lock_config(&mut self, lock_config: bool) -> Result<(), String> {
        self.send_cmd(&WireCommand {
            cmd: "set_lock_config",
            device: None,
            capture_resolution: None,
            capture_fps: None,
            lock_config: Some(lock_config),
            preview_enabled: None,
            preview_resolution: None,
            clear_preview_resolution: None,
            virtual_cameras: None,
            roster: None,
        })
    }

    pub fn stop(&mut self) -> Result<(), String> {
        self.send_cmd(&WireCommand {
            cmd: "stop",
            device: None,
            capture_resolution: None,
            capture_fps: None,
            lock_config: None,
            preview_enabled: None,
            preview_resolution: None,
            clear_preview_resolution: None,
            virtual_cameras: None,
            roster: None,
        })
    }

    pub fn extension_status(&mut self) -> Result<(), String> {
        self.send_cmd(&WireCommand {
            cmd: "extension_status",
            device: None,
            capture_resolution: None,
            capture_fps: None,
            lock_config: None,
            preview_enabled: None,
            preview_resolution: None,
            clear_preview_resolution: None,
            virtual_cameras: None,
            roster: None,
        })
    }

    pub fn install_extension(&mut self) -> Result<(), String> {
        self.send_cmd(&WireCommand {
            cmd: "install_extension",
            device: None,
            capture_resolution: None,
            capture_fps: None,
            lock_config: None,
            preview_enabled: None,
            preview_resolution: None,
            clear_preview_resolution: None,
            virtual_cameras: None,
            roster: None,
        })
    }

    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if self.already_shutdown {
            return;
        }
        self.already_shutdown = true;
        self.stop_flag.store(true, Ordering::Release);

        // Close stdin immediately instead of blocking on a potentially stalled pipe:
        // the Swift helper treats stdin EOF as a clean shutdown signal and stops AVFoundation.
        drop(self.stdin.take());

        for _ in 0..10 {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket_path);
        let _ = std::fs::remove_dir_all(&self.socket_dir);
        if let Some(t) = self.stdout_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.frame_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for MacCaptureHelper {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn read_event_loop(
    stdout: std::process::ChildStdout,
    shared: Arc<Mutex<SharedPreviewState>>,
    stop_flag: Arc<AtomicBool>,
    cmd_tx: mpsc::Sender<PreviewCmd>,
) {
    let reader = BufReader::new(stdout);
    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<WireEvent>(trimmed) else {
            tracing::debug!("unrecognized mac capture event: {trimmed}");
            continue;
        };
        let needs_respawn = apply_wire_event(event, &shared);
        if needs_respawn {
            let _ = cmd_tx.send(PreviewCmd::RespawnForExtension);
        }
    }

    // If the helper exited unexpectedly while Nadir is still running, clear stale active state.
    if !stop_flag.load(Ordering::Acquire)
        && let Ok(mut state) = shared.lock()
    {
        let was_running = state.snapshot.running;
        state.snapshot.running = false;
        state.snapshot.fps = 0.0;
        state.snapshot.lock_state = CaptureLockState::Idle;
        state.snapshot.active_virtual_cameras.clear();
        if was_running && state.snapshot.error.is_none() {
            state.snapshot.error = Some(
                "macOS capture helper exited unexpectedly — click Start to restart".to_owned(),
            );
        }
        state.snapshot.meta_seq = state.snapshot.meta_seq.wrapping_add(1);
    }
}

/// Apply an incoming helper event to shared state.
/// Returns `true` when the helper reports that the CMIOExtension just activated while this
/// long-lived helper process still sees `0` CMIO devices and should be respawned.
fn apply_wire_event(event: WireEvent, shared: &Arc<Mutex<SharedPreviewState>>) -> bool {
    let Ok(mut state) = shared.lock() else {
        return false;
    };
    let mut needs_respawn = false;
    match event {
        WireEvent::Devices { devices } => {
            let physical_names: Vec<String> = devices
                .iter()
                .filter(|d| !d.is_virtual)
                .map(|d| d.name.clone())
                .collect();
            let all_names: Vec<String> = devices.iter().map(|d| d.name.clone()).collect();
            let chosen_list = if physical_names.is_empty() {
                all_names
            } else {
                physical_names
            };
            state.snapshot.devices = chosen_list.clone();

            let still_present = state
                .snapshot
                .selected_device
                .as_ref()
                .is_some_and(|sel| chosen_list.contains(sel));
            if !still_present {
                state.snapshot.selected_device = pick_preferred_device(&chosen_list);
            }

            if let Some(sel) = state.snapshot.selected_device.as_deref()
                && let Some(info) = devices.iter().find(|d| d.name == sel)
            {
                state.snapshot.supported_resolutions =
                    info.modes.iter().map(|m| (m.width, m.height)).collect();
                state.snapshot.supported_modes = info
                    .modes
                    .iter()
                    .map(|m| CaptureModeInfo {
                        width: m.width,
                        height: m.height,
                        min_fps: m.min_fps,
                        max_fps: m.max_fps,
                    })
                    .collect();
            }
            state.snapshot.meta_seq = state.snapshot.meta_seq.wrapping_add(1);
        }
        WireEvent::Status {
            running,
            device,
            source_width,
            source_height,
            source_pixel_format,
            configured_fps,
            measured_fps,
            lock_state,
            external_change,
            warning,
            error,
            active_virtual_cameras,
        } => {
            state.snapshot.running = running;
            if let Some(dev) = device {
                state.snapshot.selected_device = Some(dev);
            }
            if let (Some(w), Some(h)) = (source_width, source_height) {
                state.snapshot.source_resolution = Some((w, h));
            }
            state.snapshot.source_pixel_format = source_pixel_format;
            state.snapshot.configured_fps = configured_fps;
            if running {
                if measured_fps > 0.0 {
                    state.snapshot.fps = measured_fps;
                }
            } else {
                state.snapshot.fps = 0.0;
                state.snapshot.latest_frame = None;
                state.snapshot.source_resolution = None;
                state.snapshot.render_resolution = None;
            }
            state.snapshot.lock_state = match lock_state.as_str() {
                "cooperative" => CaptureLockState::Cooperative,
                "locked" => CaptureLockState::Locked,
                "external_lock" => CaptureLockState::ExternalLock,
                _ => CaptureLockState::Idle,
            };
            state.snapshot.external_format_change = external_change;
            state.snapshot.warning = warning;
            state.snapshot.error = error;
            state.snapshot.active_virtual_cameras = active_virtual_cameras;
            state.snapshot.meta_seq = state.snapshot.meta_seq.wrapping_add(1);
        }
        WireEvent::ExtensionStatus {
            state: ext_state,
            message,
            registered_device_count,
        } => {
            let parsed = match ext_state.as_str() {
                "active" => ExtensionState::Active,
                "not_installed" => ExtensionState::NotInstalled,
                "installing" => ExtensionState::Installing,
                "needs_approval" => ExtensionState::NeedsApproval,
                "error" => ExtensionState::Error,
                _ => ExtensionState::Unknown,
            };
            if parsed == ExtensionState::Active && registered_device_count == 0 {
                needs_respawn = true;
            }
            state.snapshot.extension_status = ExtensionStatus {
                state: parsed,
                message,
                registered_device_count,
            };
            state.snapshot.meta_seq = state.snapshot.meta_seq.wrapping_add(1);
        }
    }
    needs_respawn
}

/// Read exactly `buf.len()` bytes while tolerating periodic read timeouts when `stop_flag` is false.
fn read_exact_interruptible(
    stream: &mut impl Read,
    buf: &mut [u8],
    stop_flag: &AtomicBool,
) -> bool {
    let mut read_so_far = 0;
    while read_so_far < buf.len() {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        match stream.read(&mut buf[read_so_far..]) {
            Ok(0) => return false,
            Ok(n) => read_so_far += n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(_) => return false,
        }
    }
    true
}

fn read_frame_socket_loop(
    listener: UnixListener,
    shared: Arc<Mutex<SharedPreviewState>>,
    stop_flag: Arc<AtomicBool>,
) {
    while !stop_flag.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                let mut hdr = [0u8; 28];
                while !stop_flag.load(Ordering::Acquire) {
                    if !read_exact_interruptible(&mut stream, &mut hdr, &stop_flag) {
                        break;
                    }
                    let magic = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                    if magic != FRAME_MAGIC {
                        break;
                    }
                    let width = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                    let height = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
                    let src_w = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
                    let src_h = u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
                    let fps =
                        f32::from_bits(u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]));
                    let payload_len =
                        u32::from_le_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]) as usize;
                    let expected = (width as usize)
                        .checked_mul(height as usize)
                        .and_then(|px| px.checked_mul(4));
                    if expected != Some(payload_len)
                        || payload_len == 0
                        || payload_len > MAX_FRAME_BYTES
                    {
                        break;
                    }
                    let mut buf = vec![0u8; payload_len];
                    if !read_exact_interruptible(&mut stream, &mut buf, &stop_flag) {
                        break;
                    }
                    let Some(rgba) = RgbaImage::from_raw(width, height, buf) else {
                        continue;
                    };
                    let render_image = Arc::new(RenderImage::new(vec![Frame::new(rgba)]));
                    if let Ok(mut state) = shared.lock()
                        && state.snapshot.running
                    {
                        state.snapshot.latest_frame = Some(render_image);
                        state.snapshot.source_resolution = Some((src_w, src_h));
                        state.snapshot.render_resolution = Some((width, height));
                        if fps > 0.0 {
                            state.snapshot.fps = fps;
                        }
                        state.snapshot.frame_seq = state.snapshot.frame_seq.wrapping_add(1);
                        state.snapshot.error = None;
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::PreviewSnapshot;

    #[test]
    fn frame_socket_path_stays_well_under_macos_sun_path_limit() {
        let (dir, sock) = build_frame_socket_path().unwrap();
        let len = sock.as_os_str().as_encoded_bytes().len();
        assert!(
            len <= MAX_UNIX_SOCKET_PATH_BYTES,
            "socket path too long: {len}"
        );
        let listener = UnixListener::bind(&sock).unwrap();
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wire_events_update_preview_snapshot_and_filter_virtual_devices() {
        let shared = Arc::new(Mutex::new(SharedPreviewState {
            snapshot: PreviewSnapshot::default(),
        }));

        let devices_json = r#"{"event":"devices","devices":[
            {"name":"Nadir Camera 1","uniqueId":"v1","isVirtual":true,"modes":[{"width":1920,"height":1080,"minFps":60,"maxFps":60}]},
            {"name":"OBSBOT Tail 2 Camera","uniqueId":"p1","isVirtual":false,"modes":[
                {"width":1920,"height":1080,"minFps":15,"maxFps":120},
                {"width":3840,"height":2160,"minFps":15,"maxFps":60}
            ]}
        ]}"#;
        let ev: WireEvent = serde_json::from_str(devices_json).unwrap();
        apply_wire_event(ev, &shared);

        let snap = shared.lock().unwrap().snapshot.clone();
        assert_eq!(snap.devices, vec!["OBSBOT Tail 2 Camera".to_owned()]);
        assert_eq!(
            snap.selected_device.as_deref(),
            Some("OBSBOT Tail 2 Camera")
        );
        assert_eq!(snap.supported_resolutions, vec![(1920, 1080), (3840, 2160)]);
        assert_eq!(snap.supported_modes.len(), 2);

        let status_json = r#"{"event":"status","running":true,"device":"OBSBOT Tail 2 Camera","sourceWidth":3840,"sourceHeight":2160,"sourcePixelFormat":"420v","configuredFps":60.0,"measuredFps":59.9,"lockState":"external_lock","externalChange":false,"warning":"Locked by another app","error":null,"activeVirtualCameras":["6E616469-722D-7663-616D-2D6465760001"]}"#;
        let st_ev: WireEvent = serde_json::from_str(status_json).unwrap();
        apply_wire_event(st_ev, &shared);

        let snap = shared.lock().unwrap().snapshot.clone();
        assert!(snap.running);
        assert_eq!(snap.source_resolution, Some((3840, 2160)));
        assert_eq!(snap.source_pixel_format.as_deref(), Some("420v"));
        assert_eq!(snap.lock_state, CaptureLockState::ExternalLock);
        assert_eq!(snap.warning.as_deref(), Some("Locked by another app"));
        assert_eq!(snap.active_virtual_cameras.len(), 1);

        let ext_json = r#"{"event":"extension_status","state":"active","message":"Active","registeredDeviceCount":2}"#;
        let ext_ev: WireEvent = serde_json::from_str(ext_json).unwrap();
        assert!(!apply_wire_event(ext_ev, &shared));

        let snap = shared.lock().unwrap().snapshot.clone();
        assert_eq!(snap.extension_status.state, ExtensionState::Active);
        assert_eq!(snap.extension_status.registered_device_count, 2);

        let respawn_json = r#"{"event":"extension_status","state":"active","message":"Reconnecting","registeredDeviceCount":0}"#;
        let respawn_ev: WireEvent = serde_json::from_str(respawn_json).unwrap();
        assert!(apply_wire_event(respawn_ev, &shared));
    }
}
