//! The sync group of the api, on a stand-in worker that writes down each call and answers as the
//! test says: the arguments the worker gets, what the typed answers hold, how each ending of the
//! worker leaves the library, and what waits for a sync or for a conflict.
//!
//! The stand-in is told what to do by files in the scratch folder: `say-<key>` is what it prints,
//! `err-<key>` what it says on standard error, `exit-<key>` its exit code, and a named pipe
//! `enter-<key>` (with `gate-<key>`) makes it write to the first and wait on the second. `<key>` is
//! the worker's command, or `show`, `set-remote` and `shared` for the three forms of `sync` that do
//! not sync.

mod api_support;
mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use api_support::{put, text};
use arbor_core::api::courses::{import_sources, split_source, ImportSourcesArgs, SplitSourceArgs};
use arbor_core::api::sync::*;
use arbor_core::events::{CoreEvent, SyncState};
use arbor_core::repo_locks::hold_repo_lock_within;
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::settings::Settings;
use arbor_core::{ApiError, Core, ErrorKind, Timings};
use common::library_in;
use common::standin::Fifo;
use core_support::{
    add_sync_branch, job_ended, list, make_repository, submit_update, Running, Setup, NOTHING, WAIT,
};
use serde_json::json;

const WORKER: &str = r#"
echo "$*" >> "$here/calls"
for a in "$@"; do printf '%s\037' "$a"; done >> "$here/argv"
printf '\036' >> "$here/argv"
root=""; prev=""
for a in "$@"; do if [ "$prev" = --root ]; then root="$a"; fi; prev="$a"; done
key="$1"
if [ "$1" = sync ]; then
  for a in "$@"; do
    case "$a" in --show) key=show ;; --set-remote=*) key=set-remote ;; --shared|--no-shared) key=shared ;; esac
  done
fi
case "$1" in
  check-auth) echo '{"authenticated":true}'; exit 0 ;;
  update|generate)
    echo '{"type":"run_started"}'
    if [ -p "$here/job-enter" ]; then printf x > "$here/job-enter"; read x < "$here/job-gate"; fi
    echo '{"type":"run_done"}'; exit 0 ;;
esac
if [ -p "$here/enter-$key" ]; then printf x > "$here/enter-$key"; read x < "$here/gate-$key"; fi
if [ -e "$here/err-$key" ]; then cat "$here/err-$key" >&2; fi
if [ -e "$here/say-$key" ]; then cat "$here/say-$key"; else
  case "$key" in
    show) echo '{"remote":null,"shared":false}' ;;
    set-remote) echo '{"remote":"https://example.org/lib.git"}' ;;
    shared) echo '{"shared":true}' ;;
    sync) echo '{"ok":true,"action":"up_to_date","commit":"abc1234"}' ;;
    sync-resolve) echo '{"ok":true,"path":"Bio/a.md"}' ;;
    sync-continue) rm -f "$root/.arbor/sync-conflict.json"; echo '{"ok":true,"action":"integrated","commit":"abc1234","head_changed":true}' ;;
    sync-abort) rm -f "$root/.arbor/sync-conflict.json"; echo '{"ok":true,"action":"aborted","had_conflict":true}' ;;
    split-source) echo '{"from":"Bio/a.pdf","to":"Bio/a-2.pdf"}' ;;
  esac
fi
if [ -e "$here/exit-$key" ]; then exit "$(cat "$here/exit-$key")"; fi
"#;

const SESSION: &str = ".arbor/sync-conflict.json";
const OFFLINE: &str =
    "fatal: unable to access 'https://example.invalid/lib.git/': Could not resolve host: example.invalid\n";

fn start() -> Running {
    Setup::new().with_worker(WORKER).start()
}

/// A library of the run's scratch folder: a repository git takes for one, with a class that has a
/// source to split.
fn lib(run: &Running) -> PathBuf {
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, Some("me@x.org"));
    put(&root, "Bio/digests/a.md", "# Cells\n");
    put(&root, "Bio/a.pdf", "pdf");
    root
}

/// What the stand-in prints for `key`.
fn say(run: &Running, key: &str, out: &str) {
    fs::write(run.scratch.root.join(format!("say-{key}")), out).unwrap();
}

/// What the stand-in says on standard error for `key`, and the code it exits with. It prints
/// nothing on standard output unless `say` was told what.
fn fail(run: &Running, key: &str, err: &str, code: i32) {
    let out = run.scratch.root.join(format!("say-{key}"));
    if !out.exists() {
        fs::write(out, "").unwrap();
    }
    fs::write(run.scratch.root.join(format!("err-{key}")), err).unwrap();
    fs::write(
        run.scratch.root.join(format!("exit-{key}")),
        code.to_string(),
    )
    .unwrap();
}

/// The stand-in answers `key` as it does by default again.
fn recover(run: &Running, key: &str) {
    for kind in ["say", "err", "exit"] {
        let _ = fs::remove_file(run.scratch.root.join(format!("{kind}-{key}")));
    }
}

/// A pipe pair the stand-in blocks on for `key`: it writes to `enter` and waits for `gate`.
fn blocks(run: &Running, key: &str) -> (Fifo, Fifo) {
    (
        Fifo::new(&run.scratch.root, &format!("enter-{key}")),
        Fifo::new(&run.scratch.root, &format!("gate-{key}")),
    )
}

/// The stand-in does not block on `enter` any more.
fn stop_blocking(enter: &Fifo) {
    fs::remove_file(enter.path()).unwrap();
}

/// Every call of the stand-in, as its arguments.
fn argv(run: &Running) -> Vec<Vec<String>> {
    fs::read_to_string(run.scratch.root.join("argv"))
        .unwrap_or_default()
        .split('\u{1e}')
        .filter(|call| !call.is_empty())
        .map(|call| call.split('\u{1f}').map(str::to_string).collect::<Vec<_>>())
        .map(|mut call| {
            call.pop();
            call
        })
        .filter(|call| call.first().map(String::as_str) != Some("check-auth"))
        .collect()
}

/// The calls whose command is `command`.
fn argv_of(run: &Running, command: &str) -> Vec<Vec<String>> {
    argv(run)
        .into_iter()
        .filter(|call| call.first().map(String::as_str) == Some(command))
        .collect()
}

fn words(call: &[&str]) -> Vec<String> {
    call.iter().map(|word| word.to_string()).collect()
}

fn now(run: &Running, root: &Path) -> Result<SyncNow, ApiError> {
    sync_now(&run.core, SyncNowArgs { root: text(root) })
}

