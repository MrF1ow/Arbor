//! The hold of a Replace, and what leaves the grade queue without being sent: the grades of a
//! lecture that is being replaced, held in the queue's file from before the Replace asks for
//! anything, dropped when it succeeds and put back when it does not; the grades a start finds held;
//! the grades of a library that leaves the settings; and how a lane is found and ended.
//!
//! The worker is a shell stand-in that holds on named pipes at the moment a test needs, so every
//! state is a known one and nothing is waited for with a sleep. The delays come from `Timings`.

mod common;
mod core_support;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use arbor_core::api::courses::{replace_lecture, ReplaceLectureArgs, ReplaceLectureResult};
use arbor_core::api::study::*;
use arbor_core::events::CoreEvent;
use arbor_core::grade_queue::sha256_hex;
use arbor_core::pending_writes::{Queue, FILE};
use arbor_core::{ApiError, Core, ErrorKind, Timings};
use common::library_in;
use common::standin::Fifo;
use core_support::{edit, make_repository, until, Running, Setup, NOTHING, WAIT};
use serde_json::{json, Value};

const ME: &str = "me@x.org";

/// The worker. Every call's arguments are written to `argv`, and a `replace-lecture` also to
/// `replaced`. A `study-progress` write looks for what to do in the file `mode-<id>`: line N is
/// what the Nth call of that card does (`ok`, the default; `transient` fails with a message of
/// that kind; `hold` says so on the pipe `in-<id>` and waits for `go-<id>`; `hold-then-fail` does
/// that and fails when let go; `never` says so and waits for good). A write that lands is added to
/// `landed`. A `replace-lecture` says so on `replace-in` and waits for `replace-go` when the file
/// `replace-pipes` is there, refuses when the file `replace-fails` is, and exits 0 with a line that is
/// no answer when the file `replace-garbles` is. While a `replace-lecture`
/// runs the file `replace-running` is there, and a grade answers that the library is busy when the
/// file `busy-while-replacing` is too.
const WORKER: &str = r#"
line=$(printf '%s\037' "$@"); echo "$line" >> "$here/argv"
case "$1" in
  check-auth) echo '{"authenticated":true}'; exit 0 ;;
  replace-lecture)
    echo "$line" >> "$here/replaced"
    : > "$here/replace-running"
    if [ -e "$here/replace-pipes" ]; then printf x > "PIPES/replace-in"; read -r _ < "PIPES/replace-go"; fi
    rm -f "$here/replace-running"
    if [ -e "$here/replace-fails" ]; then echo "Replace refused" >&2; exit 1; fi
    if [ -e "$here/replace-garbles" ]; then echo "reset done, then this line"; exit 0; fi
    echo '{"digest_file":"digests/a.md","removed":{"cards":2,"questions":1,"nodes":0,"progress":3}}'
    exit 0 ;;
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
if [ "$ACTION" != grade ] && [ "$ACTION" != quiz ]; then echo '{}'; exit 0; fi
if [ -e "$here/busy-while-replacing" ] && [ -e "$here/replace-running" ]; then
  echo "The library is busy. Try again in a moment." >&2; exit 1
fi
n=$(cat "$here/n-$ID" 2>/dev/null || echo 0); n=$((n+1)); printf '%s' "$n" > "$here/n-$ID"
mode=ok
if [ -e "$here/mode-$ID" ]; then m=$(sed -n "${n}p" "$here/mode-$ID"); [ -n "$m" ] && mode=$m; fi
if [ -e "$here/pipe-$ID" ]; then printf x > "PIPES/in-$ID"; fi
case "$mode" in
  ok) printf '%s\n' "$ID" >> "$here/landed"; echo '{}' ;;
  transient) echo "worker server timed out" >&2; exit 1 ;;
  hold) read -r _ < "PIPES/go-$ID"; printf '%s\n' "$ID" >> "$here/landed"; echo '{}' ;;
  hold-then-fail) read -r _ < "PIPES/go-$ID"; echo "worker server timed out" >&2; exit 1 ;;
  never) read -r _ < "PIPES/never"; echo '{}' ;;
esac
"#;

const DIGEST_A: &str = "# A\n";
const DIGEST_B: &str = "# B\n";

struct World {
    run: Running,
    root: PathBuf,
    pipes: HashMap<String, Fifo>,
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
    fs::write(root.join("Bio/digests/a.md"), DIGEST_A).unwrap();
    fs::write(root.join("Bio/digests/b.md"), DIGEST_B).unwrap();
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

/// What a shutdown may take in a test that says it does not wait for a look at the disk. One that
/// waits for it takes the quit's ceiling and the 2 s that Core's threads are waited for after it
/// (3.35 s with these timings), and one that does not takes milliseconds. The bound is halfway
/// between: a slow machine has a second more than the ceiling for a good shutdown, and a wait for a
/// look is still over it by a second.
fn shutdown_bound() -> Duration {
    quick().quit_ceiling + Duration::from_secs(1)
}

/// Retries so long that a lane that waits one out is waiting for the test.
fn slow() -> Timings {
    timings([3_600_000, 3_600_000, 3_600_000])
}

/// Quick retries, and a Replace that waits a minute for a grade on its way.
fn patient() -> Timings {
    Timings {
        import_repo_lock: Duration::from_secs(60),
        ..quick()
    }
}

fn worker_for(setup: &Setup) -> String {
    WORKER.replace("PIPES", &pipes_dir_for(setup).to_string_lossy())
}

/// A Core with one library (the active one, with the classes Bio and Chem) and `timings`.
fn world_with(timings: Timings) -> World {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (setup, root) = setup.with_library("lib", true);
    make_library(&root);
    let mut setup = setup.with_worker(&worker);
    setup.timings = Some(timings);
    World {
        run: setup.start(),
        root,
        pipes: HashMap::new(),
    }
}

fn world() -> World {
    world_with(quick())
}

fn id_of(call: &[String]) -> Option<String> {
    call.iter()
        .find_map(|arg| arg.strip_prefix("--id=").map(str::to_string))
}

fn ids_of(writes: &[arbor_core::pending_writes::PendingWrite]) -> Vec<String> {
    writes
        .iter()
        .map(|write| write.args["id"].as_str().unwrap().to_string())
        .collect()
}

fn write_args(
    root: &Path,
    class: &str,
    action: &str,
    id: &str,
    digest: Option<&str>,
) -> StudyProgressArgs {
    StudyProgressArgs {
        root: root.to_string_lossy().into_owned(),
        course: class.into(),
        action: action.into(),
        id: Some(id.into()),
        result: Some("mastered".into()),
        digest: digest.map(str::to_string),
        heading: None,
        write_id: None,
    }
}

fn replace_args(root: &Path) -> ReplaceLectureArgs {
    ReplaceLectureArgs {
        root: root.to_string_lossy().into_owned(),
        course: "Bio".into(),
        digest: "digests/a.md".into(),
    }
}

impl World {
    fn core(&self) -> &Arc<Core> {
        &self.run.core
    }

    fn here(&self) -> &Path {
        &self.run.scratch.root
    }

    fn pipe(&mut self, name: &str) {
        let fifo = Fifo::new(&pipes_dir_for_run(&self.run), name);
        self.pipes.insert(name.to_string(), fifo);
    }

    /// Gives the card `id` a pipe for each of its calls.
    fn watch(&mut self, id: &str) {
        fs::write(self.here().join(format!("pipe-{id}")), "x").unwrap();
        self.pipe(&format!("in-{id}"));
    }

    /// Lets the calls of the card `id` hold: `go-<id>` signals them.
    fn holdable(&mut self, id: &str) {
        self.watch(id);
        self.pipe(&format!("go-{id}"));
    }

    /// The Replace's worker waits on `replace-go` and says it has begun on `replace-in`.
    fn replace_holds(&mut self) {
        fs::write(self.here().join("replace-pipes"), "x").unwrap();
        self.pipe("replace-in");
        self.pipe("replace-go");
    }

    fn modes(&self, id: &str, lines: &[&str]) {
        fs::write(
            self.here().join(format!("mode-{id}")),
            lines.join("\n") + "\n",
        )
        .unwrap();
    }

    fn reached(&self, id: &str) {
        self.pipes[&format!("in-{id}")].wait(WAIT);
    }

    fn go(&self, id: &str) {
        self.pipes[&format!("go-{id}")].signal(WAIT);
    }

    fn replace_reached(&self) {
        self.pipes["replace-in"].wait(WAIT);
    }

    fn replace_go(&self) {
        self.pipes["replace-go"].signal(WAIT);
    }

    /// The `study-progress` calls the worker was given, as their arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        argv_calls(self.here())
    }

    /// The card ids of the writes the worker was given, in order, one for each call.
    fn sent(&self) -> Vec<String> {
        self.calls()
            .iter()
            .filter(|call| call.first().map(String::as_str) == Some("study-progress"))
            .filter_map(|call| id_of(call))
            .collect()
    }

