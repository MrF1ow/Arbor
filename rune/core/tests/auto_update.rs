//! What Core does by itself when files appear in the active library, with no window: a watch
//! report or an Add files import asks for a plan, and the plan starts the Update or opens the
//! review. The worker is a stand-in that answers `plan-update` with the plan in a file, writes down
//! each call, and holds a plan or an Update until the test lets it go.
//!
//! Events are ordered with pipes the stand-in writes to and reads from, and with
//! `Core::wait_follow_ups_settled`, which answers once the follow-up thread has looked at
//! everything handed to it and no plan or naming call is out: a test that shows something was not
//! done waits for that, not for a pause.

mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use arbor_core::api::courses::{import_sources, ImportSourcesArgs};
use arbor_core::api::lectures::{apply_auto_names, ApplyAutoNamesArgs, AutoNamesResult};
use arbor_core::events::{CoreEvent, JobStatus, JobTrigger, WorkerEvent};
use arbor_core::{ApiError, Core, ErrorKind, Timings};
use common::library_in;
use common::standin::Fifo;
use core_support::{
    edit, job_ended, list, make_repository, submit_update, switch_to, until, Running, Setup,
    NOTHING, WAIT,
};
use serde_json::{json, Value};

const ME: &str = "me@x.org";

/// Every call is written to `calls`. A plan waits at `pstarted`/`pgo` when `hold-plan` is there (the
/// first one only: the file is taken away), a naming call at `nstarted`/`ngo` with `hold-names` and a sign-in check at
/// `cstarted`/`cgo` with `hold-check`. `signed-out` makes the sign-in check say no. The plan is what `plan.json` holds; the naming's answer is what
/// `stdout-names` holds.
const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth)
    if mv "$here/hold-check" "$here/held-check" 2>/dev/null; then printf x > 'PIPES/cstarted'; read -r _ < 'PIPES/cgo'; fi
    if [ -e "$here/signed-out" ]; then echo '{"authenticated":false,"reason":"out"}'; else echo '{"authenticated":true,"reason":""}'; fi ;;
  plan-update)
    if mv "$here/hold-plan" "$here/held-plan" 2>/dev/null; then printf x > 'PIPES/pstarted'; read -r _ < 'PIPES/pgo'; fi
    if [ -e "$here/plan.json" ]; then cat "$here/plan.json"; else echo '{"pending":[],"synthesis_pending":[]}'; fi ;;
  update)
    echo '{"type":"run_started"}'
    if [ -e "$here/hold-update" ]; then printf x > 'PIPES/ustarted'; read -r _ < 'PIPES/ugo'; fi
    echo '{"type":"run_done"}' ;;
  generate)
    echo '{"type":"run_started"}'
    echo '{"type":"run_done"}' ;;
  apply-auto-names)
    if [ -e "$here/move-names" ]; then mv "$3/Bio/a.pdf" "$3/Bio/Cells.pdf"; fi
    if [ -e "$here/refuse-names" ]; then echo "Couldn't name Bio/a.pdf: it has no title." >&2; exit 1; fi
    if mv "$here/hold-names" "$here/held-names" 2>/dev/null; then printf x > 'PIPES/nstarted'; read -r _ < 'PIPES/ngo'; fi
    if [ -e "$here/stdout-names" ]; then cat "$here/stdout-names"; else echo '[]'; fi ;;
esac
"#;

/// What a test chooses about the library and the settings.
struct Choice {
    auto_update: bool,
    watch_enabled: bool,
    model: Option<&'static str>,
    role: Option<&'static str>,
    watch_ignore: Duration,
    /// The longest any call of the worker may take, for a test that ends one at its deadline.
    deadline_cap: Option<Duration>,
    /// How long a quit waits for calls and jobs before it stops the workers, when not the short
    /// default.
    quit_grace: Option<Duration>,
}

impl Default for Choice {
    fn default() -> Choice {
        Choice {
            auto_update: true,
            watch_enabled: true,
            model: Some("m1"),
            role: None,
            // Long: no test waits for it unless it is about it.
            watch_ignore: Duration::from_secs(3600),
            deadline_cap: None,
            quit_grace: None,
        }
    }
}

struct Rig {
    run: Running,
    root: PathBuf,
    pstarted: Fifo,
    pgo: Fifo,
    nstarted: Fifo,
    ngo: Fifo,
    cstarted: Fifo,
    cgo: Fifo,
    ustarted: Fifo,
    ugo: Fifo,
}

