//! Library status pill and dropdown menu (UI inventory U2.4).

use rune::{col, icon, row, text, Color, Cursor, Cx, El, Family, TextStyle};

use crate::icons;
use crate::route::Route;
use crate::state::{job_kind_label, State, StatusTone};
use crate::theme::{Theme, HEADER_HEIGHT, RADIUS_LG, RADIUS_PILL, RADIUS_SM};

pub fn pill_button(state: &State, _cx: &mut Cx<State>, theme: &Theme) -> El {
    let status = state.library_status();
    let (bg, fg, dot_color) = match status.tone {
        StatusTone::Muted => (theme.muted, theme.muted_foreground, theme.faint_foreground),
        StatusTone::Running => (theme.accent, theme.accent_foreground, theme.primary),
        StatusTone::Warning => (
            theme.warning_surface,
            theme.warning_foreground,
            theme.warning_foreground,
        ),
        StatusTone::Error => (
            theme.destructive_surface,
            theme.destructive,
            theme.destructive,
        ),
        StatusTone::Ok => (theme.muted, theme.foreground, theme.success),
    };

    let mut pill = row()
        .key("status-pill-button")
        .h(30.0)
        .px(10.0)
        .gap(7.0)
        .items_center()
        .radius(RADIUS_PILL)
        .fill(bg)
        .border(1.0, theme.border)
        .cursor(Cursor::Pointer)
        .on_press(|s: &mut State| {
            s.status_menu_open = !s.status_menu_open;
        })
        .child(row().size(7.0, 7.0).radius(4.0).fill(dot_color))
        .child(
            text(status.label)
                .font(TextStyle::new(12.0, 500.0))
                .color(fg),
        );

    if status.has_unread_log {
        pill = pill.child(
            row()
                .key("status-pill-unread-dot")
                .size(6.0, 6.0)
                .radius(3.0)
                .fill(theme.info),
        );
    }

    pill.child(icon(&icons::CHEVRON_DOWN, 13.0).color(fg))
}

pub fn menu_overlay(state: &State, theme: &Theme) -> El {
    let status = state.library_status();
    let log_kbd = if cfg!(target_os = "macos") {
        "⌘`"
    } else {
        "Ctrl+`"
    };

    let mut menu = col()
        .key("status-pill-menu")
        .w(272.0)
        .padding(6.0)
        .gap(2.0)
        .radius(RADIUS_LG)
        .fill(theme.popover)
        .border(1.0, theme.border)
        .on_press(|_: &mut State| {});

    let update_label = if state.pending_file_count > 0 {
        format!("Update knowledge ({} new files)", state.pending_file_count)
    } else {
        "Update knowledge".to_string()
    };

    if status.can_update {
        menu = menu.child(menu_item(
            "status-menu-update",
            &icons::REFRESH,
            update_label,
            None,
            theme,
            |s| s.trigger_update_library(),
        ));
    }

    if status.has_conflict {
        menu = menu.child(menu_item(
            "status-menu-sync-conflict",
            &icons::ALERT_CIRCLE,
            "Resolve sync conflicts".into(),
            None,
            theme,
            |s| {
                if let Some(root) = s.conflicted_roots.first().cloned() {
                    s.open_conflict(&root);
                }
            },
        ));
    }

    if !state.live_jobs.is_empty() {
        for job in &state.live_jobs {
            let job_id = job.id.clone();
            let state_word = if job.queued { "queued" } else { "running" };
            let title = match job.course.as_deref().filter(|c| !c.is_empty()) {
                Some(course) => format!(
                    "Cancel {} · {} ({})",
                    job_kind_label(&job.kind),
                    course,
                    state_word
                ),
                None => format!("Cancel {} ({})", job_kind_label(&job.kind), state_word),
            };
            menu = menu.child(
                row()
                    .key(format!("status-menu-cancel-{}", job.id))
                    .w_full()
                    .h(32.0)
                    .px(8.0)
                    .gap(8.0)
                    .items_center()
                    .radius(RADIUS_SM)
                    .cursor(Cursor::Pointer)
                    .hover(theme.destructive_surface)
                    .on_press(move |s: &mut State| s.cancel_job(&job_id))
                    .child(icon(&icons::CLOSE, 14.0).color(theme.destructive))
                    .child(
                        text(title)
                            .font(TextStyle::new(13.0, 500.0))
                            .color(theme.destructive)
                            .grow(1.0)
                            .truncate(),
                    ),
            );
        }
        if state.live_jobs.len() > 1 {
            menu = menu.child(menu_item(
                "status-menu-cancel-all",
                &icons::CLOSE,
                "Cancel all jobs".into(),
                None,
                theme,
                |s| s.cancel_all_jobs(),
            ));
        }
    }

    menu = menu
        .child(menu_item(
            "status-menu-citations",
            &icons::CHECK,
            "Check citations".into(),
            None,
            theme,
            |s| s.trigger_check_citations(),
        ))
        .child(row().w_full().h(1.0).fill(theme.border))
        .child(menu_item(
            "status-menu-show-log",
            &icons::TERMINAL,
            if state.ui_state.state.log_open {
                "Hide log".into()
            } else {
                "Show log".into()
            },
            Some(log_kbd),
            theme,
            |s| {
                s.status_menu_open = false;
                s.toggle_log();
            },
        ))
        .child(menu_item(
            "status-menu-all-jobs",
            &icons::BRIEFCASE,
            "All jobs".into(),
            None,
            theme,
            |s| s.navigate(Route::Jobs { job: None }),
        ))
        .child(row().w_full().h(1.0).fill(theme.border))
        .child(
            row()
                .key("status-menu-provider")
                .w_full()
                .px(8.0)
                .py(6.0)
                .child(
                    text(state.active_provider_label())
                        .font(TextStyle::new(11.0, 500.0))
                        .color(theme.muted_foreground)
                        .truncate(),
                ),
        );

    col()
        .key("status-pill-menu-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(Color::TRANSPARENT)
        .on_press(|s: &mut State| s.status_menu_open = false)
        .child(
            row()
                .w_full()
                .pt(HEADER_HEIGHT + 4.0)
                .pr(52.0)
                .justify_end()
                .child(menu),
        )
}

fn menu_item(
    key: &'static str,
    ic: &'static rune::Icon,
    label: String,
    shortcut: Option<&'static str>,
    theme: &Theme,
    on_press: fn(&mut State),
) -> El {
    let mut item = row()
        .key(key)
        .w_full()
        .h(32.0)
        .px(8.0)
        .gap(8.0)
        .items_center()
        .radius(RADIUS_SM)
        .cursor(Cursor::Pointer)
        .hover(theme.muted)
        .on_press(on_press)
        .child(icon(ic, 14.0).color(theme.muted_foreground))
        .child(
            text(label)
                .font(TextStyle::new(13.0, 400.0))
                .color(theme.popover_foreground)
                .grow(1.0)
                .truncate(),
        );

    if let Some(kbd) = shortcut {
        item = item.child(
            text(kbd)
                .font(TextStyle::new(11.0, 500.0).family(Family::Mono))
                .color(theme.faint_foreground),
        );
    }

    item
}
