//! Every process Core starts is started by `process::Command`, in `src/process/`: that is where a
//! child gets a session of its own, no terminal, the stripped environment and a deadline. These
//! tests read every other source of the crate for a second way to start one, and for a shell.
//!
//! Only code is read: comments and the insides of strings are blanked first, except for the one
//! rule about shell names, which reads the string literals themselves.

mod common;

use std::fs;
use std::path::Path;

use common::source::{code_only, identifier, rust_files_under, word_positions};

/// The folder that holds the one spawner.
const SPAWNER: &str = "src/process/";

/// C functions that start a process or replace one.
const START_CALLS: [&str; 11] = [
    "fork",
    "vfork",
    "posix_spawn",
    "posix_spawnp",
    "execv",
    "execve",
    "execvp",
    "execvpe",
    "execl",
    "execlp",
    "popen",
];
/// More that start one but are common words alone: only as `libc::name` or in a `use libc` list.
const START_CALLS_BY_PATH: [&str; 3] = ["system", "daemon", "fexecve"];

/// What a string may not be, anywhere outside the spawner: a shell, or the flag that makes one
/// run a line of text. The login shell the path is asked of is inside the spawner.
const SHELL_LITERALS: [&str; 14] = [
    "sh",
    "bash",
    "zsh",
    "fish",
    "/bin/sh",
    "/bin/bash",
    "/bin/zsh",
    "-c",
    "-lc",
    "-ilc",
    "cmd",
    "cmd.exe",
    "/c",
    "SHELL",
];

/// The `use` statements of `code`: the text between `use` and its `;`, without white space.
fn use_statements(code: &str) -> Vec<String> {
    word_positions(code, "use")
        .into_iter()
        .filter_map(|at| {
            let end = code[at..].find(';')? + at;
            Some(
                code[at + 3..end]
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect(),
            )
        })
        .collect()
}

fn root_is_this_crate(statement: &str) -> bool {
    ["crate", "super", "self"].iter().any(|root| {
        statement
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with("::"))
    })
}

/// What of `std::process` code may use: nothing that starts a process or holds a child. (The
/// types of a child's pipes the spawner hands out are re-exported from `crate::process`.)
const STD_PROCESS_MAY: [&str; 6] = [
    "id",
    "exit",
    "abort",
    "ExitCode",
    "ExitStatus",
    "Termination",
];

/// What is wrong with the items that follow a `process` segment in `after` (the text after it,
/// white space removed): the module taken whole, or an item that is not one of the harmless ones.
fn std_process_items(after: &str) -> Vec<String> {
    let Some(rest) = after.strip_prefix("::") else {
        return vec!["std::process taken whole".to_string()];
    };
    let items: Vec<&str> = match rest.strip_prefix('{') {
        Some(group) => group.split('}').next().unwrap_or("").split(',').collect(),
        None => vec![rest],
    };
    items
        .into_iter()
        .map(identifier)
        .filter(|name| !name.is_empty() && !STD_PROCESS_MAY.contains(name))
        .map(|name| format!("std::process::{name}"))
        .collect()
}

/// `code` with the white space that only spaces out a path taken out, and a single space kept
/// where it separates two words (`use std :: process` becomes `use std::process`).
fn squeeze(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::new();
    for (i, c) in chars.iter().enumerate() {
        if !c.is_whitespace() {
            out.push(*c);
            continue;
        }
        let before = chars[..i].iter().rev().find(|c| !c.is_whitespace());
        let after = chars[i..].iter().find(|c| !c.is_whitespace());
        if before.is_some_and(|c| word(*c))
            && after.is_some_and(|c| word(*c))
            && !out.ends_with(' ')
        {
            out.push(' ');
        }
    }
    out
}