fn put(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A library with the classes Bio and Chem, one lecture in Bio with its source, and the user as
/// `role` in it (none: a library nobody shares).
fn library(root: &Path, choice: &Choice) {
    make_repository(root, Some(ME));
    put(root, "Bio/digests/a.md", "# Cells\n");
    put(root, "Bio/a.pdf", "pdf");
    put(
        root,
        "Bio/arbor-course.json",
        &json!({"version": 1, "records": [{"digest_file": "digests/a.md", "source_path": "Bio/a.pdf"}]})
            .to_string(),
    );
    put(root, "Chem/digests/c.md", "# Atoms\n");
    put(
        root,
        ".arbor/settings.json",
        &json!({
            "auto_update": choice.auto_update,
            "watch_enabled": choice.watch_enabled,
            "auto_generate": {"flashcards": false, "quiz": false},
        })
        .to_string(),
    );
    if let Some(role) = choice.role {
        let members = json!([{"email": "o@x.org", "role": "owner"}, {"email": ME, "role": role}]);
        put(
            root,
            ".arbor/library.json",
            &json!({"name": "S", "created_by": "o@x.org", "members": members}).to_string(),
        );
    }
}

fn start(choice: Choice) -> Rig {
    start_with(choice, |_, _| {})
}

/// [`start`], with `change` given the setup and the library's folder before the Core starts.
fn start_with(choice: Choice, change: impl FnOnce(&mut Setup, &Path)) -> Rig {
    let setup = Setup::new();
    let pipes = setup.scratch.dir.path().join("pipes");
    let fifos = [
        "pstarted", "pgo", "nstarted", "ngo", "cstarted", "cgo", "ustarted", "ugo",
    ]
    .map(|name| Fifo::new(&pipes, name));
    let (mut setup, root) = setup.with_library("lib", true);
    setup.worker = WORKER.replace("PIPES", &pipes.to_string_lossy());
    setup.auth_refresh = Some(Duration::from_secs(3600));
    setup.deadline_cap = choice.deadline_cap;
    setup.quit_grace = choice.quit_grace;
    setup.timings = Some(Timings {
        watch_ignore: choice.watch_ignore,
        ..Timings::fast()
    });
    {
        let settings = setup.settings.as_mut().unwrap();
        settings.provider_id = "claude".into();
        settings.model_id = choice.model.map(str::to_string);
    }
    library(&root, &choice);
    change(&mut setup, &root);
    let run = setup.start();
    run.events.wait_until("the first sign-in look", |events| {
        events
            .iter()
            .any(|event| matches!(event, CoreEvent::AuthChanged { .. }))
    });
    let [pstarted, pgo, nstarted, ngo, cstarted, cgo, ustarted, ugo] = fifos;
    Rig {
        run,
        root,
        pstarted,
        pgo,
        nstarted,
        ngo,
        cstarted,
        cgo,
        ustarted,
        ugo,
    }
}

/// One pending row of a plan.
fn row(path: &str, course: &str) -> Value {
    json!({
        "path": path, "course": course, "source_type": "pdf", "page_count": 9,
        "suggested_ranges": [[1, 3]], "alignment_status": "new", "previously_digested": false,
        "content_status": null,
    })
}

fn different(path: &str, course: &str) -> Value {
    let mut row = row(path, course);
    row["content_status"] = json!("different");
    row
}

fn replace_pending(path: &str, course: &str) -> Value {
    let mut row = row(path, course);
    row["replace_pending"] = json!(true);
    row
}

impl Rig {
    fn core(&self) -> &Core {
        &self.run.core
    }

    fn plan(&self, rows: &[Value], owed: &[&str]) {
        fs::write(
            self.run.scratch.root.join("plan.json"),
            json!({"pending": rows, "synthesis_pending": owed}).to_string(),
        )
        .unwrap();
    }

    fn mark(&self, name: &str) {
        fs::write(self.run.scratch.root.join(name), "").unwrap();
    }

    fn settle(&self) {
        assert!(
            self.core().wait_follow_ups_settled(WAIT),
            "the follow-up thread never caught up"
        );
    }

    /// The folder watch reports a change, and the report has reached the sink once this returns.
    fn report(&self, relative: &str) {
        let before = self.reports();
        self.run
            .write_and_report(&self.root, relative, "# changed\n");
        self.run
            .events
            .wait_until("the watch's report", |events| reports_in(events) > before);
    }

    fn reports(&self) -> usize {
        reports_in(&self.run.events.all())
    }

    fn plans(&self) -> usize {
        self.run.calls_to("plan-update").len()
    }

    fn lines(&self) -> Vec<String> {
        lines_in(&self.run.events.all())
    }

    fn reviews(&self) -> Vec<(String, Vec<String>)> {
        reviews_in(&self.run.events.all())
    }

    fn updates(&self) -> Vec<(String, JobTrigger)> {
        updates_in(&self.run.events.all())
    }

    /// An Add files import of a new file into Bio.
    fn import(&self) {
        let dir = self.run.scratch.dir.path().join("picked");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("new.pdf");
        fs::write(&file, b"%PDF-1.4 new").unwrap();
        import_sources(
            self.core(),
            ImportSourcesArgs {
                root: self.root.to_string_lossy().into_owned(),
                course: "Bio".into(),
                paths: vec![file.to_string_lossy().into_owned()],
                subfolder: None,
                choices: None,
            },
        )
        .unwrap();
    }

    fn name_sources(&self) {
        apply_auto_names(
            self.core(),
            ApplyAutoNamesArgs {
                root: self.root.to_string_lossy().into_owned(),
            },
        )
        .unwrap();
    }

    fn will_move(&self) {
        fs::write(
            self.run.scratch.root.join("stdout-names"),
            r#"[{"from":"Bio/a-2.pdf","to":"Bio/Cells.pdf"}]"#,
        )
        .unwrap();
    }
}

fn reports_in(events: &[CoreEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, CoreEvent::FilesChanged { .. }))
        .count()
}

