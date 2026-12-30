//! The grade queue through a started Core: `study_progress` with `grade` and `quiz`, the lanes that
//! send each write, their retries, `flush_grades`, a restart with a queue, and the quit. The worker
//! is a shell stand-in that holds on named pipes at the moment a test needs, so every state is a
//! known one and nothing is waited for with a sleep. The delays come from `Timings`, so a test
//! never waits 30 s.

mod common;
mod core_support;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arbor_core::api::settings::get_settings;
use arbor_core::api::study::*;
use arbor_core::events::CoreEvent;
use arbor_core::pending_writes::{PendingWrite, Queue, FILE};
use arbor_core::{ApiError, Core, ErrorKind, How, Timings};
use common::standin::{Fifo, KillFleetOnDrop};
use common::{fixed_time, library_in};
use core_support::{make_repository, until, Running, Setup, NOTHING, WAIT};
use serde_json::{json, Value};

const ME: &str = "me@x.org";
/// A heading and a card id that must never be in the log.
const SECRET_ID: &str = "card-7f3a9c";
const SECRET_HEADING: &str = "Heading-of-the-secret-card";

/// The worker. Every call's arguments are written to `argv`. A `study-progress` write looks for
/// what to do in the file `mode-<id>`: line N is what the Nth call of that card does (`ok`, the
/// default; `transient` and `other` fail with a message of that kind; `hold` says so on the pipe
/// `in-<id>` and waits for `go-<id>`; `hold-then-fail` does that and fails when let go; `never`
/// says so and waits for good). Every call also says it has begun on `in-<id>` when the card has
/// a pipe of that name (a file named `pipe-<id>` is there). A write that lands is added to
/// `landed`. The reads answer the file `answer-<action>`.
const WORKER: &str = r#"
line=$(printf '%s\037' "$@"); echo "$line" >> "$here/argv"
case "$1" in
  check-auth) echo '{"authenticated":true}'; exit 0 ;;
  study-progress) ;;
  *) exit 0 ;;
esac
ID=; ACTION=
for a in "$@"; do
  case "$a" in
    --id=*) ID="${a#--id=}" ;;
    due|weak|recommend|overview|stats|digest-stats|grade|quiz) ACTION="$a" ;;
  esac
done
if [ "$ACTION" != grade ] && [ "$ACTION" != quiz ]; then
  if [ -e "$here/answer-$ACTION" ]; then cat "$here/answer-$ACTION"; else echo '{}'; fi
  exit 0
fi
n=$(cat "$here/n-$ID" 2>/dev/null || echo 0); n=$((n+1)); printf '%s' "$n" > "$here/n-$ID"
mode=ok
if [ -e "$here/mode-$ID" ]; then m=$(sed -n "${n}p" "$here/mode-$ID"); [ -n "$m" ] && mode=$m; fi
if [ -e "$here/pipe-$ID" ]; then printf x > "PIPES/in-$ID"; fi
case "$mode" in
  ok) printf '%s\n' "$ID" >> "$here/landed"; echo '{}' ;;
  transient) echo "worker server timed out" >&2; exit 1 ;;
  other) echo "no such card" >&2; exit 1 ;;
  hold) read -r _ < "PIPES/go-$ID"; printf '%s\n' "$ID" >> "$here/landed"; echo '{}' ;;
  hold-then-fail) read -r _ < "PIPES/go-$ID"; echo "worker server timed out" >&2; exit 1 ;;
  never) read -r _ < "PIPES/never"; echo '{}' ;;
esac
"#;

/// The pipes the stand-in holds on, by name.
type Pipes = HashMap<String, Fifo>;

struct World {
    run: Running,
    root: PathBuf,
    pipes: Pipes,
}

fn pipes_dir(run: &Running) -> PathBuf {
    run.scratch.root.join("pipes")
}

fn worker() -> String {
    WORKER.to_string()
}

/// A Core with one library (the active one, with the classes Bio and Chem) and `timings`.
fn world_with(timings: Timings) -> World {
    world_dated(timings, None)
}

/// [`world_with`], dating what Core writes by `clock` when there is one.
fn world_dated(timings: Timings, clock: Option<Arc<dyn arbor_core::Clock>>) -> World {
    let setup = Setup::new();
    let pipes = pipes_dir_for(&setup);
    let worker = worker().replace("PIPES", &pipes.to_string_lossy());
    let (setup, root) = setup.with_library("lib", true);
    make_library(&root);
    let mut setup = setup.with_worker(&worker);
    setup.timings = Some(timings);
    setup.clock = clock;
    World {
        run: setup.start(),
        root,
        pipes: HashMap::new(),
    }
}

fn pipes_dir_for(setup: &Setup) -> PathBuf {
    setup.scratch.root.join("pipes")
}

fn make_library(root: &Path) {
    make_repository(root, Some(ME));
    for class in ["Bio", "Chem"] {
        fs::create_dir_all(root.join(class).join("study")).unwrap();
        fs::create_dir_all(root.join(class).join("digests")).unwrap();
    }
}

fn timings(retry: [u64; 3]) -> Timings {
    Timings {
        grade_retry: retry.map(Duration::from_millis),
        ..Timings::fast()
    }
}

/// Retries so short that a test never waits for them.
fn quick() -> Timings {
    timings([5, 5, 5])
}

