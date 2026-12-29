//! `start_update` and `start_study_job` through a started Core. The worker is a stand-in that writes
//! down each call's arguments, the plan an Update reads and the chat text a study job reads, and
//! holds the first job of each kind until the test lets it go; the provider's sign-in check is the
//! stand-in's `check-auth`.
//!
//! The libraries are git repositories whose own config names the user, so that a library's user
//! and role are the ones the test says.

mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use arbor_core::api::jobs::*;
use arbor_core::events::{CoreEvent, JobStatus, WorkerEvent};
use arbor_core::job_scheduler::Selection;
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{ApiError, ErrorKind, ProviderOverride, Settings};
use common::library_in;
use common::standin::Fifo;
use core_support::{job_ended, make_repository, Running, Setup, WAIT};
use rusqlite::Connection;
use serde_json::{json, Map};

const ME: &str = "me@x.org";

/// A worker that writes each call's arguments to `argv` (one line, a unit separator between them).
/// `check-auth` answers the file `auth-answer` (signed in when there is none), says no for a
/// provider whose `out-<provider>` is there, and fails when `auth-fails` is there; when
/// `hold-check` is there it first tells `gstarted` and waits for `ggo`. An Update's worker writes the plan it was given to `ran`, then tells
/// `started` and waits for `go` when it is the first, tells `second` when it is not, and ends
/// cancelled when its cancel file is there by then. A study job's worker keeps the chat text it
/// was given in `from-text-body`, and when `hold-generate` is there tells `gstarted` and waits for
/// `ggo`.
const WORKER: &str = r#"
line=$(printf '%s\037' "$@"); echo "$line" >> "$here/argv"
case "$1" in
  check-auth)
    if [ -e "$here/hold-check" ]; then printf x > 'PIPES/gstarted'; read -r _ < 'PIPES/ggo'; fi
    if [ -e "$here/out-$3" ]; then echo '{"authenticated":false,"reason":"out"}'; exit 0; fi
    if [ -e "$here/auth-fails" ]; then echo "no answer" >&2; exit 3; fi
    if [ -e "$here/auth-answer" ]; then cat "$here/auth-answer"; else echo '{"authenticated":true,"reason":"","docs_url":""}'; fi
    exit 0 ;;
  update)
    cancel=""; plan=""; prev=""
    for a in "$@"; do
      if [ "$prev" = "--cancel-file" ]; then cancel="$a"; fi
      if [ "$prev" = "--plan" ]; then plan="$a"; fi
      prev="$a"
    done
    cat "$plan" >> "$here/ran"; echo >> "$here/ran"
    echo '{"type":"run_started"}'
    if mkdir "$here/first" 2>/dev/null; then
      printf x > 'PIPES/started'; read -r _ < 'PIPES/go'
    else
      printf x > 'PIPES/second'  # one byte: a test that waits for several jobs counts them
    fi
    if [ -n "$cancel" ] && [ -e "$cancel" ]; then echo '{"type":"cancelled"}'; else echo '{"type":"run_done"}'; fi
    exit 0 ;;
  generate)
    text=""; prev=""
    for a in "$@"; do if [ "$prev" = "--from-text-file" ]; then text="$a"; fi; prev="$a"; done
    if [ -n "$text" ] && [ -e "$text" ]; then cat "$text" > "$here/from-text-body"; fi
    if [ -e "$here/hold-generate" ]; then printf x > 'PIPES/gstarted'; read -r _ < 'PIPES/ggo'; fi
    echo '{"type":"run_done"}'
    exit 0 ;;
esac
if [ -e "$here/answer-$1" ]; then cat "$here/answer-$1"; exit 0; fi
case "$1" in
  plan-update) echo '{"synthesis_pending":[],"pending":[]}' ;;
esac
"#;

struct Rig {
    run: Running,
    go: Fifo,
    started: Fifo,
    second: Fifo,
    gstarted: Fifo,
    ggo: Fifo,
}

fn start() -> Rig {
    start_with(|_| {})
}

/// A Core whose sign-in refresh looks once, at start, and then every hour; the look has been made
/// when this returns.
fn start_with(prepare: impl FnOnce(&mut Setup)) -> Rig {
    let mut setup = Setup::new();
    let pipes = setup.scratch.dir.path().join("pipes");
    let (go, started) = (Fifo::new(&pipes, "go"), Fifo::new(&pipes, "started"));
    let second = Fifo::new(&pipes, "second");
    let (gstarted, ggo) = (Fifo::new(&pipes, "gstarted"), Fifo::new(&pipes, "ggo"));
    setup.worker = WORKER.replace("PIPES", &pipes.to_string_lossy());
    setup.auth_refresh = Some(Duration::from_secs(3600));
    prepare(&mut setup);
    let run = setup.start();
    run.events.wait_until("the first sign-in look", |events| {
        events
            .iter()
            .any(|event| matches!(event, CoreEvent::AuthChanged { .. }))
    });
    Rig {
        run,
        go,
        started,
        second,
        gstarted,
        ggo,
    }
}

fn put(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

/// A library with the user as `role` in it (`None`: no library file; `stranger`: not a member;
/// `broken`: a file the worker refuses), and two classes with a digest each.
fn library(run: &Running, role: Option<&str>) -> PathBuf {
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, Some(ME));
    put(&root, "Bio/digests/a.md", "# A\n");
    put(&root, "Bio/digests/b.md", "# B\n");
    put(&root, "Chem/digests/a.md", "# C\n");
    match role {
        None => {}
        Some("broken") => put(&root, ".arbor/library.json", "{"),
        Some(role) => {
            let members = if role == "stranger" {
                json!([{"email": "o@x.org", "role": "owner"}])
            } else {
                json!([{"email": "o@x.org", "role": "owner"}, {"email": ME, "role": role}])
            };
            put(
                &root,
                ".arbor/library.json",
                &json!({"name": "S", "created_by": "o@x.org", "members": members}).to_string(),
            );
        }
    }
    root
}

fn argv(run: &Running) -> Vec<Vec<String>> {
    fs::read_to_string(run.scratch.root.join("argv"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            line.split('\u{1f}')
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect()
        })
        .collect()
}

fn calls_to(run: &Running, command: &str) -> Vec<Vec<String>> {
    argv(run)
        .into_iter()
        .filter(|call| call.first().map(String::as_str) == Some(command))
        .collect()
}

fn argument(call: &[String], flag: &str) -> Option<String> {
    let at = call.iter().position(|part| part == flag)?;
    call.get(at + 1).cloned()
}

fn pick(path: &str) -> Selection {
    Selection {
        path: path.into(),
        ranges: None,
    }
}

