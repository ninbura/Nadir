//! Main GPUI desktop window for Nadir.

pub mod joystick;

use std::net::IpAddr;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Sizable as _, StyledExt as _};
use gpui_kit::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, MouseButton,
    MouseDownEvent, MouseUpEvent, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px, rgb, rgba,
};
use nadir_protocol::{
    AntiFlickerMode, AxisLock, Command, ExposureSettings, FocusSettings, ImageSettings, NudgeAxis,
    Orientation, PictureSettings, PowerState, WhiteBalanceSettings,
};
use uuid::Uuid;

use crate::backend::{AppSnapshot, BackendHandle, UI_CALLER_ID};
use crate::ui::joystick::VirtualJoystick;

const NUDGE_STEPS_DEG: [f64; 4] = [0.5, 1.0, 2.0, 5.0];
const ZOOM_HOLD_PAUSE_MS: u64 = 60;

/// Root desktop view rendered inside Nadir's main GPUI window.
pub struct NadirView {
    backend: BackendHandle,
    snapshot: AppSnapshot,
    joystick: Entity<VirtualJoystick>,
    ip_input: Entity<InputState>,
    shot_name_input: Entity<InputState>,
    rename_input: Entity<InputState>,
    renaming_shot_id: Option<Uuid>,
    include_image_on_save: bool,
    confirm_boot_home: bool,
    confirm_sleep: bool,
    nudge_step_deg: f64,

    // Zoom & roll sliders
    zoom_slider: Entity<SliderState>,
    roll_slider: Entity<SliderState>,
    zoom_dragging: bool,
    roll_dragging: bool,
    zoom_hold_dir: Option<f64>,
    _zoom_hold_task: Option<Task<()>>,

    // Image panel draft state
    exp_auto: bool,
    exp_mode: i32,
    exp_ev_slider: Entity<SliderState>,
    exp_iso: u32,
    exp_shutter: u32,
    wb_auto: bool,
    wb_kelvin_slider: Entity<SliderState>,
    focus_mode: String,
    focus_auto_region: String,
    focus_pos_slider: Entity<SliderState>,
    pic_mode: u32,
    pic_luma_slider: Entity<SliderState>,
    pic_contrast_slider: Entity<SliderState>,
    pic_saturation_slider: Entity<SliderState>,
    pic_sharpness_slider: Entity<SliderState>,
    pic_tone_slider: Entity<SliderState>,
    img_mirror: bool,
    img_anti_flicker: AntiFlickerMode,
    img_hdr: bool,
    last_hydrated_image: Option<ImageSettings>,