/// Retries so long that a lane that waits one out is waiting for the test.
fn slow() -> Timings {
    timings([3_600_000, 3_600_000, 3_600_000])
}

fn world() -> World {
    world_with(quick())
}

impl World {
    fn core(&self) -> &Arc<Core> {
        &self.run.core
    }

    fn here(&self) -> &Path {
        &self.run.scratch.root
    }

    /// Makes the pipe `name`.
    fn pipe(&mut self, name: &str) {
        let fifo = Fifo::new(&pipes_dir(&self.run), name);
        self.pipes.insert(name.to_string(), fifo);
    }

    /// Gives the card `id` a pipe for each of its calls and a pipe to wait for.
    fn watch(&mut self, id: &str) {
        fs::write(self.here().join(format!("pipe-{id}")), "x").unwrap();
        self.pipe(&format!("in-{id}"));
    }

    /// Lets the calls of the card `id` hold: `go-<id>` signals them.
    fn holdable(&mut self, id: &str) {
        self.watch(id);
        self.pipe(&format!("go-{id}"));
    }

    fn modes(&self, id: &str, lines: &[&str]) {
        fs::write(
            self.here().join(format!("mode-{id}")),
            lines.join("\n") + "\n",
        )
        .unwrap();
    }

    /// Waits until the worker has been called for `id` (the next call).
    fn reached(&self, id: &str) {
        self.pipes[&format!("in-{id}")].wait(WAIT);
    }

    fn go(&self, id: &str) {
        self.pipes[&format!("go-{id}")].signal(WAIT);
    }

    /// The `study-progress` calls the worker was given, as their arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        fs::read_to_string(self.here().join("argv"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                line.split('\u{1f}')
                    .filter(|part| !part.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<String>>()
            })
            .filter(|call| call.first().map(String::as_str) == Some("study-progress"))
            .collect()
    }

    /// The card ids of the writes the worker was given, in order, one for each call.
    fn sent(&self) -> Vec<String> {
        self.calls().iter().filter_map(|call| id_of(call)).collect()
    }

    /// The card ids that landed, in order.
    fn landed(&self) -> Vec<String> {
        fs::read_to_string(self.here().join("landed"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn queue(&self) -> Queue {
        self.core().pending_writes().snapshot()
    }

    /// Every write in the queue, by lane: the card id of each.
    fn queued_ids(&self) -> Vec<String> {
        self.queue()
            .lanes
            .iter()
            .flat_map(|lane| lane.writes.iter())
            .map(|write| write.args["id"].as_str().unwrap().to_string())
            .collect()
    }

    fn grade(&self, class: &str, id: &str) -> Result<StudyProgress, ApiError> {
        study_progress(self.core(), write_args(&self.root, class, "grade", id))
    }

    fn quiz(&self, class: &str, id: &str) -> Result<StudyProgress, ApiError> {
        study_progress(self.core(), write_args(&self.root, class, "quiz", id))
    }

    fn events(&self) -> Vec<CoreEvent> {
        self.run.events.all()
    }

    /// The `GradesChanged` events of `class`, as (unsaved, oldest failure).
    fn changes(&self, class: &str) -> Vec<(usize, Option<chrono::DateTime<chrono::Utc>>)> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::GradesChanged {
                    course,
                    unsaved,
                    oldest_failed_at,
                    ..
                } if course == class => Some((unsaved, oldest_failed_at)),
                _ => None,
            })
            .collect()
    }

    fn dropped(&self) -> Vec<String> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::GradeDropped { message } => Some(message),
                _ => None,
            })
            .collect()
    }

    /// Waits until the last thing the app was told of `class` is that nothing is left and no write
    /// has failed.
    fn told_nothing_is_left(&self, class: &str) {
        let class = class.to_string();
        self.run
            .events
            .wait_until("the class to be told nothing is left", move |events| {
                events.iter().rev().find_map(|event| match event {
                    CoreEvent::GradesChanged {
                        course,
                        unsaved,
                        oldest_failed_at,
                        ..
                    } if *course == class => Some((*unsaved, *oldest_failed_at)),
                    _ => None,
                }) == Some((0, None))
            });
    }

    /// Waits until the queue holds no write.
    fn drained(&self) {
        assert!(
            until(WAIT, || self.queue().is_empty()),
            "the queue never emptied: {:?}\ncalls: {:?}\nlog: {}",
            self.queue(),
            self.calls(),
            self.run.log()
        );
    }
}

fn id_of(call: &[String]) -> Option<String> {
    call.iter()
        .find_map(|arg| arg.strip_prefix("--id=").map(str::to_string))
}

fn write_args(root: &Path, class: &str, action: &str, id: &str) -> StudyProgressArgs {
    StudyProgressArgs {
        root: root.to_string_lossy().into_owned(),
        course: class.into(),
        action: action.into(),
        id: Some(id.into()),
        result: Some(
            if action == "grade" {
                "mastered"
            } else {
                "correct"
            }
            .into(),
        ),
        digest: None,
        heading: None,
        write_id: None,
    }
}

fn read_args(root: &Path, class: &str, action: &str) -> StudyProgressArgs {
    StudyProgressArgs {
        root: root.to_string_lossy().into_owned(),
        course: class.into(),
        action: action.into(),
        id: None,
        result: None,
        digest: None,
        heading: None,
        write_id: None,
    }
}

