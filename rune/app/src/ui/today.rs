//! Today screen (U2.8) and Settings read-error screen (U1.1).

use rune::{col, icon, row, text, Cursor, Cx, El, ScrollSpec, TextStyle};

use crate::icons;
use crate::route::{ClassTab, Route};
use crate::state::State;
use crate::theme::{Theme, RADIUS_LG, RADIUS_MD, RADIUS_PILL, RADIUS_SM};
use crate::today_model::{
    accuracy_caption, accuracy_percent, course_color_index, course_display_name, course_icon_key,
    days_left_label, format_exam_date, library_name_for_root, review_minutes, ContinueItem,
    TodayCourseRow, TodayNextExam, TodaySummary, TodayWeakTopic,
};

/// U1.1 settings read error view with error text and Retry button.
pub fn settings_error_view(state: &State, theme: &Theme) -> El {
    let err_msg = state
        .settings_error
        .as_deref()
        .unwrap_or("Unknown settings error");

    col()
        .key("settings-error-view")
        .w_full()
        .grow(1.0)
        .items_center()
        .justify_center()
        .padding(32.0)
        .child(
            col()
                .w(440.0)
                .max_w(440.0)
                .padding(24.0)
                .gap(14.0)
                .radius(RADIUS_LG)
                .fill(theme.card)
                .border(1.0, theme.border)
                .child(
                    row()
                        .gap(10.0)
                        .items_center()
                        .child(icon(&icons::ALERT_CIRCLE, 20.0).color(theme.destructive))
                        .child(
                            text("Arbor could not read its settings")
                                .font(TextStyle::new(16.0, 600.0))
                                .color(theme.foreground),
                        ),
                )
                .child(
                    text(err_msg)
                        .key("settings-error-message")
                        .font(TextStyle::new(13.0, 400.0))
                        .color(theme.muted_foreground),
                )
                .child(
                    row()
                        .key("settings-error-retry")
                        .px(14.0)
                        .py(8.0)
                        .gap(6.0)
                        .items_center()
                        .radius(RADIUS_SM)
                        .fill(theme.primary)
                        .cursor(Cursor::Pointer)
                        .on_press(|s: &mut State| s.retry_load_settings())
                        .child(icon(&icons::REFRESH, 14.0).color(theme.primary_foreground))
                        .child(
                            text("Retry")
                                .font(TextStyle::new(13.0, 500.0))
                                .color(theme.primary_foreground),
                        ),
                ),
        )
}

/// U2.8 Today screen.
pub fn view(state: &State, _cx: &mut Cx<State>, theme: &Theme) -> El {
    let summary = state.today_summary();
    let loading_libs = state.loading_today_library_names();
    let continue_items = state.continue_reading_items();
    let roots = state.configured_roots();
    let multi_library = roots.len() > 1;
    let narrow = state.is_mobile() || state.window_size.0 < 960.0;

    let mut page = col()
        .key("today-page")
        .w_full()
        .max_w(1040.0)
        .px(28.0)
        .py(24.0)
        .gap(20.0);

    // Header + date
    page = page.child(
        col()
            .key("today-header")
            .w_full()
            .gap(4.0)
            .child(
                text("Today")
                    .font(TextStyle::new(26.0, 600.0))
                    .color(theme.foreground),
            )
            .child(
                text(state.today_date_label())
                    .key("today-date")
                    .font(TextStyle::new(13.0, 400.0))
                    .color(theme.muted_foreground),
            ),
    );

    // Per-library errors
    if !summary.errors.is_empty() {
        let mut errs = col().key("today-errors").w_full().gap(8.0);
        for err in &summary.errors {
            let lib_name = library_name_for_root(&err.root, &roots);
            errs = errs.child(
                row()
                    .w_full()
                    .px(12.0)
                    .py(9.0)
                    .gap(8.0)
                    .items_center()
                    .radius(RADIUS_MD)
                    .fill(theme.destructive_surface)
                    .border(1.0, theme.destructive)
                    .child(icon(&icons::ALERT_CIRCLE, 15.0).color(theme.destructive))
                    .child(
                        text(format!("{lib_name}: {}", err.message))
                            .font(TextStyle::new(12.5, 500.0))
                            .color(theme.destructive),
                    ),
            );
        }
        page = page.child(errs);
    }

    // Per-library loading notice
    if !loading_libs.is_empty() {
        page = page.child(
            text(format!("Still loading {}", loading_libs.join(", ")))
                .key("today-still-loading")
                .font(TextStyle::new(12.5, 400.0))
                .color(theme.muted_foreground),
        );
    }

    // Top metric row: Review | Next exam | Quiz accuracy
    let review = review_card(state, &summary, theme);
    let next_exam = next_exam_card(&summary, theme);
    let accuracy = quiz_accuracy_card(&summary, theme);
    let top_row = if narrow {
        col()
            .w_full()
            .gap(14.0)
            .child(review)
            .child(next_exam)
            .child(accuracy)
    } else {
        row()
            .w_full()
            .gap(14.0)
            .child(review.grow(1.2))
            .child(next_exam.grow(1.0))
            .child(accuracy.grow(1.0))
    };
    page = page.child(top_row);

    // Middle row: Continue reading | Weak topics
    let reading = continue_reading_card(&continue_items, multi_library, &roots, theme);
    let weak = weak_topics_card(&summary.weak_topics, multi_library, &roots, theme);
    let mid_row = if narrow {
        col().w_full().gap(14.0).child(reading).child(weak)
    } else {
        row()
            .w_full()
            .gap(14.0)
            .child(reading.grow(1.0))
            .child(weak.grow(1.0))
    };
    page = page.child(mid_row);

    // Your classes section
    page = page.child(classes_section(
        state,
        &summary,
        multi_library,
        narrow,
        theme,
    ));

    col()
        .key("today-scroll")
        .w_full()
        .grow(1.0)
        .items_center()
        .scroll(ScrollSpec::default())
        .child(page)
}

