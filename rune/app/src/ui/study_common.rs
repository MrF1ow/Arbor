//! Shared UI components for the Cards and Quiz screens (U2.19, U2.20, U5.7, D15).
//!
//! Includes the artifact toolbar (stale banner, unsaved-grade badge, Refresh, Build full,
//! Export to Anki, model label), empty state with Quick/Full picker, source chip, unverified
//! badge, keyboard hint badge, progress bar, and restart confirmation dialog.

use arbor_core::api::digests::DigestInfo;
use rune::{col, icon, row, Cursor, El, FileDialogOptions, Tx};

use crate::icons;
use crate::route::ClassTab;
use crate::state::{State, ToastVariant};
use crate::state_jobs::FullRunKind;
use crate::state_study::{EmptyRunMode, RestartTarget};
use crate::study::{format_source_label, scope_noun, source_digest_path, StudySource};
use crate::theme::{Theme, RADIUS_LG, RADIUS_MD, RADIUS_PILL, RADIUS_SM};
use crate::today_model::course_display_name;
use crate::ui::widgets::{button, dialog, footer, label, tag, Tone};

/// Small keyboard hint badge (`[Space]`, `[1]`, etc.).
pub fn kbd(theme: &Theme, key_text: &str) -> El {
    row()
        .px(6.0)
        .py(2.0)
        .radius(RADIUS_SM)
        .fill(theme.muted)
        .border(1.0, theme.border)
        .items_center()
        .child(label(key_text, 11.0, 500.0, theme.muted_foreground))
}

/// Slim rounded progress bar.
pub fn progress_bar(theme: &Theme, current: usize, total: usize, width: f32) -> El {
    let ratio = if total == 0 {
        0.0
    } else {
        (current as f32 / total as f32).clamp(0.0, 1.0)
    };
    let fill = row()
        .h(6.0)
        .w(width * ratio)
        .radius(RADIUS_PILL)
        .fill(theme.primary);
    row()
        .w(width)
        .h(6.0)
        .radius(RADIUS_PILL)
        .fill(theme.muted)
        .child(fill)
}

/// Clickable source chip that opens the referenced digest & heading in Read.
pub fn source_chip(
    theme: &Theme,
    root: &str,
    course: &str,
    source: &StudySource,
    digests: &[DigestInfo],
) -> El {
    let text = format_source_label(source, digests);
    let root_s = root.to_string();
    let course_s = course.to_string();
    let digest = source_digest_path(source);
    let heading = (!source.heading.is_empty()).then(|| source.heading.clone());
    row()
        .key("study-source-chip")
        .px(8.0)
        .py(4.0)
        .gap(6.0)
        .items_center()
        .radius(RADIUS_SM)
        .fill(theme.muted)
        .border(1.0, theme.border)
        .hover(theme.accent)
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut State, _: &mut Tx| {
            s.open_class_tab(
                &root_s,
                &course_s,
                ClassTab::Read {
                    digest: Some(digest.clone()),
                    heading: heading.clone(),
                    search: None,
                },
            );
        })
        .child(icon(&icons::BOOK_OPEN, 12.0).color(theme.muted_foreground))
        .child(label(text, 12.0, 500.0, theme.foreground).truncate())
}

/// Warning pill shown on a card or question whose citation failed verification.
pub fn unverified_badge(theme: &Theme, reason: &str) -> El {
    let caption = if reason.trim().is_empty() {
        "Unverified".to_string()
    } else {
        format!("Unverified · {reason}")
    };
    row()
        .key("study-unverified-badge")
        .px(8.0)
        .py(4.0)
        .gap(5.0)
        .items_center()
        .radius(RADIUS_SM)
        .fill(theme.warning_surface)
        .child(icon(&icons::ALERT_CIRCLE, 12.0).color(theme.warning_foreground))
        .child(label(caption, 11.5, 500.0, theme.warning_foreground).truncate())
}

/// Opens the native folder picker for Export to Anki (D15).
pub fn trigger_export_anki(root: String, course: String, tx: &mut Tx) {
    let opts = FileDialogOptions {
        title: "Export flashcards for Anki".into(),
        ..FileDialogOptions::default()
    };
    tx.open_folder::<State>(opts, move |s, result, _tx| match result {
        Ok(Some(path)) => {
            let dir = path.display().to_string();
            s.export_anki_to_dir(&root, &course, &dir);
        }
        Ok(None) => {}
        Err(err) => {
            s.push_toast(ToastVariant::Error, err.to_string(), None);
        }
    });
}

