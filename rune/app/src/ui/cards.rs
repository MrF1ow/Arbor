//! Cards screen (U2.19, U3.2, U5.7, D15).
//!
//! Due today / Full deck tabs, progress bar + counter, Restart confirmation, artifact toolbar
//! (stale banner, unsaved badge, Refresh, Build full deck, Export to Anki, model label),
//! flip card with source chip, unverified badge and tags, Again / Wrong / Mastered grading,
//! Previous / Show front / Next / Shuffle controls, and empty-due Next-class flow.

use rune::{col, row, Cursor, El, ScrollSpec, Tx};

use crate::state::State;
use crate::state_jobs::FullRunKind;
use crate::state_study::RestartTarget;
use crate::study::{DeckMode, FlashcardGrade};
use crate::theme::{Theme, RADIUS_LG, RADIUS_MD};
use crate::today_model::course_display_name;
use crate::ui::study_common::{
    kbd, progress_bar, source_chip, study_empty_view, study_toolbar, unverified_badge,
};
use crate::ui::widgets::{button, label, Tone};

pub fn view(state: &State, theme: &Theme, root: &str, course: &str) -> El {
    let deck = state.cached_flashcard_deck(root, course);
    let active = state
        .study
        .cards_active
        .as_ref()
        .filter(|a| a.root == root && a.course == course);
    let has_cards = deck.as_ref().is_some_and(|d| !d.cards.is_empty());

    let mut page = col()
        .key("cards-screen")
        .w_full()
        .max_w(760.0)
        .px(24.0)
        .py(20.0)
        .gap(16.0);

    // 1. Header row: Due today / Full deck tabs, progress bar, position, Restart
    if let Some(active) = active.filter(|_| has_cards) {
        let total = active.review.cards.len();
        let pos = if total == 0 {
            0
        } else {
            active.review.index + 1
        };
        let due_count = active.due_ids.len();
        let full_count = active.deck_count;

        let due_tab = mode_tab(
            theme,
            "cards-tab-due",
            format!("Due today · {due_count}"),
            active.mode == DeckMode::Due,
            |s| s.cards_switch_mode(DeckMode::Due),
        );
        let full_tab = mode_tab(
            theme,
            "cards-tab-full",
            format!("Full deck · {full_count}"),
            active.mode == DeckMode::Full,
            |s| s.cards_switch_mode(DeckMode::Full),
        );

        let (r_res, c_res) = (root.to_string(), course.to_string());
        let restart = button(
            theme,
            "cards-restart",
            "Restart",
            Tone::Ghost,
            true,
            move |s, _| {
                s.open_restart_confirm(RestartTarget::Cards {
                    root: r_res.clone(),
                    course: c_res.clone(),
                });
            },
        );

        let header = row()
            .key("cards-header-row")
            .w_full()
            .gap(16.0)
            .items_center()
            .child(
                row()
                    .gap(12.0)
                    .items_center()
                    .child(due_tab)
                    .child(full_tab),
            )
            .child(row().grow(1.0))
            .child(progress_bar(theme, pos, total, 120.0))
            .child(
                label(
                    format!("{pos} / {total}"),
                    12.5,
                    500.0,
                    theme.muted_foreground,
                )
                .key("cards-position"),
            )
            .child(restart);
        page = page.child(header);
    }

    // 2. Artifact toolbar (stale banner, unsaved badge, Refresh, Build full, Export to Anki, model)
    page = page.child(study_toolbar(
        state,
        theme,
        root,
        course,
        FullRunKind::Deck,
        true,
        has_cards,
        None,
    ));

    // 3. Body
    if !has_cards {
        page = page.child(study_empty_view(
            state,
            theme,
            root,
            course,
            FullRunKind::Deck,
        ));
    } else if let Some(active) = active {
        if let Some(card) = active.review.current() {
            let digests = state.cached_digests(root, course);
            let failures = state.cached_citation_failures(root, course, "study/flashcards.json");
            let flipped = active.review.flipped;

            let mut card_box = col()
                .key("flashcard-surface")
                .w_full()
                .min_h(280.0)
                .padding(28.0)
                .gap(16.0)
                .radius(RADIUS_LG)
                .fill(theme.card)
                .border(1.0, theme.border)
                .cursor(Cursor::Pointer)
                .on_press(|s: &mut State, _: &mut Tx| {
                    s.cards_flip();
                })
                .child(label("QUESTION", 11.0, 600.0, theme.muted_foreground))
                .child(label(&card.front, 18.0, 500.0, theme.card_foreground));

            if flipped {
                card_box = card_box
                    .child(row().w_full().h(1.0).fill(theme.border))
                    .child(label("ANSWER", 11.0, 600.0, theme.muted_foreground))
                    .child(label(&card.back, 15.0, 400.0, theme.card_foreground));
            }

            // Spacer pushes footer to the bottom of the card
            card_box = card_box.child(col().grow(1.0));

            let mut card_footer = row().w_full().gap(8.0).items_center().flex_wrap();
            if let Some(source) = &card.source {
                card_footer = card_footer.child(source_chip(theme, root, course, source, &digests));
            }
            if let Some(reason) = failures.get(&card.id) {
                card_footer = card_footer.child(unverified_badge(theme, reason));
            }
            if !card.tags.is_empty() {
                card_footer = card_footer.child(label(
                    card.tags.join(" · "),
                    12.0,
                    400.0,
                    theme.muted_foreground,
                ));
            }
            card_footer = card_footer.child(row().grow(1.0));
            if !flipped {
                card_footer = card_footer.child(
                    row()
                        .gap(6.0)
                        .items_center()
                        .child(label(
                            "Click or press Space to flip",
                            12.0,
                            400.0,
                            theme.muted_foreground,
                        ))
                        .child(kbd(theme, "Space")),
                );
            }
            card_box = card_box.child(card_footer);
            page = page.child(card_box);

            // Action bar: Flip when unflipped, Again / Wrong / Mastered when flipped
            let action_bar = if !flipped {
                row().w_full().child(
                    row()
                        .key("cards-flip")
                        .grow(1.0)
                        .h(40.0)
                        .px(16.0)
                        .gap(8.0)
                        .items_center()
                        .justify_center()
                        .radius(RADIUS_MD)
                        .fill(theme.primary)
                        .hover(theme.primary_hover)
                        .cursor(Cursor::Pointer)
                        .on_press(|s: &mut State| {
                            s.cards_flip();
                        })
                        .child(label("Flip", 14.0, 500.0, theme.primary_foreground)),
                )
            } else {
                row()
                    .key("cards-grade-bar")
                    .w_full()
                    .gap(10.0)
                    .child(grade_button(
                        theme,
                        "cards-grade-again",
                        FlashcardGrade::Again,
                        "1",
                        theme.destructive_surface,
                        theme.destructive,
                    ))
                    .child(grade_button(
                        theme,
                        "cards-grade-wrong",
                        FlashcardGrade::Wrong,
                        "2",
                        theme.card,
                        theme.foreground,
                    ))
                    .child(grade_button(
                        theme,
                        "cards-grade-mastered",
                        FlashcardGrade::Mastered,
                        "3",
                        theme.success_surface,
                        theme.success,
                    ))
            };
            page = page.child(action_bar);

            // Navigation row: Previous, Show front (when flipped), Next, Shuffle
            let mut nav = row()
                .key("cards-nav-row")
                .w_full()
                .gap(8.0)
                .items_center()
                .child(button(
                    theme,
                    "cards-prev",
                    "Previous",
                    Tone::Outline,
                    active.review.cards.len() > 1,
                    |s, _| {
                        s.cards_previous();
                    },
                ));
            if flipped {
                nav = nav.child(button(
                    theme,
                    "cards-show-front",
                    "Show front",
                    Tone::Ghost,
                    true,
                    |s, _| {
                        s.cards_flip();
                    },
                ));
            }
            nav = nav
                .child(button(
                    theme,
                    "cards-next",
                    "Next",
                    Tone::Outline,
                    active.review.cards.len() > 1,
                    |s, _| {
                        s.cards_next();
                    },
                ))
                .child(row().grow(1.0))
                .child(button(
                    theme,
                    "cards-shuffle",
                    "Shuffle",
                    Tone::Ghost,
                    active.review.cards.len() > 1,
                    |s, _| {
                        s.cards_shuffle();
                    },
                ));
            page = page.child(nav);
        } else {
            // Empty due session or empty scoped deck
            let msg = if active.mode == DeckMode::Due {
                "No cards due today."
            } else {
                "No cards in deck."
            };
            let mut empty_box = col()
                .key("cards-empty-session")
                .w_full()
                .min_h(260.0)
                .padding(32.0)
                .gap(12.0)
                .items_center()
                .justify_center()
                .radius(RADIUS_LG)
                .fill(theme.card)
                .border(1.0, theme.border)
                .child(label(msg, 14.0, 500.0, theme.muted_foreground));

            if active.mode == DeckMode::Due {
                let mut btns = row().gap(10.0).items_center().child(button(
                    theme,
                    "cards-study-full",
                    "Study full deck",
                    Tone::Outline,
                    true,
                    |s, _| s.cards_switch_mode(DeckMode::Full),
                ));
                if let Some(next) = state.next_review_class(root, course) {
                    let caption = format!(
                        "Next: {} · {} due",
                        course_display_name(&next.course),
                        next.due
                    );
                    btns = btns.child(button(
                        theme,
                        "cards-next-class",
                        &caption,
                        Tone::Primary,
                        true,
                        move |s, _| s.cards_open_next_review_class(next.clone()),
                    ));
                }
                empty_box = empty_box.child(btns);
            }
            page = page.child(empty_box);
        }
    } else {
        page = page.child(col().w_full().py(48.0).items_center().child(label(
            "Loading flashcards…",
            13.5,
            400.0,
            theme.muted_foreground,
        )));
    }

    col()
        .w_full()
        .grow(1.0)
        .items_center()
        .scroll(ScrollSpec::default())
        .child(page)
}