fn resolve(
    run: &Running,
    root: &Path,
    path: &str,
    side: &str,
    content: Option<&str>,
) -> Result<SyncResolved, ApiError> {
    sync_resolve(
        &run.core,
        SyncResolveArgs {
            root: text(root),
            path: path.into(),
            side: side.into(),
            content: content.map(str::to_string),
        },
    )
}

/// The sync state the hub shows for `root`.
fn state(run: &Running, root: &Path) -> SyncState {
    sync_states(&run.core)
        .unwrap()
        .into_iter()
        .find(|row| row.root == root)
        .map_or(SyncState::Idle, |row| row.state)
}

/// Waits for everything Core started to end.
fn settled(run: &Running) {
    assert!(run.core.runner().wait_idle(WAIT), "Core did not settle");
}

/// The conflict a sync stopped on, as the worker writes it.
fn session() -> serde_json::Value {
    json!({
        "strategy": "merge",
        "upstream": "arbor/main",
        "branch": "main",
        "files": [
            {"path": "Bio/a.md", "binary": false, "mine": "m\n", "theirs": "t\n"},
            {"path": "Bio/pic.png", "binary": true},
        ],
    })
}

fn write_session(root: &Path) {
    put(root, SESSION, &session().to_string());
}

const CONFLICT: &str = r#"{"ok":false,"action":"conflict","files":["Bio/a.md"]}"#;

fn kind_and_text(error: &ApiError) -> (ErrorKind, &str) {
    (error.kind, error.message.as_str())
}

// --- the arguments and the typed answers -------------------------------------------------------

#[test]
fn each_function_asks_the_worker_as_v063_did_and_gives_the_typed_answer() {
    let run = start();
    let root = lib(&run);
    let r = text(&root);
    say(
        &run,
        "show",
        r#"{"remote":"https://example.org/lib.git","shared":true,"sync_remote":"origin","remote_note":"n","last_synced_at":"2026-12-29T10:00:00Z","later":1}"#,
    );

    let shown = sync_show(&run.core, SyncShowArgs { root: r.clone() }).unwrap();
    assert_eq!(
        shown,
        SyncShow {
            remote: Some("https://example.org/lib.git".into()),
            shared: true,
            sync_remote: Some("origin".into()),
            remote_note: Some("n".into()),
            last_synced_at: Some("2026-12-29T10:00:00Z".into()),
        }
    );
    let remote = sync_set_remote(
        &run.core,
        SyncSetRemoteArgs {
            root: r.clone(),
            url: "ssh://git@example.org/lib.git".into(),
        },
    )
    .unwrap();
    assert_eq!(
        remote.remote.as_deref(),
        Some("https://example.org/lib.git")
    );
    for shared in [true, false] {
        let set = sync_set_shared(
            &run.core,
            SyncSetSharedArgs {
                root: r.clone(),
                shared,
            },
        )
        .unwrap();
        assert!(set.shared);
    }
    let synced = now(&run, &root).unwrap();
    assert_eq!(
        synced,
        SyncNow::Report(SyncReport {
            ok: true,
            action: "up_to_date".into(),
            commit: Some("abc1234".into()),
            files: None,
            head_changed: false,
        })
    );
    write_session(&root);
    assert_eq!(
        resolve(&run, &root, "Bio/a.md", "mine", None).unwrap(),
        SyncResolved {
            ok: true,
            path: "Bio/a.md".into()
        }
    );
    resolve(&run, &root, "Bio/a.md", "edit", Some("all of it\n")).unwrap();

    assert_eq!(
        argv(&run),
        [
            words(&["sync", "--root", &r, "--show"]),
            words(&[
                "sync",
                "--root",
                &r,
                "--set-remote=ssh://git@example.org/lib.git"
            ]),
            words(&["sync", "--root", &r, "--shared"]),
            words(&["sync", "--root", &r, "--no-shared"]),
            words(&["sync", "--root", &r]),
            words(&[
                "sync-resolve",
                "--root",
                &r,
                "--path=Bio/a.md",
                "--side",
                "mine"
            ]),
            words(&[
                "sync-resolve",
                "--root",
                &r,
                "--path=Bio/a.md",
                "--side",
                "edit",
                "--content=all of it\n"
            ]),
        ]
    );
}

#[test]
fn continue_and_abort_ask_the_worker_and_give_the_typed_answer() {
    let run = start();
    let root = lib(&run);
    let r = text(&root);
    say(&run, "sync", CONFLICT);
    fs::write(run.scratch.root.join("exit-sync"), "2").unwrap();
    now(&run, &root).unwrap();
    add_sync_branch(&run.scratch, &root);
    write_session(&root);

    let continued = sync_continue(&run.core, SyncContinueArgs { root: r.clone() }).unwrap();
    assert_eq!(
        continued,
        SyncReport {
            ok: true,
            action: "integrated".into(),
            commit: Some("abc1234".into()),
            files: None,
            head_changed: true,
        }
    );
    assert_eq!(
        argv_of(&run, "sync-continue"),
        [words(&["sync-continue", "--root", &r])]
    );

    say(&run, "sync", CONFLICT);
    now(&run, &root).unwrap();
    let aborted = sync_abort(&run.core, SyncAbortArgs { root: r.clone() }).unwrap();
    assert_eq!(
        aborted,
        SyncAborted {
            ok: true,
            action: "aborted".into(),
            had_conflict: true
        }
    );
    assert_eq!(
        argv_of(&run, "sync-abort"),
        [words(&["sync-abort", "--root", &r])]
    );
}

