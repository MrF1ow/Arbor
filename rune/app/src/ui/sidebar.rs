//! Responsive sidebar (UI inventory U2.2, U2.3, U3.6.2, U3.6.7):
//! - Desktop (`>= 768 px`): fixed 236 px left rail, hidden by default under `1024 px` until first
//!   toggled (`sidebar_open: None`).
//! - Narrow (`< 768 px`): left-docked modal sheet with backdrop when toggled open.
//! - Shows Today (with total due badge), Ask, Jobs, per-library groups (switch active library on
//!   header click, `shared` tag, Remove library button + confirm dialog), class rows (icon/color
//!   swatch + picker popover, due badge), `"No classes yet"`, and inline `+ Add class` (Enter
//!   creates, Esc closes).
//! - Settings mode shows "Back to library" and the 5 Settings pages.

use arbor_core::settings::KnowledgeKind;
use rune::{
    col, icon, row, text, text_input, Color, Cursor, El, Key, KeyEvent, ScrollSpec, TextStyle,
};

use crate::icons;
use crate::route::{AskParams, ClassTab, Route, SettingsPage};
use crate::state::State;
use crate::theme::{Theme, RADIUS_LG, RADIUS_PILL, RADIUS_SM, SIDEBAR_WIDTH};
use crate::today_model::{
    course_color_index, course_display_name, course_icon_key, library_name_for_root,
    workspace_root_label, COURSE_COLOR_KEYS, COURSE_ICON_KEYS,
};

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
    let total_due = state.total_due_count();
    let roots = state.configured_roots();
    let active_root = state.active_root_path();

    let mut body = col()
        .w_full()
        .h_full()
        .px(10.0)
        .py(12.0)
        .gap(4.0)
        .scroll(ScrollSpec::default())
        .on_press(|s: &mut State| {
            if s.sidebar_add_class.open && s.sidebar_add_class.input.text.trim().is_empty() {
                s.sidebar_add_class.close();
            }
        })
        .child(nav_row_with_badge(
            "sidebar-nav-today",
            &icons::SUN,
            "Today",
            (total_due > 0).then(|| total_due.to_string()),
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

    if roots.is_empty() {
        body = body.child(
            row().px(8.0).py(6.0).child(
                text("No Knowledge folder")
                    .font(TextStyle::new(13.0, 400.0))
                    .color(theme.muted_foreground),
            ),
        );
    } else {
        for entry in &roots {
            let root = entry.path.clone();
            let label = workspace_root_label(entry, &roots);
            let is_active_lib = active_root.as_deref() == Some(root.as_str());
            let is_shared = entry.kind == KnowledgeKind::Shared;
            let is_viewer = state.is_viewer_of_root(&root);
            let courses = state.cached_courses_for_root(&root);
            let meta = state.cached_course_meta(&root);

            let root_switch = root.clone();
            let entry_remove = entry.clone();

            let mut lib_header = row()
                .key(format!("sidebar-lib-header-{root}"))
                .w_full()
                .px(8.0)
                .py(5.0)
                .gap(6.0)
                .items_center()
                .justify_between()
                .radius(RADIUS_SM)
                .hover(theme.muted)
                .child(
                    row()
                        .key(format!("sidebar-lib-switch-{root}"))
                        .grow(1.0)
                        .gap(6.0)
                        .items_center()
                        .cursor(Cursor::Pointer)
                        .on_press(move |s: &mut State| {
                            if let Err(msg) = s.switch_active_root(&root_switch) {
                                s.push_toast(crate::state::ToastVariant::Error, msg, None);
                            }
                            s.navigate(Route::Today);
                        })
                        .child(
                            text(label)
                                .font(TextStyle::new(
                                    12.0,
                                    if is_active_lib { 600.0 } else { 500.0 },
                                ))
                                .color(if is_active_lib {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground
                                })
                                .truncate(),
                        ),
                );

            let mut right = row().gap(4.0).items_center();
            if is_shared {
                right = right.child(
                    row()
                        .px(5.0)
                        .py(1.0)
                        .radius(RADIUS_PILL)
                        .fill(theme.muted)
                        .border(1.0, theme.border)
                        .child(
                            text("shared")
                                .font(TextStyle::new(10.0, 500.0))
                                .color(theme.muted_foreground),
                        ),
                );
            }
            right = right.child(
                row()
                    .key(format!("sidebar-lib-remove-{root}"))
                    .size(20.0, 20.0)
                    .items_center()
                    .justify_center()
                    .radius(4.0)
                    .cursor(Cursor::Pointer)
                    .hover(theme.destructive_surface)
                    .on_press(move |s: &mut State| {
                        s.remove_library_target = Some(entry_remove.clone());
                    })
                    .child(icon(&icons::TRASH, 11.5).color(theme.faint_foreground)),
            );
            lib_header = lib_header.child(right);
            body = body.child(lib_header);

            if courses.is_empty() {
                body = body.child(
                    row().px(12.0).py(4.0).child(
                        text("No classes yet")
                            .font(TextStyle::new(12.0, 400.0))
                            .color(theme.faint_foreground),
                    ),
                );
            } else {
                for course in &courses {
                    let is_active = matches!(
                        &state.route,
                        Route::Class { root: r, course: c, .. } if r == &root && c == course
                    );
                    let icon_key = course_icon_key(meta, course);
                    let swatch = course_color_index(meta, course)
                        .map(|i| theme.course_palette[i % theme.course_palette.len()])
                        .unwrap_or_else(|| theme.course_color(course));
                    let due = state.due_count_for_course(&root, course);

                    let root_nav = root.clone();
                    let course_nav = course.clone();
                    let root_pick = root.clone();
                    let course_pick = course.clone();

                    let mut icon_btn = row()
                        .key(format!("sidebar-course-icon-{root}-{course}"))
                        .size(20.0, 20.0)
                        .items_center()
                        .justify_center()
                        .radius(5.0)
                        .fill(swatch)
                        .child(
                            icon(icons::course_icon(icon_key), 11.5)
                                .color(theme.primary_foreground),
                        );
                    if !is_viewer {
                        icon_btn =
                            icon_btn
                                .cursor(Cursor::Pointer)
                                .on_press(move |s: &mut State| {
                                    s.icon_picker_target =
                                        Some((root_pick.clone(), course_pick.clone()));
                                });
                    }

                    let mut course_row = row()
                        .key(format!("sidebar-course-{root}-{course}"))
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
                            if s.active_root_path().as_deref() != Some(root_nav.as_str()) {
                                let _ = s.switch_active_root(&root_nav);
                            }
                            s.navigate(Route::Class {
                                root: root_nav.clone(),
                                course: course_nav.clone(),
                                tab: ClassTab::Overview,
                                tick: Vec::new(),
                            });
                        })
                        .child(icon_btn)
                        .child(
                            text(course_display_name(course))
                                .grow(1.0)
                                .font(TextStyle::new(13.0, if is_active { 600.0 } else { 400.0 }))
                                .color(if is_active {
                                    theme.accent_foreground
                                } else {
                                    theme.sidebar_foreground
                                })
                                .truncate(),
                        );

                    if due > 0 {
                        course_row = course_row.child(
                            row()
                                .key(format!("sidebar-course-due-{root}-{course}"))
                                .px(6.0)
                                .py(1.0)
                                .radius(RADIUS_PILL)
                                .fill(if is_active { theme.card } else { theme.muted })
                                .child(
                                    text(due.to_string())
                                        .font(TextStyle::new(10.5, 600.0))
                                        .color(theme.muted_foreground),
                                ),
                        );
                    }

                    body = body.child(course_row);
                }
            }
        }

        // Inline "+ Add class" for active library (U2.2, U3.6.2)
        if state.sidebar_add_class.open {
            let input = text_input(&state.sidebar_add_class.input, TextStyle::new(12.5, 400.0))
                .key("sidebar-add-class-input")
                .autofocus()
                .grow(1.0)
                .color(theme.foreground)
                .placeholder("Class name…", theme.faint_foreground)
                .on_edit(|s: &mut State| &mut s.sidebar_add_class.input)
                .on_submit(|s: &mut State, _| s.submit_sidebar_add_class())
                .chain_on_key_preview(|s: &mut State, ev: &KeyEvent, _| {
                    if ev.key == Key::Escape {
                        s.sidebar_add_class.close();
                        true
                    } else {
                        false
                    }
                });

            let mut form = col()
                .key("sidebar-add-class-form")
                .w_full()
                .px(6.0)
                .py(6.0)
                .gap(6.0)
                .on_press(|_: &mut State| {})
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .items_center()
                        .child(
                            row()
                                .grow(1.0)
                                .px(8.0)
                                .py(5.0)
                                .radius(RADIUS_SM)
                                .fill(theme.background)
                                .border(1.0, theme.border)
                                .child(input),
                        )
                        .child(
                            row()
                                .key("sidebar-add-class-submit")
                                .px(8.0)
                                .py(5.0)
                                .radius(RADIUS_SM)
                                .fill(theme.primary)
                                .cursor(Cursor::Pointer)
                                .on_press(|s: &mut State| s.submit_sidebar_add_class())
                                .child(
                                    text("Add")
                                        .font(TextStyle::new(11.5, 600.0))
                                        .color(theme.primary_foreground),
                                ),
                        ),
                );

            if let Some(err) = state.sidebar_add_class.error.as_deref() {
                form = form.child(
                    text(err)
                        .key("sidebar-add-class-error")
                        .font(TextStyle::new(11.0, 500.0))
                        .color(theme.destructive),
                );
            }
            body = body.child(form);
        } else {
            body = body.child(
                row()
                    .key("sidebar-add-class-btn")
                    .w_full()
                    .h(30.0)
                    .px(8.0)
                    .gap(6.0)
                    .items_center()
                    .radius(RADIUS_SM)
                    .cursor(Cursor::Pointer)
                    .hover(theme.muted)
                    .on_press(|s: &mut State| s.sidebar_add_class.open_fresh())
                    .child(icon(&icons::PLUS, 13.0).color(theme.muted_foreground))
                    .child(
                        text("Add class")
                            .font(TextStyle::new(12.5, 500.0))
                            .color(theme.muted_foreground),
                    ),
            );
        }
    }

    body
}

