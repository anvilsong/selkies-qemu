//! Wayland `wl_seat` keyboard, pointer, and multi-touch input handling.
//!
//! Translates Wayland `wl_keyboard` (raw Linux evdev keycodes — NO X11 `+8`
//! offset!), `wl_pointer` (motion, buttons, high-res `axis_value120`,
//! `axis_discrete`, continuous `axis`, leave), and `wl_touch` (`Down`,
//! `Motion`, `Up`, `Cancel`) events directly into [`crate::types::InputEvent`].

use std::collections::HashMap;

use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_touch::{self, WlTouch};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::{
    self, ZwpRelativePointerV1,
};

use crate::types::{InputEvent, TouchKind};
use crate::wayland::surface::WaylandState;

/// Selects the preferred relative motion delta from `zwp_relative_pointer_v1`:
/// prefers unaccelerated counts `(dx_unaccel, dy_unaccel)` when non-zero,
/// falling back to `(dx, dy)` otherwise.
pub(crate) fn pick_relative_delta(
    dx: f64,
    dy: f64,
    dx_unaccel: f64,
    dy_unaccel: f64,
) -> (f64, f64) {
    if dx_unaccel != 0.0 || dy_unaccel != 0.0 {
        (dx_unaccel, dy_unaccel)
    } else {
        (dx, dy)
    }
}

/// Per-connection scroll & multi-touch state so high-resolution `axis_value120`,
/// legacy `axis_discrete`, and continuous `axis` events coalesce cleanly per
/// `wl_pointer::Event::Frame` without double-counting, and `wl_touch::Up` /
/// `Cancel` preserve the last known coordinates and console for each active slot.
#[derive(Debug, Default)]
pub(crate) struct SeatInputState {
    v120_accum: i32,
    h120_accum: i32,
    cont_v_accum: f64,
    cont_h_accum: f64,
    frame_v_steps: i32,
    frame_h_steps: i32,
    frame_cont_v: f64,
    frame_cont_h: f64,
    frame_has_discrete: bool,
    touch_slots: HashMap<i32, (u32, f64, f64)>,
}

impl SeatInputState {
    /// Records a Wayland `axis_value120` event (120 units = 1 wheel detent).
    /// Wayland vertical axis is negative for wheel-up and positive for wheel-down;
    /// [`InputEvent::PointerAxis`] uses `vertical_steps > 0` = wheel-up.
    pub(crate) fn on_axis_value120(&mut self, axis: wl_pointer::Axis, value120: i32) {
        self.frame_has_discrete = true;
        match axis {
            wl_pointer::Axis::VerticalScroll => {
                self.v120_accum = self.v120_accum.saturating_add(value120);
                let detents = self.v120_accum / 120;
                self.v120_accum %= 120;
                self.frame_v_steps = self.frame_v_steps.saturating_sub(detents);
            }
            wl_pointer::Axis::HorizontalScroll => {
                self.h120_accum = self.h120_accum.saturating_add(value120);
                let detents = self.h120_accum / 120;
                self.h120_accum %= 120;
                self.frame_h_steps = self.frame_h_steps.saturating_add(detents);
            }
            _ => {}
        }
    }

    /// Records a legacy `axis_discrete` event.
    pub(crate) fn on_axis_discrete(&mut self, axis: wl_pointer::Axis, discrete: i32) {
        self.frame_has_discrete = true;
        match axis {
            wl_pointer::Axis::VerticalScroll => {
                self.frame_v_steps = self.frame_v_steps.saturating_sub(discrete);
            }
            wl_pointer::Axis::HorizontalScroll => {
                self.frame_h_steps = self.frame_h_steps.saturating_add(discrete);
            }
            _ => {}
        }
    }

    /// Records a continuous `axis` delta (used only when no discrete/v120 event
    /// arrived in the same `wl_pointer::Event::Frame`).
    pub(crate) fn on_axis_continuous(&mut self, axis: wl_pointer::Axis, value: f64) {
        match axis {
            wl_pointer::Axis::VerticalScroll => self.frame_cont_v += value,
            wl_pointer::Axis::HorizontalScroll => self.frame_cont_h += value,
            _ => {}
        }
    }

