//! A class's Overview: stats, study plan, exam date, weak topics, Recommended and the course
//! notes (U2.18).

use chrono::{Datelike, Months, NaiveDate};
use rune::{col, icon, row, Cursor, El, ScrollSpec, Tx};
use rune_kit::Markdown;

use super::class::lectures;
use super::read::read_kit;
use super::widgets::{button, card, checkbox, label, tag, Tone};
use crate::doc::{heading_block_key, slug};
use crate::icons;
use crate::route::ClassTab;
use crate::state::State;
use crate::state_class::VIEWER_WRITE_REASON;
use crate::theme::{Theme, RADIUS_MD, RADIUS_PILL};
use crate::today_model::{
    accuracy_caption, accuracy_percent, course_display_name, days_left_label, format_exam_date,
    review_minutes,
};

/// Narrower than this the plan sits over the weak topics.
const TWO_COLUMNS_FROM: f32 = 720.0;

pub fn view(state: &State, theme: &Theme, root: &str, course: &str) -> El {
    let exam = state.exam_date(root, course);
    let count = state.cached_digests(root, course).len();
    let mut about = format!("{} · {}", course_display_name(course), lectures(count));
    if let Some(date) = exam {
        about = format!("{about} · exam {}", format_exam_date(&date.to_string()));
    }
    let stacked = state.content_width() < TWO_COLUMNS_FROM;
    let side = col()
        .gap(16.0)
        .child(weak(state, theme, root, course))
        .child(recommended(state, theme, root, course));
    let plan = plan(state, theme, root, course, exam);
    let columns = if stacked {
        col().child(plan.w_full()).child(side.w_full())
    } else {
        row()
            .items_start()
            .child(plan.w(0.0).grow(1.0))
            .child(side.w(0.0).grow(1.0))
    };
    let columns = columns.w_full().gap(16.0);
    let mut page = col()
        .key("overview-pane")
        .w_full()
        .h(0.0)
        .grow(1.0)
        .px(40.0)
        .pt(24.0)
        .pb(40.0)
        .gap(16.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .gap(4.0)
                .child(label("Course overview", 18.0, 600.0, theme.foreground))
                .child(label(about, 12.0, 400.0, theme.muted_foreground)),
        )
        .child(stats(state, theme, root, course, exam))
        .child(columns);
    if let Some(notes) = state.course_notes(root, course) {
        page = page.child(course_notes(state, theme, root, course, notes));
    }
    page
}

fn muted(words: impl Into<String>, theme: &Theme) -> El {
    label(words, 13.0, 400.0, theme.muted_foreground).wrap()
}

fn stats(state: &State, theme: &Theme, root: &str, course: &str, exam: Option<NaiveDate>) -> El {
    let tight = state.content_tight();
    let stat = |key: &str, name: &str, value: String, caption: String| {
        let card = card(theme, key);
        let card = if tight {
            card.w_full()
        } else {
            card.w(0.0).grow(1.0)
        };
        card.child(label(name, 11.0, 600.0, theme.muted_foreground))
            .child(label(value, 24.0, 600.0, theme.foreground))
            .child(label(caption, 12.0, 400.0, theme.muted_foreground).wrap())
    };
    let mut out = if tight { col() } else { row() }.w_full().gap(16.0);
    if let Some(Ok(data)) = state.class_overview(root, course) {
        let (due, deck) = (data.due.count as usize, data.due.deck_count);
        if deck > 0 {
            let value = format!("{due} {}", if due == 1 { "card" } else { "cards" });
            let caption = match due {
                0 => format!("{deck} in the deck"),
                _ => format!("about {} min · {deck} in the deck", review_minutes(due)),
            };
            out = out.child(stat("overview-due", "Cards due today", value, caption));
        }
    }
    if let Some(quiz) = state.class_stats(root, course).map(|s| &s.quiz) {
        if let Some(percent) = accuracy_percent(&quiz.this_week) {
            let caption = accuracy_caption(&quiz.this_week, &quiz.last_week);
            out = out.child(stat(
                "overview-quiz",
                "Quiz accuracy",
                format!("{percent}%"),
                caption,
            ));
        }
    }
    if let Some(date) = exam {
        let left = (date - state.today_date()).num_days();
        if left >= 0 {
            let caption = format_exam_date(&date.to_string());
            out = out.child(stat(
                "overview-exam",
                "Exam",
                days_left_label(left),
                caption,
            ));
        }
    }
    out
}