#[test]
fn a_worker_answer_that_lacks_a_field_or_mistypes_one_is_invalid_worker_json_and_an_extra_field_is_ignored(
) {
    let run = start();
    let root = lib(&run);
    let show = || sync_show(&run.core, SyncShowArgs { root: text(&root) });
    for answer in [r#"{}"#, r#"{"shared":"yes"}"#, r#"{"shared":null}"#] {
        say(&run, "show", answer);
        let error = show().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{answer}");
        assert!(
            error.message.starts_with("invalid worker json: "),
            "{answer}: {error}"
        );
    }
    say(&run, "show", r#"{"shared":false,"unknown":[1,2]}"#);
    assert_eq!(
        show().unwrap(),
        SyncShow {
            remote: None,
            shared: false,
            sync_remote: None,
            remote_note: None,
            last_synced_at: None
        }
    );
    // The report of a sync needs its `ok` and `action`; a missing one still ends the sync.
    say(&run, "sync", r#"{"action":"pushed"}"#);
    let error = now(&run, &root).unwrap_err();
    assert!(
        error.message.starts_with("invalid worker json: "),
        "{error}"
    );
    assert_eq!(state(&run, &root), SyncState::Idle);
}

// --- the address of the remote -----------------------------------------------------------------

#[test]
fn an_address_given_to_sync_set_remote_is_judged_before_the_worker_is_asked() {
    let run = start();
    let root = lib(&run);
    let set = |url: &str| {
        sync_set_remote(
            &run.core,
            SyncSetRemoteArgs {
                root: text(&root),
                url: url.into(),
            },
        )
    };
    // Written so that no string of this file is a way up out of a folder.
    let up: String = ['.', '.'].iter().collect();
    let local = text(&run.scratch.root.join("remotes/lib.git"));
    let allowed = [
        "https://example.org/lib.git".to_string(),
        "ssh://git@example.org/lib.git".to_string(),
        "git@example.org:me/lib.git".to_string(),
        local.clone(),
        format!("file://{local}"),
    ];
    for address in &allowed {
        set(address).unwrap_or_else(|error| panic!("{address}: {error}"));
    }
    assert_eq!(argv_of(&run, "sync").len(), allowed.len());
    let before = argv(&run).len();
    let refused = [
        "relative/lib.git",
        "ext::sh -c touch% /tmp/x",
        "fd::17",
        "-oProxyCommand=x",
        "git@-host:lib.git",
        "ftp://example.org/lib.git",
        "http://example.org/lib.git",
        "https://example.org/a b.git",
        "https://example.org/a\nb.git",
        "https://-host/lib.git",
        "",
        // The address holds a password: the text and the log never do.
        "ftp://me:hunter2secret@example.org/lib.git",
        "ext::sh -c cat% secret:hunter2secret",
    ];
    let refused: Vec<String> = refused
        .iter()
        .map(|address| address.to_string())
        .chain([format!("{up}/lib.git")])
        .collect();
    for address in &refused {
        let error = set(address).unwrap_err();
        assert_eq!(
            kind_and_text(&error),
            (
                ErrorKind::Invalid,
                "Only https, ssh and local paths can be a library remote."
            ),
            "{address:?}"
        );
    }
    // None of them reached the worker.
    assert_eq!(argv(&run).len(), before);
    assert!(!run.log().contains("hunter2secret"), "{}", run.log());

    // The address is judged before the library is looked for: a library that is not there is
    // `NotFound` for an allowed address, and the address's own refusal for a refused one.
    let missing = text(&run.scratch.root.join("no-such-library"));
    let at_missing = |url: &str| {
        sync_set_remote(
            &run.core,
            SyncSetRemoteArgs {
                root: missing.clone(),
                url: url.into(),
            },
        )
    };
    assert_eq!(
        at_missing("https://example.org/lib.git").unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        kind_and_text(&at_missing("relative/lib.git").unwrap_err()),
        (
            ErrorKind::Invalid,
            "Only https, ssh and local paths can be a library remote."
        )
    );
}

// --- Sync now ----------------------------------------------------------------------------------

#[test]
fn sync_now_holds_the_library_while_the_worker_syncs_and_a_second_one_waits_and_then_runs() {
    let run = start();
    let root = lib(&run);
    let (enter, gate) = blocks(&run, "sync");
    let first = {
        let (core, root) = (run.core.clone(), text(&root));
        std::thread::spawn(move || sync_now(&core, SyncNowArgs { root }))
    };
    enter.wait(WAIT);
    assert_eq!(state(&run, &root), SyncState::Syncing);

    // The library is held: the second one is owed, and nothing asks the worker for it yet.
    assert_eq!(now(&run, &root).unwrap(), SyncNow::Deferred { running: 0 });
    assert_eq!(state(&run, &root), SyncState::Syncing);
    assert_eq!(argv_of(&run, "sync").len(), 1);

    stop_blocking(&enter);
    gate.signal(WAIT);
    let report = first.join().unwrap().unwrap();
    assert!(matches!(
        report,
        SyncNow::Report(SyncReport { ok: true, .. })
    ));
    settled(&run);
    // What waited ran: the same sync, once more.
    assert_eq!(argv_of(&run, "sync").len(), 2);
    assert_eq!(state(&run, &root), SyncState::Idle);
    // The states went held, and then free; none was left behind.
    let shown: Vec<SyncState> = run
        .events
        .all()
        .into_iter()
        .filter_map(|event| match event {
            CoreEvent::SyncState(row) if row.root == root => Some(row.state),
            _ => None,
        })
        .collect();
    assert_eq!(shown.first(), Some(&SyncState::Syncing));
    assert_eq!(shown.last(), Some(&SyncState::Idle));
}

/// How the stand-in's `sync` ends, what `sync_now` answers for it, and the state it leaves.
struct Ending {
    name: &'static str,
    out: &'static str,
    err: &'static str,
    code: i32,
    answer: fn(Result<SyncNow, ApiError>),
    left: SyncState,
}

const ENDINGS: [Ending; 5] = [
    Ending {
        name: "a push",
        out: r#"{"ok":true,"action":"pushed","commit":"abc1234"}"#,
        err: "",
        code: 0,
        answer: |answer| match answer {
            Ok(SyncNow::Report(report)) => assert_eq!(report.action, "pushed"),
            other => panic!("{other:?}"),
        },
        left: SyncState::Idle,
    },
    Ending {
        name: "a conflict",
        out: CONFLICT,
        err: "",
        code: 2,
        answer: |answer| match answer {
            Ok(SyncNow::Report(report)) => {
                assert!(!report.ok);
                assert_eq!(report.action, "conflict");
                assert_eq!(report.files, Some(vec!["Bio/a.md".to_string()]));
            }
            other => panic!("{other:?}"),
        },
        left: SyncState::Conflict,
    },
    Ending {
        name: "no network",
        out: "",
        err: OFFLINE,
        code: 1,
        answer: |answer| {
            let error = answer.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Io);
            assert_eq!(
                error.message,
                format!("worker failed to start (exit 1): {}", OFFLINE.trim())
            );
        },
        left: SyncState::Idle,
    },
    Ending {
        name: "a worker that does not answer in JSON",
        out: "not json at all",
        err: "",
        code: 0,
        answer: |answer| {
            let error = answer.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Io);
            assert!(
                error.message.starts_with("invalid worker json: "),
                "{error}"
            );
        },
        left: SyncState::Idle,
    },
    Ending {
        name: "a worker that dies",
        out: "",
        err: "Traceback (most recent call last):\nboom\n",
        code: 3,
        answer: |answer| {
            let error = answer.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Io);
            assert!(
                error
                    .message
                    .starts_with("worker failed to start (exit 3): "),
                "{error}"
            );
        },
        left: SyncState::Idle,
    },
];

