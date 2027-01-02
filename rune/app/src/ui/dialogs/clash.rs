//! The same-name dialog of Add files and its Replace warning (U2.25).

use rune::{col, row, El, ScrollSpec};

use super::note;
use crate::review::{pages_note, replace_warning, ClashPick};
use crate::state::State;
use crate::theme::Theme;
use crate::today_model::course_display_name;
use crate::ui::widgets::{button, card, chip, dialog, footer, label, Tone};

pub fn view(state: &State, theme: &Theme) -> Option<El> {
    let open = state.clash.as_ref()?;
    let rows = state.clash_rows(open);
    let mut holds: Vec<&str> = rows.iter().filter_map(|r| r.held()).collect();
    holds.dedup();
    let ok = holds.is_empty();
    let mut foot = footer();
    if !ok {
        foot = foot.child(note(holds.join(". "), theme).grow(1.0));
    }
    if open.confirming {
        let mut body = col().gap(8.0).child(note("This can't be undone.", theme));
        for (check, row) in open.checks.iter().zip(&rows) {
            if row.pick != ClashPick::Replace {
                continue;
            }
            for lecture in check.lectures.iter().take(1) {
                let warning = replace_warning(&lecture.title);
                body = body.child(label(warning, 13.0, 400.0, theme.foreground).wrap());
            }
        }
        let back = button(theme, "clash-back", "Back", Tone::Outline, true, |s, _| {
            if let Some(d) = s.clash.as_mut() {
                d.confirming = false;
            }
        });
        let go = button(
            theme,
            "clash-replace",
            "Replace and import",
            Tone::Danger,
            ok,
            |s, _| s.confirm_clash(),
        );
        let title = "Replace this lecture?";
        let foot = foot.child(back).child(go);
        return Some(dialog(
            theme,
            "clash-confirm",
            480.0,
            title,
            body,
            foot,
            |_| {},
        ));
    }
    let mut list = col()
        .key("clash-list")
        .w_full()
        .max_h(380.0)
        .gap(10.0)
        .scroll(ScrollSpec::default());
    for (at, (check, model)) in open.checks.iter().zip(&rows).enumerate() {
        let mut item = card(theme, &format!("clash-row-{at}"))
            .w_full()
            .child(label(check.name.clone(), 13.0, 600.0, theme.foreground));
        let titles: Vec<&str> = check.lectures.iter().map(|l| l.title.as_str()).collect();
        if !titles.is_empty() {
            item = item.child(note(titles.join(", "), theme));
        }
        let pages = pages_note(check).map(|p| format!(" · {p}"));
        item = item.child(note(
            format!("{}{}", model.label, pages.unwrap_or_default()),
            theme,
        ));
        if let Some(error) = &check.error {
            item = item.child(note(error.clone(), theme));
        }
        if !model.options.is_empty() {
            let mut picks = row().gap(6.0).flex_wrap();
            let mut reasons: Vec<&str> = Vec::new();
            for (pick, reason) in &model.options {
                let (pick, path) = (*pick, check.path.clone());
                let off = reason.is_some();
                let key = format!("clash-{at}-{}", pick.label());
                let option = chip(
                    theme,
                    key,
                    pick.label().into(),
                    pick == model.pick,
                    move |s| {
                        if let Some(d) = s.clash.as_mut().filter(|_| !off) {
                            d.picks.insert(path.clone(), pick);
                        }
                    },
                );
                picks = picks.child(if off { option.opacity(0.5) } else { option });
                reasons.extend(reason.filter(|r| !reasons.contains(r)));
            }
            item = item.child(picks).child(note(model.pick.note(), theme));
            for reason in reasons {
                item = item.child(label(reason, 12.0, 400.0, theme.faint_foreground).wrap());
            }
        }
        list = list.child(item);
    }
    let class = course_display_name(&open.course);
    let intro = format!(
        "These files have the same names as files already in {class}. Choose what to do with each."
    );
    let body = col()
        .w_full()
        .gap(12.0)
        .child(note(intro, theme))
        .child(list);
    let foot = foot
        .child(button(
            theme,
            "clash-cancel",
            "Cancel",
            Tone::Outline,
            true,
            |s, _| s.cancel_clash(),
        ))
        .child(button(
            theme,
            "clash-continue",
            "Continue",
            Tone::Primary,
            ok,
            |s, _| s.confirm_clash(),
        ));
    let title = "These names are already in this class";
    Some(dialog(
        theme,
        "clash-dialog",
        620.0,
        title,
        body,
        foot,
        |s| s.cancel_clash(),
    ))
}
