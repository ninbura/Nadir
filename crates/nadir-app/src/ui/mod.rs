//! Main GPUI desktop window for Nadir.

pub mod joystick;
pub mod preview_panel;
pub mod theme;

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Icon, Sizable as _, StyledExt as _, TitleBar};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Context, Entity, Focusable as _,
    InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, MouseUpEvent, ObjectFit,
    ParentElement as _, Render, RenderImage, SharedString, Size, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, Subscription, Task, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, img, point, px, rgb, rgba,
};
use nadir_core::{AppTheme, DEFAULT_VIRTUAL_CAMERA_ID, MAX_VIRTUAL_CAMERAS, VirtualCameraConfig};
use nadir_protocol::{
    AntiFlickerMode, AxisLock, Command, ExposureSettings, FocusSettings, ImageSettings, NudgeAxis,
    Orientation, PAN_LIMIT_DEG, PictureSettings, PowerState, ROLL_BIAS_MAX, ROLL_BIAS_MIN,
    TILT_LIMIT_DEG, WhiteBalanceSettings, ZOOM_MAX, ZOOM_MIN,
};
use uuid::Uuid;

use crate::backend::{AppSnapshot, BackendHandle, UI_CALLER_ID};
use crate::preview::{
    CaptureLockState, CaptureStartParams, ExtensionState, PreviewHandle, PreviewSnapshot,
    STANDARD_CAPTURE_FPS, STANDARD_VCAM_RESOLUTIONS, build_capture_resolution_choices,
    build_resolution_choices, format_resolution_label, short_resolution_label,
};
use crate::ui::joystick::VirtualJoystick;
use crate::ui::preview_panel::{
    PreviewWindowView, UNIFIED_TITLE_BAR_HEIGHT_PX, format_capture_badge,
};
use crate::ui::theme::apply_nadir_theme;

const NUDGE_STEPS_DEG: [f64; 4] = [0.5, 1.0, 2.0, 5.0];
const ZOOM_HOLD_PAUSE_MS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShotFilter {
    ActiveCamera,
    All,
    LinkedOnly,
}

/// Root desktop view rendered inside Nadir's main GPUI window.
pub struct NadirView {
    backend: BackendHandle,
    preview: PreviewHandle,
    snapshot: AppSnapshot,
    preview_snapshot: PreviewSnapshot,
    /// Last `RenderImage` actually painted inline by this window, dropped cleanly from GPU atlas on swap.
    rendered_preview_frame: Option<Arc<RenderImage>>,
    last_preview_seq: u64,
    last_preview_meta_seq: u64,
    last_synced_vcams: Vec<VirtualCameraConfig>,
    active_theme: AppTheme,
    /// Value snapshot when each numeric input received focus so untouched Blur events never fire commands.
    focus_values: HashMap<&'static str, String>,
    /// True after editing either Pan or Tilt target input until submitted or camera changes.
    pan_tilt_dirty: bool,

    // Layout & chrome state
    menu_open: bool,
    camera_bar_open: bool,
    preview_visible: bool,
    preview_popped: Arc<AtomicBool>,
    preview_dock_requested: Arc<AtomicBool>,
    popout_window: Option<AnyWindowHandle>,
    shot_filter: ShotFilter,
    link_all_on_save: bool,

    // Camera switcher & manager inputs
    ip_input: Entity<InputState>,
    new_cam_name_input: Entity<InputState>,
    new_cam_ip_input: Entity<InputState>,
    editing_cam_id: Option<Uuid>,
    edit_cam_name_input: Entity<InputState>,
    edit_cam_ip_input: Entity<InputState>,

    // Virtual camera manager inputs
    new_vcam_name_input: Entity<InputState>,
    editing_vcam_id: Option<Uuid>,
    edit_vcam_name_input: Entity<InputState>,

    // Shots state
    shot_name_input: Entity<InputState>,
    rename_input: Entity<InputState>,
    renaming_shot_id: Option<Uuid>,
    include_image_on_save: bool,
    confirm_boot_home: bool,
    confirm_sleep: bool,

    // Motion & joystick
    joystick: Entity<VirtualJoystick>,
    nudge_step_deg: f64,
    nudge_step_input: Entity<InputState>,
    pan_target_input: Entity<InputState>,
    tilt_target_input: Entity<InputState>,
    speed_input: Entity<InputState>,

    // Zoom & roll sliders + direct numeric inputs
    zoom_slider: Entity<SliderState>,
    zoom_input: Entity<InputState>,
    roll_slider: Entity<SliderState>,
    roll_input: Entity<InputState>,
    zoom_dragging: bool,
    roll_dragging: bool,
    zoom_hold_dir: Option<f64>,
    _zoom_hold_task: Option<Task<()>>,

    // Image panel draft state + direct numeric inputs
    exp_auto: bool,
    exp_mode: i32,
    exp_ev_slider: Entity<SliderState>,
    exp_ev_input: Entity<InputState>,
    exp_iso: u32,
    exp_iso_input: Entity<InputState>,
    exp_shutter: u32,
    exp_shutter_input: Entity<InputState>,
    wb_auto: bool,
    wb_kelvin_slider: Entity<SliderState>,
    wb_kelvin_input: Entity<InputState>,
    focus_mode: String,
    focus_auto_region: String,
    focus_pos_slider: Entity<SliderState>,
    focus_pos_input: Entity<InputState>,
    pic_mode: u32,
    pic_luma_slider: Entity<SliderState>,
    pic_luma_input: Entity<InputState>,
    pic_contrast_slider: Entity<SliderState>,
    pic_contrast_input: Entity<InputState>,
    pic_saturation_slider: Entity<SliderState>,
    pic_saturation_input: Entity<InputState>,
    pic_sharpness_slider: Entity<SliderState>,
    pic_sharpness_input: Entity<InputState>,
    pic_tone_slider: Entity<SliderState>,
    pic_tone_input: Entity<InputState>,
    img_mirror: bool,
    img_anti_flicker: AntiFlickerMode,
    img_hdr: bool,
    last_hydrated_image: Option<ImageSettings>,
    fps_below_target_hint: bool,

    _poll_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

fn new_num_input(
    initial: impl Into<String>,
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<NadirView>,
) -> Entity<InputState> {
    let init = initial.into();
    cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder(placeholder);
        s.set_value(init, window, cx);
        s
    })
}

fn parse_clamped_f64(raw: &str, min: f64, max: f64) -> Option<f64> {
    let v = raw.trim().parse::<f64>().ok()?;
    if !v.is_finite() {
        return None;
    }
    Some(v.clamp(min, max))
}

fn parse_clamped_u32(raw: &str, min: u32, max: u32) -> Option<u32> {
    let v = raw.trim().parse::<f64>().ok()?;
    if !v.is_finite() {
        return None;
    }
    Some((v.round() as i64).clamp(i64::from(min), i64::from(max)) as u32)
}

fn sync_input_if_unfocused(
    input: &Entity<InputState>,
    text: String,
    window: &mut Window,
    cx: &mut Context<NadirView>,
) {
    let focused = input.read(cx).focus_handle(cx).is_focused(window);
    if !focused && input.read(cx).value().as_str() != text.as_str() {
        input.update(cx, |s, cx| s.set_value(text, window, cx));
    }
}