fn update_args(root: &Path, files: &[&str]) -> StartUpdateArgs {
    StartUpdateArgs {
        root: text(root),
        model: "m1".into(),
        selections: files.iter().map(|path| pick(path)).collect(),
        trigger: None,
        provider: None,
    }
}

fn study_args(root: &Path, skill: &str) -> StartStudyJobArgs {
    StartStudyJobArgs {
        root: text(root),
        course: "Bio".into(),
        skill: skill.into(),
        force: None,
        model: Some("m1".into()),
        provider: None,
        digests: None,
        from_text: None,
        thorough: None,
    }
}

fn override_of(root: &Path, provider: &str) -> ProviderOverride {
    ProviderOverride {
        path: text(root),
        provider_id: provider.into(),
        model_id: Some("om".into()),
        extra: Map::new(),
    }
}

/// What the library's database holds of its jobs: id, status, trigger, model, plan, oldest first.
type Stored = (String, String, String, String, String);

fn stored(root: &Path) -> Vec<Stored> {
    let path = root.join(".arbor/arbor.db");
    if !path.is_file() {
        return Vec::new();
    }
    let conn = Connection::open(path).unwrap();
    let Ok(mut query) = conn.prepare(
        "SELECT id, status, trigger_kind, model_id, plan_json FROM jobs ORDER BY started_at, rowid",
    ) else {
        return Vec::new();
    };
    query
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn finished(run: &Running, id: &str) -> JobStatus {
    run.events
        .wait_until("the job's end", |events| job_ended(events, id));
    run.events
        .all()
        .into_iter()
        .find_map(|event| match event {
            CoreEvent::JobFinished { job, status, .. } if job.as_str() == id => Some(status),
            _ => None,
        })
        .unwrap()
}

/// The chat text files and plan files the runner keeps for jobs.
fn job_files(run: &Running) -> Vec<String> {
    fs::read_dir(run.core.runner().files())
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| !name.starts_with('.'))
                .collect()
        })
        .unwrap_or_default()
}

fn chat_files(run: &Running) -> Vec<String> {
    job_files(run)
        .into_iter()
        .filter(|name| name.starts_with("arbor-from-text-"))
        .collect()
}

/// What a start that fails before the job is queued leaves: no row, no file, no worker call that
/// starts a job.
fn nothing_made(rig: &Rig, root: &Path) {
    assert_eq!(stored(root), Vec::new(), "a row was made");
    assert!(
        chat_files(&rig.run).is_empty(),
        "{:?}",
        chat_files(&rig.run)
    );
    assert!(calls_to(&rig.run, "update").is_empty());
    assert!(calls_to(&rig.run, "generate").is_empty());
}

fn error_of<T: std::fmt::Debug>(result: Result<T, ApiError>) -> (ErrorKind, String) {
    let error = result.unwrap_err();
    (error.kind, error.message)
}

/// The lines a job printed, as text.
fn lines_of(run: &Running, root: &Path, id: &str) -> Vec<String> {
    get_job_events(
        &run.core,
        GetJobEventsArgs {
            root: text(root),
            job_id: id.into(),
        },
    )
    .unwrap()
    .into_iter()
    .map(|row| row.line)
    .collect()
}

/// The text lines the library's own log was sent, which belong to no job.
fn library_lines(run: &Running) -> Vec<String> {
    run.events
        .all()
        .into_iter()
        .filter_map(|event| match event {
            CoreEvent::Progress {
                job: None,
                line: WorkerEvent::Other(serde_json::Value::String(line)),
                ..
            } => Some(line),
            _ => None,
        })
        .collect()
}

// --- start_update: the jobs --------------------------------------------------------------------

#[test]
fn an_update_makes_one_job_for_each_class_in_the_order_they_appear_with_v063s_rows_and_runs_them_at_once(
) {
    let rig = start();
    let root = library(&rig.run, None);
    let ids = start_update(
        &rig.run.core,
        update_args(&root, &["Bio/a.pdf", "Chem/x.pdf", "Bio/b.pdf"]),
    )
    .unwrap();
    assert_eq!(ids.len(), 2);
    // The first class runs and holds; the second runs beside it.
    rig.started.wait(WAIT);
    rig.second.wait(WAIT);
    rig.go.signal(WAIT);
    for id in &ids {
        assert_eq!(finished(&rig.run, id), JobStatus::Succeeded);
    }
    let rows = stored(&root);
    assert_eq!(
        rows.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(),
        ids.iter().map(String::as_str).collect::<Vec<_>>(),
        "the ids are the rows', in the order the classes first appear"
    );
    let plan = |files: &[&str], class: &str| {
        let files: Vec<_> = files
            .iter()
            .map(|path| json!({"path": path, "ranges": null}))
            .collect();
        json!({"courses": [class], "selections": files}).to_string()
    };
    assert_eq!(
        rows[0].4,
        plan(&["Bio/a.pdf", "Bio/b.pdf"], "Bio"),
        "{rows:?}"
    );
    assert_eq!(rows[1].4, plan(&["Chem/x.pdf"], "Chem"), "{rows:?}");
    for row in &rows {
        assert_eq!((row.2.as_str(), row.3.as_str()), ("manual", "m1"));
        assert_eq!(row.1, "succeeded");
    }
    let runs = calls_to(&rig.run, "update");
    assert_eq!(runs.len(), 2);
    for call in &runs {
        assert_eq!(argument(call, "--root"), Some(text(&root)));
        assert_eq!(argument(call, "--model"), Some("m1".into()));
        assert_eq!(argument(call, "--provider"), Some("codex".into()));
    }
}

