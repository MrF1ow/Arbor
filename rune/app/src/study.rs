//! Domain logic for Cards, Quiz, lecture scoping, citations, and in-memory study sessions.
//!
//! Mirrors `desktop/src/domain/{flashcards,quiz,study-session,citations}.ts` and
//! `desktop/src/components/study/study-scope.ts`. Sessions live in memory while the app runs
//! (RFC D6: Rune does not import Tauri's WebKit localStorage).

use std::collections::{BTreeSet, HashMap, HashSet};

use arbor_core::api::digests::{DigestInfo, StudyFile, StudyItem};
use serde_json::Value;

// --- Types -------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudySource {
    pub digest: String,
    pub heading: String,
    pub quote: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashcardItem {
    pub id: String,
    pub front: String,
    pub back: String,
    pub tags: Vec<String>,
    pub source: Option<StudySource>,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashcardDeck {
    pub course: String,
    pub generated_at: Option<String>,
    pub model: Option<String>,
    pub cards: Vec<FlashcardItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuizQuestion {
    pub id: String,
    pub prompt: String,
    pub choices: Vec<String>,
    pub answer_index: usize,
    pub explanation: String,
    pub tags: Vec<String>,
    pub source: Option<StudySource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuizPack {
    pub course: String,
    pub generated_at: Option<String>,
    pub model: Option<String>,
    pub questions: Vec<QuizQuestion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeckMode {
    Due,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashcardGrade {
    Again,
    Wrong,
    Mastered,
}

impl FlashcardGrade {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Again => "again",
            Self::Wrong => "wrong",
            Self::Mastered => "mastered",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Again => "Again",
            Self::Wrong => "Wrong",
            Self::Mastered => "Mastered",
        }
    }
}

// --- Parsing StudyFile -------------------------------------------------------------------------

fn parse_source(val: Option<&Value>) -> Option<StudySource> {
    let obj = val?.as_object()?;
    let digest = obj.get("digest")?.as_str()?.trim().to_string();
    if digest.is_empty() {
        return None;
    }
    let heading = obj
        .get("heading")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let quote = obj
        .get("quote")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    Some(StudySource {
        digest,
        heading,
        quote,
    })
}

fn parse_tags(val: Option<&Value>) -> Vec<String> {
    match val {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn str_field(item: &StudyItem, key: &str) -> Option<String> {
    item.extra
        .get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

pub fn parse_flashcard_deck(file: &StudyFile) -> Option<FlashcardDeck> {
    if file.schema_version != Some(1) {
        return None;
    }
    let raw_cards = file.cards.as_ref()?;
    let mut cards = Vec::with_capacity(raw_cards.len());
    for item in raw_cards {
        let Some(id) = item.id.as_deref().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let Some(front) = str_field(item, "front").filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let Some(back) = str_field(item, "back").filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        cards.push(FlashcardItem {
            id: id.to_string(),
            front,
            back,
            tags: parse_tags(item.extra.get("tags")),
            source: parse_source(item.extra.get("source")),
            created_at: str_field(item, "created_at"),
        });
    }
    Some(FlashcardDeck {
        course: file.course.clone().unwrap_or_default(),
        generated_at: file
            .extra
            .get("generated_at")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        model: file
            .extra
            .get("model")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        cards,
    })
}

pub fn parse_quiz_pack(file: &StudyFile) -> Option<QuizPack> {
    if file.schema_version != Some(1) {
        return None;
    }
    let raw_questions = file.questions.as_ref()?;
    let mut questions = Vec::with_capacity(raw_questions.len());
    for item in raw_questions {
        let Some(id) = item.id.as_deref().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let Some(prompt) = str_field(item, "prompt").filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let Some(choices) = item
            .extra
            .get("choices")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|c| c.len() >= 2)
        else {
            continue;
        };
        let answer_index = item
            .extra
            .get("answer_index")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .filter(|&i| i < choices.len());
        let Some(answer_index) = answer_index else {
            continue;
        };
        let explanation = str_field(item, "explanation").unwrap_or_default();
        questions.push(QuizQuestion {
            id: id.to_string(),
            prompt,
            choices,
            answer_index,
            explanation,
            tags: parse_tags(item.extra.get("tags")),
            source: parse_source(item.extra.get("source")),
        });
    }
    Some(QuizPack {
        course: file.course.clone().unwrap_or_default(),
        generated_at: file
            .extra
            .get("generated_at")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        model: file
            .extra
            .get("model")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        questions,
    })
}

/// Extract citation failure reasons keyed by item id for a given study file
/// (e.g. `"study/flashcards.json"` or `"study/quiz.json"`).
pub fn parse_citation_failures(file: &StudyFile, target_file: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(entries) = file.extra.get("failures").and_then(Value::as_array) else {
        return map;
    };
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let f = obj.get("file").and_then(Value::as_str).unwrap_or_default();
        if f != target_file {
            continue;
        }
        let Some(id) = obj.get("id").and_then(Value::as_str) else {
            continue;
        };
        let reason = obj
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("Citation could not be verified");
        map.insert(id.to_string(), reason.to_string());
    }
    map
}

// --- Scoping -----------------------------------------------------------------------------------

/// Canonical lecture identifier: strips leading `digests/` (or `<course>/digests/`) and trailing `.md`.
pub fn lecture_id(digest: &str) -> &str {
    let without_ext = digest.strip_suffix(".md").unwrap_or(digest);
    if let Some((_, rest)) = without_ext.rsplit_once("/digests/") {
        rest
    } else if let Some(rest) = without_ext.strip_prefix("digests/") {
        rest
    } else {
        without_ext
    }
}

pub fn in_scope(source: Option<&StudySource>, scope: &BTreeSet<String>) -> bool {
    if scope.is_empty() {
        return true;
    }
    let Some(src) = source else {
        return false;
    };
    let id = lecture_id(&src.digest);
    scope.iter().any(|s| lecture_id(s) == id)
}

pub fn scope_cards(cards: &[FlashcardItem], scope: &BTreeSet<String>) -> Vec<FlashcardItem> {
    if scope.is_empty() {
        return cards.to_vec();
    }
    cards
        .iter()
        .filter(|c| in_scope(c.source.as_ref(), scope))
        .cloned()
        .collect()
}

pub fn scope_questions(questions: &[QuizQuestion], scope: &BTreeSet<String>) -> Vec<QuizQuestion> {
    if scope.is_empty() {
        return questions.to_vec();
    }
    questions
        .iter()
        .filter(|q| in_scope(q.source.as_ref(), scope))
        .cloned()
        .collect()
}

pub fn scope_noun(count: usize) -> String {
    if count == 1 {
        "this lecture".to_string()
    } else {
        format!("these {count} lectures")
    }
}

pub fn scoped_session_key(
    root: &str,
    course: &str,
    kind: &str,
    scope: &BTreeSet<String>,
) -> String {
    if scope.is_empty() {
        format!("{root}\0{course}\0{kind}")
    } else {
        let mut ids: Vec<&str> = scope.iter().map(|s| lecture_id(s)).collect();
        ids.sort_unstable();
        ids.dedup();
        format!("{root}\0{course}\0{kind}\0scope:{}", ids.join(","))
    }
}

/// Format a human-readable source label for `StudySourceChip`.
pub fn format_source_label(source: &StudySource, digests: &[DigestInfo]) -> String {
    let id = lecture_id(&source.digest);
    let doc_label = digests
        .iter()
        .find(|d| lecture_id(&d.path) == id)
        .map(|d| d.title.as_str())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(id);
    if source.heading.is_empty() {
        doc_label.to_string()
    } else {
        format!("{doc_label} · {}", source.heading)
    }
}

/// Canonical digest relative path (`digests/<id>.md`) for navigating to Read.
pub fn source_digest_path(source: &StudySource) -> String {
    let id = lecture_id(&source.digest);
    format!("digests/{id}.md")
}

// --- Flashcard review --------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashcardReview {
    pub cards: Vec<FlashcardItem>,
    pub index: usize,
    pub flipped: bool,
}

impl FlashcardReview {
    pub fn new(cards: Vec<FlashcardItem>, focus_card_id: Option<&str>) -> Self {
        let index = focus_card_id
            .and_then(|id| cards.iter().position(|c| c.id == id))
            .unwrap_or(0);
        Self {
            cards,
            index,
            flipped: false,
        }
    }

    pub fn current(&self) -> Option<&FlashcardItem> {
        self.cards.get(self.index)
    }

    pub fn is_empty(&self) -> bool {
        self.cards.is_empty()
    }

    pub fn flip(&mut self) {
        if !self.cards.is_empty() {
            self.flipped = !self.flipped;
        }
    }

    pub fn next(&mut self) {
        if self.cards.is_empty() {
            return;
        }
        self.index = (self.index + 1) % self.cards.len();
        self.flipped = false;
    }

    pub fn previous(&mut self) {
        if self.cards.is_empty() {
            return;
        }
        self.index = if self.index == 0 {
            self.cards.len() - 1
        } else {
            self.index - 1
        };
        self.flipped = false;
    }

    pub fn requeue_current(&mut self) {
        if self.cards.len() <= 1 {
            self.flipped = false;
            return;
        }
        let card = self.cards.remove(self.index);
        self.cards.push(card);
        if self.index >= self.cards.len() {
            self.index = 0;
        }
        self.flipped = false;
    }

    pub fn drop_current(&mut self) {
        if self.cards.is_empty() {
            return;
        }
        self.cards.remove(self.index);
        if self.cards.is_empty() || self.index >= self.cards.len() {
            self.index = 0;
        }
        self.flipped = false;
    }

    pub fn advance_after_grade(&mut self, mode: DeckMode, grade: FlashcardGrade) {
        match (mode, grade) {
            (_, FlashcardGrade::Again) => self.requeue_current(),
            (DeckMode::Due, FlashcardGrade::Wrong | FlashcardGrade::Mastered) => {
                self.drop_current()
            }
            (DeckMode::Full, FlashcardGrade::Wrong | FlashcardGrade::Mastered) => self.next(),
        }
    }

    /// Fisher-Yates shuffle using a caller-provided seed (e.g. monotonic counter or clock).
    pub fn shuffle(&mut self, mut seed: u64) {
        let len = self.cards.len();
        if len <= 1 {
            self.index = 0;
            self.flipped = false;
            return;
        }
        let before: Vec<String> = self.cards.iter().map(|c| c.id.clone()).collect();
        if seed == 0 {
            seed = 0x9e37_79b9_7f4a_7c15;
        }
        for i in (1..len).rev() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let j = (seed as usize) % (i + 1);
            self.cards.swap(i, j);
        }
        if self
            .cards
            .iter()
            .map(|c| c.id.as_str())
            .eq(before.iter().map(String::as_str))
        {
            self.cards.rotate_left(1);
        }
        self.index = 0;
        self.flipped = false;
    }
}

/// Update `due_ids` optimistically after a grade: `Again` keeps the card due; `Wrong`/`Mastered`
/// remove it from today's due list (matching `applyGradeToDueIds` in `desktop/`).
pub fn apply_grade_to_due_ids(
    due_ids: &[String],
    card_id: &str,
    grade: FlashcardGrade,
) -> Vec<String> {
    match grade {
        FlashcardGrade::Again => {
            if due_ids.iter().any(|id| id == card_id) {
                due_ids.to_vec()
            } else {
                let mut next = due_ids.to_vec();
                next.push(card_id.to_string());
                next
            }
        }
        FlashcardGrade::Wrong | FlashcardGrade::Mastered => due_ids
            .iter()
            .filter(|id| id.as_str() != card_id)
            .cloned()
            .collect(),
    }
}

pub fn filter_due_cards(cards: &[FlashcardItem], due_ids: &[String]) -> Vec<FlashcardItem> {
    let set: HashSet<&str> = due_ids.iter().map(String::as_str).collect();
    cards
        .iter()
        .filter(|c| set.contains(c.id.as_str()))
        .cloned()
        .collect()
}

// --- Quiz review -------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuizReview {
    pub questions: Vec<QuizQuestion>,
    pub index: usize,
    pub selected: Option<usize>,
    pub submitted: bool,
    pub answers: HashMap<String, usize>,
}

impl QuizReview {
    pub fn new(questions: Vec<QuizQuestion>, focus_question_id: Option<&str>) -> Self {
        let index = focus_question_id
            .and_then(|id| questions.iter().position(|q| q.id == id))
            .unwrap_or(0);
        Self {
            questions,
            index,
            selected: None,
            submitted: false,
            answers: HashMap::new(),
        }
    }

    pub fn current(&self) -> Option<&QuizQuestion> {
        self.questions.get(self.index)
    }

    pub fn is_empty(&self) -> bool {
        self.questions.is_empty()
    }

    pub fn select_choice(&mut self, choice: usize) -> bool {
        if self.submitted {
            return false;
        }
        let Some(q) = self.current() else {
            return false;
        };
        if choice >= q.choices.len() {
            return false;
        }
        self.selected = Some(choice);
        true
    }

    /// Submits the currently selected choice. Returns `Some((question_id, correct))` if submitted.
    pub fn submit_choice(&mut self) -> Option<(String, bool)> {
        if self.submitted {
            return None;
        }
        let choice = self.selected?;
        let q = self.current()?.clone();
        self.submitted = true;
        self.answers.insert(q.id.clone(), choice);
        Some((q.id, choice == q.answer_index))
    }

    fn sync_current_from_answers(&mut self) {
        if let Some(q) = self.questions.get(self.index) {
            if let Some(&ans) = self.answers.get(&q.id) {
                self.selected = Some(ans);
                self.submitted = true;
            } else {
                self.selected = None;
                self.submitted = false;
            }
        } else {
            self.selected = None;
            self.submitted = false;
        }
    }

    pub fn next(&mut self) {
        if self.questions.is_empty() {
            return;
        }
        self.index = (self.index + 1) % self.questions.len();
        self.sync_current_from_answers();
    }

    pub fn previous(&mut self) {
        if self.questions.is_empty() {
            return;
        }
        self.index = if self.index == 0 {
            self.questions.len() - 1
        } else {
            self.index - 1
        };
        self.sync_current_from_answers();
    }

    /// Returns `(correct_count, answered_count)` for questions in this quiz session.
    pub fn answered_score(&self) -> (usize, usize) {
        let mut correct = 0;
        let mut total = 0;
        for q in &self.questions {
            if let Some(&ans) = self.answers.get(&q.id) {
                total += 1;
                if ans == q.answer_index {
                    correct += 1;
                }
            }
        }
        (correct, total)
    }
}

// --- In-memory Study Sessions ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedFlashcardSession {
    pub generated_at: Option<String>,
    pub mode: DeckMode,
    pub card_ids: Vec<String>,
    pub index: usize,
    pub flipped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedQuizSession {
    pub generated_at: Option<String>,
    pub question_ids: Vec<String>,
    pub index: usize,
    pub selected: Option<usize>,
    pub submitted: bool,
    pub answers: HashMap<String, usize>,
}

#[derive(Debug, Default, Clone)]
pub struct StudySessionStore {
    flashcards: HashMap<String, SavedFlashcardSession>,
    quizzes: HashMap<String, SavedQuizSession>,
}

impl StudySessionStore {
    pub fn get_flashcards(&self, key: &str) -> Option<&SavedFlashcardSession> {
        self.flashcards.get(key)
    }

    pub fn save_flashcards(
        &mut self,
        key: String,
        generated_at: Option<String>,
        mode: DeckMode,
        review: &FlashcardReview,
    ) {
        self.flashcards.insert(
            key,
            SavedFlashcardSession {
                generated_at,
                mode,
                card_ids: review.cards.iter().map(|c| c.id.clone()).collect(),
                index: review.index,
                flipped: review.flipped,
            },
        );
    }

    pub fn clear_flashcards(&mut self, key: &str) {
        self.flashcards.remove(key);
    }

    /// Resets the unscoped class flashcard session (used by Start review & "Next: <class> · N due").
    pub fn reset_class_deck(&mut self, root: &str, course: &str) {
        let key = scoped_session_key(root, course, "flashcards", &BTreeSet::new());
        self.flashcards.remove(&key);
    }

    pub fn get_quiz(&self, key: &str) -> Option<&SavedQuizSession> {
        self.quizzes.get(key)
    }

    pub fn save_quiz(&mut self, key: String, generated_at: Option<String>, review: &QuizReview) {
        self.quizzes.insert(
            key,
            SavedQuizSession {
                generated_at,
                question_ids: review.questions.iter().map(|q| q.id.clone()).collect(),
                index: review.index,
                selected: review.selected,
                submitted: review.submitted,
                answers: review.answers.clone(),
            },
        );
    }

    pub fn clear_quiz(&mut self, key: &str) {
        self.quizzes.remove(key);
    }
}

/// Restore a saved flashcard session if it matches `generated_at`, intersecting due cards when in
/// `DeckMode::Due`. Returns `None` if no compatible saved session exists.
pub fn restore_flashcards(
    saved: &SavedFlashcardSession,
    generated_at: Option<&str>,
    scoped_cards: &[FlashcardItem],
    due_ids: &[String],
) -> Option<(DeckMode, FlashcardReview)> {
    if saved.generated_at.as_deref() != generated_at {
        return None;
    }
    let by_id: HashMap<&str, &FlashcardItem> =
        scoped_cards.iter().map(|c| (c.id.as_str(), c)).collect();
    let due_set: HashSet<&str> = due_ids.iter().map(String::as_str).collect();

    let mut cards = Vec::new();
    let mut seen = HashSet::new();
    for id in &saved.card_ids {
        let Some(&card) = by_id.get(id.as_str()) else {
            continue;
        };
        if saved.mode == DeckMode::Due && !due_set.contains(id.as_str()) {
            continue;
        }
        if seen.insert(card.id.as_str()) {
            cards.push(card.clone());
        }
    }
    // Append any newly added / newly due cards not in the saved order.
    for card in scoped_cards {
        if saved.mode == DeckMode::Due && !due_set.contains(card.id.as_str()) {
            continue;
        }
        if seen.insert(card.id.as_str()) {
            cards.push(card.clone());
        }
    }

    let index = if cards.is_empty() {
        0
    } else {
        saved.index.min(cards.len() - 1)
    };
    let flipped = if cards.is_empty() {
        false
    } else {
        saved.flipped
    };
    Some((
        saved.mode,
        FlashcardReview {
            cards,
            index,
            flipped,
        },
    ))
}

/// Restore a saved quiz session if it matches `generated_at`.
pub fn restore_quiz(
    saved: &SavedQuizSession,
    generated_at: Option<&str>,
    scoped_questions: &[QuizQuestion],
) -> Option<QuizReview> {
    if saved.generated_at.as_deref() != generated_at {
        return None;
    }
    let by_id: HashMap<&str, &QuizQuestion> = scoped_questions
        .iter()
        .map(|q| (q.id.as_str(), q))
        .collect();
    let mut questions = Vec::new();
    let mut seen = HashSet::new();
    for id in &saved.question_ids {
        if let Some(&q) = by_id.get(id.as_str()) {
            if seen.insert(q.id.as_str()) {
                questions.push(q.clone());
            }
        }
    }
    for q in scoped_questions {
        if seen.insert(q.id.as_str()) {
            questions.push(q.clone());
        }
    }
    let answers: HashMap<String, usize> = saved
        .answers
        .iter()
        .filter(|(k, _)| by_id.contains_key(k.as_str()))
        .map(|(k, &v)| (k.clone(), v))
        .collect();
    let index = if questions.is_empty() {
        0
    } else {
        saved.index.min(questions.len() - 1)
    };
    let (selected, submitted) = if let Some(q) = questions.get(index) {
        if let Some(&ans) = answers.get(&q.id) {
            (Some(ans), true)
        } else {
            (saved.selected.filter(|&c| c < q.choices.len()), false)
        }
    } else {
        (None, false)
    };
    Some(QuizReview {
        questions,
        index,
        selected,
        submitted,
        answers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cards() -> Vec<FlashcardItem> {
        vec![
            FlashcardItem {
                id: "c1".into(),
                front: "Q1".into(),
                back: "A1".into(),
                tags: vec!["bio".into()],
                source: Some(StudySource {
                    digest: "digests/lec1.md".into(),
                    heading: "Cells".into(),
                    quote: None,
                }),
                created_at: None,
            },
            FlashcardItem {
                id: "c2".into(),
                front: "Q2".into(),
                back: "A2".into(),
                tags: vec![],
                source: Some(StudySource {
                    digest: "digests/lec2.md".into(),
                    heading: "Membranes".into(),
                    quote: None,
                }),
                created_at: None,
            },
            FlashcardItem {
                id: "c3".into(),
                front: "Q3".into(),
                back: "A3".into(),
                tags: vec![],
                source: None,
                created_at: None,
            },
        ]
    }

    #[test]
    fn flashcard_review_grading_rules_in_due_and_full_modes() {
        let mut due = FlashcardReview::new(sample_cards(), None);
        due.flip();
        assert!(due.flipped);
        // Again requeues c1 to the end -> c2 is now at index 0.
        due.advance_after_grade(DeckMode::Due, FlashcardGrade::Again);
        assert!(!due.flipped);
        assert_eq!(due.current().unwrap().id, "c2");
        assert_eq!(due.cards.last().unwrap().id, "c1");

        // Wrong in Due drops c2 from today's due queue -> c3 at index 0.
        due.advance_after_grade(DeckMode::Due, FlashcardGrade::Wrong);
        assert_eq!(due.cards.len(), 2);
        assert_eq!(due.current().unwrap().id, "c3");

        // Mastered in Due drops c3 -> c1 left.
        due.advance_after_grade(DeckMode::Due, FlashcardGrade::Mastered);
        assert_eq!(due.cards.len(), 1);
        assert_eq!(due.current().unwrap().id, "c1");

        // Full mode: Wrong and Mastered advance without dropping; Again requeues.
        let mut full = FlashcardReview::new(sample_cards(), None);
        full.advance_after_grade(DeckMode::Full, FlashcardGrade::Mastered);
        assert_eq!(full.cards.len(), 3);
        assert_eq!(full.current().unwrap().id, "c2");
        full.advance_after_grade(DeckMode::Full, FlashcardGrade::Wrong);
        assert_eq!(full.current().unwrap().id, "c3");
    }

    #[test]
    fn scoping_and_session_keys_separate_whole_class_and_scoped() {
        let cards = sample_cards();
        let mut scope = BTreeSet::new();
        scope.insert("digests/lec1.md".to_string());
        let scoped = scope_cards(&cards, &scope);
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].id, "c1");

        let whole_key = scoped_session_key("/lib", "Bio", "flashcards", &BTreeSet::new());
        let scoped_key = scoped_session_key("/lib", "Bio", "flashcards", &scope);
        assert_ne!(whole_key, scoped_key);
    }

    #[test]
    fn due_session_restore_intersects_with_current_due_ids() {
        let cards = sample_cards();
        let saved = SavedFlashcardSession {
            generated_at: Some("2026-01-01".into()),
            mode: DeckMode::Due,
            card_ids: vec!["c2".into(), "c1".into()],
            index: 1,
            flipped: true,
        };
        let due_ids = vec!["c1".into(), "c3".into()];
        let (mode, restored) =
            restore_flashcards(&saved, Some("2026-01-01"), &cards, &due_ids).unwrap();
        assert_eq!(mode, DeckMode::Due);
        let ids: Vec<&str> = restored.cards.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["c1", "c3"]);
        assert_eq!(restored.index, 1);
        assert!(restored.flipped);

        // Stale generated_at invalidates restore.
        assert!(restore_flashcards(&saved, Some("2026-01-02"), &cards, &due_ids).is_none());
    }

    #[test]
    fn quiz_review_select_submit_score_and_navigation() {
        let qs = vec![
            QuizQuestion {
                id: "q1".into(),
                prompt: "P1".into(),
                choices: vec!["A".into(), "B".into(), "C".into(), "D".into()],
                answer_index: 1,
                explanation: "Because B".into(),
                tags: vec![],
                source: None,
            },
            QuizQuestion {
                id: "q2".into(),
                prompt: "P2".into(),
                choices: vec!["A".into(), "B".into(), "C".into(), "D".into()],
                answer_index: 0,
                explanation: "Because A".into(),
                tags: vec![],
                source: None,
            },
        ];
        let mut review = QuizReview::new(qs, None);
        assert!(review.select_choice(1));
        assert_eq!(review.submit_choice(), Some(("q1".into(), true)));
        assert!(!review.select_choice(0)); // locked after submit
        assert_eq!(review.answered_score(), (1, 1));
        review.next();
        assert_eq!(review.index, 1);
        assert!(!review.submitted);
        assert_eq!(review.selected, None);
        review.previous();
        assert_eq!(review.index, 0);
        assert!(review.submitted);
        assert_eq!(review.selected, Some(1));
    }
}
