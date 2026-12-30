//! `start_chat` and the answer Core runs and saves itself: the checks before the worker, the
//! worker's own lines and what each becomes, one answer to a thread, the end a delete or a dropped
//! library gives an answer, a save that fails, and the quit. The worker is a shell stand-in that
//! holds on named pipes at the moment a test needs, so every state is a known one and nothing is
//! waited for with a sleep.

mod api_support;
mod common;
mod core_support;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use api_support::{link, outside, put, text, THREAD};
use arbor_core::api::chat::*;
use arbor_core::events::{CoreEvent, EventSink};
use arbor_core::{ApiError, Core, ErrorKind, Timings};
use common::api_values::UP_X;
use common::assert_library_is_scratch;
use common::standin::Fifo;
use core_support::{edit, make_repository, until, Events, Running, Setup, WAIT};
use serde_json::{json, Value};

const EMAIL: &str = "member@example.com";
const STILL_ANSWERING: &str = "This chat is still answering.";
const QUITTING: &str = "Arbor is quitting.";
const NOTE: &str = "(cut short when Arbor quit)";

/// The worker's `chat` that answers at once: a line that is not JSON in between, two deltas, done.
const BASIC: &str = r#"
cat > "$here/request"
echo '{"type":"chat_retrieved","course":"Bio","mode":"ask","budget_chars":12000,"lecture_count":1,"chunks":[]}'
echo 'this line is not JSON'
echo '{"type":"chat_delta","delta":"Hello "}'
echo '{"type":"chat_delta","delta":"world"}'
echo '{"type":"chat_done","mode":"ask","supported":true,"markdown":"Hello world","citations":[{"digest_path":"Bio/digests/a.md","heading_id":"h","page_range":"1-2"}]}'
"#;

/// Says "Hello ", tells the pipe `delta1`, waits for `go`, then says "world" and is done. Where the
/// file `second` is there, it is the pipes `delta2` and `go2` it uses, so two answers can be held
/// apart.
const HELD: &str = r#"
cat > "$here/request"
D=delta1; GO=go
if [ -e "$here/second" ]; then D=delta2; GO=go2; fi
echo '{"type":"chat_retrieved","course":"Bio","mode":"ask","budget_chars":12000,"lecture_count":1,"chunks":[]}'
echo '{"type":"chat_delta","delta":"Hello "}'
printf x > "PIPES/$D"
read -r _ < "PIPES/$GO"
echo '{"type":"chat_delta","delta":"world"}'
echo '{"type":"chat_done","mode":"ask","supported":true,"markdown":"Hello world","citations":[]}'
"#;

/// Retrieved and nothing else, then waits: an answer with no text yet.
const NO_TEXT_YET: &str = r#"
cat > "$here/request"
echo '{"type":"chat_retrieved","course":"Bio","mode":"ask","budget_chars":12000,"lecture_count":1,"chunks":[]}'
printf x > 'PIPES/delta1'
read -r _ < 'PIPES/go'
echo '{"type":"chat_done","mode":"ask","supported":true,"markdown":"Late","citations":[]}'
"#;

/// "Hello ", then waits for `go`, then "world", tells `delta2` and waits for `go2` for good.
const TWO_STEPS: &str = r#"
cat > "$here/request"
echo '{"type":"chat_delta","delta":"Hello "}'
printf x > 'PIPES/delta1'
read -r _ < 'PIPES/go'
echo '{"type":"chat_delta","delta":"world"}'
printf x > 'PIPES/delta2'
read -r _ < 'PIPES/go2'
echo '{"type":"chat_done","mode":"ask","supported":true,"markdown":"Too late","citations":[]}'
"#;

/// A worker that prints the question and a key to its standard error, and ends with an error.
const CHATTY_STDERR: &str = r#"
cat > "$here/request"
echo "the question was: $(cat "$here/request")" >&2
echo "key sk-ant-FAKEKEY123456 was used" >&2
exit 3
"#;

struct Window;

impl EventSink for Window {
    fn send(&self, _event: CoreEvent) {}
}

/// What a test does to the arguments of a call to put right what the call refused.
type PutRight<'a> = Box<dyn Fn(&mut StartChatArgs) + 'a>;

/// The pipes the stand-in worker holds on, by name.
type Pipes = HashMap<&'static str, Fifo>;

struct Ctx {
    run: Running,
    root: PathBuf,
    pipes: Pipes,
}

fn worker(chat: &str, pipes: &Path) -> String {
    format!(
        r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth)
    if [ -e "$here/auth-hold" ]; then printf x > 'PIPES/auth-asked'; read -r _ < 'PIPES/auth-go'; fi
    if [ -e "$here/auth-answer" ]; then cat "$here/auth-answer"; else echo '{{"authenticated":true}}'; fi
    ;;
  chat)
{chat}
    ;;
esac
"#
    )
    .replace("PIPES", &text(pipes))
}

fn setup(chat: &str) -> (Setup, PathBuf, Pipes) {
    let (setup, root) = Setup::new()
        .with_clock(Arc::new(common::files::StepClock::new()))
        .with_library("bio", true);
    assert_library_is_scratch(&setup.scratch, &root);
    let dir = setup.scratch.dir.path().join("pipes");
    let pipes: Pipes = ["delta1", "delta2", "go", "go2", "auth-asked", "auth-go"]
        .into_iter()
        .map(|name| (name, Fifo::new(&dir, name)))
        .collect();
    let body = worker(chat, &dir);
    (setup.with_worker(&body), root, pipes)
}

fn start_with(setup: Setup, root: PathBuf, pipes: Pipes) -> Ctx {
    // The library is there before Core starts: Core names it as it starts, and reads the user's
    // email from it.
    make_repository(&root, Some(EMAIL));
    put(&root, "Bio/digests/a.md", "# A\n\nText.\n");
    let run = setup.start();
    Ctx { run, root, pipes }
}

fn started(chat: &str) -> Ctx {
    let (setup, root, pipes) = setup(chat);
    start_with(setup, root, pipes)
}

impl Ctx {
    fn pipe(&self, name: &str) -> &Fifo {
        &self.pipes[name]
    }

    fn core(&self) -> &Core {
        &self.run.core
    }

    fn chat_dir(&self, course: &str) -> PathBuf {
        self.root
            .join(".arbor")
            .join("users")
            .join(EMAIL)
            .join("chat")
            .join(course)
    }

    fn file(&self, course: &str, thread: &str) -> PathBuf {
        self.chat_dir(course).join(format!("{thread}.jsonl"))
    }

    /// A thread of `course` with the question's line in it, as the window leaves it.
    fn thread(&self, course: &str, question: &str) -> String {
        let made = create_chat_thread(
            self.core(),
            CreateChatThreadArgs {
                root: text(&self.root),
                course: course.into(),
                mode: "ask".into(),
            },
        )
        .unwrap();
        append_chat_thread_lines(
            self.core(),
            AppendChatThreadLinesArgs {
                root: text(&self.root),
                course: course.into(),
                thread: made.id.clone(),
                lines: vec![
                    json!({"ts": "2026-12-01T10:00:00.000Z", "role": "user", "mode": "ask", "content": question}),
                ],
            },
        )
        .unwrap();
        made.id
    }

    fn args(&self, course: &str, thread: &str, question: &str) -> StartChatArgs {
        StartChatArgs {
            root: text(&self.root),
            course: course.into(),
            thread: thread.into(),
            question: question.into(),
            mode: "ask".into(),
            provider: None,
            model: "m".into(),
            history: Vec::new(),
            digests: None,
            focus: None,
        }
    }

    fn ask(&self, course: &str, thread: &str) -> Result<(), ApiError> {
        start_chat(self.core(), self.args(course, thread, "What is it?"))
    }

