//! Domain model and formatting helpers for the Today screen, First run, and Sidebar
//! (ported from `desktop/src/domain/today.ts`, `desktop/src/components/today/today-model.ts`,
//! `desktop/src/domain/course.ts`, and `desktop/src/domain/course-icons.ts`).

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use arbor_core::api::courses::CourseMetas;
use arbor_core::api::digests::{DigestInfo, ReadingEntry};
use arbor_core::api::study::{Accuracy, PlanProgress, QuizAccuracy, StudyToday};
use arbor_core::settings::KnowledgeRootEntry;

/// Review time is estimated at 18 seconds per card.
pub const SECONDS_PER_CARD: usize = 18;

/// Continue reading shows at most 4 lectures.
pub const CONTINUE_READING_LIMIT: usize = 4;

/// Course color keys matching `desktop/src/domain/course-icons.ts` and `Theme::course_palette`.
pub const COURSE_COLOR_KEYS: &[(&str, &str)] = &[
    ("olive", "Olive"),
    ("bark", "Bark"),
    ("clay", "Clay"),
    ("sky", "Sky"),
    ("plum", "Plum"),
    ("sand", "Sand"),
    ("slate", "Slate"),
    ("moss", "Moss"),
];

/// Course icon keys supported by the sidebar icon picker.
pub const COURSE_ICON_KEYS: &[(&str, &str)] = &[
    ("book-open", "Book"),
    ("flask-conical", "Chemistry"),
    ("atom", "Physics"),
    ("dna", "Biology"),
    ("leaf", "Botany"),
    ("brain", "Neuroscience"),
    ("globe", "Geography"),
    ("calculator", "Math"),
    ("code", "Computer Science"),
    ("cpu", "Systems"),
    ("database", "Databases"),
    ("chart-line", "Economics"),
    ("landmark", "History"),
    ("scroll", "Literature"),
    ("music", "Music"),
    ("palette", "Art"),
    ("scale", "Law"),
    ("briefcase", "Business"),
];

const ROMAN_NUMERALS: &[&str] = &["i", "ii", "iii", "iv", "v", "vi", "vii", "viii", "ix", "x"];

/// `"cell-biology"` -> `"Cell Biology"`. Only an all-lowercase slug-like folder name (words joined
/// by `-` or `_`) is title-cased; any other name is kept verbatim.
pub fn course_display_name(name: &str) -> String {
    if !is_slug_name(name) {
        return name.to_string();
    }
    name.split(['-', '_'])
        .map(|part| {
            if ROMAN_NUMERALS.contains(&part) {
                part.to_uppercase()
            } else {
                let mut chars = part.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_slug_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut prev_sep = true;
    for ch in name.chars() {
        if ch == '-' || ch == '_' {
            if prev_sep {
                return false;
            }
            prev_sep = true;
        } else if ch.is_lowercase() || ch.is_numeric() {
            prev_sep = false;
        } else {
            return false;
        }
    }
    !prev_sep
}

/// Disambiguates libraries that share a display name by appending ` (<parent-dir>)`.
pub fn workspace_root_label(entry: &KnowledgeRootEntry, all: &[KnowledgeRootEntry]) -> String {
    let dupes = all.iter().filter(|e| e.name == entry.name).count();
    if dupes <= 1 {
        return entry.name.clone();
    }
    let trimmed = entry.path.trim_end_matches('/');
    let parts: Vec<&str> = trimmed.split('/').collect();
    let parent = if parts.len() >= 2 {
        parts[parts.len() - 2]
    } else {
        ""
    };
    if parent.is_empty() {
        entry.name.clone()
    } else {
        format!("{} ({parent})", entry.name)
    }
}

/// Display name for a library root path.
pub fn library_name_for_root(root: &str, all: &[KnowledgeRootEntry]) -> String {
    if let Some(entry) = all.iter().find(|e| e.path == root) {
        return workspace_root_label(entry, all);
    }
    let trimmed = root.trim_end_matches('/');
    trimmed
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(root)
        .to_string()
}

/// Returns the stored course icon key if valid, else `"book-open"`.
pub fn course_icon_key<'a>(meta: Option<&'a CourseMetas>, course: &str) -> &'a str {
    let Some(key) = meta
        .and_then(|m| m.get(course))
        .and_then(|e| e.icon.as_deref())
    else {
        return "book-open";
    };
    if COURSE_ICON_KEYS.iter().any(|(k, _)| *k == key) {
        key
    } else {
        "book-open"
    }
}

/// Returns the stored course color index in `Theme::course_palette`, if explicitly set.
pub fn course_color_index(meta: Option<&CourseMetas>, course: &str) -> Option<usize> {
    let key = meta.and_then(|m| m.get(course))?.color.as_deref()?;
    COURSE_COLOR_KEYS.iter().position(|(k, _)| *k == key)
}

/// Ensures a digest path is prefixed with `<course>/`.
pub fn to_course_digest(course: &str, path: &str) -> String {
    let prefix = format!("{course}/");
    if path.starts_with(&prefix) {
        path.to_string()
    } else {
        format!("{course}/{path}")
    }
}

/// Extracts the digest filename stem (slug) from a digest path such as `digests/ch1.md`.
pub fn digest_slug_from_path(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.strip_suffix(".md").unwrap_or(file).to_string()
}

/// One class row on Today, tagged with its owning library root.
#[derive(Clone, Debug, PartialEq)]
pub struct TodayCourseRow {
    pub root: String,
    pub course: String,
    pub digest_count: u64,
    pub due_ids: Vec<String>,
    pub deck_count: u64,
    pub mastered: u64,
    pub mastery: Option<f64>,
    pub exam_date: Option<String>,
    pub days_to_exam: Option<i64>,
    pub plan: Option<PlanProgress>,
    pub error: Option<String>,
}

/// One weak topic row merged across libraries.
#[derive(Clone, Debug, PartialEq)]
pub struct TodayWeakTopic {
    pub root: String,
    pub course: String,
    pub label: String,
    pub digest: String,
    pub heading: Option<String>,
    pub wrong_rate: f64,
    pub wrong: u64,
    pub correct: u64,
}

/// Earliest upcoming exam across all libraries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodayNextExam {
    pub root: String,
    pub course: String,
    pub exam_date: String,
    pub days_to_exam: i64,
}

