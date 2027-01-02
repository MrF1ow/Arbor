//! Pure rules of the Ask screen (U2.22, U3.5), ported from `desktop/src/domain/chat.ts`,
//! `composer-slash-suggestions.tsx`, `thread-groups.ts` and `lib/dictation.ts`.

use std::cmp::Ordering;

use arbor_core::api::chat::ThreadMeta;
use arbor_core::api::digests::DigestInfo;
use arbor_core::chat_threads::normalize_stamp;
use arbor_core::events::{ChatCitation, ChatLine};
use arbor_core::names::LIBRARY_CHAT_SCOPE;
use chrono::{DateTime, Local};

use crate::route::ChatMode;
use crate::today_model::{digest_slug_from_path, to_course_digest};

pub const SLASH_COMMANDS: [(&str, &str); 2] =
    [("/ask", "direct answer"), ("/explain", "step by step")];

pub fn is_library(course: &str) -> bool {
    course == LIBRARY_CHAT_SCOPE
}

/// The commands the list over the composer shows for `draft`; none once a space is typed.
pub fn slash_options(draft: &str) -> Vec<(&'static str, &'static str)> {
    if !draft.starts_with('/') || draft.contains(' ') {
        return Vec::new();
    }
    let lower = draft.to_lowercase();
    SLASH_COMMANDS
        .into_iter()
        .filter(|(command, _)| command.starts_with(&lower))
        .collect()
}

/// `/ask` or `/explain` at the very start of a message, and the message without it.
pub fn parse_slash(text: &str) -> (Option<ChatMode>, &str) {
    for (command, mode) in [("/ask", ChatMode::Ask), ("/explain", ChatMode::Explain)] {
        let Some(head) = text.get(..command.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(command) {
            continue;
        }
        let rest = &text[command.len()..];
        if rest.is_empty() {
            return (Some(mode), rest);
        }
        if let Some(rest) = rest.strip_prefix(' ') {
            return (Some(mode), rest);
        }
    }
    (None, text)
}

/// The class a cited path belongs to: its first segment.
pub fn course_of_path(path: &str) -> String {
    path.replace('\\', "/")
        .split('/')
        .next()
        .unwrap_or_default()
        .to_string()
}

pub fn is_overview_path(path: &str) -> bool {
    let path = path.replace('\\', "/");
    path == "course.md" || path.ends_with("/course.md")
}

/// A lecture the list does not know, named from its file:
/// `2026-10-01-ion-channels.md` is "Ion channels".
fn name_from_path(path: &str) -> String {
    let slug = digest_slug_from_path(path);
    let bytes = slug.as_bytes();
    let dated = bytes.len() > 11
        && bytes[..11].iter().enumerate().all(|(i, b)| match i {
            4 | 7 | 10 => *b == b'-',
            _ => b.is_ascii_digit(),
        });
    let words = if dated { &slug[11..] } else { &slug };
    let words = words
        .split(['-', '_'])
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = words.trim().chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => path.to_string(),
    }
}

/// "Cell respiration · Glycolysis · p. 3-4", or "Course overview · …".
pub fn citation_label(citation: &ChatCitation, course: &str, digests: &[DigestInfo]) -> String {
    let path = citation.digest_path.as_deref().unwrap_or_default();
    let name = if is_overview_path(path) {
        "Course overview".to_string()
    } else {
        let slug = digest_slug_from_path(path);
        digests
            .iter()
            .find(|d| digest_slug_from_path(&d.path) == slug)
            .map(|d| d.title.clone())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| name_from_path(path))
    };
    let mut parts = Vec::new();
    if !course.is_empty() {
        parts.push(course.to_string());
    }
    parts.push(name);
    parts.extend(citation.heading_id.clone().filter(|h| !h.is_empty()));
    if let Some(pages) = citation.page_range.as_deref().map(str::trim) {
        if !pages.is_empty() {
            parts.push(format!("p. {pages}"));
        }
    }
    parts.join(" · ")
}