    fn lines(&self, course: &str, thread: &str) -> Vec<Value> {
        read_chat_thread(
            self.core(),
            ReadChatThreadArgs {
                root: text(&self.root),
                course: course.into(),
                thread: thread.into(),
            },
        )
        .unwrap()
    }

    fn meta(&self, course: &str) -> Vec<ThreadMeta> {
        list_chat_threads(
            self.core(),
            ListChatThreadsArgs {
                root: text(&self.root),
                course: course.into(),
            },
        )
        .unwrap()
    }

    fn events(&self) -> &Arc<Events> {
        &self.run.events
    }

    fn wait_for_done(&self, thread: &str) {
        self.events().wait_until("ChatDone", |events| {
            events
                .iter()
                .any(|e| matches!(e, CoreEvent::ChatDone { thread: t, .. } if t.as_str() == thread))
        });
    }

    fn wait_for_failed(&self, thread: &str) -> String {
        self.events().wait_until("ChatFailed", |events| {
            events.iter().any(
                |e| matches!(e, CoreEvent::ChatFailed { thread: t, .. } if t.as_str() == thread),
            )
        });
        self.events()
            .all()
            .into_iter()
            .find_map(|e| match e {
                CoreEvent::ChatFailed { thread: t, message } if t.as_str() == thread => {
                    Some(message)
                }
                _ => None,
            })
            .unwrap()
    }

    /// Waits until the delta whose text is `delta` has been sent to the app.
    fn wait_for_delta(&self, thread: &str, delta: &str) {
        self.events().wait_until("a ChatDelta", |events| {
            events.iter().any(|e| {
                matches!(e, CoreEvent::ChatDelta { thread: t, text } if t.as_str() == thread && text == delta)
            })
        });
    }

    /// Every event that ended an answer, in order.
    fn endings(&self) -> Vec<CoreEvent> {
        self.events()
            .all()
            .into_iter()
            .filter(|e| matches!(e, CoreEvent::ChatDone { .. } | CoreEvent::ChatFailed { .. }))
            .collect()
    }

    fn bytes(&self, course: &str, thread: &str) -> Vec<u8> {
        fs::read(self.file(course, thread)).unwrap()
    }

    /// The assistant lines of the thread.
    fn answers(&self, course: &str, thread: &str) -> Vec<Value> {
        self.lines(course, thread)
            .into_iter()
            .filter(|line| line["role"] == "assistant")
            .collect()
    }

    fn worker_calls(&self, command: &str) -> usize {
        self.run.calls_to(command).len()
    }
}

/// Makes a folder that can be read but not written to, and gives it back when dropped.
struct ReadOnly(PathBuf);

impl ReadOnly {
    fn new(path: &Path) -> ReadOnly {
        fs::set_permissions(path, fs::Permissions::from_mode(0o500)).unwrap();
        ReadOnly(path.to_path_buf())
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

// --- the answer is saved by Core ---------------------------------------------------------------

#[test]
fn a_chat_whose_window_is_gone_before_it_is_done_still_has_its_answer_in_the_thread_file() {
    let (setup, root, pipes) = setup(HELD);
    let c = start_with(setup.with_sink(Arc::new(Window)), root, pipes);
    let thread = c.thread("Bio", "What is it?");
    c.ask("Bio", &thread).unwrap();
    // The window is gone: every event goes nowhere, and the worker is still at "Hello ".
    c.pipe("delta1").wait(WAIT);
    assert!(c.answers("Bio", &thread).is_empty());
    c.pipe("go").signal(WAIT);
    assert!(
        until(WAIT, || !c.answers("Bio", &thread).is_empty()),
        "the answer was never saved"
    );
    let answer = &c.answers("Bio", &thread)[0];
    assert_eq!(answer["content"], "Hello world");
    assert_eq!(answer["supported"], true);
    assert!(until(WAIT, || c.core().chat_answers_going() == 0));
    // Nothing reached the recorder: it was not the sink.
    assert!(c.events().all().is_empty());
}

#[test]
fn the_events_of_an_answer_are_retrieved_deltas_and_one_done_sent_after_the_line_is_in_the_file() {
    let c = started(BASIC);
    let thread = c.thread("Bio", "What is it?");
    let file = c.file("Bio", &thread);
    // At the moment the app is told `ChatDone`, the file already holds the answer.
    let seen_in_file = Arc::new(std::sync::Mutex::new(None));
    {
        let seen_in_file = seen_in_file.clone();
        c.events().on_event(move |event| {
            if matches!(event, CoreEvent::ChatDone { .. }) {
                *seen_in_file.lock().unwrap() = fs::read_to_string(&file).ok();
            }
        });
    }
    c.ask("Bio", &thread).unwrap();
    c.wait_for_done(&thread);
    // The recorder keeps an event before the hook runs, so the hook may not have run yet.
    assert!(until(WAIT, || seen_in_file.lock().unwrap().is_some()));
    let events: Vec<CoreEvent> = c
        .events()
        .all()
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                CoreEvent::ChatRetrieved { .. }
                    | CoreEvent::ChatDelta { .. }
                    | CoreEvent::ChatDone { .. }
                    | CoreEvent::ChatFailed { .. }
            )
        })
        .collect();
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| match e {
            CoreEvent::ChatRetrieved { .. } => "retrieved",
            CoreEvent::ChatDelta { .. } => "delta",
            CoreEvent::ChatDone { .. } => "done",
            _ => "failed",
        })
        .collect();
    assert_eq!(kinds, ["retrieved", "delta", "delta", "done"]);
    let CoreEvent::ChatDone { answer, .. } = &events[3] else {
        unreachable!()
    };
    assert_eq!(answer.content.as_deref(), Some("Hello world"));
    assert_eq!(answer.supported, Some(true));
    assert_eq!(answer.mode.as_deref(), Some("ask"));
    assert_eq!(answer.citations.as_ref().unwrap().len(), 1);
    // The file at that moment: the question's line and the answer's, keys in v0.6.3's order.
    let in_file = seen_in_file.lock().unwrap().clone().expect("the file");
    let lines: Vec<&str> = in_file.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[1].starts_with(
        r#"{"citations":[{"digest_path":"Bio/digests/a.md","heading_id":"h","page_range":"1-2"}],"content":"Hello world","mode":"ask","role":"assistant","supported":true,"ts":""#
    ));
    assert!(lines[1].ends_with(r#"Z"}"#));
    // The thread is the one the question was added to, and its change time moved.
    let after = c.meta("Bio");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].title, "What is it?");
    assert_eq!(c.endings().len(), 1);
}

// --- one answer for a thread -------------------------------------------------------------------

#[test]
fn a_second_send_to_an_answering_thread_is_busy_and_the_place_is_back_before_the_last_event() {
    let c = started(HELD);
    let one = c.thread("Bio", "First?");
    let other = c.thread("Bio", "Other?");
    c.ask("Bio", &one).unwrap();
    c.pipe("delta1").wait(WAIT);
    let refused = c.ask("Bio", &one).unwrap_err();
    assert_eq!(
        (refused.kind, refused.message.as_str()),
        (ErrorKind::Busy, STILL_ANSWERING)
    );
    // Another thread of the class has its own place: its worker is held apart from the first's.
    fs::write(c.run.scratch.root.join("second"), "x").unwrap();
    c.ask("Bio", &other).unwrap();
    c.pipe("delta2").wait(WAIT);
    assert_eq!(c.core().chat_answers_going(), 2);
    // The worker's `chat` was asked twice: the refusal started none.
    assert_eq!(c.worker_calls("chat"), 2);
    c.pipe("go").signal(WAIT);
    c.wait_for_done(&one);
    // The first has ended and the other has not: the first thread's place is back.
    assert!(until(WAIT, || c.core().chat_answers_going() == 1));
    fs::remove_file(c.run.scratch.root.join("second")).unwrap();
    c.ask("Bio", &one).unwrap();
    c.pipe("delta1").wait(WAIT);
    c.pipe("go").signal(WAIT);
    c.pipe("go2").signal(WAIT);
    c.wait_for_done(&other);
    assert!(until(WAIT, || c.answers("Bio", &one).len() == 2));
    assert!(until(WAIT, || c.core().chat_answers_going() == 0));
}

