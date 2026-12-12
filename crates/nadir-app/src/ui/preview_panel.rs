//! Pop-out live camera preview GPUI window and shared preview frame helpers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme, Icon, Sizable as _, StyledExt as _, TitleBar};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, MouseButton, ObjectFit, ParentElement as _,
    Render, RenderImage, SharedString, Styled as _, StyledImage as _, Task, Window, div, img, px,
    rgb,
};

use crate::backend::BackendHandle;
use crate::preview::{
    CaptureLockState, CaptureStartParams, PreviewHandle, PreviewSnapshot, STANDARD_CAPTURE_FPS,
    build_capture_resolution_choices, build_resolution_choices, format_resolution_label,
    short_resolution_label,
};
use nadir_protocol::PowerState;

/// Height of Nadir's unified custom title bar (matching main window & pop-out window).
pub const UNIFIED_TITLE_BAR_HEIGHT_PX: f32 = 40.0;

/// Format a concise live capture/preview telemetry badge for both inline and pop-out headers.
pub fn format_capture_badge(snap: &PreviewSnapshot) -> String {
    if !snap.running {
        return "Stopped".to_owned();
    }
    let Some((sw, sh)) = snap.source_resolution else {
        return "Starting stream…".to_owned();
    };
    let pf = snap
        .source_pixel_format
        .as_deref()
        .map(|s| format!(" {s}"))
        .unwrap_or_default();
    let fps_str = if snap.fps > 0.0 {
        format!("{:.1} fps", snap.fps)
    } else if let Some(cfg_fps) = snap.configured_fps {
        format!("{cfg_fps:.0} fps")
    } else {
        "— fps".to_owned()
    };
    let lock = if snap.using_native_mac_helper {
        format!(" · {}", snap.lock_state.short_label())
    } else {
        String::new()
    };
    let vcam_count = snap.active_virtual_cameras.len();
    let vcam = if vcam_count > 0 {
        format!(" · {vcam_count} vcam")
    } else {
        String::new()
    };
    match snap.render_resolution {
        Some((rw, rh)) if (rw, rh) != (sw, sh) => {
            format!("{sw}×{sh}{pf} → {rw}×{rh} · {fps_str}{lock}{vcam}")
        }
        _ => format!("{sw}×{sh}{pf} · {fps_str}{lock}{vcam}"),
    }
}

/// Standalone GPUI view rendered inside the popped-out live camera preview window.
pub struct PreviewWindowView {
    preview: PreviewHandle,
    backend: BackendHandle,
    popped_flag: Arc<AtomicBool>,
    dock_requested: Arc<AtomicBool>,
    snapshot: PreviewSnapshot,
    power_state: PowerState,
    rendered_frame: Option<Arc<RenderImage>>,
    last_frame_seq: u64,
    last_meta_seq: u64,
    _poll_task: Task<()>,
}

impl PreviewWindowView {
    pub fn new(
        preview: PreviewHandle,
        backend: BackendHandle,
        popped_flag: Arc<AtomicBool>,
        dock_requested: Arc<AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let snapshot = preview.snapshot();
        let power_state = backend.power_state();
        let rendered_frame = snapshot.latest_frame.clone();
        let last_frame_seq = snapshot.frame_seq;
        let last_meta_seq = snapshot.meta_seq;

        let poll_task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let alive = this
                    .update_in(cx, |view, window, cx| {
                        view.sync_frame(window, cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        });

        Self {
            preview,
            backend,
            popped_flag,
            dock_requested,
            snapshot,
            power_state,
            rendered_frame,
            last_frame_seq,
            last_meta_seq,
            _poll_task: poll_task,
        }
    }

    fn sync_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.preview.snapshot();
        let next_power = self.backend.power_state();
        let changed = next.frame_seq != self.last_frame_seq
            || next.meta_seq != self.last_meta_seq
            || next.running != self.snapshot.running
            || next.selected_device != self.snapshot.selected_device
            || next.target_resolution != self.snapshot.target_resolution
            || next.capture_resolution != self.snapshot.capture_resolution
            || next.target_fps != self.snapshot.target_fps
            || next.lock_state != self.snapshot.lock_state
            || next.error != self.snapshot.error
            || next_power != self.power_state;
        if changed {
            if let Some(old) = self.rendered_frame.take() {
                let same = next
                    .latest_frame
                    .as_ref()
                    .is_some_and(|new_img| Arc::ptr_eq(&old, new_img));
                if !same {
                    cx.drop_image(old, Some(window));
                }
            }
            self.rendered_frame = next.latest_frame.clone();
            self.last_frame_seq = next.frame_seq;
            self.last_meta_seq = next.meta_seq;
            self.snapshot = next;
            self.power_state = next_power;
            cx.notify();
        }
    }

