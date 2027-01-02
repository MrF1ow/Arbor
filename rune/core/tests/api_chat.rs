//! The chat group of `arbor_core::api`, on a scratch library through a started Core: the threads of
//! a class (or of the whole library, `.library`) and the files v0.6.3 kept them in. How each file
//! reads when it is not what it should be is `chat_threads.rs`'s own test; these go through the api:
//! what a call refuses before a file is touched, what two calls at once leave, and what a link
//! does.

mod api_support;
mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;

use api_support::{link, outside, put, text, THREAD};
use arbor_core::api::chat::*;
use arbor_core::chat_threads::{chat_writes_waiting, hold_chat_writes};
use arbor_core::{ApiError, Core, ErrorKind};
use common::api_values::{ABS, IDS, UP, UP_X};
use common::files::{names, tauri_fixture};
use common::library_in;
use core_support::{make_repository, until, Running, Setup, WAIT};
use serde_json::{json, Value};

const EMAIL: &str = "member@example.com";

/// A Core whose clock moves on every time it is read, so the change times of threads order the
/// way the calls did.
fn start() -> Running {
    Setup::new()
        .with_clock(Arc::new(common::files::StepClock::new()))
        .start()
}

/// A library whose git user is [`EMAIL`], so its chats are under `.arbor/users/<EMAIL>/chat`.
fn lib(run: &Running, name: &str) -> PathBuf {
    let root = library_in(&run.scratch, name);
    make_repository(&root, Some(EMAIL));
    root
}

fn chat_dir(root: &Path, course: &str) -> PathBuf {
    root.join(".arbor")
        .join("users")
        .join(EMAIL)
        .join("chat")
        .join(course)
}