    /// Flushes accumulated scroll detents at `wl_pointer::Event::Frame`.
    pub(crate) fn take_frame_axis(&mut self, console_idx: u32) -> Option<InputEvent> {
        const CONTINUOUS_STEP: f64 = 10.0;

        let (v_steps, h_steps) = if self.frame_has_discrete {
            // Reset continuous accumulators when compositor provides discrete detents.
            self.cont_v_accum = 0.0;
            self.cont_h_accum = 0.0;
            (self.frame_v_steps, self.frame_h_steps)
        } else {
            self.cont_v_accum += self.frame_cont_v;
            self.cont_h_accum += self.frame_cont_h;
            let v_detents = (self.cont_v_accum / CONTINUOUS_STEP).trunc() as i32;
            self.cont_v_accum -= (v_detents as f64) * CONTINUOUS_STEP;
            let h_detents = (self.cont_h_accum / CONTINUOUS_STEP).trunc() as i32;
            self.cont_h_accum -= (h_detents as f64) * CONTINUOUS_STEP;
            (-v_detents, h_detents)
        };

        self.frame_v_steps = 0;
        self.frame_h_steps = 0;
        self.frame_cont_v = 0.0;
        self.frame_cont_h = 0.0;
        self.frame_has_discrete = false;

        if v_steps == 0 && h_steps == 0 {
            None
        } else {
            Some(InputEvent::PointerAxis {
                console_idx,
                vertical_steps: v_steps,
                horizontal_steps: h_steps,
            })
        }
    }

    pub(crate) fn on_touch_down(
        &mut self,
        console_idx: u32,
        id: i32,
        x: f64,
        y: f64,
        surface_w: u32,
        surface_h: u32,
    ) -> InputEvent {
        self.touch_slots.insert(id, (console_idx, x, y));
        InputEvent::Touch {
            console_idx,
            kind: TouchKind::Begin,
            slot: id.max(0) as u64,
            x,
            y,
            surface_w,
            surface_h,
        }
    }

    pub(crate) fn touch_slot_console(&self, id: i32) -> u32 {
        self.touch_slots.get(&id).map(|(c, _, _)| *c).unwrap_or(0)
    }

    pub(crate) fn on_touch_motion(
        &mut self,
        id: i32,
        x: f64,
        y: f64,
        surface_w: u32,
        surface_h: u32,
    ) -> InputEvent {
        let console_idx = self.touch_slot_console(id);
        self.touch_slots.insert(id, (console_idx, x, y));
        InputEvent::Touch {
            console_idx,
            kind: TouchKind::Update,
            slot: id.max(0) as u64,
            x,
            y,
            surface_w,
            surface_h,
        }
    }

    pub(crate) fn on_touch_up(&mut self, id: i32, surface_w: u32, surface_h: u32) -> InputEvent {
        let (console_idx, x, y) = self.touch_slots.remove(&id).unwrap_or((0, 0.0, 0.0));
        InputEvent::Touch {
            console_idx,
            kind: TouchKind::End,
            slot: id.max(0) as u64,
            x,
            y,
            surface_w,
            surface_h,
        }
    }

    pub(crate) fn on_touch_cancel<F>(&mut self, dims_for: F) -> Vec<InputEvent>
    where
        F: Fn(u32) -> (u32, u32),
    {
        let mut slots: Vec<(i32, (u32, f64, f64))> = self.touch_slots.drain().collect();
        slots.sort_by_key(|(id, _)| *id);
        slots
            .into_iter()
            .map(|(id, (console_idx, x, y))| {
                let (surface_w, surface_h) = dims_for(console_idx);
                InputEvent::Touch {
                    console_idx,
                    kind: TouchKind::Cancel,
                    slot: id.max(0) as u64,
                    x,
                    y,
                    surface_w,
                    surface_h,
                }
            })
            .collect()
    }

    pub(crate) fn reset_pointer(&mut self) {
        self.v120_accum = 0;
        self.h120_accum = 0;
        self.cont_v_accum = 0.0;
        self.cont_h_accum = 0.0;
        self.frame_v_steps = 0;
        self.frame_h_steps = 0;
        self.frame_cont_v = 0.0;
        self.frame_cont_h = 0.0;
        self.frame_has_discrete = false;
    }
}

impl Dispatch<WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            let has_pointer = caps.contains(wl_seat::Capability::Pointer);
            if has_pointer && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
                state.ensure_relative_pointer(qh);
            } else if !has_pointer && let Some(ptr) = state.pointer.take() {
                if let Some(rp) = state.relative_pointer.take() {
                    rp.destroy();
                }
                ptr.release();
                state.pointer_enter_serial = None;
            }

            let has_keyboard = caps.contains(wl_seat::Capability::Keyboard);
            if has_keyboard && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            } else if !has_keyboard && let Some(kbd) = state.keyboard.take() {
                kbd.release();
            }

            let has_touch = caps.contains(wl_seat::Capability::Touch);
            if has_touch && state.touch.is_none() {
                state.touch = Some(seat.get_touch(qh, ()));
            } else if !has_touch && let Some(touch) = state.touch.take() {
                let d0 = state.active_surface_dimensions_for(0);
                let d1 = state.active_surface_dimensions_for(1);
                let cancelled = state
                    .seat_state
                    .on_touch_cancel(|idx| if idx == 1 { d1 } else { d0 });
                for ev in cancelled {
                    state.emit_input(ev);
                }
                touch.release();
            }
        }
    }
}

