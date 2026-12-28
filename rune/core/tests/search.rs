//! Search over a library's index: the phrase rules, the snippets, and what the awkward queries do.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use arbor_core::db::{db_path, with_connection};
use arbor_core::search::{plain_snippet, search_documents, SearchHit};
use arbor_core::{ApiError, ErrorKind, LogWriter};
use common::fds::open_descriptors_of;
use common::{capture_log, library_in, Scratch};

type Row<'a> = (&'a str, &'a str, &'a str, &'a str, &'a str);

/// A library in a scratch folder, with its database made.
struct Lib {
    _scratch: Scratch,
    root: PathBuf,
    log: Arc<LogWriter>,
}

impl Lib {
    fn new(name: &str) -> Lib {
        let scratch = Scratch::new();
        let root = library_in(&scratch, name);
        let log = capture_log().0;
        with_connection(&root, &log, |_| Ok(())).unwrap();
        Lib {
            _scratch: scratch,
            root,
            log,
        }
    }

    fn insert(&self, row: Row) {
        with_connection(&self.root, &self.log, |conn| {
                conn.execute(
                    "INSERT INTO search_index (course, path, kind, title, body, page_range, source_path)
                     VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)",
                    row,
                )
                .map(|_| ())
                .map_err(|e| ApiError::io(e.to_string()))
            })
            .unwrap();
    }

    fn search(&self, query: &str) -> Vec<SearchHit> {
        search_documents(&self.root, &self.log, query, 10).unwrap()
    }
}

#[test]
fn a_word_finds_its_other_forms() {
    let lib = Lib::new("stems");
    lib.insert((
        "Bio",
        "Bio/digests/a.md",
        "digest",
        "Title",
        "we were running",
    ));
    assert_eq!(lib.search("run").len(), 1);
    assert_eq!(lib.search("walk").len(), 0);
}

#[test]
fn search_finds_card_by_front_only_term_with_item_id() {
    let lib = Lib::new("card");
    lib.insert((
        "Bio",
        "Bio/study/flashcards.json#fc_test",
        "card",
        "Zorbamax",
        "Zorbamax rare back",
    ));
    let hits = lib.search("Zorbamax");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, "card");
    assert_eq!(hits[0].item_id.as_deref(), Some("fc_test"));
}

#[test]
fn search_ignores_metadata_columns_for_query() {
    let lib = Lib::new("meta");
    lib.insert((
        "Bio",
        "Bio/study/flashcards.json#fc_x",
        "card",
        "Harmless title",
        "Harmless body text",
    ));
    assert!(lib.search("Bio").is_empty());
    assert!(lib.search("card").is_empty());
}

#[test]
fn multi_word_query_ignores_metadata_in_either_order() {
    let lib = Lib::new("multi");
    lib.insert((
        "Helix",
        "Helix/study/concepts.json#c_one",
        "concept",
        "Light reactions",
        "Plain summary",
    ));
    for query in [
        "light concept",
        "concept light",
        "light Helix",
        "Helix light",
        "light study",
        "study light",
    ] {
        assert!(lib.search(query).is_empty(), "{query} matched metadata");
    }
    assert_eq!(lib.search("light reactions").len(), 1);
}

#[test]
fn item_id_only_for_study_rows_not_hash_in_class_name() {
    let lib = Lib::new("hash");
    lib.insert((
        "C# Basics",
        "C# Basics/digests/intro.md",
        "digest",
        "Intro",
        "Pointers galore",
    ));
    lib.insert((
        "C# Basics",
        "C# Basics/study/flashcards.json#fc_ptr",
        "card",
        "Pointers",
        "Pointers back",
    ));
    let hits = lib.search("pointers");
    assert_eq!(hits.len(), 2);
    let digest = hits.iter().find(|h| h.kind == "digest").unwrap();
    assert_eq!(digest.item_id, None);
    let card = hits.iter().find(|h| h.kind == "card").unwrap();
    assert_eq!(card.item_id.as_deref(), Some("fc_ptr"));
}

#[test]
fn empty_query_returns_no_hits() {
    let lib = Lib::new("empty");
    assert!(lib.search("   ").is_empty());
}

#[test]
fn search_on_a_deleted_library_root_errors_and_leaves_it_absent() {
    let scratch = Scratch::new();
    let root = scratch.dir.path().join("libraries").join("gone");
    let err = search_documents(&root, &capture_log().0, "mitosis", 10).unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);
    assert!(
        err.message.starts_with("Library folder not found:"),
        "unexpected error: {err}"
    );
    assert!(!root.exists(), "search must not recreate the library root");
}

