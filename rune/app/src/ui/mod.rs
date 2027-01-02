//! Root shell composition, `AppSpec`, global keymap capture, B121 start-error view, and D35/B151
//! quit lifecycle.

pub mod ask;
pub mod cards;
pub mod class;
pub mod dialogs;
pub mod first_run;
pub mod jobs;
pub mod log_drawer;
pub mod map;
pub mod overview;
pub mod quiz;
pub mod read;
pub mod search_palette;
pub mod sidebar;
pub mod status_pill;
pub mod study_common;
pub mod toasts;
pub mod today;
pub mod top_bar;
pub mod widgets;

use std::time::Duration;

use rune::{
    col, el, icon, row, text, App, AppSpec, CpuFirst, Cursor, Cx, El, KeyEvent, QuitCleanup,
    TextStyle, Tx,
};

use crate::cli::Run;
use crate::icons;
use crate::keymap::{
    resolve_cards_key, resolve_global_shortcut, resolve_map_key, resolve_quiz_key, CardsKey,
    MapKey, QuizKey,
};
use crate::route::{ClassTab, Route};
use crate::scenes;
use crate::state::State;
use crate::theme::{
    Theme, FONTS, FONT_MONO, FONT_SANS, RADIUS_LG, RADIUS_MD, WINDOW_DEFAULT_SIZE, WINDOW_MIN_SIZE,
};

pub const QUIT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(135);

pub fn spec() -> AppSpec<State> {
    spec_with_init(State::new_live)
}

pub fn spec_with_init(init: fn() -> State) -> AppSpec<State> {
    let mut spec = AppSpec::new("Arbor", WINDOW_DEFAULT_SIZE, init, view);
    spec.min_size = Some(WINDOW_MIN_SIZE);
    spec.fonts = FONTS;
    spec.families = (FONT_SANS, FONT_MONO);
    spec.poll = Some(poll);
    spec.scenes = scenes::SCENES;
    spec.setup = Some(|state, waker| {
        state.event_sink.set_waker(waker.clone());
        state.main_thread.set_waker(waker);
    });
    spec
}

/// The app for a checked run. A headless run (`--snap`, `--script`, `--tree`) gets `CpuFirst::Off`
/// so a host with no GPU exits 1 rather than silently falling back to CPU. Runs that select a demo
/// scene (`--scene`) or list scenes/help use an offline placeholder initializer so demo snapshots
/// never start `Core` or touch configured libraries; headless live runs (`--script` without
/// `--scene`) still use `State::new_live` to exercise the configured library.
#[cfg(test)]
pub fn app(run: Run) -> App<State> {
    app_for_args(run, &[])
}

pub fn app_for_args(run: Run, args: &[String]) -> App<State> {
    let offline_init = matches!(run, Run::Help)
        || (matches!(run, Run::Headless)
            && args.iter().any(|a| {
                a == "--scene"
                    || a.starts_with("--scene=")
                    || a == "--rune-scene"
                    || a.starts_with("--rune-scene=")
                    || a == "--list-scenes"
            }));
    let spec = if offline_init {
        spec_with_init(State::new_headless)
    } else {
        spec()
    };
    let app = app_from_spec(spec);
    match run {
        Run::Headless => app.cpu_first(CpuFirst::Off),
        Run::Window | Run::Help => app,
    }
}

pub fn app_from_spec(spec: AppSpec<State>) -> App<State> {
    App::new(spec)
        .centered()
        .on_key_capture(handle_key_capture)
        .on_quit_cleanup(QUIT_CLEANUP_TIMEOUT, handle_quit_cleanup)
        .on_quit(handle_quit_immediate)
}

fn poll(state: &mut State, clock: f64, tx: &mut Tx) -> bool {
    state.poll(clock, tx)
}

