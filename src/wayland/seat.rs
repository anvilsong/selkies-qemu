//! Wayland `wl_seat` keyboard, pointer, and multi-touch input handling.
//!
//! Translates Wayland `wl_keyboard` (raw Linux evdev keycodes — NO X11 `+8`
//! offset!), `wl_pointer` (motion, buttons, high-res `axis_value120`,
//! `axis_discrete`, continuous `axis`, leave), and `wl_touch` (`Down`,
//! `Motion`, `Up`, `Cancel`) events directly into [`crate::types::InputEvent`].

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{self, error::TrySendError};
use tracing::debug;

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

/// Hard bound on staged input events (only reached if the D-Bus input task is
/// stalled for a long time, e.g. during a QEMU reconnect backoff). Consecutive
/// motion coalesces, so the backlog normally holds only a handful of events.
pub(crate) const INPUT_BACKLOG_MAX: usize = 512;

/// Maximum time input is held back while a host Wayland clipboard pipe read is
/// in flight so any following paste (keyboard shortcut or menu click) orders
/// strictly after the freshly copied selection.
pub(crate) const CLIPBOARD_HOLD_MAX: Duration = Duration::from_millis(80);

/// Ordered overflow staging for `InputEvent`s when the bounded input channel is
/// full or while a host clipboard read is in flight, guaranteeing discrete
/// events are never silently dropped or reordered ahead of a copy.
///
/// - Preserves exact chronological order (a button press or paste key is never
///   reordered relative to the motion or clipboard grab that preceded it).
/// - Coalesces consecutive same-console motion while staged
///   (`PointerMotionAbs` keeps the latest position, `PointerMotionRel` sums
///   deltas), so a 1000 Hz mouse burst cannot grow the backlog.
/// - Bounded by [`INPUT_BACKLOG_MAX`]: new motion is dropped first, then the
///   oldest staged event; cleared entirely once the receiver is closed.
#[derive(Debug, Default)]
pub(crate) struct InputOutbox {
    backlog: VecDeque<InputEvent>,
    held: Option<(VecDeque<InputEvent>, Instant)>,
}

