//! The two import functions against the real Python worker, under a scratch `HOME` with stand-ins
//! for the provider CLIs in it, on libraries of the scratch folder: what the worker's content check
//! answers for a clash, a new file and a file it can't read, and that the flags file Arbor writes is
//! the one the worker's `source_flags.py` reads and writes, byte for byte, even when both change it
//! at the same time. Neither function starts a provider CLI, which the stand-ins would show.

mod common;
mod core_support;

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use arbor_core::api::courses::*;
use arbor_core::python::PythonBridge;
use arbor_core::{Core, ErrorKind, MemorySecretStore};
use common::import_world::World;
use common::real::{worker_project, Home, Library, COURSE, DIGEST};
use common::standin::{sh, with_sh_worker, write_exec};
use common::{assert_library_is_scratch, test_config, Scratch};
use core_support::{until, Events, FakeWatch, WAIT};
use serde_json::{json, Value};

const ME: &str = "me@x.org";
/// How long one run of the worker may take: `uv` starts, imports the worker and runs it.
const PROMPT: Duration = Duration::from_secs(120);

/// A one-page PDF, a two-page one and a file that is no PDF. `sha256sum` says the first is
/// [`ONE_PAGE_HASH`]; the worker, which counts pages with PyMuPDF, says 1 and 2.
const ONE_PAGE: &[u8] = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]>>endobj\ntrailer<</Root 1 0 R/Size 4>>\n%%EOF\n";
const TWO_PAGES: &[u8] = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R 4 0 R]/Count 2>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]>>endobj\n4 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]>>endobj\ntrailer<</Root 1 0 R/Size 5>>\n%%EOF\n";
const NOT_A_PDF: &[u8] = b"not a pdf";
const ONE_PAGE_HASH: &str = "658dc36f0658b83294fca122fad7592f8b8ba5ac6b616039d3486f00a2a91605";

/// Where the class keeps the source it has digested.
const STORED: &str = "course/sources/notes.pdf";

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
}

fn core_of(home: &Home) -> Arc<Core> {
    let mut config = test_config(&home.scratch, Arc::new(Events::default()));
    config.python = PythonBridge::for_test(&home.home).without_serve();
    config.secrets = Arc::new(MemorySecretStore::new());
    Core::start_with_watch(config, FakeWatch::new().setup(), Duration::from_secs(5))
        .expect("Core starts")
}

/// A library whose class `course` has digested `sources/notes.pdf` (one page) into the lecture
/// `digests/x.md`, titled "Lecture".
fn world() -> (Home, Library, Arc<Core>) {
    let home = Home::new();
    let library = home.library();
    assert_library_is_scratch(&home.scratch, &library.root);
    git(&library.root, &["config", "user.email", ME]);
    git(&library.root, &["config", "user.name", "T"]);
    fs::write(library.root.join(STORED), ONE_PAGE).unwrap();
    let file = library.root.join(COURSE).join("arbor-course.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    manifest["records"].as_array_mut().unwrap().push(json!({
        "digest_file": DIGEST,
        "source_path": STORED,
        "source_hash": ONE_PAGE_HASH,
        "page_count": 1,
    }));
    fs::write(&file, manifest.to_string()).unwrap();
    let core = core_of(&home);
    (home, library, core)
}

/// A file to pick, written under `<scratch>/picked/<folder>/<name>`, as text.
fn pick(home: &Home, folder: &str, name: &str, bytes: &[u8]) -> String {
    let dir = home.scratch.dir.path().join("picked").join(folder);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), bytes).unwrap();
    dir.join(name).display().to_string()
}

fn classify(library: &Library, paths: &[&str], subfolder: Option<&str>) -> ClassifyImportArgs {
    ClassifyImportArgs {
        root: library.root(),
        course: COURSE.into(),
        paths: paths.iter().map(|p| p.to_string()).collect(),
        subfolder: subfolder.map(str::to_string),
    }
}

fn import(
    library: &Library,
    paths: &[&str],
    choices: &[(&str, ImportChoice)],
) -> ImportSourcesArgs {
    ImportSourcesArgs {
        root: library.root(),
        course: COURSE.into(),
        paths: paths.iter().map(|p| p.to_string()).collect(),
        subfolder: Some("sources".into()),
        choices: Some(
            choices
                .iter()
                .map(|(path, choice)| (path.to_string(), *choice))
                .collect::<HashMap<_, _>>(),
        ),
    }
}

