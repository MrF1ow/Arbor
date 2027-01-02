//! Ask, for the whole library or one class: the chats column, the transcript and the composer
//! (U1.3, U2.22, U3.5).

use chrono::Local;
use rune::{
    col, el, icon, row, text, text_input, Align, Cursor, El, Family, Icon, Key, KeyEvent, LoopSpec,
    ScrollSpec, Side, TextStyle, Tx,
};
use rune_kit::Markdown;

use super::read::read_kit;
use super::widgets::{button, dialog, footer, label, Tone};
use crate::ask::{
    citation_label, course_of_path, elapsed_label, group_threads, is_library, is_overview_path,
    thread_meta,
};
use crate::icons;
use crate::lectures::scope_label;
use crate::route::ChatMode;
use crate::state::State;
use crate::state_ask::{AskDialog, AskPlace, Dictation, COMPOSER_KEY, TRANSCRIPT_KEY};
use crate::state_class::CHATS_WIDTH;
use crate::state_jobs::FullRunKind;
use crate::theme::{Theme, RADIUS_LG, RADIUS_MD, RADIUS_PILL, RADIUS_SM, RADIUS_XL};
use crate::today_model::{course_color_index, course_display_name, course_icon_key};
use arbor_core::api::chat::ThreadMeta;
use arbor_core::events::ChatLine;
use arbor_core::names::LIBRARY_CHAT_SCOPE;

const TEXT_WIDTH: f32 = 680.0;
const COMPOSER_MAX_HEIGHT: f32 = 144.0;
const RENAME_KEY: &str = "rename-chat-input";
const SLASH_LIST: &str = "ask-slash-list";
const COURSE_SELECT: &str = "ask-course-select";

/// Ask over every class of the library.
pub fn library_view(state: &State, theme: &Theme) -> El {
    let mut header = row()
        .key("ask-header")
        .w_full()
        .h(56.0)
        .px(24.0)
        .gap(12.0)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border);
    if let Some(show) = show_chats(state, theme) {
        header = header.child(show);
    }
    let about = label(
        "All classes in this library",
        13.0,
        400.0,
        theme.muted_foreground,
    );
    let header = header
        .child(label("Ask", 18.0, 600.0, theme.foreground))
        .child(about.truncate())
        .child(row().grow(1.0))
        .child(course_select(state, theme));
    workspace(state, theme, header)
}

/// The chats column beside `header` over the open chat.
pub fn workspace(state: &State, theme: &Theme, header: El) -> El {
    let Some(place) = state.ask_place() else {
        return col();
    };
    let mut panes = row().key("ask-workspace").w_full().h(0.0).grow(1.0);
    if state.ui_state.state.threads_open {
        panes = panes.child(chats(state, theme, &place));
    }
    panes.child(
        col()
            .w(0.0)
            .grow(1.0)
            .h_full()
            .child(header)
            .child(transcript(state, theme, &place))
            .child(composer(state, theme, &place)),
    )
}

fn glyph(
    theme: &Theme,
    key: impl Into<String>,
    what: &'static Icon,
    name: &str,
    press: impl Fn(&mut State) + 'static,
) -> El {
    row()
        .key(key.into())
        .label(name)
        .help(name)
        .size(24.0, 24.0)
        .center()
        .radius(RADIUS_SM)
        .hover(theme.muted)
        .cursor(Cursor::Pointer)
        .on_press(press)
        .child(icon(what, 14.0).color(theme.muted_foreground))
}

fn spinner(theme: &Theme, size: f32) -> El {
    icon(&icons::LOADER, size)
        .color(theme.muted_foreground)
        .looping(LoopSpec::rotation(1.0))
}

fn small(theme: &Theme, words: impl Into<String>) -> El {
    label(words, 12.0, 400.0, theme.muted_foreground)
}

// --- the header ------------------------------------------------------------------------------------

/// Show chats, while the column is hidden.
pub fn show_chats(state: &State, theme: &Theme) -> Option<El> {
    (!state.ui_state.state.threads_open).then(|| {
        glyph(
            theme,
            "show-chats",
            &icons::LIST_COLLAPSE,
            "Show chats",
            |s| s.set_chats_open(true),
        )
    })
}