#[test]
fn a_delete_cancels_the_answer_first_and_nothing_is_written_to_the_deleted_thread() {
    let c = started(HELD);
    let thread = c.thread("Bio", "Delete me?");
    let kept = c.thread("Bio", "Keep me?");
    c.ask("Bio", &thread).unwrap();
    c.pipe("delta1").wait(WAIT);
    c.wait_for_delta(&thread, "Hello ");
    delete_chat_thread(
        c.core(),
        DeleteChatThreadArgs {
            root: text(&c.root),
            course: "Bio".into(),
            thread: thread.clone(),
        },
    )
    .unwrap();
    // The answer has ended by the time the delete returned, with a quiet failure.
    assert_eq!(c.core().chat_answers_going(), 0);
    assert_eq!(c.wait_for_failed(&thread), "Chat cancelled.");
    assert!(!c.file("Bio", &thread).exists());
    assert_eq!(
        c.meta("Bio").iter().map(|m| &m.id).collect::<Vec<_>>(),
        [&kept]
    );
    // The worker was ended: it never gets to say "world" or `chat_done`.
    assert!(!c.file("Bio", &thread).exists());
    assert_eq!(c.endings().len(), 1);
}

#[test]
fn a_delete_all_ends_every_answer_of_the_class_and_leaves_those_of_another_class() {
    let c = started(HELD);
    put(&c.root, "Chem/digests/c.md", "# C\n");
    let a = c.thread("Bio", "A?");
    let b = c.thread("Bio", "B?");
    let chem = c.thread("Chem", "C?");
    for (course, thread) in [("Bio", &a), ("Bio", &b), ("Chem", &chem)] {
        c.ask(course, thread).unwrap();
        c.pipe("delta1").wait(WAIT);
    }
    assert_eq!(c.core().chat_answers_going(), 3);
    delete_all_chat_threads(
        c.core(),
        DeleteAllChatThreadsArgs {
            root: text(&c.root),
            course: "Bio".into(),
        },
    )
    .unwrap();
    assert_eq!(c.wait_for_failed(&a), "Chat cancelled.");
    assert_eq!(c.wait_for_failed(&b), "Chat cancelled.");
    assert!(!c.chat_dir("Bio").exists());
    // The answer of the other class is still going and ends well.
    assert_eq!(c.core().chat_answers_going(), 1);
    c.pipe("go").signal(WAIT);
    c.wait_for_done(&chem);
    assert_eq!(c.answers("Chem", &chem).len(), 1);
}

// --- one class under two spellings ------------------------------------------------------------
//
// A volume may take two spellings of a class as one folder (another case, a letter composed or
// taken apart), and may not. Each test asks the disk which it is and says which claim ran: when
// the disk says one folder, the two spellings are one class for an answer; when it says two, they
// are two classes and an answer of one is no business of the other.

/// A class and another spelling of it: the case, and a letter composed or taken apart.
const SPELLINGS: [(&str, &str); 2] = [("Bio", "bio"), ("Caf\u{e9}", "Cafe\u{301}")];

