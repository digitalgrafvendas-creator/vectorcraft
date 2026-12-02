//! Android tablet stylus (S Pen / USI / MPP) and multi-touch pointer translator.
//!
//! Converts Android `MotionEvent` samples (including 240 Hz historical coalesced points) into
//! `egui::Event`s and [`PenSource`] readings with palm rejection and eraser/barrel support.

use craft::behavior::PointerSample;
use craft::ui::runtime::pen::PenSource;
use egui::{Event, Modifiers, PointerButton, Pos2, TouchDeviceId, TouchId, TouchPhase};
use vectorcraft_ui_egui::touch::{self, Source};

/// Separate `TouchDeviceId`s prevent egui from interpreting a stylus + palm as a two-finger pinch.
pub const PEN_DEVICE: TouchDeviceId = TouchDeviceId(1);
pub const FINGER_DEVICE: TouchDeviceId = TouchDeviceId(2);

/// Android `MotionEvent` tool type constants.
pub const TOOL_TYPE_FINGER: i32 = 1;
pub const TOOL_TYPE_STYLUS: i32 = 2;
pub const TOOL_TYPE_MOUSE: i32 = 3;
pub const TOOL_TYPE_ERASER: i32 = 4;

/// Android `MotionEvent` action constants (masked).
pub const ACTION_DOWN: i32 = 0;
pub const ACTION_UP: i32 = 1;
pub const ACTION_MOVE: i32 = 2;
pub const ACTION_CANCEL: i32 = 3;
pub const ACTION_POINTER_DOWN: i32 = 5;
pub const ACTION_POINTER_UP: i32 = 6;
pub const ACTION_HOVER_MOVE: i32 = 7;
pub const ACTION_HOVER_ENTER: i32 = 9;
pub const ACTION_HOVER_EXIT: i32 = 10;

/// Android `MotionEvent` stylus button bitmasks.
pub const BUTTON_SECONDARY: i32 = 1 << 1;
pub const BUTTON_TERTIARY: i32 = 1 << 2;
pub const BUTTON_STYLUS_PRIMARY: i32 = 1 << 5;
pub const BUTTON_STYLUS_SECONDARY: i32 = 1 << 6;

/// Stride of each sample inside the packed float buffer from JNI: `[x, y, pressure, tilt, orientation]`.
pub const SAMPLE_STRIDE: usize = 5;

/// One pointer sample in physical pixels from Android's `MotionEvent`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MotionSample {
    pub x_px: f32,
    pub y_px: f32,
    pub pressure: f32,
    pub tilt_rad: f32,
    pub orientation_rad: f32,
}

/// One queued pointer batch from Java `MotionEvent` dispatch.
#[derive(Clone, Debug, PartialEq)]
pub struct MotionBatch {
    pub action: i32,
    pub pointer_id: i32,
    pub tool_type: i32,
    pub buttons: i32,
    pub samples: Vec<MotionSample>,
}

/// Convert packed `[x, y, pressure, tilt, orientation, ...]` floats into `MotionSample`s.
pub fn unpack_samples(raw: &[f32]) -> Vec<MotionSample> {
    raw.chunks_exact(SAMPLE_STRIDE)
        .map(|c| MotionSample { x_px: c[0], y_px: c[1], pressure: c[2], tilt_rad: c[3], orientation_rad: c[4] })
        .collect()
}

/// Convert Android polar `(AXIS_TILT, AXIS_ORIENTATION)` radians into planar `[tilt_x, tilt_y]` radians.
pub fn polar_to_planar_tilt(tilt_rad: f32, orientation_rad: f32) -> [f32; 2] {
    if !tilt_rad.is_finite() || !orientation_rad.is_finite() || tilt_rad.abs() < 1e-5 {
        return [0.0, 0.0];
    }
    let clamped = tilt_rad.clamp(0.0, 1.55);
    let tan_tilt = clamped.tan();
    let (sin_o, cos_o) = orientation_rad.sin_cos();
    let tx = (tan_tilt * sin_o).atan();
    let ty = (-tan_tilt * cos_o).atan();
    [tx, ty]
}

/// State machine translating Android `MotionBatch`es into `egui::Event`s and `PenSource` updates.
#[derive(Default)]
pub struct AndroidPointers {
    queued: Vec<MotionBatch>,
    pen: Option<i32>,
    pen_hovering: bool,
    fingers: Vec<i32>,
    primary: Option<i32>,
    button: Option<PointerButton>,
    eraser: bool,
    source: PenSource,
}

impl AndroidPointers {
    pub fn pen_source(&self) -> PenSource {
        self.source.clone()
    }

