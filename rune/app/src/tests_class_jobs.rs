//! Tests of the class workspace, its dialogs, Jobs and sync conflicts (P7).

use std::path::PathBuf;
use std::sync::Arc;

use arbor_core::api::jobs::ListJobsArgs;
use arbor_core::events::{CoreEvent, JobId, JobStatus, SyncState, SyncStateRow};
use arbor_core::settings::Appearance;
use rune::Tx;

use crate::backend::{Answers, Backend, CoreBackend, FakeBackend};
use crate::core_support::Setup;
use crate::jobs_model::JobFilter;
use crate::lectures::{filter_lectures, pick_read_target, LectureFilter};
use crate::review::ClashPick;
use crate::route::{ClassTab, Route};
use crate::runtime::{AppEventSink, UiMainThread};
use crate::scenes_class_jobs::{answers, clashes, review_plan};
use crate::state::{LibrarySearchHit, State};
use crate::state_jobs::{FullRunKind, HeldAction};
use crate::ui_state::{UiState, UiStateStore};

const ROOT: &str = "/demo/Knowledge";
const COURSE: &str = "Biology 101";
const KINETICS: &str = "Biology 101/digests/enzyme-kinetics.md";

fn seeded(more: impl FnOnce(&mut Answers)) -> (State, Arc<FakeBackend>) {
    let (mut state, fake) = crate::scenes::seeded_parts(Appearance::Light, |a| {
        answers(a);
        more(a);
    });
    state.open_class_tab(ROOT, COURSE, ClassTab::Overview);
    (state, fake)
}

fn args_of(fake: &FakeBackend, function: &str) -> String {
    let calls = fake.calls_to(function);
    assert_eq!(calls.len(), 1, "{function}");
    calls[0].args.clone()
}

#[test]
fn u2_10_lecture_column_filters_ticks_and_renames() {
    let (mut s, fake) = seeded(|_| {});
    let rows = s.lecture_rows(ROOT, COURSE).unwrap();
    let count = |filter| -> usize {
        let kept = filter_lectures(&rows, filter);
        kept.iter().map(|g| g.lectures.len()).sum()
    };
    assert_eq!(count(LectureFilter::All), 3);
    assert_eq!(count(LectureFilter::Unread), 2);
    assert_eq!(count(LectureFilter::Weak), 1);
    assert_eq!(count(LectureFilter::Due), 2);
    s.set_lecture_filter(ROOT, COURSE, LectureFilter::Weak);
    assert_eq!(s.lecture_filter(ROOT, "Linear Algebra"), LectureFilter::All);

    s.open_rename(ROOT, COURSE, KINETICS, "Enzyme Kinetics");
    s.save_rename();
    assert!(
        s.workspace.rename.is_none(),
        "an unchanged name just closes"
    );
    assert!(fake.calls_to("rename_lecture").is_empty());
}

#[test]
fn u3_6_3_enter_in_rename_saves() {
    let (mut s, fake) = seeded(|_| {});
    s.open_rename(ROOT, COURSE, KINETICS, "Enzyme Kinetics");
    s.workspace.rename.as_mut().unwrap().title = rune::TextEdit::new("  Enzymes  ");
    s.save_rename();
    assert!(args_of(&fake, "rename_lecture").contains("\"Enzymes\""));
    let dialog = s.workspace.rename.as_ref().unwrap();
    assert!(
        dialog.error.is_some() && !dialog.busy,
        "a failure stays open"
    );
}

#[test]
fn u2_11_class_tabs_open_their_screens_and_read_picks_the_last_opened() {
    let (mut s, _) = seeded(|_| {});
    let rows = s.lecture_rows(ROOT, COURSE).unwrap();
    let reading = s.cached_reading_state(ROOT).unwrap();
    let target = pick_read_target(&rows, reading).unwrap();
    assert_eq!(target, "Biology 101/digests/cell-respiration.md");
    assert!(pick_read_target(&[], reading).is_none(), "Read is off");
    s.open_lecture(ROOT, COURSE, target, None);
    assert!(s.read.cached_doc.is_some());
    s.open_class_ask(ROOT, COURSE);
    assert!(
        matches!(&s.route, Route::Class { course, tab: ClassTab::Ask(_), .. } if course == COURSE)
    );
}

