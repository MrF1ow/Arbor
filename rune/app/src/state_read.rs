//! P6 state and actions for the Read screen (RFC I11, D21–D23, D32, B41–B44, B67, B106, U2.16–U2.17).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::process::Command;

use arbor_core::api::chat::ChatFocus;
use arbor_core::api::digests::{
    DigestInfo, ListDigestsArgs, ReadMarkdownArgs, ReadReadingStateArgs, ReadStudyJsonArgs,
    ReadingEntry, StudyFile, WriteReadingStateArgs,
};
use arbor_core::api::library::{LibraryShow, LibraryShowArgs};
use arbor_core::api::study::{AppendCardArgs, DigestStats, StudyProgress, StudyProgressArgs};
use rune::{TextEdit, Tx};

use crate::cache::{QueryKey, QueryValue};
use crate::doc::{self, Document, LinkTarget};
use crate::route::{AskParams, ClassTab, Route};
use crate::state::State;
use crate::today_model::to_course_digest;

/// Reading fraction at or above which a lecture counts as read (U2.17).
pub const READ_FRACTION: f64 = 0.9;
/// Minimum interval between `write_reading_state` calls per digest (U2.17).
pub const READING_SAVE_INTERVAL_SECS: f64 = 2.0;
/// Maximum characters captured in a text selection snapshot (matches `desktop`).
pub const SELECTION_MAX_CHARS: usize = 2_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConceptChip {
    pub id: String,
    pub label: String,
    pub is_figure: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SelectionSnapshot {
    pub text: String,
    pub heading: Option<String>,
    pub page: Option<String>,
    pub digest: String,
    pub top: f32,
    pub left: f32,
    pub needs_rect_read: bool,
}

pub struct MakeCardDialogState {
    pub open: bool,
    pub needs_focus: bool,
    pub front: TextEdit,
    pub back: TextEdit,
    pub digest: String,
    pub heading: Option<String>,
    pub page: Option<String>,
    pub error: Option<String>,
    pub busy: bool,
}

impl Default for MakeCardDialogState {
    fn default() -> Self {
        Self {
            open: false,
            needs_focus: false,
            front: TextEdit::new(""),
            back: TextEdit::new(""),
            digest: String::new(),
            heading: None,
            page: None,
            error: None,
            busy: false,
        }
    }
}

impl MakeCardDialogState {
    pub fn open_from_selection(&mut self, snap: &SelectionSnapshot) {
        self.open = true;
        self.needs_focus = true;
        self.front = TextEdit::new(&snap.text);
        self.back = TextEdit::new(&snap.text);
        self.digest = snap.digest.clone();
        self.heading = snap.heading.clone();
        self.page = snap.page.clone();
        self.error = None;
        self.busy = false;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.needs_focus = false;
        self.front = TextEdit::new("");
        self.back = TextEdit::new("");
        self.digest.clear();
        self.heading = None;
        self.page = None;
        self.error = None;
        self.busy = false;
    }
}

#[derive(Default)]
pub struct ReadState {
    /// Last opened digest path per `(root, course)` (U2.11).
    pub last_opened_digest: HashMap<(String, String), String>,
    /// Cached parsed document keyed by `(relative_path, source_path, raw_markdown)`.
    cached_key: Option<(String, Option<String>, String)>,
    pub cached_doc: Option<Document>,
    /// Digests whose page-marker warning has already been logged once (B44).
    pub marker_warned_for: HashSet<String>,
    /// Digest read error `(relative_path, message)` for missing or non-UTF-8 files (B67).
    pub markdown_error: Option<(String, String)>,
    /// Pending heading slug/text to scroll to once the document is mounted.
    pub pending_scroll_heading: Option<String>,
    /// Digest key `"<root>::<relative_path>"` whose initial scroll position has been restored.
    pub restored_position_for: Option<String>,
    /// Saved reading fraction waiting to be applied once scroll bounds are known.
    pub pending_restore_fraction: Option<f64>,
    /// Furthest saved reading fraction per `"<root>::<digest>"` (forward-only, U2.17).
    pub last_saved_fraction: HashMap<String, f64>,
    /// Last save clock timestamp per `"<root>::<digest>"`.
    pub last_save_time: HashMap<String, f64>,
    /// Throttled reading progress write waiting for the 2s interval.
    pub pending_reading_save: Option<(String, String, f64)>,
    /// Active text selection snapshot and floating toolbar coordinates.
    pub selection: Option<SelectionSnapshot>,
    /// Make card modal state.
    pub make_card: MakeCardDialogState,
}

impl ReadState {
    pub fn parsed_document(
        &mut self,
        relative_path: &str,
        source_path: Option<&str>,
        raw_markdown: &str,
    ) -> (&Document, Option<String>) {
        let needs_parse = match &self.cached_key {
            Some((p, sp, raw)) => {
                p != relative_path || sp.as_deref() != source_path || raw != raw_markdown
            }
            None => true,
        };
        let mut new_warning = None;
        if needs_parse {
            let doc = doc::parse(raw_markdown, source_path);
            if let Some(warning) = doc.marker_warning.clone() {
                if self.marker_warned_for.insert(relative_path.to_string()) {
                    new_warning = Some(warning);
                }
            }
            self.cached_key = Some((
                relative_path.to_string(),
                source_path.map(ToString::to_string),
                raw_markdown.to_string(),
            ));
            self.cached_doc = Some(doc);
        }
        (
            self.cached_doc.as_ref().expect("just populated"),
            new_warning,
        )
    }
}

/// Convert a library-relative digest path (`"<course>/digests/foo.md"`) into the
/// course-relative `"digests/foo.md"` path required by `append_card`.
pub fn course_relative_digest_path(course: &str, digest_path: &str) -> String {
    let trimmed = digest_path.trim().replace('\\', "/");
    let prefix = format!("{}/", course.trim_end_matches('/'));
    if let Some(rest) = trimmed.strip_prefix(&prefix) {
        return rest.to_string();
    }
    if let Some(idx) = trimmed.find("digests/") {
        return trimmed[idx..].to_string();
    }
    trimmed
}

/// Extract the file stem slug from a digest path (e.g. `"Bio/digests/lec-01.md"` -> `"lec-01"`).
pub fn digest_slug_of(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string()
}

/// Normalize a digest parameter (slug, `digests/name.md`, `./digests/name.md`, or full
/// `<course>/digests/name.md`) into `<course>/digests/<name>.md`.
pub fn resolve_digest_path(course: &str, digest_param: &str) -> String {
    let trimmed = digest_param
        .trim()
        .strip_prefix("./")
        .unwrap_or(digest_param.trim());
    let prefix = format!("{course}/");
    if trimmed.starts_with(&prefix) {
        return trimmed.to_string();
    }
    if trimmed.starts_with("digests/") {
        return format!("{course}/{trimmed}");
    }
    if trimmed.ends_with(".md") {
        format!("{course}/digests/{trimmed}")
    } else {
        format!("{course}/digests/{trimmed}.md")
    }
}

/// Extract concept chips for a digest from `concepts.json` (matching `desktop/src/domain/concepts.ts`).
pub fn parse_concepts_for_digest(
    file: &StudyFile,
    digest_relative_path: &str,
    digest_slug: &str,
) -> Vec<ConceptChip> {
    let short_path = format!("digests/{digest_slug}.md");
    let file_name = format!("{digest_slug}.md");
    let matches_source = |s: &str| -> bool {
        s == digest_relative_path
            || s == short_path
            || s == file_name
            || s == digest_slug
            || s.ends_with(&format!("/{file_name}"))
    };

    let mut chips = Vec::new();
    if let Some(nodes) = file.extra.get("nodes").and_then(|v| v.as_array()) {
        for node in nodes {
            let Some(id) = node.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let label = node
                .get("label")
                .or_else(|| node.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or(id);
            let is_figure = node
                .get("kind")
                .or_else(|| node.get("type"))
                .and_then(|v| v.as_str())
                .is_some_and(|k| k.eq_ignore_ascii_case("figure"));
            let hit = node
                .get("sources")
                .and_then(|v| v.as_array())
                .is_some_and(|sources| {
                    sources.iter().any(|src| {
                        let s = src
                            .as_str()
                            .or_else(|| src.get("digest").and_then(|d| d.as_str()))
                            .or_else(|| src.get("path").and_then(|d| d.as_str()))
                            .unwrap_or("");
                        matches_source(s)
                    })
                });
            if hit {
                chips.push(ConceptChip {
                    id: id.to_string(),
                    label: label.to_string(),
                    is_figure,
                });
            }
        }
    }
    if chips.is_empty() {
        if let Some(concepts) = &file.concepts {
            for item in concepts {
                let id = item.id.as_deref().unwrap_or("");
                if id.is_empty() {
                    continue;
                }
                let label = item
                    .extra
                    .get("label")
                    .or_else(|| item.extra.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(id);
                let is_figure = item
                    .extra
                    .get("kind")
                    .or_else(|| item.extra.get("type"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|k| k.eq_ignore_ascii_case("figure"));
                let hit = item
                    .extra
                    .get("sources")
                    .and_then(|v| v.as_array())
                    .is_some_and(|sources| {
                        sources.iter().any(|src| {
                            let s = src
                                .as_str()
                                .or_else(|| src.get("digest").and_then(|d| d.as_str()))
                                .or_else(|| src.get("path").and_then(|d| d.as_str()))
                                .unwrap_or("");
                            matches_source(s)
                        })
                    });
                if hit {
                    chips.push(ConceptChip {
                        id: id.to_string(),
                        label: label.to_string(),
                        is_figure,
                    });
                }
            }
        }
    }
    chips
}

/// Format `"Digest · 12 cards · 80% on quiz"` or `"Digest · 12 cards · never quizzed"` (U2.17).
pub fn format_digest_stats_line(
    stats: Option<&DigestStats>,
    digest_relative_path: &str,
    digest_slug: &str,
) -> String {
    let Some(stats) = stats else {
        return "Digest".to_string();
    };
    let short_path = format!("digests/{digest_slug}.md");
    let row = stats
        .digests
        .get(digest_relative_path)
        .or_else(|| stats.digests.get(&short_path))
        .or_else(|| stats.digests.get(digest_slug));
    let Some(row) = row else {
        return "Digest".to_string();
    };
    let mut parts = vec!["Digest".to_string()];
    if row.cards == 1 {
        parts.push("1 card".to_string());
    } else {
        parts.push(format!("{} cards", row.cards));
    }
    let quiz_total = row.quiz_correct + row.quiz_wrong;
    if quiz_total > 0 {
        let pct = ((row.quiz_correct as f64 / quiz_total as f64) * 100.0).round() as u64;
        parts.push(format!("{pct}% on quiz"));
    } else {
        parts.push("never quizzed".to_string());
    }
    parts.join(" \u{00B7} ")
}

/// Open an external `http://` or `https://` URL using `/usr/bin/open` as argv (RFC D32).
pub fn open_external_url(url: &str) -> Result<(), String> {
    let status = Command::new("/usr/bin/open")
        .arg(url)
        .status()
        .map_err(|e| format!("failed to launch /usr/bin/open: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("/usr/bin/open exited with {status}"))
    }
}

fn reading_key(root: &str, digest_path: &str) -> String {
    format!("{root}::{digest_path}")
}

impl State {
    /// Ensure all Read screen queries are loaded for `(root, course)` and resolve the active digest.
    pub fn ensure_read_data(
        &mut self,
        root: &str,
        course: &str,
        requested_digest: Option<&str>,
        requested_heading: Option<&str>,
    ) -> Option<String> {
        let Some(backend) = self.backend.clone() else {
            return requested_digest.map(|d| resolve_digest_path(course, d));
        };

        // 1. Digests list for the course.
        let digests_key = QueryKey::Digests {
            root: root.to_string(),
            course: course.to_string(),
        };
        if let Some(gen) = self.cache.ensure(&digests_key) {
            let res = backend
                .list_digests(ListDigestsArgs {
                    root: root.to_string(),
                    course: course.to_string(),
                })
                .map(QueryValue::Digests);
            self.cache.land(&digests_key, gen, res);
        }

        // 2. Reading state for the library.
        let reading_state_key = QueryKey::ReadingState {
            root: root.to_string(),
        };
        if let Some(gen) = self.cache.ensure(&reading_state_key) {
            let res = backend
                .read_reading_state(ReadReadingStateArgs {
                    root: root.to_string(),
                })
                .map(QueryValue::ReadingState);
            self.cache.land(&reading_state_key, gen, res);
        }

        // 3. Library role (to disable Make card for viewers).
        let show_key = QueryKey::Library {
            root: root.to_string(),
        };
        if let Some(gen) = self.cache.ensure(&show_key) {
            let res = backend
                .library_show(LibraryShowArgs {
                    root: root.to_string(),
                })
                .map(QueryValue::Library);
            self.cache.land(&show_key, gen, res);
        }

        // 4. Concepts JSON for concept chips (U2.17).
        let concepts_key = QueryKey::StudyJson {
            root: root.to_string(),
            course: course.to_string(),
            file: "concepts.json".to_string(),
        };
        if let Some(gen) = self.cache.ensure(&concepts_key) {
            let res = backend
                .read_study_json(ReadStudyJsonArgs {
                    root: root.to_string(),
                    course: course.to_string(),
                    file: "concepts.json".to_string(),
                })
                .map(QueryValue::StudyJson);
            self.cache.land(&concepts_key, gen, res);
        }

        // 5. Digest stats line (U2.17).
        let stats_key = QueryKey::StudyProgress {
            root: root.to_string(),
            course: course.to_string(),
            action: "digest-stats".to_string(),
            digest: None,
            heading: None,
        };
        if let Some(gen) = self.cache.ensure(&stats_key) {
            let res = backend
                .study_progress(StudyProgressArgs {
                    root: root.to_string(),
                    course: course.to_string(),
                    action: "digest-stats".to_string(),
                    id: None,
                    result: None,
                    digest: None,
                    heading: None,
                    write_id: None,
                })
                .map(QueryValue::StudyProgress);
            self.cache.land(&stats_key, gen, res);
        }

        // Resolve active digest relative path.
        let digests = self.cached_digests(root, course);
        let active_path = if let Some(req) = requested_digest {
            let resolved = resolve_digest_path(course, req);
            digests
                .iter()
                .find(|d| {
                    let slug = digest_slug_of(&d.path);
                    d.path == resolved
                        || d.path == req
                        || slug == req
                        || format!("digests/{slug}.md") == req
                })
                .map(|d| d.path.clone())
                .unwrap_or(resolved)
        } else if let Some(last) = self
            .read
            .last_opened_digest
            .get(&(root.to_string(), course.to_string()))
            .filter(|last| digests.iter().any(|d| &d.path == *last))
        {
            last.clone()
        } else {
            digests.first()?.path.clone()
        };

        self.read
            .last_opened_digest
            .insert((root.to_string(), course.to_string()), active_path.clone());

        // 6. Load markdown for the active digest.
        let md_key = QueryKey::Markdown {
            root: root.to_string(),
            relative_path: active_path.clone(),
        };
        if let Some(gen) = self.cache.ensure(&md_key) {
            let res = backend.read_markdown(ReadMarkdownArgs {
                root: root.to_string(),
                relative_path: active_path.clone(),
            });
            match res {
                Ok(md) => {
                    if self
                        .read
                        .markdown_error
                        .as_ref()
                        .is_some_and(|(p, _)| p == &active_path)
                    {
                        self.read.markdown_error = None;
                    }
                    self.cache.land(&md_key, gen, Ok(QueryValue::Markdown(md)));
                }
                Err(err) => {
                    self.read.markdown_error = Some((active_path.clone(), err.message.clone()));
                    self.cache.land(&md_key, gen, Err(err));
                }
            }
        } else if let Some(Err(err)) = self.cache.get(&md_key) {
            self.read.markdown_error = Some((active_path.clone(), err.message.clone()));
        }

        // Parse and cache Document if markdown is present.
        let source_path = digests
            .iter()
            .find(|d| d.path == active_path)
            .and_then(|d| d.source_path.clone());
        if let Some(Ok(QueryValue::Markdown(raw))) = self.cache.get(&md_key) {
            let raw_owned = raw.clone();
            let (_, warning) =
                self.read
                    .parsed_document(&active_path, source_path.as_deref(), &raw_owned);
            if let Some(w) = warning {
                self.push_log(format!("warn: {active_path}: {w}"));
            }
        }

        // Set up initial heading jump or reading-position restore once per digest open.
        let rk = reading_key(root, &active_path);
        if self.read.restored_position_for.as_deref() != Some(rk.as_str()) {
            self.read.restored_position_for = Some(rk);
            self.read.selection = None;
            if let Some(heading) = requested_heading.filter(|h| !h.trim().is_empty()) {
                self.read.pending_scroll_heading = Some(heading.to_string());
                self.read.pending_restore_fraction = None;
            } else {
                self.read.pending_scroll_heading = None;
                let saved = self.saved_reading_fraction(root, &active_path);
                if saved > 0.0 && saved < READ_FRACTION {
                    self.read.pending_restore_fraction = Some(saved);
                } else {
                    self.read.pending_restore_fraction = None;
                }
            }
        }

        Some(active_path)
    }

    pub fn cached_digests(&self, root: &str, course: &str) -> Vec<DigestInfo> {
        match self.cache.get(&QueryKey::Digests {
            root: root.to_string(),
            course: course.to_string(),
        }) {
            Some(Ok(QueryValue::Digests(d))) => d.clone(),
            _ => Vec::new(),
        }
    }

    pub fn cached_reading_state(&self, root: &str) -> Option<&BTreeMap<String, ReadingEntry>> {
        match self.cache.get(&QueryKey::ReadingState {
            root: root.to_string(),
        }) {
            Some(Ok(QueryValue::ReadingState(map))) => Some(map),
            _ => None,
        }
    }

    /// Drops the progress held in memory for a replaced lecture: its saved progress was reset, and
    /// progress only moves forward.
    pub fn forget_reading_marks(&mut self, root: &str, digest_path: &str) {
        let key = reading_key(root, digest_path);
        self.read.last_saved_fraction.remove(&key);
        self.read.last_save_time.remove(&key);
        self.read
            .pending_reading_save
            .take_if(|(r, d, _)| r == root && d == digest_path);
    }

    pub fn saved_reading_fraction(&self, root: &str, digest_path: &str) -> f64 {
        let rk = reading_key(root, digest_path);
        let mem = self
            .read
            .last_saved_fraction
            .get(&rk)
            .copied()
            .unwrap_or(0.0);
        let cached = self
            .cached_reading_state(root)
            .and_then(|m| m.get(digest_path))
            .map(|e| e.fraction)
            .unwrap_or(0.0);
        mem.max(cached)
    }

    pub fn read_is_viewer(&self, root: &str) -> bool {
        matches!(
            self.cache.get(&QueryKey::Library {
                root: root.to_string(),
            }),
            Some(Ok(QueryValue::Library(LibraryShow::Present(info)))) if info.role.eq_ignore_ascii_case("viewer")
        )
    }

    pub fn cached_concepts_for_digest(
        &self,
        root: &str,
        course: &str,
        digest_relative_path: &str,
        digest_slug: &str,
    ) -> Vec<ConceptChip> {
        match self.cache.get(&QueryKey::StudyJson {
            root: root.to_string(),
            course: course.to_string(),
            file: "concepts.json".to_string(),
        }) {
            Some(Ok(QueryValue::StudyJson(sf))) => {
                parse_concepts_for_digest(sf, digest_relative_path, digest_slug)
            }
            _ => Vec::new(),
        }
    }

    pub fn cached_digest_stats_line(
        &self,
        root: &str,
        course: &str,
        digest_relative_path: &str,
        digest_slug: &str,
    ) -> String {
        let stats = match self.cache.get(&QueryKey::StudyProgress {
            root: root.to_string(),
            course: course.to_string(),
            action: "digest-stats".to_string(),
            digest: None,
            heading: None,
        }) {
            Some(Ok(QueryValue::StudyProgress(StudyProgress::DigestStats(ds)))) => Some(ds),
            _ => None,
        };
        format_digest_stats_line(stats, digest_relative_path, digest_slug)
    }

    /// Record a scroll position update from the Read viewport and throttle forward-only
    /// `write_reading_state` writes to at most once every 2 seconds per digest (U2.17).
    pub fn read_on_scroll(
        &mut self,
        root: &str,
        digest_path: &str,
        offset_y: f32,
        max_y: f32,
        viewport_h: f32,
    ) {
        if max_y <= 0.0 || offset_y <= 0.5 {
            return;
        }
        let scroll_height = max_y + viewport_h;
        if scroll_height <= 0.0 {
            return;
        }
        let fraction = f64::from(((offset_y + viewport_h) / scroll_height).clamp(0.0, 1.0));
        let pending_furthest = self
            .read
            .pending_reading_save
            .as_ref()
            .filter(|(r, d, _)| r == root && d == digest_path)
            .map(|(_, _, f)| *f)
            .unwrap_or(0.0);
        let furthest = self
            .saved_reading_fraction(root, digest_path)
            .max(pending_furthest);
        if fraction <= furthest + 1e-4 {
            return;
        }
        let rk = reading_key(root, digest_path);
        let last_time = self.read.last_save_time.get(&rk).copied();
        let can_write_now = last_time
            .map(|t| self.clock - t >= READING_SAVE_INTERVAL_SECS)
            .unwrap_or(true);
        if can_write_now {
            self.write_reading_fraction_now(root, digest_path, fraction);
        } else {
            self.read.pending_reading_save =
                Some((root.to_string(), digest_path.to_string(), fraction));
        }
    }

    /// Return the clock timestamp when a queued reading-progress save is due to flush.
    pub fn pending_reading_save_due(&self) -> Option<f64> {
        let (root, digest_path, _) = self.read.pending_reading_save.as_ref()?;
        let rk = reading_key(root, digest_path);
        let last_time = self.read.last_save_time.get(&rk).copied().unwrap_or(0.0);
        Some(last_time + READING_SAVE_INTERVAL_SECS)
    }

    /// Flush any throttled reading-progress save when its 2s interval elapses (or immediately if `force`).
    pub fn flush_pending_reading_save(&mut self, force: bool) -> bool {
        let Some((root, digest_path, fraction)) = self.read.pending_reading_save.clone() else {
            return false;
        };
        let rk = reading_key(&root, &digest_path);
        let last_time = self.read.last_save_time.get(&rk).copied().unwrap_or(0.0);
        if !force && self.clock - last_time < READING_SAVE_INTERVAL_SECS {
            return false;
        }
        self.read.pending_reading_save = None;
        self.write_reading_fraction_now(&root, &digest_path, fraction);
        true
    }

    fn write_reading_fraction_now(&mut self, root: &str, digest_path: &str, fraction: f64) {
        let furthest = self.saved_reading_fraction(root, digest_path);
        if fraction <= furthest + 1e-4 {
            return;
        }
        let rk = reading_key(root, digest_path);
        self.read.last_saved_fraction.insert(rk.clone(), fraction);
        self.read.last_save_time.insert(rk, self.clock);

        if let Some(backend) = self.backend.clone() {
            let _ = backend.write_reading_state(WriteReadingStateArgs {
                root: root.to_string(),
                digest: digest_path.to_string(),
                fraction,
            });
        }
        // Keep the cached ReadingState entry in sync so Continue reading / restore see it immediately.
        let key = QueryKey::ReadingState {
            root: root.to_string(),
        };
        let mut map = self.cached_reading_state(root).cloned().unwrap_or_default();
        let entry = map.entry(digest_path.to_string()).or_insert(ReadingEntry {
            fraction: 0.0,
            last_opened: String::new(),
            read: false,
        });
        if fraction > entry.fraction {
            entry.fraction = fraction;
        }
        if entry.fraction >= READ_FRACTION {
            entry.read = true;
        }
        self.cache.invalidate(&key);
        if let Some(gen) = self.cache.ensure(&key) {
            self.cache
                .land(&key, gen, Ok(QueryValue::ReadingState(map)));
        }
    }

    /// Handle a clicked markdown link inside Read (RFC I11, D32, B43, U2.17).
    pub fn read_handle_link(&mut self, root: &str, course: &str, href: &str, tx: &mut Tx) {
        match doc::classify_link(href) {
            LinkTarget::Digest(path) => {
                let target = resolve_digest_path(course, &path.to_string_lossy());
                self.navigate(Route::Class {
                    root: root.to_string(),
                    course: course.to_string(),
                    tab: ClassTab::Read {
                        digest: Some(target),
                        heading: None,
                        search: None,
                    },
                    tick: Vec::new(),
                });
            }
            LinkTarget::Anchor(anchor) => {
                if let Some(key) = self
                    .read
                    .cached_doc
                    .as_ref()
                    .and_then(|d| d.heading_key(&anchor))
                {
                    tx.scroll_center(key);
                }
            }
            LinkTarget::External(url) => {
                if let Err(err) = open_external_url(&url) {
                    self.push_log(format!("warn: could not open {url}: {err}"));
                }
            }
            LinkTarget::Blocked => {}
        }
    }

    /// Update the selection snapshot when Rune reports a text selection change (D21, D23, U2.17).
    pub fn read_on_selection_change(&mut self, digest_path: &str, text: &str, dragging: bool) {
        if dragging {
            self.read.selection = None;
            return;
        }
        let collapsed = doc::collapse_selection_text(text, SELECTION_MAX_CHARS);
        if collapsed.is_empty() {
            self.read.selection = None;
            return;
        }
        let heading = self
            .read
            .cached_doc
            .as_ref()
            .and_then(|d| d.heading_for_text(&collapsed));
        let page = self
            .read
            .cached_doc
            .as_ref()
            .and_then(|d| d.page_for_text(&collapsed));
        self.read.selection = Some(SelectionSnapshot {
            text: collapsed,
            heading,
            page,
            digest: digest_path.to_string(),
            top: 8.0,
            left: 8.0,
            needs_rect_read: true,
        });
    }

    pub fn read_open_make_card(&mut self, root: &str) {
        if self.read_is_viewer(root) {
            return;
        }
        if let Some(snap) = self.read.selection.clone() {
            self.read.make_card.open_from_selection(&snap);
            self.read.selection = None;
        }
    }

    pub fn read_close_make_card(&mut self) {
        self.read.make_card.close();
    }

    pub fn read_save_make_card(&mut self, root: &str, course: &str) {
        let front = self.read.make_card.front.text.trim().to_string();
        let back = self.read.make_card.back.text.trim().to_string();
        if front.is_empty() || back.is_empty() {
            self.read.make_card.error = Some("Front and back are required.".to_string());
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.read.make_card.error = Some("Backend unavailable.".to_string());
            return;
        };
        self.read.make_card.busy = true;
        self.read.make_card.error = None;
        let args = AppendCardArgs {
            root: root.to_string(),
            course: course.to_string(),
            front,
            back,
            digest: course_relative_digest_path(course, &self.read.make_card.digest),
            heading: self.read.make_card.heading.clone(),
            page: self.read.make_card.page.clone(),
        };
        match backend.append_card(args) {
            Ok(card) => {
                self.read.make_card.close();
                let root_s = root.to_string();
                let course_s = course.to_string();
                self.cache.invalidate_matching(|key| match key {
                    QueryKey::StudyJson {
                        root: r, course: c, ..
                    }
                    | QueryKey::StudyProgress {
                        root: r, course: c, ..
                    } => r == &root_s && c == &course_s,
                    QueryKey::StudyToday { root: r } => r == &root_s,
                    _ => false,
                });
                self.navigate(Route::Class {
                    root: root.to_string(),
                    course: course.to_string(),
                    tab: ClassTab::Cards {
                        card: Some(card.id),
                        new_deck: false,
                    },
                    tick: Vec::new(),
                });
            }
            Err(err) => {
                self.read.make_card.busy = false;
                self.read.make_card.error = Some(err.message);
            }
        }
    }

    pub fn read_ask_about_selection(&mut self, root: &str, course: &str) {
        let Some(snap) = self.read.selection.take() else {
            return;
        };
        let focus = ChatFocus {
            digest: to_course_digest(course, &snap.digest),
            heading: snap.heading,
            text: snap.text,
        };
        self.open_class_tab(
            root,
            course,
            ClassTab::Ask(AskParams {
                focus: Some(focus),
                ..AskParams::default()
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arbor_core::api::digests::{DigestInfo, ReadingEntry, StudyFile};
    use arbor_core::api::library::{LibraryInfo, LibraryShow};
    use arbor_core::api::study::{CardSource, DigestRow, DigestStats, Flashcard, StudyProgress};
    use arbor_core::ApiError;
    use rune::TextEdit;

    use super::*;
    use crate::backend::{CoreBackend, FakeBackend};
    use crate::core_support::Setup;
    use crate::keymap::ShellShortcut;
    use crate::runtime::{AppEventSink, UiMainThread};
    use crate::theme::Theme;
    use crate::ui::read::decorate_page_sentinels;
    use crate::ui_state::{UiState, UiStateStore};

    fn state_with_fake(fake: Arc<FakeBackend>) -> State {
        State::with_backend(
            fake,
            None,
            AppEventSink::new(),
            UiMainThread::new(),
            UiStateStore::memory(UiState::default()),
        )
    }

    #[test]
    fn u2_16_read_empty_digests_state() {
        let fake = Arc::new(FakeBackend::new());
        fake.given(|a| {
            a.list_digests.returns(Ok(Vec::new()));
            a.read_reading_state.returns(Ok(BTreeMap::new()));
            a.library_show.returns(Ok(LibraryShow::Absent));
        });
        let mut state = state_with_fake(fake);
        let active = state.ensure_read_data("/lib", "Bio 101", None, None);
        assert!(active.is_none());
        assert!(state.cached_digests("/lib", "Bio 101").is_empty());
    }

    #[test]
    fn u2_17_read_loads_digest_chips_concepts_stats_and_links() {
        let fake = Arc::new(FakeBackend::new());
        let root = "/lib";
        let course = "Bio 101";
        let path1 = "Bio 101/digests/lec-01.md".to_string();
        let path2 = "Bio 101/digests/lec-02.md".to_string();
        let md1 = "# Lecture 1\n\n<!-- arbor-pages:1-2 -->\n## Glycolysis\n\nSee [next](digests/lec-02.md) and [bad](javascript:alert(1)).\n<!-- /arbor-pages:1-2 -->\n".to_string();

        let mut extra = serde_json::Map::new();
        extra.insert(
            "nodes".into(),
            serde_json::json!([
                {"id": "glyc", "label": "Glycolysis", "kind": "concept", "sources": ["digests/lec-01.md"]},
                {"id": "fig1", "label": "Pathway Diagram", "kind": "figure", "sources": ["Bio 101/digests/lec-01.md"]},
                {"id": "other", "label": "Unrelated", "kind": "concept", "sources": ["digests/other.md"]}
            ]),
        );
        let concepts = StudyFile {
            schema_version: Some(1),
            course: Some(course.into()),
            cards: None,
            questions: None,
            concepts: None,
            extra,
        };
        let mut rows = BTreeMap::new();
        rows.insert(
            "digests/lec-01.md".into(),
            DigestRow {
                cards: 12,
                due: 2,
                mastered: 6,
                mastery: Some(0.5),
                quiz_correct: 4,
                quiz_wrong: 1,
                card_correct: 8,
                card_wrong: 2,
            },
        );
        let stats = DigestStats { digests: rows };

        let d1 = DigestInfo {
            title: "Lecture 1".into(),
            date: "2026-10-01".into(),
            path: path1.clone(),
            unit: None,
            source_path: Some("slides.pptx".into()),
        };
        let d2 = DigestInfo {
            title: "Lecture 2".into(),
            date: "2026-10-02".into(),
            path: path2.clone(),
            unit: None,
            source_path: Some("lec2.pdf".into()),
        };

        let p1 = path1.clone();
        fake.given(move |a| {
            a.list_digests.returns(Ok(vec![d1.clone(), d2.clone()]));
            a.read_markdown.answers(move |args| {
                if args.relative_path == p1 {
                    Ok(md1.clone())
                } else {
                    Err(ApiError::io("not valid UTF-8"))
                }
            });
            a.read_study_json.returns(Ok(concepts.clone()));
            a.study_progress
                .returns(Ok(StudyProgress::DigestStats(stats.clone())));
            a.read_reading_state.returns(Ok(BTreeMap::new()));
            a.library_show.returns(Ok(LibraryShow::Absent));
        });

        let mut state = state_with_fake(fake);
        state.navigate(Route::Class {
            root: root.into(),
            course: course.into(),
            tab: ClassTab::Read {
                digest: Some(path1.clone()),
                heading: None,
                search: None,
            },
            tick: Vec::new(),
        });

        // Document parsed with slide chips and sanitized blocked links.
        let doc = state.read.cached_doc.as_ref().expect("doc cached");
        assert_eq!(doc.title.as_deref(), Some("Lecture 1"));
        assert_eq!(doc.segments.len(), 1);
        assert_eq!(doc.segments[0].label, "slides 1\u{2013}2");
        assert!(!doc.source.contains("javascript:"));

        // Concept chips filtered to this digest, preserving figure flag.
        let chips = state.cached_concepts_for_digest(root, course, &path1, "lec-01");
        assert_eq!(chips.len(), 2);
        assert_eq!(chips[0].id, "glyc");
        assert!(!chips[0].is_figure);
        assert_eq!(chips[1].id, "fig1");
        assert!(chips[1].is_figure);

        // Digest stats line formatted accurately.
        assert_eq!(
            state.cached_digest_stats_line(root, course, &path1, "lec-01"),
            "Digest \u{00B7} 12 cards \u{00B7} 80% on quiz"
        );

        // Missing or non-UTF-8 digest records B67 error in place of text.
        state.navigate(Route::Class {
            root: root.into(),
            course: course.into(),
            tab: ClassTab::Read {
                digest: Some(path2.clone()),
                heading: None,
                search: None,
            },
            tick: Vec::new(),
        });
        assert_eq!(
            state
                .read
                .markdown_error
                .as_ref()
                .map(|(p, m)| (p.as_str(), m.as_str())),
            Some((path2.as_str(), "not valid UTF-8"))
        );
    }

    #[test]
    fn u2_17_read_progress_restores_and_writes_forward_only_throttled() {
        let fake = Arc::new(FakeBackend::new());
        let root = "/lib";
        let course = "Bio 101";
        let path = "Bio 101/digests/lec-01.md".to_string();
        let mut reading = BTreeMap::new();
        reading.insert(
            path.clone(),
            ReadingEntry {
                fraction: 0.35,
                last_opened: "2026-10-01T10:00:00Z".into(),
                read: false,
            },
        );
        let d = DigestInfo {
            title: "Lec 1".into(),
            date: "2026-10-01".into(),
            path: path.clone(),
            unit: None,
            source_path: None,
        };
        fake.given(move |a| {
            a.list_digests.returns(Ok(vec![d.clone()]));
            a.read_markdown
                .returns(Ok("# Lec 1\n\n## Intro\nBody.".into()));
            a.read_reading_state.returns(Ok(reading.clone()));
            a.library_show.returns(Ok(LibraryShow::Absent));
            a.write_reading_state.returns(Ok(()));
        });

        let mut state = state_with_fake(Arc::clone(&fake));
        // Opening unfinished digest with no heading schedules restore at 0.35.
        state.ensure_read_data(root, course, Some(&path), None);
        assert_eq!(state.read.pending_restore_fraction, Some(0.35));

        // Short digest fitting the viewport (max_y == 0) at offset 0 must NOT mark 100% read.
        state.clock = 10.0;
        state.read_on_scroll(root, &path, 0.0, 0.0, 600.0);
        assert_eq!(fake.calls_to("write_reading_state").len(), 0);

        // Backward scroll (0.20 < 0.35) does NOT write.
        state.read_on_scroll(root, &path, 0.0, 800.0, 200.0);
        assert_eq!(fake.calls_to("write_reading_state").len(), 0);

        // Forward scroll (0.50 > 0.35) writes immediately on first write.
        state.read_on_scroll(root, &path, 300.0, 800.0, 200.0);
        assert_eq!(fake.calls_to("write_reading_state").len(), 1);

        // Another forward scroll 0.5s later (0.70) is throttled until 2.0s passes.
        state.clock = 10.5;
        state.read_on_scroll(root, &path, 500.0, 800.0, 200.0);
        assert_eq!(fake.calls_to("write_reading_state").len(), 1);
        let pending_f = state
            .read
            .pending_reading_save
            .as_ref()
            .map(|(_, _, f)| *f)
            .expect("pending save queued");
        assert!((pending_f - 0.7).abs() < 1e-5);

        // Backscrolling to 0.60 during the throttle window must NOT replace the 0.70 pending save.
        state.clock = 10.8;
        state.read_on_scroll(root, &path, 400.0, 800.0, 200.0);
        let after_backscroll = state
            .read
            .pending_reading_save
            .as_ref()
            .map(|(_, _, f)| *f)
            .expect("pending save retained");
        assert!((after_backscroll - 0.7).abs() < 1e-5);

        // At 12.1s, flush writes the throttled update.
        state.clock = 12.1;
        assert!(state.flush_pending_reading_save(false));
        assert_eq!(fake.calls_to("write_reading_state").len(), 2);

        // Opening with a heading jump suppresses reading-position restore.
        state.read.restored_position_for = None;
        state.ensure_read_data(root, course, Some(&path), Some("Intro"));
        assert!(state.read.pending_restore_fraction.is_none());
        assert_eq!(state.read.pending_scroll_heading.as_deref(), Some("Intro"));
    }

    #[test]
    fn u2_17_read_selection_toolbar_make_card_and_ask_about_this() {
        let fake = Arc::new(FakeBackend::new());
        let root = "/lib";
        let course = "Bio 101";
        let path = "Bio 101/digests/lec-01.md".to_string();
        let d = DigestInfo {
            title: "Lec 1".into(),
            date: "2026-10-01".into(),
            path: path.clone(),
            unit: None,
            source_path: Some("lec.pdf".into()),
        };
        let viewer_info = LibraryInfo {
            name: "Shared".into(),
            created_by: "owner".into(),
            members: Vec::new(),
            provider: None,
            role: "viewer".into(),
        };
        let created_card = Flashcard {
            id: "card-99".into(),
            front: "What does glycolysis produce?".into(),
            back: "Two molecules of pyruvate.".into(),
            source: CardSource {
                digest: path.clone(),
                heading: Some("Glycolysis".into()),
                page: Some("1-2".into()),
            },
            tags: Vec::new(),
        };
        fake.given(move |a| {
            a.list_digests.returns(Ok(vec![d.clone()]));
            a.read_markdown.returns(Ok(
                "# Lec 1\n\n<!-- arbor-pages:1-2 -->\n## Glycolysis\n\nTwo molecules of pyruvate.\n<!-- /arbor-pages:1-2 -->\n"
                    .into(),
            ));
            a.read_reading_state.returns(Ok(BTreeMap::new()));
            a.library_show
                .returns(Ok(LibraryShow::Present(viewer_info.clone())));
            a.append_card.returns(Ok(created_card.clone()));
        });

        let mut state = state_with_fake(Arc::clone(&fake));
        state.ensure_read_data(root, course, Some(&path), None);

        // Selection captures collapsed text, heading, and page.
        state.read_on_selection_change(&path, "  Two molecules\n  of pyruvate.  ", false);
        let snap = state.read.selection.as_ref().expect("selection captured");
        assert_eq!(snap.text, "Two molecules of pyruvate.");
        assert_eq!(snap.heading.as_deref(), Some("Glycolysis"));
        assert_eq!(snap.page.as_deref(), Some("1-2"));

        // Viewer cannot open Make card dialog.
        assert!(state.read_is_viewer(root));
        state.read_open_make_card(root);
        assert!(!state.read.make_card.open);

        // Ask about this navigates to Ask with focus passage.
        state.read_ask_about_selection(root, course);
        assert_eq!(
            state.route,
            Route::Class {
                root: root.into(),
                course: course.into(),
                tab: ClassTab::Ask(AskParams {
                    focus: Some(ChatFocus {
                        digest: path.clone(),
                        heading: Some("Glycolysis".into()),
                        text: "Two molecules of pyruvate.".into(),
                    }),
                    ..AskParams::default()
                }),
                tick: Vec::new(),
            }
        );

        // Switch library role to owner; Make card opens, validates blank fields, saves, and opens Cards.
        let lib_key = QueryKey::Library { root: root.into() };
        state.cache.invalidate(&lib_key);
        if let Some(gen) = state.cache.ensure(&lib_key) {
            state
                .cache
                .land(&lib_key, gen, Ok(QueryValue::Library(LibraryShow::Absent)));
        }
        state.read_on_selection_change(&path, "Two molecules of pyruvate.", false);
        state.read_open_make_card(root);
        assert!(state.read.make_card.open);
        assert!(state.modal_open());

        // Blank front validation.
        state.read.make_card.front = TextEdit::new("   ");
        state.read_save_make_card(root, course);
        assert_eq!(
            state.read.make_card.error.as_deref(),
            Some("Front and back are required.")
        );
        assert_eq!(fake.calls_to("append_card").len(), 0);

        // Valid save calls append_card with course-relative `digests/<file>.md` and navigates to Cards.
        state.read.make_card.front = TextEdit::new("What does glycolysis produce?");
        state.read_save_make_card(root, course);
        assert!(!state.read.make_card.open);
        let calls = fake.calls_to("append_card");
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].args.contains("\"digests/lec-01.md\"")
                && !calls[0].args.contains("Bio 101/digests/lec-01.md"),
            "append_card must receive course-relative digest path, got: {}",
            calls[0].args
        );
        assert_eq!(
            state.route,
            Route::Class {
                root: root.into(),
                course: course.into(),
                tab: ClassTab::Cards {
                    card: Some("card-99".into()),
                    new_deck: false,
                },
                tick: Vec::new(),
            }
        );

        // Esc closes Make card dialog.
        state.read_on_selection_change(&path, "Two molecules of pyruvate.", false);
        state.read_open_make_card(root);
        assert!(state.apply_shortcut(ShellShortcut::Escape));
        assert!(!state.read.make_card.open);
    }

    #[test]
    fn u2_17_read_long_250_block_document_selection_and_block_keys() {
        let mut md = String::from("# Long Digest\n\n");
        // 3 page segments across ~250 markdown blocks (headings + paragraphs).
        for seg in 0..3 {
            let start_p = seg * 10 + 1;
            let end_p = start_p + 9;
            md.push_str(&format!("<!-- arbor-pages:{start_p}-{end_p} -->\n"));
            for b in 0..42 {
                let idx = seg * 42 + b;
                md.push_str(&format!(
                    "## Heading {idx}\n\nParagraph {idx} body content for windowed reading.\n\n"
                ));
            }
            md.push_str(&format!("<!-- /arbor-pages:{start_p}-{end_p} -->\n\n"));
        }
        let doc = doc::parse(&md, Some("textbook.pdf"));
        assert_eq!(doc.segments.len(), 3);
        assert_eq!(doc.headings.len(), 126);
        let keys = doc.block_keys();
        assert_eq!(keys.len(), 126);
        for (offset, key) in &keys {
            assert!(
                doc.source[*offset..].starts_with("## Heading "),
                "block_key {key} offset {offset} must point at heading start"
            );
        }

        // Verify sentinel decoration replaces each sentinel with non-copied inline chip.
        let theme = Theme::light();
        for seg in &doc.segments {
            let sentinel = format!("{}{}{}", doc::SENTINEL_OPEN, seg.range, doc::SENTINEL_CLOSE);
            let dec = decorate_page_sentinels(&sentinel, Some("textbook.pdf"), &theme);
            assert!(!dec.is_empty());
        }
    }

    #[test]
    fn core_backend_read_markdown_and_reading_state_on_scratch_library() {
        let run = Setup::new().start();
        let scratch_dir = run.scratch.dir.path().join("read-scratch-lib");
        let course_dir = scratch_dir.join("Bio 101").join("digests");
        std::fs::create_dir_all(&course_dir).unwrap();
        let digest_file = course_dir.join("lec-01.md");
        std::fs::write(
            &digest_file,
            "# Cell Cycle\n\n<!-- arbor-pages:1-3 -->\n## Mitosis\n\nChromosomes separate.\n<!-- /arbor-pages:1-3 -->\n",
        )
        .unwrap();
        let scratch = scratch_dir.display().to_string();
        let backend = Arc::new(CoreBackend::new(Arc::clone(&run.core)));

        let mut state = State::with_backend(
            backend,
            Some(Arc::clone(&run.core)),
            AppEventSink::new(),
            UiMainThread::new(),
            UiStateStore::memory(UiState::default()),
        );
        let rel = "Bio 101/digests/lec-01.md";
        state.ensure_read_data(&scratch, "Bio 101", Some(rel), None);

        let doc = state.read.cached_doc.as_ref().expect("real digest loaded");
        assert_eq!(doc.title.as_deref(), Some("Cell Cycle"));
        assert_eq!(doc.segments.len(), 1);
        assert_eq!(doc.segments[0].label, "pages 1\u{2013}3");

        // Write reading state to disk via CoreBackend and read it back.
        state.clock = 5.0;
        state.read_on_scroll(&scratch, rel, 400.0, 600.0, 200.0);
        let on_disk = state
            .backend
            .as_ref()
            .unwrap()
            .read_reading_state(ReadReadingStateArgs {
                root: scratch.clone(),
            })
            .unwrap();
        let entry = on_disk.get(rel).expect("reading state persisted");
        assert!(entry.fraction > 0.7);

        // Missing digest surfaces B67 error instead of crashing.
        state.ensure_read_data(
            &scratch,
            "Bio 101",
            Some("Bio 101/digests/missing.md"),
            None,
        );
        assert!(state
            .read
            .markdown_error
            .as_ref()
            .is_some_and(|(p, _)| p == "Bio 101/digests/missing.md"));
    }
}
