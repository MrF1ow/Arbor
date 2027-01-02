//! P6 Read screen UI (RFC I11, D21–D23, B41–B44, B67, B106, U2.16–U2.17).
//!
//! Renders a single Rune `Markdown` document (`windowed(true)`, `selectable(true)`,
//! `html_as_text(true)`), replaces paired `⟦cite:S-E⟧` sentinels with non-copied page/slide
//! chips, renders concept chips & digest stats, tracks forward-only reading progress, shows a
//! floating selection toolbar (`Make card`, `Ask about this`), and hosts the Make card dialog.

use rune::{
    col, el, icon, row, text, text_input, Cursor, Cx, El, InlineAlign, InlineBox, Key, KeyEvent,
    ScrollSpec, SelectionChange, TextStyle, Tx,
};
use rune_kit::markdown::{InlineBoxItem, InlineDecorations, Markdown};
use rune_kit::Kit;

use crate::cache::{QueryKey, QueryValue};
use crate::doc::{self, Document, SENTINEL_CLOSE, SENTINEL_OPEN};
use crate::icons;
use crate::route::{ClassTab, Route};
use crate::state::State;
use crate::state_read::{digest_slug_of, resolve_digest_path, ConceptChip};
use crate::theme::{Theme, RADIUS_LG, RADIUS_MD, RADIUS_PILL, RADIUS_SM};

pub const READ_SCROLL_KEY: &str = "read-scroll-pane";

