//! The app's own tests must never reach the owner's settings, Keychain, provider accounts or
//! libraries. `core/tests/isolation.rs`, `library_scratch.rs` and `real_home.rs` keep that for the
//! tests of `arbor-core` by reading `core/` only; this file says the same rules for all test code
//! of the app: every file under `app/tests/` and what stands under `#[cfg(test)]` in `app/src/`.
//!
//! The rules, each a scan of code (comments and the insides of strings are blanked, as the scans
//! of core read them):
//!
//! * A test starts no `Core`, and fills no `CoreConfig`, `AppDirs` or worker bridge
//!   (`PythonBridge`) itself: the one way is `core_support::Setup`, which puts every folder in a
//!   scratch folder, the keys in memory and the worker's place taken by a stand-in.
//! * A test starts only the programs of [`MAY_START`] (by a literal), its own executable and the app
//!   (with a headless flag); a shell by its literal path only in the files of
//!   [`MAY_START_A_SHELL`], and a program that is not a literal only in the files of
//!   [`MAY_START_A_COMPUTED_PROGRAM`]. It names no command line that starts a provider's program or
//!   the Keychain's tool, and no other way to start a program. A file that may start a shell by its
//!   path hands it no script of its own (`-c`), and in a file that may start a computed program no
//!   literal handed on after `-c` names one of them (or `open`) as any word, or a `~`.
//! * A test builds no `KeychainStore` (outside an `#[ignore]`d test and `tests/keychain.rs`), names
//!   no `keyring` entry, and asks no login shell.
//! * A test names no way to a home folder: `home_dir`, `getpwuid`, `NSHomeDirectory`, the crates and
//!   types that give the folders of a home, `/Users`, `/home`, `~`, `~/…`, the Keychain's folders,
//!   the variable that carries the real home to the scratch initialiser, or the variable `HOME` (see
//!   [`MAY_NAME_HOME`]); it walks no environment and reads no variable by a name that is not written out.
//! * A test makes a library only with `api_support::library` or `Setup::with_library` (which go
//!   through `library_in`), or in a `tempfile` folder, and names no library under the home or the
//!   temp folders of the system.
//! * Test code is what stands under any `cfg` that names `test` (`all(test, …)`, `any(test, …)`, an
//!   inner `#![cfg(test)]`), and the file of a module declared under one (`#[cfg(test)] mod x;`, with
//!   or without `#[path]`) is read whole, with the modules it declares in turn.
//! * `main.rs` includes `core/tests/common` under `cfg(test)`: that gives the test program a
//!   scratch `HOME` before any test runs.
//!
//! Each rule is shown on planted text, never on a test that breaks it.

#[path = "../../core/tests/common/source.rs"]
mod source;

use std::collections::BTreeSet;
use std::ops::Range;

use source::{
    code_only, first_argument, identifier, names_a_core_start, statement_before, string_literals,
    use_paths, word_positions,
};

/// The test files that name the variable `HOME`, and why. Each sets it for a program it starts,
/// to a scratch folder; none uses the value of its own.
const MAY_NAME_HOME: [(&str, &str); 4] = [
    (
        "app/tests/common/mod.rs",
        "starts `arbor-rune` with a scratch `HOME` and no other variable of the test run",
    ),
    (
        "app/tests/cli.rs",
        "checks that child's `HOME` is the scratch one, and reads its own only to show it differs",
    ),
    (
        "app/tests/bundle.rs",
        "runs `bundle.sh` with `HOME` set to a folder of its scratch tree",
    ),
    (
        "app/tests/live_run_doc.rs",
        "runs the live-run steps with `HOME` set to a folder of its scratch tree",
    ),
];

/// The programs a test may start by a literal name: system tools, by their absolute paths. Nothing
/// else is named in a `Command::new`: not a provider's program, the Keychain's tool, a shell (see
/// [`MAY_START_A_SHELL`]), or anything that opens a window or asks the system.
const MAY_START: [&str; 6] = [
    "/bin/chmod",
    "/bin/kill",
    "/bin/sleep",
    "/bin/ps",
    "/usr/bin/mkfifo",
    "/bin/cat",
];

/// The shell a test file of [`MAY_START_A_SHELL`] may start by its literal path.
const SHELL: &str = "/bin/bash";

/// The test files that start [`SHELL`] by a literal, and why. A shell runs whatever line it is
/// given, so the scan cannot tell from the program what a test starts with it: these files run a
/// script of the repository and hand the shell none of their own, so `-c` stands in none of them.
/// In those of [`MAY_START_A_COMPUTED_PROGRAM`] every literal handed on as the script after `-c` is
/// read word by word (see [`SHELL_SCRIPT_WORDS`]), and names no home by `~`.
const MAY_START_A_SHELL: [(&str, &str); 1] = [(
    "app/tests/ci_checks.rs",
    "runs `scripts/ci-test.sh`, the CI test step, with an empty environment, a scratch `TMPDIR` \
     and a stand-in for `cargo` first on `PATH`",
)];

/// The names that no literal handed to a program as a script may hold as a word: the programs
/// whose names, at the start of a command line, are refused, and `open`, which starts an app.
const SHELL_SCRIPT_WORDS: [&str; 7] = [
    "claude",
    "codex",
    "grok",
    SECURITY,
    "osascript",
    "tccutil",
    "open",
];

/// The test files that start a program whose name is not a literal, and why. Anywhere else a
/// program is a literal of [`MAY_START`], the test's own executable (`current_exe()`) or the app
/// (`env!` of the variable cargo sets for the app's executable).
const MAY_START_A_COMPUTED_PROGRAM: [(&str, &str); 2] = [
    (
        "app/tests/live_run_doc.rs",
        "runs the steps of the live-run document in the shell it is given (bash or zsh), with an \
         empty environment, a scratch `HOME` and a `PATH` of system folders and its own stand-in",
    ),
    (
        "app/tests/bundle.rs",
        "runs `bundle.sh`, by its path in its scratch tree, with an empty environment, a scratch \
         `HOME` and stand-in tools first on `PATH`",
    ),
];

/// The test files that may start the app and name no headless flag themselves: the one helper
/// returns the command, and every test that runs it is read for a flag.
const MAY_START_THE_APP_FOR_CALLERS: [(&str, &str); 1] = [(
    "app/tests/common/mod.rs",
    "returns `arbor-rune` with a scratch `HOME`; each test that runs it adds the flags",
)];

/// The variable cargo sets for the app's executable, written in two parts so that no file that
/// looks for it finds it here.
const APP_VARIABLE: &str = concat!("CARGO_BIN", "_EXE_");

/// The flags that make `arbor-rune` run with no window.
const HEADLESS_FLAGS: [&str; 3] = ["--snap", "--script", "--tree"];

/// The test files that walk every variable of the environment, and why.
const MAY_WALK_THE_ENVIRONMENT: [(&str, &str); 2] = [
    (
        "app/tests/common/mod.rs",
        "removes each variable of the test run that the program it starts is not to keep",
    ),
    (
        "app/tests/cli.rs",
        "checks that no variable of the test run is left for that program",
    ),
];

/// The path literals that stand in a test file and are no way to a home, and why.
const MAY_NAME_A_PATH: [(&str, &str, &str); 2] = [
    (
        "app/tests/bundle.rs",
        "~",
        "a folder name made under its scratch tree, never expanded",
    ),
    (
        "app/tests/pins/checker.rs",
        "~",
        "the operator of a version requirement in a manifest, not a path",
    ),
];

/// The literals that start with a provider's program name and are a sentence, not a command, and
/// why.
const MAY_BE_A_SENTENCE: [(&str, &str, &str); 1] = [(
    "app/tests/live_run_doc.rs",
    "claude is not installed",
    "a line the document's steps print, which the test looks for in their output",
)];

/// The name of the Keychain's tool, written in two parts so that the check that no source runs it
/// finds no literal of it here.
const SECURITY: &str = concat!("secu", "rity");
const SECURITY_PROGRAM: &str = concat!("starts the program \"secu", "rity\"");
const SECURITY_PROGRAM_BY_PATH: &str = concat!("starts the program \"/usr/bin/secu", "rity\"");
const SECURITY_COMMAND_LINE: &str = concat!("has a command line that starts secu", "rity");

/// The programs whose names, at the start of a command line in a literal, would start a provider's
/// program or ask the system.
const COMMAND_LINE_PROGRAMS: [&str; 6] =
    ["claude", "codex", "grok", SECURITY, "osascript", "tccutil"];

/// Other ways, besides a `Command`, to start a program.
const OTHER_WAYS_TO_START: [&str; 9] = [
    "posix_spawn",
    "posix_spawnp",
    "execv",
    "execve",
    "execvp",
    "execl",
    "execle",
    "execlp",
    "vfork",
];

/// The one file that may build `KeychainStore`: it holds samples of the forms it refuses.
const KEYCHAIN_SCAN: &str = "app/tests/keychain.rs";

/// The one file that names the Keychain's crate. Its test build opens nothing, and its tests name
/// the crate's error values and the type its panicking twin returns, never a call that opens one.
const KEYCHAIN_ADAPTER: &str = "app/src/keychain.rs";

/// The name of the variable that carries the real home to the scratch initialiser, written in two
/// parts so that no scan for it finds it here.
const REAL_HOME_NAME: &str = concat!("ARBOR_TEST_", "REAL_HOME");

/// This file: the texts it plants spell what the rules look for in literals, so its literals are
/// not read. Its code is.
const THIS_FILE: &str = "app/tests/test_isolation.rs";

/// One piece of test code: its code (as [`code_only`] gives it) and its text as written, which
/// have the same byte positions.
struct Chunk {
    code: String,
    text: String,
}

/// Whether `path` (under `rune/`) is a file that is test code as a whole.
fn is_test_file(path: &str) -> bool {
    path.starts_with("app/tests/")
}

/// Whether a `cfg` predicate (white space taken out) holds in a test build, or in a build that is
/// a test build among others: `test` is named, and not under a `not(…)`. `all(test, unix)` and
/// `any(test, …)` count: their items are compiled for a test.
fn predicate_names_test(predicate: &str) -> bool {
    let chars: Vec<char> = predicate.chars().collect();
    let (mut groups, mut negated) = (Vec::<bool>::new(), false);
    let mut i = 0;
    while i < chars.len() {
        if is_word(chars[i]) {
            let start = i;
            while i < chars.len() && is_word(chars[i]) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            match chars.get(i) {
                Some('(') => {
                    negated ^= word == "not";
                    groups.push(negated);
                    i += 1;
                }
                Some('=') => {}
                _ if word == "test" && !negated => return true,
                _ => {}
            }
        } else {
            if chars[i] == ')' {
                groups.pop();
                negated = groups.last().copied().unwrap_or(false);
            }
            i += 1;
        }
    }
    false
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The end of the item an outer attribute at `start` marks: its closing brace, or its `;`.
fn item_end(code: &str, start: usize) -> usize {
    let (mut parens, mut braces, mut opened) = (0usize, 0usize, false);
    for (offset, c) in code[start + 1..].char_indices() {
        let at = start + 1 + offset;
        match c {
            '(' | '[' => parens += 1,
            ')' | ']' => parens = parens.saturating_sub(1),
            ';' if parens == 0 && braces == 0 => return at + 1,
            '{' => {
                braces += 1;
                opened = true;
            }
            '}' => {
                braces = braces.saturating_sub(1);
                if opened && braces == 0 {
                    return at + 1;
                }
            }
            _ => {}
        }
    }
    code.len()
}

/// The braces an inner attribute at `at` belongs to, or the whole file when it stands outside any.
fn enclosing_block(code: &str, at: usize) -> Range<usize> {
    let mut depth = 0usize;
    let open = code[..at].char_indices().rev().find_map(|(i, c)| match c {
        '}' => {
            depth += 1;
            None
        }
        '{' if depth == 0 => Some(i),
        '{' => {
            depth -= 1;
            None
        }
        _ => None,
    });
    let Some(open) = open else {
        return 0..code.len();
    };
    let mut depth = 0usize;
    for (offset, c) in code[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return open..open + offset + 1;
                }
            }
            _ => {}
        }
    }
    open..code.len()
}