/// Remove library confirmation dialog (U2.2, Esc closes per U3.6.7).
pub fn remove_library_overlay(state: &State, theme: &Theme) -> El {
    let Some(target) = state.remove_library_target.as_ref() else {
        return col();
    };
    let roots = state.configured_roots();
    let label = library_name_for_root(&target.path, &roots);

    let modal = col()
        .key("remove-library-dialog")
        .w(420.0)
        .max_w(420.0)
        .padding(22.0)
        .gap(14.0)
        .radius(RADIUS_LG)
        .fill(theme.popover)
        .border(1.0, theme.border)
        .on_press(|_: &mut State| {})
        .child(
            text(format!("Remove {label}?"))
                .font(TextStyle::new(16.0, 600.0))
                .color(theme.foreground),
        )
        .child(
            text("Arbor will stop showing this library. Its folder and files stay on disk.")
                .font(TextStyle::new(13.0, 400.0))
                .color(theme.muted_foreground),
        )
        .child(
            row()
                .w_full()
                .gap(8.0)
                .justify_end()
                .child(
                    row()
                        .key("remove-library-cancel")
                        .px(12.0)
                        .py(7.0)
                        .radius(RADIUS_SM)
                        .fill(theme.muted)
                        .border(1.0, theme.border)
                        .cursor(Cursor::Pointer)
                        .on_press(|s: &mut State| s.remove_library_target = None)
                        .child(
                            text("Cancel")
                                .font(TextStyle::new(13.0, 500.0))
                                .color(theme.foreground),
                        ),
                )
                .child(
                    row()
                        .key("remove-library-confirm")
                        .px(14.0)
                        .py(7.0)
                        .radius(RADIUS_SM)
                        .fill(theme.destructive)
                        .cursor(Cursor::Pointer)
                        .on_press(|s: &mut State| s.confirm_remove_library())
                        .child(
                            text("Remove library")
                                .font(TextStyle::new(13.0, 500.0))
                                .color(theme.primary_foreground),
                        ),
                ),
        );

    col()
        .key("remove-library-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(theme.backdrop)
        .items_center()
        .justify_center()
        .on_press(|s: &mut State| s.remove_library_target = None)
        .child(modal)
}

/// Course icon & color picker popover (U2.2, Esc closes per U3.6.7).
pub fn icon_picker_overlay(state: &State, theme: &Theme) -> El {
    let Some((root, course)) = state.icon_picker_target.as_ref() else {
        return col();
    };
    let meta = state.cached_course_meta(root);
    let current_icon = course_icon_key(meta, course).to_string();
    let current_color = meta
        .and_then(|m| m.get(course))
        .and_then(|e| e.color.clone());

    let mut color_row = row().w_full().gap(8.0).items_center();
    for (idx, &(color_key, _label)) in COURSE_COLOR_KEYS.iter().enumerate() {
        let swatch = theme.course_palette[idx % theme.course_palette.len()];
        let selected = current_color.as_deref() == Some(color_key);
        let r = root.clone();
        let c = course.clone();
        let ic = Some(current_icon.clone());
        let ck = color_key.to_string();
        color_row = color_row.child(
            row()
                .key(format!("icon-picker-color-{color_key}"))
                .size(22.0, 22.0)
                .radius(11.0)
                .fill(swatch)
                .border(
                    if selected { 2.0 } else { 1.0 },
                    if selected {
                        theme.foreground
                    } else {
                        theme.border
                    },
                )
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut State| {
                    s.update_course_icon_and_color(&r, &c, ic.clone(), Some(ck.clone()));
                }),
        );
    }

    let mut icon_grid = col().w_full().gap(6.0);
    for chunk in COURSE_ICON_KEYS.chunks(6) {
        let mut r_el = row().w_full().gap(6.0);
        for &(icon_key, _label) in chunk {
            let selected = current_icon == icon_key;
            let r = root.clone();
            let c = course.clone();
            let col_opt = current_color.clone();
            let ik = icon_key.to_string();
            r_el = r_el.child(
                row()
                    .key(format!("icon-picker-icon-{icon_key}"))
                    .size(34.0, 34.0)
                    .items_center()
                    .justify_center()
                    .radius(RADIUS_SM)
                    .fill(if selected { theme.accent } else { theme.muted })
                    .border(
                        1.0,
                        if selected {
                            theme.primary
                        } else {
                            theme.border
                        },
                    )
                    .cursor(Cursor::Pointer)
                    .on_press(move |s: &mut State| {
                        s.update_course_icon_and_color(&r, &c, Some(ik.clone()), col_opt.clone());
                    })
                    .child(icon(icons::course_icon(icon_key), 16.0).color(theme.foreground)),
            );
        }
        icon_grid = icon_grid.child(r_el);
    }

    let r_reset = root.clone();
    let c_reset = course.clone();
    let modal = col()
        .key("course-icon-picker")
        .w(280.0)
        .padding(16.0)
        .gap(12.0)
        .radius(RADIUS_LG)
        .fill(theme.popover)
        .border(1.0, theme.border)
        .on_press(|_: &mut State| {})
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    text(format!("Icon · {}", course_display_name(course)))
                        .font(TextStyle::new(13.5, 600.0))
                        .color(theme.foreground)
                        .truncate(),
                )
                .child(
                    row()
                        .key("course-icon-picker-close")
                        .size(22.0, 22.0)
                        .items_center()
                        .justify_center()
                        .radius(4.0)
                        .cursor(Cursor::Pointer)
                        .on_press(|s: &mut State| s.icon_picker_target = None)
                        .child(icon(&icons::CLOSE, 13.0).color(theme.muted_foreground)),
                ),
        )
        .child(color_row)
        .child(icon_grid)
        .child(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .child(
                    row()
                        .key("course-icon-picker-reset")
                        .px(8.0)
                        .py(4.0)
                        .radius(RADIUS_SM)
                        .cursor(Cursor::Pointer)
                        .hover(theme.muted)
                        .on_press(move |s: &mut State| {
                            s.update_course_icon_and_color(&r_reset, &c_reset, None, None);
                        })
                        .child(
                            text("Reset")
                                .font(TextStyle::new(12.0, 500.0))
                                .color(theme.muted_foreground),
                        ),
                )
                .child(
                    row()
                        .key("course-icon-picker-done")
                        .px(10.0)
                        .py(4.0)
                        .radius(RADIUS_SM)
                        .fill(theme.primary)
                        .cursor(Cursor::Pointer)
                        .on_press(|s: &mut State| s.icon_picker_target = None)
                        .child(
                            text("Done")
                                .font(TextStyle::new(12.0, 500.0))
                                .color(theme.primary_foreground),
                        ),
                ),
        );

    col()
        .key("course-icon-picker-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(theme.backdrop)
        .items_center()
        .justify_center()
        .on_press(|s: &mut State| s.icon_picker_target = None)
        .child(modal)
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
    nav_row_with_badge(key, ic, label, None, active, theme, on_press)
}

fn nav_row_with_badge(
    key: &'static str,
    ic: &'static rune::Icon,
    label: &'static str,
    badge: Option<String>,
    active: bool,
    theme: &Theme,
    on_press: fn(&mut State),
) -> El {
    let mut r = row()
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
                .grow(1.0)
                .font(TextStyle::new(13.0, if active { 600.0 } else { 500.0 }))
                .color(if active {
                    theme.accent_foreground
                } else {
                    theme.sidebar_foreground
                }),
        );

    if let Some(b) = badge {
        r = r.child(
            row()
                .key(format!("{key}-badge"))
                .px(6.0)
                .py(1.0)
                .radius(RADIUS_PILL)
                .fill(if active { theme.card } else { theme.muted })
                .child(
                    text(b)
                        .font(TextStyle::new(10.5, 600.0))
                        .color(theme.muted_foreground),
                ),
        );
    }

    r
}