#[test]
fn each_ending_of_the_worker_ends_the_sync_and_only_a_conflict_keeps_the_library_held() {
    for ending in ENDINGS {
        let run = start();
        let root = lib(&run);
        if !ending.out.is_empty() {
            say(&run, "sync", ending.out);
        }
        if ending.code != 0 || !ending.err.is_empty() {
            fail(&run, "sync", ending.err, ending.code);
        }
        let (enter, gate) = blocks(&run, "sync");
        let sync = {
            let (core, root) = (run.core.clone(), text(&root));
            std::thread::spawn(move || sync_now(&core, SyncNowArgs { root }))
        };
        enter.wait(WAIT);
        // A job that comes in while the library is held waits for the sync.
        let job = submit_update(&run.core, &root, "Bio", 1);
        assert_eq!(argv_of(&run, "update").len(), 0, "{}", ending.name);
        gate.signal(WAIT);
        (ending.answer)(sync.join().unwrap());
        assert_eq!(state(&run, &root), ending.left, "{}", ending.name);
        if ending.left == SyncState::Idle {
            // The library is let go, and what waited starts.
            run.events
                .wait_until("the job to end", |events| job_ended(events, &job));
            assert_eq!(argv_of(&run, "update").len(), 1, "{}", ending.name);
        } else {
            // Held for the conflict: the job still waits.
            settled(&run);
            assert_eq!(argv_of(&run, "update").len(), 0, "{}", ending.name);
            assert_eq!(
                kind_and_text(&now(&run, &root).unwrap_err()),
                (
                    ErrorKind::Busy,
                    "This library has a sync conflict. Continue or Abort the sync first, then Sync now."
                )
            );
        }
    }
}

#[test]
fn a_worker_that_cannot_start_ends_the_sync_and_the_library_is_not_left_held() {
    let run = start();
    let root = lib(&run);
    fs::remove_file(run.scratch.root.join("worker")).unwrap();
    let error = now(&run, &root).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(state(&run, &root), SyncState::Idle);
    // The library takes a job at once.
    let job = submit_update(&run.core, &root, "Bio", 1);
    assert_eq!(state(&run, &root), SyncState::Idle);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
}

#[test]
fn git_refusing_credentials_is_auth_and_the_other_texts_keep_their_kinds() {
    let table: [(&str, &str, ErrorKind); 6] = [
        (
            "remote: Invalid username or password.\nfatal: Authentication failed for 'https://example.org/lib.git/'\n",
            "worker failed to start (exit 1): remote: Invalid username or password.\nfatal: Authentication failed for 'https://example.org/lib.git/'",
            ErrorKind::Auth,
        ),
        (
            "fatal: could not read Username for 'https://example.org': terminal prompts disabled\n",
            "worker failed to start (exit 1): fatal: could not read Username for 'https://example.org': terminal prompts disabled",
            ErrorKind::Auth,
        ),
        (
            "git@example.org: Permission denied (publickey).\nfatal: Could not read from remote repository.\n",
            "worker failed to start (exit 1): git@example.org: Permission denied (publickey).\nfatal: Could not read from remote repository.",
            ErrorKind::Auth,
        ),
        (OFFLINE, "", ErrorKind::Io),
        (
            "error: failed to push some refs to '/srv/git/lib.git'\n",
            "",
            ErrorKind::Io,
        ),
        // A viewer's push: the worker's own text, which is a refusal of the argument.
        (VIEWER_WRITE_DENIED, VIEWER_WRITE_DENIED, ErrorKind::Invalid),
    ];
    for (err, message, kind) in table {
        let run = start();
        let root = lib(&run);
        fail(&run, "sync", err, 1);
        let error = now(&run, &root).unwrap_err();
        assert_eq!(error.kind, kind, "{err}");
        if !message.is_empty() {
            assert!(
                error.message == message || error.message.ends_with(message),
                "{err}: {error}"
            );
        }
        assert_eq!(state(&run, &root), SyncState::Idle, "{err}");
        // The same text from `sync_continue` has the same kind.
        recover(&run, "sync");
        say(&run, "sync", CONFLICT);
        fs::write(run.scratch.root.join("exit-sync"), "2").unwrap();
        now(&run, &root).unwrap();
        add_sync_branch(&run.scratch, &root);
        write_session(&root);
        fail(&run, "sync-continue", err, 1);
        let error = sync_continue(&run.core, SyncContinueArgs { root: text(&root) }).unwrap_err();
        assert_eq!(error.kind, kind, "continue: {err}");
        assert_eq!(state(&run, &root), SyncState::Conflict, "{err}");
    }
}

#[test]
fn a_viewers_sync_is_asked_of_the_worker_and_only_its_push_is_refused() {
    let run = start();
    let root = lib(&run);
    put(
        &root,
        ".arbor/library.json",
        &json!({"name": "S", "created_by": "o@x.org", "members": [
            {"email": "o@x.org", "role": "owner"}, {"email": "me@x.org", "role": "viewer"}]})
        .to_string(),
    );
    // Nothing to push, and a pull a viewer takes: the sync is not refused.
    assert!(matches!(now(&run, &root).unwrap(), SyncNow::Report(_)));
    assert_eq!(argv_of(&run, "sync").len(), 1);
    // The worker refuses the push; the sync's end is the refusal, as `Invalid`.
    fail(&run, "sync", VIEWER_WRITE_DENIED, 1);
    let error = now(&run, &root).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.message.ends_with(VIEWER_WRITE_DENIED), "{error}");
    assert_eq!(state(&run, &root), SyncState::Idle);
}

// --- what waits for a sync ---------------------------------------------------------------------

#[test]
fn a_sync_asked_beside_a_job_is_owed_and_runs_when_the_job_ends() {
    let run = start();
    let root = lib(&run);
    let enter = Fifo::new(&run.scratch.root, "job-enter");
    let gate = Fifo::new(&run.scratch.root, "job-gate");
    let job = submit_update(&run.core, &root, "Bio", 1);
    enter.wait(WAIT);

    assert_eq!(now(&run, &root).unwrap(), SyncNow::Deferred { running: 1 });
    assert_eq!(state(&run, &root), SyncState::Queued);
    assert_eq!(argv_of(&run, "sync").len(), 0);
    // A second ask is the same owed sync.
    assert_eq!(now(&run, &root).unwrap(), SyncNow::Deferred { running: 1 });

    gate.signal(WAIT);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
    settled(&run);
    let r = text(&root);
    assert_eq!(argv_of(&run, "sync"), [words(&["sync", "--root", &r])]);
    assert_eq!(state(&run, &root), SyncState::Idle);
}

