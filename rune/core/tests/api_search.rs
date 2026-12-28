//! The search group of `arbor_core::api`, on a scratch library through a started Core: the
//! full-text index and the worker that builds it.

mod api_support;
mod common;
mod core_support;

use std::fs;
use std::path::Path;

use api_support::{link, outside, put, text};
use arbor_core::api::library::{init_arbor_db, InitArborDbArgs};
use arbor_core::api::search::*;
use arbor_core::db::with_connection;
use arbor_core::{ApiError, ErrorKind};
use common::library_in;
use core_support::{Running, Setup};

fn start() -> Running {
    Setup::new().start()
}

/// A library whose database holds `rows` documents of class `Bio`, each with `word` in its body.
fn indexed(run: &Running, rows: usize, word: &str) -> std::path::PathBuf {
    let root = library_in(&run.scratch, "lib");
    init_arbor_db(&run.core, InitArborDbArgs { root: text(&root) }).unwrap();
    with_connection(&root, run.core.log(), |conn| {
        for n in 0..rows {
            conn.execute(
                "INSERT INTO search_index (course, path, kind, title, body, page_range, source_path)
                 VALUES ('Bio', ?1, 'digest', ?2, ?3, NULL, NULL)",
                (
                    format!("Bio/digests/{n:03}.md"),
                    format!("Lecture {n}"),
                    format!("about {word}"),
                ),
            )
            .map_err(|e| ApiError::io(e.to_string()))?;
        }
        Ok(())
    })
    .unwrap();
    root
}

fn find(
    run: &Running,
    root: &Path,
    query: &str,
    limit: Option<u32>,
) -> Result<Vec<SearchHit>, ApiError> {
    find_in(run, &text(root), query, limit)
}

fn find_in(
    run: &Running,
    root: &str,
    query: &str,
    limit: Option<u32>,
) -> Result<Vec<SearchHit>, ApiError> {
    search_knowledge(
        &run.core,
        SearchKnowledgeArgs {
            root: root.into(),
            query: query.into(),
            limit,
        },
    )
}

#[test]
fn a_search_finds_the_documents_with_the_phrase_and_says_where() {
    let run = start();
    let root = indexed(&run, 3, "glycolysis");
    let hits = find(&run, &root, "glycolysis", Some(10)).unwrap();
    assert_eq!(hits.len(), 3);
    assert!(hits.iter().all(|h| h.course == "Bio" && h.kind == "digest"));
    assert!(hits.iter().all(|h| h.path.starts_with("Bio/digests/")));
    assert_eq!(hits[0].item_id, None);
    assert!(find(&run, &root, "nothing like it", None)
        .unwrap()
        .is_empty());
}

#[test]
fn a_search_with_no_limit_gives_twenty_five_and_with_one_gives_that_many() {
    let run = start();
    let root = indexed(&run, 40, "mitosis");
    assert_eq!(DEFAULT_LIMIT, 25);
    assert_eq!(find(&run, &root, "mitosis", None).unwrap().len(), 25);
    assert_eq!(find(&run, &root, "mitosis", Some(7)).unwrap().len(), 7);
    assert_eq!(find(&run, &root, "mitosis", Some(0)).unwrap().len(), 0);
    assert_eq!(
        find(&run, &root, "mitosis", Some(u32::MAX)).unwrap().len(),
        40
    );
}

#[test]
fn an_empty_query_has_no_hits_and_opens_nothing() {
    let run = start();
    let root = run.library("lib");
    for query in ["", "  ", "\"", " \" \" "] {
        assert!(
            find(&run, &root, query, None).unwrap().is_empty(),
            "{query:?}"
        );
    }
    assert!(!root.join(".arbor").exists());
}

#[test]
fn a_search_of_a_library_that_is_not_there_is_not_found_and_makes_nothing() {
    let run = start();
    let missing = run.scratch.dir.path().join("libraries").join("nowhere");
    let error = find(&run, &missing, "x", None).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert_eq!(
        error.message,
        format!("Library folder not found: {}", missing.display())
    );
    let error = find_in(&run, "lib", "x", None).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(!missing.exists());
}

#[test]
fn a_database_that_is_not_a_database_is_an_io_error_with_the_databases_text() {
    let run = start();
    let root = run.library("lib");
    api_support::put(
        &root,
        ".arbor/arbor.db",
        "this is not sqlite at all, but long enough to be read as a header",
    );
    let error = find(&run, &root, "x", None).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(!error.message.is_empty());
}

// --- reindex_knowledge -------------------------------------------------------------------------

fn reindex(run: &Running, root: &Path) -> Result<Reindexed, ApiError> {
    reindex_knowledge(&run.core, ReindexKnowledgeArgs { root: text(root) })
}