fn plan(state: &State, theme: &Theme, root: &str, course: &str, exam: Option<NaiveDate>) -> El {
    let viewer = state.read_is_viewer(root);
    let plan = state.class_plan(root, course);
    let tasks = plan.map_or(&[][..], |p| &p.tasks);
    let mut head = row()
        .w_full()
        .gap(10.0)
        .items_center()
        .child(label("Study plan", 15.0, 600.0, theme.foreground).grow(1.0));
    if let Some(p) = plan.filter(|p| p.total > 0) {
        let done = format!("{} of {} done", p.done, p.total);
        head = head.child(tag(done, theme.accent, theme.accent_foreground));
    }
    let (r, c) = (root.to_string(), course.to_string());
    let caption = if tasks.is_empty() {
        "Generate"
    } else {
        "Regenerate"
    };
    let ready = !viewer && !state.workspace.plan_busy;
    head = head.child(button(
        theme,
        "plan-generate",
        caption,
        Tone::Ghost,
        ready,
        move |s, _| s.generate_plan(&r, &c),
    ));
    let mut out = card(theme, "overview-plan").child(head);
    if tasks.is_empty() {
        out = out.child(muted("No study plan yet.", theme));
    }
    for task in tasks {
        let (r, c) = (root.to_string(), course.to_string());
        let (id, done) = (task.id.clone(), task.done);
        let words = label(task.text.clone(), 13.0, 400.0, theme.foreground);
        out = out.child(
            row()
                .w_full()
                .gap(10.0)
                .items_center()
                .child(checkbox(theme, format!("plan-task-{id}"), done, move |s| {
                    s.toggle_plan_task(&r, &c, &id, !done)
                }))
                .child(words.wrap().w(0.0).grow(1.0)),
        );
    }
    let caption = exam.map_or_else(
        || "No exam date".to_string(),
        |d| d.format("%b %-d, %Y").to_string(),
    );
    let open = button(
        theme,
        "exam-date",
        &caption,
        Tone::Outline,
        !viewer,
        move |s, _| {
            let today = s.today_date();
            let shown = s.workspace.exam_calendar.take();
            if shown.is_none() {
                s.workspace.exam_calendar = Some(exam.unwrap_or(today));
            }
        },
    );
    out = out.child(
        row()
            .gap(8.0)
            .items_center()
            .child(label("Exam date", 12.0, 400.0, theme.muted_foreground))
            .child(open),
    );
    if let Some(month) = state.workspace.exam_calendar {
        out = out.child(calendar(theme, root, course, month, exam));
    }
    if state.workspace.exam_error {
        let words = "Could not save the exam date. Pick the date again to try again.";
        out = out.child(label(words, 13.0, 400.0, theme.destructive).wrap());
    }
    if let Some(((r, c), words)) = &state.workspace.plan_status {
        if r == root && c == course {
            out = out.child(muted(words.clone(), theme));
        }
    }
    if viewer {
        out = out.child(muted(VIEWER_WRITE_REASON, theme));
    }
    out
}

/// One month of days, opened under the exam date.
fn calendar(
    theme: &Theme,
    root: &str,
    course: &str,
    month: NaiveDate,
    exam: Option<NaiveDate>,
) -> El {
    let first = month.with_day(1).unwrap_or(month);
    let turn = |key: &str, caption: &str, to: Option<NaiveDate>| {
        button(
            theme,
            key,
            caption,
            Tone::Ghost,
            to.is_some(),
            move |s, _: &mut Tx| s.workspace.exam_calendar = to,
        )
    };
    let (r, c) = (root.to_string(), course.to_string());
    let clear = button(
        theme,
        "exam-clear",
        "Clear",
        Tone::Ghost,
        exam.is_some(),
        move |s, _| s.set_exam_date(&r, &c, None),
    );
    let title = label(
        first.format("%B %Y").to_string(),
        13.0,
        600.0,
        theme.foreground,
    );
    let back = first
        .checked_sub_months(Months::new(1))
        .filter(|d| d.year() >= 1900);
    let next = first
        .checked_add_months(Months::new(1))
        .filter(|d| d.year() <= 2100);
    let mut out = col().key("exam-calendar").w(252.0).gap(4.0).child(
        row()
            .w_full()
            .items_center()
            .child(turn("exam-month-back", "‹", back))
            .child(row().grow(1.0).justify_center().child(title))
            .child(turn("exam-month-next", "›", next)),
    );
    let blank = first.weekday().num_days_from_sunday() as i64;
    let mut week = row();
    for cell in 0..42 {
        let day = first + chrono::Duration::days(cell - blank);
        let mut slot = row().size(36.0, 30.0).center().radius(RADIUS_MD);
        if day.month() == first.month() {
            let on = exam == Some(day);
            let ink = if on {
                theme.primary_foreground
            } else {
                theme.foreground
            };
            let (r, c) = (root.to_string(), course.to_string());
            slot = slot
                .key(format!("exam-day-{day}"))
                .fill(if on { theme.primary } else { theme.card })
                .hover(theme.muted)
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut State| s.set_exam_date(&r, &c, Some(day)))
                .child(label(day.day().to_string(), 12.0, 400.0, ink));
        }
        week = week.child(slot);
        if cell % 7 == 6 {
            out = out.child(std::mem::replace(&mut week, row()));
        }
    }
    out.child(clear)
}