/// The one call a stand-in CLI gets is the sign-in check Core makes when it starts; neither import
/// function starts a provider CLI.
fn only_the_sign_in_check(home: &Home) {
    let calls = home.cli_calls();
    assert!(
        calls
            .iter()
            .all(|call| call.starts_with("codex login status |")),
        "a provider CLI was started: {calls:?}"
    );
}

fn lecture() -> Vec<ImportLecture> {
    vec![ImportLecture {
        digest_file: DIGEST.into(),
        title: "Lecture".into(),
    }]
}

// --- classify_import ---------------------------------------------------------------------------

#[test]
fn classify_import_answers_a_clash_a_new_file_and_an_unreadable_one_from_the_real_worker() {
    let (home, library, core) = world();
    let same = pick(&home, "same", "notes.pdf", ONE_PAGE);
    let longer = pick(&home, "longer", "notes.pdf", TWO_PAGES);
    let fresh = pick(&home, "fresh", "fresh.pdf", ONE_PAGE);
    let broken = pick(&home, "broken", "notes.pdf", NOT_A_PDF);
    let paths = [
        same.as_str(),
        longer.as_str(),
        fresh.as_str(),
        broken.as_str(),
    ];

    let rows = classify_import(&core, classify(&library, &paths, Some("sources"))).unwrap();

    assert_eq!(rows.len(), 4, "{rows:?}");
    // Rows come back in the order of the picks, each named by the path it was given.
    let given: Vec<&str> = rows.iter().map(|row| row.path.as_str()).collect();
    assert_eq!(given, paths);
    // The same bytes as the stored file.
    assert_eq!(
        rows[0],
        ImportCheck {
            path: same.clone(),
            name: "notes.pdf".into(),
            clash: true,
            status: Some(ImportStatus::Same),
            old_pages: Some(1),
            new_pages: Some(1),
            lectures: lecture(),
            error: None,
        }
    );
    // A longer file of that name: nothing digested can be compared, so it is a different file.
    assert_eq!(
        rows[1],
        ImportCheck {
            path: longer.clone(),
            name: "notes.pdf".into(),
            clash: true,
            status: Some(ImportStatus::Different),
            old_pages: Some(1),
            new_pages: Some(2),
            lectures: lecture(),
            error: None,
        }
    );
    // A name nothing is stored under: no clash, and nothing else to say.
    assert_eq!(
        rows[2],
        ImportCheck {
            path: fresh.clone(),
            name: "fresh.pdf".into(),
            clash: false,
            status: None,
            old_pages: None,
            new_pages: None,
            lectures: Vec::new(),
            error: None,
        }
    );
    // A file the worker can't open: different, with the worker's reason and no page count.
    let row = &rows[3];
    assert_eq!(row.name, "notes.pdf");
    assert!(row.clash, "{row:?}");
    assert_eq!(row.status, Some(ImportStatus::Different));
    assert_eq!((row.old_pages, row.new_pages), (Some(1), None));
    assert_eq!(row.lectures, lecture());
    assert!(
        row.error
            .as_deref()
            .is_some_and(|reason| !reason.is_empty()),
        "{row:?}"
    );

    // The check only reads: the stored file, the library and the picked files are as they were.
    assert_eq!(fs::read(library.root.join(STORED)).unwrap(), ONE_PAGE);
    assert_eq!(fs::read(&longer).unwrap(), TWO_PAGES);
    only_the_sign_in_check(&home);
    core.shutdown();
}

#[test]
fn classify_import_finds_no_clash_for_a_name_stored_in_another_folder() {
    let (home, library, core) = world();
    let pick = pick(&home, "same", "notes.pdf", ONE_PAGE);
    // The class folder itself, where `notes.pdf` is not stored.
    let rows = classify_import(&core, classify(&library, &[pick.as_str()], None)).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(!rows[0].clash, "{:?}", rows[0]);
    assert_eq!(rows[0].status, None);
    assert!(rows[0].lectures.is_empty());
    core.shutdown();
}