/// The lectures an answer cites, each once. The course overview is not a lecture, and neither is
/// a path the class has no digest for (`known` is `None` until the list is in).
pub fn cited_lectures(line: &ChatLine, scope: &str, known: Option<&[String]>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for citation in line.citations.iter().flatten() {
        let path = citation.digest_path.as_deref().unwrap_or_default();
        if path.is_empty() || is_overview_path(path) {
            continue;
        }
        let digest = if is_library(scope) {
            to_course_digest(&course_of_path(path), path)
        } else {
            to_course_digest(scope, path)
        };
        if known.is_none_or(|k| k.contains(&digest)) && !out.contains(&digest) {
            out.push(digest);
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadGroup {
    Today,
    ThisWeek,
    Earlier,
}

impl ThreadGroup {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::ThisWeek => "This week",
            Self::Earlier => "Earlier",
        }
    }
}

/// A chat stamp in local time; the `…SSZ.fff` form of older builds is read too.
fn stamp_time(stamp: &str) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(&normalize_stamp(stamp))
        .ok()
        .map(|t| t.with_timezone(&Local))
}

fn days_ago(at: Option<DateTime<Local>>, now: DateTime<Local>) -> i64 {
    at.map_or(i64::MAX, |at| {
        (now.date_naive() - at.date_naive()).num_days()
    })
}

/// The chats whose title holds `filter`, newest first, in sections; empty sections are left out.
pub fn group_threads(
    threads: &[ThreadMeta],
    filter: &str,
    now: DateTime<Local>,
) -> Vec<(ThreadGroup, Vec<ThreadMeta>)> {
    let needle = filter.trim().to_lowercase();
    let mut kept: Vec<_> = threads
        .iter()
        .filter(|t| t.title.to_lowercase().contains(&needle))
        .map(|t| (stamp_time(&t.updated_at), t))
        .collect();
    kept.sort_by(|(a, x), (b, y)| match (a, b) {
        (Some(a), Some(b)) => b.cmp(a),
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (None, None) => y.updated_at.cmp(&x.updated_at),
    });
    [
        ThreadGroup::Today,
        ThreadGroup::ThisWeek,
        ThreadGroup::Earlier,
    ]
    .into_iter()
    .map(|group| {
        let rows = kept
            .iter()
            .filter(|(at, _)| {
                group
                    == match days_ago(*at, now) {
                        i64::MIN..=0 => ThreadGroup::Today,
                        1..=6 => ThreadGroup::ThisWeek,
                        _ => ThreadGroup::Earlier,
                    }
            })
            .map(|(_, t)| (*t).clone())
            .collect::<Vec<_>>();
        (group, rows)
    })
    .filter(|(_, rows)| !rows.is_empty())
    .collect()
}

/// "Explain · 2 hr ago" today, "Ask · Tue" this week, "Ask · Oct 1" before that.
pub fn thread_meta(thread: &ThreadMeta, now: DateTime<Local>) -> String {
    let mode = ChatMode::parse(&thread.mode).unwrap_or_default().label();
    let Some(at) = stamp_time(&thread.updated_at) else {
        return mode.to_string();
    };
    let when = match days_ago(Some(at), now) {
        i64::MIN..=0 => {
            let seconds = (now - at).num_seconds().max(0);
            let minutes = (seconds + 30) / 60;
            if seconds < 60 {
                "now".to_string()
            } else if minutes < 60 {
                format!("{minutes} min ago")
            } else {
                format!("{} hr ago", (minutes + 30) / 60)
            }
        }
        1..=6 => at.format("%a").to_string(),
        _ => at.format("%b %-d").to_string(),
    };
    format!("{mode} · {when}")
}

/// What the composer held when dictation began.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictationBase {
    pub text: String,
    /// The selection, as byte offsets in order.
    pub start: usize,
    pub end: usize,
}

/// `spoken` in place of the selection, with a space on each side that needs one, and where the
/// caret goes.
pub fn splice_dictation(base: &DictationBase, spoken: &str) -> (String, usize) {
    let spoken = spoken.trim();
    if spoken.is_empty() {
        return (base.text.clone(), base.end);
    }
    let (before, after) = (&base.text[..base.start], &base.text[base.end..]);
    let gap = |c: Option<char>| match c {
        Some(c) if !c.is_whitespace() => " ",
        _ => "",
    };
    let lead = gap(before.chars().next_back());
    let trail = gap(after.chars().next());
    (
        format!("{before}{lead}{spoken}{trail}{after}"),
        before.len() + lead.len() + spoken.len(),
    )
}