impl NadirView {
    pub fn new(
        backend: BackendHandle,
        preview: PreviewHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let snapshot = backend.snapshot();
        let preview_snapshot = preview.snapshot();
        let active_theme = snapshot.config.theme;
        let initial_ip = snapshot
            .camera_ip
            .map(|ip| ip.to_string())
            .unwrap_or_default();

        let joystick = cx
            .new(|cx| VirtualJoystick::new(backend.clone(), snapshot.status.axis_lock, window, cx));
        let ip_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("Camera IP (e.g. 192.0.2.10)");
            if !initial_ip.is_empty() {
                state.set_value(initial_ip, window, cx);
            }
            state
        });
        let new_cam_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Camera name (e.g. Side Angle)"));
        let new_cam_ip_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("IP address (optional)"));
        let edit_cam_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Camera name"));
        let edit_cam_ip_input = cx.new(|cx| InputState::new(window, cx).placeholder("IP address"));
        let new_vcam_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Virtual camera name (e.g. Nadir Discord)")
        });
        let edit_vcam_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Virtual camera name"));

        let shot_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New shot name…"));
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("Rename shot…"));

        let initial_pan = snapshot.status.pan_deg.unwrap_or(0.0);
        let initial_tilt = snapshot.status.tilt_deg.unwrap_or(0.0);
        let initial_zoom = snapshot.status.zoom.unwrap_or(1.0);
        let initial_roll = snapshot.status.roll_bias.unwrap_or(0.0);
        let initial_speed = snapshot.config.default_speed;

        let pan_target_input = new_num_input(format!("{initial_pan:.1}"), "0.0", window, cx);
        let tilt_target_input = new_num_input(format!("{initial_tilt:.1}"), "0.0", window, cx);
        let nudge_step_input = new_num_input("1.0", "1.0", window, cx);
        let speed_input = new_num_input(format!("{initial_speed}"), "16", window, cx);

        let zoom_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(12.0)
                .step(0.05)
                .default_value(initial_zoom as f32)
        });
        let zoom_input = new_num_input(format!("{initial_zoom:.2}"), "1.00", window, cx);

        let roll_slider = cx.new(|_| {
            SliderState::new()
                .min(-10.0)
                .max(10.0)
                .step(0.1)
                .default_value(initial_roll as f32)
        });
        let roll_input = new_num_input(format!("{initial_roll:.1}"), "0.0", window, cx);

        let exp_ev_slider = cx.new(|_| {
            SliderState::new()
                .min(-3.0)
                .max(3.0)
                .step(0.1)
                .default_value(0.0)
        });
        let exp_ev_input = new_num_input("0.0", "0.0", window, cx);
        let exp_iso_input = new_num_input("400", "400", window, cx);
        let exp_shutter_input = new_num_input("20", "20", window, cx);

        let wb_kelvin_slider = cx.new(|_| {
            SliderState::new()
                .min(2000.0)
                .max(10000.0)
                .step(100.0)
                .default_value(5000.0)
        });
        let wb_kelvin_input = new_num_input("5000", "5000", window, cx);

        let focus_pos_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });
        let focus_pos_input = new_num_input("50", "50", window, cx);

        let pic_luma_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });
        let pic_luma_input = new_num_input("50", "50", window, cx);

        let pic_contrast_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });
        let pic_contrast_input = new_num_input("50", "50", window, cx);

        let pic_saturation_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });
        let pic_saturation_input = new_num_input("50", "50", window, cx);

        let pic_sharpness_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });
        let pic_sharpness_input = new_num_input("50", "50", window, cx);

        let pic_tone_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });
        let pic_tone_input = new_num_input("50", "50", window, cx);

        let mut subscriptions = Vec::new();

        // Slider -> input sync + immediate command dispatch for Zoom & Roll.
        subscriptions.push(cx.subscribe_in(
            &zoom_slider,
            window,
            |this, _, event: &SliderEvent, window, cx| match event {
                SliderEvent::Change(val) => {
                    this.zoom_dragging = true;
                    let text = format!("{:.2}", val.end());
                    this.zoom_input
                        .update(cx, |s, cx| s.set_value(text, window, cx));
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    this.zoom_dragging = false;
                    let ratio = (f64::from(val.end()) * 100.0).round() / 100.0;
                    let clamped = ratio.clamp(ZOOM_MIN, ZOOM_MAX);
                    this.zoom_input
                        .update(cx, |s, cx| s.set_value(format!("{clamped:.2}"), window, cx));
                    this.backend.send_command(Command::SetZoom {
                        ratio: clamped,
                        speed: Some(6),
                    });
                    cx.notify();
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &roll_slider,
            window,
            |this, _, event: &SliderEvent, window, cx| match event {
                SliderEvent::Change(val) => {
                    this.roll_dragging = true;
                    let text = format!("{:.1}", val.end());
                    this.roll_input
                        .update(cx, |s, cx| s.set_value(text, window, cx));
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    this.roll_dragging = false;
                    let angle = (f64::from(val.end()) * 10.0).round() / 10.0;
                    let clamped = angle.clamp(ROLL_BIAS_MIN, ROLL_BIAS_MAX);
                    this.roll_input
                        .update(cx, |s, cx| s.set_value(format!("{clamped:.1}"), window, cx));
                    this.backend
                        .send_command(Command::SetRoll { angle: clamped });
                    cx.notify();
                }
            },
        ));

        // Draft image sliders -> keep paired numeric boxes live-updated as user drags.
        subscriptions.push(cx.subscribe_in(
            &exp_ev_slider,
            window,
            |this, _, event: &SliderEvent, window, cx| {
                let (SliderEvent::Change(v) | SliderEvent::Release(v)) = event;
                let ev = (f64::from(v.end()) * 10.0).round() / 10.0;
                this.exp_ev_input
                    .update(cx, |s, cx| s.set_value(format!("{ev:.1}"), window, cx));
                cx.notify();
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &wb_kelvin_slider,
            window,
            |this, _, event: &SliderEvent, window, cx| {
                let (SliderEvent::Change(v) | SliderEvent::Release(v)) = event;
                let k = (v.end().round() as u32).clamp(2000, 10000);
                this.wb_kelvin_input
                    .update(cx, |s, cx| s.set_value(format!("{k}"), window, cx));
                cx.notify();
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &focus_pos_slider,
            window,
            |this, _, event: &SliderEvent, window, cx| {
                let (SliderEvent::Change(v) | SliderEvent::Release(v)) = event;
                let p = (v.end().round() as u32).clamp(1, 100);
                this.focus_pos_input
                    .update(cx, |s, cx| s.set_value(format!("{p}"), window, cx));
                cx.notify();
            },
        ));

        for (slider, input) in [
            (&pic_luma_slider, &pic_luma_input),
            (&pic_contrast_slider, &pic_contrast_input),
            (&pic_saturation_slider, &pic_saturation_input),
            (&pic_sharpness_slider, &pic_sharpness_input),
            (&pic_tone_slider, &pic_tone_input),
        ] {
            let input_clone = input.clone();
            subscriptions.push(cx.subscribe_in(
                slider,
                window,
                move |_, _, event: &SliderEvent, window, cx| {
                    let (SliderEvent::Change(v) | SliderEvent::Release(v)) = event;
                    let val = (v.end().round() as u32).min(100);
                    input_clone.update(cx, |s, cx| s.set_value(format!("{val}"), window, cx));
                    cx.notify();
                },
            ));
        }

        // Direct numeric input Focus/Enter/Blur commit subscriptions.
        // Only commit on Blur if the text actually changed since Focus, avoiding stale snap-backs.
        subscriptions.push(cx.subscribe_in(
            &zoom_input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Focus => {
                    let cur = this.zoom_input.read(cx).value().to_string();
                    this.focus_values.insert("zoom", cur);
                }
                InputEvent::PressEnter { .. } => {
                    this.commit_zoom_input(window, cx);
                    let cur = this.zoom_input.read(cx).value().to_string();
                    this.focus_values.insert("zoom", cur);
                }
                InputEvent::Blur => {
                    let cur = this.zoom_input.read(cx).value().to_string();
                    let changed = this
                        .focus_values
                        .remove("zoom")
                        .is_none_or(|prev| prev != cur);
                    if changed {
                        this.commit_zoom_input(window, cx);
                    }
                }
                InputEvent::Change => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &roll_input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Focus => {
                    let cur = this.roll_input.read(cx).value().to_string();
                    this.focus_values.insert("roll", cur);
                }
                InputEvent::PressEnter { .. } => {
                    this.commit_roll_input(window, cx);
                    let cur = this.roll_input.read(cx).value().to_string();
                    this.focus_values.insert("roll", cur);
                }
                InputEvent::Blur => {
                    let cur = this.roll_input.read(cx).value().to_string();
                    let changed = this
                        .focus_values
                        .remove("roll")
                        .is_none_or(|prev| prev != cur);
                    if changed {
                        this.commit_roll_input(window, cx);
                    }
                }
                InputEvent::Change => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &nudge_step_input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Focus => {
                    let cur = this.nudge_step_input.read(cx).value().to_string();
                    this.focus_values.insert("nudge_step", cur);
                }
                InputEvent::PressEnter { .. } => {
                    this.commit_nudge_step_input(window, cx);
                    let cur = this.nudge_step_input.read(cx).value().to_string();
                    this.focus_values.insert("nudge_step", cur);
                }
                InputEvent::Blur => {
                    let cur = this.nudge_step_input.read(cx).value().to_string();
                    let changed = this
                        .focus_values
                        .remove("nudge_step")
                        .is_none_or(|prev| prev != cur);
                    if changed {
                        this.commit_nudge_step_input(window, cx);
                    }
                }
                InputEvent::Change => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &pan_target_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                match ev {
                    InputEvent::Change => {
                        if this
                            .pan_target_input
                            .read(cx)
                            .focus_handle(cx)
                            .is_focused(window)
                        {
                            this.pan_tilt_dirty = true;
                        }
                    }
                    InputEvent::PressEnter { .. } => {
                        this.commit_pan_tilt_inputs(window, cx);
                    }
                    InputEvent::Focus | InputEvent::Blur => {}
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &tilt_target_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                match ev {
                    InputEvent::Change => {
                        if this
                            .tilt_target_input
                            .read(cx)
                            .focus_handle(cx)
                            .is_focused(window)
                        {
                            this.pan_tilt_dirty = true;
                        }
                    }
                    InputEvent::PressEnter { .. } => {
                        this.commit_pan_tilt_inputs(window, cx);
                    }
                    InputEvent::Focus | InputEvent::Blur => {}
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &speed_input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Focus => {
                    let cur = this.speed_input.read(cx).value().to_string();
                    this.focus_values.insert("speed", cur);
                }
                InputEvent::PressEnter { .. } => {
                    this.commit_speed_input(window, cx);
                    let cur = this.speed_input.read(cx).value().to_string();
                    this.focus_values.insert("speed", cur);
                }
                InputEvent::Blur => {
                    let cur = this.speed_input.read(cx).value().to_string();
                    let changed = this
                        .focus_values
                        .remove("speed")
                        .is_none_or(|prev| prev != cur);
                    if changed {
                        this.commit_speed_input(window, cx);
                    }
                }
                InputEvent::Change => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &exp_ev_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let raw = this.exp_ev_input.read(cx).value().to_string();
                    let cur = f64::from(this.exp_ev_slider.read(cx).value().end());
                    let next = parse_clamped_f64(&raw, -3.0, 3.0).unwrap_or(cur);
                    let rounded = (next * 10.0).round() / 10.0;
                    this.exp_ev_slider
                        .update(cx, |s, cx| s.set_value(rounded as f32, window, cx));
                    this.exp_ev_input
                        .update(cx, |s, cx| s.set_value(format!("{rounded:.1}"), window, cx));
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &exp_iso_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let raw = this.exp_iso_input.read(cx).value().to_string();
                    let next = parse_clamped_u32(&raw, 100, 6400).unwrap_or(this.exp_iso);
                    this.exp_iso = next;
                    this.exp_iso_input
                        .update(cx, |s, cx| s.set_value(format!("{next}"), window, cx));
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &exp_shutter_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let raw = this.exp_shutter_input.read(cx).value().to_string();
                    let next = parse_clamped_u32(&raw, 9, 34).unwrap_or(this.exp_shutter);
                    this.exp_shutter = next;
                    this.exp_shutter_input
                        .update(cx, |s, cx| s.set_value(format!("{next}"), window, cx));
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &wb_kelvin_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let raw = this.wb_kelvin_input.read(cx).value().to_string();
                    let cur = this.wb_kelvin_slider.read(cx).value().end().round() as u32;
                    let next = parse_clamped_u32(&raw, 2000, 10000).unwrap_or(cur);
                    this.wb_kelvin_slider
                        .update(cx, |s, cx| s.set_value(next as f32, window, cx));
                    this.wb_kelvin_input
                        .update(cx, |s, cx| s.set_value(format!("{next}"), window, cx));
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &focus_pos_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let raw = this.focus_pos_input.read(cx).value().to_string();
                    let cur = this.focus_pos_slider.read(cx).value().end().round() as u32;
                    let next = parse_clamped_u32(&raw, 1, 100).unwrap_or(cur);
                    this.focus_pos_slider
                        .update(cx, |s, cx| s.set_value(next as f32, window, cx));
                    this.focus_pos_input
                        .update(cx, |s, cx| s.set_value(format!("{next}"), window, cx));
                    cx.notify();
                }
            },
        ));

        for (input, slider) in [
            (&pic_luma_input, &pic_luma_slider),
            (&pic_contrast_input, &pic_contrast_slider),
            (&pic_saturation_input, &pic_saturation_slider),
            (&pic_sharpness_input, &pic_sharpness_slider),
            (&pic_tone_input, &pic_tone_slider),
        ] {
            let input_clone = input.clone();
            let slider_clone = slider.clone();
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |_, _, ev: &InputEvent, window, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        let raw = input_clone.read(cx).value().to_string();
                        let cur = slider_clone.read(cx).value().end().round() as u32;
                        let next = parse_clamped_u32(&raw, 0, 100).unwrap_or(cur);
                        slider_clone.update(cx, |s, cx| s.set_value(next as f32, window, cx));
                        input_clone.update(cx, |s, cx| s.set_value(format!("{next}"), window, cx));
                        cx.notify();
                    }
                },
            ));
        }

        // Pressing Enter in the shot name box saves the shot immediately.
        subscriptions.push(cx.subscribe_in(
            &shot_name_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.save_new_shot(window, cx);
                }
            },
        ));

        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            this.backend.notify_window_focus(active);
            if !active {
                this.stop_hold_zoom(cx);
            }
        }));

        // Adaptive UI polling: ~60 fps while inline preview is streaming, 120 ms when idle/popped out.
        let poll_task = cx.spawn_in(window, async move |this, cx| {
            loop {
                let fast = this
                    .read_with(cx, |view, _| {
                        view.preview_visible && !view.preview_popped.load(Ordering::Acquire)
                    })
                    .unwrap_or(false);
                let interval = if fast {
                    Duration::from_millis(16)
                } else {
                    Duration::from_millis(120)
                };
                cx.background_executor().timer(interval).await;
                let alive = this
                    .update_in(cx, |view, window, cx| {
                        view.sync_from_backend(window, cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        });

        let last_preview_seq = preview_snapshot.frame_seq;
        let last_preview_meta_seq = preview_snapshot.meta_seq;
        let last_synced_vcams = snapshot.config.virtual_cameras.clone();
        // Sync persisted virtual camera roster to macOS CMIOExtension on launch (no-op if not installed yet).
        preview.sync_virtual_cameras(last_synced_vcams.clone());

        Self {
            backend,
            preview,
            snapshot,
            preview_snapshot,
            rendered_preview_frame: None,
            last_preview_seq,
            last_preview_meta_seq,
            last_synced_vcams,
            active_theme,
            focus_values: HashMap::new(),
            pan_tilt_dirty: false,
            menu_open: false,
            camera_bar_open: false,
            preview_visible: false,
            preview_popped: Arc::new(AtomicBool::new(false)),
            preview_dock_requested: Arc::new(AtomicBool::new(false)),
            popout_window: None,
            shot_filter: ShotFilter::ActiveCamera,
            link_all_on_save: false,
            ip_input,
            new_cam_name_input,
            new_cam_ip_input,
            editing_cam_id: None,
            edit_cam_name_input,
            edit_cam_ip_input,
            new_vcam_name_input,
            editing_vcam_id: None,
            edit_vcam_name_input,
            shot_name_input,
            rename_input,
            renaming_shot_id: None,
            include_image_on_save: false,
            confirm_boot_home: false,
            confirm_sleep: false,
            joystick,
            nudge_step_deg: 1.0,
            nudge_step_input,
            pan_target_input,
            tilt_target_input,
            speed_input,
            zoom_slider,
            zoom_input,
            roll_slider,
            roll_input,
            zoom_dragging: false,
            roll_dragging: false,
            zoom_hold_dir: None,
            _zoom_hold_task: None,
            exp_auto: true,
            exp_mode: 0,
            exp_ev_slider,
            exp_ev_input,
            exp_iso: 400,
            exp_iso_input,
            exp_shutter: 20,
            exp_shutter_input,
            wb_auto: true,
            wb_kelvin_slider,
            wb_kelvin_input,
            focus_mode: "afs".to_owned(),
            focus_auto_region: "global".to_owned(),
            focus_pos_slider,
            focus_pos_input,
            pic_mode: 0,
            pic_luma_slider,
            pic_luma_input,
            pic_contrast_slider,
            pic_contrast_input,
            pic_saturation_slider,
            pic_saturation_input,
            pic_sharpness_slider,
            pic_sharpness_input,
            pic_tone_slider,
            pic_tone_input,
            img_mirror: false,
            img_anti_flicker: AntiFlickerMode::Off,
            img_hdr: false,
            last_hydrated_image: None,
            fps_below_target_hint: false,
            _poll_task: poll_task,
            _subscriptions: subscriptions,
        }
    }

    fn update_fps_hint_hysteresis(&mut self) {
        let snap = &self.preview_snapshot;
        let Some(target) = snap.target_fps else {
            self.fps_below_target_hint = false;
            return;
        };
        if !snap.running || !self.exp_auto || snap.fps <= 1.0 {
            self.fps_below_target_hint = false;
            return;
        }
        let target_f = target as f32;
        if self.fps_below_target_hint {
            if snap.fps >= target_f - 2.0 {
                self.fps_below_target_hint = false;
            }
        } else if snap.fps < target_f - 6.0 {
            self.fps_below_target_hint = true;
        }
    }

    fn set_theme_mode(&mut self, theme: AppTheme, cx: &mut Context<Self>) {
        if self.active_theme != theme {
            self.active_theme = theme;
            apply_nadir_theme(theme, cx);
            self.backend.set_theme(theme);
            cx.notify();
        }
    }

    fn commit_zoom_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.zoom_input.read(cx).value().to_string();
        let fallback = f64::from(self.zoom_slider.read(cx).value().end());
        if let Some(parsed) = parse_clamped_f64(&raw, ZOOM_MIN, ZOOM_MAX) {
            let rounded = (parsed * 100.0).round() / 100.0;
            self.zoom_slider
                .update(cx, |s, cx| s.set_value(rounded as f32, window, cx));
            self.zoom_input
                .update(cx, |s, cx| s.set_value(format!("{rounded:.2}"), window, cx));
            self.backend.send_command(Command::SetZoom {
                ratio: rounded,
                speed: Some(6),
            });
        } else {
            self.zoom_input.update(cx, |s, cx| {
                s.set_value(format!("{fallback:.2}"), window, cx)
            });
        }
        cx.notify();
    }

    fn commit_roll_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.roll_input.read(cx).value().to_string();
        let fallback = f64::from(self.roll_slider.read(cx).value().end());
        if let Some(parsed) = parse_clamped_f64(&raw, ROLL_BIAS_MIN, ROLL_BIAS_MAX) {
            let rounded = (parsed * 10.0).round() / 10.0;
            self.roll_slider
                .update(cx, |s, cx| s.set_value(rounded as f32, window, cx));
            self.roll_input
                .update(cx, |s, cx| s.set_value(format!("{rounded:.1}"), window, cx));
            self.backend
                .send_command(Command::SetRoll { angle: rounded });
        } else {
            self.roll_input.update(cx, |s, cx| {
                s.set_value(format!("{fallback:.1}"), window, cx)
            });
        }
        cx.notify();
    }

    fn commit_nudge_step_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.nudge_step_input.read(cx).value().to_string();
        if let Some(parsed) = parse_clamped_f64(&raw, 0.1, 90.0) {
            let rounded = (parsed * 100.0).round() / 100.0;
            self.nudge_step_deg = rounded;
            self.nudge_step_input
                .update(cx, |s, cx| s.set_value(format!("{rounded}"), window, cx));
        } else {
            let cur = self.nudge_step_deg;
            self.nudge_step_input
                .update(cx, |s, cx| s.set_value(format!("{cur}"), window, cx));
        }
        cx.notify();
    }

    fn commit_pan_tilt_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pan_raw = self.pan_target_input.read(cx).value().to_string();
        let tilt_raw = self.tilt_target_input.read(cx).value().to_string();
        let cur_pan = self.snapshot.status.pan_deg.unwrap_or(0.0);
        let cur_tilt = self.snapshot.status.tilt_deg.unwrap_or(0.0);

        let pan = parse_clamped_f64(&pan_raw, -PAN_LIMIT_DEG, PAN_LIMIT_DEG).unwrap_or(cur_pan);
        let tilt =
            parse_clamped_f64(&tilt_raw, -TILT_LIMIT_DEG, TILT_LIMIT_DEG).unwrap_or(cur_tilt);
        let pan = (pan * 100.0).round() / 100.0;
        let tilt = (tilt * 100.0).round() / 100.0;

        self.pan_tilt_dirty = false;
        self.pan_target_input
            .update(cx, |s, cx| s.set_value(format!("{pan:.1}"), window, cx));
        self.tilt_target_input
            .update(cx, |s, cx| s.set_value(format!("{tilt:.1}"), window, cx));

        self.backend.send_command(Command::SetPanTilt {
            pan_deg: pan,
            tilt_deg: tilt,
            speed: None,
        });
        cx.notify();
    }

    fn commit_speed_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cfg = &self.snapshot.config;
        let raw = self.speed_input.read(cx).value().to_string();
        let next = parse_clamped_u32(&raw, 1, 24).unwrap_or(u32::from(cfg.default_speed)) as u8;
        self.speed_input
            .update(cx, |s, cx| s.set_value(format!("{next}"), window, cx));
        self.backend.update_motion_config(
            next,
            cfg.inverted_mount,
            cfg.singularity_arc_enabled,
            cfg.roll_encoder_trim_enabled,
        );
        cx.notify();
    }

    fn save_new_shot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.shot_name_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let link_all = self.link_all_on_save && self.snapshot.cameras.len() > 1;
        if link_all {
            self.backend
                .save_linked_shot(name, self.include_image_on_save, true);
        } else {
            self.backend.send_command(Command::SaveShot {
                name,
                include_image_settings: self.include_image_on_save,
            });
        }
        self.shot_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    fn preferred_capture_params_for_active(&self, preview_enabled: bool) -> CaptureStartParams {
        let cam = self
            .snapshot
            .cameras
            .iter()
            .find(|c| c.id == self.snapshot.active_camera_id);
        let device = cam
            .and_then(|c| c.preview_device.clone())
            .or_else(|| self.preview_snapshot.selected_device.clone());
        let preview_resolution = cam
            .and_then(|c| c.preview_resolution)
            .or(self.preview_snapshot.target_resolution);
        let capture_resolution = cam
            .and_then(|c| c.capture_resolution)
            .or(self.preview_snapshot.capture_resolution);
        let capture_fps = cam
            .and_then(|c| c.capture_fps)
            .or(self.preview_snapshot.target_fps);
        let lock_config = cam
            .map(|c| c.lock_capture_config)
            .unwrap_or(self.preview_snapshot.lock_capture_config);
        CaptureStartParams {
            device,
            capture_resolution,
            capture_fps,
            lock_config,
            preview_enabled,
            preview_resolution,
            virtual_cameras: self.snapshot.config.virtual_cameras.clone(),
        }
    }

    fn restart_capture_with(
        &mut self,
        device: Option<String>,
        capture_resolution: Option<(u32, u32)>,
        capture_fps: Option<u32>,
        lock_config: bool,
        preview_resolution: Option<(u32, u32)>,
        preview_enabled: bool,
    ) {
        self.backend.set_capture_prefs(
            self.snapshot.active_camera_id,
            device.clone(),
            preview_resolution,
            capture_resolution,
            capture_fps,
            lock_config,
        );
        self.preview.start_capture(CaptureStartParams {
            device,
            capture_resolution,
            capture_fps,
            lock_config,
            preview_enabled,
            preview_resolution,
            virtual_cameras: self.snapshot.config.virtual_cameras.clone(),
        });
    }

    fn update_preview_scale(&mut self, preview_resolution: Option<(u32, u32)>) {
        self.backend.set_capture_prefs(
            self.snapshot.active_camera_id,
            self.preview_snapshot.selected_device.clone(),
            preview_resolution,
            self.preview_snapshot.capture_resolution,
            self.preview_snapshot.target_fps,
            self.preview_snapshot.lock_capture_config,
        );
        let preview_active = self.preview_visible || self.preview_popped.load(Ordering::Acquire);
        self.preview.update_outputs(
            preview_active,
            preview_resolution,
            self.snapshot.config.virtual_cameras.clone(),
        );
    }

    fn toggle_capture_lock_mode(&mut self) {
        let next_lock = !self.preview_snapshot.lock_capture_config;
        self.backend.set_capture_prefs(
            self.snapshot.active_camera_id,
            self.preview_snapshot.selected_device.clone(),
            self.preview_snapshot.target_resolution,
            self.preview_snapshot.capture_resolution,
            self.preview_snapshot.target_fps,
            next_lock,
        );
        if self.preview_snapshot.running {
            self.preview.set_lock_config(next_lock);
        }
    }

    fn toggle_inline_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview_popped.load(Ordering::Acquire) {
            self.preview_visible = true;
            if let Some(handle) = self.popout_window.take() {
                let _ = cx.update_window(handle, |_, window, _| {
                    window.remove_window();
                });
            }
            self.preview_popped.store(false, Ordering::Release);
            cx.notify();
            return;
        }
        if self.preview_visible {
            self.preview_visible = false;
            if self.preview_snapshot.running
                && !self.preview_snapshot.active_virtual_cameras.is_empty()
            {
                // Keep feeding active virtual cameras in background while dropping preview overhead.
                self.preview.update_outputs(
                    false,
                    self.preview_snapshot.target_resolution,
                    self.snapshot.config.virtual_cameras.clone(),
                );
            } else {
                self.preview.stop();
            }
        } else {
            self.preview_visible = true;
            if self.preview_snapshot.running {
                self.preview.update_outputs(
                    true,
                    self.preview_snapshot.target_resolution,
                    self.snapshot.config.virtual_cameras.clone(),
                );
            } else {
                let params = self.preferred_capture_params_for_active(true);
                self.preview.start_capture(params);
            }
        }
        cx.notify();
    }

    fn open_popout_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview_popped.load(Ordering::Acquire)
            && let Some(handle) = self.popout_window
        {
            let _ = cx.update_window(handle, |_, window, _| {
                window.activate_window();
            });
            return;
        }

        if !self.preview_snapshot.running {
            let params = self.preferred_capture_params_for_active(true);
            self.preview.start_capture(params);
        } else {
            self.preview.update_outputs(
                true,
                self.preview_snapshot.target_resolution,
                self.snapshot.config.virtual_cameras.clone(),
            );
        }

        self.preview_visible = false;
        self.preview_popped.store(true, Ordering::Release);
        self.preview_dock_requested.store(false, Ordering::Release);

        let preview = self.preview.clone();
        let backend = self.backend.clone();
        let popped_flag = Arc::clone(&self.preview_popped);
        let dock_flag = Arc::clone(&self.preview_dock_requested);

        let bounds = Bounds::centered(
            None,
            Size {
                width: px(960.0),
                height: px(600.0),
            },
            cx,
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(Size {
                width: px(480.0),
                height: px(320.0),
            }),
            titlebar: Some(TitlebarOptions {
                title: None,
                appears_transparent: true,
                traffic_light_position: Some(point(px(12.0), px(14.0))),
            }),
            ..TitleBar::window_options()
        };

        match gpui_kit::open_window(options, cx, move |window, cx| {
            window.set_window_title("Nadir — Live Camera Preview");
            cx.new(|cx| {
                PreviewWindowView::new(preview, backend, popped_flag, dock_flag, window, cx)
            })
        }) {
            Ok((handle, _)) => {
                self.popout_window = Some(handle);
            }
            Err(err) => {
                tracing::error!("failed to open pop-out preview window: {err}");
                self.preview_popped.store(false, Ordering::Release);
                self.preview_visible = true;
            }
        }
        cx.notify();
    }

    fn sync_from_backend(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = false;

        // Reconcile pop-out window docking / closing and release retired GPU textures.
        let is_popped = self.preview_popped.load(Ordering::Acquire);
        if !is_popped && self.popout_window.is_some() {
            self.popout_window = None;
            if self.preview_dock_requested.swap(false, Ordering::AcqRel) {
                self.preview_visible = true;
            } else if self.preview_snapshot.running
                && !self.preview_snapshot.active_virtual_cameras.is_empty()
            {
                self.preview.update_outputs(
                    false,
                    self.preview_snapshot.target_resolution,
                    self.snapshot.config.virtual_cameras.clone(),
                );
            } else {
                // User closed the pop-out window directly: stop stream so camera LED turns off.
                self.preview.stop();
            }
            changed = true;
        }

        let next_prev = self.preview.snapshot();
        let meta_changed = next_prev.meta_seq != self.last_preview_meta_seq
            || next_prev.running != self.preview_snapshot.running
            || next_prev.selected_device != self.preview_snapshot.selected_device
            || next_prev.target_resolution != self.preview_snapshot.target_resolution
            || next_prev.capture_resolution != self.preview_snapshot.capture_resolution
            || next_prev.target_fps != self.preview_snapshot.target_fps
            || next_prev.lock_state != self.preview_snapshot.lock_state
            || next_prev.error != self.preview_snapshot.error
            || next_prev.devices != self.preview_snapshot.devices;

        if self.preview_visible && !is_popped {
            if next_prev.frame_seq != self.last_preview_seq || meta_changed {
                if let Some(old) = self.rendered_preview_frame.take() {
                    let same = next_prev
                        .latest_frame
                        .as_ref()
                        .is_some_and(|new_img| Arc::ptr_eq(&old, new_img));
                    if !same {
                        cx.drop_image(old, Some(window));
                    }
                }
                self.rendered_preview_frame = next_prev.latest_frame.clone();
                self.last_preview_seq = next_prev.frame_seq;
                self.last_preview_meta_seq = next_prev.meta_seq;
                self.preview_snapshot = next_prev;
                self.update_fps_hint_hysteresis();
                changed = true;
            }
        } else {
            if let Some(old) = self.rendered_preview_frame.take() {
                cx.drop_image(old, Some(window));
            }
            if meta_changed {
                self.last_preview_meta_seq = next_prev.meta_seq;
                self.preview_snapshot = next_prev;
                self.update_fps_hint_hysteresis();
                changed = true;
            }
        }

        let next = self.backend.snapshot();
        if next != self.snapshot {
            let camera_switched = next.active_camera_id != self.snapshot.active_camera_id;
            if camera_switched {
                let ip_str = next.camera_ip.map(|ip| ip.to_string()).unwrap_or_default();
                self.ip_input
                    .update(cx, |s, cx| s.set_value(ip_str, window, cx));
                self.last_hydrated_image = None;
                self.confirm_sleep = false;
                self.pan_tilt_dirty = false;
                self.focus_values.clear();
            }

            if !camera_switched
                && next.status.power_state == PowerState::Hibernating
                && self.snapshot.status.power_state != PowerState::Hibernating
            {
                // Stop UVC capture on confirmed hibernation (even if capture was still starting)
                // so preview doesn't hold a frozen frame and virtual cameras show their standby card.
                self.preview.stop();
            }

            if next.config.theme != self.active_theme {
                self.active_theme = next.config.theme;
                apply_nadir_theme(self.active_theme, cx);
            }

            if next.config.virtual_cameras != self.last_synced_vcams {
                self.last_synced_vcams = next.config.virtual_cameras.clone();
                self.preview
                    .sync_virtual_cameras(self.last_synced_vcams.clone());
                if self.preview_snapshot.running {
                    let preview_active =
                        self.preview_visible || self.preview_popped.load(Ordering::Acquire);
                    self.preview.update_outputs(
                        preview_active,
                        self.preview_snapshot.target_resolution,
                        self.last_synced_vcams.clone(),
                    );
                }
            }

            self.joystick.update(cx, |stick, cx| {
                stick.set_axis_lock(next.status.axis_lock, cx)
            });

            if !self.pan_tilt_dirty {
                if let Some(pan) = next.status.pan_deg {
                    sync_input_if_unfocused(
                        &self.pan_target_input,
                        format!("{pan:.1}"),
                        window,
                        cx,
                    );
                }
                if let Some(tilt) = next.status.tilt_deg {
                    sync_input_if_unfocused(
                        &self.tilt_target_input,
                        format!("{tilt:.1}"),
                        window,
                        cx,
                    );
                }
            }
            sync_input_if_unfocused(
                &self.speed_input,
                format!("{}", next.config.default_speed),
                window,
                cx,
            );

            if !self.zoom_dragging
                && let Some(z) = next.status.zoom
            {
                if (f64::from(self.zoom_slider.read(cx).value().end()) - z).abs() > 0.02 {
                    self.zoom_slider
                        .update(cx, |s, cx| s.set_value(z as f32, window, cx));
                }
                sync_input_if_unfocused(&self.zoom_input, format!("{z:.2}"), window, cx);
            }
            if !self.roll_dragging
                && let Some(rb) = next.status.roll_bias
            {
                if (f64::from(self.roll_slider.read(cx).value().end()) - rb).abs() > 0.05 {
                    self.roll_slider
                        .update(cx, |s, cx| s.set_value(rb as f32, window, cx));
                }
                sync_input_if_unfocused(&self.roll_input, format!("{rb:.1}"), window, cx);
            }

            if next.status.image != self.last_hydrated_image {
                if let Some(img) = &next.status.image {
                    self.hydrate_image_draft(img, window, cx);
                }
                self.last_hydrated_image = next.status.image.clone();
            }
            if !next.status.connected {
                self.confirm_sleep = false;
            }

            self.snapshot = next;
            changed = true;
        }

        if changed {
            cx.notify();
        }
    }

    fn hydrate_image_draft(
        &mut self,
        img: &ImageSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.exp_auto = img.exposure.auto;
        self.exp_mode = img.exposure.mode;
        self.exp_ev_slider.update(cx, |s, cx| {
            s.set_value(img.exposure.compensate as f32, window, cx)
        });
        sync_input_if_unfocused(
            &self.exp_ev_input,
            format!("{:.1}", img.exposure.compensate),
            window,
            cx,
        );
        if let Some(iso) = img.exposure.iso {
            self.exp_iso = iso;
            sync_input_if_unfocused(&self.exp_iso_input, format!("{iso}"), window, cx);
        }
        if let Some(sh) = img.exposure.shutter_value {
            self.exp_shutter = sh;
            sync_input_if_unfocused(&self.exp_shutter_input, format!("{sh}"), window, cx);
        }

        self.wb_auto = img.balance.mode == 0;
        if (2000..=10000).contains(&img.balance.color) {
            self.wb_kelvin_slider.update(cx, |s, cx| {
                s.set_value(img.balance.color as f32, window, cx)
            });
            sync_input_if_unfocused(
                &self.wb_kelvin_input,
                format!("{}", img.balance.color),
                window,
                cx,
            );
        }

        self.focus_mode = img.focus.focus_mode.clone();
        self.focus_auto_region = if img.focus.auto_focus_mode.is_empty() {
            "global".to_owned()
        } else {
            img.focus.auto_focus_mode.clone()
        };
        if img.focus.focus_position >= 1 {
            let pos = img.focus.focus_position.min(100);
            self.focus_pos_slider
                .update(cx, |s, cx| s.set_value(pos as f32, window, cx));
            sync_input_if_unfocused(&self.focus_pos_input, format!("{pos}"), window, cx);
        }

        if let Some(pic) = &img.picture {
            self.pic_mode = pic.mode;
            for (val, slider, input) in [
                (pic.luma, &self.pic_luma_slider, &self.pic_luma_input),
                (
                    pic.contrast,
                    &self.pic_contrast_slider,
                    &self.pic_contrast_input,
                ),
                (
                    pic.saturation,
                    &self.pic_saturation_slider,
                    &self.pic_saturation_input,
                ),
                (
                    pic.sharpness,
                    &self.pic_sharpness_slider,
                    &self.pic_sharpness_input,
                ),
                (pic.tone, &self.pic_tone_slider, &self.pic_tone_input),
            ] {
                let v = val.min(100);
                slider.update(cx, |s, cx| s.set_value(v as f32, window, cx));
                sync_input_if_unfocused(input, format!("{v}"), window, cx);
            }
        }
        if let Some(m) = img.mirror {
            self.img_mirror = m;
        }
        if let Some(af) = img.anti_flicker {
            self.img_anti_flicker = af;
        }
        if let Some(hdr) = img.hdr {
            self.img_hdr = hdr;
        }
    }

    fn start_hold_zoom(&mut self, delta_per_step: f64, cx: &mut Context<Self>) {
        self.zoom_hold_dir = Some(delta_per_step);
        let backend = self.backend.clone();
        // Run sequentially (at most one zoom nudge in flight) so releasing stops immediately with no backlog.
        self._zoom_hold_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let maybe_delta = this
                    .read_with(cx, |view, _| view.zoom_hold_dir)
                    .ok()
                    .flatten();
                let Some(delta) = maybe_delta else {
                    break;
                };
                let _ = backend
                    .execute_command_as(
                        UI_CALLER_ID,
                        Command::Nudge {
                            axis: NudgeAxis::Zoom,
                            delta,
                            speed: Some(4),
                        },
                    )
                    .await;
                cx.background_executor()
                    .timer(Duration::from_millis(ZOOM_HOLD_PAUSE_MS))
                    .await;
            }
        }));
        cx.notify();
    }

    fn stop_hold_zoom(&mut self, cx: &mut Context<Self>) {
        if self.zoom_hold_dir.take().is_some() {
            self._zoom_hold_task = None;
            cx.notify();
        }
    }

    fn apply_image_controls(&self, cx: &Context<Self>) {
        let ev = (f64::from(self.exp_ev_slider.read(cx).value().end()) * 10.0).round() / 10.0;
        let kelvin =
            (self.wb_kelvin_slider.read(cx).value().end().round() as u32).clamp(2000, 10000);
        let focus_pos = (self.focus_pos_slider.read(cx).value().end().round() as u32).clamp(1, 100);

        let exposure = ExposureSettings {
            auto: self.exp_auto,
            mode: self.exp_mode,
            compensate: ev,
            iso_min: None,
            iso_max: None,
            shutter_max: None,
            shutter_value: if self.exp_auto {
                None
            } else {
                Some(self.exp_shutter)
            },
            iso: if self.exp_auto {
                None
            } else {
                Some(self.exp_iso)
            },
        };
        let white_balance = WhiteBalanceSettings {
            mode: if self.wb_auto { 0 } else { 1 },
            color: kelvin,
        };
        let focus = FocusSettings {
            focus_mode: self.focus_mode.clone(),
            auto_focus_mode: self.focus_auto_region.clone(),
            focus_position: focus_pos,
        };

        self.backend.send_command(Command::SetImage {
            exposure: Some(exposure),
            white_balance: Some(white_balance),
            focus: Some(focus),
            picture: None,
            mirror: None,
            anti_flicker: None,
            hdr: None,
        });
    }

    fn apply_picture_controls(&self, cx: &Context<Self>) {
        let picture = PictureSettings {
            mode: self.pic_mode,
            luma: (self.pic_luma_slider.read(cx).value().end().round() as u32).min(100),
            contrast: (self.pic_contrast_slider.read(cx).value().end().round() as u32).min(100),
            saturation: (self.pic_saturation_slider.read(cx).value().end().round() as u32).min(100),
            sharpness: (self.pic_sharpness_slider.read(cx).value().end().round() as u32).min(100),
            tone: (self.pic_tone_slider.read(cx).value().end().round() as u32).min(100),
        };
        self.backend.send_command(Command::SetImage {
            exposure: None,
            white_balance: None,
            focus: None,
            picture: Some(picture),
            mirror: Some(self.img_mirror),
            anti_flicker: Some(self.img_anti_flicker),
            hdr: Some(self.img_hdr),
        });
    }

    fn camera_label_by_id(&self, id: Uuid) -> String {
        self.snapshot
            .cameras
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "Camera".to_owned())
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let st = &self.snapshot.status;
        let active_cam = self
            .snapshot
            .cameras
            .iter()
            .find(|c| c.id == self.snapshot.active_camera_id);

        let (dot_color, cam_label) = match st.power_state {
            PowerState::Awake if st.connected => (
                rgb(0x22c55e),
                active_cam
                    .map(|c| c.name.clone())
                    .or_else(|| st.camera_name.clone())
                    .unwrap_or_else(|| "Connected".to_owned()),
            ),
            PowerState::Hibernating => (
                rgb(0xf59e0b),
                format!(
                    "{} (Sleep)",
                    active_cam.map(|c| c.name.as_str()).unwrap_or("Camera")
                ),
            ),
            _ => (
                rgb(0x64748b),
                format!(
                    "{} (Offline)",
                    active_cam.map(|c| c.name.as_str()).unwrap_or("Camera")
                ),
            ),
        };

        let is_hibernating = st.power_state == PowerState::Hibernating;
        let is_connected = st.connected;
        let is_popped = self.preview_popped.load(Ordering::Acquire);
        let preview_active = self.preview_visible || is_popped;

        let power_control = if is_connected && self.confirm_sleep {
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    Button::new("sleep-confirm")
                        .xsmall()
                        .label("Confirm Sleep")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_sleep = false;
                            this.backend.send_command(Command::Sleep);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("sleep-cancel")
                        .xsmall()
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_sleep = false;
                            cx.notify();
                        })),
                )
        } else if is_connected {
            div().child(
                Button::new("sleep")
                    .xsmall()
                    .ghost()
                    .label("Sleep")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_sleep = true;
                        cx.notify();
                    })),
            )
        } else {
            // Always show Wake when disconnected/hibernating (never hide behind network reachability);
            // clicking it while unreachable surfaces a clear network/permission warning banner.
            let mut wake_btn = Button::new("wake")
                .xsmall()
                .label("Wake")
                .on_click(cx.listener(|this, _, _, _| {
                    this.backend.send_command(Command::Wake {
                        wait_for_unstow: true,
                        recall_boot_shot: this.snapshot.boot_shot_id.is_some(),
                    });
                }));
            wake_btn = if is_hibernating {
                wake_btn.primary()
            } else {
                wake_btn.ghost()
            };
            div().child(wake_btn)
        };

        let cam_count_tag = if self.snapshot.cameras.len() > 1 {
            Some(
                div()
                    .px_1()
                    .rounded_sm()
                    .bg(theme.muted)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{}", self.snapshot.cameras.len())),
            )
        } else {
            None
        };

        let mut preview_btn = Button::new("toggle-preview")
            .xsmall()
            .icon(Icon::new(if preview_active {
                IconName::Video
            } else {
                IconName::VideoOff
            }))
            .label(if is_popped {
                "Dock Preview"
            } else if self.preview_visible {
                "Preview On"
            } else {
                "Preview"
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_inline_preview(cx);
            }));
        if preview_active {
            preview_btn = preview_btn.primary();
        }

        TitleBar::new()
            .h(px(UNIFIED_TITLE_BAR_HEIGHT_PX))
            .bg(theme.title_bar)
            .border_color(theme.title_bar_border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .w_full()
                    .pr_3()
                    .gap_2()
                    // Left group inline with traffic lights
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            // Stop mouse-down/up propagation on interactive title-bar controls so
                            // rapid clicks never bubble to TitleBar's double-click zoom handler.
                            .child(
                                div()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_mouse_up(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child({
                                        let mut b = Button::new("hamburger-menu")
                                            .xsmall()
                                            .ghost()
                                            .icon(Icon::new(IconName::Menu))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.menu_open = !this.menu_open;
                                                if this.menu_open {
                                                    this.camera_bar_open = false;
                                                }
                                                cx.notify();
                                            }));
                                        if self.menu_open {
                                            b = b.primary();
                                        }
                                        b
                                    }),
                            )
                            .child(div().text_sm().font_semibold().child("Nadir"))
                            .child(
                                div()
                                    .id("camera-switcher-trigger")
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(if self.camera_bar_open {
                                        theme.accent
                                    } else {
                                        theme.secondary
                                    })
                                    .border_1()
                                    .border_color(if self.camera_bar_open {
                                        theme.primary
                                    } else {
                                        theme.border
                                    })
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_mouse_up(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.camera_bar_open = !this.camera_bar_open;
                                        if this.camera_bar_open {
                                            this.menu_open = false;
                                        }
                                        cx.notify();
                                    }))
                                    .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(dot_color))
                                    .child(div().text_xs().child(cam_label))
                                    .children(cam_count_tag)
                                    .child(
                                        Icon::new(IconName::ChevronDown)
                                            .xsmall()
                                            .text_color(theme.muted_foreground),
                                    ),
                            ),
                    )
                    // Right group
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_mouse_up(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(preview_btn)
                            .child(
                                Button::new("popout-preview")
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(IconName::ExternalLink))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_popout_preview(cx);
                                    })),
                            )
                            .child(
                                Button::new("quick-theme-toggle")
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(match self.active_theme {
                                        AppTheme::Dark => IconName::Sun,
                                        AppTheme::Light => IconName::Moon,
                                    }))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let next = match this.active_theme {
                                            AppTheme::Dark => AppTheme::Light,
                                            AppTheme::Light => AppTheme::Dark,
                                        };
                                        this.set_theme_mode(next, cx);
                                    })),
                            )
                            .child(power_control)
                            .child(
                                Button::new("emergency-stop")
                                    .xsmall()
                                    .danger()
                                    .label("STOP")
                                    .on_click(cx.listener(|this, _, _, _| {
                                        this.backend.send_command(Command::Stop);
                                    })),
                            ),
                    ),
            )
    }

    fn render_camera_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.camera_bar_open {
            return None;
        }
        let theme = cx.theme();
        let is_connected = self.snapshot.status.connected;

        let mut cam_pills = div().flex().flex_wrap().items_center().gap_1p5();
        for cam in &self.snapshot.cameras {
            let cam_id = cam.id;
            let active = cam_id == self.snapshot.active_camera_id;
            let dot = match cam.power_state {
                PowerState::Awake if cam.connected => rgb(0x22c55e),
                PowerState::Hibernating => rgb(0xf59e0b),
                _ => rgb(0x64748b),
            };
            let ip_text = cam
                .ip
                .map(|ip| format!(" ({ip})"))
                .unwrap_or_else(|| " (no IP)".to_owned());
            cam_pills = cam_pills.child(
                div()
                    .id(SharedString::from(format!("switch-cam-{cam_id}")))
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if active {
                        theme.accent
                    } else {
                        theme.background
                    })
                    .border_1()
                    .border_color(if active { theme.primary } else { theme.border })
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.backend.select_camera(cam_id);
                    }))
                    .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(dot))
                    .child(div().text_xs().font_semibold().child(cam.name.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(ip_text),
                    ),
            );
        }

        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .px_4()
                .py_2()
                .bg(theme.secondary)
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(cam_pills)
                        .child(
                            Button::new("open-cam-manager")
                                .xsmall()
                                .ghost()
                                .icon(Icon::new(IconName::Plus))
                                .label("Manage")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.camera_bar_open = false;
                                    this.menu_open = true;
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .w(px(165.0))
                                .child(Input::new(&self.ip_input).xsmall()),
                        )
                        .child(if is_connected {
                            Button::new("disconnect")
                                .xsmall()
                                .label("Disconnect")
                                .on_click(cx.listener(|this, _, _, _| {
                                    this.backend.disconnect_camera();
                                }))
                        } else {
                            Button::new("connect")
                                .xsmall()
                                .primary()
                                .label("Connect")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let raw = this.ip_input.read(cx).value().trim().to_owned();
                                    match raw.parse::<IpAddr>() {
                                        Ok(ip) => this.backend.connect_camera(ip),
                                        Err(_) => {
                                            this.snapshot.banner =
                                                Some(crate::backend::BannerMessage {
                                                    seq: 0,
                                                    is_error: true,
                                                    text: format!(
                                                        "Invalid camera IP address: {raw:?}"
                                                    ),
                                                });
                                            cx.notify();
                                        }
                                    }
                                }))
                        })
                        .child(
                            Button::new("refresh")
                                .xsmall()
                                .icon(Icon::new(IconName::RefreshCw))
                                .label("Refresh")
                                .on_click(cx.listener(|this, _, _, _| {
                                    this.backend.refresh_now();
                                })),
                        ),
                ),
        )
    }

    fn render_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let banner = self.snapshot.banner.as_ref()?;
        let is_dark = cx.theme().is_dark();
        let (bg, border, text_col) = if banner.is_error {
            if is_dark {
                (rgba(0xef444424), rgb(0xef4444), rgb(0xfecaca))
            } else {
                (rgba(0xef44441a), rgb(0xdc2626), rgb(0x991b1b))
            }
        } else if is_dark {
            (rgba(0x38bdf820), rgb(0x38bdf8), rgb(0xbae6fd))
        } else {
            (rgba(0x0284c716), rgb(0x0284c7), rgb(0x075985))
        };
        let text = banner.text.clone();
        Some(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px_4()
                .py_1p5()
                .bg(bg)
                .border_b_1()
                .border_color(border)
                .child(div().text_xs().text_color(text_col).child(text))
                .child(
                    Button::new("dismiss-banner")
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(IconName::X))
                        .on_click(cx.listener(|this, _, _, _| {
                            this.backend.clear_banner();
                        })),
                ),
        )
    }

    fn render_hamburger_drawer(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.menu_open {
            return None;
        }
        let vcam_card = self.render_virtual_cameras_card(cx);
        let theme = cx.theme();
        let cfg = &self.snapshot.config;
        let gp = &self.snapshot.gamepad;
        let speed_cfg = cfg.default_speed;
        let inverted_cfg = cfg.inverted_mount;
        let arc_cfg = cfg.singularity_arc_enabled;
        let trim_cfg = cfg.roll_encoder_trim_enabled;
        let can_remove = self.snapshot.cameras.len() > 1;

        let mut cameras_list = div().flex().flex_col().gap_1p5();
        for cam in &self.snapshot.cameras {
            let cam_id = cam.id;
            let cam_name = cam.name.clone();
            let cam_ip_str = cam.ip.map(|ip| ip.to_string()).unwrap_or_default();
            let is_active = cam_id == self.snapshot.active_camera_id;
            let is_editing = self.editing_cam_id == Some(cam_id);
            let dot = match cam.power_state {
                PowerState::Awake if cam.connected => rgb(0x22c55e),
                PowerState::Hibernating => rgb(0xf59e0b),
                _ => rgb(0x64748b),
            };

            let mut row = div()
                .flex()
                .flex_col()
                .gap_1p5()
                .p_2()
                .rounded_md()
                .bg(theme.background)
                .border_1()
                .border_color(if is_active {
                    theme.primary
                } else {
                    theme.border
                });

            if is_editing {
                row = row
                    .child(Input::new(&self.edit_cam_name_input).xsmall())
                    .child(Input::new(&self.edit_cam_ip_input).xsmall())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!("save-cam-{cam_id}")))
                                    .xsmall()
                                    .primary()
                                    .label("Save")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let name = this
                                            .edit_cam_name_input
                                            .read(cx)
                                            .value()
                                            .trim()
                                            .to_owned();
                                        let raw_ip = this
                                            .edit_cam_ip_input
                                            .read(cx)
                                            .value()
                                            .trim()
                                            .to_owned();
                                        let parsed_ip = if raw_ip.is_empty() {
                                            None
                                        } else {
                                            match raw_ip.parse::<IpAddr>() {
                                                Ok(ip) => Some(ip),
                                                Err(_) => {
                                                    this.snapshot.banner =
                                                        Some(crate::backend::BannerMessage {
                                                            seq: 0,
                                                            is_error: true,
                                                            text: format!(
                                                                "Invalid IP address: {raw_ip:?}"
                                                            ),
                                                        });
                                                    cx.notify();
                                                    return;
                                                }
                                            }
                                        };
                                        this.backend.update_camera(cam_id, name, parsed_ip);
                                        this.editing_cam_id = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("cancel-cam-{cam_id}")))
                                    .xsmall()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.editing_cam_id = None;
                                        cx.notify();
                                    })),
                            ),
                    );
            } else {
                row = row
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(dot))
                                    .child(div().text_xs().font_semibold().child(cam_name.clone())),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                if cam_ip_str.is_empty() {
                                    "No IP".to_owned()
                                } else {
                                    cam_ip_str.clone()
                                },
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child({
                                let mut b =
                                    Button::new(SharedString::from(format!("use-cam-{cam_id}")))
                                        .xsmall()
                                        .label(if is_active { "Active" } else { "Select" })
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.backend.select_camera(cam_id);
                                        }));
                                if is_active {
                                    b = b.primary();
                                }
                                b
                            })
                            .child(
                                Button::new(SharedString::from(format!("edit-cam-{cam_id}")))
                                    .xsmall()
                                    .label("Edit")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.editing_cam_id = Some(cam_id);
                                        let name_val = cam_name.clone();
                                        let ip_val = cam_ip_str.clone();
                                        this.edit_cam_name_input
                                            .update(cx, |s, cx| s.set_value(name_val, window, cx));
                                        this.edit_cam_ip_input
                                            .update(cx, |s, cx| s.set_value(ip_val, window, cx));
                                        cx.notify();
                                    })),
                            )
                            .children(can_remove.then(|| {
                                Button::new(SharedString::from(format!("rm-cam-{cam_id}")))
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(IconName::Trash))
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.backend.remove_camera(cam_id);
                                    }))
                            })),
                    );
            }
            cameras_list = cameras_list.child(row);
        }

        let (gp_dot, gp_text) = if let Some(err) = &gp.init_error {
            (rgb(0xf59e0b), err.clone())
        } else if let Some(name) = &gp.active_name {
            let extra = if gp.connected_count > 1 {
                format!(" (+{} more)", gp.connected_count - 1)
            } else {
                String::new()
            };
            if gp.enabled {
                (rgb(0x22c55e), format!("{name}{extra}"))
            } else {
                (rgb(0xf59e0b), format!("{name}{extra} — Disabled"))
            }
        } else {
            (rgb(0x64748b), "No game controller connected".to_owned())
        };

        let ws_info = format!(
            "ws://127.0.0.1:{}/ws ({} client{})",
            self.snapshot.api_addr.port(),
            self.snapshot.ws_clients,
            if self.snapshot.ws_clients == 1 {
                ""
            } else {
                "s"
            }
        );

        Some(
            div()
                .absolute()
                .top(px(UNIFIED_TITLE_BAR_HEIGHT_PX))
                .left_0()
                .right_0()
                .bottom_0()
                .flex()
                .flex_row()
                // Drawer surface
                .child(
                    div()
                        .w(px(350.0))
                        .h_full()
                        .bg(theme.sidebar)
                        .border_r_1()
                        .border_color(theme.sidebar_border)
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .px_3()
                                .py_2p5()
                                .border_b_1()
                                .border_color(theme.border)
                                .child(div().text_sm().font_semibold().child("Application Options"))
                                .child(
                                    Button::new("close-drawer")
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::new(IconName::X))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.menu_open = false;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .id("menu-drawer-scroll")
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_h_0()
                                .p_3()
                                .gap_3()
                                .overflow_y_scrollbar()
                                // Appearance card
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .p_2p5()
                                        .rounded_md()
                                        .bg(theme.secondary)
                                        .border_1()
                                        .border_color(theme.border)
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .child("Appearance"),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .child({
                                                    let mut b = Button::new("theme-dark")
                                                        .xsmall()
                                                        .icon(Icon::new(IconName::Moon))
                                                        .label("Dark")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.set_theme_mode(AppTheme::Dark, cx);
                                                        }));
                                                    if self.active_theme == AppTheme::Dark {
                                                        b = b.primary();
                                                    }
                                                    b
                                                })
                                                .child({
                                                    let mut b = Button::new("theme-light")
                                                        .xsmall()
                                                        .icon(Icon::new(IconName::Sun))
                                                        .label("Light")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.set_theme_mode(
                                                                AppTheme::Light,
                                                                cx,
                                                            );
                                                        }));
                                                    if self.active_theme == AppTheme::Light {
                                                        b = b.primary();
                                                    }
                                                    b
                                                }),
                                        ),
                                )
                                // Multi-camera manager card
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .p_2p5()
                                        .rounded_md()
                                        .bg(theme.secondary)
                                        .border_1()
                                        .border_color(theme.border)
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_semibold()
                                                        .child("Cameras"),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(format!(
                                                            "{} configured",
                                                            self.snapshot.cameras.len()
                                                        )),
                                                ),
                                        )
                                        .child(cameras_list)
                                        .child(
                                            div()
                                                .pt_2()
                                                .border_t_1()
                                                .border_color(theme.border)
                                                .flex()
                                                .flex_col()
                                                .gap_1p5()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child("Add Camera"),
                                                )
                                                .child(
                                                    Input::new(&self.new_cam_name_input).xsmall(),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_1p5()
                                                        .child(
                                                            div().flex_1().child(
                                                                Input::new(&self.new_cam_ip_input)
                                                                    .xsmall(),
                                                            ),
                                                        )
                                                        .child(
                                                            Button::new("add-camera-btn")
                                                                .xsmall()
                                                                .primary()
                                                                .icon(Icon::new(IconName::Plus))
                                                                .label("Add")
                                                                .on_click(cx.listener(
                                                                    |this, _, window, cx| {
                                                                        let name = this
                                                                            .new_cam_name_input
                                                                            .read(cx)
                                                                            .value()
                                                                            .trim()
                                                                            .to_owned();
                                                                        let raw_ip = this
                                                                            .new_cam_ip_input
                                                                            .read(cx)
                                                                            .value()
                                                                            .trim()
                                                                            .to_owned();
                                                                        let ip = if raw_ip
                                                                            .is_empty()
                                                                        {
                                                                            None
                                                                        } else {
                                                                            match raw_ip
                                                                                .parse::<IpAddr>()
                                                                            {
                                                                                Ok(ip) => Some(ip),
                                                                                Err(_) => {
                                                                                    this.snapshot.banner = Some(crate::backend::BannerMessage {
                                                                                        seq: 0,
                                                                                        is_error: true,
                                                                                        text: format!("Invalid camera IP: {raw_ip:?}"),
                                                                                    });
                                                                                    cx.notify();
                                                                                    return;
                                                                                }
                                                                            }
                                                                        };
                                                                        this.backend
                                                                            .add_camera(name, ip);
                                                                        this.new_cam_name_input
                                                                            .update(cx, |s, cx| {
                                                                                s.set_value(
                                                                                    "", window, cx,
                                                                                )
                                                                            });
                                                                        this.new_cam_ip_input
                                                                            .update(cx, |s, cx| {
                                                                                s.set_value(
                                                                                    "", window, cx,
                                                                                )
                                                                            });
                                                                    },
                                                                )),
                                                        ),
                                                ),
                                        ),
                                )
                                // Virtual Cameras (macOS CMIOExtension) card
                                .child(vcam_card)
                                // Active camera motion preferences
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .p_2p5()
                                        .rounded_md()
                                        .bg(theme.secondary)
                                        .border_1()
                                        .border_color(theme.border)
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .child("Motion Preferences (Active Camera)"),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .child("Default Speed (1–24)"),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_1()
                                                        .child(
                                                            Button::new("speed-dec")
                                                                .xsmall()
                                                                .label("−")
                                                                .on_click(cx.listener(
                                                                    move |this, _, window, cx| {
                                                                        let next = speed_cfg
                                                                            .saturating_sub(1)
                                                                            .max(1);
                                                                        this.speed_input.update(
                                                                            cx,
                                                                            |s, cx| {
                                                                                s.set_value(
                                                                                    format!(
                                                                                        "{next}"
                                                                                    ),
                                                                                    window,
                                                                                    cx,
                                                                                )
                                                                            },
                                                                        );
                                                                        this.backend
                                                                            .update_motion_config(
                                                                                next,
                                                                                inverted_cfg,
                                                                                arc_cfg,
                                                                                trim_cfg,
                                                                            );
                                                                    },
                                                                )),
                                                        )
                                                        .child(
                                                            div().w(px(56.0)).child(
                                                                Input::new(&self.speed_input)
                                                                    .xsmall(),
                                                            ),
                                                        )
                                                        .child(
                                                            Button::new("speed-inc")
                                                                .xsmall()
                                                                .label("+")
                                                                .on_click(cx.listener(
                                                                    move |this, _, window, cx| {
                                                                        let next = (speed_cfg + 1)
                                                                            .min(24);
                                                                        this.speed_input.update(
                                                                            cx,
                                                                            |s, cx| {
                                                                                s.set_value(
                                                                                    format!(
                                                                                        "{next}"
                                                                                    ),
                                                                                    window,
                                                                                    cx,
                                                                                )
                                                                            },
                                                                        );
                                                                        this.backend
                                                                            .update_motion_config(
                                                                                next,
                                                                                inverted_cfg,
                                                                                arc_cfg,
                                                                                trim_cfg,
                                                                            );
                                                                    },
                                                                )),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            Switch::new("cfg-inverted")
                                                .label("Inverted / Overhead Mount")
                                                .checked(inverted_cfg)
                                                .on_change(cx.listener(
                                                    move |this, v: &bool, _, _| {
                                                        this.backend.update_motion_config(
                                                            speed_cfg, *v, arc_cfg, trim_cfg,
                                                        );
                                                    },
                                                )),
                                        )
                                        .child(
                                            Switch::new("cfg-arc")
                                                .label("Center-Crossing Singularity Arc")
                                                .checked(arc_cfg)
                                                .on_change(cx.listener(
                                                    move |this, v: &bool, _, _| {
                                                        this.backend.update_motion_config(
                                                            speed_cfg,
                                                            inverted_cfg,
                                                            *v,
                                                            trim_cfg,
                                                        );
                                                    },
                                                )),
                                        )
                                        .child(
                                            Switch::new("cfg-trim")
                                                .label("Motor-Encoder Roll Trim")
                                                .checked(trim_cfg)
                                                .on_change(cx.listener(
                                                    move |this, v: &bool, _, _| {
                                                        this.backend.update_motion_config(
                                                            speed_cfg,
                                                            inverted_cfg,
                                                            arc_cfg,
                                                            *v,
                                                        );
                                                    },
                                                )),
                                        ),
                                )
                                // Game Controller card
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1p5()
                                        .p_2p5()
                                        .rounded_md()
                                        .bg(theme.secondary)
                                        .border_1()
                                        .border_color(theme.border)
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_semibold()
                                                        .child("Game Controller"),
                                                )
                                                .child(
                                                    Switch::new("gamepad-enabled")
                                                        .label(if gp.enabled {
                                                            "Enabled"
                                                        } else {
                                                            "Disabled"
                                                        })
                                                        .checked(gp.enabled)
                                                        .on_change(cx.listener(
                                                            |this, checked: &bool, _, cx| {
                                                                this.backend
                                                                    .set_gamepad_enabled(*checked);
                                                                this.snapshot.gamepad.enabled =
                                                                    *checked;
                                                                cx.notify();
                                                            },
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    div()
                                                        .w(px(7.0))
                                                        .h(px(7.0))
                                                        .rounded_full()
                                                        .bg(gp_dot),
                                                )
                                                .child(div().text_xs().child(gp_text)),
                                        )
                                        .child(
                                            Checkbox::new("gamepad-background")
                                                .label("Allow controller input while unfocused")
                                                .checked(gp.background_input)
                                                .on_change(cx.listener(
                                                    |this, checked: &bool, _, cx| {
                                                        this.backend.set_gamepad_background_input(
                                                            *checked,
                                                        );
                                                        this.snapshot.gamepad.background_input =
                                                            *checked;
                                                        cx.notify();
                                                    },
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap_0p5()
                                                .pt_1()
                                                .border_t_1()
                                                .border_color(theme.border)
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("L-Stick / D-Pad: Pan/Tilt • L1/R1: Axis Lock • L2/R2: Zoom")
                                                .child("R-Stick X: Roll (R3: 0°) • A/X: Next/Prev Shot")
                                                .child("Y: Save • B: STOP"),
                                        ),
                                )
                                // Local WS API + Hardware Boot Home
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .p_2p5()
                                        .rounded_md()
                                        .bg(theme.secondary)
                                        .border_1()
                                        .border_color(theme.border)
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .child("Local API & Hardware"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(ws_info),
                                        )
                                        .child(if self.confirm_boot_home {
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    Button::new("boot-home-confirm")
                                                        .xsmall()
                                                        .danger()
                                                        .label("Confirm Slot 0 Boot Home")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.confirm_boot_home = false;
                                                            this.backend.send_command(
                                                                Command::SetBootHome {
                                                                    slot: 0,
                                                                    name: "Nadir Home".to_owned(),
                                                                },
                                                            );
                                                            cx.notify();
                                                        })),
                                                )
                                                .child(
                                                    Button::new("boot-home-cancel")
                                                        .xsmall()
                                                        .label("Cancel")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.confirm_boot_home = false;
                                                            cx.notify();
                                                        })),
                                                )
                                        } else {
                                            div().child(
                                                Button::new("boot-home-ask")
                                                    .xsmall()
                                                    .label("Set Hardware Boot Home (Slot 0)")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_boot_home = true;
                                                        cx.notify();
                                                    })),
                                            )
                                        }),
                                ),
                        ),
                )
                // Clickable overlay backdrop to close drawer
                .child(
                    div()
                        .id("drawer-backdrop")
                        .flex_1()
                        .h_full()
                        .bg(theme.overlay)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.menu_open = false;
                            cx.notify();
                        })),
                ),
        )
    }

    fn render_shots_column(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let shots = &self.snapshot.shots;
        let active_id = self.snapshot.active_shot_id;
        let boot_id = self.snapshot.boot_shot_id;
        let active_cam_id = self.snapshot.active_camera_id;
        let multi_cam = self.snapshot.cameras.len() > 1;
        let connected_cams = self.snapshot.cameras.iter().filter(|c| c.connected).count();
        let all_ids: Vec<Uuid> = shots.iter().map(|s| s.id).collect();
        let total = shots.len();

        let first_cam_id = self.snapshot.cameras.first().map(|c| c.id);
        let filtered_indices: Vec<usize> = shots
            .iter()
            .enumerate()
            .filter(|(_, s)| match self.shot_filter {
                ShotFilter::All => true,
                ShotFilter::LinkedOnly => !s.linked_poses.is_empty(),
                ShotFilter::ActiveCamera => {
                    let owner_known = s
                        .camera_id
                        .is_some_and(|cid| self.snapshot.cameras.iter().any(|c| c.id == cid));
                    !multi_cam
                        || !owner_known
                        || s.camera_id == Some(active_cam_id)
                        || s.linked_poses.iter().any(|p| p.camera_id == active_cam_id)
                }
            })
            .map(|(idx, _)| idx)
            .collect();

        let mut list = div()
            .id("shots-list")
            .flex()
            .flex_col()
            .gap_2()
            .flex_1()
            .min_h_0()
            .pr_2()
            .overflow_y_scrollbar();

        if filtered_indices.is_empty() {
            let empty_msg = if shots.is_empty() {
                "No saved shots yet. Steer the camera and click Save."
            } else {
                "No shots match this filter."
            };
            list = list.child(
                div()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(empty_msg),
            );
        }

        for idx in filtered_indices {
            let shot = &shots[idx];
            let shot_id = shot.id;
            let shot_name = shot.name.clone();
            let is_active = active_id == Some(shot_id);
            let is_boot = boot_id == Some(shot_id);
            let is_renaming = self.renaming_shot_id == Some(shot_id);
            let linked_count = shot.linked_poses.len();
            let active_is_linked_secondary = shot
                .linked_poses
                .iter()
                .any(|p| p.camera_id == active_cam_id);
            let active_is_primary = match shot.camera_id {
                Some(cid) => cid == active_cam_id,
                None => first_cam_id.is_none() || first_cam_id == Some(active_cam_id),
            };
            let active_can_edit_roll_trim = active_is_primary || active_is_linked_secondary;
            let (shot_roll_trim, has_roll_joint) = if active_is_linked_secondary {
                shot.linked_poses
                    .iter()
                    .find(|p| p.camera_id == active_cam_id)
                    .map(|p| (p.roll_encoder_trim, p.roll_joint_deg.is_some()))
                    .unwrap_or((None, false))
            } else {
                (shot.roll_encoder_trim, shot.roll_joint_deg.is_some())
            };
            let next_roll_trim = match shot_roll_trim {
                None => Some(false),
                Some(false) if has_roll_joint => Some(true),
                Some(false) | Some(true) => None,
            };
            let roll_trim_label = match shot_roll_trim {
                None => "Roll: Auto",
                Some(false) => "Roll: Exact",
                Some(true) => "Roll: Trim",
            };

            let meta = format!(
                "P {:+.1}°  T {:+.1}°  Z {:.2}x  R {:+.1}°{}",
                shot.pan_deg,
                shot.tilt_deg,
                shot.zoom,
                shot.roll_bias,
                if shot.exposure.is_some() || shot.white_balance.is_some() || shot.focus.is_some() {
                    "  +Img"
                } else {
                    ""
                }
            );

            let up_ids = if idx > 0 {
                let mut reordered = all_ids.clone();
                reordered.swap(idx, idx - 1);
                Some(reordered)
            } else {
                None
            };
            let down_ids = if idx + 1 < total {
                let mut reordered = all_ids.clone();
                reordered.swap(idx, idx + 1);
                Some(reordered)
            } else {
                None
            };

            let mut card = div()
                .flex()
                .flex_col()
                .gap_1p5()
                .p_2p5()
                .rounded_md()
                .bg(theme.secondary)
                .border_1()
                .border_color(if is_active {
                    theme.primary
                } else {
                    theme.border
                });

            if is_renaming {
                card = card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&self.rename_input).xsmall()),
                        )
                        .child(
                            Button::new(SharedString::from(format!("rename-ok-{shot_id}")))
                                .xsmall()
                                .primary()
                                .label("Save")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let new_name =
                                        this.rename_input.read(cx).value().trim().to_owned();
                                    if !new_name.is_empty() {
                                        this.backend.send_command(Command::RenameShot {
                                            id: shot_id,
                                            name: new_name,
                                        });
                                    }
                                    this.renaming_shot_id = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("rename-cancel-{shot_id}")))
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.renaming_shot_id = None;
                                    cx.notify();
                                })),
                        ),
                );
            } else {
                let mut header = div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().text_sm().font_semibold().child(shot_name.clone()));
                let mut badges = div().flex().flex_wrap().items_center().gap_1();
                if linked_count > 0 {
                    badges = badges.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(theme.accent)
                            .text_xs()
                            .text_color(theme.accent_foreground)
                            .child(format!("{} cams", linked_count + 1)),
                    );
                } else if multi_cam && let Some(cid) = shot.camera_id {
                    badges = badges.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(theme.muted)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(self.camera_label_by_id(cid)),
                    );
                }
                if is_boot {
                    badges = badges.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgba(0xf59e0b2a))
                            .text_xs()
                            .text_color(rgb(0xd97706))
                            .child("Boot"),
                    );
                }
                if is_active {
                    badges = badges.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(theme.accent)
                            .text_xs()
                            .text_color(theme.primary)
                            .child("Active"),
                    );
                }
                header = header.child(badges);
                card = card.child(header);
            }

            let mut actions = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(
                    Button::new(SharedString::from(format!("recall-{shot_id}")))
                        .xsmall()
                        .primary()
                        .label("Recall")
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.backend.send_command(Command::RecallShot {
                                id: shot_id,
                                speed: None,
                                apply_image_settings: None,
                            });
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("update-{shot_id}")))
                        .xsmall()
                        .label("Update")
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.backend.send_command(Command::UpdateShot {
                                id: shot_id,
                                include_image_settings: None,
                            });
                        })),
                );

            if multi_cam && !active_is_primary {
                if active_is_linked_secondary {
                    actions = actions.child(
                        Button::new(SharedString::from(format!("unlink-{shot_id}")))
                            .xsmall()
                            .label("Unlink")
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.backend.unlink_camera_from_shot(shot_id, active_cam_id);
                            })),
                    );
                } else {
                    actions = actions.child(
                        Button::new(SharedString::from(format!("link-{shot_id}")))
                            .xsmall()
                            .icon(Icon::new(IconName::Link2))
                            .label("Link")
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.backend.link_active_camera_to_shot(
                                    shot_id,
                                    this.include_image_on_save,
                                );
                            })),
                    );
                }
            }

            actions = actions
                .child(
                    Button::new(SharedString::from(format!("rename-{shot_id}")))
                        .xsmall()
                        .label("Rename")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.renaming_shot_id = Some(shot_id);
                            let existing = shot_name.clone();
                            this.rename_input.update(cx, |s, cx| {
                                s.set_value(existing, window, cx);
                            });
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("boot-{shot_id}")))
                        .xsmall()
                        .label(if is_boot { "Unboot" } else { "Boot" })
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.backend.send_command(Command::SetBootShot {
                                id: if is_boot { None } else { Some(shot_id) },
                            });
                        })),
                )
                .children(active_can_edit_roll_trim.then(|| {
                    let mut b = Button::new(SharedString::from(format!("roll-trim-{shot_id}")))
                        .xsmall()
                        .label(roll_trim_label)
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.backend.set_shot_roll_encoder_trim(
                                shot_id,
                                active_cam_id,
                                next_roll_trim,
                            );
                        }));
                    if shot_roll_trim.is_some() {
                        b = b.primary();
                    }
                    b
                }))
                .child(
                    Button::new(SharedString::from(format!("up-{shot_id}")))
                        .xsmall()
                        .ghost()
                        .label("↑")
                        .on_click(cx.listener(move |this, _, _, _| {
                            if let Some(ids) = up_ids.clone() {
                                this.backend.send_command(Command::ReorderShots { ids });
                            }
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("down-{shot_id}")))
                        .xsmall()
                        .ghost()
                        .label("↓")
                        .on_click(cx.listener(move |this, _, _, _| {
                            if let Some(ids) = down_ids.clone() {
                                this.backend.send_command(Command::ReorderShots { ids });
                            }
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("del-{shot_id}")))
                        .xsmall()
                        .ghost()
                        .label("Del")
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.backend
                                .send_command(Command::DeleteShot { id: shot_id });
                        })),
                );

            card = card
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(meta),
                )
                .child(actions);

            list = list.child(card);
        }

        let filter_bar = multi_cam.then(|| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .child({
                    let mut b = Button::new("filter-active-cam")
                        .xsmall()
                        .label("This Cam")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.shot_filter = ShotFilter::ActiveCamera;
                            cx.notify();
                        }));
                    if self.shot_filter == ShotFilter::ActiveCamera {
                        b = b.primary();
                    }
                    b
                })
                .child({
                    let mut b = Button::new("filter-all-cams")
                        .xsmall()
                        .label("All")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.shot_filter = ShotFilter::All;
                            cx.notify();
                        }));
                    if self.shot_filter == ShotFilter::All {
                        b = b.primary();
                    }
                    b
                })
                .child({
                    let mut b = Button::new("filter-linked-cams")
                        .xsmall()
                        .label("Linked")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.shot_filter = ShotFilter::LinkedOnly;
                            cx.notify();
                        }));
                    if self.shot_filter == ShotFilter::LinkedOnly {
                        b = b.primary();
                    }
                    b
                })
        });

        let link_checkbox = multi_cam.then(|| {
            Checkbox::new("link-all-save")
                .label(format!(
                    "Link all connected cameras ({connected_cams} online)"
                ))
                .checked(self.link_all_on_save)
                .on_change(cx.listener(|this, checked: &bool, _, cx| {
                    this.link_all_on_save = *checked;
                    cx.notify();
                }))
        });

        div()
            .flex()
            .flex_col()
            .w(px(320.0))
            .h_full()
            .p_3()
            .gap_2p5()
            .border_r_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().font_semibold().child("Saved Shots"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{total} saved")),
                    ),
            )
            .children(filter_bar)
            // Save new shot form
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_2p5()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .child(Input::new(&self.shot_name_input).small()),
                            )
                            .child(
                                Button::new("save-shot")
                                    .small()
                                    .primary()
                                    .label("Save")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_new_shot(window, cx);
                                    })),
                            ),
                    )
                    .child(
                        Checkbox::new("include-img-save")
                            .label("Include exposure / WB / focus")
                            .checked(self.include_image_on_save)
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                this.include_image_on_save = *checked;
                                cx.notify();
                            })),
                    )
                    .children(link_checkbox),
            )
            .child(list)
    }

    fn render_virtual_cameras_card(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let snap = &self.preview_snapshot;
        let ext = &snap.extension_status;
        let vcams = &self.snapshot.config.virtual_cameras;

        let (ext_badge, ext_dot) = match ext.state {
            ExtensionState::Active => ("Active", rgb(0x22c55e)),
            ExtensionState::Installing => ("Installing…", rgb(0x38bdf8)),
            ExtensionState::NeedsApproval => ("Needs Approval", rgb(0xf59e0b)),
            ExtensionState::NotInstalled => ("Not Installed", rgb(0x64748b)),
            ExtensionState::Error => ("Error", rgb(0xef4444)),
            ExtensionState::Unknown => {
                if snap.using_native_mac_helper {
                    ("Checking…", rgb(0x64748b))
                } else {
                    ("App Bundle Required", rgb(0x64748b))
                }
            }
        };

        let mut list = div().flex().flex_col().gap_1p5();
        for vc in vcams {
            let vc_id = vc.id;
            let vc_name = vc.name.clone();
            let vc_enabled = vc.enabled;
            let vc_res = vc.output_resolution;
            let vc_cfr = vc.constant_fps;
            let is_primary = vc_id == DEFAULT_VIRTUAL_CAMERA_ID;
            let is_editing = self.editing_vcam_id == Some(vc_id);
            let is_live = snap
                .active_virtual_cameras
                .iter()
                .any(|id| id.eq_ignore_ascii_case(&vc_id.to_string()));
            let dot = if is_live {
                rgb(0x22c55e)
            } else if vc_enabled {
                rgb(0x38bdf8)
            } else {
                rgb(0x64748b)
            };

            let mut row = div()
                .flex()
                .flex_col()
                .gap_1p5()
                .p_2()
                .rounded_md()
                .bg(theme.background)
                .border_1()
                .border_color(if is_live { theme.primary } else { theme.border });

            if is_editing {
                let enabled_copy = vc_enabled;
                row = row
                    .child(Input::new(&self.edit_vcam_name_input).xsmall())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!("save-vcam-{vc_id}")))
                                    .xsmall()
                                    .primary()
                                    .label("Save")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let next_name = this
                                            .edit_vcam_name_input
                                            .read(cx)
                                            .value()
                                            .trim()
                                            .to_owned();
                                        this.backend.update_virtual_camera(
                                            vc_id,
                                            next_name,
                                            enabled_copy,
                                            vc_res,
                                            vc_cfr,
                                        );
                                        this.editing_vcam_id = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("cancel-vcam-{vc_id}")))
                                    .xsmall()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.editing_vcam_id = None;
                                        cx.notify();
                                    })),
                            ),
                    );
            } else {
                let name_for_toggle = vc_name.clone();
                let name_for_edit = vc_name.clone();
                let mut res_row = div().flex().flex_wrap().items_center().gap_1();
                {
                    let n = vc_name.clone();
                    let mut b = Button::new(SharedString::from(format!("vcam-res-match-{vc_id}")))
                        .xsmall()
                        .label("Match")
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.backend.update_virtual_camera(
                                vc_id,
                                n.clone(),
                                vc_enabled,
                                None,
                                vc_cfr,
                            );
                        }));
                    if vc_res.is_none() {
                        b = b.primary();
                    }
                    res_row = res_row.child(b);
                }
                for (w, h) in STANDARD_VCAM_RESOLUTIONS {
                    let n = vc_name.clone();
                    let mut b =
                        Button::new(SharedString::from(format!("vcam-res-{w}x{h}-{vc_id}")))
                            .xsmall()
                            .label(short_resolution_label((w, h)))
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.backend.update_virtual_camera(
                                    vc_id,
                                    n.clone(),
                                    vc_enabled,
                                    Some((w, h)),
                                    vc_cfr,
                                );
                            }));
                    if vc_res == Some((w, h)) {
                        b = b.primary();
                    }
                    res_row = res_row.child(b);
                }

                let name_for_cfr = vc_name.clone();
                let mut cfr_btn = Button::new(SharedString::from(format!("vcam-cfr-{vc_id}")))
                    .xsmall()
                    .label(if vc_cfr {
                        "Pacing: Constant FPS"
                    } else {
                        "Pacing: Pass-through"
                    })
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.backend.update_virtual_camera(
                            vc_id,
                            name_for_cfr.clone(),
                            vc_enabled,
                            vc_res,
                            !vc_cfr,
                        );
                    }));
                if vc_cfr {
                    cfr_btn = cfr_btn.primary();
                }

                let mut actions = div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child({
                        let mut b = Button::new(SharedString::from(format!("vcam-toggle-{vc_id}")))
                            .xsmall()
                            .label(if vc_enabled { "On" } else { "Off" })
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.backend.update_virtual_camera(
                                    vc_id,
                                    name_for_toggle.clone(),
                                    !vc_enabled,
                                    vc_res,
                                    vc_cfr,
                                );
                            }));
                        if vc_enabled {
                            b = b.primary();
                        }
                        b
                    })
                    .child(
                        Button::new(SharedString::from(format!("vcam-rename-{vc_id}")))
                            .xsmall()
                            .ghost()
                            .label("Rename")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.editing_vcam_id = Some(vc_id);
                                this.edit_vcam_name_input.update(cx, |s, cx| {
                                    s.set_value(name_for_edit.clone(), window, cx);
                                });
                                cx.notify();
                            })),
                    );
                if !is_primary {
                    actions = actions.child(
                        Button::new(SharedString::from(format!("vcam-del-{vc_id}")))
                            .xsmall()
                            .ghost()
                            .icon(Icon::new(IconName::X))
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.backend.remove_virtual_camera(vc_id);
                            })),
                    );
                }

                row = row
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(div().size(px(7.0)).rounded_full().bg(dot))
                                    .child(div().text_xs().font_semibold().child(vc_name)),
                            )
                            .child(actions),
                    )
                    .child(res_row)
                    .child(div().flex().items_center().child(cfr_btn));
            }

            list = list.child(row);
        }

        let can_add = vcams.len() < MAX_VIRTUAL_CAMERAS;
        let feed_btn = if snap.running {
            Button::new("vcam-stop-feed")
                .xsmall()
                .label("Stop Feed")
                .on_click(cx.listener(|this, _, _, _| {
                    this.preview.stop();
                }))
        } else {
            Button::new("vcam-start-feed")
                .xsmall()
                .primary()
                .label("Start Feed")
                .on_click(cx.listener(|this, _, _, _| {
                    let preview_active =
                        this.preview_visible || this.preview_popped.load(Ordering::Acquire);
                    let params = this.preferred_capture_params_for_active(preview_active);
                    this.preview.start_capture(params);
                }))
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2p5()
            .rounded_md()
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_xs().font_semibold().child("Virtual Cameras"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().size(px(7.0)).rounded_full().bg(ext_dot))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(ext_badge),
                            ),
                    ),
            )
            .children(ext.message.as_ref().map(|msg| {
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(msg.clone())
            }))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Pass-through has lowest latency; Constant FPS fills brief dips smoothly for Discord/Zoom. Changing capture resolution or FPS refreshes connected apps."),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("vcam-activate-ext")
                            .xsmall()
                            .primary()
                            .label(if ext.state == ExtensionState::Active {
                                "Re-activate Extension"
                            } else {
                                "Activate Extension"
                            })
                            .on_click(cx.listener(|this, _, _, _| {
                                this.preview.install_extension();
                            })),
                    )
                    .child(
                        Button::new("vcam-refresh-ext")
                            .xsmall()
                            .ghost()
                            .icon(Icon::new(IconName::RefreshCw))
                            .on_click(cx.listener(|this, _, _, _| {
                                this.preview.refresh_extension_status();
                                this.preview.sync_virtual_cameras(
                                    this.snapshot.config.virtual_cameras.clone(),
                                );
                            })),
                    )
                    .child(feed_btn),
            )
            .child(list)
            .children(can_add.then(|| {
                div()
                    .pt_1p5()
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.new_vcam_name_input).xsmall()),
                    )
                    .child(
                        Button::new("add-vcam-btn")
                            .xsmall()
                            .primary()
                            .icon(Icon::new(IconName::Plus))
                            .label("Add")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let name =
                                    this.new_vcam_name_input.read(cx).value().trim().to_owned();
                                this.backend.add_virtual_camera(name);
                                this.new_vcam_name_input
                                    .update(cx, |s, cx| s.set_value("", window, cx));
                            })),
                    )
            }))
    }

    fn render_inline_preview_card(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if !self.preview_visible || self.preview_popped.load(Ordering::Acquire) {
            return None;
        }
        let theme = cx.theme();
        let snap = &self.preview_snapshot;
        let current_device = snap.selected_device.clone();
        let current_cap_res = snap.capture_resolution;
        let current_fps = snap.target_fps;
        let current_lock = snap.lock_capture_config;
        let current_res = snap.target_resolution;
        let cap_choices = build_capture_resolution_choices(&snap.supported_resolutions);
        let res_choices = build_resolution_choices(&snap.supported_resolutions);

        let meta_badge = format_capture_badge(snap);

        // Capture resolution + FPS + lock mode controls
        let mut capture_row = div().flex().flex_wrap().items_center().gap_1().child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Capture:"),
        );
        {
            let dev = current_device.clone();
            let mut b = Button::new("inline-cap-auto")
                .xsmall()
                .label("Auto")
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_capture_with(
                        dev.clone(),
                        None,
                        current_fps,
                        current_lock,
                        current_res,
                        true,
                    );
                }));
            if current_cap_res.is_none() {
                b = b.primary();
            }
            capture_row = capture_row.child(b);
        }
        for (w, h) in cap_choices {
            let dev = current_device.clone();
            let mut b = Button::new(SharedString::from(format!("inline-cap-{w}x{h}")))
                .xsmall()
                .label(short_resolution_label((w, h)))
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_capture_with(
                        dev.clone(),
                        Some((w, h)),
                        current_fps,
                        current_lock,
                        current_res,
                        true,
                    );
                }));
            if current_cap_res == Some((w, h)) {
                b = b.primary();
            }
            capture_row = capture_row.child(b);
        }

        capture_row = capture_row.child(
            div()
                .pl_1()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("FPS:"),
        );
        {
            let dev = current_device.clone();
            let mut b = Button::new("inline-fps-auto")
                .xsmall()
                .label("Auto")
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_capture_with(
                        dev.clone(),
                        current_cap_res,
                        None,
                        current_lock,
                        current_res,
                        true,
                    );
                }));
            if current_fps.is_none() {
                b = b.primary();
            }
            capture_row = capture_row.child(b);
        }
        for fps in STANDARD_CAPTURE_FPS {
            let dev = current_device.clone();
            let mut b = Button::new(SharedString::from(format!("inline-fps-{fps}")))
                .xsmall()
                .label(format!("{fps}"))
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_capture_with(
                        dev.clone(),
                        current_cap_res,
                        Some(fps),
                        current_lock,
                        current_res,
                        true,
                    );
                }));
            if current_fps == Some(fps) {
                b = b.primary();
            }
            capture_row = capture_row.child(b);
        }
        {
            let mut lock_btn = Button::new("inline-lock-config")
                .xsmall()
                .label(if current_lock {
                    "Lock: Strict"
                } else {
                    "Lock: Coop"
                })
                .on_click(cx.listener(|this, _, _, _| {
                    this.toggle_capture_lock_mode();
                }));
            if current_lock {
                lock_btn = lock_btn.primary();
            }
            capture_row = capture_row.child(lock_btn);
        }

        let mut res_row = div().flex().flex_wrap().items_center().gap_1().child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Preview:"),
        );
        {
            let mut b = Button::new("inline-res-native")
                .xsmall()
                .label("Native")
                .on_click(cx.listener(|this, _, _, _| {
                    this.update_preview_scale(None);
                }));
            if current_res.is_none() {
                b = b.primary();
            }
            res_row = res_row.child(b);
        }
        for (w, h) in res_choices {
            let mut b = Button::new(SharedString::from(format!("inline-res-{w}x{h}")))
                .xsmall()
                .label(short_resolution_label((w, h)))
                .on_click(cx.listener(move |this, _, _, _| {
                    this.update_preview_scale(Some((w, h)));
                }));
            if current_res == Some((w, h)) {
                b = b.primary();
            }
            res_row = res_row.child(b);
        }

        let mut dev_row = div().flex().flex_wrap().items_center().gap_1();
        for (idx, name) in snap.devices.iter().enumerate() {
            let name_click = name.clone();
            let active = snap.selected_device.as_deref() == Some(name.as_str());
            let mut b = Button::new(SharedString::from(format!("inline-dev-{idx}")))
                .xsmall()
                .label(name.clone())
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_capture_with(
                        Some(name_click.clone()),
                        current_cap_res,
                        current_fps,
                        current_lock,
                        current_res,
                        true,
                    );
                }));
            if active {
                b = b.primary();
            }
            dev_row = dev_row.child(b);
        }

        let warning_el = snap.warning.as_ref().map(|warn| {
            let col = if snap.lock_state == CaptureLockState::ExternalLock {
                rgb(0xf59e0b).into()
            } else {
                theme.muted_foreground
            };
            div().text_xs().text_color(col).child(warn.clone())
        });

        let fps_hint = if self.fps_below_target_hint
            && let Some(target_fps) = snap.target_fps
        {
            Some(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "Source is below {target_fps} fps — Auto Exposure can slow shutter in low light. Switch to Manual exposure with a fast shutter for locked sensor FPS (or enable Constant FPS on a virtual camera to smooth cadence)."
                    )),
            )
        } else {
            None
        };

        let viewport = if let Some(frame) = &self.rendered_preview_frame {
            div()
                .w_full()
                .h(px(260.0))
                .rounded_md()
                .overflow_hidden()
                .bg(rgb(0x05070b))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    img(Arc::clone(frame))
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
        } else {
            let msg = snap.error.clone().unwrap_or_else(|| {
                if snap.running {
                    format!(
                        "Waiting for frames ({})…",
                        format_resolution_label(current_cap_res)
                    )
                } else if self.snapshot.status.power_state == PowerState::Hibernating {
                    "Camera is sleeping — wake the camera to stream.".to_owned()
                } else {
                    "Click Start to stream the UVC feed.".to_owned()
                }
            });
            div()
                .w_full()
                .h(px(200.0))
                .rounded_md()
                .bg(rgb(0x05070b))
                .flex()
                .items_center()
                .justify_center()
                .p_3()
                .child(div().text_xs().text_color(rgb(0x94a3b8)).child(msg))
        };

        Some(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap_2()
                .p_2p5()
                .rounded_md()
                .bg(theme.secondary)
                .border_1()
                .border_color(theme.border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .min_w_0()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .child(div().text_sm().font_semibold().child("Live Preview"))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(meta_badge),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap_1()
                                .child(
                                    Button::new("inline-prev-vcams")
                                        .xsmall()
                                        .ghost()
                                        .label("Virtual Cams")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.menu_open = true;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("inline-prev-refresh")
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::new(IconName::RefreshCw))
                                        .on_click(cx.listener(|this, _, _, _| {
                                            this.preview.refresh_devices();
                                        })),
                                )
                                .child(if snap.running {
                                    Button::new("inline-prev-stop")
                                        .xsmall()
                                        .label("Stop")
                                        .on_click(cx.listener(|this, _, _, _| {
                                            this.preview.stop();
                                        }))
                                } else {
                                    let dev = current_device.clone();
                                    Button::new("inline-prev-start")
                                        .xsmall()
                                        .primary()
                                        .label("Start")
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            this.restart_capture_with(
                                                dev.clone(),
                                                current_cap_res,
                                                current_fps,
                                                current_lock,
                                                current_res,
                                                true,
                                            );
                                        }))
                                })
                                .child(
                                    Button::new("inline-prev-popout")
                                        .xsmall()
                                        .icon(Icon::new(IconName::ExternalLink))
                                        .label("Pop Out")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.open_popout_preview(cx);
                                        })),
                                )
                                .child(
                                    Button::new("inline-prev-hide")
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::new(IconName::X))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_inline_preview(cx);
                                        })),
                                ),
                        ),
                )
                .children(warning_el)
                .children(fps_hint)
                .child(viewport)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(dev_row)
                        .child(capture_row)
                        .child(res_row),
                ),
        )
    }

    fn render_motion_column(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let inline_preview = self.render_inline_preview_card(cx);
        let theme = cx.theme();
        let st = &self.snapshot.status;
        let lock = st.axis_lock;
        let step_deg = self.nudge_step_deg;

        let pose_summary = format!(
            "Pan {}   Tilt {}   Zoom {}   Roll {}",
            st.pan_deg
                .map(|v| format!("{v:+.2}°"))
                .unwrap_or_else(|| "—".to_owned()),
            st.tilt_deg
                .map(|v| format!("{v:+.2}°"))
                .unwrap_or_else(|| "—".to_owned()),
            st.zoom
                .map(|v| format!("{v:.2}x"))
                .unwrap_or_else(|| "—".to_owned()),
            st.roll_bias
                .map(|v| format!("{v:+.1}°"))
                .unwrap_or_else(|| "—".to_owned()),
        );

        let telemetry_block = if let Some(t) = &st.telemetry {
            let mut box_el = div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2p5()
                .rounded_md()
                .bg(theme.secondary)
                .border_1()
                .border_color(if t.near_gravity_singularity {
                    rgb(0xf59e0b).into()
                } else {
                    theme.border
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .child("IMU & Motor Telemetry"),
                        )
                        .child(if t.near_gravity_singularity {
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgba(0xf59e0b33))
                                .text_xs()
                                .text_color(rgb(0xd97706))
                                .child("NEAR GRAVITY SINGULARITY")
                        } else {
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(t.attitude.clone())
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "Euler: roll {:+.1}°  pitch {:+.1}°  yaw {:+.1}°",
                            t.x_euler_deg, t.y_euler_deg, t.z_euler_deg
                        )),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "Joint: roll {:+.2}°  velo ({:+.1}, {:+.1}, {:+.1})°/s",
                            t.x_joint_deg, t.x_velo, t.y_velo, t.z_velo
                        )),
                );
            if t.warn_flag != 0 || t.error_flag != 0 {
                box_el = box_el.child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xef4444))
                        .child(format!("Flags: warn={} err={}", t.warn_flag, t.error_flag)),
                );
            }
            box_el
        } else {
            div()
                .p_2p5()
                .rounded_md()
                .bg(theme.secondary)
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("IMU telemetry unavailable (connect camera to stream live angles).")
        };

        let mut step_buttons = div().flex().items_center().gap_1();
        for &deg in &NUDGE_STEPS_DEG {
            let active = (self.nudge_step_deg - deg).abs() < 0.01;
            let mut btn = Button::new(SharedString::from(format!("step-{deg}")))
                .xsmall()
                .label(format!("{deg}°"))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.nudge_step_deg = deg;
                    this.nudge_step_input
                        .update(cx, |s, cx| s.set_value(format!("{deg}"), window, cx));
                    cx.notify();
                }));
            if active {
                btn = btn.primary();
            }
            step_buttons = step_buttons.child(btn);
        }
        step_buttons = step_buttons
            .child(
                div()
                    .w(px(58.0))
                    .child(Input::new(&self.nudge_step_input).xsmall()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("°"),
            );

        div()
            .id("motion-column")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .p_3()
            .pr_4()
            .gap_3()
            .overflow_y_scrollbar()
            .border_r_1()
            .border_color(theme.border)
            // Optional inline live preview card
            .children(inline_preview)
            // Live pose summary + Direct Pan/Tilt numeric target card
            .child(
                div()
                    .p_2p5()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_xs().font_semibold().child(pose_summary))
                            .child(if self.snapshot.moving {
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(theme.accent)
                                    .text_xs()
                                    .text_color(theme.primary)
                                    .child(format!(
                                        "Moving ({:?})",
                                        self.snapshot
                                            .moving_reason
                                            .unwrap_or(nadir_protocol::MotionReason::Jog)
                                    ))
                            } else {
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Idle")
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .pt_1p5()
                            .border_t_1()
                            .border_color(theme.border)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Pan°"),
                                    )
                                    .child(
                                        div()
                                            .w(px(72.0))
                                            .child(Input::new(&self.pan_target_input).xsmall()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Tilt°"),
                                    )
                                    .child(
                                        div()
                                            .w(px(72.0))
                                            .child(Input::new(&self.tilt_target_input).xsmall()),
                                    ),
                            )
                            .child(
                                Button::new("goto-pan-tilt")
                                    .xsmall()
                                    .primary()
                                    .label("Move to Angle")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.commit_pan_tilt_inputs(window, cx);
                                    })),
                            ),
                    ),
            )
            // Virtual joystick + Single-Axis Lock + Fine Nudges
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .w_full()
                            .child(div().text_sm().font_semibold().child("Pan / Tilt Joystick"))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child({
                                        let mut b = Button::new("lock-free")
                                            .xsmall()
                                            .label("Free")
                                            .on_click(cx.listener(|this, _, _, _| {
                                                this.backend.send_command(Command::SetAxisLock {
                                                    axis_lock: AxisLock::Free,
                                                });
                                            }));
                                        if lock == AxisLock::Free {
                                            b = b.primary();
                                        }
                                        b
                                    })
                                    .child({
                                        let mut b = Button::new("lock-pan")
                                            .xsmall()
                                            .label("Pan Only")
                                            .on_click(cx.listener(|this, _, _, _| {
                                                this.backend.send_command(Command::SetAxisLock {
                                                    axis_lock: AxisLock::PanOnly,
                                                });
                                            }));
                                        if lock == AxisLock::PanOnly {
                                            b = b.primary();
                                        }
                                        b
                                    })
                                    .child({
                                        let mut b = Button::new("lock-tilt")
                                            .xsmall()
                                            .label("Tilt Only")
                                            .on_click(cx.listener(|this, _, _, _| {
                                                this.backend.send_command(Command::SetAxisLock {
                                                    axis_lock: AxisLock::TiltOnly,
                                                });
                                            }));
                                        if lock == AxisLock::TiltOnly {
                                            b = b.primary();
                                        }
                                        b
                                    }),
                            ),
                    )
                    .child(self.joystick.clone())
                    // Single-axis deterministic VISCA nudges
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .w_full()
                            .pt_2()
                            .border_t_1()
                            .border_color(theme.border)
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Single-Axis VISCA Nudge"),
                                    )
                                    .child(step_buttons),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_center()
                                    .gap_1p5()
                                    .child(
                                        Button::new("nudge-pan-left")
                                            .small()
                                            .label(format!("← Pan -{step_deg}°"))
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.backend.send_command(Command::Nudge {
                                                    axis: NudgeAxis::Pan,
                                                    delta: -step_deg,
                                                    speed: None,
                                                });
                                            })),
                                    )
                                    .child(
                                        Button::new("nudge-tilt-up")
                                            .small()
                                            .label(format!("↑ Tilt +{step_deg}°"))
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.backend.send_command(Command::Nudge {
                                                    axis: NudgeAxis::Tilt,
                                                    delta: step_deg,
                                                    speed: None,
                                                });
                                            })),
                                    )
                                    .child(
                                        Button::new("nudge-tilt-down")
                                            .small()
                                            .label(format!("↓ Tilt -{step_deg}°"))
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.backend.send_command(Command::Nudge {
                                                    axis: NudgeAxis::Tilt,
                                                    delta: -step_deg,
                                                    speed: None,
                                                });
                                            })),
                                    )
                                    .child(
                                        Button::new("nudge-pan-right")
                                            .small()
                                            .label(format!("Pan +{step_deg}° →"))
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.backend.send_command(Command::Nudge {
                                                    axis: NudgeAxis::Pan,
                                                    delta: step_deg,
                                                    speed: None,
                                                });
                                            })),
                                    ),
                            ),
                    ),
            )
            // Zoom card (slider + direct numeric input + hold/step controls)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_sm().font_semibold().child("Zoom (1–12×)"))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .w(px(68.0))
                                            .child(Input::new(&self.zoom_input).xsmall()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("×"),
                                    ),
                            ),
                    )
                    .child(Slider::new(&self.zoom_slider))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .bg(if self.zoom_hold_dir.is_some_and(|d| d < 0.0) {
                                                theme.primary
                                            } else {
                                                theme.background
                                            })
                                            .text_color(
                                                if self.zoom_hold_dir.is_some_and(|d| d < 0.0) {
                                                    theme.primary_foreground
                                                } else {
                                                    theme.foreground
                                                },
                                            )
                                            .border_1()
                                            .border_color(theme.border)
                                            .text_xs()
                                            .cursor_pointer()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                                    this.start_hold_zoom(-0.15, cx);
                                                }),
                                            )
                                            .on_mouse_up(
                                                MouseButton::Left,
                                                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                                                    this.stop_hold_zoom(cx);
                                                }),
                                            )
                                            .on_mouse_up_out(
                                                MouseButton::Left,
                                                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                                                    this.stop_hold_zoom(cx);
                                                }),
                                            )
                                            .child("Hold Zoom −"),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .py_1()
                                            .rounded_md()
                                            .bg(if self.zoom_hold_dir.is_some_and(|d| d > 0.0) {
                                                theme.primary
                                            } else {
                                                theme.background
                                            })
                                            .text_color(
                                                if self.zoom_hold_dir.is_some_and(|d| d > 0.0) {
                                                    theme.primary_foreground
                                                } else {
                                                    theme.foreground
                                                },
                                            )
                                            .border_1()
                                            .border_color(theme.border)
                                            .text_xs()
                                            .cursor_pointer()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                                    this.start_hold_zoom(0.15, cx);
                                                }),
                                            )
                                            .on_mouse_up(
                                                MouseButton::Left,
                                                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                                                    this.stop_hold_zoom(cx);
                                                }),
                                            )
                                            .on_mouse_up_out(
                                                MouseButton::Left,
                                                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                                                    this.stop_hold_zoom(cx);
                                                }),
                                            )
                                            .child("Hold Zoom +"),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        Button::new("zoom-m05").xsmall().label("-0.5x").on_click(
                                            cx.listener(|this, _, _, _| {
                                                this.backend.send_command(Command::Nudge {
                                                    axis: NudgeAxis::Zoom,
                                                    delta: -0.5,
                                                    speed: Some(6),
                                                });
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new("zoom-m01").xsmall().label("-0.1x").on_click(
                                            cx.listener(|this, _, _, _| {
                                                this.backend.send_command(Command::Nudge {
                                                    axis: NudgeAxis::Zoom,
                                                    delta: -0.1,
                                                    speed: Some(5),
                                                });
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new("zoom-p01").xsmall().label("+0.1x").on_click(
                                            cx.listener(|this, _, _, _| {
                                                this.backend.send_command(Command::Nudge {
                                                    axis: NudgeAxis::Zoom,
                                                    delta: 0.1,
                                                    speed: Some(5),
                                                });
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new("zoom-p05").xsmall().label("+0.5x").on_click(
                                            cx.listener(|this, _, _, _| {
                                                this.backend.send_command(Command::Nudge {
                                                    axis: NudgeAxis::Zoom,
                                                    delta: 0.5,
                                                    speed: Some(6),
                                                });
                                            }),
                                        ),
                                    ),
                            ),
                    ),
            )
            // Roll trim card (slider + direct numeric input + step buttons)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_sm().font_semibold().child("Roll Trim (±10°)"))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .w(px(68.0))
                                            .child(Input::new(&self.roll_input).xsmall()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("°"),
                                    ),
                            ),
                    )
                    .child(Slider::new(&self.roll_slider))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(Button::new("roll-m05").xsmall().label("-0.5°").on_click(
                                cx.listener(|this, _, _, _| {
                                    this.backend.send_command(Command::Nudge {
                                        axis: NudgeAxis::Roll,
                                        delta: -0.5,
                                        speed: None,
                                    });
                                }),
                            ))
                            .child(Button::new("roll-m01").xsmall().label("-0.1°").on_click(
                                cx.listener(|this, _, _, _| {
                                    this.backend.send_command(Command::Nudge {
                                        axis: NudgeAxis::Roll,
                                        delta: -0.1,
                                        speed: None,
                                    });
                                }),
                            ))
                            .child(Button::new("roll-zero").xsmall().label("0.0°").on_click(
                                cx.listener(|this, _, _, _| {
                                    this.backend.send_command(Command::SetRoll { angle: 0.0 });
                                }),
                            ))
                            .child(Button::new("roll-p01").xsmall().label("+0.1°").on_click(
                                cx.listener(|this, _, _, _| {
                                    this.backend.send_command(Command::Nudge {
                                        axis: NudgeAxis::Roll,
                                        delta: 0.1,
                                        speed: None,
                                    });
                                }),
                            ))
                            .child(Button::new("roll-p05").xsmall().label("+0.5°").on_click(
                                cx.listener(|this, _, _, _| {
                                    this.backend.send_command(Command::Nudge {
                                        axis: NudgeAxis::Roll,
                                        delta: 0.5,
                                        speed: None,
                                    });
                                }),
                            )),
                    ),
            )
            .child(telemetry_block)
    }

    fn render_image_column(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let st = &self.snapshot.status;

        div()
            .id("image-column")
            .flex()
            .flex_col()
            .w(px(345.0))
            .min_h_0()
            .h_full()
            .p_3()
            .pr_4()
            .gap_3()
            .overflow_y_scrollbar()
            // Exposure, WB, Focus card
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child("Exposure, WB & Focus"),
                            )
                            .child(
                                Button::new("apply-core-image")
                                    .xsmall()
                                    .primary()
                                    .label("Apply")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.apply_image_controls(cx);
                                    })),
                            ),
                    )
                    .child(
                        Switch::new("exp-auto")
                            .label("Auto Exposure")
                            .checked(self.exp_auto)
                            .on_change(cx.listener(|this, v: &bool, _, cx| {
                                this.exp_auto = *v;
                                this.update_fps_hint_hysteresis();
                                cx.notify();
                            })),
                    )
                    .children(self.exp_auto.then(|| {
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Auto Exposure may lower camera FPS in dim lighting. Switch to Manual with a fast shutter for a locked sensor frame rate.")
                    }))
                    .child(numeric_slider_row(
                        "EV Compensation",
                        "EV",
                        &self.exp_ev_input,
                        &self.exp_ev_slider,
                        theme.muted_foreground,
                    ))
                    .child(if !self.exp_auto {
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .text_xs()
                                    .child("ISO (100–6400)")
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new("iso-down")
                                                    .xsmall()
                                                    .label("−")
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.exp_iso = this
                                                                .exp_iso
                                                                .saturating_sub(100)
                                                                .max(100);
                                                            let v = this.exp_iso;
                                                            this.exp_iso_input.update(
                                                                cx,
                                                                |s, cx| {
                                                                    s.set_value(
                                                                        format!("{v}"),
                                                                        window,
                                                                        cx,
                                                                    )
                                                                },
                                                            );
                                                            cx.notify();
                                                        },
                                                    )),
                                            )
                                            .child(
                                                div().w(px(64.0)).child(
                                                    Input::new(&self.exp_iso_input).xsmall(),
                                                ),
                                            )
                                            .child(
                                                Button::new("iso-up").xsmall().label("+").on_click(
                                                    cx.listener(|this, _, window, cx| {
                                                        this.exp_iso =
                                                            (this.exp_iso + 100).min(6400);
                                                        let v = this.exp_iso;
                                                        this.exp_iso_input.update(cx, |s, cx| {
                                                            s.set_value(format!("{v}"), window, cx)
                                                        });
                                                        cx.notify();
                                                    }),
                                                ),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .text_xs()
                                    .child("Shutter Index (9–34)")
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                Button::new("shutter-down")
                                                    .xsmall()
                                                    .label("−")
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.exp_shutter = this
                                                                .exp_shutter
                                                                .saturating_sub(1)
                                                                .max(9);
                                                            let v = this.exp_shutter;
                                                            this.exp_shutter_input.update(
                                                                cx,
                                                                |s, cx| {
                                                                    s.set_value(
                                                                        format!("{v}"),
                                                                        window,
                                                                        cx,
                                                                    )
                                                                },
                                                            );
                                                            cx.notify();
                                                        },
                                                    )),
                                            )
                                            .child(div().w(px(64.0)).child(
                                                Input::new(&self.exp_shutter_input).xsmall(),
                                            ))
                                            .child(
                                                Button::new("shutter-up")
                                                    .xsmall()
                                                    .label("+")
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.exp_shutter =
                                                                (this.exp_shutter + 1).min(34);
                                                            let v = this.exp_shutter;
                                                            this.exp_shutter_input.update(
                                                                cx,
                                                                |s, cx| {
                                                                    s.set_value(
                                                                        format!("{v}"),
                                                                        window,
                                                                        cx,
                                                                    )
                                                                },
                                                            );
                                                            cx.notify();
                                                        },
                                                    )),
                                            ),
                                    ),
                            )
                    } else {
                        div()
                    })
                    .child(
                        div()
                            .pt_2()
                            .border_t_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                Switch::new("wb-auto")
                                    .label("Auto White Balance")
                                    .checked(self.wb_auto)
                                    .on_change(cx.listener(|this, v: &bool, _, cx| {
                                        this.wb_auto = *v;
                                        cx.notify();
                                    })),
                            )
                            .child(numeric_slider_row(
                                "Color Temp",
                                "K",
                                &self.wb_kelvin_input,
                                &self.wb_kelvin_slider,
                                theme.muted_foreground,
                            )),
                    )
                    .child(
                        div()
                            .pt_2()
                            .border_t_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(div().text_xs().child("Focus Mode"))
                                    .child(
                                        div()
                                            .flex()
                                            .gap_1()
                                            .child({
                                                let mut b = Button::new("focus-afs")
                                                    .xsmall()
                                                    .label("AFS")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.focus_mode = "afs".to_owned();
                                                        cx.notify();
                                                    }));
                                                if self.focus_mode == "afs" {
                                                    b = b.primary();
                                                }
                                                b
                                            })
                                            .child({
                                                let mut b = Button::new("focus-afc")
                                                    .xsmall()
                                                    .label("AFC")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.focus_mode = "afc".to_owned();
                                                        cx.notify();
                                                    }));
                                                if self.focus_mode == "afc" {
                                                    b = b.primary();
                                                }
                                                b
                                            })
                                            .child({
                                                let mut b = Button::new("focus-mf")
                                                    .xsmall()
                                                    .label("MF")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.focus_mode = "mf".to_owned();
                                                        cx.notify();
                                                    }));
                                                if self.focus_mode == "mf" {
                                                    b = b.primary();
                                                }
                                                b
                                            }),
                                    ),
                            )
                            .child(numeric_slider_row(
                                "Manual Focus",
                                "",
                                &self.focus_pos_input,
                                &self.focus_pos_slider,
                                theme.muted_foreground,
                            )),
                    ),
            )
            // Picture / Color, Anti-Flicker, Mirror, HDR card
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_sm().font_semibold().child("Picture & Color"))
                            .child(
                                Button::new("apply-picture")
                                    .xsmall()
                                    .primary()
                                    .label("Apply")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.apply_picture_controls(cx);
                                    })),
                            ),
                    )
                    .child(numeric_slider_row(
                        "Brightness",
                        "",
                        &self.pic_luma_input,
                        &self.pic_luma_slider,
                        theme.muted_foreground,
                    ))
                    .child(numeric_slider_row(
                        "Contrast",
                        "",
                        &self.pic_contrast_input,
                        &self.pic_contrast_slider,
                        theme.muted_foreground,
                    ))
                    .child(numeric_slider_row(
                        "Saturation",
                        "",
                        &self.pic_saturation_input,
                        &self.pic_saturation_slider,
                        theme.muted_foreground,
                    ))
                    .child(numeric_slider_row(
                        "Sharpness",
                        "",
                        &self.pic_sharpness_input,
                        &self.pic_sharpness_slider,
                        theme.muted_foreground,
                    ))
                    .child(numeric_slider_row(
                        "Tone / Hue",
                        "",
                        &self.pic_tone_input,
                        &self.pic_tone_slider,
                        theme.muted_foreground,
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .pt_1()
                            .child(div().text_xs().child("Anti-Flicker"))
                            .child(
                                div()
                                    .flex()
                                    .gap_1()
                                    .child(anti_flicker_btn(
                                        "af-off",
                                        "Off",
                                        AntiFlickerMode::Off,
                                        self.img_anti_flicker,
                                        cx,
                                    ))
                                    .child(anti_flicker_btn(
                                        "af-50",
                                        "50Hz",
                                        AntiFlickerMode::Hz50,
                                        self.img_anti_flicker,
                                        cx,
                                    ))
                                    .child(anti_flicker_btn(
                                        "af-60",
                                        "60Hz",
                                        AntiFlickerMode::Hz60,
                                        self.img_anti_flicker,
                                        cx,
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Switch::new("img-mirror")
                                    .label("Mirror")
                                    .checked(self.img_mirror)
                                    .on_change(cx.listener(|this, v: &bool, _, cx| {
                                        this.img_mirror = *v;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Switch::new("img-hdr")
                                    .label("HDR (≤30fps)")
                                    .checked(self.img_hdr)
                                    .on_change(cx.listener(|this, v: &bool, _, cx| {
                                        this.img_hdr = *v;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Orientation & AI Tracking card (motion prefs & gamepad live in Hamburger menu)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .child(div().text_sm().font_semibold().child("Orientation & AI"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_xs().child("Barrel Orientation"))
                            .child(
                                div()
                                    .flex()
                                    .gap_1()
                                    .child({
                                        let mut b = Button::new("orient-land")
                                            .xsmall()
                                            .label("Landscape")
                                            .on_click(cx.listener(|this, _, _, _| {
                                                this.backend.send_command(
                                                    Command::SetOrientation {
                                                        orientation: Orientation::Landscape,
                                                    },
                                                );
                                            }));
                                        if st.orientation == Some(Orientation::Landscape) {
                                            b = b.primary();
                                        }
                                        b
                                    })
                                    .child({
                                        let mut b = Button::new("orient-port")
                                            .xsmall()
                                            .label("Portrait")
                                            .on_click(cx.listener(|this, _, _, _| {
                                                this.backend.send_command(
                                                    Command::SetOrientation {
                                                        orientation: Orientation::Portrait,
                                                    },
                                                );
                                            }));
                                        if st.orientation == Some(Orientation::Portrait) {
                                            b = b.primary();
                                        }
                                        b
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                format!("AI Mode: {}", st.ai_mode.as_deref().unwrap_or("—")),
                            ))
                            .child(Button::new("ai-off").xsmall().label("AI Off").on_click(
                                cx.listener(|this, _, _, _| {
                                    this.backend.send_command(Command::SetAiMode {
                                        mode: "none".to_owned(),
                                    });
                                }),
                            )),
                    ),
            )
    }
}

fn numeric_slider_row(
    label: &str,
    unit: &str,
    input: &Entity<InputState>,
    slider: &Entity<SliderState>,
    unit_color: gpui_kit::Hsla,
) -> impl IntoElement {
    let mut right = div()
        .flex()
        .items_center()
        .gap_1()
        .child(div().w(px(64.0)).child(Input::new(input).xsmall()));
    if !unit.is_empty() {
        right = right.child(
            div()
                .text_xs()
                .text_color(unit_color)
                .child(unit.to_owned()),
        );
    }
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .text_xs()
                .child(label.to_owned())
                .child(right),
        )
        .child(Slider::new(slider))
}

fn anti_flicker_btn(
    id: &'static str,
    label: &'static str,
    target: AntiFlickerMode,
    current: AntiFlickerMode,
    cx: &Context<NadirView>,
) -> Button {
    let mut b =
        Button::new(id)
            .xsmall()
            .label(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.img_anti_flicker = target;
                cx.notify();
            }));
    if current == target {
        b = b.primary();
    }
    b
}

impl Render for NadirView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let mut root = div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_title_bar(cx));

        if let Some(cam_bar) = self.render_camera_bar(cx) {
            root = root.child(cam_bar);
        }
        if let Some(banner) = self.render_banner(cx) {
            root = root.child(banner);
        }

        root = root.child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(self.render_shots_column(cx))
                .child(self.render_motion_column(cx))
                .child(self.render_image_column(cx)),
        );

        if let Some(drawer) = self.render_hamburger_drawer(cx) {
            root = root.child(drawer);
        }

        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_parsers_clamp_and_reject_invalid_values() {
        assert_eq!(parse_clamped_f64(" 2.45 ", 1.0, 12.0), Some(2.45));
        assert_eq!(parse_clamped_f64("99", 1.0, 12.0), Some(12.0));
        assert_eq!(parse_clamped_f64("-200", -150.0, 150.0), Some(-150.0));
        assert_eq!(parse_clamped_f64("NaN", 0.0, 10.0), None);
        assert_eq!(parse_clamped_f64("inf", 0.0, 10.0), None);
        assert_eq!(parse_clamped_f64("abc", 0.0, 10.0), None);

        assert_eq!(parse_clamped_u32("5600", 2000, 10000), Some(5600));
        assert_eq!(parse_clamped_u32("1500.6", 2000, 10000), Some(2000));
        assert_eq!(parse_clamped_u32("99999", 100, 6400), Some(6400));
        assert_eq!(parse_clamped_u32("nope", 0, 100), None);
    }
}