/// The worker takes a manifest key apart as a `PurePosixPath`, so several spellings of a key are in
/// one folder for it. Whatever spelling it finds a lecture by, that lecture's digest file has been
/// checked before the worker starts.
#[test]
fn classify_import_checks_the_digest_of_every_key_spelling_the_worker_finds() {
    let (home, library, core) = world();
    let course = library.root.join(COURSE);
    let found = [
        ("plain.pdf", "course/sources/plain.pdf"),
        ("slashes.pdf", "course/sources//slashes.pdf"),
        ("dot.pdf", "course/sources/./dot.pdf"),
        ("inner.pdf", "course/./sources/inner.pdf"),
        ("first.pdf", "./course/sources/first.pdf"),
        ("last.pdf", "course/sources/last.pdf/"),
    ];
    let file = course.join("arbor-course.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    for (name, key) in &found {
        fs::write(course.join(format!("digests/{name}.md")), "# Inside\n").unwrap();
        manifest["records"].as_array_mut().unwrap().push(json!({
            "digest_file": format!("digests/{name}.md"),
            "source_path": key,
            "source_hash": ONE_PAGE_HASH,
            "page_count": 1,
        }));
    }
    fs::write(&file, manifest.to_string()).unwrap();
    let picks: Vec<String> = found
        .iter()
        .map(|(name, _)| pick(&home, "p", name, TWO_PAGES))
        .collect();
    let paths: Vec<&str> = picks.iter().map(String::as_str).collect();

    let rows = classify_import(&core, classify(&library, &paths, Some("sources"))).unwrap();

    let titles: Vec<Vec<&str>> = rows
        .iter()
        .map(|row| row.lectures.iter().map(|l| l.title.as_str()).collect())
        .collect();
    assert_eq!(titles, vec![vec!["Inside"]; found.len()]);

    let outside = home.scratch.dir.path().join("outside.md");
    fs::write(&outside, "# Not yours\n").unwrap();
    for ((name, key), path) in found.iter().zip(&paths) {
        let digest = course.join(format!("digests/{name}.md"));
        fs::remove_file(&digest).unwrap();
        std::os::unix::fs::symlink(&outside, &digest).unwrap();
        let answer = classify_import(&core, classify(&library, &[*path], Some("sources")));
        let error = answer.expect_err(key);
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, "Invalid path"),
            "{key}"
        );
    }
    core.shutdown();
}