/// One library that failed to load `study_today`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodayLibraryError {
    pub root: String,
    pub message: String,
}

/// Merged Today summary across every configured library.
#[derive(Clone, Debug, PartialEq)]
pub struct TodaySummary {
    pub courses: Vec<TodayCourseRow>,
    pub weak_topics: Vec<TodayWeakTopic>,
    pub quiz_accuracy: QuizAccuracy,
    pub next_exam: Option<TodayNextExam>,
    pub errors: Vec<TodayLibraryError>,
}

/// Merges per-library `study_today` results into a single `TodaySummary` (ported from
/// `desktop/src/domain/today.ts`).
pub fn merge_today(results: &[(&str, Result<&StudyToday, &str>)]) -> TodaySummary {
    let mut summary = TodaySummary {
        courses: Vec::new(),
        weak_topics: Vec::new(),
        quiz_accuracy: QuizAccuracy {
            this_week: Accuracy {
                correct: 0,
                total: 0,
            },
            last_week: Accuracy {
                correct: 0,
                total: 0,
            },
        },
        next_exam: None,
        errors: Vec::new(),
    };

    for &(root, ref res) in results {
        match res {
            Err(msg) => {
                summary.errors.push(TodayLibraryError {
                    root: root.to_string(),
                    message: (*msg).to_string(),
                });
            }
            Ok(payload) => {
                for c in &payload.courses {
                    summary.courses.push(TodayCourseRow {
                        root: root.to_string(),
                        course: c.course.clone(),
                        digest_count: c.digest_count,
                        due_ids: c.due_ids.clone(),
                        deck_count: c.deck_count,
                        mastered: c.mastered,
                        mastery: c.mastery,
                        exam_date: c.exam_date.clone(),
                        days_to_exam: c.days_to_exam,
                        plan: c.plan.clone(),
                        error: c.error.clone(),
                    });
                }
                for t in &payload.weak_topics {
                    let raw_digest = t.digest.as_deref().unwrap_or("");
                    let label = t
                        .label
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(raw_digest)
                        .to_string();
                    summary.weak_topics.push(TodayWeakTopic {
                        root: root.to_string(),
                        course: t.course.clone(),
                        label,
                        digest: to_course_digest(&t.course, raw_digest),
                        heading: t.heading.clone(),
                        wrong_rate: t.wrong_rate,
                        wrong: t.wrong,
                        correct: t.correct,
                    });
                }
                summary.quiz_accuracy.this_week.correct += payload.quiz_accuracy.this_week.correct;
                summary.quiz_accuracy.this_week.total += payload.quiz_accuracy.this_week.total;
                summary.quiz_accuracy.last_week.correct += payload.quiz_accuracy.last_week.correct;
                summary.quiz_accuracy.last_week.total += payload.quiz_accuracy.last_week.total;
                if let Some(exam) = &payload.next_exam {
                    let earlier = summary
                        .next_exam
                        .as_ref()
                        .is_none_or(|cur| exam.exam_date < cur.exam_date);
                    if earlier {
                        summary.next_exam = Some(TodayNextExam {
                            root: root.to_string(),
                            course: exam.course.clone(),
                            exam_date: exam.exam_date.clone(),
                            days_to_exam: exam.days_to_exam,
                        });
                    }
                }
            }
        }
    }

    summary.weak_topics.sort_by(|a, b| {
        b.wrong_rate
            .total_cmp(&a.wrong_rate)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.course.cmp(&b.course))
    });

    summary
}