#[test]
fn u2_12_ticks_make_the_scope_and_clear() {
    let (mut s, _) = seeded(|_| {});
    s.toggle_ticked(ROOT, COURSE, KINETICS);
    s.toggle_ticked(ROOT, COURSE, "Biology 101/digests/gone.md");
    assert_eq!(
        s.ticked(ROOT, COURSE),
        [KINETICS],
        "only listed lectures count"
    );
    s.open_class_tab(ROOT, COURSE, ClassTab::Map { concept: None });
    assert_eq!(s.ticked(ROOT, COURSE).len(), 1);
    s.set_ticked(ROOT, COURSE, Vec::new());
    assert!(s.ticked(ROOT, COURSE).is_empty());
}

#[test]
fn u2_13_voice_prompt_is_copied_for_the_ticked_lectures() {
    let (mut s, _) = seeded(|_| {});
    s.toggle_ticked(ROOT, COURSE, KINETICS);
    s.copy_voice_prompt(ROOT, COURSE);
    let prompt = s.workspace.pending_copy.clone().unwrap();
    assert!(prompt.contains("Enzyme Kinetics") && !prompt.contains("Membrane Transport"));
    assert!(s.poll_class(&mut Tx::default()));
    assert!(s.workspace.pending_copy.is_none());
}

#[test]
fn u2_14_the_column_becomes_a_sheet_when_narrow() {
    let (mut s, _) = seeded(|_| {});
    let read = ClassTab::Read {
        digest: None,
        heading: None,
        search: None,
    };
    s.window_size = (1100.0, 760.0);
    assert!(s.workspace_narrow(&read) && !s.workspace_narrow(&ClassTab::Overview));
    s.window_size = (680.0, 760.0);
    assert!(s.workspace_narrow(&ClassTab::Overview));
}

#[test]
fn u2_15_add_files_imports_and_reports() {
    let (mut s, fake) = seeded(|a| {
        a.classify_import.returns(Ok(Vec::new()));
        a.import_sources.returns(Ok(vec![]));
    });
    s.add_files(ROOT, COURSE, vec!["/downloads/new.pdf".into()]);
    assert!(s.clash.is_none() && !s.adding_files);
    assert!(args_of(&fake, "import_sources").contains("new.pdf"));
    assert_eq!(s.toasts.last().unwrap().message, "No new files were added.");
}

#[test]
fn u2_18_overview_loads_and_saves_the_exam_date_and_plan_ticks() {
    let (mut s, fake) = seeded(|_| {});
    assert_eq!(
        s.class_overview(ROOT, COURSE).unwrap().unwrap().due.count,
        8
    );
    assert_eq!(s.class_plan(ROOT, COURSE).unwrap().total, 3);
    assert!(s.course_notes(ROOT, COURSE).is_some());
    s.set_exam_date(ROOT, COURSE, None);
    assert!(args_of(&fake, "set_course_meta").contains("exam_date: Some(\"\")"));
    s.toggle_plan_task(ROOT, COURSE, "bbbbbbbbbb", true);
    assert!(args_of(&fake, "study_plan_toggle").contains("done: true"));
}

#[test]
fn u2_23_jobs_filter_select_cancel_and_copy_log() {
    let (mut s, fake) = seeded(|a| a.cancel_job.returns(Ok(())));
    s.navigate(Route::Jobs { job: None });
    assert_eq!(s.visible_jobs().len(), 4);
    assert_eq!(s.selected_job().unwrap().id, "job-4");
    s.select_job("job-3");
    s.set_job_filter(JobFilter::Failed);
    assert_eq!(
        s.selected_job().unwrap().id,
        "job-2",
        "the log is of a listed row"
    );
    s.set_job_filter(JobFilter::All);
    assert_eq!(s.selected_job().unwrap().id, "job-3");
    s.add_live_line("job-3", "live line");
    s.copy_job_log("job-3");
    let log = s.workspace.pending_copy.clone().unwrap();
    assert!(log.contains("Reading 3 lectures") && log.ends_with("live line"));
    s.cancel_job("job-3");
    assert!(args_of(&fake, "cancel_job").contains("job-3"));
}