// --- what `grade` and `quiz` answer -------------------------------------------------------------

#[test]
fn grade_and_quiz_answer_queued_while_the_worker_is_held() {
    let mut w = world();
    w.holdable("g1");
    w.modes("g1", &["hold"]);
    assert_eq!(w.grade("Bio", "g1").unwrap(), StudyProgress::Queued);
    w.reached("g1");
    // The worker is on its way and holds: the next two answer at once all the same.
    assert_eq!(w.quiz("Bio", "q1").unwrap(), StudyProgress::Queued);
    assert_eq!(w.grade("Chem", "g2").unwrap(), StudyProgress::Queued);
    assert!(w.queued_ids().contains(&"q1".to_string()));
    w.go("g1");
    w.drained();
    let mut landed = w.landed();
    landed.sort();
    assert_eq!(landed, ["g1", "g2", "q1"]);
    let at = |id: &str| w.landed().iter().position(|landed| landed == id).unwrap();
    assert!(
        at("g1") < at("q1"),
        "one class lands in the order it was made"
    );
}

#[test]
fn a_grade_for_a_library_that_is_away_is_queued_and_the_send_finds_it_out() {
    let w = world_with(slow());
    let away = w
        .run
        .scratch
        .dir
        .path()
        .join("a-drive-that-is-away")
        .join("lib");
    let answer = study_progress(w.core(), write_args(&away, "Bio", "grade", "g1"));
    assert_eq!(answer.unwrap(), StudyProgress::Queued);
    // The first send meets the missing folder: it is a failure of the write, which stays queued.
    assert!(until(WAIT, || {
        w.queue()
            .lanes
            .first()
            .is_some_and(|lane| lane.writes[0].attempts == 1)
    }));
    let queue = w.queue();
    let write = &queue.lanes[0].writes[0];
    assert_eq!(write.first_failed_at, Some(fixed_time()));
    assert_eq!(w.calls().len(), 0, "no worker was asked");
    assert!(w.dropped().is_empty());
}

#[test]
fn a_write_in_the_queue_has_its_own_new_id_and_the_callers_is_ignored() {
    let mut w = world();
    w.holdable("g1");
    w.modes("g1", &["transient", "hold"]);
    let mut args = write_args(&w.root, "Bio", "grade", "g1");
    args.write_id = Some("mine".into());
    study_progress(w.core(), args).unwrap();
    w.reached("g1");
    w.reached("g1");
    let calls = w.calls();
    let ids: Vec<&str> = calls
        .iter()
        .map(|call| {
            call.iter()
                .find_map(|a| a.strip_prefix("--write-id="))
                .unwrap()
        })
        .collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1], "a retry carries the write's own id again");
    assert_ne!(ids[0], "mine");
    assert_eq!(ids[0].len(), 36);
    // The file holds the same id, and the arguments without the caller's.
    let queue = w.queue();
    let write = &queue.lanes[0].writes[0];
    assert_eq!(write.write_id, ids[0]);
    assert!(write.args.get("write_id").is_none());
    assert_eq!(write.args["id"], "g1");
    w.go("g1");
    w.drained();
}

// --- lanes ---------------------------------------------------------------------------------------

#[test]
fn the_writes_of_a_class_reach_the_worker_in_the_order_they_were_made_even_after_a_failure() {
    let w = world();
    w.modes("a", &["transient", "transient", "ok"]);
    w.grade("Bio", "a").unwrap();
    w.quiz("Bio", "b").unwrap();
    w.grade("Bio", "c").unwrap();
    w.drained();
    assert_eq!(w.sent(), ["a", "a", "a", "b", "c"]);
    assert_eq!(w.landed(), ["a", "b", "c"]);
    // The last change says nothing is left, and no failure.
    w.told_nothing_is_left("Bio");
    assert!(w.dropped().is_empty());
}

#[test]
fn a_write_that_fails_again_keeps_the_time_of_its_first_failure() {
    // Each time Core reads the clock it is a millisecond later, so a time set again would differ.
    let w = world_dated(quick(), Some(Arc::new(common::files::StepClock::new())));
    w.modes("a", &["transient", "transient", "transient", "ok"]);
    w.grade("Bio", "a").unwrap();
    w.drained();
    w.told_nothing_is_left("Bio");
    let failing_since: Vec<_> = w
        .changes("Bio")
        .into_iter()
        .filter_map(|(_, since)| since)
        .collect();
    assert!(
        failing_since.len() >= 3,
        "the class was told of each failure: {failing_since:?}"
    );
    assert!(
        failing_since.iter().all(|since| *since == failing_since[0]),
        "the time of the first failure was replaced: {failing_since:?}"
    );
}

#[test]
fn two_classes_are_two_lanes_and_one_goes_on_while_the_other_is_held() {
    let mut w = world();
    w.holdable("b1");
    w.modes("b1", &["hold"]);
    w.grade("Bio", "b1").unwrap();
    w.reached("b1");
    w.grade("Bio", "b2").unwrap();
    w.grade("Chem", "c1").unwrap();
    assert!(
        until(WAIT, || w.landed() == ["c1"]),
        "the other class did not go on: {:?}",
        w.landed()
    );
    // The held lane's second write waits behind its head.
    assert_eq!(w.sent(), ["b1", "c1"]);
    w.go("b1");
    w.drained();
    assert_eq!(w.landed(), ["c1", "b1", "b2"]);
}