/// Artifact toolbar shared by Cards and Quiz:
/// - Stale banner (`"Digests updated since last generation."`) when stale
/// - `"N unsaved · Retry"` badge when Core's grade queue has a failure >= 5 s old (U5.7)
/// - `"Refresh from digests"` button
/// - `"Build full deck…"` / `"Build full quiz…"` button
/// - `"Export to Anki…"` button (Cards only; available to viewers too per D15)
/// - Model label (`"Codex · gpt-5.4"` or `"Select a model in Settings."`)
/// - Optional trailing element (e.g. `Restart` on Quiz)
#[allow(clippy::too_many_arguments)]
pub fn study_toolbar(
    state: &State,
    theme: &Theme,
    root: &str,
    course: &str,
    kind: FullRunKind,
    show_export_anki: bool,
    has_cards_to_export: bool,
    trailing: Option<El>,
) -> El {
    let skill = match kind {
        FullRunKind::Deck => "flashcards",
        FullRunKind::Quiz => "quiz",
    };
    let stale = state.cached_study_stale(root, course, skill);
    let unsaved = state.unsaved_badge_count(root, course);
    let viewer = state.read_is_viewer(root);
    let has_model = state.study_has_model(root);
    let model_label = state.study_model_label(root);

    let mut bar = col().w_full().gap(8.0);

    if stale {
        let banner = row()
            .key("study-stale-banner")
            .w_full()
            .px(12.0)
            .py(8.0)
            .gap(8.0)
            .items_center()
            .radius(RADIUS_MD)
            .fill(theme.warning_surface)
            .child(icon(&icons::ALERT_CIRCLE, 14.0).color(theme.warning_foreground))
            .child(
                label(
                    "Digests updated since last generation.",
                    12.5,
                    500.0,
                    theme.warning_foreground,
                )
                .grow(1.0),
            );
        bar = bar.child(banner);
    }

    let mut actions = row().w_full().gap(8.0).items_center().flex_wrap();

    if unsaved > 0 {
        let badge = row()
            .key("study-unsaved-badge")
            .px(8.0)
            .py(4.0)
            .gap(6.0)
            .items_center()
            .radius(RADIUS_SM)
            .fill(theme.warning_surface)
            .hover(theme.muted)
            .cursor(Cursor::Pointer)
            .on_press(|s: &mut State, _: &mut Tx| s.retry_unsaved_grades())
            .child(label(
                format!("{unsaved} unsaved · Retry"),
                12.0,
                500.0,
                theme.warning_foreground,
            ));
        actions = actions.child(badge);
    }

    if !viewer {
        let (r1, c1) = (root.to_string(), course.to_string());
        actions = actions.child(button(
            theme,
            "study-refresh",
            if state.study.generating {
                "Generating…"
            } else {
                "Refresh from digests"
            },
            Tone::Outline,
            has_model && !state.study.generating,
            move |s, _| s.start_study_generation(&r1, &c1, kind, false),
        ));

        let (r2, c2) = (root.to_string(), course.to_string());
        let build_caption = match kind {
            FullRunKind::Deck => "Build full deck…",
            FullRunKind::Quiz => "Build full quiz…",
        };
        actions = actions.child(button(
            theme,
            "study-build-full",
            build_caption,
            Tone::Outline,
            has_model && !state.study.generating,
            move |s, _| s.open_build_full(&r2, &c2, kind),
        ));
    }

    if show_export_anki {
        let (r3, c3) = (root.to_string(), course.to_string());
        actions = actions.child(button(
            theme,
            "export-anki",
            if state.study.exporting_anki {
                "Exporting…"
            } else {
                "Export to Anki…"
            },
            Tone::Outline,
            has_cards_to_export && !state.study.exporting_anki,
            move |_s, tx| trigger_export_anki(r3.clone(), c3.clone(), tx),
        ));
    }

    actions = actions.child(row().grow(1.0));
    actions = actions
        .child(label(model_label, 12.0, 400.0, theme.muted_foreground).key("study-model-label"));

    if let Some(end) = trailing {
        actions = actions.child(end);
    }

    bar.child(actions)
}