/// Every file and folder below `path` with its bytes, or the target of a link, sorted.
fn tree(path: &Path) -> Vec<String> {
    fn walk(path: &Path, base: &Path, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let at = entry.path();
            let relative = at.strip_prefix(base).unwrap().display().to_string();
            let meta = fs::symlink_metadata(&at).unwrap();
            if meta.file_type().is_symlink() {
                out.push(format!(
                    "{relative} -> {}",
                    fs::read_link(&at).unwrap().display()
                ));
            } else if meta.is_dir() {
                out.push(format!("{relative}/"));
                walk(&at, base, out);
            } else {
                out.push(format!("{relative} = {:?}", fs::read(&at).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(path, path, &mut out);
    out.sort();
    out
}

/// The whole scratch folder as [`tree`] has it, without the two files Core's own sign-in checks
/// write at any moment: its log, and the stand-in worker's list of calls. That list must hold
/// sign-in checks and nothing else, so a call that ran a worker is still seen.
fn all_but_sign_in_checks(run: &Running) -> Vec<String> {
    let calls = fs::read_to_string(run.scratch.root.join("calls")).unwrap_or_default();
    for call in calls.lines() {
        assert!(call.starts_with("check-auth "), "a worker ran: {call:?}");
    }
    let mut all = tree(run.scratch.dir.path());
    all.retain(|line| {
        !line.starts_with("app-root/calls = ")
            && !line.starts_with("app-root/logs/com.arbor.app/arbor-rune.log = ")
    });
    all
}

fn user(content: &str) -> Value {
    json!({"ts": "2026-12-01T10:00:00Z", "role": "user", "mode": "ask", "content": content})
}

fn list(run: &Running, root: &Path, course: &str) -> Result<Vec<ThreadMeta>, ApiError> {
    list_chat_threads(
        &run.core,
        ListChatThreadsArgs {
            root: text(root),
            course: course.into(),
        },
    )
}

fn create(run: &Running, root: &Path, course: &str, mode: &str) -> Result<ThreadMeta, ApiError> {
    create_chat_thread(
        &run.core,
        CreateChatThreadArgs {
            root: text(root),
            course: course.into(),
            mode: mode.into(),
        },
    )
}

fn read(run: &Running, root: &Path, course: &str, thread: &str) -> Result<Vec<Value>, ApiError> {
    read_chat_thread(
        &run.core,
        ReadChatThreadArgs {
            root: text(root),
            course: course.into(),
            thread: thread.into(),
        },
    )
}

fn append(
    run: &Running,
    root: &Path,
    course: &str,
    thread: &str,
    lines: Vec<Value>,
) -> Result<ThreadMeta, ApiError> {
    append_chat_thread_lines(
        &run.core,
        AppendChatThreadLinesArgs {
            root: text(root),
            course: course.into(),
            thread: thread.into(),
            lines,
        },
    )
}

fn rename(
    run: &Running,
    root: &Path,
    course: &str,
    thread: &str,
    title: &str,
) -> Result<ThreadMeta, ApiError> {
    rename_chat_thread(
        &run.core,
        RenameChatThreadArgs {
            root: text(root),
            course: course.into(),
            thread: thread.into(),
            title: title.into(),
        },
    )
}

fn set_mode(
    run: &Running,
    root: &Path,
    course: &str,
    thread: &str,
    mode: &str,
) -> Result<ThreadMeta, ApiError> {
    set_chat_thread_mode(
        &run.core,
        SetChatThreadModeArgs {
            root: text(root),
            course: course.into(),
            thread: thread.into(),
            mode: mode.into(),
        },
    )
}

fn delete(run: &Running, root: &Path, course: &str, thread: &str) -> Result<(), ApiError> {
    delete_chat_thread(
        &run.core,
        DeleteChatThreadArgs {
            root: text(root),
            course: course.into(),
            thread: thread.into(),
        },
    )
}

fn delete_all(run: &Running, root: &Path, course: &str) -> Result<(), ApiError> {
    delete_all_chat_threads(
        &run.core,
        DeleteAllChatThreadsArgs {
            root: text(root),
            course: course.into(),
        },
    )
}

fn refused(error: ApiError, kind: ErrorKind, message: &str) {
    assert_eq!((error.kind, error.message.as_str()), (kind, message));
}

// --- the group, through the api --------------------------------------------------------------

#[test]
fn the_chat_group_makes_names_changes_and_removes_threads_of_a_class_and_of_the_library() {
    let run = start();
    let root = lib(&run, "lib");

    assert_eq!(list(&run, &root, "Bio").unwrap(), Vec::<ThreadMeta>::new());
    let first = create(&run, &root, "Bio", "ask").unwrap();
    let second = create(&run, &root, "Bio", "explain").unwrap();
    assert_eq!(
        (first.title.as_str(), first.mode.as_str()),
        ("New chat", "ask")
    );
    assert_eq!(second.mode, "explain");
    assert_ne!(first.id, second.id);
    assert_eq!(first.created_at, first.updated_at);

    // The first user line names a thread that is still "New chat"; every field of a line stays.
    let lines = vec![
        json!({"ts":"t1","role":"user","mode":"ask","content":"  What is\n a cell?  ","focus":{"text":"x","digest":"Bio/digests/a.md","heading":null}}),
        json!({"ts":"t2","role":"assistant","content":"A unit.","citations":[{"id":"c1"}],"future_field":{"b":1,"a":2}}),
    ];
    let appended = append(&run, &root, "Bio", &first.id, lines.clone()).unwrap();
    assert_eq!(appended.title, "What is a cell?");
    assert_ne!(appended.updated_at, first.updated_at);
    assert_eq!(read(&run, &root, "Bio", &first.id).unwrap(), lines);
    // One compact line each, the keys sorted at every depth.
    let on_disk =
        fs::read_to_string(chat_dir(&root, "Bio").join(format!("{}.jsonl", first.id))).unwrap();
    assert_eq!(
        on_disk.lines().nth(1).unwrap(),
        r#"{"citations":[{"id":"c1"}],"content":"A unit.","future_field":{"a":2,"b":1},"role":"assistant","ts":"t2"}"#
    );
    // A second append adds to the end and does not rename a thread that has a name.
    let more = append(&run, &root, "Bio", &first.id, vec![user("Next")]).unwrap();
    assert_eq!(more.title, "What is a cell?");
    assert_eq!(read(&run, &root, "Bio", &first.id).unwrap().len(), 3);

    // The newest change first.
    let listed = list(&run, &root, "Bio").unwrap();
    assert_eq!(
        listed.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        [first.id.as_str(), second.id.as_str()]
    );
    let renamed = rename(&run, &root, "Bio", &second.id, "  Osmosis  ").unwrap();
    assert_eq!(renamed.title, "Osmosis");
    let moved = set_mode(&run, &root, "Bio", &second.id, "ask").unwrap();
    assert_eq!(moved.mode, "ask");
    assert_eq!(list(&run, &root, "Bio").unwrap()[0].id, second.id);
    // A thread with no file reads as no lines.
    assert_eq!(
        read(&run, &root, "Bio", &second.id).unwrap(),
        Vec::<Value>::new()
    );

    // The whole library's chats are their own class, apart from every class's.
    let scoped = create(&run, &root, ".library", "ask").unwrap();
    assert_eq!(list(&run, &root, ".library").unwrap(), vec![scoped.clone()]);
    assert_eq!(list(&run, &root, "Bio").unwrap().len(), 2);

    delete(&run, &root, "Bio", &first.id).unwrap();
    let left = list(&run, &root, "Bio").unwrap();
    assert_eq!(left.len(), 1);
    assert!(!chat_dir(&root, "Bio")
        .join(format!("{}.jsonl", first.id))
        .exists());
    delete_all(&run, &root, "Bio").unwrap();
    assert!(list(&run, &root, "Bio").unwrap().is_empty());
    assert!(!chat_dir(&root, "Bio").exists());
    assert_eq!(list(&run, &root, ".library").unwrap().len(), 1);
    // Nothing to delete is no error for a class.
    delete_all(&run, &root, "Bio").unwrap();
}

#[test]
fn a_line_that_is_not_a_user_or_assistant_object_is_refused_with_v063s_text_and_nothing_is_written()
{
    let run = start();
    let root = lib(&run, "lib");
    let thread = create(&run, &root, "Bio", "ask").unwrap();
    let before = tree(&root);
    for (line, message) in [
        (json!({"content": "no role"}), "Chat line must have a role"),
        (json!("just text"), "Chat line must have a role"),
        (json!(["role", "user"]), "Chat line must have a role"),
        (json!(null), "Chat line must have a role"),
        (json!({"role": 7}), "Chat line must have a role"),
        (
            json!({"role": "system", "content": "x"}),
            "Invalid chat line role: system",
        ),
        (json!({"role": "User"}), "Invalid chat line role: User"),
    ] {
        // A good line before it is not written either.
        let error = append(
            &run,
            &root,
            "Bio",
            &thread.id,
            vec![user("fine"), line.clone()],
        )
        .unwrap_err();
        refused(error, ErrorKind::Invalid, message);
        assert_eq!(tree(&root), before, "{line}");
    }
}

#[test]
fn no_lines_bump_the_change_time_and_write_no_line() {
    let run = start();
    let root = lib(&run, "lib");
    let thread = create(&run, &root, "Bio", "ask").unwrap();
    let bumped = append(&run, &root, "Bio", &thread.id, vec![]).unwrap();
    assert_eq!(bumped.title, "New chat");
    assert_ne!(bumped.updated_at, thread.updated_at);
    assert_eq!(
        read(&run, &root, "Bio", &thread.id).unwrap(),
        Vec::<Value>::new()
    );
    // Many lines go in one call, in order.
    let many: Vec<Value> = (0..200).map(|n| user(&format!("line {n}"))).collect();
    append(&run, &root, "Bio", &thread.id, many.clone()).unwrap();
    assert_eq!(read(&run, &root, "Bio", &thread.id).unwrap(), many);
}

// --- what is refused, and before what -----------------------------------------------------------

/// Each function with a bad `course`, a bad `thread`, a bad `mode` or a bad `title` given, as
/// `(name, call)`: the call takes the library, the class, the thread, the mode and the title.
type Call = fn(&Running, &Path, &str, &str, &str, &str) -> Result<(), ApiError>;

fn calls() -> Vec<(&'static str, Call)> {
    fn done<T>(result: Result<T, ApiError>) -> Result<(), ApiError> {
        result.map(drop)
    }
    vec![
        ("list_chat_threads", |r, root, c, _t, _m, _n| {
            done(list(r, root, c))
        }),
        ("create_chat_thread", |r, root, c, _t, m, _n| {
            done(create(r, root, c, m))
        }),
        ("read_chat_thread", |r, root, c, t, _m, _n| {
            done(read(r, root, c, t))
        }),
        ("append_chat_thread_lines", |r, root, c, t, _m, _n| {
            done(append(r, root, c, t, vec![user("x")]))
        }),
        ("rename_chat_thread", |r, root, c, t, _m, n| {
            done(rename(r, root, c, t, n))
        }),
        ("set_chat_thread_mode", |r, root, c, t, m, _n| {
            done(set_mode(r, root, c, t, m))
        }),
        ("delete_chat_thread", |r, root, c, t, _m, _n| {
            done(delete(r, root, c, t))
        }),
        ("delete_all_chat_threads", |r, root, c, _t, _m, _n| {
            done(delete_all(r, root, c))
        }),
    ]
}

#[test]
fn a_class_that_is_not_one_plain_name_and_a_bad_thread_id_mode_or_title_are_invalid_before_any_file_is_touched(
) {
    let run = start();
    let there = lib(&run, "lib");
    let missing = run.scratch.dir.path().join("libraries").join("nowhere");
    let made = create(&run, &there, "Bio", "ask").unwrap();
    let before = all_but_sign_in_checks(&run);
    let reserved = [
        "study",
        "digests",
        "chat",
        "local",
        "_arbor_cache",
        ".arbor",
        ".git",
        ".x",
        "Study",
        "CHAT",
    ];
    let nul = "a\0b";
    let classes: Vec<&str> = IDS
        .iter()
        .copied()
        .chain([ABS, UP_X, nul])
        .chain(reserved)
        .collect();
    for (name, call) in calls() {
        // The whole library's scope is fine as a class; a bad class is Invalid whether or not the
        // library is there.
        for class in &classes {
            for root in [&there, &missing] {
                let error = call(&run, root, class, &made.id, "ask", "Title").unwrap_err();
                assert_eq!(
                    error.kind,
                    ErrorKind::Invalid,
                    "{name} {class:?}: {error:?}"
                );
                assert_eq!(all_but_sign_in_checks(&run), before, "{name} {class:?}");
            }
        }
        // A class that is fine on a library that is not there: the library comes next.
        let error = call(&run, &missing, "Bio", &made.id, "ask", "Title").unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound, "{name}: {error:?}");
        assert_eq!(
            error.message,
            format!("Library folder not found: {}", missing.display())
        );
    }
    // A thread id that is not `t-<time>-<hex>`, to the letter.
    let with_up = format!("{THREAD}/{UP}");
    let bad_threads = [
        with_up.as_str(),
        "",
        UP,
        "a/b",
        ABS,
        "t-20261222T101112Z-ABCDEF",
        "t-20261222T101112Z-abcde",
        "t-20261222T101112Z-abcdefg",
        "t-20261222T101112-abcdef",
        "T-20261222T101112Z-abcdef",
        "t-2026122xT101112Z-abcdef",
        "t-20261222T101112Z-abcdeg",
        " t-20261222T101112Z-abcdef",
        "t-20261222T101112Z-abcdef\n",
        "t-２0261222T101112Z-abcdef",
    ];
    for (name, call) in calls() {
        if matches!(
            name,
            "list_chat_threads" | "create_chat_thread" | "delete_all_chat_threads"
        ) {
            continue;
        }
        for thread in bad_threads {
            for root in [&there, &missing] {
                let error = call(&run, root, "Bio", thread, "ask", "Title").unwrap_err();
                refused(error, ErrorKind::Invalid, "Invalid thread id");
                assert_eq!(all_but_sign_in_checks(&run), before, "{name} {thread:?}");
            }
        }
    }
    // A mode that is neither of the two, for the two that take one.
    for mode in ["quiz", "", "Ask", "ask ", UP] {
        for call in [calls()[1].1, calls()[5].1] {
            let error = call(&run, &there, "Bio", &made.id, mode, "Title").unwrap_err();
            refused(
                error,
                ErrorKind::Invalid,
                &format!("Invalid chat mode: {mode}"),
            );
        }
    }
    // A title of nothing, of only spaces, and of 121 characters.
    let long = "あ".repeat(121);
    for title in ["", "   ", "\n\t", long.as_str()] {
        let error = rename(&run, &there, "Bio", &made.id, title).unwrap_err();
        refused(error, ErrorKind::Invalid, "Title must be 1–120 characters");
    }
    assert_eq!(all_but_sign_in_checks(&run), before);
    // 120 characters is the most, counted as characters and not bytes.
    let fits = "あ".repeat(120);
    assert_eq!(
        rename(&run, &there, "Bio", &made.id, &fits).unwrap().title,
        fits
    );
}

#[test]
fn a_missing_library_and_a_missing_thread_are_not_found_with_v063s_text() {
    let run = start();
    let root = lib(&run, "lib");
    let gone = run.scratch.dir.path().join("libraries").join("gone");
    refused(
        list(&run, &gone, "Bio").unwrap_err(),
        ErrorKind::NotFound,
        &format!("Library folder not found: {}", gone.display()),
    );
    // A path that is not absolute is not a library.
    let error = list_chat_threads(
        &run.core,
        ListChatThreadsArgs {
            root: "relative/lib".into(),
            course: "Bio".into(),
        },
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);

    create(&run, &root, "Bio", "ask").unwrap();
    let before = tree(&root);
    refused(
        append(&run, &root, "Bio", THREAD, vec![user("x")]).unwrap_err(),
        ErrorKind::NotFound,
        "Thread not found",
    );
    refused(
        rename(&run, &root, "Bio", THREAD, "T").unwrap_err(),
        ErrorKind::NotFound,
        "Thread not found",
    );
    refused(
        set_mode(&run, &root, "Bio", THREAD, "explain").unwrap_err(),
        ErrorKind::NotFound,
        "Thread not found",
    );
    refused(
        delete(&run, &root, "Bio", THREAD).unwrap_err(),
        ErrorKind::NotFound,
        "Thread not found",
    );
    // A line is not left in a file no index lists.
    assert_eq!(tree(&root), before);
    assert_eq!(
        read(&run, &root, "Bio", THREAD).unwrap(),
        Vec::<Value>::new()
    );
}

#[test]
fn a_viewer_of_a_shared_library_may_use_chats() {
    let run = start();
    let root = library_in(&run.scratch, "shared");
    make_repository(&root, Some("me@x.org"));
    put(
        &root,
        ".arbor/library.json",
        &json!({"name": "S", "created_by": "o@x.org", "members": [
            {"email": "o@x.org", "role": "owner"}, {"email": "me@x.org", "role": "viewer"}]})
        .to_string(),
    );
    let made = create(&run, &root, "Bio", "ask").unwrap();
    append(&run, &root, "Bio", &made.id, vec![user("Q")]).unwrap();
    rename(&run, &root, "Bio", &made.id, "Mine").unwrap();
    set_mode(&run, &root, "Bio", &made.id, "explain").unwrap();
    assert_eq!(read(&run, &root, "Bio", &made.id).unwrap().len(), 1);
    delete(&run, &root, "Bio", &made.id).unwrap();
    assert!(root
        .join(".arbor/users/me@x.org/chat/Bio/index.json")
        .is_file());
}

// --- two calls at once --------------------------------------------------------------------------

/// Runs `call` on a thread of its own; its result comes on the channel.
fn spawn<T: Send + 'static>(
    run: &Running,
    call: impl FnOnce(&Core) -> T + Send + 'static,
) -> mpsc::Receiver<T> {
    let core: Arc<Core> = run.core.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(call(&core));
    });
    rx
}