fn lines_in(events: &[CoreEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            CoreEvent::FollowUpLog { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

/// Each `ReviewNeeded`: its class and the paths of its rows.
fn reviews_in(events: &[CoreEvent]) -> Vec<(String, Vec<String>)> {
    events
        .iter()
        .filter_map(|event| match event {
            CoreEvent::ReviewNeeded { course, plan, .. } => Some((
                course.clone(),
                plan.pending.iter().map(|row| row.path.clone()).collect(),
            )),
            _ => None,
        })
        .collect()
}

/// The class and trigger of each Update job that started.
fn updates_in(events: &[CoreEvent]) -> Vec<(String, JobTrigger)> {
    events
        .iter()
        .filter_map(|event| match event {
            CoreEvent::JobStarted(start) if start.kind == "update" => {
                Some((start.course.clone().unwrap_or_default(), start.trigger))
            }
            _ => None,
        })
        .collect()
}

const DETECTED_3: &str = "Folder watch detected 3 file(s) to process.";

fn three_rows() -> Vec<Value> {
    vec![
        row("Bio/a2.pdf", "Bio"),
        row("Bio/b.pdf", "Bio"),
        row("Chem/c.pdf", "Chem"),
    ]
}

#[test]
fn a_watch_report_starts_an_update_for_each_class_with_rows_when_auto_update_is_on() {
    let rig = start(Choice::default());
    rig.plan(&three_rows(), &[]);
    rig.report("Bio/new.pdf");
    rig.run
        .events
        .wait_until("both Updates", |events| updates_in(events).len() == 2);
    rig.settle();
    // The two jobs run side by side: which one's start is told first is not decided.
    let mut started = rig.updates();
    started.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        started,
        [
            ("Bio".to_string(), JobTrigger::Watch),
            ("Chem".to_string(), JobTrigger::Watch)
        ]
    );
    assert_eq!(rig.reviews(), vec![]);
    assert_eq!(rig.lines(), [DETECTED_3]);
    // The sign-in check of the start came on top of the first look.
    assert_eq!(rig.run.calls_to("check-auth").len(), 2);
}

#[test]
fn with_auto_update_off_each_class_with_rows_gets_a_review_and_nothing_starts() {
    let rig = start(Choice {
        auto_update: false,
        ..Choice::default()
    });
    rig.plan(&three_rows(), &[]);
    rig.report("Bio/new.pdf");
    rig.run
        .events
        .wait_until("both reviews", |events| reviews_in(events).len() == 2);
    rig.settle();
    assert_eq!(
        rig.reviews(),
        [
            (
                "Bio".to_string(),
                vec!["Bio/a2.pdf".to_string(), "Bio/b.pdf".to_string()]
            ),
            ("Chem".to_string(), vec!["Chem/c.pdf".to_string()]),
        ]
    );
    assert_eq!(
        rig.lines(),
        [
            DETECTED_3,
            "Review the detected files and Confirm when ready."
        ]
    );
    assert_eq!(rig.updates(), vec![]);
    assert_eq!(rig.run.calls_to("update").len(), 0);
}

#[test]
fn rows_that_need_a_choice_go_to_the_review_and_the_others_start() {
    let rig = start(Choice::default());
    rig.plan(
        &[
            row("Bio/a2.pdf", "Bio"),
            different("Bio/b.pdf", "Bio"),
            replace_pending("Chem/c.pdf", "Chem"),
        ],
        &[],
    );
    rig.report("Bio/new.pdf");
    rig.run
        .events
        .wait_until("the Update and the review of both classes", |events| {
            reviews_in(events).len() == 2 && updates_in(events).len() == 1
        });
    rig.settle();
    assert_eq!(
        rig.updates(),
        [("Bio".to_string(), JobTrigger::Watch)],
        "only Bio had a row an Update takes"
    );
    assert_eq!(
        rig.reviews(),
        [
            ("Bio".to_string(), vec!["Bio/b.pdf".to_string()]),
            ("Chem".to_string(), vec!["Chem/c.pdf".to_string()]),
        ]
    );
    assert_eq!(
        rig.lines(),
        [
            "Folder watch detected 3 file(s) to process.",
            "Review the files that need your choice."
        ]
    );
}

#[test]
fn only_rows_that_need_a_choice_open_the_review_and_start_nothing() {
    let rig = start(Choice::default());
    rig.plan(&[different("Bio/b.pdf", "Bio")], &[]);
    rig.report("Bio/new.pdf");
    rig.run
        .events
        .wait_until("the review", |events| reviews_in(events).len() == 1);
    rig.settle();
    assert_eq!(rig.updates(), vec![]);
    assert_eq!(rig.run.calls_to("update").len(), 0);
    assert_eq!(
        rig.lines(),
        [
            "Folder watch detected 1 file(s) to process.",
            "Review the files that need your choice."
        ]
    );
}

#[test]
fn work_that_is_owed_counts_as_something_to_start_while_the_rows_go_to_the_review() {
    let rig = start(Choice::default());
    rig.plan(&[different("Bio/b.pdf", "Bio")], &["Bio"]);
    rig.report("Bio/new.pdf");
    rig.run
        .events
        .wait_until("the Update and the review", |events| {
            updates_in(events).len() == 1 && reviews_in(events).len() == 1
        });
    rig.settle();
    assert_eq!(rig.updates(), [("Bio".to_string(), JobTrigger::Watch)]);
    // The review of the class carries the work it owes.
    let owed: Vec<Vec<String>> = rig
        .run
        .events
        .all()
        .iter()
        .filter_map(|event| match event {
            CoreEvent::ReviewNeeded { plan, .. } => Some(plan.synthesis_pending.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(owed, [vec!["Bio".to_string()]]);
}

#[test]
fn nothing_pending_starts_nothing_and_only_an_import_says_so() {
    let rig = start(Choice::default());
    rig.report("Bio/new.pdf");
    rig.settle();
    assert_eq!(rig.plans(), 1);
    assert_eq!(
        rig.lines(),
        Vec::<String>::new(),
        "a watch report is silent"
    );
    rig.import();
    rig.run
        .events
        .wait_until("the import's line", |events| !lines_in(events).is_empty());
    rig.settle();
    assert_eq!(rig.plans(), 2);
    assert_eq!(rig.lines(), ["Nothing to process"]);
    assert_eq!(rig.updates(), vec![]);
    assert_eq!(rig.reviews(), vec![]);
}

#[test]
fn a_provider_that_is_signed_out_sends_the_whole_plan_to_the_review_with_the_waiting_line() {
    let rig = start(Choice::default());
    rig.mark("signed-out");
    rig.plan(
        &[row("Bio/a2.pdf", "Bio"), different("Chem/c.pdf", "Chem")],
        &[],
    );
    rig.report("Bio/new.pdf");
    rig.run
        .events
        .wait_until("the review of both classes", |events| {
            reviews_in(events).len() == 2
        });
    rig.settle();
    assert_eq!(rig.updates(), vec![]);
    assert_eq!(rig.run.calls_to("update").len(), 0);
    assert_eq!(
        rig.reviews(),
        [
            ("Bio".to_string(), vec!["Bio/a2.pdf".to_string()]),
            ("Chem".to_string(), vec!["Chem/c.pdf".to_string()]),
        ]
    );
    let waiting = "Auto-update waiting for Claude auth. Review and Confirm when ready. \
                   Claude is not authenticated: out";
    assert_eq!(
        rig.lines(),
        ["Folder watch detected 2 file(s) to process.", waiting]
    );
    // The line is in the log file too.
    assert!(rig.run.log().contains(waiting));
}

#[test]
fn no_model_sends_the_whole_plan_to_the_review_and_says_nothing_of_it() {
    let rig = start(Choice {
        model: None,
        ..Choice::default()
    });
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.report("Bio/new.pdf");
    rig.run
        .events
        .wait_until("the review", |events| reviews_in(events).len() == 1);
    rig.settle();
    assert_eq!(rig.updates(), vec![]);
    assert_eq!(rig.lines(), ["Folder watch detected 1 file(s) to process."]);
}

#[test]
fn a_viewer_gets_no_plan_no_job_and_no_review_and_the_owner_of_the_same_library_does() {
    let rig = start(Choice {
        role: Some("viewer"),
        ..Choice::default()
    });
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.report("Bio/new.pdf");
    rig.import();
    rig.settle();
    assert_eq!(rig.plans(), 0, "plan_update is not asked for a viewer");
    assert_eq!(rig.updates(), vec![]);
    assert_eq!(rig.reviews(), vec![]);
    assert_eq!(rig.lines(), Vec::<String>::new());
    drop(rig);
    let rig = start(Choice {
        role: Some("editor"),
        ..Choice::default()
    });
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.report("Bio/new.pdf");
    rig.run
        .events
        .wait_until("the Update", |events| updates_in(events).len() == 1);
}

#[test]
fn a_report_needs_watch_enabled_and_an_import_does_not() {
    let rig = start(Choice {
        watch_enabled: false,
        auto_update: false,
        ..Choice::default()
    });
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.report("Bio/new.pdf");
    rig.settle();
    assert_eq!(rig.reviews(), vec![]);
    assert_eq!(rig.lines(), Vec::<String>::new());
    rig.import();
    rig.run
        .events
        .wait_until("the review", |events| reviews_in(events).len() == 1);
    rig.settle();
    assert_eq!(
        rig.lines(),
        [
            "Added files. 1 file(s) to process.",
            "Review the detected files and Confirm when ready."
        ]
    );
}

#[test]
fn an_import_starts_the_update_with_the_manual_trigger() {
    let rig = start(Choice::default());
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.import();
    rig.run
        .events
        .wait_until("the Update", |events| updates_in(events).len() == 1);
    rig.settle();
    assert_eq!(rig.updates(), [("Bio".to_string(), JobTrigger::Manual)]);
    assert_eq!(rig.lines(), ["Added files. 1 file(s) to process."]);
}

#[test]
fn a_plan_that_fails_says_so_in_the_activity_log_and_only_its_kind_in_the_log_file() {
    let rig = start(Choice::default());
    // Not JSON: the worker's answer can't be read.
    fs::write(
        rig.run.scratch.root.join("plan.json"),
        "secret-name.pdf: no",
    )
    .unwrap();
    rig.report("Bio/new.pdf");
    rig.run
        .events
        .wait_until("the line", |events| !lines_in(events).is_empty());
    rig.settle();
    let lines = rig.lines();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("Watch plan failed: "), "{lines:?}");
    let log = rig.run.log();
    assert!(!log.contains("secret-name.pdf"), "{log}");
    assert!(log.contains("the auto-update's plan failed"), "{log}");
}

#[test]
fn reports_that_come_while_a_plan_is_out_are_one_more_plan_and_not_one_each() {
    let rig = start(Choice::default());
    rig.mark("hold-plan");
    rig.plan(&[], &[]);
    rig.report("Bio/one.pdf");
    rig.pstarted.wait(WAIT);
    // Three more reports while the first plan waits.
    for name in ["two.pdf", "three.pdf", "four.pdf"] {
        rig.report(&format!("Bio/{name}"));
    }
    rig.pgo.signal(WAIT);
    rig.settle();
    assert_eq!(
        rig.plans(),
        2,
        "the first, and one for the three that waited"
    );
}

#[test]
fn a_plan_that_is_out_when_its_library_leaves_the_settings_starts_nothing_and_says_nothing() {
    let rig = start(Choice::default());
    rig.mark("hold-plan");
    rig.plan(&[row("Bio/a.pdf", "Bio")], &[]);
    rig.report("Bio/one.pdf");
    rig.pstarted.wait(WAIT);
    // The library is taken out of the settings, and another is the active one, while the plan
    // is out.
    let other = common::library_in(&rig.run.scratch, "other");
    library(&other, &Choice::default());
    let path = rig.root.to_string_lossy().into_owned();
    let other_path = other.to_string_lossy().into_owned();
    core_support::edit(rig.core(), |settings| {
        core_support::list(settings, &other, true);
        settings.knowledge_roots.retain(|entry| entry.path != path);
    })
    .unwrap();
    assert_eq!(
        rig.core().settings().unwrap().active_root.as_deref(),
        Some(other_path.as_str())
    );
    rig.pgo.signal(WAIT);
    rig.settle();
    assert_eq!(rig.plans(), 1, "the plan that was out");
    assert_eq!(rig.updates(), vec![]);
    assert_eq!(rig.reviews(), vec![]);
    assert_eq!(rig.lines(), Vec::<String>::new());
    assert_eq!(rig.run.calls_to("update").len(), 0);
}

#[test]
fn what_a_library_wanted_behind_a_plan_that_was_out_is_forgotten_when_it_left_the_settings() {
    let rig = start(Choice::default());
    rig.mark("hold-plan");
    rig.plan(&[], &[]);
    rig.report("Bio/one.pdf");
    rig.pstarted.wait(WAIT);
    // A second report comes behind the plan that is out: one more plan is wanted.
    rig.report("Bio/two.pdf");
    assert!(
        rig.core().wait_follow_ups_looked_at(WAIT),
        "the follow-up thread never caught up"
    );
    // The library leaves the settings and comes back as the active one while the first plan is out:
    // what it wanted before it left is not planned for the library that came back.
    let other = common::library_in(&rig.run.scratch, "other");
    library(&other, &Choice::default());
    let path = rig.root.to_string_lossy().into_owned();
    core_support::edit(rig.core(), |settings| {
        core_support::list(settings, &other, true);
        settings.knowledge_roots.retain(|entry| entry.path != path);
    })
    .unwrap();
    assert!(
        rig.core().wait_follow_ups_looked_at(WAIT),
        "the follow-up thread never caught up"
    );
    core_support::edit(rig.core(), |settings| {
        core_support::list(settings, &rig.root, true)
    })
    .unwrap();
    rig.pgo.signal(WAIT);
    rig.settle();
    assert_eq!(
        rig.plans(),
        1,
        "a plan was made for what the library wanted before it left"
    );
}

#[test]
fn reports_that_wait_behind_a_busy_thread_are_one_plan() {
    let rig = start(Choice {
        // The Update that ends below makes its follow-up wait for a sign-in check.
        auto_update: true,
        ..Choice::default()
    });
    // The follow-up thread is held in the handling of a job's end: flashcards are on and the
    // sign-in check of their start waits for the test.
    fs::write(
        rig.root.join(".arbor/settings.json"),
        json!({
            "auto_update": true, "watch_enabled": true,
            "auto_generate": {"flashcards": true, "quiz": false},
        })
        .to_string(),
    )
    .unwrap();
    rig.mark("hold-check");
    rig.plan(&[], &[]);
    let id = core_support::submit_update(rig.core(), &rig.root, "Bio", 1);
    rig.run.events.wait_until("the Update to end", |events| {
        core_support::job_ended(events, &id)
    });
    // The thread is inside the handling of the job's end: the check of the flashcards' start is held.
    rig.cstarted.wait(WAIT);
    for name in ["one.pdf", "two.pdf", "three.pdf"] {
        rig.report(&format!("Bio/{name}"));
    }
    assert_eq!(rig.plans(), 0, "the thread is busy: no plan yet");
    rig.cgo.signal(WAIT);
    rig.settle();
    assert_eq!(rig.plans(), 1, "the three reports are one plan");
}

// --- the window of Core's own file moves ---------------------------------------------------------

#[test]
fn a_report_inside_the_window_of_a_move_starts_no_plan_and_still_reaches_the_sink() {
    let rig = start(Choice::default());
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.will_move();
    rig.name_sources();
    assert!(rig.core().watch_window_open(&rig.root));
    let before = rig.reports();
    rig.report("Bio/moved.pdf");
    rig.settle();
    assert_eq!(rig.reports(), before + 1, "the app still hears of it");
    assert_eq!(rig.plans(), 0, "and no plan is made");
    assert_eq!(rig.updates(), vec![]);
}

#[test]
fn an_import_opens_the_window_too_and_its_own_plan_is_not_held_back_by_it() {
    let rig = start(Choice::default());
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.import();
    rig.run
        .events
        .wait_until("the Update", |events| updates_in(events).len() == 1);
    assert!(rig.core().watch_window_open(&rig.root));
    // The report the import's own file makes is not believed.
    rig.report("Bio/new.pdf");
    rig.settle();
    assert_eq!(rig.plans(), 1, "only the import's plan");
}

#[test]
fn a_report_after_the_window_has_ended_is_planned() {
    let rig = start(Choice {
        watch_ignore: Duration::from_millis(100),
        ..Choice::default()
    });
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.will_move();
    rig.name_sources();
    assert!(
        until(WAIT, || !rig.core().watch_window_open(&rig.root)),
        "the window never ended"
    );
    rig.report("Bio/new.pdf");
    rig.run
        .events
        .wait_until("the Update", |events| updates_in(events).len() == 1);
    assert_eq!(rig.updates(), [("Bio".to_string(), JobTrigger::Watch)]);
}

#[test]
fn an_auto_name_that_moved_nothing_takes_its_own_window_back() {
    let rig = start(Choice::default());
    rig.name_sources();
    assert!(
        !rig.core().watch_window_open(&rig.root),
        "nothing moved: the window is back"
    );
    rig.will_move();
    rig.name_sources();
    assert!(rig.core().watch_window_open(&rig.root), "a move keeps it");
}

#[test]
fn a_window_stays_open_for_as_long_as_its_call_goes_on_whatever_the_span_is() {
    // A span that has run out as soon as it starts: only the call keeps the library inside the
    // window, and only until it ends.
    let rig = start(Choice {
        watch_ignore: Duration::ZERO,
        ..Choice::default()
    });
    rig.will_move();
    rig.mark("hold-names");
    let calling = {
        let core = rig.run.core.clone();
        let root = rig.root.to_string_lossy().into_owned();
        std::thread::spawn(move || apply_auto_names(&core, ApplyAutoNamesArgs { root }))
    };
    rig.nstarted.wait(WAIT);
    assert!(
        rig.core().watch_window_open(&rig.root),
        "the call is still going on"
    );
    rig.ngo.signal(WAIT);
    calling.join().unwrap().unwrap();
    assert!(
        !rig.core().watch_window_open(&rig.root),
        "nothing is left once the call and its span have ended"
    );
}

// --- a call that ends in an error: whose moves are still on their way -----------------------------

impl Rig {
    fn name_sources_result(&self) -> Result<AutoNamesResult, ApiError> {
        apply_auto_names(
            self.core(),
            ApplyAutoNamesArgs {
                root: self.root.to_string_lossy().into_owned(),
            },
        )
    }

    /// What the watch makes of the report of a file at `relative`: no plan, and no Update.
    fn assert_report_is_not_believed(&self, relative: &str) {
        let plans = self.plans();
        self.report(relative);
        self.settle();
        assert_eq!(
            self.plans(),
            plans,
            "a report inside the window is not planned"
        );
        assert_eq!(self.updates(), vec![]);
    }
}

#[test]
fn an_auto_name_that_moved_a_file_and_answered_unreadably_keeps_its_window() {
    let rig = start(Choice::default());
    rig.plan(&[row("Bio/Cells.pdf", "Bio")], &[]);
    rig.mark("move-names");
    fs::write(
        rig.run.scratch.root.join("stdout-names"),
        "{\"from\":\"x\"}\n",
    )
    .unwrap();

    let error = rig.name_sources_result().unwrap_err();

    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        rig.root.join("Bio/Cells.pdf").exists(),
        "the worker moved the file"
    );
    assert!(
        rig.core().watch_window_open(&rig.root),
        "the move may have been made: its report is Core's own"
    );
    rig.assert_report_is_not_believed("Bio/Cells.pdf");
}

#[test]
fn an_auto_name_whose_worker_is_ended_at_its_deadline_after_a_move_keeps_its_window() {
    let rig = start(Choice {
        deadline_cap: Some(Duration::from_secs(2)),
        ..Choice::default()
    });
    rig.plan(&[row("Bio/Cells.pdf", "Bio")], &[]);
    rig.mark("move-names");
    // The worker moves the file, says so, and waits for a signal that never comes.
    rig.mark("hold-names");

    let error = rig.name_sources_result().unwrap_err();

    assert_eq!(error.kind, ErrorKind::Io, "{error:?}");
    assert!(
        rig.root.join("Bio/Cells.pdf").exists(),
        "the worker moved the file"
    );
    assert!(
        rig.core().watch_window_open(&rig.root),
        "the call ended with an error after a move"
    );
    rig.assert_report_is_not_believed("Bio/Cells.pdf");
}

#[test]
fn an_auto_name_the_worker_refused_with_nothing_moved_takes_its_window_back() {
    let rig = start(Choice::default());
    rig.mark("refuse-names");

    let error = rig.name_sources_result().unwrap_err();

    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(error.message, "Couldn't name Bio/a.pdf: it has no title.");
    assert!(
        !rig.core().watch_window_open(&rig.root),
        "nothing moved: a file the user adds now is theirs"
    );
}

#[test]
fn an_auto_name_refused_to_a_viewer_opens_no_window_and_asks_the_worker_nothing() {
    let rig = start(Choice {
        role: Some("viewer"),
        ..Choice::default()
    });
    rig.mark("move-names");

    let error = rig.name_sources_result().unwrap_err();

    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(!rig.core().watch_window_open(&rig.root));
    assert!(!rig.root.join("Bio/Cells.pdf").exists());
    assert_eq!(rig.run.calls_to("apply-auto-names"), Vec::<String>::new());
}

#[test]
fn an_auto_name_the_library_kept_out_takes_its_window_back() {
    let rig = start(Choice::default());
    rig.mark("hold-update");
    let job = submit_update(rig.core(), &rig.root, "Bio", 1);
    rig.ustarted.wait(WAIT);
    // Core's own naming at start has been answered by now.
    rig.settle();
    let asked = rig.run.calls_to("apply-auto-names").len();

    let done = rig.name_sources_result().unwrap();

    assert_eq!(done, AutoNamesResult::default(), "a job runs");
    assert_eq!(
        rig.run.calls_to("apply-auto-names").len(),
        asked,
        "nothing was asked of the worker"
    );
    assert!(
        !rig.core().watch_window_open(&rig.root),
        "the call moved nothing: the window is back"
    );
    rig.ugo.signal(WAIT);
    rig.run
        .events
        .wait_until("the job to end", |events| job_ended(events, &job));
}

// --- a start that waits for its sign-in check while the user changes library or setting ---------

impl Rig {
    /// Rewrites the library's own settings, as the user's Settings screen does.
    fn set_library(&self, auto_update: bool, watch_enabled: bool) {
        put(
            &self.root,
            ".arbor/settings.json",
            &json!({
                "auto_update": auto_update,
                "watch_enabled": watch_enabled,
                "auto_generate": {"flashcards": false, "quiz": false},
            })
            .to_string(),
        );
    }

    /// A watch report makes a plan with one row, and the start of its Update waits for its
    /// sign-in check. Returns the lines said until then.
    fn plan_waiting_for_its_sign_in_check(&self) -> Vec<String> {
        self.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
        self.mark("hold-check");
        self.report("Bio/a2.pdf");
        self.cstarted.wait(WAIT);
        self.lines()
    }

    /// The Update that waited is let go, and everything it was going to do has been done or won't be.
    fn let_the_check_go(&self) {
        self.cgo.signal(WAIT);
        self.settle();
        assert!(self.core().runner().wait_idle(WAIT));
    }

    fn assert_nothing_was_started_or_asked_for(&self, said_before: Vec<String>) {
        assert_eq!(self.updates(), vec![]);
        assert_eq!(self.run.calls_to("update").len(), 0);
        assert_eq!(self.reviews(), vec![]);
        assert_eq!(
            self.lines(),
            said_before,
            "a start that was withdrawn says nothing"
        );
    }
}

#[test]
fn an_update_that_waits_for_its_sign_in_check_is_not_started_after_the_user_switches_library() {
    let rig = start(Choice::default());
    let said = rig.plan_waiting_for_its_sign_in_check();
    let other = library_in(&rig.run.scratch, "other");
    library(&other, &Choice::default());
    edit(rig.core(), |settings| list(settings, &other, false)).unwrap();
    switch_to(rig.core(), &other).unwrap();
    rig.let_the_check_go();
    rig.assert_nothing_was_started_or_asked_for(said);
}

const REVIEW_LINE: &str = "Review the detected files and Confirm when ready.";

#[test]
fn an_update_that_waits_for_its_sign_in_check_opens_the_review_when_auto_update_goes_off() {
    let rig = start(Choice::default());
    let mut said = rig.plan_waiting_for_its_sign_in_check();
    rig.set_library(false, true);
    rig.let_the_check_go();
    // The plan is judged by the settings as they are now: with auto-update off it is the user's to
    // review, as for a plan made after the switch.
    assert_eq!(rig.updates(), vec![]);
    assert_eq!(rig.run.calls_to("update").len(), 0);
    assert_eq!(
        rig.reviews(),
        [("Bio".to_string(), vec!["Bio/a2.pdf".to_string()])]
    );
    said.push(REVIEW_LINE.to_string());
    assert_eq!(rig.lines(), said);
}

#[test]
fn every_row_of_the_plan_is_in_the_review_once_by_class_when_auto_update_goes_off_meanwhile() {
    let rig = start(Choice::default());
    rig.plan(
        &[
            row("Bio/a2.pdf", "Bio"),
            different("Bio/b.pdf", "Bio"),
            replace_pending("Chem/c.pdf", "Chem"),
            row("Chem/d.pdf", "Chem"),
        ],
        &[],
    );
    rig.mark("hold-check");
    rig.report("Bio/a2.pdf");
    rig.cstarted.wait(WAIT);
    rig.set_library(false, true);
    rig.let_the_check_go();
    assert_eq!(rig.updates(), vec![]);
    assert_eq!(rig.run.calls_to("update").len(), 0);
    assert_eq!(
        rig.reviews(),
        [
            (
                "Bio".to_string(),
                vec!["Bio/a2.pdf".to_string(), "Bio/b.pdf".to_string()]
            ),
            (
                "Chem".to_string(),
                vec!["Chem/c.pdf".to_string(), "Chem/d.pdf".to_string()]
            ),
        ]
    );
    assert_eq!(
        rig.lines(),
        ["Folder watch detected 4 file(s) to process.", REVIEW_LINE]
    );
}

#[test]
fn an_import_s_plan_opens_the_review_when_auto_update_and_the_watch_go_off_meanwhile() {
    let rig = start(Choice::default());
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.mark("hold-check");
    rig.import();
    rig.cstarted.wait(WAIT);
    // An import needs no watch, so the review still opens.
    rig.set_library(false, false);
    rig.let_the_check_go();
    assert_eq!(rig.updates(), vec![]);
    assert_eq!(
        rig.reviews(),
        [("Bio".to_string(), vec!["Bio/a2.pdf".to_string()])]
    );
    assert_eq!(
        rig.lines(),
        ["Added files. 1 file(s) to process.", REVIEW_LINE]
    );
}

#[test]
fn a_watch_report_s_plan_opens_no_review_when_the_watch_goes_off_with_auto_update() {
    let rig = start(Choice::default());
    let said = rig.plan_waiting_for_its_sign_in_check();
    rig.set_library(false, false);
    rig.let_the_check_go();
    rig.assert_nothing_was_started_or_asked_for(said);
}

#[test]
fn an_update_a_watch_report_asked_for_is_not_started_after_the_watch_goes_off() {
    let rig = start(Choice::default());
    let said = rig.plan_waiting_for_its_sign_in_check();
    rig.set_library(true, false);
    rig.let_the_check_go();
    rig.assert_nothing_was_started_or_asked_for(said);
}

#[test]
fn an_update_that_waited_for_its_sign_in_check_starts_when_nothing_changed() {
    let rig = start(Choice::default());
    rig.plan_waiting_for_its_sign_in_check();
    rig.let_the_check_go();
    rig.run
        .events
        .wait_until("the Update", |events| updates_in(events).len() == 1);
    assert_eq!(rig.updates(), [("Bio".to_string(), JobTrigger::Watch)]);
}

#[test]
fn an_update_an_import_asked_for_is_still_started_after_the_watch_goes_off() {
    let rig = start(Choice::default());
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.mark("hold-check");
    rig.import();
    rig.cstarted.wait(WAIT);
    // An import needs no watch: turning it off while the start waits changes nothing for it.
    rig.set_library(true, false);
    rig.let_the_check_go();
    rig.run
        .events
        .wait_until("the Update", |events| updates_in(events).len() == 1);
    assert_eq!(rig.updates(), [("Bio".to_string(), JobTrigger::Manual)]);
}

#[test]
fn an_update_that_waits_for_its_sign_in_check_is_not_started_when_the_settings_can_t_be_read() {
    let rig = start(Choice::default());
    let said = rig.plan_waiting_for_its_sign_in_check();
    put(&rig.root, ".arbor/settings.json", "{ not json");
    rig.let_the_check_go();
    rig.assert_nothing_was_started_or_asked_for(said);
}

// --- a watch job that waits for its class while a start waits for its sign-in check -------------

impl Rig {
    fn unmark(&self, name: &str) {
        fs::remove_file(self.run.scratch.root.join(name)).unwrap();
    }

    /// The user's own Update of Bio runs, and a watch report's Update of Bio waits behind it.
    /// Returns the id of the user's Update.
    fn a_watch_job_waits_behind_an_update(&self) -> String {
        self.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
        self.mark("hold-update");
        let own = submit_update(self.core(), &self.root, "Bio", 1);
        self.ustarted.wait(WAIT);
        // Only this Update is held: the watch job runs straight on when its turn comes.
        self.unmark("hold-update");
        self.report("Bio/a2.pdf");
        self.run
            .events
            .wait_until("the watch job to wait", |events| {
                watch_jobs_queued(events) == 1
            });
        self.settle();
        own
    }

    /// A second watch report, whose start waits for its sign-in check.
    fn a_second_report_waits_for_its_sign_in_check(&self) {
        self.mark("hold-check");
        self.report("Bio/b.pdf");
        self.cstarted.wait(WAIT);
    }

    /// The sign-in check is let go and the follow-up thread has handled what came of it. The
    /// user's Update still runs, so the library is not idle.
    fn the_check_goes(&self) {
        self.cgo.signal(WAIT);
        self.settle();
    }

    /// The user's Update ends and so does everything behind it.
    fn the_updates_end(&self, own: &str) {
        self.ugo.signal(WAIT);
        self.run
            .events
            .wait_until("the Update to end", |events| job_ended(events, own));
        assert!(self.core().runner().wait_idle(WAIT));
    }
}

fn watch_jobs_queued(events: &[CoreEvent]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(event, CoreEvent::JobQueued(start)
                if start.kind == "update" && start.trigger == JobTrigger::Watch)
        })
        .count()
}

/// The lines of the library's own log that say a watch job took more files.
fn already_queued_lines(events: &[CoreEvent]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(event, CoreEvent::Progress {
                job: None,
                line: WorkerEvent::Other(Value::String(line)),
                ..
            } if line.contains("already queued"))
        })
        .count()
}