#[test]
fn an_update_with_no_files_makes_a_job_for_each_class_a_cancel_left_unbuilt_and_none_when_there_is_none(
) {
    let rig = start();
    let root = library(&rig.run, None);
    assert_eq!(
        start_update(&rig.run.core, update_args(&root, &[])).unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(stored(&root), Vec::new());
    fs::write(
        rig.run.scratch.root.join("answer-plan-update"),
        r#"{"synthesis_pending":["Chem","Bio"],"pending":[]}"#,
    )
    .unwrap();
    let ids = start_update(&rig.run.core, update_args(&root, &[])).unwrap();
    assert_eq!(ids.len(), 2);
    rig.started.wait(WAIT);
    rig.second.wait(WAIT);
    rig.go.signal(WAIT);
    for id in &ids {
        finished(&rig.run, id);
    }
    let rows = stored(&root);
    assert_eq!(
        rows.iter().map(|row| row.4.as_str()).collect::<Vec<_>>(),
        [
            r#"{"courses":["Chem"],"selections":[]}"#,
            r#"{"courses":["Bio"],"selections":[]}"#
        ],
        "in the order the plan names them"
    );
}

#[test]
fn a_watch_trigger_for_a_class_with_a_waiting_watch_job_adds_its_files_to_it_and_starts_none() {
    let rig = start();
    let root = library(&rig.run, None);
    let core = &rig.run.core;
    // A job holds Bio, so a watch job for it waits.
    let first = start_update(core, update_args(&root, &["Bio/a.pdf"])).unwrap();
    rig.started.wait(WAIT);
    let watch = |file: &str| StartUpdateArgs {
        trigger: Some("watch".into()),
        ..update_args(&root, &[file])
    };
    let waiting = start_update(core, watch("Bio/b.pdf")).unwrap();
    assert_eq!(waiting.len(), 1);
    let again = start_update(core, watch("Bio/c.pdf")).unwrap();
    assert_eq!(
        again,
        Vec::<String>::new(),
        "its files joined the waiting job"
    );
    assert_eq!(
        library_lines(&rig.run),
        ["Folder watch: Bio already queued; new files will be included."]
    );
    assert_eq!(stored(&root).len(), 2);
    // A manual job for the class is a job of its own.
    let manual = start_update(core, update_args(&root, &["Bio/d.pdf"])).unwrap();
    assert_eq!(manual.len(), 1);
    assert_eq!(stored(&root).len(), 3);
    rig.go.signal(WAIT);
    // The watch job and the manual job say they ran, one after the other.
    rig.second.wait_for(2, WAIT);
    for id in first.iter().chain(&waiting).chain(&manual) {
        finished(&rig.run, id);
    }
    let rows = stored(&root);
    assert_eq!(rows[1].2, "watch");
    // The watch job plans its files when it starts: its plan names the class and no file.
    let ran = fs::read_to_string(rig.run.scratch.root.join("ran")).unwrap();
    assert!(
        ran.lines()
            .any(|line| line == r#"{"courses":["Bio"],"selections":[]}"#),
        "{ran}"
    );
}

#[test]
fn a_trigger_that_is_not_watch_or_study_is_a_manual_update_and_a_provider_that_is_unknown_is_refused(
) {
    let rig = start();
    let root = library(&rig.run, None);
    let core = &rig.run.core;
    let mut kinds = Vec::new();
    for (class, trigger) in [
        ("Bio", None),
        ("Chem", Some("remote")),
        ("Bio", Some("Watch")),
        ("Chem", Some("study")),
    ] {
        let mut args = update_args(&root, &[&format!("{class}/a.pdf")]);
        args.trigger = trigger.map(str::to_string);
        let ids = start_update(core, args).unwrap();
        kinds.push(ids);
    }
    rig.started.wait(WAIT);
    rig.go.signal(WAIT);
    // The other three say they ran, each when the job of its class before it has ended.
    rig.second.wait_for(3, WAIT);
    for id in kinds.iter().flatten() {
        finished(&rig.run, id);
    }
    let triggers: Vec<_> = stored(&root).into_iter().map(|row| row.2).collect();
    assert_eq!(triggers, ["manual", "manual", "manual", "study"]);

    let rows = stored(&root).len();
    let mut args = update_args(&root, &["Bio/a.pdf"]);
    args.provider = Some("openai".into());
    assert_eq!(
        error_of(start_update(core, args)),
        (ErrorKind::Invalid, "Unknown provider: openai".into())
    );
    assert_eq!(stored(&root).len(), rows);
}

// --- start_update: what is refused before anything is made --------------------------------------

#[test]
fn a_selection_that_names_no_class_or_leaves_the_library_is_refused_before_anything_is_made() {
    let rig = start();
    let root = library(&rig.run, None);
    let outside = rig.run.scratch.dir.path().join("outside");
    put(&outside, "a.pdf", "x");
    std::os::unix::fs::symlink(&outside, root.join("Linked")).unwrap();
    let checks = calls_to(&rig.run, "check-auth").len();
    let up = std::path::Component::ParentDir
        .as_os_str()
        .to_str()
        .unwrap();
    let absolute = format!("{}Bio/a.pdf", std::path::MAIN_SEPARATOR);
    let climbing = format!("{up}/Bio/a.pdf");
    let inside = format!("Bio/{up}/Chem/a.pdf");
    for (path, message) in [
        (
            "a.pdf".to_string(),
            "selection path must include course: `a.pdf`".to_string(),
        ),
        ("  ".to_string(), "selection path: required".to_string()),
        (String::new(), "selection path: required".to_string()),
        (
            climbing.clone(),
            format!("selection path: invalid `{climbing}`"),
        ),
        (
            inside.clone(),
            format!("selection path: invalid `{inside}`"),
        ),
        (
            absolute.clone(),
            format!("selection path: invalid `{absolute}`"),
        ),
        (
            "Bio//a.pdf".to_string(),
            "selection path: invalid `Bio//a.pdf`".to_string(),
        ),
        (
            "Bio/./a.pdf".to_string(),
            "selection path: invalid `Bio/./a.pdf`".to_string(),
        ),
        (
            "Bio/a.pdf/".to_string(),
            "selection path: invalid `Bio/a.pdf/`".to_string(),
        ),
        ("Linked/a.pdf".to_string(), "Invalid path".to_string()),
    ] {
        // A good file first: the whole call is refused, and none of it made.
        let args = update_args(&root, &["Bio/a.pdf", &path]);
        assert_eq!(
            error_of(start_update(&rig.run.core, args)),
            (ErrorKind::Invalid, message),
            "{path:?}"
        );
    }
    let reserved = update_args(&root, &[".arbor/a.pdf"]);
    assert_eq!(
        error_of(start_update(&rig.run.core, reserved)).0,
        ErrorKind::Invalid
    );
    nothing_made(&rig, &root);
    assert_eq!(calls_to(&rig.run, "check-auth").len(), checks, "no check");
}

#[test]
fn a_viewer_a_stranger_and_a_user_whose_role_cannot_be_found_out_start_nothing_and_nothing_is_asked(
) {
    for role in ["viewer", "stranger", "broken"] {
        let rig = start();
        let root = library(&rig.run, Some(role));
        let checks = calls_to(&rig.run, "check-auth").len();
        let expected = if role == "broken" {
            (ErrorKind::Io, "Invalid library.json".to_string())
        } else {
            (ErrorKind::Invalid, VIEWER_WRITE_DENIED.to_string())
        };
        let mut chat = study_args(&root, "flashcards");
        chat.digests = Some(vec!["Bio/digests/a.md".into()]);
        chat.from_text = Some("chat words".into());
        for result in [
            error_of(start_update(
                &rig.run.core,
                update_args(&root, &["Bio/a.pdf"]),
            )),
            error_of(start_update(&rig.run.core, update_args(&root, &[]))),
            error_of(start_study_job(&rig.run.core, study_args(&root, "quiz"))),
            error_of(start_study_job(&rig.run.core, chat)),
        ] {
            assert_eq!(result, expected, "{role}");
        }
        nothing_made(&rig, &root);
        assert!(calls_to(&rig.run, "plan-update").is_empty(), "{role}");
        assert_eq!(
            calls_to(&rig.run, "check-auth").len(),
            checks,
            "{role}: no sign-in was asked"
        );
    }
    // An owner and an editor, and a library that is not shared, may.
    for role in [Some("owner"), Some("editor"), None] {
        let rig = start();
        let root = library(&rig.run, role);
        let ids = start_update(&rig.run.core, update_args(&root, &["Bio/a.pdf"]))
            .unwrap_or_else(|e| panic!("{role:?}: {e}"));
        rig.started.wait(WAIT);
        rig.go.signal(WAIT);
        finished(&rig.run, &ids[0]);
    }
}

// --- the provider and its sign-in -----------------------------------------------------------------

/// The provider an Update was started with, and a study job.
fn started_with(rig: &Rig, root: &Path) -> (String, String) {
    let before = calls_to(&rig.run, "update").len();
    let ids = start_update(&rig.run.core, update_args(root, &["Bio/a.pdf"])).unwrap();
    // The first Update of the test holds until it is let go; the others only say they ran.
    if before == 0 {
        rig.started.wait(WAIT);
        rig.go.signal(WAIT);
    } else {
        rig.second.wait(WAIT);
    }
    finished(&rig.run, &ids[0]);
    let update = calls_to(&rig.run, "update").pop().unwrap();
    let study = start_study_job(&rig.run.core, study_args(root, "flashcards")).unwrap();
    finished(&rig.run, &study);
    let generate = calls_to(&rig.run, "generate").pop().unwrap();
    (
        argument(&update, "--provider").unwrap(),
        argument(&generate, "--provider").unwrap(),
    )
}

#[test]
fn with_no_provider_a_job_runs_with_the_override_then_the_librarys_provider_then_the_settings_after_a_check(
) {
    let rig = start_with(|setup| {
        let settings = setup.settings.get_or_insert_with(Settings::default);
        settings.provider_id = "grok".into();
    });
    let root = library(&rig.run, None);
    let checked = |rig: &Rig, provider: &str| {
        calls_to(&rig.run, "check-auth")
            .iter()
            .any(|call| call.join(" ") == format!("check-auth --provider {provider}"))
    };
    // The settings' own provider, and not codex.
    assert_eq!(started_with(&rig, &root), ("grok".into(), "grok".into()));
    assert!(checked(&rig, "grok"));

    // The library's, once the library names one (the user owns it).
    put(
        &root,
        ".arbor/library.json",
        &json!({"name":"S","created_by":ME,"members":[{"email":ME,"role":"owner"}],"provider":{"id":"ollama","model":"llama"}}).to_string(),
    );
    assert_eq!(
        started_with(&rig, &root),
        ("ollama".into(), "ollama".into())
    );
    assert!(checked(&rig, "ollama"));

    // The settings' override for the library wins over both, though the path has a slash more.
    core_support::edit(&rig.run.core, |settings| {
        settings
            .provider_overrides
            .push(override_of(&root, "claude"))
    })
    .unwrap();
    assert_eq!(
        started_with(&rig, &root),
        ("claude".into(), "claude".into())
    );
    assert!(checked(&rig, "claude"));

    // A provider the call names beats all of them.
    let mut args = study_args(&root, "flashcards");
    args.provider = Some("fake".into());
    let id = start_study_job(&rig.run.core, args).unwrap();
    finished(&rig.run, &id);
    let call = calls_to(&rig.run, "generate").pop().unwrap();
    assert_eq!(argument(&call, "--provider"), Some("fake".into()));
    assert!(checked(&rig, "fake"));
}

#[test]
fn a_provider_that_is_signed_out_or_whose_check_failed_starts_nothing_and_fails_as_auth_with_v063s_text(
) {
    let rig = start();
    let root = library(&rig.run, None);
    let mut chat = study_args(&root, "quiz");
    chat.digests = Some(vec!["Bio/digests/a.md".into()]);
    chat.from_text = Some("chat words".into());
    for (answer, message) in [
        (
            r#"{"authenticated":false,"reason":"not logged in","docs_url":""}"#,
            "Codex is not authenticated: not logged in",
        ),
        (r#"{"authenticated":false}"#, "Codex is not authenticated"),
        (r#"{}"#, "Codex is not authenticated"),
    ] {
        rig.run.answer_auth(answer);
        for result in [
            error_of(start_update(
                &rig.run.core,
                update_args(&root, &["Bio/a.pdf"]),
            )),
            error_of(start_study_job(
                &rig.run.core,
                study_args(&root, "flashcards"),
            )),
            error_of(start_study_job(&rig.run.core, chat.clone())),
        ] {
            assert_eq!(result, (ErrorKind::Auth, message.into()));
        }
        nothing_made(&rig, &root);
        assert!(rig.run.log().contains(message), "{}", rig.run.log());
    }
    // A check that could not be made.
    rig.run.fail_auth(true);
    let (kind, message) = error_of(start_update(
        &rig.run.core,
        update_args(&root, &["Bio/a.pdf"]),
    ));
    assert_eq!(kind, ErrorKind::Auth);
    assert!(
        message.starts_with("Arbor worker unavailable: "),
        "{message}"
    );
    nothing_made(&rig, &root);
    // An Update that is asked for with no file plans nothing before the check has said yes.
    let planned = calls_to(&rig.run, "plan-update").len();
    let (kind, _) = error_of(start_update(&rig.run.core, update_args(&root, &[])));
    assert_eq!(kind, ErrorKind::Auth);
    assert_eq!(calls_to(&rig.run, "plan-update").len(), planned);
    // Signed in again, the same calls go ahead.
    rig.run.fail_auth(false);
    rig.run.answer_auth(r#"{"authenticated":true,"reason":""}"#);
    let study = start_study_job(&rig.run.core, study_args(&root, "flashcards")).unwrap();
    finished(&rig.run, &study);
}

#[test]
fn a_provider_arbor_does_not_know_that_the_library_names_is_refused_as_one_the_call_names() {
    let rig = start();
    let root = library(&rig.run, None);
    put(
        &root,
        ".arbor/library.json",
        &json!({"name":"S","created_by":ME,"members":[{"email":ME,"role":"owner"}],"provider":{"id":"gemini","model":"g"}}).to_string(),
    );
    let checks = calls_to(&rig.run, "check-auth").len();
    let unknown = (ErrorKind::Invalid, "Unknown provider: gemini".to_string());
    assert_eq!(
        error_of(start_update(
            &rig.run.core,
            update_args(&root, &["Bio/a.pdf"])
        )),
        unknown
    );
    assert_eq!(
        error_of(start_study_job(
            &rig.run.core,
            study_args(&root, "flashcards")
        )),
        unknown
    );
    assert_eq!(calls_to(&rig.run, "check-auth").len(), checks);
    nothing_made(&rig, &root);
}

#[test]
fn the_sign_in_that_is_asked_for_is_the_chosen_providers_and_no_other_ones() {
    let rig = start();
    let root = library(&rig.run, None);
    core_support::edit(&rig.run.core, |settings| {
        settings
            .provider_overrides
            .push(override_of(&root, "claude"))
    })
    .unwrap();
    let sign_out = |provider: &str| rig.run.scratch.root.join(format!("out-{provider}"));
    // Only the chosen provider is signed out: neither job starts.
    fs::write(sign_out("claude"), "").unwrap();
    for (kind, message) in [
        error_of(start_update(
            &rig.run.core,
            update_args(&root, &["Bio/a.pdf"]),
        )),
        error_of(start_study_job(
            &rig.run.core,
            study_args(&root, "flashcards"),
        )),
    ] {
        assert_eq!(kind, ErrorKind::Auth);
        assert_eq!(message, "Claude is not authenticated: out");
    }
    nothing_made(&rig, &root);
    // Only the settings' own provider is signed out: both start.
    fs::remove_file(sign_out("claude")).unwrap();
    fs::write(sign_out("codex"), "").unwrap();
    assert_eq!(
        started_with(&rig, &root),
        ("claude".into(), "claude".into())
    );
}

#[test]
fn a_quit_that_begins_while_the_sign_in_is_checked_makes_no_job_though_the_check_then_says_yes() {
    for study in [false, true] {
        let rig = start_with(|setup| setup.quit_grace = Some(Duration::from_secs(3600)));
        let root = library(&rig.run, None);
        fs::write(rig.run.scratch.root.join("hold-check"), "").unwrap();
        let starting = {
            let (core, root) = (rig.run.core.clone(), root.clone());
            std::thread::spawn(move || {
                if study {
                    start_study_job(&core, study_args(&root, "flashcards")).map(|id| vec![id])
                } else {
                    start_update(&core, update_args(&root, &["Bio/a.pdf"]))
                }
            })
        };
        rig.gstarted.wait(WAIT);
        nothing_made(&rig, &root);
        rig.run.core.begin_quit();
        rig.ggo.signal(WAIT);
        assert_eq!(
            error_of(starting.join().unwrap()),
            (ErrorKind::Busy, "Arbor is quitting.".to_string()),
            "study: {study}"
        );
        nothing_made(&rig, &root);
    }
}

#[test]
fn a_study_job_with_no_model_asks_no_provider_and_checks_no_sign_in_and_runs_the_fake_one() {
    let rig = start();
    let root = library(&rig.run, None);
    // Even a provider that is signed out does not matter: it is not asked.
    rig.run
        .answer_auth(r#"{"authenticated":false,"reason":"out"}"#);
    let checks = calls_to(&rig.run, "check-auth").len();
    for model in [None, Some(String::new()), Some("  ".to_string())] {
        let mut args = study_args(&root, "flashcards");
        args.model = model.clone();
        let id = start_study_job(&rig.run.core, args).unwrap_or_else(|e| panic!("{model:?}: {e}"));
        finished(&rig.run, &id);
    }
    assert_eq!(calls_to(&rig.run, "check-auth").len(), checks);
    for call in calls_to(&rig.run, "generate") {
        assert_eq!(argument(&call, "--provider"), Some("fake".into()));
        assert_eq!(argument(&call, "--model"), None);
    }
    let rows = stored(&root);
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row.3 == "fake"), "{rows:?}");
    // A provider that is named but unknown is still refused: it is an argument.
    let mut args = study_args(&root, "flashcards");
    args.model = None;
    args.provider = Some("openai".into());
    assert_eq!(
        error_of(start_study_job(&rig.run.core, args)).0,
        ErrorKind::Invalid
    );
}

#[test]
fn a_start_made_after_the_quit_began_is_busy_and_makes_nothing() {
    let rig = start_with(|setup| setup.quit_grace = Some(Duration::from_secs(3600)));
    let root = library(&rig.run, None);
    rig.run.core.begin_quit();
    let busy = (ErrorKind::Busy, "Arbor is quitting.".to_string());
    assert_eq!(
        error_of(start_update(
            &rig.run.core,
            update_args(&root, &["Bio/a.pdf"])
        )),
        busy
    );
    assert_eq!(
        error_of(start_study_job(&rig.run.core, study_args(&root, "quiz"))),
        busy
    );
    nothing_made(&rig, &root);
}

// --- start_study_job ----------------------------------------------------------------------------

#[test]
fn a_study_job_has_v063s_row_and_arguments_and_ends_with_its_file_gone() {
    let rig = start();
    let root = library(&rig.run, None);
    let mut args = study_args(&root, "quiz");
    args.force = Some(true);
    args.thorough = Some(true);
    args.digests = Some(vec!["Bio/digests/a.md".into(), "Bio/digests/b.md".into()]);
    args.from_text = Some("what the chat said".into());
    fs::write(rig.run.scratch.root.join("hold-generate"), "x").unwrap();
    let id = start_study_job(&rig.run.core, args).unwrap();
    rig.gstarted.wait(WAIT);
    // The chat text is in a file only the owner reads, while the job runs.
    let files = chat_files(&rig.run);
    assert_eq!(files.len(), 1, "{files:?}");
    let file = rig.run.core.runner().files().join(&files[0]);
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    rig.ggo.signal(WAIT);
    assert_eq!(finished(&rig.run, &id), JobStatus::Succeeded);
    assert_eq!(
        fs::read_to_string(rig.run.scratch.root.join("from-text-body")).unwrap(),
        "what the chat said"
    );
    // The file goes with the job's launch details, once its thread has done with the end.
    assert!(rig.run.core.runner().wait_idle(WAIT));
    assert!(!file.exists(), "the job's end removed the file");
    assert!(chat_files(&rig.run).is_empty());

    let rows = stored(&root);
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].2.as_str(), rows[0].3.as_str()), ("study", "m1"));
    assert_eq!(
        rows[0].4,
        r#"{"course":"Bio","digests":["Bio/digests/a.md","Bio/digests/b.md"],"force":true,"skill":"quiz","thorough":true}"#
    );
    let call = calls_to(&rig.run, "generate").pop().unwrap();
    assert_eq!(argument(&call, "--course"), Some("Bio".into()));
    assert_eq!(argument(&call, "--skill"), Some("quiz".into()));
    assert_eq!(
        argument(&call, "--digests"),
        Some("Bio/digests/a.md,Bio/digests/b.md".into())
    );
    assert!(call.contains(&"--force".into()) && call.contains(&"--thorough".into()));
    assert_eq!(argument(&call, "--model"), Some("m1".into()));
}

#[test]
fn a_study_job_with_no_option_keeps_the_plan_v063_wrote() {
    let rig = start();
    let root = library(&rig.run, None);
    let id = start_study_job(&rig.run.core, study_args(&root, "flashcards")).unwrap();
    finished(&rig.run, &id);
    assert_eq!(
        stored(&root)[0].4,
        r#"{"course":"Bio","digests":null,"force":false,"skill":"flashcards","thorough":false}"#
    );
    // A skill that takes no digests drops them, and an empty list is none.
    let mut args = study_args(&root, "concepts");
    args.digests = Some(vec![]);
    let id = start_study_job(&rig.run.core, args).unwrap();
    finished(&rig.run, &id);
    assert!(stored(&root)[1].4.contains(r#""digests":null"#));
}

#[test]
fn a_study_job_with_an_argument_that_is_wrong_is_invalid_and_makes_nothing() {
    let rig = start();
    let root = library(&rig.run, None);
    let checks = calls_to(&rig.run, "check-auth").len();
    let with = |change: &dyn Fn(&mut StartStudyJobArgs)| {
        let mut args = study_args(&root, "flashcards");
        change(&mut args);
        error_of(start_study_job(&rig.run.core, args))
    };
    let invalid = |message: &str| (ErrorKind::Invalid, message.to_string());
    let up = std::path::Component::ParentDir
        .as_os_str()
        .to_str()
        .unwrap();
    assert_eq!(
        with(&|a| a.skill = "fixture".into()),
        invalid("unknown study skill: fixture")
    );
    assert_eq!(
        with(&|a| a.skill = String::new()),
        invalid("unknown study skill: ")
    );
    assert_eq!(with(&|a| a.course = up.into()).0, ErrorKind::Invalid);
    assert_eq!(with(&|a| a.course = "a/b".into()).0, ErrorKind::Invalid);
    assert_eq!(with(&|a| a.course = ".arbor".into()).0, ErrorKind::Invalid);
    assert_eq!(
        with(&|a| a.from_text = Some("x".into())),
        invalid("from-text requires at least one digest")
    );
    assert_eq!(
        with(&|a| {
            a.from_text = Some(" \n".into());
            a.digests = Some(vec!["Bio/digests/a.md".into()]);
        }),
        invalid("from-text is empty")
    );
    assert_eq!(
        with(&|a| {
            a.skill = "concepts".into();
            a.from_text = Some("x".into());
            a.digests = Some(vec!["Bio/digests/a.md".into()]);
        }),
        invalid("from-text is only supported for flashcards and quiz")
    );
    assert_eq!(
        with(&|a| {
            a.from_text = Some("x".repeat(20_001));
            a.digests = Some(vec!["Bio/digests/a.md".into()]);
        }),
        invalid("from-text exceeds 20000 characters (20001 given)")
    );
    assert_eq!(
        with(&|a| a.digests = Some(vec!["Chem/digests/a.md".into()])),
        invalid("digest is not in course Bio: Chem/digests/a.md")
    );
    assert_eq!(
        with(&|a| a.digests = Some(vec![format!("Bio/digests/{up}/{up}/x.md")])).0,
        ErrorKind::Invalid
    );
    let mut missing = study_args(&root.join("nowhere"), "flashcards");
    missing.root = text(&root.join("nowhere"));
    assert_eq!(
        error_of(start_study_job(&rig.run.core, missing)).0,
        ErrorKind::NotFound
    );
    nothing_made(&rig, &root);
    assert_eq!(calls_to(&rig.run, "check-auth").len(), checks);
}

#[test]
fn the_chat_text_of_a_job_is_gone_when_it_is_cancelled_while_it_waits_and_when_the_start_fails() {
    let rig = start();
    let root = library(&rig.run, None);
    let core = &rig.run.core;
    // Bio is held by an Update, so the study job of Bio waits.
    let held = start_update(core, update_args(&root, &["Bio/a.pdf"])).unwrap();
    rig.started.wait(WAIT);
    let mut args = study_args(&root, "flashcards");
    args.digests = Some(vec!["Bio/digests/a.md".into()]);
    args.from_text = Some("words".into());
    let waiting = start_study_job(core, args.clone()).unwrap();
    assert_eq!(
        chat_files(&rig.run).len(),
        1,
        "the waiting job holds its file"
    );
    cancel_job(
        core,
        CancelJobArgs {
            job_id: waiting.clone(),
        },
    )
    .unwrap();
    assert_eq!(finished(&rig.run, &waiting), JobStatus::Cancelled);
    assert!(
        chat_files(&rig.run).is_empty(),
        "{:?}",
        chat_files(&rig.run)
    );
    assert!(calls_to(&rig.run, "generate").is_empty(), "it never ran");

    // A row that can't be made leaves no file either.
    let conn = Connection::open(root.join(".arbor/arbor.db")).unwrap();
    conn.busy_timeout(WAIT).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER no_more_jobs BEFORE INSERT ON jobs BEGIN SELECT RAISE(ABORT, 'no room'); END;",
    )
    .unwrap();
    let (kind, message) = error_of(start_study_job(core, args));
    assert_eq!(kind, ErrorKind::Io);
    assert!(message.contains("no room"), "{message}");
    assert!(
        chat_files(&rig.run).is_empty(),
        "{:?}",
        chat_files(&rig.run)
    );
    conn.execute_batch("DROP TRIGGER no_more_jobs;").unwrap();
    rig.go.signal(WAIT);
    finished(&rig.run, &held[0]);
}

// --- one class, two jobs; two classes, one busy --------------------------------------------------

#[test]
fn a_job_is_for_the_class_as_its_folder_is_spelled_and_an_import_and_a_second_job_see_it_whatever_the_library_path_or_case(
) {
    let rig = start();
    let root = library(&rig.run, None);
    let folds = root.join("bio").is_dir();
    let spelled = if folds { "bio" } else { "Bio" };
    let slashed = format!("{}/", text(&root));
    let core = &rig.run.core;
    let root_text = text(&root);
    let busy = |class: &str| {
        core.runner()
            .hub()
            .read(|jobs| jobs.is_active_for(&root_text, Some(class)))
    };
    assert!(!busy("Bio"));
    let mut args = study_args(&root, "flashcards");
    args.root = slashed.clone();
    args.course = spelled.into();
    args.model = None;
    fs::write(rig.run.scratch.root.join("hold-generate"), "x").unwrap();
    let first = start_study_job(core, args).unwrap();
    rig.gstarted.wait(WAIT);
    assert!(busy("Bio"), "the class is as its folder is spelled");
    assert!(!busy("Chem"));
    // The row names the library as the hub does, with no trailing slash and the folder's spelling.
    assert!(
        stored(&root)[0].4.contains(r#""course":"Bio""#),
        "{:?}",
        stored(&root)
    );
    // An Update of the same class, spelled as the caller likes, waits for it as for a job of its own.
    let mut update = update_args(&root, &[&format!("{spelled}/a.pdf")]);
    update.root = slashed;
    let second = start_update(core, update).unwrap();
    assert_eq!(
        lines_of(&rig.run, &root, &second[0]),
        ["Queued: starts when Bio finishes."]
    );
    rig.ggo.signal(WAIT);
    finished(&rig.run, &first);
    rig.started.wait(WAIT);
    rig.go.signal(WAIT);
    finished(&rig.run, &second[0]);
    assert!(!busy("Bio"));
    // Two spellings of one class in one selection make one job.
    if folds {
        let ids = start_update(
            core,
            update_args(&root, &["Bio/a.pdf", "bio/b.pdf", "BIO/c.pdf"]),
        )
        .unwrap();
        assert_eq!(ids.len(), 1, "{ids:?}");
        rig.second.wait(WAIT);
        finished(&rig.run, &ids[0]);
        // The worker knows the files, and the lectures of a study job, by the folder's spelling.
        let plan = |id: &str| {
            let row = stored(&root).into_iter().find(|row| row.0 == id).unwrap();
            serde_json::from_str::<serde_json::Value>(&row.4).unwrap()
        };
        let paths: Vec<_> = plan(&ids[0])["selections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["path"].clone())
            .collect();
        assert_eq!(paths, ["Bio/a.pdf", "Bio/b.pdf", "Bio/c.pdf"]);
        fs::remove_file(rig.run.scratch.root.join("hold-generate")).unwrap();
        let mut args = study_args(&root, "quiz");
        args.course = "bio".into();
        args.model = None;
        args.digests = Some(vec!["bio/digests/a.md".into()]);
        let quiz = start_study_job(core, args).unwrap();
        finished(&rig.run, &quiz);
        assert_eq!(plan(&quiz)["digests"], json!(["Bio/digests/a.md"]));
    }
}

#[test]
fn two_classes_with_one_busy_the_busy_one_waits_and_says_why_and_the_other_starts_and_the_waiting_one_follows(
) {
    let rig = start();
    let root = library(&rig.run, None);
    let core = &rig.run.core;
    let held = start_update(core, update_args(&root, &["Bio/a.pdf"])).unwrap();
    rig.started.wait(WAIT);
    let ids = start_update(core, update_args(&root, &["Bio/b.pdf", "Chem/x.pdf"])).unwrap();
    assert_eq!(ids.len(), 2);
    // Chem is free and runs at once; Bio waits for its class.
    rig.second.wait(WAIT);
    assert_eq!(finished(&rig.run, &ids[1]), JobStatus::Succeeded);
    let bio = stored(&root);
    assert_eq!(
        bio.iter().map(|row| row.1.as_str()).collect::<Vec<_>>(),
        ["running", "queued", "succeeded"]
    );
    assert_eq!(
        lines_of(&rig.run, &root, &ids[0]),
        ["Queued: starts when Bio finishes."]
    );
    assert_eq!(
        calls_to(&rig.run, "update").len(),
        2,
        "the waiting job was not started"
    );
    rig.go.signal(WAIT);
    rig.second.wait(WAIT);
    assert_eq!(finished(&rig.run, &held[0]), JobStatus::Succeeded);
    assert_eq!(finished(&rig.run, &ids[0]), JobStatus::Succeeded);
    let ran = fs::read_to_string(rig.run.scratch.root.join("ran")).unwrap();
    let classes: Vec<_> = ran
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["courses"][0]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(classes, ["Bio", "Chem", "Bio"], "{ran}");
}

#[test]
fn a_failure_after_the_first_job_gives_back_its_id_and_says_what_could_not_start_and_a_failure_of_the_first_is_the_error(
) {
    let rig = start();
    let root = library(&rig.run, None);
    let core = &rig.run.core;
    // The first job made, the database refuses every row after it.
    let first = start_update(core, update_args(&root, &["Bio/a.pdf"])).unwrap();
    rig.started.wait(WAIT);
    let conn = Connection::open(root.join(".arbor/arbor.db")).unwrap();
    conn.busy_timeout(WAIT).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER no_more_jobs BEFORE INSERT ON jobs BEGIN SELECT RAISE(ABORT, 'no room'); END;",
    )
    .unwrap();
    let (kind, message) = error_of(start_update(
        core,
        update_args(&root, &["Chem/x.pdf", "Bio/b.pdf"]),
    ));
    assert_eq!((kind, message.contains("no room")), (ErrorKind::Io, true));
    conn.execute_batch("DROP TRIGGER no_more_jobs;").unwrap();
    // Let the second job in once, then refuse the next.
    conn.execute_batch(
        "CREATE TRIGGER one_more_job BEFORE INSERT ON jobs WHEN (SELECT count(*) FROM jobs) >= 2 \
         BEGIN SELECT RAISE(ABORT, 'no room'); END;",
    )
    .unwrap();
    let ids = start_update(core, update_args(&root, &["Chem/x.pdf", "Bio/b.pdf"])).unwrap();
    assert_eq!(ids.len(), 1, "the id of the job that was made");
    let lines = library_lines(&rig.run);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("Could not start Bio: ") && lines[0].contains("no room"),
        "{lines:?}"
    );
    rig.second.wait(WAIT);
    rig.go.signal(WAIT);
    finished(&rig.run, &ids[0]);
    finished(&rig.run, &first[0]);
}

#[test]
fn a_job_made_as_arbor_begins_to_quit_is_withdrawn_and_no_row_is_left_that_looks_queued() {
    let rig = start_with(|setup| setup.quit_grace = Some(Duration::from_secs(3600)));
    let root = library(&rig.run, None);
    let core = &rig.run.core;
    let held = start_update(core, update_args(&root, &["Bio/a.pdf"])).unwrap();
    rig.started.wait(WAIT);
    // The quit begins when the second job of the class is queued.
    let quitting = rig.run.core.clone();
    rig.run.events.on_event(move |event| {
        if matches!(event, CoreEvent::JobQueued(_)) {
            quitting.begin_quit();
        }
    });
    let (kind, message) = error_of(start_update(core, update_args(&root, &["Bio/b.pdf"])));
    assert_eq!(
        (kind, message.as_str()),
        (ErrorKind::Busy, "Arbor is quitting.")
    );
    let rows = stored(&root);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].1, "cancelled", "{rows:?}");
    rig.go.signal(WAIT);
    finished(&rig.run, &held[0]);
}

