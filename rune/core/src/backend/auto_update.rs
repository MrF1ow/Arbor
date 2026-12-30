//! The auto-update: what Core does about the files that appear in the active library, with or
//! without a window.
//!
//! A watch report of the active library (when its `watch_enabled` is on) and an Add files import
//! (whatever `watch_enabled` says) each ask for one plan: [`plan_update`], and then
//!
//! * nothing pending: nothing starts (after an import the line "Nothing to process");
//! * `auto_update` off: [`CoreEvent::ReviewNeeded`] for each class that has rows, so the user
//!   decides;
//! * `auto_update` on: the rows an Update takes as they are (`update`) start a job with their
//!   suggested ranges, and the ones that need the user's choice (`different`, `replace_pending`)
//!   go to `ReviewNeeded`, one event for each class. Work an Update that was cut short left owed
//!   (`synthesis_pending`) counts as something to start;
//! * a provider that is signed out or has failed its check, or no model chosen: nothing starts and
//!   the whole plan goes to `ReviewNeeded`, with v0.6.3's line for a provider that is signed out.
//!
//! A viewer of a shared library gets none of it, and nothing is said: a review is something to
//! confirm or to act on with Replace, New lecture and Keep progress, and the first two are
//! refused to a viewer, as is the Update that Confirm starts. A pull that brought a file would
//! otherwise open a dialog whose every button fails. (`plan_update` itself stays open to a viewer.)
//!
//! Just before the row of the Update is made (and before a watch report's files join a watch job
//! that waits for its class), the start asks once more ([`last_look`]) whether the library is still
//! the active one and whether its settings, read afresh, still want it: the `auto_update` is on,
//! and, for a watch report, so is `watch_enabled`. Settings that can't be read start nothing. This
//! is a deliberate difference from v0.6.3, which did not look again after its sign-in check: a
//! library the user switched away from, or a setting the user turned off, while the start waits for
//! its check is honoured.
//!
//! What the user still wants still happens, judged once more: for a start that is withdrawn, when
//! the library is still listed and the active one and the reason still holds (a watch report needs
//! `watch_enabled`, an import needs nothing), the whole plan goes to the review, with the line of a
//! plan made with `auto_update` off. With another library, the watch off, settings that can't be
//! read, Arbor quitting or a plan that was given up, nothing opens and nothing is said in the
//! activity log.
//!
//! A start is the api's own [`start_update_if`]: its viewer's refusal, its sign-in check, the
//! provider in Core's order and its file checks. The lines are v0.6.3's texts, sent as
//! [`CoreEvent::FollowUpLog`] and written to the log file, never a toast.
//!
//! # The reports that wait
//!
//! [`Plans`] is the follow-up thread's state for this. A report or an import only notes that the
//! library wants a plan; the thread starts the plans when it has nothing else waiting, so every
//! report that came while it was busy is one plan, and at most one plan of a library is out at a
//! time (what comes meanwhile is the next plan). The plan itself runs on a helper thread: it reads
//! the disk, asks the worker and may wait for a sign-in check.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::api::jobs::{
    plan_update, start_update_if, Go, PlanUpdateArgs, StartUpdateArgs, WITHDRAWN,
};
use crate::api::library::{get_knowledge_settings, GetKnowledgeSettingsArgs, KnowledgeSettings};
use crate::api::provider_for;
use crate::error::{ApiError, ErrorKind};
use crate::events::{CoreEvent, PendingSource, UpdatePlan};
use crate::job_scheduler::Selection;
use crate::log::Level;
use crate::provider_choice;
use crate::role::{assert_can_write, VIEWER_WRITE_DENIED};
use crate::settings::provider_label;
use crate::Core;

use super::follow_up::last_look;
use super::Inner;

/// What asked for the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reason {
    /// The folder watch reported a change.
    Watch,
    /// An Add files import ended.
    Import,
}

impl Reason {
    fn trigger(self) -> &'static str {
        match self {
            Reason::Watch => "watch",
            Reason::Import => "manual",
        }
    }

    fn failed(self, error: &ApiError) -> String {
        match self {
            Reason::Watch => format!("Watch plan failed: {}", error.message),
            Reason::Import => format!("Plan failed: {}", error.message),
        }
    }

    /// Whether what asked for the plan is still on in `settings`: a watch report needs
    /// `watch_enabled`, an import needs nothing.
    fn holds(self, settings: &KnowledgeSettings) -> bool {
        self != Reason::Watch || settings.watch_enabled
    }
}

/// What the activity log says of a plan that goes to the review with no job started.
const REVIEW_LINE: &str = "Review the detected files and Confirm when ready.";

