//! A quit with everything going at once, in one Core: a chat answer, grades queued in two classes
//! with one on its way, a Replace that holds a lecture's waiting grades, a running job and a
//! waiting one, a naming call or a plan of the auto-update that is out, and dictation. Each of the
//! ways a quit comes (a quit and then the shutdown, `quit_now` alone, a read of the disk the moment
//! the quit begins, an answer that ends in the grace, a `quit_now` during a quit, both at once from
//! two threads) is followed by a second Core on the same folders, which finds the job rows closed,
//! the grades sent once and in order, one line for the answer in the thread's file, and no worker
//! of the first run left.
//!
//! The workers are shell stand-ins that write their ids to files and hold on named pipes, so every
//! state is a known one and nothing is waited for with a sleep. The cut-short note and the text of
//! the answer are the words the thread's file keeps.

mod common;
mod core_support;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arbor_core::api::chat::*;
use arbor_core::api::courses::{replace_lecture, ReplaceLectureArgs, ReplaceLectureResult};
use arbor_core::api::jobs::{list_jobs, ListJobsArgs};
use arbor_core::api::study::*;
use arbor_core::events::CoreEvent;
use arbor_core::{ApiError, Clock, Core, Timings};
use common::dictation::{parts, FakeMain, ManualTimers, Standin};
use common::standin::{is_own_child, pid_in, wait_until_dead, Fifo, KillFleetOnDrop};
use common::{assert_library_is_scratch, fixed_time, RecordingNotifier, Scratch};
use core_support::{
    make_repository, submit_update, switch_to, until, Events, FakeWatch, Setup, WAIT,
};
use serde_json::{json, Value};

const ME: &str = "me@x.org";
const NOTE: &str = "(cut short when Arbor quit)";
/// What the app is given as the grace in a quit that is meant to cut things short.
const SHORT_GRACE: Duration = Duration::from_millis(400);

/// The worker. Every call is written to `calls`. In the first run: a naming call or a plan waits
/// at `names-in`/`names-go` or `plan-in`/`plan-go` when `hold-names` or `hold-plan` is there (the
/// first one only: the file is taken away), a chat says "Hello " and waits at `chat-delta`/`chat-go`
/// before "world", the grade `g-bio-1` waits at `grade-in`/`grade-go`, the grade `c-1` fails as a
/// transient error, a Replace waits at `replace-in`/`replace-go`, and the update of the library
/// `jobs-lib` for the class J1 waits for ever, ignoring the stop. Each of them writes its id to a
/// `pid-` file. Every write that lands is added to `landed`. Once the file `second` is there every
/// call answers at once, and a grade that lands is added to `landed-second`.
const WORKER: &str = r#"
echo "$*" >> "$here/calls"
if [ -e "$here/second" ]; then
  case "$1" in
    check-auth) echo '{"authenticated":true,"reason":""}' ;;
    plan-update) echo '{"pending":[],"synthesis_pending":[]}' ;;
    apply-auto-names) echo '[]' ;;
    study-progress)
      ID=; for a in "$@"; do case "$a" in --id=*) ID="${a#--id=}" ;; esac; done
      printf '%s\n' "$ID" >> "$here/landed-second"; echo '{}' ;;
    *) echo '{}' ;;
  esac
  exit 0