#[test]
fn the_files_of_a_second_report_join_the_waiting_watch_job_when_nothing_changed() {
    let rig = start(Choice::default());
    let own = rig.a_watch_job_waits_behind_an_update();
    rig.a_second_report_waits_for_its_sign_in_check();
    rig.the_check_goes();
    let events = rig.run.events.all();
    assert_eq!(already_queued_lines(&events), 1);
    assert_eq!(watch_jobs_queued(&events), 1, "no job of its own");
    rig.the_updates_end(&own);
}

#[test]
fn the_files_of_a_second_report_do_not_join_the_waiting_watch_job_after_the_watch_goes_off() {
    let rig = start(Choice::default());
    let own = rig.a_watch_job_waits_behind_an_update();
    let said = rig.lines();
    rig.a_second_report_waits_for_its_sign_in_check();
    rig.set_library(true, false);
    rig.the_check_goes();
    let events = rig.run.events.all();
    assert_eq!(already_queued_lines(&events), 0);
    assert_eq!(watch_jobs_queued(&events), 1, "no job of its own");
    assert_eq!(rig.reviews(), vec![]);
    // Only the second report's own line is new.
    assert_eq!(rig.lines().len(), said.len() + 1);
    rig.the_updates_end(&own);
}

#[test]
fn the_files_of_a_second_report_do_not_join_the_waiting_watch_job_after_the_user_switches_library()
{
    let rig = start(Choice::default());
    let own = rig.a_watch_job_waits_behind_an_update();
    rig.a_second_report_waits_for_its_sign_in_check();
    let other = library_in(&rig.run.scratch, "other");
    library(&other, &Choice::default());
    edit(rig.core(), |settings| list(settings, &other, false)).unwrap();
    switch_to(rig.core(), &other).unwrap();
    rig.the_check_goes();
    let events = rig.run.events.all();
    assert_eq!(already_queued_lines(&events), 0);
    assert_eq!(watch_jobs_queued(&events), 1, "no job of its own");
    assert_eq!(rig.reviews(), vec![]);
    rig.the_updates_end(&own);
}