/// Whole minutes to review `cards` cards, at least 1 while any are due.
pub fn review_minutes(cards: usize) -> usize {
    if cards == 0 {
        0
    } else {
        (((cards * SECONDS_PER_CARD) as f64 / 60.0).round() as usize).max(1)
    }
}

/// Classes with due cards ordered for "Start review": nearest upcoming exam (`days_to_exam >= 0`)
/// first, then most due cards, then course name, then library root.
pub fn review_order(courses: &[TodayCourseRow]) -> Vec<TodayCourseRow> {
    let mut due: Vec<TodayCourseRow> = courses
        .iter()
        .filter(|c| !c.due_ids.is_empty())
        .cloned()
        .collect();
    due.sort_by(|a, b| {
        let a_days = a.days_to_exam.filter(|&d| d >= 0).unwrap_or(i64::MAX);
        let b_days = b.days_to_exam.filter(|&d| d >= 0).unwrap_or(i64::MAX);
        a_days
            .cmp(&b_days)
            .then_with(|| b.due_ids.len().cmp(&a.due_ids.len()))
            .then_with(|| a.course.cmp(&b.course))
            .then_with(|| a.root.cmp(&b.root))
    });
    due
}

pub fn days_left_label(days: i64) -> String {
    if days <= 0 {
        "Today".to_string()
    } else if days == 1 {
        "1 day".to_string()
    } else {
        format!("{days} days")
    }
}

pub fn accuracy_percent(acc: &Accuracy) -> Option<u64> {
    if acc.total == 0 {
        None
    } else {
        Some(((acc.correct as f64 / acc.total as f64) * 100.0).round() as u64)
    }
}

pub fn accuracy_caption(this_week: &Accuracy, last_week: &Accuracy) -> String {
    let Some(now) = accuracy_percent(this_week) else {
        return "last 7 days".to_string();
    };
    let Some(before) = accuracy_percent(last_week) else {
        return "last 7 days".to_string();
    };
    if now == before {
        format!("last 7 days · same as {before}%")
    } else if now > before {
        format!("last 7 days · up from {before}%")
    } else {
        format!("last 7 days · down from {before}%")
    }
}

const MONTH_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

const WEEKDAY_LONG: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// `"2026-11-16"` -> `"Nov 16"`.
pub fn format_exam_date(iso: &str) -> String {
    let mut parts = iso.split('-');
    let (Some(_y), Some(m), Some(d)) = (parts.next(), parts.next(), parts.next()) else {
        return iso.to_string();
    };
    let (Ok(month), Ok(day)) = (m.parse::<usize>(), d.parse::<u32>()) else {
        return iso.to_string();
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return iso.to_string();
    }
    format!("{} {day}", MONTH_SHORT[month - 1])
}

/// Formats a UTC day count since Unix epoch as `"Thursday, Nov 7"`.
pub fn format_epoch_days(days_since_epoch: i64) -> String {
    let (_year, month, day) = civil_from_days(days_since_epoch);
    // 1970-01-01 was Thursday (index 4 in Sunday=0..Saturday=6).
    let weekday = ((days_since_epoch + 4).rem_euclid(7)) as usize;
    format!(
        "{}, {} {day}",
        WEEKDAY_LONG[weekday],
        MONTH_SHORT[(month - 1) as usize]
    )
}

/// Formats today's date as `"Thursday, Nov 7"`.
pub fn format_today_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_epoch_days(secs.div_euclid(86_400))
}

/// Howard Hinnant's civil-from-days algorithm: days since 1970-01-01 -> `(year, month 1..=12, day 1..=31)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

pub struct ContinueSource<'a> {
    pub root: &'a str,
    pub course: &'a str,
    pub digests: &'a [DigestInfo],
    pub reading: &'a BTreeMap<String, ReadingEntry>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContinueItem {
    pub root: String,
    pub course: String,
    pub digest: String,
    pub slug: String,
    pub title: String,
    pub fraction: Option<f64>,
}

