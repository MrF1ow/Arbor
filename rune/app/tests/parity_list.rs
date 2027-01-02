//! `rune/PARITY.md` against the v0.6.3 UI inventory and the tests that exist.
//!
//! `judge` judges one `PARITY.md` text against one inventory text; `parity_forms_table` feeds it synthetic
//! text and `the_real_files_pass` feeds it the files of this workspace. `fn_names_table` covers how a proof
//! name is matched to a function.

#[path = "parity_list/judge.rs"]
mod judge;

use judge::{fn_names, judge};
use std::collections::HashSet;
use std::path::Path;

/// The scene names a proof may name. A phase that adds a scene adds its name (and its `-dark` twin) here.
const SCENES: &[&str] = &[
    "shell",
    "shell-dark",
    "shell-narrow",
    "shell-narrow-dark",
    "shell-log-open",
    "shell-status-menu",
    "search-open",
    "search-open-dark",
    "start-error",
    "today",
    "today-dark",
    "today-library-menu",
    "today-library-menu-dark",
    "first-run",
    "first-run-dark",
    "settings-error",
    "class-read",
    "class-read-dark",
    "class-overview",
    "class-overview-dark",
    "class-selection",
    "class-narrow",
    "rename-lecture",
    "jobs",
    "jobs-dark",
    "update-review",
    "update-review-replace",
    "same-name",
    "same-name-replace",
    "build-full",
    "sync-conflict",
    "sync-conflict-banner",
    "flashcards",
    "flashcards-dark",
    "flashcards-flipped",
    "flashcards-flipped-dark",
    "quiz",
    "quiz-dark",
    "quiz-answered",
    "quiz-answered-dark",
    "no-deck",
    "no-deck-dark",
    "ask",
    "ask-dark",
    "ask-library",
    "ask-library-dark",
    "ask-streaming",
    "ask-streaming-dark",
    "ask-slash",
    "ask-dictation",
    "ask-rename",
    "map",
    "map-dark",
    "map-empty",
    "map-empty-dark",
    "map-highlighted",
];

const INVENTORY: &str = "# Inventory\nProse with a number, 3. not an item.\n\n\
## U1 Screens\n1. Today.\n2. First run.\n\n\
## U2 Actions\n1. Top bar.\n2. Sidebar.\n10. Lecture column.\n32. Not ported: the update pill.\n\n\
## U3 Keys\n1. Global.\n6. Others: range box Enter; dialogs Esc.\n\n\
## U4 Storage\nNo numbered items here.\n";

const HEADER: &str = "| id | item | phase | proof |\n|---|---|---|---|\n";

/// Rows that cover the inventory above: every ported id, U3.6 by a sub-row.
const FULL: [&str; 8] = [
    "| U1.1 | Today | P5 | pending |",
    "| U1.2 | First run | P5 | pending |",
    "| U2.1 | Top bar | P4 | pending |",
    "| U2.2 | Sidebar | P5 | pending |",
    "| U2.10 | Lecture column | P6 | pending |",
    "| U3.1 | Global | P4 | pending |",
    "| U3.6.1 | Range box | P7 | pending |",
    "| U3.6.2 | Dialogs Esc | P5 | pending |",
];

fn table(rows: &[String]) -> String {
    format!("# Parity\nSome prose.\n\n{HEADER}{}\n", rows.join("\n"))
}

fn full_with(extra: &[&str]) -> Vec<String> {
    FULL.iter()
        .chain(extra)
        .map(|row| row.to_string())
        .collect()
}

fn full_without(id: &str) -> Vec<String> {
    let start = format!("| {id} |");
    FULL.iter()
        .filter(|row| !row.starts_with(&start))
        .map(|row| row.to_string())
        .collect()
}

fn full_replacing(id: &str, row: &str) -> Vec<String> {
    let mut rows = full_without(id);
    rows.push(row.to_string());
    rows
}