pub fn course_select(state: &State, theme: &Theme) -> El {
    let here = state.ask_place().map(|p| p.course).unwrap_or_default();
    let name = if is_library(&here) {
        "All classes".to_string()
    } else {
        course_display_name(&here)
    };
    row()
        .key(COURSE_SELECT)
        .role("combobox")
        .label("Course")
        .expanded(state.ask.course_menu)
        .w(192.0)
        .shrink()
        .h(32.0)
        .px(10.0)
        .gap(8.0)
        .items_center()
        .radius(RADIUS_MD)
        .fill(theme.card)
        .border(1.0, theme.input)
        .hover(theme.muted)
        .cursor(Cursor::Pointer)
        .on_press(|s: &mut State| s.ask.course_menu ^= true)
        .child(
            label(name, 13.0, 400.0, theme.foreground)
                .truncate()
                .w(0.0)
                .grow(1.0),
        )
        .child(icon(&icons::CHEVRON_DOWN, 14.0).color(theme.muted_foreground))
}

fn menu(theme: &Theme, key: &str, name: &str) -> El {
    col()
        .key(key.to_string())
        .role("menu")
        .label(name)
        .padding(4.0)
        .gap(2.0)
        .radius(RADIUS_LG)
        .fill(theme.popover)
        .border(1.0, theme.border)
        .shadow(8.0, 24.0, theme.backdrop.alpha(0.18))
}

fn menu_item(theme: &Theme, key: impl Into<String>, press: impl Fn(&mut State) + 'static) -> El {
    row()
        .key(key.into())
        .role("menuitem")
        .w_full()
        .px(10.0)
        .py(6.0)
        .gap(8.0)
        .items_center()
        .radius(RADIUS_SM)
        .hover(theme.muted)
        .cursor(Cursor::Pointer)
        .on_press(press)
}

fn course_menu(state: &State, theme: &Theme, place: &AskPlace) -> El {
    let meta = state.cached_course_meta(&place.root);
    let mut list = menu(theme, "ask-course-menu", "Course")
        .w(220.0)
        .max_h(360.0)
        .scroll(ScrollSpec::default())
        .anchored(COURSE_SELECT, Side::Bottom, Align::End, 4.0);
    let scopes = std::iter::once(LIBRARY_CHAT_SCOPE.to_string())
        .chain(state.cached_courses_for_root(&place.root));
    for course in scopes {
        let to = course.clone();
        let key = format!("ask-course-{course}");
        let mut item = menu_item(theme, key, move |s| s.open_ask_scope(&to));
        let name = if is_library(&course) {
            "All classes".to_string()
        } else {
            let swatch = course_color_index(meta, &course)
                .map(|i| theme.course_palette[i % theme.course_palette.len()])
                .unwrap_or_else(|| theme.course_color(&course));
            item = item.child(
                icon(icons::course_icon(course_icon_key(meta, &course)), 13.0).color(swatch),
            );
            course_display_name(&course)
        };
        item = item.child(
            label(name, 13.0, 400.0, theme.foreground)
                .truncate()
                .w(0.0)
                .grow(1.0),
        );
        if course == place.course {
            item = item.child(icon(&icons::CHECK, 13.0).color(theme.primary));
        }
        list = list.child(item);
    }
    list
}

// --- chats -----------------------------------------------------------------------------------------