#[test]
fn u2_24_review_sends_its_ranges_and_held_rows_act() {
    let (mut s, fake) = seeded(|a| {
        a.start_update.returns(Ok(Default::default()));
        a.keep_progress.returns(Ok(()));
        let mut plan = review_plan();
        plan.pending.truncate(3);
        a.plan_update.returns(Ok(plan));
    });
    s.show_review(ROOT, review_plan(), None, "manual");
    assert_eq!(s.review.as_ref().unwrap().sendable(), 2);
    s.review.as_mut().unwrap().rows[1].ranges = rune::TextEdit::new("60");
    assert!(
        !s.review.as_ref().unwrap().can_confirm(),
        "past the last page"
    );
    s.review.as_mut().unwrap().rows[1].ranges = rune::TextEdit::new("2-5");

    let held = format!("{ROOT}/{COURSE}/lecture-02.pdf");
    s.act_on_held_row(&held, HeldAction::KeepProgress);
    assert!(args_of(&fake, "keep_progress").contains("lecture-02.pdf"));
    let review = s.review.as_ref().unwrap();
    assert_eq!(review.rows.len(), 3);
    assert_eq!(
        review.rows[1].ranges.text.to_string(),
        "2-5",
        "typed ranges stay"
    );
    s.confirm_review();
    let sent = args_of(&fake, "start_update");
    assert!(
        sent.contains("lecture-08.pdf") && !sent.contains("lecture-03.pdf"),
        "{sent}"
    );
}

#[test]
fn u3_6_1_range_box_enter_moves_on_then_confirms_and_esc_cancels() {
    let (mut s, fake) = seeded(|_| {});
    s.show_review(ROOT, review_plan(), None, "manual");
    assert_eq!(s.review_range_enter(0), Some(1));
    assert!(fake.calls_to("start_update").is_empty());
    assert_eq!(s.review_range_enter(1), None);
    assert_eq!(fake.calls_to("start_update").len(), 1);
    s.close_review();
    assert!(s.review.is_none());
    assert!(s
        .log_lines
        .iter()
        .any(|l| l.contains("Update cancelled before processing.")));
}

#[test]
fn u2_25_same_name_warns_before_a_replace_and_imports_the_choices() {
    let (mut s, fake) = seeded(|a| {
        a.classify_import.returns(Ok(clashes()));
        a.import_sources.returns(Ok(Vec::new()));
    });
    let picked: Vec<String> = clashes().into_iter().map(|c| c.path).collect();
    s.add_files(ROOT, COURSE, picked.clone());
    let dialog = s.clash.as_mut().unwrap();
    dialog.picks.insert(picked[1].clone(), ClashPick::Replace);
    s.confirm_clash();
    assert!(s.clash.as_ref().unwrap().confirming);
    assert!(fake.calls_to("import_sources").is_empty());
    s.confirm_clash();
    assert!(s.clash.is_none());
    let sent = args_of(&fake, "import_sources");
    assert!(
        sent.contains("Replace") && sent.contains("Update"),
        "{sent}"
    );
}

#[test]
fn build_full_asks_then_starts_a_thorough_run() {
    let (mut s, fake) = seeded(|a| a.start_study_job.returns(Ok("job-9".into())));
    s.open_build_full(ROOT, COURSE, FullRunKind::Quiz);
    assert!(fake.calls_to("start_study_job").is_empty());
    s.confirm_build_full();
    let sent = args_of(&fake, "start_study_job");
    assert!(
        sent.contains("\"quiz\"") && sent.contains("thorough: Some(true)"),
        "{sent}"
    );
    assert!(s.build_full.is_none());
}

