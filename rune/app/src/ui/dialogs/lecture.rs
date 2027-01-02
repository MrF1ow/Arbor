//! Rename lecture, and the Build full confirmation.

use rune::{col, row, text_input, El, Key, KeyEvent, TextStyle};

use super::{note, problem};
use crate::state::State;
use crate::state_class::RENAME_MAX_CHARS;
use crate::theme::{Theme, RADIUS_MD, RADIUS_PILL};
use crate::today_model::course_display_name;
use crate::ui::widgets::{button, dialog, footer, label, tag, Tone};

pub fn rename(state: &State, theme: &Theme) -> Option<El> {
    let open = state.workspace.rename.as_ref()?;
    let input = text_input(&open.title, TextStyle::new(13.0, 400.0))
        .key("rename-lecture-input")
        .label("Lecture name")
        .grow(1.0)
        .color(theme.foreground)
        .on_edit(|s: &mut State| match s.workspace.rename.as_mut() {
            Some(d) => &mut d.title,
            None => &mut s.scratch_edit,
        })
        .chain_on_key_preview(|s: &mut State, ev: &KeyEvent, _| {
            let enter = ev.key == Key::Enter;
            if enter {
                s.save_rename();
            }
            enter
        });
    let field = row()
        .w_full()
        .h(34.0)
        .px(10.0)
        .items_center()
        .radius(RADIUS_MD)
        .fill(theme.background)
        .border(1.0, theme.input)
        .child(input);
    let about = "Its source file gets the new name too, unless other lectures share that file. Your progress, cards and chats stay attached.";
    let mut body = col()
        .w_full()
        .gap(10.0)
        .child(note(about, theme))
        .child(field);
    let length = open.title.text.trim().chars().count();
    if length > RENAME_MAX_CHARS {
        let long = format!("A title has at most {RENAME_MAX_CHARS} characters. The rest is cut.");
        body = body.child(problem(&long, theme));
    }
    if let Some(error) = &open.error {
        body = body.child(problem(error, theme));
    }
    let ready = !open.busy && length > 0;
    let foot = footer()
        .child(button(
            theme,
            "rename-cancel",
            "Cancel",
            Tone::Outline,
            true,
            |s, _| s.workspace.rename = None,
        ))
        .child(button(
            theme,
            "rename-save",
            "Save",
            Tone::Primary,
            ready,
            |s, _| s.save_rename(),
        ));
    Some(dialog(
        theme,
        "rename-dialog",
        440.0,
        "Rename lecture",
        body,
        foot,
        |s| s.workspace.rename = None,
    ))
}

pub fn build_full(state: &State, theme: &Theme) -> Option<El> {
    let open = state.build_full.as_ref()?;
    let (noun, items) = (open.kind.noun(), open.kind.items());
    let lectures = state.cached_digests(&open.root, &open.course).len();
    // one call for each lecture, and a synthesis when there is more than one
    let calls = lectures + usize::from(lectures > 1);
    let fact = |name: &str, value: String| {
        row()
            .w_full()
            .gap(12.0)
            .child(note(name, theme).w(72.0))
            .child(label(value, 13.0, 500.0, theme.foreground).grow(1.0))
    };
    let about = format!("Goes through every lecture topic by topic, then adds {items} that connect lectures. You get far more {items} than with Refresh, but it takes longer and uses much more of your provider's usage.");
    let high = tag("High usage", theme.destructive_surface, theme.destructive);
    let mut body = col()
        .w_full()
        .gap(10.0)
        .child(note(about, theme))
        .child(fact("AI calls", format!("At least {calls}")).child(high))
        .child(fact("Lectures", format!("{lectures}, every topic")))
        .child(fact(
            "Replaces",
            format!("{items} from earlier whole-class runs"),
        ))
        .child(fact(
            "Keeps",
            format!("your own and chat {items}, and your progress"),
        ));
    if let Some((window, used)) = state.build_full_usage() {
        let share = (used as f32 / 100.0).clamp(0.0, 1.0);
        let fill = row()
            .h(6.0)
            .w(440.0 * share)
            .radius(RADIUS_PILL)
            .fill(theme.primary);
        let bar = row()
            .w(440.0)
            .h(6.0)
            .radius(RADIUS_PILL)
            .fill(theme.muted)
            .child(fill);
        body = body
            .child(note(
                format!("{window} limit · {}% used", used.round()),
                theme,
            ))
            .child(bar);
    }
    if let Some(error) = &open.error {
        body = body.child(problem(error, theme));
    }
    let caption = format!("Build full {noun}");
    let ready = !open.starting && lectures > 0;
    let foot = footer()
        .child(button(
            theme,
            "build-full-cancel",
            "Cancel",
            Tone::Outline,
            true,
            |s, _| s.build_full = None,
        ))
        .child(button(
            theme,
            "build-full-confirm",
            &caption,
            Tone::Primary,
            ready,
            |s, _| s.confirm_build_full(),
        ));
    let title = format!(
        "Build a full {noun} for {}?",
        course_display_name(&open.course)
    );
    Some(dialog(
        theme,
        "build-full-dialog",
        480.0,
        &title,
        body,
        foot,
        |s| s.build_full = None,
    ))
}