#[test]
fn two_spellings_of_one_class_are_one_lane_and_keep_the_order() {
    let mut w = world();
    // A second name for the same folder, as a volume that does not tell two spellings apart has.
    symlink(w.root.join("Bio"), w.root.join("BIO-alias")).unwrap();
    w.holdable("s1");
    w.modes("s1", &["hold"]);
    w.grade("Bio", "s1").unwrap();
    w.reached("s1");
    w.grade("BIO-alias", "s2").unwrap();
    // The lane of the other spelling gives its write to the class's lane, behind the first.
    assert!(
        until(WAIT, || w.queue().lanes.len() == 1),
        "one lane: {:?}",
        w.queue().lanes
    );
    assert_eq!(w.queued_ids(), ["s1", "s2"]);
    w.go("s1");
    w.drained();
    assert_eq!(w.landed(), ["s1", "s2"]);
}

// --- retries -------------------------------------------------------------------------------------

#[test]
fn each_retry_waits_at_least_its_delay() {
    let delays = [150u64, 300, 450];
    let mut w = world_with(timings(delays));
    w.watch("d");
    w.modes(
        "d",
        &["transient", "transient", "transient", "transient", "ok"],
    );
    w.grade("Bio", "d").unwrap();
    let mut at = Vec::new();
    for _ in 0..5 {
        w.reached("d");
        at.push(Instant::now());
    }
    let gaps: Vec<Duration> = at.windows(2).map(|pair| pair[1] - pair[0]).collect();
    let wanted = [150u64, 300, 450, 450].map(Duration::from_millis);
    for (k, (gap, want)) in gaps.iter().zip(wanted).enumerate() {
        assert!(
            *gap >= want,
            "retry {} came after {gap:?}, before {want:?}",
            k + 1
        );
    }
    w.drained();
}

#[test]
fn each_retry_has_the_delay_of_its_own_try_and_no_other() {
    // The first two delays are short and the third is an hour. A retry that waited the third
    // delay too early would not come inside the generous limit; one that waited a shorter delay
    // after the third failure would come at once.
    let delays = [50u64, 100, 3_600_000];
    let mut w = world_with(timings(delays));
    w.watch("d");
    w.modes("d", &["transient", "transient", "transient", "ok"]);
    w.grade("Bio", "d").unwrap();
    for _ in 0..3 {
        w.pipes["in-d"].wait(Duration::from_secs(20));
    }
    assert!(
        !until(NOTHING, || w.sent().len() > 3),
        "the fourth try came before the third delay was over: {:?}",
        w.sent()
    );
    // A flush asks for it at once.
    let core = w.core().clone();
    let flushing = std::thread::spawn(move || flush_grades(&core, WAIT));
    w.pipes["in-d"].wait(Duration::from_secs(20));
    assert_eq!(flushing.join().unwrap(), 0);
    assert_eq!(w.sent().len(), 4);
    assert_eq!(w.landed(), ["d"]);
}

#[test]
fn a_transient_error_is_retried_with_no_limit_and_the_grade_is_never_dropped() {
    let w = world();
    w.modes("t", &["transient"; 8]);
    w.grade("Bio", "t").unwrap();
    w.drained();
    assert_eq!(w.sent().len(), 9, "eight failures and the one that landed");
    assert_eq!(w.landed(), ["t"]);
    assert!(w.dropped().is_empty());
    // While it failed the class showed the first failure's time; it is gone once the write landed.
    let changes = w.changes("Bio");
    assert!(changes
        .iter()
        .any(|(unsaved, oldest)| *unsaved == 1 && *oldest == Some(fixed_time())));
    w.told_nothing_is_left("Bio");
}

#[test]
fn any_other_error_drops_the_grade_on_its_fifth_failure_and_the_lane_goes_on() {
    let w = world();
    w.modes(SECRET_ID, &["other"; 8]);
    let mut args = write_args(&w.root, "Bio", "grade", SECRET_ID);
    args.heading = Some(SECRET_HEADING.into());
    study_progress(w.core(), args).unwrap();
    w.grade("Bio", "next").unwrap();
    w.drained();
    assert_eq!(
        w.sent().iter().filter(|id| *id == SECRET_ID).count(),
        5,
        "dropped on the fifth failure, not before or after"
    );
    let dropped = w.dropped();
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert!(
        dropped[0].starts_with("A grade couldn't be saved: "),
        "{dropped:?}"
    );
    assert!(dropped[0].contains("no such card"), "{dropped:?}");
    // The write is gone from the file, and the grade behind it was sent.
    assert!(!w.queued_ids().contains(&SECRET_ID.to_string()));
    assert_eq!(w.landed(), ["next"]);
    let file = fs::read_to_string(w.core().pending_writes().path()).unwrap();
    assert!(!file.contains(SECRET_ID));
    // The drop is in the log, with neither the card nor its heading.
    let log = w.run.log();
    assert!(log.contains("dropped a queued grade"), "{log}");
    assert!(
        !log.contains(SECRET_ID) && !log.contains(SECRET_HEADING),
        "{log}"
    );
}

