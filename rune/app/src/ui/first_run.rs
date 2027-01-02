//! First run screen (U1.2, U2.9) and Join shared library dialog (U3.6.7).

use rune::{
    col, icon, row, text, text_input, Cursor, Cx, El, FileDialogOptions, Key, KeyEvent, ScrollSpec,
    TextStyle, Tx,
};

use crate::icons;
use crate::state::{State, ToastVariant};
use crate::theme::{Theme, RADIUS_LG, RADIUS_MD, RADIUS_SM};

/// Opens the native folder picker and activates the chosen Knowledge folder.
pub fn trigger_choose_folder(tx: &mut Tx) {
    let opts = FileDialogOptions {
        title: "Choose your Knowledge folder".into(),
        ..FileDialogOptions::default()
    };
    tx.open_folder::<State>(opts, |s, result, _tx| match result {
        Ok(Some(path)) => {
            let path_str = path.display().to_string();
            if let Err(msg) = s.activate_knowledge_root(&path_str) {
                s.push_toast(ToastVariant::Error, msg, None);
            }
        }
        Ok(None) => {}
        Err(err) => {
            s.push_toast(ToastVariant::Error, err.to_string(), None);
        }
    });
}

/// First run screen: 3-step onboarding (Choose folder / Join shared library -> Add class -> Update).
pub fn view(
    state: &State,
    _cx: &mut Cx<State>,
    theme: &Theme,
    add_class_mode: bool,
    explicit_root: Option<&str>,
) -> El {
    let active_root = explicit_root
        .map(str::to_string)
        .or_else(|| state.active_root_path());
    let has_folder = active_root.is_some();

    let step1 = step_card(
        "1",
        "Choose your Knowledge folder",
        has_folder,
        if let Some(ref root) = active_root {
            col()
                .w_full()
                .gap(8.0)
                .child(
                    text(root.clone())
                        .key("first-run-chosen-folder")
                        .font(TextStyle::new(12.5, 500.0))
                        .color(theme.foreground),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(secondary_button(
                            "first-run-change-folder",
                            "Change folder…",
                            &icons::FOLDER_OPEN,
                            theme,
                            |_s, tx| trigger_choose_folder(tx),
                        ))
                        .child(secondary_button(
                            "first-run-join-shared",
                            "Join a shared library",
                            &icons::USERS,
                            theme,
                            |s, _tx| s.join_dialog.open_fresh(),
                        )),
                )
        } else {
            col()
                .w_full()
                .gap(10.0)
                .child(
                    text("Pick a local folder where Arbor keeps your classes, notes, and study decks — or join a shared library.")
                        .font(TextStyle::new(13.0, 400.0))
                        .color(theme.muted_foreground),
                )
                .child(
                    row()
                        .gap(10.0)
                        .child(primary_button(
                            "first-run-choose-folder",
                            "Choose folder…",
                            &icons::FOLDER_OPEN,
                            theme,
                            |_s, tx| trigger_choose_folder(tx),
                        ))
                        .child(secondary_button(
                            "first-run-join-shared",
                            "Join a shared library",
                            &icons::USERS,
                            theme,
                            |s, _tx| s.join_dialog.open_fresh(),
                        )),
                )
        },
        theme,
    );

    let step2_body = if let Some(root) = active_root.clone() {
        let root_submit = root.clone();
        let root_btn = root.clone();
        let input = text_input(&state.welcome_add_class.input, TextStyle::new(13.5, 400.0))
            .key("welcome-add-class-input")
            .grow(1.0)
            .color(theme.foreground)
            .placeholder("e.g. Cell Biology", theme.faint_foreground)
            .on_edit(|s: &mut State| &mut s.welcome_add_class.input)
            .on_submit(move |s: &mut State, _| s.submit_welcome_add_class(&root_submit))
            .chain_on_key_preview(|s: &mut State, ev: &KeyEvent, _| {
                if ev.key == Key::Escape {
                    s.welcome_add_class.close();
                    true
                } else {
                    false
                }
            });

        let mut body = col()
            .w_full()
            .gap(8.0)
            .child(
                text("Create your first class folder inside your Knowledge library.")
                    .font(TextStyle::new(13.0, 400.0))
                    .color(theme.muted_foreground),
            )
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .child(
                        row()
                            .grow(1.0)
                            .px(10.0)
                            .py(7.0)
                            .radius(RADIUS_SM)
                            .fill(theme.background)
                            .border(1.0, theme.border)
                            .child(input),
                    )
                    .child(
                        row()
                            .key("welcome-create-class-btn")
                            .px(14.0)
                            .py(8.0)
                            .radius(RADIUS_SM)
                            .fill(theme.primary)
                            .cursor(Cursor::Pointer)
                            .on_press(move |s: &mut State| s.submit_welcome_add_class(&root_btn))
                            .child(
                                text(if state.welcome_add_class.busy {
                                    "Creating…"
                                } else {
                                    "Create class"
                                })
                                .font(TextStyle::new(13.0, 500.0))
                                .color(theme.primary_foreground),
                            ),
                    ),
            );

        if let Some(err) = state.welcome_add_class.error.as_deref() {
            body = body.child(
                text(err)
                    .key("welcome-add-class-error")
                    .font(TextStyle::new(12.0, 500.0))
                    .color(theme.destructive),
            );
        }
        body
    } else {
        text(if add_class_mode {
            "Choose a Knowledge folder first to create a class."
        } else {
            "Once you pick a folder, add your first class here."
        })
        .font(TextStyle::new(13.0, 400.0))
        .color(theme.faint_foreground)
    };

    let step2 = step_card("2", "Add your first class", false, step2_body, theme);

    let step3 = step_card(
        "3",
        "Drop notes and update",
        false,
        text("Drop lecture PDFs, slides, or notes into a class folder and click Update in the top bar to generate digests, flashcards, and quizzes.")
            .font(TextStyle::new(13.0, 400.0))
            .color(theme.muted_foreground),
        theme,
    );

    let content = col()
        .key("first-run-page")
        .w_full()
        .max_w(640.0)
        .px(28.0)
        .py(36.0)
        .gap(20.0)
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(
                    text("Welcome to Arbor")
                        .font(TextStyle::new(28.0, 600.0))
                        .color(theme.foreground),
                )
                .child(
                    text("Turn your lecture notes into a living study workspace.")
                        .font(TextStyle::new(14.0, 400.0))
                        .color(theme.muted_foreground),
                ),
        )
        .child(step1)
        .child(step2)
        .child(step3);

    col()
        .key("first-run-scroll")
        .w_full()
        .grow(1.0)
        .items_center()
        .scroll(ScrollSpec::default())
        .child(content)
}