impl Dispatch<WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _keyboard: &WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(key_state),
                ..
            } => {
                // Wayland wl_keyboard delivers raw Linux evdev keycodes directly
                // (NO X11 +8 offset).
                let pressed = match key_state {
                    wl_keyboard::KeyState::Pressed => true,
                    wl_keyboard::KeyState::Released => false,
                    _ => return,
                };
                state.emit_input(InputEvent::Key {
                    evdev_code: key,
                    pressed,
                });
            }
            wl_keyboard::Event::Leave { .. } => {
                state.emit_input(InputEvent::ReleaseAll);
            }
            wl_keyboard::Event::Keymap { fd, .. } => {
                // Explicitly drop keymap fd so we never leak descriptors.
                drop(fd);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _pointer: &WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                let console_idx = state.surface_console_idx(&surface);
                state.focused_pointer_console = console_idx;
                state.pointer_enter_serial = Some(serial);
                state.apply_cursor();
                let (surface_w, surface_h) = state.active_surface_dimensions_for(console_idx);
                state.emit_input(InputEvent::PointerMotionAbs {
                    console_idx,
                    x: surface_x,
                    y: surface_y,
                    surface_w,
                    surface_h,
                });
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let console_idx = state.focused_pointer_console;
                let (surface_w, surface_h) = state.active_surface_dimensions_for(console_idx);
                state.emit_input(InputEvent::PointerMotionAbs {
                    console_idx,
                    x: surface_x,
                    y: surface_y,
                    surface_w,
                    surface_h,
                });
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(btn_state),
                ..
            } => {
                let pressed = match btn_state {
                    wl_pointer::ButtonState::Pressed => true,
                    wl_pointer::ButtonState::Released => false,
                    _ => return,
                };
                state.emit_input(InputEvent::PointerButton {
                    console_idx: state.focused_pointer_console,
                    linux_button: button,
                    pressed,
                });
            }
            wl_pointer::Event::AxisValue120 {
                axis: WEnum::Value(axis),
                value120,
            } => {
                state.seat_state.on_axis_value120(axis, value120);
            }
            wl_pointer::Event::AxisDiscrete {
                axis: WEnum::Value(axis),
                discrete,
            } => {
                state.seat_state.on_axis_discrete(axis, discrete);
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(axis),
                value,
                ..
            } => {
                state.seat_state.on_axis_continuous(axis, value);
            }
            wl_pointer::Event::Frame => {
                let console_idx = state.focused_pointer_console;
                if let Some(ev) = state.seat_state.take_frame_axis(console_idx) {
                    state.emit_input(ev);
                }
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_enter_serial = None;
                state.seat_state.reset_pointer();
                state.emit_input(InputEvent::ReleaseAll);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
            ..
        } = event
        {
            let (rx, ry) = pick_relative_delta(dx, dy, dx_unaccel, dy_unaccel);
            if rx != 0.0 || ry != 0.0 {
                state.emit_input(InputEvent::PointerMotionRel {
                    console_idx: state.focused_pointer_console,
                    dx: rx,
                    dy: ry,
                });
            }
        }
    }
}