#[test]
fn a_sync_asked_beside_a_lecture_command_is_owed_and_runs_when_it_ends() {
    let run = start();
    let root = lib(&run);
    let (enter, gate) = blocks(&run, "split-source");
    let split = {
        let (core, root) = (run.core.clone(), text(&root));
        std::thread::spawn(move || {
            split_source(
                &core,
                SplitSourceArgs {
                    root,
                    course: "Bio".into(),
                    path: "Bio/a.pdf".into(),
                },
            )
        })
    };
    enter.wait(WAIT);

    assert!(matches!(
        now(&run, &root).unwrap(),
        SyncNow::Deferred { .. }
    ));
    assert_eq!(argv_of(&run, "sync").len(), 0);

    gate.signal(WAIT);
    split.join().unwrap().unwrap();
    settled(&run);
    assert_eq!(argv_of(&run, "sync").len(), 1);
    assert_eq!(state(&run, &root), SyncState::Idle);
}

#[test]
fn an_import_does_not_wait_for_a_sync_and_a_sync_does_not_wait_for_an_import() {
    let run = start();
    let root = lib(&run);
    let (enter, gate) = blocks(&run, "sync");
    let sync = {
        let (core, root) = (run.core.clone(), text(&root));
        std::thread::spawn(move || sync_now(&core, SyncNowArgs { root }))
    };
    enter.wait(WAIT);
    let dir = run.scratch.dir.path().join("picked");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("new.pdf"), b"%PDF-new").unwrap();
    let imported = import_sources(
        &run.core,
        ImportSourcesArgs {
            root: text(&root),
            course: "Bio".into(),
            paths: vec![text(&dir.join("new.pdf"))],
            subfolder: None,
            choices: None,
        },
    )
    .unwrap();
    assert_eq!(imported, ["new.pdf"]);
    assert_eq!(state(&run, &root), SyncState::Syncing);
    gate.signal(WAIT);
    assert!(sync.join().unwrap().is_ok());
    assert_eq!(state(&run, &root), SyncState::Idle);
}

#[test]
fn a_quit_while_a_sync_runs_lets_it_end_and_starts_no_sync_after_it() {
    let run = start();
    let root = lib(&run);
    let (enter, gate) = blocks(&run, "sync");
    let first = {
        let (core, root) = (run.core.clone(), text(&root));
        std::thread::spawn(move || sync_now(&core, SyncNowArgs { root }))
    };
    enter.wait(WAIT);
    // Owed while the first runs.
    assert_eq!(now(&run, &root).unwrap(), SyncNow::Deferred { running: 0 });
    run.core.begin_quit();
    // From now on Sync now is refused, and the lookups answer.
    assert_eq!(
        kind_and_text(&now(&run, &root).unwrap_err()),
        (ErrorKind::Busy, "Arbor is quitting.")
    );
    assert!(sync_states(&run.core).is_ok());
    assert!(sync_show(&run.core, SyncShowArgs { root: text(&root) }).is_ok());
    stop_blocking(&enter);
    gate.signal(WAIT);
    assert!(first.join().unwrap().is_ok());
    settled(&run);
    assert_eq!(argv_of(&run, "sync").len(), 2, "the sync and the `--show`");
    assert_eq!(
        argv_of(&run, "sync")
            .iter()
            .filter(|call| !call.contains(&"--show".to_string()))
            .count(),
        1
    );
}

// --- a conflict --------------------------------------------------------------------------------

/// A library the first sync left held for a conflict.
fn held() -> (Running, PathBuf) {
    let run = start();
    let root = lib(&run);
    say(&run, "sync", CONFLICT);
    fs::write(run.scratch.root.join("exit-sync"), "2").unwrap();
    assert!(matches!(
        now(&run, &root).unwrap(),
        SyncNow::Report(SyncReport { ok: false, .. })
    ));
    assert_eq!(state(&run, &root), SyncState::Conflict);
    (run, root)
}

#[test]
fn continue_and_abort_are_refused_while_the_library_has_no_conflict_or_a_job_of_it_runs() {
    let run = start();
    let root = lib(&run);
    let r = text(&root);
    let no_conflict = (
        ErrorKind::Busy,
        "This library has no sync conflict to resolve.",
    );
    let cont = || sync_continue(&run.core, SyncContinueArgs { root: r.clone() });
    let abort = || sync_abort(&run.core, SyncAbortArgs { root: r.clone() });
    assert_eq!(kind_and_text(&cont().unwrap_err()), no_conflict);
    assert_eq!(kind_and_text(&abort().unwrap_err()), no_conflict);
    assert_eq!(argv(&run), Vec::<Vec<String>>::new());

    // A conflict that is found in the library's file while a job runs holds it, and the job's end
    // is waited for.
    let enter = Fifo::new(&run.scratch.root, "job-enter");
    let gate = Fifo::new(&run.scratch.root, "job-gate");
    let job = submit_update(&run.core, &root, "Bio", 1);
    enter.wait(WAIT);
    write_session(&root);
    let running = (
        ErrorKind::Busy,
        "1 job(s) are still running in this library. Resolve the conflict when they finish.",
    );
    assert_eq!(kind_and_text(&cont().unwrap_err()), running);
    assert_eq!(kind_and_text(&abort().unwrap_err()), running);
    assert_eq!(argv_of(&run, "sync-continue").len(), 0);
    assert_eq!(argv_of(&run, "sync-abort").len(), 0);
    gate.signal(WAIT);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
    // The job has ended: now the conflict can be given up, and the library is free.
    abort().unwrap();
    assert_eq!(state(&run, &root), SyncState::Idle);
}

#[test]
fn continue_releases_what_waited_and_a_new_conflict_or_a_failure_keeps_the_library_held() {
    let (run, root) = held();
    let r = text(&root);
    add_sync_branch(&run.scratch, &root);
    write_session(&root);
    let job = submit_update(&run.core, &root, "Bio", 1);
    assert_eq!(argv_of(&run, "update").len(), 0);
    let cont = || sync_continue(&run.core, SyncContinueArgs { root: r.clone() });

    // Another conflict: the library stays held.
    say(&run, "sync-continue", CONFLICT);
    fs::write(run.scratch.root.join("exit-sync-continue"), "2").unwrap();
    assert!(!cont().unwrap().ok);
    assert_eq!(state(&run, &root), SyncState::Conflict);
    // A failure: the same.
    recover(&run, "sync-continue");
    fail(&run, "sync-continue", "No resolution for Bio/a.md\n", 1);
    let error = cont().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(state(&run, &root), SyncState::Conflict);
    settled(&run);
    assert_eq!(argv_of(&run, "update").len(), 0);

    // A good end releases the library, and the job that waited starts.
    recover(&run, "sync-continue");
    assert!(cont().unwrap().ok);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
    assert_eq!(state(&run, &root), SyncState::Idle);
    assert_eq!(argv_of(&run, "update").len(), 1);
}

