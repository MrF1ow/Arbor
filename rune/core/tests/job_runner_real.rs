//! The job runner against the real Python worker with the offline fake provider, under a scratch
//! `HOME` with stand-ins for the provider tools (none of them is ever started): an Update job
//! and a study job from their queue to the commit in git, and the text git gives when the commit
//! fails.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use arbor_core::events::{CoreEvent, EventSink, JobStatus, SyncState};
use arbor_core::job_hub::JobHub;
use arbor_core::job_lines::Limits;
use arbor_core::job_rows::RowStatus;
use arbor_core::job_runner::{JobRunner, RunnerConfig};
use arbor_core::job_scheduler::{JobKind, JobScope, JobTicket, LaunchSpec, Selection};
use arbor_core::job_trigger::JobTrigger;
use arbor_core::python::PythonBridge;
use arbor_core::{AuthCache, Notifier};
use common::real::Home;
use common::{capture_log, fixed_clock, library_in};
use serde_json::json;

const WAIT: Duration = Duration::from_secs(240);

/// A page of the source, as the fake provider's digest covers it.
const FAKE_DIGEST: &str = "<!-- arbor-pages:1-1 -->\n# Lecture\n## Overview\nThis is a fake digest overview long enough to validate.\n## Key Concepts\n- concept\n## Important Details\n- detail\n## Questions to Review\n- question?\n<!-- /arbor-pages:1-1 -->\n";

#[derive(Default)]
struct Watch {
    events: Mutex<Vec<CoreEvent>>,
    changed: Condvar,
}

impl EventSink for Watch {
    fn send(&self, event: CoreEvent) {
        self.events.lock().unwrap().push(event);
        self.changed.notify_all();
    }
}

impl Watch {
    fn events(&self) -> Vec<CoreEvent> {
        self.events.lock().unwrap().clone()
    }

    fn wait_until(&self, what: &str, done: impl Fn(&[CoreEvent]) -> bool) {
        let deadline = Instant::now() + WAIT;
        let mut events = self.events.lock().unwrap();
        while !done(&events) {
            let left = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| panic!("timed out waiting for {what}: {events:#?}"));
            events = self.changed.wait_timeout(events, left).unwrap().0;
        }
    }
}

#[derive(Default)]
struct Notes(Mutex<Vec<(String, String)>>);

impl Notifier for Notes {
    fn notify(&self, title: &str, body: &str) {
        self.0
            .lock()
            .unwrap()
            .push((title.to_string(), body.to_string()));
    }
}

/// The smallest PDF with one page: the header, four objects, a cross-reference table with the
/// offsets they really have, and the trailer.
fn one_page_pdf() -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << >> >>",
        "<< /Length 0 >>\nstream\n\nendstream",
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (n, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend(format!("{} 0 obj\n{body}\nendobj\n", n + 1).bytes());
    }
    let table = pdf.len();
    pdf.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
    for offset in offsets {
        pdf.extend(format!("{offset:010} 00000 n \n").bytes());
    }
    pdf.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n",
            objects.len() + 1
        )
        .bytes(),
    );
    pdf
}

struct World {
    home: Home,
    sink: Arc<Watch>,
    notes: Arc<Notes>,
    hub: Arc<JobHub>,
    runner: JobRunner,
}

impl World {
    /// `fake_md` is what the fake provider answers every call with, or the worker's own default.
    fn new(cap: usize, fake_md: Option<&str>) -> World {
        let home = Home::new();
        let mut bridge = PythonBridge::for_test(&home.home).without_serve();
        if let Some(text) = fake_md {
            bridge = bridge.with_env("ARBOR_FAKE_MD", text);
        }
        let sink = Arc::new(Watch::default());
        let notes = Arc::new(Notes::default());
        let (log, _) = capture_log();
        let hub = Arc::new(JobHub::new(cap, sink.clone(), log.clone(), fixed_clock()));
        let runner = JobRunner::new(RunnerConfig {
            hub: hub.clone(),
            bridge,
            notifier: notes.clone(),
            log,
            auth: Arc::new(AuthCache::new()),
            files: home.scratch.dir.path().join("job-files"),
            lines: Limits::default(),
        });
        World {
            home,
            sink,
            notes,
            hub,
            runner,
        }
    }

    /// A git repository with one class: `<class>/mega.pdf` when `with_pdf`, and a digest
    /// `<class>/digests/2026-08-15.md` when `with_digest`.
    fn library(&self, name: &str, class: &str, with_pdf: bool, with_digest: bool) -> PathBuf {
        let root = library_in(&self.home.scratch, name);
        let made = Command::new("git")
            .args(["init", "-q"])
            .arg(&root)
            .status()
            .expect("git runs");
        assert!(made.success());
        fs::create_dir_all(root.join(class).join("digests")).unwrap();
        if with_pdf {
            fs::write(root.join(class).join("mega.pdf"), one_page_pdf()).unwrap();
        }
        if with_digest {
            fs::write(
                root.join(class).join("digests/2026-08-15.md"),
                "# Cells\n\nCells divide.\n",
            )
            .unwrap();
        }
        root
    }