/// Lectures to pick up again: opened but not read (`"N% read"`, most recently opened first), then
/// never opened (`"New"`, newest lecture date first). Read lectures drop off.
pub fn continue_reading(sources: &[ContinueSource<'_>], limit: usize) -> Vec<ContinueItem> {
    let mut opened: Vec<(ContinueItem, String)> = Vec::new();
    let mut fresh: Vec<(ContinueItem, String)> = Vec::new();

    for source in sources {
        for info in source.digests {
            let digest = to_course_digest(source.course, &info.path);
            let entry = source.reading.get(&digest);
            if entry.is_some_and(|e| e.read) {
                continue;
            }
            let item = ContinueItem {
                root: source.root.to_string(),
                course: source.course.to_string(),
                digest: digest.clone(),
                slug: digest_slug_from_path(&info.path),
                title: info.title.clone(),
                fraction: entry.map(|e| e.fraction),
            };
            if let Some(e) = entry {
                opened.push((item, e.last_opened.clone()));
            } else {
                fresh.push((item, info.date.clone()));
            }
        }
    }

    let cmp = |a: &(ContinueItem, String), b: &(ContinueItem, String)| {
        b.1.cmp(&a.1).then_with(|| a.0.digest.cmp(&b.0.digest))
    };
    opened.sort_by(cmp);
    fresh.sort_by(cmp);

    opened
        .into_iter()
        .chain(fresh)
        .take(limit)
        .map(|(item, _)| item)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arbor_core::api::study::{NextExam, TodayCourse, WeakTopic};
    use arbor_core::settings::KnowledgeKind;

    #[test]
    fn course_display_name_formats_slugs_and_preserves_typed_names() {
        assert_eq!(course_display_name("cell-biology"), "Cell Biology");
        assert_eq!(course_display_name("calculus_ii"), "Calculus II");
        assert_eq!(course_display_name("iOS Development"), "iOS Development");
        assert_eq!(course_display_name("BIOL 2410"), "BIOL 2410");
        assert_eq!(course_display_name("Pre-Med Biology"), "Pre-Med Biology");
    }

    #[test]
    fn workspace_root_label_disambiguates_duplicate_names() {
        let a = KnowledgeRootEntry {
            path: "/demo/fall/Knowledge".into(),
            kind: KnowledgeKind::Personal,
            name: "Knowledge".into(),
            worker_id: None,
            extra: Default::default(),
        };
        let b = KnowledgeRootEntry {
            path: "/demo/spring/Knowledge".into(),
            kind: KnowledgeKind::Shared,
            name: "Knowledge".into(),
            worker_id: None,
            extra: Default::default(),
        };
        let all = vec![a.clone(), b.clone()];
        assert_eq!(workspace_root_label(&a, &all), "Knowledge (fall)");
        assert_eq!(workspace_root_label(&b, &all), "Knowledge (spring)");
        assert_eq!(
            workspace_root_label(&a, std::slice::from_ref(&a)),
            "Knowledge"
        );
    }

    #[test]
    fn merge_today_sums_accuracy_picks_earliest_exam_and_sorts_weak_topics() {
        let lib_a = StudyToday {
            courses: vec![TodayCourse {
                course: "Bio 101".into(),
                digest_count: 3,
                due_ids: vec!["c1".into(), "c2".into()],
                deck_count: 10,
                mastered: 5,
                mastery: Some(0.5),
                exam_date: Some("2027-02-10".into()),
                days_to_exam: Some(9),
                plan: Some(PlanProgress { done: 3, total: 6 }),
                error: None,
            }],
            weak_topics: vec![WeakTopic {
                course: "Bio 101".into(),
                label: Some("Glycolysis".into()),
                digest: Some("digests/ch2.md".into()),
                heading: None,
                wrong_rate: 0.4,
                wrong: 2,
                correct: 3,
            }],
            quiz_accuracy: QuizAccuracy {
                this_week: Accuracy {
                    correct: 8,
                    total: 10,
                },
                last_week: Accuracy {
                    correct: 6,
                    total: 10,
                },
            },
            next_exam: Some(NextExam {
                course: "Bio 101".into(),
                exam_date: "2027-02-10".into(),
                days_to_exam: 9,
            }),
        };
        let lib_b = StudyToday {
            courses: vec![TodayCourse {
                course: "Linear Algebra".into(),
                digest_count: 2,
                due_ids: vec!["l1".into()],
                deck_count: 4,
                mastered: 2,
                mastery: Some(0.5),
                exam_date: Some("2027-02-05".into()),
                days_to_exam: Some(4),
                plan: None,
                error: None,
            }],
            weak_topics: vec![WeakTopic {
                course: "Linear Algebra".into(),
                label: Some("Eigenvalues".into()),
                digest: Some("digests/eigen.md".into()),
                heading: None,
                wrong_rate: 0.6,
                wrong: 3,
                correct: 2,
            }],
            quiz_accuracy: QuizAccuracy {
                this_week: Accuracy {
                    correct: 2,
                    total: 10,
                },
                last_week: Accuracy {
                    correct: 4,
                    total: 10,
                },
            },
            next_exam: Some(NextExam {
                course: "Linear Algebra".into(),
                exam_date: "2027-02-05".into(),
                days_to_exam: 4,
            }),
        };

        let merged = merge_today(&[
            ("/a", Ok(&lib_a)),
            ("/b", Ok(&lib_b)),
            ("/c", Err("offline")),
        ]);
        assert_eq!(merged.courses.len(), 2);
        assert_eq!(merged.errors.len(), 1);
        assert_eq!(merged.errors[0].root, "/c");
        assert_eq!(merged.quiz_accuracy.this_week.correct, 10);
        assert_eq!(merged.quiz_accuracy.this_week.total, 20);
        assert_eq!(merged.next_exam.as_ref().unwrap().course, "Linear Algebra");
        assert_eq!(merged.weak_topics[0].label, "Eigenvalues");
        assert_eq!(
            merged.weak_topics[0].digest,
            "Linear Algebra/digests/eigen.md"
        );
    }

    #[test]
    fn review_order_prefers_nearest_upcoming_exam_then_most_due() {
        let mk = |course: &str, due: usize, days: Option<i64>| TodayCourseRow {
            root: "/lib".into(),
            course: course.into(),
            digest_count: 1,
            due_ids: (0..due).map(|i| format!("c{i}")).collect(),
            deck_count: 10,
            mastered: 0,
            mastery: Some(0.0),
            exam_date: None,
            days_to_exam: days,
            plan: None,
            error: None,
        };
        let ordered = review_order(&[
            mk("NoDue", 0, Some(1)),
            mk("NoExamMany", 20, None),
            mk("LaterExam", 15, Some(10)),
            mk("SoonExamFew", 2, Some(3)),
            mk("PastExam", 30, Some(-2)),
        ]);
        let names: Vec<&str> = ordered.iter().map(|c| c.course.as_str()).collect();
        assert_eq!(
            names,
            vec!["SoonExamFew", "LaterExam", "PastExam", "NoExamMany"]
        );
    }

    #[test]
    fn continue_reading_orders_opened_before_new_and_skips_read() {
        let digests = vec![
            DigestInfo {
                path: "digests/read.md".into(),
                title: "Already Read".into(),
                date: "2027-01-05".into(),
                unit: None,
                source_path: None,
            },
            DigestInfo {
                path: "digests/opened.md".into(),
                title: "Halfway Done".into(),
                date: "2027-01-01".into(),
                unit: None,
                source_path: None,
            },
            DigestInfo {
                path: "digests/new.md".into(),
                title: "Brand New".into(),
                date: "2027-01-04".into(),
                unit: None,
                source_path: None,
            },
        ];
        let mut reading = BTreeMap::new();
        reading.insert(
            "Bio 101/digests/read.md".into(),
            ReadingEntry {
                fraction: 1.0,
                read: true,
                last_opened: "2027-01-05T10:00:00Z".into(),
            },
        );
        reading.insert(
            "Bio 101/digests/opened.md".into(),
            ReadingEntry {
                fraction: 0.45,
                read: false,
                last_opened: "2027-01-03T10:00:00Z".into(),
            },
        );

        let items = continue_reading(
            &[ContinueSource {
                root: "/lib",
                course: "Bio 101",
                digests: &digests,
                reading: &reading,
            }],
            CONTINUE_READING_LIMIT,
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Halfway Done");
        assert_eq!(items[0].fraction, Some(0.45));
        assert_eq!(items[1].title, "Brand New");
        assert_eq!(items[1].fraction, None);
    }

    #[test]
    fn date_and_accuracy_formatting_match_desktop() {
        assert_eq!(format_exam_date("2026-11-16"), "Nov 16");
        assert_eq!(format_epoch_days(0), "Thursday, Jan 1");
        assert_eq!(days_left_label(0), "Today");
        assert_eq!(days_left_label(1), "1 day");
        assert_eq!(days_left_label(5), "5 days");
        assert_eq!(review_minutes(0), 0);
        assert_eq!(review_minutes(1), 1);
        assert_eq!(review_minutes(10), 3);
        assert_eq!(
            accuracy_caption(
                &Accuracy {
                    correct: 8,
                    total: 10
                },
                &Accuracy {
                    correct: 7,
                    total: 10
                },
            ),
            "last 7 days · up from 70%"
        );
    }
}