#[test]
fn multi_word_query_matches_only_the_exact_phrase() {
    let lib = Lib::new("phrase");
    lib.insert((
        "Neph",
        "Neph/digests/a.md",
        "digest",
        "Glomerulopathies",
        "Minimal change disease causes nephrotic syndrome in kids.",
    ));
    lib.insert((
        "Psych",
        "Psych/digests/b.md",
        "digest",
        "Stages of change",
        "A minimal sign of change shows the disease is not the issue.",
    ));
    let hits = lib.search("minimal change disease");
    assert_eq!(hits.len(), 1, "words apart must not match");
    assert_eq!(hits[0].course, "Neph");
    assert_eq!(
        lib.search("Minimal Change Disease").len(),
        1,
        "case-insensitive"
    );
}

#[test]
fn quotes_and_extra_spaces_do_not_change_the_phrase() {
    let lib = Lib::new("quotes");
    lib.insert((
        "Neph",
        "Neph/digests/a.md",
        "digest",
        "Glomerulopathies",
        "Minimal change disease causes nephrotic syndrome.",
    ));
    for query in [
        "  minimal   change disease ",
        "\"minimal change disease\"",
        "minimal \"change\" disease",
        "minimal\tchange\ndisease",
    ] {
        assert_eq!(lib.search(query).len(), 1, "{query:?}");
    }
}

/// A quote can't end the phrase and add FTS syntax of its own: `x" OR "y` is searched as the
/// three words, not as `x` or `y`.
#[test]
fn a_quote_cannot_end_the_phrase_and_add_syntax() {
    let lib = Lib::new("injection");
    lib.insert((
        "Bio",
        "Bio/digests/a.md",
        "digest",
        "Other",
        "only the word other here",
    ));
    assert!(lib.search("needle\" OR \"other").is_empty());
    assert!(lib.search("\" OR other OR \"").is_empty());
    assert_eq!(lib.search("other").len(), 1);
}

/// A query with no word in it has no hits before the library is looked at, so a library that is
/// not there answers with none instead of an error, as it always has.
#[test]
fn an_empty_query_on_a_missing_library_is_no_hits_not_an_error() {
    let scratch = Scratch::new();
    let root = scratch.dir.path().join("libraries").join("never-made");
    assert!(search_documents(&root, &capture_log().0, " \" ", 10)
        .unwrap()
        .is_empty());
    assert!(!root.exists());
}

#[test]
fn query_of_only_quotes_returns_no_hits() {
    let lib = Lib::new("onlyquotes");
    assert!(lib.search(" \"\" \" ").is_empty());
}

#[test]
fn fts_syntax_characters_cannot_break_the_match() {
    let lib = Lib::new("syntax");
    lib.insert((
        "Bio",
        "Bio/digests/a.md",
        "digest",
        "Syntax",
        "Plain body about a and b.",
    ));
    for query in [
        "\"a*b\" -c:d",
        "a* ^b",
        "NEAR(a b)",
        "(a OR",
        "title:x",
        "---",
        "* -",
    ] {
        assert!(
            search_documents(&lib.root, &lib.log, query, 10).is_ok(),
            "{query:?} broke MATCH"
        );
    }
}

#[test]
fn hyphenated_phrase_matches_adjacent_tokens() {
    let lib = Lib::new("hyphen");
    lib.insert((
        "Cardio",
        "Cardio/digests/a.md",
        "digest",
        "Heart failure",
        "An ACE-inhibitor lowers afterload.",
    ));
    assert_eq!(lib.search("ACE-inhibitor").len(), 1);
    assert_eq!(lib.search("ace inhibitor").len(), 1);
    assert!(lib.search("inhibitor ace").is_empty());
}

#[test]
fn snippets_are_plain_text() {
    let lib = Lib::new("snippet");
    lib.insert((
        "Neph",
        "Neph/digests/a.md",
        "digest",
        "Glomerulopathies",
        "## Overview\n\n- **Minimal change disease** is the top cause of [nephrotic syndrome](https://x.test/n) in kids.",
    ));
    let hits = lib.search("minimal change disease");
    assert_eq!(hits.len(), 1);
    let snippet = &hits[0].snippet;
    for bad in ["#", "**", "](", "- "] {
        assert!(!snippet.contains(bad), "{bad:?} left in {snippet:?}");
    }
    assert!(
        snippet.contains("Minimal change disease is the top cause of nephrotic syndrome in kids"),
        "{snippet:?}"
    );
}