/// Render the Read screen for `Route::Class { root, course, tab: ClassTab::Read { .. }, .. }`.
pub fn view(
    state: &State,
    cx: &mut Cx<State>,
    theme: &Theme,
    root: &str,
    course: &str,
    requested_digest: Option<&str>,
) -> El {
    let digests = state.cached_digests(root, course);
    let active_path: Option<String> = requested_digest
        .map(|req| {
            let resolved = resolve_digest_path(course, req);
            digests
                .iter()
                .find(|d| {
                    let slug = digest_slug_of(&d.path);
                    d.path == resolved
                        || d.path == req
                        || slug == req
                        || format!("digests/{slug}.md") == req
                })
                .map(|d| d.path.clone())
                .unwrap_or(resolved)
        })
        .or_else(|| {
            state
                .read
                .last_opened_digest
                .get(&(root.to_string(), course.to_string()))
                .filter(|p| digests.iter().any(|d| &d.path == *p))
                .cloned()
        })
        .or_else(|| digests.first().map(|d| d.path.clone()));

    let Some(digest_path) = active_path else {
        return empty_digests_view(theme, root, course);
    };

    let digest_info = digests.iter().find(|d| d.path == digest_path);
    let digest_slug = digest_slug_of(&digest_path);
    let source_path = digest_info.and_then(|d| d.source_path.clone());

    // B67: missing or non-UTF-8 digest displays an inline error in place of the text.
    if let Some((err_path, err_msg)) = &state.read.markdown_error {
        if err_path == &digest_path {
            return read_error_view(theme, &digest_path, err_msg);
        }
    }

    let md_key = QueryKey::Markdown {
        root: root.to_string(),
        relative_path: digest_path.clone(),
    };
    let doc_owned: Option<Document> = match state.read.cached_doc.as_ref() {
        Some(cached) if matches!(state.cache.get(&md_key), Some(Ok(QueryValue::Markdown(_)))) => {
            Some(cached.clone())
        }
        _ => match state.cache.get(&md_key) {
            Some(Ok(QueryValue::Markdown(raw))) => Some(doc::parse(raw, source_path.as_deref())),
            _ => None,
        },
    };

    let Some(doc) = doc_owned else {
        return col()
            .key("read-loading")
            .grow(1.0)
            .w_full()
            .h_full()
            .fill(theme.background)
            .center()
            .child(
                text("Loading digest...")
                    .font(TextStyle::new(13.0, 400.0))
                    .color(theme.muted_foreground),
            );
    };

    let title = doc
        .title
        .clone()
        .or_else(|| digest_info.map(|d| d.title.clone()))
        .unwrap_or_else(|| digest_slug.clone());
    let stats_line = state.cached_digest_stats_line(root, course, &digest_path, &digest_slug);
    let concepts = state.cached_concepts_for_digest(root, course, &digest_path, &digest_slug);
    let summary_line = doc::source_summary(source_path.as_deref(), &doc.segments);
    let source_badge = source_path.as_deref().and_then(|p| {
        p.rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    });

    // Build Rune Kit tuned to Arbor's semantic Theme.
    let kit = read_kit(theme);

    let root_link = root.to_string();
    let course_link = course.to_string();
    let link_key = (root.to_string(), course.to_string(), digest_path.clone());
    let chip_source = source_path.clone();
    let chip_theme = *theme;
    let inline_key = (digest_path.clone(), source_path.clone(), theme.dark);

    let markdown_el = Markdown::new(&doc.source)
        .key(format!("read-doc-{digest_path}"))
        .windowed(true)
        .selectable(true)
        .html_as_text(true)
        .block_keys(doc.block_keys())
        .on_inline_text_key(inline_key)
        .on_inline_text(move |_ctx, plain| {
            decorate_page_sentinels(plain, chip_source.as_deref(), &chip_theme)
        })
        .on_link_key(link_key)
        .on_link_tx(move |s: &mut State, href: &str, tx: &mut Tx| {
            s.read_handle_link(&root_link, &course_link, href, tx);
        })
        .build(&kit);

    let digest_for_sel = digest_path.clone();
    let selectable_body = col()
        .key("read-markdown-host")
        .w_full()
        .on_selection_change(
            move |s: &mut State, change: &SelectionChange, _tx: &mut Tx| {
                let text = change
                    .selection()
                    .map(|sel| sel.text.as_str())
                    .unwrap_or("");
                s.read_on_selection_change(&digest_for_sel, text, change.dragging());
            },
        )
        .child(markdown_el);

    let mut article = col()
        .key("read-article")
        .w_full()
        .max_w(720.0)
        .px(40.0)
        .pt(28.0)
        .pb(72.0)
        .gap(12.0);

    // Header breadcrumb / source summary bar.
    if let Some(summary) = summary_line {
        article = article.child(
            row()
                .key("read-source-summary")
                .items_center()
                .gap(6.0)
                .child(icon(&icons::FILE_TEXT, 13.0).color(theme.faint_foreground))
                .child(
                    text(summary)
                        .font(TextStyle::new(12.0, 400.0))
                        .color(theme.muted_foreground),
                ),
        );
    }

    // Lecture H1 title.
    article = article.child(
        text(title)
            .key("read-title")
            .font(TextStyle::new(26.0, 600.0).lh(34.0))
            .color(theme.foreground),
    );

    // Meta line: stats + source filename tag.
    let mut meta_row = row()
        .key("read-meta-row")
        .items_center()
        .gap(10.0)
        .flex_wrap()
        .child(
            text(stats_line)
                .key("read-stats-line")
                .font(TextStyle::new(12.5, 400.0))
                .color(theme.muted_foreground),
        );
    if let Some(badge) = source_badge {
        meta_row = meta_row.child(
            row()
                .key("read-source-badge")
                .px(8.0)
                .py(2.0)
                .radius(RADIUS_SM)
                .fill(theme.muted)
                .border(1.0, theme.border)
                .child(
                    text(badge)
                        .font(TextStyle::new(11.5, 500.0))
                        .color(theme.muted_foreground),
                ),
        );
    }
    article = article.child(meta_row);

    // Concept chips row (U2.17).
    if !concepts.is_empty() {
        article = article.child(concept_chips_row(theme, root, course, &concepts));
    }

    // Subtle divider between header and body.
    article = article
        .child(el().w_full().h(1.0).fill(theme.border).mt(4.0).mb(4.0))
        .child(selectable_body);

    let root_scroll = root.to_string();
    let digest_scroll = digest_path.clone();
    let scroll_pane = col()
        .key(READ_SCROLL_KEY)
        .grow(1.0)
        .w_full()
        .h_full()
        .fill(theme.background)
        .items_center()
        .scroll(ScrollSpec::default())
        .on_scroll_offset_state(move |s: &mut State, pos, tx: &mut Tx| {
            // Apply one-shot reading-position restore when layout bounds are known.
            if let Some(frac) = s.read.pending_restore_fraction.take() {
                let scroll_h = pos.max[1] + pos.viewport[1];
                let target_y = (frac as f32 * scroll_h - pos.viewport[1]).clamp(0.0, pos.max[1]);
                if target_y > 1.0 {
                    tx.scroll_to_instant(READ_SCROLL_KEY, 0.0, target_y);
                    return;
                }
            }
            s.read_on_scroll(
                &root_scroll,
                &digest_scroll,
                pos.offset[1],
                pos.max[1],
                pos.viewport[1],
            );
        })
        .child(article);

    // Stack floating selection toolbar over the scroll pane (D23: rect read via cx.selection_rects()).
    let mut layers = el()
        .key("read-root")
        .grow(1.0)
        .w_full()
        .h_full()
        .child(scroll_pane);

    if let Some(snap) = &state.read.selection {
        let rects = cx.selection_rects();
        let (top, left) = if let Some(first) = rects.first() {
            ((first[1] - 46.0).max(8.0), first[0].max(8.0))
        } else {
            (snap.top, snap.left)
        };
        let is_viewer = state.read_is_viewer(root);
        layers = layers.child(selection_toolbar(theme, root, course, top, left, is_viewer));
    }

    layers
}

