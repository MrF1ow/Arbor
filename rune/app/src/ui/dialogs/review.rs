//! Files to process: page ranges, held files, and the Replace warning (U2.24, U3.6.1).

use rune::{
    col, edit_access, row, text_input, El, Key, KeyEvent, ScrollSpec, TextEdit, TextStyle, Tx,
};

use super::{note, problem};
use crate::review::{
    alignment_note, relative_to_root, replace_disabled_reason, replace_warning, ReviewKind,
};
use crate::state::State;
use crate::state_class::VIEWER_WRITE_REASON;
use crate::state_jobs::{HeldAction, ReviewDialog, ReviewRow};
use crate::theme::{Theme, RADIUS_MD};
use crate::ui::widgets::{button, dialog, footer, label, Tone};

pub fn view(state: &State, theme: &Theme) -> Option<El> {
    let open = state.review.as_ref()?;
    let viewer = state.read_is_viewer(&open.root);
    if let Some(target) = &open.replace {
        return Some(replace(&target.title, open.acting.is_none(), theme));
    }
    let held = open.rows.len() - open.sendable();
    let waiting = match held {
        0 => String::new(),
        n => format!(" {n} file(s) wait for your choice."),
    };
    let mut list = col()
        .key("review-list")
        .w_full()
        .max_h(400.0)
        .gap(12.0)
        .scroll(ScrollSpec::default());
    for (at, item) in open.rows.iter().enumerate() {
        list = list.child(file_row(theme, open, at, item, viewer));
    }
    let head =
        |caption: &str, width: f32| label(caption, 11.0, 600.0, theme.faint_foreground).w(width);
    let intro = format!(
        "{} file(s) to process.{waiting} Ranges like 151-300 or 40-55, 120-122. Leave blank for the whole file.",
        open.sendable()
    );
    let heads = row()
        .w_full()
        .gap(12.0)
        .child(head("File", 250.0))
        .child(head("Pages", 48.0))
        .child(head("Ranges", 80.0));
    let mut body = col()
        .w_full()
        .gap(12.0)
        .child(note(intro, theme))
        .child(heads)
        .child(list);
    if viewer {
        body = body.child(note(VIEWER_WRITE_REASON, theme));
    }
    if let Some(error) = &open.error {
        body = body.child(problem(error, theme));
    }
    let caption = if open.starting {
        "Starting…"
    } else {
        "Confirm"
    };
    let ready = open.can_confirm() && !viewer;
    let foot = footer()
        .child(button(
            theme,
            "review-cancel",
            "Cancel",
            Tone::Outline,
            true,
            |s, _| s.close_review(),
        ))
        .child(button(
            theme,
            "review-confirm",
            caption,
            Tone::Primary,
            ready,
            |s, _| s.confirm_review(),
        ));
    Some(dialog(
        theme,
        "review-dialog",
        680.0,
        "Files to process",
        body,
        foot,
        |_| {},
    ))
}

fn replace(title: &str, idle: bool, theme: &Theme) -> El {
    let warning = label(replace_warning(title), 13.0, 400.0, theme.foreground).wrap();
    let body = col()
        .gap(8.0)
        .child(note("This can't be undone.", theme))
        .child(warning);
    let back = button(
        theme,
        "review-replace-back",
        "Cancel",
        Tone::Outline,
        idle,
        |s, _| {
            if let Some(d) = s.review.as_mut() {
                d.replace = None;
            }
        },
    );
    let caption = "Replace and rebuild";
    let go = button(
        theme,
        "review-replace-confirm",
        caption,
        Tone::Danger,
        idle,
        |s, _| s.confirm_replace(),
    );
    let foot = footer().child(back).child(go);
    dialog(
        theme,
        "review-replace",
        480.0,
        "Replace this lecture?",
        body,
        foot,
        |_| {},
    )
}