#[test]
fn a_write_added_while_its_lane_waits_out_a_delay_goes_behind_the_head() {
    let w = world_with(slow());
    w.modes("h", &["transient", "ok"]);
    w.grade("Bio", "h").unwrap();
    assert!(until(WAIT, || w.queue().lanes[0].writes[0].attempts == 1));
    w.grade("Bio", "after").unwrap();
    // It waits behind the head, which waits for its delay.
    std::thread::sleep(NOTHING);
    assert_eq!(w.sent(), ["h"]);
    assert_eq!(w.queued_ids(), ["h", "after"]);
    // A flush wakes the lane: the head first, then the new one.
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.landed(), ["h", "after"]);
}

// --- flush_grades -------------------------------------------------------------------------------

#[test]
fn flush_grades_during_a_delay_sends_at_once_and_returns_zero() {
    let w = world_with(slow());
    w.modes("f", &["transient", "ok"]);
    w.grade("Bio", "f").unwrap();
    assert!(until(WAIT, || w.queue().lanes[0].writes[0].attempts == 1));
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.landed(), ["f"]);
    assert!(w.queue().is_empty());
}

#[test]
fn flush_grades_with_a_write_that_never_ends_returns_the_count_after_its_timeout() {
    let mut w = world();
    w.watch("n");
    w.pipe("never");
    w.modes("n", &["never"]);
    w.grade("Bio", "n").unwrap();
    w.grade("Bio", "m").unwrap();
    w.reached("n");
    let timeout = Duration::from_millis(300);
    let began = Instant::now();
    let left = flush_grades(w.core(), timeout);
    assert_eq!(left, 2, "both writes are still queued");
    assert!(began.elapsed() >= timeout, "it did not wait its time");
    // The worker never ends: the Core's end kills it.
}

#[test]
fn flush_grades_with_an_empty_queue_returns_zero_at_once() {
    let w = world();
    let began = Instant::now();
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "it waited for nothing"
    );
}

// --- a restart and the start's checks -------------------------------------------------------------

#[test]
fn a_queued_grade_survives_a_core_restart_and_is_sent_before_one_made_after_it() {
    let setup = Setup::new();
    let pipes = pipes_dir_for(&setup);
    let worker = worker().replace("PIPES", &pipes.to_string_lossy());
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    setup.worker = worker.clone();
    setup.timings = Some(slow());
    fs::create_dir_all(&pipes).unwrap();
    let never = Fifo::new(&pipes, "never");
    let (scratch, _events, _secrets, core) = setup.start_unguarded().unwrap();
    let _ends_children = KillFleetOnDrop(core.fleet().clone());
    fs::write(scratch.root.join("mode-old"), "never\n").unwrap();
    study_progress(&core, write_args(&root, "Bio", "grade", "old")).unwrap();
    assert!(until(WAIT, || fs::read_to_string(
        scratch.root.join("argv")
    )
    .is_ok_and(|argv| argv.contains("--id=old"))));
    // The queue is in the file, and Core ends with the worker on its way.
    core.shutdown();
    drop(core);
    let file: Value =
        serde_json::from_str(&fs::read_to_string(scratch.dirs().config().join(FILE)).unwrap())
            .unwrap();
    assert_eq!(file["lanes"][0]["writes"].as_array().unwrap().len(), 1);
    drop(never);
    // The next Core, on the same folders, sends it at once, with a worker that answers.
    fs::remove_file(scratch.root.join("mode-old")).unwrap();
    let mut next = Setup::new();
    next.scratch = scratch;
    next.worker = worker;
    next.timings = Some(quick());
    let run = next.start();
    study_progress(&run.core, write_args(&root, "Bio", "grade", "new")).unwrap();
    assert!(until(WAIT, || run
        .core
        .pending_writes()
        .snapshot()
        .is_empty()));
    let landed = fs::read_to_string(run.scratch.root.join("landed")).unwrap();
    assert_eq!(landed.lines().collect::<Vec<_>>(), ["old", "new"]);
    let argv = fs::read_to_string(run.scratch.root.join("argv")).unwrap();
    assert_eq!(
        argv.matches("--id=old").count(),
        2,
        "the first Core's try and the restart's"
    );
}

/// The queue file as a past run left it, in the settings folder.
fn leave(scratch: &common::Scratch, lanes: Value) {
    let folder = scratch.dirs().config().to_path_buf();
    fs::create_dir_all(&folder).unwrap();
    fs::write(
        folder.join(FILE),
        json!({"version": 1, "lanes": lanes, "held": []}).to_string(),
    )
    .unwrap();
}

fn lane_json(root: &Path, class: &str, id: &str, attempts: u32) -> Value {
    json!({"root": root.to_string_lossy(), "course": class, "writes": [{
        "write_id": format!("00000000-0000-4000-8000-0000000000{attempts:02}"),
        "args": {"root": root.to_string_lossy(), "course": class, "action": "grade", "id": id, "result": "mastered"},
        "attempts": attempts,
        "first_failed_at": if attempts > 0 { json!("2026-01-01T00:00:00Z") } else { Value::Null },
    }]})
}