/// A sync goes on only with a conflict file that is what a sync writes: any other is refused before
/// the worker is asked, and an abort still drops it.
#[test]
fn continue_refuses_a_conflict_file_that_no_sync_wrote_and_abort_drops_it() {
    let with = |key: &str, value: serde_json::Value| {
        let mut doc = session();
        doc[key] = value;
        doc.to_string()
    };
    let named = |upstream: &str, branch: &str| {
        let mut doc = session();
        doc["upstream"] = json!(upstream);
        doc["branch"] = json!(branch);
        doc.to_string()
    };
    let without = |key: &str| {
        let mut doc = session();
        doc.as_object_mut().unwrap().remove(key);
        doc.to_string()
    };
    let one_file =
        |path: serde_json::Value| with("files", json!([{ "path": path, "binary": true }]));
    let up = format!("{}/Bio/a.md", ".".repeat(2));
    let refused = [
        ("no JSON", "{".to_string()),
        ("no object", "[]".to_string()),
        ("an empty object", "{}".to_string()),
        ("no strategy", without("strategy")),
        ("another strategy", with("strategy", json!("squash"))),
        ("no upstream", without("upstream")),
        (
            "an upstream that is no text",
            with("upstream", json!(["arbor/main"])),
        ),
        ("no branch", without("branch")),
        ("a branch that is another", with("branch", json!("other"))),
        (
            "a branch that is not checked out",
            named("arbor/side", "side"),
        ),
        ("another remote", named("origin/main", "main")),
        ("no remote", named("main", "main")),
        ("no name after the remote", named("arbor/", "")),
        ("a dash first", named("-arbor/main", "main")),
        ("a branch with a dash first", named("arbor/-main", "-main")),
        ("a name git does not allow", named("arbor/main~0", "main~0")),
        ("a space", named("arbor/main ", "main ")),
        ("a line end", named("arbor/main\n", "main\n")),
        ("no files", without("files")),
        ("files that are no list", with("files", json!({}))),
        ("a file with no path", with("files", json!([{}]))),
        ("a file with a number as its path", one_file(json!(1))),
        ("a file with an empty path", one_file(json!(""))),
        ("a file of git's own folder", one_file(json!(".git/config"))),
        (
            "a file of git's folder in capitals",
            one_file(json!(".GIT/config")),
        ),
        (
            "a binary file outside",
            with("files", json!([{"path": up, "binary": true}])),
        ),
    ];
    let (run, root) = held();
    let r = text(&root);
    let cont = || sync_continue(&run.core, SyncContinueArgs { root: r.clone() });
    // What a sync writes, in a library that has no remote, and then not that branch of it.
    write_session(&root);
    assert_eq!(cont().unwrap_err().kind, ErrorKind::Invalid);
    add_sync_branch(&run.scratch, &root);
    let refs = root.join(".git/refs/remotes/arbor");
    fs::rename(refs.join("main"), refs.join("side")).unwrap();
    assert_eq!(cont().unwrap_err().kind, ErrorKind::Invalid);
    fs::copy(refs.join("side"), refs.join("main")).unwrap();
    for (what, body) in &refused {
        put(&root, SESSION, body);
        let error = cont().expect_err(what);
        assert_eq!(
            kind_and_text(&error),
            (
                ErrorKind::Invalid,
                "The saved sync conflict can't be used. Abort it, then sync again."
            ),
            "{what}"
        );
        assert_eq!(state(&run, &root), SyncState::Conflict, "{what}");
        assert_eq!(fs::read_to_string(root.join(SESSION)).unwrap(), *body);
    }
    assert_eq!(argv_of(&run, "sync-continue").len(), 0);
    let aborted = sync_abort(&run.core, SyncAbortArgs { root: r.clone() }).unwrap();
    assert!(aborted.had_conflict);
    assert!(!root.join(SESSION).exists());
    assert_eq!(state(&run, &root), SyncState::Idle);

    // Both ways a sync brings changes in are gone on with.
    for strategy in ["merge", "rebase"] {
        put(&root, SESSION, &with("strategy", json!(strategy)));
        assert!(cont().expect(strategy).ok);
    }
    assert_eq!(argv_of(&run, "sync-continue").len(), 2);
}

/// `doc` with a value nested `depth` deep (Python reads 50,000 levels) as one more key of it, and
/// one more of the entry of its first file, where one is a list.
fn with_a_deep_value(mut doc: serde_json::Value, depth: usize) -> String {
    const MARK: &str = "@deep";
    doc["extra"] = json!(MARK);
    if let Some(entry) = doc["files"].get_mut(0).filter(|entry| entry.is_object()) {
        entry["deep"] = json!(MARK);
    }
    let deep = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
    doc.to_string().replace(&format!("\"{MARK}\""), &deep)
}

/// A session that is deep where nothing is looked at is read as any other: one that is what a sync
/// writes is gone on with, and one with a field that is wrong is refused whatever the depth. (A
/// session that is too deep to be read at all was refused before, and is gone on with now.)
#[test]
fn a_conflict_file_with_a_deep_value_is_judged_by_the_fields_a_sync_looks_at() {
    for depth in [1, 126, 127, 128, 300, 50_000] {
        let (run, root) = held();
        add_sync_branch(&run.scratch, &root);
        let r = text(&root);
        let cont = || sync_continue(&run.core, SyncContinueArgs { root: r.clone() });
        let wrong = |key: &str, value: serde_json::Value| {
            let mut doc = session();
            doc[key] = value;
            with_a_deep_value(doc, depth)
        };
        let without = |key: &str| {
            let mut doc = session();
            doc.as_object_mut().unwrap().remove(key);
            with_a_deep_value(doc, depth)
        };
        let refused = [
            ("another strategy", wrong("strategy", json!("squash"))),
            ("no branch", without("branch")),
            ("a branch that is another", wrong("branch", json!("other"))),
            ("an upstream that is no text", wrong("upstream", json!([1]))),
            ("files that are no list", wrong("files", json!({}))),
            (
                "a file of git's own folder",
                wrong("files", json!([{"path": ".git/config"}])),
            ),
        ];
        for (what, body) in &refused {
            put(&root, SESSION, body);
            let error = cont().expect_err(what);
            assert_eq!(
                kind_and_text(&error),
                (
                    ErrorKind::Invalid,
                    "The saved sync conflict can't be used. Abort it, then sync again."
                ),
                "{what} at depth {depth}"
            );
            assert_eq!(fs::read_to_string(root.join(SESSION)).unwrap(), *body);
        }
        assert_eq!(argv_of(&run, "sync-continue").len(), 0, "depth {depth}");

        put(&root, SESSION, &with_a_deep_value(session(), depth));
        assert!(
            cont().expect("a good session that is deep").ok,
            "depth {depth}"
        );
        assert_eq!(argv_of(&run, "sync-continue").len(), 1, "depth {depth}");
    }
}