#[test]
fn plain_snippet_strips_markdown() {
    assert_eq!(plain_snippet("# Heading"), "Heading");
    assert_eq!(plain_snippet("### Deep heading ###"), "Deep heading");
    assert_eq!(
        plain_snippet("a **bold** and *em* and _under_ and `code`"),
        "a bold and em and under and code"
    );
    assert_eq!(
        plain_snippet("- one\n* two\n1. three\n12. four"),
        "one two three four"
    );
    assert_eq!(
        plain_snippet("see [the docs](https://x.test/a_b) now"),
        "see the docs now"
    );
    assert_eq!(
        plain_snippet("![a figure](img/x.png) caption"),
        "a figure caption"
    );
    assert_eq!(
        plain_snippet("  many \n\n  spaces\t here  "),
        "many spaces here"
    );
    assert_eq!(
        plain_snippet("snake_case_name stays"),
        "snake_case_name stays"
    );
    assert_eq!(plain_snippet("2 * 3 = 6"), "2 3 = 6");
    assert_eq!(plain_snippet("…tail of [link](u"), "…tail of [link](u");
    assert_eq!(plain_snippet(""), "");
}

#[test]
fn plain_snippet_keeps_prose_arrows() {
    assert_eq!(
        plain_snippet("ACE inhibitor --> lower BP"),
        "ACE inhibitor --> lower BP"
    );
    assert_eq!(plain_snippet("…pages:1-6 --> Next topic"), "Next topic");
    assert_eq!(
        plain_snippet("a --> b <!-- arbor-pages:1-2 --> c"),
        "a --> b c"
    );
}

#[test]
fn plain_snippet_drops_tables_and_page_marker_comments() {
    // Real shapes from the digests and index rows.
    assert_eq!(
        plain_snippet("| Degree | Extent | Treatment | | --- | --- | --- |"),
        "Degree Extent Treatment"
    );
    assert_eq!(
        plain_snippet("first line of care … <!-- /arbor-pages:1-2 -->"),
        "first line of care …"
    );
    assert_eq!(
        plain_snippet("a <!-- arbor-pages:3 --> b <!-- /arbor-pages:3 --> c"),
        "a b c"
    );
    // The snippet window can end mid-comment or start mid-comment.
    assert_eq!(plain_snippet("tail of text <!-- arbor-pa"), "tail of text");
    assert_eq!(plain_snippet("… -->\nnext page text"), "next page text");
    // Whole tables, aligned separators included.
    assert_eq!(
        plain_snippet("| a | b |\n| :--- | ---: |\n| c | d |\n|:---:|---|"),
        "a b c d"
    );
    assert_eq!(plain_snippet("x | y"), "x y");
    // Plain text without those shapes is untouched.
    assert_eq!(plain_snippet("a - b -- c"), "a - b -- c");
}

// --- what the awkward queries do ------------------------------------------------------------

/// A library with one row for every kind of text the table below looks for.
fn awkward_library() -> Lib {
    let lib = Lib::new("awkward");
    for (course, title, body) in [
        ("Bio", "AND", "the word AND is a plain word here"),
        ("Bio", "Near", "NEAR is also only a word"),
        (
            "Bio",
            "Star",
            "a star * and a minus - and a caret ^ and a colon : in one line",
        ),
        ("Bio", "Arabic", "مرحبا بالعالم يا صديقي"),
        ("Bio", "Hebrew", "שלום עולם גדול"),
        ("Bio", "Japanese", "日本語の文章です"),
        ("Bio", "Accents", "Café crème brûlée à la façon"),
        ("Bio", "Emoji", "party 🎉 time 🙂 now"),
        ("Bio", "Long", &format!("{} end", "x".repeat(5000))),
    ] {
        lib.insert((
            course,
            &format!("Bio/digests/{title}.md"),
            "digest",
            title,
            body,
        ));
    }
    lib
}

#[test]
fn awkward_queries_give_hits_or_none_and_never_a_syntax_error() {
    let lib = awkward_library();
    // (query, how many hits it has)
    let table: Vec<(String, usize)> = vec![
        ("".into(), 0),
        ("   ".into(), 0),
        ("\"".into(), 0),
        ("\"\"\"".into(), 0),
        (" \" \" ".into(), 0),
        ("AND".into(), 2),
        ("and".into(), 2),
        ("NEAR".into(), 1),
        ("NEAR(a b)".into(), 0),
        ("*".into(), 0),
        ("-".into(), 0),
        ("^".into(), 0),
        (":".into(), 0),
        ("star * and a minus".into(), 1),
        ("a OR b".into(), 0),
        ("title:AND".into(), 0),
        ("x".repeat(5000), 1),
        ("x".repeat(100_000), 0),
        ("مرحبا بالعالم".into(), 1),
        ("بالعالم".into(), 1),
        ("שלום עולם".into(), 1),
        ("日本語の文章です".into(), 1),
        ("cafe creme".into(), 1),
        ("Café".into(), 1),
        ("🎉".into(), 0),
        ("party 🎉 time".into(), 1),
        ("'; DROP TABLE jobs; --".into(), 0),
        ("%".into(), 0),
        ("\\".into(), 0),
    ];
    for (query, expected) in table {
        let shown: String = query.chars().take(40).collect();
        let hits = search_documents(&lib.root, &lib.log, &query, 10)
            .unwrap_or_else(|e| panic!("{shown:?} ({} bytes) gave an error: {e}", query.len()));
        assert_eq!(hits.len(), expected, "{shown:?} ({} bytes)", query.len());
    }
    // The table above ran against a library that still has its tables.
    assert_eq!(lib.search("AND").len(), 2);
}

