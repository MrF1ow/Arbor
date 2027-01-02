//! P8 state for Cards, Quiz, in-memory study sessions, Export to Anki, and grade queue UI
//! integration (U2.19, U2.20, U5.7, D15).

use std::collections::{BTreeSet, HashMap};
use std::sync::mpsc;
use std::time::Duration;

use arbor_core::api::digests::{
    ListDigestsArgs, ReadStudyJsonArgs, StudyArtifactStaleArgs, StudyFile,
};
use arbor_core::api::export::AnkiArgs;
use arbor_core::api::jobs::StartStudyJobArgs;
use arbor_core::api::providers::ReadProviderUsageArgs;
use arbor_core::api::study::{StudyProgress, StudyProgressArgs, StudyTodayArgs};
use chrono::{DateTime, Utc};
use rune::Tx;

use crate::backend::provider_and_model;
use crate::cache::{QueryKey, QueryValue};
use crate::route::{ClassTab, Route};
use crate::state::{State, ToastVariant};
use crate::state_jobs::FullRunKind;
use crate::study::{
    apply_grade_to_due_ids, filter_due_cards, parse_citation_failures, parse_flashcard_deck,
    parse_quiz_pack, restore_flashcards, restore_quiz, scope_cards, scope_questions,
    scoped_session_key, DeckMode, FlashcardDeck, FlashcardGrade, FlashcardReview, QuizPack,
    QuizReview, StudySessionStore,
};

