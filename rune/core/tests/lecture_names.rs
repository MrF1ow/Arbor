//! The names a lecture gives its source file, ported from the worker (`lecture_rename.py`): each
//! rule on its own, and the whole table against the real worker's answers, which is what makes
//! "exactly" a fact. The real-worker tests run offline under a scratch `HOME` with stand-ins for
//! the provider CLIs, on libraries of the scratch folder.

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use arbor_core::casefold::casefold;
use arbor_core::lecture_names::{
    digest_title, is_decimal_digit, normalize_title, source_file_name, TITLE_MAX,
};
use arbor_core::names::validate_path_component;
use arbor_core::python::PythonBridge;
use common::assert_library_is_scratch;
use common::real::{Home, Library, COURSE};
use serde_json::{json, Value};

const ME: &str = "me@x.org";
const PROMPT: Duration = Duration::from_secs(120);

fn named(title: &str, old: &str) -> Option<String> {
    source_file_name(title, old)
}

#[test]
fn a_title_gives_the_old_extension_and_keeps_a_leading_number() {
    assert_eq!(
        named("Cell Respiration", "lec.txt").as_deref(),
        Some("Cell Respiration.txt")
    );
    assert_eq!(
        named("Intro to Cells", "03 lecture.txt").as_deref(),
        Some("03 Intro to Cells.txt")
    );
    assert_eq!(
        named("Intro", "03-lecture.txt").as_deref(),
        Some("03-Intro.txt")
    );
    assert_eq!(named("Intro", "3_x.txt").as_deref(), Some("3_Intro.txt"));
    assert_eq!(named("Intro", "07.txt").as_deref(), Some("07 Intro.txt"));
    // A title that starts with a number is not given another one.
    assert_eq!(
        named("04 Cells", "03 lec.txt").as_deref(),
        Some("04 Cells.txt")
    );
    // The number may be in any script, and a superscript is no digit.
    assert_eq!(
        named("Intro", "\u{663} lec.txt").as_deref(),
        Some("\u{663} Intro.txt")
    );
    assert_eq!(
        named("\u{661}\u{662} Intro", "03 lec.txt").as_deref(),
        Some("\u{661}\u{662} Intro.txt")
    );
    assert_eq!(
        named("\u{b2}Intro", "03 lec.txt").as_deref(),
        Some("03 \u{b2}Intro.txt")
    );
    assert_eq!(
        named("Intro", "\u{b2} lec.txt").as_deref(),
        Some("Intro.txt")
    );
    // `\s` takes a no-break space for a separator, and keeps it.
    assert_eq!(
        named("Intro", "03\u{a0}lecture.txt").as_deref(),
        Some("03\u{a0}Intro.txt")
    );
}

#[test]
fn what_a_file_system_chokes_on_becomes_a_space_and_the_ends_lose_spaces_and_dots() {
    assert_eq!(
        named("a/b\\c:d*e?f\"g<h>i|j", "lec.txt").as_deref(),
        Some("a b c d e f g h i j.txt")
    );
    assert_eq!(
        named("tab\there\x01ctl\x1fsep\x7fdel", "lec.txt").as_deref(),
        Some("tab here ctl sep del.txt")
    );
    assert_eq!(
        named("  .. Title ..  ", "lec.txt").as_deref(),
        Some("Title.txt")
    );
    assert_eq!(named("Title.", "lec.txt").as_deref(), Some("Title.txt"));
    assert_eq!(named("...", "lec.txt"), None);
    assert_eq!(named("  ", "lec.txt"), None);
    assert_eq!(named("///", "lec.txt"), None);
    // White space of every kind collapses; a zero-width space is none.
    assert_eq!(
        named("a\u{a0}b\u{85}c\u{3000}d\u{2028}e", "lec.txt").as_deref(),
        Some("a b c d e.txt")
    );
    assert_eq!(
        named("a\u{200b}b", "lec.txt").as_deref(),
        Some("a\u{200b}b.txt")
    );
}

#[test]
fn two_dots_in_a_row_make_a_name_the_path_check_refuses_and_the_others_pass_it() {
    let refused = named("Intro... part 2", "lec.txt").unwrap();
    assert_eq!(refused, "Intro... part 2.txt");
    assert!(validate_path_component(&refused, "file name").is_err());
    for title in ["Intro. part 2", "Cells", "a.b.c"] {
        let name = named(title, "lec.txt").unwrap();
        assert!(
            validate_path_component(&name, "file name").is_ok(),
            "{name}"
        );
    }
    // A name that ends in dots has them taken off, so the suffix is not joined to them.
    let trimmed = named("Intro..", "lec.txt").unwrap();
    assert!(validate_path_component(&trimmed, "file name").is_ok());
}