/// Whether the disk takes the chat folders of the two spellings as one folder.
fn one_folder(c: &Ctx, first: &str, other: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (
        fs::metadata(c.chat_dir(first)),
        fs::metadata(c.chat_dir(other)),
    ) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// A started Core whose library has the class `first` and the class `other` (which is the same
/// folder when the disk says so), and a thread of `first` that is answering.
fn answering_in(first: &str, other: &str) -> (Ctx, String) {
    let c = started(HELD);
    put(&c.root, &format!("{first}/digests/a.md"), "# A\n\nText.\n");
    put(&c.root, &format!("{other}/digests/a.md"), "# A\n\nText.\n");
    let thread = c.thread(first, "First?");
    c.ask(first, &thread).unwrap();
    c.pipe("delta1").wait(WAIT);
    c.wait_for_delta(&thread, "Hello ");
    (c, thread)
}

fn second_send_in_another_spelling(first: &str, other: &str) {
    let (c, thread) = answering_in(first, other);
    if one_folder(&c, first, other) {
        eprintln!("claim run: {other:?} is the folder of {first:?}: the second send is refused");
        let refused = c.ask(other, &thread).unwrap_err();
        assert_eq!(
            (refused.kind, refused.message.as_str()),
            (ErrorKind::Busy, STILL_ANSWERING)
        );
        assert_eq!(c.core().chat_answers_going(), 1);
        assert_eq!(c.worker_calls("chat"), 1);
        c.pipe("go").signal(WAIT);
        c.wait_for_done(&thread);
        assert!(until(WAIT, || c.core().chat_answers_going() == 0));
        assert_eq!(c.answers(first, &thread).len(), 1);
        assert_eq!(c.endings().len(), 1);
    } else {
        eprintln!("claim run: {other:?} is another folder than {first:?}: it answers beside it");
        let beside = c.thread(other, "Beside?");
        fs::write(c.run.scratch.root.join("second"), "x").unwrap();
        c.ask(other, &beside).unwrap();
        c.pipe("delta2").wait(WAIT);
        assert_eq!(c.core().chat_answers_going(), 2);
        c.pipe("go").signal(WAIT);
        c.pipe("go2").signal(WAIT);
        c.wait_for_done(&thread);
        c.wait_for_done(&beside);
        assert_eq!(c.endings().len(), 2);
    }
}

fn delete_in_another_spelling(first: &str, other: &str) {
    let (c, thread) = answering_in(first, other);
    if one_folder(&c, first, other) {
        eprintln!("claim run: {other:?} is the folder of {first:?}: the delete ends the answer");
        delete_chat_thread(
            c.core(),
            DeleteChatThreadArgs {
                root: text(&c.root),
                course: other.into(),
                thread: thread.clone(),
            },
        )
        .unwrap();
        assert_eq!(c.core().chat_answers_going(), 0);
        assert_eq!(c.wait_for_failed(&thread), "Chat cancelled.");
        assert!(!c.file(first, &thread).exists());
        assert_eq!(c.endings().len(), 1);
    } else {
        eprintln!("claim run: {other:?} is another folder than {first:?}: its delete spares it");
        let beside = c.thread(other, "Beside?");
        delete_chat_thread(
            c.core(),
            DeleteChatThreadArgs {
                root: text(&c.root),
                course: other.into(),
                thread: beside,
            },
        )
        .unwrap();
        assert_eq!(c.core().chat_answers_going(), 1);
        assert_eq!(c.core().chat_answers_cancelled(), 0);
        c.pipe("go").signal(WAIT);
        c.wait_for_done(&thread);
        assert_eq!(c.answers(first, &thread).len(), 1);
    }
}

fn delete_all_in_another_spelling(first: &str, other: &str) {
    let (c, thread) = answering_in(first, other);
    let delete_all = || {
        delete_all_chat_threads(
            c.core(),
            DeleteAllChatThreadsArgs {
                root: text(&c.root),
                course: other.into(),
            },
        )
        .unwrap()
    };
    if one_folder(&c, first, other) {
        eprintln!(
            "claim run: {other:?} is the folder of {first:?}: the delete-all ends the answer"
        );
        delete_all();
        assert_eq!(c.core().chat_answers_going(), 0);
        assert_eq!(c.wait_for_failed(&thread), "Chat cancelled.");
        assert!(!c.chat_dir(first).exists());
        assert_eq!(c.endings().len(), 1);
    } else {
        eprintln!(
            "claim run: {other:?} is another folder than {first:?}: its delete-all spares it"
        );
        c.thread(other, "Beside?");
        delete_all();
        assert_eq!(c.core().chat_answers_going(), 1);
        assert_eq!(c.core().chat_answers_cancelled(), 0);
        assert!(c.chat_dir(first).exists());
        c.pipe("go").signal(WAIT);
        c.wait_for_done(&thread);
        assert_eq!(c.answers(first, &thread).len(), 1);
    }
}

#[test]
fn a_second_send_with_another_case_of_the_class_is_one_answer_where_the_disk_says_one_folder() {
    second_send_in_another_spelling(SPELLINGS[0].0, SPELLINGS[0].1);
}

#[test]
fn a_second_send_with_the_other_form_of_a_letter_is_one_answer_where_the_disk_says_one_folder() {
    second_send_in_another_spelling(SPELLINGS[1].0, SPELLINGS[1].1);
}

#[test]
fn a_delete_with_another_case_of_the_class_cancels_the_answer_where_the_disk_says_one_folder() {
    delete_in_another_spelling(SPELLINGS[0].0, SPELLINGS[0].1);
}

#[test]
fn a_delete_with_the_other_form_of_a_letter_cancels_the_answer_where_the_disk_says_one_folder() {
    delete_in_another_spelling(SPELLINGS[1].0, SPELLINGS[1].1);
}

#[test]
fn a_delete_all_with_another_case_of_the_class_cancels_the_answer_where_the_disk_says_one_folder() {
    delete_all_in_another_spelling(SPELLINGS[0].0, SPELLINGS[0].1);
}

#[test]
fn a_delete_all_with_the_other_form_of_a_letter_cancels_the_answer_where_the_disk_says_one_folder()
{
    delete_all_in_another_spelling(SPELLINGS[1].0, SPELLINGS[1].1);
}

#[test]
fn a_settings_save_that_drops_the_library_cancels_its_answers_and_saves_nothing() {
    let c = started(HELD);
    let thread = c.thread("Bio", "Dropped?");
    c.ask("Bio", &thread).unwrap();
    c.pipe("delta1").wait(WAIT);
    c.wait_for_delta(&thread, "Hello ");
    let before = c.bytes("Bio", &thread);
    let path = text(&c.root);
    edit(c.core(), |settings| {
        settings.knowledge_roots.retain(|entry| entry.path != path);
        settings.active_root = None;
        settings.knowledge_root = None;
    })
    .unwrap();
    assert_eq!(c.wait_for_failed(&thread), "Chat cancelled.");
    assert!(until(WAIT, || c.core().chat_answers_going() == 0));
    assert_eq!(c.bytes("Bio", &thread), before);
    assert_eq!(c.endings().len(), 1);
}

#[test]
fn a_delete_during_the_sign_in_check_ends_the_call_before_any_worker_starts() {
    let c = started(BASIC);
    let thread = c.thread("Bio", "Slow check?");
    fs::write(c.run.scratch.root.join("auth-hold"), "x").unwrap();
    let asking = {
        let core = c.run.core.clone();
        let args = c.args("Bio", &thread, "Slow check?");
        std::thread::spawn(move || start_chat(&core, args))
    };
    // The place is taken before the check: the check is the call's wait, and a second send is
    // refused while it lasts.
    c.pipe("auth-asked").wait(WAIT);
    let refused = c.ask("Bio", &thread).unwrap_err();
    assert_eq!(refused.message, STILL_ANSWERING);
    let deleting = {
        let core = c.run.core.clone();
        let args = DeleteChatThreadArgs {
            root: text(&c.root),
            course: "Bio".into(),
            thread: thread.clone(),
        };
        std::thread::spawn(move || delete_chat_thread(&core, args))
    };
    // The delete has told the answer to end and waits for its place: only now does the check end.
    assert!(until(WAIT, || c.core().chat_answers_cancelled() == 1));
    c.pipe("auth-go").signal(WAIT);
    let ended = asking.join().unwrap().unwrap_err();
    assert_eq!(ended.kind, ErrorKind::Cancelled);
    deleting.join().unwrap().unwrap();
    assert_eq!(c.worker_calls("chat"), 0);
    assert!(!c.file("Bio", &thread).exists());
    assert_eq!(c.core().chat_answers_going(), 0);
    assert!(c.endings().is_empty());
}

#[test]
fn a_panic_on_the_answers_thread_gives_the_place_back_and_ends_the_answer_as_failed() {
    let c = started(BASIC);
    let thread = c.thread("Bio", "Panic?");
    let armed = Arc::new(AtomicBool::new(true));
    {
        let armed = armed.clone();
        c.events().on_event(move |event| {
            if matches!(event, CoreEvent::ChatDelta { .. }) && armed.swap(false, Ordering::SeqCst) {
                panic!("the app's hook failed");
            }
        });
    }
    c.ask("Bio", &thread).unwrap();
    assert_eq!(c.wait_for_failed(&thread), "Chat failed.");
    assert_eq!(c.core().chat_answers_going(), 0);
    // The place is free: the next send is not refused.
    c.ask("Bio", &thread).unwrap();
    c.wait_for_done(&thread);
}

// --- what the worker says ----------------------------------------------------------------------

#[test]
fn a_worker_that_fails_or_says_nothing_ends_the_answer_with_the_text_of_v063_and_appends_nothing() {
    let cases: [(&str, String); 6] = [
        (
            r#"echo '{"type":"error","message":"The model is not available."}'; exit 1"#,
            "The model is not available.".into(),
        ),
        (r#"echo '{"type":"error"}'; exit 1"#, "Chat failed.".into()),
        (
            r#"echo '{"type":"auth_failed","reason":"token expired","docs_url":"x"}'; exit 1"#,
            "Claude is not authenticated: token expired".into(),
        ),
        (r#"exit 0"#, "Chat failed.".into()),
        (r#"echo 'garbage'; exit 2"#, "Chat failed.".into()),
        (
            r#"echo '{"type":"chat_delta","delta":"part"}'; exit 1"#,
            "Chat failed.".into(),
        ),
    ];
    for (body, expected) in cases {
        let c = started(&format!("cat > \"$here/request\"\n{body}"));
        let thread = c.thread("Bio", "Q?");
        let before = c.bytes("Bio", &thread);
        let mut args = c.args("Bio", &thread, "Q?");
        args.provider = Some("claude".into());
        start_chat(c.core(), args).unwrap();
        let message = c.wait_for_failed(&thread);
        assert_eq!(message, expected, "{body}");
        assert_eq!(c.bytes("Bio", &thread), before, "{body}");
        assert_eq!(c.endings().len(), 1, "{body}");
        assert!(until(WAIT, || c.core().chat_answers_going() == 0));
    }
}

#[test]
fn a_chat_done_followed_by_an_exit_code_that_is_not_zero_stays_saved_and_is_one_done() {
    let c = started(&format!("{BASIC}\nexit 3"));
    let thread = c.thread("Bio", "Q?");
    c.ask("Bio", &thread).unwrap();
    c.wait_for_done(&thread);
    assert!(until(WAIT, || c.run.log().contains("exit code 3")));
    assert_eq!(c.answers("Bio", &thread).len(), 1);
    let ends = c.endings();
    assert_eq!(ends.len(), 1);
    assert!(matches!(ends[0], CoreEvent::ChatDone { .. }));
}

#[test]
fn no_key_and_no_text_of_the_question_reach_the_log_or_the_error_whatever_the_worker_prints() {
    let c = started(CHATTY_STDERR);
    let thread = c.thread("Bio", "SECRET-QUESTION-xyz?");
    let mut args = c.args("Bio", &thread, "SECRET-QUESTION-xyz?");
    args.history = vec![json!({"role": "user", "content": "SECRET-HISTORY-abc"})];
    start_chat(c.core(), args).unwrap();
    let message = c.wait_for_failed(&thread);
    assert_eq!(message, "Chat failed.");
    assert!(until(WAIT, || c.core().chat_answers_going() == 0));
    let log = c.run.log();
    for secret in ["SECRET-QUESTION", "SECRET-HISTORY", "sk-ant-FAKEKEY"] {
        assert!(!log.contains(secret), "{secret} is in the log:\n{log}");
        assert!(!message.contains(secret));
    }
    // The worker did get the question: the request is on its standard input.
    assert!(fs::read_to_string(c.run.scratch.root.join("request"))
        .unwrap()
        .contains("SECRET-QUESTION-xyz?"));
}

// --- a save that fails -------------------------------------------------------------------------

#[test]
fn a_failed_append_sends_chat_failed_with_the_systems_error_and_leaves_the_files_as_they_were() {
    let c = started(HELD);
    let thread = c.thread("Bio", "Can't save?");
    c.ask("Bio", &thread).unwrap();
    c.pipe("delta1").wait(WAIT);
    let thread_file = c.bytes("Bio", &thread);
    let index = fs::read(c.chat_dir("Bio").join("index.json")).unwrap();
    // The class's chat folder takes no new file: the index can't be replaced, so the line that was
    // added to the thread is cut back.
    let folder = ReadOnly::new(&c.chat_dir("Bio"));
    c.pipe("go").signal(WAIT);
    let message = c.wait_for_failed(&thread);
    assert!(
        message.to_lowercase().contains("permission denied"),
        "{message}"
    );
    assert_eq!(c.bytes("Bio", &thread), thread_file);
    assert_eq!(
        fs::read(c.chat_dir("Bio").join("index.json")).unwrap(),
        index
    );
    // No done, and no second try: the worker was asked once and the file is still as it was.
    assert_eq!(c.endings().len(), 1);
    assert!(until(WAIT, || c.core().chat_answers_going() == 0));
    drop(folder);
    assert_eq!(c.worker_calls("chat"), 1);
    assert_eq!(c.bytes("Bio", &thread), thread_file);
}

// --- the checks and the request ----------------------------------------------------------------

#[test]
fn start_chat_refuses_in_the_order_and_with_the_words_of_v063_and_starts_nothing() {
    let c = started(BASIC);
    let thread = c.thread("Bio", "Q?");
    let digest = |name: &str| format!("Bio/digests/{name}.md");
    let long = "x".repeat(100_001);
    let cases: Vec<(&str, StartChatArgs, ErrorKind, String)> = {
        let base = |edit: &dyn Fn(&mut StartChatArgs)| {
            let mut args = c.args("Bio", &thread, "Q?");
            edit(&mut args);
            args
        };
        vec![
            (
                "a class that is a path",
                base(&|a| a.course = UP_X.into()),
                ErrorKind::Invalid,
                "Invalid course name".into(),
            ),
            (
                "a reserved class",
                base(&|a| a.course = "chat".into()),
                ErrorKind::Invalid,
                "chat is a reserved name and cannot be used as a class".into(),
            ),
            (
                "a mode that is not one",
                base(&|a| a.mode = "quiz".into()),
                ErrorKind::Invalid,
                "Invalid chat mode: quiz".into(),
            ),
            (
                "lectures in a question of the whole library",
                base(&|a| {
                    a.course = ".library".into();
                    a.digests = Some(vec![digest("a")]);
                }),
                ErrorKind::Invalid,
                "A library-wide question takes no lectures or passage; ask it in the class.".into(),
            ),
            (
                "a digest that is not a digest path",
                base(&|a| a.digests = Some(vec!["a.md".into()])),
                ErrorKind::Invalid,
                "Invalid digest path".into(),
            ),
            (
                "a digest of another class",
                base(&|a| a.digests = Some(vec!["Chem/digests/c.md".into()])),
                ErrorKind::Invalid,
                "digest is not in course Bio: Chem/digests/c.md".into(),
            ),
            (
                "a passage of another class",
                base(&|a| {
                    a.focus = Some(ChatFocus {
                        digest: "Chem/digests/c.md".into(),
                        heading: None,
                        text: "t".into(),
                    })
                }),
                ErrorKind::Invalid,
                "digest is not in course Bio: Chem/digests/c.md".into(),
            ),
            (
                "a passage that is too long",
                base(&|a| {
                    a.focus = Some(ChatFocus {
                        digest: digest("a"),
                        heading: None,
                        text: long.clone(),
                    })
                }),
                ErrorKind::Invalid,
                "focus text exceeds maximum size (100000 characters)".into(),
            ),
            (
                "no model",
                base(&|a| a.model = "  ".into()),
                ErrorKind::Invalid,
                "Model is required".into(),
            ),
            (
                "a thread id that is not one",
                base(&|a| a.thread = "x".into()),
                ErrorKind::Invalid,
                "Invalid thread id".into(),
            ),
            (
                "a library that is not there",
                base(&|a| a.root = text(&c.root.join("missing"))),
                ErrorKind::NotFound,
                format!(
                    "Library folder not found: {}",
                    c.root.join("missing").display()
                ),
            ),
            (
                "a thread the class does not list",
                base(&|a| a.thread = "t-20261222T101112Z-abcdef".into()),
                ErrorKind::NotFound,
                "Thread not found".into(),
            ),
            (
                "a provider that is not one",
                base(&|a| a.provider = Some("nobody".into())),
                ErrorKind::Invalid,
                "Unknown provider: nobody".into(),
            ),
        ]
    };
    for (what, args, kind, message) in cases {
        let error = start_chat(c.core(), args).unwrap_err();
        assert_eq!((error.kind, error.message), (kind, message), "{what}");
    }
    // Nothing started: no worker was asked for a chat, and no answer holds the thread.
    assert_eq!(c.worker_calls("chat"), 0);
    assert_eq!(c.core().chat_answers_going(), 0);
    c.ask("Bio", &thread).unwrap();
    c.wait_for_done(&thread);
}

#[test]
fn start_chat_checks_in_v063s_order_one_refusal_at_a_time_as_each_is_put_right() {
    let c = started(BASIC);
    let thread = c.thread("Bio", "Q?");
    let digest = "Bio/digests/a.md";
    let missing = text(&c.root.join("missing"));
    let mut args = c.args(UP_X, "x", "Q?");
    args.mode = "quiz".into();
    args.digests = Some(vec!["a.md".into()]);
    args.focus = Some(ChatFocus {
        digest: "Chem/digests/c.md".into(),
        heading: None,
        text: "y".repeat(100_001),
    });
    args.model = " ".into();
    args.root = missing.clone();
    args.provider = Some("nobody".into());
    // Each step puts right what the call has just refused, and says what it refuses next.
    let steps: [(&str, PutRight<'_>); 11] = [
        (
            "Invalid course name",
            Box::new(|a| a.course = ".library".into()),
        ),
        (
            "Invalid chat mode: quiz",
            Box::new(|a| a.mode = "ask".into()),
        ),
        (
            "A library-wide question takes no lectures or passage; ask it in the class.",
            Box::new(|a| a.course = "Bio".into()),
        ),
        (
            "Invalid digest path",
            Box::new(move |a| a.digests = Some(vec![digest.into()])),
        ),
        (
            "digest is not in course Bio: Chem/digests/c.md",
            Box::new(move |a| a.focus.as_mut().unwrap().digest = digest.into()),
        ),
        (
            "focus text exceeds maximum size (100000 characters)",
            Box::new(|a| a.focus.as_mut().unwrap().text = "y".into()),
        ),
        ("Model is required", Box::new(|a| a.model = "m".into())),
        ("Invalid thread id", Box::new(|a| a.thread = THREAD.into())),
        (
            &format!("Library folder not found: {missing}"),
            Box::new({
                let root = text(&c.root);
                move |a| a.root = root.clone()
            }),
        ),
        ("Thread not found", Box::new(|a| a.thread = thread.clone())),
        ("Unknown provider: nobody", Box::new(|a| a.provider = None)),
    ];
    for (message, put_right) in steps {
        let error = start_chat(c.core(), args.clone()).unwrap_err();
        assert_eq!(error.message, message);
        put_right(&mut args);
    }
    // Nothing was started by any of them; the last call is the first that does.
    assert_eq!(c.worker_calls("chat"), 0);
    start_chat(c.core(), args).unwrap();
    c.wait_for_done(&thread);
}

#[test]
fn the_place_is_free_when_the_app_is_told_how_an_answer_ended_whether_done_or_failed() {
    for ending in [
        "echo '{\"type\":\"chat_done\",\"mode\":\"ask\",\"supported\":true,\"markdown\":\"A\",\"citations\":[]}'",
        "echo '{\"type\":\"error\",\"message\":\"No.\"}'; exit 1",
    ] {
        let c = started(&format!("cat > \"$here/request\"\n{ending}"));
        let thread = c.thread("Bio", "Q?");
        let core = Arc::downgrade(&c.run.core);
        let sent_again = Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let sent_again = sent_again.clone();
            let args = c.args("Bio", &thread, "Again?");
            c.events().on_event(move |event| {
                if !matches!(event, CoreEvent::ChatDone { .. } | CoreEvent::ChatFailed { .. }) {
                    return;
                }
                // The first ending is answered by a second send, from another thread, which the
                // window would do from its own: it is told only once.
                if !sent_again.lock().unwrap().is_empty() {
                    return;
                }
                let (core, args) = (core.clone(), args.clone());
                let result = std::thread::spawn(move || start_chat(&core.upgrade().unwrap(), args))
                    .join()
                    .unwrap();
                sent_again.lock().unwrap().push(result);
            });
        }
        c.ask("Bio", &thread).unwrap();
        assert!(until(WAIT, || !sent_again.lock().unwrap().is_empty()));
        assert!(
            sent_again.lock().unwrap()[0].is_ok(),
            "{ending}: {:?}",
            sent_again.lock().unwrap()
        );
        assert!(until(WAIT, || c.endings().len() == 2));
    }
}

#[test]
fn a_provider_that_is_signed_out_is_auth_with_v063s_text_and_the_place_is_free_after() {
    let c = started(BASIC);
    let thread = c.thread("Bio", "Q?");
    c.run
        .answer_auth(r#"{"authenticated":false,"reason":"Not logged in"}"#);
    let mut args = c.args("Bio", &thread, "Q?");
    args.provider = Some("claude".into());
    let error = start_chat(c.core(), args.clone()).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert_eq!(error.message, "Claude is not authenticated: Not logged in");
    assert_eq!(c.worker_calls("chat"), 0);
    c.run.answer_auth(r#"{"authenticated":true}"#);
    start_chat(c.core(), args).unwrap();
    c.wait_for_done(&thread);
}

#[test]
fn a_link_out_of_the_library_in_a_file_the_worker_reads_is_invalid_path_and_no_worker_starts() {
    // Each is a place the worker reads for a class: the class folder, its digests, one digest, and
    // the search index.
    for (at, to_file) in [
        ("Bio", false),
        ("Bio/digests", false),
        ("Bio/digests/a.md", true),
        (".arbor/arbor.db", true),
    ] {
        let c = started(BASIC);
        let thread = c.thread("Bio", "Q?");
        let outside = outside(&c.run);
        let target = if to_file {
            outside.join("secret.md")
        } else {
            outside
        };
        link(&c.root, at, &target);
        let error = c.ask("Bio", &thread).unwrap_err();
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, "Invalid path".to_string().as_str()),
            "{at}"
        );
        assert_eq!(c.worker_calls("chat"), 0, "{at}");
        assert_eq!(c.core().chat_answers_going(), 0, "{at}");
    }
}

#[test]
fn a_thread_file_that_is_a_link_out_of_the_library_is_invalid_path_and_no_worker_starts() {
    let c = started(BASIC);
    let thread = c.thread("Bio", "Q?");
    let target = outside(&c.run).join("thread.jsonl");
    let file = c.file("Bio", &thread);
    let kept = fs::read(&file).unwrap();
    fs::write(&target, &kept).unwrap();
    fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&target, &file).unwrap();
    let error = c.ask("Bio", &thread).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
    assert_eq!(c.worker_calls("chat"), 0);
    assert_eq!(c.core().chat_answers_going(), 0);
    assert_eq!(fs::read(&target).unwrap(), kept);
}

#[test]
fn the_request_the_worker_reads_is_the_text_v063_sent_for_a_class_the_library_digests_and_a_focus()
{
    let c = started(BASIC);
    let root = text(&c.root);
    let history = vec![json!({"role": "user", "content": "Hi"})];
    let run = |course: &str, edit: &dyn Fn(&mut StartChatArgs)| -> String {
        let thread = c.thread(course, "Q?");
        let mut args = c.args(course, &thread, "What is DNA?");
        args.provider = Some("fake".into());
        args.history = history.clone();
        edit(&mut args);
        start_chat(c.core(), args).unwrap();
        c.wait_for_done(&thread);
        assert!(until(WAIT, || c.core().chat_answers_going() == 0));
        fs::read_to_string(c.run.scratch.root.join("request")).unwrap()
    };
    let head = |course: &str| {
        format!(
            r#"{{"course":{course},"history":[{{"content":"Hi","role":"user"}}],"mode":"ask","model":"m","provider":"fake","question":"What is DNA?","root":"{root}"}}"#
        )
    };
    // A class: no `digests` and no `focus`.
    assert_eq!(run("Bio", &|_| {}), head(r#""Bio""#));
    // The whole library goes with no class at all.
    assert_eq!(run(".library", &|_| {}), head("null"));
    // Lectures: the key comes first, in alphabetical order with the others.
    let with_digests = run("Bio", &|a| {
        a.digests = Some(vec!["Bio/digests/a.md".into()])
    });
    assert_eq!(
        with_digests,
        format!(
            r#"{{"course":"Bio","digests":["Bio/digests/a.md"],"history":[{{"content":"Hi","role":"user"}}],"mode":"ask","model":"m","provider":"fake","question":"What is DNA?","root":"{root}"}}"#
        )
    );
    // A lecture list that is empty is left out, as v0.6.3 left it out.
    assert_eq!(
        run("Bio", &|a| a.digests = Some(Vec::new())),
        head(r#""Bio""#)
    );
    // A passage with a heading, and one without; the text is trimmed.
    let focus = |heading: Option<&str>| ChatFocus {
        digest: "Bio/digests/a.md".into(),
        heading: heading.map(str::to_string),
        text: "  the passage \n".into(),
    };
    let with_heading = run("Bio", &|a| a.focus = Some(focus(Some("Intro"))));
    assert_eq!(
        with_heading,
        format!(
            r#"{{"course":"Bio","focus":{{"digest":"Bio/digests/a.md","heading":"Intro","text":"the passage"}},"history":[{{"content":"Hi","role":"user"}}],"mode":"ask","model":"m","provider":"fake","question":"What is DNA?","root":"{root}"}}"#
        )
    );
    let without = run("Bio", &|a| a.focus = Some(focus(None)));
    assert_eq!(
        without,
        format!(
            r#"{{"course":"Bio","focus":{{"digest":"Bio/digests/a.md","text":"the passage"}},"history":[{{"content":"Hi","role":"user"}}],"mode":"ask","model":"m","provider":"fake","question":"What is DNA?","root":"{root}"}}"#
        )
    );
}

#[test]
fn a_passage_of_a_hundred_thousand_characters_reaches_the_worker_and_a_worker_that_never_reads_does_not_hang_the_call(
) {
    // The worker reads nothing: the request is larger than a pipe holds, so a write that waited
    // for the worker would never end. The call returns, and the answer ends when the worker does.
    let c = started("sleep 1; echo '{\"type\":\"chat_done\",\"mode\":\"ask\",\"supported\":false,\"markdown\":\"ok\",\"citations\":[]}'");
    let thread = c.thread("Bio", "Q?");
    let mut args = c.args("Bio", &thread, "Q?");
    args.focus = Some(ChatFocus {
        digest: "Bio/digests/a.md".into(),
        heading: None,
        text: "y".repeat(100_000),
    });
    start_chat(c.core(), args).unwrap();
    c.wait_for_done(&thread);
    assert_eq!(c.answers("Bio", &thread)[0]["content"], "ok");
}

#[test]
fn the_provider_is_the_librarys_own_override_then_settings_when_the_call_names_none() {
    let (setup, root, pipes) = setup(BASIC);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "grok".into();
    let c = start_with(setup.with_settings(settings), root, pipes);
    let thread = c.thread("Bio", "Q?");
    c.ask("Bio", &thread).unwrap();
    c.wait_for_done(&thread);
    let request: Value =
        serde_json::from_str(&fs::read_to_string(c.run.scratch.root.join("request")).unwrap())
            .unwrap();
    assert_eq!(request["provider"], "grok");
    let path = text(&c.root);
    edit(c.core(), |s| {
        s.provider_overrides.push(arbor_core::ProviderOverride {
            path,
            provider_id: "ollama".into(),
            model_id: None,
            extra: Default::default(),
        })
    })
    .unwrap();
    c.ask("Bio", &thread).unwrap();
    until(WAIT, || c.core().chat_answers_going() == 0);
    let request: Value =
        serde_json::from_str(&fs::read_to_string(c.run.scratch.root.join("request")).unwrap())
            .unwrap();
    assert_eq!(request["provider"], "ollama");
}

// --- the quit ----------------------------------------------------------------------------------

/// A grace that ends in the test. Its time runs from the start of the quit, and so does the quit's
/// ceiling, so both are long enough for a slow machine to hear what the worker says meanwhile.
const GRACE_THAT_ENDS: Duration = Duration::from_secs(5);

/// The short waits, with a ceiling that comes after [`GRACE_THAT_ENDS`] when that is the grace.
fn quit_timings(grace: Duration) -> Timings {
    let fast = Timings::fast();
    if grace == GRACE_THAT_ENDS {
        Timings {
            quit_ceiling: 2 * GRACE_THAT_ENDS,
            ..fast
        }
    } else {
        fast
    }
}

fn held_for_quit(chat: &str, grace: Duration) -> (Ctx, String) {
    let (setup, root, pipes) = setup(chat);
    let c = start_with(
        Setup {
            quit_grace: Some(grace),
            timings: Some(quit_timings(grace)),
            ..setup
        },
        root,
        pipes,
    );
    let thread = c.thread("Bio", "Quit?");
    c.ask("Bio", &thread).unwrap();
    c.pipe("delta1").wait(WAIT);
    (c, thread)
}

fn cut_content(text_so_far: &str) -> String {
    if text_so_far.is_empty() {
        NOTE.to_string()
    } else {
        format!("{text_so_far}\n\n{NOTE}")
    }
}

#[test]
fn a_quit_saves_the_text_so_far_with_the_note_before_it_waits_for_anything() {
    let (c, thread) = held_for_quit(HELD, Duration::from_secs(3600));
    c.wait_for_delta(&thread, "Hello ");
    c.core().begin_quit();
    // `begin_quit` has returned: the line is in the file already, and the worker is still held.
    let answers = c.answers("Bio", &thread);
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["content"], cut_content("Hello"));
    assert_eq!(answers[0]["supported"], false);
    assert_eq!(answers[0]["citations"], json!([]));
    assert_eq!(answers[0]["role"], "assistant");
    assert!(c.endings().is_empty());
    // A thread of an answer begun now is refused.
    let refused = c.ask("Bio", &thread).unwrap_err();
    assert_eq!(
        (refused.kind, refused.message.as_str()),
        (ErrorKind::Busy, QUITTING)
    );
    c.pipe("go").signal(WAIT);
    c.wait_for_done(&thread);
}

#[test]
fn an_answer_that_ends_within_the_grace_replaces_its_cut_line_where_it_is_and_a_rename_stays() {
    let (c, thread) = held_for_quit(HELD, Duration::from_secs(3600));
    c.wait_for_delta(&thread, "Hello ");
    c.core().begin_quit();
    assert_eq!(c.answers("Bio", &thread).len(), 1);
    // A rename that a quit refuses through the api is made here on the files: it must survive.
    let git = common::files::test_git(&c.run.scratch);
    let clock = common::files::StepClock::new();
    arbor_core::chat_threads::ChatThreads {
        names: &git,
        clock: &clock,
    }
    .rename(&c.root, "Bio", &thread, "Renamed in the quit")
    .unwrap();
    let before_lines = c.lines("Bio", &thread);
    assert_eq!(before_lines.len(), 2);
    c.pipe("go").signal(WAIT);
    c.wait_for_done(&thread);
    let lines = c.lines("Bio", &thread);
    // The question's line is as it was, the cut line is the answer now, and nothing else moved.
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0], before_lines[0]);
    assert_eq!(lines[1]["content"], "Hello world");
    assert_eq!(lines[1]["supported"], true);
    assert_eq!(c.meta("Bio")[0].title, "Renamed in the quit");
    assert_eq!(c.endings().len(), 1);
}

#[test]
fn a_quit_waits_for_an_answer_that_is_going_and_does_not_wait_out_the_grace() {
    let (c, thread) = held_for_quit(HELD, Duration::from_secs(3600));
    c.wait_for_delta(&thread, "Hello ");
    c.core().begin_quit();
    let (ended, shut_down) = std::sync::mpsc::channel();
    let quitting = {
        let core = c.run.core.clone();
        std::thread::spawn(move || {
            core.shutdown();
            let _ = ended.send(());
        })
    };
    // The quit has asked the jobs to stop and is waiting; the answer has not ended.
    assert!(until(WAIT, || c
        .run
        .log()
        .contains("ending: the jobs are told to stop")));
    assert!(shut_down.try_recv().is_err());
    c.pipe("go").signal(WAIT);
    // The answer ends within the grace: its line is whole, and the quit is over without the hour.
    c.wait_for_done(&thread);
    shut_down.recv_timeout(WAIT).expect("the quit did not end");
    quitting.join().unwrap();
    let lines = c.lines("Bio", &thread);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["content"], "Hello world");
    assert_eq!(lines[1]["supported"], true);
}

#[test]
fn an_answer_still_going_when_the_grace_ends_keeps_its_cut_line_with_the_later_text() {
    let (c, thread) = held_for_quit(TWO_STEPS, GRACE_THAT_ENDS);
    c.wait_for_delta(&thread, "Hello ");
    c.core().begin_quit();
    assert_eq!(
        c.answers("Bio", &thread)[0]["content"],
        cut_content("Hello")
    );
    // The app's hook for the delta "world" does not return until the test lets it: the thread of
    // the answer is held there, so it is not what saves the later text.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    c.events().on_event(move |event| {
        if matches!(event, CoreEvent::ChatDelta { text, .. } if text == "world") {
            let _ = held.lock().unwrap().recv();
        }
    });
    // The worker says more within the grace, and Core has read it.
    c.pipe("go").signal(WAIT);
    c.pipe("delta2").wait(WAIT);
    c.wait_for_delta(&thread, "world");
    let quitting = {
        let core = c.run.core.clone();
        std::thread::spawn(move || core.shutdown())
    };
    // The grace ends: the quit rewrites the line with the later text, with the answer's own thread
    // still held, and ends the worker, so its `chat_done` never comes.
    assert!(until(WAIT, || {
        c.answers("Bio", &thread)[0]["content"] == cut_content("Hello world")
    }));
    release.send(()).unwrap();
    quitting.join().unwrap();
    let answers = c.answers("Bio", &thread);
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["content"], cut_content("Hello world"));
    assert_eq!(answers[0]["supported"], false);
    let ends = c.endings();
    assert_eq!(ends.len(), 1);
    let CoreEvent::ChatDone { answer, .. } = &ends[0] else {
        panic!("{ends:?}")
    };
    assert_eq!(
        answer.content.as_deref(),
        Some(cut_content("Hello world").as_str())
    );
}