const FLUSH_GRADES_WAIT: Duration = Duration::from_secs(3);
const UNSAVED_BADGE_DELAY_SECS: i64 = 5;
const TODAY_REFRESH_AFTER_GRADE_SECS: f64 = 2.0;
const SELECT_MODEL: &str = "Select a model in Settings.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EmptyRunMode {
    #[default]
    Quick,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartTarget {
    Cards { root: String, course: String },
    Quiz { root: String, course: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextReviewClass {
    pub root: String,
    pub course: String,
    pub due: usize,
}

#[derive(Debug, Clone)]
pub struct ActiveCardsSession {
    pub root: String,
    pub course: String,
    pub scope: BTreeSet<String>,
    pub generated_at: Option<String>,
    pub mode: DeckMode,
    pub due_ids: Vec<String>,
    pub deck_count: usize,
    pub review: FlashcardReview,
}

#[derive(Debug, Clone)]
pub struct ActiveQuizSession {
    pub root: String,
    pub course: String,
    pub scope: BTreeSet<String>,
    pub generated_at: Option<String>,
    pub review: QuizReview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CourseGradeQueue {
    pub unsaved: usize,
    pub oldest_failed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Default)]
pub struct StudyUiState {
    pub sessions: StudySessionStore,
    pub cards_active: Option<ActiveCardsSession>,
    pub quiz_active: Option<ActiveQuizSession>,
    pub empty_run_mode: HashMap<(String, String, &'static str), EmptyRunMode>,
    pub restart_confirm: Option<RestartTarget>,
    pub shuffle_counter: u64,
    pub exporting_anki: bool,
    pub cards_flushing_for: Option<(String, String)>,
    pub quiz_flushing_for: Option<(String, String)>,
    pub grade_queues: HashMap<(String, String), CourseGradeQueue>,
    /// Monotonic clock timestamp at which to refresh `StudyToday` for a library after grading.
    pub today_refresh_due: HashMap<String, f64>,
    /// Whether `start_study_job` (Refresh / Generate) is currently in flight.
    pub generating: bool,
    /// Single-worker FIFO channel for submitting card grades to Core in exact submission order
    /// without blocking the UI thread or reordering rapid grades.
    pub grade_tx: Option<mpsc::Sender<StudyProgressArgs>>,
    /// Signals when the grade worker thread has drained all queued grades after `grade_tx` closes.
    pub grade_done_rx: Option<mpsc::Receiver<()>>,
}

impl State {
    // --- Grade queue events & timers (U5.7) ----------------------------------------------------

    pub fn apply_grades_changed(
        &mut self,
        root: String,
        course: String,
        unsaved: usize,
        oldest_failed_at: Option<DateTime<Utc>>,
    ) {
        if unsaved == 0 {
            self.study.grade_queues.remove(&(root, course));
        } else {
            self.study.grade_queues.insert(
                (root, course),
                CourseGradeQueue {
                    unsaved,
                    oldest_failed_at,
                },
            );
        }
    }

    /// Number of unsaved grades to show in the `"N unsaved · Retry"` badge for `(root, course)`.
    /// Shows only once the oldest failure is at least 5 seconds old (U5.7).
    pub fn unsaved_badge_count(&self, root: &str, course: &str) -> usize {
        let Some(entry) = self
            .study
            .grade_queues
            .get(&(root.to_string(), course.to_string()))
        else {
            return 0;
        };
        if entry.unsaved == 0 {
            return 0;
        }
        let Some(oldest) = entry.oldest_failed_at else {
            return 0;
        };
        let elapsed = Utc::now().signed_duration_since(oldest).num_seconds();
        if elapsed >= UNSAVED_BADGE_DELAY_SECS {
            entry.unsaved
        } else {
            0
        }
    }

    /// Retry unsaved grades by asking Core to flush its grade queue.
    pub fn retry_unsaved_grades(&mut self) {
        self.background(
            |backend| backend.flush_grades(FLUSH_GRADES_WAIT),
            |_s, _remaining| {},
        );
    }

    /// Schedule a debounced `StudyToday` refresh 2 seconds after the last grade in `root` (U5.7).
    pub fn schedule_today_refresh_after_grade(&mut self, root: &str) {
        let due = self.clock + TODAY_REFRESH_AFTER_GRADE_SECS;
        self.study.today_refresh_due.insert(root.to_string(), due);
    }

    /// Per-frame poll for study timers: 2 s debounced Today refresh after grades and 5 s unsaved
    /// badge wake-up.
    pub fn poll_study(&mut self, tx: &mut Tx) -> bool {
        let mut changed = false;

        // 1. Debounced StudyToday refresh 2 s after the last grade per library.
        let mut ready_roots = Vec::new();
        let mut earliest_due: Option<f64> = None;
        for (root, &due) in &self.study.today_refresh_due {
            if self.clock >= due {
                ready_roots.push(root.clone());
            } else {
                earliest_due = Some(match earliest_due {
                    Some(prev) => prev.min(due),
                    None => due,
                });
            }
        }
        for root in ready_roots {
            self.study.today_refresh_due.remove(&root);
            self.refresh_today_for_root(&root);
            changed = true;
        }
        if let Some(due) = earliest_due {
            tx.wake_at(due);
        }

        // 2. Wake at the 5 s mark if any course has an unsaved failure younger than 5 s.
        let now = Utc::now();
        for entry in self.study.grade_queues.values() {
            if entry.unsaved > 0 {
                if let Some(oldest) = entry.oldest_failed_at {
                    let elapsed_ms = now.signed_duration_since(oldest).num_milliseconds();
                    let target_ms = UNSAVED_BADGE_DELAY_SECS * 1000;
                    if elapsed_ms < target_ms {
                        let remaining_secs = ((target_ms - elapsed_ms).max(10) as f64) / 1000.0;
                        tx.wake_at(self.clock + remaining_secs);
                    }
                }
            }
        }

        changed
    }

    fn refresh_today_for_root(&mut self, root: &str) {
        let key = QueryKey::StudyToday {
            root: root.to_string(),
        };
        self.cache.invalidate(&key);
        let Some(gen) = self.cache.ensure(&key) else {
            return;
        };
        let root_s = root.to_string();
        let key_c = key.clone();
        self.background(
            move |backend| {
                backend
                    .study_today(StudyTodayArgs {
                        root: root_s,
                        now: None,
                    })
                    .map(QueryValue::StudyToday)
            },
            move |s, res| {
                s.cache.land(&key_c, gen, res);
            },
        );
    }

    // --- Cached study reads --------------------------------------------------------------------

    pub fn cached_study_json(&self, root: &str, course: &str, file: &str) -> Option<&StudyFile> {
        let key = QueryKey::StudyJson {
            root: root.to_string(),
            course: course.to_string(),
            file: file.to_string(),
        };
        match self.cache.get(&key) {
            Some(Ok(QueryValue::StudyJson(sf))) => Some(sf),
            _ => None,
        }
    }

    pub fn cached_study_stale(&self, root: &str, course: &str, skill: &str) -> bool {
        let key = QueryKey::StudyArtifactStale {
            root: root.to_string(),
            course: course.to_string(),
            skill: skill.to_string(),
        };
        matches!(
            self.cache.get(&key),
            Some(Ok(QueryValue::StudyArtifactStale(true)))
        )
    }

    pub fn cached_due_ids(&self, root: &str, course: &str) -> Option<(Vec<String>, usize)> {
        let key = QueryKey::StudyProgress {
            root: root.to_string(),
            course: course.to_string(),
            action: "due".to_string(),
            digest: None,
            heading: None,
        };
        match self.cache.get(&key) {
            Some(Ok(QueryValue::StudyProgress(StudyProgress::Due(due)))) => {
                Some((due.due_ids.clone(), due.deck_count as usize))
            }
            _ => None,
        }
    }

    pub fn cached_flashcard_deck(&self, root: &str, course: &str) -> Option<FlashcardDeck> {
        let sf = self.cached_study_json(root, course, "flashcards.json")?;
        parse_flashcard_deck(sf)
    }

    pub fn cached_quiz_pack(&self, root: &str, course: &str) -> Option<QuizPack> {
        let sf = self.cached_study_json(root, course, "quiz.json")?;
        parse_quiz_pack(sf)
    }

    pub fn cached_citation_failures(
        &self,
        root: &str,
        course: &str,
        target_file: &str,
    ) -> HashMap<String, String> {
        let Some(sf) = self.cached_study_json(root, course, "citations.json") else {
            return HashMap::new();
        };
        parse_citation_failures(sf, target_file)
    }

    /// Model label shown in the study artifact toolbar, e.g. `"Codex · gpt-5.4"` or
    /// `"Select a model in Settings."`.
    pub fn study_model_label(&self, root: &str) -> String {
        let settings = self.settings.clone().unwrap_or_default();
        let chosen = provider_and_model(&settings, root);
        let provider_name = match chosen.provider.as_str() {
            "claude" => "Claude",
            "codex" => "Codex",
            other => other,
        };
        match chosen.model.filter(|m| !m.trim().is_empty()) {
            Some(model) => format!("{provider_name} · {model}"),
            None => SELECT_MODEL.to_string(),
        }
    }

    pub fn study_has_model(&self, root: &str) -> bool {
        let settings = self.settings.clone().unwrap_or_default();
        provider_and_model(&settings, root)
            .model
            .is_some_and(|m| !m.trim().is_empty())
    }

    pub fn empty_run_mode(&self, root: &str, course: &str, kind: &'static str) -> EmptyRunMode {
        self.study
            .empty_run_mode
            .get(&(root.to_string(), course.to_string(), kind))
            .copied()
            .unwrap_or(EmptyRunMode::Quick)
    }

    pub fn set_empty_run_mode(
        &mut self,
        root: &str,
        course: &str,
        kind: &'static str,
        mode: EmptyRunMode,
    ) {
        self.study
            .empty_run_mode
            .insert((root.to_string(), course.to_string(), kind), mode);
    }

    pub fn study_scope(&self, root: &str, course: &str) -> BTreeSet<String> {
        let prefix = format!("{course}/");
        self.ticked(root, course)
            .into_iter()
            .map(|p| p.strip_prefix(&prefix).unwrap_or(&p).to_string())
            .collect()
    }

    /// Next class in `review_order` with due cards (other than `(root, course)`).
    pub fn next_review_class(&self, root: &str, course: &str) -> Option<NextReviewClass> {
        let summary = self.today_summary();
        for item in crate::today_model::review_order(&summary.courses) {
            if item.root == root && item.course == course {
                continue;
            }
            if !item.due_ids.is_empty() {
                return Some(NextReviewClass {
                    root: item.root,
                    course: item.course,
                    due: item.due_ids.len(),
                });
            }
        }
        None
    }

    // --- Route data loading (flush grades first per U5.7) --------------------------------------

    pub fn ensure_cards_data(
        &mut self,
        root: &str,
        course: &str,
        focus_card: Option<&str>,
        new_deck: bool,
    ) {
        let target = (root.to_string(), course.to_string());
        let first_visit = self.study.cards_flushing_for.as_ref() != Some(&target);
        if new_deck {
            self.study.sessions.reset_class_deck(root, course);
            self.study.cards_active = None;
        }

        // If we already have cached deck + due ids, reconcile immediately so scenes/revisits render
        // without a frame of loading flicker.
        self.reconcile_cards_session(root, course, focus_card);

        if first_visit || new_deck {
            self.study.cards_flushing_for = Some(target);
            // Always re-fetch due cards on entry or new_deck so scheduled retries (e.g. a 10-minute
            // retry after Wrong) are picked up from Core instead of staying hidden by an older cache.
            self.cache.invalidate(&QueryKey::StudyProgress {
                root: root.to_string(),
                course: course.to_string(),
                action: "due".to_string(),
                digest: None,
                heading: None,
            });
            if new_deck {
                // `start_review` already flushed grades immediately before opening Cards.
                self.fetch_cards_queries(root, course, focus_card);
            } else {
                let root_s = root.to_string();
                let course_s = course.to_string();
                let focus_s = focus_card.map(ToString::to_string);
                self.background(
                    |backend| backend.flush_grades(FLUSH_GRADES_WAIT),
                    move |s, _| {
                        s.fetch_cards_queries(&root_s, &course_s, focus_s.as_deref());
                    },
                );
            }
        } else {
            self.fetch_cards_queries(root, course, focus_card);
        }
    }

    fn fetch_cards_queries(&mut self, root: &str, course: &str, focus_card: Option<&str>) {
        self.fetch_study_json(
            root,
            course,
            "flashcards.json",
            focus_card.map(ToString::to_string),
        );
        self.fetch_study_json(root, course, "citations.json", None);
        self.fetch_study_stale(root, course, "flashcards");
        self.fetch_due_cards(root, course, focus_card.map(ToString::to_string));
        self.fetch_digests_if_needed(root, course);
        self.fetch_provider_usage_if_needed(root);
    }

    pub fn ensure_quiz_data(&mut self, root: &str, course: &str, focus_question: Option<&str>) {
        self.reconcile_quiz_session(root, course, focus_question);

        let target = (root.to_string(), course.to_string());
        let needs_flush = self.study.quiz_flushing_for.as_ref() != Some(&target);
        if needs_flush {
            self.study.quiz_flushing_for = Some(target);
            let root_s = root.to_string();
            let course_s = course.to_string();
            let focus_s = focus_question.map(ToString::to_string);
            self.background(
                |backend| backend.flush_grades(FLUSH_GRADES_WAIT),
                move |s, _| {
                    s.fetch_quiz_queries(&root_s, &course_s, focus_s.as_deref());
                },
            );
        } else {
            self.fetch_quiz_queries(root, course, focus_question);
        }
    }

    fn fetch_quiz_queries(&mut self, root: &str, course: &str, focus_question: Option<&str>) {
        self.fetch_study_json(
            root,
            course,
            "quiz.json",
            focus_question.map(ToString::to_string),
        );
        self.fetch_study_json(root, course, "citations.json", None);
        self.fetch_study_stale(root, course, "quiz");
        self.fetch_digests_if_needed(root, course);
        self.fetch_provider_usage_if_needed(root);
    }

    fn fetch_study_json(&mut self, root: &str, course: &str, file: &str, focus: Option<String>) {
        let key = QueryKey::StudyJson {
            root: root.to_string(),
            course: course.to_string(),
            file: file.to_string(),
        };
        let Some(gen) = self.cache.ensure(&key) else {
            return;
        };
        let root_s = root.to_string();
        let course_s = course.to_string();
        let file_s = file.to_string();
        let key_c = key.clone();
        self.background(
            move |backend| {
                backend
                    .read_study_json(ReadStudyJsonArgs {
                        root: root_s,
                        course: course_s,
                        file: file_s,
                    })
                    .map(QueryValue::StudyJson)
            },
            move |s, res| {
                s.cache.land(&key_c, gen, res);
                match &key_c {
                    QueryKey::StudyJson { root, course, file } if file == "flashcards.json" => {
                        s.reconcile_cards_session(root, course, focus.as_deref());
                    }
                    QueryKey::StudyJson { root, course, file } if file == "quiz.json" => {
                        s.reconcile_quiz_session(root, course, focus.as_deref());
                    }
                    _ => {}
                }
            },
        );
    }

    fn fetch_study_stale(&mut self, root: &str, course: &str, skill: &str) {
        let key = QueryKey::StudyArtifactStale {
            root: root.to_string(),
            course: course.to_string(),
            skill: skill.to_string(),
        };
        let Some(gen) = self.cache.ensure(&key) else {
            return;
        };
        let root_s = root.to_string();
        let course_s = course.to_string();
        let skill_s = skill.to_string();
        let key_c = key.clone();
        self.background(
            move |backend| {
                backend
                    .study_artifact_stale(StudyArtifactStaleArgs {
                        root: root_s,
                        course: course_s,
                        skill: skill_s,
                    })
                    .map(QueryValue::StudyArtifactStale)
            },
            move |s, res| {
                s.cache.land(&key_c, gen, res);
            },
        );
    }

    fn fetch_due_cards(&mut self, root: &str, course: &str, focus: Option<String>) {
        let key = QueryKey::StudyProgress {
            root: root.to_string(),
            course: course.to_string(),
            action: "due".to_string(),
            digest: None,
            heading: None,
        };
        let Some(gen) = self.cache.ensure(&key) else {
            return;
        };
        let root_s = root.to_string();
        let course_s = course.to_string();
        let key_c = key.clone();
        self.background(
            move |backend| {
                backend
                    .study_progress(StudyProgressArgs {
                        root: root_s,
                        course: course_s,
                        action: "due".into(),
                        id: None,
                        result: None,
                        digest: None,
                        heading: None,
                        write_id: None,
                    })
                    .map(QueryValue::StudyProgress)
            },
            move |s, res| {
                s.cache.land(&key_c, gen, res);
                if let QueryKey::StudyProgress { root, course, .. } = &key_c {
                    s.reconcile_cards_session(root, course, focus.as_deref());
                }
            },
        );
    }

    fn fetch_digests_if_needed(&mut self, root: &str, course: &str) {
        let key = QueryKey::Digests {
            root: root.to_string(),
            course: course.to_string(),
        };
        let Some(gen) = self.cache.ensure(&key) else {
            return;
        };
        let root_s = root.to_string();
        let course_s = course.to_string();
        let key_c = key.clone();
        self.background(
            move |backend| {
                backend
                    .list_digests(ListDigestsArgs {
                        root: root_s,
                        course: course_s,
                    })
                    .map(QueryValue::Digests)
            },
            move |s, res| {
                s.cache.land(&key_c, gen, res);
            },
        );
    }

    fn fetch_provider_usage_if_needed(&mut self, root: &str) {
        let settings = self.settings.clone().unwrap_or_default();
        let chosen = provider_and_model(&settings, root);
        let key = QueryKey::ProviderUsage {
            provider: chosen.provider.clone(),
        };
        let Some(gen) = self.cache.ensure(&key) else {
            return;
        };
        let provider_s = chosen.provider;
        let key_c = key.clone();
        self.background(
            move |backend| {
                backend
                    .read_provider_usage(ReadProviderUsageArgs {
                        provider: provider_s,
                        force: None,
                    })
                    .map(QueryValue::ProviderUsage)
            },
            move |s, res| {
                s.cache.land(&key_c, gen, res);
            },
        );
    }

    // --- Reconcile active Cards / Quiz session from cache + scope ------------------------------

    pub fn reconcile_cards_session(&mut self, root: &str, course: &str, focus_card: Option<&str>) {
        let Some(deck) = self.cached_flashcard_deck(root, course) else {
            self.study.cards_active = None;
            return;
        };
        let scope = self.study_scope(root, course);
        let scoped_cards = scope_cards(&deck.cards, &scope);
        let (raw_due, raw_deck_count) = self.cached_due_ids(root, course).unwrap_or_else(|| {
            (
                scoped_cards.iter().map(|c| c.id.clone()).collect(),
                deck.cards.len(),
            )
        });

        let scoped_due_ids: Vec<String> = if scope.is_empty() {
            raw_due
        } else {
            let scoped_ids: std::collections::HashSet<&str> =
                scoped_cards.iter().map(|c| c.id.as_str()).collect();
            raw_due
                .into_iter()
                .filter(|id| scoped_ids.contains(id.as_str()))
                .collect()
        };
        let deck_count = if scope.is_empty() {
            raw_deck_count.max(deck.cards.len())
        } else {
            scoped_cards.len()
        };

        // Keep current active session if it already matches (root, course, scope, generated_at)
        // and no new focus_card was requested.
        if focus_card.is_none() {
            if let Some(active) = &self.study.cards_active {
                if active.root == root
                    && active.course == course
                    && active.scope == scope
                    && active.generated_at == deck.generated_at
                    && active.due_ids == scoped_due_ids
                {
                    return;
                }
            }
        }

        let session_key = scoped_session_key(root, course, "flashcards", &scope);
        let (mode, review) = if let Some(focus) = focus_card {
            // Focus a specific card: prefer Due if it's due, else Full.
            let due_cards = filter_due_cards(&scoped_cards, &scoped_due_ids);
            if due_cards.iter().any(|c| c.id == focus) {
                (DeckMode::Due, FlashcardReview::new(due_cards, Some(focus)))
            } else {
                (
                    DeckMode::Full,
                    FlashcardReview::new(scoped_cards, Some(focus)),
                )
            }
        } else if let Some(saved) = self.study.sessions.get_flashcards(&session_key) {
            if let Some(restored) = restore_flashcards(
                saved,
                deck.generated_at.as_deref(),
                &scoped_cards,
                &scoped_due_ids,
            ) {
                restored
            } else {
                let due_cards = filter_due_cards(&scoped_cards, &scoped_due_ids);
                (DeckMode::Due, FlashcardReview::new(due_cards, None))
            }
        } else {
            let due_cards = filter_due_cards(&scoped_cards, &scoped_due_ids);
            (DeckMode::Due, FlashcardReview::new(due_cards, None))
        };

        self.study
            .sessions
            .save_flashcards(session_key, deck.generated_at.clone(), mode, &review);
        self.study.cards_active = Some(ActiveCardsSession {
            root: root.to_string(),
            course: course.to_string(),
            scope,
            generated_at: deck.generated_at,
            mode,
            due_ids: scoped_due_ids,
            deck_count,
            review,
        });
    }

    pub fn reconcile_quiz_session(
        &mut self,
        root: &str,
        course: &str,
        focus_question: Option<&str>,
    ) {
        let Some(pack) = self.cached_quiz_pack(root, course) else {
            self.study.quiz_active = None;
            return;
        };
        let scope = self.study_scope(root, course);
        let scoped_questions = scope_questions(&pack.questions, &scope);

        if focus_question.is_none() {
            if let Some(active) = &self.study.quiz_active {
                if active.root == root
                    && active.course == course
                    && active.scope == scope
                    && active.generated_at == pack.generated_at
                {
                    return;
                }
            }
        }

        let session_key = scoped_session_key(root, course, "quiz", &scope);
        let review = if let Some(focus) = focus_question {
            QuizReview::new(scoped_questions, Some(focus))
        } else if let Some(saved) = self.study.sessions.get_quiz(&session_key) {
            restore_quiz(saved, pack.generated_at.as_deref(), &scoped_questions)
                .unwrap_or_else(|| QuizReview::new(scoped_questions, None))
        } else {
            QuizReview::new(scoped_questions, None)
        };

        self.study
            .sessions
            .save_quiz(session_key, pack.generated_at.clone(), &review);
        self.study.quiz_active = Some(ActiveQuizSession {
            root: root.to_string(),
            course: course.to_string(),
            scope,
            generated_at: pack.generated_at,
            review,
        });
    }

    // --- Cards actions -------------------------------------------------------------------------

    fn save_active_cards(&mut self) {
        if let Some(active) = &self.study.cards_active {
            let key = scoped_session_key(&active.root, &active.course, "flashcards", &active.scope);
            self.study.sessions.save_flashcards(
                key,
                active.generated_at.clone(),
                active.mode,
                &active.review,
            );
        }
    }

    pub fn cards_switch_mode(&mut self, mode: DeckMode) {
        let Some((root, course, scope, due_ids)) = self.study.cards_active.as_ref().map(|a| {
            (
                a.root.clone(),
                a.course.clone(),
                a.scope.clone(),
                a.due_ids.clone(),
            )
        }) else {
            return;
        };
        let Some(deck) = self.cached_flashcard_deck(&root, &course) else {
            return;
        };
        let scoped_cards = scope_cards(&deck.cards, &scope);
        let cards = match mode {
            DeckMode::Due => filter_due_cards(&scoped_cards, &due_ids),
            DeckMode::Full => scoped_cards,
        };
        if let Some(active) = &mut self.study.cards_active {
            active.mode = mode;
            active.review = FlashcardReview::new(cards, None);
        }
        self.save_active_cards();
    }

    pub fn cards_flip(&mut self) -> bool {
        let Some(active) = &mut self.study.cards_active else {
            return false;
        };
        if active.review.is_empty() {
            return false;
        }
        active.review.flip();
        self.save_active_cards();
        true
    }

    pub fn cards_next(&mut self) -> bool {
        let Some(active) = &mut self.study.cards_active else {
            return false;
        };
        if active.review.is_empty() {
            return false;
        }
        active.review.next();
        self.save_active_cards();
        true
    }

    pub fn cards_previous(&mut self) -> bool {
        let Some(active) = &mut self.study.cards_active else {
            return false;
        };
        if active.review.is_empty() {
            return false;
        }
        active.review.previous();
        self.save_active_cards();
        true
    }

    pub fn cards_shuffle(&mut self) {
        self.study.shuffle_counter = self.study.shuffle_counter.wrapping_add(1);
        let seed = self.study.shuffle_counter ^ (self.clock.to_bits());
        if let Some(active) = &mut self.study.cards_active {
            active.review.shuffle(seed);
        }
        self.save_active_cards();
    }

    pub fn cards_grade(&mut self, grade: FlashcardGrade) -> bool {
        let Some((root, course, card, mode)) = self.study.cards_active.as_ref().and_then(|a| {
            if !a.review.flipped {
                return None;
            }
            let card = a.review.current()?.clone();
            Some((a.root.clone(), a.course.clone(), card, a.mode))
        }) else {
            return false;
        };

        let mut became_empty_due = false;
        if let Some(active) = &mut self.study.cards_active {
            active.due_ids = apply_grade_to_due_ids(&active.due_ids, &card.id, grade);
            active.review.advance_after_grade(mode, grade);
            became_empty_due = mode == DeckMode::Due && active.review.is_empty();
        }
        // Keep the cached due-ids list in sync so Restart or scope changes do not bring back
        // already-graded cards before the next backend due fetch.
        let due_key = QueryKey::StudyProgress {
            root: root.clone(),
            course: course.clone(),
            action: "due".into(),
            digest: None,
            heading: None,
        };
        if let Some(Ok(QueryValue::StudyProgress(StudyProgress::Due(existing)))) =
            self.cache.get(&due_key).cloned()
        {
            let mut updated = existing;
            updated.due_ids = apply_grade_to_due_ids(&updated.due_ids, &card.id, grade);
            self.cache.invalidate(&due_key);
            if let Some(tok) = self.cache.ensure(&due_key) {
                self.cache.land(
                    &due_key,
                    tok,
                    Ok(QueryValue::StudyProgress(StudyProgress::Due(updated))),
                );
            }
        }
        self.save_active_cards();

        let digest = card.source.as_ref().map(|s| s.digest.clone());
        let heading = card
            .source
            .as_ref()
            .map(|s| s.heading.clone())
            .filter(|h| !h.is_empty());
        self.enqueue_grade_submission(StudyProgressArgs {
            root: root.clone(),
            course,
            action: "grade".into(),
            id: Some(card.id),
            result: Some(grade.as_str().into()),
            digest,
            heading,
            write_id: None,
        });

        self.schedule_today_refresh_after_grade(&root);
        if became_empty_due {
            // Refresh Today across all libraries so "Next: <class> · N due" is current.
            if self.core.is_some() {
                self.ensure_today_loaded_async();
            } else {
                self.ensure_today_loaded();
            }
        }
        true
    }

    fn enqueue_grade_submission(&mut self, args: StudyProgressArgs) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        if self.core.is_none() {
            // FakeBackend in unit tests is in-memory and synchronous.
            let _ = backend.study_progress(args);
            return;
        }
        if let Some(tx) = &self.study.grade_tx {
            if tx.send(args.clone()).is_ok() {
                return;
            }
        }
        let (tx, rx) = mpsc::channel::<StudyProgressArgs>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let _ = tx.send(args);
        self.study.grade_tx = Some(tx);
        self.study.grade_done_rx = Some(done_rx);
        std::thread::spawn(move || {
            while let Ok(next) = rx.recv() {
                let _ = backend.study_progress(next);
            }
            let _ = done_tx.send(());
        });
    }

    /// Close the grade submission channel and return the completion receiver so graceful shutdown
    /// can wait (bounded) off the UI thread before calling `Core::begin_quit` / `shutdown`.
    pub fn take_grade_drain_on_quit(&mut self) -> Option<mpsc::Receiver<()>> {
        self.study.grade_tx = None;
        self.study.grade_done_rx.take()
    }

    pub fn cards_open_next_review_class(&mut self, next: NextReviewClass) {
        if let Err(msg) = self.switch_active_root(&next.root) {
            self.push_toast(ToastVariant::Error, msg, None);
            return;
        }
        self.study
            .sessions
            .reset_class_deck(&next.root, &next.course);
        self.study.cards_active = None;
        self.study.cards_flushing_for = None;
        self.navigate(Route::Class {
            root: next.root,
            course: next.course,
            tab: ClassTab::Cards {
                card: None,
                new_deck: true,
            },
            tick: Vec::new(),
        });
    }

    // --- Quiz actions --------------------------------------------------------------------------

    fn save_active_quiz(&mut self) {
        if let Some(active) = &self.study.quiz_active {
            let key = scoped_session_key(&active.root, &active.course, "quiz", &active.scope);
            self.study
                .sessions
                .save_quiz(key, active.generated_at.clone(), &active.review);
        }
    }

    pub fn quiz_select(&mut self, choice: usize) -> bool {
        let Some(active) = &mut self.study.quiz_active else {
            return false;
        };
        if !active.review.select_choice(choice) {
            return false;
        }
        self.save_active_quiz();
        true
    }

    pub fn quiz_submit(&mut self) -> bool {
        let Some((root, course, question, submitted)) =
            self.study.quiz_active.as_mut().and_then(|a| {
                let q = a.review.current()?.clone();
                let res = a.review.submit_choice()?;
                Some((a.root.clone(), a.course.clone(), q, res))
            })
        else {
            return false;
        };
        self.save_active_quiz();

        let (question_id, correct) = submitted;
        let digest = question.source.as_ref().map(|s| s.digest.clone());
        let heading = question
            .source
            .as_ref()
            .map(|s| s.heading.clone())
            .filter(|h| !h.is_empty());
        let root_s = root.clone();
        self.background(
            move |backend| {
                backend
                    .study_progress(StudyProgressArgs {
                        root: root_s,
                        course,
                        action: "quiz".into(),
                        id: Some(question_id),
                        result: Some(if correct { "correct" } else { "wrong" }.into()),
                        digest,
                        heading,
                        write_id: None,
                    })
                    .map(|_| ())
                    .map_err(|e| e.message)
            },
            |_s, _res| {},
        );
        self.schedule_today_refresh_after_grade(&root);
        true
    }

    pub fn quiz_next(&mut self) -> bool {
        let Some(active) = &mut self.study.quiz_active else {
            return false;
        };
        if active.review.is_empty() {
            return false;
        }
        active.review.next();
        self.save_active_quiz();
        true
    }

    pub fn quiz_previous(&mut self) -> bool {
        let Some(active) = &mut self.study.quiz_active else {
            return false;
        };
        if active.review.is_empty() {
            return false;
        }
        active.review.previous();
        self.save_active_quiz();
        true
    }

    /// Enter key on Quiz: submit if a choice is selected and not yet submitted; otherwise advance
    /// to next question once submitted (U3.3).
    pub fn quiz_enter(&mut self) -> bool {
        let Some(active) = &self.study.quiz_active else {
            return false;
        };
        if active.review.is_empty() {
            return false;
        }
        if !active.review.submitted {
            self.quiz_submit()
        } else {
            self.quiz_next()
        }
    }

    // --- Restart confirmation dialog -----------------------------------------------------------

    pub fn open_restart_confirm(&mut self, target: RestartTarget) {
        self.study.restart_confirm = Some(target);
    }

    pub fn close_restart_confirm(&mut self) {
        self.study.restart_confirm = None;
    }

    pub fn confirm_restart(&mut self) {
        let Some(target) = self.study.restart_confirm.take() else {
            return;
        };
        match target {
            RestartTarget::Cards { root, course } => {
                let scope = self.study_scope(&root, &course);
                let key = scoped_session_key(&root, &course, "flashcards", &scope);
                self.study.sessions.clear_flashcards(&key);
                let mode = self
                    .study
                    .cards_active
                    .as_ref()
                    .map(|a| a.mode)
                    .unwrap_or(DeckMode::Due);
                self.study.cards_active = None;
                self.reconcile_cards_session(&root, &course, None);
                if mode == DeckMode::Full {
                    self.cards_switch_mode(DeckMode::Full);
                }
            }
            RestartTarget::Quiz { root, course } => {
                let scope = self.study_scope(&root, &course);
                let key = scoped_session_key(&root, &course, "quiz", &scope);
                self.study.sessions.clear_quiz(&key);
                self.study.quiz_active = None;
                self.reconcile_quiz_session(&root, &course, None);
            }
        }
    }

    // --- Generate / Refresh from digests / Build full ------------------------------------------

    pub fn start_study_generation(
        &mut self,
        root: &str,
        course: &str,
        kind: FullRunKind,
        thorough: bool,
    ) {
        if self.study.generating {
            return;
        }
        let settings = self.settings.clone().unwrap_or_default();
        let chosen = provider_and_model(&settings, root);
        let Some(model) = chosen.model.filter(|m| !m.trim().is_empty()) else {
            self.push_toast(ToastVariant::Error, SELECT_MODEL, None);
            return;
        };
        let skill = match kind {
            FullRunKind::Deck => "flashcards",
            FullRunKind::Quiz => "quiz",
        };
        let scope = self.study_scope(root, course);
        let digests = if scope.is_empty() || thorough {
            None
        } else {
            Some(scope.into_iter().collect::<Vec<_>>())
        };
        self.study.generating = true;
        let root_s = root.to_string();
        let course_s = course.to_string();
        let skill_s = skill.to_string();
        self.background(
            move |backend| {
                backend
                    .start_study_job(StartStudyJobArgs {
                        root: root_s,
                        course: course_s,
                        skill: skill_s,
                        force: Some(true),
                        model: Some(model),
                        provider: Some(chosen.provider),
                        digests,
                        from_text: None,
                        thorough: Some(thorough),
                    })
                    .map_err(|e| e.message)
            },
            move |s, res| {
                s.study.generating = false;
                if let Err(msg) = res {
                    s.push_toast(ToastVariant::Error, msg, None);
                }
            },
        );
    }

    // --- Export to Anki (D15) ------------------------------------------------------------------

    pub fn export_anki_to_dir(&mut self, root: &str, course: &str, dir: &str) {
        if self.study.exporting_anki {
            return;
        }
        self.study.exporting_anki = true;
        let root_s = root.to_string();
        let course_s = course.to_string();
        let dir_s = dir.to_string();
        self.background(
            move |backend| {
                backend
                    .anki(AnkiArgs {
                        root: root_s,
                        course: course_s,
                        dir: dir_s,
                    })
                    .map_err(|e| e.message)
            },
            |s, res| {
                s.study.exporting_anki = false;
                match res {
                    Ok(exported) => {
                        s.push_toast(
                            ToastVariant::Info,
                            format!(
                                "Exported {} cards to {}",
                                exported.count,
                                exported.path.display()
                            ),
                            None,
                        );
                    }
                    Err(msg) => {
                        s.push_toast(ToastVariant::Error, msg, None);
                    }
                }
            },
        );
    }
}