#[derive(Default)]
struct Slot {
    /// What the next plan will be for, when one is wanted. An import wins over a report: it needs
    /// no `watch_enabled`.
    wanted: Option<Reason>,
    /// A helper is making a plan.
    running: bool,
}

/// Which libraries want a plan, and which have one being made. Known by the name an event gave.
#[derive(Default)]
pub(super) struct Plans {
    libraries: HashMap<PathBuf, Slot>,
}

impl Plans {
    /// The library at `root` wants a plan.
    pub(super) fn want(&mut self, root: &Path, reason: Reason) {
        let slot = self.libraries.entry(root.to_path_buf()).or_default();
        slot.wanted = match (slot.wanted, reason) {
            (Some(Reason::Import), _) | (_, Reason::Import) => Some(Reason::Import),
            _ => Some(Reason::Watch),
        };
    }

    /// The plans to make now: each wanted one whose library has none out. They are out from here.
    pub(super) fn take_due(&mut self) -> Vec<(PathBuf, Reason)> {
        let mut due = Vec::new();
        for (root, slot) in &mut self.libraries {
            if slot.running {
                continue;
            }
            if let Some(reason) = slot.wanted.take() {
                slot.running = true;
                due.push((root.clone(), reason));
            }
        }
        due.sort_by(|a, b| a.0.cmp(&b.0));
        due
    }

    /// The plan of `root` has ended.
    pub(super) fn done(&mut self, root: &Path) {
        if let Some(slot) = self.libraries.get_mut(root) {
            slot.running = false;
            if slot.wanted.is_none() {
                self.libraries.remove(root);
            }
        }
    }

    /// The library left the settings: what it wanted is forgotten, and a plan that is out stays
    /// counted until it ends, so that one that comes back is not planned beside it.
    pub(super) fn remove(&mut self, root: &Path) {
        if let Some(slot) = self.libraries.get_mut(root) {
            slot.wanted = None;
            if !slot.running {
                self.libraries.remove(root);
            }
        }
    }

    /// Whether any plan is out or wanted.
    pub(super) fn busy(&self) -> bool {
        self.libraries
            .values()
            .any(|slot| slot.running || slot.wanted.is_some())
    }
}

/// The rows an Update takes as they are and the ones it holds back for the user's choice
/// (v0.6.3's `splitReviewRows`): a row whose replace was confirmed and not finished, and a file
/// that does not look like the one its lecture was built from and nobody chose to rebuild.
pub(super) fn split_review_rows(
    pending: &[PendingSource],
) -> (Vec<&PendingSource>, Vec<&PendingSource>) {
    pending.iter().partition(|row| {
        row.replace_pending != Some(true)
            && !(row.content_status.as_deref() == Some("different") && row.rebuild != Some(true))
    })
}

/// The rows as the selections `start_update` takes: each file with its suggested ranges, none
/// meaning the whole file.
fn selections(rows: &[&PendingSource]) -> Vec<Selection> {
    rows.iter()
        .map(|row| Selection {
            path: row.path.clone(),
            ranges: (!row.suggested_ranges.is_empty()).then(|| {
                row.suggested_ranges
                    .iter()
                    .map(|(start, end)| {
                        [
                            u32::try_from(*start).unwrap_or(u32::MAX),
                            u32::try_from(*end).unwrap_or(u32::MAX),
                        ]
                    })
                    .collect()
            }),
        })
        .collect()
}

/// One plan, on a helper thread.
pub(super) struct Planner<'a> {
    pub(super) core: &'a Core,
    pub(super) inner: &'a Arc<Inner>,
    pub(super) root: &'a Path,
    pub(super) reason: Reason,
    /// Asked just before a job's row is made, and before an event is sent.
    pub(super) go: &'a Go,
}