#[test]
fn quit_now_makes_the_same_save_at_once_and_a_chat_with_no_text_yet_gets_the_note_alone() {
    let (c, thread) = held_for_quit(NO_TEXT_YET, Duration::from_secs(3600));
    c.core().quit_now();
    let answers = c.answers("Bio", &thread);
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["content"], NOTE);
    assert_eq!(answers[0]["supported"], false);
    assert_eq!(answers[0]["citations"], json!([]));
    // The worker is ended and does not get to say "Late".
    assert!(until(WAIT, || c.core().chat_answers_going() == 0));
    assert_eq!(c.answers("Bio", &thread)[0]["content"], NOTE);
    // A second call, and one after `begin_quit`, change nothing.
    c.core().quit_now();
    c.core().begin_quit();
    assert_eq!(c.answers("Bio", &thread).len(), 1);
}

#[test]
fn a_save_that_fails_at_a_quit_sends_chat_failed_and_leaves_the_file_as_it_was_with_no_retry() {
    let (c, thread) = held_for_quit(HELD, Duration::from_secs(3600));
    c.wait_for_delta(&thread, "Hello ");
    let before = c.bytes("Bio", &thread);
    let index = fs::read(c.chat_dir("Bio").join("index.json")).unwrap();
    let folder = ReadOnly::new(&c.chat_dir("Bio"));
    c.core().begin_quit();
    assert_eq!(c.bytes("Bio", &thread), before);
    // The worker goes on to its end within the grace; nothing is saved for it, and the app is told.
    c.pipe("go").signal(WAIT);
    let message = c.wait_for_failed(&thread);
    assert!(
        message.to_lowercase().contains("permission denied"),
        "{message}"
    );
    drop(folder);
    assert_eq!(c.bytes("Bio", &thread), before);
    assert_eq!(
        fs::read(c.chat_dir("Bio").join("index.json")).unwrap(),
        index
    );
    assert_eq!(c.endings().len(), 1);
}