    fn landed(&self) -> Vec<String> {
        fs::read_to_string(self.here().join("landed"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// How many `replace-lecture` calls the worker was given.
    fn replaces(&self) -> usize {
        fs::read_to_string(self.here().join("replaced"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn queue(&self) -> Queue {
        self.core().pending_writes().snapshot()
    }

    /// The queue as the file holds it.
    fn file(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.core().pending_writes().path()).unwrap())
            .unwrap()
    }

    /// The card ids of the lane of `class`, in order.
    fn lane_ids(&self, class: &str) -> Vec<String> {
        self.queue()
            .lanes
            .iter()
            .filter(|lane| lane.course == class)
            .flat_map(|lane| ids_of(&lane.writes))
            .collect()
    }

    /// The card ids that are held, in order, over every hold.
    fn held_ids(&self) -> Vec<String> {
        self.queue()
            .held
            .iter()
            .flat_map(|hold| ids_of(&hold.writes))
            .collect()
    }

    fn grade(&self, class: &str, id: &str, digest: &str) -> Result<StudyProgress, ApiError> {
        study_progress(
            self.core(),
            write_args(&self.root, class, "grade", id, Some(digest)),
        )
    }

    fn events(&self) -> Vec<CoreEvent> {
        self.run.events.all()
    }

    /// The `GradesChanged` events of `class`, as the count each one gave.
    fn counts(&self, class: &str) -> Vec<usize> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                CoreEvent::GradesChanged {
                    course, unsaved, ..
                } if course == class => Some(unsaved),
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

    fn drained(&self) {
        assert!(
            until(WAIT, || self.queue().is_empty()),
            "the queue never emptied: {:?}\ncalls: {:?}\nlog: {}",
            self.queue(),
            self.calls(),
            self.run.log()
        );
    }

    /// Starts a Replace of `digests/a.md` of Bio on a thread, and returns what it answers.
    fn replacing(&self) -> std::thread::JoinHandle<Result<ReplaceLectureResult, ApiError>> {
        let core = self.core().clone();
        let args = replace_args(&self.root);
        std::thread::spawn(move || replace_lecture(&core, args))
    }

    /// Makes the lane of Bio wait with `b0`, a write of the other lecture that failed once, and
    /// puts behind it the writes `(id, class, digest)` in order. With slow retries none is sent.
    fn waiting(&self, writes: &[(&str, &str, &str)]) {
        self.modes("b0", &["transient", "ok"]);
        self.grade("Bio", "b0", "digests/b.md").unwrap();
        assert!(
            until(WAIT, || self
                .queue()
                .lanes
                .first()
                .is_some_and(|lane| lane.writes[0].attempts == 1)),
            "the head never failed: {:?}",
            self.calls()
        );
        for (id, class, digest) in writes {
            self.grade(class, id, digest).unwrap();
        }
    }
}

fn pipes_dir_for_run(run: &Running) -> PathBuf {
    run.scratch.root.join("pipes")
}

/// The card ids the worker saved, in order.
fn landed_in(run: &Running) -> Vec<String> {
    fs::read_to_string(run.scratch.root.join("landed"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn argv_calls(here: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(here.join("argv"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            line.split('\u{1f}')
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect::<Vec<String>>()
        })
        .collect()
}

/// The queue file as a past run left it, in the settings folder.
fn leave(scratch: &common::Scratch, lanes: Value, held: Value) {
    let folder = scratch.dirs().config().to_path_buf();
    fs::create_dir_all(&folder).unwrap();
    fs::write(
        folder.join(FILE),
        json!({"version": 1, "lanes": lanes, "held": held}).to_string(),
    )
    .unwrap();
}

fn write_json(root: &Path, class: &str, id: &str, digest: &str) -> Value {
    json!({
        "write_id": format!("00000000-0000-4000-8000-{:012x}", id.bytes().map(u64::from).sum::<u64>()),
        "args": {"root": root.to_string_lossy(), "course": class, "action": "grade", "id": id,
                 "result": "mastered", "digest": digest},
        "attempts": 0,
        "first_failed_at": null,
    })
}

fn hold_json(root: &Path, class: &str, digest: &str, sha: &str, ids: &[&str]) -> Value {
    json!({
        "root": root.to_string_lossy(), "course": class, "digest": digest, "digest_sha256": sha,
        "writes": ids.iter().map(|id| write_json(root, class, id, digest)).collect::<Vec<_>>(),
    })
}

// --- the hold of a Replace ------------------------------------------------------------------------

#[test]
fn a_replace_holds_the_lectures_waiting_grades_in_one_change_and_a_success_drops_them() {
    let mut w = world_with(slow());
    w.replace_holds();
    // b0 fails once and waits an hour; the rest wait behind it, three of them of the lecture, in
    // both spellings of its digest, and one of another lecture.
    w.waiting(&[
        ("a1", "Bio", "digests/a.md"),
        ("b1", "Bio", "digests/b.md"),
        ("a2", "Bio", "Bio/digests/a.md"),
        ("a3", "Bio", "digests/a.md"),
    ]);
    assert_eq!(w.lane_ids("Bio"), ["b0", "a1", "b1", "a2", "a3"]);

    let replacing = w.replacing();
    w.replace_reached();
    // The worker is asked for the Replace, and by then the lecture's grades are in `held`, in one
    // hold, with the digest's hash, and the other lecture's stay in the lane.
    assert_eq!(w.lane_ids("Bio"), ["b0", "b1"]);
    assert_eq!(w.held_ids(), ["a1", "a2", "a3"]);
    let file = w.file();
    assert_eq!(file["held"].as_array().unwrap().len(), 1);
    assert_eq!(file["held"][0]["course"], "Bio");
    assert_eq!(file["held"][0]["digest"], "digests/a.md");
    assert_eq!(
        file["held"][0]["digest_sha256"],
        sha256_hex(DIGEST_A.as_bytes())
    );
    assert_eq!(file["held"][0]["writes"].as_array().unwrap().len(), 3);
    // The class was told its count dropped by the three.
    assert_eq!(w.counts("Bio").last(), Some(&2));
    // A grade of the lecture made while the Replace runs joins the hold; one of the other lecture
    // does not.
    w.grade("Bio", "a4", "digests/a.md").unwrap();
    w.grade("Bio", "b2", "digests/b.md").unwrap();
    assert_eq!(w.held_ids(), ["a1", "a2", "a3", "a4"]);
    assert_eq!(w.lane_ids("Bio"), ["b0", "b1", "b2"]);

    w.replace_go();
    let done = replacing.join().unwrap().unwrap();
    assert_eq!(done.digest_file, "digests/a.md");
    // A success dropped them: the file holds none, and a flush sends the rest and no grade of the
    // lecture, now or later.
    assert!(w.queue().held.is_empty(), "{:?}", w.queue().held);
    assert_eq!(w.file()["held"], json!([]));
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.landed(), ["b0", "b1", "b2"]);
    assert!(
        w.sent().iter().all(|id| !id.starts_with('a')),
        "{:?}",
        w.sent()
    );
    // Nothing of the lecture is left in the file, so a restart sends none of it either.
    let file = w.file().to_string();
    for id in ["a1", "a2", "a3", "a4"] {
        assert!(
            !file.contains(&format!("\"{id}\"")),
            "{id} is in the file: {file}"
        );
    }
    // Nothing was announced as a dropped grade: the lecture was reset, which the user asked for.
    assert!(w.dropped().is_empty());
    let log = w.run.log();
    assert!(log.contains("dropped 4 held grades"), "{log}");
}

#[test]
fn a_failed_replace_puts_the_held_grades_back_at_the_front_of_their_lane_and_each_is_sent_once() {
    let mut w = world_with(slow());
    w.replace_holds();
    fs::write(w.here().join("replace-fails"), "x").unwrap();
    w.waiting(&[
        ("a1", "Bio", "digests/a.md"),
        ("b1", "Bio", "digests/b.md"),
        ("a2", "Bio", "digests/a.md"),
    ]);
    let replacing = w.replacing();
    w.replace_reached();
    w.grade("Bio", "a3", "digests/a.md").unwrap();
    assert_eq!(w.held_ids(), ["a1", "a2", "a3"]);
    w.replace_go();
    let error = replacing.join().unwrap().unwrap_err();
    assert_eq!(error.message, "Replace refused");
    // Back at the front of the lane, in the order they were made, and the hold is gone.
    assert!(w.queue().held.is_empty());
    assert_eq!(w.lane_ids("Bio"), ["a1", "a2", "a3", "b0", "b1"]);
    assert_eq!(w.counts("Bio").last(), Some(&5));
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.landed(), ["a1", "a2", "a3", "b0", "b1"]);
    let sent = w.sent();
    for id in ["a1", "a2", "a3", "b1"] {
        assert_eq!(
            sent.iter().filter(|sent| *sent == id).count(),
            1,
            "{id} once: {sent:?}"
        );
    }
}

#[test]
fn a_grade_on_its_way_is_waited_for_before_the_reset_and_a_write_that_landed_is_not_held() {
    let mut w = world();
    w.replace_holds();
    fs::write(w.here().join("replace-fails"), "x").unwrap();
    w.holdable("a1");
    w.modes("a1", &["hold"]);
    w.grade("Bio", "a1", "digests/a.md").unwrap();
    w.reached("a1");
    w.grade("Bio", "a2", "digests/a.md").unwrap();
    let replacing = w.replacing();
    // The Replace waits: the worker is not asked for it while the grade is on its way.
    assert!(until(WAIT, || w.held_ids().len() == 2), "{:?}", w.queue());
    assert_eq!(w.replaces(), 0);
    w.go("a1");
    w.replace_reached();
    // The grade landed before the worker was asked for the Replace.
    assert_eq!(w.landed(), ["a1"]);
    assert_eq!(w.held_ids(), ["a2"]);
    w.replace_go();
    // The Replace fails: only the write that waited is put back. The one that landed is not sent
    // again.
    assert!(replacing.join().unwrap().is_err());
    w.drained();
    assert_eq!(w.sent(), ["a1", "a2"]);
    assert_eq!(w.landed(), ["a1", "a2"]);
}

#[test]
fn a_grade_on_its_way_that_fails_joins_the_hold_is_not_tried_again_and_is_not_announced_dropped() {
    let mut w = world();
    w.replace_holds();
    w.holdable("a1");
    w.modes("a1", &["hold-then-fail", "ok"]);
    w.grade("Bio", "a1", "digests/a.md").unwrap();
    w.reached("a1");
    let replacing = w.replacing();
    assert!(until(WAIT, || w.held_ids() == ["a1"]), "{:?}", w.queue());
    w.go("a1");
    w.replace_reached();
    assert_eq!(w.held_ids(), ["a1"]);
    w.replace_go();
    replacing.join().unwrap().unwrap();
    // Dropped with the hold: it was sent once, and no word of a dropped grade.
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.sent(), ["a1"]);
    assert!(w.landed().is_empty());
    assert!(w.dropped().is_empty());
    assert!(w.queue().is_empty());
}

#[test]
fn a_replace_gives_up_waiting_for_a_grade_that_never_ends_and_the_grades_go_back() {
    let mut w = world();
    w.replace_holds();
    w.watch("n");
    w.pipe("never");
    w.modes("n", &["never"]);
    w.grade("Bio", "n", "digests/a.md").unwrap();
    w.reached("n");
    w.grade("Bio", "a2", "digests/a.md").unwrap();
    let began = Instant::now();
    let error = replace_lecture(w.core(), replace_args(&w.root)).unwrap_err();
    // The wait is the one a Replace gives the library's lock, and it answers as that does.
    assert_eq!(error.kind, ErrorKind::Busy);
    assert_eq!(error.message, "The library is busy. Try again in a moment.");
    assert!(began.elapsed() < Duration::from_secs(30));
    assert_eq!(w.replaces(), 0, "nothing was asked of the worker");
    // Both writes are back where they were: the one on its way is still at the head.
    assert!(w.queue().held.is_empty());
    assert_eq!(w.lane_ids("Bio"), ["n", "a2"]);
    // Core's end kills the worker that never ends.
}

#[test]
fn a_quit_ends_the_wait_for_a_grade_on_its_way_and_the_grades_go_back() {
    let mut w = world_with(patient());
    w.replace_holds();
    w.watch("n");
    w.pipe("never");
    w.modes("n", &["never"]);
    w.grade("Bio", "n", "digests/a.md").unwrap();
    w.reached("n");
    w.grade("Bio", "a2", "digests/a.md").unwrap();
    let replacing = w.replacing();
    assert!(until(WAIT, || w.held_ids().len() == 2), "{:?}", w.queue());
    w.core().begin_quit();
    let error = replacing.join().unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy);
    assert_eq!(w.replaces(), 0);
    assert!(w.queue().held.is_empty());
    assert_eq!(w.lane_ids("Bio"), ["n", "a2"]);
}

#[test]
fn a_grade_that_meets_the_library_a_replace_holds_fails_once_is_kept_and_lands_after_it() {
    // A grade of another lecture and a Replace both want the library: the grade is told it is busy,
    // which counts as one failure and keeps it; the Replace is not made to wait for it; and the
    // grade lands once the Replace is over.
    let mut w = world_with(slow());
    w.replace_holds();
    fs::write(w.here().join("busy-while-replacing"), "x").unwrap();
    let replacing = w.replacing();
    w.replace_reached();
    w.grade("Bio", "b1", "digests/b.md").unwrap();
    assert!(
        until(WAIT, || w
            .queue()
            .lanes
            .first()
            .is_some_and(|lane| lane.writes[0].attempts == 1)),
        "the grade never met the busy library: {:?}",
        w.calls()
    );
    assert_eq!(w.sent(), ["b1"]);
    // The Replace goes on and ends with no word of the grade.
    w.replace_go();
    replacing.join().unwrap().unwrap();
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.sent(), ["b1", "b1"]);
    assert_eq!(w.landed(), ["b1"]);
    assert!(w.dropped().is_empty());
}

#[test]
fn a_replace_does_not_wait_for_a_grade_of_another_lecture_that_is_on_its_way() {
    let mut w = world();
    w.replace_holds();
    w.holdable("b1");
    w.modes("b1", &["hold"]);
    w.grade("Bio", "b1", "digests/b.md").unwrap();
    w.reached("b1");
    let replacing = w.replacing();
    // The worker is asked for the Replace while the other lecture's grade is still on its way.
    w.replace_reached();
    assert!(w.held_ids().is_empty(), "{:?}", w.queue());
    assert_eq!(w.lane_ids("Bio"), ["b1"]);
    assert!(w.landed().is_empty());
    w.replace_go();
    replacing.join().unwrap().unwrap();
    w.go("b1");
    w.drained();
    assert_eq!(w.landed(), ["b1"]);
}

#[test]
fn a_replace_with_no_waiting_grade_still_holds_one_made_meanwhile_and_leaves_nothing() {
    let mut w = world();
    w.replace_holds();
    let replacing = w.replacing();
    w.replace_reached();
    // The hold is open and has nothing yet: a grade of the lecture made now joins it.
    assert_eq!(w.queue().held.len(), 1);
    assert!(w.held_ids().is_empty());
    w.grade("Bio", "a1", "digests/a.md").unwrap();
    assert_eq!(w.held_ids(), ["a1"]);
    assert!(w.queue().lanes.is_empty(), "{:?}", w.queue().lanes);
    w.replace_go();
    replacing.join().unwrap().unwrap();
    assert_eq!(w.file()["held"], json!([]));
    assert_eq!(w.file()["lanes"], json!([]));
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert!(w.sent().is_empty(), "{:?}", w.sent());
    // The lane that kept its names for the hold is gone with it.
    assert!(
        until(WAIT, || w.core().grade_lanes() == (0, 0)),
        "{:?}",
        w.core().grade_lanes()
    );
}

#[test]
fn a_second_hold_of_the_lecture_keeps_what_the_first_lets_go() {
    let w = world_with(slow());
    w.waiting(&[("a1", "Bio", "digests/a.md"), ("a2", "Bio", "digests/a.md")]);
    let root = w.root.to_string_lossy().into_owned();
    let first = w.core().hold_grades(&root, "Bio", "digests/a.md").unwrap();
    let second = w
        .core()
        .hold_grades(&root, "Bio", "Bio/digests/a.md")
        .unwrap();
    assert_eq!(w.held_ids(), ["a1", "a2"]);
    assert_eq!(w.queue().held.len(), 1, "one entry for both holds");
    first.release();
    // Still held: the second hold is open.
    assert_eq!(w.held_ids(), ["a1", "a2"]);
    assert_eq!(w.lane_ids("Bio"), ["b0"]);
    second.discard();
    // The second one's Replace was done: they are dropped.
    assert!(w.queue().held.is_empty());
    assert_eq!(w.lane_ids("Bio"), ["b0"]);
}

#[test]
fn a_second_hold_does_not_judge_again_what_the_first_one_holds() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    setup.worker = worker;
    setup.timings = Some(slow());
    // The start's check of the first entry waits for a digest that is a pipe, so it has not judged
    // h1, which the last run held with the hash the digest has now.
    let pipe = Fifo::new(&root.join("Bio/digests"), "f.md");
    leave(
        &setup.scratch,
        json!([]),
        json!([
            hold_json(&root, "Bio", "digests/f.md", "00", &["g1"]),
            hold_json(
                &root,
                "Bio",
                "digests/a.md",
                &sha256_hex(DIGEST_A.as_bytes()),
                &["h1"]
            )
        ]),
    );
    let run = setup.start();
    let text = root.to_string_lossy().into_owned();
    let first = run.core.hold_grades(&text, "Bio", "digests/a.md").unwrap();
    // The first Replace goes on and the digest changes under it; a second one that opens the same
    // lecture meets the entry the first one has open, and does not judge it.
    fs::write(root.join("Bio/digests/a.md"), "# A after\n").unwrap();
    let second = run.core.hold_grades(&text, "Bio", "digests/a.md").unwrap();
    let held = |run: &Running| -> Vec<String> {
        run.core
            .pending_writes()
            .snapshot()
            .held
            .iter()
            .filter(|hold| hold.digest == "digests/a.md")
            .flat_map(|hold| ids_of(&hold.writes))
            .collect()
    };
    assert_eq!(held(&run), ["h1"]);
    first.release();
    assert_eq!(held(&run), ["h1"], "the second Replace still holds it");
    second.release();
    assert!(held(&run).is_empty());
    pipe.signal(WAIT);
}

#[test]
fn a_replace_that_is_done_says_so_when_the_file_cannot_be_written_and_a_later_grade_is_sent() {
    let mut w = world_with(slow());
    w.replace_holds();
    w.waiting(&[("a1", "Bio", "digests/a.md")]);
    let replacing = w.replacing();
    w.replace_reached();
    assert_eq!(w.held_ids(), ["a1"]);
    // The file can't be written from here on; the Replace ends all the same, and says it is done.
    let folder = w
        .core()
        .pending_writes()
        .path()
        .parent()
        .unwrap()
        .to_path_buf();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
    let restore = Restore(folder);
    w.replace_go();
    let done = replacing.join().unwrap().unwrap();
    assert_eq!(done.digest_file, "digests/a.md");
    // The hold is gone in memory: the grade is not sent, and a later grade of the lecture goes
    // as any other would.
    assert!(w.queue().held.is_empty());
    drop(restore);
    w.grade("Bio", "a2", "digests/a.md").unwrap();
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.landed(), ["b0", "a2"]);
    assert!(!w.sent().contains(&"a1".to_string()), "{:?}", w.sent());
    assert_eq!(w.file()["held"], json!([]));
}