    pub fn push_batch(&mut self, batch: MotionBatch) {
        self.queued.push(batch);
    }

    /// Drain all queued Android pointer batches into `egui::Event`s scaled by `pixels_per_point`.
    pub fn drain_events(&mut self, pixels_per_point: f32) -> Vec<Event> {
        let scale = if pixels_per_point.is_finite() && pixels_per_point > 0.0 { pixels_per_point } else { 1.0 };
        let batches = std::mem::take(&mut self.queued);
        let mut out = Vec::new();
        for batch in batches {
            self.process_batch(&batch, scale, &mut out);
        }
        out
    }

    fn process_batch(&mut self, batch: &MotionBatch, scale: f32, out: &mut Vec<Event>) {
        let Some(&last) = batch.samples.last() else {
            return;
        };
        let to_pt = |s: MotionSample| Pos2::new(s.x_px / scale, s.y_px / scale);
        let pos = to_pt(last);

        match batch.tool_type {
            TOOL_TYPE_STYLUS | TOOL_TYPE_ERASER => self.handle_stylus(batch, last, pos, scale, out),
            TOOL_TYPE_MOUSE => self.handle_mouse(batch, pos, out),
            _ => self.handle_finger(batch, last, pos, scale, out),
        }
    }

    fn handle_stylus(&mut self, batch: &MotionBatch, last: MotionSample, pos: Pos2, scale: f32, out: &mut Vec<Event>) {
        let id = batch.pointer_id;
        let is_eraser = batch.tool_type == TOOL_TYPE_ERASER || (batch.buttons & BUTTON_STYLUS_SECONDARY) != 0;
        let barrel = (batch.buttons & BUTTON_STYLUS_PRIMARY) != 0;
        let button = if barrel { PointerButton::Secondary } else { PointerButton::Primary };
        let force = Some(last.pressure.clamp(0.0, 1.0));

        match batch.action {
            ACTION_DOWN | ACTION_POINTER_DOWN => {
                touch::set_source(Source::Pen);
                self.cancel_fingers(pos, out);
                self.eraser = is_eraser;
                self.pen = Some(id);
                self.pen_hovering = false;
                self.update_pen_sample(last, barrel, is_eraser);
                out.push(touch_ev(PEN_DEVICE, id, TouchPhase::Start, pos, force));
                self.emit_press(id, pos, button, out);
            }
            ACTION_MOVE if self.pen == Some(id) => {
                touch::set_source(Source::Pen);
                for s in batch.samples.iter().take(batch.samples.len().saturating_sub(1)) {
                    let pt = Pos2::new(s.x_px / scale, s.y_px / scale);
                    self.update_pen_sample(*s, barrel, is_eraser);
                    out.push(touch_ev(PEN_DEVICE, id, TouchPhase::Move, pt, Some(s.pressure.clamp(0.0, 1.0))));
                    out.push(Event::PointerMoved(pt));
                }
                self.update_pen_sample(last, barrel, is_eraser);
                out.push(touch_ev(PEN_DEVICE, id, TouchPhase::Move, pos, force));
                out.push(Event::PointerMoved(pos));
            }
            ACTION_HOVER_ENTER | ACTION_HOVER_MOVE => {
                touch::set_source(Source::Pen);
                self.pen_hovering = true;
                self.eraser = is_eraser;
                self.cancel_fingers(pos, out);
                self.update_pen_sample(MotionSample { pressure: 0.0, ..last }, barrel, is_eraser);
                if self.primary.is_none() {
                    out.push(Event::PointerMoved(pos));
                }
            }
            ACTION_HOVER_EXIT => {
                self.pen_hovering = false;
                self.clear_pen_source();
                if self.primary.is_none() {
                    out.push(Event::PointerGone);
                }
            }
            ACTION_UP | ACTION_POINTER_UP | ACTION_CANCEL => {
                let phase = if batch.action == ACTION_CANCEL { TouchPhase::Cancel } else { TouchPhase::End };
                if self.pen == Some(id) {
                    self.pen = None;
                    out.push(touch_ev(PEN_DEVICE, id, phase, pos, force));
                    if self.primary == Some(id) {
                        self.emit_release(pos, out);
                    }
                    self.clear_pen_source();
                }
            }
            _ => {}
        }
    }