impl Planner<'_> {
    pub(super) fn run(&self) {
        let root = self.root;
        if !self.inner.is_active_library(root) || !self.inner.is_listed(root) {
            return;
        }
        // A viewer gets none of it, before anything else is asked.
        if let Err(error) = assert_can_write(self.core.git(), root) {
            if error.message != VIEWER_WRITE_DENIED {
                self.failed(&error);
            }
            return;
        }
        let settings = match get_knowledge_settings(
            self.core,
            GetKnowledgeSettingsArgs {
                root: root.to_string_lossy().into_owned(),
            },
        ) {
            Ok(settings) => settings,
            Err(error) => {
                self.failed(&error);
                return;
            }
        };
        if self.reason == Reason::Watch && !settings.watch_enabled {
            return;
        }
        let plan = match plan_update(
            self.core,
            PlanUpdateArgs {
                root: root.to_string_lossy().into_owned(),
            },
        ) {
            Ok(plan) => plan,
            Err(error) => {
                self.failed(&error);
                return;
            }
        };
        if plan.pending.is_empty() {
            if self.reason == Reason::Import {
                self.say("Nothing to process");
            }
            return;
        }
        let count = plan.pending.len();
        self.say(&match self.reason {
            Reason::Watch => format!("Folder watch detected {count} file(s) to process."),
            Reason::Import => format!("Added files. {count} file(s) to process."),
        });
        let all: Vec<&PendingSource> = plan.pending.iter().collect();
        if !settings.auto_update {
            self.review(&all, &plan);
            self.say(REVIEW_LINE);
            return;
        }
        // A different file nobody chose to rebuild and a "Replace not finished" source are never
        // digested without the user's choice, whatever the setting says.
        let (sendable, held_back) = split_review_rows(&plan.pending);
        let owed = !plan.synthesis_pending.is_empty();
        if sendable.is_empty() && !owed {
            self.review(&held_back, &plan);
            self.say("Review the files that need your choice.");
            return;
        }
        self.start(&plan, &sendable, &held_back, &all);
    }

    /// Starts the Update for the rows that may start, and hands the rest to the review.
    fn start(
        &self,
        plan: &UpdatePlan,
        sendable: &[&PendingSource],
        held_back: &[&PendingSource],
        all: &[&PendingSource],
    ) {
        let root = self.root;
        let (provider, model) = match self.core.settings().and_then(|settings| {
            let model = provider_choice::choose(&settings, root)
                .model_id
                .filter(|model| !model.trim().is_empty());
            Ok((provider_for(self.core, root, None)?, model))
        }) {
            Ok(choice) => choice,
            Err(error) => {
                self.failed(&error);
                return;
            }
        };
        let Some(model) = model else {
            // v0.6.3 looked at the sign-in first, so a provider that is signed out says so; with
            // none chosen the whole plan goes to the review and nothing is said of the model.
            if let Err(error) = self.core.require_sign_in(&provider) {
                if error.kind == ErrorKind::Auth {
                    self.warn(&waiting_for_auth(&provider, &error));
                }
            }
            self.review(all, plan);
            return;
        };
        let reason = self.reason;
        let go = last_look(self.go, self.inner, root, move |settings| {
            settings.auto_update && reason.holds(settings)
        });
        let started = start_update_if(
            self.core,
            StartUpdateArgs {
                root: root.to_string_lossy().into_owned(),
                model,
                selections: selections(sendable),
                trigger: Some(self.reason.trigger().to_string()),
                provider: None,
            },
            go,
        );
        match started {
            Ok(_) => {
                if !held_back.is_empty() {
                    self.review(held_back, plan);
                    self.say("Review the files that need your choice.");
                }
            }
            Err(error) if error.kind == ErrorKind::Auth => {
                self.review(all, plan);
                self.warn(&waiting_for_auth(&provider, &error));
            }
            Err(error) if error.kind == ErrorKind::Busy && error.message == WITHDRAWN => {
                // The library, a setting or Core's state changed while the start waited.
                self.inner.log.log(
                    Level::Warn,
                    "auto-update",
                    "an auto-update's start was withdrawn before its job was made",
                );
                // What the user still wants still happens: a plan whose reason holds, for the
                // library that is still the active one, is the user's to review. One more look.
                let still_theirs = last_look(self.go, self.inner, root, move |settings| {
                    reason.holds(settings)
                });
                if still_theirs() {
                    self.review(all, plan);
                    self.say(REVIEW_LINE);
                }
            }
            Err(error) => self.failed(&error),
        }
    }

    /// One [`CoreEvent::ReviewNeeded`] for each class that has rows among `rows`, in the order the
    /// classes first appear, with that class's rows and the work it owes.
    fn review(&self, rows: &[&PendingSource], plan: &UpdatePlan) {
        let mut classes: Vec<&str> = Vec::new();
        for row in rows {
            if !classes.contains(&row.course.as_str()) {
                classes.push(&row.course);
            }
        }
        for class in classes {
            if !(self.go)() {
                return;
            }
            self.inner.sink.send(CoreEvent::ReviewNeeded {
                root: self.root.to_path_buf(),
                course: class.to_string(),
                plan: UpdatePlan {
                    pending: rows
                        .iter()
                        .filter(|row| row.course == class)
                        .map(|row| (*row).clone())
                        .collect(),
                    synthesis_pending: plan
                        .synthesis_pending
                        .iter()
                        .filter(|owed| owed.as_str() == class)
                        .cloned()
                        .collect(),
                    extra: plan.extra.clone(),
                },
            });
        }
    }

    /// A line for the activity log, unless the library has left or Core is ending. The log file
    /// keeps it at debug level only: the info lines it lists are a fixed set.
    fn say(&self, message: &str) {
        self.line(Level::Debug, message, message);
    }

    /// A line for the activity log and one for the log file: something did not go as it should,
    /// and `message` is a text of Arbor's own.
    fn warn(&self, message: &str) {
        self.line(Level::Warn, message, message);
    }

    /// A plan or a start that failed. The activity log has the error's text; the log file has its
    /// kind only, as the text can name a file.
    fn failed(&self, error: &ApiError) {
        let said = self.reason.failed(error);
        self.line(
            Level::Warn,
            &said,
            &format!("the auto-update's plan failed ({:?})", error.kind),
        );
    }

    fn line(&self, level: Level, message: &str, logged: &str) {
        if !(self.go)() {
            return;
        }
        self.inner.log.log(level, "auto-update", logged);
        self.inner.sink.send(CoreEvent::FollowUpLog {
            root: self.root.to_path_buf(),
            course: String::new(),
            message: message.to_string(),
        });
    }
}