impl Dispatch<WlTouch, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _touch: &WlTouch,
        event: wl_touch::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_touch::Event::Down {
                id, surface, x, y, ..
            } => {
                let console_idx = state.surface_console_idx(&surface);
                let (surface_w, surface_h) = state.active_surface_dimensions_for(console_idx);
                let ev =
                    state
                        .seat_state
                        .on_touch_down(console_idx, id, x, y, surface_w, surface_h);
                state.emit_input(ev);
            }
            wl_touch::Event::Motion { id, x, y, .. } => {
                let console_idx = state.seat_state.touch_slot_console(id);
                let (surface_w, surface_h) = state.active_surface_dimensions_for(console_idx);
                let ev = state
                    .seat_state
                    .on_touch_motion(id, x, y, surface_w, surface_h);
                state.emit_input(ev);
            }
            wl_touch::Event::Up { id, .. } => {
                let console_idx = state.seat_state.touch_slot_console(id);
                let (surface_w, surface_h) = state.active_surface_dimensions_for(console_idx);
                let ev = state.seat_state.on_touch_up(id, surface_w, surface_h);
                state.emit_input(ev);
            }
            wl_touch::Event::Cancel => {
                let d0 = state.active_surface_dimensions_for(0);
                let d1 = state.active_surface_dimensions_for(1);
                let cancelled = state
                    .seat_state
                    .on_touch_cancel(|idx| if idx == 1 { d1 } else { d0 });
                for ev in cancelled {
                    state.emit_input(ev);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v120_scroll_inverts_vertical_and_ignores_duplicate_continuous_axis() {
        let mut s = SeatInputState::default();
        // Wayland negative vertical = wheel up => vertical_steps = +1.
        s.on_axis_value120(wl_pointer::Axis::VerticalScroll, -120);
        // Smithay also emits continuous Axis in the same frame; must not double-count.
        s.on_axis_continuous(wl_pointer::Axis::VerticalScroll, -15.0);
        assert_eq!(
            s.take_frame_axis(0),
            Some(InputEvent::PointerAxis {
                console_idx: 0,
                vertical_steps: 1,
                horizontal_steps: 0,
            })
        );

        // Positive vertical = wheel down => vertical_steps = -2.
        s.on_axis_value120(wl_pointer::Axis::VerticalScroll, 240);
        assert_eq!(
            s.take_frame_axis(1),
            Some(InputEvent::PointerAxis {
                console_idx: 1,
                vertical_steps: -2,
                horizontal_steps: 0,
            })
        );
    }

    #[test]
    fn v120_accumulates_fractional_detents_across_frames() {
        let mut s = SeatInputState::default();
        s.on_axis_value120(wl_pointer::Axis::VerticalScroll, -60);
        assert_eq!(s.take_frame_axis(0), None);
        s.on_axis_value120(wl_pointer::Axis::VerticalScroll, -60);
        assert_eq!(
            s.take_frame_axis(0),
            Some(InputEvent::PointerAxis {
                console_idx: 0,
                vertical_steps: 1,
                horizontal_steps: 0,
            })
        );
    }

    #[test]
    fn continuous_axis_fallback_works_when_no_discrete_present() {
        let mut s = SeatInputState::default();
        s.on_axis_continuous(wl_pointer::Axis::VerticalScroll, 15.0);
        s.on_axis_continuous(wl_pointer::Axis::HorizontalScroll, 10.0);
        assert_eq!(
            s.take_frame_axis(0),
            Some(InputEvent::PointerAxis {
                console_idx: 0,
                vertical_steps: -1,
                horizontal_steps: 1,
            })
        );
    }

    #[test]
    fn touch_tracks_per_slot_coords_for_up_and_cancel() {
        let mut s = SeatInputState::default();
        assert_eq!(
            s.on_touch_down(0, 0, 100.5, 200.5, 1920, 1080),
            InputEvent::Touch {
                console_idx: 0,
                kind: TouchKind::Begin,
                slot: 0,
                x: 100.5,
                y: 200.5,
                surface_w: 1920,
                surface_h: 1080,
            }
        );
        assert_eq!(
            s.on_touch_motion(0, 150.0, 250.0, 1920, 1080),
            InputEvent::Touch {
                console_idx: 0,
                kind: TouchKind::Update,
                slot: 0,
                x: 150.0,
                y: 250.0,
                surface_w: 1920,
                surface_h: 1080,
            }
        );
        assert_eq!(
            s.on_touch_down(1, 1, 500.0, 600.0, 1280, 720),
            InputEvent::Touch {
                console_idx: 1,
                kind: TouchKind::Begin,
                slot: 1,
                x: 500.0,
                y: 600.0,
                surface_w: 1280,
                surface_h: 720,
            }
        );
        // Up remembers last Motion coordinates and console for slot 0.
        assert_eq!(
            s.on_touch_up(0, 1920, 1080),
            InputEvent::Touch {
                console_idx: 0,
                kind: TouchKind::End,
                slot: 0,
                x: 150.0,
                y: 250.0,
                surface_w: 1920,
                surface_h: 1080,
            }
        );
        // Cancel drains remaining active slot 1 with console 1's dimensions.
        assert_eq!(
            s.on_touch_cancel(|idx| if idx == 1 { (1280, 720) } else { (1920, 1080) }),
            vec![InputEvent::Touch {
                console_idx: 1,
                kind: TouchKind::Cancel,
                slot: 1,
                x: 500.0,
                y: 600.0,
                surface_w: 1280,
                surface_h: 720,
            }]
        );
    }

    #[test]
    fn picks_unaccelerated_relative_delta_with_fallback() {
        assert_eq!(pick_relative_delta(2.0, 3.0, 5.5, -4.25), (5.5, -4.25));
        assert_eq!(pick_relative_delta(2.0, -3.0, 0.0, 0.0), (2.0, -3.0));
        assert_eq!(pick_relative_delta(0.0, 0.0, 0.0, 0.0), (0.0, 0.0));
    }
}