#[test]
fn the_files_of_a_second_report_do_not_join_the_waiting_watch_job_after_auto_update_goes_off_and_the_review_opens(
) {
    let rig = start(Choice::default());
    let own = rig.a_watch_job_waits_behind_an_update();
    rig.a_second_report_waits_for_its_sign_in_check();
    rig.set_library(false, true);
    rig.the_check_goes();
    let events = rig.run.events.all();
    assert_eq!(already_queued_lines(&events), 0);
    assert_eq!(
        rig.reviews(),
        [("Bio".to_string(), vec!["Bio/a2.pdf".to_string()])]
    );
    rig.the_updates_end(&own);
}

#[test]
fn files_that_joined_a_waiting_watch_job_are_not_in_the_review_when_auto_update_goes_off_before_the_next_class(
) {
    let rig = start(Choice::default());
    let own = rig.a_watch_job_waits_behind_an_update();
    rig.plan(&[row("Bio/b.pdf", "Bio"), row("Chem/c.pdf", "Chem")], &[]);
    // Auto-update goes off as soon as Bio's files have joined, before Chem is asked for.
    let root = rig.root.clone();
    rig.run.events.on_event(move |event| {
        if already_queued_lines(std::slice::from_ref(event)) == 1 {
            put(
                &root,
                ".arbor/settings.json",
                &json!({"auto_update": false, "watch_enabled": true}).to_string(),
            );
        }
    });
    rig.report("Bio/b.pdf");
    rig.settle();
    let events = rig.run.events.all();
    assert_eq!(already_queued_lines(&events), 1);
    assert_eq!(watch_jobs_queued(&events), 1, "no job for Chem");
    // A review with Bio's files in it could be confirmed, and they would be paid for twice.
    assert_eq!(rig.reviews(), vec![]);
    rig.the_updates_end(&own);
}