#[test]
fn the_start_drops_the_grades_of_a_library_that_left_settings_and_of_a_class_folder_that_is_gone() {
    let setup = Setup::new();
    let pipes = pipes_dir_for(&setup);
    let worker = worker().replace("PIPES", &pipes.to_string_lossy());
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    setup.worker = worker;
    setup.timings = Some(quick());
    let unlisted = library_in(&setup.scratch, "unlisted");
    make_library(&unlisted);
    leave(
        &setup.scratch,
        json!([
            lane_json(&root, "Bio", "kept", 2),
            lane_json(&root, "Gone", "no-folder", 0),
            lane_json(&unlisted, "Bio", "no-library", 0),
        ]),
    );
    let run = setup.start();
    assert!(until(WAIT, || run
        .core
        .pending_writes()
        .snapshot()
        .is_empty()));
    let argv = fs::read_to_string(run.scratch.root.join("argv")).unwrap_or_default();
    assert!(argv.contains("--id=kept"));
    assert!(
        !argv.contains("no-folder") && !argv.contains("no-library"),
        "{argv}"
    );
    let log = run.log();
    assert!(log.contains("class folder is gone"), "{log}");
    assert!(log.contains("not in the settings"), "{log}");
}

// --- the reads ------------------------------------------------------------------------------------

#[test]
fn each_read_action_answers_its_own_variant_typed_from_what_the_worker_prints() {
    let w = world();
    let answers = [
        (
            "due",
            json!({"due_ids": ["a", "b"], "count": 2, "deck_count": 5}),
        ),
        (
            "weak",
            json!({"topics": [{"kind": "concept", "label": "Cells", "concept_id": "c1", "digest": "digests/a.md", "heading": null, "wrong": 2, "correct": 1, "wrong_rate": 0.66}]}),
        ),
        (
            "recommend",
            json!({"items": [{"kind": "due_cards", "label": "Review 2 cards", "view": "flashcards", "count": 2}]}),
        ),
        (
            "overview",
            json!({
                "due": {"due_ids": [], "count": 0, "deck_count": 0},
                "weak": {"topics": []},
                "recommend": {"items": []}
            }),
        ),
        (
            "stats",
            json!({"quiz": {"this_week": {"correct": 1, "total": 2}, "last_week": {"correct": 0, "total": 0}}, "cards": {"this_week": {"correct": 3, "total": 4}, "last_week": {"correct": 0, "total": 1}}}),
        ),
        (
            "digest-stats",
            json!({"digests": {"digests/a.md": {"cards": 3, "due": 1, "mastered": 1, "mastery": 0.33, "quiz_correct": 1, "quiz_wrong": 0, "card_correct": 2, "card_wrong": 1}}}),
        ),
    ];
    for (action, answer) in answers {
        fs::write(
            w.here().join(format!("answer-{action}")),
            answer.to_string(),
        )
        .unwrap();
        let got = study_progress(w.core(), read_args(&w.root, "Bio", action)).unwrap();
        match (action, got) {
            ("due", StudyProgress::Due(due)) => {
                assert_eq!((due.count, due.deck_count, due.due_ids.len()), (2, 5, 2))
            }
            ("weak", StudyProgress::Weak(weak)) => {
                assert_eq!(weak.topics[0].concept_id.as_deref(), Some("c1"));
                assert_eq!(weak.topics[0].heading, None);
            }
            ("recommend", StudyProgress::Recommend(rec)) => assert_eq!(rec.items[0].count, Some(2)),
            ("overview", StudyProgress::Overview(overview)) => {
                assert_eq!(overview.due.deck_count, 0)
            }
            ("stats", StudyProgress::Stats(stats)) => assert_eq!(stats.cards.this_week.total, 4),
            ("digest-stats", StudyProgress::DigestStats(stats)) => {
                assert_eq!(stats.digests["digests/a.md"].mastery, Some(0.33));
            }
            (action, other) => panic!("{action} answered {other:?}"),
        }
    }
    // The list was `study-progress --root=<lib> --course=Bio <action>`, with the worker's own clock
    // argument added by the bridge.
    let first = &w.calls()[0];
    assert_eq!(
        first[..4],
        [
            "study-progress",
            &format!("--root={}", w.root.display()),
            "--course=Bio",
            "due"
        ]
    );
}

#[test]
fn a_read_whose_class_file_is_a_link_out_of_the_library_is_invalid_path() {
    let w = world();
    let outside = w.run.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("deck.json"), "{}").unwrap();
    symlink(
        outside.join("deck.json"),
        w.root.join("Bio/study/flashcards.json"),
    )
    .unwrap();
    let error = study_progress(w.core(), read_args(&w.root, "Bio", "due")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.message.contains("Invalid path"), "{}", error.message);
    assert!(w.calls().is_empty(), "the worker was not asked");
}

// --- the file and the quit ------------------------------------------------------------------------

#[test]
fn a_queue_file_that_cannot_be_written_keeps_the_grade_in_memory_and_sends_it() {
    let w = world();
    let folder = w
        .core()
        .pending_writes()
        .path()
        .parent()
        .unwrap()
        .to_path_buf();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
    let restore = Restore(folder);
    w.grade("Bio", "k").unwrap();
    assert!(until(WAIT, || w.landed() == ["k"]), "{:?}", w.calls());
    // Memory had the write, and has let it go now that it landed; the file never held it.
    assert!(until(WAIT, || w.queue().is_empty()));
    assert!(!w.core().pending_writes().path().exists());
    assert!(w.run.log().contains("could not write"));
    drop(restore);
}