// --- an Update with no files asks the worker for its plan ---------------------------------------------

/// Where the worker reads or writes for `plan-update`, each a file the library keeps that a link
/// can lead out of it. (A folder at the end of the link leads to a folder, a file to a file.)
const PLAN_PLACES: [(&str, bool); 6] = [
    ("Bio", true),
    ("Bio/digests", true),
    ("Bio/lecture.pdf", false),
    (".arbor/settings.json", false),
    (".arbor/users/me@x.org/local/source-flags.json", false),
    (".arbor/users/me@x.org/local/source-moves.json", false),
];

fn link_out(root: &Path, at: &str, target: &Path) {
    let path = root.join(at);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = fs::remove_dir_all(&path);
    let _ = fs::remove_file(&path);
    std::os::unix::fs::symlink(target, path).unwrap();
}

#[test]
fn an_update_whose_worker_would_plan_the_library_through_a_link_out_of_it_is_invalid_path_before_anything_is_asked(
) {
    for (at, folder) in PLAN_PLACES {
        let rig = start();
        let root = library(&rig.run, None);
        let outside = rig.run.scratch.dir.path().join("outside");
        fs::create_dir_all(outside.join("folder")).unwrap();
        fs::write(outside.join("file"), "OUTSIDE").unwrap();
        link_out(
            &root,
            at,
            &outside.join(if folder { "folder" } else { "file" }),
        );
        let checks = calls_to(&rig.run, "check-auth").len();
        assert_eq!(
            error_of(start_update(&rig.run.core, update_args(&root, &[]))),
            (ErrorKind::Invalid, "Invalid path".into()),
            "{at}"
        );
        assert!(calls_to(&rig.run, "plan-update").is_empty(), "{at}");
        assert_eq!(calls_to(&rig.run, "check-auth").len(), checks, "{at}");
        assert_eq!(stored(&root), Vec::new(), "{at}");
        // An Update of picked files is refused as well, of another class too: its worker plans the
        // whole library again.
        assert_eq!(
            error_of(start_update(
                &rig.run.core,
                update_args(&root, &["Chem/x.pdf"])
            )),
            (ErrorKind::Invalid, "Invalid path".into()),
            "{at}"
        );
        nothing_made(&rig, &root);
    }
}