#[test]
fn a_quit_during_the_sign_in_check_starts_no_worker_and_leaves_the_note_alone_in_the_thread() {
    let (setup, root, pipes) = setup(BASIC);
    let c = start_with(
        Setup {
            quit_grace: Some(Duration::from_secs(3600)),
            ..setup
        },
        root,
        pipes,
    );
    let thread = c.thread("Bio", "Slow check?");
    fs::write(c.run.scratch.root.join("auth-hold"), "x").unwrap();
    let asking = {
        let core = c.run.core.clone();
        let args = c.args("Bio", &thread, "Slow check?");
        std::thread::spawn(move || start_chat(&core, args))
    };
    c.pipe("auth-asked").wait(WAIT);
    c.core().begin_quit();
    c.pipe("auth-go").signal(WAIT);
    let ended = asking.join().unwrap().unwrap_err();
    assert_eq!(
        (ended.kind, ended.message.as_str()),
        (ErrorKind::Busy, QUITTING)
    );
    assert_eq!(c.worker_calls("chat"), 0);
    // The answer was going when the quit began, so its line is the note alone.
    let answers = c.answers("Bio", &thread);
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["content"], NOTE);
    assert!(until(WAIT, || c.core().chat_answers_going() == 0));
}

// --- a key that comes in two pieces of the answer ----------------------------------------------