impl InputOutbox {
    pub(crate) fn is_empty(&self) -> bool {
        self.backlog.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn is_holding(&self) -> bool {
        self.held.is_some()
    }

    pub(crate) fn hold_deadline(&self) -> Option<Instant> {
        self.held.as_ref().map(|(_, until)| *until)
    }

    /// Holds subsequent input events for up to [`CLIPBOARD_HOLD_MAX`] while a
    /// host Wayland clipboard read is in flight.
    pub(crate) fn hold(&mut self, now: Instant) {
        let until = now + CLIPBOARD_HOLD_MAX;
        match &mut self.held {
            Some((_, deadline)) => *deadline = until,
            None => self.held = Some((VecDeque::new(), until)),
        }
    }

    /// Releases any held input events into the outgoing backlog, optionally
    /// placing `front` (a completed `InputEvent::Clipboard`) ahead of them.
    pub(crate) fn release(&mut self, front: Option<InputEvent>) {
        if let Some(ev) = front {
            stage_into(&mut self.backlog, ev);
        }
        if let Some((held, _)) = self.held.take() {
            for ev in held {
                stage_into(&mut self.backlog, ev);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.backlog.len()
    }

    /// Sends `ev` immediately when nothing is held or staged and the channel
    /// has room; otherwise stages it (in order) for a later [`Self::flush`].
    pub(crate) fn emit(&mut self, tx: &mpsc::Sender<InputEvent>, ev: InputEvent) {
        if let Some((held, until)) = &mut self.held {
            if held.len() >= INPUT_BACKLOG_MAX / 2 || Instant::now() >= *until {
                self.release(None);
            } else {
                stage_into(held, ev);
                return;
            }
        }
        self.flush(tx);
        if self.backlog.is_empty() {
            match tx.try_send(ev) {
                Ok(()) => return,
                Err(TrySendError::Closed(_)) => return,
                Err(TrySendError::Full(ev)) => {
                    stage_into(&mut self.backlog, ev);
                    return;
                }
            }
        }
        stage_into(&mut self.backlog, ev);
    }

    /// Flushes staged events in order until the channel is full. Releases any
    /// expired or oversized clipboard hold first.
    pub(crate) fn flush(&mut self, tx: &mpsc::Sender<InputEvent>) -> usize {
        self.flush_at(tx, Instant::now())
    }

    pub(crate) fn flush_at(&mut self, tx: &mpsc::Sender<InputEvent>, now: Instant) -> usize {
        if self
            .held
            .as_ref()
            .is_some_and(|(held, until)| held.len() >= INPUT_BACKLOG_MAX / 2 || now >= *until)
        {
            self.release(None);
        }
        let mut sent = 0;
        while let Some(ev) = self.backlog.pop_front() {
            match tx.try_send(ev) {
                Ok(()) => sent += 1,
                Err(TrySendError::Full(ev)) => {
                    self.backlog.push_front(ev);
                    break;
                }
                Err(TrySendError::Closed(_)) => {
                    self.backlog.clear();
                    break;
                }
            }
        }
        sent
    }

    /// Sends the oldest staged event through an already-reserved channel slot,
    /// then flushes as many more as currently fit.
    pub(crate) fn flush_with_permit(
        &mut self,
        permit: mpsc::Permit<'_, InputEvent>,
        tx: &mpsc::Sender<InputEvent>,
    ) {
        if let Some(ev) = self.backlog.pop_front() {
            permit.send(ev);
        }
        self.flush(tx);
    }
}

fn stage_into(events: &mut VecDeque<InputEvent>, ev: InputEvent) {
    if let Some(last) = events.back_mut()
        && merge_motion(last, &ev)
    {
        return;
    }
    if events.len() >= INPUT_BACKLOG_MAX {
        if is_motion(&ev) {
            debug!(target: "wayland", "input backlog full — dropping motion event");
            return;
        }
        if let Some(pos) = events.iter().position(is_motion) {
            events.remove(pos);
        } else {
            debug!(target: "wayland", "input backlog full — dropping oldest staged event");
            events.pop_front();
        }
    }
    events.push_back(ev);
}

fn is_motion(ev: &InputEvent) -> bool {
    matches!(
        ev,
        InputEvent::PointerMotionAbs { .. } | InputEvent::PointerMotionRel { .. }
    )
}

/// Merges `next` into `last` when both are same-console motion of the same
/// kind (lossless: absolute keeps the latest sample, relative sums deltas).
fn merge_motion(last: &mut InputEvent, next: &InputEvent) -> bool {
    match (last, next) {
        (
            InputEvent::PointerMotionAbs {
                console_idx: lc,
                x: lx,
                y: ly,
                surface_w: lw,
                surface_h: lh,
                delta: ldelta,
            },
            InputEvent::PointerMotionAbs {
                console_idx,
                x,
                y,
                surface_w,
                surface_h,
                delta,
            },
        ) if *lc == *console_idx => {
            *lx = *x;
            *ly = *y;
            *lw = *surface_w;
            *lh = *surface_h;
            *ldelta = match (*ldelta, *delta) {
                (Some((ax, ay)), Some((bx, by))) => Some((ax + bx, ay + by)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            true
        }
        (
            InputEvent::PointerMotionRel {
                console_idx: lc,
                dx: ldx,
                dy: ldy,
            },
            InputEvent::PointerMotionRel {
                console_idx,
                dx,
                dy,
            },
        ) if *lc == *console_idx => {
            *ldx += *dx;
            *ldy += *dy;
            true
        }
        _ => false,
    }
}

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
    frame_abs: Option<(u32, f64, f64, u32, u32)>,
    frame_rel: Option<(f64, f64)>,
    frame_rel_flushed: bool,
    touch_slots: HashMap<i32, (u32, f64, f64)>,
}

impl SeatInputState {
    /// Stages an absolute pointer position until the terminating
    /// `wl_pointer::Event::Frame` (or a button press inside the same frame) so
    /// dual abs+rel frames coalesce into a single `InputEvent`.
    pub(crate) fn on_pointer_abs(
        &mut self,
        console_idx: u32,
        x: f64,
        y: f64,
        surface_w: u32,
        surface_h: u32,
    ) {
        self.frame_abs = Some((console_idx, x, y, surface_w, surface_h));
    }

    /// Accumulates an unaccelerated relative pointer delta for the current
    /// `wl_pointer` frame.
    pub(crate) fn on_pointer_rel(&mut self, dx: f64, dy: f64) {
        self.frame_rel = Some(match self.frame_rel {
            Some((px, py)) => (px + dx, py + dy),
            None => (dx, dy),
        });
    }

    /// Flushes any staged pointer motion prior to an in-frame button press,
    /// marking `frame_rel_flushed` if relative motion was sent so trailing
    /// absolute motion in the same frame cannot double-deliver movement.
    pub(crate) fn take_pending_motion(&mut self, fallback_console_idx: u32) -> Option<InputEvent> {
        if let Some((console_idx, x, y, surface_w, surface_h)) = self.frame_abs.take() {
            let delta = self.frame_rel.take();
            if self.frame_rel_flushed {
                return None;
            }
            return Some(InputEvent::PointerMotionAbs {
                console_idx,
                x,
                y,
                surface_w,
                surface_h,
                delta,
            });
        }
        let (dx, dy) = self.frame_rel.take()?;
        self.frame_rel_flushed = true;
        Some(InputEvent::PointerMotionRel {
            console_idx: fallback_console_idx,
            dx,
            dy,
        })
    }

    /// Flushes pointer motion and axis events at `wl_pointer::Event::Frame`.
    pub(crate) fn finish_pointer_frame(
        &mut self,
        console_idx: u32,
    ) -> (Option<InputEvent>, Option<InputEvent>) {
        let motion = self.take_pending_motion(console_idx);
        self.frame_rel_flushed = false;
        let axis = self.take_frame_axis(console_idx);
        (motion, axis)
    }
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
        self.frame_abs = None;
        self.frame_rel = None;
        self.frame_rel_flushed = false;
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
                state.handle_keyboard_key(key, pressed, std::time::Instant::now());
            }
            wl_keyboard::Event::Leave { .. } => {
                state.handle_keyboard_leave();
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
                state.seat_state.on_pointer_abs(
                    console_idx,
                    surface_x,
                    surface_y,
                    surface_w,
                    surface_h,
                );
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let console_idx = state.focused_pointer_console;
                let (surface_w, surface_h) = state.active_surface_dimensions_for(console_idx);
                state.seat_state.on_pointer_abs(
                    console_idx,
                    surface_x,
                    surface_y,
                    surface_w,
                    surface_h,
                );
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
                let console_idx = state.focused_pointer_console;
                if let Some(motion) = state.seat_state.take_pending_motion(console_idx) {
                    state.emit_input(motion);
                }
                state.emit_input(InputEvent::PointerButton {
                    console_idx,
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
                let (motion, axis) = state.seat_state.finish_pointer_frame(console_idx);
                if let Some(ev) = motion {
                    state.emit_input(ev);
                }
                if let Some(ev) = axis {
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
                state.seat_state.on_pointer_rel(rx, ry);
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

    fn abs(x: f64) -> InputEvent {
        InputEvent::PointerMotionAbs {
            console_idx: 0,
            x,
            y: x,
            surface_w: 1920,
            surface_h: 1080,
            delta: None,
        }
    }

    fn key(code: u32, pressed: bool) -> InputEvent {
        InputEvent::Key {
            evdev_code: code,
            pressed,
        }
    }

    #[test]
    fn input_outbox_never_drops_keys_or_buttons_under_mouse_flood() {
        let (tx, mut rx) = mpsc::channel::<InputEvent>(8);
        let mut outbox = InputOutbox::default();

        // 1000 Hz mouse burst saturates the 8-slot channel; discrete events interleave.
        for i in 0..500 {
            outbox.emit(&tx, abs(f64::from(i)));
            if i == 100 {
                outbox.emit(&tx, key(30, true));
            }
            if i == 250 {
                outbox.emit(
                    &tx,
                    InputEvent::PointerButton {
                        console_idx: 0,
                        linux_button: 0x110,
                        pressed: true,
                    },
                );
            }
            if i == 400 {
                outbox.emit(&tx, key(30, false));
            }
        }
        // Coalescing keeps the staged backlog tiny: motion/key/motion/button/motion/key/motion.
        assert!(outbox.len() <= 7, "backlog grew to {}", outbox.len());

        let mut got = Vec::new();
        loop {
            while let Ok(ev) = rx.try_recv() {
                got.push(ev);
            }
            if outbox.is_empty() {
                break;
            }
            outbox.flush(&tx);
        }
        let discrete: Vec<&InputEvent> = got
            .iter()
            .filter(|e| !matches!(e, InputEvent::PointerMotionAbs { .. }))
            .collect();
        assert_eq!(
            discrete,
            vec![
                &key(30, true),
                &InputEvent::PointerButton {
                    console_idx: 0,
                    linux_button: 0x110,
                    pressed: true,
                },
                &key(30, false),
            ]
        );
        // Final pointer position is never lost.
        assert_eq!(got.last(), Some(&abs(499.0)));
        // The button press is preceded by the motion that positioned it (order kept).
        let btn_idx = got
            .iter()
            .position(|e| matches!(e, InputEvent::PointerButton { .. }))
            .unwrap();
        assert_eq!(got[btn_idx - 1], abs(250.0));
    }

    #[test]
    fn input_outbox_sums_staged_relative_motion_and_clears_on_close() {
        let (tx, mut rx) = mpsc::channel::<InputEvent>(1);
        let mut outbox = InputOutbox::default();
        outbox.emit(&tx, key(17, true)); // fills the single slot
        for _ in 0..10 {
            outbox.emit(
                &tx,
                InputEvent::PointerMotionRel {
                    console_idx: 0,
                    dx: 1.5,
                    dy: -2.0,
                },
            );
        }
        assert_eq!(outbox.len(), 1);
        assert_eq!(rx.try_recv().unwrap(), key(17, true));
        assert_eq!(outbox.flush(&tx), 1);
        assert_eq!(
            rx.try_recv().unwrap(),
            InputEvent::PointerMotionRel {
                console_idx: 0,
                dx: 15.0,
                dy: -20.0,
            }
        );

        // Receiver gone: staged events are discarded instead of accumulating.
        outbox.emit(&tx, key(1, true));
        outbox.emit(&tx, key(1, false));
        drop(rx);
        outbox.flush(&tx);
        assert!(outbox.is_empty());
    }

    #[test]
    fn input_outbox_backlog_is_bounded() {
        let (tx, _rx) = mpsc::channel::<InputEvent>(1);
        let mut outbox = InputOutbox::default();
        for i in 0..(INPUT_BACKLOG_MAX as u32 * 3) {
            outbox.emit(&tx, key(i, true));
            outbox.emit(&tx, abs(f64::from(i)));
        }
        assert!(outbox.len() <= INPUT_BACKLOG_MAX);
    }

    #[test]
    fn pointer_frame_coalesces_abs_and_rel_into_single_event_and_prevents_double_delivery() {
        let mut seat = SeatInputState::default();

        // 1. Dual abs + rel in the same frame -> ONE PointerMotionAbs carrying delta.
        seat.on_pointer_abs(0, 400.0, 300.0, 1920, 1080);
        seat.on_pointer_rel(12.0, -7.0);
        let (motion, axis) = seat.finish_pointer_frame(0);
        assert!(axis.is_none());
        assert_eq!(
            motion,
            Some(InputEvent::PointerMotionAbs {
                console_idx: 0,
                x: 400.0,
                y: 300.0,
                surface_w: 1920,
                surface_h: 1080,
                delta: Some((12.0, -7.0)),
            })
        );

        // 2. Relative-only frame (pointer lock) -> ONE PointerMotionRel.
        seat.on_pointer_rel(-5.0, 9.0);
        let (motion, _) = seat.finish_pointer_frame(1);
        assert_eq!(
            motion,
            Some(InputEvent::PointerMotionRel {
                console_idx: 1,
                dx: -5.0,
                dy: 9.0,
            })
        );

        // 3. Relative -> Button (flushes rel) -> trailing Motion in same frame must NOT double-deliver.
        seat.on_pointer_rel(6.0, -3.0);
        assert_eq!(
            seat.take_pending_motion(0),
            Some(InputEvent::PointerMotionRel {
                console_idx: 0,
                dx: 6.0,
                dy: -3.0,
            })
        );
        seat.on_pointer_abs(0, 406.0, 297.0, 1920, 1080);
        let (trailing, _) = seat.finish_pointer_frame(0);
        assert!(trailing.is_none());

        // 4. Next frame delivers absolute motion normally again.
        seat.on_pointer_abs(0, 410.0, 295.0, 1920, 1080);
        let (next, _) = seat.finish_pointer_frame(0);
        assert_eq!(
            next,
            Some(InputEvent::PointerMotionAbs {
                console_idx: 0,
                x: 410.0,
                y: 295.0,
                surface_w: 1920,
                surface_h: 1080,
                delta: None,
            })
        );

        // 5. InputOutbox coalescing sums paired relative deltas across staged abs moves.
        let (tx, mut rx) = mpsc::channel::<InputEvent>(1);
        let mut outbox = InputOutbox::default();
        outbox.emit(&tx, key(1, true)); // fill channel
        outbox.emit(
            &tx,
            InputEvent::PointerMotionAbs {
                console_idx: 0,
                x: 10.0,
                y: 20.0,
                surface_w: 1920,
                surface_h: 1080,
                delta: Some((3.0, -1.0)),
            },
        );
        outbox.emit(
            &tx,
            InputEvent::PointerMotionAbs {
                console_idx: 0,
                x: 15.0,
                y: 25.0,
                surface_w: 1920,
                surface_h: 1080,
                delta: Some((5.0, 5.0)),
            },
        );
        assert_eq!(outbox.len(), 1);
        assert_eq!(rx.try_recv().unwrap(), key(1, true));
        assert_eq!(outbox.flush(&tx), 1);
        assert_eq!(
            rx.try_recv().unwrap(),
            InputEvent::PointerMotionAbs {
                console_idx: 0,
                x: 15.0,
                y: 25.0,
                surface_w: 1920,
                surface_h: 1080,
                delta: Some((8.0, 4.0)),
            }
        );
    }
}