/// Whether `form` stands in `compact` as a path of its own (not the end of a longer name).
fn has_path(compact: &str, form: &str) -> bool {
    compact.match_indices(form).any(|(at, _)| {
        !compact[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

/// How `code` starts a process other than through `crate::process::Command`.
fn start_problems(code: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let compact = squeeze(code);
    for form in [
        "unix::process",
        "unix::prelude",
        "tokio::process",
        "async_process",
        "duct::",
        "subprocess::",
        "nix::",
        "rustix::",
    ] {
        if has_path(&compact, form) {
            problems.push(form.to_string());
        }
    }
    // `std::process::…` written out in code.
    for prefix in ["std::process", "core::process"] {
        for (at, _) in compact.match_indices(prefix) {
            problems.extend(std_process_items(&compact[at + prefix.len()..]));
        }
    }
    for statement in use_statements(code) {
        let words: Vec<&str> = statement
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty())
            .collect();
        if root_is_this_crate(&statement) {
            if words.contains(&"Command") && !words.contains(&"process") {
                problems.push(format!(
                    "a Command that is not the spawner's: use {statement}"
                ));
            }
        } else {
            // `use std::{io, process::Command}`: a `process` inside a group.
            if words.first().is_some_and(|w| ["std", "core"].contains(w))
                && !statement.starts_with("std::process")
            {
                for (at, _) in statement.match_indices("process") {
                    problems.extend(std_process_items(&statement[at + "process".len()..]));
                }
            }
            if words.contains(&"Command") {
                problems.push(format!("a Command from somewhere else: use {statement}"));
            }
            if words.first() == Some(&"libc") {
                for name in START_CALLS.iter().chain(START_CALLS_BY_PATH.iter()) {
                    if words.contains(name) {
                        problems.push(format!("libc::{name}"));
                    }
                }
            }
        }
        if statement.contains("Commandas") {
            problems.push(format!("Command under another name: use {statement}"));
        }
    }
    for name in START_CALLS.iter().chain(START_CALLS_BY_PATH.iter()) {
        if compact.contains(&format!("libc::{name}")) {
            problems.push(format!("libc::{name}"));
        }
    }
    for name in START_CALLS {
        for at in word_positions(code, name) {
            let after = code[at + name.len()..].trim_start();
            let before = code[..at].trim_end();
            if after.starts_with('(') && !before.ends_with('.') && !before.ends_with("fn") {
                problems.push(format!("{name}("));
            }
        }
    }
    // `Command::new(…)` and its like, which start from a `Command` that is the spawner's.
    for at in word_positions(code, "Command") {
        let after = code[at + "Command".len()..].trim_start();
        let before = code[..at].trim_end();
        if let Some(path) = before.strip_suffix("::") {
            let qualifier: String = path
                .chars()
                .rev()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':')
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if after.starts_with("::")
                && ![
                    "crate::process",
                    "super::process",
                    "self::process",
                    "process",
                ]
                .contains(&qualifier.as_str())
            {
                problems.push(format!("{qualifier}::Command"));
            }
        }
    }
    problems.sort();
    problems.dedup();
    problems
}

/// The string literals of `source` that name a shell or run a line through one.
fn shell_problems(source: &str) -> Vec<String> {
    let masked = code_only(source);
    let mut problems = Vec::new();
    let mut at = 0;
    while let Some(open) = masked[at..].find('"').map(|n| n + at) {
        let Some(close) = masked[open + 1..].find('"').map(|n| n + open + 1) else {
            break;
        };
        let literal = &source[open + 1..close];
        if SHELL_LITERALS.contains(&literal) {
            problems.push(format!("\"{literal}\""));
        }
        at = close + 1;
    }
    let _ = identifier;
    problems
}

#[test]
fn no_source_outside_the_spawner_starts_a_process_or_names_a_shell() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files_under(&root, &mut files);
    assert!(files.len() >= 15, "found the sources: {}", files.len());
    assert!(
        files.iter().any(|f| f.to_string_lossy().contains(SPAWNER)),
        "the spawner is where this test thinks it is"
    );
    let mut found = Vec::new();
    for file in files {
        let name = file.strip_prefix(&root).unwrap().display().to_string();
        if format!("src/{name}").starts_with(SPAWNER) {
            continue;
        }
        let source = fs::read_to_string(&file).unwrap();
        for problem in start_problems(&code_only(&source)) {
            found.push(format!("{name}: {problem}"));
        }
        for problem in shell_problems(&source) {
            found.push(format!("{name}: {problem}"));
        }
    }
    assert_eq!(found, Vec::<String>::new());
}

#[test]
fn the_spawner_itself_is_the_one_place_that_starts_a_process() {
    // The rule above would mean nothing if nothing started a process anywhere.
    let source =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/process/mod.rs"))
            .unwrap();
    assert!(!start_problems(&code_only(&source)).is_empty());
}

/// The text of `source` before its unit tests, as code only.
fn code_before_tests(source: &str) -> String {
    let code = code_only(source);
    match code.find("#[cfg(test)]") {
        Some(at) => code[..at].to_string(),
        None => code,
    }
}

/// Every child is started with one `.spawn(` call, in the spawner's `mod.rs`, where the closure that
/// marks the descriptors close-on-exec between the fork and the program's start is set: a second
/// start would be one that has no such closure.
#[test]
fn the_one_call_that_starts_a_child_is_in_the_spawner_beside_the_closure_that_marks_descriptors() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files_under(&dir, &mut files);
    let mut spawns = Vec::new();
    for file in files {
        let name = file.strip_prefix(&dir).unwrap().display().to_string();
        let code = code_before_tests(&fs::read_to_string(&file).unwrap());
        for _ in code.match_indices(".spawn(") {
            if name.starts_with("process/") {
                spawns.push(name.clone());
            }
        }
    }
    assert_eq!(spawns, vec!["process/mod.rs"], "calls that start a child");
    let source = fs::read_to_string(dir.join("process/mod.rs")).unwrap();
    let code = code_before_tests(&source);
    let call = code.find(".spawn(").unwrap();
    let closure = code.find(".pre_exec(").unwrap();
    assert!(
        closure < call && code[closure..call].contains("F_SETFD"),
        "the closure that marks descriptors is set right before the call that starts the child"
    );
}