/// Holds the lock of the chat writes, starts both calls, waits until both are at the lock, checks
/// that neither has done anything, and lets them go. The order they then take the lock in is the
/// system's; what is left must be the same either way.
fn two_at_the_lock<A: Send + 'static, B: Send + 'static>(
    run: &Running,
    root: &Path,
    first: impl FnOnce(&Core) -> A + Send + 'static,
    second: impl FnOnce(&Core) -> B + Send + 'static,
) -> (A, B) {
    let held = hold_chat_writes();
    let before = tree(root);
    let waiting = chat_writes_waiting();
    let (a, b) = (spawn(run, first), spawn(run, second));
    assert!(
        until(WAIT, || chat_writes_waiting() >= waiting + 2),
        "both calls are not at the lock"
    );
    // At the lock they have written nothing and have not answered.
    assert_eq!(tree(root), before);
    assert!(a.try_recv().is_err() && b.try_recv().is_err());
    drop(held);
    (a.recv().unwrap(), b.recv().unwrap())
}

#[test]
fn an_append_beside_a_rename_and_an_append_beside_a_mode_change_lose_no_line_and_no_title() {
    let run = start();
    let root = lib(&run, "lib");
    // The library's user is asked for once, so that both calls below go straight to the lock.
    let thread = create(&run, &root, "Bio", "ask").unwrap();
    let args = |lines: Vec<Value>| AppendChatThreadLinesArgs {
        root: text(&root),
        course: "Bio".into(),
        thread: thread.id.clone(),
        lines,
    };

    let (appended, renamed) = two_at_the_lock(
        &run,
        &root,
        {
            let args = args(vec![user("Question one")]);
            move |core| append_chat_thread_lines(core, args)
        },
        {
            let (root, id) = (text(&root), thread.id.clone());
            move |core| {
                rename_chat_thread(
                    core,
                    RenameChatThreadArgs {
                        root,
                        course: "Bio".into(),
                        thread: id,
                        title: "Renamed".into(),
                    },
                )
            }
        },
    );
    appended.unwrap();
    renamed.unwrap();
    let listed = list(&run, &root, "Bio").unwrap();
    // The title the person typed stays, whichever write went second.
    assert_eq!(listed[0].title, "Renamed");
    assert_eq!(read(&run, &root, "Bio", &thread.id).unwrap().len(), 1);

    let (appended, moved) = two_at_the_lock(
        &run,
        &root,
        {
            let args = args(vec![user("Question two")]);
            move |core| append_chat_thread_lines(core, args)
        },
        {
            let (root, id) = (text(&root), thread.id.clone());
            move |core| {
                set_chat_thread_mode(
                    core,
                    SetChatThreadModeArgs {
                        root,
                        course: "Bio".into(),
                        thread: id,
                        mode: "explain".into(),
                    },
                )
            }
        },
    );
    appended.unwrap();
    moved.unwrap();
    let listed = list(&run, &root, "Bio").unwrap();
    assert_eq!(
        (listed[0].title.as_str(), listed[0].mode.as_str()),
        ("Renamed", "explain")
    );
    assert_eq!(read(&run, &root, "Bio", &thread.id).unwrap().len(), 2);
}