fn review_card(state: &State, summary: &TodaySummary, theme: &Theme) -> El {
    let total_due: usize = summary.courses.iter().map(|c| c.due_ids.len()).sum();
    let due_classes = summary
        .courses
        .iter()
        .filter(|c| !c.due_ids.is_empty())
        .count();
    let mins = review_minutes(total_due);

    let mut card = col()
        .key("today-review-card")
        .w_full()
        .padding(18.0)
        .gap(10.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(eyebrow("REVIEW", theme));

    if total_due > 0 {
        let card_word = if total_due == 1 { "card" } else { "cards" };
        let class_word = if due_classes == 1 { "class" } else { "classes" };
        let btn_label = if state.review_starting {
            "Starting…"
        } else {
            "Start review"
        };
        card = card
            .child(
                text(format!("{total_due} {card_word} due"))
                    .key("today-review-count")
                    .font(TextStyle::new(24.0, 600.0))
                    .color(theme.foreground),
            )
            .child(
                text(format!("Across {due_classes} {class_word} · ~{mins} min"))
                    .font(TextStyle::new(12.5, 400.0))
                    .color(theme.muted_foreground),
            )
            .child(
                row()
                    .key("today-start-review")
                    .px(14.0)
                    .py(8.0)
                    .gap(6.0)
                    .items_center()
                    .radius(RADIUS_SM)
                    .fill(theme.primary)
                    .cursor(Cursor::Pointer)
                    .on_press(|s: &mut State| s.start_review())
                    .child(
                        text(btn_label)
                            .font(TextStyle::new(13.0, 500.0))
                            .color(theme.primary_foreground),
                    )
                    .child(icon(&icons::ARROW_RIGHT, 14.0).color(theme.primary_foreground)),
            );
    } else {
        card = card
            .child(
                text("Nothing due")
                    .key("today-nothing-due")
                    .font(TextStyle::new(24.0, 600.0))
                    .color(theme.foreground),
            )
            .child(
                text("You're caught up across every class.")
                    .font(TextStyle::new(12.5, 400.0))
                    .color(theme.muted_foreground),
            );
    }

    card
}

fn next_exam_card(summary: &TodaySummary, theme: &Theme) -> El {
    let mut card = col()
        .key("today-next-exam-card")
        .w_full()
        .padding(18.0)
        .gap(10.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(eyebrow("NEXT EXAM", theme));

    let Some(exam): Option<&TodayNextExam> = summary.next_exam.as_ref() else {
        return card
            .child(
                text("No exam set")
                    .key("today-no-exam")
                    .font(TextStyle::new(22.0, 600.0))
                    .color(theme.foreground),
            )
            .child(
                text("Set an exam date in a class overview to track countdowns.")
                    .font(TextStyle::new(12.5, 400.0))
                    .color(theme.muted_foreground),
            );
    };

    let course_row = summary
        .courses
        .iter()
        .find(|c| c.root == exam.root && c.course == exam.course);
    let root_click = exam.root.clone();
    let course_click = exam.course.clone();

    card = card
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut State| {
            if s.active_root_path().as_deref() != Some(root_click.as_str()) {
                let _ = s.switch_active_root(&root_click);
            }
            s.navigate(Route::Class {
                root: root_click.clone(),
                course: course_click.clone(),
                tab: ClassTab::Overview,
                tick: Vec::new(),
            });
        })
        .child(
            text(days_left_label(exam.days_to_exam))
                .key("today-next-exam-countdown")
                .font(TextStyle::new(24.0, 600.0))
                .color(theme.foreground),
        )
        .child(
            row()
                .gap(6.0)
                .items_center()
                .child(icon(&icons::CALENDAR, 13.0).color(theme.muted_foreground))
                .child(
                    text(format!(
                        "{} · {}",
                        course_display_name(&exam.course),
                        format_exam_date(&exam.exam_date)
                    ))
                    .font(TextStyle::new(12.5, 500.0))
                    .color(theme.muted_foreground),
                ),
        );

    if let Some(plan) = course_row.and_then(|c| c.plan.as_ref()) {
        if plan.total > 0 {
            let pct = ((plan.done as f32 / plan.total as f32).clamp(0.0, 1.0) * 100.0).round();
            card = card.child(
                col()
                    .w_full()
                    .gap(4.0)
                    .child(progress_bar(
                        plan.done as f32 / plan.total as f32,
                        theme.primary,
                        theme,
                    ))
                    .child(
                        text(format!(
                            "{} of {} plan tasks ({pct:.0}%)",
                            plan.done, plan.total
                        ))
                        .font(TextStyle::new(11.5, 400.0))
                        .color(theme.faint_foreground),
                    ),
            );
        }
    }

    card
}

fn quiz_accuracy_card(summary: &TodaySummary, theme: &Theme) -> El {
    let pct_str = match accuracy_percent(&summary.quiz_accuracy.this_week) {
        Some(p) => format!("{p}%"),
        None => "—".to_string(),
    };
    let caption = accuracy_caption(
        &summary.quiz_accuracy.this_week,
        &summary.quiz_accuracy.last_week,
    );

    col()
        .key("today-quiz-accuracy-card")
        .w_full()
        .padding(18.0)
        .gap(10.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(eyebrow("QUIZ ACCURACY", theme))
        .child(
            text(pct_str)
                .key("today-quiz-accuracy-value")
                .font(TextStyle::new(24.0, 600.0))
                .color(theme.foreground),
        )
        .child(
            text(caption)
                .key("today-quiz-accuracy-caption")
                .font(TextStyle::new(12.5, 400.0))
                .color(theme.muted_foreground),
        )
}

fn continue_reading_card(
    items: &[ContinueItem],
    multi_library: bool,
    roots: &[arbor_core::settings::KnowledgeRootEntry],
    theme: &Theme,
) -> El {
    let mut card = col()
        .key("today-continue-reading-card")
        .w_full()
        .padding(18.0)
        .gap(10.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(
            text("Continue reading")
                .font(TextStyle::new(14.5, 600.0))
                .color(theme.foreground),
        );

    if items.is_empty() {
        return card.child(
            text("No lectures to pick up yet.")
                .font(TextStyle::new(12.5, 400.0))
                .color(theme.muted_foreground),
        );
    }

    for (idx, item) in items.iter().enumerate() {
        let root_click = item.root.clone();
        let course_click = item.course.clone();
        let slug_click = item.slug.clone();
        let badge = match item.fraction {
            Some(f) => format!("{}% read", (f.clamp(0.0, 1.0) * 100.0).round() as u64),
            None => "New".to_string(),
        };
        let subtitle = if multi_library {
            format!(
                "{} · {}",
                course_display_name(&item.course),
                library_name_for_root(&item.root, roots)
            )
        } else {
            course_display_name(&item.course)
        };
        card = card.child(
            row()
                .key(format!("today-continue-{idx}"))
                .w_full()
                .px(10.0)
                .py(8.0)
                .gap(10.0)
                .items_center()
                .justify_between()
                .radius(RADIUS_SM)
                .fill(theme.muted)
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut State| {
                    if s.active_root_path().as_deref() != Some(root_click.as_str()) {
                        let _ = s.switch_active_root(&root_click);
                    }
                    s.navigate(Route::Class {
                        root: root_click.clone(),
                        course: course_click.clone(),
                        tab: ClassTab::Read {
                            digest: Some(slug_click.clone()),
                            heading: None,
                            search: None,
                        },
                        tick: Vec::new(),
                    });
                })
                .child(
                    col()
                        .grow(1.0)
                        .gap(2.0)
                        .child(
                            text(item.title.clone())
                                .font(TextStyle::new(13.0, 500.0))
                                .color(theme.foreground),
                        )
                        .child(
                            text(subtitle)
                                .font(TextStyle::new(11.5, 400.0))
                                .color(theme.muted_foreground),
                        ),
                )
                .child(
                    row()
                        .px(8.0)
                        .py(3.0)
                        .radius(RADIUS_PILL)
                        .fill(theme.card)
                        .border(1.0, theme.border)
                        .child(
                            text(badge)
                                .font(TextStyle::new(11.0, 500.0))
                                .color(theme.muted_foreground),
                        ),
                ),
        );
    }

    card
}

fn weak_topics_card(
    topics: &[TodayWeakTopic],
    multi_library: bool,
    roots: &[arbor_core::settings::KnowledgeRootEntry],
    theme: &Theme,
) -> El {
    let mut card = col()
        .key("today-weak-topics-card")
        .w_full()
        .padding(18.0)
        .gap(10.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(
            text("Weak topics")
                .font(TextStyle::new(14.5, 600.0))
                .color(theme.foreground),
        );

    if topics.is_empty() {
        return card.child(
            text("No weak topics yet — take a quiz to spot gaps.")
                .font(TextStyle::new(12.5, 400.0))
                .color(theme.muted_foreground),
        );
    }

    for (idx, topic) in topics.iter().take(6).enumerate() {
        let root_click = topic.root.clone();
        let course_click = topic.course.clone();
        let digest_click = topic.digest.clone();
        let pct = (topic.wrong_rate.clamp(0.0, 1.0) * 100.0).round() as u64;
        let total = topic.wrong + topic.correct;
        let meta = if multi_library {
            format!(
                "{} · {} · {pct}% missed ({}/{total})",
                course_display_name(&topic.course),
                library_name_for_root(&topic.root, roots),
                topic.wrong
            )
        } else {
            format!(
                "{} · {pct}% missed ({}/{total})",
                course_display_name(&topic.course),
                topic.wrong
            )
        };
        card = card.child(
            row()
                .key(format!("today-weak-topic-{idx}"))
                .w_full()
                .px(10.0)
                .py(8.0)
                .gap(10.0)
                .items_center()
                .justify_between()
                .radius(RADIUS_SM)
                .fill(theme.muted)
                .child(
                    col()
                        .grow(1.0)
                        .gap(2.0)
                        .child(
                            text(topic.label.clone())
                                .font(TextStyle::new(13.0, 500.0))
                                .color(theme.foreground),
                        )
                        .child(
                            text(meta)
                                .font(TextStyle::new(11.5, 400.0))
                                .color(theme.muted_foreground),
                        ),
                )
                .child(
                    row()
                        .key(format!("today-weak-drill-{idx}"))
                        .px(10.0)
                        .py(5.0)
                        .radius(RADIUS_SM)
                        .fill(theme.card)
                        .border(1.0, theme.border)
                        .cursor(Cursor::Pointer)
                        .on_press(move |s: &mut State| {
                            if s.active_root_path().as_deref() != Some(root_click.as_str()) {
                                let _ = s.switch_active_root(&root_click);
                            }
                            s.navigate(Route::Class {
                                root: root_click.clone(),
                                course: course_click.clone(),
                                tab: ClassTab::Quiz { question: None },
                                tick: if digest_click.is_empty() {
                                    Vec::new()
                                } else {
                                    vec![digest_click.clone()]
                                },
                            });
                        })
                        .child(
                            text("Drill")
                                .font(TextStyle::new(12.0, 500.0))
                                .color(theme.foreground),
                        ),
                ),
        );
    }

    card
}

fn classes_section(
    state: &State,
    summary: &TodaySummary,
    multi_library: bool,
    narrow: bool,
    theme: &Theme,
) -> El {
    let roots = state.configured_roots();
    let mut section = col().key("today-classes-section").w_full().gap(12.0).child(
        text("Your classes")
            .font(TextStyle::new(16.0, 600.0))
            .color(theme.foreground),
    );

    if summary.courses.is_empty() {
        return section.child(
            row()
                .w_full()
                .padding(18.0)
                .radius(RADIUS_LG)
                .fill(theme.card)
                .border(1.0, theme.border)
                .child(
                    text("No classes yet — use + Add class in the sidebar to create one.")
                        .font(TextStyle::new(13.0, 400.0))
                        .color(theme.muted_foreground),
                ),
        );
    }

    let per_row = if narrow { 1 } else { 3 };
    for chunk in summary.courses.chunks(per_row) {
        let mut r = row().w_full().gap(12.0);
        for c in chunk {
            r = r.child(class_card(state, c, multi_library, &roots, theme).grow(1.0));
        }
        for _ in chunk.len()..per_row {
            r = r.child(col().grow(1.0));
        }
        section = section.child(r);
    }

    section
}

fn class_card(
    state: &State,
    c: &TodayCourseRow,
    multi_library: bool,
    roots: &[arbor_core::settings::KnowledgeRootEntry],
    theme: &Theme,
) -> El {
    let meta = state.cached_course_meta(&c.root);
    let icon_key = course_icon_key(meta, &c.course);
    let swatch = course_color_index(meta, &c.course)
        .map(|i| theme.course_palette[i % theme.course_palette.len()])
        .unwrap_or_else(|| theme.course_color(&c.course));

    let root_click = c.root.clone();
    let course_click = c.course.clone();
    let lecture_word = if c.digest_count == 1 {
        "lecture"
    } else {
        "lectures"
    };

    let mut header = row()
        .w_full()
        .gap(10.0)
        .items_center()
        .justify_between()
        .child(
            row()
                .gap(8.0)
                .items_center()
                .child(
                    row()
                        .size(28.0, 28.0)
                        .items_center()
                        .justify_center()
                        .radius(RADIUS_SM)
                        .fill(swatch)
                        .child(
                            icon(icons::course_icon(icon_key), 15.0)
                                .color(theme.primary_foreground),
                        ),
                )
                .child(
                    col()
                        .gap(1.0)
                        .child(
                            text(course_display_name(&c.course))
                                .font(TextStyle::new(14.0, 600.0))
                                .color(theme.foreground),
                        )
                        .child(
                            text(if multi_library {
                                format!(
                                    "{} {lecture_word} · {}",
                                    c.digest_count,
                                    library_name_for_root(&c.root, roots)
                                )
                            } else {
                                format!("{} {lecture_word}", c.digest_count)
                            })
                            .font(TextStyle::new(11.5, 400.0))
                            .color(theme.muted_foreground),
                        ),
                ),
        );

    if !c.due_ids.is_empty() {
        header = header.child(
            row()
                .px(8.0)
                .py(3.0)
                .radius(RADIUS_PILL)
                .fill(theme.accent)
                .child(
                    text(format!("{} due", c.due_ids.len()))
                        .font(TextStyle::new(11.0, 600.0))
                        .color(theme.accent_foreground),
                ),
        );
    }

    let mut card = col()
        .key(format!("today-class-{}::{}", c.root, c.course))
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut State| {
            if s.active_root_path().as_deref() != Some(root_click.as_str()) {
                let _ = s.switch_active_root(&root_click);
            }
            s.navigate(Route::Class {
                root: root_click.clone(),
                course: course_click.clone(),
                tab: ClassTab::Overview,
                tick: Vec::new(),
            });
        })
        .child(header);

    if let Some(err) = c.error.as_deref() {
        card = card.child(
            text(err)
                .font(TextStyle::new(12.0, 400.0))
                .color(theme.destructive),
        );
    } else if let Some(mastery) = c.mastery {
        let frac = mastery.clamp(0.0, 1.0) as f32;
        let pct = (frac * 100.0).round() as u64;
        card = card.child(
            col()
                .w_full()
                .gap(4.0)
                .child(progress_bar(frac, swatch, theme))
                .child(
                    text(format!("{pct}% mastered ({}/{})", c.mastered, c.deck_count))
                        .font(TextStyle::new(11.5, 400.0))
                        .color(theme.muted_foreground),
                ),
        );
    } else {
        card = card.child(
            text("No flashcards yet")
                .font(TextStyle::new(11.5, 400.0))
                .color(theme.faint_foreground),
        );
    }

    card
}

fn eyebrow(label: &str, theme: &Theme) -> El {
    text(label)
        .font(TextStyle::new(11.0, 600.0))
        .color(theme.muted_foreground)
}

fn progress_bar(fraction: f32, fill_color: rune::Color, theme: &Theme) -> El {
    let f = fraction.clamp(0.0, 1.0);
    let mut bar = row().w_full().h(6.0).radius(3.0).fill(theme.muted);
    if f > 0.0 {
        bar = bar.child(row().grow(f).h(6.0).radius(3.0).fill(fill_color));
    }
    if f < 1.0 {
        bar = bar.child(row().grow(1.0 - f).h(6.0));
    }
    bar
}
