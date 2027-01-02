//! Scenes of the class workspace, its dialogs, Jobs and the sync conflict (P7).

use arbor_core::api::courses::ImportCheck;
use arbor_core::api::digests::{DigestInfo, ReadingEntry};
use arbor_core::api::providers::UsageLimits;
use arbor_core::api::study::{PlanStatus, StudyProgress};
use arbor_core::api::sync::SyncConflict;
use arbor_core::events::UpdatePlan;
use arbor_core::job_rows::{JobEventRow, JobSummary};
use arbor_core::settings::Appearance;
use chrono::NaiveDate;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::backend::Answers;
use crate::route::{ClassTab, Route};
use crate::scenes::seeded_with;
use crate::state::{LiveJob, State};
use crate::state_jobs::FullRunKind;

const ROOT: &str = "/demo/Knowledge";
const COURSE: &str = "Biology 101";

fn from<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("scene data")
}

fn lecture(slug: &str, title: &str, unit: &str, date: &str) -> DigestInfo {
    DigestInfo {
        path: format!("{COURSE}/digests/{slug}.md"),
        title: title.into(),
        date: date.into(),
        unit: Some(unit.into()),
        source_path: Some(format!("{COURSE}/{slug}.pdf")),
    }
}

fn digest_stats() -> Value {
    json!({"digests": {
        "digests/cell-respiration.md": {"cards": 20, "due": 3, "mastered": 18, "mastery": 0.9,
            "quiz_correct": 4, "quiz_wrong": 1, "card_correct": 10, "card_wrong": 2},
        "digests/enzyme-kinetics.md": {"cards": 12, "due": 5, "mastered": 5, "mastery": 0.42,
            "quiz_correct": 1, "quiz_wrong": 4, "card_correct": 3, "card_wrong": 4}
    }})
}

fn class_progress() -> Value {
    json!({
        "due": {"due_ids": ["a", "b", "c", "d", "e", "f", "g", "h"], "count": 8, "deck_count": 32},
        "weak": {"topics": [
            {"kind": "digest", "label": "Michaelis–Menten constant", "digest": "digests/enzyme-kinetics.md",
                "heading": "Km", "wrong": 4, "correct": 5, "wrong_rate": 0.44},
            {"kind": "digest", "label": "Proton gradient", "digest": "digests/cell-respiration.md",
                "wrong": 2, "correct": 3, "wrong_rate": 0.4}
        ]},
        "recommend": {"items": [
            {"kind": "due_cards", "label": "Review 8 due cards", "view": "cards", "count": 8},
            {"kind": "unreviewed_digest", "label": "Read membranes", "view": "notes",
                "digest": "digests/membranes.md"}
        ]}
    })
}

fn job(id: &str, status: &str, skill: Option<&str>, start: &str, end: Option<&str>) -> JobSummary {
    let failed = status == "failed";
    JobSummary {
        id: id.into(),
        status: status.into(),
        trigger_kind: if skill.is_some() { "study" } else { "manual" }.into(),
        skill: skill.map(Into::into),
        model_id: Some("gpt-5.4".into()),
        started_at: start.into(),
        finished_at: end.map(Into::into),
        error_summary: failed.then(|| "The provider is signed out".into()),
        exit_code: None,
        course: Some(COURSE.into()),
        digests: None,
    }
}