fi
case "$1" in
  check-auth) echo '{"authenticated":true,"reason":""}' ;;
  apply-auto-names)
    if mv "$here/hold-names" "$here/held-names" 2>/dev/null; then
      echo $$ > "$here/pid-names"
      printf x > 'PIPES/names-in'; read -r _ < 'PIPES/names-go'
      cat "$here/names-answer"
    else echo '[]'; fi ;;
  plan-update)
    if mv "$here/hold-plan" "$here/held-plan" 2>/dev/null; then
      echo $$ > "$here/pid-plan"
      printf x > 'PIPES/plan-in'; read -r _ < 'PIPES/plan-go'
      cat "$here/plan.json"
    else echo '{"pending":[],"synthesis_pending":[]}'; fi ;;
  chat)
    echo $$ > "$here/pid-chat"
    cat > "$here/request"
    echo '{"type":"chat_delta","delta":"Hello "}'
    printf x > 'PIPES/chat-delta'
    read -r _ < 'PIPES/chat-go'
    echo '{"type":"chat_delta","delta":"world"}'
    echo '{"type":"chat_done","mode":"ask","supported":true,"markdown":"Hello world","citations":[]}' ;;
  study-progress)
    ID=; ACTION=
    for a in "$@"; do
      case "$a" in
        --id=*) ID="${a#--id=}" ;;
        due|weak|recommend|overview|stats|digest-stats|grade|quiz) ACTION="$a" ;;
      esac
    done
    if [ "$ACTION" != grade ] && [ "$ACTION" != quiz ]; then echo '{}'; exit 0; fi
    case "$ID" in
      g-bio-1)
        echo $$ > "$here/pid-grade"
        printf x > 'PIPES/grade-in'; read -r _ < 'PIPES/grade-go'
        printf '%s\n' "$ID" >> "$here/landed"; echo '{}' ;;
      c-1) echo "worker server timed out" >&2; exit 1 ;;
      *) printf '%s\n' "$ID" >> "$here/landed"; echo '{}' ;;
    esac ;;
  replace-lecture)
    echo $$ > "$here/pid-replace"
    printf x > 'PIPES/replace-in'; read -r _ < 'PIPES/replace-go'
    echo '{"digest_file":"digests/a.md","removed":{"cards":0,"questions":0,"nodes":0,"progress":0}}' ;;
  update|generate)
    case "$*" in
      *jobs-lib*)
        echo $$ > "$here/pid-job"
        echo '{"type":"run_started"}'
        trap '' TERM
        read -r _ < 'PIPES/job-go' ;;
      *) echo '{"type":"run_started"}'; echo '{"type":"run_done"}' ;;
    esac ;;
esac
"#;

/// What the second run's clock says: later than the first run's, so the rows the first one left
/// are from before this run began.
struct Later;

impl Clock for Later {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        fixed_time() + chrono::Duration::hours(1)
    }
}

/// What is out in the follow-up thread when the quit comes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Follow {
    /// A naming call of the sources.
    Naming,
    /// A plan of the auto-update, which would start an Update when it answers.
    Plan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    /// `begin_quit` and then `shutdown`.
    BeginThenShutdown,
    /// `begin_quit`, and the disk is read the moment it returns, before any wait, with a grace that
    /// is long enough for nothing to end by itself meanwhile; then `quit_now` ends it.
    FilesWhenBeginReturns,
    /// `quit_now` alone, and the process is taken to end the moment it returns.
    QuitNowAlone,
    /// The answer ends within the grace.
    AnswerEndsInTheGrace,
    /// A logout during a quit: `quit_now` after `begin_quit`.
    QuitNowDuringAQuit,
    /// Both at the same moment from two threads.
    BothAtOnce,
}

/// The order each class's grades are saved in, and sent in by the next run. Chem's `c-1` failed
/// once and stays ahead of `c-2`. Bio's `g-bio-1` was made first, but `g-bio-2` is a grade of the
/// lecture the Replace holds: a held grade goes to the front of its lane (a hold that ends puts
/// its grades back there, and a start finds a hold's grades there too), so it goes ahead of the
/// one that was on its way.
const IN_ORDER: [(&str, [&str; 2]); 2] =
    [("Chem", ["c-1", "c-2"]), ("Bio", ["g-bio-2", "g-bio-1"])];

const FIRST_LIBRARY: &str = "main";
const JOBS_LIBRARY: &str = "jobs-lib";
const NAMED_LIBRARY: &str = "named-lib";

/// The pipes the stand-ins use, by name.
type Pipes = HashMap<&'static str, Fifo>;

/// What the queue file holds: each lane's class with its grade ids in order, and each hold's ids.
type QueueFile = (Vec<(String, Vec<String>)>, Vec<Vec<String>>);