fn chats(state: &State, theme: &Theme, place: &AskPlace) -> El {
    let small_button = |key: &str, caption: &str, press: fn(&mut State)| {
        button(theme, key, caption, Tone::Ghost, true, move |s, _| press(s))
            .h(24.0)
            .px(8.0)
    };
    let head = row()
        .w_full()
        .px(6.0)
        .gap(4.0)
        .items_center()
        .child(label("Chats", 15.0, 600.0, theme.foreground))
        .child(row().grow(1.0))
        .child(small_button("new-chat", "+ New", |s| s.new_chat()).label("New chat"))
        .child(small_button("hide-chats", "Hide", |s| s.set_chats_open(false)).label("Hide chats"));
    let search = text_input(&state.ask.filter, TextStyle::new(13.0, 400.0))
        .key("ask-filter-input")
        .label("Search chats")
        .single_line()
        .grow(1.0)
        .color(theme.foreground)
        .placeholder("Search chats…", theme.faint_foreground)
        .on_edit(|s: &mut State| &mut s.ask.filter);
    let search = row()
        .w_full()
        .h(30.0)
        .px(10.0)
        .items_center()
        .radius(RADIUS_MD)
        .fill(theme.card)
        .border(1.0, theme.input)
        .child(search);
    let note = |words: &str| row().px(8.0).py(8.0).child(small(theme, words));
    let mut list = col()
        .key("ask-chats-list")
        .w_full()
        .h(0.0)
        .grow(1.0)
        .gap(2.0)
        .scroll(ScrollSpec::default());
    let threads = state.chat_threads(place);
    match threads {
        None => list = list.child(note("Loading…")),
        Some([]) => list = list.child(note("No chats yet")),
        Some(threads) => {
            let now = Local::now();
            let groups = group_threads(threads, &state.ask.filter.text, now);
            if groups.is_empty() {
                list = list.child(note("No matching chats"));
            }
            for (group, rows) in groups {
                list = list.child(row().px(10.0).pt(12.0).pb(4.0).child(label(
                    group.label(),
                    12.0,
                    400.0,
                    theme.faint_foreground,
                )));
                for thread in rows {
                    let meta = thread_meta(&thread, now);
                    list = list.child(chat_row(state, theme, place, &thread, meta));
                }
            }
        }
    }
    let any = threads.is_some_and(|t| !t.is_empty());
    let delete_all = button(
        theme,
        "delete-all-chats",
        "Delete all chats",
        Tone::Ghost,
        any,
        |s, _| s.ask.dialog = Some(AskDialog::DeleteAll),
    );
    col()
        .key("ask-chats")
        .role("navigation")
        .label("Chat threads")
        .w(CHATS_WIDTH)
        .h_full()
        .px(10.0)
        .py(12.0)
        .gap(8.0)
        .border_sides([0.0, 1.0, 0.0, 0.0], theme.border)
        .child(head)
        .child(search)
        .child(list)
        .child(delete_all)
}

fn chat_row(
    state: &State,
    theme: &Theme,
    place: &AskPlace,
    thread: &ThreadMeta,
    meta: String,
) -> El {
    let on = place.thread.as_deref() == Some(&thread.id);
    let (open, menu_id) = (thread.id.clone(), thread.id.clone());
    let mut about =
        row()
            .gap(6.0)
            .items_center()
            .child(label(meta, 11.0, 400.0, theme.faint_foreground));
    if state.ask.live.get(&thread.id).is_some_and(|l| l.in_flight) {
        about = about.child(spinner(theme, 12.0));
    }
    let weight = if on { 600.0 } else { 400.0 };
    let words = col()
        .w(0.0)
        .grow(1.0)
        .gap(2.0)
        .child(label(thread.title.clone(), 13.0, weight, theme.foreground).wrap())
        .child(about);
    let more = glyph(
        theme,
        format!("chat-menu-{}", thread.id),
        &icons::MORE,
        "Chat options",
        move |s| {
            let id = menu_id.clone();
            s.ask.row_menu = (s.ask.row_menu.as_ref() != Some(&id)).then_some(id);
        },
    );
    row()
        .key(format!("chat-{}", thread.id))
        .w_full()
        .pl(10.0)
        .pr(4.0)
        .py(8.0)
        .gap(4.0)
        .items_start()
        .radius(RADIUS_LG)
        .fill(if on {
            theme.selected
        } else {
            theme.muted.alpha(0.0)
        })
        .hover(theme.muted)
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut State| s.open_chat(&open))
        .child(words)
        .child(more)
}

fn chat_menu(state: &State, theme: &Theme, place: &AskPlace, id: &str) -> Option<El> {
    let thread = state.chat_threads(place)?.iter().find(|t| t.id == id)?;
    let (rename, title, delete) = (thread.id.clone(), thread.title.clone(), thread.id.clone());
    let list = menu(theme, "chat-menu", "Chat options")
        .w(140.0)
        .anchored(format!("chat-menu-{id}"), Side::Bottom, Align::End, 4.0)
        .child(
            menu_item(theme, "chat-rename", move |s| {
                s.open_rename_chat(&rename, &title)
            })
            .child(label("Rename", 13.0, 400.0, theme.foreground)),
        )
        .child(
            menu_item(theme, "chat-delete", move |s| {
                s.ask.row_menu = None;
                s.ask.dialog = Some(AskDialog::Delete {
                    thread: delete.clone(),
                });
            })
            .child(label("Delete", 13.0, 400.0, theme.destructive)),
        );
    Some(list)
}

