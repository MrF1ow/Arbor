//! Responsive sidebar shell (UI inventory U2.3):
//! - Desktop (`>= 768 px`): fixed 236 px left rail, hidden by default under `1024 px` until first
//!   toggled (`sidebar_open: None`).
//! - Narrow (`< 768 px`): left-docked modal sheet with backdrop when toggled open.
//! - Settings mode shows "Back to library" and the 5 Settings pages (General, Provider, Library,
//!   Sync, Shortcuts; D15/D19).

use rune::{col, icon, row, text, Color, Cursor, El, ScrollSpec, TextStyle};

use crate::icons;
use crate::route::{AskParams, ClassTab, Route, SettingsPage};
use crate::state::State;
use crate::theme::{Theme, RADIUS_SM, SIDEBAR_WIDTH};

pub fn desktop_sidebar(state: &State, theme: &Theme) -> El {
    col()
        .key("app-sidebar")
        .w(SIDEBAR_WIDTH)
        .h_full()
        .fill(theme.sidebar)
        .border_sides([0.0, 1.0, 0.0, 0.0], theme.border)
        .child(sidebar_body(state, theme))
}

pub fn mobile_sheet(state: &State, theme: &Theme) -> El {
    row()
        .key("app-sidebar-sheet-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(theme.backdrop)
        .on_press(|s: &mut State| s.close_mobile_sidebar())
        .child(
            col()
                .key("app-sidebar-sheet")
                .w(SIDEBAR_WIDTH)
                .h_full()
                .fill(theme.sidebar)
                .border_sides([0.0, 1.0, 0.0, 0.0], theme.border)
                .on_press(|_: &mut State| {})
                .child(sidebar_body(state, theme)),
        )
}

fn sidebar_body(state: &State, theme: &Theme) -> El {
    if let Route::Settings(active_page) = state.route {
        return settings_sidebar(active_page, theme);
    }

    let on_today = matches!(state.route, Route::Today);
    let on_ask = matches!(state.route, Route::Ask(_));
    let on_jobs = matches!(state.route, Route::Jobs { .. });

    let mut body = col()
        .w_full()
        .h_full()
        .px(10.0)
        .py(12.0)
        .gap(4.0)
        .scroll(ScrollSpec::default())
        .child(nav_row(
            "sidebar-nav-today",
            &icons::SUN,
            "Today",
            on_today,
            theme,
            |s| s.navigate(Route::Today),
        ))
        .child(nav_row(
            "sidebar-nav-ask",
            &icons::MESSAGE_SQUARE,
            "Ask",
            on_ask,
            theme,
            |s| s.navigate(Route::Ask(AskParams::default())),
        ))
        .child(nav_row(
            "sidebar-nav-jobs",
            &icons::BRIEFCASE,
            "Jobs",
            on_jobs,
            theme,
            |s| s.navigate(Route::Jobs { job: None }),
        ));

    body = body.child(
        row().px(8.0).py(10.0).child(
            text("LIBRARIES")
                .font(TextStyle::new(11.0, 600.0))
                .color(theme.faint_foreground),
        ),
    );

    if state.courses_by_root.is_empty() {
        body = body.child(
            row().px(8.0).py(6.0).child(
                text("No Knowledge folder")
                    .font(TextStyle::new(13.0, 400.0))
                    .color(theme.muted_foreground),
            ),
        );
    } else {
        for (root, name, courses) in &state.courses_by_root {
            body = body.child(
                row().px(8.0).py(4.0).child(
                    text(name.clone())
                        .font(TextStyle::new(12.0, 600.0))
                        .color(theme.muted_foreground)
                        .truncate(),
                ),
            );
            for course in courses {
                let is_active = matches!(
                    &state.route,
                    Route::Class { root: r, course: c, .. } if r == root && c == course
                );
                let dot_color = theme.course_color(course);
                let root_owned = root.clone();
                let course_owned = course.clone();
                let key = format!("sidebar-course-{root}-{course}");
                body = body.child(
                    row()
                        .key(key)
                        .w_full()
                        .h(32.0)
                        .px(8.0)
                        .gap(8.0)
                        .items_center()
                        .radius(RADIUS_SM)
                        .cursor(Cursor::Pointer)
                        .fill(if is_active {
                            theme.accent
                        } else {
                            Color::TRANSPARENT
                        })
                        .hover(if is_active { theme.accent } else { theme.muted })
                        .on_press(move |s: &mut State| {
                            s.navigate(Route::Class {
                                root: root_owned.clone(),
                                course: course_owned.clone(),
                                tab: ClassTab::Overview,
                                tick: Vec::new(),
                            });
                        })
                        .child(row().size(8.0, 8.0).radius(4.0).fill(dot_color))
                        .child(
                            text(course.clone())
                                .font(TextStyle::new(13.0, if is_active { 600.0 } else { 400.0 }))
                                .color(if is_active {
                                    theme.accent_foreground
                                } else {
                                    theme.sidebar_foreground
                                })
                                .truncate(),
                        ),
                );
            }
        }
    }

    body
}

fn settings_sidebar(active: SettingsPage, theme: &Theme) -> El {
    let mut body = col()
        .w_full()
        .h_full()
        .px(10.0)
        .py(12.0)
        .gap(4.0)
        .child(nav_row(
            "sidebar-back-to-library",
            &icons::CHEVRON_LEFT,
            "Back to library",
            false,
            theme,
            |s| s.navigate(Route::Today),
        ))
        .child(
            row().px(8.0).py(10.0).child(
                text("SETTINGS")
                    .font(TextStyle::new(11.0, 600.0))
                    .color(theme.faint_foreground),
            ),
        );

    for page in SettingsPage::ALL {
        let is_active = page == active;
        body = body.child(
            row()
                .key(format!("sidebar-settings-{}", page.label()))
                .w_full()
                .h(32.0)
                .px(10.0)
                .items_center()
                .radius(RADIUS_SM)
                .cursor(Cursor::Pointer)
                .fill(if is_active {
                    theme.accent
                } else {
                    Color::TRANSPARENT
                })
                .hover(if is_active { theme.accent } else { theme.muted })
                .on_press(move |s: &mut State| s.navigate(Route::Settings(page)))
                .child(
                    text(page.label())
                        .font(TextStyle::new(13.0, if is_active { 600.0 } else { 400.0 }))
                        .color(if is_active {
                            theme.accent_foreground
                        } else {
                            theme.sidebar_foreground
                        }),
                ),
        );
    }

    body
}

fn nav_row(
    key: &'static str,
    ic: &'static rune::Icon,
    label: &'static str,
    active: bool,
    theme: &Theme,
    on_press: fn(&mut State),
) -> El {
    row()
        .key(key)
        .w_full()
        .h(32.0)
        .px(8.0)
        .gap(8.0)
        .items_center()
        .radius(RADIUS_SM)
        .cursor(Cursor::Pointer)
        .fill(if active {
            theme.accent
        } else {
            Color::TRANSPARENT
        })
        .hover(if active { theme.accent } else { theme.muted })
        .on_press(on_press)
        .child(icon(ic, 15.0).color(if active {
            theme.accent_foreground
        } else {
            theme.muted_foreground
        }))
        .child(
            text(label)
                .font(TextStyle::new(13.0, if active { 600.0 } else { 500.0 }))
                .color(if active {
                    theme.accent_foreground
                } else {
                    theme.sidebar_foreground
                }),
        )
}