/// Replace every `⟦cite:RANGE⟧` sentinel in `plain` with an inline page/slide chip
/// that is excluded from copy and accessibility text (RFC D22).
pub fn decorate_page_sentinels(
    plain: &str,
    source_path: Option<&str>,
    theme: &Theme,
) -> InlineDecorations {
    if !plain.contains(SENTINEL_OPEN) {
        return InlineDecorations::default();
    }
    let mut dec = InlineDecorations::default();
    let mut cursor = 0usize;
    while let Some(rel_start) = plain[cursor..].find(SENTINEL_OPEN) {
        let abs_start = cursor + rel_start;
        let range_start = abs_start + SENTINEL_OPEN.len();
        let Some(rel_end) = plain[range_start..].find(SENTINEL_CLOSE) else {
            break;
        };
        let abs_end = range_start + rel_end + SENTINEL_CLOSE.len();
        let page_range = &plain[range_start..range_start + rel_end];
        let label = doc::chip_label(page_range, source_path);
        let chip_w = (label.chars().count() as f32 * 6.6 + 18.0).max(52.0);
        let slot = InlineBox::new(chip_w, 20.0).align(InlineAlign::TextCenter);
        let chip = row()
            .key(format!("page-chip-{page_range}-{abs_start}"))
            .h(20.0)
            .px(8.0)
            .items_center()
            .justify_center()
            .radius(RADIUS_PILL)
            .fill(theme.muted)
            .border(1.0, theme.border)
            .child(
                text(label)
                    .font(TextStyle::new(11.0, 500.0))
                    .color(theme.muted_foreground),
            );
        dec = dec.with_inline_box(
            InlineBoxItem::replace(abs_start..abs_end, slot, chip)
                .copy_replaced(false)
                .a11y_exclude_replaced(true),
        );
        cursor = abs_end;
    }
    dec
}

fn read_kit(theme: &Theme) -> Kit {
    let mut kit = Kit::neutral(theme.dark);
    kit.c.page = theme.background;
    kit.c.bg_base = theme.card;
    kit.c.layer_01 = theme.card;
    kit.c.layer_02 = theme.muted;
    kit.c.text_strong = theme.foreground;
    kit.c.text_base = theme.foreground;
    kit.c.text_weak = theme.muted_foreground;
    kit.c.text_muted = theme.muted_foreground;
    kit.c.text_faint = theme.faint_foreground;
    kit.c.text_accent = theme.primary;
    kit.c.bg_accent = theme.primary;
    kit
}