/// The open menu or dialog of Ask, if any.
pub fn overlay(state: &State, theme: &Theme) -> Option<El> {
    let place = state.ask_place()?;
    if let Some(open) = &state.ask.dialog {
        return Some(chat_dialog(theme, &place, open));
    }
    let list = if state.ask.course_menu {
        course_menu(state, theme, &place)
    } else {
        chat_menu(state, theme, &place, state.ask.row_menu.as_deref()?)?
    };
    let beside = el()
        .key("ask-menu-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .on_press(|s: &mut State| {
            s.ask.course_menu = false;
            s.ask.row_menu = None;
        });
    Some(
        el().absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .child(beside)
            .child(list),
    )
}

fn chat_dialog(theme: &Theme, place: &AskPlace, open: &AskDialog) -> El {
    let close = |s: &mut State| s.ask.dialog = None;
    let cancel = button(
        theme,
        "chat-dialog-cancel",
        "Cancel",
        Tone::Outline,
        true,
        move |s, _| close(s),
    );
    let (title, body, confirm) = match open {
        AskDialog::Rename {
            title, busy, error, ..
        } => {
            let input = text_input(title, TextStyle::new(13.0, 400.0))
                .key(RENAME_KEY)
                .label("Chat title")
                .single_line()
                .grow(1.0)
                .color(theme.foreground)
                .on_edit(|s: &mut State| match s.ask.dialog.as_mut() {
                    Some(AskDialog::Rename { title, .. }) => title,
                    _ => &mut s.scratch_edit,
                })
                .on_submit(|s: &mut State, _| s.save_rename_chat());
            let field = row()
                .w_full()
                .h(34.0)
                .px(10.0)
                .items_center()
                .radius(RADIUS_MD)
                .fill(theme.background)
                .border(1.0, theme.input)
                .child(input);
            let mut body = col().w_full().gap(10.0).child(field);
            if let Some(error) = error {
                body = body.child(label(error, 12.5, 500.0, theme.destructive).wrap());
            }
            let ready = !busy && !title.text.trim().is_empty();
            let save = button(
                theme,
                "chat-rename-save",
                "Save",
                Tone::Primary,
                ready,
                |s, _| s.save_rename_chat(),
            );
            ("Rename chat", body, save)
        }
        AskDialog::Delete { .. } | AskDialog::DeleteAll => {
            let one = matches!(open, AskDialog::Delete { .. });
            let of = if is_library(&place.course) {
                "your library".to_string()
            } else {
                course_display_name(&place.course)
            };
            let (title, about, caption) = if one {
                let about = "This cannot be undone.".to_string();
                ("Delete this chat?", about, "Delete")
            } else {
                let about = format!("Delete all chats for {of}? This cannot be undone.");
                ("Delete all chats?", about, "Delete all")
            };
            let body = label(about, 13.0, 400.0, theme.muted_foreground).wrap();
            let delete = button(
                theme,
                "chat-delete-confirm",
                caption,
                Tone::Danger,
                true,
                |s, _| s.confirm_delete_chats(),
            );
            (title, body, delete)
        }
    };
    let foot = footer().child(cancel).child(confirm);
    dialog(theme, "chat-dialog", 400.0, title, body, foot, close)
}

// --- the transcript --------------------------------------------------------------------------------

fn transcript(state: &State, theme: &Theme, place: &AskPlace) -> El {
    let mut page = col().w_full().max_w(TEXT_WIDTH).gap(24.0);
    let lines = state.ask_lines();
    let live = state.ask_live().filter(|l| l.in_flight);
    for (i, line) in lines.iter().enumerate() {
        match line.role.as_str() {
            "user" => page = page.child(question(theme, i, line)),
            "assistant" => page = page.child(answer(state, theme, place, i, line)),
            _ => {}
        }
    }
    if let Some(live) = live {
        let status = row()
            .gap(6.0)
            .items_center()
            .child(
                el().size(6.0, 6.0)
                    .radius(RADIUS_PILL)
                    .fill(theme.accent_foreground),
            )
            .child(label(
                live.status.clone(),
                12.0,
                400.0,
                theme.accent_foreground,
            ));
        let mut out = col()
            .key("chat-live-answer")
            .w_full()
            .gap(10.0)
            .child(byline(theme, Some(live.mode)).child(status));
        if !live.text.is_empty() {
            let thread = place.thread.as_deref().unwrap_or_default();
            let prose = prose(theme, place, format!("live-{thread}"), &live.text).streaming(true);
            out = out.child(prose.build(&read_kit(theme)));
        }
        page = page.child(out);
    }
    if let Some(error) = state.ask_read_error() {
        page = page.child(label(error, 13.0, 400.0, theme.destructive).wrap());
    } else if lines.is_empty() && live.is_none() {
        page = page.child(empty(theme, place));
    }
    col()
        .key(TRANSCRIPT_KEY)
        .w_full()
        .h(0.0)
        .grow(1.0)
        .px(32.0)
        .py(24.0)
        .items_center()
        .scroll(ScrollSpec::stick_bottom())
        .child(page)
}