#[test]
fn u2_7_sync_conflict_opens_resolves_each_file_and_continues() {
    let (mut s, fake) = seeded(|_| {});
    s.apply_event(CoreEvent::SyncState(SyncStateRow {
        root: PathBuf::from(ROOT),
        state: SyncState::Conflict,
        running: 0,
    }));
    assert_eq!(s.conflicted_roots, [ROOT]);
    let edit = &mut s.conflict.as_mut().unwrap().edit;
    *edit = rune::TextEdit::new("both");
    s.resolve_conflict("edit");
    assert!(args_of(&fake, "sync_resolve").contains("both"));
    assert!(s.conflict.as_ref().unwrap().error.is_some());
    s.continue_sync();
    assert_eq!(fake.calls_to("sync_continue").len(), 1);
}

#[test]
fn u2_7_a_sync_can_be_aborted() {
    let (mut s, _) = seeded(|a| {
        a.sync_abort.returns(Ok(serde_json::from_str(
            r#"{"ok":true,"action":"aborted"}"#,
        )
        .unwrap()))
    });
    s.conflicted_roots.push(ROOT.into());
    s.open_conflict(ROOT);
    s.abort_sync();
    assert!(s.conflict.is_none() && s.conflicted_roots.is_empty());
}

#[test]
fn u5_1_job_lines_reach_the_log_and_events_open_dialogs() {
    let (mut s, _) = seeded(|_| {});
    s.add_live_line("job-3", "one");
    s.navigate(Route::Jobs {
        job: Some("job-3".into()),
    });
    let log = s.job_log("job-3");
    assert_eq!(log.len(), 3, "stored lines take over from the live ones");
    s.apply_event(CoreEvent::ReviewNeeded {
        root: PathBuf::from(ROOT),
        course: COURSE.into(),
        plan: review_plan(),
    });
    assert!(s.review.is_some());
}

#[test]
fn replace_on_a_held_row_asks_then_resets_that_lecture() {
    let (mut s, fake) = seeded(|_| {});
    s.show_review(ROOT, review_plan(), None, "manual");
    s.ask_replace(&format!("{ROOT}/{COURSE}/lecture-03.pdf"));
    let target = s.review.as_ref().unwrap().replace.clone().unwrap();
    assert_eq!(target.digest, "digests/enzyme-kinetics.md");
    assert!(fake.calls_to("replace_lecture").is_empty());
    s.confirm_replace();
    assert!(args_of(&fake, "replace_lecture").contains("digests/enzyme-kinetics.md"));
}

#[test]
fn read_returns_to_the_lecture_opened_last() {
    let (mut s, _) = seeded(|_| {});
    assert_ne!(s.read_target(ROOT, COURSE).unwrap(), KINETICS);
    s.open_lecture(ROOT, COURSE, KINETICS.into(), None);
    s.open_class_tab(ROOT, COURSE, ClassTab::Overview);
    assert_eq!(s.read_target(ROOT, COURSE).unwrap(), KINETICS);
}

#[test]
fn a_replace_forgets_the_reading_marks_of_its_lecture_and_an_import_keeps_them() {
    let (mut s, _) = seeded(|a| {
        a.read_reading_state.returns(Ok(Default::default()));
        a.classify_import.returns(Ok(Vec::new()));
        a.import_sources.returns(Ok(vec!["new.pdf".into()]));
        let done = serde_json::json!({"digest_file": "digests/enzyme-kinetics.md", "removed": {"cards": 0, "questions": 0, "nodes": 0, "progress": 0}});
        a.replace_lecture
            .returns(Ok(serde_json::from_value(done).unwrap()));
    });
    let other = "Biology 101/digests/membranes.md";
    for digest in [KINETICS, other] {
        let key = format!("{ROOT}::{digest}");
        s.read.last_saved_fraction.insert(key, 0.8);
    }
    s.read.pending_reading_save = Some((ROOT.into(), KINETICS.into(), 0.9));
    s.add_files(ROOT, COURSE, vec!["/downloads/new.pdf".into()]);
    assert_eq!(s.saved_reading_fraction(ROOT, KINETICS), 0.8);
    assert!(s.read.pending_reading_save.is_some());

    s.show_review(ROOT, review_plan(), None, "manual");
    s.ask_replace(&format!("{ROOT}/{COURSE}/lecture-03.pdf"));
    s.confirm_replace();
    assert_eq!(s.saved_reading_fraction(ROOT, KINETICS), 0.0);
    assert!(s.read.pending_reading_save.is_none());
    assert_eq!(s.saved_reading_fraction(ROOT, other), 0.8);
}