#[test]
fn a_replace_whose_hold_cannot_be_written_says_so_before_anything_is_reset() {
    let w = world_with(slow());
    w.waiting(&[("a1", "Bio", "digests/a.md")]);
    let folder = w
        .core()
        .pending_writes()
        .path()
        .parent()
        .unwrap()
        .to_path_buf();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
    let restore = Restore(folder);
    let error = replace_lecture(w.core(), replace_args(&w.root)).unwrap_err();
    drop(restore);
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.contains("Replace was not started"),
        "{}",
        error.message
    );
    assert_eq!(w.replaces(), 0, "the worker was not asked");
    // No hold is open, and the grade is where it was.
    assert!(w.queue().held.is_empty());
    assert_eq!(w.lane_ids("Bio"), ["b0", "a1"]);
    // A grade made after is queued as usual, not held.
    w.grade("Bio", "a2", "digests/a.md").unwrap();
    assert_eq!(w.lane_ids("Bio"), ["b0", "a1", "a2"]);
}

struct Restore(PathBuf);

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

#[test]
fn a_hold_that_is_dropped_without_being_settled_puts_the_grades_back_also_after_a_panic() {
    let w = world_with(slow());
    w.waiting(&[("a1", "Bio", "digests/a.md"), ("a2", "Bio", "digests/a.md")]);
    // Dropped at once.
    let root = w.root.to_string_lossy().into_owned();
    let hold = w.core().hold_grades(&root, "Bio", "digests/a.md").unwrap();
    assert_eq!(w.held_ids(), ["a1", "a2"]);
    drop(hold);
    assert!(w.queue().held.is_empty());
    assert_eq!(w.lane_ids("Bio"), ["a1", "a2", "b0"]);
    // Dropped by a panic.
    let core = w.core().clone();
    let panicked = std::thread::spawn(move || {
        let _hold = core.hold_grades(&root, "Bio", "digests/a.md").unwrap();
        panic!("the Replace fell over");
    })
    .join();
    assert!(panicked.is_err());
    assert!(w.queue().held.is_empty());
    assert_eq!(w.lane_ids("Bio"), ["a1", "a2", "b0"]);
}

#[test]
fn the_grades_of_both_spellings_of_the_class_and_of_the_digest_are_one_hold() {
    let mut w = world_with(slow());
    w.replace_holds();
    // A second name for the same folder, as a volume that does not tell two spellings apart has.
    symlink(w.root.join("Bio"), w.root.join("BIO-alias")).unwrap();
    w.waiting(&[("a1", "Bio", "digests/a.md")]);
    w.grade("BIO-alias", "a2", "BIO-alias/digests/a.md")
        .unwrap();
    w.grade("BIO-alias", "b1", "digests/b.md").unwrap();
    // The lane of the other spelling gives its writes to the class's lane and ends.
    assert!(
        until(WAIT, || w.queue().lanes.len() == 1
            && w.lane_ids("Bio").len() == 4),
        "one lane: {:?}",
        w.queue().lanes
    );
    let replacing = w.replacing();
    w.replace_reached();
    assert_eq!(w.held_ids(), ["a1", "a2"]);
    // A grade made in the other spelling while the hold is open joins it all the same.
    w.grade("BIO-alias", "a3", "digests/a.md").unwrap();
    assert!(until(WAIT, || w.held_ids().len() == 3), "{:?}", w.queue());
    assert_eq!(w.held_ids(), ["a1", "a2", "a3"]);
    assert_eq!(w.queue().held.len(), 1);
    w.replace_go();
    replacing.join().unwrap().unwrap();
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.landed(), ["b0", "b1"]);
}

#[test]
fn a_grade_whose_digest_is_spelled_as_a_card_holds_it_joins_the_hold_on_its_lecture() {
    let mut w = world();
    w.replace_holds();
    let replacing = w.replacing();
    w.replace_reached();
    // The hold is open on `digests/a.md`: a grade of the lecture made now joins it, however the
    // card spells the digest, and a grade of the other lecture does not.
    for (id, digest) in [
        ("a1", "a.md"),
        ("a2", "digests\\a.md"),
        ("a3", "Older/digests/a.md"),
        ("a4", "Bio/digests/a.md"),
    ] {
        w.grade("Bio", id, digest).unwrap();
    }
    w.grade("Bio", "b1", "b.md").unwrap();
    assert_eq!(w.held_ids(), ["a1", "a2", "a3", "a4"], "{:?}", w.queue());
    assert_eq!(w.lane_ids("Bio"), ["b1"]);
    w.replace_go();
    replacing.join().unwrap().unwrap();
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    // The Replace dropped the grades it held; the other lecture's was sent.
    assert_eq!(w.sent(), ["b1"]);
    assert_eq!(w.file()["held"], json!([]));
}

// --- a restart and the held grades ----------------------------------------------------------------

/// A Core made on a queue file a past run left, with a library of its own and the quick retries.
fn restart_with(
    held: impl FnOnce(&Path, &Path) -> Value,
    prepare: impl FnOnce(&Path, &Path),
) -> (Running, PathBuf, PathBuf) {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    setup.worker = worker;
    setup.timings = Some(quick());
    let unlisted = library_in(&setup.scratch, "unlisted");
    make_library(&unlisted);
    prepare(&root, &unlisted);
    let held = held(&root, &unlisted);
    leave(&setup.scratch, json!([]), held);
    (setup.start(), root, unlisted)
}

#[test]
fn a_start_sends_held_grades_whose_digest_still_has_its_hash_and_drops_the_rest() {
    let (run, root, _) = restart_with(
        |root, unlisted| {
            json!([
                hold_json(
                    root,
                    "Bio",
                    "digests/a.md",
                    &sha256_hex(DIGEST_A.as_bytes()),
                    &["h1", "h2"]
                ),
                hold_json(
                    root,
                    "Bio",
                    "digests/b.md",
                    &sha256_hex(b"# B before\n"),
                    &["changed"]
                ),
                hold_json(
                    root,
                    "Chem",
                    "digests/gone.md",
                    &sha256_hex(b"x"),
                    &["no-digest"]
                ),
                hold_json(
                    root,
                    "Missing",
                    "digests/a.md",
                    &sha256_hex(b"x"),
                    &["no-class"]
                ),
                hold_json(
                    unlisted,
                    "Bio",
                    "digests/a.md",
                    &sha256_hex(DIGEST_A.as_bytes()),
                    &["no-library"]
                ),
            ])
        },
        |_, _| {},
    );
    let pending = run.core.pending_writes().clone();
    assert!(
        until(WAIT, || pending.snapshot().is_empty()),
        "{:?}",
        pending.snapshot()
    );
    let argv = fs::read_to_string(run.scratch.root.join("argv")).unwrap_or_default();
    let sent: Vec<String> = argv_calls(&run.scratch.root)
        .iter()
        .filter_map(|call| id_of(call))
        .collect();
    assert_eq!(sent, ["h1", "h2"], "in the order they were held: {argv}");
    let file: Value = serde_json::from_str(&fs::read_to_string(pending.path()).unwrap()).unwrap();
    assert_eq!(file["held"], json!([]));
    let log = run.log();
    assert!(log.contains("digest has changed"), "{log}");
    assert!(log.contains("digest is not there"), "{log}");
    assert!(log.contains("class folder is gone"), "{log}");
    assert!(log.contains("not in the settings"), "{log}");
    drop(root);
}

#[test]
fn a_start_does_not_wait_for_the_hash_of_a_digest_that_does_not_answer() {
    // The digest is a pipe nobody writes to: reading it would never end.
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    setup.worker = worker;
    setup.timings = Some(quick());
    let pipe = Fifo::new(&root.join("Bio/digests"), "c.md");
    leave(
        &setup.scratch,
        json!([]),
        json!([hold_json(
            &root,
            "Bio",
            "digests/c.md",
            &sha256_hex(b"x"),
            &["c1"]
        )]),
    );
    // `start` returns: the hash is not taken on its thread.
    let run = setup.start();
    assert_eq!(run.core.pending_writes().snapshot().held.len(), 1);
    // A grade made now is queued and waits for the start's checks, which wait for the hash.
    study_progress(
        &run.core,
        write_args(&root, "Bio", "grade", "new", Some("digests/b.md")),
    )
    .unwrap();
    assert!(!argv_calls(&run.scratch.root)
        .iter()
        .any(|call| id_of(call).is_some()));
    // The pipe answers (a different text): the hold is dropped, and the lane goes on.
    pipe.signal(WAIT);
    let pending = run.core.pending_writes().clone();
    assert!(until(WAIT, || pending.snapshot().is_empty()));
    let sent: Vec<String> = argv_calls(&run.scratch.root)
        .iter()
        .filter_map(|call| id_of(call))
        .collect();
    assert_eq!(sent, ["new"]);
}

#[test]
fn a_replace_that_was_cut_off_leaves_its_hold_in_the_file_and_the_next_start_sends_it_if_the_digest_is_as_it_was(
) {
    let mut w = world_with(slow());
    w.replace_holds();
    w.waiting(&[("a1", "Bio", "digests/a.md"), ("a2", "Bio", "digests/a.md")]);
    let replacing = w.replacing();
    w.replace_reached();
    // The file at this moment, as a crash would leave it: the hold, and the lane without them.
    let file = w.file();
    assert_eq!(file["held"][0]["writes"].as_array().unwrap().len(), 2);
    assert_eq!(file["lanes"][0]["writes"].as_array().unwrap().len(), 1);
    let copy = w.here().join("queue-at-the-crash.json");
    fs::write(&copy, file.to_string()).unwrap();
    w.replace_go();
    replacing.join().unwrap().unwrap();

    // The next start, on that file and a digest that is as it was, sends the held grades before
    // the lane's own write, once each.
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    setup.worker = worker;
    setup.timings = Some(quick());
    // The paths in the copy are the first world's: make them this one's.
    let text = fs::read_to_string(&copy).unwrap().replace(
        &w.root.to_string_lossy().into_owned(),
        &root.to_string_lossy(),
    );
    let folder = setup.scratch.dirs().config().to_path_buf();
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(FILE), text).unwrap();
    let run = setup.start();
    let pending = run.core.pending_writes().clone();
    assert!(until(WAIT, || pending.snapshot().is_empty()));
    let sent: Vec<String> = argv_calls(&run.scratch.root)
        .iter()
        .filter_map(|call| id_of(call))
        .collect();
    assert_eq!(sent, ["a1", "a2", "b0"]);
}

// --- a library that leaves the settings -----------------------------------------------------------

#[test]
fn a_save_that_drops_a_library_drops_its_queued_and_held_grades_and_sends_none_after_it() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (setup, kept) = setup.with_library("lib", true);
    let (mut setup, second) = setup.with_library("second", false);
    make_library(&kept);
    make_library(&second);
    setup.worker = worker;
    setup.timings = Some(Timings {
        import_repo_lock: Duration::from_secs(60),
        ..slow()
    });
    let mut w = World {
        run: setup.start(),
        root: second.clone(),
        pipes: HashMap::new(),
    };
    w.replace_holds();
    // In the second library: a grade of the lecture on its way that never ends, one of the other
    // lecture behind it, and one of the lecture that the Replace's hold takes.
    w.watch("n");
    w.pipe("never");
    w.modes("n", &["never"]);
    w.grade("Bio", "n", "digests/a.md").unwrap();
    w.reached("n");
    w.grade("Bio", "q1", "digests/b.md").unwrap();
    w.grade("Bio", "h1", "digests/a.md").unwrap();
    // In the first library, one that waits for its retry and must stay.
    w.modes("keep", &["transient", "ok"]);
    study_progress(
        w.core(),
        write_args(&kept, "Bio", "grade", "keep", Some("digests/b.md")),
    )
    .unwrap();
    assert!(until(WAIT, || w.queue().lanes.iter().any(|lane| lane.root
        == kept.to_string_lossy()
        && lane.writes[0].attempts == 1)));
    // The Replace waits for the grade on its way, with its hold open.
    let replacing = w.replacing();
    assert!(until(WAIT, || w.held_ids().len() == 2), "{:?}", w.queue());
    let second_text = second.to_string_lossy().into_owned();
    let began = Instant::now();
    edit(w.core(), |settings| {
        settings
            .knowledge_roots
            .retain(|entry| entry.path != second_text);
    })
    .unwrap();
    // The save did not wait for the grade on its way.
    assert!(began.elapsed() < Duration::from_secs(30));
    // Of the second library nothing is left in the file, the held grades included. The first
    // library's grade is.
    let queue = w.queue();
    assert!(queue.held.is_empty(), "{:?}", queue.held);
    assert_eq!(queue.lanes.len(), 1, "{:?}", queue.lanes);
    assert_eq!(queue.lanes[0].root, kept.to_string_lossy());
    assert_eq!(ids_of(&queue.lanes[0].writes), ["keep"]);
    assert!(!w.file().to_string().contains(&second_text));
    // The class of that library was told it has nothing unsaved.
    let told = w.events().into_iter().any(|event| {
        matches!(&event, CoreEvent::GradesChanged { root, course, unsaved: 0, .. }
            if *root == second && course == "Bio")
    });
    assert!(told, "{:?}", w.events());
    let log = w.run.log();
    assert!(log.contains("library left the settings"), "{log}");
    assert!(!log.contains("q1") && !log.contains("h1"), "{log}");
    // The Replace goes on (its library is still a folder), and ends; whatever it answers, no grade
    // of the second library is sent afterwards.
    w.replace_reached();
    w.replace_go();
    let _ = replacing.join().unwrap();
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    let sent = w.sent();
    assert!(
        !sent.contains(&"q1".to_string()) && !sent.contains(&"h1".to_string()),
        "{sent:?}"
    );
    assert_eq!(sent.iter().filter(|id| *id == "n").count(), 1, "{sent:?}");
    assert!(w.landed().contains(&"keep".to_string()), "{:?}", w.landed());
}