/// Empty deck / empty quiz view with Quick vs Full picker (matching `StudyEmpty` on desktop).
pub fn study_empty_view(
    state: &State,
    theme: &Theme,
    root: &str,
    course: &str,
    kind: FullRunKind,
) -> El {
    let viewer = state.read_is_viewer(root);
    let has_model = state.study_has_model(root);
    let scope = state.study_scope(root, course);
    let scoped = !scope.is_empty();
    let kind_key = match kind {
        FullRunKind::Deck => "flashcards",
        FullRunKind::Quiz => "quiz",
    };
    let run_mode = if scoped {
        EmptyRunMode::Quick
    } else {
        state.empty_run_mode(root, course, kind_key)
    };
    let lectures = state.cached_digests(root, course).len();
    let calls = lectures + usize::from(lectures > 1);
    let display = course_display_name(course);

    let title = match kind {
        FullRunKind::Deck => "No flashcards yet",
        FullRunKind::Quiz => "No quiz yet",
    };
    let items = kind.items();
    let noun = kind.noun();
    let description = if scoped {
        format!(
            "No {items} yet for {}. Generate {items} from the selected digests.",
            scope_noun(scope.len())
        )
    } else {
        format!("Generate {items} from your {display} digests to start practicing.")
    };

    let mut card = col()
        .key("study-empty-card")
        .w_full()
        .max_w(560.0)
        .padding(28.0)
        .gap(16.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(label(title, 18.0, 600.0, theme.foreground))
        .child(label(description, 13.5, 400.0, theme.muted_foreground));

    if !viewer && !scoped {
        let (r1, c1) = (root.to_string(), course.to_string());
        let (r2, c2) = (root.to_string(), course.to_string());

        let quick_active = run_mode == EmptyRunMode::Quick;
        let full_active = run_mode == EmptyRunMode::Full;

        let quick_card = col()
            .key("study-empty-mode-quick")
            .grow(1.0)
            .padding(12.0)
            .gap(4.0)
            .radius(RADIUS_MD)
            .fill(if quick_active {
                theme.accent
            } else {
                theme.background
            })
            .border(
                1.0,
                if quick_active {
                    theme.primary
                } else {
                    theme.border
                },
            )
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut State| {
                s.set_empty_run_mode(&r1, &c1, kind_key, EmptyRunMode::Quick);
            })
            .child(label(
                format!("Quick {noun}"),
                13.0,
                600.0,
                theme.foreground,
            ))
            .child(label(
                "One fast pass across your digests.",
                12.0,
                400.0,
                theme.muted_foreground,
            ));

        let full_card = col()
            .key("study-empty-mode-full")
            .grow(1.0)
            .padding(12.0)
            .gap(4.0)
            .radius(RADIUS_MD)
            .fill(if full_active {
                theme.accent
            } else {
                theme.background
            })
            .border(
                1.0,
                if full_active {
                    theme.primary
                } else {
                    theme.border
                },
            )
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut State| {
                s.set_empty_run_mode(&r2, &c2, kind_key, EmptyRunMode::Full);
            })
            .child(
                row()
                    .gap(6.0)
                    .items_center()
                    .child(label(format!("Full {noun}"), 13.0, 600.0, theme.foreground))
                    .child(tag(
                        "High usage",
                        theme.destructive_surface,
                        theme.destructive,
                    )),
            )
            .child(label(
                format!("Topic by topic ({calls} AI calls across {lectures} lectures)."),
                12.0,
                400.0,
                theme.muted_foreground,
            ));

        card = card.child(row().w_full().gap(10.0).child(quick_card).child(full_card));

        if full_active {
            if let Some((window, used)) = state.build_full_usage() {
                card = card.child(
                    col()
                        .w_full()
                        .gap(6.0)
                        .child(label(
                            format!("{window} limit · {}% used", used.round()),
                            12.0,
                            400.0,
                            theme.muted_foreground,
                        ))
                        .child(progress_bar(theme, used.round() as usize, 100, 480.0)),
                );
            }
        }
    }

    let model_hint = if has_model {
        format!("Uses {}", state.study_model_label(root))
    } else {
        state.study_model_label(root)
    };
    card = card.child(label(model_hint, 12.0, 400.0, theme.muted_foreground));

    if !viewer {
        let thorough = run_mode == EmptyRunMode::Full;
        let btn_caption = if state.study.generating {
            "Generating…".to_string()
        } else if thorough {
            format!("Generate full {noun}")
        } else {
            "Generate".to_string()
        };
        let (r, c) = (root.to_string(), course.to_string());
        card = card.child(row().w_full().child(button(
            theme,
            "study-empty-generate",
            &btn_caption,
            Tone::Primary,
            has_model && !state.study.generating && lectures > 0,
            move |s, _| s.start_study_generation(&r, &c, kind, thorough),
        )));
    }

    col().w_full().py(32.0).items_center().child(card)
}

/// Restart deck / quiz confirmation dialog.
pub fn restart_confirm_dialog(state: &State, theme: &Theme) -> Option<El> {
    let target = state.study.restart_confirm.as_ref()?;
    let (title, body_text, confirm_caption) = match target {
        RestartTarget::Cards { .. } => (
            "Restart this deck?",
            "Your grades are kept; only your place in the deck resets.",
            "Restart deck",
        ),
        RestartTarget::Quiz { .. } => (
            "Restart this quiz?",
            "Your past answers stay in your stats; the quiz starts again from question 1.",
            "Restart quiz",
        ),
    };
    let body = col()
        .w_full()
        .child(label(body_text, 13.5, 400.0, theme.muted_foreground));
    let foot = footer()
        .child(button(
            theme,
            "restart-cancel",
            "Cancel",
            Tone::Outline,
            true,
            |s, _| s.close_restart_confirm(),
        ))
        .child(button(
            theme,
            "restart-confirm",
            confirm_caption,
            Tone::Primary,
            true,
            |s, _| s.confirm_restart(),
        ));
    Some(dialog(
        theme,
        "restart-confirm-dialog",
        420.0,
        title,
        body,
        foot,
        |s| s.close_restart_confirm(),
    ))
}