// --- a quit begins while a start waits for its sign-in check or for its last look ----------------

fn jobs_ended_in(events: &[CoreEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, CoreEvent::JobFinished { .. }))
        .count()
}

const LONG_GRACE: Duration = Duration::from_secs(3600);

/// What the log file says of a start that was withdrawn before its job was made.
const WITHDRAWN_LINE: &str = "an auto-update's start was withdrawn before its job was made";

/// A call held in Core, so that the grace of a quit stays open, with the worker alive, until the
/// test lets it go.
struct HeldCall {
    release: mpsc::Sender<()>,
    call: arbor_core::calls::Call<()>,
}

impl HeldCall {
    fn end(self) {
        self.release.send(()).unwrap();
        assert_eq!(self.call.wait(), Ok(()));
    }
}

impl Rig {
    fn hold_a_call(&self) -> HeldCall {
        let (began, began_rx) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let call = self.core().call("held", arbor_core::How::own(), move || {
            began.send(()).unwrap();
            let _ = released.recv();
            Ok(())
        });
        began_rx.recv_timeout(WAIT).unwrap();
        HeldCall { release, call }
    }

    fn long_grace() -> Choice {
        Choice {
            quit_grace: Some(LONG_GRACE),
            ..Choice::default()
        }
    }

    /// The start has been turned away while the quit's grace is still open, its helper has been
    /// through everything it does after that, and Core has shut down: nothing is out that could
    /// still say or start something. `seen` is the event that shows the turning away (it is waited
    /// for before the grace is let end, so a start that is slow is not refused by the workers
    /// having been closed instead) and `shown` is whether it has happened. A start the quit itself
    /// refuses leaves no line and no event of its own; there the last thing of it that shows is
    /// the end of its sign-in check, after which only the refusal is left to do.
    fn the_start_is_over(&self, held: HeldCall, seen: &str, shown: impl Fn() -> bool) {
        assert!(until(WAIT, shown), "{seen} was never seen");
        // What the helper does after that is a few steps: this is the window in which a review or a
        // job would show, with the grace still open and the worker alive.
        std::thread::sleep(NOTHING);
        held.end();
        self.core().shutdown();
        assert!(self.core().runner().wait_idle(WAIT));
        std::thread::sleep(NOTHING);
    }