fn handle_key_capture(state: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if state.start_error.is_some() {
        return false;
    }
    let typing = tx
        .focused()
        .is_some_and(|k| k.ends_with("-input") || k.contains("text-input"));
    let ctx = state.shortcut_context(typing);
    if let Some(shortcut) = resolve_global_shortcut(ev, ctx, state.search.open) {
        let handled = state.apply_shortcut(shortcut);
        if state.search.open && state.search.needs_focus {
            state.search.needs_focus = false;
            tx.focus_when_shown("search-palette-input", false);
        }
        return handled;
    }
    match &state.route {
        Route::Class {
            root,
            course,
            tab: ClassTab::Cards { .. },
            ..
        } => {
            let Some(active) = state
                .study
                .cards_active
                .as_ref()
                .filter(|a| a.root == *root && a.course == *course)
            else {
                return false;
            };
            let flipped = active.review.flipped;
            if let Some(action) = resolve_cards_key(ev, ctx, flipped) {
                return match action {
                    CardsKey::Flip => state.cards_flip(),
                    CardsKey::Previous => state.cards_previous(),
                    CardsKey::Next => state.cards_next(),
                    CardsKey::Grade(g) => state.cards_grade(g),
                };
            }
        }
        Route::Class {
            root,
            course,
            tab: ClassTab::Quiz { .. },
            ..
        } => {
            let Some(active) = state
                .study
                .quiz_active
                .as_ref()
                .filter(|a| a.root == *root && a.course == *course)
            else {
                return false;
            };
            let submitted = active.review.submitted;
            if let Some(action) = resolve_quiz_key(ev, ctx, submitted) {
                return match action {
                    QuizKey::Select(idx) => state.quiz_select(idx),
                    QuizKey::Enter => state.quiz_enter(),
                    QuizKey::Previous => state.quiz_previous(),
                    QuizKey::Next => state.quiz_next(),
                };
            }
        }
        Route::Class {
            tab: ClassTab::Map { .. },
            ..
        } if tx.focused() != Some("log-drawer-resize-handle") => {
            if let Some(action) = resolve_map_key(ev, ctx) {
                return match action {
                    MapKey::Previous => state.map_step_concept(-1),
                    MapKey::Next => state.map_step_concept(1),
                };
            }
        }
        _ => {}
    }
    false
}

fn handle_quit_cleanup(state: &mut State, cleanup: QuitCleanup, _tx: &mut Tx) {
    if let Some(core) = state.prepare_graceful_quit() {
        std::thread::spawn(move || {
            core.shutdown();
            cleanup.finish();
        });
    } else {
        cleanup.finish();
    }
}

fn handle_quit_immediate(state: &mut State, _tx: &mut Tx) {
    state.quit_immediately();
}

pub fn view(state: &State, cx: &mut Cx<State>) -> El {
    let env = cx.env();
    let theme = Theme::for_appearance(state.appearance(), env.system_dark);

    if let Some(err) = state.start_error.as_deref() {
        return start_error_view(err, &theme);
    }

    let is_mobile = state.is_mobile();
    let mut main_row = row().w_full().grow(1.0);
    if !is_mobile && state.sidebar_visible() {
        main_row = main_row.child(sidebar::desktop_sidebar(state, &theme));
    }

    let mut content_col = col()
        .key("shell-main-column")
        .grow(1.0)
        .h_full()
        .fill(theme.background)
        .child(route_view(state, cx, &theme));

    if state.ui_state.state.log_open {
        content_col = content_col.child(log_drawer::view(state, &theme));
    }

    main_row = main_row.child(content_col);

    let shell = col()
        .key("app-shell-root")
        .w_full()
        .h_full()
        .fill(theme.background)
        .on_layout(|s: &mut State, rect: [f32; 4]| {
            if (s.window_size.0 - rect[2]).abs() > 0.5 || (s.window_size.1 - rect[3]).abs() > 0.5 {
                s.window_size = (rect[2], rect[3]);
                if !s.is_mobile() {
                    s.mobile_sidebar_open = false;
                }
            }
        })
        .child(top_bar::view(state, cx, &theme))
        .child(dialogs::banners(state, &theme))
        .child(main_row);

    let mut layers = el().w_full().h_full().child(shell);

    if is_mobile && state.mobile_sidebar_open {
        layers = layers.child(sidebar::mobile_sheet(state, &theme));
    }

    if state.status_menu_open {
        layers = layers.child(status_pill::menu_overlay(state, &theme));
    }

    if state.icon_picker_target.is_some() {
        layers = layers.child(sidebar::icon_picker_overlay(state, &theme));
    }

    if state.remove_library_target.is_some() {
        layers = layers.child(sidebar::remove_library_overlay(state, &theme));
    }

    if state.join_dialog.open {
        layers = layers.child(first_run::join_library_overlay(state, &theme));
    }

    if state.read.make_card.open {
        layers = layers.child(read::make_card_overlay(state, &theme));
    }

    if let Some(dialog) = dialogs::overlay(state, &theme) {
        layers = layers.child(dialog);
    }

    if let Some(layer) = ask::overlay(state, &theme) {
        layers = layers.child(layer);
    }

    if let Some(dialog) = study_common::restart_confirm_dialog(state, &theme) {
        layers = layers.child(dialog);
    }

    if state.search.open {
        layers = layers.child(search_palette::overlay(state, cx, &theme));
    }

    if !state.toasts.is_empty() {
        layers = layers.child(toasts::overlay(state, &theme));
    }

    layers
}