    fn handle_finger(&mut self, batch: &MotionBatch, last: MotionSample, pos: Pos2, scale: f32, out: &mut Vec<Event>) {
        // Palm rejection: ignore all finger contacts while S Pen is touching or hovering in range.
        if self.pen.is_some() || self.pen_hovering {
            return;
        }
        let id = batch.pointer_id;
        let force = Some(last.pressure.clamp(0.0, 1.0));
        match batch.action {
            ACTION_DOWN | ACTION_POINTER_DOWN => {
                self.clear_pen_source();
                touch::set_source(Source::Finger);
                if !self.fingers.contains(&id) {
                    self.fingers.push(id);
                }
                out.push(touch_ev(FINGER_DEVICE, id, TouchPhase::Start, pos, force));
                if self.primary.is_none() {
                    self.emit_press(id, pos, PointerButton::Primary, out);
                }
            }
            ACTION_MOVE if self.fingers.contains(&id) => {
                touch::set_source(Source::Finger);
                for s in batch.samples.iter().take(batch.samples.len().saturating_sub(1)) {
                    let pt = Pos2::new(s.x_px / scale, s.y_px / scale);
                    out.push(touch_ev(FINGER_DEVICE, id, TouchPhase::Move, pt, Some(s.pressure.clamp(0.0, 1.0))));
                    if self.primary == Some(id) {
                        out.push(Event::PointerMoved(pt));
                    }
                }
                out.push(touch_ev(FINGER_DEVICE, id, TouchPhase::Move, pos, force));
                if self.primary == Some(id) {
                    out.push(Event::PointerMoved(pos));
                }
            }
            ACTION_UP | ACTION_POINTER_UP | ACTION_CANCEL => {
                let phase = if batch.action == ACTION_CANCEL { TouchPhase::Cancel } else { TouchPhase::End };
                if let Some(idx) = self.fingers.iter().position(|&f| f == id) {
                    self.fingers.remove(idx);
                    out.push(touch_ev(FINGER_DEVICE, id, phase, pos, force));
                }
                if self.primary == Some(id) {
                    self.emit_release(pos, out);
                    out.push(Event::PointerGone);
                }
            }
            _ => {}
        }
    }

    fn handle_mouse(&mut self, batch: &MotionBatch, pos: Pos2, out: &mut Vec<Event>) {
        let id = batch.pointer_id;
        let button = if (batch.buttons & BUTTON_SECONDARY) != 0 {
            PointerButton::Secondary
        } else if (batch.buttons & BUTTON_TERTIARY) != 0 {
            PointerButton::Middle
        } else {
            PointerButton::Primary
        };
        match batch.action {
            ACTION_DOWN => {
                self.clear_pen_source();
                touch::set_source(Source::Mouse);
                self.emit_press(id, pos, button, out);
            }
            ACTION_MOVE | ACTION_HOVER_MOVE | ACTION_HOVER_ENTER => {
                touch::set_source(Source::Mouse);
                out.push(Event::PointerMoved(pos));
            }
            ACTION_UP | ACTION_CANCEL => {
                if self.primary == Some(id) {
                    self.emit_release(pos, out);
                }
            }
            ACTION_HOVER_EXIT => {
                if self.primary.is_none() {
                    out.push(Event::PointerGone);
                }
            }
            _ => {}
        }
    }

    fn cancel_fingers(&mut self, pos: Pos2, out: &mut Vec<Event>) {
        for id in std::mem::take(&mut self.fingers) {
            out.push(touch_ev(FINGER_DEVICE, id, TouchPhase::Cancel, pos, None));
            if self.primary == Some(id) {
                self.emit_release(pos, out);
                out.push(Event::PointerGone);
            }
        }
    }

    fn emit_press(&mut self, id: i32, pos: Pos2, button: PointerButton, out: &mut Vec<Event>) {
        self.primary = Some(id);
        self.button = Some(button);
        out.push(Event::PointerMoved(pos));
        out.push(Event::PointerButton { pos, button, pressed: true, modifiers: Modifiers::NONE });
    }

    fn emit_release(&mut self, pos: Pos2, out: &mut Vec<Event>) {
        self.primary = None;
        if let Some(button) = self.button.take() {
            out.push(Event::PointerButton { pos, button, pressed: false, modifiers: Modifiers::NONE });
        }
    }

    fn update_pen_sample(&self, s: MotionSample, barrel: bool, eraser: bool) {
        let mut sample = PointerSample::new(s.pressure.clamp(0.0, 1.0));
        sample.tilt = polar_to_planar_tilt(s.tilt_rad, s.orientation_rad);
        sample.eraser = eraser;
        self.source.set_barrel(barrel);
        self.source.set(Some(sample));
    }

    fn clear_pen_source(&self) {
        self.source.set_barrel(false);
        self.source.set(None);
    }
}