fn empty(theme: &Theme, place: &AskPlace) -> El {
    let (title, about) = if is_library(&place.course) {
        (
            "Ask your library".to_string(),
            "Answers draw on the notes of every class. Open a class's Ask to stay inside it. Use Explain mode for step-by-step replies.",
        )
    } else {
        (
            format!("Ask about {}", course_display_name(&place.course)),
            "Answers cite digests in this course. Use Explain mode for step-by-step replies.",
        )
    };
    col()
        .key("ask-empty")
        .w_full()
        .items_center()
        .gap(6.0)
        .pt(96.0)
        .child(label(title, 16.0, 600.0, theme.foreground))
        .child(
            label(about, 13.0, 400.0, theme.muted_foreground)
                .wrap()
                .max_w(384.0)
                .align(Align::Center),
        )
}

fn byline(theme: &Theme, mode: Option<ChatMode>) -> El {
    let mut line = row().gap(8.0).items_center();
    if let Some(mark) = super::top_bar::decoded_mark(theme.dark) {
        line = line.child(el().size(16.0, 16.0).pixels(mark));
    }
    line = line.child(label("Arbor", 13.0, 600.0, theme.foreground));
    match mode {
        Some(mode) => line.child(small(theme, mode.label())),
        None => line,
    }
}

fn question(theme: &Theme, index: usize, line: &ChatLine) -> El {
    let words = line.content.clone().unwrap_or_default();
    row().w_full().justify_end().child(
        row()
            .key(format!("chat-question-{index}"))
            .max_w(TEXT_WIDTH * 0.85)
            .px(16.0)
            .py(12.0)
            .radius(RADIUS_LG)
            .fill(theme.muted)
            .child(
                text(words)
                    .font(TextStyle::new(14.0, 400.0).lh(22.0))
                    .color(theme.foreground)
                    .wrap()
                    .selectable(true),
            ),
    )
}

fn prose(theme: &Theme, place: &AskPlace, key: String, words: &str) -> Markdown {
    let (root, course) = (place.root.clone(), place.course.clone());
    Markdown::new(words)
        .key(key)
        .html_as_text(true)
        .selectable(true)
        .on_link_key((root.clone(), course.clone(), theme.dark))
        .on_link_tx(move |s: &mut State, href: &str, tx: &mut Tx| {
            let of = if is_library(&course) {
                course_of_path(href)
            } else {
                course.clone()
            };
            s.read_handle_link(&root, &of, href, tx)
        })
}

