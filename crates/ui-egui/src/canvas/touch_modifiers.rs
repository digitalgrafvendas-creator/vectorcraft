//! Floating tactile modifier HUD for touch/tablet operation without a physical keyboard.
//!
//! Each modifier chip (`SHIFT`, `ALT`, `CTRL`, `SPACE`) supports dual-mode input:
//! - **Press and hold** while drawing/dragging with the stylus or other hand, releasing on lift.
//! - **Quick tap** (< 260 ms without starting a canvas stroke) to **latch** or **unlatch**.

use craft::ui::canvas::CanvasSpace;
use craft::ui::contract::overlay::Overlay;
use craft::ui::contract::{Bind, Show as _, ShowContainer as _};
use craft::ui::popover::Popover;
use craft::ui::runtime::env::Env;
use egui::{Color32, CornerRadius, Event, Key, Modifiers, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2, vec2};
use serde_json::json;

use super::VectorcraftApp;
use crate::theme::Brightness;

/// Tap shorter than this (milliseconds) without a canvas stroke latches/unlatches the modifier.
const TAP_LATCH_MS: f64 = 260.0;
const CHIP_WIDTH: f32 = 46.0;
const CHIP_HEIGHT: f32 = 36.0;
const COLLAPSE_WIDTH: f32 = 30.0;
const GRIP_WIDTH: f32 = 20.0;
const DEFAULT_MARGIN: f32 = 16.0;

/// State of a single virtual modifier key.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum ModSlot {
    #[default]
    Off,
    Held {
        pressed_at_ms: f64,
        was_latched: bool,
        used_in_stroke: bool,
    },
    Latched,
}

impl ModSlot {
    fn active(self) -> bool {
        !matches!(self, Self::Off)
    }

    fn latched(self) -> bool {
        matches!(self, Self::Latched)
    }

    fn on_press(&mut self, now_ms: f64) {
        let was_latched = matches!(self, Self::Latched);
        *self = Self::Held { pressed_at_ms: now_ms, was_latched, used_in_stroke: false };
    }

    fn note_canvas_stroke(&mut self) {
        if let Self::Held { used_in_stroke, .. } = self {
            *used_in_stroke = true;
        }
    }

    fn on_release(&mut self, now_ms: f64) {
        let Self::Held { pressed_at_ms, was_latched, used_in_stroke } = *self else {
            return;
        };
        let quick_tap = !used_in_stroke && (now_ms - pressed_at_ms).abs() < TAP_LATCH_MS;
        *self = if quick_tap && !was_latched { Self::Latched } else { Self::Off };
    }

    fn clear(&mut self) {
        *self = Self::Off;
    }
}

/// Persistent UI state for the floating touch modifier bar.
#[derive(Clone, Debug)]
pub struct TouchModifiersState {
    pub visible: bool,
    pub collapsed: bool,
    pub offset: Option<Vec2>,
    last_rect: Option<Rect>,
    shift: ModSlot,
    alt: ModSlot,
    ctrl: ModSlot,
    space: ModSlot,
    was_space_active: bool,
}

impl Default for TouchModifiersState {
    fn default() -> Self {
        Self {
            visible: cfg!(target_os = "android"),
            collapsed: false,
            offset: None,
            last_rect: None,
            shift: ModSlot::Off,
            alt: ModSlot::Off,
            ctrl: ModSlot::Off,
            space: ModSlot::Off,
            was_space_active: false,
        }
    }
}

impl TouchModifiersState {
    /// Modifiers currently held or latched on the virtual bar.
    pub fn modifiers(&self) -> Modifiers {
        let ctrl = self.ctrl.active();
        Modifiers { alt: self.alt.active(), ctrl, shift: self.shift.active(), mac_cmd: ctrl, command: ctrl }
    }

    /// Clear all latched or held modifier states.
    pub fn clear_all(&mut self) {
        self.shift.clear();
        self.alt.clear();
        self.ctrl.clear();
        self.space.clear();
    }

    fn any_active(&self) -> bool {
        self.shift.active() || self.alt.active() || self.ctrl.active() || self.space.active()
    }

    fn note_canvas_strokes(&mut self) {
        self.shift.note_canvas_stroke();
        self.alt.note_canvas_stroke();
        self.ctrl.note_canvas_stroke();
        self.space.note_canvas_stroke();
    }