    fn restart_capture(
        &self,
        device: Option<String>,
        capture_resolution: Option<(u32, u32)>,
        capture_fps: Option<u32>,
        lock_config: bool,
        preview_resolution: Option<(u32, u32)>,
    ) {
        let app_snap = self.backend.snapshot();
        self.backend.set_capture_prefs(
            app_snap.active_camera_id,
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
            preview_enabled: true,
            preview_resolution,
            virtual_cameras: app_snap.config.virtual_cameras,
        });
    }

    fn update_preview_scale(&self, preview_resolution: Option<(u32, u32)>) {
        let app_snap = self.backend.snapshot();
        self.backend.set_capture_prefs(
            app_snap.active_camera_id,
            self.snapshot.selected_device.clone(),
            preview_resolution,
            self.snapshot.capture_resolution,
            self.snapshot.target_fps,
            self.snapshot.lock_capture_config,
        );
        self.preview
            .update_outputs(true, preview_resolution, app_snap.config.virtual_cameras);
    }

    fn toggle_lock_config(&self) {
        let next_lock = !self.snapshot.lock_capture_config;
        let app_snap = self.backend.snapshot();
        self.backend.set_capture_prefs(
            app_snap.active_camera_id,
            self.snapshot.selected_device.clone(),
            self.snapshot.target_resolution,
            self.snapshot.capture_resolution,
            self.snapshot.target_fps,
            next_lock,
        );
        if self.snapshot.running {
            self.preview.set_lock_config(next_lock);
        }
    }
}

impl Drop for PreviewWindowView {
    fn drop(&mut self) {
        self.popped_flag.store(false, Ordering::Release);
    }
}