fn weak(state: &State, theme: &Theme, root: &str, course: &str) -> El {
    let out = card(theme, "overview-weak").w_full().child(label(
        "Weak topics",
        15.0,
        600.0,
        theme.foreground,
    ));
    let topics = match state.class_overview(root, course) {
        None => return out.child(muted("Loading…", theme)),
        Some(Err(_)) => return out.child(muted("Could not load weak topics.", theme)),
        Some(Ok(data)) => &data.weak.topics,
    };
    if topics.is_empty() {
        return out.child(muted("No weak topics yet.", theme));
    }
    let mut out = out;
    for (at, topic) in topics.iter().enumerate() {
        let name = topic.label.clone().unwrap_or_default();
        let mut title = row()
            .key(format!("weak-topic-{at}"))
            .w(0.0)
            .grow(1.0)
            .child(label(name, 13.0, 400.0, theme.foreground).truncate());
        let score = format!("{} of {}", topic.wrong, topic.wrong + topic.correct);
        let score = tag(score, theme.destructive_surface, theme.destructive);
        let mut line = row().w_full().gap(12.0).items_center();
        if let Some(digest) = topic.digest.clone() {
            let (r, c, d) = (root.to_string(), course.to_string(), digest.clone());
            let heading = topic.heading.clone();
            title = title
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut State| s.open_lecture(&r, &c, d.clone(), heading.clone()));
            let (r, c) = (root.to_string(), course.to_string());
            let key = format!("weak-drill-{at}");
            let drill = button(theme, key, "Drill", Tone::Outline, true, move |s, _| {
                s.set_ticked(&r, &c, vec![digest.clone()]);
                s.open_class_tab(&r, &c, ClassTab::Quiz { question: None });
            });
            line = line.child(title).child(score).child(drill);
        } else {
            line = line.child(title).child(score);
        }
        out = out.child(line);
    }
    out
}

fn recommended(state: &State, theme: &Theme, root: &str, course: &str) -> El {
    let mut out = card(theme, "overview-recommended").w_full().child(label(
        "Recommended",
        15.0,
        600.0,
        theme.foreground,
    ));
    let items = match state.class_overview(root, course) {
        None => return out.child(muted("Loading…", theme)),
        Some(Err(_)) => return out.child(muted("Could not load recommendations.", theme)),
        Some(Ok(data)) => &data.recommend.items,
    };
    let mut shown = false;
    for (at, item) in items.iter().enumerate() {
        let Some((title, note)) = state.recommendation(root, course, item) else {
            continue;
        };
        shown = true;
        let (r, c, item) = (root.to_string(), course.to_string(), item.clone());
        let mut line = row()
            .key(format!("recommended-{at}"))
            .w_full()
            .gap(10.0)
            .items_center()
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut State| {
                if item.kind == "due_cards" {
                    let tab = ClassTab::Cards {
                        card: None,
                        new_deck: true,
                    };
                    s.open_class_tab(&r, &c, tab);
                } else if let Some(digest) = item.digest.clone() {
                    s.open_lecture(&r, &c, digest, item.heading.clone());
                }
            })
            .child(row().size(8.0, 8.0).radius(RADIUS_PILL).fill(theme.primary))
            .child(
                label(title, 13.0, 400.0, theme.foreground)
                    .truncate()
                    .w(0.0)
                    .grow(1.0),
            );
        if let Some(note) = note {
            line = line.child(label(note, 12.0, 400.0, theme.muted_foreground));
        }
        out = out.child(line);
    }
    if !shown {
        out = out.child(muted("No recommendations yet.", theme));
    }
    out
}

fn course_notes(state: &State, theme: &Theme, root: &str, course: &str, notes: &str) -> El {
    let closed = state.workspace.notes_closed;
    let chevron = if closed {
        &icons::CHEVRON_RIGHT
    } else {
        &icons::CHEVRON_DOWN
    };
    let mut out = card(theme, "overview-course-notes").w_full().child(
        row()
            .key("course-notes-toggle")
            .w_full()
            .gap(8.0)
            .items_center()
            .cursor(Cursor::Pointer)
            .on_press(|s: &mut State| s.workspace.notes_closed ^= true)
            .child(icon(chevron, 14.0).color(theme.muted_foreground))
            .child(label("Course notes", 15.0, 600.0, theme.foreground)),
    );
    if !closed {
        // the class's own name heads the file, and the page already shows it
        let mut body = notes.trim_start();
        if body.starts_with("# ") {
            body = body.split_once('\n').map_or("", |(_, rest)| rest);
        }
        let (r, c) = (root.to_string(), course.to_string());
        let doc = Markdown::new(body)
            .key(format!("course-notes-{course}"))
            .block_keys(note_keys(body))
            .html_as_text(true)
            .selectable(true)
            .on_link_key((r.clone(), c.clone()))
            .on_link_tx(move |s: &mut State, href: &str, tx: &mut Tx| {
                s.read_handle_link(&r, &c, href, tx)
            })
            .build(&read_kit(theme));
        out = out.child(doc);
    }
    out
}

/// The key a citation scrolls to, for each heading of the course notes.
fn note_keys(body: &str) -> Vec<(usize, String)> {
    let mut at = 0;
    let mut keys = Vec::new();
    for line in body.split_inclusive('\n') {
        if line.starts_with('#') {
            let heading = line.trim_start_matches('#').trim();
            keys.push((at, heading_block_key(&slug(heading))));
        }
        at += line.len();
    }
    keys
}