pub(crate) fn answers(a: &mut Answers) {
    a.list_digests.answers(|args| {
        Ok(match args.course.as_str() {
            COURSE => vec![
                lecture(
                    "cell-respiration",
                    "Cellular Respiration",
                    "Unit 2",
                    "2026-11-05",
                ),
                lecture("enzyme-kinetics", "Enzyme Kinetics", "Unit 2", "2026-11-06"),
                lecture("membranes", "Membrane Transport", "Unit 1", "2026-10-20"),
            ],
            _ => Vec::new(),
        })
    });
    let entry = ReadingEntry {
        fraction: 1.0,
        read: true,
        last_opened: "2026-11-06T20:15:00Z".into(),
    };
    let path = format!("{COURSE}/digests/cell-respiration.md");
    a.read_reading_state.returns(Ok([(path, entry)].into()));
    a.study_progress.answers(|args| {
        Ok(match args.action.as_str() {
            "digest-stats" => StudyProgress::DigestStats(from(digest_stats())),
            "overview" => StudyProgress::Overview(from(class_progress())),
            _ => StudyProgress::Stats(from(json!({
                "quiz": {"this_week": {"correct": 18, "total": 22}, "last_week": {"correct": 14, "total": 20}},
                "cards": {"this_week": {"correct": 30, "total": 40}, "last_week": {"correct": 20, "total": 30}}
            }))),
        })
    });
    a.study_plan_status.returns(Ok(from::<PlanStatus>(json!({
    "done": 1, "total": 3, "tasks": [
        {"id": "aaaaaaaaaa", "text": "Re-read Membrane Transport", "done": true},
        {"id": "bbbbbbbbbb", "text": "Drill enzyme kinetics", "done": false},
        {"id": "cccccccccc", "text": "Sit one practice quiz", "done": false}
    ]}))));
    a.read_markdown.returns(Ok(
        "# Biology 101\n\nHow cells make and spend **energy**.\n\n## Themes\n\n- Gradients do work\n- Enzymes set the pace\n".into(),
    ));
    a.list_jobs.returns(Ok(vec![
        job(
            "job-4",
            "queued",
            Some("quiz"),
            "2026-11-06T17:31:00Z",
            None,
        ),
        job(
            "job-3",
            "running",
            Some("flashcards"),
            "2026-11-06T17:30:00Z",
            None,
        ),
        job(
            "job-2",
            "failed",
            None,
            "2026-11-05T17:10:00Z",
            Some("2026-11-05T17:10:20Z"),
        ),
        job(
            "job-1",
            "succeeded",
            None,
            "2026-11-04T17:00:00Z",
            Some("2026-11-04T17:06:00Z"),
        ),
    ]));
    let line = |line: &str| JobEventRow {
        line: line.into(),
        created_at: "2026-11-06T17:30:05Z".into(),
    };
    a.get_job_events.returns(Ok(vec![
        line("Started: flashcards for Biology 101"),
        line("Reading 3 lectures"),
        line("Cards for Cellular Respiration: 20"),
    ]));
    a.read_provider_usage.returns(Ok(from::<UsageLimits>(json!({
        "checked_at": "2026-11-06T17:00:00Z",
        "windows": [{"id": "w", "kind": "weekly", "label": "weekly limit", "used_percent": 36.0}]
    }))));
    a.read_sync_conflict.returns(Ok(from::<SyncConflict>(json!({
        "strategy": "rebase", "upstream": "origin/main", "branch": "main", "files": [
            {"path": "Biology 101/digests/enzyme-kinetics.md",
                "mine": "# Enzyme Kinetics\n\nKm is the substrate level at half Vmax.\n",
                "theirs": "# Enzyme Kinetics\n\nKm is where the rate is half of Vmax.\n"},
            {"path": "Biology 101/diagram.png", "binary": true}
        ]
    }))));
}

fn seed(state: &mut State, appearance: Appearance) {
    *state = seeded_with(appearance, answers);
    state.system_dark = appearance == Appearance::Dark;
    state.today_override = NaiveDate::from_ymd_opt(2026, 11, 7);
}

fn overview_in(state: &mut State, appearance: Appearance) {
    seed(state, appearance);
    state.open_class_tab(ROOT, COURSE, ClassTab::Overview);
}

pub fn class_selection(state: &mut State) {
    overview_in(state, Appearance::Light);
    for slug in ["cell-respiration", "enzyme-kinetics"] {
        state.toggle_ticked(ROOT, COURSE, &format!("{COURSE}/digests/{slug}.md"));
    }
}

pub fn class_narrow(state: &mut State) {
    overview_in(state, Appearance::Light);
    state.window_size = (680.0, 720.0);
    state.workspace.sheet_open = true;
}

pub fn rename_lecture(state: &mut State) {
    overview_in(state, Appearance::Light);
    let digest = format!("{COURSE}/digests/membranes.md");
    state.open_rename(ROOT, COURSE, &digest, "Membrane Transport");
}