/// A NUL byte is not white space, so it stays in the phrase, and FTS5 reads it as the end of the
/// query text and answers "unterminated string". v0.6.3 builds the same phrase and gives the same
/// error, so it is kept: the one query text that is a syntax error.
#[test]
fn a_nul_in_the_query_is_the_same_search_engine_error_as_before() {
    let lib = awkward_library();
    for query in ["\0", "a\0b", "word \0"] {
        let err = search_documents(&lib.root, &lib.log, query, 10).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Io, "{query:?}");
        assert_eq!(err.message, "unterminated string", "{query:?}");
    }
    // The connection is still good for the next search.
    assert_eq!(lib.search("AND").len(), 2);
}

#[test]
fn a_search_has_its_own_connection_and_leaves_none_open_even_when_the_library_is_deleted_after() {
    let lib = Lib::new("no-connection-kept");
    lib.insert((
        "Bio",
        "Bio/digests/a.md",
        "digest",
        "Mitosis",
        "Cells divide.",
    ));
    for _ in 0..3 {
        assert_eq!(lib.search("mitosis").len(), 1);
        assert_eq!(open_descriptors_of(&db_path(&lib.root)), 0);
    }
    // The connection of a search is in WAL with the 5 s busy timeout, like every other call.
    with_connection(&lib.root, &lib.log, |conn| {
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        let ms: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!((mode.as_str(), ms), ("wal", 5000));
        Ok(())
    })
    .unwrap();
    // A library removed from Settings has nothing open, with its folder there or not.
    fs::remove_dir_all(&lib.root).unwrap();
    let err = search_documents(&lib.root, &lib.log, "mitosis", 10).unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);
    assert_eq!(open_descriptors_of(&db_path(&lib.root)), 0);
}

#[test]
fn the_limit_is_the_callers() {
    let lib = Lib::new("limit");
    for n in 0..30 {
        lib.insert((
            "Bio",
            &format!("Bio/digests/{n}.md"),
            "digest",
            "Mitosis",
            &format!("Mitosis note number {n}"),
        ));
    }
    for (limit, expected) in [(0u32, 0usize), (1, 1), (7, 7), (20, 20), (500, 30)] {
        let hits = search_documents(&lib.root, &lib.log, "mitosis", limit).unwrap();
        assert_eq!(hits.len(), expected, "limit {limit}");
    }
}

/// Snippets are cut at 48 tokens with `…` as the marker, and the window may begin or end inside
/// a page-marker comment. None of it may panic or leave a marker behind.
#[test]
fn snippets_cut_off_in_the_middle_of_markers_come_out_clean() {
    let lib = Lib::new("cutoff");
    let filler = "word ".repeat(60);
    let body = format!(
        "<!-- arbor-pages:1-2 -->\n{filler}needle here <!-- /arbor-pages:1-2 -->\n{filler}\n| a | b |\n| --- | --- |\n| needle | é |\n{filler}"
    );
    lib.insert(("Bio", "Bio/digests/c.md", "digest", "Cut", &body));
    let hits = lib.search("needle");
    assert_eq!(hits.len(), 1);
    let snippet = &hits[0].snippet;
    assert!(snippet.contains("needle"), "{snippet:?}");
    for bad in ["<!--", "-->", "| ---", "arbor-pages"] {
        assert!(!snippet.contains(bad), "{bad:?} left in {snippet:?}");
    }
}