/// Modal dialog for joining a shared library (U2.9, Esc closes per U3.6.7).
pub fn join_library_overlay(state: &State, theme: &Theme) -> El {
    let url_input = text_input(&state.join_dialog.url, TextStyle::new(13.0, 400.0))
        .key("join-library-url-input")
        .autofocus()
        .grow(1.0)
        .color(theme.foreground)
        .placeholder("https://github.com/org/library.git", theme.faint_foreground)
        .on_edit(|s: &mut State| &mut s.join_dialog.url)
        .on_submit(|s: &mut State, _| s.submit_join_shared_library())
        .chain_on_key_preview(|s: &mut State, ev: &KeyEvent, _| {
            if ev.key == Key::Escape {
                s.join_dialog.close();
                true
            } else {
                false
            }
        });

    let dest_input = text_input(&state.join_dialog.dest, TextStyle::new(13.0, 400.0))
        .key("join-library-dest-input")
        .grow(1.0)
        .color(theme.foreground)
        .placeholder(
            "/Users/you/Documents/Shared Library",
            theme.faint_foreground,
        )
        .on_edit(|s: &mut State| &mut s.join_dialog.dest)
        .on_submit(|s: &mut State, _| s.submit_join_shared_library())
        .chain_on_key_preview(|s: &mut State, ev: &KeyEvent, _| {
            if ev.key == Key::Escape {
                s.join_dialog.close();
                true
            } else {
                false
            }
        });

    let mut modal = col()
        .key("join-library-dialog")
        .w(480.0)
        .max_w(480.0)
        .padding(22.0)
        .gap(14.0)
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
                    text("Join a shared library")
                        .font(TextStyle::new(16.0, 600.0))
                        .color(theme.foreground),
                )
                .child(
                    row()
                        .key("join-library-close")
                        .size(26.0, 26.0)
                        .items_center()
                        .justify_center()
                        .radius(RADIUS_SM)
                        .cursor(Cursor::Pointer)
                        .on_press(|s: &mut State| s.join_dialog.close())
                        .child(icon(&icons::CLOSE, 14.0).color(theme.muted_foreground)),
                ),
        )
        .child(
            text(
                "Clone an existing Arbor shared library from a Git URL into an empty local folder.",
            )
            .font(TextStyle::new(12.5, 400.0))
            .color(theme.muted_foreground),
        )
        .child(
            col()
                .w_full()
                .gap(5.0)
                .child(
                    text("Library URL")
                        .font(TextStyle::new(12.0, 500.0))
                        .color(theme.foreground),
                )
                .child(
                    row()
                        .w_full()
                        .px(10.0)
                        .py(7.0)
                        .radius(RADIUS_SM)
                        .fill(theme.background)
                        .border(1.0, theme.border)
                        .child(url_input),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(5.0)
                .child(
                    text("Destination folder")
                        .font(TextStyle::new(12.0, 500.0))
                        .color(theme.foreground),
                )
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .items_center()
                        .child(
                            row()
                                .grow(1.0)
                                .px(10.0)
                                .py(7.0)
                                .radius(RADIUS_SM)
                                .fill(theme.background)
                                .border(1.0, theme.border)
                                .child(dest_input),
                        )
                        .child(secondary_button(
                            "join-library-browse",
                            "Browse…",
                            &icons::FOLDER_OPEN,
                            theme,
                            |_s, tx| {
                                let opts = FileDialogOptions {
                                    title: "Choose destination folder".into(),
                                    ..FileDialogOptions::default()
                                };
                                tx.open_folder::<State>(opts, |s, res, _| {
                                    if let Ok(Some(path)) = res {
                                        s.join_dialog.dest =
                                            rune::TextEdit::new(path.display().to_string());
                                    }
                                });
                            },
                        )),
                ),
        );

    if let Some(err) = state.join_dialog.error.as_deref() {
        modal = modal.child(
            text(err)
                .key("join-library-error")
                .font(TextStyle::new(12.0, 500.0))
                .color(theme.destructive),
        );
    }

    modal = modal.child(
        row()
            .w_full()
            .gap(8.0)
            .justify_end()
            .child(
                row()
                    .key("join-library-cancel")
                    .px(12.0)
                    .py(7.0)
                    .radius(RADIUS_SM)
                    .fill(theme.muted)
                    .border(1.0, theme.border)
                    .cursor(Cursor::Pointer)
                    .on_press(|s: &mut State| s.join_dialog.close())
                    .child(
                        text("Cancel")
                            .font(TextStyle::new(13.0, 500.0))
                            .color(theme.foreground),
                    ),
            )
            .child(
                row()
                    .key("join-library-submit")
                    .px(14.0)
                    .py(7.0)
                    .radius(RADIUS_SM)
                    .fill(theme.primary)
                    .cursor(Cursor::Pointer)
                    .on_press(|s: &mut State| s.submit_join_shared_library())
                    .child(
                        text(if state.join_dialog.busy {
                            "Joining…"
                        } else {
                            "Join"
                        })
                        .font(TextStyle::new(13.0, 500.0))
                        .color(theme.primary_foreground),
                    ),
            ),
    );

    col()
        .key("join-library-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(theme.backdrop)
        .items_center()
        .justify_center()
        .on_press(|s: &mut State| s.join_dialog.close())
        .child(modal)
}