fn mode_tab(
    theme: &Theme,
    key: &str,
    caption: String,
    active: bool,
    press: impl Fn(&mut State) + 'static,
) -> El {
    let ink = if active {
        theme.foreground
    } else {
        theme.muted_foreground
    };
    let border = if active {
        theme.primary
    } else {
        theme.background.alpha(0.0)
    };
    row()
        .key(key)
        .py(8.0)
        .px(4.0)
        .items_center()
        .border_sides([0.0, 0.0, 2.0, 0.0], border)
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut State| press(s))
        .child(label(
            caption,
            13.5,
            if active { 600.0 } else { 500.0 },
            ink,
        ))
}

fn grade_button(
    theme: &Theme,
    key: &str,
    grade: FlashcardGrade,
    hotkey: &str,
    fill: rune::Color,
    ink: rune::Color,
) -> El {
    row()
        .key(key)
        .grow(1.0)
        .h(40.0)
        .px(12.0)
        .gap(8.0)
        .items_center()
        .justify_center()
        .radius(RADIUS_MD)
        .fill(fill)
        .border(1.0, theme.border)
        .hover(theme.muted)
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut State| {
            s.cards_grade(grade);
        })
        .child(label(grade.label(), 13.5, 600.0, ink))
        .child(kbd(theme, hotkey))
}