impl Render for PreviewWindowView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let snap = &self.snapshot;
        let cap_choices = build_capture_resolution_choices(&snap.supported_resolutions);
        let prev_choices = build_resolution_choices(&snap.supported_resolutions);
        let current_device = snap.selected_device.clone();
        let current_cap_res = snap.capture_resolution;
        let current_fps = snap.target_fps;
        let current_lock = snap.lock_capture_config;
        let current_prev_res = snap.target_resolution;

        let meta_badge = format_capture_badge(snap);

        // Capture resolution + FPS + lock row
        let mut capture_row = div().flex().flex_wrap().items_center().gap_1().child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Capture:"),
        );
        {
            let dev = current_device.clone();
            let mut b = Button::new("popout-cap-auto")
                .xsmall()
                .label("Auto")
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_capture(
                        dev.clone(),
                        None,
                        current_fps,
                        current_lock,
                        current_prev_res,
                    );
                }));
            if current_cap_res.is_none() {
                b = b.primary();
            }
            capture_row = capture_row.child(b);
        }
        for (w, h) in cap_choices {
            let dev = current_device.clone();
            let mut b = Button::new(SharedString::from(format!("popout-cap-{w}x{h}")))
                .xsmall()
                .label(short_resolution_label((w, h)))
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_capture(
                        dev.clone(),
                        Some((w, h)),
                        current_fps,
                        current_lock,
                        current_prev_res,
                    );
                }));
            if current_cap_res == Some((w, h)) {
                b = b.primary();
            }
            capture_row = capture_row.child(b);
        }

        capture_row = capture_row.child(
            div()
                .pl_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("FPS:"),
        );
        {
            let dev = current_device.clone();
            let mut b = Button::new("popout-fps-auto")
                .xsmall()
                .label("Auto")
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_capture(
                        dev.clone(),
                        current_cap_res,
                        None,
                        current_lock,
                        current_prev_res,
                    );
                }));
            if current_fps.is_none() {
                b = b.primary();
            }
            capture_row = capture_row.child(b);
        }
        for fps in STANDARD_CAPTURE_FPS {
            let dev = current_device.clone();
            let mut b = Button::new(SharedString::from(format!("popout-fps-{fps}")))
                .xsmall()
                .label(format!("{fps}"))
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_capture(
                        dev.clone(),
                        current_cap_res,
                        Some(fps),
                        current_lock,
                        current_prev_res,
                    );
                }));
            if current_fps == Some(fps) {
                b = b.primary();
            }
            capture_row = capture_row.child(b);
        }
        {
            let mut lock_btn = Button::new("popout-lock-config")
                .xsmall()
                .label(if current_lock {
                    "Lock: Strict"
                } else {
                    "Lock: Cooperative"
                })
                .on_click(cx.listener(|this, _, _, _| {
                    this.toggle_lock_config();
                }));
            if current_lock {
                lock_btn = lock_btn.primary();
            }
            capture_row = capture_row.child(div().pl_1().child(lock_btn));
        }

        // Preview downscale row (hot-updated without restarting capture)
        let mut res_row = div().flex().flex_wrap().items_center().gap_1().child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Preview:"),
        );
        {
            let mut b = Button::new("popout-res-native")
                .xsmall()
                .label("Native")
                .on_click(cx.listener(|this, _, _, _| {
                    this.update_preview_scale(None);
                }));
            if current_prev_res.is_none() {
                b = b.primary();
            }
            res_row = res_row.child(b);
        }
        for (w, h) in prev_choices {
            let mut b = Button::new(SharedString::from(format!("popout-res-{w}x{h}")))
                .xsmall()
                .label(short_resolution_label((w, h)))
                .on_click(cx.listener(move |this, _, _, _| {
                    this.update_preview_scale(Some((w, h)));
                }));
            if current_prev_res == Some((w, h)) {
                b = b.primary();
            }
            res_row = res_row.child(b);
        }

        let mut device_row = div().flex().flex_wrap().items_center().gap_1();
        for (idx, dev_name) in snap.devices.iter().enumerate() {
            let name_for_click = dev_name.clone();
            let active = snap.selected_device.as_deref() == Some(dev_name.as_str());
            let mut b = Button::new(SharedString::from(format!("popout-dev-{idx}")))
                .xsmall()
                .label(dev_name.clone())
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_capture(
                        Some(name_for_click.clone()),
                        current_cap_res,
                        current_fps,
                        current_lock,
                        current_prev_res,
                    );
                }));
            if active {
                b = b.primary();
            }
            device_row = device_row.child(b);
        }

        let warning_bar = snap.warning.as_ref().map(|warn| {
            let col = if snap.lock_state == CaptureLockState::ExternalLock {
                rgb(0xf59e0b).into()
            } else {
                theme.muted_foreground
            };
            div()
                .px_3()
                .py_1()
                .text_xs()
                .text_color(col)
                .bg(theme.secondary)
                .border_b_1()
                .border_color(theme.border)
                .child(warn.clone())
        });

        let title_bar = TitleBar::new()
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
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_sm()
                                    .font_semibold()
                                    .child("Live Preview"),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(theme.muted_foreground)
                                    .child(meta_badge),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_1p5()
                            // Prevent rapid clicks on title-bar buttons from triggering window zoom.
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_mouse_up(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(
                                Button::new("popout-refresh-devs")
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(IconName::RefreshCw))
                                    .on_click(cx.listener(|this, _, _, _| {
                                        this.preview.refresh_devices();
                                    })),
                            )
                            .child(if snap.running {
                                Button::new("popout-stop").xsmall().label("Stop").on_click(
                                    cx.listener(|this, _, _, _| {
                                        this.preview.stop();
                                    }),
                                )
                            } else {
                                let dev = current_device.clone();
                                Button::new("popout-start")
                                    .xsmall()
                                    .primary()
                                    .label("Start")
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.restart_capture(
                                            dev.clone(),
                                            current_cap_res,
                                            current_fps,
                                            current_lock,
                                            current_prev_res,
                                        );
                                    }))
                            })
                            .child(
                                Button::new("popout-dock-back")
                                    .xsmall()
                                    .primary()
                                    .label("Dock Back")
                                    .on_click(cx.listener(|this, _, window, _| {
                                        this.dock_requested.store(true, Ordering::Release);
                                        this.popped_flag.store(false, Ordering::Release);
                                        window.remove_window();
                                    })),
                            ),
                    ),
            );

        let viewport = if let Some(frame) = &self.rendered_frame {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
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
                        format_resolution_label(snap.capture_resolution)
                    )
                } else if self.power_state == PowerState::Hibernating {
                    "Camera is sleeping — wake the camera to stream.".to_owned()
                } else {
                    "Preview stopped — click Start to open the UVC video stream.".to_owned()
                }
            });
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(rgb(0x05070b))
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .child(div().text_xs().text_color(rgb(0x94a3b8)).child(msg))
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(title_bar)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .px_3()
                    .py_1p5()
                    .bg(theme.secondary)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(device_row)
                            .child(res_row),
                    )
                    .child(capture_row),
            )
            .children(warning_bar)
            .child(viewport)
    }
}