/// What the worker of a job for `Bio` reads or writes.
const JOB_PLACES: [(&str, bool); 18] = [
    ("Bio", true),
    ("Bio/arbor-course.json", false),
    ("Bio/digests", true),
    ("Bio/digests/a.md", false),
    ("Bio/study", true),
    ("Bio/study/flashcards.json", false),
    ("Bio/study/concepts.json", false),
    ("Bio/study/citations.json", false),
    ("Bio/study/manifest.json", false),
    ("Bio/study/origins.json", false),
    ("Bio/course.md", false),
    ("Bio/digests/parts", true),
    ("_arbor_cache", true),
    (".gitignore", false),
    (".arbor/library.json", false),
    (".git/arbor-locks/study-Bio.lock", false),
    (".git/arbor-locks/git.lock", false),
    (".arbor/settings.json", false),
];

#[test]
fn a_job_whose_worker_would_read_the_class_through_a_link_out_of_the_library_is_not_started() {
    for (at, folder) in JOB_PLACES {
        let rig = start();
        let root = library(&rig.run, None);
        let outside = rig.run.scratch.dir.path().join("outside");
        fs::create_dir_all(outside.join("folder")).unwrap();
        fs::write(outside.join("file"), "OUTSIDE").unwrap();
        link_out(
            &root,
            at,
            &outside.join(if folder { "folder" } else { "file" }),
        );
        let checks = calls_to(&rig.run, "check-auth").len();
        let mut offline = study_args(&root, "flashcards");
        offline.model = None;
        for result in [
            error_of(start_update(
                &rig.run.core,
                update_args(&root, &["Chem/x.pdf", "Bio/x.pdf"]),
            )),
            error_of(start_study_job(
                &rig.run.core,
                study_args(&root, "flashcards"),
            )),
            error_of(start_study_job(&rig.run.core, offline)),
        ] {
            assert_eq!(result, (ErrorKind::Invalid, "Invalid path".into()), "{at}");
        }
        assert_eq!(calls_to(&rig.run, "check-auth").len(), checks, "{at}");
        nothing_made(&rig, &root);
    }
}