/// The spans of `code` that are test code by their `cfg`: from an outer attribute to the end of the
/// item it marks, and the whole of what an inner attribute (`#![cfg(test)]`) stands in. Any
/// spelling of the attribute counts, white space and all. With `exact`, only the predicate `test`
/// itself does, and not `all(test, …)` or `any(test, …)`.
fn cfg_spans(code: &str, exact: bool) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut from = 0;
    while let Some(found) = code[from..].find('#') {
        let start = from + found;
        let after = code[start + 1..].trim_start();
        let inner = after.starts_with('!');
        let after = if inner {
            after[1..].trim_start()
        } else {
            after
        };
        if !after.starts_with('[') {
            from = start + 1;
            continue;
        }
        let open = code.len() - after.len();
        let mut depth = 0usize;
        let close = code[open..].char_indices().find_map(|(offset, c)| match c {
            '[' => {
                depth += 1;
                None
            }
            ']' => {
                depth -= 1;
                (depth == 0).then_some(open + offset)
            }
            _ => None,
        });
        let Some(close) = close else {
            break;
        };
        let attribute: String = code[open + 1..close].split_whitespace().collect();
        let is_test = attribute
            .strip_prefix("cfg(")
            .and_then(|rest| rest.strip_suffix(')'))
            .is_some_and(|predicate| {
                if exact {
                    predicate == "test"
                } else {
                    predicate_names_test(predicate)
                }
            });
        if !is_test {
            from = close + 1;
            continue;
        }
        let span = if inner {
            enclosing_block(code, start)
        } else {
            start..item_end(code, start)
        };
        from = span.end.max(close + 1);
        spans.push(span);
    }
    spans
}

/// The spans of `code` that are test code by a `cfg` that names `test` (see [`cfg_spans`]).
fn cfg_test_spans(code: &str) -> Vec<Range<usize>> {
    cfg_spans(code, false)
}

/// The test code of `source`, the file at `path`: all of it for a file of `app/tests/`, the
/// spans under `#[cfg(test)]` for a file of `app/src/`.
fn test_chunks(path: &str, source: &str) -> Vec<Chunk> {
    let code = code_only(source);
    if is_test_file(path) {
        return vec![Chunk {
            code,
            text: source.to_string(),
        }];
    }
    cfg_test_spans(&code)
        .into_iter()
        .map(|span| Chunk {
            code: code[span.clone()].to_string(),
            text: source[span].to_string(),
        })
        .collect()
}