fn touch_ev(device: TouchDeviceId, id: i32, phase: TouchPhase, pos: Pos2, force: Option<f32>) -> Event {
    Event::Touch { device_id: device, id: TouchId::from(id as u64), phase, pos, force }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(x: f32, y: f32, pressure: f32) -> MotionSample {
        MotionSample { x_px: x, y_px: y, pressure, tilt_rad: 0.0, orientation_rad: 0.0 }
    }

    #[test]
    fn palm_rejection_cancels_active_fingers_when_stylus_lands() {
        let mut ptrs = AndroidPointers::default();
        ptrs.push_batch(MotionBatch {
            action: ACTION_DOWN,
            pointer_id: 10,
            tool_type: TOOL_TYPE_FINGER,
            buttons: 0,
            samples: vec![sample(200.0, 200.0, 1.0)],
        });
        let evs = ptrs.drain_events(2.0);
        assert!(evs.iter().any(|e| matches!(e, Event::Touch { device_id, phase: TouchPhase::Start, .. } if *device_id == FINGER_DEVICE)));

        ptrs.push_batch(MotionBatch {
            action: ACTION_DOWN,
            pointer_id: 20,
            tool_type: TOOL_TYPE_STYLUS,
            buttons: 0,
            samples: vec![sample(400.0, 300.0, 0.5)],
        });
        let evs = ptrs.drain_events(2.0);
        assert!(evs.iter().any(|e| matches!(e, Event::Touch { device_id, phase: TouchPhase::Cancel, .. } if *device_id == FINGER_DEVICE)));
        assert!(evs.iter().any(|e| matches!(e, Event::Touch { device_id, phase: TouchPhase::Start, pos, .. } if *device_id == PEN_DEVICE && *pos == Pos2::new(200.0, 150.0))));

        // Additional finger resting while pen is down must be ignored.
        ptrs.push_batch(MotionBatch {
            action: ACTION_DOWN,
            pointer_id: 11,
            tool_type: TOOL_TYPE_FINGER,
            buttons: 0,
            samples: vec![sample(600.0, 600.0, 1.0)],
        });
        assert!(ptrs.drain_events(2.0).is_empty());
    }

    #[test]
    fn eraser_and_barrel_button_map_to_pen_source_and_secondary_click() {
        let mut ptrs = AndroidPointers::default();
        let pen = ptrs.pen_source();
        ptrs.push_batch(MotionBatch {
            action: ACTION_DOWN,
            pointer_id: 1,
            tool_type: TOOL_TYPE_STYLUS,
            buttons: BUTTON_STYLUS_PRIMARY,
            samples: vec![MotionSample { x_px: 100.0, y_px: 100.0, pressure: 0.75, tilt_rad: 0.4, orientation_rad: std::f32::consts::FRAC_PI_2 }],
        });
        let evs = ptrs.drain_events(1.0);
        assert!(evs.iter().any(|e| matches!(e, Event::PointerButton { button: PointerButton::Secondary, pressed: true, .. })));
        assert!(pen.barrel());

        ptrs.push_batch(MotionBatch {
            action: ACTION_UP,
            pointer_id: 1,
            tool_type: TOOL_TYPE_STYLUS,
            buttons: 0,
            samples: vec![sample(100.0, 100.0, 0.0)],
        });
        ptrs.drain_events(1.0);

        ptrs.push_batch(MotionBatch {
            action: ACTION_DOWN,
            pointer_id: 2,
            tool_type: TOOL_TYPE_ERASER,
            buttons: 0,
            samples: vec![sample(150.0, 150.0, 0.6)],
        });
        ptrs.drain_events(1.0);
        let read = pen.sample().expect("stylus sample recorded");
        assert!(read.eraser);
        assert!((read.pressure - 0.6).abs() < 1e-4);
    }

    #[test]
    fn coalesced_historical_samples_emit_every_move_point() {
        let mut ptrs = AndroidPointers::default();
        ptrs.push_batch(MotionBatch {
            action: ACTION_DOWN,
            pointer_id: 1,
            tool_type: TOOL_TYPE_STYLUS,
            buttons: 0,
            samples: vec![sample(10.0, 10.0, 0.2)],
        });
        ptrs.drain_events(1.0);

        ptrs.push_batch(MotionBatch {
            action: ACTION_MOVE,
            pointer_id: 1,
            tool_type: TOOL_TYPE_STYLUS,
            buttons: 0,
            samples: vec![sample(20.0, 20.0, 0.4), sample(30.0, 30.0, 0.6), sample(40.0, 40.0, 0.8)],
        });
        let evs = ptrs.drain_events(2.0);
        let moves: Vec<_> = evs.iter().filter(|e| matches!(e, Event::PointerMoved(_))).collect();
        assert_eq!(moves.len(), 3);
    }
}
