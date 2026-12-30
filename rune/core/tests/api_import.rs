//! The two import functions of the courses group, called through a started `Core`: what they
//! answer, which files they read and write, what they start, and what they leave. The worker is a
//! stand-in that writes down its arguments and the paths file it is given;
//! `api_import_real.rs` runs the real one.

mod common;
mod core_support;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use arbor_core::api::courses::*;
use arbor_core::events::CoreEvent;
use arbor_core::import::ImportChoice::{KeepBoth, Replace, Update};
use arbor_core::ErrorKind;
use common::import_world::{digested_manifest, HASH_V1, JOB_RUNNING};
use common::library_in;
use core_support::{job_ended, make_repository, submit_update, Running, Setup, WAIT};
use serde_json::{json, Value};

const WORKER: &str = r#"
line=$(printf '%s\037' "$@"); echo "$line" >> "$here/argv"
case "$1" in
  classify-import)
    prev=''
    for a in "$@"; do
      if [ "$prev" = '--files-file' ]; then
        cp "$a" "$here/files-seen"; ls -l "$a" | cut -c1-10 > "$here/files-mode"; echo "$a" > "$here/files-path"
      fi
      prev="$a"
    done
    if [ -e "$here/fail" ]; then cat "$here/fail" >&2; exit 1; fi
    if [ -e "$here/answer" ]; then cat "$here/answer"; else echo '[]'; fi ;;
  update|generate)
    echo '{"type":"run_started"}'
    n=0
    while [ ! -e "$here/go" ] && [ $n -lt 3000 ]; do sleep 0.02; n=$((n+1)); done
    echo '{"type":"run_done"}' ;;
  check-auth) echo '{"authenticated":true}' ;;
esac
"#;

/// A name that stands out in a log, so a line that holds a picked file's name is found.
const SECRET_NAME: &str = "secret-notes-7f3a.pdf";

fn start() -> Running {
    let (setup, root) = Setup::new().with_library("bio", true);
    // The library is a repository before Core starts: Core names it as it starts, and keeps the
    // user's email it read from it.
    make_repository(&root, Some("me@x.org"));
    setup.with_worker(WORKER).start()
}

/// A library of the run's scratch folder with a class `Bio` digested from `lecture.pdf`.
fn library(run: &Running, role: Option<&str>) -> PathBuf {
    let root = library_in(&run.scratch, "bio");
    make_repository(&root, Some("me@x.org"));
    let course = root.join("Bio");
    fs::create_dir_all(course.join("digests")).unwrap();
    fs::write(course.join("lecture.pdf"), b"%PDF-v1").unwrap();
    fs::write(course.join("digests/d.md"), b"# Cells\n").unwrap();
    let mut manifest = digested_manifest(HASH_V1);
    manifest["records"][0]["source_path"] = json!("Bio/lecture.pdf");
    manifest["sources"] = json!({"Bio/lecture.pdf": manifest["sources"]["Biology/lecture.pdf"]});
    fs::write(course.join("arbor-course.json"), manifest.to_string()).unwrap();
    if let Some(role) = role {
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(
            root.join(".arbor/library.json"),
            json!({"name": "S", "created_by": "o@x.org", "members": [
                {"email": "o@x.org", "role": "owner"}, {"email": "me@x.org", "role": role}]})
            .to_string(),
        )
        .unwrap();
    }
    root
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

fn pick(run: &Running, name: &str, bytes: &[u8]) -> String {
    let dir = run.scratch.dir.path().join("picked");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), bytes).unwrap();
    text(&dir.join(name))
}

fn import(
    root: &Path,
    paths: &[&str],
    choices: Option<HashMap<String, ImportChoice>>,
) -> ImportSourcesArgs {
    ImportSourcesArgs {
        root: text(root),
        course: "Bio".into(),
        paths: paths.iter().map(|p| p.to_string()).collect(),
        subfolder: None,
        choices,
    }
}

fn classify(root: &Path, paths: &[&str]) -> ClassifyImportArgs {
    ClassifyImportArgs {
        root: text(root),
        course: "Bio".into(),
        paths: paths.iter().map(|p| p.to_string()).collect(),
        subfolder: None,
    }
}