fn answer(state: &State, theme: &Theme, place: &AskPlace, index: usize, line: &ChatLine) -> El {
    let library = is_library(&place.course);
    let thread = place.thread.as_deref().unwrap_or_default();
    let mode = line.mode.as_deref().and_then(ChatMode::parse);
    let key = format!("answer-{thread}-{index}");
    let words = prose(theme, place, key, line.content.as_deref().unwrap_or(""));
    let mut out = col()
        .key(format!("chat-answer-{index}"))
        .w_full()
        .gap(10.0)
        .child(byline(theme, mode))
        .child(words.build(&read_kit(theme)));
    if line.supported != Some(true) {
        let note = if library {
            "Not supported by your notes"
        } else {
            "Not supported by this course"
        };
        out = out.child(
            row()
                .gap(6.0)
                .items_center()
                .child(icon(&icons::INFO, 14.0).color(theme.muted_foreground))
                .child(small(theme, note)),
        );
    }
    let citations = line.citations.as_deref().unwrap_or_default();
    if !citations.is_empty() {
        let mut sources = row()
            .w_full()
            .gap(6.0)
            .flex_wrap()
            .items_center()
            .child(label("Sources", 11.0, 500.0, theme.faint_foreground));
        for (n, citation) in citations.iter().enumerate() {
            let path = citation.digest_path.clone().unwrap_or_default();
            let course = if library {
                course_of_path(&path)
            } else {
                place.course.clone()
            };
            let digests = state.cached_digests(&place.root, &course);
            let shown = if library {
                course_display_name(&course)
            } else {
                String::new()
            };
            let caption = citation_label(citation, &shown, &digests);
            let heading = citation.heading_id.clone().filter(|h| !h.is_empty());
            let root = place.root.clone();
            let chip = row()
                .key(format!("chat-cite-{index}-{n}"))
                .h(20.0)
                .px(6.0)
                .items_center()
                .radius(RADIUS_SM)
                .border(1.0, theme.info)
                .hover(theme.accent)
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut State| {
                    if is_overview_path(&path) {
                        s.open_course_notes(&root, &course, heading.as_deref());
                    } else {
                        let digest = crate::today_model::to_course_digest(&course, &path);
                        s.open_lecture(&root, &course, digest, heading.clone());
                    }
                })
                .child(label(caption, 12.0, 400.0, theme.info));
            sources = sources.child(chip);
        }
        out = out.child(sources);
    }
    let study = state.can_study_answer(line);
    let action = |name: &str, caption: &str, on: bool| {
        let line = line.clone();
        let kind = match name {
            "cards" => FullRunKind::Deck,
            _ => FullRunKind::Quiz,
        };
        let el = button(
            theme,
            format!("chat-{name}-{index}"),
            caption,
            Tone::Ghost,
            on,
            move |s, _| s.study_answer(kind, &line),
        )
        .h(24.0)
        .px(8.0);
        if on {
            el
        } else {
            el.disabled(true)
                .help("Needs a lecture: cite one, or tick lectures first.")
        }
    };
    let words = line.content.clone().unwrap_or_default();
    let copy = button(
        theme,
        format!("chat-copy-{index}"),
        "Copy",
        Tone::Ghost,
        true,
        move |_, tx| tx.copy(words.clone()),
    )
    .h(24.0)
    .px(8.0);
    out.child(
        row()
            .gap(4.0)
            .ml(-8.0)
            .child(action("cards", "Make cards from this", study))
            .child(action("quiz", "Quiz me on this", study))
            .child(copy),
    )
}

// --- the composer ----------------------------------------------------------------------------------

fn composer(state: &State, theme: &Theme, place: &AskPlace) -> El {
    let (status, failed) = state.ask_status();
    let ink = if failed {
        theme.destructive
    } else {
        theme.accent_foreground
    };
    let ticked = state.ask_ticked(place);
    let scope = scope_label(
        state
            .lecture_rows(&place.root, &place.course)
            .as_deref()
            .unwrap_or(&[]),
        &ticked,
    );
    let mut top = row().w_full().min_h(20.0).gap(8.0).items_center().child(
        label(status, 12.0, 400.0, ink)
            .key("chat-status")
            .wrap()
            .w(0.0)
            .grow(1.0),
    );
    if let Some(scope) = &scope {
        let (root, course) = (place.root.clone(), place.course.clone());
        top = top.child(
            row()
                .key("ask-scope")
                .label(format!("Stop asking about {scope}"))
                .h(24.0)
                .px(10.0)
                .gap(6.0)
                .items_center()
                .radius(RADIUS_PILL)
                .fill(theme.accent)
                .hover(theme.selected)
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut State| s.set_ticked(&root, &course, Vec::new()))
                .child(label(
                    format!("Asking about {scope}"),
                    12.0,
                    400.0,
                    theme.accent_foreground,
                ))
                .child(icon(&icons::CLOSE, 12.0).color(theme.accent_foreground)),
        );
    }
    let mut stack = col().w_full().max_w(TEXT_WIDTH).gap(10.0).child(top);
    if let Some(focus) = state.ask_params().and_then(|p| p.focus.as_ref()) {
        let about = match focus.heading.as_deref().filter(|h| !h.is_empty()) {
            Some(heading) => format!("{heading}: {}", focus.text),
            None => focus.text.clone(),
        };
        stack = stack.child(
            row()
                .key("chat-focus")
                .w_full()
                .px(12.0)
                .py(8.0)
                .gap(8.0)
                .items_start()
                .radius(RADIUS_LG)
                .fill(theme.muted)
                .child(small(theme, about).max_lines(2).w(0.0).grow(1.0))
                .child(glyph(
                    theme,
                    "chat-focus-drop",
                    &icons::CLOSE,
                    "Drop the selected passage",
                    |s| s.drop_ask_focus(),
                )),
        );
    }
    stack = stack.child(input_box(state, theme, place));
    if !is_library(&place.course) {
        stack = stack.child(artifact_row(state, theme, place, scope.as_deref()));
    }
    row()
        .key("ask-composer")
        .w_full()
        .px(32.0)
        .pt(12.0)
        .pb(16.0)
        .justify_center()
        .border_sides([1.0, 0.0, 0.0, 0.0], theme.border)
        .child(stack)
}