fn concept_chips_row(theme: &Theme, root: &str, course: &str, concepts: &[ConceptChip]) -> El {
    let mut wrap_row = row().key("read-concept-chips").gap(6.0).flex_wrap();
    for chip in concepts {
        let root_c = root.to_string();
        let course_c = course.to_string();
        let concept_id = chip.id.clone();
        let bg = if chip.is_figure {
            theme.accent
        } else {
            theme.muted
        };
        let fg = if chip.is_figure {
            theme.accent_foreground
        } else {
            theme.foreground
        };
        wrap_row = wrap_row.child(
            row()
                .key(format!("read-concept-chip-{}", chip.id))
                .px(9.0)
                .py(3.0)
                .radius(RADIUS_PILL)
                .fill(bg)
                .hover(theme.selected)
                .border(1.0, theme.border)
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut State| {
                    s.navigate(Route::Class {
                        root: root_c.clone(),
                        course: course_c.clone(),
                        tab: ClassTab::Map {
                            concept: Some(concept_id.clone()),
                        },
                        tick: Vec::new(),
                    });
                })
                .child(
                    text(chip.label.clone())
                        .font(TextStyle::new(11.5, 500.0))
                        .color(fg),
                ),
        );
    }
    wrap_row
}

fn selection_toolbar(
    theme: &Theme,
    root: &str,
    course: &str,
    top: f32,
    left: f32,
    is_viewer: bool,
) -> El {
    let root_card = root.to_string();
    let root_ask = root.to_string();
    let course_ask = course.to_string();

    let mut make_card_btn = row()
        .key("read-selection-make-card")
        .h(30.0)
        .px(10.0)
        .gap(6.0)
        .items_center()
        .radius(RADIUS_SM);
    if is_viewer {
        make_card_btn = make_card_btn.opacity(0.45).child(
            text("Make card")
                .font(TextStyle::new(12.5, 500.0))
                .color(theme.muted_foreground),
        );
    } else {
        make_card_btn = make_card_btn
            .hover(theme.muted)
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut State| s.read_open_make_card(&root_card))
            .child(icon(&icons::LAYERS, 13.0).color(theme.foreground))
            .child(
                text("Make card")
                    .font(TextStyle::new(12.5, 500.0))
                    .color(theme.foreground),
            );
    }

    let ask_btn = row()
        .key("read-selection-ask")
        .h(30.0)
        .px(10.0)
        .gap(6.0)
        .items_center()
        .radius(RADIUS_SM)
        .hover(theme.muted)
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut State| s.read_ask_about_selection(&root_ask, &course_ask))
        .child(icon(&icons::MESSAGE_SQUARE, 13.0).color(theme.primary))
        .child(
            text("Ask about this")
                .font(TextStyle::new(12.5, 500.0))
                .color(theme.foreground),
        );

    el().key("read-selection-toolbar-layer")
        .absolute(left, top)
        .child(
            row()
                .key("read-selection-toolbar")
                .padding(4.0)
                .gap(4.0)
                .items_center()
                .radius(RADIUS_MD)
                .fill(theme.popover)
                .border(1.0, theme.border)
                .child(make_card_btn)
                .child(el().w(1.0).h(16.0).fill(theme.border))
                .child(ask_btn),
        )
}