/// The conflict file is looked at once nobody else holds the library's lock: a sync at work can
/// still change it.
#[test]
fn continue_looks_at_the_conflict_file_when_the_library_lock_is_free() {
    let setup = Setup::new().with_worker(WORKER).with_timings(Timings {
        import_repo_lock: Duration::from_secs(300),
        ..Timings::fast()
    });
    let run = setup.start();
    let root = lib(&run);
    add_sync_branch(&run.scratch, &root);
    write_session(&root);
    let held = hold_repo_lock_within(&root, WAIT).unwrap().unwrap();
    let (core, r) = (run.core.clone(), text(&root));
    let call = std::thread::spawn(move || sync_continue(&core, SyncContinueArgs { root: r }));
    // It waits for the lock, so what is written meanwhile is what it reads.
    std::thread::sleep(NOTHING);
    assert!(!call.is_finished());
    put(&root, SESSION, "{}");
    drop(held);
    let error = call.join().unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
    assert_eq!(argv_of(&run, "sync-continue").len(), 0);
}

/// A lock that stays held is Busy, and the worker is not asked.
#[test]
fn continue_is_busy_while_the_library_lock_stays_held() {
    let (run, root) = held();
    add_sync_branch(&run.scratch, &root);
    write_session(&root);
    let lock = hold_repo_lock_within(&root, WAIT).unwrap().unwrap();
    let cont = || sync_continue(&run.core, SyncContinueArgs { root: text(&root) });
    let error = cont().unwrap_err();
    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Busy,
            "The library is busy. Try again in a moment."
        )
    );
    assert_eq!(argv_of(&run, "sync-continue").len(), 0);
    drop(lock);
    assert!(cont().unwrap().ok);
}

#[test]
fn abort_releases_what_waited_and_an_abort_that_fails_keeps_the_library_held() {
    let (run, root) = held();
    let r = text(&root);
    let job = submit_update(&run.core, &root, "Bio", 1);
    fail(&run, "sync-abort", "fatal: could not remove the lock\n", 1);
    let error = sync_abort(&run.core, SyncAbortArgs { root: r.clone() }).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(state(&run, &root), SyncState::Conflict);
    assert_eq!(argv_of(&run, "update").len(), 0);

    recover(&run, "sync-abort");
    assert!(
        sync_abort(&run.core, SyncAbortArgs { root: r })
            .unwrap()
            .had_conflict
    );
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
    assert_eq!(state(&run, &root), SyncState::Idle);
}

#[test]
fn sync_resolve_checks_the_side_the_content_and_the_path_before_the_worker_is_asked() {
    let run = start();
    let root = lib(&run);
    write_session(&root);
    let cases: [(&str, &str, Option<&str>, &str); 7] = [
        ("Bio/a.md", "ours", None, "Invalid side: ours"),
        ("Bio/a.md", "", None, "Invalid side: "),
        ("Bio/a.md", "MINE", None, "Invalid side: MINE"),
        (
            "Bio/a.md",
            "edit",
            None,
            "--content is required for side edit",
        ),
        (
            "Bio/a.md",
            "edit",
            Some("a\0b"),
            "A conflict path or text can't hold a NUL byte.",
        ),
        (
            "Bio/a\0.md",
            "mine",
            None,
            "A conflict path or text can't hold a NUL byte.",
        ),
        (
            "Bio/other.md",
            "mine",
            None,
            "Unknown conflict path: Bio/other.md",
        ),
    ];
    for (path, side, content, said) in cases {
        let error = resolve(&run, &root, path, side, content).unwrap_err();
        assert_eq!(
            kind_and_text(&error),
            (ErrorKind::Invalid, said),
            "{path:?} {side:?}"
        );
    }
    let up: String = ['.', '.'].iter().collect();
    let paths = [
        format!("{up}/x.md"),
        text(&run.scratch.root.join("hosts")),
        format!("Bio/{up}/Bio/a.md"),
        String::new(),
        "bio/a.md".to_string(),
    ];
    for path in &paths {
        let error = resolve(&run, &root, path, "mine", None).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{path:?}");
    }
    assert_eq!(argv(&run), Vec::<Vec<String>>::new());

    // With no conflict open there is nothing to check the path against: the worker says so.
    fs::remove_file(root.join(SESSION)).unwrap();
    fail(
        &run,
        "sync-resolve",
        "No sync conflict session is open.\n",
        1,
    );
    let error = resolve(&run, &root, "Bio/a.md", "mine", None).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.ends_with("No sync conflict session is open."),
        "{error}"
    );
    assert_eq!(argv_of(&run, "sync-resolve").len(), 1);
}

#[test]
fn sync_resolve_sends_the_text_as_one_argument_exactly_as_it_was_given() {
    let run = start();
    let root = lib(&run);
    write_session(&root);
    let texts = [
        "line one\n- line two ü \"quoted\" 'single' $USER `x`\n\ttabbed\r\n",
        "-oProxyCommand=x",
        "--side mine",
        "",
        &"x".repeat(100_000),
    ];
    for content in texts {
        resolve(&run, &root, "Bio/a.md", "edit", Some(content)).unwrap();
    }
    let sent: Vec<String> = argv_of(&run, "sync-resolve")
        .into_iter()
        .map(|call| {
            assert_eq!(call.len(), 7, "{:?}", &call[..call.len().min(6)]);
            call[6].clone()
        })
        .collect();
    let expected: Vec<String> = texts
        .iter()
        .map(|text| format!("--content={text}"))
        .collect();
    assert_eq!(sent, expected);
    // Text sent with a side that does not use it goes as v0.6.3 sent it, too.
    resolve(&run, &root, "Bio/a.md", "theirs", Some("unused")).unwrap();
    let call = argv_of(&run, "sync-resolve").pop().unwrap();
    assert_eq!(call[call.len() - 1], "--content=unused");
}

