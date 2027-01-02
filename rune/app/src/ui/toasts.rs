//! Bottom-right toast stack (UI inventory U2.6).

use rune::{col, icon, row, text, Cursor, El, TextStyle};

use crate::icons;
use crate::state::{State, Toast, ToastVariant};
use crate::theme::{Theme, RADIUS_MD, RADIUS_SM};

pub fn overlay(state: &State, theme: &Theme) -> El {
    let mut stack = col().key("toast-stack").gap(8.0).w(340.0);

    for toast in &state.toasts {
        stack = stack.child(toast_card(toast, theme));
    }

    let left = (state.window_size.0 - 356.0).max(16.0);
    let top = (state.window_size.1 - (state.toasts.len() as f32 * 56.0) - 24.0).max(60.0);

    stack.absolute(left, top)
}

fn toast_card(toast: &Toast, theme: &Theme) -> El {
    let (bg, border, accent) = match toast.variant {
        ToastVariant::Info => (theme.popover, theme.border, theme.primary),
        ToastVariant::Warning => (
            theme.warning_surface,
            theme.warning_foreground,
            theme.warning_foreground,
        ),
        ToastVariant::Error => (
            theme.destructive_surface,
            theme.destructive,
            theme.destructive,
        ),
    };

    let id = toast.id;
    let mut card = row()
        .key(format!("toast-{id}"))
        .w_full()
        .px(12.0)
        .py(10.0)
        .gap(10.0)
        .items_center()
        .radius(RADIUS_MD)
        .fill(bg)
        .border(1.0, border)
        .child(
            text(toast.message.clone())
                .font(TextStyle::new(13.0, 500.0))
                .color(theme.foreground)
                .grow(1.0),
        );

    if let Some(action) = toast.action.as_ref() {
        let label = action.label();
        card = card.child(
            row()
                .key(format!("toast-action-{id}"))
                .h(26.0)
                .px(8.0)
                .items_center()
                .radius(RADIUS_SM)
                .fill(theme.card)
                .border(1.0, theme.border)
                .cursor(Cursor::Pointer)
                .hover(theme.muted)
                .on_press(move |s: &mut State| s.trigger_toast_action(id))
                .child(text(label).font(TextStyle::new(12.0, 600.0)).color(accent)),
        );
    }

    card.child(
        row()
            .key(format!("toast-dismiss-{id}"))
            .size(22.0, 22.0)
            .radius(RADIUS_SM)
            .center()
            .cursor(Cursor::Pointer)
            .hover(theme.muted)
            .on_press(move |s: &mut State| s.dismiss_toast(id))
            .child(icon(&icons::CLOSE, 13.0).color(theme.muted_foreground)),
    )
}