fn file_row(theme: &Theme, open: &ReviewDialog, at: usize, item: &ReviewRow, viewer: bool) -> El {
    let path = relative_to_root(&item.source.path, &open.root);
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", &path));
    let file = col()
        .w(250.0)
        .gap(2.0)
        .child(label(name, 13.0, 500.0, theme.foreground).truncate())
        .child(label(folder, 11.0, 400.0, theme.faint_foreground).truncate());
    let mut choice = col().grow(1.0).w(0.0).gap(4.0);
    if item.kind() == ReviewKind::Update {
        let error = item.error();
        choice = choice.child(range_box(theme, at, &item.ranges, error.is_some()));
        if let Some(error) = error {
            choice = choice.child(problem(&error, theme));
        }
        if let Some(hint) = alignment_note(&item.source) {
            choice = choice.child(note(hint, theme));
        }
    } else {
        choice = choice.child(held_choice(theme, open, at, item, viewer));
    }
    row()
        .key(format!("review-row-{at}"))
        .w_full()
        .gap(12.0)
        .child(file)
        .child(note(item.source.page_count.to_string(), theme).w(48.0))
        .child(choice)
}

fn range_box(theme: &Theme, at: usize, edit: &TextEdit, bad: bool) -> El {
    let input = text_input(edit, TextStyle::new(13.0, 400.0))
        .key(format!("review-range-{at}-input"))
        .label("Page ranges")
        .grow(1.0)
        .color(theme.foreground)
        .placeholder("all", theme.faint_foreground)
        .on_edit(edit_access(move |s: &mut State| match s.review.as_mut() {
            Some(d) if at < d.rows.len() => &mut d.rows[at].ranges,
            _ => &mut s.scratch_edit,
        }))
        .chain_on_key_preview(
            move |s: &mut State, ev: &KeyEvent, tx: &mut Tx| match ev.key {
                Key::Escape => {
                    s.close_review();
                    true
                }
                Key::Enter => {
                    if let Some(next) = s.review_range_enter(at) {
                        tx.focus(format!("review-range-{next}-input"), true);
                    }
                    true
                }
                _ => false,
            },
        );
    row()
        .w_full()
        .h(30.0)
        .px(8.0)
        .items_center()
        .radius(RADIUS_MD)
        .fill(theme.background)
        .border(1.0, if bad { theme.destructive } else { theme.input })
        .child(input)
}

fn held_choice(
    theme: &Theme,
    open: &ReviewDialog,
    at: usize,
    item: &ReviewRow,
    viewer: bool,
) -> El {
    let enabled = open.acting.is_none() && !open.starting && !viewer;
    let (heading, about, caption, action) = if item.kind() == ReviewKind::Different {
        (
            "Looks like a different file",
            "New lecture keeps the old lecture and digests this file as a new one. Replace rebuilds the old lecture from it.",
            "New lecture",
            HeldAction::NewLecture,
        )
    } else {
        (
            "Replace not finished",
            "The new file is stored but its lecture was not reset. Replace removes the lecture's progress and rebuilds it. Keep progress rebuilds it and keeps its progress.",
            "Keep progress",
            HeldAction::KeepProgress,
        )
    };
    let reason = replace_disabled_reason(&item.source);
    let (path, same) = (item.source.path.clone(), item.source.path.clone());
    let keep = button(
        theme,
        format!("review-{at}-keep"),
        caption,
        Tone::Primary,
        enabled,
        move |s, _| s.act_on_held_row(&path, action),
    );
    let swap = button(
        theme,
        format!("review-{at}-replace"),
        "Replace",
        Tone::Outline,
        enabled && reason.is_none(),
        move |s, _| s.ask_replace(&same),
    );
    let mut out = col()
        .gap(6.0)
        .child(label(heading, 13.0, 600.0, theme.foreground))
        .child(note(about, theme))
        .child(row().gap(8.0).child(keep).child(swap));
    if let Some(reason) = reason {
        out = out.child(note(reason, theme));
    }
    out
}