    /// Inject virtual modifier states and `Space` transitions into `raw` before `egui` reads it.
    pub fn apply_to_raw_input(&mut self, raw: &mut egui::RawInput) {
        if !self.visible && !self.was_space_active && !self.any_active() {
            return;
        }
        let bar_rect = self.last_rect;
        let canvas_press = raw.events.iter().any(|ev| match ev {
            Event::PointerButton { pos, pressed: true, .. } => !bar_rect.is_some_and(|r| r.contains(*pos)),
            Event::Touch { pos, phase: egui::TouchPhase::Start, .. } => !bar_rect.is_some_and(|r| r.contains(*pos)),
            _ => false,
        });
        if canvas_press {
            self.note_canvas_strokes();
        }

        let virtual_mods = self.modifiers();
        let before = raw.modifiers;
        let merged = merge_modifiers(before, virtual_mods);
        if merged != before {
            raw.modifiers = merged;
            raw.events.push(Event::ModifiersChanged(merged));
        }
        for ev in &mut raw.events {
            match ev {
                Event::PointerButton { modifiers, .. } | Event::Key { modifiers, .. } => {
                    *modifiers = merge_modifiers(*modifiers, virtual_mods);
                }
                _ => {}
            }
        }

        let space_now = self.space.active();
        if space_now != self.was_space_active {
            self.was_space_active = space_now;
            raw.events.push(Event::Key {
                key: Key::Space,
                physical_key: Some(Key::Space),
                pressed: space_now,
                repeat: false,
                modifiers: raw.modifiers,
            });
        }
    }
}

fn merge_modifiers(base: Modifiers, virtual_mods: Modifiers) -> Modifiers {
    Modifiers {
        alt: base.alt || virtual_mods.alt,
        ctrl: base.ctrl || virtual_mods.ctrl,
        shift: base.shift || virtual_mods.shift,
        mac_cmd: base.mac_cmd || virtual_mods.mac_cmd,
        command: base.command || virtual_mods.command,
    }
}

struct PillColors {
    bg: Color32,
    border: Color32,
    chip_idle: Color32,
    chip_border: Color32,
    text: Color32,
    text_muted: Color32,
    accent: Color32,
    accent_text: Color32,
    divider: Color32,
}

fn pill_colors(ui: &Ui, app: &VectorcraftApp, alpha: f32) -> PillColors {
    let dark = matches!(app.ui.brightness, Brightness::Dark | Brightness::MediumDark);
    let accent = Env::of(ui).tokens.color.accent.fill;
    let fade = |c: Color32| c.linear_multiply(alpha);
    if dark {
        PillColors {
            bg: fade(Color32::from_rgba_unmultiplied(28, 30, 35, 240)),
            border: fade(Color32::from_white_alpha(22)),
            chip_idle: fade(Color32::from_rgba_unmultiplied(44, 47, 54, 220)),
            chip_border: fade(Color32::from_white_alpha(18)),
            text: fade(Color32::from_rgb(240, 242, 246)),
            text_muted: fade(Color32::from_rgb(162, 168, 179)),
            accent: fade(accent),
            accent_text: fade(Color32::WHITE),
            divider: fade(Color32::from_white_alpha(24)),
        }
    } else {
        PillColors {
            bg: fade(Color32::from_rgba_unmultiplied(250, 250, 252, 244)),
            border: fade(Color32::from_black_alpha(24)),
            chip_idle: fade(Color32::from_rgba_unmultiplied(236, 238, 243, 235)),
            chip_border: fade(Color32::from_black_alpha(20)),
            text: fade(Color32::from_rgb(24, 26, 32)),
            text_muted: fade(Color32::from_rgb(108, 114, 126)),
            accent: fade(accent),
            accent_text: fade(Color32::WHITE),
            divider: fade(Color32::from_black_alpha(24)),
        }
    }
}