fn flags_file(root: &Path) -> Value {
    let path = root.join(".arbor/users/me@x.org/local/source-flags.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap_or_else(|_| "{}".into())).unwrap()
}

/// Every call of the worker to `classify-import`, as its arguments.
fn classify_calls(run: &Running) -> Vec<Vec<String>> {
    fs::read_to_string(run.scratch.root.join("argv"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            line.split('\u{1f}')
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect::<Vec<String>>()
        })
        .filter(|call| call.first().map(String::as_str) == Some("classify-import"))
        .collect()
}

#[test]
fn import_sources_through_a_started_core_copies_names_and_flags_by_the_choice() {
    let run = start();
    let root = library(&run, None);
    let update = pick(&run, "lecture.pdf", b"%PDF-v2");
    let fresh = pick(&run, "fresh.pdf", b"%PDF-new");

    let choices = HashMap::from([(update.clone(), Replace)]);
    let imported =
        import_sources(&run.core, import(&root, &[&fresh, &update], Some(choices))).unwrap();

    assert_eq!(imported, vec!["fresh.pdf", "lecture.pdf"]);
    assert_eq!(fs::read(root.join("Bio/fresh.pdf")).unwrap(), b"%PDF-new");
    assert_eq!(fs::read(root.join("Bio/lecture.pdf")).unwrap(), b"%PDF-v2");
    assert_eq!(
        flags_file(&root)["Bio/lecture.pdf"],
        json!({"auto_name": false, "rebuild": false, "replace_pending": true})
    );
    // With no choice, a clashing file is kept as a second one and nothing is overwritten.
    let again = pick(&run, "lecture.pdf", b"%PDF-v3");
    let kept = import_sources(&run.core, import(&root, &[&again], None)).unwrap();
    assert_eq!(kept, vec!["lecture-2.pdf"]);
    assert_eq!(fs::read(root.join("Bio/lecture.pdf")).unwrap(), b"%PDF-v2");
    // The worker is not asked anything: the import is the app's own.
    assert_eq!(classify_calls(&run), Vec::<Vec<String>>::new());
}

#[test]
fn a_viewer_may_import() {
    let run = start();
    let root = library(&run, Some("viewer"));
    let fresh = pick(&run, "fresh.pdf", b"%PDF-new");

    let imported = import_sources(&run.core, import(&root, &[&fresh], None)).unwrap();

    assert_eq!(imported, vec!["fresh.pdf"]);
}

#[test]
fn import_sources_refuses_an_overwrite_while_a_job_runs_in_the_class_and_not_a_kept_copy() {
    let run = start();
    let root = library(&run, None);
    let update = pick(&run, "lecture.pdf", b"%PDF-v2");
    let id = submit_update(&run.core, &root, "Bio", 1);
    run.events.wait_until("the job to start", |events| {
        events
            .iter()
            .any(|e| matches!(e, CoreEvent::JobStarted(start) if start.job.as_str() == id))
    });
    let choices = || Some(HashMap::from([(update.clone(), Update)]));

    let error = import_sources(&run.core, import(&root, &[&update], choices())).unwrap_err();

    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Busy, JOB_RUNNING)
    );
    assert_eq!(fs::read(root.join("Bio/lecture.pdf")).unwrap(), b"%PDF-v1");
    // A kept copy is still allowed while the job runs.
    let kept = HashMap::from([(update.clone(), KeepBoth)]);
    let imported = import_sources(&run.core, import(&root, &[&update], Some(kept))).unwrap();
    assert_eq!(imported, vec!["lecture-2.pdf"]);
    // Once the job ends the overwrite goes through, when Core's own naming of the library, which
    // follows a job, is done.
    fs::write(run.scratch.root.join("go"), "").unwrap();
    run.events
        .wait_until("the job to end", |events| job_ended(events, &id));
    assert!(
        run.core.wait_follow_ups_settled(WAIT),
        "the library was never named"
    );
    let imported = import_sources(&run.core, import(&root, &[&update], choices())).unwrap();
    assert_eq!(imported, vec!["lecture.pdf"]);
    assert_eq!(fs::read(root.join("Bio/lecture.pdf")).unwrap(), b"%PDF-v2");
}