#[test]
fn a_lane_made_under_a_link_is_marked_when_the_folder_the_link_leads_to_leaves_the_settings() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (setup, folder) = setup.with_library("lib", true);
    let (mut setup, second) = setup.with_library("second", false);
    make_library(&folder);
    make_library(&second);
    // The settings list the folder by the name the disk gives it (links resolved), which is the one
    // a lane's key has.
    let listed = fs::canonicalize(&folder).unwrap();
    let (before, after) = (
        folder.to_string_lossy().into_owned(),
        listed.to_string_lossy().into_owned(),
    );
    {
        let settings = setup.settings.as_mut().unwrap();
        for entry in &mut settings.knowledge_roots {
            if entry.path == before {
                entry.path = after.clone();
            }
        }
        settings.active_root = Some(after.clone());
        settings.knowledge_root = Some(after);
    }
    let folder = listed;
    let link = folder.with_file_name("lib-link");
    symlink(&folder, &link).unwrap();
    setup.worker = worker;
    setup.timings = Some(slow());
    // The grades are made under the link, which the settings do not list: only the folder is.
    let mut w = World {
        run: setup.start(),
        root: link,
        pipes: HashMap::new(),
    };
    w.holdable("n");
    w.modes("n", &["hold"]);
    w.grade("Bio", "n", "digests/b.md").unwrap();
    w.reached("n");
    w.grade("Bio", "q", "digests/b.md").unwrap();
    // The save that takes the folder out is held where it drops the grades, after it has marked the
    // lanes of the library.
    let dropping = Opened(Arc::new(Gate::default()));
    let at_drop = dropping.0.clone();
    let steps = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = steps.clone();
    w.core().set_lane_step_hook(Some(Arc::new(move |step, _| {
        seen.lock().unwrap().push(step.to_string());
        if step == "dropping" {
            at_drop.wait();
        }
    })));
    let saving = {
        let (core, name) = (w.core().clone(), folder.clone());
        std::thread::spawn(move || take_out(&core, &name))
    };
    assert!(dropping.held(1), "the save never came to the grades");
    // The grade on its way lands in that time: the lane is marked, so it ends and sends nothing
    // behind it.
    w.go("n");
    assert!(
        until(WAIT, || {
            steps.lock().unwrap().iter().any(|step| step == "ended") || w.sent().len() > 1
        }),
        "the lane neither ended nor sent: {:?}",
        steps.lock().unwrap()
    );
    assert_eq!(
        w.sent(),
        ["n"],
        "a grade was sent from a lane that had left"
    );
    dropping.open();
    saving.join().unwrap();
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.sent(), ["n"]);
}

#[test]
fn a_hold_a_library_left_with_is_not_one_that_a_hold_of_the_library_that_came_back_joins() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (setup, kept) = setup.with_library("lib", true);
    let (mut setup, second) = setup.with_library("second", false);
    make_library(&kept);
    make_library(&second);
    setup.worker = worker;
    setup.timings = Some(slow());
    let w = World {
        run: setup.start(),
        root: second.clone(),
        pipes: HashMap::new(),
    };
    let text = second.to_string_lossy().into_owned();
    // A Replace holds the lecture's grades, and the library leaves the settings and comes back
    // while it is still out.
    let first = w.core().hold_grades(&text, "Bio", "digests/a.md").unwrap();
    take_out(w.core(), &second);
    edit(w.core(), |settings| {
        core_support::list(settings, &second, false)
    })
    .unwrap();
    // A Replace of the same lecture in the library that is back is the only one that holds it now:
    // the grade made meanwhile is held with it, and not sent.
    let again = w.core().hold_grades(&text, "Bio", "digests/a.md").unwrap();
    w.grade("Bio", "g", "digests/a.md").unwrap();
    assert_eq!(w.held_ids(), ["g"], "{:?}", w.queue());
    assert_eq!(w.lane_ids("Bio"), Vec::<String>::new());
    // It ends before the old one does: the grade is put back at once, and is not kept for a Replace
    // of a library that had left.
    again.release();
    assert_eq!(
        w.held_ids(),
        Vec::<String>::new(),
        "the grade stayed held for the hold of a library that had left"
    );
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.landed(), ["g"]);
    first.release();
}

#[test]
fn a_start_judges_only_the_grades_the_last_run_left_and_not_one_made_since() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    setup.worker = worker;
    setup.timings = Some(quick());
    // The digest of a held grade is a pipe: the start's look at it waits until the test lets go, so
    // that the check of the queued grades, which comes after, can be made to wait for a new grade.
    fs::remove_file(root.join("Bio/digests/a.md")).unwrap();
    let digest = Fifo::new(&root.join("Bio/digests"), "a.md");
    leave(
        &setup.scratch,
        json!([lane_with(&root, "Gone", &["lost"])]),
        json!([hold_json(
            &root,
            "Bio",
            "digests/a.md",
            &sha256_hex(b"before"),
            &["h1"]
        )]),
    );
    let run = setup.start();
    let (opened, opened_rx) = channel::<()>();
    let (close, close_rx) = channel::<()>();
    let path = digest.path().to_path_buf();
    let holder = std::thread::spawn(move || {
        let writer = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let _ = opened.send(());
        let _ = close_rx.recv();
        drop(writer);
    });
    opened_rx
        .recv_timeout(WAIT)
        .expect("the start never looked at the held digest");
    // A grade of the class that is gone, made in this run, is in its lane when the check comes.
    study_progress(
        &run.core,
        write_args(&root, "Gone", "grade", "fresh", Some("digests/z.md")),
    )
    .unwrap();
    close.send(()).unwrap();
    holder.join().unwrap();
    assert!(
        until(WAIT, || run.log().contains("its lanes are let go")),
        "{}",
        run.log()
    );
    assert_eq!(flush_grades(&run.core, WAIT), 0);
    // Only the one the last run left is dropped; the new one is the caller's and is sent.
    let log = run.log();
    assert!(
        log.contains("dropped 1 queued grades of Gone"),
        "the grades the last run left were not the only ones judged: {log}"
    );
    let landed = fs::read_to_string(run.scratch.root.join("landed")).unwrap_or_default();
    assert_eq!(landed.lines().collect::<Vec<_>>(), ["fresh"], "{log}");
}

// --- how a lane is found and ended ------------------------------------------------------------------

#[test]
fn a_lane_that_exists_for_these_names_is_used_with_no_look_at_the_disk() {
    let mut w = world();
    w.holdable("g1");
    w.modes("g1", &["hold"]);
    w.grade("Bio", "g1", "digests/b.md").unwrap();
    w.reached("g1");
    let looks = Arc::new(Mutex::new(0usize));
    let counted = looks.clone();
    w.core().set_lane_look_hook(Some(Arc::new(move || {
        *counted.lock().unwrap() += 1;
    })));
    w.grade("Bio", "g2", "digests/b.md").unwrap();
    w.grade("Bio", "g3", "digests/b.md").unwrap();
    assert_eq!(*looks.lock().unwrap(), 0, "the disk was asked");
    w.go("g1");
    w.drained();
    assert_eq!(w.landed(), ["g1", "g2", "g3"]);
}

#[test]
fn new_names_are_in_the_file_before_the_disk_is_asked_and_one_lane_before_anything_of_it_is_sent() {
    let mut w = world();
    symlink(w.root.join("Bio"), w.root.join("BIO-alias")).unwrap();
    w.holdable("g1");
    w.modes("g1", &["hold"]);
    w.grade("Bio", "g1", "digests/b.md").unwrap();
    w.reached("g1");
    // The look at the disk is held where the lane asks it.
    let (reached_tx, reached_rx) = channel::<()>();
    let (go_tx, go_rx) = channel::<()>();
    let go_rx = Mutex::new(go_rx);
    let reached_tx: Mutex<Sender<()>> = Mutex::new(reached_tx);
    w.core().set_lane_look_hook(Some(Arc::new(move || {
        let _ = reached_tx.lock().unwrap().send(());
        let _ = go_rx.lock().unwrap().recv();
    })));
    assert_eq!(
        w.grade("BIO-alias", "g2", "digests/b.md").unwrap(),
        StudyProgress::Queued
    );
    reached_rx.recv_timeout(WAIT).expect("the look never began");
    // The disk has not answered, and the write is in the file, and nothing of it was sent.
    let file = w.file().to_string();
    assert!(file.contains("\"g2\""), "{file}");
    assert_eq!(w.sent(), ["g1"]);
    go_tx.send(()).unwrap();
    // The disk said it is the same class: one lane, g2 behind g1, and nothing was sent ahead.
    assert!(
        until(WAIT, || w.queue().lanes.len() == 1),
        "{:?}",
        w.queue().lanes
    );
    assert_eq!(w.lane_ids("Bio"), ["g1", "g2"]);
    w.core().set_lane_look_hook(None);
    w.go("g1");
    w.drained();
    assert_eq!(w.landed(), ["g1", "g2"]);
}

#[test]
fn flush_grades_returns_at_once_during_a_quit_when_nothing_is_on_its_way() {
    let w = world_with(slow());
    w.core().begin_quit();
    w.grade("Bio", "q1", "digests/b.md").unwrap();
    w.grade("Chem", "q2", "digests/b.md").unwrap();
    let began = Instant::now();
    assert_eq!(flush_grades(w.core(), Duration::from_secs(60)), 2);
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "it waited its whole time"
    );
    assert!(w.sent().is_empty());
}

#[test]
fn a_lanes_thread_is_gone_once_its_lane_is_empty_and_the_threads_of_core_are_back() {
    let mut w = world();
    let before = w.core().background_threads();
    w.holdable("g1");
    w.modes("g1", &["hold"]);
    w.grade("Bio", "g1", "digests/b.md").unwrap();
    w.reached("g1");
    assert_eq!(w.core().grade_lanes(), (1, 1), "one lane with a thread");
    w.go("g1");
    w.drained();
    assert!(
        until(WAIT, || w.core().grade_lanes() == (0, 0)),
        "{:?}",
        w.core().grade_lanes()
    );
    assert!(
        until(WAIT, || w.core().background_threads() <= before),
        "{} threads, were {before}",
        w.core().background_threads()
    );
}

// --- lanes that find their own thread, and callers that never wait for the disk -------------------

/// Holds every thread that calls `wait` until the test calls `open`.
#[derive(Default)]
struct Gate {
    state: Mutex<(usize, bool)>,
    changed: Condvar,
}

impl Gate {
    fn wait(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        self.changed.notify_all();
        while !state.1 {
            state = self.changed.wait(state).unwrap();
        }
    }