struct World {
    /// Ends the first run's workers when the test ends, however it ends: a scenario that fails
    /// before its quit would leave them waiting for ever. It is the first field, so it ends them
    /// before anything else of the world is dropped, and it is dropped after the second run.
    _ends_children: KillFleetOnDrop,
    scratch: Scratch,
    events: Arc<Events>,
    core: Arc<Core>,
    watch: FakeWatch,
    notes: Arc<RecordingNotifier>,
    pipes: Pipes,
    main: PathBuf,
    jobs: PathBuf,
    named: PathBuf,
    thread: String,
    /// The job that runs, then the job that waits.
    job_ids: (String, String),
    replacing: Option<JoinHandle<Result<ReplaceLectureResult, ApiError>>>,
    _standin: Standin,
    _timers: ManualTimers,
    _fake_main: FakeMain,
    follow: Follow,
}

fn put(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

/// A library with the classes Bio and Chem and the digests the grades are for.
fn make_library(root: &Path) {
    make_repository(root, Some(ME));
    put(root, "Bio/digests/a.md", "# A\n");
    put(root, "Bio/digests/b.md", "# B\n");
    put(root, "Bio/a.pdf", "pdf");
    put(
        root,
        "Bio/arbor-course.json",
        &json!({"version": 1, "records": [{"digest_file": "digests/a.md", "source_path": "Bio/a.pdf"}]})
            .to_string(),
    );
    put(root, "Bio/study/.keep", "");
    put(root, "Chem/digests/c.md", "# C\n");
    put(root, "Chem/study/.keep", "");
    put(
        root,
        ".arbor/settings.json",
        &json!({
            "auto_update": true,
            "watch_enabled": true,
            "auto_generate": {"flashcards": false, "quiz": false},
        })
        .to_string(),
    );
}

fn timings() -> Timings {
    Timings {
        // A write that failed is not tried again until the test has ended.
        grade_retry: [Duration::from_secs(3600); 3],
        ..Timings::fast()
    }
}

impl World {
    fn start(grace: Duration, follow: Follow) -> World {
        let standin = Standin::new();
        let timers = ManualTimers::new();
        let fake_main = FakeMain::new();
        let watch = FakeWatch::new();
        let notes = Arc::new(RecordingNotifier::default());
        let setup = Setup::new();
        let pipes_dir = setup.scratch.dir.path().join("pipes");
        let pipes: Pipes = [
            "names-in",
            "names-go",
            "plan-in",
            "plan-go",
            "chat-delta",
            "chat-go",
            "grade-in",
            "grade-go",
            "replace-in",
            "replace-go",
            "job-go",
        ]
        .into_iter()
        .map(|name| (name, Fifo::new(&pipes_dir, name)))
        .collect();
        let (setup, main) = setup.with_library(FIRST_LIBRARY, true);
        let (setup, jobs) = setup.with_library(JOBS_LIBRARY, false);
        let (mut setup, named) = setup.with_library(NAMED_LIBRARY, false);
        for root in [&main, &jobs, &named] {
            assert_library_is_scratch(&setup.scratch, root);
            make_library(root);
        }
        {
            let settings = setup.settings.as_mut().unwrap();
            settings.provider_id = "claude".into();
            settings.model_id = Some("m1".into());
            settings.max_running_jobs = 1;
        }
        setup.worker = WORKER.replace("PIPES", &text(&pipes_dir));
        setup.quit_grace = Some(grace);
        setup.timings = Some(timings());
        setup.auth_refresh = Some(Duration::from_secs(3600));
        setup.watcher = core_support::Watcher::Fake(watch.clone());
        setup.dictation = Some(parts(&standin, &timers));
        setup.main = Some(fake_main.handle());
        setup.notifier = Some(notes.clone());
        setup.clock = Some(Arc::new(common::files::StepClock::new()));
        let (scratch, events, _secrets, core) = setup.start_unguarded().unwrap();
        let mut world = World {
            _ends_children: KillFleetOnDrop(core.fleet().clone()),
            scratch,
            events,
            core,
            watch,
            notes,
            pipes,
            main,
            jobs,
            named,
            thread: String::new(),
            job_ids: (String::new(), String::new()),
            replacing: None,
            _standin: standin,
            _timers: timers,
            _fake_main: fake_main,
            follow,
        };
        world.everything_goes();
        world
    }

    fn here(&self) -> &Path {
        &self.scratch.root
    }

    fn pipe(&self, name: &str) -> &Fifo {
        &self.pipes[name]
    }

    fn pid(&self, name: &str) -> u32 {
        let path = self.here().join(format!("pid-{name}"));
        assert!(
            until(WAIT, || pid_in(&path).is_some()),
            "{name} never wrote its id"
        );
        let pid = pid_in(&path).unwrap();
        assert!(is_own_child(pid), "{pid} is not a child of this test");
        pid
    }

    fn grade(&self, class: &str, id: &str, digest: &str) {
        let args = StudyProgressArgs {
            root: text(&self.main),
            course: class.into(),
            action: "grade".into(),
            id: Some(id.into()),
            result: Some("mastered".into()),
            digest: Some(digest.into()),
            heading: None,
            write_id: None,
        };
        assert_eq!(
            study_progress(&self.core, args).unwrap(),
            StudyProgress::Queued
        );
    }

    /// The chat answer, the grades, the Replace, the jobs, the dictation and the follow-up call
    /// are all going when this returns.
    fn everything_goes(&mut self) {
        let core = self.core.clone();
        // Grades: one of the Bio lane on its way, one behind it for the lecture the Replace
        // takes; one of the Chem lane that failed once and waits, and one behind it.
        self.grade("Bio", "g-bio-1", "digests/b.md");
        self.pipe("grade-in").wait(WAIT);
        self.grade("Bio", "g-bio-2", "digests/a.md");
        self.grade("Chem", "c-1", "digests/c.md");
        assert!(
            until(WAIT, || core.pending_writes().snapshot().lanes.iter().any(
                |lane| lane.course == "Chem" && lane.writes[0].attempts == 1
            )),
            "the Chem grade never failed"
        );
        self.grade("Chem", "c-2", "digests/c.md");
        // The Replace holds the lecture's waiting grade and asks the worker.
        let (replace_core, args) = (
            core.clone(),
            ReplaceLectureArgs {
                root: text(&self.main),
                course: "Bio".into(),
                digest: "digests/a.md".into(),
            },
        );
        self.replacing = Some(std::thread::spawn(move || {
            replace_lecture(&replace_core, args)
        }));
        self.pipe("replace-in").wait(WAIT);
        // A chat answer.
        let created = create_chat_thread(
            &core,
            CreateChatThreadArgs {
                root: text(&self.main),
                course: "Bio".into(),
                mode: "ask".into(),
            },
        )
        .unwrap();
        self.thread = created.id.clone();
        append_chat_thread_lines(
            &core,
            AppendChatThreadLinesArgs {
                root: text(&self.main),
                course: "Bio".into(),
                thread: created.id,
                lines: vec![
                    json!({"ts": "2026-12-01T10:00:00.000Z", "role": "user", "mode": "ask", "content": "What is it?"}),
                ],
            },
        )
        .unwrap();
        start_chat(
            &core,
            StartChatArgs {
                root: text(&self.main),
                course: "Bio".into(),
                thread: self.thread.clone(),
                question: "What is it?".into(),
                mode: "ask".into(),
                provider: None,
                model: "m".into(),
                history: Vec::new(),
                digests: None,
                focus: None,
            },
        )
        .unwrap();
        self.pipe("chat-delta").wait(WAIT);
        let thread = self.thread.clone();
        self.events.wait_until("the first delta", move |events| {
            events.iter().any(|event| {
                matches!(event, CoreEvent::ChatDelta { thread: t, text } if t.as_str() == thread && text == "Hello ")
            })
        });
        // A job that runs and one that waits behind it.
        let running = submit_update(&core, &self.jobs, "J1", 1);
        self.pid("job");
        let waiting = submit_update(&core, &self.jobs, "J2", 2);
        let id = waiting.clone();
        self.events
            .wait_until("the second job to wait", move |events| {
                events.iter().any(
                |event| matches!(event, CoreEvent::JobQueued(start) if start.job.as_str() == id),
            )
            });
        self.job_ids = (running, waiting);
        // Dictation.
        core.start_dictation().unwrap();
        assert!(core.dictation_running());
        // The call of the follow-up thread: the named library becomes the active one, which names
        // it, or the folder watch reports a file there, which plans an update.
        match self.follow {
            Follow::Naming => {
                fs::write(self.here().join("hold-names"), "").unwrap();
                fs::write(
                    self.here().join("names-answer"),
                    r#"[{"from":"Bio/a-2.pdf","to":"Bio/Cells.pdf"}]"#,
                )
                .unwrap();
                switch_to(&core, &self.named).unwrap();
                self.pipe("names-in").wait(WAIT);
                self.pid("names");
            }
            Follow::Plan => {
                switch_to(&core, &self.named).unwrap();
                assert!(core.wait_follow_ups_settled(WAIT));
                fs::write(self.here().join("hold-plan"), "").unwrap();
                fs::write(
                    self.here().join("plan.json"),
                    json!({"pending": [{
                        "path": "Bio/new.pdf", "course": "Bio", "source_type": "pdf", "page_count": 9,
                        "suggested_ranges": [[1, 3]], "alignment_status": "new",
                        "previously_digested": false, "content_status": null,
                    }], "synthesis_pending": []})
                    .to_string(),
                )
                .unwrap();
                let before = self
                    .events
                    .count(|event| matches!(event, CoreEvent::FilesChanged { .. }));
                put(&self.named, "Bio/new.pdf", "pdf");
                self.watch.file_changed(&self.named, "Bio/new.pdf");
                let events = self.events.clone();
                events.wait_until("the watch's report", move |events| {
                    events
                        .iter()
                        .filter(|event| matches!(event, CoreEvent::FilesChanged { .. }))
                        .count()
                        > before
                });
                self.pipe("plan-in").wait(WAIT);
                self.pid("plan");
            }
        }
    }

    /// The ids of the workers that are going, with their names.
    fn pids(&self) -> Vec<(&'static str, u32)> {
        let mut pids = vec![
            ("chat", self.pid("chat")),
            ("grade", self.pid("grade")),
            ("replace", self.pid("replace")),
            ("job", self.pid("job")),
        ];
        pids.push(match self.follow {
            Follow::Naming => ("names", self.pid("names")),
            Follow::Plan => ("plan", self.pid("plan")),
        });
        pids
    }

    fn thread_file(&self) -> PathBuf {
        self.main
            .join(".arbor/users")
            .join(ME)
            .join("chat/Bio")
            .join(format!("{}.jsonl", self.thread))
    }

    /// The assistant lines of the thread, as the file has them.
    fn answers(&self) -> Vec<Value> {
        fs::read_to_string(self.thread_file())
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["role"] == "assistant")
            .collect()
    }

    /// The queue as the file holds it: the ids of each lane, and of each hold.
    fn queue_file(&self) -> QueueFile {
        let file: Value =
            serde_json::from_str(&fs::read_to_string(self.core.pending_writes().path()).unwrap())
                .unwrap();
        let ids = |writes: &Value| -> Vec<String> {
            writes
                .as_array()
                .unwrap()
                .iter()
                .map(|write| write["args"]["id"].as_str().unwrap().to_string())
                .collect()
        };
        let lanes = file["lanes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|lane| {
                (
                    lane["course"].as_str().unwrap().to_string(),
                    ids(&lane["writes"]),
                )
            })
            .collect();
        let held = file["held"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hold| ids(&hold["writes"]))
            .collect();
        (lanes, held)
    }

    /// Every grade the first run was given is in the queue's file, in each class in the order it is
    /// to be sent in ([`IN_ORDER`]): a hold's grades first, then the lane's.
    fn assert_no_grade_is_lost(&self) {
        let (lanes, held) = self.queue_file();
        let held: Vec<String> = held.into_iter().flatten().collect();
        let mut total = held.len();
        for (class, order) in IN_ORDER {
            let lane: Vec<&String> = lanes
                .iter()
                .filter(|(name, _)| name == class)
                .flat_map(|(_, ids)| ids)
                .collect();
            total += lane.len();
            let found: Vec<&String> = held
                .iter()
                .filter(|id| order.contains(&id.as_str()))
                .chain(lane)
                .collect();
            assert_eq!(found, order, "the {class} grades in the file");
        }
        assert_eq!(total, 4, "{lanes:?}");
    }

    /// What the text of the answer is, with the cut-short note, as the thread's file has it.
    fn assert_the_answer_is_cut(&self) {
        let answers = self.answers();
        assert_eq!(answers.len(), 1, "{answers:?}");
        assert_eq!(answers[0]["content"], format!("Hello\n\n{NOTE}"));
        assert_eq!(answers[0]["supported"], false);
        assert_eq!(answers[0]["citations"], json!([]));
    }

    fn lines_of_the_thread(&self) -> usize {
        fs::read_to_string(self.thread_file())
            .unwrap()
            .lines()
            .count()
    }

    /// The workers of the first run are gone.
    fn assert_no_worker_is_left(&self, pids: &[(&'static str, u32)]) {
        for (name, pid) in pids {
            assert!(
                wait_until_dead(*pid, WAIT),
                "the {name} worker ({pid}) is still there"
            );
        }
    }

    /// Nothing the follow-up thread was doing is said after the quit began, and no job of it is made.
    fn assert_the_follow_up_said_and_started_nothing(&self, since: usize) {
        for event in self.events.all().into_iter().skip(since) {
            assert!(
                !matches!(
                    event,
                    CoreEvent::AutoNamed { .. }
                        | CoreEvent::ReviewNeeded { .. }
                        | CoreEvent::FollowUpLog { .. }
                        | CoreEvent::JobQueued(_)
                        | CoreEvent::JobStarted(_)
                ),
                "after the quit began: {event:?}"
            );
        }
        let updates = self
            .calls("update")
            .into_iter()
            .chain(self.calls("generate"))
            .collect::<Vec<_>>();
        assert_eq!(
            updates.len(),
            1,
            "a job was started after the quit: {updates:?}"
        );
    }

    fn calls(&self, command: &str) -> Vec<String> {
        fs::read_to_string(self.here().join("calls"))
            .unwrap_or_default()
            .lines()
            .filter(|call| call.split(' ').next() == Some(command))
            .map(str::to_string)
            .collect()
    }
}

/// The grades the second run sends, in order, per class.
fn landed_second(here: &Path) -> Vec<String> {
    fs::read_to_string(here.join("landed-second"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// What the first run left, for the second to find.
struct Left {
    scratch: Scratch,
    main: PathBuf,
    jobs: PathBuf,
    thread: String,
    job_ids: (String, String),
}

/// A second Core on the same folders, and what it finds.
fn second_run(left: Left, cut: bool) {
    fs::write(left.scratch.root.join("second"), "x").unwrap();
    let mut next = Setup::new();
    let worker = WORKER.replace("PIPES", &text(&left.scratch.dir.path().join("pipes")));
    next.scratch = left.scratch;
    next.worker = worker;
    next.timings = Some(Timings {
        grade_retry: [Duration::from_millis(5); 3],
        ..Timings::fast()
    });
    next.auth_refresh = Some(Duration::from_secs(3600));
    next.clock = Some(Arc::new(Later));
    let run = next.start();
    let pending = run.core.pending_writes().clone();
    assert!(
        until(WAIT, || pending.snapshot().is_empty()),
        "the queue never emptied: {:?}",
        pending.snapshot()
    );
    // The jobs: no row is left running or waiting.
    let rows = list_jobs(
        &run.core,
        ListJobsArgs {
            root: text(&left.jobs),
            limit: None,
        },
    )
    .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in &rows {
        assert!(
            row.status != "running" && row.status != "queued",
            "a job row is still open: {row:?}"
        );
    }
    let ids = [&left.job_ids.0, &left.job_ids.1];
    assert!(ids.iter().all(|id| rows.iter().any(|row| &row.id == *id)));
    // The grades: each once, each class's in the order of `IN_ORDER`.
    let sent = landed_second(&run.scratch.root);
    let mut again = sent.clone();
    again.sort();
    assert_eq!(again, ["c-1", "c-2", "g-bio-1", "g-bio-2"], "{sent:?}");
    for (class, order) in IN_ORDER {
        let in_the_class: Vec<&str> = sent
            .iter()
            .map(String::as_str)
            .filter(|id| order.contains(id))
            .collect();
        assert_eq!(in_the_class, order, "the {class} grades sent");
    }
    // The thread's file: the question, and one line for the answer.
    let lines = read_chat_thread(
        &run.core,
        ReadChatThreadArgs {
            root: text(&left.main),
            course: "Bio".into(),
            thread: left.thread.clone(),
        },
    )
    .unwrap();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["role"], "user");
    assert_eq!(lines[1]["role"], "assistant");
    if cut {
        assert_eq!(lines[1]["content"], format!("Hello\n\n{NOTE}"));
    } else {
        assert_eq!(lines[1]["content"], "Hello world");
    }
}

fn scenario(case: Case, follow: Follow) {
    let grace = match case {
        Case::BeginThenShutdown | Case::AnswerEndsInTheGrace => SHORT_GRACE,
        // The grace is long, so that what ends the children is the quit that is asked for, and
        // nothing ends them while a test looks.
        _ => Duration::from_secs(3600),
    };
    let w = World::start(grace, follow);
    let pids = w.pids();
    let since = w.events.all().len();
    let core = w.core.clone();
    let mut left_as_a_crash_leaves_it: Option<Vec<u8>> = None;
    match case {
        Case::BeginThenShutdown => {
            core.begin_quit();
            core.shutdown();
        }
        Case::FilesWhenBeginReturns => {
            core.begin_quit();
            // Before any wait: the cut answer and the queue are on disk, and the workers are alive.
            w.assert_the_answer_is_cut();
            w.assert_no_grade_is_lost();
            for (name, pid) in &pids {
                assert!(
                    !wait_until_dead(*pid, Duration::from_millis(50)),
                    "the {name} worker was ended before the quit waited"
                );
            }
            core.quit_now();
            core.shutdown();
        }
        Case::QuitNowAlone => {
            let began = Instant::now();
            core.quit_now();
            assert!(
                began.elapsed() < Duration::from_secs(2),
                "{:?}",
                began.elapsed()
            );
            w.assert_the_answer_is_cut();
            w.assert_no_grade_is_lost();
            // The process ends here: what the disk holds now is what the next start finds. Only
            // the queue's file is put back as the process would have left it: the first run's
            // later shutdown still closes the job rows, which a start closes too (see
            // `reconcile_spares_a_job_that_began_before_this_process_and_ends_the_stale_rows_around_it`
            // in `job_hub.rs`).
            left_as_a_crash_leaves_it = Some(fs::read(core.pending_writes().path()).unwrap());
            w.assert_no_worker_is_left(&pids);
        }
        Case::AnswerEndsInTheGrace => {
            core.begin_quit();
            w.pipe("chat-go").signal(WAIT);
            let thread = w.thread.clone();
            w.events.wait_until("the answer's end", move |events| {
                events.iter().any(|event| {
                    matches!(event, CoreEvent::ChatDone { thread: t, .. } if t.as_str() == thread)
                })
            });
            core.shutdown();
        }
        Case::QuitNowDuringAQuit => {
            core.begin_quit();
            let began = Instant::now();
            core.quit_now();
            assert!(
                began.elapsed() < Duration::from_secs(2),
                "{:?}",
                began.elapsed()
            );
            w.assert_the_answer_is_cut();
            w.assert_no_worker_is_left(&pids);
            core.shutdown();
        }
        Case::BothAtOnce => {
            let barrier = Arc::new(Barrier::new(2));
            let began = Arc::new(AtomicBool::new(false));
            let threads: Vec<_> = [true, false]
                .into_iter()
                .map(|quit_now| {
                    let (core, barrier, began) = (core.clone(), barrier.clone(), began.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        let at = Instant::now();
                        if quit_now {
                            core.quit_now();
                            assert!(at.elapsed() < Duration::from_secs(2));
                        } else {
                            core.begin_quit();
                            began.store(true, Ordering::SeqCst);
                        }
                    })
                })
                .collect();
            for thread in threads {
                thread.join().unwrap();
            }
            w.assert_the_answer_is_cut();
            w.assert_no_worker_is_left(&pids);
            core.shutdown();
        }
    }
    // The first run's end.
    let cut = case != Case::AnswerEndsInTheGrace;
    if cut {
        w.assert_the_answer_is_cut();
    } else {
        let answers = w.answers();
        assert_eq!(answers.len(), 1, "{answers:?}");
        assert_eq!(answers[0]["content"], "Hello world");
        assert_eq!(answers[0]["supported"], true);
    }
    assert_eq!(w.lines_of_the_thread(), 2);
    w.assert_the_follow_up_said_and_started_nothing(since);
    assert!(
        w.notes.0.lock().unwrap().is_empty(),
        "{:?}",
        w.notes.0.lock().unwrap()
    );
    w.assert_no_worker_is_left(&pids);
    w.assert_no_grade_is_lost();
    let World {
        scratch,
        core,
        main,
        jobs,
        thread,
        job_ids,
        replacing,
        pipes,
        ..
    } = w;
    core.shutdown();
    assert!(!core.dictation_running());
    drop(core);
    if let Some(handle) = replacing {
        // The Replace was ended by the quit: it answered, with an error.
        let _ = handle.join().unwrap();
    }
    drop(pipes);
    if let Some(file) = left_as_a_crash_leaves_it {
        fs::write(
            scratch
                .dirs()
                .config()
                .join(arbor_core::pending_writes::FILE),
            file,
        )
        .unwrap();
    }
    second_run(
        Left {
            scratch,
            main,
            jobs,
            thread,
            job_ids,
        },
        cut,
    );
}

#[test]
fn begin_quit_and_then_shutdown_with_everything_going_loses_nothing() {
    for follow in [Follow::Naming, Follow::Plan] {
        scenario(Case::BeginThenShutdown, follow);
    }
}

#[test]
fn the_disk_holds_the_cut_answer_and_the_queue_the_moment_begin_quit_returns() {
    for follow in [Follow::Naming, Follow::Plan] {
        scenario(Case::FilesWhenBeginReturns, follow);
    }
}

#[test]
fn quit_now_alone_with_everything_going_saves_what_begin_quit_would_and_ends_the_children() {
    for follow in [Follow::Naming, Follow::Plan] {
        scenario(Case::QuitNowAlone, follow);
    }
}

#[test]
fn an_answer_that_ends_in_the_grace_is_one_whole_line_and_the_rest_is_cut() {
    for follow in [Follow::Naming, Follow::Plan] {
        scenario(Case::AnswerEndsInTheGrace, follow);
    }
}

#[test]
fn quit_now_during_a_quit_ends_the_children_within_two_seconds_and_loses_nothing() {
    for follow in [Follow::Naming, Follow::Plan] {
        scenario(Case::QuitNowDuringAQuit, follow);
    }
}

#[test]
fn begin_quit_and_quit_now_from_two_threads_at_once_lose_nothing() {
    for follow in [Follow::Naming, Follow::Plan] {
        scenario(Case::BothAtOnce, follow);
    }
}