    fn ticket(&self, root: &Path, class: &str, at: u128, kind: JobKind) -> JobTicket {
        let (trigger, plan) = match kind {
            JobKind::Update => (
                JobTrigger::Manual,
                json!({"selections": [], "courses": [class]}).to_string(),
            ),
            JobKind::Study => (JobTrigger::Study, json!({"skill": "fixture"}).to_string()),
        };
        let id = self
            .hub
            .rows()
            .create(root, trigger, "m", &plan, RowStatus::Queued)
            .unwrap();
        JobTicket {
            id: id.0,
            scope: JobScope::Class {
                root: root.to_string_lossy().into_owned(),
                course: class.to_string(),
            },
            selected_at: at,
            kind,
            trigger,
        }
    }

    fn update(&self, root: &Path, class: &str, at: u128) -> String {
        let ticket = self.ticket(root, class, at, JobKind::Update);
        let id = ticket.id.clone();
        let spec = LaunchSpec::Update {
            root: root.to_string_lossy().into_owned(),
            model: "m".to_string(),
            provider: "fake".to_string(),
            selections: vec![Selection {
                path: format!("{class}/mega.pdf"),
                ranges: None,
            }],
            courses: vec![class.to_string()],
            trigger: JobTrigger::Manual,
        };
        self.runner.submit(ticket, spec, class);
        id
    }

    fn study(&self, root: &Path, class: &str, at: u128) -> String {
        let ticket = self.ticket(root, class, at, JobKind::Study);
        let id = ticket.id.clone();
        let spec = LaunchSpec::Study {
            root: root.to_string_lossy().into_owned(),
            course: class.to_string(),
            skill: "fixture".to_string(),
            force: false,
            thorough: false,
            digests: Vec::new(),
            model: String::new(),
            provider: "fake".to_string(),
            from_text_file: None,
        };
        self.runner.submit(ticket, spec, class);
        id
    }

    fn wait_ended(&self, id: &str) {
        let id = id.to_string();
        self.sink
            .wait_until(&format!("job {id} to end"), move |events| {
                events
                    .iter()
                    .any(|e| matches!(e, CoreEvent::JobFinished { job, .. } if job.as_str() == id))
            });
        assert!(self.runner.wait_idle(WAIT), "the runner did not go idle");
    }

