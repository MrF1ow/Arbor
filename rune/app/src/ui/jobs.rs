//! Jobs: the filters, the table and the picked job's log (U1.4, U2.23).

use arbor_core::job_rows::JobSummary;
use chrono::Local;
use rune::{col, icon, row, text, Cursor, El, Family, ScrollSpec, TextStyle};

use super::widgets::{button, chip, label, tag, Tone};
use crate::icons;
use crate::jobs_model::{
    duration_label, job_title, scope_label, started_label, status_label, JobFilter,
};
use crate::route::{ClassTab, Route};
use crate::state::State;
use crate::theme::{Theme, RADIUS_LG, RADIUS_MD, RADIUS_PILL};

const PANE_MAX: f32 = 512.0;
const WIDTHS: [f32; 5] = [96.0, 160.0, 88.0, 130.0, 90.0];
pub const WAITING_FOR_CONFLICT: &str = "Waiting for sync conflict";

pub fn view(state: &State, theme: &Theme) -> El {
    let muted = theme.muted_foreground;
    let about = "Job history from your Knowledge folder.";
    let page = col()
        .key("jobs-view")
        .w_full()
        .h(0.0)
        .grow(1.0)
        .padding(24.0)
        .gap(20.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .gap(2.0)
                .child(label("Jobs", 18.0, 600.0, theme.foreground))
                .child(label(about, 12.0, 400.0, muted)),
        );
    let Some(root) = state.active_root_path() else {
        let none = label(
            "No Knowledge folder selected",
            14.0,
            500.0,
            theme.foreground,
        );
        let open = button(
            theme,
            "jobs-choose-folder",
            "Choose Knowledge folder…",
            Tone::Primary,
            true,
            |s, _| {
                s.navigate(Route::Welcome {
                    add_class: false,
                    root: None,
                })
            },
        );
        return page.child(
            col()
                .w_full()
                .gap(12.0)
                .items_center()
                .pt(60.0)
                .child(none)
                .child(open),
        );
    };
    let rows = match state.job_list() {
        None => return page.child(label("Loading jobs…", 13.0, 400.0, muted)),
        Some(Err(err)) => {
            let words = format!("Could not load jobs: {err}");
            return page.child(label(words, 13.0, 400.0, theme.destructive));
        }
        Some(Ok([])) => {
            let none = label("No runs yet", 14.0, 500.0, theme.foreground);
            return page.child(col().w_full().items_center().pt(60.0).child(none));
        }
        Some(Ok(rows)) => rows,
    };
    let filter = state.jobs.filter;
    let mut chips = row().gap(6.0).flex_wrap();
    for each in JobFilter::ALL {
        let n = rows.iter().filter(|job| each.keeps(job)).count();
        let key = format!("jobs-filter-{}", each.label().to_lowercase());
        let caption = format!("{} {n}", each.label());
        chips = chips.child(chip(theme, key, caption, each == filter, move |s| {
            s.set_job_filter(each)
        }));
    }
    let picked = state.selected_job();
    let mut list = col()
        .key("job-list")
        .w_full()
        .max_h(PANE_MAX)
        .scroll(ScrollSpec::default());
    let visible = state.visible_jobs();
    for job in &visible {
        let on = picked.is_some_and(|p| p.id == job.id);
        list = list.child(job_row(state, theme, &root, job, on));
    }
    if visible.is_empty() {
        let words = format!("No {} jobs", filter.label().to_lowercase());
        list = list.child(
            row()
                .w_full()
                .py(24.0)
                .justify_center()
                .child(label(words, 13.0, 400.0, muted)),
        );
    }
    let table = col()
        .key("job-table")
        .w_full()
        .radius(RADIUS_LG)
        .clip_rounded(RADIUS_LG)
        .fill(theme.card)
        .border(1.0, theme.border)
        .child(table_head(theme))
        .child(list);
    page.child(chips)
        .child(table)
        .child(log_panel(state, theme, &root, picked))
}

fn table_head(theme: &Theme) -> El {
    let head = |caption: &str| label(caption, 11.0, 600.0, theme.faint_foreground);
    let [status, job, started, result, action] = WIDTHS;
    row()
        .w_full()
        .px(16.0)
        .py(10.0)
        .gap(12.0)
        .fill(theme.muted)
        .child(head("Status").w(status))
        .child(head("Job").w(job))
        .child(head("Scope").w(0.0).grow(1.0))
        .child(head("Started").w(started))
        .child(head("Result").w(result))
        .child(row().w(action))
}

fn scope(state: &State, root: &str, job: &JobSummary) -> String {
    let digests = state.cached_digests(root, job.course.as_deref().unwrap_or(""));
    scope_label(job, &digests)
}

