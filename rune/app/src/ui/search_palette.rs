//! `⌘K` Search palette modal (UI inventory U2.26, U3.6.6).
//!
//! - Debounces 250 ms after typing, queries `search_knowledge` (limit 20) across every configured
//!   library (active first).
//! - Groups results under Digests, Cards, Concepts, and Overview, with count summary.
//! - `↑`/`↓` moves selection, `Enter` opens the selected hit, `Esc` closes.

use rune::{
    col, icon, row, text, text_input, Color, Cursor, Cx, El, Family, KeyEvent, ScrollSpec,
    TextStyle,
};

use crate::icons;
use crate::keymap::{resolve_search_key, SearchKey};
use crate::state::{SearchGroupKind, State};
use crate::theme::{Theme, RADIUS_LG, RADIUS_SM};

pub fn overlay(state: &State, _cx: &mut Cx<State>, theme: &Theme) -> El {
    let ordered = state.search.ordered_hits();
    let total_hits = ordered.len();
    let class_count = state.search.distinct_class_count();

    let input = text_input(&state.search.input, TextStyle::new(14.0, 400.0))
        .key("search-palette-input")
        .autofocus()
        .grow(1.0)
        .color(theme.foreground)
        .placeholder(
            "Search notes, concepts, and cards in every class…",
            theme.faint_foreground,
        )
        .on_edit(|s: &mut State| &mut s.search.input)
        .on_submit(|s: &mut State, _| s.activate_selected_search_hit())
        .chain_on_key_preview(|s: &mut State, ev: &KeyEvent, tx| {
            if let Some(key) = resolve_search_key(ev) {
                s.handle_search_key(key);
                if matches!(key, SearchKey::Up | SearchKey::Down) && !s.search.hits.is_empty() {
                    tx.scroll_into_view_in(
                        "search-palette-results",
                        format!("search-hit-{}", s.search.selected),
                    );
                }
                true
            } else {
                false
            }
        });

    let header = row()
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(10.0)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .child(icon(&icons::SEARCH, 16.0).color(theme.muted_foreground))
        .child(input)
        .child(
            row()
                .key("search-palette-close")
                .px(6.0)
                .py(3.0)
                .radius(4.0)
                .fill(theme.muted)
                .border(1.0, theme.border)
                .cursor(Cursor::Pointer)
                .on_press(|s: &mut State| s.close_search())
                .child(
                    text("Esc")
                        .font(TextStyle::new(11.0, 500.0).family(Family::Mono))
                        .color(theme.muted_foreground),
                ),
        );

    let mut results = col()
        .key("search-palette-results")
        .w_full()
        .max_h(360.0)
        .padding(8.0)
        .gap(4.0)
        .scroll(ScrollSpec::default());

    if let Some(err) = state.search.error.as_ref() {
        results = results.child(
            row()
                .key("search-palette-error")
                .w_full()
                .px(10.0)
                .py(8.0)
                .radius(RADIUS_SM)
                .fill(theme.destructive_surface)
                .child(
                    text(err.clone())
                        .font(TextStyle::new(12.0, 500.0))
                        .color(theme.destructive),
                ),
        );
    }

    if state.search.input.text.trim().is_empty() {
        let prompt = if state.configured_roots().is_empty() {
            "Add a library first to search across your classes."
        } else {
            "Type to search digests, cards, concepts, and class overviews."
        };
        results = results.child(
            row().padding(16.0).justify_center().child(
                text(prompt)
                    .font(TextStyle::new(13.0, 400.0))
                    .color(theme.muted_foreground),
            ),
        );
    } else if state.search.loading {
        results = results.child(
            row().padding(16.0).justify_center().child(
                text("Searching…")
                    .font(TextStyle::new(13.0, 400.0))
                    .color(theme.muted_foreground),
            ),
        );
    } else if ordered.is_empty() && state.search.error.is_none() {
        let empty_msg = if state.search.debounced_query.contains(char::is_whitespace) {
            format!(
                "No results for \"{}\" — try fewer words.",
                state.search.debounced_query
            )
        } else {
            format!("No results for \"{}\"", state.search.debounced_query)
        };
        results = results.child(
            row().padding(16.0).justify_center().child(
                text(empty_msg)
                    .font(TextStyle::new(13.0, 400.0))
                    .color(theme.muted_foreground),
            ),
        );
    } else if !ordered.is_empty() {
        let mut current_group: Option<SearchGroupKind> = None;
        for (idx, (group, item)) in ordered.iter().enumerate() {
            if current_group != Some(*group) {
                current_group = Some(*group);
                results = results.child(
                    row().px(8.0).py(6.0).child(
                        text(group.heading())
                            .font(TextStyle::new(11.0, 600.0))
                            .color(theme.faint_foreground),
                    ),
                );
            }
            let selected = idx == state.search.selected;
            let hit = &item.hit;
            let kind_icon = match group {
                SearchGroupKind::Digests => &icons::FILE_TEXT,
                SearchGroupKind::Cards => &icons::LAYERS,
                SearchGroupKind::Concepts => &icons::SPARKLES,
                SearchGroupKind::Overview => &icons::BOOK_OPEN,
            };
            results = results.child(
                row()
                    .key(format!("search-hit-{idx}"))
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .gap(10.0)
                    .items_center()
                    .radius(RADIUS_SM)
                    .cursor(Cursor::Pointer)
                    .fill(if selected {
                        theme.selected
                    } else {
                        Color::TRANSPARENT
                    })
                    .hover(theme.muted)
                    .on_press(move |s: &mut State| s.activate_search_hit_at(idx))
                    .child(icon(kind_icon, 15.0).color(if selected {
                        theme.primary
                    } else {
                        theme.muted_foreground
                    }))
                    .child(
                        col()
                            .grow(1.0)
                            .gap(2.0)
                            .child(
                                row()
                                    .gap(8.0)
                                    .items_center()
                                    .child(
                                        text(hit.title.clone())
                                            .font(TextStyle::new(13.0, 600.0))
                                            .color(theme.foreground)
                                            .grow(1.0)
                                            .truncate(),
                                    )
                                    .child(
                                        text(hit.course.clone())
                                            .font(TextStyle::new(11.0, 500.0))
                                            .color(theme.muted_foreground),
                                    ),
                            )
                            .child(
                                text(hit.snippet.clone())
                                    .font(TextStyle::new(12.0, 400.0))
                                    .color(theme.muted_foreground)
                                    .truncate(),
                            ),
                    ),
            );
        }
    }

    let footer_text = if total_hits > 0 {
        format!(
            "{total_hits} {} in {class_count} {}",
            if total_hits == 1 { "result" } else { "results" },
            if class_count == 1 { "class" } else { "classes" }
        )
    } else {
        "↑↓ Navigate · Enter Open · Esc Close".to_string()
    };

    let footer = row()
        .w_full()
        .px(14.0)
        .py(8.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(
            text(footer_text)
                .font(TextStyle::new(11.0, 500.0))
                .color(theme.faint_foreground),
        );

    let dialog = col()
        .key("search-palette-dialog")
        .w(580.0)
        .max_w((state.window_size.0 - 32.0).max(280.0))
        .radius(RADIUS_LG)
        .fill(theme.popover)
        .border(1.0, theme.border)
        .on_press(|_: &mut State| {})
        .child(header)
        .child(results)
        .child(footer);

    col()
        .key("search-palette-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(theme.backdrop)
        .pt(72.0)
        .px(16.0)
        .items_center()
        .on_press(|s: &mut State| s.close_search())
        .child(dialog)
}