/// Show the floating touch modifier bar inside `space.view.rect` when `visible` is true.
pub(crate) fn show(app: &mut VectorcraftApp, ui: &mut Ui, space: &CanvasSpace, dragging_canvas: bool) {
    if !app.ui.touch_mods.visible {
        app.ui.touch_mods.last_rect = None;
        return;
    }
    let now_ms = app.now() * 1000.0;
    let canvas = space.view.rect;
    let est_size = estimated_size(app.ui.touch_mods.collapsed);
    let at = resolve_origin(canvas, est_size, app.ui.touch_mods.offset);
    let alpha = if dragging_canvas { 0.45 } else { 1.0 };
    let colors = pill_colors(ui, app, alpha);

    let mut state = app.ui.touch_mods.clone();
    let mut run_cmd: Option<&'static str> = None;
    let mut trigger_escape = false;
    let mut placed_rect: Option<Rect> = None;

    let _ = Popover::new("Touch Modifiers", Bind::given(true)).overlay(|_| Overlay::floating().modeless().bounds(canvas).placed_at(at)).show(
        ui,
        |ui, _| {
            let inner = egui::Frame::new()
                .fill(colors.bg)
                .stroke(Stroke::new(1.0, colors.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(6, 5))
                .shadow(egui::Shadow { offset: [0, 4], blur: 16, spread: 0, color: Color32::from_black_alpha(48) })
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        handle_drag_grip(ui, &mut state, canvas, est_size, &colors);
                        if !state.collapsed {
                            draw_mod_chip(ui, "SHIFT", &mut state.shift, now_ms, &colors);
                            draw_mod_chip(ui, "ALT", &mut state.alt, now_ms, &colors);
                            draw_mod_chip(ui, "CTRL", &mut state.ctrl, now_ms, &colors);
                            draw_mod_chip(ui, "SPACE", &mut state.space, now_ms, &colors);
                            draw_hairline(ui, &colors);
                            if draw_action_chip(ui, "UNDO", &colors) {
                                run_cmd = Some("edit.undo");
                            }
                            if draw_action_chip(ui, "REDO", &colors) {
                                run_cmd = Some("edit.redo");
                            }
                            if draw_action_chip(ui, "ESC", &colors) {
                                state.clear_all();
                                trigger_escape = true;
                            }
                        }
                        let glyph = if state.collapsed { ">" } else { "<" };
                        if draw_collapse_chip(ui, glyph, &colors) {
                            state.collapsed = !state.collapsed;
                        }
                    });
                });
            placed_rect = Some(inner.response.rect);
        },
    );

    state.last_rect = placed_rect;
    app.ui.touch_mods = state;
    if let Some(cmd) = run_cmd {
        crate::menus::invoke(app, cmd, json!({}));
    }
    if trigger_escape {
        let ctx = ui.ctx().clone();
        crate::shortcuts::escape(app, &ctx);
    }
}

fn estimated_size(collapsed: bool) -> Vec2 {
    if collapsed { vec2(GRIP_WIDTH + COLLAPSE_WIDTH + 20.0, CHIP_HEIGHT + 10.0) } else { vec2(408.0, CHIP_HEIGHT + 10.0) }
}

fn resolve_origin(canvas: Rect, size: Vec2, offset: Option<Vec2>) -> Pos2 {
    let default_pos = Pos2::new(canvas.left() + DEFAULT_MARGIN, (canvas.bottom() - size.y - DEFAULT_MARGIN).max(canvas.top() + 8.0));
    let raw = default_pos + offset.unwrap_or(Vec2::ZERO);
    let max_x = (canvas.right() - size.x - 8.0).max(canvas.left() + 8.0);
    let max_y = (canvas.bottom() - size.y - 8.0).max(canvas.top() + 8.0);
    Pos2::new(raw.x.clamp(canvas.left() + 8.0, max_x), raw.y.clamp(canvas.top() + 8.0, max_y))
}

fn handle_drag_grip(ui: &mut Ui, state: &mut TouchModifiersState, canvas: Rect, est_size: Vec2, colors: &PillColors) {
    let (rect, resp) = ui.allocate_exact_size(vec2(GRIP_WIDTH, CHIP_HEIGHT), Sense::drag());
    if resp.dragged() {
        let delta = resp.drag_delta();
        let next = state.offset.unwrap_or(Vec2::ZERO) + delta;
        let clamped_pos = resolve_origin(canvas, est_size, Some(next));
        let default_pos = resolve_origin(canvas, est_size, None);
        state.offset = Some(clamped_pos - default_pos);
    }
    let c = if resp.hovered() || resp.dragged() { colors.text } else { colors.text_muted };
    let cx = rect.center().x;
    let cy = rect.center().y;
    for row in [-5.0_f32, 0.0, 5.0] {
        for col in [-2.5_f32, 2.5] {
            ui.painter().circle_filled(Pos2::new(cx + col, cy + row), 1.25, c);
        }
    }
}