    /// The line of a start that was withdrawn before its job was made is in the log file.
    fn start_withdrawn(&self) -> bool {
        self.run.log().contains(WITHDRAWN_LINE)
    }

    /// No child of Core is alive: the sign-in check that held the start has ended.
    fn no_child_is_alive(&self) -> bool {
        self.core().fleet().counts().0 == 0
    }

    /// Nothing the start was for happened, and the worker was asked for nothing more than it was
    /// before the quit. No job was made for it either: a job that was made and cancelled would
    /// have a row and an end.
    fn assert_quit_left_the_start_undone(&self, said_before: Vec<String>) {
        self.assert_nothing_was_started_or_asked_for(said_before);
        assert_eq!(
            jobs_ended_in(&self.run.events.all()),
            0,
            "a job was made for a start that a quit refused"
        );
        assert!(
            !self.run.log().contains("the auto-update's plan failed"),
            "a quit is not a failed plan"
        );
    }
}

#[test]
fn an_update_that_waits_for_its_sign_in_check_starts_nothing_and_says_nothing_when_a_quit_begins() {
    let rig = start(Rig::long_grace());
    let said = rig.plan_waiting_for_its_sign_in_check();
    let held = rig.hold_a_call();
    rig.core().begin_quit();
    rig.cgo.signal(WAIT);
    rig.the_start_is_over(held, "the withdrawn line", || rig.start_withdrawn());
    rig.assert_quit_left_the_start_undone(said);
}