fn step_card(number: &str, title: &str, done: bool, body: El, theme: &Theme) -> El {
    let badge_bg = if done { theme.primary } else { theme.muted };
    let badge_fg = if done {
        theme.primary_foreground
    } else {
        theme.muted_foreground
    };

    col()
        .w_full()
        .padding(18.0)
        .gap(12.0)
        .radius(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(
            row()
                .gap(10.0)
                .items_center()
                .child(
                    row()
                        .size(24.0, 24.0)
                        .items_center()
                        .justify_center()
                        .radius(12.0)
                        .fill(badge_bg)
                        .child(if done {
                            icon(&icons::CHECK, 13.0).color(badge_fg)
                        } else {
                            text(number)
                                .font(TextStyle::new(12.0, 600.0))
                                .color(badge_fg)
                        }),
                )
                .child(
                    text(title)
                        .font(TextStyle::new(15.0, 600.0))
                        .color(theme.foreground),
                ),
        )
        .child(body)
}

fn primary_button(
    key: &'static str,
    label: &'static str,
    ic: &'static rune::Icon,
    theme: &Theme,
    on_press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    row()
        .key(key)
        .px(14.0)
        .py(8.0)
        .gap(7.0)
        .items_center()
        .radius(RADIUS_MD)
        .fill(theme.primary)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(icon(ic, 14.0).color(theme.primary_foreground))
        .child(
            text(label)
                .font(TextStyle::new(13.0, 500.0))
                .color(theme.primary_foreground),
        )
}

fn secondary_button(
    key: &'static str,
    label: &'static str,
    ic: &'static rune::Icon,
    theme: &Theme,
    on_press: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    row()
        .key(key)
        .px(12.0)
        .py(8.0)
        .gap(7.0)
        .items_center()
        .radius(RADIUS_MD)
        .fill(theme.muted)
        .border(1.0, theme.border)
        .cursor(Cursor::Pointer)
        .on_press(on_press)
        .child(icon(ic, 14.0).color(theme.foreground))
        .child(
            text(label)
                .font(TextStyle::new(13.0, 500.0))
                .color(theme.foreground),
        )
}
