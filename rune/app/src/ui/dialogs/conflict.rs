//! The sync-conflict dialog and the banner that opens it (U2.7).

use rune::{col, row, text, text_input, El, Family, ScrollSpec, TextStyle};

use super::{note, problem};
use crate::state::State;
use crate::state_jobs::{is_resolved, ConflictDialog};
use crate::theme::{Theme, RADIUS_MD};
use crate::today_model::library_name_for_root;
use crate::ui::widgets::{button, dialog, footer, label, Tone};

pub fn view(state: &State, theme: &Theme) -> Option<El> {
    let open = state.conflict.as_ref()?;
    let mut files = col()
        .key("conflict-files")
        .w(220.0)
        .h(330.0)
        .gap(2.0)
        .scroll(ScrollSpec::default());
    for (at, file) in open.conflict.iter().flat_map(|c| &c.files).enumerate() {
        let done = if is_resolved(file) { " (resolved)" } else { "" };
        let on = at == open.selected;
        files = files.child(
            row()
                .key(format!("conflict-file-{at}"))
                .w_full()
                .px(8.0)
                .py(6.0)
                .radius(RADIUS_MD)
                .fill(if on { theme.selected } else { theme.popover })
                .hover(theme.muted)
                .on_press(move |s: &mut State| s.select_conflict_file(at))
                .child(
                    label(
                        format!("{}{done}", file.path),
                        12.0,
                        400.0,
                        theme.foreground,
                    )
                    .truncate()
                    .w_full(),
                ),
        );
    }
    let name = library_name_for_root(&open.root, &state.configured_roots());
    let panes = row()
        .w_full()
        .gap(14.0)
        .child(files)
        .child(detail(open, theme));
    let mut body = col()
        .w_full()
        .gap(10.0)
        .child(note(name, theme))
        .child(panes);
    if let Some(error) = &open.error {
        body = body.child(problem(error, theme));
    }
    let idle = !open.busy;
    let foot = footer()
        .child(button(
            theme,
            "conflict-close",
            "Close",
            Tone::Outline,
            true,
            |s, _| s.conflict = None,
        ))
        .child(button(
            theme,
            "conflict-abort",
            "Abort sync",
            Tone::Outline,
            idle,
            |s, _| s.abort_sync(),
        ))
        .child(button(
            theme,
            "conflict-continue",
            "Continue sync",
            Tone::Primary,
            idle,
            |s, _| s.continue_sync(),
        ));
    Some(dialog(
        theme,
        "conflict-dialog",
        720.0,
        "Sync conflict",
        body,
        foot,
        |s| s.conflict = None,
    ))
}

fn detail(open: &ConflictDialog, theme: &Theme) -> El {
    let out = col().grow(1.0).w(0.0).gap(10.0);
    let Some(file) = open
        .conflict
        .as_ref()
        .and_then(|c| c.files.get(open.selected))
    else {
        return out;
    };
    let pick = |key: &str, caption: &str, side: &'static str| {
        button(
            theme,
            key,
            caption,
            Tone::Outline,
            !open.busy,
            move |s, _| s.resolve_conflict(side),
        )
    };
    if file.binary {
        return out.child(note("Arbor does not resolve binary conflicts.", theme));
    }
    let sides = row()
        .gap(8.0)
        .child(pick("conflict-mine", "Use mine", "mine"))
        .child(pick("conflict-theirs", "Use theirs", "theirs"))
        .child(pick("conflict-edit", "Use edit", "edit"));
    let mine = file.mine.as_deref().unwrap_or("");
    let theirs = file.theirs.as_deref().unwrap_or("");
    let input = text_input(&open.edit, TextStyle::new(12.0, 400.0).family(Family::Mono))
        .key("conflict-edit-input")
        .label("Resolved text")
        .w_full()
        .return_inserts_newline(true)
        .color(theme.foreground)
        .on_edit(|s: &mut State| match s.conflict.as_mut() {
            Some(d) => &mut d.edit,
            None => &mut s.scratch_edit,
        });
    let edit = col()
        .key("conflict-edit-box")
        .w_full()
        .h(110.0)
        .padding(8.0)
        .radius(RADIUS_MD)
        .border(1.0, theme.input)
        .scroll(ScrollSpec::default())
        .child(input);
    let both = row()
        .w_full()
        .gap(10.0)
        .child(pane(theme, "conflict-pane-mine", "Mine", mine))
        .child(pane(theme, "conflict-pane-theirs", "Theirs", theirs));
    out.child(both)
        .child(note("Resolved text", theme))
        .child(edit)
        .child(sides)
}

fn pane(theme: &Theme, key: &str, title: &str, content: &str) -> El {
    let mono = TextStyle::new(11.5, 400.0).family(Family::Mono);
    let words = text(content.to_string())
        .font(mono)
        .color(theme.foreground)
        .wrap();
    let frame = col()
        .key(key.to_string())
        .w_full()
        .h(120.0)
        .padding(8.0)
        .radius(RADIUS_MD)
        .fill(theme.muted)
        .scroll(ScrollSpec::default())
        .child(words);
    col()
        .grow(1.0)
        .w(0.0)
        .gap(4.0)
        .child(note(title, theme))
        .child(frame)
}

/// One banner for each library a sync conflict holds, whichever library is on screen.
pub fn banners(state: &State, theme: &Theme) -> El {
    let roots = state.configured_roots();
    let mut out = col().key("sync-conflict-banners").w_full();
    for (at, root) in state.conflicted_roots.iter().enumerate() {
        let name = library_name_for_root(root, &roots);
        let words = format!("Sync conflict in {name}. Jobs for this library are paused until you resolve it or abort the sync.");
        let open = root.clone();
        let key = format!("sync-conflict-resolve-{at}");
        let resolve = button(
            theme,
            key,
            "Resolve conflicts",
            Tone::Outline,
            true,
            move |s, _| s.open_conflict(&open),
        );
        out = out.child(
            row()
                .key(format!("sync-conflict-banner-{at}"))
                .w_full()
                .px(16.0)
                .py(8.0)
                .gap(12.0)
                .items_center()
                .fill(theme.destructive_surface)
                .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
                .child(
                    label(words, 13.0, 400.0, theme.destructive)
                        .wrap()
                        .w(0.0)
                        .grow(1.0),
                )
                .child(resolve),
        );
    }
    out
}