    /// Whether `count` threads are held, waiting at most `limit` for them.
    fn held(&self, count: usize, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        let mut state = self.state.lock().unwrap();
        while state.0 < count {
            let Some(left) = end.checked_duration_since(Instant::now()) else {
                return false;
            };
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
        true
    }

    fn open(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

/// A gate that is let go when the test ends, however it ends, so no thread stays held.
struct Opened(Arc<Gate>);

impl Opened {
    fn held(&self, count: usize) -> bool {
        self.0.held(count, WAIT)
    }

    fn open(&self) {
        self.0.open();
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        self.0.open();
    }
}

/// From now on every look at the disk a lane makes waits at the gate.
fn hold_looks(core: &Core) -> Opened {
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    core.set_lane_look_hook(Some(Arc::new(move || held.wait())));
    Opened(gate)
}

/// From now on the thread that reaches `step` for `class` waits at the gate before it goes on.
fn hold_step(core: &Core, step: &'static str, class: &'static str) -> Opened {
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    core.set_lane_step_hook(Some(Arc::new(move |reached, course| {
        if reached == step && course == class {
            held.wait();
        }
    })));
    Opened(gate)
}

/// From now on the thread of a lane for `class` that has ended its claim on the lane waits at the
/// gate before it goes.
fn hold_ended(core: &Core, class: &'static str) -> Opened {
    hold_step(core, "ended", class)
}

/// What a thread that was made for `work` answers, or `None` when it has not answered in `limit`.
fn answer_within<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx.recv_timeout(limit).ok()
}

/// A limit for what Core does at once: generous for a slow machine, and short enough to fail a call
/// that waits for something that never ends.
const AT_ONCE: Duration = Duration::from_secs(10);

/// A queue lane of `class` as a past run left it, with a write for each of `ids`.
fn lane_with(root: &Path, class: &str, ids: &[&str]) -> Value {
    json!({"root": root.to_string_lossy(), "course": class,
           "writes": ids.iter().map(|id| write_json(root, class, id, "digests/b.md")).collect::<Vec<_>>()})
}

#[test]
fn a_grade_made_as_a_lanes_thread_ends_gets_a_thread_of_its_own() {
    let w = world();
    let root = w.root.to_string_lossy().into_owned();
    // The hold of another lecture keeps the lane's names, so the lane stays in the table when its
    // thread ends with nothing to send.
    let _hold = w.core().hold_grades(&root, "Bio", "digests/a.md").unwrap();
    let ended = hold_ended(w.core(), "Bio");
    w.grade("Bio", "g1", "digests/b.md").unwrap();
    assert!(ended.held(1), "the lane's thread never ended");
    assert_eq!(w.landed(), ["g1"]);
    // The thread has ended its claim on the lane and has not gone yet: a grade made now is sent.
    w.grade("Bio", "g2", "digests/b.md").unwrap();
    assert!(
        until(Duration::from_secs(20), || w.landed() == ["g1", "g2"]),
        "g2 was left with no thread: landed {:?}, queued {:?}, lanes {:?}",
        w.landed(),
        w.lane_ids("Bio"),
        w.core().grade_lanes()
    );
}

#[test]
fn a_grade_made_after_a_lanes_thread_found_nothing_and_before_it_ends_is_sent_by_that_thread() {
    let w = world();
    let gate = Arc::new(Gate::default());
    let empty = Opened(gate.clone());
    let first = Arc::new(AtomicBool::new(true));
    w.core()
        .set_lane_step_hook(Some(Arc::new(move |step, course| {
            // The first time the thread of Bio finds nothing to send, once g1 has landed.
            if step == "empty" && course == "Bio" && first.swap(false, Ordering::SeqCst) {
                gate.wait();
            }
        })));
    w.grade("Bio", "g1", "digests/b.md").unwrap();
    assert!(
        empty.held(1),
        "the lane's thread never found its lane empty"
    );
    assert_eq!(w.landed(), ["g1"]);
    // The thread is on its way to end; the thread that is there is the one that must send g2, as no
    // other is started for a lane that has one.
    w.grade("Bio", "g2", "digests/b.md").unwrap();
    empty.open();
    assert!(
        until(Duration::from_secs(20), || w.landed() == ["g1", "g2"]),
        "g2 was left with no thread: landed {:?}, queued {:?}, lanes {:?}",
        w.landed(),
        w.lane_ids("Bio"),
        w.core().grade_lanes()
    );
}

#[test]
fn writes_put_back_as_a_lanes_thread_ends_get_a_thread_of_their_own() {
    let w = world();
    let root = w.root.to_string_lossy().into_owned();
    // The hold keeps the lane's names, so the lane stays in the table when it is empty.
    let hold = w.core().hold_grades(&root, "Bio", "digests/a.md").unwrap();
    let ended = hold_ended(w.core(), "Bio");
    w.grade("Bio", "a1", "digests/a.md").unwrap();
    assert!(ended.held(1), "the lane's thread never ended");
    assert_eq!(w.held_ids(), ["a1"]);
    // The thread has ended its claim on the lane and has not gone yet: the Replace fails and the
    // grade goes back to its lane.
    hold.release();
    assert!(
        until(Duration::from_secs(20), || w.landed() == ["a1"]),
        "a1 was put back with no thread: landed {:?}, queued {:?}, lanes {:?}",
        w.landed(),
        w.lane_ids("Bio"),
        w.core().grade_lanes()
    );
}

#[test]
fn a_thread_that_has_ended_neither_runs_beside_the_next_one_nor_clears_its_mark() {
    let mut w = world();
    w.holdable("g2");
    w.modes("g2", &["hold"]);
    // The hold of another lecture keeps the lane's names, so the lane is the same one for the next
    // thread.
    let root = w.root.to_string_lossy().into_owned();
    let _hold = w.core().hold_grades(&root, "Bio", "digests/a.md").unwrap();
    // The first thread of the lane fails once it has ended its claim on the lane.
    let gate = Arc::new(Gate::default());
    let ended = Opened(gate.clone());
    let fails = Arc::new(AtomicBool::new(true));
    w.core()
        .set_lane_step_hook(Some(Arc::new(move |step, course| {
            if step == "ended" && course == "Bio" && fails.swap(false, Ordering::SeqCst) {
                gate.wait();
                panic!("the thread that has ended its claim fails");
            }
        })));
    w.grade("Bio", "g1", "digests/b.md").unwrap();
    assert!(ended.held(1), "the lane's thread never ended");
    w.grade("Bio", "g2", "digests/b.md").unwrap();
    w.pipes["in-g2"].wait(Duration::from_secs(20));
    // The old thread fails now; g2 is on its way, and a grade made after it waits behind it.
    ended.open();
    w.grade("Bio", "g3", "digests/b.md").unwrap();
    assert!(
        !until(NOTHING, || w.sent().len() > 2),
        "a second thread sent beside the first: {:?}",
        w.sent()
    );
    assert_eq!(w.core().grade_lanes(), (1, 1));
    w.go("g2");
    w.drained();
    assert_eq!(w.landed(), ["g1", "g2", "g3"]);
    assert_eq!(w.sent(), ["g1", "g2", "g3"]);
}

#[test]
fn the_starts_merge_of_two_spellings_leaves_no_lane_without_a_thread() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    symlink(root.join("Bio"), root.join("BIO-alias")).unwrap();
    setup.worker = worker;
    setup.timings = Some(quick());
    // The start's check of the held grades waits for this digest, which is a pipe.
    let fifo = Fifo::new(&root.join("Bio/digests"), "f.md");
    // The last run left one lane for each spelling of the class.
    leave(
        &setup.scratch,
        json!([
            lane_with(&root, "Bio", &["y1"]),
            lane_with(&root, "BIO-alias", &["x1"])
        ]),
        json!([hold_json(&root, "Bio", "digests/f.md", "00", &["h1"])]),
    );
    let run = setup.start();
    // The thread of the second spelling's lane goes on from its second step only when the test
    // lets it, after the start has done its part.
    let gate = Arc::new(Gate::default());
    let held = Opened(gate.clone());
    let steps = Arc::new(AtomicUsize::new(0));
    run.core
        .set_lane_step_hook(Some(Arc::new(move |step, course| {
            if step == "idle" && course == "BIO-alias" && steps.fetch_add(1, Ordering::SeqCst) == 1
            {
                gate.wait();
            }
        })));
    // A grade of the second spelling, made while the start waits for the pipe.
    study_progress(
        &run.core,
        write_args(&root, "BIO-alias", "grade", "x2", Some("digests/b.md")),
    )
    .unwrap();
    fifo.signal(WAIT);
    assert!(
        until(WAIT, || run.log().contains("its lanes are let go")),
        "{}",
        run.log()
    );
    held.open();
    let landed = || -> Vec<String> {
        fs::read_to_string(run.scratch.root.join("landed"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    assert!(
        until(Duration::from_secs(20), || landed().len() == 3),
        "writes were left with no thread: landed {:?}, queued {:?}, lanes {:?}",
        landed(),
        run.core
            .pending_writes()
            .snapshot()
            .lanes
            .iter()
            .map(|lane| (lane.course.clone(), ids_of(&lane.writes)))
            .collect::<Vec<_>>(),
        run.core.grade_lanes()
    );
    // The file's order: the first spelling's lane, then the second's, then the grade made since.
    assert_eq!(landed(), ["y1", "x1", "x2"]);
}

#[test]
fn writes_a_lane_gives_to_the_lane_of_its_class_get_a_thread_when_that_lane_has_none() {
    let w = world();
    symlink(w.root.join("Bio"), w.root.join("BIO-alias")).unwrap();
    let root = w.root.to_string_lossy().into_owned();
    // The hold of another lecture keeps the class's lane in the table with nothing to send, and so
    // with no thread.
    let _hold = w.core().hold_grades(&root, "Bio", "digests/a.md").unwrap();
    assert_eq!(w.core().grade_lanes(), (1, 0));
    let looks = hold_looks(w.core());
    // A grade of the other spelling: its lane asks the disk, and is told it is the class's.
    w.grade("BIO-alias", "x1", "digests/b.md").unwrap();
    assert!(looks.held(1), "the lane's thread never asked the disk");
    looks.open();
    assert!(
        until(Duration::from_secs(20), || w.landed() == ["x1"]),
        "x1 was given to a lane with no thread: landed {:?}, queued {:?}, lanes {:?}",
        w.landed(),
        w.lane_ids("Bio"),
        w.core().grade_lanes()
    );
}

#[test]
fn a_grade_answers_at_once_while_the_look_at_the_disk_never_ends() {
    let w = world();
    let looks = hold_looks(w.core());
    let grade = |id: &'static str| {
        let core = w.core().clone();
        let args = write_args(&w.root, "Chem", "grade", id, Some("digests/x.md"));
        answer_within(AT_ONCE, move || study_progress(&core, args))
    };
    // New names: the write is in the file and the call is back, though the disk has not answered.
    let first = grade("c1").expect("the grade waited for the disk");
    assert_eq!(first.unwrap(), StudyProgress::Queued);
    assert!(looks.held(1), "the lane's thread never asked the disk");
    // Names that are being looked at.
    let second = grade("c2").expect("the grade waited for a look that was in progress");
    assert_eq!(second.unwrap(), StudyProgress::Queued);
    assert_eq!(w.lane_ids("Chem"), ["c1", "c2"]);
    assert!(
        w.sent().is_empty(),
        "a lane whose class is not known sent something: {:?}",
        w.sent()
    );
    looks.open();
    w.drained();
    assert_eq!(w.landed(), ["c1", "c2"]);
}

#[test]
fn a_replace_that_waits_for_a_look_that_never_ends_answers_busy_and_leaves_the_queue_as_it_was() {
    let w = world_with(slow());
    // Chem has a grade that failed and waits; Bio has no lane, so the Replace's look is a new one.
    w.modes("c0", &["transient", "ok"]);
    w.grade("Chem", "c0", "digests/x.md").unwrap();
    assert!(
        until(WAIT, || w
            .queue()
            .lanes
            .first()
            .is_some_and(|lane| lane.writes[0].attempts == 1)),
        "{:?}",
        w.calls()
    );
    let before = w.queue();
    let looks = hold_looks(w.core());
    let core = w.core().clone();
    let args = replace_args(&w.root);
    let answer = answer_within(AT_ONCE, move || replace_lecture(&core, args))
        .expect("the Replace waited for the look without an end");
    let error = answer.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy);
    assert_eq!(error.message, "The library is busy. Try again in a moment.");
    assert_eq!(w.replaces(), 0, "nothing was asked of the worker");
    assert_eq!(w.queue(), before);
    looks.open();
}

#[test]
fn a_quit_ends_the_replaces_wait_for_a_look_at_once() {
    let w = world_with(patient());
    let looks = hold_looks(w.core());
    let core = w.core().clone();
    let args = replace_args(&w.root);
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(replace_lecture(&core, args));
    });
    assert!(looks.held(1), "the Replace never asked the disk");
    w.core().begin_quit();
    let answer = rx
        .recv_timeout(AT_ONCE)
        .expect("the quit did not end the wait for the look");
    let error = answer.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy);
    assert_eq!(w.replaces(), 0);
    looks.open();
}

#[test]
fn a_replace_waits_for_the_look_and_for_a_grade_on_its_way_for_one_time_in_all() {
    // The look takes 5 s of the 6 s the Replace waits at most; the grade on its way never ends, so
    // the Replace gives up when the 6 s are over (6 s), not 6 s after the look (11 s): the two cases
    // are 5 s apart, and the bound is in the middle.
    let limit = Duration::from_secs(6);
    let mut w = world_with(Timings {
        import_repo_lock: limit,
        ..quick()
    });
    symlink(w.root.join("Bio"), w.root.join("BIO-alias")).unwrap();
    w.replace_holds();
    w.watch("n");
    w.pipe("never");
    w.modes("n", &["never"]);
    w.grade("Bio", "n", "digests/a.md").unwrap();
    w.reached("n");
    w.core().set_lane_look_hook(Some(Arc::new(|| {
        std::thread::sleep(Duration::from_secs(5));
    })));
    let began = Instant::now();
    let core = w.core().clone();
    let args = ReplaceLectureArgs {
        course: "BIO-alias".into(),
        ..replace_args(&w.root)
    };
    let error = replace_lecture(&core, args).unwrap_err();
    let took = began.elapsed();
    w.core().set_lane_look_hook(None);
    assert_eq!(error.kind, ErrorKind::Busy);
    assert_eq!(w.replaces(), 0);
    assert!(took >= Duration::from_secs(5), "{took:?}");
    assert!(
        took < Duration::from_millis(8500),
        "the look and the wait for the grade each had the whole time: {took:?}"
    );
    assert_eq!(w.lane_ids("Bio"), ["n"]);
}

#[test]
fn flush_grades_is_back_by_its_timeout_while_the_look_at_the_disk_never_ends() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    setup.worker = worker;
    setup.timings = Some(quick());
    // The start's check of the held grades waits for this digest, which is a pipe, so no lane is
    // let go yet and the last run's lane has no thread.
    let fifo = Fifo::new(&root.join("Bio/digests"), "f.md");
    leave(
        &setup.scratch,
        json!([lane_with(&root, "Chem", &["c1"])]),
        json!([hold_json(&root, "Bio", "digests/f.md", "00", &["h1"])]),
    );
    let run = setup.start();
    let looks = hold_looks(&run.core);
    let core = run.core.clone();
    let left = answer_within(AT_ONCE, move || {
        flush_grades(&core, Duration::from_millis(100))
    })
    .expect("flush_grades waited for the disk past its timeout");
    assert_eq!(left, 1);
    looks.open();
    fifo.signal(WAIT);
    let pending = run.core.pending_writes().clone();
    assert!(until(WAIT, || pending.snapshot().is_empty()));
}

#[test]
fn a_grade_made_later_in_the_first_spelling_does_not_pass_one_made_earlier_in_the_second() {
    let mut w = world();
    symlink(w.root.join("Bio"), w.root.join("BIO-alias")).unwrap();
    w.holdable("g1");
    w.modes("g1", &["hold"]);
    w.grade("Bio", "g1", "digests/b.md").unwrap();
    w.reached("g1");
    // The second spelling's lane has not been told what class it is.
    let looks = hold_looks(w.core());
    let core = w.core().clone();
    let args = write_args(&w.root, "BIO-alias", "grade", "g2", Some("digests/b.md"));
    answer_within(AT_ONCE, move || study_progress(&core, args))
        .expect("the grade waited for the disk")
        .unwrap();
    assert!(looks.held(1), "the lane's thread never asked the disk");
    w.grade("Bio", "g3", "digests/b.md").unwrap();
    w.go("g1");
    // g2 was made before g3, so g3 waits for the class of g2 to be known.
    assert!(
        !until(NOTHING, || w.sent().contains(&"g3".to_string())),
        "g3 was sent ahead of g2: {:?}",
        w.sent()
    );
    looks.open();
    w.drained();
    assert_eq!(w.landed(), ["g1", "g2", "g3"]);
}

#[test]
fn a_start_keeps_the_queued_grades_of_a_library_that_is_away_and_drops_those_of_a_class_that_is_gone(
) {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (setup, away) = setup.with_library("away", false);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    make_library(&away);
    // The drive of the second library is away: its folder is not there.
    fs::remove_dir_all(&away).unwrap();
    setup.worker = worker;
    // A write that is sent and fails waits out a long delay, so the queue is as the start left it.
    setup.timings = Some(slow());
    leave(
        &setup.scratch,
        json!([
            lane_with(&away, "Bio", &["q1", "q2"]),
            lane_with(&root, "Gone", &["lost"]),
        ]),
        json!([]),
    );
    let run = setup.start();
    assert!(
        until(WAIT, || run.log().contains("its lanes are let go")),
        "{}",
        run.log()
    );
    // The queued grades of the library that is away wait for it; the class that is gone from a
    // library that is there can't take its grades, so they are dropped, with a line in the log.
    let queue = run.core.pending_writes().snapshot();
    let lanes: Vec<(&str, Vec<String>)> = queue
        .lanes
        .iter()
        .map(|lane| (lane.root.as_str(), ids_of(&lane.writes)))
        .collect();
    assert_eq!(
        lanes,
        [(
            away.to_str().unwrap(),
            vec!["q1".to_string(), "q2".to_string()]
        )],
        "{queue:?}"
    );
    let log = run.log();
    assert!(
        log.contains("dropped 1 queued grades of Gone") && log.contains("the class folder is gone"),
        "{log}"
    );
    assert!(!log.contains("queued grades of Bio"), "{log}");
}