/// Modal overlay for the Make card dialog (U2.17, U3.6.7).
pub fn make_card_overlay(state: &State, theme: &Theme) -> El {
    let (root, course) = match &state.route {
        Route::Class { root, course, .. } => (root.clone(), course.clone()),
        _ => (String::new(), String::new()),
    };
    let dlg = &state.read.make_card;
    let mut citation_parts = Vec::new();
    if !dlg.digest.is_empty() {
        let name = dlg.digest.rsplit('/').next().unwrap_or(&dlg.digest);
        citation_parts.push(name.to_string());
    }
    if let Some(h) = &dlg.heading {
        citation_parts.push(h.clone());
    }
    if let Some(p) = &dlg.page {
        citation_parts.push(format!("p. {p}"));
    }
    let citation = citation_parts.join(" \u{00B7} ");
    let can_save =
        !dlg.busy && !dlg.front.text.trim().is_empty() && !dlg.back.text.trim().is_empty();

    let root_save = root.clone();
    let course_save = course.clone();

    let front_input = text_input(&dlg.front, TextStyle::new(13.0, 400.0))
        .key("make-card-front-input")
        .autofocus()
        .grow(1.0)
        .color(theme.foreground)
        .placeholder("Question or prompt", theme.faint_foreground)
        .on_edit(|s: &mut State| &mut s.read.make_card.front)
        .chain_on_key_preview(|s: &mut State, ev: &KeyEvent, _| {
            if ev.key == Key::Escape {
                s.read_close_make_card();
                true
            } else {
                false
            }
        });

    let back_input = text_input(&dlg.back, TextStyle::new(13.0, 400.0))
        .key("make-card-back-input")
        .grow(1.0)
        .color(theme.foreground)
        .placeholder("Answer", theme.faint_foreground)
        .on_edit(|s: &mut State| &mut s.read.make_card.back)
        .chain_on_key_preview(|s: &mut State, ev: &KeyEvent, _| {
            if ev.key == Key::Escape {
                s.read_close_make_card();
                true
            } else {
                false
            }
        });

    let mut card_box = col()
        .key("make-card-dialog")
        .w(480.0)
        .padding(20.0)
        .gap(12.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(
            row()
                .items_center()
                .justify_between()
                .child(
                    text("Make a card")
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.foreground),
                )
                .child(
                    row()
                        .key("make-card-close")
                        .w(28.0)
                        .h(28.0)
                        .center()
                        .radius(RADIUS_SM)
                        .hover(theme.muted)
                        .cursor(Cursor::Pointer)
                        .on_press(|s: &mut State| s.read_close_make_card())
                        .child(icon(&icons::CLOSE, 15.0).color(theme.muted_foreground)),
                ),
        );

    if !citation.is_empty() {
        card_box = card_box.child(
            text(citation)
                .key("make-card-citation")
                .font(TextStyle::new(12.0, 400.0))
                .color(theme.muted_foreground),
        );
    }

    card_box = card_box
        .child(
            col()
                .w_full()
                .gap(4.0)
                .child(
                    text("Front")
                        .font(TextStyle::new(12.5, 500.0))
                        .color(theme.foreground),
                )
                .child(
                    row()
                        .w_full()
                        .min_h(64.0)
                        .padding(10.0)
                        .radius(RADIUS_MD)
                        .fill(theme.background)
                        .border(1.0, theme.border)
                        .child(front_input),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(4.0)
                .child(
                    text("Back")
                        .font(TextStyle::new(12.5, 500.0))
                        .color(theme.foreground),
                )
                .child(
                    row()
                        .w_full()
                        .min_h(64.0)
                        .padding(10.0)
                        .radius(RADIUS_MD)
                        .fill(theme.background)
                        .border(1.0, theme.border)
                        .child(back_input),
                ),
        );

    if let Some(err) = &dlg.error {
        card_box = card_box.child(
            text(err.clone())
                .key("make-card-error")
                .font(TextStyle::new(12.5, 500.0))
                .color(theme.destructive),
        );
    }

    let mut save_btn = row()
        .key("make-card-save")
        .h(34.0)
        .px(16.0)
        .items_center()
        .radius(RADIUS_MD)
        .fill(theme.primary);
    if can_save {
        save_btn = save_btn
            .hover(theme.primary_hover)
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut State| s.read_save_make_card(&root_save, &course_save));
    } else {
        save_btn = save_btn.opacity(0.45);
    }
    save_btn = save_btn.child(
        text(if dlg.busy { "Saving..." } else { "Save card" })
            .font(TextStyle::new(13.0, 600.0))
            .color(theme.primary_foreground),
    );

    card_box = card_box.child(
        row()
            .justify_end()
            .gap(8.0)
            .pt(4.0)
            .child(
                row()
                    .key("make-card-cancel")
                    .h(34.0)
                    .px(14.0)
                    .items_center()
                    .radius(RADIUS_MD)
                    .border(1.0, theme.border)
                    .hover(theme.muted)
                    .cursor(Cursor::Pointer)
                    .on_press(|s: &mut State| s.read_close_make_card())
                    .child(
                        text("Cancel")
                            .font(TextStyle::new(13.0, 500.0))
                            .color(theme.foreground),
                    ),
            )
            .child(save_btn),
    );

    el().key("make-card-backdrop")
        .w_full()
        .h_full()
        .fill(theme.background.alpha(0.55))
        .center()
        .on_press(|s: &mut State| s.read_close_make_card())
        .child(card_box)
}