struct Restore(PathBuf);

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

#[test]
fn a_write_is_queued_while_arbor_quits_and_flush_answers_without_sending() {
    let mut w = world();
    w.holdable("on-its-way");
    w.modes("on-its-way", &["hold"]);
    w.grade("Bio", "on-its-way").unwrap();
    w.reached("on-its-way");
    w.core().begin_quit();
    // Queued all the same, and in the file.
    assert_eq!(w.grade("Chem", "late").unwrap(), StudyProgress::Queued);
    let file: Value =
        serde_json::from_str(&fs::read_to_string(w.core().pending_writes().path()).unwrap())
            .unwrap();
    let text = file.to_string();
    assert!(
        text.contains("\"late\"") && text.contains("on-its-way"),
        "{text}"
    );
    // Flush answers (not Busy) and sends nothing new: both are still there after its wait.
    assert_eq!(flush_grades(w.core(), Duration::from_millis(200)), 2);
    assert!(!w.sent().contains(&"late".to_string()));
}

#[test]
fn a_quit_gives_the_write_on_its_way_the_grace_and_sends_nothing_after_it() {
    let mut w = world();
    w.run.core.pending_writes(); // the store is in the settings folder of this scratch
    w.holdable("on-its-way");
    w.modes("on-its-way", &["hold"]);
    w.grade("Bio", "on-its-way").unwrap();
    w.grade("Bio", "behind").unwrap();
    w.reached("on-its-way");
    // The grace is long enough for the write to land once the stand-in is let go.
    let core = w.core().clone();
    let quitting = std::thread::spawn(move || core.begin_quit());
    quitting.join().unwrap();
    w.go("on-its-way");
    w.core().shutdown();
    assert_eq!(w.landed(), ["on-its-way"]);
    assert_eq!(
        w.sent(),
        ["on-its-way"],
        "nothing was sent after the quit began"
    );
    let file: Value =
        serde_json::from_str(&fs::read_to_string(w.core().pending_writes().path()).unwrap())
            .unwrap();
    let text = file.to_string();
    assert!(
        text.contains("behind") && !text.contains("on-its-way"),
        "{text}"
    );
}

#[test]
fn a_write_on_its_way_that_fails_at_a_quit_stays_in_the_file_with_no_failure_counted() {
    let mut w = world();
    w.holdable("f");
    w.modes("f", &["hold-then-fail"]);
    w.grade("Bio", "f").unwrap();
    w.reached("f");
    w.core().begin_quit();
    w.go("f");
    w.core().shutdown();
    let queue: Queue = w.queue();
    let write: &PendingWrite = &queue.lanes[0].writes[0];
    assert_eq!((write.attempts, write.first_failed_at), (0, None));
    assert!(w.dropped().is_empty());
    let file: Value =
        serde_json::from_str(&fs::read_to_string(w.core().pending_writes().path()).unwrap())
            .unwrap();
    assert_eq!(file["lanes"][0]["writes"][0]["args"]["id"], "f");
}

#[test]
fn a_write_on_its_way_that_hangs_at_a_quit_is_ended_with_the_grace_and_stays_in_the_file() {
    let mut w = world();
    w.watch("h");
    w.pipe("never");
    w.modes("h", &["never"]);
    w.grade("Bio", "h").unwrap();
    w.reached("h");
    let began = Instant::now();
    w.core().begin_quit();
    w.core().shutdown();
    assert!(began.elapsed() < Duration::from_secs(30));
    assert_eq!(w.queued_ids(), ["h"]);
    assert!(w.landed().is_empty());
    let queue = w.queue();
    assert_eq!(
        queue.lanes[0].writes[0].attempts, 0,
        "the quit's kill is not the write's failure"
    );
}

// --- a settings file that cannot be read at the start ----------------------------------------------

/// A scratch folder with a queue a past run left, and a settings file that cannot be read.
fn unreadable_with_a_queue() -> (Setup, PathBuf, PathBuf) {
    let setup = Setup::new();
    let pipes = pipes_dir_for(&setup);
    let worker = worker().replace("PIPES", &pipes.to_string_lossy());
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    setup.worker = worker;
    setup.timings = Some(quick());
    leave(&setup.scratch, json!([lane_json(&root, "Bio", "kept", 2)]));
    let file = setup.scratch.dirs().config().join("settings.json");
    core_support::write_settings(&setup.scratch, setup.settings.as_ref().unwrap());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    (setup, root, file)
}

/// Whether the worker has been asked to send the grade the past run left.
fn asked_for_the_grade(here: &Path) -> bool {
    fs::read_to_string(here.join("argv")).is_ok_and(|argv| argv.contains("--id=kept"))
}

fn without_settings(setup: Setup) -> Setup {
    Setup {
        settings: None,
        ..setup
    }
}