/// The step that makes a `fork` safe on macOS (the crate's `fork_ready` module) is taken in the
/// function that starts a child, before the call that starts it, and what it does is to finish the
/// notification library's set-up: a start without it, or a step with no work, is a child that can
/// be lost inside `fork`. With the one call that starts a child (the test above) this is every
/// child's start.
#[test]
fn the_one_call_that_starts_a_child_comes_after_the_step_that_makes_a_fork_safe() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let code = code_before_tests(&fs::read_to_string(dir.join("process/mod.rs")).unwrap());
    let call = code.find(".spawn(").unwrap();
    let function = code[..call]
        .rfind("fn ")
        .expect("the call is in a function");
    assert!(
        code[function..call].contains("fork_ready::before_fork()"),
        "the function that starts a child takes the step before the call that starts it"
    );

    let ready = code_before_tests(&fs::read_to_string(dir.join("fork_ready.rs")).unwrap());
    let start = ready.find("fn before_fork()").expect("the step is there");
    let body = &ready[start..];
    let body = &body[..body.find("\n}").expect("the step's function ends")];
    assert!(
        body.contains(".wait(") && body.contains("notify_is_valid_token(-1)"),
        "the step waits for the call that finishes the set-up: {body}"
    );
}

#[test]
fn the_start_check_flags_each_other_way_to_start_a_process_and_passes_the_spawners_use() {
    let bad = [
        "let c = std::process::Command::new(\"git\");",
        "let c = std :: process :: Command :: new(\"git\");",
        "use std::process::Command;",
        "use std::process::{Command, Stdio};",
        "use std::{io, process::Command};",
        "use std::{\n    io,\n    process::Stdio,\n};",
        "use std::process;",
        "use std::process as p;",
        "use std::process::ChildStdin;",
        "use std::process::{ExitStatus, Child};",
        "use std::{io, process};",
        "let o = std::process::Output { a };",
        "let c = std::process::Stdio::null();",
        "use std::process::Command as C;",
        "use std::os::unix::process::CommandExt;",
        "use std::os::unix::prelude::*;",
        "use tokio::process::Command;",
        "use async_process::Command;",
        "use duct::cmd;",
        "let p = subprocess::Exec::cmd(\"x\");",
        "use nix::unistd::fork;",
        "let pid = unsafe { libc::fork() };",
        "let pid = unsafe { libc::vfork() };",
        "unsafe { libc::posix_spawn(a, b, c, d, e, f) };",
        "unsafe { libc::execvp(a, b) };",
        "let r = unsafe { libc::system(c) };",
        "let r = unsafe { libc::popen(a, b) };",
        "use libc::{fork, getpid};",
        "use libc::system;",
        "unsafe { fork() };",
        "use other::Command;\nlet c = Command::new(\"x\");",
        "use crate::git::Command;",
        "let c = foo::Command::new(\"x\");",
        "let c = tokio::Command::new(\"x\");",
        "use crate::process::Command as C;",
    ];
    for sample in bad {
        assert!(
            !start_problems(&code_only(sample)).is_empty(),
            "missed: {sample}"
        );
    }
    let fine = [
        "use crate::process::{Command, RunOptions};\nlet c = Command::new(p);",
        "use crate::{git::Git, process::Command};\nlet c = Command::new(p);",
        "use super::process::Command;",
        "let c = crate::process::Command::new(p);",
        "let c = process::Command::new(p);",
        "use crate::process;",
        "let t = std::time::Duration::from_secs(1);",
        "let n = std::process::id();",
        "use std::process::{exit, ExitStatus};",
        "use std::{io, process::ExitCode};",
        "let w = Worker::Command { program, args };",
        "match w { Worker::Command { .. } => 1, _ => 2 }",
        "let p = std::os::unix::fs::PermissionsExt::mode(&x);",
        "use std::io::{Read, Write};",
        "use libc::pid_t;",
        "let a = libc::getpid();",
        "// std::process::Command::new is not used here",
        "let s = \"std::process::Command\";",
        "fn fork_point() {}\nlet forked = 1;",
        "let r = x.fork();",
        "fn fork(&self) {}",
        "let processes = 3; let process = 1;",
        "let system = 1; run(system);",
    ];
    for sample in fine {
        assert_eq!(
            start_problems(&code_only(sample)),
            Vec::<String>::new(),
            "{sample}"
        );
    }
}

#[test]
fn the_shell_check_flags_each_shell_name_and_flag_and_passes_other_strings() {
    let bad = [
        "Command::new(\"sh\")",
        "Command::new(\"/bin/sh\").arg(\"-c\")",
        "Command::new(\"bash\")",
        "let shell = \"/bin/zsh\";",
        "args([\"-lc\", line])",
        "args([\"-ilc\", line])",
        "Command::new(\"cmd.exe\").arg(\"/c\")",
        "env::var(\"SHELL\")",
        "let s = r#\"sh\"#;",
    ];
    for sample in bad {
        assert!(!shell_problems(sample).is_empty(), "missed: {sample}");
    }
    let fine = [
        "let s = \"show\";",
        "let s = \"a sh b\";",
        "// \"sh\" and \"-c\" are for the spawner",
        "let c = '\"'; let s = \"git\";",
        "let s = \"--check\";",
        "let n = \"shell\";",
        "let s = \"git\"; let t = \"-C\";",
    ];
    for sample in fine {
        assert_eq!(shell_problems(sample), Vec::<String>::new(), "{sample}");
    }
}