#[test]
fn import_sources_says_what_is_wrong_with_each_argument_and_copies_nothing() {
    let run = start();
    let root = library(&run, None);
    let folder = run.scratch.dir.path().join("picked").join("folder.pdf");
    fs::create_dir_all(&folder).unwrap();
    let fresh = pick(&run, "fresh.pdf", b"%PDF-new");
    let notes = pick(&run, "notes.txt", b"text");
    // Core's own files (the library's database) change by themselves; the class is what the
    // import would change.
    let before = common::tree_of(&root.join("Bio"));

    let cases: Vec<(ImportSourcesArgs, ErrorKind, String)> = vec![
        (
            import(&root, &[&fresh, &text(&folder)], None),
            ErrorKind::Invalid,
            "Can't read folder.pdf: not a file".to_string(),
        ),
        (
            import(&root, &[&notes], None),
            ErrorKind::Invalid,
            format!("Unsupported file type: {notes}"),
        ),
        (
            ImportSourcesArgs {
                course: "Nope".into(),
                ..import(&root, &[&fresh], None)
            },
            ErrorKind::NotFound,
            "Class not found: Nope".to_string(),
        ),
        (
            ImportSourcesArgs {
                subfolder: Some("study".into()),
                ..import(&root, &[&fresh], None)
            },
            ErrorKind::Invalid,
            "\"study\" is reserved. Choose a different folder name.".to_string(),
        ),
    ];
    for (args, kind, message) in cases {
        let error = import_sources(&run.core, args).unwrap_err();
        assert_eq!((error.kind, error.message), (kind, message));
        assert_eq!(common::tree_of(&root.join("Bio")), before);
    }
}

#[test]
fn classify_import_asks_the_worker_with_the_paths_in_a_private_file_and_answers_typed_rows() {
    let run = start();
    let root = library(&run, None);
    let one = pick(&run, "lecture.pdf", b"%PDF-v2");
    let two = pick(&run, "Zwei ä.docx", b"zwei");
    // Fields this version does not know are ignored, and a status it does not know is kept.
    fs::write(
        run.scratch.root.join("answer"),
        json!([
            {"path": one, "name": "lecture.pdf", "clash": true, "status": "contains_old",
             "old_pages": 3, "new_pages": 4, "future": [1],
             "lectures": [{"digest_file": "digests/d.md", "title": "Cells", "more": 1}]},
            {"path": two, "name": "Zwei ä.docx", "clash": true, "status": "something_new",
             "old_pages": null, "new_pages": null, "lectures": [], "error": "Couldn't read it"},
            {"path": "x", "name": "x", "clash": false, "status": null, "lectures": []},
        ])
        .to_string(),
    )
    .unwrap();

    let rows = classify_import(&run.core, classify(&root, &[&one, &two])).unwrap();

    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].status, Some(ImportStatus::ContainsOld));
    assert_eq!((rows[0].old_pages, rows[0].new_pages), (Some(3), Some(4)));
    assert_eq!(rows[0].lectures[0].title, "Cells");
    assert_eq!(
        rows[1].status,
        Some(ImportStatus::Other("something_new".into()))
    );
    assert_eq!(rows[1].error.as_deref(), Some("Couldn't read it"));
    assert_eq!(rows[2].status, None);
    // What the worker was run with: the cleaned root, the class, and a file of paths.
    let calls = classify_calls(&run);
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(
        call[..5],
        ["classify-import", "--root", &text(&root), "--course", "Bio"]
    );
    assert_eq!(call[5], "--files-file");
    // The file held the paths as picked, was readable by its owner only, and is gone.
    let seen: Vec<String> =
        serde_json::from_str(&fs::read_to_string(run.scratch.root.join("files-seen")).unwrap())
            .unwrap();
    assert_eq!(seen, vec![one.clone(), two.clone()]);
    assert_eq!(
        fs::read_to_string(run.scratch.root.join("files-mode"))
            .unwrap()
            .trim(),
        "-rw-------"
    );
    let path = fs::read_to_string(run.scratch.root.join("files-path")).unwrap();
    assert!(
        fs::metadata(path.trim()).is_err(),
        "the paths file was left behind"
    );
    // It lay in the app's own cache, with the files of the jobs.
    assert_eq!(
        path.trim().rsplit_once('/').map(|(folder, _)| folder),
        Some(text(&run.scratch.dirs().cache().join("job-files")).as_str())
    );
}