#[test]
fn a_start_keeps_the_held_grades_of_a_library_that_is_away_and_drops_those_of_a_missing_digest() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (setup, away) = setup.with_library("away", false);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    make_library(&away);
    // The drive of the second library is away: its folder is not there.
    fs::remove_dir_all(&away).unwrap();
    setup.worker = worker;
    setup.timings = Some(quick());
    leave(
        &setup.scratch,
        json!([]),
        json!([
            hold_json(
                &away,
                "Bio",
                "digests/a.md",
                &sha256_hex(DIGEST_A.as_bytes()),
                &["h1", "h2"]
            ),
            hold_json(
                &root,
                "Chem",
                "digests/gone.md",
                &sha256_hex(b"x"),
                &["gone"]
            ),
        ]),
    );
    let run = setup.start();
    assert!(
        until(WAIT, || run.log().contains("its lanes are let go")),
        "{}",
        run.log()
    );
    // The held grades of the library that is away wait for a later start; the digest that is
    // gone from a library that is there counts as changed.
    let queue = run.core.pending_writes().snapshot();
    assert_eq!(queue.held.len(), 1, "{:?}", queue.held);
    assert_eq!(queue.held[0].root, away.to_string_lossy());
    assert_eq!(ids_of(&queue.held[0].writes), ["h1", "h2"]);
    let log = run.log();
    assert!(
        log.contains("dropped 1 held grades of Chem") && log.contains("the digest is not there"),
        "{log}"
    );
    assert!(!log.contains("held grades of Bio"), "{log}");
    // The drive is back, and the digest is as it was: a Replace of that lecture meanwhile joins the
    // entry, and settles it as it does any.
    make_library(&away);
    let hold = run
        .core
        .hold_grades(&away.to_string_lossy(), "Bio", "digests/a.md")
        .unwrap();
    assert_eq!(run.core.pending_writes().snapshot().held.len(), 1);
    assert_eq!(
        ids_of(&run.core.pending_writes().snapshot().held[0].writes),
        ["h1", "h2"]
    );
    hold.discard();
    assert!(run.core.pending_writes().snapshot().held.is_empty());
}

// --- a Replace meets the grades a past run held ---------------------------------------------------

/// Where a Replace meets the held grades a past run left for its lecture.
#[derive(Clone, Copy)]
enum Meets {
    /// While the start is still checking another held entry, whose digest it can't read yet.
    DuringTheStartsCheck,
    /// In the same run, after a start that found the library away and kept the entry, once the
    /// library is back.
    AfterTheLibraryWasAway,
}

/// What was seen when a Replace of `digests/a.md` of Bio met the grade `h1` a past run left held
/// for it, with the hash the digest has now or another one.
struct Met {
    landed: Vec<String>,
    log: String,
    root: PathBuf,
    held: usize,
    failed: bool,
}

fn a_replace_meets_the_held_grades(meets: Meets, hash_matches: bool, replace_fails: bool) -> Met {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (setup, away) = setup.with_library("away", false);
    let (mut setup, lib) = setup.with_library("lib", true);
    make_library(&lib);
    make_library(&away);
    setup.worker = worker;
    setup.timings = Some(quick());
    let kept = if hash_matches {
        sha256_hex(DIGEST_A.as_bytes())
    } else {
        sha256_hex(b"# A before\n")
    };
    let (root, held, pipe) = match meets {
        Meets::DuringTheStartsCheck => {
            // The check of the first entry waits for a digest that is a pipe; it is two grades, so
            // that the line the start logs for them is not taken for the one for `h1`.
            let pipe = Fifo::new(&lib.join("Bio/digests"), "f.md");
            let held = json!([
                hold_json(&lib, "Bio", "digests/f.md", "00", &["g1", "g2"]),
                hold_json(&lib, "Bio", "digests/a.md", &kept, &["h1"]),
            ]);
            (lib.clone(), held, Some(pipe))
        }
        Meets::AfterTheLibraryWasAway => {
            fs::remove_dir_all(&away).unwrap();
            let held = json!([hold_json(&away, "Bio", "digests/a.md", &kept, &["h1"])]);
            (away.clone(), held, None)
        }
    };
    leave(&setup.scratch, json!([]), held);
    let run = setup.start();
    if let Meets::AfterTheLibraryWasAway = meets {
        assert!(
            until(WAIT, || run.log().contains("its lanes are let go")),
            "{}",
            run.log()
        );
        // The start kept the entry for a later start; the drive is back now.
        assert_eq!(run.core.pending_writes().snapshot().held.len(), 1);
        make_library(&away);
    }
    if replace_fails {
        fs::write(run.scratch.root.join("replace-fails"), "x").unwrap();
    }
    let answer = replace_lecture(&run.core, replace_args(&root));
    if let Some(pipe) = pipe {
        pipe.signal(WAIT);
    }
    assert!(
        until(WAIT, || run.log().contains("its lanes are let go")),
        "{}",
        run.log()
    );
    assert_eq!(flush_grades(&run.core, WAIT), 0);
    Met {
        landed: landed_in(&run),
        log: run.log(),
        root,
        held: run.core.pending_writes().snapshot().held.len(),
        failed: answer.is_err(),
    }
}

/// What a Replace must do with `h1` in each case, and say.
fn check_the_replace_judged_the_held_grades(meets: Meets, hash_matches: bool, replace_fails: bool) {
    let met = a_replace_meets_the_held_grades(meets, hash_matches, replace_fails);
    let root = met.root.to_string_lossy().into_owned();
    let changed =
        format!("dropped 1 held grades of Bio in {root} at start: the digest has changed");
    let reset = format!("dropped 1 held grades of Bio in {root}: the lecture was reset");
    let put_back = format!("put back 1 held grades of Bio in {root}: the lecture was not reset");
    assert_eq!(met.failed, replace_fails);
    assert_eq!(met.held, 0, "an entry stayed held:\n{}", met.log);
    if !hash_matches {
        // Judged as the start does: dropped, and neither reset nor put back.
        assert!(
            met.landed.is_empty(),
            "h1 was sent though its digest had changed: {:?}\n{}",
            met.landed,
            met.log
        );
        assert!(met.log.contains(&changed), "{}", met.log);
        assert!(!met.log.contains(&put_back), "{}", met.log);
        assert!(!met.log.contains(&reset), "{}", met.log);
    } else if replace_fails {
        assert_eq!(met.landed, ["h1"], "{}", met.log);
        assert!(met.log.contains(&put_back), "{}", met.log);
        assert!(!met.log.contains(&changed), "{}", met.log);
    } else {
        assert!(met.landed.is_empty(), "{:?}\n{}", met.landed, met.log);
        assert!(met.log.contains(&reset), "{}", met.log);
        assert!(!met.log.contains(&changed), "{}", met.log);
    }
}

#[test]
fn a_replace_that_fails_during_the_starts_check_puts_back_held_grades_whose_hash_is_as_kept() {
    check_the_replace_judged_the_held_grades(Meets::DuringTheStartsCheck, true, true);
}

#[test]
fn a_replace_that_fails_during_the_starts_check_drops_held_grades_whose_digest_changed() {
    check_the_replace_judged_the_held_grades(Meets::DuringTheStartsCheck, false, true);
}

#[test]
fn a_replace_that_succeeds_during_the_starts_check_drops_held_grades_whose_hash_is_as_kept() {
    check_the_replace_judged_the_held_grades(Meets::DuringTheStartsCheck, true, false);
}

#[test]
fn a_replace_that_succeeds_during_the_starts_check_drops_held_grades_whose_digest_changed() {
    check_the_replace_judged_the_held_grades(Meets::DuringTheStartsCheck, false, false);
}

#[test]
fn a_replace_that_fails_once_the_library_is_back_puts_back_held_grades_whose_hash_is_as_kept() {
    check_the_replace_judged_the_held_grades(Meets::AfterTheLibraryWasAway, true, true);
}

#[test]
fn a_replace_that_fails_once_the_library_is_back_drops_held_grades_whose_digest_changed() {
    check_the_replace_judged_the_held_grades(Meets::AfterTheLibraryWasAway, false, true);
}

#[test]
fn a_replace_that_succeeds_once_the_library_is_back_drops_held_grades_whose_hash_is_as_kept() {
    check_the_replace_judged_the_held_grades(Meets::AfterTheLibraryWasAway, true, false);
}

#[test]
fn a_replace_that_succeeds_once_the_library_is_back_drops_held_grades_whose_digest_changed() {
    check_the_replace_judged_the_held_grades(Meets::AfterTheLibraryWasAway, false, false);
}

#[test]
fn a_replace_whose_hold_cannot_be_written_leaves_the_entry_a_past_run_left_as_it_was_unjudged() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (setup, away) = setup.with_library("away", false);
    let (mut setup, lib) = setup.with_library("lib", true);
    make_library(&lib);
    make_library(&away);
    fs::remove_dir_all(&away).unwrap();
    setup.worker = worker;
    setup.timings = Some(quick());
    // The hash it kept is not the digest's: a Replace that judges it drops it.
    leave(
        &setup.scratch,
        json!([]),
        json!([hold_json(&away, "Bio", "digests/a.md", "00", &["h1", "h2"])]),
    );
    let run = setup.start();
    assert!(
        until(WAIT, || run.log().contains("its lanes are let go")),
        "{}",
        run.log()
    );
    make_library(&away);
    let before = run.core.pending_writes().snapshot();
    assert_eq!(before.held.len(), 1);
    let folder = run
        .core
        .pending_writes()
        .path()
        .parent()
        .unwrap()
        .to_path_buf();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
    let restore = Restore(folder);
    let error = replace_lecture(&run.core, replace_args(&away)).unwrap_err();
    drop(restore);
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.contains("Replace was not started"),
        "{}",
        error.message
    );
    // Nothing was reset, and nothing was judged: the entry has its grades and its hash.
    assert_eq!(run.core.pending_writes().snapshot(), before);
    assert!(
        !run.log().contains("at start: the digest has changed"),
        "{}",
        run.log()
    );
    // A Replace that can write judges it.
    fs::write(run.scratch.root.join("replace-fails"), "x").unwrap();
    replace_lecture(&run.core, replace_args(&away)).unwrap_err();
    assert!(
        run.log().contains(&format!(
            "dropped 2 held grades of Bio in {} at start: the digest has changed",
            away.to_string_lossy()
        )),
        "{}",
        run.log()
    );
    assert_eq!(flush_grades(&run.core, WAIT), 0);
    assert!(landed_in(&run).is_empty(), "{:?}", landed_in(&run));
    assert!(run.core.pending_writes().snapshot().is_empty());
}

// --- the order in which the writes were made ------------------------------------------------------

#[test]
fn a_grade_made_while_two_spellings_become_one_lane_stays_behind_the_older_ones() {
    let w = world_with(slow());
    symlink(w.root.join("Bio"), w.root.join("BIO-alias")).unwrap();
    // Bio's lane waits out a retry with b0 at its head.
    w.waiting(&[]);
    let looks = hold_looks(w.core());
    w.grade("BIO-alias", "x1", "digests/b.md").unwrap();
    assert!(
        looks.held(1),
        "the lane of the other spelling never asked the disk"
    );
    w.grade("Bio", "y2", "digests/b.md").unwrap();
    // The other spelling's lane is told it is Bio's class and is about to give its writes to
    // Bio's lane; a grade of Bio is made just before it does.
    let merging = hold_step(w.core(), "merging", "BIO-alias");
    looks.open();
    assert!(
        merging.held(1),
        "the lane never came to give its writes away"
    );
    w.grade("Bio", "y3", "digests/b.md").unwrap();
    merging.open();
    assert!(
        until(WAIT, || w.lane_ids("BIO-alias").is_empty()
            && w.lane_ids("Bio").len() == 4),
        "{:?}",
        w.queue()
    );
    assert_eq!(w.lane_ids("Bio"), ["b0", "x1", "y2", "y3"]);
}

#[test]
fn a_grade_made_after_the_starts_merge_waits_behind_the_merged_writes() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    symlink(root.join("Bio"), root.join("BIO-alias")).unwrap();
    setup.worker = worker;
    setup.timings = Some(quick());
    // The start's check of the held grades waits for this digest, which is a pipe.
    let fifo = Fifo::new(&root.join("Bio/digests"), "f.md");
    leave(
        &setup.scratch,
        json!([
            lane_with(&root, "Bio", &["y1"]),
            lane_with(&root, "BIO-alias", &["x1"])
        ]),
        json!([hold_json(&root, "Bio", "digests/f.md", "00", &["h1"])]),
    );
    let run = setup.start();
    // The start waits where it is about to let the lanes go, once the lanes are merged. A lane
    // that is made for the first spelling would send nothing until the test lets it: the merged
    // writes must not need one.
    let gate = Arc::new(Gate::default());
    let opening = Opened(gate.clone());
    let first_spelling = Opened(Arc::new(Gate::default()));
    let (held_back, idles) = (first_spelling.0.clone(), Arc::new(AtomicUsize::new(0)));
    let seen = idles.clone();
    run.core
        .set_lane_step_hook(Some(Arc::new(move |step, course| {
            if step == "idle" && course == "BIO-alias" {
                seen.fetch_add(1, Ordering::SeqCst);
            }
            if step == "idle" && course == "Bio" {
                held_back.wait();
            }
            if step == "opening" {
                gate.wait();
            }
        })));
    // A grade of the second spelling, made while the start waits for the pipe: its lane asks the
    // disk and learns its class, which no other lane has yet.
    study_progress(
        &run.core,
        write_args(&root, "BIO-alias", "grade", "x2", Some("digests/b.md")),
    )
    .unwrap();
    assert!(
        until(WAIT, || idles.load(Ordering::SeqCst) >= 2),
        "the lane never learned its class"
    );
    fifo.signal(WAIT);
    assert!(opening.held(1), "the start never merged: {}", run.log());
    // The writes are merged and nothing has been let go: a grade of the second spelling now.
    study_progress(
        &run.core,
        write_args(&root, "BIO-alias", "grade", "x3", Some("digests/b.md")),
    )
    .unwrap();
    opening.open();
    assert!(
        until(Duration::from_secs(20), || landed_in(&run).len() == 4),
        "landed {:?}",
        landed_in(&run)
    );
    assert_eq!(landed_in(&run), ["y1", "x1", "x2", "x3"]);
}