pub fn elapsed_label(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};

    use super::*;

    #[test]
    fn slash_commands_filter_and_parse_like_the_desktop() {
        assert_eq!(slash_options("/").len(), 2);
        assert_eq!(slash_options("/EX")[0].0, "/explain");
        assert!(slash_options("/ask ").is_empty());
        assert!(slash_options("ask").is_empty());
        assert_eq!(
            parse_slash("/Explain why"),
            (Some(ChatMode::Explain), "why")
        );
        assert_eq!(parse_slash("/ask"), (Some(ChatMode::Ask), ""));
        assert_eq!(parse_slash("/asking"), (None, "/asking"));
        assert_eq!(parse_slash(" /ask x"), (None, " /ask x"));
        assert_eq!(parse_slash("é"), (None, "é"));
    }

    #[test]
    fn dictation_is_spliced_with_the_spaces_it_needs() {
        let base = |text: &str, start, end| DictationBase {
            text: text.into(),
            start,
            end,
        };
        assert_eq!(splice_dictation(&base("", 0, 0), " hi "), ("hi".into(), 2));
        assert_eq!(
            splice_dictation(&base("aéb", 1, 3), "x"),
            ("a x b".into(), 3)
        );
        assert_eq!(splice_dictation(&base("a ", 2, 2), "x"), ("a x".into(), 3));
        assert_eq!(splice_dictation(&base("ab", 0, 2), " "), ("ab".into(), 2));
        assert_eq!(elapsed_label(65.9), "1:05");
    }

    #[test]
    fn chats_are_grouped_by_calendar_day_newest_first() {
        let now = Local.with_ymd_and_hms(2026, 11, 7, 12, 0, 0).unwrap();
        let meta = |id: &str, at: DateTime<Local>, mode: &str| ThreadMeta {
            id: id.into(),
            title: format!("Chat {id}"),
            mode: mode.into(),
            created_at: String::new(),
            updated_at: at.to_rfc3339(),
        };
        let mut odd = meta("odd", now, "ask");
        odd.updated_at = "?".into();
        let list = [
            odd,
            meta("old", now - Duration::days(7), "ask"),
            meta("week", now - Duration::days(4), "ask"),
            meta("b", now - Duration::hours(2), "explain"),
            meta("a", now - Duration::seconds(20), "ask"),
        ];
        let groups = group_threads(&list, "", now);
        let shape: Vec<_> = groups
            .iter()
            .map(|(g, t)| (g.label(), t.iter().map(|t| &*t.id).collect::<Vec<_>>()))
            .collect();
        assert_eq!(
            shape,
            [
                ("Today", vec!["a", "b"]),
                ("This week", vec!["week"]),
                ("Earlier", vec!["old", "odd"]),
            ]
        );
        assert_eq!(thread_meta(&list[3], now), "Explain · 2 hr ago");
        assert_eq!(thread_meta(&list[4], now), "Ask · now");
        assert_eq!(thread_meta(&list[2], now), "Ask · Tue");
        assert_eq!(thread_meta(&list[1], now), "Ask · Oct 31");
        assert_eq!(thread_meta(&list[0], now), "Ask");
        assert_eq!(group_threads(&list, "CHAT B", now).len(), 1);
    }

    #[test]
    fn citations_name_the_lecture_and_drop_what_is_no_lecture() {
        let cite = |path: &str, heading: &str, pages: &str| ChatCitation {
            digest_path: Some(path.into()),
            heading_id: Some(heading.into()),
            page_range: Some(pages.into()),
            ..ChatCitation::default()
        };
        let known = [DigestInfo {
            path: "Bio/digests/a.md".into(),
            title: "Cells".into(),
            date: String::new(),
            unit: None,
            source_path: None,
        }];
        let label = |c: &ChatCitation, course: &str| citation_label(c, course, &known);
        assert_eq!(
            label(&cite("digests/a.md", "Mitosis", "3-4"), ""),
            "Cells · Mitosis · p. 3-4"
        );
        assert_eq!(
            label(&cite("Bio/course.md", "", ""), "Bio"),
            "Bio · Course overview"
        );
        assert_eq!(
            label(&cite("digests/2026-10-01-ion-channels.md", "", " "), ""),
            "Ion channels"
        );
        let line = ChatLine {
            ts: None,
            role: "assistant".into(),
            mode: None,
            content: None,
            supported: None,
            citations: Some(vec![
                cite("digests/a.md", "", ""),
                cite("Bio/digests/a.md", "x", ""),
                cite("Bio/course.md", "", ""),
                cite("digests/gone.md", "", ""),
            ]),
            extra: Default::default(),
        };
        let have = ["Bio/digests/a.md".to_string()];
        assert_eq!(cited_lectures(&line, "Bio", Some(&have)), have);
        assert_eq!(cited_lectures(&line, "Bio", None).len(), 2);
    }
}