/// Each `#[test]` function of `code`: whether it is `#[ignore]`d, and its span from the
/// attributes to the closing brace.
fn test_functions(code: &str) -> Vec<(bool, Range<usize>)> {
    let mut found = Vec::new();
    for at in code.match_indices("#[test]").map(|(at, _)| at) {
        let Some(fn_at) = code[at..].find("fn ").map(|n| at + n) else {
            continue;
        };
        let Some(open) = code[fn_at..].find('{').map(|n| fn_at + n) else {
            continue;
        };
        let (mut depth, mut end) = (0usize, code.len());
        for (offset, c) in code[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + offset + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        found.push((code[at..fn_at].contains("#[ignore"), at..end));
    }
    found
}

/// What follows `Command` (or another name for it) at `end` in `code`, when it is `::new`.
enum NewCall {
    /// `::new(`: the position just after the parenthesis.
    Called(usize),
    /// `::new` with no call: the function is handed on.
    Named,
}

fn new_after(code: &str, end: usize) -> Option<NewCall> {
    let rest = code[end..].trim_start().strip_prefix("::")?.trim_start();
    if identifier(rest) != "new" {
        return None;
    }
    let after = rest["new".len()..].trim_start();
    Some(if after.starts_with('(') {
        NewCall::Called(code.len() - after.len() + 1)
    } else {
        NewCall::Named
    })
}

/// `base` and every other name `code` gives it: `use … base as other`, `type other = … base;`, and
/// the names given to those in turn.
fn names_for(code: &str, base: &str) -> Vec<String> {
    let mut names = vec![base.to_string()];
    let mut next = 0;
    while next < names.len() {
        let name = names[next].clone();
        next += 1;
        for at in word_positions(code, &name) {
            let mut given = Vec::new();
            let after = code[at + name.len()..].trim_start();
            if let Some(rest) = after
                .strip_prefix("as")
                .filter(|rest| !rest.starts_with(is_word))
            {
                given.push(identifier(rest.trim_start()));
            }
            let statement = statement_before(code, at);
            if let Some(found) = word_positions(statement, "type").first() {
                given.push(identifier(statement[found + "type".len()..].trim_start()));
            }
            for alias in given {
                if !alias.is_empty() && alias != "_" && !names.iter().any(|known| known == alias) {
                    names.push(alias.to_string());
                }
            }
        }
    }
    names
}

/// What a `Command::new` is given.
enum Program {
    /// A string literal: its text.
    Literal(String),
    /// `env!` of the variable cargo sets for the app's executable: the app.
    TheApp,
    /// `current_exe()`: the test program itself.
    TheTest,
    /// Anything else.
    Computed,
}

/// The program named by `argument` of a `Command::new`, as `code` has it and as `text` has it
/// (the same bytes, with the literals in).
fn program_of(code: &str, text: &str) -> Program {
    let squeezed_code: String = code.split_whitespace().collect();
    let squeezed_text: String = text.split_whitespace().collect();
    let code = squeezed_code.trim_start_matches('&');
    let flat_text = squeezed_text.trim_start_matches('&');
    // `"…"`, `r"…"`, `r#"…"#`: with the inside blanked, nothing but the quotes and the hashes is left.
    let raw = code.strip_prefix('r').unwrap_or(code);
    if raw.trim_matches('#') == "\"\"" {
        return match string_literals(text).into_iter().next() {
            Some(literal) => Program::Literal(literal),
            None => Program::Computed,
        };
    }
    if code == "env!(\"\")"
        && flat_text.starts_with(format!("env!(\"{APP_VARIABLE}").as_str())
        && flat_text.ends_with("\")")
    {
        return Program::TheApp;
    }
    let own = code.strip_prefix("std::").unwrap_or(code);
    let own = own.strip_prefix("env::").unwrap_or(own);
    if let Some(rest) = own.strip_prefix("current_exe()") {
        if ["", ".unwrap()", "?"].contains(&rest)
            || (rest.starts_with(".expect(\"") && rest.ends_with("\")"))
        {
            return Program::TheTest;
        }
    }
    Program::Computed
}

/// Whether `literal` is the flag that tells a shell to run the next argument as a script: `-c`, or
/// that letter among others (`-lc`, `-ce`).
fn is_a_script_flag(literal: &str) -> bool {
    literal.starts_with('-')
        && !literal.starts_with("--")
        && literal.len() <= 4
        && literal.contains('c')
        && literal[1..]
            .chars()
            .all(|letter| letter.is_ascii_alphabetic())
}

/// The literals that are handed to a shell as its script: the one that stands as the next argument
/// after a literal flag of [`is_a_script_flag`], in `.arg("-c").arg("…")`, `.args(["-c", "…"])`
/// and `["-c", "…"]`. A script that is not written out at that place (a variable, a constant, a
/// `format!`) is not seen: `code` is the source as [`code_only`] gives it and `text` the same bytes
/// with the literals in.
fn shell_scripts(code: &str, text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(open) = code[at..].find('"').map(|n| n + at) {
        let Some(close) = code[open + 1..].find('"').map(|n| n + open + 1) else {
            break;
        };
        at = close + 1;
        if !is_a_script_flag(&text[open + 1..close]) {
            continue;
        }
        let after = code[close + 1..].trim_start();
        let after = after
            .strip_prefix(',')
            .or_else(|| {
                after
                    .strip_prefix(')')
                    .and_then(|rest| rest.trim_start().strip_prefix(".arg("))
            })
            .unwrap_or("")
            .trim_start();
        if after.starts_with('"') {
            let from = code.len() - after.len() + 1;
            if let Some(to) = code[from..].find('"') {
                found.push(text[from..from + to].to_string());
            }
        }
    }
    found
}

/// The names `script` holds as words, each as its last part when it is a path: a word is what
/// stands between spaces, quotes, `;`, `&`, `|`, `(`, `)`, `$`, `` ` `` and the like.
fn script_words(script: &str) -> Vec<&str> {
    script
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')))
        .filter_map(|word| word.rsplit('/').next())
        .filter(|word| !word.is_empty())
        .collect()
}

/// Which programs a chunk starts, and whether it starts `arbor-rune` with no window flag.
fn program_problems(path: &str, chunk: &Chunk, literals: &[String]) -> Vec<String> {
    let (code, text) = (&chunk.code, &chunk.text);
    let mut found = Vec::new();
    let mut starts_the_app = false;
    let may_compute = MAY_START_A_COMPUTED_PROGRAM
        .iter()
        .any(|(file, _)| *file == path);
    let may_start_a_shell = MAY_START_A_SHELL.iter().any(|(file, _)| *file == path);
    for name in names_for(code, "Command") {
        for at in word_positions(code, &name) {
            match new_after(code, at + name.len()) {
                None => {}
                Some(NewCall::Named) => {
                    found.push("starts a program that is not a literal".to_string());
                }
                Some(NewCall::Called(open)) => {
                    let argument = first_argument(code, open);
                    match program_of(argument, &text[open..open + argument.len()]) {
                        Program::Literal(program) if MAY_START.contains(&program.as_str()) => {}
                        Program::Literal(program) if program == SHELL && may_start_a_shell => {}
                        Program::Literal(program) => {
                            found.push(format!("starts the program \"{program}\""));
                        }
                        Program::TheApp => starts_the_app = true,
                        Program::TheTest => {}
                        Program::Computed if may_compute => {}
                        Program::Computed => {
                            found.push("starts a program that is not a literal".to_string());
                        }
                    }
                }
            }
        }
    }
    for at in word_positions(code, "arbor_rune") {
        let called = code[at + "arbor_rune".len()..]
            .trim_start()
            .starts_with('(');
        if called && !code[..at].trim_end().ends_with("fn") {
            starts_the_app = true;
        }
    }
    let names_a_flag = literals
        .iter()
        .any(|literal| HEADLESS_FLAGS.contains(&literal.as_str()));
    let is_the_helper = MAY_START_THE_APP_FOR_CALLERS
        .iter()
        .any(|(file, _)| *file == path);
    if starts_the_app && !names_a_flag && !is_the_helper {
        found.push("starts the app with no headless flag".to_string());
    }
    for literal in literals {
        let sentence = MAY_BE_A_SENTENCE
            .iter()
            .any(|(file, said, _)| *file == path && said == literal);
        for line in literal.lines().filter(|_| !sentence) {
            let first = line.split_whitespace().next().unwrap_or("");
            let program = first.rsplit('/').next().unwrap_or("");
            if line.split_whitespace().count() > 1 && COMMAND_LINE_PROGRAMS.contains(&program) {
                found.push(format!("has a command line that starts {program}"));
            }
        }
    }
    if may_start_a_shell && literals.iter().any(|literal| is_a_script_flag(literal)) {
        found.push("hands a shell a script of its own".to_string());
    }
    if may_compute {
        for script in shell_scripts(code, text) {
            if script.contains('~') {
                found.push("has a shell script that names a home by ~".to_string());
            }
            for word in script_words(&script) {
                if SHELL_SCRIPT_WORDS.contains(&word) {
                    found.push(format!("has a shell script that names {word}"));
                }
            }
        }
    }
    for word in OTHER_WAYS_TO_START {
        if !word_positions(code, word).is_empty() {
            found.push(format!("names {word}: another way to start a program"));
        }
    }
    for at in word_positions(code, "system") {
        if code[at + "system".len()..].trim_start().starts_with('(') {
            found.push("names system: another way to start a program".to_string());
        }
    }
    found
}

/// Whether the adapter's own tests may name `word` at `at`: the crate's error values, and the type
/// of an entry (never a call on it).
fn adapter_may_name(code: &str, word: &str, at: usize) -> bool {
    if word == "open_entry" {
        return true;
    }
    if word != "keyring" {
        return false;
    }
    let Some(rest) = code[at + word.len()..].trim_start().strip_prefix("::") else {
        return false;
    };
    let rest = rest.trim_start();
    match identifier(rest) {
        "Error" => true,
        "Entry" => !rest["Entry".len()..].trim_start().starts_with("::"),
        _ => false,
    }
}

/// What a chunk does with the Keychain besides `KeychainStore`: the crate, the adapter's way to an
/// entry, the system's framework, or an `Entry` of its own.
fn keychain_problems(path: &str, code: &str) -> Vec<String> {
    let mut found = Vec::new();
    for word in ["keyring", "open_entry", "security_framework"] {
        for at in word_positions(code, word) {
            if path == KEYCHAIN_ADAPTER && adapter_may_name(code, word, at) {
                continue;
            }
            found.push(format!(
                "names {word}: the Keychain is reached only through its adapter"
            ));
        }
    }
    for at in word_positions(code, "Entry") {
        let made = code[at + "Entry".len()..]
            .trim_start()
            .strip_prefix("::")
            .is_some_and(|rest| identifier(rest.trim_start()).starts_with("new"));
        if made {
            found.push("makes an Entry: an entry of the Keychain".to_string());
        }
    }
    found
}

/// What a chunk does that asks the login shell, which holds the owner's own tools and files.
/// Naming what only reads the text such a shell printed, or what never asks it, is none.
fn asks_the_shell_problems(code: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (at, _) in code.match_indices("login_shell") {
        let start = code[..at]
            .char_indices()
            .rev()
            .take_while(|(_, c)| is_word(*c))
            .last()
            .map_or(at, |(i, _)| i);
        let name = &code[start..at + identifier(&code[at..]).len()];
        if !name.starts_with("without_") && !name.starts_with("extract_") {
            found.push(format!("asks the login shell ({name})"));
        }
    }
    if !word_positions(code, "LoginShellPath").is_empty() {
        found.push("asks the login shell (LoginShellPath)".to_string());
    }
    for at in word_positions(code, "ToolPath") {
        let rest = code[at + "ToolPath".len()..].trim_start();
        if let Some(rest) = rest.strip_prefix("::") {
            if identifier(rest.trim_start()) == "app" {
                found.push("asks the login shell (ToolPath::app)".to_string());
            }
        }
    }
    found
}

/// Whether `code` names the crate `name`: a path that starts with it, a `use` of it, or an
/// `extern crate`.
fn names_crate(code: &str, name: &str) -> bool {
    word_positions(code, name).into_iter().any(|at| {
        code[at + name.len()..].trim_start().starts_with("::")
            || code[..at].trim_end().ends_with("crate")
    }) || use_paths(code)
        .iter()
        .any(|path| path.split("::").next() == Some(name))
}

/// Whether `literal` is a way to a home folder or to the Keychain's files.
fn is_a_home_path(literal: &str) -> bool {
    let lower = literal.to_lowercase();
    let names_folder = |folder: &str| {
        lower.match_indices(folder).any(|(at, _)| {
            let rest = &lower[at + folder.len()..];
            rest.is_empty() || rest.starts_with('/')
        })
    };
    lower == "~"
        || lower.starts_with("~/")
        || names_folder("/users")
        || names_folder("/home")
        || lower.contains("library/keychains")
}

/// The calls of `std::env::name`, written out or brought in by a `use`: for each, its argument
/// (white space taken out), or none where the function is only named.
fn env_uses(code: &str, name: &str) -> Vec<Option<String>> {
    let mut found = Vec::new();
    let mut note = |text: &str, end: usize| {
        let after = text[end..].trim_start();
        found.push(
            after
                .starts_with('(')
                .then(|| first_argument(text, text.len() - after.len() + 1).to_string()),
        );
    };
    let squeezed: String = code.split_whitespace().collect();
    let written = format!("env::{name}");
    for (at, _) in squeezed.match_indices(&written) {
        let end = at + written.len();
        let continues = squeezed[end..].chars().next().is_some_and(is_word);
        let starts_inside_a_name = squeezed[..at].chars().next_back().is_some_and(is_word);
        if !continues && !starts_inside_a_name {
            note(&squeezed, end);
        }
    }
    let brought_in = use_paths(code).iter().any(|path| {
        [format!("std::env::{name}"), format!("env::{name}")].contains(path)
            || path == "std::env::*"
            || path == "env::*"
    });
    if brought_in {
        for at in word_positions(code, name) {
            let before = code[..at].trim_end();
            if !before.ends_with(':') && !before.ends_with('.') {
                note(code, at + name.len());
            }
        }
    }
    found
}

/// What a chunk does with the environment: walks every variable, or reads one by a name that
/// is not written out.
fn environment_problems(path: &str, code: &str) -> Vec<String> {
    if MAY_WALK_THE_ENVIRONMENT
        .iter()
        .any(|(file, _)| *file == path)
    {
        return Vec::new();
    }
    let mut found = Vec::new();
    for name in ["vars", "vars_os"] {
        if !env_uses(code, name).is_empty() {
            found.push(format!("walks the whole environment ({name})"));
        }
    }
    for name in ["var", "var_os"] {
        for argument in env_uses(code, name).into_iter().flatten() {
            if argument.trim_start_matches('&') != "\"\"" {
                found.push("reads a variable by a computed name".to_string());
            }
        }
    }
    found
}

/// What each rule finds in one piece of test code.
fn chunk_problems(path: &str, chunk: &Chunk) -> Vec<String> {
    let code = &chunk.code;
    let literals = if path == THIS_FILE {
        Vec::new()
    } else {
        string_literals(&chunk.text)
    };
    let mut found = Vec::new();

    // Core is started, and its folders and worker chosen, only by the set-up.
    if names_a_core_start(code) {
        found.push("starts a Core itself: the one way is `core_support::Setup`".to_string());
    }
    for word in ["CoreConfig", "AppDirs", "PythonBridge"] {
        if !word_positions(code, word).is_empty() {
            found.push(format!(
                "names {word}: the one way is `core_support::Setup`"
            ));
        }
    }

    // Programs: a few system tools by their absolute paths, the test itself, the app with no window.
    found.extend(program_problems(path, chunk, &literals));

    // The Keychain: only an ignored test builds the store, and nothing opens an entry.
    if path != KEYCHAIN_SCAN {
        let tests = test_functions(code);
        for at in word_positions(code, "KeychainStore") {
            let ignored = tests
                .iter()
                .any(|(ignored, span)| *ignored && span.contains(&at));
            if !ignored {
                found.push("names KeychainStore outside an ignored test".to_string());
            }
        }
    }
    found.extend(keychain_problems(path, code));
    found.extend(asks_the_shell_problems(code));

    // A way to a home folder.
    for word in [
        "home_dir",
        "getpwuid",
        "NSHomeDirectory",
        "REAL_HOME_VAR",
        "BaseDirs",
        "UserDirs",
        "ProjectDirs",
    ] {
        if !word_positions(code, word).is_empty() {
            found.push(format!("names {word}"));
        }
    }
    for name in ["directories", "dirs", "dirs_next"] {
        if names_crate(code, name) {
            found.push(format!("names {name}: a way to the folders of a home"));
        }
    }
    found.extend(environment_problems(path, code));
    let may_name_home = MAY_NAME_HOME.iter().any(|(file, _)| *file == path);
    for literal in &literals {
        if literal == "HOME" && !may_name_home {
            found.push("reads the variable HOME".to_string());
        }
        if literal.contains(REAL_HOME_NAME) {
            found.push("names the variable of the real home".to_string());
        }
        let allowed = MAY_NAME_A_PATH
            .iter()
            .any(|(file, name, _)| *file == path && name == literal);
        if is_a_home_path(literal) && !allowed {
            found.push(format!("has the path \"{literal}\""));
        }
    }

    // A library: made with the helper or in a `tempfile` folder, and nowhere in a folder of the
    // system's.
    for literal in &literals {
        let lower = literal.to_lowercase();
        let in_system_folder = ["/tmp", "/var", "/private", "/volumes"]
            .iter()
            .any(|folder| {
                lower
                    .strip_prefix(folder)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            });
        if in_system_folder {
            found.push(format!("has the path \"{literal}\""));
        }
    }
    let makes_library_files = literals.iter().any(|literal| {
        literal.starts_with(".arbor")
            || literal.contains(".arbor/")
            || literal.contains("library.json")
    }) || ["make_repository", "init_knowledge_repo"]
        .iter()
        .any(|word| !word_positions(code, word).is_empty());
    let uses_the_helper = ["library", "with_library", "library_in", "tempfile"]
        .iter()
        .any(|word| !word_positions(code, word).is_empty());
    if makes_library_files && !uses_the_helper {
        found.push(
            "makes library files with no `library`, `with_library`, `library_in` or `tempfile`"
                .to_string(),
        );
    }
    found.sort();
    found.dedup();
    found
}

/// What the rules find in the test code of the file `path` with text `source`, read alone: a
/// module another file makes test code is not followed (see [`tree_problems`]).
fn problems(path: &str, source: &str) -> Vec<String> {
    test_chunks(path, source)
        .iter()
        .flat_map(|chunk| chunk_problems(path, chunk))
        .map(|problem| format!("{path}: {problem}"))
        .collect()
}

/// A `mod name;` declaration: its name and the path of its `#[path]` attribute, if it has one.
struct ModuleDeclaration {
    name: String,
    path_attribute: Option<String>,
}

/// The `mod name;` declarations (those with no body) that stand in `within` in `code`; `text` is
/// the same source with its literals.
fn module_declarations(code: &str, text: &str, within: Range<usize>) -> Vec<ModuleDeclaration> {
    let mut found = Vec::new();
    for at in word_positions(code, "mod") {
        if !within.contains(&at) {
            continue;
        }
        let rest = code[at + "mod".len()..].trim_start();
        let name = identifier(rest);
        if name.is_empty() || !rest[name.len()..].trim_start().starts_with(';') {
            continue;
        }
        let from = at - statement_before(code, at).len();
        let head: String = text[from..at].split_whitespace().collect();
        let path_attribute = head.find("#[path=\"").map(|n| {
            let rest = &head[n + "#[path=\"".len()..];
            rest[..rest.find('"').unwrap_or(rest.len())].to_string()
        });
        found.push(ModuleDeclaration {
            name: name.to_string(),
            path_attribute,
        });
    }
    found
}

/// `path` with its `.` and `..` parts resolved.
fn normalised(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// The files that can hold the module `declaration` makes in the file `from`: the one its `#[path]`
/// names, or `name.rs` and `name/mod.rs` in the folder the declaring file's modules are in (its
/// own folder for a crate's root and for a `mod.rs`, a folder named like the file for any other).
fn module_files(from: &str, declaration: &ModuleDeclaration) -> Vec<String> {
    let (folder, file) = from.rsplit_once('/').unwrap_or(("", from));
    let join = |base: &str, relative: &str| normalised(&format!("{base}/{relative}"));
    if let Some(attribute) = &declaration.path_attribute {
        return vec![join(folder, attribute)];
    }
    let is_a_root = ["main.rs", "lib.rs", "mod.rs"].contains(&file)
        || folder == "tests"
        || folder.ends_with("/tests");
    let base = if is_a_root {
        folder.to_string()
    } else {
        join(folder, file.trim_end_matches(".rs"))
    };
    vec![
        join(&base, &format!("{}.rs", declaration.name)),
        join(&base, &format!("{}/mod.rs", declaration.name)),
    ]
}

/// What the rules find in all of `files` (path under `rune/`, text): every test file whole, the
/// parts of the other files that stand under a `cfg` that makes them test code, and the files of
/// the modules those declare (`#[cfg(test)] mod x;`, with or without `#[path]`), whole, and of the
/// modules those declare in turn. A module of the app that no file is found for is a problem; one
/// outside the app (core's own test support) is read by core's scans.
fn tree_problems(files: &[(String, String)]) -> Vec<String> {
    let text_of = |path: &str| {
        files
            .iter()
            .find(|(file, _)| file == path)
            .map(|(_, text)| text.as_str())
    };
    let mut whole: BTreeSet<String> = files
        .iter()
        .filter(|(path, _)| is_test_file(path))
        .map(|(path, _)| path.clone())
        .collect();
    let mut queue = Vec::new();
    for (path, text) in files {
        let code = code_only(text);
        let spans = if is_test_file(path) {
            std::iter::once(0..code.len()).collect()
        } else {
            cfg_test_spans(&code)
        };
        for span in spans {
            for declaration in module_declarations(&code, text, span) {
                queue.push((path.clone(), declaration));
            }
        }
    }
    let mut found = Vec::new();
    while let Some((from, declaration)) = queue.pop() {
        let candidates = module_files(&from, &declaration);
        let Some(file) = candidates.iter().find(|file| text_of(file).is_some()) else {
            if candidates[0].starts_with("app/") {
                found.push(format!(
                    "{from}: names the test module {}, and no file of it is among the sources",
                    declaration.name
                ));
            }
            continue;
        };
        if whole.insert(file.clone()) {
            let text = text_of(file).unwrap_or_default();
            let code = code_only(text);
            for declaration in module_declarations(&code, text, 0..code.len()) {
                queue.push((file.clone(), declaration));
            }
        }
    }
    for (path, text) in files {
        if whole.contains(path) {
            let chunk = Chunk {
                code: code_only(text),
                text: text.clone(),
            };
            found.extend(
                chunk_problems(path, &chunk)
                    .into_iter()
                    .map(|problem| format!("{path}: {problem}")),
            );
        } else {
            found.extend(problems(path, text));
        }
    }
    found.sort();
    found.dedup();
    found
}

/// Whether `main.rs` includes `core/tests/common` under `cfg(test)`: the include that gives the
/// test program a scratch `HOME` before any test runs.
fn includes_the_scratch_home_initialiser(main: &str) -> bool {
    let code = code_only(main);
    cfg_spans(&code, true).into_iter().any(|span| {
        let squeezed_code: String = code[span.clone()].split_whitespace().collect();
        let squeezed_text: String = main[span].split_whitespace().collect();
        squeezed_code.ends_with("modcommon;")
            && squeezed_text.contains("#[path=\"../../core/tests/common/mod.rs\"]")
    })
}

/// Every Rust file of the app, by its path under `rune/`.
fn app_sources() -> Vec<(String, String)> {
    source::workspace_sources()
        .into_iter()
        .filter(|(path, _)| path.starts_with("app/"))
        .collect()
}

#[test]
fn the_app_tests_start_no_core_of_their_own_and_reach_no_real_folder_key_or_library() {
    let sources = app_sources();
    assert!(
        sources.len() >= 15,
        "found the sources: {} files",
        sources.len()
    );
    let (mut chunks, mut in_src) = (0, 0);
    for (path, text) in &sources {
        let here = test_chunks(path, text);
        chunks += here.len();
        in_src += usize::from(!is_test_file(path) && !here.is_empty());
    }
    assert_eq!(tree_problems(&sources), Vec::<String>::new());
    // the scan reads the unit tests of the app too: backend, cache and main are among them
    assert!(
        in_src >= 4,
        "{in_src} source files with test code, {chunks} pieces"
    );
}

#[test]
fn the_files_that_may_name_home_still_do() {
    let sources = app_sources();
    for (file, reason) in MAY_NAME_HOME {
        let text = &sources
            .iter()
            .find(|(path, _)| path == file)
            .unwrap_or_else(|| panic!("{file} is gone"))
            .1;
        assert!(
            string_literals(text)
                .iter()
                .any(|literal| literal == "HOME"),
            "{file} no longer names HOME ({reason}): drop it from the list"
        );
    }
}

#[test]
fn main_includes_the_scratch_home_initialiser_for_tests() {
    let main = &app_sources()
        .into_iter()
        .find(|(path, _)| path == "app/src/main.rs")
        .unwrap()
        .1;
    assert!(
        includes_the_scratch_home_initialiser(main),
        "main.rs must include core/tests/common/mod.rs under cfg(test)"
    );
}

#[test]
fn the_initialiser_include_is_seen_in_its_good_forms_and_missed_in_each_bad_one() {
    let good = [
        "#[cfg(test)]\n#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\n",
        "mod ui;\n#[cfg(test)]\n#[path = \"../../core/tests/api_support/mod.rs\"]\nmod api_support;\n#[cfg(test)]\n#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\nfn main() {}",
        "#[cfg(test)]\n#[path=\"../../core/tests/common/mod.rs\"]\nmod  common ;",
    ];
    for sample in good {
        assert!(includes_the_scratch_home_initialiser(sample), "{sample}");
    }
    let bad = [
        "fn main() {}",
        "#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\n",
        "#[cfg(not(test))]\n#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\n",
        "// #[cfg(test)]\n// #[path = \"../../core/tests/common/mod.rs\"]\n// mod common;\n",
        "#[cfg(test)]\n#[path = \"../../core/tests/api_support/mod.rs\"]\nmod common;\n",
        "#[cfg(test)]\n#[path = \"../../core/tests/common/mod.rs\"]\nmod other;\n",
        "#[cfg(test)]\nmod common;\n",
        "#[cfg(test)]\nmod api_support;\n#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\n",
        "#[cfg(any(test, unix))]\n#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\n",
    ];
    for sample in bad {
        assert!(!includes_the_scratch_home_initialiser(sample), "{sample}");
    }
}

/// Planted sources, each broken one way: the rule that must see it, and the text of a problem
/// it must give.
#[test]
fn each_rule_sees_the_source_planted_against_it() {
    let in_tests = "app/tests/planted.rs";
    let in_src = "app/src/planted.rs";
    let in_test_module =
        |body: &str| format!("fn code() {{}}\n#[cfg(test)]\nmod tests {{\n{body}\n}}\n");
    let cases: Vec<(&str, &str, String, &str)> = vec![
        // starts a Core or fills what it is built from
        (
            "starts a Core",
            in_tests,
            "#[test]\nfn t() { let core = Core::start(config); }".into(),
            "starts a Core itself",
        ),
        (
            "starts a Core by a path",
            in_tests,
            "#[test]\nfn t() { let core = arbor_core::Core::start_with_watch(config); }".into(),
            "starts a Core itself",
        ),
        (
            "gives Core another name",
            in_tests,
            "use arbor_core::Core as C;\n#[test]\nfn t() { C::start(config); }".into(),
            "starts a Core itself",
        ),
        (
            "fills a CoreConfig",
            in_tests,
            "#[test]\nfn t() { let config = CoreConfig { main, ..x }; }".into(),
            "names CoreConfig",
        ),
        (
            "makes an AppDirs",
            in_tests,
            "#[test]\nfn t() { let dirs = AppDirs::rooted(&root, id); }".into(),
            "names AppDirs",
        ),
        (
            "builds a worker bridge",
            in_tests,
            "#[test]\nfn t() { let bridge = PythonBridge::for_test(&home); }".into(),
            "names PythonBridge",
        ),
        (
            "starts a Core in a unit test",
            in_src,
            in_test_module("#[test]\nfn t() { Core::start(config); }"),
            "starts a Core itself",
        ),
        (
            "fills a CoreConfig in a unit test",
            in_src,
            in_test_module("fn config() -> CoreConfig { todo!() }"),
            "names CoreConfig",
        ),
        // the Keychain
        (
            "builds the Keychain store in a test",
            in_tests,
            "#[test]\nfn t() { let store = KeychainStore; }".into(),
            "names KeychainStore outside an ignored test",
        ),
        (
            "builds the Keychain store in a helper",
            in_src,
            in_test_module("fn store() -> KeychainStore { KeychainStore }"),
            "names KeychainStore outside an ignored test",
        ),
        (
            "builds the Keychain store in a test that is not ignored",
            in_src,
            in_test_module("#[test]\n#[ignore = \"x\"]\nfn a() { KeychainStore; }\n#[test]\nfn b() { KeychainStore; }"),
            "names KeychainStore outside an ignored test",
        ),
        // a way to a home folder
        (
            "reads HOME",
            in_tests,
            "#[test]\nfn t() { let h = std::env::var(\"HOME\"); }".into(),
            "reads the variable HOME",
        ),
        (
            "reads HOME as an OsString",
            in_src,
            in_test_module("fn h() { let h = std::env::var_os(\"HOME\"); }"),
            "reads the variable HOME",
        ),
        (
            "asks for the home folder",
            in_tests,
            "#[test]\nfn t() { let h = std::env::home_dir(); }".into(),
            "names home_dir",
        ),
        (
            "asks the password file",
            in_tests,
            "#[test]\nfn t() { let h = unsafe { libc::getpwuid(0) }; }".into(),
            "names getpwuid",
        ),
        (
            "names a folder of a user",
            in_tests,
            "#[test]\nfn t() { let p = Path::new(\"/Users/someone/Library\"); }".into(),
            "has the path \"/Users/someone/Library\"",
        ),
        (
            "names the home by its tilde",
            in_src,
            in_test_module("fn t() { let p = \"~/.claude\"; }"),
            "has the path \"~/.claude\"",
        ),
        (
            "names the variable that carries the real home",
            in_tests,
            format!("#[test]\nfn t() {{ let h = std::env::var(\"{REAL_HOME_NAME}\"); }}"),
            "names the variable of the real home",
        ),
        // a library of one's own
        (
            "makes a library in a folder of the system",
            in_tests,
            "#[test]\nfn t() { fs::create_dir_all(\"/tmp/lib/.arbor\").unwrap(); }".into(),
            "has the path \"/tmp/lib/.arbor\"",
        ),
        (
            "makes a library by a relative path",
            in_tests,
            "#[test]\nfn t() { fs::write(Path::new(\"lib\").join(\".arbor/library.json\"), x); }".into(),
            "makes library files with no",
        ),
        (
            "makes a repository of its own",
            in_src,
            in_test_module("#[test]\nfn t() { make_repository(&somewhere, None); }"),
            "makes library files with no",
        ),
    ];
    let mut wrong = Vec::new();
    for (case, path, source, wanted) in &cases {
        let got = problems(path, source);
        if !got.iter().any(|problem| problem.contains(wanted)) {
            wrong.push(format!("{case}: wanted {wanted:?}, got {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The forms the app's tests use today, planted: none is a problem.
#[test]
fn the_forms_the_apps_tests_use_today_pass() {
    let in_tests = "app/tests/planted.rs";
    let in_src = "app/src/planted.rs";
    let in_test_module =
        |body: &str| format!("fn code() {{}}\n#[cfg(test)]\nmod tests {{\n{body}\n}}\n");
    let cases: Vec<(&str, &str, String)> = vec![
        (
            "a Core started by the set-up, a library by the helper",
            in_src,
            in_test_module(
                "use crate::api_support::{library, text};\nuse crate::core_support::{make_repository, Running, Setup};\n\
                 fn started() -> (Running, CoreBackend) { let run = Setup::new().start(); let backend = CoreBackend::new(run.core.clone()); (run, backend) }\n\
                 #[test]\nfn t() { let (run, backend) = started(); let root = library(&run, \"lib\"); make_repository(&root, Some(\"me@x.org\")); }",
            ),
        ),
        (
            "a library by the set-up's own way",
            in_tests,
            "#[test]\nfn t() { let run = Setup::new().with_library(\"lib\").start(); }".into(),
        ),
        (
            "a folder of tempfile with library files in it",
            in_src,
            in_test_module(
                "#[test]\nfn t() { let scratch = tempfile::tempdir().unwrap(); fs::create_dir_all(scratch.path().join(\".arbor\")).unwrap(); fs::write(root.join(\".arbor/library.json\"), x).unwrap(); }",
            ),
        ),
        (
            "a root that is only a key",
            in_src,
            in_test_module("fn courses(root: &str) -> QueryKey { QueryKey::Courses { root: root.into() } }\nfn r() { courses(\"/lib\"); }"),
        ),
        (
            "an ignored test that builds the Keychain store",
            in_src,
            in_test_module("#[test]\n#[ignore = \"touches the Keychain\"]\nfn k() { let s = KeychainStore; }"),
        ),
        (
            "the sources of the workspace read by their folder",
            in_tests,
            "#[test]\nfn t() { let root = Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"..\"); let t = Path::new(env!(\"CARGO_TARGET_TMPDIR\")).join(\"x\"); }".into(),
        ),
        (
            "a program started with a scratch HOME, in a file that may say so",
            "app/tests/cli.rs",
            "#[test]\nfn t() { command.env(\"HOME\", home); }".into(),
        ),
        (
            "what the words only say, in a comment and in text",
            in_tests,
            "// Core::start and PythonBridge::new and \"HOME\" and home_dir() are not used\n\
             #[test]\nfn t() { let s = \"Core::start(CoreConfig, AppDirs, KeychainStore, home_dir)\"; }"
                .into(),
        ),
        (
            "the real code of the app starts a Core and the tests do not",
            in_src,
            "fn start() { let core = Core::start(CoreConfig::new(AppDirs::new(id))); let s = KeychainStore; let h = std::env::var(\"HOME\"); }\n#[cfg(not(test))]\nfn more() { KeychainStore; }\n#[cfg(test)]\nmod tests { #[test] fn t() {} }\n"
                .into(),
        ),
        (
            "a mod declaration under cfg(test)",
            in_src,
            "#[cfg(test)]\n#[path = \"../../core/tests/api_support/mod.rs\"]\nmod api_support;\nfn start() { Core::start(c); }".into(),
        ),
    ];
    let mut wrong = Vec::new();
    for (case, path, source) in &cases {
        let got = problems(path, source);
        if !got.is_empty() {
            wrong.push(format!("{case}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // the planted bad forms of the other file are bad here, so the good ones above are not good
    // by the scan being blind
    assert!(!problems(in_tests, "#[test]\nfn t() { Core::start(c); }").is_empty());
    assert_eq!(identifier("Core::start"), "Core");
}

#[test]
fn the_scan_finds_test_code_in_a_source_by_its_cfg_test_items_only() {
    let source = "fn a() {}\n#[cfg(test)]\nuse super::*;\nfn b() { PythonBridge; }\n\
                  #[cfg(test)]\nmod tests {\n  fn c() { x(); { y(); } }\n}\nfn d() {}\n\
                  #[cfg(test)]\n#[path = \"p.rs\"]\nmod p;\nfn e() {}\n";
    let code = code_only(source);
    let texts: Vec<&str> = cfg_test_spans(&code)
        .into_iter()
        .map(|span| &source[span])
        .collect();
    assert_eq!(texts.len(), 3, "{texts:?}");
    assert!(texts[0].starts_with("#[cfg(test)]") && texts[0].ends_with("use super::*;"));
    assert!(texts[1].contains("fn c()") && texts[1].ends_with('}'));
    assert!(texts[2].contains("mod p;") && !texts[2].contains("fn e"));
    // what is outside them is no test code: fn b names the bridge and is not read
    assert!(problems("app/src/x.rs", source).is_empty());
}

// --- more of what a test could reach: programs, the Keychain, the login shell, homes ----------------

const IN_TESTS: &str = "app/tests/planted.rs";
const IN_SRC: &str = "app/src/planted.rs";

/// A planted source: its name, the path it is read as, its text, and the text of a problem it must
/// give.
type Planted = (&'static str, &'static str, String, &'static str);

fn in_test_module(body: &str) -> String {
    format!("fn code() {{}}\n#[cfg(test)]\nmod tests {{\n{body}\n}}\n")
}

fn in_a_test(body: &str) -> String {
    format!("#[test]\nfn t() {{ {body} }}")
}

/// What the planted sources in `cases` lack: the problem each one must give.
fn missed(cases: &[Planted]) -> Vec<String> {
    let mut wrong = Vec::new();
    for (case, path, source, wanted) in cases {
        let got = problems(path, source);
        if !got.iter().any(|problem| problem.contains(wanted)) {
            wrong.push(format!("{case}: wanted {wanted:?}, got {got:?}"));
        }
    }
    wrong
}

/// What the planted sources in `cases` have that they must not: each is `(name, path, text)`.
fn wrongly_found(cases: &[(&str, &str, String)]) -> Vec<String> {
    let mut wrong = Vec::new();
    for (case, path, source) in cases {
        let got = problems(path, source);
        if !got.is_empty() {
            wrong.push(format!("{case}: {got:?}"));
        }
    }
    wrong
}

#[test]
fn a_program_other_than_the_few_absolute_ones_is_found_however_the_command_is_spelled() {
    let cases: Vec<Planted> = vec![
        (
            "the provider cli",
            IN_TESTS,
            in_a_test(
                r#"let out = std::process::Command::new("claude").args(["auth", "status"]).output();"#,
            ),
            r#"starts the program "claude""#,
        ),
        (
            "the other provider clis",
            IN_TESTS,
            in_a_test(r#"Command::new("codex").status(); Command::new("grok").status();"#),
            r#"starts the program "codex""#,
        ),
        (
            "grok",
            IN_TESTS,
            in_a_test(r#"Command::new("grok").arg("models").status();"#),
            r#"starts the program "grok""#,
        ),
        (
            "the keychain tool",
            IN_TESTS,
            in_a_test(&format!(
                r#"std::process::Command::new("{SECURITY}").args(["find-generic-password", "-s", "arbor"]).output().unwrap();"#
            )),
            SECURITY_PROGRAM,
        ),
        (
            "the keychain tool by its path",
            IN_TESTS,
            in_a_test(&format!(
                r#"Command::new("/usr/bin/{SECURITY}").output().unwrap();"#
            )),
            SECURITY_PROGRAM_BY_PATH,
        ),
        (
            "osascript",
            IN_TESTS,
            in_a_test(r#"let _ = std::process::Command::new("osascript").status();"#),
            r#"starts the program "osascript""#,
        ),
        (
            "open",
            IN_TESTS,
            in_a_test(r#"Command::new("open").arg("x").status().unwrap();"#),
            r#"starts the program "open""#,
        ),
        (
            "open by its path",
            IN_TESTS,
            in_a_test(r#"Command::new("/usr/bin/open").arg("x").status().unwrap();"#),
            r#"starts the program "/usr/bin/open""#,
        ),
        (
            "say",
            IN_TESTS,
            in_a_test(r#"let _ = std::process::Command::new("say").status();"#),
            r#"starts the program "say""#,
        ),
        (
            "sh",
            IN_TESTS,
            in_a_test(
                r#"let out = std::process::Command::new("sh").arg("-c").arg("codex login status").output();"#,
            ),
            r#"starts the program "sh""#,
        ),
        (
            "sh by its path",
            IN_TESTS,
            in_a_test(r#"Command::new("/bin/sh").arg("-c").arg("x").status();"#),
            r#"starts the program "/bin/sh""#,
        ),
        (
            "zsh",
            IN_TESTS,
            in_a_test(r#"Command::new("zsh").arg("-lc").arg("x").status();"#),
            r#"starts the program "zsh""#,
        ),
        (
            "zsh as a login shell in a unit test",
            IN_SRC,
            in_test_module(&in_a_test(
                r#"std::process::Command::new("/bin/zsh").arg("-l").arg("-c").arg("echo $PATH").status().unwrap();"#,
            )),
            r#"starts the program "/bin/zsh""#,
        ),
        (
            "git",
            IN_TESTS,
            in_a_test(r#"Command::new("git").arg("status").status();"#),
            r#"starts the program "git""#,
        ),
        (
            "Command under another name",
            IN_TESTS,
            format!(
                "use std::process::Command as Cmd;\n{}",
                in_a_test(r#"Cmd::new("claude").status();"#)
            ),
            r#"starts the program "claude""#,
        ),
        (
            "Command under a type alias",
            IN_TESTS,
            format!(
                "type Spawn = std::process::Command;\n{}",
                in_a_test(&format!(r#"Spawn::new("{SECURITY}").status();"#))
            ),
            SECURITY_PROGRAM,
        ),
        (
            "Command under the alias of an alias",
            IN_TESTS,
            format!(
                "use std::process::Command as A;\npub(crate) type B = A;\n{}",
                in_a_test(r#"B::new("codex").status();"#)
            ),
            r#"starts the program "codex""#,
        ),
        (
            "Command through a renamed module",
            IN_TESTS,
            format!(
                "use std::process as p;\n{}",
                in_a_test(r#"p::Command::new("osascript").status();"#)
            ),
            r#"starts the program "osascript""#,
        ),
        (
            "Command spelled out with spaces and a leading ::",
            IN_TESTS,
            in_a_test(r#"::std::process::Command :: new ( "claude" ).status();"#),
            r#"starts the program "claude""#,
        ),
        (
            "an async Command",
            IN_TESTS,
            in_a_test(r#"tokio::process::Command::new("claude").status();"#),
            r#"starts the program "claude""#,
        ),
        (
            "a raw string",
            IN_TESTS,
            in_a_test(r##"Command::new(r#"claude"#).status();"##),
            r#"starts the program "claude""#,
        ),
        (
            "a borrowed literal",
            IN_TESTS,
            in_a_test(r#"Command::new(&"claude").status();"#),
            r#"starts the program "claude""#,
        ),
        (
            "a program in a variable",
            IN_TESTS,
            in_a_test("let p = pick(); Command::new(p).status();"),
            "starts a program that is not a literal",
        ),
        (
            "a program in a constant",
            IN_TESTS,
            format!(
                "const PROGRAM: &str = \"claude\";\n{}",
                in_a_test("Command::new(PROGRAM).status();")
            ),
            "starts a program that is not a literal",
        ),
        (
            "a program made of two pieces",
            IN_TESTS,
            in_a_test(r#"Command::new(["secu", "rity"].concat()).status();"#),
            "starts a program that is not a literal",
        ),
        (
            "a program made by a macro",
            IN_TESTS,
            in_a_test(r#"Command::new(concat!("secu", "rity")).status();"#),
            "starts a program that is not a literal",
        ),
        (
            "Command::new handed on",
            IN_TESTS,
            in_a_test(r#"let make = std::process::Command::new; make("claude").status();"#),
            "starts a program that is not a literal",
        ),
        (
            "a shell that is told to run a provider",
            IN_TESTS,
            in_a_test(r#"Command::new("/bin/bash").arg("-c").arg("codex login status").output();"#),
            "has a command line that starts codex",
        ),
        (
            "a shell that is told to run the keychain tool",
            IN_TESTS,
            in_a_test(&format!(
                r#"let line = "/usr/bin/{SECURITY} find-generic-password -s x"; run(line);"#
            )),
            SECURITY_COMMAND_LINE,
        ),
        (
            "the app with no headless flag",
            IN_TESTS,
            in_a_test(&format!(
                r#"let _ = std::process::Command::new(env!("{APP_VARIABLE}arbor-rune")).status();"#
            )),
            "starts the app with no headless flag",
        ),
        (
            "the app by the helper, with a flag only said in a comment",
            IN_TESTS,
            format!(
                "// --snap\n{}",
                in_a_test("let out = arbor_rune().output();")
            ),
            "starts the app with no headless flag",
        ),
        (
            "a program started by the system library",
            IN_TESTS,
            in_a_test("unsafe { libc::posix_spawn(&mut pid, path, a, b, c, d) };"),
            "names posix_spawn",
        ),
        (
            "a program started by system()",
            IN_TESTS,
            in_a_test("unsafe { libc::system(line.as_ptr()) };"),
            "names system",
        ),
        (
            "a program replaced by exec",
            IN_TESTS,
            in_a_test("unsafe { libc::execv(path, argv) };"),
            "names execv",
        ),
    ];
    let wrong = missed(&cases);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_programs_and_forms_the_apps_tests_use_today_are_not_found() {
    let mut cases: Vec<(&str, &str, String)> = [
        "/bin/chmod",
        "/bin/kill",
        "/bin/sleep",
        "/bin/ps",
        "/usr/bin/mkfifo",
        "/bin/cat",
    ]
    .iter()
    .map(|program| {
        (
            "an absolute system program",
            IN_TESTS,
            in_a_test(&format!(
                "Command::new(\"{program}\").arg(\"x\").status().unwrap();"
            )),
        )
    })
    .collect();
    cases.extend([
        (
            "the test's own program",
            IN_TESTS,
            in_a_test("let out = Command::new(std::env::current_exe().unwrap()).args([\"x\", \"--exact\"]).output().unwrap();"),
        ),
        (
            "the test's own program, with a message",
            IN_TESTS,
            in_a_test("Command::new(std::env::current_exe().expect(\"its own path\")).output().unwrap();"),
        ),
        (
            "the app with a headless flag",
            IN_TESTS,
            in_a_test(&format!("let out = Command::new(env!(\"{APP_VARIABLE}arbor-rune\")).arg(\"--snap\").arg(png).output().unwrap();")),
        ),
        (
            "the app by the helper, with a headless flag",
            IN_TESTS,
            in_a_test("let out = arbor_rune().args([\"--script\", file]).output().unwrap();"),
        ),
        (
            "the helper that starts the app, in the file that holds it",
            "app/tests/common/mod.rs",
            format!("pub fn arbor_rune() -> Command {{\n    let mut command = Command::new(env!(\"{APP_VARIABLE}arbor-rune\"));\n    command.env(\"HOME\", home);\n    command\n}}\n"),
        ),
        (
            "a shell, in a file that runs the steps of a document",
            "app/tests/live_run_doc.rs",
            in_a_test("let mut command = Command::new(shell); command.arg(\"-c\").arg(script).output().unwrap();"),
        ),
        (
            "a program by a parameter, in a file that runs a script of its scratch tree",
            "app/tests/bundle.rs",
            in_a_test("let mut command = Command::new(program); command.args(args);"),
        ),
        (
            "a file named like a provider, and a program that only reads it",
            IN_TESTS,
            in_a_test("fs::write(bin.join(\"claude\"), \"#!/bin/sh\\necho claude\\n\").unwrap(); Command::new(\"/bin/cat\").arg(bin.join(\"claude\")).status().unwrap();"),
        ),
        (
            "a shell, in the file that runs the CI script",
            IN_THE_SHELL_FILE,
            in_a_test("Command::new(\"/bin/bash\").arg(SCRIPT).env_clear().output().unwrap();"),
        ),
        (
            "a name that only starts like Command",
            IN_TESTS,
            in_a_test("let c = Commander::new(\"claude\"); let d = my::NoCommand::new(\"claude\");"),
        ),
        (
            "what the words only say",
            IN_TESTS,
            format!("// Command::new(\"claude\") and arbor_rune() and libc::system are not used\n#[test]\nfn t() {{ let s = \"Command::new(\\\"{SECURITY}\\\")\"; }}"),
        ),
    ]);
    let wrong = wrongly_found(&cases);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // the same forms in a file that is not on the list of the ones that may
    assert!(!problems(
        IN_TESTS,
        &in_a_test("let mut command = Command::new(shell); command.status().unwrap();")
    )
    .is_empty());
}

/// The file the planted sources stand in where a shell is allowed by its path: the one of
/// [`MAY_START_A_SHELL`].
const IN_THE_SHELL_FILE: &str = "app/tests/ci_checks.rs";

/// A file the planted shell scripts stand in where a computed program is allowed: one of
/// [`MAY_START_A_COMPUTED_PROGRAM`].
const IN_A_COMPUTED_FILE: &str = "app/tests/live_run_doc.rs";

/// Command lines handed to a shell that start a program the first word of the line does not name:
/// the case, its code, and the word the scan must name.
fn shell_lines() -> Vec<(&'static str, String, String)> {
    let lines = [
        (
            "after exec",
            r#"Command::new("/bin/bash").arg("-c").arg("exec claude -p hi").status().unwrap();"#,
            "claude",
        ),
        (
            "after cd and &&",
            r#"Command::new("/bin/bash").args(["-c", "cd /tmp && claude -p hi"]).status().unwrap();"#,
            "claude",
        ),
        (
            "alone",
            r#"Command::new("/bin/bash").args(["-c", "claude"]).status().unwrap();"#,
            "claude",
        ),
        (
            "after env",
            r#"Command::new("/bin/bash").args(["-c", "env SECURITY find-generic-password -s x"]).status().unwrap();"#,
            SECURITY,
        ),
        (
            "open the app",
            r#"Command::new("/bin/bash").args(["-c", "open -a Arbor"]).status().unwrap();"#,
            "open",
        ),
    ];
    lines
        .into_iter()
        .map(|(case, code, word)| {
            (
                case,
                in_a_test(&code.replace("SECURITY", SECURITY)),
                word.to_string(),
            )
        })
        .collect()
}

#[test]
fn a_shell_is_started_by_no_file_but_the_one_that_needs_it() {
    let mut cases: Vec<Planted> = Vec::new();
    for (case, source, _) in shell_lines() {
        cases.push((case, IN_TESTS, source, "starts the program \"/bin/bash\""));
    }
    cases.push((
        "a shell that runs a script of the repository",
        IN_TESTS,
        in_a_test(r#"Command::new("/bin/bash").arg("scripts/ci.sh").status().unwrap();"#),
        "starts the program \"/bin/bash\"",
    ));
    let wrong = missed(&cases);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_file_that_may_start_a_shell_by_its_path_hands_it_no_script_of_its_own() {
    let script = |flags: &str| {
        in_a_test(&format!(
            r#"Command::new("/bin/bash"){flags}.env_clear().status().unwrap();"#
        ))
    };
    let wanted = "hands a shell a script of its own";
    let mut cases: Vec<Planted> = vec![
        (
            "a script that names only system tools",
            IN_THE_SHELL_FILE,
            script(r#".args(["-c", "ls -l | wc -l"])"#),
            wanted,
        ),
        (
            "the flag after another letter",
            IN_THE_SHELL_FILE,
            script(r#".arg("-lc").arg("ls")"#),
            wanted,
        ),
        (
            "the flag before another letter",
            IN_THE_SHELL_FILE,
            script(r#".arg("-ce").arg("ls")"#),
            wanted,
        ),
        (
            "a script that is not written out",
            IN_THE_SHELL_FILE,
            script(r#".arg("-c").arg(line)"#),
            wanted,
        ),
    ];
    for (case, source, _) in shell_lines() {
        cases.push((case, IN_THE_SHELL_FILE, source, wanted));
    }
    let wrong = missed(&cases);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let fine: Vec<(&str, &str, String)> = vec![
        (
            "a script of the repository, run with an empty environment",
            IN_THE_SHELL_FILE,
            script(".arg(SCRIPT)"),
        ),
        (
            "a word that no script flag hands on",
            IN_THE_SHELL_FILE,
            script(r#".arg(SCRIPT).arg("claude")"#),
        ),
    ];
    let wrong = wrongly_found(&fine);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_script_handed_to_a_computed_shell_is_read_for_a_provider_the_keychain_tool_open_and_a_home() {
    let computed =
        |source: &str| source.replace(r#"Command::new("/bin/bash")"#, "Command::new(shell)");
    let mut wrong = Vec::new();
    for (case, source, word) in shell_lines() {
        let wanted = format!("{IN_A_COMPUTED_FILE}: has a shell script that names {word}");
        let got = problems(IN_A_COMPUTED_FILE, &computed(&source));
        if got != [wanted.as_str()] {
            wrong.push(format!("{case}: wanted only {wanted:?}, got {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let script = |line: &str| {
        in_a_test(&format!(
            r#"Command::new(shell).args(["-c", "{line}"]).status().unwrap();"#
        ))
    };
    let home = "has a shell script that names a home by ~";
    let cases: Vec<Planted> = vec![
        (
            "a file under the home, inside a line",
            IN_A_COMPUTED_FILE,
            script("cat ~/.zshrc"),
            home,
        ),
        (
            "the home alone",
            IN_A_COMPUTED_FILE,
            script("cd ~ && ls"),
            home,
        ),
        (
            "the home of a named user",
            IN_A_COMPUTED_FILE,
            script("ls ~someone/x"),
            home,
        ),
    ];
    let missing = missed(&cases);
    assert!(missing.is_empty(), "{}", missing.join("\n"));
    // what a script says that is none of them is not found
    let fine: Vec<(&str, &str, String)> = vec![
        (
            "a script that names only system tools",
            IN_A_COMPUTED_FILE,
            script("cd /tmp && ls -l | wc -l"),
        ),
        (
            "a word that only starts like a provider",
            IN_A_COMPUTED_FILE,
            script("echo claudette opened"),
        ),
    ];
    let wrong = wrongly_found(&fine);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_keychain_and_the_shell_of_a_login_are_found_by_every_name_that_reaches_them() {
    let cases: Vec<Planted> = vec![
        (
            "a keyring entry",
            IN_TESTS,
            in_a_test(r#"let e = keyring::Entry::new("arbor", "openai_api").unwrap(); let _ = e.get_password();"#),
            "names keyring",
        ),
        (
            "an entry brought in by use",
            IN_TESTS,
            format!("use keyring::Entry;\n{}", in_a_test(r#"let e = Entry::new("arbor", "x").unwrap();"#)),
            "names keyring",
        ),
        (
            "the crate under another name",
            IN_TESTS,
            format!("use keyring as k;\n{}", in_a_test(r#"let e = k::Entry::new("arbor", "x");"#)),
            "names keyring",
        ),
        (
            "the crate as an extern crate",
            IN_TESTS,
            format!("extern crate keyring as kr;\n{}", in_a_test(r#"let e = kr::Entry::new("arbor", "x");"#)),
            "names keyring",
        ),
        (
            "an entry built from a keyring in a unit test",
            IN_SRC,
            in_test_module(&in_a_test(r#"let e = keyring::Entry::new("arbor", "x").unwrap();"#)),
            "names keyring",
        ),
        (
            "an entry made in the adapter's own tests",
            "app/src/keychain.rs",
            in_test_module(&in_a_test(r#"let e = keyring::Entry::new("arbor", "x").unwrap();"#)),
            "names keyring",
        ),
        (
            "an entry made by name alone",
            IN_TESTS,
            format!("use somewhere::Entry;\n{}", in_a_test(r#"let e = Entry::new("arbor", "x");"#)),
            "makes an Entry",
        ),
        (
            "the adapter's way to open an entry",
            IN_SRC,
            in_test_module(&in_a_test(r#"let e = open_entry("openai_api");"#)),
            "names open_entry",
        ),
        (
            "the system's framework",
            IN_TESTS,
            in_a_test(r#"let p = security_framework::passwords::get_generic_password("a", "b");"#),
            "names security_framework",
        ),
        (
            "the login shell's program",
            IN_TESTS,
            in_a_test("let shell = arbor_core::process::path::login_shell_program(None);"),
            "asks the login shell",
        ),
        (
            "the login shell's path",
            IN_TESTS,
            format!("use arbor_core::process::path::{{login_shell_path_with, login_shell_program}};\n{}", in_a_test("let p = login_shell_path_with(&login_shell_program(None), std::time::Duration::from_secs(5), None);")),
            "asks the login shell",
        ),
        (
            "the login shell's path, capped",
            IN_SRC,
            in_test_module(&in_a_test("let p = login_shell_path_capped(&shell, d, 10, None);")),
            "asks the login shell",
        ),
        (
            "the login shell's holder",
            IN_TESTS,
            in_a_test("let held = LoginShellPath::new();"),
            "asks the login shell",
        ),
        (
            "the app's tool path",
            IN_TESTS,
            in_a_test("let tools = ToolPath::app(None); let path = tools.value(None);"),
            "asks the login shell",
        ),
        (
            "the login shell's path under another name",
            IN_TESTS,
            "use arbor_core::process::path::login_shell_path_with as ask;\n#[test]\nfn t() { ask(&s, d, None); }".into(),
            "asks the login shell",
        ),
    ];
    let wrong = missed(&cases);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let fine: Vec<(&str, &str, String)> = vec![
        (
            "the adapter's tests, which only name the crate's errors and the panicking twin",
            "app/src/keychain.rs",
            "#[cfg(test)]\nfn open_entry(_account: &str) -> Result<keyring::Entry, SecretError> {\n    panic!(\"a test may not reach the Keychain\");\n}\n#[cfg(test)]\nmod tests {\n    fn f() { let e = keyring::Error::NoEntry; let b = keyring::Error::BadEncoding(x); }\n}\n".into(),
        ),
        (
            "a tool path that never asks",
            IN_TESTS,
            in_a_test("let tools = ToolPath::without_login_shell(home);"),
        ),
        (
            "a parser of what a login shell printed",
            IN_TESTS,
            in_a_test("let path = extract_login_shell_path(\"__PATH__=/bin\");"),
        ),
        (
            "the entry of a map",
            IN_TESTS,
            in_a_test("match map.entry(k) { std::collections::hash_map::Entry::Occupied(e) => drop(e), std::collections::hash_map::Entry::Vacant(_) => {} }"),
        ),
    ];
    let wrong = wrongly_found(&fine);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn every_way_to_a_home_folder_or_to_the_keychain_files_is_found() {
    let cases: Vec<Planted> = vec![
        (
            "the folder of the users",
            IN_TESTS,
            in_a_test(
                r#"let p = std::path::Path::new("/Users").join(std::env::var("USER").unwrap()).join("Library/Application Support");"#,
            ),
            r#"has the path "/Users""#,
        ),
        (
            "the folder of the users, read",
            IN_TESTS,
            in_a_test(r#"let _ = std::fs::read_dir("/Users");"#),
            r#"has the path "/Users""#,
        ),
        (
            "the same on linux",
            IN_TESTS,
            in_a_test(r#"let _ = std::fs::read_dir("/home");"#),
            r#"has the path "/home""#,
        ),
        (
            "a folder under a home, in lower case",
            IN_TESTS,
            in_a_test(r#"let _ = std::fs::read_dir("/users/x/Library");"#),
            r#"has the path "/users/x/Library""#,
        ),
        (
            "the tilde alone",
            IN_TESTS,
            in_a_test(r#"let p = "~"; let _ = std::fs::read_dir(p);"#),
            r#"has the path "~""#,
        ),
        (
            "the tilde with a folder",
            IN_SRC,
            in_test_module(r#"fn t() { let p = "~/.claude"; }"#),
            r#"has the path "~/.claude""#,
        ),
        (
            "the keychain folder",
            IN_TESTS,
            in_a_test(r#"let _ = std::fs::read_dir("/Library/Keychains");"#),
            r#"has the path "/Library/Keychains""#,
        ),
        (
            "the keychain folder by a relative path",
            IN_TESTS,
            in_a_test(r#"let _ = std::fs::read_dir("Library/Keychains");"#),
            r#"has the path "Library/Keychains""#,
        ),
        (
            "the keychain folder of a user",
            IN_TESTS,
            in_a_test(
                r#"let _ = home.join("Library").join("Keychains"); let p = "x/Library/Keychains/login.keychain-db";"#,
            ),
            r#"has the path "x/Library/Keychains/login.keychain-db""#,
        ),
        (
            "a folder of the users in a unit test",
            IN_SRC,
            in_test_module(&in_a_test(r#"let _ = std::fs::read_dir("/Users");"#)),
            r#"has the path "/Users""#,
        ),
        (
            "the home folder of the dirs crate",
            IN_TESTS,
            in_a_test("let h = dirs::home_dir();"),
            "names dirs",
        ),
        (
            "another folder of the dirs crate",
            IN_TESTS,
            in_a_test("let d = dirs::data_dir();"),
            "names dirs",
        ),
        (
            "the dirs crate, brought in",
            IN_TESTS,
            format!(
                "use dirs::config_dir;\n{}",
                in_a_test("let d = config_dir();")
            ),
            "names dirs",
        ),
        (
            "base dirs",
            IN_TESTS,
            in_a_test("let _ = directories::BaseDirs::new();"),
            "names directories",
        ),
        (
            "user dirs, brought in",
            IN_TESTS,
            format!(
                "use directories::UserDirs;\n{}",
                in_a_test("let _ = UserDirs::new();")
            ),
            "names directories",
        ),
        (
            "base dirs by the type alone",
            IN_TESTS,
            in_a_test("let b = BaseDirs::new();"),
            "names BaseDirs",
        ),
        (
            "user dirs by the type alone",
            IN_TESTS,
            in_a_test("let b = UserDirs::new();"),
            "names UserDirs",
        ),
        (
            "project dirs",
            IN_TESTS,
            in_a_test(r#"let b = ProjectDirs::from("a", "b", "c");"#),
            "names ProjectDirs",
        ),
        (
            "the other crate for the folders",
            IN_TESTS,
            in_a_test("let h = dirs_next::home_dir();"),
            "names dirs_next",
        ),
        (
            "the home folder of the standard library",
            IN_TESTS,
            in_a_test("let h = std::env::home_dir();"),
            "names home_dir",
        ),
        (
            "the home folder in a unit test",
            IN_SRC,
            in_test_module("fn h() { let h = env::home_dir(); }"),
            "names home_dir",
        ),
    ];
    let wrong = missed(&cases);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let fine: Vec<(&str, &str, String)> = vec![
        (
            "a variable that is called dirs",
            IN_TESTS,
            in_a_test("let dirs = vec![1]; let n = dirs.len(); for d in &dirs { let _ = d; }"),
        ),
        (
            "folders that only start like a home",
            IN_TESTS,
            in_a_test(
                r#"let a = "/opt/homebrew/bin"; let b = "/home-made"; let c = "Users"; let d = "home"; let e = "~1.0"; let f = "/Usersguide";"#,
            ),
        ),
        (
            "a folder that is only a name, under the scratch tree",
            "app/tests/bundle.rs",
            in_a_test(r#"let cases = [("~", ok)];"#),
        ),
        (
            "the folders of the workspace",
            IN_TESTS,
            in_a_test(
                r#"let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(".."); let t = Path::new(env!("CARGO_TARGET_TMPDIR")).join("x");"#,
            ),
        ),
    ];
    let wrong = wrongly_found(&fine);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // the one tilde that may stand is a folder name in one file; anywhere else it is a home
    assert!(!problems(IN_TESTS, &in_a_test(r#"let cases = [("~", ok)];"#)).is_empty());
}

#[test]
fn a_walk_of_the_environment_and_a_variable_by_a_computed_name_are_found() {
    let cases: Vec<Planted> = vec![
        (
            "every variable",
            IN_TESTS,
            in_a_test("for (name, value) in std::env::vars() { println!(\"{name}\"); }"),
            "walks the whole environment",
        ),
        (
            "every variable, as OsStrings",
            IN_TESTS,
            in_a_test("let all: Vec<_> = std::env::vars_os().collect();"),
            "walks the whole environment",
        ),
        (
            "every variable, in a unit test",
            IN_SRC,
            in_test_module("fn all() { let n = env::vars().count(); }"),
            "walks the whole environment",
        ),
        (
            "every variable, brought in by use",
            IN_TESTS,
            format!("use std::env::vars;\n{}", in_a_test("for (k, v) in vars() {}")),
            "walks the whole environment",
        ),
        (
            "every variable, brought in with others",
            IN_TESTS,
            format!("use std::env::{{self, vars_os}};\n{}", in_a_test("let n = vars_os().count();")),
            "walks the whole environment",
        ),
        (
            "every variable, handed on",
            IN_TESTS,
            in_a_test("let all: Vec<_> = Some(1).into_iter().flat_map(|_| std::env::vars()).collect(); let f = std::env::vars;"),
            "walks the whole environment",
        ),
        (
            "a variable by a name that is made",
            IN_TESTS,
            in_a_test(r#"let n = ["HO", "ME"].concat(); let _ = std::env::var(n);"#),
            "reads a variable by a computed name",
        ),
        (
            "a variable by a constant",
            IN_TESTS,
            format!("const NAME: &str = \"HOME\";\n{}", in_a_test("let _ = std::env::var_os(NAME);")),
            "reads a variable by a computed name",
        ),
        (
            "a variable by a name, brought in by use",
            IN_SRC,
            in_test_module("use std::env::var;\nfn h(n: &str) { let _ = var(n); }"),
            "reads a variable by a computed name",
        ),
    ];
    let wrong = missed(&cases);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let fine: Vec<(&str, &str, String)> = vec![
        (
            "variables by their names",
            IN_TESTS,
            in_a_test(
                r#"let a = std::env::var("CARGO_MANIFEST_DIR"); let b = std::env::var_os("PATH"); let c = env::var("TERM");"#,
            ),
        ),
        (
            "a variable called vars",
            IN_TESTS,
            in_a_test("let vars = vec![1]; let n = vars.len();"),
        ),
        (
            "the files that remove what a program must not inherit",
            "app/tests/common/mod.rs",
            in_a_test("for (name, _) in std::env::vars_os() { command.env_remove(name); }"),
        ),
        (
            "the file that checks that",
            "app/tests/cli.rs",
            in_a_test("for (name, _) in std::env::vars_os() { left.push(name); }"),
        ),
    ];
    let wrong = wrongly_found(&fine);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn test_code_is_found_under_every_spelling_of_the_cfg_that_makes_it() {
    let start = "mod t {\n#[test]\nfn x() { let core = Core::start(config); }\n}\n";
    let mut cases: Vec<Planted> = Vec::new();
    for (name, attribute) in [
        ("all of test and another", "#[cfg(all(test, unix))]"),
        (
            "any of test and another",
            "#[cfg(any(test, feature = \"x\"))]",
        ),
        ("with spaces inside", "#[cfg( test )]"),
        ("with spaces everywhere", "# [ cfg ( test ) ]"),
        ("test second", "#[cfg(all(unix, test))]"),
        ("test after a not", "#[cfg(all(not(windows), test))]"),
        (
            "test deep in a tree",
            "#[cfg(any(unix, all(test, feature = \"x\")))]",
        ),
        ("a double not", "#[cfg(not(not(test)))]"),
        (
            "on two lines",
            "#[cfg(\n    all(\n        test,\n        unix\n    )\n)]",
        ),
    ] {
        cases.push((
            name,
            IN_SRC,
            format!("fn code() {{}}\n{attribute}\n{start}"),
            "starts a Core itself",
        ));
    }
    cases.extend([
        (
            "a whole file",
            IN_SRC,
            "#![cfg(test)]\nfn first() {}\n#[test]\nfn x() { let core = Core::start(config); }\n".into(),
            "starts a Core itself",
        ),
        (
            "a whole file after other inner attributes",
            IN_SRC,
            "//! docs\n#![allow(dead_code)]\n#![cfg(all(test, unix))]\nfn x() { Core::start(c); }\n".into(),
            "starts a Core itself",
        ),
        (
            "a whole file, with spaces",
            IN_SRC,
            "# ! [ cfg ( test ) ]\nfn x() { Core::start(c); }\n".into(),
            "starts a Core itself",
        ),
        (
            "the inside of a module",
            IN_SRC,
            "mod inner {\n#![cfg(test)]\nfn first() {}\nfn x() { Core::start(c); }\n}\nfn after() {}\n".into(),
            "starts a Core itself",
        ),
    ]);
    let wrong = missed(&cases);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let mut fine: Vec<(&str, &str, String)> = Vec::new();
    for (name, attribute) in [
        ("not test", "#[cfg(not(test))]"),
        ("a feature called test", "#[cfg(feature = \"test\")]"),
        ("a word that starts with test", "#[cfg(testing)]"),
        ("a debug build", "#[cfg(debug_assertions)]"),
        (
            "an attribute set by test",
            "#[cfg_attr(test, allow(dead_code))]",
        ),
        ("not test among others", "#[cfg(any(not(test), windows))]"),
    ] {
        fine.push((
            name,
            IN_SRC,
            format!("{attribute}\nfn code() {{ Core::start(config); }}\n"),
        ));
    }
    fine.push((
        "an inner cfg(test) that ends where its module does",
        IN_SRC,
        "mod a {\n#![cfg(test)]\nfn x() {}\n}\nfn prod() { Core::start(c); }\n".into(),
    ));
    let wrong = wrongly_found(&fine);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A planted tree of files: the case's name, the files, and the start of a problem it must give.
type TreeCase<'a> = (&'a str, Vec<(String, String)>, &'a str);

fn tree(files: &[(&str, &str)]) -> Vec<(String, String)> {
    files
        .iter()
        .map(|(path, text)| (path.to_string(), text.to_string()))
        .collect()
}

#[test]
fn a_module_that_is_test_code_only_by_its_line_in_another_file_is_read_whole() {
    let planted =
        "pub fn helper() { let _ = std::env::var(\"HOME\"); let p = \"/Users/me/Library\"; }\n";
    let core_start = "pub fn helper() { let core = Core::start(config); }\n";
    let cases: Vec<TreeCase> = vec![
        (
            "a module of main",
            tree(&[
                (
                    "app/src/main.rs",
                    "fn main() {}\n#[cfg(test)]\nmod planted_helper;\n",
                ),
                ("app/src/planted_helper.rs", planted),
            ]),
            "app/src/planted_helper.rs: reads the variable HOME",
        ),
        (
            "a module with its folder",
            tree(&[
                ("app/src/main.rs", "#[cfg(test)]\nmod planted_helper;\n"),
                ("app/src/planted_helper/mod.rs", planted),
            ]),
            "app/src/planted_helper/mod.rs: reads the variable HOME",
        ),
        (
            "a module by a path attribute",
            tree(&[
                (
                    "app/src/main.rs",
                    "#[cfg(test)]\n#[path = \"support/helper.rs\"]\nmod helper;\n",
                ),
                ("app/src/support/helper.rs", planted),
            ]),
            "app/src/support/helper.rs: reads the variable HOME",
        ),
        (
            "a module by a path attribute after the cfg, on one line",
            tree(&[
                (
                    "app/src/main.rs",
                    "#[cfg(test)] #[path=\"helper_file.rs\"] mod helper;\n",
                ),
                ("app/src/helper_file.rs", planted),
            ]),
            "app/src/helper_file.rs: reads the variable HOME",
        ),
        (
            "a path attribute that goes up",
            tree(&[
                (
                    "app/src/backend/mod.rs",
                    "#[cfg(test)]\n#[path = \"../support.rs\"]\nmod support;\n",
                ),
                ("app/src/support.rs", planted),
            ]),
            "app/src/support.rs: reads the variable HOME",
        ),
        (
            "a module under cfg(all(test, ..))",
            tree(&[
                (
                    "app/src/main.rs",
                    "#[cfg(all(test, unix))]\nmod planted_helper;\n",
                ),
                ("app/src/planted_helper.rs", core_start),
            ]),
            "app/src/planted_helper.rs: starts a Core itself",
        ),
        (
            "a module of a folder",
            tree(&[
                ("app/src/backend/mod.rs", "#[cfg(test)]\nmod fixtures;\n"),
                ("app/src/backend/fixtures.rs", core_start),
            ]),
            "app/src/backend/fixtures.rs: starts a Core itself",
        ),
        (
            "a module of a file that is not a root",
            tree(&[
                ("app/src/ui.rs", "#[cfg(test)]\nmod fixtures;\n"),
                ("app/src/ui/fixtures.rs", core_start),
            ]),
            "app/src/ui/fixtures.rs: starts a Core itself",
        ),
        (
            "a module of a file that is not a root, with its folder",
            tree(&[
                ("app/src/ui.rs", "#[cfg(test)]\nmod fixtures;\n"),
                ("app/src/ui/fixtures/mod.rs", core_start),
            ]),
            "app/src/ui/fixtures/mod.rs: starts a Core itself",
        ),
        (
            "a module of a module",
            tree(&[
                ("app/src/main.rs", "#[cfg(test)]\nmod outer;\n"),
                ("app/src/outer.rs", "mod inner;\n"),
                ("app/src/outer/inner.rs", core_start),
            ]),
            "app/src/outer/inner.rs: starts a Core itself",
        ),
        (
            "a module that is a test file's",
            tree(&[
                ("app/tests/planted.rs", "mod helpers;\n#[test]\nfn t() {}\n"),
                ("app/tests/helpers/mod.rs", core_start),
            ]),
            "app/tests/helpers/mod.rs: starts a Core itself",
        ),
        (
            "a module whose file is not among the sources",
            tree(&[("app/src/main.rs", "#[cfg(test)]\nmod gone;\n")]),
            "app/src/main.rs: names the test module gone, and no file of it is among the sources",
        ),
    ];
    let mut wrong = Vec::new();
    for (case, files, wanted) in &cases {
        let got = tree_problems(files);
        if !got.iter().any(|problem| problem.starts_with(wanted)) {
            wrong.push(format!("{case}: wanted {wanted:?}, got {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let fine: Vec<(&str, Vec<(String, String)>)> = vec![
        (
            "a module that is not test code",
            tree(&[
                ("app/src/main.rs", "mod ui;\n#[cfg(not(test))]\nmod real;\n"),
                ("app/src/ui.rs", planted),
                ("app/src/real.rs", core_start),
            ]),
        ),
        (
            "a test module with nothing in it",
            tree(&[
                ("app/src/main.rs", "#[cfg(test)]\nmod quiet;\n"),
                ("app/src/quiet.rs", "pub fn f() -> u32 { 1 }\n"),
            ]),
        ),
        (
            "the support that core's tests keep",
            tree(&[(
                "app/src/main.rs",
                "#[cfg(test)]\n#[path = \"../../core/tests/common/mod.rs\"]\nmod common;\n",
            )]),
        ),
    ];
    for (case, files) in &fine {
        let got = tree_problems(files);
        assert!(got.is_empty(), "{case}: {got:?}");
    }
}

#[test]
fn the_files_that_may_start_a_program_walk_the_environment_or_name_a_path_still_do() {
    let sources = app_sources();
    let text_of = |file: &str| {
        let found = sources.iter().find(|(path, _)| path == file);
        &found.unwrap_or_else(|| panic!("{file} is gone")).1
    };
    for (file, reason) in MAY_START_A_COMPUTED_PROGRAM {
        let chunk = Chunk {
            code: code_only(text_of(file)),
            text: text_of(file).clone(),
        };
        let literals = string_literals(&chunk.text);
        let without = MAY_START_A_COMPUTED_PROGRAM.map(|(name, _)| name);
        assert!(
            program_problems("app/tests/other.rs", &chunk, &literals)
                .iter()
                .any(|problem| problem.contains("not a literal")),
            "{file} starts no computed program any more ({reason}): drop it from the list ({without:?})"
        );
    }
    assert!(
        MAY_START_A_SHELL
            .iter()
            .any(|(file, _)| *file == IN_THE_SHELL_FILE),
        "the planted shells stand in {IN_THE_SHELL_FILE}, which is not on the list"
    );
    assert!(
        MAY_START_A_COMPUTED_PROGRAM
            .iter()
            .any(|(file, _)| *file == IN_A_COMPUTED_FILE),
        "the planted scripts stand in {IN_A_COMPUTED_FILE}, which is not on the list"
    );
    for (file, reason) in MAY_START_A_SHELL {
        let chunk = Chunk {
            code: code_only(text_of(file)),
            text: text_of(file).clone(),
        };
        let literals = string_literals(&chunk.text);
        let wanted = format!("starts the program \"{SHELL}\"");
        assert!(
            program_problems("app/tests/other.rs", &chunk, &literals)
                .iter()
                .any(|problem| problem == &wanted),
            "{file} starts no shell by its path any more ({reason}): drop it from the list"
        );
    }
    for (file, reason) in MAY_WALK_THE_ENVIRONMENT {
        let code = code_only(text_of(file));
        assert!(
            !environment_problems("app/tests/other.rs", &code).is_empty(),
            "{file} walks no environment any more ({reason}): drop it from the list"
        );
    }
    for (file, name, reason) in MAY_NAME_A_PATH {
        assert!(
            string_literals(text_of(file))
                .iter()
                .any(|literal| literal == name),
            "{file} no longer names {name} ({reason}): drop it from the list"
        );
    }
    for (file, said, reason) in MAY_BE_A_SENTENCE {
        assert!(
            string_literals(text_of(file))
                .iter()
                .any(|literal| literal == said),
            "{file} no longer says {said:?} ({reason}): drop it from the list"
        );
    }
    assert!(!problems(
        IN_TESTS,
        &in_a_test(r#"let s = "claude is not installed";"#)
    )
    .is_empty());
    for (file, reason) in MAY_START_THE_APP_FOR_CALLERS {
        let text = text_of(file);
        assert!(
            text.contains(APP_VARIABLE),
            "{file} no longer starts the app ({reason}): drop it from the list"
        );
    }
}