#[test]
fn two_spellings_of_one_library_share_one_lock_and_two_appends_through_them_lose_no_line() {
    let run = start();
    let root = lib(&run, "lib");
    let thread = create(&run, &root, "Bio", "ask").unwrap();
    // The same folder through a link to it.
    let spelled = run.scratch.dir.path().join("libraries").join("other-name");
    std::os::unix::fs::symlink(&root, &spelled).unwrap();
    let line = |text: &str| vec![user(text)];
    let args = |root: &Path, lines: Vec<Value>| AppendChatThreadLinesArgs {
        root: text(root),
        course: "Bio".into(),
        thread: thread.id.clone(),
        lines,
    };

    let (a, b) = two_at_the_lock(
        &run,
        &root,
        {
            let args = args(&root, line("through the folder"));
            move |core| append_chat_thread_lines(core, args)
        },
        {
            let args = args(&spelled, line("through the link"));
            move |core| append_chat_thread_lines(core, args)
        },
    );
    a.unwrap();
    b.unwrap();
    let contents: Vec<String> = read(&run, &root, "Bio", &thread.id)
        .unwrap()
        .iter()
        .map(|l| l["content"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(contents.len(), 2);
    for expected in ["through the folder", "through the link"] {
        assert!(contents.iter().any(|c| c == expected), "{contents:?}");
    }
}

// --- links -------------------------------------------------------------------------------------

/// What one call does with a link at `at` (below the library) to a folder or file outside: it is
/// refused as "Invalid path" and nothing outside changes, or it answers and shows nothing of it.
fn leaves_the_outside_alone(at: &str, to_folder: bool, calls: &[&str]) {
    for name in calls {
        let run = start();
        let root = lib(&run, "lib");
        let made = create(&run, &root, "Bio", "ask").unwrap();
        append(&run, &root, "Bio", &made.id, vec![user("Inside")]).unwrap();
        let elsewhere = outside(&run);
        let target = if to_folder {
            elsewhere.clone()
        } else {
            elsewhere.join("secret.json")
        };
        // The index and the thread file are replaced by a link; a folder is made a link whole.
        let _ = fs::remove_dir_all(root.join(at)).or_else(|_| fs::remove_file(root.join(at)));
        link(&root, at, &target);
        let before = tree(&elsewhere);
        let answer = match *name {
            "list" => list(&run, &root, "Bio").map(|v| format!("{v:?}")),
            "create" => create(&run, &root, "Bio", "ask").map(|v| format!("{v:?}")),
            "read" => read(&run, &root, "Bio", &made.id).map(|v| format!("{v:?}")),
            "append" => {
                append(&run, &root, "Bio", &made.id, vec![user("More")]).map(|v| format!("{v:?}"))
            }
            "rename" => rename(&run, &root, "Bio", &made.id, "T").map(|v| format!("{v:?}")),
            "mode" => set_mode(&run, &root, "Bio", &made.id, "explain").map(|v| format!("{v:?}")),
            "delete" => delete(&run, &root, "Bio", &made.id).map(|()| String::new()),
            "delete_all" => delete_all(&run, &root, "Bio").map(|()| String::new()),
            other => panic!("{other}"),
        };
        let label = format!("{at} / {name}: {answer:?}");
        assert!(
            !format!("{answer:?}").contains("Secret") && !format!("{answer:?}").contains("cards"),
            "{label}"
        );
        match *name {
            // A link where a file or folder is taken away is taken away itself, never followed.
            "delete" | "delete_all" => {
                assert_eq!(tree(&elsewhere), before, "{label}");
            }
            _ => {
                assert_eq!(tree(&elsewhere), before, "{label}");
                // A read of a thread's lines never looks at the index.
                if *name == "read" && at.ends_with("index.json") {
                    assert!(answer.is_ok(), "{label}");
                    continue;
                }
                let error = answer.as_ref().expect_err(&label);
                assert_eq!(error.kind, ErrorKind::Invalid, "{label}");
                assert_eq!(error.message, "Invalid path", "{label}");
            }
        }
    }
}

#[test]
fn a_class_folder_an_index_and_a_folder_above_them_that_are_links_out_are_refused_and_the_outside_stays(
) {
    let user_dir = format!(".arbor/users/{EMAIL}");
    for (at, folder) in [
        (".arbor", true),
        (".arbor/users", true),
        (user_dir.as_str(), true),
        (&format!("{user_dir}/chat"), true),
        (&format!("{user_dir}/chat/Bio"), true),
        (&format!("{user_dir}/chat/Bio/index.json"), false),
    ] {
        leaves_the_outside_alone(
            at,
            folder,
            &["list", "create", "read", "append", "rename", "mode"],
        );
    }
}

#[test]
fn the_two_deletes_through_a_link_out_at_the_class_folder_or_any_folder_above_it_change_nothing_outside(
) {
    let user_dir = format!(".arbor/users/{EMAIL}");
    let class = format!("{user_dir}/chat/Bio");
    for at in [
        ".arbor",
        ".arbor/users",
        user_dir.as_str(),
        &format!("{user_dir}/chat"),
        class.as_str(),
    ] {
        for all in [false, true] {
            let run = start();
            let root = lib(&run, "lib");
            let made = create(&run, &root, "Bio", "ask").unwrap();
            append(&run, &root, "Bio", &made.id, vec![user("Inside")]).unwrap();
            let elsewhere = outside(&run);
            // Where the link leads there is a copy of this class's chat files, at the place a
            // followed link would reach, so that a delete that followed it would change them.
            let below = class.strip_prefix(at).unwrap().trim_start_matches('/');
            let mirrored = elsewhere.join(below);
            fs::create_dir_all(&mirrored).unwrap();
            for entry in fs::read_dir(chat_dir(&root, "Bio")).unwrap() {
                let entry = entry.unwrap();
                fs::copy(entry.path(), mirrored.join(entry.file_name())).unwrap();
            }
            fs::remove_dir_all(root.join(at)).unwrap();
            link(&root, at, &elsewhere);
            let before = tree(&elsewhere);
            let label = format!("{at}, delete all: {all}");
            let result = if all {
                delete_all(&run, &root, "Bio")
            } else {
                delete(&run, &root, "Bio", &made.id)
            };
            refused(
                result.expect_err(&label),
                ErrorKind::Invalid,
                "Invalid path",
            );
            assert_eq!(tree(&elsewhere), before, "{label}");
            assert_eq!(fs::read_link(root.join(at)).unwrap(), elsewhere, "{label}");
        }
    }
}

#[test]
fn a_class_folder_that_is_a_link_out_is_refused_by_both_deletes_and_the_link_stays() {
    for all in [false, true] {
        let run = start();
        let root = lib(&run, "lib");
        let made = create(&run, &root, "Bio", "ask").unwrap();
        append(&run, &root, "Bio", &made.id, vec![user("Inside")]).unwrap();
        let elsewhere = outside(&run);
        let class_folder = chat_dir(&root, "Bio");
        fs::remove_dir_all(&class_folder).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &class_folder).unwrap();
        let before = tree(&elsewhere);
        let result = if all {
            delete_all(&run, &root, "Bio")
        } else {
            delete(&run, &root, "Bio", &made.id)
        };
        refused(result.unwrap_err(), ErrorKind::Invalid, "Invalid path");
        // The call changed nothing: the link is where it was and still leads out, and what it leads
        // to is as it was.
        assert_eq!(fs::read_link(&class_folder).unwrap(), elsewhere, "{all}");
        assert_eq!(tree(&elsewhere), before, "{all}");
    }
}

#[test]
fn a_thread_file_that_is_a_link_out_is_refused_by_read_and_append_and_deleting_it_takes_the_link_only(
) {
    let run = start();
    let root = lib(&run, "lib");
    let made = create(&run, &root, "Bio", "ask").unwrap();
    let elsewhere = outside(&run);
    let file = chat_dir(&root, "Bio").join(format!("{}.jsonl", made.id));
    std::os::unix::fs::symlink(elsewhere.join("secret.md"), &file).unwrap();
    let before = tree(&elsewhere);

    let error = read(&run, &root, "Bio", &made.id).unwrap_err();
    refused(error, ErrorKind::Invalid, "Invalid path");
    let error = append(&run, &root, "Bio", &made.id, vec![user("More")]).unwrap_err();
    refused(error, ErrorKind::Invalid, "Invalid path");
    assert_eq!(tree(&elsewhere), before);

    // The index entry goes, then the link; the file it led to is not touched.
    delete(&run, &root, "Bio", &made.id).unwrap();
    assert!(fs::symlink_metadata(&file).is_err());
    assert_eq!(tree(&elsewhere), before);
    assert!(list(&run, &root, "Bio").unwrap().is_empty());
}

// --- files v0.6.3 made ---------------------------------------------------------------------------

/// The fixture's class folders, copied under this library's user.
fn with_fixture_chats(root: &Path) {
    let from = tauri_fixture("library/.arbor/users/member@example.com/chat");
    for class in ["Biology", ".library"] {
        let to = chat_dir(root, class);
        fs::create_dir_all(&to).unwrap();
        for entry in names(&from.join(class)) {
            fs::copy(from.join(class).join(&entry), to.join(&entry)).unwrap();
        }
    }
}

#[test]
fn a_thread_and_an_index_v063_made_read_and_write_the_same_field_by_field() {
    let run = start();
    let root = lib(&run, "lib");
    with_fixture_chats(&root);
    let index_file = chat_dir(&root, "Biology").join("index.json");
    let old_index = fs::read_to_string(&index_file).unwrap();
    let old: Value = serde_json::from_str(&old_index).unwrap();
    let mut entries: Vec<Value> = old["threads"].as_array().unwrap().clone();
    entries.sort_by(|a, b| b["updated_at"].as_str().cmp(&a["updated_at"].as_str()));

    // What is listed is what the file says, in the order of the change times.
    let listed = list(&run, &root, "Biology").unwrap();
    let as_values: Vec<Value> = listed
        .iter()
        .map(|t| serde_json::to_value(t).unwrap())
        .collect();
    assert_eq!(as_values, entries);
    assert_eq!(listed.len(), 4);

    // What is read is what the file's lines say, every field.
    let osmosis = listed
        .iter()
        .find(|t| t.title == "Explain osmosis")
        .unwrap();
    let file = chat_dir(&root, "Biology").join(format!("{}.jsonl", osmosis.id));
    let old_bytes = fs::read_to_string(&file).unwrap();
    let expected: Vec<Value> = old_bytes
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let lines = read(&run, &root, "Biology", &osmosis.id).unwrap();
    assert_eq!(lines, expected);
    assert_eq!(lines[1]["citations"][0]["quote"], "water \"moves\"");

    // What is written goes after the old bytes, in v0.6.3's form (compact, keys sorted), and the
    // index changes only the entry's change time, with its fields in v0.6.3's order.
    let added = json!({"role": "user", "ts": "2026-12-30T00:00:00Z", "mode": "explain",
                       "content": "And diffusion?", "focus": {"text": "x", "heading": null}});
    let after = append(&run, &root, "Biology", &osmosis.id, vec![added]).unwrap();
    let new_bytes = fs::read_to_string(&file).unwrap();
    assert_eq!(
        new_bytes,
        format!(
            "{old_bytes}{}\n",
            r#"{"content":"And diffusion?","focus":{"heading":null,"text":"x"},"mode":"explain","role":"user","ts":"2026-12-30T00:00:00Z"}"#
        )
    );
    let new_index = fs::read_to_string(&index_file).unwrap();
    let mut changed = old.clone();
    for entry in changed["threads"].as_array_mut().unwrap() {
        if entry["id"] == osmosis.id.as_str() {
            entry["updated_at"] = json!(after.updated_at);
        }
    }
    assert_eq!(serde_json::from_str::<Value>(&new_index).unwrap(), changed);
    assert!(new_index.starts_with(r#"{"version":1,"threads":[{"id":"#));
    assert!(new_index.contains(&format!(
        r#"{{"id":"{}","title":"Explain osmosis","mode":"explain","created_at":"{}","updated_at":"{}"}}"#,
        osmosis.id, osmosis.created_at, after.updated_at
    )));
    assert!(!new_index.ends_with('\n'));

    // The whole library's scope reads the same way.
    let scoped = list(&run, &root, ".library").unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(
        read(&run, &root, ".library", &scoped[0].id).unwrap().len(),
        1
    );
}