#[test]
fn classify_import_refuses_a_pick_that_is_not_a_file_with_the_name_it_was_given() {
    let (home, library, core) = world();
    let dir = home.scratch.dir.path().join("picked").join("a folder");
    fs::create_dir_all(&dir).unwrap();
    let error = classify_import(
        &core,
        classify(&library, &[dir.to_str().unwrap()], Some("sources")),
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(error.message, "Can't read a folder: not a file");
    core.shutdown();
}

// --- the flags file --------------------------------------------------------------------------

/// What the worker is asked to do with the flags: a Python script that imports the worker's own
/// `source_flags` module, and runs one action of this list.
const FLAGS_HELPER: &str = r#"
import json
import sys
from pathlib import Path

from arbor_worker import source_flags as sf


def entry(flags):
    return {
        "auto_name": flags.auto_name,
        "rebuild": flags.rebuild,
        "replace_pending": flags.replace_pending,
    }


action, root = sys.argv[1], Path(sys.argv[2])
if action == "read":
    print(json.dumps({key: entry(value) for key, value in sf.read_all(root).items()}))
elif action == "steps":
    for kind, source, names in json.loads(Path(sys.argv[3]).read_text(encoding="utf-8")):
        if kind == "set":
            sf.update_flags(root, source, set=names)
        else:
            sf.update_flags(root, source, clear=names)
    print("{}")
elif action == "many":
    prefix, count, ready = sys.argv[3], int(sys.argv[4]), Path(sys.argv[5])
    ready.write_text("ready", encoding="utf-8")
    for number in range(count):
        sf.set_flag(root, f"{prefix}{number}", "rebuild")
    print("{}")
elif action == "canonical":
    text = sf.flags_path(root).read_text(encoding="utf-8")
    again = json.dumps(json.loads(text), indent=2, sort_keys=True) + "\n"
    print(json.dumps({"canonical": text == again}))
else:
    raise SystemExit("unknown action " + action)
"#;

/// A bridge whose worker runs [`FLAGS_HELPER`] with the project's own Python, so it reads and
/// writes the flags the way the worker does.
fn flags_worker(scratch: &Scratch) -> PythonBridge {
    let dir = scratch.dir.path().join("flags-helper");
    let helper = write_exec(&dir, "flags.py", FLAGS_HELPER);
    let worker = sh(
        &dir,
        "flags-worker",
        &format!(
            "exec uv run --project '{}' python -I '{}' \"$@\"",
            worker_project().display(),
            helper.display()
        ),
    );
    with_sh_worker(PythonBridge::for_test(&scratch.root), &worker).without_serve()
}

fn ask(worker: &PythonBridge, args: &[&str]) -> Value {
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    worker
        .run_json(&args, PROMPT)
        .unwrap_or_else(|error| panic!("the worker failed on {args:?}: {error:?}"))
}

fn flags(auto_name: bool, rebuild: bool, replace_pending: bool) -> Value {
    json!({"auto_name": auto_name, "rebuild": rebuild, "replace_pending": replace_pending})
}

#[test]
fn the_flags_an_import_sets_are_the_ones_the_worker_reads_and_it_keeps_the_worker_s_own() {
    let (home, library, core) = world();
    let worker = flags_worker(&home.scratch);
    let root = library.root();

    // The worker flags two sources first: Arbor must keep what it did not set.
    let steps = home.scratch.dir.path().join("steps.json");
    fs::write(
        &steps,
        json!([
            ["set", STORED, ["replace_pending"]],
            ["set", "course/sources/other.pdf", ["auto_name"]],
        ])
        .to_string(),
    )
    .unwrap();
    ask(&worker, &["steps", &root, steps.to_str().unwrap()]);

    // Rebuild writes over the stored file and flags it; KeepBoth stores a second file and flags it
    // to be named after its lecture.
    let longer = pick(&home, "longer", "notes.pdf", TWO_PAGES);
    let imported = import_sources(
        &core,
        import(
            &library,
            &[longer.as_str()],
            &[(longer.as_str(), ImportChoice::Rebuild)],
        ),
    )
    .unwrap();
    assert_eq!(imported, vec!["notes.pdf".to_string()]);
    let again = pick(&home, "again", "notes.pdf", NOT_A_PDF);
    let imported = import_sources(
        &core,
        import(
            &library,
            &[again.as_str()],
            &[(again.as_str(), ImportChoice::KeepBoth)],
        ),
    )
    .unwrap();
    assert_eq!(imported, vec!["notes-2.pdf".to_string()]);
    assert_eq!(fs::read(library.root.join(STORED)).unwrap(), TWO_PAGES);

    let read = ask(&worker, &["read", &root]);
    assert_eq!(
        read,
        json!({
            STORED: flags(false, true, true),
            "course/sources/notes-2.pdf": flags(true, false, false),
            "course/sources/other.pdf": flags(true, false, false),
        })
    );
    assert_eq!(
        ask(&worker, &["canonical", &root]),
        json!({"canonical": true})
    );
    only_the_sign_in_check(&home);
    core.shutdown();
}

/// The same changes to a flags file, as the worker's own steps and as closures of Arbor's, with
/// names the format has to escape: non-ASCII, an emoji, DEL and a name with a newline.
fn change_list() -> Vec<(&'static str, &'static str, Vec<&'static str>)> {
    vec![
        ("set", "Biology/week3/notes.pdf", vec!["auto_name"]),
        ("set", "Biology/zeta.docx", vec!["rebuild"]),
        ("set", "Biology/week3/notes.pdf", vec!["replace_pending"]),
        ("set", "Biology/Café é.pdf", vec!["auto_name", "rebuild"]),
        ("set", "Biology/😀 notes.pdf", vec!["rebuild"]),
        ("set", "Biology/del\u{7f}.pdf", vec!["replace_pending"]),
        ("set", "Biology/line\nbreak.pdf", vec!["auto_name"]),
        ("clear", "Biology/zeta.docx", vec!["rebuild"]),
        ("clear", "Biology/Café é.pdf", vec!["rebuild"]),
    ]
}

fn write_steps(world: &World, name: &str, steps: &[(&str, &str, Vec<&str>)]) -> String {
    let path = world.lib.scratch.dir.path().join(name);
    let rows: Vec<Value> = steps
        .iter()
        .map(|(kind, source, names)| json!([kind, source, names]))
        .collect();
    fs::write(&path, Value::Array(rows).to_string()).unwrap();
    path.display().to_string()
}

/// Arbor makes these changes itself.
fn arbor_makes(world: &World, steps: &[(&str, &str, Vec<&str>)]) {
    for (kind, source, names) in steps {
        let value = *kind == "set";
        world.set_flags(source, |flags| {
            for name in names {
                match *name {
                    "auto_name" => flags.auto_name = value,
                    "rebuild" => flags.rebuild = value,
                    "replace_pending" => flags.replace_pending = value,
                    other => panic!("no flag {other}"),
                }
            }
        });
    }
}

/// The worker makes these changes, in one process.
fn worker_makes(world: &World, worker: &PythonBridge, steps: &[(&str, &str, Vec<&str>)]) {
    let file = write_steps(world, "steps.json", steps);
    ask(
        worker,
        &["steps", &world.root().display().to_string(), &file],
    );
}

#[test]
fn arbor_and_the_worker_write_the_same_flags_file_byte_for_byte_in_any_mix() {
    let steps = change_list();
    let (head, tail) = steps.split_at(4);

    // All of it by the worker: the bytes Arbor has to match.
    let by_worker = World::new("by-worker");
    let worker = flags_worker(&by_worker.lib.scratch);
    worker_makes(&by_worker, &worker, &steps);
    let expected = fs::read(by_worker.flags_file()).unwrap();
    assert!(
        expected.starts_with(b"{\n  \""),
        "{}",
        String::from_utf8_lossy(&expected)
    );

    // All of it by Arbor.
    let by_arbor = World::new("by-arbor");
    arbor_makes(&by_arbor, &steps);
    assert_eq!(
        String::from_utf8_lossy(&fs::read(by_arbor.flags_file()).unwrap()),
        String::from_utf8_lossy(&expected),
    );
    // The worker agrees that it is its own format, and reads what Arbor wrote as Arbor does.
    let worker = flags_worker(&by_arbor.lib.scratch);
    let root = by_arbor.root().display().to_string();
    assert_eq!(
        ask(&worker, &["canonical", &root]),
        json!({"canonical": true})
    );
    let read = ask(&worker, &["read", &root]);
    for (source, entry) in read.as_object().unwrap() {
        let seen = by_arbor.flags_of(source);
        assert_eq!(
            *entry,
            flags(seen.auto_name, seen.rebuild, seen.replace_pending),
            "{source}"
        );
    }
    assert_eq!(read.as_object().unwrap().len(), 5, "{read}");

    // Each of the two, then the other: the file is the same whoever wrote which half.
    let arbor_first = World::new("arbor-first");
    let worker = flags_worker(&arbor_first.lib.scratch);
    arbor_makes(&arbor_first, head);
    worker_makes(&arbor_first, &worker, tail);
    assert_eq!(fs::read(arbor_first.flags_file()).unwrap(), expected);

    let worker_first = World::new("worker-first");
    let worker = flags_worker(&worker_first.lib.scratch);
    worker_makes(&worker_first, &worker, head);
    arbor_makes(&worker_first, tail);
    assert_eq!(fs::read(worker_first.flags_file()).unwrap(), expected);
}

#[test]
fn arbor_and_the_worker_changing_the_flags_at_the_same_time_lose_nothing() {
    const EACH: usize = 20;
    let world = World::new("together");
    let worker = flags_worker(&world.lib.scratch);
    let root = world.root().display().to_string();
    let ready = world.lib.scratch.dir.path().join("worker-ready");
    let ready_text = ready.display().to_string();

    // The lock is held while both start, so both wait for it at once and take it in turns.
    let held = world.hold_flags_lock();
    std::thread::scope(|scope| {
        let from_worker = scope.spawn(|| {
            ask(
                &worker,
                &[
                    "many",
                    &root,
                    "from-worker-",
                    &EACH.to_string(),
                    &ready_text,
                ],
            )
        });
        assert!(
            until(WAIT, || ready.exists()),
            "the worker never got as far as its first change"
        );
        let from_arbor = scope.spawn(|| {
            for number in 0..EACH {
                world.set_flags(&format!("from-arbor-{number}"), |flags| {
                    flags.rebuild = true
                });
            }
        });
        drop(held);
        from_arbor.join().unwrap();
        from_worker.join().unwrap();
    });

    let read = ask(&worker, &["read", &root]);
    let read = read.as_object().unwrap();
    assert_eq!(read.len(), 2 * EACH, "{read:?}");
    for number in 0..EACH {
        assert_eq!(
            read[&format!("from-worker-{number}")],
            flags(false, true, false)
        );
        assert_eq!(
            read[&format!("from-arbor-{number}")],
            flags(false, true, false)
        );
        assert!(world.flags_of(&format!("from-worker-{number}")).rebuild);
        assert!(world.flags_of(&format!("from-arbor-{number}")).rebuild);
    }
    assert_eq!(
        ask(&worker, &["canonical", &root]),
        json!({"canonical": true})
    );
}
