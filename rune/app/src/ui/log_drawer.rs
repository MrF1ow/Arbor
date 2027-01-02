//! Resizable bottom log drawer (UI inventory U2.5, U3.6.4).
//!
//! - Top handle resizes via pointer drag or keyboard `↑`/`↓` (16 px, 40 px with Shift).
//! - Clamped to `[120 px, 60% of window height]`.
//! - Header has Terminal icon, "Log" label, Clear button, and Close button.
//! - Body renders up to 5,000 monospace lines in a scrollable viewport.

use rune::{
    col, icon, row, text, Cursor, Drag, El, Family, KeyEvent, Phase, ScrollSpec, TextStyle,
};

use crate::icons;
use crate::keymap::resolve_log_handle_delta;
use crate::state::State;
use crate::theme::{Theme, RADIUS_SM};
use crate::ui_state::UiState;

pub fn view(state: &State, theme: &Theme) -> El {
    let height = UiState::clamp_log_height(state.ui_state.state.log_height, state.window_size.1);

    let handle = row()
        .key("log-drawer-resize-handle")
        .w_full()
        .h(6.0)
        .cursor(Cursor::ResizeN)
        .focusable(true)
        .fill(theme.card)
        .hover(theme.accent)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .on_drag(|s: &mut State, drag: &mut Drag, _| match drag.phase {
            Phase::Down => {
                s.log_dragging = true;
                s.log_drag_start_h = s.ui_state.state.log_height;
            }
            Phase::Move => {
                s.set_log_height(s.log_drag_start_h - drag.dy);
            }
            Phase::Up => {
                s.log_dragging = false;
            }
        })
        .on_key(|s: &mut State, ev: &KeyEvent, _| {
            if let Some(delta) = resolve_log_handle_delta(ev) {
                s.nudge_log_height(delta);
                true
            } else {
                false
            }
        });

    let header = row()
        .key("log-drawer-header")
        .w_full()
        .h(34.0)
        .px(12.0)
        .gap(8.0)
        .items_center()
        .fill(theme.card)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .child(icon(&icons::TERMINAL, 14.0).color(theme.muted_foreground))
        .child(
            text("Log")
                .font(TextStyle::new(12.0, 600.0))
                .color(theme.foreground),
        )
        .child(
            text(format!("({} lines)", state.log_lines.len()))
                .font(TextStyle::new(11.0, 400.0))
                .color(theme.faint_foreground)
                .grow(1.0),
        )
        .child(
            row()
                .key("log-drawer-clear")
                .h(24.0)
                .px(8.0)
                .gap(4.0)
                .items_center()
                .radius(RADIUS_SM)
                .cursor(Cursor::Pointer)
                .hover(theme.muted)
                .on_press(|s: &mut State| s.clear_log())
                .child(icon(&icons::ERASER, 13.0).color(theme.muted_foreground))
                .child(
                    text("Clear")
                        .font(TextStyle::new(12.0, 500.0))
                        .color(theme.muted_foreground),
                ),
        )
        .child(
            row()
                .key("log-drawer-close")
                .size(24.0, 24.0)
                .radius(RADIUS_SM)
                .center()
                .cursor(Cursor::Pointer)
                .hover(theme.muted)
                .on_press(|s: &mut State| s.close_log())
                .child(icon(&icons::CLOSE, 14.0).color(theme.muted_foreground)),
        );

    let mut body = col()
        .key("log-drawer-body")
        .w_full()
        .grow(1.0)
        .px(12.0)
        .py(8.0)
        .gap(2.0)
        .fill(theme.background)
        .scroll(ScrollSpec::default());

    if state.log_lines.is_empty() {
        body = body.child(
            text("No log output yet.")
                .font(TextStyle::new(12.0, 400.0).family(Family::Mono))
                .color(theme.faint_foreground),
        );
    } else {
        for (idx, line) in state.log_lines.iter().enumerate() {
            body = body.child(
                text(line.clone())
                    .key(format!("log-line-{idx}"))
                    .font(TextStyle::new(12.0, 400.0).family(Family::Mono))
                    .color(theme.muted_foreground),
            );
        }
    }

    col()
        .key("log-drawer")
        .w_full()
        .h(height)
        .child(handle)
        .child(header)
        .child(body)
}