    fn end_of(&self, id: &str) -> (JobStatus, String) {
        let ends: Vec<_> = self
            .sink
            .events()
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::JobFinished {
                    job,
                    status,
                    summary,
                    ..
                } if job.as_str() == id => Some((status, summary)),
                _ => None,
            })
            .collect();
        assert_eq!(ends.len(), 1, "{ends:?}");
        ends.into_iter().next().unwrap()
    }

    fn stored(&self, root: &Path, id: &str) -> Vec<String> {
        self.hub
            .rows()
            .events(root, id)
            .unwrap()
            .into_iter()
            .map(|row| row.line)
            .collect()
    }

    fn row_status(&self, root: &Path, id: &str) -> String {
        self.hub
            .rows()
            .list(root, 50)
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap()
            .status
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn event_position(events: &[CoreEvent], matches: impl Fn(&CoreEvent) -> bool) -> usize {
    events
        .iter()
        .position(matches)
        .unwrap_or_else(|| panic!("no such event in {events:#?}"))
}

#[test]
fn an_update_job_with_the_fake_provider_is_queued_started_shown_finished_and_committed() {
    let w = World::new(1, Some(FAKE_DIGEST));
    let bio = w.library("bio", "Biology", true, false);
    let chem = w.library("chem", "Chemistry", true, false);
    let first = w.update(&bio, "Biology", 1);
    let second = w.update(&chem, "Chemistry", 2);
    w.wait_ended(&first);
    w.wait_ended(&second);

    let events = w.sink.events();
    // The second job waited for the only slot, and the UI heard it queue before the first ended.
    let queued = event_position(
        &events,
        |e| matches!(e, CoreEvent::JobQueued(start) if start.job.as_str() == second),
    );
    let first_end = event_position(
        &events,
        |e| matches!(e, CoreEvent::JobFinished { job, .. } if job.as_str() == first),
    );
    let second_start = event_position(
        &events,
        |e| matches!(e, CoreEvent::JobStarted(start) if start.job.as_str() == second),
    );
    assert!(queued < first_end && first_end < second_start);
    let CoreEvent::JobQueued(start) = &events[queued] else {
        unreachable!()
    };
    assert_eq!(start.kind, "update");
    assert_eq!(start.course.as_deref(), Some("Chemistry"));
    assert_eq!(start.root, chem);
    assert_eq!(
        serde_json::to_value(start.trigger).unwrap(),
        json!("manual")
    );

    // The first job: started, its worker's lines shown, ended with the fields the UI reads.
    let started = event_position(
        &events,
        |e| matches!(e, CoreEvent::JobStarted(start) if start.job.as_str() == first),
    );
    let shown = events
        .iter()
        .filter(
            |e| matches!(e, CoreEvent::Progress { job: Some(job), .. } if job.as_str() == first),
        )
        .count();
    assert!(shown >= 3, "{shown} lines: {events:#?}");
    assert!(started < first_end);
    let CoreEvent::JobFinished {
        status,
        summary,
        operation,
        root,
        course,
        ..
    } = &events[first_end]
    else {
        unreachable!()
    };
    assert_eq!(*status, JobStatus::Succeeded, "{summary}");
    assert_eq!(summary, "");
    assert_eq!(operation, "update");
    assert_eq!(root, &bio);
    assert_eq!(course.as_deref(), Some("Biology"));

    // The row, the stored lines and the commit.
    assert_eq!(w.row_status(&bio, &first), "succeeded");
    let stored = w.stored(&bio, &first);
    assert_eq!(
        stored.last().map(String::as_str),
        Some(r#"{"type":"worker_exit","code":0}"#)
    );
    assert!(
        stored.iter().any(|line| line.contains("commit_paths")),
        "{stored:#?}"
    );
    assert_eq!(git(&bio, &["log", "-1", "--pretty=%s"]), "digest: Biology");
    let files = git(&bio, &["show", "--name-only", "--pretty=format:", "HEAD"]);
    assert!(files.contains("Biology/digests/"), "{files}");
    assert_eq!(
        git(&chem, &["log", "-1", "--pretty=%s"]),
        "digest: Chemistry"
    );
    // Nothing left in the working tree: the worker wrote nothing it did not commit.
    assert_eq!(git(&bio, &["status", "--porcelain"]), "");
    assert_eq!(
        *w.notes.0.lock().unwrap(),
        [
            ("Arbor update finished".to_string(), "succeeded".to_string()),
            ("Arbor update finished".to_string(), "succeeded".to_string()),
        ]
    );
    // The commits left the libraries owing a sync, which ran when each job ended: the library was
    // held for it and let go, and it said nothing about a failure.
    for root in [&bio, &chem] {
        let states: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CoreEvent::SyncState(row) if row.root == *root => Some(row.state),
                _ => None,
            })
            .collect();
        assert!(states.contains(&SyncState::Syncing), "{states:?}");
        assert_eq!(states.last(), Some(&SyncState::Idle), "{states:?}");
    }
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, CoreEvent::SyncWarning { .. })),
        "{events:#?}"
    );
    // No stand-in provider tool was ever started.
    assert_eq!(w.home.cli_calls(), Vec::<String>::new());
}

#[test]
fn a_study_job_with_the_fake_provider_writes_its_artifact_and_commits_it() {
    let w = World::new(3, None);
    let root = w.library("bio", "Biology", false, true);
    let id = w.study(&root, "Biology", 1);
    w.wait_ended(&id);
    let (status, summary) = w.end_of(&id);
    assert_eq!((status, summary.as_str()), (JobStatus::Succeeded, ""));
    assert_eq!(w.row_status(&root, &id), "succeeded");
    assert!(root.join("Biology/study/fixture.json").is_file());
    assert_eq!(
        git(&root, &["log", "-1", "--pretty=%s"]),
        "study: Biology fixture"
    );
    assert_eq!(
        *w.notes.0.lock().unwrap(),
        [(
            "Arbor generate finished".to_string(),
            "succeeded".to_string()
        )]
    );
    assert_eq!(w.home.cli_calls(), Vec::<String>::new());
}

#[test]
fn a_commit_git_refuses_ends_the_job_failed_with_gits_own_text_in_the_row_the_event_and_the_notification(
) {
    let w = World::new(3, None);
    let root = w.library("bio", "Biology", false, true);
    // A hook that refuses every commit and says why.
    let hooks = root.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    common::standin::sh(
        &hooks,
        "pre-commit",
        "echo 'hook says no: the commit is refused' >&2\nexit 1",
    );
    let id = w.study(&root, "Biology", 1);
    w.wait_ended(&id);
    let (status, summary) = w.end_of(&id);
    assert_eq!(status, JobStatus::Failed);
    assert!(
        summary.contains("hook says no: the commit is refused"),
        "{summary}"
    );
    let row = w
        .hub
        .rows()
        .list(&root, 10)
        .unwrap()
        .into_iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(row.status, "failed");
    // The worker itself finished: its own exit code is kept.
    assert_eq!(row.exit_code, Some(0));
    assert_eq!(row.error_summary.as_deref(), Some(summary.as_str()));
    let shown = w.notes.0.lock().unwrap().clone();
    assert_eq!(
        shown,
        [("Arbor generate failed".to_string(), summary.clone())]
    );
    // The artifact is on disk and not in git; nothing was committed.
    assert!(root.join("Biology/study/fixture.json").is_file());
    assert_ne!(git(&root, &["status", "--porcelain"]), "");
}