/// B121: full-window error screen when `Core::start` fails.
fn start_error_view(message: &str, theme: &Theme) -> El {
    col()
        .key("start-error-screen")
        .w_full()
        .h_full()
        .fill(theme.background)
        .center()
        .padding(24.0)
        .child(
            col()
                .w(440.0)
                .padding(24.0)
                .gap(12.0)
                .radius(RADIUS_LG)
                .fill(theme.card)
                .border(1.0, theme.border)
                .child(
                    row()
                        .gap(10.0)
                        .items_center()
                        .child(icon(&icons::ALERT_CIRCLE, 20.0).color(theme.destructive))
                        .child(
                            text("Arbor couldn't start")
                                .font(TextStyle::new(16.0, 600.0))
                                .color(theme.foreground),
                        ),
                )
                .child(
                    text(message.to_string())
                        .font(TextStyle::new(13.0, 400.0))
                        .color(theme.muted_foreground),
                )
                .child(
                    row().justify_end().pt(8.0).child(
                        row()
                            .key("start-error-quit-button")
                            .h(34.0)
                            .px(16.0)
                            .items_center()
                            .radius(RADIUS_MD)
                            .fill(theme.primary)
                            .hover(theme.primary_hover)
                            .cursor(Cursor::Pointer)
                            .on_press(|_: &mut State, tx: &mut Tx| tx.request_quit())
                            .child(
                                text("Quit")
                                    .font(TextStyle::new(13.0, 600.0))
                                    .color(theme.primary_foreground),
                            ),
                    ),
                ),
        )
}

fn route_view(state: &State, cx: &mut Cx<State>, theme: &Theme) -> El {
    if state.settings_error.is_some() {
        return today::settings_error_view(state, theme);
    }
    match &state.route {
        Route::Today => {
            if state.configured_roots().is_empty() {
                first_run::view(state, cx, theme, false, None)
            } else {
                today::view(state, cx, theme)
            }
        }
        Route::Welcome { add_class, root } => {
            first_run::view(state, cx, theme, *add_class, root.as_deref())
        }
        Route::Class {
            root, course, tab, ..
        } => class::view(state, cx, theme, root, course, tab),
        Route::Jobs { .. } => jobs::view(state, theme),
        Route::Ask(_) if state.configured_roots().is_empty() => {
            first_run::view(state, cx, theme, false, None)
        }
        Route::Ask(_) => ask::library_view(state, theme),
        _ => route_placeholder(state, theme),
    }
}

pub(super) fn route_placeholder(state: &State, theme: &Theme) -> El {
    let (heading, subtitle) = match &state.route {
        Route::Today => (
            "Today".to_string(),
            "Shell ready — Today, Class, Study, Ask, Jobs, and Settings screens land in P5–P11."
                .to_string(),
        ),
        Route::Welcome { .. } => (
            "Welcome to Arbor".to_string(),
            "Pick a Knowledge folder to get started.".to_string(),
        ),
        Route::Ask(_) => ("Ask".to_string(), String::new()),
        Route::Jobs { job } => (
            "Jobs".to_string(),
            match job.as_deref() {
                Some(id) => format!("Inspecting job {id}"),
                None => "Library updates and study jobs".to_string(),
            },
        ),
        Route::Settings(page) => (
            format!("Settings · {}", page.label()),
            "Settings pages land in P10.".to_string(),
        ),
        Route::Class { course, tab, .. } => (
            format!("{course} · {}", tab.label()),
            "Class screens land in P6–P8.".to_string(),
        ),
    };

    col()
        .key("route-placeholder")
        .w_full()
        .grow(1.0)
        .padding(28.0)
        .gap(8.0)
        .child(
            text(heading)
                .font(TextStyle::new(22.0, 600.0))
                .color(theme.foreground),
        )
        .child(
            text(subtitle)
                .font(TextStyle::new(14.0, 400.0))
                .color(theme.muted_foreground),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_titled_arbor_sized_1100_by_760_and_centred() {
        assert_eq!(spec().title, "Arbor");
        assert_eq!(spec().size, (1100.0, 760.0));
        assert_eq!(spec().min_size, Some(WINDOW_MIN_SIZE));
        for run in [Run::Window, Run::Headless, Run::Help] {
            assert!(app(run).placement.centered, "{run:?}");
        }
    }

    /// Closing the window (⌘W, Rune's Window menu Close) quits the app: nothing keeps it running.
    #[test]
    fn closing_the_window_quits_the_app() {
        for run in [Run::Window, Run::Headless, Run::Help] {
            assert!(!app(run).keep_running, "{run:?}");
        }
    }

    #[test]
    fn a_headless_run_stays_on_the_gpu() {
        assert_eq!(app(Run::Headless).cpu_first, CpuFirst::Off);
    }

    #[test]
    fn the_window_keeps_rune_s_default_cpu_first_start() {
        assert_eq!(app(Run::Window).cpu_first, CpuFirst::default());
        assert_ne!(app(Run::Window).cpu_first, CpuFirst::Off);
        assert_eq!(app(Run::Help).cpu_first, CpuFirst::default());
    }
}
