//! Interactive 2D virtual joystick with single-axis lock, deadzone indicator,
//! periodic deadman heartbeat, and guaranteed stop on release or drop.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::ActiveTheme;
use gpui_kit::{
    Bounds, Context, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point, Render, Styled as _,
    Subscription, Task, Window, canvas, div, px, rgb, rgba,
};
use nadir_protocol::{AxisLock, Command};

use crate::backend::BackendHandle;

const PAD_SIZE_PX: f32 = 196.0;
const KNOB_SIZE_PX: f32 = 28.0;
const DEADZONE_FRAC: f32 = 0.10;
const HEARTBEAT_MS: u64 = 150;

/// On-screen virtual joystick pad driving `Command::Jog` with guaranteed stop cleanup.
pub struct VirtualJoystick {
    backend: BackendHandle,
    axis_lock: AxisLock,
    dragging: bool,
    pan: f64,
    tilt: f64,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    _heartbeat_task: Option<Task<()>>,
    _activation_sub: Subscription,
}

impl VirtualJoystick {
    pub fn new(
        backend: BackendHandle,
        axis_lock: AxisLock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.release_drag(cx);
            }
        });
        Self {
            backend,
            axis_lock,
            dragging: false,
            pan: 0.0,
            tilt: 0.0,
            bounds: Rc::new(Cell::new(Bounds::default())),
            _heartbeat_task: None,
            _activation_sub: activation_sub,
        }
    }

    /// Keep the joystick's active axis lock synchronized with backend state.
    pub fn set_axis_lock(&mut self, axis_lock: AxisLock, cx: &mut Context<Self>) {
        if self.axis_lock != axis_lock {
            self.axis_lock = axis_lock;
            if self.dragging {
                self.apply_axis_lock_to_current();
                self.send_current_jog();
            }
            cx.notify();
        }
    }

    fn apply_axis_lock_to_current(&mut self) {
        match self.axis_lock {
            AxisLock::Free => {}
            AxisLock::PanOnly => self.tilt = 0.0,
            AxisLock::TiltOnly => self.pan = 0.0,
        }
    }

    fn update_from_point(&mut self, pos: Point<Pixels>) {
        let b = self.bounds.get();
        let w = f32::from(b.size.width).max(1.0);
        let h = f32::from(b.size.height).max(1.0);
        let cx = f32::from(b.origin.x) + w * 0.5;
        let cy = f32::from(b.origin.y) + h * 0.5;
        let radius = (w.min(h) * 0.5) - (KNOB_SIZE_PX * 0.5);
        let radius = radius.max(1.0);

        let mut dx = (f32::from(pos.x) - cx) / radius;
        // Screen Y grows downward; +tilt is upward.
        let mut dy = (cy - f32::from(pos.y)) / radius;

        let mag = (dx * dx + dy * dy).sqrt();
        if mag > 1.0 {
            dx /= mag;
            dy /= mag;
        }

        self.pan = f64::from(dx.clamp(-1.0, 1.0));
        self.tilt = f64::from(dy.clamp(-1.0, 1.0));
        self.apply_axis_lock_to_current();
        self.send_current_jog();
    }

    fn send_current_jog(&self) {
        self.backend.send_command(Command::Jog {
            pan: self.pan,
            tilt: self.tilt,
            axis_lock: Some(self.axis_lock),
        });
    }

    fn start_drag(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        if event.button != MouseButton::Left {
            return;
        }
        self.dragging = true;
        self.update_from_point(event.position);
        self._heartbeat_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(HEARTBEAT_MS))
                    .await;
                let keep_going = this
                    .update(cx, |stick, _| {
                        if stick.dragging {
                            stick.send_current_jog();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn move_drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if !self.dragging {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.release_drag(cx);
            return;
        }
        self.update_from_point(event.position);
        cx.notify();
    }

    fn release_drag(&mut self, cx: &mut Context<Self>) {
        if self.dragging || self.pan != 0.0 || self.tilt != 0.0 {
            self.dragging = false;
            self.pan = 0.0;
            self.tilt = 0.0;
            self._heartbeat_task = None;
            self.backend.send_command(Command::Stop);
            cx.notify();
        }
    }
}

impl Drop for VirtualJoystick {
    fn drop(&mut self) {
        if self.dragging || self.pan != 0.0 || self.tilt != 0.0 {
            self.backend.send_command(Command::Stop);
        }
    }
}

impl Render for VirtualJoystick {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bounds_cell = Rc::clone(&self.bounds);

        let travel = (PAD_SIZE_PX * 0.5) - (KNOB_SIZE_PX * 0.5) - 4.0;
        let knob_left = (PAD_SIZE_PX - KNOB_SIZE_PX) * 0.5 + (self.pan as f32) * travel;
        let knob_top = (PAD_SIZE_PX - KNOB_SIZE_PX) * 0.5 - (self.tilt as f32) * travel;

        let deadzone_diam = PAD_SIZE_PX * DEADZONE_FRAC * 2.0;
        let deadzone_offset = (PAD_SIZE_PX - deadzone_diam) * 0.5;

        let is_dark = theme.is_dark();
        let neutral_rail = if is_dark {
            rgba(0xffffff26)
        } else {
            rgba(0x0f172a28)
        };
        let dim_rail = if is_dark {
            rgba(0xffffff0c)
        } else {
            rgba(0x0f172a0f)
        };
        let deadzone_border = if is_dark {
            rgba(0xffffff38)
        } else {
            rgba(0x0f172a38)
        };
        let accent_color: gpui_kit::Hsla = theme.primary;

        let pan_rail_color = match self.axis_lock {
            AxisLock::PanOnly => accent_color,
            AxisLock::Free => neutral_rail.into(),
            AxisLock::TiltOnly => dim_rail.into(),
        };
        let tilt_rail_color = match self.axis_lock {
            AxisLock::TiltOnly => accent_color,
            AxisLock::Free => neutral_rail.into(),
            AxisLock::PanOnly => dim_rail.into(),
        };

        let knob_bg = if self.dragging {
            theme.primary_hover
        } else {
            theme.primary
        };

        let status_label = match self.axis_lock {
            AxisLock::Free => format!("P {:+.2}  T {:+.2}", self.pan, self.tilt),
            AxisLock::PanOnly => format!("PAN LOCKED  {:+.2}", self.pan),
            AxisLock::TiltOnly => format!("TILT LOCKED  {:+.2}", self.tilt),
        };

        div()
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .child(
                div()
                    .relative()
                    .w(px(PAD_SIZE_PX))
                    .h(px(PAD_SIZE_PX))
                    .rounded_full()
                    .bg(theme.background)
                    .border_2()
                    .border_color(if self.dragging {
                        accent_color
                    } else {
                        theme.border
                    })
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                            this.start_drag(ev, cx);
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                        this.move_drag(ev, cx);
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseUpEvent, _, cx| {
                            this.release_drag(cx);
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseUpEvent, _, cx| {
                            this.release_drag(cx);
                        }),
                    )
                    // Bounds tracker canvas (non-visual)
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                bounds_cell.set(bounds);
                            },
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    // Horizontal pan axis rail
                    .child(
                        div()
                            .absolute()
                            .left(px(14.0))
                            .right(px(14.0))
                            .top(px(PAD_SIZE_PX * 0.5 - 1.0))
                            .h(px(2.0))
                            .bg(pan_rail_color),
                    )
                    // Vertical tilt axis rail
                    .child(
                        div()
                            .absolute()
                            .top(px(14.0))
                            .bottom(px(14.0))
                            .left(px(PAD_SIZE_PX * 0.5 - 1.0))
                            .w(px(2.0))
                            .bg(tilt_rail_color),
                    )
                    // Inner deadzone ring
                    .child(
                        div()
                            .absolute()
                            .left(px(deadzone_offset))
                            .top(px(deadzone_offset))
                            .w(px(deadzone_diam))
                            .h(px(deadzone_diam))
                            .rounded_full()
                            .border_1()
                            .border_color(deadzone_border),
                    )
                    // Draggable thumb knob
                    .child(
                        div()
                            .absolute()
                            .left(px(knob_left))
                            .top(px(knob_top))
                            .w(px(KNOB_SIZE_PX))
                            .h(px(KNOB_SIZE_PX))
                            .rounded_full()
                            .bg(knob_bg)
                            .border_2()
                            .border_color(rgb(0xffffff)),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(status_label),
            )
    }
}