#[test]
fn a_name_is_cut_to_150_characters_and_to_the_bytes_a_file_system_holds() {
    let long = "x".repeat(200);
    assert_eq!(
        named(&long, "lec.txt").unwrap(),
        format!("{}.txt", "x".repeat(150))
    );
    // 243 bytes are left for the stem beside a 4-byte suffix: 81 characters of 3 bytes.
    let cjk = "\u{65e5}".repeat(100);
    assert_eq!(
        named(&cjk, "lec.txt").unwrap(),
        format!("{}.txt", "\u{65e5}".repeat(81))
    );
    // A character is never cut in two: 4-byte emoji leave 60 of them.
    let emoji = "\u{1f600}".repeat(80);
    assert_eq!(
        named(&emoji, "lec.txt").unwrap(),
        format!("{}.txt", "\u{1f600}".repeat(60))
    );
    // A cut can end on a dot or a space, which then goes too.
    let spaced = format!("{} {}", "y".repeat(149), "z");
    assert_eq!(
        named(&spaced, "lec.txt").unwrap(),
        format!("{}.txt", "y".repeat(149))
    );
    // A suffix that leaves no room gives no name.
    let old = format!("lec.{}", "e".repeat(250));
    assert_eq!(named("Title", &old), None);
}

#[test]
fn the_suffix_is_what_pathlib_says_it_is() {
    assert_eq!(named("Title", ".hidden").as_deref(), Some("Title"));
    assert_eq!(
        named("Title", "archive.tar.gz").as_deref(),
        Some("Title.gz")
    );
    // Python 3.14 splits as `os.path.splitext` does: a final dot is a suffix, dots alone are not.
    assert_eq!(named("Title", "lec.").as_deref(), Some("Title."));
    assert_eq!(named("Title", "lec..").as_deref(), Some("Title."));
    assert_eq!(named("Title", "..hidden").as_deref(), Some("Title"));
    assert_eq!(named("Title", "...").as_deref(), Some("Title"));
    assert_eq!(named("Title", ".hidden.").as_deref(), Some("Title."));
    assert_eq!(named("Title", "lec").as_deref(), Some("Title"));
    assert_eq!(
        named("Title", "03.lec.txt").as_deref(),
        Some("03.Title.txt")
    );
}

#[test]
fn names_that_differ_only_in_unicode_form_stay_as_they_are() {
    let composed = "Caf\u{e9}";
    let decomposed = "Cafe\u{301}";
    assert_eq!(named(composed, "lec.txt").as_deref(), Some("Caf\u{e9}.txt"));
    assert_eq!(
        named(decomposed, "lec.txt").as_deref(),
        Some("Cafe\u{301}.txt")
    );
}

#[test]
fn a_digests_title_is_its_first_heading_after_page_marker_comments() {
    assert_eq!(digest_title("# Cells\n\nBody\n").as_deref(), Some("Cells"));
    assert_eq!(
        digest_title("<!-- page 1 -->\n\n  <!-- page 2 -->\n#   Cells  \nBody").as_deref(),
        Some("Cells")
    );
    assert_eq!(
        digest_title("# Cells\r\n\r\nBody\r\n").as_deref(),
        Some("Cells")
    );
    assert_eq!(digest_title("# Cells\rBody").as_deref(), Some("Cells"));
    // The first line that is no comment decides.
    assert_eq!(digest_title("Intro\n# Cells\n"), None);
    assert_eq!(digest_title("## Cells\n# Real\n"), None);
    assert_eq!(digest_title("#Cells\n"), None);
    assert_eq!(digest_title("# \n# Cells\n"), None);
    assert_eq!(digest_title("#\n"), None);
    assert_eq!(digest_title(""), None);
    assert_eq!(digest_title("<!-- only -->\n"), None);
    assert_eq!(digest_title("\u{feff}# Cells\n"), None);
    assert_eq!(
        digest_title("\u{1f}# Cells\u{1f}\n").as_deref(),
        Some("Cells")
    );
}