const SPLIT_KEY: &str = "sk-test-SPLIT-key-999";

/// A key in two pieces, the first said before the pipe `delta1` and the second after `go`; then it
/// waits on `go2` for good.
const KEY_IN_TWO_PIECES: &str = r#"
cat > "$here/request"
echo '{"type":"chat_delta","delta":"the key: sk-test-SPL"}'
printf x > 'PIPES/delta1'
read -r _ < 'PIPES/go'
echo '{"type":"chat_delta","delta":"IT-key-999 end"}'
printf x > 'PIPES/delta2'
read -r _ < 'PIPES/go2'
echo '{"type":"chat_done","mode":"ask","supported":true,"markdown":"Too late","citations":[]}'
"#;

/// An answer that is going with a key of its own, held after the first piece.
fn answering_with_a_key(grace: Duration) -> (Ctx, String) {
    let store = Arc::new(arbor_core::MemorySecretStore::new());
    arbor_core::SecretStore::set(&*store, "openai_api", SPLIT_KEY).unwrap();
    let (setup, root, pipes) = setup(KEY_IN_TWO_PIECES);
    let c = start_with(
        Setup {
            quit_grace: Some(grace),
            timings: Some(quit_timings(grace)),
            block_remote_api: false,
            ..setup.with_secret_store(store)
        },
        root,
        pipes,
    );
    let thread = c.thread("Bio", "Q?");
    let mut args = c.args("Bio", &thread, "Q?");
    args.provider = Some("openai_api".into());
    start_chat(c.core(), args).unwrap();
    c.pipe("delta1").wait(WAIT);
    c.wait_for_delta(&thread, "the key: sk-test-SPL");
    (c, thread)
}