pub fn composer_key(s: &mut State, ev: &KeyEvent) -> bool {
    let shift = ev.mods.shift;
    if ev.key == Key::Tab && shift {
        s.toggle_ask_mode();
        return true;
    }
    if ev.key == Key::Enter && !shift && s.ask.dictation.active() {
        return true;
    }
    if s.ask_slash_options().is_empty() {
        return false;
    }
    match ev.key {
        Key::Down => s.ask_move_slash(true),
        Key::Up => s.ask_move_slash(false),
        Key::Tab => s.ask_pick_slash(s.ask.slash_index),
        Key::Enter if !shift => s.ask_pick_slash(s.ask.slash_index),
        _ => return false,
    }
    true
}

fn input_box(state: &State, theme: &Theme, place: &AskPlace) -> El {
    let mode = state.ask_mode();
    let busy = state.ask_busy();
    let locked = busy || state.ask.dictation.active();
    let hint = match mode {
        ChatMode::Explain => "Ask for a step-by-step explanation…",
        ChatMode::Ask if is_library(&place.course) => "Ask about any of your classes…",
        ChatMode::Ask => "Ask about this course…",
    };
    let options = state.ask_slash_options();
    let mut input = text_input(&state.ask_draft(), TextStyle::new(14.0, 400.0).lh(22.0))
        .key(COMPOSER_KEY)
        .label("Chat message")
        .w_full()
        .min_h(36.0)
        .max_h(COMPOSER_MAX_HEIGHT)
        .scroll(ScrollSpec::default())
        .py(6.0)
        .color(theme.foreground)
        .placeholder(hint, theme.faint_foreground)
        .read_only(locked)
        .opacity(if busy { 0.5 } else { 1.0 })
        .on_edit(|s: &mut State| s.ask_draft_mut())
        .on_input_change(|s: &mut State, _: &mut Tx| s.ask_draft_changed())
        .on_submit(|s: &mut State, _| s.submit_ask())
        .chain_on_key_preview(|s: &mut State, ev: &KeyEvent, _| composer_key(s, ev));
    if let Some((command, _)) = options.get(state.ask.slash_index) {
        input = input
            .role("combobox")
            .expanded(true)
            .controls(SLASH_LIST)
            .active_descendant(format!("ask-slash-{}", &command[1..]));
    }

    let what = match mode {
        ChatMode::Ask => &icons::MESSAGE_SQUARE,
        ChatMode::Explain => &icons::GRADUATION_CAP,
    };
    let mut pill = row()
        .key("ask-mode")
        .label(format!("Mode: {} (Shift+Tab to switch)", mode.label()))
        .help("Shift+Tab switches between Ask and Explain")
        .h(24.0)
        .px(10.0)
        .gap(6.0)
        .items_center()
        .radius(RADIUS_PILL)
        .fill(theme.accent)
        .child(icon(what, 13.0).color(theme.accent_foreground))
        .child(label(mode.label(), 12.0, 500.0, theme.accent_foreground));
    pill = if locked {
        pill.opacity(0.5).disabled(true)
    } else {
        pill.hover(theme.selected)
            .cursor(Cursor::Pointer)
            .on_press(|s: &mut State| s.toggle_ask_mode())
    };
    let mut foot = row()
        .w_full()
        .gap(12.0)
        .items_center()
        .child(pill)
        .child(row().grow(1.0));
    if state.ask.mic {
        foot = foot.child(mic(state, theme, busy));
    }
    let send = button(
        theme,
        "ask-send",
        "Send",
        Tone::Primary,
        state.can_submit_ask(),
        |s, _| s.submit_ask(),
    );
    let card = col()
        .key("ask-input-card")
        .w_full()
        .px(12.0)
        .pt(8.0)
        .pb(10.0)
        .gap(4.0)
        .radius(RADIUS_XL)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(input)
        .child(foot.child(send));
    if options.is_empty() {
        return card;
    }
    let mut list = menu(theme, SLASH_LIST, "Slash commands")
        .role("listbox")
        .w(256.0)
        .anchored("ask-input-card", Side::Top, Align::Start, 8.0);
    for (i, (command, about)) in options.into_iter().enumerate() {
        let on = i == state.ask.slash_index;
        let mono = TextStyle::new(13.0, 400.0).family(Family::Mono);
        let mut item = menu_item(theme, format!("ask-slash-{}", &command[1..]), move |s| {
            s.ask_pick_slash(i)
        })
        .role("option")
        .a11y_selected(on)
        .child(text(command).font(mono).color(theme.foreground))
        .child(label(about, 13.0, 400.0, theme.muted_foreground));
        if on {
            item = item.fill(theme.selected);
        }
        list = list.child(item);
    }
    el().w_full().child(card).child(list)
}