#[test]
fn the_starts_merge_puts_what_the_last_run_left_before_a_grade_made_since() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    symlink(root.join("Bio"), root.join("BIO-alias")).unwrap();
    setup.worker = worker;
    setup.timings = Some(quick());
    let fifo = Fifo::new(&root.join("Bio/digests"), "f.md");
    // The last run left one lane for each spelling.
    leave(
        &setup.scratch,
        json!([
            lane_with(&root, "Bio", &["y1"]),
            lane_with(&root, "BIO-alias", &["x1"])
        ]),
        json!([hold_json(&root, "Bio", "digests/f.md", "00", &["h1"])]),
    );
    let run = setup.start();
    let idles = Arc::new(AtomicUsize::new(0));
    let seen = idles.clone();
    run.core
        .set_lane_step_hook(Some(Arc::new(move |step, course| {
            if step == "idle" && course == "Bio" {
                seen.fetch_add(1, Ordering::SeqCst);
            }
        })));
    // A grade of the first spelling, made while the start waits: it is behind y1 in its lane, and
    // the second spelling's x1 is older than it.
    study_progress(
        &run.core,
        write_args(&root, "Bio", "grade", "y2", Some("digests/b.md")),
    )
    .unwrap();
    assert!(
        until(WAIT, || idles.load(Ordering::SeqCst) >= 2),
        "the lane never learned its class"
    );
    fifo.signal(WAIT);
    assert!(
        until(Duration::from_secs(20), || landed_in(&run).len() == 3),
        "landed {:?}",
        landed_in(&run)
    );
    assert_eq!(landed_in(&run), ["y1", "x1", "y2"]);
}

// --- a look at the disk never keeps Arbor from closing --------------------------------------------

#[test]
fn a_quit_does_not_wait_for_the_looks_of_a_lane_and_of_a_replace_at_a_disk_that_does_not_answer() {
    let w = world();
    let gate = Arc::new(Gate::default());
    let looks = Opened(gate.clone());
    let back = Arc::new(AtomicUsize::new(0));
    let (held, returned) = (gate.clone(), back.clone());
    w.core().set_lane_look_hook(Some(Arc::new(move || {
        held.wait();
        returned.fetch_add(1, Ordering::SeqCst);
    })));
    // A lane's look: names no lane knows.
    w.grade("Chem", "c1", "digests/x.md").unwrap();
    assert!(looks.held(1), "the lane never asked the disk");
    // A Replace's look: the class has no lane.
    let core = w.core().clone();
    let root = w.root.to_string_lossy().into_owned();
    let replacing =
        std::thread::spawn(move || core.hold_grades(&root, "Bio", "digests/a.md").map(drop));
    assert!(looks.held(2), "the Replace never asked the disk");
    let began = Instant::now();
    w.core().shutdown();
    let took = began.elapsed();
    // Arbor waits for Core's threads for 2 s past the quit's ceiling: a look it waited for would
    // have kept it that long.
    assert!(
        took < shutdown_bound(),
        "the shutdown waited for a look: {took:?}"
    );
    let error = replacing
        .join()
        .unwrap()
        .expect_err("the Replace was let through");
    assert_eq!(error.kind, ErrorKind::Busy);
    // The disk answers now, after Core has been shut down: nothing comes of it.
    looks.open();
    assert!(
        until(WAIT, || back.load(Ordering::SeqCst) == 2),
        "the looks never came back"
    );
    assert_eq!(w.lane_ids("Chem"), ["c1"]);
    assert!(w.sent().is_empty(), "{:?}", w.sent());
    assert!(!w.run.log().contains("panic"), "{}", w.run.log());
}

#[test]
fn a_look_that_panics_is_logged_and_the_next_flush_sends_what_its_lane_left() {
    let w = world();
    let first = Arc::new(AtomicBool::new(true));
    w.core().set_lane_look_hook(Some(Arc::new(move || {
        if first.swap(false, Ordering::SeqCst) {
            panic!("the look at the disk fell over");
        }
    })));
    w.grade("Chem", "c1", "digests/x.md").unwrap();
    assert!(
        until(WAIT, || w.run.log().contains("panicked while")
            && w.run.log().contains("the look at the disk fell over")),
        "{}",
        w.run.log()
    );
    // The lane has no thread, and its write waits in the queue for the next flush.
    assert!(
        until(WAIT, || w.core().grade_lanes().1 == 0),
        "{:?}",
        w.core().grade_lanes()
    );
    assert_eq!(w.lane_ids("Chem"), ["c1"]);
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.landed(), ["c1"]);
}

#[test]
fn a_look_that_panics_fails_the_replace_that_asked_at_once_and_is_logged() {
    // A minute of waiting: a Replace that waits for a look that has ended is seen.
    let w = world_with(patient());
    w.core().set_lane_look_hook(Some(Arc::new(|| {
        panic!("the look at the disk fell over");
    })));
    let core = w.core().clone();
    let args = replace_args(&w.root);
    let answer = answer_within(AT_ONCE, move || replace_lecture(&core, args))
        .expect("the Replace waited for a look that had ended in a panic");
    let error = answer.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.contains("the look at the disk fell over"),
        "{}",
        error.message
    );
    assert_eq!(w.replaces(), 0);
    assert!(w.queue().is_empty());
    assert!(w.run.log().contains("panicked while"), "{}", w.run.log());
}

#[test]
fn the_starts_merge_keeps_the_held_grades_it_puts_back_before_the_lanes_of_both_spellings() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    symlink(root.join("Bio"), root.join("BIO-alias")).unwrap();
    setup.worker = worker;
    setup.timings = Some(quick());
    // The last run held h1 (its digest is as it was) and left a lane for each spelling: h1 goes
    // back to the front of the first lane, and the two lanes become one.
    leave(
        &setup.scratch,
        json!([
            lane_with(&root, "Bio", &["y1"]),
            lane_with(&root, "BIO-alias", &["x1"])
        ]),
        json!([hold_json(
            &root,
            "Bio",
            "digests/a.md",
            &sha256_hex(DIGEST_A.as_bytes()),
            &["h1"]
        )]),
    );
    let run = setup.start();
    assert!(
        until(Duration::from_secs(20), || landed_in(&run).len() == 3),
        "landed {:?}",
        landed_in(&run)
    );
    assert_eq!(landed_in(&run), ["h1", "y1", "x1"]);
}

#[test]
fn a_quit_does_not_wait_for_the_starts_check_of_a_digest_that_does_not_answer() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    setup.worker = worker;
    setup.timings = Some(quick());
    // The digest is a pipe nobody writes to: reading it never ends.
    let pipe = Fifo::new(&root.join("Bio/digests"), "c.md");
    leave(
        &setup.scratch,
        json!([]),
        json!([hold_json(
            &root,
            "Bio",
            "digests/c.md",
            &sha256_hex(b"x"),
            &["c1"]
        )]),
    );
    let run = setup.start();
    let began = Instant::now();
    run.core.shutdown();
    let took = began.elapsed();
    assert!(
        took < shutdown_bound(),
        "the shutdown waited for the start's check: {took:?}"
    );
    // The disk answers after Core was shut down: nothing comes of it, and the grade is still held.
    pipe.signal(WAIT);
    assert_eq!(run.core.pending_writes().snapshot().held.len(), 1);
    assert!(landed_in(&run).is_empty());
}

#[test]
fn a_quit_does_not_wait_for_the_starts_look_at_the_class_of_a_queued_grade() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    setup.worker = worker;
    setup.timings = Some(quick());
    // The start's check of the held grades waits for this digest, which is a pipe; the look at the
    // class of the queued grade comes after it.
    let pipe = Fifo::new(&root.join("Bio/digests"), "f.md");
    leave(
        &setup.scratch,
        json!([lane_with(&root, "Chem", &["c1"])]),
        json!([hold_json(&root, "Bio", "digests/f.md", "00", &["h1"])]),
    );
    let run = setup.start();
    let looks = hold_looks(&run.core);
    pipe.signal(WAIT);
    assert!(looks.held(1), "the start never looked at the disk");
    let began = Instant::now();
    run.core.shutdown();
    let took = began.elapsed();
    assert!(
        took < shutdown_bound(),
        "the shutdown waited for the start's look: {took:?}"
    );
    looks.open();
    assert!(landed_in(&run).is_empty(), "{:?}", landed_in(&run));
    assert_eq!(
        ids_of(&run.core.pending_writes().snapshot().lanes[0].writes),
        ["c1"]
    );
}

/// A Replace of `a.md` as `BIO-alias`, while the start has judged the entry a past run left for it
/// as `Bio` and waits for the digest of the next entry. Returns what landed once the start is done,
/// and the log.
fn a_replace_in_another_spelling_meets_a_judged_entry(
    kept: &str,
    fails: bool,
) -> (Vec<String>, String) {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    symlink(root.join("Bio"), root.join("BIO-alias")).unwrap();
    setup.worker = worker;
    setup.timings = Some(quick());
    let pipe = Fifo::new(&root.join("Bio/digests"), "f.md");
    leave(
        &setup.scratch,
        json!([]),
        json!([
            hold_json(&root, "Bio", "digests/a.md", kept, &["h1"]),
            hold_json(&root, "Bio", "digests/f.md", "00", &["g1", "g2"]),
        ]),
    );
    let run = setup.start();
    if fails {
        fs::write(run.scratch.root.join("replace-fails"), "x").unwrap();
    }
    let answer = replace_lecture(
        &run.core,
        ReplaceLectureArgs {
            course: "BIO-alias".into(),
            ..replace_args(&root)
        },
    );
    assert_eq!(answer.is_err(), fails, "{answer:?}");
    pipe.signal(WAIT);
    assert!(
        until(WAIT, || run.log().contains("its lanes are let go")),
        "{}",
        run.log()
    );
    assert_eq!(flush_grades(&run.core, WAIT), 0);
    assert!(run.core.pending_writes().snapshot().held.is_empty());
    (landed_in(&run), run.log())
}

#[test]
fn a_replace_takes_the_entry_a_past_run_left_under_another_spelling_of_the_class() {
    let same = sha256_hex(DIGEST_A.as_bytes());
    let (landed, log) = a_replace_in_another_spelling_meets_a_judged_entry(&same, false);
    assert!(
        landed.is_empty(),
        "h1 was sent after its lecture was reset: {landed:?}\n{log}"
    );
    let (landed, log) = a_replace_in_another_spelling_meets_a_judged_entry(&same, true);
    assert_eq!(landed, ["h1"], "{log}");
    let (landed, log) = a_replace_in_another_spelling_meets_a_judged_entry("00", true);
    assert!(landed.is_empty(), "{landed:?}\n{log}");
    assert!(
        log.contains("dropped 1 held grades of Bio in ")
            && log.contains("at start: the digest has changed"),
        "{log}"
    );
}

#[test]
fn a_lane_that_learns_its_class_after_the_starts_merge_sends_nothing_past_the_merged_writes() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    symlink(root.join("Bio"), root.join("BIO-alias")).unwrap();
    setup.worker = worker;
    setup.timings = Some(quick());
    let pipe = Fifo::new(&root.join("Bio/digests"), "f.md");
    leave(
        &setup.scratch,
        json!([
            lane_with(&root, "Bio", &["y1"]),
            lane_with(&root, "BIO-alias", &["x1"])
        ]),
        json!([hold_json(&root, "Bio", "digests/f.md", "00", &["h1"])]),
    );
    let run = setup.start();
    // The first look, which is that of x2's lane, waits; the start's own looks do not.
    let look = Opened(Arc::new(Gate::default()));
    let (held_look, looks) = (look.0.clone(), AtomicUsize::new(0));
    run.core.set_lane_look_hook(Some(Arc::new(move || {
        if looks.fetch_add(1, Ordering::SeqCst) == 0 {
            held_look.wait();
        }
    })));
    let opening = Opened(Arc::new(Gate::default()));
    let empty = Opened(Arc::new(Gate::default()));
    // The lane of the merged writes is held where it would begin: only a wrong order lands while
    // it is.
    let merged = Opened(Arc::new(Gate::default()));
    let ended = Arc::new(AtomicUsize::new(0));
    let (held_open, held_empty) = (opening.0.clone(), empty.0.clone());
    let (held_merged, ends) = (merged.0.clone(), ended.clone());
    run.core
        .set_lane_step_hook(Some(Arc::new(move |step, course| {
            if step == "opening" {
                held_open.wait();
            }
            if step == "idle" && course == "Bio" {
                held_merged.wait();
            }
            if step == "empty" && course == "BIO-alias" {
                held_empty.wait();
            }
            if step == "ended" && course == "BIO-alias" {
                ends.fetch_add(1, Ordering::SeqCst);
            }
        })));
    let grade = |id: &str| {
        study_progress(
            &run.core,
            write_args(&root, "BIO-alias", "grade", id, Some("digests/b.md")),
        )
        .unwrap()
    };
    grade("x2");
    assert!(look.held(1), "the lane of x2 never asked the disk");
    pipe.signal(WAIT);
    assert!(opening.held(1), "the start never merged: {}", run.log());
    // The lane of x2 learns its class now, finds nothing left to send, and x3 is made for it.
    look.open();
    assert!(empty.held(1), "the lane of x2 never found itself empty");
    grade("x3");
    empty.open();
    opening.open();
    assert!(
        until(WAIT, || ended.load(Ordering::SeqCst) > 0),
        "the lane of x3 never ended"
    );
    assert!(
        landed_in(&run).is_empty(),
        "sent before the older writes: {:?}",
        landed_in(&run)
    );
    merged.open();
    assert!(
        until(Duration::from_secs(20), || landed_in(&run).len() == 4),
        "landed {:?}",
        landed_in(&run)
    );
    assert_eq!(landed_in(&run), ["y1", "x1", "x2", "x3"]);
}

#[test]
fn a_library_whose_disk_does_not_answer_at_the_start_holds_back_no_other_librarys_grades() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (setup, silent) = setup.with_library("silent", false);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&silent);
    make_library(&root);
    setup.worker = worker;
    setup.timings = Some(quick());
    let pipe = Fifo::new(&silent.join("Bio/digests"), "f.md");
    leave(
        &setup.scratch,
        json!([
            lane_with(&silent, "Bio", &["s1"]),
            lane_with(&root, "Bio", &["b1"])
        ]),
        json!([hold_json(&silent, "Bio", "digests/f.md", "00", &["h1"])]),
    );
    let run = setup.start();
    study_progress(
        &run.core,
        write_args(&root, "Chem", "grade", "c1", Some("digests/b.md")),
    )
    .unwrap();
    // What the last run left of the other library and a new grade of it are sent; the library that
    // is still being checked sends nothing.
    assert!(
        until(WAIT, || landed_in(&run).len() == 2),
        "landed {:?} while the other library's digest does not answer",
        landed_in(&run)
    );
    let mut landed = landed_in(&run);
    landed.sort();
    assert_eq!(landed, ["b1", "c1"]);
    pipe.signal(WAIT);
    assert!(
        until(WAIT, || landed_in(&run).contains(&"s1".to_string())),
        "landed {:?}",
        landed_in(&run)
    );
}