fn jobs_in(state: &mut State, appearance: Appearance) {
    seed(state, appearance);
    state.live_jobs.push(LiveJob {
        id: "job-3".into(),
        root: ROOT.into(),
        course: Some(COURSE.into()),
        kind: "flashcards".into(),
        queued: false,
        step: None,
        completed: Some(2),
        total: Some(3),
    });
    state.navigate(Route::Jobs {
        job: Some("job-3".into()),
    });
}

pub(crate) fn review_plan() -> UpdatePlan {
    let file = |name: &str, extra: Value| {
        let mut row = json!({
            "path": format!("{ROOT}/{COURSE}/{name}"), "course": COURSE, "source_type": "pdf",
            "page_count": 48, "suggested_ranges": [], "alignment_status": "ok",
            "previously_digested": false
        });
        row.as_object_mut()
            .expect("an object")
            .extend(extra.as_object().expect("an object").clone());
        row
    };
    from(json!({"pending": [
        file("lecture-08.pdf", json!({"suggested_ranges": [[1, 24], [30, 48]]})),
        file("lecture-09.pdf", json!({})),
        file("lecture-03.pdf", json!({"content_status": "different", "previously_digested": true, "lecture_count": 1})),
        file("lecture-02.pdf", json!({"replace_pending": true, "previously_digested": true, "lecture_count": 1}))
    ]}))
}

pub fn update_review(state: &mut State) {
    overview_in(state, Appearance::Light);
    state.show_review(ROOT, review_plan(), None, "manual");
}

pub fn update_review_replace(state: &mut State) {
    update_review(state);
    if let Some(dialog) = state.review.as_mut() {
        dialog.replace = Some(crate::state_jobs::ReplaceTarget {
            path: format!("{ROOT}/{COURSE}/lecture-03.pdf"),
            course: COURSE.into(),
            digest: "digests/enzyme-kinetics.md".into(),
            title: "Enzyme Kinetics".into(),
        });
    }
}

pub(crate) fn clashes() -> Vec<ImportCheck> {
    from(json!([
        {"path": "/downloads/lecture-01.pdf", "name": "lecture-01.pdf", "clash": true, "status": "contains_old",
            "old_pages": 40, "new_pages": 52,
            "lectures": [{"digest_file": "digests/membranes.md", "title": "Membrane Transport"}]},
        {"path": "/downloads/lecture-03.pdf", "name": "lecture-03.pdf", "clash": true, "status": "different",
            "old_pages": 48, "new_pages": 31,
            "lectures": [{"digest_file": "digests/enzyme-kinetics.md", "title": "Enzyme Kinetics"}]}
    ]))
}

pub fn same_name(state: &mut State) {
    *state = seeded_with(Appearance::Light, |a| {
        answers(a);
        a.classify_import.returns(Ok(clashes()));
    });
    state.today_override = NaiveDate::from_ymd_opt(2026, 11, 7);
    state.open_class_tab(ROOT, COURSE, ClassTab::Overview);
    let picked = clashes().into_iter().map(|c| c.path).collect();
    state.add_files(ROOT, COURSE, picked);
}

pub fn same_name_replace(state: &mut State) {
    same_name(state);
    if let Some(dialog) = state.clash.as_mut() {
        let pick = crate::review::ClashPick::Replace;
        dialog
            .picks
            .insert("/downloads/lecture-03.pdf".into(), pick);
    }
    state.confirm_clash();
}

pub fn build_full(state: &mut State) {
    overview_in(state, Appearance::Light);
    let cards = ClassTab::Cards {
        card: None,
        new_deck: false,
    };
    state.open_class_tab(ROOT, COURSE, cards);
    state.open_build_full(ROOT, COURSE, FullRunKind::Deck);
}

pub fn sync_conflict_banner(state: &mut State) {
    overview_in(state, Appearance::Light);
    state.conflicted_roots.push(ROOT.into());
}

pub fn sync_conflict(state: &mut State) {
    sync_conflict_banner(state);
    state.open_conflict(ROOT);
}

pub fn overview(state: &mut State) {
    overview_in(state, Appearance::Light);
}

pub fn overview_dark(state: &mut State) {
    overview_in(state, Appearance::Dark);
}

pub fn jobs(state: &mut State) {
    jobs_in(state, Appearance::Light);
}

pub fn jobs_dark(state: &mut State) {
    jobs_in(state, Appearance::Dark);
}