/// `plain_snippet` slices its text at positions it found with `find` or counted in single-byte
/// characters, so no cut falls inside a character. Every text made of up to four of these
/// fragments, which mix the markers it looks for with characters of two to four bytes, goes
/// through it; a slice inside a character would panic.
#[test]
fn plain_snippet_never_cuts_inside_a_character() {
    let pieces = [
        "…", "é", "日", "🙂", "<!--", "-->", " --> ", "[", "](", ")", "![", "#", "# ", "|", " | ",
        "---", ":", "\n", " ", "*", "_", "1", ". ", "- ", "pages", "ab",
    ];
    let mut tried = 0usize;
    for a in 0..pieces.len() {
        for b in 0..=pieces.len() {
            for c in 0..=pieces.len() {
                for d in 0..=pieces.len() {
                    let text: String = [a, b, c, d]
                        .iter()
                        .filter_map(|i| pieces.get(*i))
                        .copied()
                        .collect();
                    let _ = plain_snippet(&text);
                    tried += 1;
                }
            }
        }
    }
    assert!(tried > 400_000, "{tried}");
}

// --- the database and what is wrong with it ------------------------------------------------

#[test]
fn a_corrupt_database_is_an_io_error_with_the_databases_text() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "corrupt");
    fs::create_dir(root.join(".arbor")).unwrap();
    fs::write(
        db_path(&root),
        "not a database, only text that is long enough to be read as a header by SQLite....",
    )
    .unwrap();
    let err = search_documents(&root, &capture_log().0, "mitosis", 10).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Io);
    assert_eq!(err.message, "file is not a database");
}

#[test]
fn a_search_that_fails_inside_the_query_is_an_io_error_with_the_databases_text() {
    // The index table is damaged on purpose, so the search fails inside the query rather than at
    // open: its text is SQLite's, and the kind is Io.
    let lib = Lib::new("damaged");
    with_connection(&lib.root, &lib.log, |c| {
        c.execute_batch("DROP TABLE search_index; CREATE TABLE search_index (x)")
            .map_err(|e| ApiError::io(e.to_string()))
    })
    .unwrap();
    let err = search_documents(&lib.root, &lib.log, "mitosis", 10).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Io);
    assert!(!err.message.is_empty());
}

/// A stand-in that holds an exclusive lock on a database in rollback-journal mode until told to
/// let go; it writes to `locked` once it holds the lock.
const HOLDS_AN_EXCLUSIVE_LOCK: &str = r#"
import os, sqlite3, sys
root, locked, release = sys.argv[1:4]
os.makedirs(root + "/.arbor", exist_ok=True)
conn = sqlite3.connect(root + "/.arbor/arbor.db", isolation_level=None)
conn.execute("CREATE TABLE IF NOT EXISTS t (x)")
conn.execute("BEGIN EXCLUSIVE")
fd = os.open(locked, os.O_WRONLY)
os.write(fd, b"x")
os.close(fd)
fd = os.open(release, os.O_RDONLY)
os.read(fd, 1)
os.close(fd)
conn.execute("ROLLBACK")
print("released")
"#;

/// A database another process keeps locked past the wait fails the search as `Io`, with the
/// text SQLite gives. This one takes as long as the busy timeout, twice.
#[test]
fn a_locked_database_is_an_io_error_after_the_busy_wait() {
    use arbor_core::process::{run, Command, RunOptions};
    use common::standin::{python, Fifo};
    use std::time::Duration;
    let scratch = Scratch::new();
    let root = library_in(&scratch, "locked");
    let script = python(
        &scratch.dir.path().join("bin"),
        "lock.py",
        HOLDS_AN_EXCLUSIVE_LOCK,
    );
    let locked = Fifo::new(scratch.dir.path(), "locked");
    let release = Fifo::new(scratch.dir.path(), "release");
    let holder = {
        let (root, locked, release) = (
            root.clone(),
            locked.path().to_path_buf(),
            release.path().to_path_buf(),
        );
        std::thread::spawn(move || {
            run(
                Command::new(&script).arg(&root).arg(&locked).arg(&release),
                RunOptions::new().deadline(Duration::from_secs(120)),
            )
        })
    };
    locked.wait(Duration::from_secs(30));
    let err = search_documents(&root, &capture_log().0, "mitosis", 10).unwrap_err();
    release.signal(Duration::from_secs(30));
    holder.join().unwrap().expect("the stand-in runs");
    assert_eq!(err.kind, ErrorKind::Io);
    assert_eq!(err.message, "database is locked");
}

#[test]
fn a_search_hit_serialises_without_an_absent_item_id() {
    let hit = SearchHit {
        course: "c".into(),
        path: "p".into(),
        kind: "digest".into(),
        title: "t".into(),
        snippet: "s".into(),
        page_range: None,
        source_path: None,
        item_id: None,
    };
    let json = serde_json::to_value(&hit).unwrap();
    assert!(json.get("item_id").is_none());
    assert!(json.get("page_range").is_some_and(|v| v.is_null()));
}