/// The worker reads the digest of the lecture a pick's name clashes with, so a digest file that is
/// a link out of the library is refused before the worker is asked.
#[test]
fn classify_import_starts_nothing_when_a_digest_it_would_read_leaves_the_library() {
    let run = start();
    let root = library(&run, None);
    let clashing = pick(&run, "lecture.pdf", b"%PDF-v2");
    let fresh = pick(&run, "fresh.pdf", b"%PDF-new");
    let outside = run.scratch.dir.path().join("outside.md");
    fs::write(&outside, "# Not yours\n").unwrap();
    let digest = root.join("Bio/digests/d.md");
    fs::remove_file(&digest).unwrap();
    std::os::unix::fs::symlink(&outside, &digest).unwrap();

    let error = classify_import(&run.core, classify(&root, &[&clashing])).unwrap_err();

    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
    assert_eq!(classify_calls(&run), Vec::<Vec<String>>::new());
    // A pick that clashes with nothing has the worker read no digest.
    classify_import(&run.core, classify(&root, &[&fresh])).unwrap();
    assert_eq!(classify_calls(&run).len(), 1);
}

#[test]
fn classify_import_starts_nothing_when_an_argument_is_refused() {
    let run = start();
    let root = library(&run, None);
    let folder = run.scratch.dir.path().join("picked").join("folder.pdf");
    fs::create_dir_all(&folder).unwrap();
    let ok = pick(&run, "lecture.pdf", b"%PDF-v2");

    let refused: Vec<(ClassifyImportArgs, ErrorKind)> = vec![
        (classify(&root, &[&ok, &text(&folder)]), ErrorKind::Invalid),
        (
            ClassifyImportArgs {
                course: "Nope".into(),
                ..classify(&root, &[&ok])
            },
            ErrorKind::NotFound,
        ),
        (
            ClassifyImportArgs {
                subfolder: Some(common::api_values::UP_X.into()),
                ..classify(&root, &[&ok])
            },
            ErrorKind::Invalid,
        ),
        (
            ClassifyImportArgs {
                course: common::api_values::UP.into(),
                ..classify(&root, &[&ok])
            },
            ErrorKind::Invalid,
        ),
    ];
    for (args, kind) in refused {
        let error = classify_import(&run.core, args).unwrap_err();
        assert_eq!(error.kind, kind, "{error:?}");
    }
    assert_eq!(classify_calls(&run), Vec::<Vec<String>>::new());
    assert!(!run.scratch.root.join("files-path").exists());
}

#[test]
fn classify_import_reports_a_worker_that_fails_and_a_row_that_lacks_a_field() {
    let run = start();
    let root = library(&run, None);
    let one = pick(&run, "lecture.pdf", b"%PDF-v2");
    fs::write(run.scratch.root.join("fail"), "manifest unreadable").unwrap();

    let error = classify_import(&run.core, classify(&root, &[&one])).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.contains("manifest unreadable"),
        "{}",
        error.message
    );

    fs::remove_file(run.scratch.root.join("fail")).unwrap();
    // A row without `clash` is not a row the dialog can show.
    fs::write(
        run.scratch.root.join("answer"),
        json!([{"path": "p", "name": "n", "lectures": []}]).to_string(),
    )
    .unwrap();
    let error = classify_import(&run.core, classify(&root, &[&one])).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.starts_with("invalid worker json"),
        "{}",
        error.message
    );
    // Each call took its paths file away.
    let path = fs::read_to_string(run.scratch.root.join("files-path")).unwrap();
    assert!(fs::metadata(path.trim()).is_err());
}

#[test]
fn neither_function_writes_a_picked_file_name_or_path_to_the_log() {
    let run = start();
    let root = library(&run, None);
    let one = pick(&run, SECRET_NAME, b"%PDF-v2");
    let folder = run
        .scratch
        .dir
        .path()
        .join("picked")
        .join(format!("dir-{SECRET_NAME}"));
    fs::create_dir_all(&folder).unwrap();

    classify_import(&run.core, classify(&root, &[&one])).unwrap();
    import_sources(&run.core, import(&root, &[&one], None)).unwrap();
    let _ = classify_import(&run.core, classify(&root, &[&text(&folder)]));
    let _ = import_sources(&run.core, import(&root, &[&text(&folder)], None));
    run.core.shutdown();

    let log = fs::read_to_string(run.scratch.log_path()).unwrap_or_default();
    assert!(!log.is_empty(), "the log was not read");
    assert!(
        !log.contains("secret-notes"),
        "a picked file's name is in the log:\n{log}"
    );
    assert!(
        !log.contains("picked/"),
        "a picked path is in the log:\n{log}"
    );
}