fn job_row(state: &State, theme: &Theme, root: &str, job: &JobSummary, on: bool) -> El {
    let muted = theme.muted_foreground;
    let [status_w, job_w, started_w, result_w, action_w] = WIDTHS;
    let (fill, ink) = match job.status.as_str() {
        "failed" => (theme.destructive_surface, theme.destructive),
        "succeeded" => (theme.accent, theme.success),
        _ => (theme.muted, muted),
    };
    let title = job_title(&job.trigger_kind, job.skill.as_deref());
    let mut place = row()
        .key(format!("job-scope-{}", job.id))
        .w(0.0)
        .grow(1.0)
        .child(label(scope(state, root, job), 13.0, 400.0, muted).truncate());
    if let Some(course) = job.course.clone().filter(|c| !c.is_empty()) {
        let root = root.to_string();
        place = place
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut State| s.open_class_tab(&root, &course, ClassTab::Overview));
    }
    let id = job.id.clone();
    let action = if matches!(job.status.as_str(), "running" | "queued") {
        let key = format!("job-cancel-{id}");
        button(theme, key, "Cancel", Tone::Outline, true, move |s, _| {
            s.cancel_job(&id)
        })
    } else {
        let key = format!("job-log-{id}");
        button(theme, key, "Log", Tone::Ghost, true, move |s, _| {
            s.select_job(&id)
        })
    };
    let id = job.id.clone();
    row()
        .key(format!("job-row-{}", job.id))
        .w_full()
        .px(16.0)
        .py(8.0)
        .gap(12.0)
        .items_center()
        .fill(if on { theme.selected } else { theme.card })
        .hover(theme.muted)
        .cursor(Cursor::Pointer)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .on_press(move |s: &mut State| s.select_job(&id))
        .child(
            row()
                .w(status_w)
                .child(tag(status_label(&job.status), fill, ink)),
        )
        .child(label(title, 13.0, 600.0, theme.foreground).w(job_w))
        .child(place)
        .child(
            label(
                started_label(&job.started_at, Local::now()),
                12.0,
                400.0,
                muted,
            )
            .w(started_w),
        )
        .child(row().w(result_w).child(result(state, theme, root, job)))
        .child(row().w(action_w).justify_end().child(action))
}

fn result(state: &State, theme: &Theme, root: &str, job: &JobSummary) -> El {
    let words = |caption: String, ink| label(caption, 12.0, 400.0, ink).truncate();
    let muted = theme.muted_foreground;
    match job.status.as_str() {
        "running" => {
            let live = state.live_jobs.iter().find(|live| live.id == job.id);
            let share = live.and_then(|live| match (live.completed, live.total) {
                (Some(done), Some(total)) if total > 0 => Some(done as f32 / total as f32),
                _ => None,
            });
            let Some(share) = share else {
                return words("Running…".into(), muted);
            };
            let width = WIDTHS[3];
            let done = row()
                .h(3.0)
                .w(width * share.clamp(0.0, 1.0))
                .radius(RADIUS_PILL)
                .fill(theme.primary);
            row()
                .w(width)
                .h(3.0)
                .radius(RADIUS_PILL)
                .fill(theme.muted)
                .child(done)
        }
        "queued" if state.conflicted_roots.iter().any(|r| r == root) => {
            words(WAITING_FOR_CONFLICT.into(), muted)
        }
        "queued" => words("Queued".into(), muted),
        "failed" => {
            let why = job.error_summary.clone().unwrap_or_else(|| "Failed".into());
            words(why.clone(), theme.destructive).help_when_truncated(why)
        }
        "succeeded" => words(
            duration_label(&job.started_at, job.finished_at.as_deref()),
            muted,
        ),
        _ => {
            let why = job.error_summary.clone().unwrap_or_else(|| "—".into());
            words(why.clone(), muted).help_when_truncated(why)
        }
    }
}

fn log_panel(state: &State, theme: &Theme, root: &str, job: Option<&JobSummary>) -> El {
    let panel = col()
        .key("job-log-panel")
        .w_full()
        .h(300.0)
        .padding(16.0)
        .gap(6.0)
        .radius(RADIUS_LG)
        .fill(theme.muted)
        .border(1.0, theme.border);
    let muted = theme.muted_foreground;
    let Some(job) = job else {
        return panel
            .center()
            .child(label("Select a job to view its log.", 13.0, 400.0, muted));
    };
    let mut heading = format!(
        "Log · {}",
        job_title(&job.trigger_kind, job.skill.as_deref())
    );
    let place = scope(state, root, job);
    if place != "—" {
        heading = format!("{heading} · {place}");
    }
    let id = job.id.clone();
    let copy = row()
        .key("copy-job-log")
        .size(26.0, 26.0)
        .center()
        .radius(RADIUS_MD)
        .hover(theme.selected)
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut State| s.copy_job_log(&id))
        .child(icon(&icons::COPY, 14.0).color(muted));
    let lines = state.job_log(&job.id);
    let mono = || TextStyle::new(11.5, 400.0).family(Family::Mono);
    let mut log = col()
        .key(format!("job-log-lines-{}", job.id))
        .w_full()
        .h(0.0)
        .grow(1.0)
        .gap(2.0)
        .scroll(ScrollSpec::stick_bottom());
    if lines.is_empty() {
        let words = match state.job_events(&job.id) {
            None => "Loading log…".to_string(),
            Some(Ok(_)) => "No log lines for this job.".to_string(),
            Some(Err(err)) => format!("Could not load the log: {err}"),
        };
        log = log.child(label(words, 13.0, 400.0, muted));
    }
    for (time, line) in lines {
        let mut out = row().w_full().gap(8.0);
        if !time.is_empty() {
            out = out.child(text(time).font(mono()).color(theme.faint_foreground));
        }
        log = log.child(
            out.child(
                text(line)
                    .font(mono())
                    .color(theme.foreground)
                    .wrap()
                    .w(0.0)
                    .grow(1.0),
            ),
        );
    }
    let title = label(heading, 13.0, 600.0, theme.foreground);
    panel
        .child(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .child(title.truncate().w(0.0).grow(1.0))
                .child(copy),
        )
        .child(log)
}
