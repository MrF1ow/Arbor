//! Lecture rows, filters, scope and the voice prompt of a class (U2.10 to U2.13), ported from
//! `desktop/src/domain/lectures.ts`, `voice-prompt.ts` and `workspace-mode.ts`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use arbor_core::api::digests::{DigestInfo, ReadingEntry};
use arbor_core::api::study::DigestRow;

/// Heading for lectures whose source sits at the class root, outside any unit folder.
pub const NO_UNIT_LABEL: &str = "Lectures";
const WEAK_MIN_ANSWERS: u64 = 3;
const WEAK_WRONG_SHARE: f64 = 0.4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LectureBadge {
    Mastery { percent: u32, weak: bool },
    New,
    Unread,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LectureRow {
    /// Course-prefixed path, the one form every command takes.
    pub digest: String,
    pub title: String,
    pub date: String,
    pub weak: bool,
    pub due: u64,
    pub read: bool,
    pub badge: Option<LectureBadge>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitRows {
    pub unit: String,
    pub lectures: Vec<LectureRow>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LectureFilter {
    #[default]
    All,
    Unread,
    Weak,
    Due,
}

impl LectureFilter {
    pub const ALL: [Self; 4] = [Self::All, Self::Unread, Self::Weak, Self::Due];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Unread => "Unread",
            Self::Weak => "Weak",
            Self::Due => "Due",
        }
    }

    fn keeps(self, lecture: &LectureRow) -> bool {
        match self {
            Self::All => true,
            Self::Unread => !lecture.read,
            Self::Weak => lecture.weak,
            Self::Due => lecture.due > 0,
        }
    }
}

/// `digests/x.md`, `Course/digests/x.md` and a bare `x.md` as the course-prefixed form. The
/// course goes first: a class named "Weekly digests" holds `digests/` in its own name.
pub fn to_course_digest(course: &str, path: &str) -> String {
    let rest = path
        .strip_prefix(course)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(path);
    let key = match rest.find("digests/") {
        Some(at) => rest[at..].to_string(),
        None if !rest.contains(['/', '\\']) => format!("digests/{rest}"),
        None => rest.to_string(),
    };
    format!("{course}/{key}")
}

fn is_weak(stats: &DigestRow) -> bool {
    let wrong = stats.quiz_wrong + stats.card_wrong;
    let answers = stats.quiz_correct + stats.card_correct + wrong;
    answers >= WEAK_MIN_ANSWERS && wrong as f64 / answers as f64 > WEAK_WRONG_SHARE
}

/// Text at even places and digit runs at odd ones.
fn digit_runs(text: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    for c in text.to_lowercase().chars() {
        let in_digits = parts.len() % 2 == 0;
        if c.is_ascii_digit() != in_digits {
            parts.push(String::new());
        }
        parts.last_mut().expect("never empty").push(c);
    }
    if parts.len() % 2 == 0 {
        parts.push(String::new());
    }
    parts
}

/// Case-insensitive compare that reads digit runs as numbers (`09-x` < `10-x`).
pub fn natural_compare(a: &str, b: &str) -> Ordering {
    let (left, right) = (digit_runs(a), digit_runs(b));
    for (i, (x, y)) in left.iter().zip(&right).enumerate() {
        let order = if i % 2 == 1 {
            let (x, y) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
            x.len().cmp(&y.len()).then_with(|| x.cmp(y))
        } else {
            x.cmp(y)
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    left.len().cmp(&right.len())
}

/// A `-N` after a `THHMM` stamp is a number; no suffix reads as 1.
fn stem_key(path: &str) -> (&str, u64) {
    let name = path.rsplit('/').next().unwrap_or(path);
    let name = name.strip_suffix(".md").unwrap_or(name);
    if let Some((base, n)) = name.rsplit_once('-') {
        let stamped = base
            .rsplit_once('T')
            .is_some_and(|(_, t)| t.len() == 4 && t.bytes().all(|b| b.is_ascii_digit()));
        if stamped && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) {
            return (base, n.parse().unwrap_or(u64::MAX));
        }
    }
    (name, 1)
}

fn compare_stems(a: &str, b: &str) -> Ordering {
    stem_key(a).cmp(&stem_key(b)).then_with(|| a.cmp(b))
}

/// Rows with a source first, in natural order of it; then the others by date.
fn compare_lectures(a: &DigestInfo, b: &DigestInfo) -> Ordering {
    let source = |info: &DigestInfo| info.source_path.clone().filter(|s| !s.is_empty());
    match (source(a), source(b)) {
        (Some(x), Some(y)) => natural_compare(&x, &y),
        (Some(_), None) => return Ordering::Less,
        (None, Some(_)) => return Ordering::Greater,
        (None, None) => a.date.cmp(&b.date),
    }
    .then_with(|| compare_stems(&a.path, &b.path))
}

/// Lectures by unit, newest unit first, in source order inside a unit.
pub fn build_lecture_rows(
    course: &str,
    digests: &[DigestInfo],
    stats: &BTreeMap<String, DigestRow>,
    reading: &BTreeMap<String, ReadingEntry>,
) -> Vec<UnitRows> {
    let stats: HashMap<String, &DigestRow> = stats
        .iter()
        .map(|(key, row)| (to_course_digest(course, key), row))
        .collect();
    let mut sorted: Vec<&DigestInfo> = digests.iter().collect();
    sorted.sort_by(|a, b| compare_lectures(a, b));
    let mut groups: Vec<UnitRows> = Vec::new();
    for info in sorted {
        let digest = to_course_digest(course, &info.path);
        let row = stats.get(&digest).copied();
        let entry = reading.get(&digest);
        let weak = row.is_some_and(is_weak);
        let mastery = row.filter(|r| r.cards > 0).and_then(|r| r.mastery);
        let badge = match (mastery, entry) {
            (Some(share), _) => Some(LectureBadge::Mastery {
                percent: (share * 100.0).round() as u32,
                weak,
            }),
            (None, None) => Some(LectureBadge::New),
            (None, Some(entry)) => (!entry.read).then_some(LectureBadge::Unread),
        };
        let lecture = LectureRow {
            digest,
            title: info.title.clone(),
            date: info.date.clone(),
            weak,
            due: row.map_or(0, |r| r.due),
            read: entry.is_some_and(|e| e.read),
            badge,
        };
        let unit = info
            .unit
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .unwrap_or(NO_UNIT_LABEL);
        match groups.iter_mut().find(|g| g.unit == unit) {
            Some(group) => group.lectures.push(lecture),
            None => groups.push(UnitRows {
                unit: unit.to_string(),
                lectures: vec![lecture],
            }),
        }
    }
    let newest = |g: &UnitRows| g.lectures.iter().map(|l| l.date.clone()).max();
    groups.sort_by(|a, b| newest(b).cmp(&newest(a)).then_with(|| a.unit.cmp(&b.unit)));
    groups
}

pub fn filter_lectures(rows: &[UnitRows], filter: LectureFilter) -> Vec<UnitRows> {
    rows.iter()
        .map(|g| UnitRows {
            unit: g.unit.clone(),
            lectures: g
                .lectures
                .iter()
                .filter(|l| filter.keeps(l))
                .cloned()
                .collect(),
        })
        .filter(|g| !g.lectures.is_empty())
        .collect()
}

pub fn count_lectures(rows: &[UnitRows], filter: LectureFilter) -> usize {
    rows.iter()
        .flat_map(|g| &g.lectures)
        .filter(|l| filter.keeps(l))
        .count()
}

/// "<unit> · K lectures" when the ticks are one whole unit, else "K lectures".
pub fn scope_label(rows: &[UnitRows], ticked: &[String]) -> Option<String> {
    if ticked.is_empty() {
        return None;
    }
    let n = ticked.len();
    let count = format!("{n} {}", if n == 1 { "lecture" } else { "lectures" });
    let set: HashSet<&str> = ticked.iter().map(String::as_str).collect();
    let whole = rows.iter().find(|g| {
        g.unit != NO_UNIT_LABEL
            && g.lectures.len() == set.len()
            && g.lectures.iter().all(|l| set.contains(l.digest.as_str()))
    });
    Some(whole.map_or(count.clone(), |g| format!("{} · {count}", g.unit)))
}

/// The lecture the Read tab opens: the last opened, else the newest unit's last one.
pub fn pick_read_target(
    rows: &[UnitRows],
    reading: &BTreeMap<String, ReadingEntry>,
) -> Option<String> {
    let mut best: Option<(&str, &str)> = None;
    for lecture in rows.iter().flat_map(|g| &g.lectures) {
        if let Some(at) = reading.get(&lecture.digest).map(|e| e.last_opened.as_str()) {
            if !at.is_empty() && best.is_none_or(|(_, b)| at > b) {
                best = Some((&lecture.digest, at));
            }
        }
    }
    best.map(|(digest, _)| digest.to_string())
        .or_else(|| Some(rows.first()?.lectures.last()?.digest.clone()))
}

/// A digest's notes without its title line or page markers. A lecture's own text must not be
/// able to open or close a lecture block.
pub fn voice_prompt_body(markdown: &str) -> String {
    let text = markdown.replace("\r\n", "\n");
    let text = text.trim_start_matches('\u{feff}').trim_start();
    let text = match text.strip_prefix("# ") {
        Some(rest) => rest.split_once('\n').map_or("", |(_, body)| body),
        None => text,
    };
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find("<!--") {
        out.push_str(&rest[..open]);
        let tail = &rest[open..];
        let inner = tail[4..].trim_start();
        let inner = inner.strip_prefix('/').unwrap_or(inner);
        let marker = inner
            .get(..12)
            .is_some_and(|p| p.eq_ignore_ascii_case("arbor-pages:"));
        match tail.find("-->") {
            Some(end) if marker => rest = &tail[end + 3..],
            _ => {
                out.push_str("<!--");
                rest = &tail[4..];
            }
        }
    }
    out.push_str(rest);
    let mut body = String::new();
    for line in out.lines() {
        let upper = line.to_ascii_uppercase();
        let fenced =
            upper.starts_with("-----BEGIN LECTURE") || upper.starts_with("-----END LECTURE");
        if fenced {
            body.push_str("----- ");
            body.push_str(&line[5..]);
        } else {
            body.push_str(line);
        }
        body.push('\n');
    }
    while body.contains("\n\n\n") {
        body = body.replace("\n\n\n", "\n\n");
    }
    body.trim().to_string()
}

/// A prompt to paste into an AI app's voice mode, over the given `(title, markdown)` lectures.
pub fn build_voice_prompt(class_name: &str, lectures: &[(String, String)]) -> String {
    let n = lectures.len();
    let list = lectures
        .iter()
        .enumerate()
        .map(|(i, (title, _))| format!("{}. {title}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let blocks = lectures
        .iter()
        .enumerate()
        .map(|(i, (title, markdown))| {
            let (k, body) = (i + 1, voice_prompt_body(markdown));
            format!("-----BEGIN LECTURE {k}: {title}-----\n{body}\n-----END LECTURE {k}-----")
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    format!(
        "You are my study partner for the class \"{class_name}\". We are talking out loud in voice mode, so keep each turn short and conversational: no lists, tables, headings or markdown, and never read the notes back word for word.

Use ONLY the class material below as your reference. Do not add facts, examples or definitions that are not in it. If I ask about something the material does not cover, say it isn't in my notes and steer us back to what is. If you are unsure whether something is in the material, say so rather than guess.

How to run the session:
- Start by naming the lectures we can cover in one sentence and ask where I want to begin.
- Help me talk through the ideas: ask me to explain concepts in my own words, then correct or fill gaps from the material.
- Ask one question at a time and wait for my answer. Use the \"Questions to Review\" in the notes when they fit.
- If I'm stuck, give a small hint from the material before giving the answer.

Lectures ({n}):
{list}

{blocks}

When you're ready, greet me briefly and ask which lecture we should start with."
    )
}
