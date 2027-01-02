//! Names, times, counts and scopes of the Jobs table (U2.23), ported from
//! `desktop/src/domain/jobs.ts`.

use arbor_core::api::digests::DigestInfo;
use arbor_core::job_rows::JobSummary;
use chrono::{DateTime, Local, TimeZone};

use crate::today_model::course_display_name;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JobFilter {
    #[default]
    All,
    Queued,
    Running,
    Failed,
    Succeeded,
}

impl JobFilter {
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Queued,
        Self::Running,
        Self::Failed,
        Self::Succeeded,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::Failed => "Failed",
            Self::Succeeded => "Succeeded",
        }
    }

    /// A cancelled job is only ever under All.
    pub fn keeps(self, job: &JobSummary) -> bool {
        self == Self::All || job.status == self.label().to_lowercase()
    }
}

pub fn status_label(status: &str) -> String {
    title_case(status)
}

fn title_case(text: &str) -> String {
    text.split(['_', '-'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            let first = chars.next().map(|c| c.to_uppercase().to_string());
            first.unwrap_or_default() + &chars.as_str().to_lowercase()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a job did, in the design's words.
pub fn job_title(trigger_kind: &str, skill: Option<&str>) -> String {
    let skill = skill.unwrap_or("").trim().to_lowercase();
    let title = match skill.as_str() {
        "flashcards" => "Generate flashcards",
        "quiz" => "Generate quiz",
        "concepts" => "Concept map",
        "diagrams" => "Generate diagrams",
        "citations" => "Check citations",
        "embed" => "Build embeddings",
        _ => match trigger_kind.trim().to_lowercase().as_str() {
            "manual" | "watch" => "Update knowledge",
            _ => return title_case(trigger_kind),
        },
    };
    title.to_string()
}

/// A stamp as local time. Core writes epoch seconds; older rows hold ISO text.
fn stamp_time(stamp: &str) -> Option<DateTime<Local>> {
    let stamp = stamp.trim();
    match stamp.parse::<i64>() {
        Ok(secs) => Local.timestamp_opt(secs, 0).single(),
        Err(_) => DateTime::parse_from_rfc3339(stamp)
            .ok()
            .map(|t| t.with_timezone(&Local)),
    }
}

/// The time of day for today, "Yesterday", else the date.
pub fn started_label(stamp: &str, now: DateTime<Local>) -> String {
    let Some(started) = stamp_time(stamp) else {
        return stamp.to_string();
    };
    match (now.date_naive() - started.date_naive()).num_days() {
        ..=0 => started.format("%-I:%M %p").to_string(),
        1 => "Yesterday".into(),
        _ => started.format("%b %-d").to_string(),
    }
}

/// The time of day before a stored log line; empty when the stamp can't be read.
pub fn event_time(stamp: &str) -> String {
    stamp_time(stamp).map_or_else(String::new, |t| t.format("%H:%M:%S").to_string())
}

pub fn duration_label(started: &str, finished: Option<&str>) -> String {
    let Some(finished) = finished else {
        return "running".into();
    };
    let (Some(start), Some(end)) = (stamp_time(started), stamp_time(finished)) else {
        return "—".into();
    };
    let secs = (end - start).num_seconds();
    if secs < 0 {
        return "—".into();
    }
    if secs < 60 {
        return format!("{secs}s");
    }
    let minutes = (secs + 30) / 60;
    if minutes >= 60 {
        format!("{}h {}m", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} min")
    }
}

/// "<class> · <unit> · K lectures" when every lecture shares a unit; the class alone for a
/// whole-class run or an update, whose digests are source files.
pub fn scope_label(job: &JobSummary, class_digests: &[DigestInfo]) -> String {
    let Some(course) = job.course.as_deref().filter(|c| !c.is_empty()) else {
        return "—".into();
    };
    let name = course_display_name(course);
    let lectures: Vec<&str> = job
        .digests
        .iter()
        .flatten()
        .map(String::as_str)
        .filter(|path| path.contains("/digests/"))
        .collect();
    let whole = !class_digests.is_empty()
        && class_digests
            .iter()
            .all(|d| lectures.contains(&d.path.as_str()));
    if lectures.is_empty() || whole {
        return name;
    }
    let unit_of = |path: &str| {
        class_digests
            .iter()
            .find(|d| d.path == path)
            .and_then(|d| d.unit.as_deref())
    };
    let first = unit_of(lectures[0]);
    let shared = first.filter(|_| lectures.iter().all(|path| unit_of(path) == first));
    let k = lectures.len();
    let count = format!("{k} {}", if k == 1 { "lecture" } else { "lectures" });
    match shared {
        Some(unit) => format!("{name} · {unit} · {count}"),
        None => format!("{name} · {count}"),
    }
}

#[cfg(test)]
pub fn job(id: &str, status: &str, course: Option<&str>) -> JobSummary {
    JobSummary {
        id: id.into(),
        status: status.into(),
        trigger_kind: "manual".into(),
        skill: None,
        model_id: None,
        started_at: "1794709451".into(),
        finished_at: Some("1794709496".into()),
        error_summary: None,
        exit_code: None,
        course: course.map(str::to_string),
        digests: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(path: &str, unit: &str) -> DigestInfo {
        DigestInfo {
            title: path.into(),
            date: "2026-09-01".into(),
            path: path.into(),
            unit: Some(unit.into()),
            source_path: None,
        }
    }

    #[test]
    fn titles_durations_and_started_labels_read_as_v0_6_3() {
        assert_eq!(job_title("study", Some("quiz")), "Generate quiz");
        assert_eq!(job_title("watch", None), "Update knowledge");
        assert_eq!(job_title("auto_sync", None), "Auto Sync");
        assert_eq!(duration_label("100", Some("145")), "45s");
        assert_eq!(duration_label("100", Some("400")), "5 min");
        assert_eq!(duration_label("100", Some("7900")), "2h 10m");
        assert_eq!(duration_label("100", Some("50")), "—");
        let now = Local.with_ymd_and_hms(2026, 11, 7, 15, 0, 0).unwrap();
        let at = |t: DateTime<Local>| t.timestamp().to_string();
        let today = Local.with_ymd_and_hms(2026, 11, 7, 9, 5, 0).unwrap();
        assert_eq!(started_label(&at(today), now), "9:05 AM");
        let before = Local.with_ymd_and_hms(2026, 11, 6, 23, 0, 0).unwrap();
        assert_eq!(started_label(&at(before), now), "Yesterday");
        let older = Local.with_ymd_and_hms(2026, 10, 3, 9, 0, 0).unwrap();
        assert_eq!(started_label(&at(older), now), "Oct 3");
        assert_eq!(started_label("garbage", now), "garbage");
        assert_eq!(event_time("garbage"), "");
    }

    #[test]
    fn a_scope_names_the_shared_unit_or_only_the_class() {
        let class = [
            digest("bio/digests/a.md", "Unit 1"),
            digest("bio/digests/b.md", "Unit 1"),
            digest("bio/digests/c.md", "Unit 2"),
        ];
        let scoped = |paths: &[&str]| {
            let mut row = job("j", "succeeded", Some("bio"));
            row.digests = Some(paths.iter().map(|p| p.to_string()).collect());
            scope_label(&row, &class)
        };
        assert_eq!(
            scoped(&["bio/digests/a.md", "bio/digests/b.md"]),
            "Bio · Unit 1 · 2 lectures"
        );
        assert_eq!(
            scoped(&["bio/digests/a.md", "bio/digests/c.md"]),
            "Bio · 2 lectures"
        );
        assert_eq!(scoped(&["bio/Unit 1/a.pdf"]), "Bio");
        assert_eq!(scope_label(&job("j", "queued", None), &class), "—");
    }
}