#[test]
fn parity_forms_table() {
    let fns: HashSet<String> = ["existing_fn", "other_fn"]
        .iter()
        .map(|n| n.to_string())
        .collect();
    let scenes = ["today", "today-dark"];
    // (case, the PARITY.md text, a text the single violation must contain; None means it passes)
    let cases: Vec<(&str, String, Option<&str>)> = vec![
        ("every row pending", table(&full_with(&[])), None),
        (
            "a sub-row covers its item",
            table(&full_replacing(
                "U2.2",
                "| U2.2.1 | Sidebar, one action | P5 | pending |",
            )),
            None,
        ),
        (
            "a row and its sub-rows",
            table(&full_with(&[
                "| U2.1.1 | One action | P4 | pending |",
                "| U2.1.2 | Another | P4 | pending |",
            ])),
            None,
        ),
        (
            "a proof naming a function",
            table(&full_replacing(
                "U2.1",
                "| U2.1 | Top bar | P4 | existing_fn |",
            )),
            None,
        ),
        (
            "a proof naming a scene",
            table(&full_replacing(
                "U2.1",
                "| U2.1 | Top bar | P4 | today-dark |",
            )),
            None,
        ),
        (
            "a proof naming several, all there",
            table(&full_replacing(
                "U2.1",
                "| U2.1 | Top bar | P4 | existing_fn, today, other_fn |",
            )),
            None,
        ),
        (
            "an id with no row",
            table(&full_without("U2.2")),
            Some("U2.2: no row"),
        ),
        (
            "U2.10 does not cover U2.1",
            table(&full_without("U2.1")),
            Some("U2.1: no row"),
        ),
        (
            "a U3.6 key with no sub-row",
            table(&full_without("U3.6.1")),
            Some("U3.6.1: no row"),
        ),
        (
            "the last U3.6 key with no sub-row",
            table(&full_without("U3.6.2")),
            Some("U3.6.2: no row"),
        ),
        (
            "a sub-row past the inventory's keys",
            table(&full_with(&["| U3.6.3 | A third key | P9 | pending |"])),
            None,
        ),
        (
            "a sub-row of another item does not cover",
            table(&full_replacing(
                "U3.6.1",
                "| U3.1.1 | Global, one key | P4 | pending |",
            )),
            Some("U3.6.1: no row"),
        ),
        (
            "a row whose id is not in the inventory",
            table(&full_with(&["| U9.9 | Nothing | P4 | pending |"])),
            Some("not in the inventory"),
        ),
        (
            "a sub-row of an item not in the inventory",
            table(&full_with(&["| U2.5.1 | Nothing | P4 | pending |"])),
            Some("not in the inventory"),
        ),
        (
            "a row for a not-ported item",
            table(&full_with(&["| U2.32 | The update pill | P4 | pending |"])),
            Some("not ported"),
        ),
        (
            "a duplicate id",
            table(&full_with(&["| U2.1 | Top bar again | P4 | pending |"])),
            Some("duplicate"),
        ),
        (
            "an id with a trailing dot",
            table(&full_with(&["| U2.1. | Top bar | P4 | pending |"])),
            Some("malformed id"),
        ),
        (
            "an id with a letter in it",
            table(&full_with(&["| U2.1x | Top bar | P4 | pending |"])),
            Some("malformed id"),
        ),
        (
            "an id with no item number",
            table(&full_with(&["| U2 | Actions | P4 | pending |"])),
            Some("malformed id"),
        ),
        (
            "an empty phase",
            table(&full_replacing("U2.1", "| U2.1 | Top bar |  | pending |")),
            Some("phase"),
        ),
        (
            "a phase with no P",
            table(&full_replacing("U2.1", "| U2.1 | Top bar | 4 | pending |")),
            Some("phase"),
        ),
        (
            "a phase with no number",
            table(&full_replacing("U2.1", "| U2.1 | Top bar | P | pending |")),
            Some("phase"),
        ),
        (
            "an empty proof",
            table(&full_replacing("U2.1", "| U2.1 | Top bar | P4 |  |")),
            Some("malformed proof"),
        ),
        (
            "pending next to a name",
            table(&full_replacing(
                "U2.1",
                "| U2.1 | Top bar | P4 | pending, existing_fn |",
            )),
            Some("malformed proof"),
        ),
        (
            "a proof that is not a name",
            table(&full_replacing(
                "U2.1",
                "| U2.1 | Top bar | P4 | two words |",
            )),
            Some("malformed proof"),
        ),
        (
            "a proof naming nothing",
            table(&full_replacing(
                "U2.1",
                "| U2.1 | Top bar | P4 | ghost_fn |",
            )),
            Some("ghost_fn"),
        ),
        (
            "one of several names naming nothing",
            table(&full_replacing(
                "U2.1",
                "| U2.1 | Top bar | P4 | existing_fn, ghost_fn |",
            )),
            Some("ghost_fn"),
        ),
        (
            "a proof that is a part of a function name",
            table(&full_replacing(
                "U2.1",
                "| U2.1 | Top bar | P4 | existing |",
            )),
            Some("existing"),
        ),
        (
            "a scene's dark twin that is not listed",
            table(&full_replacing(
                "U2.1",
                "| U2.1 | Top bar | P4 | settings-dark |",
            )),
            Some("settings-dark"),
        ),
        (
            "a row with too few cells",
            table(&full_with(&["| U2.3 | Sidebar state | P4 |"])),
            Some("cells"),
        ),
        (
            "a row with too many cells",
            table(&full_with(&[
                "| U2.3 | Sidebar state | P4 | pending | extra |",
            ])),
            Some("cells"),
        ),
        (
            "a row after a blank line",
            format!("{}\n| U2.1 | Top bar | P4 | ghost_fn |\n", table(&full_with(&[]))),
            Some("outside the table"),
        ),
        (
            "an indented row after a blank line",
            format!("{}\n    | U2.1 | Top bar | P4 | ghost_fn |\n", table(&full_with(&[]))),
            Some("outside the table"),
        ),
        (
            "a row under another heading",
            format!(
                "{}\n## Cards\n\n| U2.1.1 | Flip | P8 | ghost_fn |\n",
                table(&full_with(&[]))
            ),
            Some("outside the table"),
        ),
        (
            "a row above the table",
            format!("| U2.1 | Top bar | P4 | ghost_fn |\n{}", table(&full_with(&[]))),
            Some("outside the table"),
        ),
        (
            "a row inside a comment",
            format!(
                "{}\n<!--\n| U2.1.1 | Flip | P8 | ghost_fn |\n-->\n",
                table(&full_with(&[]))
            ),
            Some("outside the table"),
        ),
        (
            "a second table header",
            format!("{}\n## Cards\n\n{HEADER}", table(&full_with(&[]))),
            Some("second table header"),
        ),
        (
            "an indented second table header",
            format!("{}\n  | id | item | phase | proof |\n", table(&full_with(&[]))),
            Some("second table header"),
        ),
        (
            "prose that mentions an id is not a row",
            format!("{}\nSee U2.1 and | U2.1 | in the text.\n", table(&full_with(&[]))),
            None,
        ),
        (
            "a data row where the rule line goes",
            format!(
                "# Parity\n| id | item | phase | proof |\n{}\n",
                FULL.join("\n")
            ),
            Some("rule line"),
        ),
        (
            "no rule line at all",
            "# Parity\n| id | item | phase | proof |\n".to_string(),
            Some("rule line"),
        ),
        (
            "a rule line with the wrong cells",
            "# Parity\n| id | item | phase | proof |\n|---|---|\n| U2.1 | Top bar | P4 | pending |\n"
                .to_string(),
            Some("rule line"),
        ),
        (
            "an aligned rule line",
            format!(
                "| id | item | phase | proof |\n|:---|---:|:---:|---|\n{}\n",
                FULL.join("\n")
            ),
            None,
        ),
        ("a table with no rows", table(&[]), Some("no rows")),
        (
            "no table at all",
            "# Parity\nNo table here.\n".to_string(),
            Some("table header"),
        ),
        (
            "a header out of order",
            format!(
                "| id | item | proof | phase |\n|---|---|---|---|\n{}\n",
                FULL.join("\n")
            ),
            Some("table header"),
        ),
    ];
    let mut wrong = Vec::new();
    for (case, parity, expect) in &cases {
        let got = judge(INVENTORY, parity, &fns, &scenes);
        match expect {
            None if !got.is_empty() => wrong.push(format!("{case}: refused: {got:?}")),
            Some(text) if got.len() != 1 || !got[0].contains(text) => wrong.push(format!(
                "{case}: wanted one violation about {text:?}, got {got:?}"
            )),
            _ => {}
        }
    }
    // an inventory that yields no ids would let a table pass that covers nothing
    let empty = judge(
        "# Inventory\nNothing numbered.\n",
        &table(&[]),
        &fns,
        &scenes,
    );
    if empty.len() != 1 || !empty[0].contains("no numbered items") {
        wrong.push(format!("an inventory with no items: {empty:?}"));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn every_u3_6_key_needs_its_own_row() {
    let fns = HashSet::new();
    let none = Vec::<String>::new();
    // a plain U3.6 row stands in for no key
    let plain = full_replacing("U3.6.1", "| U3.6 | Others | P7 | pending |");
    let plain: Vec<String> = plain
        .into_iter()
        .filter(|row| !row.starts_with("| U3.6.2 |"))
        .collect();
    let got = judge(INVENTORY, &table(&plain), &fns, &[]);
    assert_eq!(got, ["U3.6.1: no row", "U3.6.2: no row"]);
    // every key missing but the first
    let got = judge(INVENTORY, &table(&full_without("U3.6.2")), &fns, &[]);
    assert_eq!(got, ["U3.6.2: no row"]);
    // the count comes from the inventory line: three keys want three sub-rows
    let three = INVENTORY.replace("dialogs Esc.", "dialogs Esc; base URL Enter.");
    let got = judge(&three, &table(&full_with(&[])), &fns, &[]);
    assert_eq!(got, ["U3.6.3: no row"]);
    let got = judge(
        &three,
        &table(&full_with(&["| U3.6.3 | Base URL | P11 | pending |"])),
        &fns,
        &[],
    );
    assert_eq!(got, none);
}

#[test]
fn fn_names_table() {
    // (case, Rust source, the names it defines)
    let cases: Vec<(&str, &str, Vec<&str>)> = vec![
        ("a plain function", "fn real() {}", vec!["real"]),
        (
            "modifiers and digits",
            "pub(crate) async fn a_b2(x: u8) {}",
            vec!["a_b2"],
        ),
        (
            "a test function",
            "#[test]\nfn it_works() {}",
            vec!["it_works"],
        ),
        (
            "two on one line",
            "fn one() {} fn two() {}",
            vec!["one", "two"],
        ),
        (
            "a trait method with no body",
            "trait T { fn method(&self); }",
            vec!["method"],
        ),
        (
            "a lifetime is not a char literal",
            "fn f<'a>(x: &'a str) {}",
            vec!["f"],
        ),
        (
            "a quote char does not open a string",
            "let c = '\"'; fn real() {}",
            vec!["real"],
        ),
        (
            "an escaped quote char",
            "let c = '\\\"'; fn real() {}",
            vec!["real"],
        ),
        (
            "an escaped char literal",
            "let c = '\\''; fn real() {}",
            vec!["real"],
        ),
        (
            "a line comment",
            "// fn ghost() {}\nfn real() {}",
            vec!["real"],
        ),
        (
            "a doc comment",
            "/// fn ghost()\nfn real() {}",
            vec!["real"],
        ),
        (
            "a block comment",
            "/* fn ghost() {} */ fn real() {}",
            vec!["real"],
        ),
        (
            "a nested block comment",
            "/* /* inner */ fn ghost() {} */ fn real() {}",
            vec!["real"],
        ),
        (
            "a string",
            "let s = \"fn ghost()\"; fn real() {}",
            vec!["real"],
        ),
        (
            "a string with an escaped quote",
            "let s = \"a\\\" fn ghost()\"; fn real() {}",
            vec!["real"],
        ),
        (
            "a raw string with a quote inside",
            "let s = r#\"a \" fn ghost() \"#; fn real() {}",
            vec!["real"],
        ),
        (
            "a raw string that ends at a backslash",
            "let s = r\"\\\"; fn real() {}",
            vec!["real"],
        ),
        (
            "a byte string",
            "let s = b\"fn ghost()\"; fn real() {}",
            vec!["real"],
        ),
        ("a call", "ghost(); let _ = real_call();", vec![]),
        (
            "a function pointer type",
            "let f: fn(u8) -> u8 = g;",
            vec![],
        ),
        ("fn inside another word", "let xfn ghost = 1;", vec![]),
        (
            "a name that only starts with fn",
            "fn_ghost(); fn real() {}",
            vec!["real"],
        ),
    ];
    let mut wrong = Vec::new();
    for (case, source, expect) in &cases {
        let got = fn_names(source);
        if got != *expect {
            wrong.push(format!("{case}: wanted {expect:?}, got {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// How many keys the inventory's U3.6 line lists: its `;` parts.
fn inventory_keys(inventory: &str) -> usize {
    inventory
        .lines()
        .find_map(|l| l.strip_prefix("6. Others:"))
        .map_or(0, |keys| keys.split(';').count())
}

/// Every `.rs` file under `dir`, leaving out folders named `target` and dot folders (a build or a
/// checkout is not source).
fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "target" && !name.starts_with('.') {
                rust_files(&path, out);
            }
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

#[test]
fn the_real_files_pass() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let inventory = std::fs::read_to_string(root.join("docs/ui-inventory.md")).unwrap();
    let parity = std::fs::read_to_string(root.join("PARITY.md")).unwrap();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut fns = HashSet::new();
    for file in &files {
        fns.extend(fn_names(&std::fs::read_to_string(file).unwrap()));
    }
    assert!(
        fns.contains("the_real_files_pass") && fns.contains("fn_names_table"),
        "the walk did not find this file's own functions: {} files",
        files.len()
    );
    let violations = judge(&inventory, &parity, &fns, SCENES);
    assert!(violations.is_empty(), "{}", violations.join("\n"));
    // the same files, broken in memory, are refused: a row deleted, and a proof naming nothing
    let rows: Vec<&str> = parity
        .lines()
        .filter(|l| !l.starts_with("| U2.10 |"))
        .collect();
    let got = judge(&inventory, &rows.join("\n"), &fns, SCENES);
    assert_eq!(got, vec!["U2.10: no row".to_string()]);
    // U3.6 keys deleted but the first, the inventory's other keys all there
    let keys = inventory_keys(&inventory);
    assert!(keys >= 2, "U3.6 lists {keys} keys");
    let rows: Vec<&str> = parity
        .lines()
        .filter(|l| !(2..=keys).any(|k| l.starts_with(&format!("| U3.6.{k} |"))))
        .collect();
    let got = judge(&inventory, &rows.join("\n"), &fns, SCENES);
    let wanted: Vec<String> = (2..=keys).map(|k| format!("U3.6.{k}: no row")).collect();
    assert_eq!(got, wanted);
    // a row outside the table and a table with no rule line are refused
    let outside = format!("{parity}\n| U2.1 | Top bar | P4 | no_such_test_anywhere |\n");
    let got = judge(&inventory, &outside, &fns, SCENES);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].contains("outside the table"), "{got:?}");
    let no_rule = parity.replacen("|---|---|---|---|\n", "", 1);
    let got = judge(&inventory, &no_rule, &fns, SCENES);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].contains("rule line"), "{got:?}");
    let made_up = parity.replacen("| pending |", "| no_such_test_anywhere |", 1);
    let got = judge(&inventory, &made_up, &fns, SCENES);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        got[0].contains("no_such_test_anywhere matches no fn"),
        "{got:?}"
    );
}

/// Each row of the logic Core owns (U5.2, U5.3, U5.4 and U5.8) has a proof, not `pending`. How many
/// other rows are filled is not held: a screen's rows are filled when its tests exist.
#[test]
fn each_row_of_the_logic_core_owns_has_a_proof() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let parity = std::fs::read_to_string(root.join("PARITY.md")).unwrap();
    let owned = ["U5.2.", "U5.3.", "U5.4.", "U5.8."];
    let mut filled = 0;
    for line in parity.lines().filter(|l| l.starts_with("| U")) {
        let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
        let (id, proof) = (cells[0], cells[3]);
        if owned.iter().any(|prefix| id.starts_with(prefix)) {
            assert_ne!(
                proof, "pending",
                "{id} is the logic Core owns and has no proof"
            );
            filled += 1;
        }
    }
    for prefix in owned {
        assert!(
            parity
                .lines()
                .any(|line| line.starts_with(&format!("| {prefix}"))),
            "{prefix}: no sub-row"
        );
    }
    assert!(filled > 0, "no row of the logic Core owns was found");
}

/// What the port does differently from v0.6.3 is written down once each, in lines that begin
/// `A known difference from v0.6.3`: naming a refused lecture, the folder opener, a class made in
/// a library that is gone, a study file whose fields are not of the types the app reads, and the
/// words for a provider the app does not know.
#[test]
fn the_known_differences_from_v063_are_each_written_down() {
    let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../PARITY.md"))
        .unwrap();
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let known = flat.matches("**A known difference from v0.6.3**").count();
    assert_eq!(known, 5, "the lines of known differences");
    for said in [
        "when naming a lecture is refused",
        "\"open folder\" waits for the system's program",
        "\"Library folder not found: <path>\"",
        "a study file whose fields are not of the types the app reads is an error",
        "\"Unknown provider: x\", where v0.6.3 showed \"unknown provider: 'x'\"",
    ] {
        assert!(flat.contains(said), "PARITY.md says nothing like: {said}");
    }
}