#[test]
fn a_typed_title_is_cleaned_as_the_worker_cleans_it() {
    assert_eq!(
        normalize_title("  Cells   and\t\tOrgans  "),
        Ok("Cells and Organs".to_string())
    );
    assert_eq!(normalize_title("a\u{1f}b"), Ok("a b".to_string()));
    assert_eq!(normalize_title("a\u{85}b\u{a0}c"), Ok("a b c".to_string()));
    assert_eq!(normalize_title(""), Err("The title can't be empty."));
    assert_eq!(
        normalize_title(" \t\n \u{1f}"),
        Err("The title can't be empty.")
    );
    assert_eq!(normalize_title("bell\u{7}"), Err("Invalid title"));
    assert_eq!(normalize_title("del\u{7f}"), Err("Invalid title"));
    assert_eq!(normalize_title("c1\u{80}"), Err("Invalid title"));
    assert!(normalize_title(&"x".repeat(TITLE_MAX)).is_ok());
    assert_eq!(
        normalize_title(&"x".repeat(TITLE_MAX + 1)),
        Err("Keep the title under 120 characters.")
    );
    // The limit counts characters, not bytes.
    assert!(normalize_title(&"\u{65e5}".repeat(TITLE_MAX)).is_ok());
    // White space is collapsed before it is counted.
    let spaced = format!("{}{}", "x ".repeat(59), "x");
    assert_eq!(spaced.len(), 119);
    assert!(normalize_title(&format!("  {}    ", spaced)).is_ok());
}

#[test]
fn the_decimal_digits_are_runs_of_ten_and_no_other_number() {
    for digit in ['0', '9', '\u{663}', '\u{ff13}', '\u{966}', '\u{1d7d8}'] {
        assert!(is_decimal_digit(digit), "{digit:?}");
    }
    for other in [
        'a', ' ', '\u{b2}', '\u{bd}', '\u{2167}', '\u{2460}', '\u{3007}',
    ] {
        assert!(!is_decimal_digit(other), "{other:?}");
    }
    // Every decimal digit is a number to Rust too; and Rust's other numbers are not all digits.
    let digits = (0..=0x10ffff_u32)
        .filter_map(char::from_u32)
        .filter(|c| is_decimal_digit(*c))
        .collect::<Vec<_>>();
    // 69 runs of ten, one of twenty and one of fifty.
    assert_eq!(digits.len(), 760);
    assert!(digits.iter().all(|c| c.is_numeric()));
}

// --- the worker's own answers ---------------------------------------------------------------

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
}

fn world() -> (Home, Library, PythonBridge) {
    let home = Home::new();
    let library = home.library();
    assert_library_is_scratch(&home.scratch, &library.root);
    git(&library.root, &["config", "user.email", ME]);
    git(&library.root, &["config", "user.name", "T"]);
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    (home, library, bridge)
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| part.to_string()).collect()
}

/// Each row is what a digest holds and what its source is called now. `apply-auto-names` of the
/// real worker names them all in one run, one source to a folder so no two share a name.
fn auto_name_table() -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut row = |markdown: &str, old: &str| rows.push((markdown.to_string(), old.to_string()));
    row("# Cell Respiration\n", "lec.txt");
    row("# Intro... part 2\n", "lec.txt");
    row("# Intro to Cells\n", "03 lecture.txt");
    row("# Intro\n", "03-lecture.txt");
    row("# Intro\n", "3_x.txt");
    row("# Intro\n", "07.txt");
    row("# 04 Cells\n", "03 lec.txt");
    row("# Intro\n", "\u{663} lec.txt");
    row("# Intro\n", "\u{ff13}-lec.txt");
    row("# \u{661}\u{662} Intro\n", "03 lec.txt");
    row("# \u{b2}Intro\n", "03 lec.txt");
    row("# Intro\n", "\u{b2} lec.txt");
    row("# Intro\n", "03\u{a0}lecture.txt");
    row("# a/b\\c:d*e?f\"g<h>i|j\n", "lec.txt");
    row("# tab\there\x01ctl\x1fsep\x7fdel\n", "lec.txt");
    row("# .. Title ..\n", "lec.txt");
    row("# Title.\n", "lec.txt");
    row("# ...\n", "lec.txt");
    row("# a\u{a0}b\u{85}c\u{3000}d\u{2028}e\n", "lec.txt");
    row("# a\u{200b}b\n", "lec.txt");
    row(&format!("# {}\n", "x".repeat(200)), "lec.txt");
    row(&format!("# {}\n", "\u{65e5}".repeat(100)), "lec.txt");
    row(&format!("# {}\n", "\u{1f600}".repeat(80)), "lec.txt");
    row(&format!("# {} z\n", "y".repeat(149)), "lec.txt");
    row("# Title\n", ".hidden");
    row("# Title\n", "archive.tar.gz");
    row("# Title\n", "lec.");
    row("# Title\n", "lec..");
    row("# Title\n", "a.b.");
    row("# Title\n", "..hidden");
    row("# Title\n", ".hidden.");
    row("# Title\n", "lec");
    row("# Title\n", "03.lec.txt");
    row("# Caf\u{e9}\n", "lec.txt");
    row("# Cafe\u{301}\n", "lec.txt");
    row("<!-- page 1 -->\n\n# Cells\n", "lec.txt");
    row("# Cells\r\n\r\nBody\r\n", "lec.txt");
    row("# Cells\rBody\n", "lec.txt");
    row("Intro\n# Cells\n", "lec.txt");
    row("## Cells\n", "lec.txt");
    row("#Cells\n", "lec.txt");
    row("# \n", "lec.txt");
    row("\u{feff}# Cells\n", "lec.txt");
    row("\x1f# Cells\x1f\n", "lec.txt");
    row("# LEC\n", "lec.txt");
    rows
}