/// v0.6.3's line for an auto-update that waits for a provider's sign-in.
fn waiting_for_auth(provider: &str, error: &ApiError) -> String {
    format!(
        "Auto-update waiting for {} auth. Review and Confirm when ready. {}",
        provider_label(provider),
        error.message
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    fn row(path: &str, course: &str) -> PendingSource {
        PendingSource {
            path: path.to_string(),
            course: course.to_string(),
            source_type: "pdf".to_string(),
            page_count: 10,
            suggested_ranges: vec![(1, 4), (7, 7)],
            alignment_status: "new".to_string(),
            previously_digested: false,
            lecture_count: None,
            content_status: None,
            shifted: None,
            rebuild: None,
            replace_pending: None,
            extra: Map::new(),
        }
    }

    fn lib() -> PathBuf {
        PathBuf::from("/lib")
    }

    #[test]
    fn a_burst_of_reports_is_one_plan_and_an_import_wins_over_a_report() {
        let mut plans = Plans::default();
        plans.want(&lib(), Reason::Watch);
        plans.want(&lib(), Reason::Watch);
        plans.want(&lib(), Reason::Watch);
        assert_eq!(plans.take_due(), vec![(lib(), Reason::Watch)]);
        assert!(plans.take_due().is_empty(), "taken once");
        plans.want(&lib(), Reason::Import);
        plans.want(&lib(), Reason::Watch);
        assert!(
            plans.take_due().is_empty(),
            "not beside the one that is out"
        );
        plans.done(&lib());
        assert_eq!(plans.take_due(), vec![(lib(), Reason::Import)]);
        plans.done(&lib());
        assert!(!plans.busy());
    }

    #[test]
    fn a_library_that_left_wants_nothing_and_one_that_comes_back_waits_for_the_plan_out() {
        let mut plans = Plans::default();
        plans.want(&lib(), Reason::Watch);
        plans.remove(&lib());
        assert!(plans.take_due().is_empty());
        assert!(!plans.busy());
        plans.want(&lib(), Reason::Watch);
        assert_eq!(plans.take_due().len(), 1);
        plans.remove(&lib());
        plans.want(&lib(), Reason::Watch);
        assert!(
            plans.take_due().is_empty(),
            "the plan of the old life is out"
        );
        assert!(plans.busy());
        plans.done(&lib());
        assert_eq!(plans.take_due(), vec![(lib(), Reason::Watch)]);
    }

    #[test]
    fn rows_that_need_a_choice_are_held_back_and_the_others_are_sent_with_their_ranges() {
        let plain = row("Bio/a.pdf", "Bio");
        let mut different = row("Bio/b.pdf", "Bio");
        different.content_status = Some("different".to_string());
        let mut rebuild = row("Bio/c.pdf", "Bio");
        rebuild.content_status = Some("different".to_string());
        rebuild.rebuild = Some(true);
        let mut unfinished = row("Bio/d.pdf", "Bio");
        unfinished.replace_pending = Some(true);
        unfinished.content_status = Some("same".to_string());
        let mut whole = row("Bio/e.pdf", "Bio");
        whole.suggested_ranges.clear();
        let rows = vec![plain, different, rebuild, unfinished, whole];
        let (sendable, held) = split_review_rows(&rows);
        let paths = |rows: &[&PendingSource]| -> Vec<String> {
            rows.iter().map(|row| row.path.clone()).collect()
        };
        assert_eq!(paths(&sendable), ["Bio/a.pdf", "Bio/c.pdf", "Bio/e.pdf"]);
        assert_eq!(paths(&held), ["Bio/b.pdf", "Bio/d.pdf"]);
        let picked = selections(&sendable);
        assert_eq!(picked[0].ranges, Some(vec![[1, 4], [7, 7]]));
        assert_eq!(picked[2].ranges, None, "no suggestion is the whole file");
    }
}