/// A run whose settings have the library as `lib-link`, a link to the `lib` the queue's file names,
/// with `lanes` and `held` made for `lib`. Returns the run, the library as the settings
/// name it and the digest the start waits for.
fn a_library_under_an_older_name(
    lanes: impl Fn(&Path) -> Value,
    held: impl Fn(&Path) -> Value,
) -> (Running, PathBuf, Fifo) {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let older = library_in(&setup.scratch, "lib");
    make_library(&older);
    symlink(&older, older.with_file_name("lib-link")).unwrap();
    let (mut setup, root) = setup.with_library("lib-link", true);
    setup.worker = worker;
    setup.timings = Some(quick());
    let pipe = Fifo::new(&older.join("Bio/digests"), "f.md");
    leave(&setup.scratch, lanes(&older), held(&older));
    (setup.start(), root, pipe)
}

#[test]
fn a_replace_takes_the_entry_a_past_run_left_under_an_older_name_of_the_library() {
    let same = sha256_hex(DIGEST_A.as_bytes());
    let (run, root, pipe) = a_library_under_an_older_name(
        |_| json!([]),
        |older| {
            json!([
                hold_json(older, "Bio", "digests/a.md", &same, &["h1"]),
                hold_json(older, "Bio", "digests/f.md", "00", &["g1"]),
            ])
        },
    );
    replace_lecture(&run.core, replace_args(&root)).unwrap();
    pipe.signal(WAIT);
    assert!(
        until(WAIT, || run.log().contains("its lanes are let go")),
        "{}",
        run.log()
    );
    assert_eq!(flush_grades(&run.core, WAIT), 0);
    assert!(
        landed_in(&run).is_empty(),
        "h1 was sent after its lecture was reset: {:?}",
        landed_in(&run)
    );
    assert!(run.core.pending_writes().snapshot().held.is_empty());
}

#[test]
fn a_new_grade_does_not_pass_those_the_last_run_left_under_an_older_name_of_the_library() {
    let (run, root, pipe) = a_library_under_an_older_name(
        |older| json!([lane_with(older, "Bio", &["x1"])]),
        |older| json!([hold_json(older, "Bio", "digests/f.md", "00", &["g1"])]),
    );
    // The lane of the new grade has asked whether it may send, and waits.
    let idle = Opened(Arc::new(Gate::default()));
    let at_idle = idle.0.clone();
    run.core.set_lane_step_hook(Some(Arc::new(move |step, _| {
        if step == "idle" {
            at_idle.wait();
        }
    })));
    study_progress(
        &run.core,
        write_args(&root, "Bio", "grade", "x2", Some("digests/b.md")),
    )
    .unwrap();
    assert!(idle.held(1), "the lane of x2 never came to its write");
    idle.open();
    // No flush: it would give the older lane a thread, which would merge the two by itself.
    assert!(
        !until(Duration::from_secs(2), || !landed_in(&run).is_empty()),
        "x2 was sent before x1: {:?}",
        landed_in(&run)
    );
    pipe.signal(WAIT);
    assert!(
        until(WAIT, || landed_in(&run).len() == 2),
        "landed {:?}",
        landed_in(&run)
    );
    assert_eq!(landed_in(&run), ["x1", "x2"]);
}

#[test]
fn the_entries_of_two_spellings_that_a_failed_replace_puts_back_are_sent_in_the_files_order() {
    let same = sha256_hex(DIGEST_A.as_bytes());
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let (mut setup, root) = setup.with_library("lib", true);
    make_library(&root);
    symlink(root.join("Bio"), root.join("BIO-alias")).unwrap();
    setup.worker = worker;
    setup.timings = Some(quick());
    let pipe = Fifo::new(&root.join("Bio/digests"), "f.md");
    leave(
        &setup.scratch,
        json!([]),
        json!([
            hold_json(&root, "BIO-alias", "digests/a.md", &same, &["h1"]),
            hold_json(&root, "Bio", "digests/a.md", &same, &["h2"]),
            hold_json(&root, "Bio", "digests/f.md", "00", &["g1"]),
        ]),
    );
    let run = setup.start();
    fs::write(run.scratch.root.join("replace-fails"), "x").unwrap();
    replace_lecture(&run.core, replace_args(&root)).unwrap_err();
    pipe.signal(WAIT);
    assert!(
        until(WAIT, || landed_in(&run).len() == 2),
        "landed {:?}",
        landed_in(&run)
    );
    assert_eq!(landed_in(&run), ["h1", "h2"]);
}

#[test]
fn a_grade_under_an_older_name_of_the_library_does_not_pass_one_made_earlier_under_its_name() {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let older = library_in(&setup.scratch, "lib");
    make_library(&older);
    symlink(&older, older.with_file_name("lib-link")).unwrap();
    let (mut setup, root) = setup.with_library("lib-link", true);
    setup.worker = worker;
    setup.timings = Some(quick());
    let pipe = Fifo::new(&older.join("Bio/digests"), "f.md");
    leave(
        &setup.scratch,
        json!([
            lane_with(&root, "Bio", &["x1"]),
            lane_with(&older, "Bio", &["x2"])
        ]),
        json!([hold_json(&root, "Bio", "digests/f.md", "00", &["g1"])]),
    );
    let run = setup.start();
    assert!(
        !until(Duration::from_secs(2), || !landed_in(&run).is_empty()),
        "sent while the start still checks x1's library: {:?}",
        landed_in(&run)
    );
    pipe.signal(WAIT);
    assert!(
        until(WAIT, || landed_in(&run).len() == 2),
        "landed {:?}",
        landed_in(&run)
    );
    assert_eq!(landed_in(&run), ["x1", "x2"]);
}

#[test]
fn a_replace_whose_worker_exits_0_with_an_answer_that_cannot_be_read_drops_the_held_grades() {
    let mut w = world_with(slow());
    w.replace_holds();
    fs::write(w.here().join("replace-garbles"), "x").unwrap();
    w.waiting(&[
        ("a1", "Bio", "digests/a.md"),
        ("b1", "Bio", "digests/b.md"),
        ("a2", "Bio", "digests/a.md"),
    ]);
    let replacing = w.replacing();
    w.replace_reached();
    w.replace_go();
    let error = replacing.join().unwrap().unwrap_err();
    assert!(
        error.message.starts_with("invalid worker json"),
        "{error:?}"
    );
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.landed(), ["b0", "b1"], "the lecture was reset");
}

/// A library listed as itself and as a link to it: the first name is taken out of the settings
/// while one grade is on its way and one waits, both made under that name or both under the link's.
/// Both must still land, each once.
fn removing_one_name_of_a_library_keeps_its_grades(made_under_the_removed_name: bool) {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let folder = library_in(&setup.scratch, "lib");
    make_library(&folder);
    symlink(&folder, folder.with_file_name("lib-link")).unwrap();
    let (setup, link) = setup.with_library("lib-link", true);
    let (mut setup, folder) = setup.with_library("lib", false);
    setup.worker = worker;
    setup.timings = Some(slow());
    let made_in = if made_under_the_removed_name {
        folder.clone()
    } else {
        link.clone()
    };
    let mut w = World {
        run: setup.start(),
        root: made_in,
        pipes: HashMap::new(),
    };
    w.watch("n");
    w.pipe("go-n");
    w.modes("n", &["hold"]);
    w.grade("Bio", "n", "digests/b.md").unwrap();
    w.reached("n");
    w.grade("Bio", "q", "digests/b.md").unwrap();
    let removed = folder.to_string_lossy().into_owned();
    edit(w.core(), |settings| {
        settings
            .knowledge_roots
            .retain(|entry| entry.path != removed);
    })
    .unwrap();
    assert!(
        w.lane_ids("Bio").contains(&"q".to_string()),
        "a grade of a library that is still listed was dropped: {:?}\n{}",
        w.queue(),
        w.run.log()
    );
    w.go("n");
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.landed(), ["n", "q"]);
    assert_eq!(w.sent(), ["n", "q"], "each once");
}

#[test]
fn removing_the_other_name_of_a_library_keeps_the_grades_made_under_the_listed_one() {
    removing_one_name_of_a_library_keeps_its_grades(false);
}

#[test]
fn removing_the_name_grades_were_made_under_keeps_them_while_the_folder_is_listed() {
    removing_one_name_of_a_library_keeps_its_grades(true);
}

/// The first name of a library that is listed as itself and as a link to it leaves the settings.
fn take_out(core: &Core, name: &Path) {
    let name = name.to_string_lossy().into_owned();
    edit(core, |settings| {
        settings.knowledge_roots.retain(|entry| entry.path != name);
    })
    .unwrap();
}

/// A world on a library that is listed as itself, which the grades are made under, and as a link.
/// Returns the link's name too.
fn listed_twice(timings: Timings) -> (World, PathBuf) {
    let setup = Setup::new();
    let worker = worker_for(&setup);
    let folder = library_in(&setup.scratch, "lib");
    make_library(&folder);
    symlink(&folder, folder.with_file_name("lib-link")).unwrap();
    let (setup, link) = setup.with_library("lib-link", true);
    let (mut setup, folder) = setup.with_library("lib", false);
    setup.worker = worker;
    setup.timings = Some(timings);
    let w = World {
        run: setup.start(),
        root: folder,
        pipes: HashMap::new(),
    };
    (w, link)
}

#[test]
fn a_replace_waits_for_a_grade_on_its_way_also_when_another_name_of_its_library_leaves() {
    let (mut w, link) = listed_twice(patient());
    w.replace_holds();
    w.holdable("a1");
    w.modes("a1", &["hold"]);
    w.grade("Bio", "a1", "digests/a.md").unwrap();
    w.reached("a1");
    let replacing = {
        let (core, args) = (w.core().clone(), replace_args(&link));
        std::thread::spawn(move || replace_lecture(&core, args))
    };
    assert!(until(WAIT, || w.held_ids() == ["a1"]), "{:?}", w.queue());
    take_out(w.core(), &w.root);
    assert!(
        !until(Duration::from_secs(1), || w.replaces() > 0),
        "the lecture was reset with a1 still on its way"
    );
    w.go("a1");
    w.replace_reached();
    assert_eq!(w.landed(), ["a1"]);
    w.replace_go();
    replacing.join().unwrap().unwrap();
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.sent(), ["a1"]);
}

#[test]
fn a_grade_made_while_a_name_of_its_library_leaves_gets_no_second_lane() {
    let (mut w, _) = listed_twice(slow());
    w.holdable("n");
    w.modes("n", &["hold"]);
    w.grade("Bio", "n", "digests/b.md").unwrap();
    w.reached("n");
    let dropping = Opened(Arc::new(Gate::default()));
    let at_drop = dropping.0.clone();
    w.core().set_lane_step_hook(Some(Arc::new(move |step, _| {
        if step == "dropping" {
            at_drop.wait();
        }
    })));
    let saving = {
        let (core, name) = (w.core().clone(), w.root.clone());
        std::thread::spawn(move || take_out(&core, &name))
    };
    assert!(dropping.held(1), "the save never came to the grades");
    // n is on its way in a lane that is marked and not yet given back; n lands in that time.
    w.grade("Bio", "q", "digests/b.md").unwrap();
    assert_eq!(w.core().grade_lanes(), (1, 1));
    w.go("n");
    assert!(
        until(WAIT, || w.lane_ids("Bio") == ["q"]),
        "{:?}",
        w.queue()
    );
    dropping.open();
    saving.join().unwrap();
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert_eq!(w.sent(), ["n", "q"], "each once");
    assert_eq!(w.landed(), ["n", "q"]);
}

#[test]
fn a_flush_with_a_timeout_past_what_the_clock_counts_waits_for_the_grade_on_its_way() {
    let mut w = world_with(slow());
    w.holdable("n");
    w.modes("n", &["hold"]);
    w.grade("Chem", "n", "digests/b.md").unwrap();
    w.reached("n");
    let (told, answered) = channel();
    let core = w.core().clone();
    let flushing = std::thread::spawn(move || told.send(flush_grades(&core, Duration::MAX)));
    assert!(
        answered.recv_timeout(Duration::from_millis(500)).is_err(),
        "the flush did not wait"
    );
    w.go("n");
    assert_eq!(answered.recv_timeout(WAIT), Ok(0));
    flushing.join().unwrap().unwrap();
}

/// During a Replace of a.md under the first name of a library listed twice, that name leaves the
/// settings; then a grade of a.md is made under the other name. With `waits` the class has a grade
/// of another lecture that waits out a retry, and its thread has ended before the save goes on.
fn a_grade_under_the_other_name_joins_the_hold(waits: bool) {
    let (mut w, link) = listed_twice(slow());
    if waits {
        w.waiting(&[]);
    }
    w.replace_holds();
    let ended = Arc::new(AtomicBool::new(!waits));
    let seen = ended.clone();
    w.core().set_lane_step_hook(Some(Arc::new(move |step, _| {
        if step == "ended" {
            seen.store(true, Ordering::SeqCst);
        }
        if step == "dropping" {
            until(WAIT, || seen.load(Ordering::SeqCst));
        }
    })));
    let replacing = w.replacing();
    w.replace_reached();
    take_out(w.core(), &w.root);
    assert!(ended.load(Ordering::SeqCst), "the lane's thread went on");
    if waits {
        // The lane that is given back sends b0, and has no thread once it has nothing left.
        assert!(until(WAIT, || w.landed() == ["b0"]), "{:?}", w.queue());
        assert!(until(WAIT, || w.core().grade_lanes().1 == 0));
    }
    let args = write_args(&link, "Bio", "grade", "a2", Some("digests/a.md"));
    study_progress(w.core(), args).unwrap();
    assert!(
        until(WAIT, || w.held_ids() == ["a2"]),
        "a2 did not join the hold: {:?}, sent {:?}",
        w.queue(),
        w.sent()
    );
    w.replace_go();
    replacing.join().unwrap().unwrap();
    assert_eq!(flush_grades(w.core(), WAIT), 0);
    assert!(!w.sent().contains(&"a2".to_string()), "{:?}", w.sent());
    assert_eq!(w.core().grade_lanes(), (0, 0));
}

#[test]
fn a_hold_keeps_its_class_when_a_name_of_its_library_leaves_and_the_lanes_thread_has_ended() {
    a_grade_under_the_other_name_joins_the_hold(true);
}

#[test]
fn a_hold_without_grades_keeps_its_class_when_a_name_of_its_library_leaves() {
    a_grade_under_the_other_name_joins_the_hold(false);
}