#[test]
fn every_name_in_the_table_is_the_one_the_real_worker_gives() {
    let (_home, library, bridge) = world();
    let root = &library.root;
    let rows = auto_name_table();
    let mut records = Vec::new();
    let mut flags = serde_json::Map::new();
    for (at, (markdown, old)) in rows.iter().enumerate() {
        let source = format!("{COURSE}/s{at:02}/{old}");
        let digest = format!("digests/d{at:02}.md");
        fs::create_dir_all(root.join(&source).parent().unwrap()).unwrap();
        fs::write(root.join(&source), format!("source {at}\n")).unwrap();
        fs::write(root.join(COURSE).join(&digest), markdown).unwrap();
        records.push(json!({"digest_file": digest, "source_path": source}));
        flags.insert(
            source,
            json!({"auto_name": true, "rebuild": false, "replace_pending": false}),
        );
    }
    fs::write(
        root.join(COURSE).join("arbor-course.json"),
        json!({"version": 1, "records": records}).to_string(),
    )
    .unwrap();
    let local = root.join(format!(".arbor/users/{ME}/local"));
    fs::create_dir_all(&local).unwrap();
    fs::write(
        local.join("source-flags.json"),
        Value::Object(flags).to_string(),
    )
    .unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "table"]);

    let moves = bridge
        .run_json(
            &args(&["apply-auto-names", "--root", &library.root()]),
            PROMPT,
        )
        .expect("the worker names the table");

    let moves = moves.as_array().expect("a list of moves");
    for (at, (markdown, old)) in rows.iter().enumerate() {
        let from = format!("{COURSE}/s{at:02}/{old}");
        let ours = digest_title(markdown).and_then(|title| source_file_name(&title, old));
        let theirs = moves
            .iter()
            .find(|moved| moved["from"] == from.as_str())
            .map(|moved| moved["to"].as_str().unwrap().to_string());
        match (ours, theirs) {
            (Some(ours), Some(theirs)) => assert_eq!(
                theirs,
                format!("{COURSE}/s{at:02}/{ours}"),
                "row {at}: {markdown:?} for {old:?}"
            ),
            (None, None) => {}
            // The source already has that name, with the case of its letters aside.
            (Some(ours), None) => assert_eq!(
                casefold(&ours),
                casefold(old),
                "row {at}: only we named {markdown:?} for {old:?}"
            ),
            (None, Some(theirs)) => {
                panic!("row {at}: only the worker named {markdown:?} for {old:?}: {theirs}")
            }
        }
    }
}

#[test]
fn every_title_in_the_table_is_cleaned_as_the_real_worker_cleans_it() {
    let (_home, library, bridge) = world();
    let root = library.root();
    let table = [
        "  Cells   and\t\tOrgans  ",
        "a\u{1f}b",
        "a\u{85}b\u{a0}c\u{3000}d",
        "bell\u{7}",
        "del\u{7f}",
        "c1\u{80}",
        "   ",
        "\u{200b}zero",
        &"x".repeat(TITLE_MAX),
        &"x".repeat(TITLE_MAX + 1),
        &"\u{65e5}".repeat(TITLE_MAX),
        &"\u{65e5}".repeat(TITLE_MAX + 1),
        "  ---dash",
        "Caf\u{e9} Cafe\u{301}",
    ];
    for title in table {
        let ours = normalize_title(title);
        let theirs = bridge.run_json(
            &args(&[
                "rename-lecture",
                "--root",
                &root,
                "--course",
                COURSE,
                "--digest",
                "digests/x.md",
                &format!("--title={title}"),
                "--keep-source-name",
            ]),
            PROMPT,
        );
        match (ours, theirs) {
            (Ok(ours), Ok(done)) => assert_eq!(done["title"], ours.as_str(), "{title:?}"),
            (Err(text), Err(error)) => {
                assert!(error.message.contains(text), "{title:?}: {error:?}")
            }
            (ours, theirs) => panic!("{title:?}: we {ours:?}, the worker {theirs:?}"),
        }
    }
}