#[test]
fn with_settings_that_cannot_be_read_no_grade_is_sent_and_a_quit_leaves_the_queue_as_it_was() {
    for quit in ["begin_quit and shutdown", "quit_now"] {
        let (setup, _root, file) = unreadable_with_a_queue();
        let queue_file = setup.scratch.dirs().config().join(FILE);
        let before: Value =
            serde_json::from_str(&fs::read_to_string(&queue_file).unwrap()).unwrap();
        let (scratch, _events, _secrets, core) = without_settings(setup).start_unguarded().unwrap();
        let _ends_children = KillFleetOnDrop(core.fleet().clone());
        assert!(core.settings().is_err(), "the file was read");
        // No lane is made for a queue nobody has looked at the libraries for.
        assert!(
            !until(NOTHING, || asked_for_the_grade(&scratch.root)),
            "the worker was asked for the grade"
        );
        assert_eq!(core.pending_writes().snapshot().lanes.len(), 1);
        match quit {
            "quit_now" => core.quit_now(),
            _ => core.begin_quit(),
        }
        core.shutdown();
        drop(core);
        let after: Value = serde_json::from_str(&fs::read_to_string(&queue_file).unwrap()).unwrap();
        assert_eq!(after, before, "{quit} changed the queue");
        // The next start, with a file that can be read, sends it once.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let mut next = Setup::new();
        next.scratch = scratch;
        next.worker = worker().replace("PIPES", &next.scratch.root.join("pipes").to_string_lossy());
        next.timings = Some(quick());
        let run = next.start();
        assert!(
            until(WAIT, || run.core.pending_writes().snapshot().is_empty()),
            "{quit}: the grade was not sent by the next start"
        );
        let landed = fs::read_to_string(run.scratch.root.join("landed")).unwrap();
        assert_eq!(landed.lines().collect::<Vec<_>>(), ["kept"], "{quit}");
    }
}

#[test]
fn the_first_read_of_settings_that_succeeds_makes_the_grade_lanes_and_nothing_does_before() {
    let (setup, _root, file) = unreadable_with_a_queue();
    let run = without_settings(setup).start();
    assert!(run.core.settings().is_err());
    assert!(
        !until(NOTHING, || asked_for_the_grade(&run.scratch.root)),
        "something read the settings by itself"
    );
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        !until(NOTHING, || asked_for_the_grade(&run.scratch.root)),
        "a lane started without a read of the settings"
    );
    run.core.settings().unwrap();
    assert!(until(WAIT, || run
        .core
        .pending_writes()
        .snapshot()
        .is_empty()));
    let landed = fs::read_to_string(run.scratch.root.join("landed")).unwrap();
    assert_eq!(landed.lines().collect::<Vec<_>>(), ["kept"]);
}

#[test]
fn a_read_of_settings_that_succeeds_during_a_quit_starts_no_watch_and_no_child_and_the_next_start_sends_the_grade(
) {
    let (mut setup, root, file) = unreadable_with_a_queue();
    // The grace stays open for as long as a call is held.
    setup.quit_grace = Some(Duration::from_secs(3600));
    let queue_file = setup.scratch.dirs().config().join(FILE);
    let before: Value = serde_json::from_str(&fs::read_to_string(&queue_file).unwrap()).unwrap();
    let (scratch, _events, _secrets, core) = without_settings(setup).start_unguarded().unwrap();
    let _ends_children = KillFleetOnDrop(core.fleet().clone());
    assert!(core.settings().is_err(), "the file was read");
    // The sign-in refresh looks once at the start, with the settings it has: that child is the
    // start's own, and only what comes after it is looked for.
    let argv = scratch.root.join("argv");
    assert!(
        until(WAIT, || argv.exists()),
        "the first sign-in look never came"
    );
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (began, began_rx) = std::sync::mpsc::channel::<()>();
    let held = core.call("held", How::own(), move || {
        began.send(()).unwrap();
        let _ = released.recv();
        Ok(())
    });
    began_rx.recv_timeout(WAIT).unwrap();
    core.begin_quit();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    // The lookup still answers, with the settings that can be read now.
    let settings = get_settings(&core).unwrap();
    assert_eq!(settings.active_root.as_deref(), root.to_str());
    assert_eq!(core.watcher_threads(), 0, "a watch began after the quit");
    assert_eq!(core.watched_root(), None);
    let calls = fs::read_to_string(&argv).unwrap();
    assert!(
        !until(NOTHING, || fs::read_to_string(&argv).unwrap() != calls),
        "a child was started after the quit began: {calls:?} and then {:?}",
        fs::read_to_string(&argv)
    );
    assert_eq!(core.pending_writes().snapshot().lanes.len(), 1);
    release.send(()).unwrap();
    held.wait().unwrap();
    core.shutdown();
    drop(core);
    let after: Value = serde_json::from_str(&fs::read_to_string(&queue_file).unwrap()).unwrap();
    assert_eq!(after, before, "the queue changed");
    // The next start finds the file readable and sends the grade.
    let mut next = Setup::new();
    next.scratch = scratch;
    next.worker = worker().replace("PIPES", &next.scratch.root.join("pipes").to_string_lossy());
    next.timings = Some(quick());
    let run = next.start();
    assert!(
        until(WAIT, || run.core.pending_writes().snapshot().is_empty()),
        "the grade was not sent by the next start"
    );
    let landed = fs::read_to_string(run.scratch.root.join("landed")).unwrap();
    assert_eq!(landed.lines().collect::<Vec<_>>(), ["kept"]);
}
