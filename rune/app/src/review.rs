//! What a pending file is in the update review, its page ranges, and what a file whose name
//! clashes may do (U2.24, U2.25), ported from `desktop/src/domain/update.ts` and
//! `import-clash-dialog.tsx`.

use std::collections::{HashMap, HashSet};

use arbor_core::api::courses::{ImportCheck, ImportStatus};
use arbor_core::events::PendingSource;
use arbor_core::import::ImportChoice;

pub const MORE_THAN_ONE_LECTURE_HINT: &str =
    "This file has more than one lecture. Delete the extra lecture's file first";
const BUSY_HINT: &str = "Wait for the running job to finish";
const NAME_TAKEN_HINT: &str = "Another file with this name is already updating or replacing it";

pub fn replace_warning(title: &str) -> String {
    format!("Replacing rebuilds {title} from the new file. Its reading progress, cards, quiz questions and their scores are removed.")
}

pub fn relative_to_root(path: &str, root: &str) -> String {
    path.strip_prefix(root.trim_end_matches('/'))
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(path)
        .to_string()
}

// --- page ranges -------------------------------------------------------------------------------

pub fn format_ranges(ranges: &[(u64, u64)]) -> String {
    ranges
        .iter()
        .map(|(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `None` for a blank box: the whole file.
pub fn parse_ranges(raw: &str, pages: u64) -> Result<Option<Vec<[u32; 2]>>, String> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    raw.split(',')
        .map(|bit| {
            let bit = bit.trim();
            let (a, b) = bit.split_once('-').unwrap_or((bit, bit));
            let number = |s: &str| {
                let s = s.trim();
                let digits = !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
                digits.then(|| s.parse::<u32>().unwrap_or(u32::MAX))
            };
            let (Some(a), Some(b)) = (number(a), number(b)) else {
                return Err(format!("Invalid range \"{bit}\". Use 3-5 or 8."));
            };
            if a < 1 || u64::from(b) > pages || a > b {
                return Err(format!("Range {a}-{b} is outside 1-{pages}."));
            }
            Ok([a, b])
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

// --- the rows of the update review ---------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewKind {
    Update,
    /// Doesn't look like the file its lecture was built from, and nobody chose to rebuild it.
    Different,
    /// Replace was confirmed but not finished.
    ReplacePending,
}

pub fn review_kind(p: &PendingSource) -> ReviewKind {
    if p.replace_pending == Some(true) {
        ReviewKind::ReplacePending
    } else if p.content_status.as_deref() == Some("different") && p.rebuild != Some(true) {
        ReviewKind::Different
    } else {
        ReviewKind::Update
    }
}

/// Why a held-back row's Replace is off.
pub fn replace_disabled_reason(p: &PendingSource) -> Option<&'static str> {
    let different = review_kind(p) == ReviewKind::Different;
    match p.lecture_count? {
        0 if different => {
            Some("Its lecture's digest file is gone. New lecture digests this file again.")
        }
        0 => Some("Its lecture's digest file is gone. Keep progress rebuilds it."),
        2.. if different => Some(MORE_THAN_ONE_LECTURE_HINT),
        _ => None,
    }
}

pub fn alignment_note(p: &PendingSource) -> Option<&'static str> {
    let none = p.suggested_ranges.is_empty();
    match p.alignment_status.as_str() {
        "ambiguous" => {
            Some("Alignment is uncertain. Set ranges or leave blank for the whole file.")
        }
        "changed" if none => Some("No pages need digesting. Leave blank to mark this file as up to date and drop the notes for any page it no longer has, or set ranges to digest pages anyway."),
        "identical" if none && p.previously_digested => Some("No pages need digesting: its pages match the digested ones. Leave blank to mark this file as up to date, or set ranges to digest pages anyway."),
        _ => None,
    }
}

// --- files whose names clash ---------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClashPick {
    Update,
    KeepBoth,
    Replace,
    Skip,
}

impl ClashPick {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Update => "Update",
            Self::KeepBoth => "Keep both",
            Self::Replace => "Replace",
            Self::Skip => "Skip",
        }
    }

    pub const fn note(self) -> &'static str {
        match self {
            Self::Update => "The stored file is overwritten and the new and changed pages are digested. Progress is kept.",
            Self::KeepBoth => "The file is stored under its own name and digested as a new lecture.",
            Self::Replace => "The lecture is rebuilt from the new file. Its progress, cards and quiz questions are removed.",
            Self::Skip => "This file is not imported.",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClashRow {
    pub label: &'static str,
    /// Each pick offered, with why it is off. Empty for a file that is already in the class.
    pub options: Vec<(ClashPick, Option<&'static str>)>,
    pub pick: ClashPick,
}

impl ClashRow {
    /// Why the row's own pick can't be taken now (a job started since it was chosen).
    pub fn held(&self) -> Option<&'static str> {
        self.options
            .iter()
            .find(|(pick, _)| *pick == self.pick)
            .and_then(|(_, reason)| *reason)
    }
}

fn clash_row(
    check: &ImportCheck,
    class_busy: bool,
    library_busy: bool,
    name_taken: bool,
    picked: Option<ClashPick>,
) -> ClashRow {
    use ClashPick::{KeepBoth, Replace, Skip, Update};
    let label = match (&check.error, &check.status) {
        (Some(_), _) => "Couldn't read this file",
        (_, Some(ImportStatus::Same)) => "Already in this class",
        (_, Some(ImportStatus::ContainsOld)) => "Has the pages already digested",
        (_, Some(ImportStatus::NotDigested)) => "Not digested yet",
        (_, Some(ImportStatus::Different)) => "Looks like a different file",
        _ => "The name is already in this class",
    };
    let taken = name_taken.then_some(NAME_TAKEN_HINT);
    let update = (Update, class_busy.then_some(BUSY_HINT).or(taken));
    let replace_reason = match check.lectures.len() {
        0 => Some("Its lecture's digest file is gone. Update rebuilds it."),
        1 => library_busy.then_some(BUSY_HINT).or(taken),
        _ => Some(MORE_THAN_ONE_LECTURE_HINT),
    };
    // A file that can't be read, or a check this app doesn't know, never overwrites.
    let (options, suggested) = match &check.status {
        _ if check.error.is_some() => (vec![(KeepBoth, None), (Skip, None)], KeepBoth),
        Some(ImportStatus::Same) => (vec![], Skip),
        Some(ImportStatus::NotDigested) => (vec![update, (KeepBoth, None), (Skip, None)], Update),
        Some(status @ (ImportStatus::ContainsOld | ImportStatus::Different)) => (
            vec![
                update,
                (KeepBoth, None),
                (Replace, replace_reason),
                (Skip, None),
            ],
            if *status == ImportStatus::ContainsOld {
                Update
            } else {
                KeepBoth
            },
        ),
        _ => (vec![(KeepBoth, None), (Skip, None)], KeepBoth),
    };
    // The user's pick stays even when it can't be taken now; a suggestion that can't be taken is
    // Skip, never Keep both, which would digest a second copy as a new lecture.
    let pick = match picked.filter(|p| options.iter().any(|(o, _)| o == p)) {
        Some(pick) => pick,
        None if options.contains(&(suggested, None)) => suggested,
        None => Skip,
    };
    ClashRow {
        label,
        options,
        pick,
    }
}

/// The rows of the same-name dialog. One file of a name may overwrite its stored file, so the
/// first to pick Update or Replace holds the name; a file picked from the class's own folder
/// (`in_place`, lower case) holds it from the start.
pub fn clash_rows(
    checks: &[ImportCheck],
    picks: &HashMap<String, ClashPick>,
    in_place: &HashSet<String>,
    class_busy: bool,
    library_busy: bool,
) -> Vec<ClashRow> {
    let mut taken = in_place.clone();
    checks
        .iter()
        .map(|check| {
            let name = check.name.to_lowercase();
            let row = clash_row(
                check,
                class_busy,
                library_busy,
                taken.contains(&name),
                picks.get(&check.path).copied(),
            );
            if matches!(row.pick, ClashPick::Update | ClashPick::Replace) {
                taken.insert(name);
            }
            row
        })
        .collect()
}

/// What `import_sources` is sent: Update on a different file rebuilds the same lecture.
pub fn import_choice(check: &ImportCheck, pick: ClashPick) -> ImportChoice {
    match pick {
        ClashPick::Update if check.status == Some(ImportStatus::Different) => ImportChoice::Rebuild,
        ClashPick::Update => ImportChoice::Update,
        ClashPick::KeepBoth => ImportChoice::KeepBoth,
        ClashPick::Replace => ImportChoice::Replace,
        ClashPick::Skip => ImportChoice::Skip,
    }
}

pub fn pages_note(check: &ImportCheck) -> Option<String> {
    let count = |n: u64| format!("{n} {}", if n == 1 { "page" } else { "pages" });
    let new = count(check.new_pages?);
    Some(match check.old_pages.filter(|n| *n > 0) {
        Some(old) => format!("{} stored · {new} in the new file", count(old)),
        None => format!("{new} in the new file"),
    })
}
