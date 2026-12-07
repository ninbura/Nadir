//! Pop-out live camera preview GPUI window and shared preview frame helpers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme, Icon, Sizable as _, StyledExt as _, TitleBar};
use gpui_kit::{
    Context, IntoElement, ObjectFit, ParentElement as _, Render, RenderImage, SharedString,
    Styled as _, StyledImage as _, Task, Window, div, img, px, rgb,
};

use crate::backend::BackendHandle;
use crate::preview::{
    PreviewHandle, PreviewSnapshot, build_resolution_choices, format_resolution_label,
};

/// Height of Nadir's unified custom title bar (matching main window & pop-out window).
pub const UNIFIED_TITLE_BAR_HEIGHT_PX: f32 = 40.0;

/// Standalone GPUI view rendered inside the popped-out live camera preview window.
pub struct PreviewWindowView {
    preview: PreviewHandle,
    backend: BackendHandle,
    popped_flag: Arc<AtomicBool>,
    dock_requested: Arc<AtomicBool>,
    snapshot: PreviewSnapshot,
    /// Last `RenderImage` actually painted by this window, dropped cleanly from GPU atlas on swap.
    rendered_frame: Option<Arc<RenderImage>>,
    last_frame_seq: u64,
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
        let rendered_frame = snapshot.latest_frame.clone();
        let last_frame_seq = snapshot.frame_seq;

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
            rendered_frame,
            last_frame_seq,
            _poll_task: poll_task,
        }
    }

    fn sync_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.preview.snapshot();
        let changed = next.frame_seq != self.last_frame_seq
            || next.running != self.snapshot.running
            || next.selected_device != self.snapshot.selected_device
            || next.target_resolution != self.snapshot.target_resolution
            || next.error != self.snapshot.error
            || next.devices != self.snapshot.devices;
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
            self.snapshot = next;
            cx.notify();
        }
    }

    fn restart_with(&self, device: Option<String>, res: Option<(u32, u32)>) {
        let active_camera_id = self.backend.snapshot().active_camera_id;
        self.backend
            .set_preview_prefs(active_camera_id, device.clone(), res);
        self.preview.start(device, res);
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
        let res_choices = build_resolution_choices(&snap.supported_resolutions);
        let current_device = snap.selected_device.clone();
        let current_res = snap.target_resolution;

        let meta_badge = match (snap.source_resolution, snap.render_resolution) {
            (Some((sw, sh)), Some((rw, rh))) if (sw, sh) != (rw, rh) => {
                format!("{sw}×{sh} → {rw}×{rh} · {:.0} fps", snap.fps)
            }
            (_, Some((rw, rh))) => format!("{rw}×{rh} · {:.0} fps", snap.fps),
            _ if snap.running => "Starting stream…".to_owned(),
            _ => "Preview stopped".to_owned(),
        };

        let mut res_row = div().flex().flex_wrap().items_center().gap_1();
        {
            let dev = current_device.clone();
            let mut b = Button::new("popout-res-native")
                .xsmall()
                .label("Native")
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_with(dev.clone(), None);
                }));
            if current_res.is_none() {
                b = b.primary();
            }
            res_row = res_row.child(b);
        }
        for (w, h) in res_choices {
            let dev = current_device.clone();
            let label = match (w, h) {
                (640, 360) => "360p".to_owned(),
                (1280, 720) => "720p".to_owned(),
                (1920, 1080) => "1080p".to_owned(),
                (2560, 1440) => "1440p".to_owned(),
                (3840, 2160) => "4K".to_owned(),
                _ => format!("{w}×{h}"),
            };
            let mut b = Button::new(SharedString::from(format!("popout-res-{w}x{h}")))
                .xsmall()
                .label(label)
                .on_click(cx.listener(move |this, _, _, _| {
                    this.restart_with(dev.clone(), Some((w, h)));
                }));
            if current_res == Some((w, h)) {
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
                    this.restart_with(Some(name_for_click.clone()), current_res);
                }));
            if active {
                b = b.primary();
            }
            device_row = device_row.child(b);
        }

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
                            .items_center()
                            .gap_2()
                            .child(div().text_sm().font_semibold().child("Live Preview"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(meta_badge),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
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
                                        this.restart_with(dev.clone(), current_res);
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
                        "Waiting for frames at {}…",
                        format_resolution_label(snap.target_resolution)
                    )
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
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .bg(theme.secondary)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(device_row)
                    .child(res_row),
            )
            .child(viewport)
    }
}