#[test]
fn a_key_that_comes_in_two_pieces_is_hidden_in_the_cut_line_a_quit_saves_and_the_file_holds_no_key()
{
    let (c, thread) = answering_with_a_key(Duration::from_secs(3600));
    // Both pieces are in, before the quit.
    c.pipe("go").signal(WAIT);
    c.pipe("delta2").wait(WAIT);
    c.wait_for_delta(&thread, "IT-key-999 end");

    c.core().begin_quit();

    let answers = c.answers("Bio", &thread);
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["content"], cut_content("the key: *** end"));
    let saved = String::from_utf8(c.bytes("Bio", &thread)).unwrap();
    assert!(!saved.contains(SPLIT_KEY), "{saved}");
    assert!(!saved.contains("SPLIT-key"), "{saved}");
    // The pieces sent to the window are as the worker said them: the first of them can't tell
    // that a key has begun.
    let pieces: Vec<String> = c
        .events()
        .all()
        .into_iter()
        .filter_map(|e| match e {
            CoreEvent::ChatDelta { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(pieces, ["the key: sk-test-SPL", "IT-key-999 end"]);
    c.pipe("go2").signal(WAIT);
    c.wait_for_done(&thread);
}

#[test]
fn a_key_that_is_whole_only_once_the_second_piece_is_in_is_hidden_in_the_line_a_refresh_rewrites() {
    let (c, thread) = answering_with_a_key(GRACE_THAT_ENDS);
    // The first save has the first piece alone, which holds no key yet.
    c.core().begin_quit();
    assert_eq!(
        c.answers("Bio", &thread)[0]["content"],
        cut_content("the key: sk-test-SPL")
    );
    // The second piece comes after that save, and the key is whole in the text now.
    c.pipe("go").signal(WAIT);
    c.pipe("delta2").wait(WAIT);
    c.wait_for_delta(&thread, "IT-key-999 end");
    let quitting = {
        let core = c.run.core.clone();
        std::thread::spawn(move || core.shutdown())
    };
    assert!(until(WAIT, || {
        c.answers("Bio", &thread)[0]["content"] == cut_content("the key: *** end")
    }));
    quitting.join().unwrap();

    let saved = String::from_utf8(c.bytes("Bio", &thread)).unwrap();
    assert!(!saved.contains(SPLIT_KEY), "{saved}");
    assert!(!saved.contains("SPLIT-key"), "{saved}");
    assert_eq!(c.answers("Bio", &thread).len(), 1);
}