/// Empty state when a class has no digests yet (U2.16).
fn empty_digests_view(theme: &Theme, root: &str, course: &str) -> El {
    let root_c = root.to_string();
    let course_c = course.to_string();
    col()
        .key("read-empty-digests")
        .grow(1.0)
        .w_full()
        .h_full()
        .fill(theme.background)
        .center()
        .padding(32.0)
        .child(
            col()
                .max_w(380.0)
                .items_center()
                .gap(10.0)
                .child(icon(&icons::BOOK_OPEN, 28.0).color(theme.muted_foreground))
                .child(
                    text("No digests yet")
                        .font(TextStyle::new(18.0, 600.0))
                        .color(theme.foreground),
                )
                .child(
                    text(format!(
                        "Add lecture slides or readings to {course} to generate study digests."
                    ))
                    .font(TextStyle::new(13.0, 400.0))
                    .color(theme.muted_foreground),
                )
                .child(
                    row()
                        .key("read-empty-add-files")
                        .mt(6.0)
                        .h(34.0)
                        .px(16.0)
                        .gap(6.0)
                        .items_center()
                        .radius(RADIUS_MD)
                        .fill(theme.primary)
                        .hover(theme.primary_hover)
                        .cursor(Cursor::Pointer)
                        .on_press(move |s: &mut State| {
                            s.navigate(Route::Class {
                                root: root_c.clone(),
                                course: course_c.clone(),
                                tab: ClassTab::Overview,
                                tick: Vec::new(),
                            });
                        })
                        .child(icon(&icons::PLUS, 14.0).color(theme.primary_foreground))
                        .child(
                            text("Add files")
                                .font(TextStyle::new(13.0, 600.0))
                                .color(theme.primary_foreground),
                        ),
                ),
        )
}

/// Inline error state when a digest file is missing or not valid UTF-8 (RFC B67).
fn read_error_view(theme: &Theme, digest_path: &str, message: &str) -> El {
    col()
        .key("read-error-view")
        .grow(1.0)
        .w_full()
        .h_full()
        .fill(theme.background)
        .center()
        .padding(32.0)
        .child(
            col()
                .max_w(440.0)
                .padding(20.0)
                .gap(10.0)
                .radius(RADIUS_LG)
                .fill(theme.card)
                .border(1.0, theme.border)
                .child(
                    row()
                        .gap(8.0)
                        .items_center()
                        .child(icon(&icons::ALERT_CIRCLE, 18.0).color(theme.destructive))
                        .child(
                            text("This digest can't be opened")
                                .font(TextStyle::new(15.0, 600.0))
                                .color(theme.foreground),
                        ),
                )
                .child(
                    text(format!("This digest can't be opened: {message}"))
                        .key("read-error-message")
                        .font(TextStyle::new(13.0, 400.0))
                        .color(theme.muted_foreground),
                )
                .child(
                    text(digest_path.to_string())
                        .font(TextStyle::new(11.5, 400.0))
                        .color(theme.faint_foreground),
                ),
        )
}