    _poll_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl NadirView {
    pub fn new(backend: BackendHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let snapshot = backend.snapshot();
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
        let shot_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New shot name…"));
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("Rename shot…"));

        let zoom_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(12.0)
                .step(0.05)
                .default_value(snapshot.status.zoom.unwrap_or(1.0) as f32)
        });
        let roll_slider = cx.new(|_| {
            SliderState::new()
                .min(-10.0)
                .max(10.0)
                .step(0.1)
                .default_value(snapshot.status.roll_bias.unwrap_or(0.0) as f32)
        });
        let exp_ev_slider = cx.new(|_| {
            SliderState::new()
                .min(-3.0)
                .max(3.0)
                .step(0.1)
                .default_value(0.0)
        });
        let wb_kelvin_slider = cx.new(|_| {
            SliderState::new()
                .min(2000.0)
                .max(10000.0)
                .step(100.0)
                .default_value(5000.0)
        });
        let focus_pos_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });
        let pic_luma_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });
        let pic_contrast_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });
        let pic_saturation_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });
        let pic_sharpness_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });
        let pic_tone_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(50.0)
        });

        let mut subscriptions = Vec::new();

        subscriptions.push(cx.subscribe_in(
            &zoom_slider,
            window,
            |this, _, event: &SliderEvent, _, cx| match event {
                SliderEvent::Change(_) => {
                    this.zoom_dragging = true;
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    this.zoom_dragging = false;
                    let ratio = (f64::from(val.end()) * 100.0).round() / 100.0;
                    this.backend.send_command(Command::SetZoom {
                        ratio: ratio.clamp(1.0, 12.0),
                        speed: Some(6),
                    });
                    cx.notify();
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &roll_slider,
            window,
            |this, _, event: &SliderEvent, _, cx| match event {
                SliderEvent::Change(_) => {
                    this.roll_dragging = true;
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    this.roll_dragging = false;
                    let angle = (f64::from(val.end()) * 10.0).round() / 10.0;
                    this.backend.send_command(Command::SetRoll {
                        angle: angle.clamp(-10.0, 10.0),
                    });
                    cx.notify();
                }
            },
        ));

        for slider in [
            &exp_ev_slider,
            &wb_kelvin_slider,
            &focus_pos_slider,
            &pic_luma_slider,
            &pic_contrast_slider,
            &pic_saturation_slider,
            &pic_sharpness_slider,
            &pic_tone_slider,
        ] {
            subscriptions.push(cx.subscribe_in(
                slider,
                window,
                |_, _, event: &SliderEvent, _, cx| {
                    if matches!(event, SliderEvent::Change(_) | SliderEvent::Release(_)) {
                        cx.notify();
                    }
                },
            ));
        }

        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            this.backend.notify_window_focus(active);
            if !active {
                this.stop_hold_zoom(cx);
            }
        }));

        // Poll backend watch snapshot periodically on the UI thread to keep GPUI reactive.
        let poll_task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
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

        Self {
            backend,
            snapshot,
            joystick,
            ip_input,
            shot_name_input,
            rename_input,
            renaming_shot_id: None,
            include_image_on_save: false,
            confirm_boot_home: false,
            confirm_sleep: false,
            nudge_step_deg: 1.0,
            zoom_slider,
            roll_slider,
            zoom_dragging: false,
            roll_dragging: false,
            zoom_hold_dir: None,
            _zoom_hold_task: None,
            exp_auto: true,
            exp_mode: 0,
            exp_ev_slider,
            exp_iso: 400,
            exp_shutter: 20,
            wb_auto: true,
            wb_kelvin_slider,
            focus_mode: "afs".to_owned(),
            focus_auto_region: "global".to_owned(),
            focus_pos_slider,
            pic_mode: 0,
            pic_luma_slider,
            pic_contrast_slider,
            pic_saturation_slider,
            pic_sharpness_slider,
            pic_tone_slider,
            img_mirror: false,
            img_anti_flicker: AntiFlickerMode::Off,
            img_hdr: false,
            last_hydrated_image: None,
            _poll_task: poll_task,
            _subscriptions: subscriptions,
        }
    }

    fn sync_from_backend(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.backend.snapshot();
        if next == self.snapshot {
            return;
        }
        self.joystick.update(cx, |stick, cx| {
            stick.set_axis_lock(next.status.axis_lock, cx)
        });

        if !self.zoom_dragging
            && let Some(z) = next.status.zoom
            && (f64::from(self.zoom_slider.read(cx).value().end()) - z).abs() > 0.02
        {
            self.zoom_slider
                .update(cx, |s, cx| s.set_value(z as f32, window, cx));
        }
        if !self.roll_dragging
            && let Some(rb) = next.status.roll_bias
            && (f64::from(self.roll_slider.read(cx).value().end()) - rb).abs() > 0.05
        {
            self.roll_slider
                .update(cx, |s, cx| s.set_value(rb as f32, window, cx));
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
        cx.notify();
    }

    fn hydrate_image_draft(
        &mut self,
        img: &nadir_protocol::ImageSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.exp_auto = img.exposure.auto;
        self.exp_mode = img.exposure.mode;
        self.exp_ev_slider.update(cx, |s, cx| {
            s.set_value(img.exposure.compensate as f32, window, cx)
        });
        if let Some(iso) = img.exposure.iso {
            self.exp_iso = iso;
        }
        if let Some(sh) = img.exposure.shutter_value {
            self.exp_shutter = sh;
        }

        self.wb_auto = img.balance.mode == 0;
        if (2000..=10000).contains(&img.balance.color) {
            self.wb_kelvin_slider.update(cx, |s, cx| {
                s.set_value(img.balance.color as f32, window, cx)
            });
        }

        self.focus_mode = img.focus.focus_mode.clone();
        self.focus_auto_region = if img.focus.auto_focus_mode.is_empty() {
            "global".to_owned()
        } else {
            img.focus.auto_focus_mode.clone()
        };
        if img.focus.focus_position >= 1 {
            self.focus_pos_slider.update(cx, |s, cx| {
                s.set_value(img.focus.focus_position.min(100) as f32, window, cx)
            });
        }

        if let Some(pic) = &img.picture {
            self.pic_mode = pic.mode;
            self.pic_luma_slider
                .update(cx, |s, cx| s.set_value(pic.luma as f32, window, cx));
            self.pic_contrast_slider
                .update(cx, |s, cx| s.set_value(pic.contrast as f32, window, cx));
            self.pic_saturation_slider
                .update(cx, |s, cx| s.set_value(pic.saturation as f32, window, cx));
            self.pic_sharpness_slider
                .update(cx, |s, cx| s.set_value(pic.sharpness as f32, window, cx));
            self.pic_tone_slider
                .update(cx, |s, cx| s.set_value(pic.tone as f32, window, cx));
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

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let st = &self.snapshot.status;
        let (dot_color, status_text) = match st.power_state {
            PowerState::Awake if st.connected => (
                rgb(0x22c55e),
                st.camera_name
                    .clone()
                    .unwrap_or_else(|| "Connected".to_owned()),
            ),
            PowerState::Hibernating => (rgb(0xf59e0b), "Hibernating".to_owned()),
            _ => (rgb(0x64748b), "Disconnected".to_owned()),
        };

        let ws_badge = format!(
            "WS 127.0.0.1:{} ({} client{})",
            self.snapshot.api_addr.port(),
            self.snapshot.ws_clients,
            if self.snapshot.ws_clients == 1 {
                ""
            } else {
                "s"
            }
        );

        let gp = &self.snapshot.gamepad;
        let gp_pill = gp.active_name.as_ref().map(|name| {
            let dot = if gp.enabled {
                rgb(0x22c55e)
            } else {
                rgb(0xf59e0b)
            };
            let label = if gp.enabled {
                format!("Pad: {name}")
            } else {
                format!("Pad: {name} (Off)")
            };
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .px_2()
                .py_0p5()
                .rounded_md()
                .bg(theme.background)
                .border_1()
                .border_color(theme.border)
                .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(dot))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
        });

        let is_hibernating = st.power_state == PowerState::Hibernating;
        let is_connected = st.connected;

        let power_control = if is_hibernating {
            div().child(
                Button::new("wake")
                    .small()
                    .primary()
                    .label("Wake")
                    .on_click(cx.listener(|this, _, _, _| {
                        this.backend.send_command(Command::Wake {
                            wait_for_unstow: true,
                            recall_boot_shot: this.snapshot.boot_shot_id.is_some(),
                        });
                    })),
            )
        } else if is_connected && self.confirm_sleep {
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    Button::new("sleep-confirm")
                        .small()
                        .label("Confirm Sleep")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_sleep = false;
                            this.backend.send_command(Command::Sleep);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("sleep-cancel")
                        .small()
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
                    .small()
                    .label("Sleep")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_sleep = true;
                        cx.notify();
                    })),
            )
        } else {
            div()
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().text_base().font_semibold().child("Nadir"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(dot_color))
                            .child(div().text_xs().child(status_text)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(ws_badge),
                    )
                    .children(gp_pill)
                    .child(power_control),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().w(px(175.0)).child(Input::new(&self.ip_input).small()))
                    .child(if is_connected {
                        Button::new("disconnect")
                            .small()
                            .label("Disconnect")
                            .on_click(cx.listener(|this, _, _, _| {
                                this.backend.disconnect_camera();
                            }))
                    } else {
                        Button::new("connect")
                            .small()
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
                                                text: format!("Invalid camera IP address: {raw:?}"),
                                            });
                                        cx.notify();
                                    }
                                }
                            }))
                    })
                    .child(
                        Button::new("refresh")
                            .small()
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, _, _| {
                                this.backend.refresh_now();
                            })),
                    )
                    .child(
                        Button::new("emergency-stop")
                            .small()
                            .danger()
                            .label("STOP")
                            .on_click(cx.listener(|this, _, _, _| {
                                this.backend.send_command(Command::Stop);
                            })),
                    ),
            )
    }

    fn render_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let banner = self.snapshot.banner.as_ref()?;
        let (bg, border, text_col) = if banner.is_error {
            (rgba(0xef444424), rgb(0xef4444), rgb(0xfecaca))
        } else {
            (rgba(0x38bdf820), rgb(0x38bdf8), rgb(0xbae6fd))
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
                        .label("✕")
                        .on_click(cx.listener(|this, _, _, _| {
                            this.backend.clear_banner();
                        })),
                ),
        )
    }

    fn render_shots_column(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let shots = &self.snapshot.shots;
        let active_id = self.snapshot.active_shot_id;
        let boot_id = self.snapshot.boot_shot_id;
        let all_ids: Vec<Uuid> = shots.iter().map(|s| s.id).collect();
        let total = shots.len();

        let mut list = div()
            .id("shots-list")
            .flex()
            .flex_col()
            .gap_2()
            .flex_1()
            .overflow_y_scroll();

        if shots.is_empty() {
            list = list.child(
                div()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("No saved shots yet. Steer the camera and click Save."),
            );
        }

        for (idx, shot) in shots.iter().enumerate() {
            let shot_id = shot.id;
            let shot_name = shot.name.clone();
            let is_active = active_id == Some(shot_id);
            let is_boot = boot_id == Some(shot_id);
            let is_renaming = self.renaming_shot_id == Some(shot_id);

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
                    rgb(0x38bdf8).into()
                } else {
                    theme.border
                });

            if is_renaming {
                card = card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(div().flex_1().child(Input::new(&self.rename_input).small()))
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
                let mut badges = div().flex().items_center().gap_1();
                if is_boot {
                    badges = badges.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgba(0xf59e0b2a))
                            .text_xs()
                            .text_color(rgb(0xfcd34d))
                            .child("Boot"),
                    );
                }
                if is_active {
                    badges = badges.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgba(0x38bdf82a))
                            .text_xs()
                            .text_color(rgb(0x7dd3fc))
                            .child("Active"),
                    );
                }
                header = header.child(badges);
                card = card.child(header);
            }

            card = card
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(meta),
                )
                .child(
                    div()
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
                        )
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
                        ),
                );

            list = list.child(card);
        }

        div()
            .flex()
            .flex_col()
            .w(px(340.0))
            .h_full()
            .p_3()
            .gap_3()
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
                                        let name =
                                            this.shot_name_input.read(cx).value().trim().to_owned();
                                        if !name.is_empty() {
                                            this.backend.send_command(Command::SaveShot {
                                                name,
                                                include_image_settings: this.include_image_on_save,
                                            });
                                            this.shot_name_input.update(cx, |s, cx| {
                                                s.set_value("", window, cx);
                                            });
                                        }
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
                    ),
            )
            .child(list)
            // Hardware boot initial state (Slot 0) with two-step confirmation
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(if self.confirm_boot_home {
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .w_full()
                            .child(
                                Button::new("boot-home-confirm")
                                    .xsmall()
                                    .danger()
                                    .label("Confirm Slot 0 Boot Home")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_boot_home = false;
                                        this.backend.send_command(Command::SetBootHome {
                                            slot: 0,
                                            name: "Nadir Home".to_owned(),
                                        });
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
                                .label("Set Current as Hardware Boot Home (Slot 0)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_boot_home = true;
                                    cx.notify();
                                })),
                        )
                    }),
            )
    }

    fn render_motion_column(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let st = &self.snapshot.status;
        let lock = st.axis_lock;
        let step_deg = self.nudge_step_deg;

        let zoom_val = self.zoom_slider.read(cx).value().end();
        let roll_val = self.roll_slider.read(cx).value().end();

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
                                .text_color(rgb(0xfcd34d))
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
                        .text_color(rgb(0xf87171))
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
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.nudge_step_deg = deg;
                    cx.notify();
                }));
            if active {
                btn = btn.primary();
            }
            step_buttons = step_buttons.child(btn);
        }

        div()
            .id("motion-column")
            .flex()
            .flex_col()
            .flex_1()
            .h_full()
            .p_3()
            .gap_3()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(theme.border)
            // Live pose summary
            .child(
                div()
                    .p_2p5()
                    .rounded_md()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_xs().font_semibold().child(pose_summary))
                    .child(if self.snapshot.moving {
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgba(0x38bdf828))
                            .text_xs()
                            .text_color(rgb(0x7dd3fc))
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
                                    .items_center()
                                    .justify_between()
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
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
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
            // Zoom card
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
                            .child(div().text_sm().font_semibold().child("Zoom"))
                            .child(div().text_xs().child(format!("{zoom_val:.2}x"))),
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
                                                rgb(0x38bdf8).into()
                                            } else {
                                                theme.background
                                            })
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
                                                rgb(0x38bdf8).into()
                                            } else {
                                                theme.background
                                            })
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
            // Roll trim card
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
                            .child(div().text_xs().child(format!("{roll_val:+.1}°"))),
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
            .child(self.render_gamepad_card(cx))
            .child(telemetry_block)
    }

    fn render_gamepad_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let gp = &self.snapshot.gamepad;

        let (dot_color, status_text) = if let Some(err) = &gp.init_error {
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

        let bumper_badge = gp.bumper_lock.map(|lock| {
            let label = match lock {
                AxisLock::PanOnly => "L1 Pan Lock",
                AxisLock::TiltOnly => "R1 Tilt Lock",
                AxisLock::Free => "Free",
            };
            div()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .bg(rgba(0x38bdf82a))
                .text_xs()
                .text_color(rgb(0x7dd3fc))
                .child(label)
        });

        div()
            .flex()
            .flex_col()
            .gap_1p5()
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
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_sm().font_semibold().child("Game Controller"))
                            .children(bumper_badge),
                    )
                    .child(
                        Switch::new("gamepad-enabled")
                            .label(if gp.enabled { "Enabled" } else { "Disabled" })
                            .checked(gp.enabled)
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                this.backend.set_gamepad_enabled(*checked);
                                this.snapshot.gamepad.enabled = *checked;
                                cx.notify();
                            })),
                    ),
            )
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
                            .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(dot_color))
                            .child(div().text_xs().child(status_text)),
                    )
                    .child(
                        Checkbox::new("gamepad-background")
                            .label("Allow unfocused")
                            .checked(gp.background_input)
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                this.backend.set_gamepad_background_input(*checked);
                                this.snapshot.gamepad.background_input = *checked;
                                cx.notify();
                            })),
                    ),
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
                    .child("L-Stick: Pan/Tilt  •  L1/R1: Pan/Tilt Lock  •  L3: Cycle Lock  •  L2/R2: Zoom")
                    .child("D-Pad: 1° Nudge  •  R-Stick X / Start+D-Pad: Roll ±0.5° (R3: 0°)")
                    .child("A/X: Next/Prev Shot  •  Select+D-Pad: Shots 1–4  •  Y: Save Shot  •  B: STOP"),
            )
    }

    fn render_image_column(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let cfg = &self.snapshot.config;
        let st = &self.snapshot.status;

        let ev_val = self.exp_ev_slider.read(cx).value().end();
        let kelvin_val = self.wb_kelvin_slider.read(cx).value().end().round() as u32;
        let focus_val = self.focus_pos_slider.read(cx).value().end().round() as u32;

        let luma_val = self.pic_luma_slider.read(cx).value().end().round() as u32;
        let contrast_val = self.pic_contrast_slider.read(cx).value().end().round() as u32;
        let sat_val = self.pic_saturation_slider.read(cx).value().end().round() as u32;
        let sharp_val = self.pic_sharpness_slider.read(cx).value().end().round() as u32;
        let tone_val = self.pic_tone_slider.read(cx).value().end().round() as u32;

        let speed_cfg = cfg.default_speed;
        let inverted_cfg = cfg.inverted_mount;
        let arc_cfg = cfg.singularity_arc_enabled;
        let trim_cfg = cfg.roll_encoder_trim_enabled;

        div()
            .id("image-column")
            .flex()
            .flex_col()
            .w(px(340.0))
            .h_full()
            .p_3()
            .gap_3()
            .overflow_y_scroll()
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
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .text_xs()
                                    .child("EV Compensation")
                                    .child(format!("{ev_val:+.1} EV")),
                            )
                            .child(Slider::new(&self.exp_ev_slider)),
                    )
                    .child(if !self.exp_auto {
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .text_xs()
                            .child(format!("ISO {}", self.exp_iso))
                            .child(
                                div()
                                    .flex()
                                    .gap_1()
                                    .child(Button::new("iso-down").xsmall().label("-").on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.exp_iso =
                                                this.exp_iso.saturating_sub(100).max(100);
                                            cx.notify();
                                        }),
                                    ))
                                    .child(Button::new("iso-up").xsmall().label("+").on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.exp_iso = (this.exp_iso + 100).min(6400);
                                            cx.notify();
                                        }),
                                    )),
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
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .text_xs()
                                    .child("Color Temp")
                                    .child(format!("{kelvin_val} K")),
                            )
                            .child(Slider::new(&self.wb_kelvin_slider)),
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
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .text_xs()
                                    .child("Manual Focus")
                                    .child(format!("{focus_val}")),
                            )
                            .child(Slider::new(&self.focus_pos_slider)),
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
                    .child(slider_row("Brightness", luma_val, &self.pic_luma_slider))
                    .child(slider_row(
                        "Contrast",
                        contrast_val,
                        &self.pic_contrast_slider,
                    ))
                    .child(slider_row(
                        "Saturation",
                        sat_val,
                        &self.pic_saturation_slider,
                    ))
                    .child(slider_row(
                        "Sharpness",
                        sharp_val,
                        &self.pic_sharpness_slider,
                    ))
                    .child(slider_row("Tone / Hue", tone_val, &self.pic_tone_slider))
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
            // Orientation, AI Tracking & Motion Preferences card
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
                            .text_sm()
                            .font_semibold()
                            .child("Orientation, AI & Motion"),
                    )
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
                                Switch::new("cfg-inverted")
                                    .label("Inverted / Overhead Mount")
                                    .checked(inverted_cfg)
                                    .on_change(cx.listener(move |this, v: &bool, _, _| {
                                        this.backend
                                            .update_motion_config(speed_cfg, *v, arc_cfg, trim_cfg);
                                    })),
                            )
                            .child(
                                Switch::new("cfg-arc")
                                    .label("Center-Crossing Singularity Arc")
                                    .checked(arc_cfg)
                                    .on_change(cx.listener(move |this, v: &bool, _, _| {
                                        this.backend.update_motion_config(
                                            speed_cfg,
                                            inverted_cfg,
                                            *v,
                                            trim_cfg,
                                        );
                                    })),
                            )
                            .child(
                                Switch::new("cfg-trim")
                                    .label("Motor-Encoder Roll Trim")
                                    .checked(trim_cfg)
                                    .on_change(cx.listener(move |this, v: &bool, _, _| {
                                        this.backend.update_motion_config(
                                            speed_cfg,
                                            inverted_cfg,
                                            arc_cfg,
                                            *v,
                                        );
                                    })),
                            ),
                    ),
            )
    }
}

fn slider_row(label: &str, value: u32, state: &Entity<SliderState>) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_0p5()
        .child(
            div()
                .flex()
                .justify_between()
                .text_xs()
                .child(label.to_owned())
                .child(format!("{value}")),
        )
        .child(Slider::new(state))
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
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_top_bar(cx));

        if let Some(banner) = self.render_banner(cx) {
            root = root.child(banner);
        }

        root.child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(self.render_shots_column(cx))
                .child(self.render_motion_column(cx))
                .child(self.render_image_column(cx)),
        )
    }
}
