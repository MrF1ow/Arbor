//! 52 px top bar (UI inventory U2.1):
//! sidebar toggle, Arbor mark + "Arbor" heading, search button with `⌘K` hint, status pill, and
//! Settings button. The v0.6.3 update pill is intentionally omitted (D21).

use std::sync::OnceLock;

use rune::{col, el, icon, row, text, Color, Cursor, Cx, El, Family, Pixels, TextStyle};

use crate::icons;
use crate::route::{Route, SettingsPage};
use crate::state::State;
use crate::theme::{Theme, ARBOR_MARK_DARK, ARBOR_MARK_LIGHT, HEADER_HEIGHT, RADIUS_MD, RADIUS_SM};
use crate::ui::status_pill;

pub fn decoded_mark(dark: bool) -> Option<&'static Pixels> {
    static LIGHT: OnceLock<Option<Pixels>> = OnceLock::new();
    static DARK: OnceLock<Option<Pixels>> = OnceLock::new();
    let cell = if dark { &DARK } else { &LIGHT };
    let bytes = if dark {
        ARBOR_MARK_DARK
    } else {
        ARBOR_MARK_LIGHT
    };
    cell.get_or_init(|| {
        let (w, h, rgba) = rune::image::decode_embedded_raster_rgba(bytes, 512, 512 * 512)?;
        Some(Pixels::from_rgba(w, h, rgba))
    })
    .as_ref()
}

pub fn view(state: &State, cx: &mut Cx<State>, theme: &Theme) -> El {
    let on_settings = matches!(state.route, Route::Settings(_));

    let sidebar_btn = row()
        .key("top-bar-sidebar-toggle")
        .size(32.0, 32.0)
        .radius(RADIUS_SM)
        .center()
        .cursor(Cursor::Pointer)
        .hover(theme.muted)
        .on_press(|s: &mut State| s.toggle_sidebar())
        .child(icon(&icons::PANEL_LEFT, 16.0).color(theme.muted_foreground));

    let mark_el = if let Some(pixels) = decoded_mark(theme.dark) {
        el().size(22.0, 22.0).pixels(pixels)
    } else {
        row()
            .size(22.0, 22.0)
            .radius(5.0)
            .fill(theme.primary)
            .center()
            .child(
                text("A")
                    .font(TextStyle::new(12.0, 600.0))
                    .color(theme.primary_foreground),
            )
    };

    let brand = row()
        .key("top-bar-brand")
        .gap(8.0)
        .items_center()
        .cursor(Cursor::Pointer)
        .on_press(|s: &mut State| s.navigate(Route::Today))
        .child(mark_el)
        .child(
            text("Arbor")
                .font(TextStyle::new(16.0, 600.0).family(Family::Sans))
                .color(theme.foreground),
        );

    let search_placeholder = if state.window_size.0 < 920.0 {
        "Search classes…"
    } else {
        "Search notes, concepts, and cards in every class"
    };

    let kbd_label = if cfg!(target_os = "macos") {
        "⌘K"
    } else {
        "Ctrl+K"
    };

    let search_btn = row()
        .key("top-bar-search-button")
        .h(32.0)
        .grow(1.0)
        .max_w(420.0)
        .px(10.0)
        .gap(8.0)
        .items_center()
        .radius(RADIUS_MD)
        .fill(theme.muted)
        .border(1.0, theme.border)
        .cursor(Cursor::Pointer)
        .hover(theme.card)
        .on_press(|s: &mut State| s.open_search())
        .child(icon(&icons::SEARCH, 14.0).color(theme.muted_foreground))
        .child(
            text(search_placeholder)
                .font(TextStyle::new(13.0, 400.0))
                .color(theme.muted_foreground)
                .grow(1.0)
                .truncate(),
        )
        .child(
            row()
                .px(5.0)
                .py(2.0)
                .radius(4.0)
                .fill(theme.card)
                .border(1.0, theme.border)
                .child(
                    text(kbd_label)
                        .font(TextStyle::new(11.0, 500.0).family(Family::Mono))
                        .color(theme.muted_foreground),
                ),
        );

    let settings_btn = row()
        .key("top-bar-settings-button")
        .size(32.0, 32.0)
        .radius(RADIUS_SM)
        .center()
        .cursor(Cursor::Pointer)
        .fill(if on_settings {
            theme.accent
        } else {
            Color::TRANSPARENT
        })
        .hover(if on_settings {
            theme.accent
        } else {
            theme.muted
        })
        .on_press(|s: &mut State| s.navigate(Route::Settings(SettingsPage::General)))
        .child(icon(&icons::SETTINGS, 16.0).color(if on_settings {
            theme.accent_foreground
        } else {
            theme.muted_foreground
        }));

    let pill = status_pill::pill_button(state, cx, theme);

    col()
        .key("top-bar")
        .w_full()
        .h(HEADER_HEIGHT)
        .fill(theme.background)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .child(
            row()
                .w_full()
                .h_full()
                .px(12.0)
                .gap(10.0)
                .items_center()
                .child(sidebar_btn)
                .child(brand)
                .child(row().grow(1.0).justify_center().child(search_btn))
                .child(pill)
                .child(settings_btn),
        )
}