fn draw_mod_chip(ui: &mut Ui, label: &str, slot: &mut ModSlot, now_ms: f64, colors: &PillColors) {
    let (rect, resp) = ui.allocate_exact_size(vec2(CHIP_WIDTH, CHIP_HEIGHT), Sense::click_and_drag());
    if resp.is_pointer_button_down_on() && !matches!(*slot, ModSlot::Held { .. }) {
        slot.on_press(now_ms);
    } else if !resp.is_pointer_button_down_on() && matches!(*slot, ModSlot::Held { .. }) {
        slot.on_release(now_ms);
    }

    let active = slot.active();
    let fill = if active { colors.accent } else { colors.chip_idle };
    let border = if active { colors.accent } else { colors.chip_border };
    let ink = if active { colors.accent_text } else { colors.text };

    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(8), fill, Stroke::new(1.0, border), StrokeKind::Inside);
    painter.text(rect.center(), egui::Align2::CENTER_CENTER, label, crate::theme::semibold(10.5), ink);
    if slot.latched() {
        painter.circle_filled(Pos2::new(rect.center().x, rect.bottom() - 5.0), 1.8, colors.accent_text);
    }
}

fn draw_action_chip(ui: &mut Ui, label: &str, colors: &PillColors) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(CHIP_WIDTH - 2.0, CHIP_HEIGHT), Sense::click());
    let fill = if resp.is_pointer_button_down_on() { colors.accent } else { colors.chip_idle };
    let ink = if resp.is_pointer_button_down_on() { colors.accent_text } else { colors.text };
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(8), fill, Stroke::new(1.0, colors.chip_border), StrokeKind::Inside);
    painter.text(rect.center(), egui::Align2::CENTER_CENTER, label, crate::theme::semibold(10.0), ink);
    resp.clicked()
}

fn draw_collapse_chip(ui: &mut Ui, glyph: &str, colors: &PillColors) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(COLLAPSE_WIDTH, CHIP_HEIGHT), Sense::click());
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(8), colors.chip_idle, Stroke::new(1.0, colors.chip_border), StrokeKind::Inside);
    painter.text(rect.center(), egui::Align2::CENTER_CENTER, glyph, crate::theme::semibold(12.0), colors.text_muted);
    resp.clicked()
}

fn draw_hairline(ui: &mut Ui, colors: &PillColors) {
    let (rect, _) = ui.allocate_exact_size(vec2(5.0, CHIP_HEIGHT), Sense::hover());
    let x = rect.center().x;
    ui.painter().line_segment([Pos2::new(x, rect.top() + 7.0), Pos2::new(x, rect.bottom() - 7.0)], Stroke::new(1.0, colors.divider));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_tap_latches_and_second_tap_unlatches() {
        let mut slot = ModSlot::Off;
        slot.on_press(1000.0);
        assert!(slot.active());
        slot.on_release(1120.0);
        assert!(slot.latched());

        slot.on_press(1400.0);
        slot.on_release(1500.0);
        assert!(!slot.active());
    }

    #[test]
    fn hold_used_during_canvas_stroke_releases_without_latching() {
        let mut slot = ModSlot::Off;
        slot.on_press(1000.0);
        slot.note_canvas_stroke();
        slot.on_release(1080.0);
        assert!(!slot.active());
        assert!(!slot.latched());
    }

    #[test]
    fn raw_input_merges_modifiers_and_emits_space_transitions() {
        let mut state = TouchModifiersState { visible: true, ..Default::default() };
        state.shift = ModSlot::Latched;
        state.ctrl = ModSlot::Latched;
        state.space = ModSlot::Latched;

        let mut raw = egui::RawInput::default();
        state.apply_to_raw_input(&mut raw);
        assert!(raw.modifiers.shift);
        assert!(raw.modifiers.ctrl);
        assert!(raw.modifiers.command);
        assert!(raw.events.iter().any(|e| matches!(e, Event::Key { key: Key::Space, pressed: true, .. })));

        state.clear_all();
        let mut raw_release = egui::RawInput::default();
        state.apply_to_raw_input(&mut raw_release);
        assert!(!raw_release.modifiers.shift);
        assert!(raw_release.events.iter().any(|e| matches!(e, Event::Key { key: Key::Space, pressed: false, .. })));
    }
}