#[test]
fn changed_files_bring_the_course_notes_again() {
    let (mut s, fake) = seeded(|_| {});
    let before = fake.calls_to("read_markdown").len();
    s.apply_event(CoreEvent::FilesChanged {
        root: PathBuf::from(ROOT),
    });
    assert_eq!(fake.calls_to("read_markdown").len(), before + 1);
}

#[test]
fn a_finished_job_drops_its_live_lines() {
    let (mut s, _) = seeded(|_| {});
    s.add_live_line("job-3", "one");
    s.apply_event(CoreEvent::JobFinished {
        job: JobId("job-3".into()),
        status: JobStatus::Succeeded,
        summary: String::new(),
        operation: "flashcards".into(),
        root: PathBuf::from(ROOT),
        course: Some(COURSE.into()),
    });
    assert!(s.jobs.live_lines.is_empty());
}

#[test]
fn a_search_hit_makes_its_library_the_active_one() {
    let (mut s, fake) = seeded(|a| {
        a.save_settings.returns(Ok(()));
        a.start_folder_watch.returns(Ok(()));
    });
    let other = "/demo/Other";
    s.search.hits = vec![LibrarySearchHit {
        root: other.into(),
        library_name: "Other".into(),
        hit: serde_json::from_value(serde_json::json!({
            "course": "Algebra", "path": "Algebra/digests/rank.md", "kind": "digest",
            "title": "Rank", "snippet": ""
        }))
        .unwrap(),
    }];
    s.activate_search_hit_at(0);
    assert!(matches!(&s.route, Route::Class { root, .. } if root == other));
    assert!(args_of(&fake, "save_settings").contains("/demo/Other"));
}

fn core_state(run: &crate::core_support::Running) -> State {
    State::with_backend(
        Arc::new(CoreBackend::new(Arc::clone(&run.core))),
        Some(Arc::clone(&run.core)),
        AppEventSink::new(),
        UiMainThread::new(),
        UiStateStore::memory(UiState::default()),
    )
}

/// Applies background answers until `done`, or fails after ten seconds.
fn settle(state: &mut State, done: impl Fn(&State) -> bool) {
    for _ in 0..400 {
        state.drain_landings();
        if done(state) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("the answer never came");
}

#[test]
fn core_backend_class_workspace_on_scratch_library() {
    let run = Setup::new().start();
    let root = run.scratch.dir.path().join("class-lib");
    let digests = root.join("Bio 101/digests");
    std::fs::create_dir_all(&digests).unwrap();
    std::fs::write(digests.join("lec-01.md"), "# Cell Cycle\n\nText.\n").unwrap();
    let root = root.display().to_string();
    let mut state = core_state(&run);
    state.open_class_tab(&root, "Bio 101", ClassTab::Overview);
    settle(&mut state, |s| s.lecture_rows(&root, "Bio 101").is_some());
    let rows = state.lecture_rows(&root, "Bio 101").unwrap();
    assert_eq!(rows[0].lectures[0].digest, "Bio 101/digests/lec-01.md");
}

#[test]
fn core_backend_jobs_on_scratch_library() {
    let run = Setup::new().start();
    let root = run.scratch.dir.path().join("jobs-lib");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.display().to_string();
    let mut state = core_state(&run);
    state.activate_knowledge_root(&root).unwrap();
    state.navigate(Route::Jobs { job: None });
    settle(&mut state, |s| s.job_list().is_some());
    assert_eq!(state.job_list(), Some(Ok(&[][..])));
    let backend = CoreBackend::new(Arc::clone(&run.core));
    assert!(backend
        .list_jobs(ListJobsArgs { root, limit: None })
        .unwrap()
        .is_empty());
}