fn mic(state: &State, theme: &Theme, busy: bool) -> El {
    let listening = match &state.ask.dictation {
        Dictation::Listening(_, _, since) => Some(elapsed_label(state.clock - since)),
        _ => None,
    };
    let waits = matches!(
        state.ask.dictation,
        Dictation::Starting(..) | Dictation::Stopping(..) | Dictation::Cancelling
    );
    let mut out = row().gap(6.0).items_center();
    let name = match (&listening, waits) {
        (Some(_), _) => "Stop dictation",
        (None, true) => "Dictation",
        (None, false) => "Dictate",
    };
    let mut mic = row()
        .key("ask-mic")
        .label(name)
        .help(name)
        .size(28.0, 28.0)
        .center()
        .radius(RADIUS_MD);
    mic = if listening.is_some() {
        mic.border(1.0, theme.destructive)
            .child(icon(&icons::STOP, 14.0).color(theme.destructive))
    } else if waits {
        mic.child(spinner(theme, 15.0))
    } else {
        mic.child(icon(&icons::MIC, 15.0).color(theme.foreground))
    };
    mic = if busy || waits {
        mic.opacity(0.5).disabled(true)
    } else {
        mic.hover(theme.muted)
            .cursor(Cursor::Pointer)
            .on_press(|s: &mut State| s.press_mic())
    };
    if let Some(elapsed) = listening {
        let dot = el()
            .size(8.0, 8.0)
            .radius(RADIUS_PILL)
            .fill(theme.destructive)
            .looping(LoopSpec::opacity(2.0, 0.0, 0.5, 1.0));
        out = out.child(dot).child(small(theme, elapsed));
    }
    out.child(mic)
}

fn artifact_row(state: &State, theme: &Theme, place: &AskPlace, scope: Option<&str>) -> El {
    let ready = state.can_generate_artifact();
    let pick = |key: &str, caption: &str, kind: FullRunKind| {
        let on = state.ask.artifact == kind;
        let (fill, ink) = if on {
            (theme.card, theme.foreground)
        } else {
            (theme.muted, theme.muted_foreground)
        };
        let el = row()
            .key(key.to_string())
            .role("radio")
            .checked(on)
            .h(24.0)
            .px(10.0)
            .items_center()
            .radius(RADIUS_SM)
            .fill(fill)
            .child(label(caption, 12.0, 400.0, ink));
        if ready {
            el.cursor(Cursor::Pointer).on_press(move |s: &mut State| {
                s.ask.artifact = kind;
                s.ask.artifact_hint = None;
            })
        } else {
            el.opacity(0.5).disabled(true)
        }
    };
    let kinds = row()
        .role("radiogroup")
        .label("Study artifact type")
        .padding(2.0)
        .gap(2.0)
        .radius(RADIUS_MD)
        .fill(theme.muted)
        .child(pick("artifact-cards", "Flashcards", FullRunKind::Deck))
        .child(pick("artifact-quiz", "Quiz", FullRunKind::Quiz));
    let about = match &state.ask.artifact_hint {
        Some(hint) => hint.clone(),
        None => format!(
            "from {} · {}",
            scope.unwrap_or("the whole class"),
            state.provider_line(&place.root)
        ),
    };
    row()
        .key("ask-artifact")
        .w_full()
        .gap(8.0)
        .items_center()
        .child(kinds)
        .child(
            button(
                theme,
                "generate-artifact",
                "Generate study artifact",
                Tone::Outline,
                ready,
                |s, _| s.generate_artifact(),
            )
            .h(28.0),
        )
        .child(small(theme, about).truncate().w(0.0).grow(1.0))
}