#[test]
fn a_link_to_a_file_outside_the_library_that_is_not_there_yet_holds_a_job_back_too() {
    // The worker would make the file there when it writes through the link.
    for at in [
        "Bio/course.md",
        "Bio/study/citations.json",
        "Bio/study/quiz.json",
    ] {
        let rig = start();
        let root = library(&rig.run, None);
        let outside = rig.run.scratch.dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        link_out(&root, at, &outside.join("not-there"));
        assert_eq!(
            error_of(start_update(
                &rig.run.core,
                update_args(&root, &["Bio/x.pdf"])
            )),
            (ErrorKind::Invalid, "Invalid path".into()),
            "{at}"
        );
        nothing_made(&rig, &root);
    }
}

#[test]
fn links_that_stay_inside_the_library_hold_no_job_back() {
    let rig = start();
    let root = library(&rig.run, None);
    for (at, folder) in JOB_PLACES {
        // The folders stay, as the other links are in them, and so does a library that is not
        // shared.
        if ["Bio", "Bio/digests", "Bio/study", ".arbor/library.json"].contains(&at) {
            continue;
        }
        let inside = format!("kept/{}", at.replace('/', "-"));
        if folder {
            fs::create_dir_all(root.join(&inside)).unwrap();
        } else {
            put(&root, &inside, "{}");
        }
        link_out(&root, at, &root.join(&inside));
    }
    let ids = start_update(&rig.run.core, update_args(&root, &["Bio/x.pdf"])).unwrap();
    rig.started.wait(WAIT);
    rig.go.signal(WAIT);
    finished(&rig.run, &ids[0]);
    let study = start_study_job(&rig.run.core, study_args(&root, "citations")).unwrap();
    finished(&rig.run, &study);
}

#[test]
fn a_class_the_workers_plan_names_is_checked_as_any_other_before_a_job_is_made() {
    let rig = start();
    let root = library(&rig.run, None);
    let plan = |class: &str| {
        fs::write(
            rig.run.scratch.root.join("answer-plan-update"),
            json!({"pending": [], "synthesis_pending": [class]}).to_string(),
        )
        .unwrap();
        error_of(start_update(&rig.run.core, update_args(&root, &[])))
    };
    assert_eq!(plan("a/b").0, ErrorKind::Invalid);
    nothing_made(&rig, &root);
    // The plan reads no study folder, but the job does.
    let outside = rig.run.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    link_out(&root, "Bio/study", &outside);
    assert_eq!(plan("Bio"), (ErrorKind::Invalid, "Invalid path".into()));
    nothing_made(&rig, &root);
}