#[test]
fn an_update_an_import_asked_for_starts_nothing_and_opens_no_review_when_a_quit_begins_at_its_sign_in_check(
) {
    let rig = start(Rig::long_grace());
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.mark("hold-check");
    rig.import();
    rig.cstarted.wait(WAIT);
    let said = rig.lines();
    let held = rig.hold_a_call();
    rig.core().begin_quit();
    rig.cgo.signal(WAIT);
    // An import's start is refused by the quit itself, not withdrawn by its look.
    rig.the_start_is_over(held, "the end of the sign-in check", || {
        rig.no_child_is_alive()
    });
    rig.assert_quit_left_the_start_undone(said);
}

/// A look at the disk of the follow-up thread's helpers that is held: `entered` says it is held,
/// `release` lets it go.
struct HeldLook {
    armed: Arc<AtomicBool>,
    entered: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

/// A rig whose settings list the library only as a link to its folder, so that each look at
/// whether a folder is a listed or the active library asks the disk, and a look can be held there.
fn start_by_link_with_a_look_to_hold(choice: Choice) -> (Rig, HeldLook) {
    let rig = start_with(choice, |setup, root| {
        let link = root.with_file_name("lib-link");
        std::os::unix::fs::symlink(root, &link).unwrap();
        let settings = setup.settings.as_mut().unwrap();
        let text = link.to_string_lossy().into_owned();
        settings.knowledge_roots[0].path = text.clone();
        settings.active_root = Some(text.clone());
        settings.knowledge_root = Some(text);
    });
    let armed = Arc::new(AtomicBool::new(false));
    let taken = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let (is_armed, is_taken) = (armed.clone(), taken.clone());
    rig.core()
        .set_library_look_hook(Some(Arc::new(move |_: &Path| {
            if is_armed.load(Ordering::SeqCst) && !is_taken.swap(true, Ordering::SeqCst) {
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        })));
    (
        rig,
        HeldLook {
            armed,
            entered,
            release,
        },
    )
}

impl HeldLook {
    /// The sign-in check is let go and the start is held at its first look at the disk.
    fn hold_the_start_at_its_look(&self, rig: &Rig) {
        self.armed.store(true, Ordering::SeqCst);
        rig.cgo.signal(WAIT);
        self.entered
            .recv_timeout(WAIT)
            .expect("the start's look was never made");
    }
}

#[test]
fn a_quit_that_begins_between_the_two_looks_of_a_withdrawn_start_opens_no_review_and_says_nothing()
{
    let (rig, look) = start_by_link_with_a_look_to_hold(Rig::long_grace());
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.mark("hold-check");
    rig.import();
    rig.cstarted.wait(WAIT);
    let said = rig.lines();
    // Auto-update goes off while the start waits: the first look withdraws it, and without a quit
    // the second look hands the plan to the review (a test above shows it).
    rig.set_library(false, true);
    look.hold_the_start_at_its_look(&rig);
    let held = rig.hold_a_call();
    rig.core().begin_quit();
    let _ = look.release.send(());
    rig.the_start_is_over(held, "the withdrawn line", || rig.start_withdrawn());
    rig.assert_quit_left_the_start_undone(said);
}

#[test]
fn a_quit_that_begins_while_the_last_look_of_a_start_is_held_starts_no_worker_and_says_nothing() {
    let (rig, look) = start_by_link_with_a_look_to_hold(Rig::long_grace());
    rig.plan(&[row("Bio/a2.pdf", "Bio")], &[]);
    rig.mark("hold-check");
    rig.import();
    rig.cstarted.wait(WAIT);
    let said = rig.lines();
    look.hold_the_start_at_its_look(&rig);
    // The look answers yes, as the quit began after it asked whether Core was ending: the job
    // that is made is not run.
    let held = rig.hold_a_call();
    rig.core().quit_now();
    let _ = look.release.send(());
    // The job that was made in the moment before the quit ends cancelled, and no worker is asked.
    rig.the_start_is_over(held, "the end of the job that was made", || {
        jobs_ended_in(&rig.run.events.all()) == 1
    });
    let events = rig.run.events.all();
    assert!(!events.iter().any(|event| matches!(
        event,
        CoreEvent::JobStarted { .. } | CoreEvent::JobQueued { .. } | CoreEvent::ReviewNeeded { .. }
    )));
    let ends: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            CoreEvent::JobFinished {
                status, summary, ..
            } => Some((*status, summary.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        ends,
        [(
            JobStatus::Cancelled,
            "Cancelled before it started".to_string()
        )]
    );
    rig.assert_nothing_was_started_or_asked_for(said);
    assert!(
        !rig.run.log().contains("the auto-update's plan failed"),
        "a quit is not a failed plan"
    );
}
