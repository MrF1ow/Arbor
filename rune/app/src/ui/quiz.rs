//! Quiz screen (U2.20, U3.3, U5.7).
//!
//! Question position + progress bar + answered score, artifact toolbar with Restart,
//! 4 choices with 1–4 keyboard hints, Submit / Next question flow, explanation + source chip
//! + unverified badge after submitting, Previous / Next navigation, and empty-quiz Quick/Full picker.

use rune::{col, icon, row, Cursor, El, ScrollSpec, Tx};

use crate::icons;
use crate::state::State;
use crate::state_jobs::FullRunKind;
use crate::state_study::RestartTarget;
use crate::theme::{Theme, RADIUS_LG, RADIUS_MD};
use crate::ui::study_common::{
    kbd, progress_bar, source_chip, study_empty_view, study_toolbar, unverified_badge,
};
use crate::ui::widgets::{button, label, Tone};

pub fn view(state: &State, theme: &Theme, root: &str, course: &str) -> El {
    let pack = state.cached_quiz_pack(root, course);
    let active = state
        .study
        .quiz_active
        .as_ref()
        .filter(|a| a.root == root && a.course == course);
    let has_questions = pack.as_ref().is_some_and(|p| !p.questions.is_empty());

    let mut page = col()
        .key("quiz-screen")
        .w_full()
        .max_w(760.0)
        .px(24.0)
        .py(20.0)
        .gap(16.0);

    // 1. Header row: Question i of n, progress bar, score
    if let Some(active) = active.filter(|_| has_questions) {
        let total = active.review.questions.len();
        let pos = if total == 0 {
            0
        } else {
            active.review.index + 1
        };
        let (correct, answered) = active.review.answered_score();

        let header = row()
            .key("quiz-header-row")
            .w_full()
            .gap(14.0)
            .items_center()
            .child(
                label(
                    format!("Question {pos} of {total}"),
                    13.5,
                    600.0,
                    theme.foreground,
                )
                .key("quiz-position"),
            )
            .child(progress_bar(theme, pos, total, 160.0))
            .child(row().grow(1.0))
            .child(
                label(
                    format!("{correct} / {answered} correct"),
                    13.0,
                    500.0,
                    theme.muted_foreground,
                )
                .key("quiz-score"),
            );
        page = page.child(header);
    }

    // 2. Artifact toolbar with trailing Restart button
    let restart_btn = if has_questions {
        let (r_res, c_res) = (root.to_string(), course.to_string());
        Some(button(
            theme,
            "quiz-restart",
            "Restart",
            Tone::Ghost,
            true,
            move |s, _| {
                s.open_restart_confirm(RestartTarget::Quiz {
                    root: r_res.clone(),
                    course: c_res.clone(),
                });
            },
        ))
    } else {
        None
    };

    page = page.child(study_toolbar(
        state,
        theme,
        root,
        course,
        FullRunKind::Quiz,
        false,
        false,
        restart_btn,
    ));

    // 3. Body
    if !has_questions {
        page = page.child(study_empty_view(
            state,
            theme,
            root,
            course,
            FullRunKind::Quiz,
        ));
    } else if let Some(active) = active {
        if let Some(question) = active.review.current() {
            let digests = state.cached_digests(root, course);
            let failures = state.cached_citation_failures(root, course, "study/quiz.json");
            let selected = active.review.selected;
            let submitted = active.review.submitted;

            let mut card = col()
                .key("quiz-question-card")
                .w_full()
                .padding(24.0)
                .gap(16.0)
                .radius(RADIUS_LG)
                .fill(theme.card)
                .border(1.0, theme.border)
                .child(label(&question.prompt, 16.5, 600.0, theme.card_foreground));

            let mut choices_col = col().w_full().gap(8.0);
            for (idx, choice_text) in question.choices.iter().enumerate() {
                let is_selected = selected == Some(idx);
                let is_correct = idx == question.answer_index;

                let (fill, border, ink, trailing_icon) = if submitted {
                    if is_correct {
                        (
                            theme.success_surface,
                            theme.success,
                            theme.success,
                            Some((&icons::CHECK, theme.success)),
                        )
                    } else if is_selected {
                        (
                            theme.destructive_surface,
                            theme.destructive,
                            theme.destructive,
                            Some((&icons::CLOSE, theme.destructive)),
                        )
                    } else {
                        (theme.background, theme.border, theme.muted_foreground, None)
                    }
                } else if is_selected {
                    (theme.accent, theme.primary, theme.foreground, None)
                } else {
                    (theme.background, theme.border, theme.foreground, None)
                };

                let hotkey = format!("{}", idx + 1);
                let mut choice_row = row()
                    .key(format!("quiz-choice-{idx}"))
                    .w_full()
                    .px(14.0)
                    .py(12.0)
                    .gap(10.0)
                    .items_center()
                    .radius(RADIUS_MD)
                    .fill(fill)
                    .border(1.0, border)
                    .child(kbd(theme, &hotkey))
                    .child(label(choice_text, 14.0, 400.0, ink).grow(1.0));

                if let Some((ic, ic_color)) = trailing_icon {
                    choice_row = choice_row.child(icon(ic, 15.0).color(ic_color));
                }

                if !submitted {
                    choice_row = choice_row
                        .hover(theme.muted)
                        .cursor(Cursor::Pointer)
                        .on_press(move |s: &mut State, _: &mut Tx| {
                            s.quiz_select(idx);
                        });
                }
                choices_col = choices_col.child(choice_row);
            }
            card = card.child(choices_col);

            if submitted && !question.explanation.trim().is_empty() {
                card = card.child(row().w_full().h(1.0).fill(theme.border)).child(
                    col()
                        .key("quiz-explanation")
                        .w_full()
                        .gap(6.0)
                        .child(label("EXPLANATION", 11.0, 600.0, theme.muted_foreground))
                        .child(label(
                            &question.explanation,
                            13.5,
                            400.0,
                            theme.card_foreground,
                        )),
                );
            }

            // Footer: source chip + unverified badge
            let has_source = question.source.is_some();
            let failure = failures.get(&question.id);
            if has_source || failure.is_some() {
                let mut foot = row().w_full().gap(8.0).items_center().flex_wrap();
                if let Some(source) = &question.source {
                    foot = foot.child(source_chip(theme, root, course, source, &digests));
                }
                if let Some(reason) = failure {
                    foot = foot.child(unverified_badge(theme, reason));
                }
                card = card.child(foot);
            }

            page = page.child(card);

            // Navigation & Submit row
            let primary_btn = if !submitted {
                button(
                    theme,
                    "quiz-submit",
                    "Submit",
                    Tone::Primary,
                    selected.is_some(),
                    |s, _| {
                        s.quiz_submit();
                    },
                )
            } else {
                button(
                    theme,
                    "quiz-next-question",
                    "Next question",
                    Tone::Primary,
                    active.review.questions.len() > 1,
                    |s, _| {
                        s.quiz_next();
                    },
                )
            };

            let nav = row()
                .key("quiz-nav-row")
                .w_full()
                .gap(8.0)
                .items_center()
                .child(button(
                    theme,
                    "quiz-prev",
                    "Previous",
                    Tone::Outline,
                    active.review.questions.len() > 1,
                    |s, _| {
                        s.quiz_previous();
                    },
                ))
                .child(row().grow(1.0))
                .child(primary_btn)
                .child(button(
                    theme,
                    "quiz-next",
                    "Next",
                    Tone::Outline,
                    active.review.questions.len() > 1,
                    |s, _| {
                        s.quiz_next();
                    },
                ));
            page = page.child(nav);
        } else {
            page = page.child(
                col()
                    .key("quiz-empty-scoped")
                    .w_full()
                    .min_h(220.0)
                    .padding(32.0)
                    .items_center()
                    .justify_center()
                    .radius(RADIUS_LG)
                    .fill(theme.card)
                    .border(1.0, theme.border)
                    .child(label(
                        "No quiz questions match the selected lectures.",
                        14.0,
                        500.0,
                        theme.muted_foreground,
                    )),
            );
        }
    } else {
        page = page.child(col().w_full().py(48.0).items_center().child(label(
            "Loading quiz…",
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
