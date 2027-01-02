//! Buttons, chips and the dialog frame the P7 screens share.

use rune::{col, icon, row, text, Cursor, El, TextStyle, Tx};

use crate::icons;
use crate::state::State;
use crate::theme::{Theme, RADIUS_LG, RADIUS_MD, RADIUS_PILL, RADIUS_SM};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Primary,
    Outline,
    Ghost,
    Danger,
}

pub fn label(content: impl Into<String>, size: f32, weight: f32, color: rune::Color) -> El {
    text(content.into())
        .font(TextStyle::new(size, weight))
        .color(color)
}

pub fn button(
    theme: &Theme,
    key: impl Into<String>,
    caption: &str,
    tone: Tone,
    enabled: bool,
    press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let (fill, hover, ink) = match tone {
        Tone::Primary => (theme.primary, theme.primary_hover, theme.primary_foreground),
        Tone::Outline => (theme.background, theme.muted, theme.foreground),
        Tone::Ghost => (theme.background.alpha(0.0), theme.muted, theme.foreground),
        Tone::Danger => (
            theme.destructive,
            theme.destructive_hover,
            theme.primary_foreground,
        ),
    };
    let mut el = row()
        .key(key.into())
        .h(30.0)
        .px(12.0)
        .items_center()
        .radius(RADIUS_MD)
        .fill(fill)
        .child(label(caption, 13.0, 500.0, ink));
    if tone == Tone::Outline {
        el = el.border(1.0, theme.border);
    }
    if enabled {
        el.hover(hover).cursor(Cursor::Pointer).on_press(press)
    } else {
        el.opacity(0.5)
    }
}

pub fn chip(
    theme: &Theme,
    key: impl Into<String>,
    caption: String,
    on: bool,
    press: impl Fn(&mut State) + 'static,
) -> El {
    let (fill, ink) = if on {
        (theme.accent, theme.accent_foreground)
    } else {
        (theme.card, theme.muted_foreground)
    };
    row()
        .key(key.into())
        .h(25.0)
        .px(10.0)
        .items_center()
        .radius(RADIUS_PILL)
        .fill(fill)
        .border(1.0, theme.border)
        .cursor(Cursor::Pointer)
        .on_press(press)
        .child(label(caption, 12.0, 400.0, ink))
}

pub fn tag(caption: impl Into<String>, fill: rune::Color, ink: rune::Color) -> El {
    row()
        .px(6.0)
        .py(2.0)
        .radius(RADIUS_SM)
        .fill(fill)
        .child(label(caption, 11.0, 500.0, ink))
}

pub fn checkbox(
    theme: &Theme,
    key: impl Into<String>,
    checked: bool,
    press: impl Fn(&mut State) + 'static,
) -> El {
    let (line, fill) = if checked {
        (theme.primary, theme.primary)
    } else {
        (theme.input, theme.background)
    };
    let el = row()
        .key(key.into())
        .size(16.0, 16.0)
        .center()
        .radius(4.0)
        .border(1.0, line)
        .fill(fill)
        .cursor(Cursor::Pointer)
        .on_press(press);
    if checked {
        el.child(icon(&icons::CHECK, 11.0).color(theme.primary_foreground))
    } else {
        el
    }
}

pub fn card(theme: &Theme, key: &str) -> El {
    col()
        .key(key.to_string())
        .padding(16.0)
        .gap(10.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
}

/// A modal over the whole window. `outside` runs on a press beside the dialog.
pub fn dialog(
    theme: &Theme,
    key: &str,
    width: f32,
    title: &str,
    body: El,
    footer: El,
    outside: impl Fn(&mut State) + 'static,
) -> El {
    let panel = col()
        .key(key.to_string())
        .w(width)
        .padding(20.0)
        .gap(14.0)
        .radius(RADIUS_LG)
        .fill(theme.popover)
        .border(1.0, theme.border)
        .on_press(|_: &mut State| {})
        .child(label(title, 16.0, 600.0, theme.foreground))
        .child(body)
        .child(footer);
    col()
        .key(format!("{key}-backdrop"))
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(theme.backdrop)
        .center()
        .on_press(outside)
        .child(panel)
}

pub fn footer() -> El {
    row().w_full().gap(8.0).items_center().justify_end()
}