// --- the conflict's file and the states --------------------------------------------------------

#[test]
fn read_sync_conflict_is_typed_keeps_what_it_does_not_know_and_says_what_is_wrong() {
    let run = start();
    let root = lib(&run);
    let read = || read_sync_conflict(&run.core, ReadSyncConflictArgs { root: text(&root) });
    let error = read().unwrap_err();
    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::NotFound,
            "File not found: .arbor/sync-conflict.json"
        )
    );
    put(
        &root,
        SESSION,
        &json!({
            "strategy": "rebase",
            "upstream": "arbor/main",
            "branch": "main",
            "later": {"a": [1, 2]},
            "files": [
                {"path": "Bio/a.md", "binary": false, "mine": "m", "theirs": null,
                 "choice": "edit", "edit_content": "mine and theirs", "note": 7},
                {"path": "Bio/pic.png", "binary": true},
            ],
        })
        .to_string(),
    );
    let session = read().unwrap();
    assert_eq!(session.strategy, "rebase");
    assert_eq!(session.upstream, "arbor/main");
    assert_eq!(session.branch, "main");
    assert_eq!(session.extra["later"], json!({"a": [1, 2]}));
    assert_eq!(session.files.len(), 2);
    let text_file = &session.files[0];
    assert_eq!(text_file.path, "Bio/a.md");
    assert!(!text_file.binary);
    assert_eq!(text_file.mine.as_deref(), Some("m"));
    assert_eq!(text_file.theirs, None);
    assert_eq!(text_file.choice.as_deref(), Some("edit"));
    assert_eq!(text_file.edit_content.as_deref(), Some("mine and theirs"));
    assert_eq!(text_file.extra["note"], json!(7));
    let binary = &session.files[1];
    assert!(binary.binary);
    assert_eq!(
        (binary.mine.as_deref(), binary.theirs.as_deref()),
        (None, None)
    );
    assert_eq!(binary.choice, None);
    // What was read is written back as it was.
    let again: SyncConflict =
        serde_json::from_str(&serde_json::to_string(&session).unwrap()).unwrap();
    assert_eq!(again, session);

    // A file that is not a session is corrupt, with the parser's own words.
    for bad in ["not json", "[]", r#"{"strategy":1}"#] {
        fs::write(root.join(SESSION), bad).unwrap();
        assert_eq!(read().unwrap_err().kind, ErrorKind::Io, "{bad}");
    }
}

#[test]
fn sync_states_lists_every_configured_library_and_what_the_hub_shows_for_each() {
    let mut setup = Setup::new();
    let (a, b) = (
        library_in(&setup.scratch, "a"),
        library_in(&setup.scratch, "b"),
    );
    let mut settings = Settings::default();
    list(&mut settings, &a, true);
    list(&mut settings, &b, false);
    // The settings write a folder as the user typed it; the hub knows it by its plain path.
    for entry in &mut settings.knowledge_roots {
        entry.path.push('/');
    }
    setup.settings = Some(settings);
    let run = setup.with_worker(WORKER).start();
    make_repository(&a, Some("me@x.org"));
    make_repository(&b, Some("me@x.org"));
    let rows = |run: &Running| -> Vec<(PathBuf, SyncState, usize)> {
        sync_states(&run.core)
            .unwrap()
            .into_iter()
            .map(|row| (row.root, row.state, row.running))
            .collect()
    };
    assert_eq!(
        rows(&run),
        [
            (a.clone(), SyncState::Idle, 0),
            (b.clone(), SyncState::Idle, 0)
        ]
    );
    // A conflict the hub has not been told of is found from its file; a sync that runs shows.
    write_session(&b);
    assert_eq!(rows(&run)[1], (b.clone(), SyncState::Conflict, 0));
    let (enter, gate) = blocks(&run, "sync");
    let sync = {
        let (core, root) = (run.core.clone(), text(&a));
        std::thread::spawn(move || sync_now(&core, SyncNowArgs { root }))
    };
    enter.wait(WAIT);
    assert_eq!(
        rows(&run),
        [
            (a.clone(), SyncState::Syncing, 0),
            (b.clone(), SyncState::Conflict, 0)
        ]
    );
    gate.signal(WAIT);
    sync.join().unwrap().unwrap();
    // A library the settings do not list but the hub works in is shown too, while it works.
    let other = library_in(&run.scratch, "other");
    make_repository(&other, Some("me@x.org"));
    let enter = Fifo::new(&run.scratch.root, "job-enter");
    let gate = Fifo::new(&run.scratch.root, "job-gate");
    let job = submit_update(&run.core, &other, "Bio", 1);
    enter.wait(WAIT);
    assert_eq!(rows(&run)[2], (other.clone(), SyncState::Idle, 1));
    gate.signal(WAIT);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
    assert_eq!(rows(&run).len(), 2);
    let _: Arc<Core> = run.core.clone();
}

// --- a remote that is refused ------------------------------------------------------------------

#[test]
fn a_remote_that_is_not_an_allowed_address_stops_sync_now_before_the_worker_and_never_holds_the_library(
) {
    let run = start();
    let root = lib(&run);
    // A repository git really reads, with a relative path for its sync remote.
    let config = |url: &str| {
        fs::write(
            root.join(".git/config"),
            format!(
                "[core]\n\trepositoryformatversion = 0\n[user]\n\temail = me@x.org\n[remote \"arbor\"]\n\turl = {url}\n"
            ),
        )
        .unwrap();
    };
    config("remotes/library.git");
    let error = now(&run, &root).unwrap_err();
    assert_eq!(
        kind_and_text(&error),
        (
            ErrorKind::Invalid,
            "This library's remote isn't allowed: remotes/library.git"
        )
    );
    assert_eq!(argv_of(&run, "sync").len(), 0);
    // The refusal released the library, and a job starts at once.
    assert_eq!(state(&run, &root), SyncState::Idle);
    let job = submit_update(&run.core, &root, "Bio", 1);
    run.events
        .wait_until("the job to end", |events| job_ended(events, &job));
    // Once git holds an allowed address, the next sync asks the worker.
    config("https://example.org/lib.git");
    assert!(matches!(now(&run, &root).unwrap(), SyncNow::Report(_)));
    assert_eq!(argv_of(&run, "sync").len(), 1);
}