fn worker_answering(answer: &str) -> Running {
    Setup::new()
        .with_worker(&format!(
            "echo \"$*\" >> \"$here/calls\"\ncase \"$1\" in reindex) echo '{answer}' ;; esac"
        ))
        .start()
}

#[test]
fn reindex_gives_what_the_worker_counted_and_asks_it_about_this_library_only() {
    let run =
        worker_answering(r#"{"indexed_courses":{"Bio":3,"Chem":1},"documents":4,"extra":true}"#);
    let root = run.library("lib");
    let done = reindex(&run, &root).unwrap();
    assert_eq!(done.documents, 4);
    assert_eq!(done.indexed_courses["Bio"], 3);
    assert_eq!(done.indexed_courses.len(), 2);
    assert_eq!(
        run.calls_to("reindex"),
        [format!("reindex --root {}", root.display())]
    );
    // The index is the worker's to make: the api puts nothing in the library itself.
    assert!(!root.join(".arbor").exists());
}

#[test]
fn reindex_fails_as_invalid_worker_json_when_a_field_the_worker_always_prints_is_missing_or_wrong()
{
    for answer in [
        r#"{}"#,
        r#"{"documents":1}"#,
        r#"{"indexed_courses":{}}"#,
        r#"{"indexed_courses":{"Bio":"3"},"documents":3}"#,
        r#"{"indexed_courses":{},"documents":-1}"#,
        r#"[1]"#,
    ] {
        let run = worker_answering(answer);
        let error = reindex(&run, &run.library("lib")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{answer}");
        assert!(
            error.message.starts_with("invalid worker json: "),
            "{answer}: {error}"
        );
    }
}

#[test]
fn reindex_on_a_library_that_is_not_there_asks_the_worker_nothing() {
    let run = worker_answering(r#"{"indexed_courses":{},"documents":0}"#);
    let missing = run.scratch.dir.path().join("libraries").join("nowhere");
    assert_eq!(
        reindex(&run, &missing).unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert!(run.calls_to("reindex").is_empty());
}

#[test]
fn reindex_asks_the_worker_nothing_when_a_file_it_would_read_leaves_the_library() {
    for (at, to_a_folder) in [
        ("Bio", true),
        ("Bio/digests", true),
        ("Bio/study", true),
        ("Bio/digests/a.md", false),
        // A name that is only an ending: the worker takes it for a lecture too.
        ("Bio/digests/.md", false),
        ("Bio/course.md", false),
        ("Bio/arbor-course.json", false),
        ("Bio/study/flashcards.json", false),
        ("Bio/study/quiz.json", false),
        ("Bio/study/concepts.json", false),
    ] {
        let run = worker_answering(r#"{"indexed_courses":{},"documents":0}"#);
        let root = run.library("lib");
        let outside = outside(&run);
        // What a folder that leaves would give the worker to read.
        for name in ["a.md", "digests/a.md", "flashcards.json"] {
            put(&outside, name, "outside");
        }
        let target = if to_a_folder {
            outside
        } else {
            outside.join("secret.md")
        };
        link(&root, at, &target);
        let error = reindex(&run, &root).unwrap_err();
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Invalid, "Invalid path"),
            "{at}"
        );
        assert!(run.calls_to("reindex").is_empty(), "{at}");
    }
}

#[test]
fn reindex_leaves_a_lecture_folder_that_cannot_be_read_to_the_worker_which_passes_over_it() {
    use std::os::unix::fs::PermissionsExt;
    let run = worker_answering(r#"{"indexed_courses":{"Bio":0},"documents":0}"#);
    let root = run.library("lib");
    put(&root, "Bio/digests/a.md", "# A");
    let digests = root.join("Bio/digests");
    fs::set_permissions(&digests, fs::Permissions::from_mode(0o000)).unwrap();
    let answer = reindex(&run, &root);
    fs::set_permissions(&digests, fs::Permissions::from_mode(0o755)).unwrap();
    answer.unwrap();
    assert_eq!(run.calls_to("reindex").len(), 1);
}

#[test]
fn reindex_goes_on_with_links_that_stay_in_the_library_or_lead_to_nothing() {
    let run = worker_answering(r#"{"indexed_courses":{},"documents":0}"#);
    let root = run.library("lib");
    put(&root, "Chem/digests/a.md", "# A");
    link(&root, "Bio/digests", &root.join("Chem/digests"));
    // The worker does not look into these.
    let outside = outside(&run);
    for skipped in [".git", "_arbor_cache"] {
        link(&root, skipped, &outside);
    }
    link(&root, "Chem/digests/.#a.md", &root.join("nobody@nowhere"));
    reindex(&run, &root).unwrap();
    assert_eq!(run.calls_to("reindex").len(), 1);
}
