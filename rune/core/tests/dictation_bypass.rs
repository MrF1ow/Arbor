//! A test program is not an app bundle, so macOS would show a permission prompt for it in the
//! name of the terminal that started it, or switch the real microphone on. These tests keep
//! dictation from asking anything of the system before the bundle check, and keep every test from
//! reaching the real recogniser, the real microphone or the real `open`.
//!
//! How a test is kept from getting past the check:
//!
//! * every method of `Platform` that asks takes a `Cleared`, which only `clear(platform)` makes,
//!   from the platform's own `declared()`. A `Cleared` is not tied to the platform that made it,
//!   so a stand-in that claims both descriptions could pass its own on to the real platform. The
//!   real platform does not trust it: each of its methods that asks or listens starts with a look
//!   at its own `declared()` through `decide` and refuses before it names anything of the system
//!   (`the_real_platform_is_not_asked_without_the_bundle_check` reads `macos.rs` for that, with
//!   planted texts in `the_scan_of_the_real_platform_flags_a_function_that_asks_before_it_looks`).
//!   No test calls those methods: the scan and a reading of `macos.rs` are the proof;
//! * Core's own platform is the real one, and a Core started the ordinary way in a test program
//!   gets the denied event of the first missing usage description, nothing asked;
//! * every other test gives Core a stand-in (`Core::start_with_dictation`);
//! * the source of the crate names the system's classes only in `macos.rs`, only in functions that
//!   take a `Cleared` and start with that look, and builds a `Cleared` only in `platform.rs`'s
//!   `clear`;
//! * the source of every test names none of the system's classes or the crates that bind them,
//!   opens no pane of System Settings, and lets what `privacy_command` makes go no further than
//!   its text (`no_test_asks_the_system_or_opens_system_settings`);
//! * a listener's objects may be used on the UI thread only, and the one promise that it is safe
//!   to hold the listener on any thread is made by the real listener in `macos.rs`, which checks
//!   the thread itself (`no_promise_that_a_listener_is_safe_to_send_is_made_outside_macos_rs`).
//!
//! A mutant of the check is run only against the stand-in tests, which never start the real
//! platform.

mod common;
mod core_support;

use std::fs;
use std::path::Path;

use arbor_core::dictation::{
    clear, decide, microphone_denied_message, privacy_command, run_opener, speech_denied_message,
    system_parts, Declared, Denied,
};
use arbor_core::events::{CoreEvent, DictationEvent};
use arbor_core::{ErrorKind, MainThread};
use common::dictation::{parts, Call, FakeMain, ManualTimers, Standin};
use common::source::{code_only, first_argument, word_positions};
use common::standin::{pid_exists, sh};
use common::{capture_log, Scratch};
use core_support::Setup;

fn dictation_events(run: &core_support::Running) -> Vec<DictationEvent> {
    run.events
        .all()
        .into_iter()
        .filter_map(|e| match e {
            CoreEvent::Dictation(event) => Some(event),
            _ => None,
        })
        .collect()
}

fn denied(code: &str, message: String) -> DictationEvent {
    DictationEvent::Error {
        code: code.into(),
        message,
    }
}

// --- the check, against the stand-in -------------------------------------------------------------

#[test]
fn a_program_without_both_usage_descriptions_is_refused_before_anything_is_asked() {
    let cases = [
        (
            false,
            false,
            denied("speech_denied", speech_denied_message()),
        ),
        (
            false,
            true,
            denied("speech_denied", speech_denied_message()),
        ),
        (
            true,
            false,
            denied("microphone_denied", microphone_denied_message()),
        ),
    ];
    for (speech, microphone, expected) in cases {
        let standin = Standin::new();
        standin.declare(speech, microphone);
        let timers = ManualTimers::new();
        let main = FakeMain::new();
        let run = Setup::new()
            .with_dictation(parts(&standin, &timers))
            .with_main(main.handle())
            .start();
        // Twice, so the first refusal is shown to leave the session free.
        for round in 1..=2 {
            run.core.start_dictation().unwrap();
            run.events.wait_until("the denied event", |all| {
                all.iter()
                    .filter(|e| matches!(e, CoreEvent::Dictation(_)))
                    .count()
                    >= round
            });
        }
        main.flush();
        assert_eq!(
            dictation_events(&run),
            [expected.clone(), expected],
            "speech {speech}, microphone {microphone}"
        );
        // The platform was asked what the bundle declares and nothing else: no question, no
        // recogniser, no engine.
        assert!(!standin.was_asked_anything(), "{:?}", standin.calls());
        assert_eq!(standin.count(&Call::Declared), 2);
        assert!(!run.core.dictation_running());
    }
}

#[test]
fn the_check_clears_a_program_that_declares_both_and_nothing_else() {
    assert!(decide(Declared {
        speech: true,
        microphone: true
    })
    .is_ok());
    // What a refusal names is the first description that is missing, with v0.6.3's code and text:
    // the real platform answers a method that listens with them.
    for (speech, microphone, refusal, code, message) in [
        (
            false,
            false,
            Denied::Speech,
            "speech_denied",
            speech_denied_message(),
        ),
        (
            false,
            true,
            Denied::Speech,
            "speech_denied",
            speech_denied_message(),
        ),
        (
            true,
            false,
            Denied::Microphone,
            "microphone_denied",
            microphone_denied_message(),
        ),
    ] {
        assert_eq!(decide(Declared { speech, microphone }), Err(refusal));
        assert_eq!((refusal.code(), refusal.message()), (code, message.clone()));
        assert_eq!(refusal.event(), denied(code, message));
        let standin = Standin::new();
        standin.declare(speech, microphone);
        assert_eq!(clear(&standin).unwrap_err(), refusal);
    }
    assert!(clear(&Standin::new()).is_ok());
    // Both are false for the program that runs these tests, which is no bundle.
    let system = system_parts().platform;
    assert!(clear(&*system).is_err());
}

// --- the real platform, in a test program --------------------------------------------------------

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "dictation is only on macOS")]
fn a_start_in_a_test_program_gives_v063s_denied_message_and_lets_the_next_start_through() {
    // The tripwire: this program must not be a bundle that declares what dictation asks for, or
    // the real platform would be asked. A test program has no `Info.plist` of its own.
    let declared = system_parts().platform.declared();
    assert_eq!(
        declared,
        Declared {
            speech: false,
            microphone: false
        },
        "this test program declares usage descriptions: the real platform could be asked"
    );
    // Core the ordinary way: its own platform and its own timers, no stand-in.
    let run = Setup::new().with_main(MainThread::inline()).start();
    for round in 1..=2 {
        run.core.start_dictation().unwrap();
        run.events.wait_until("the denied event", |all| {
            all.iter()
                .filter(|e| matches!(e, CoreEvent::Dictation(_)))
                .count()
                >= round
        });
        assert!(!run.core.dictation_running());
    }
    let expected = denied("speech_denied", speech_denied_message());
    assert_eq!(dictation_events(&run), [expected.clone(), expected]);
}

// --- the source ----------------------------------------------------------------------------------

/// The names of what asks or listens in the system's frameworks.
const SYSTEM_NAMES: [&str; 12] = [
    "authorizationStatus",
    "authorizationStatusForMediaType",
    "requestAuthorization",
    "requestAccessForMediaType_completionHandler",
    "SFSpeechRecognizer",
    "SFSpeechAudioBufferRecognitionRequest",
    "AVAudioEngine",
    "AVCaptureDevice",
    "startAndReturnError",
    "recognitionTaskWithRequest_resultHandler",
    "installTapOnBus_bufferSize_format_block",
    "AVAudioSession",
];

fn read(path: &str) -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path))
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// The text of each function of `code`: its name, and from `fn` to the end of its body.
fn functions(code: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for at in word_positions(code, "fn") {
        let rest = &code[at + 2..];
        let name: String = rest
            .trim_start()
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            // A function type (`fn(u64)`), not a function.
            continue;
        }
        let Some(open) = code[at..].find('{').map(|n| n + at) else {
            continue;
        };
        // A declaration with no body (`fn x();`) ends at its `;` before any `{`.
        if code[at..open].contains(';') {
            continue;
        }
        let mut depth = 0;
        let mut end = open;
        for (i, c) in code[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        out.push((name, code[at..end].to_string()));
    }
    out
}

/// Whether `function` (a function of `code_only` text) starts with the look at the program's own
/// usage descriptions: the very first thing in its body is an `if` on `decide(self.declared())`
/// whose block answers the denial and returns, so nothing of the system is named before it.
fn starts_with_the_look(function: &str) -> bool {
    let Some(body) = function.find('{').map(|at| function[at + 1..].trim_start()) else {
        return false;
    };
    let Some(rest) = body
        .strip_prefix("if")
        .filter(|r| r.starts_with(char::is_whitespace))
    else {
        return false;
    };
    let Some(open) = rest.find('{') else {
        return false;
    };
    let head: String = rest[..open]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let on_its_own_declared = head == "decide(self.declared()).is_err()"
        || (head.starts_with("letErr(") && head.ends_with("=decide(self.declared())"));
    let mut depth = 0;
    let mut block = "";
    for (i, c) in rest[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    block = &rest[open..open + i];
                    break;
                }
            }
            _ => {}
        }
    }
    let compact: String = block.chars().filter(|c| !c.is_whitespace()).collect();
    let answers = compact.contains("Permission::Denied") || compact.contains("ListenError::Failed");
    on_its_own_declared && answers && !word_positions(block, "return").is_empty()
}

/// The functions of a source of the real platform that name what asks or listens, and what is
/// wrong with each: it takes no `Cleared`, or it does not start with the look at its own
/// declarations.
fn asking_problems(source: &str) -> (Vec<String>, Vec<String>) {
    let mut asking = Vec::new();
    let mut problems = Vec::new();
    for (name, text) in functions(&code_only(source)) {
        if !SYSTEM_NAMES
            .iter()
            .any(|n| !word_positions(&text, n).is_empty())
        {
            continue;
        }
        let signature = &text[..text.find('{').unwrap()];
        if !signature.contains("Cleared") {
            problems.push(format!("{name} asks the system without a `Cleared`"));
        }
        if !starts_with_the_look(&text) {
            problems.push(format!(
                "{name} does not start with a look at its own declared() through decide"
            ));
        }
        asking.push(name);
    }
    (asking, problems)
}

#[test]
fn the_real_platform_is_not_asked_without_the_bundle_check() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    common::source::rust_files_under(&root.join("src"), &mut files);
    let mut named_in = Vec::new();
    for file in &files {
        let source = fs::read_to_string(file).unwrap();
        let code = code_only(&source);
        let relative = file
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for name in SYSTEM_NAMES {
            if !word_positions(&code, name).is_empty() {
                named_in.push((relative.clone(), name));
            }
        }
    }
    // The system's asking and listening is named in `macos.rs` and nowhere else.
    for (file, name) in &named_in {
        assert_eq!(file, "src/dictation/macos.rs", "{name} is named in {file}");
    }
    assert!(
        !named_in.is_empty(),
        "the names this test looks for are not in macos.rs any more"
    );

    // Each function there that names one takes the proof of the check, and looks at the
    // program's own usage descriptions before it names anything: a `Cleared` made from another
    // platform's claim is not trusted.
    let (asking, problems) = asking_problems(&read("src/dictation/macos.rs"));
    assert_eq!(problems, Vec::<String>::new());
    for name in ["speech_permission", "microphone_permission", "listen"] {
        assert!(asking.iter().any(|n| n == name), "{name} is not found");
    }

    // A proof of the check is made in one place: `clear`, after the platform's own answer.
    let mut makers = Vec::new();
    for file in &files {
        let code = code_only(&fs::read_to_string(file).unwrap());
        for (name, text) in functions(&code) {
            if text.contains("Cleared(") {
                makers.push(name);
            }
        }
    }
    assert_eq!(makers, ["clear"]);
    let platform = code_only(&read("src/dictation/platform.rs"));
    let clear_fn = functions(&platform)
        .into_iter()
        .find(|(name, _)| name == "clear")
        .unwrap()
        .1;
    assert!(clear_fn.contains("platform.declared()"));
    assert!(clear_fn.contains("decide("));
    // `Cleared` itself can't be built by a test: its field is private.
    assert!(platform.contains("pub struct Cleared(());"));
}

#[test]
fn the_scan_of_the_real_platform_flags_a_function_that_asks_before_it_looks() {
    // Texts the scan reads: none of them is code that runs.
    let ask = "let status = unsafe { SFSpeechRecognizer::authorizationStatus() };";
    let look = "if decide(self.declared()).is_err() { answer(Permission::Denied); return; }";
    let bad = [
        // No look at all.
        format!("fn speech_permission(&self, _ok: &Cleared, answer: A) {{ {ask} }}"),
        // The look comes after the system is named.
        format!("fn speech_permission(&self, _ok: &Cleared, answer: A) {{ {ask} {look} }}"),
        // The look is a comment, or its result is dropped.
        format!("fn speech_permission(&self, _ok: &Cleared, answer: A) {{ // {look}\n {ask} }}"),
        format!(
            "fn speech_permission(&self, _ok: &Cleared, answer: A) {{ let _ = decide(self.declared()); {ask} }}"
        ),
        // The look answers the denial and goes on to ask, or does not answer.
        format!(
            "fn speech_permission(&self, _ok: &Cleared, answer: A) {{ if decide(self.declared()).is_err() {{ answer(Permission::Denied); }} {ask} }}"
        ),
        format!(
            "fn speech_permission(&self, _ok: &Cleared, answer: A) {{ if decide(self.declared()).is_err() {{ log(); }} {ask} }}"
        ),
        format!(
            "fn speech_permission(&self, _ok: &Cleared, answer: A) {{ if decide(self.declared()).is_err() {{ return; }} {ask} }}"
        ),
        // The look is at another platform's declarations, or at a claim.
        format!(
            "fn speech_permission(&self, _ok: &Cleared, answer: A) {{ if decide(other.declared()).is_err() {{ answer(Permission::Denied); return; }} {ask} }}"
        ),
        format!(
            "fn speech_permission(&self, _ok: &Cleared, answer: A) {{ if decide(Declared {{ speech: true, microphone: true }}).is_err() {{ answer(Permission::Denied); return; }} {ask} }}"
        ),
        // The look is there but the function takes no `Cleared`.
        format!("fn speech_permission(&self, answer: A) {{ {look} {ask} }}"),
        // A function that listens, with no look.
        "fn listen(&self, _ok: &Cleared) { let engine = unsafe { AVAudioEngine::new() }; }"
            .to_string(),
        // One function of two that has it.
        format!(
            "fn a(&self, _ok: &Cleared, answer: A) {{ {look} {ask} }}\nfn b(&self, _ok: &Cleared, answer: A) {{ {ask} }}"
        ),
    ];
    for sample in &bad {
        assert!(!asking_problems(sample).1.is_empty(), "missed: {sample}");
    }
    let fine = [
        format!("fn speech_permission(&self, _ok: &Cleared, answer: A) {{ {look} {ask} }}"),
        "fn listen(&self, _ok: &Cleared) -> Result<L, ListenError> {\n if let Err(denied) = decide(self.declared()) {\n return Err(ListenError::Failed { code: denied.code(), message: denied.message() });\n }\n let engine = unsafe { AVAudioEngine::new() };\n }"
            .to_string(),
        // Names nothing of the system: no look is owed.
        "fn describes(key: &str) -> bool { key.is_empty() }".to_string(),
        "fn answering(a: A) { let note = \"SFSpeechRecognizer::authorizationStatus\"; }".to_string(),
    ];
    for sample in &fine {
        assert_eq!(asking_problems(sample).1, Vec::<String>::new(), "{sample}");
    }
}

/// The crates that bind the system's speech and audio classes. A test has no use for any of them.
const SYSTEM_CRATES: [&str; 3] = ["objc2_speech", "objc2_av_foundation", "objc2_avf_audio"];

/// The panes of System Settings that `open` is given a link to.
const PANES: [&str; 3] = ["microphone", "speech", "dictation"];

/// What `privacy_command(…)` may be followed by in a test: what it gives is a command that
/// starts the real `open`, so a test only reads its text or its error.
const COMMAND_TAILS: [&str; 3] = [".unwrap().display()", ".unwrap_err()", ".is_err()"];

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether the name at `at` is the one a `fn` declares.
fn is_declared(code: &str, at: usize) -> bool {
    code[..at]
        .trim_end()
        .strip_suffix("fn")
        .is_some_and(|before| !before.ends_with(is_ident))
}

/// Where each `use` item of `code` stands.
fn use_items(code: &str) -> Vec<std::ops::Range<usize>> {
    word_positions(code, "use")
        .into_iter()
        .filter_map(|at| code[at..].find(';').map(|end| at..at + end))
        .collect()
}

/// For a name at `name_end` that is called, where its `(` and the end of its call stand.
fn call_after(code: &str, name_end: usize) -> Option<(usize, usize)> {
    let rest = code[name_end..].trim_start();
    let open = code.len() - rest.len();
    if !rest.starts_with('(') {
        return None;
    }
    let mut depth = 0;
    for (i, c) in code[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open, open + i + 1));
                }
            }
            _ => {}
        }
    }
    None
}

/// The text of the string literal that is the first argument of the call that opens at `open`.
fn first_literal<'a>(source: &'a str, code: &str, open: usize) -> Option<&'a str> {
    let rest = code[open + 1..].trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let quote = code.len() - rest.len();
    let end = quote + 1 + rest[1..].find('"')?;
    Some(&source[quote + 1..end])
}

/// The pane of the api's form of the call, `open_privacy_settings(core, OpenPrivacySettingsArgs {
/// pane: "x".into() })`: the literal, when the second argument is that struct literal, with the
/// pane a string literal made with `.into()` and nothing else in it.
fn api_pane<'a>(source: &'a str, code: &str, open: usize, end: usize) -> Option<&'a str> {
    let inside = &code[open + 1..end - 1];
    let first = first_argument(inside, 0);
    let rest = inside[first.len()..].strip_prefix(',')?.trim_start();
    let rest = rest
        .strip_prefix("OpenPrivacySettingsArgs")?
        .trim_start()
        .strip_prefix('{')?
        .trim_start()
        .strip_prefix("pane")?
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let quote = open + 1 + (inside.len() - rest.len());
    let close = quote + 1 + rest[1..].find('"')?;
    let after: String = code[close + 1..end - 1]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if ![".into()}", ".into(),}", ".into()},", ".into(),},"].contains(&after.as_str()) {
        return None;
    }
    Some(&source[quote + 1..close])
}

/// The ways, besides `std::process` and a `Command`, that a test can start a program. A source
/// that names `FolderOpener` or `OpenCommand` names none of them: what an opener is handed on a Mac
/// is `/usr/bin/open`, and a test that starts it opens the owner's Finder, whether the opener or
/// the test itself does so. A helper in another file is out of this rule's sight:
/// [`OPENER_SOURCES`] is for that.
const OTHER_WAYS_TO_START_A_PROGRAM: [&str; 13] = [
    "libc",
    "posix_spawn",
    "posix_spawnp",
    "run_opener",
    "execv",
    "execve",
    "execvp",
    "execl",
    "execle",
    "execlp",
    "system",
    "popen",
    "vfork",
];

/// The test sources that may name `FolderOpener` or `OpenCommand`. An opener could hand its
/// command to a helper in another file, which a look at one file can't see, so a new source that
/// names one is flagged until someone has read where its command goes and added it here.
const OPENER_SOURCES: [&str; 1] = ["core/tests/api_library.rs"];

/// Whether `code` (as [`code_only`] gives it) names an opener or the command it is handed.
fn names_an_opener(code: &str) -> bool {
    ["FolderOpener", "OpenCommand"]
        .iter()
        .any(|name| !word_positions(code, name).is_empty())
}

/// What the test source `name` (its path under `rune/`) may not do: see [`test_problems`] and
/// [`OPENER_SOURCES`].
fn test_file_problems(name: &str, source: &str) -> Vec<String> {
    let mut problems = test_problems(source);
    if names_an_opener(&code_only(source)) && !OPENER_SOURCES.contains(&name) {
        problems.push("names an opener and is not in OPENER_SOURCES".to_string());
    }
    problems
}

/// QA's planted file: the whole of a test whose own opener runs the program it is handed. Text only.
const PLANTED_OPENER: &str = r####"// planted by QA, never compiled: a test's own opener that runs the system's program
mod common;
mod core_support;
use common::library_in;
use arbor_core::api::library::{open_command, open_folder, FolderOpener, OpenCommand, OpenFolderArgs};
struct Real;
impl FolderOpener for Real { fn open(&self, c: &OpenCommand, f: &Fleet) -> Result<(), ApiError> { std::process::Command::new(&c.program).args(&c.args).status().unwrap(); Ok(()) } }
#[test]
fn t() { let run = core_support::Setup::new().start(); let root = library_in(&run.scratch, "lib"); run.core.set_folder_opener(Arc::new(Real)); open_folder(&run.core, OpenFolderArgs { path: root.to_str().unwrap().into() }).unwrap(); }"####;

/// QA's plant of the second review: the opener hands the command to a helper, which starts it.
/// Text only.
const PLANTED_HELPER: &str = r####"// planted by QA, never compiled: a test whose opener hands the command to a helper that starts it
mod common;
mod core_support;
use common::library_in;
use std::sync::Arc;
use arbor_core::api::library::{open_folder, FolderOpener, OpenCommand, OpenFolderArgs};
use arbor_core::process::Fleet;
use arbor_core::ApiError;
struct Real;
impl FolderOpener for Real {
    fn open(&self, c: &OpenCommand, _f: &Fleet) -> Result<(), ApiError> {
        launch(c)
    }
}
fn launch(c: &OpenCommand) -> Result<(), ApiError> {
    let p = &c.program;
    std::process::Command::new(p).args(&c.args).status().unwrap();
    Ok(())
}
#[test]
fn opens_for_real() {
    let run = core_support::Setup::new().start();
    run.core.set_folder_opener(Arc::new(Real));
    let root = library_in(&run.scratch, "lib");
    open_folder(&run.core, OpenFolderArgs { path: root.to_str().unwrap().into() }).unwrap();
}"####;

/// QA's other plant of the second review: a test records the command, then runs what it recorded.
/// Text only.
const PLANTED_RERUN: &str = r####"// planted by QA, never compiled: a test that records the command, then runs what it recorded
mod common;
mod core_support;
use common::library_in;
use std::sync::{Arc, Mutex};
use arbor_core::api::library::{open_folder, FolderOpener, OpenCommand, OpenFolderArgs};
use arbor_core::process::Fleet;
use arbor_core::ApiError;
#[derive(Default)]
struct Recorder(Mutex<Vec<OpenCommand>>);
impl FolderOpener for Recorder {
    fn open(&self, command: &OpenCommand, _fleet: &Fleet) -> Result<(), ApiError> {
        self.0.lock().unwrap().push(command.clone());
        Ok(())
    }
}
#[test]
fn opens_what_it_saw() {
    let run = core_support::Setup::new().start();
    let recorder = Arc::new(Recorder::default());
    run.core.set_folder_opener(recorder.clone());
    let root = library_in(&run.scratch, "lib");
    open_folder(&run.core, OpenFolderArgs { path: root.to_str().unwrap().into() }).unwrap();
    let seen = recorder.0.lock().unwrap().clone();
    let first = seen[0].clone();
    let to_run = first.program;
    std::process::Command::new(to_run).args(first.args).status().unwrap();
}"####;

/// A recorder that starts nothing, whose field is named like a word a list of names would flag.
/// Text only.
const HARMLESS_RECORDER: &str = r####"// QA's harmless recorder, never compiled: its field is called `output`
use std::sync::{Arc, Mutex};
use arbor_core::api::library::{FolderOpener, OpenCommand};
use arbor_core::process::Fleet;
use arbor_core::ApiError;
#[derive(Default)]
struct Recorder { output: Mutex<Vec<OpenCommand>> }
impl FolderOpener for Recorder {
    fn open(&self, command: &OpenCommand, _fleet: &Fleet) -> Result<(), ApiError> {
        self.output.lock().unwrap().push(command.clone());
        Ok(())
    }
}"####;

/// What a test source names that would ask the system, or open System Settings. Comments and the
/// insides of strings are not looked at, so a sample in a string is not a finding.
///
/// * None of the system's classes or methods, nor the crates that bind them.
/// * `open_privacy_settings` is called, as a method or a function, with a string literal that is
///   no pane; the api's form takes the core first and then `OpenPrivacySettingsArgs { pane:
///   "<no pane>".into() }`, written out in the call. A pane in a variable, or the name used as a
///   value, may be any of the three.
/// * `privacy_command(…)` is followed by what reads its text or its error and nothing else, so
///   the command it makes never reaches `run_opener`. `OPENER` is not named, and no `Command` is
///   made of the program `open`.
fn test_problems(source: &str) -> Vec<String> {
    let code = code_only(source);
    let mut problems = Vec::new();
    for name in SYSTEM_NAMES.iter().chain(&SYSTEM_CRATES).chain(&["OPENER"]) {
        if !word_positions(&code, name).is_empty() {
            problems.push(format!("names {name}"));
        }
    }
    for at in word_positions(&code, "open_privacy_settings") {
        if is_declared(&code, at) {
            continue;
        }
        let call = call_after(&code, at + "open_privacy_settings".len());
        let pane = call.and_then(|(open, end)| {
            first_literal(source, &code, open).or_else(|| api_pane(source, &code, open, end))
        });
        match pane {
            Some(pane) if !PANES.contains(&pane) => {}
            Some(pane) => problems.push(format!("opens the pane {pane}")),
            None => problems.push("opens a pane that is not a literal".to_string()),
        }
    }
    let uses = use_items(&code);
    for at in word_positions(&code, "privacy_command") {
        if is_declared(&code, at) || uses.iter().any(|item| item.contains(&at)) {
            continue;
        }
        let tail = call_after(&code, at + "privacy_command".len()).map(|(_, end)| {
            let tail: String = code[end..].chars().filter(|c| !c.is_whitespace()).collect();
            COMMAND_TAILS
                .iter()
                .any(|allowed| tail.starts_with(allowed))
        });
        if tail != Some(true) {
            problems.push("lets the command of privacy_command go on".to_string());
        }
    }
    for at in word_positions(&code, "Command") {
        let Some(rest) = code[at + "Command".len()..].trim_start().strip_prefix("::") else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix("new") else {
            continue;
        };
        let open = call_after(&code, code.len() - rest.len());
        let program = open.and_then(|(open, _)| first_literal(source, &code, open));
        if program.is_some_and(|p| p == "open" || p.ends_with("/open")) {
            problems.push("starts the program open".to_string());
        }
    }
    // A source that names an opener or the command it is handed starts no program of any kind:
    // its openers only record. A test that needs git there takes it from the shared helper.
    if names_an_opener(&code) {
        if common::source::names_path(&code, "std::process") {
            problems.push("names std::process where an opener is named".to_string());
        }
        if !word_positions(&code, "Command").is_empty() {
            problems.push("names a Command where an opener is named".to_string());
        }
        for word in OTHER_WAYS_TO_START_A_PROGRAM {
            if !word_positions(&code, word).is_empty() {
                problems.push(format!("names {word} where an opener is named"));
            }
        }
    }
    problems
}

#[test]
fn no_test_asks_the_system_or_opens_system_settings() {
    // Every crate's tests: the app's can reach an opener as well as Core's.
    let tests: Vec<_> = common::source::workspace_sources()
        .into_iter()
        .filter(|(name, _)| name.contains("/tests/"))
        .collect();
    for crate_tests in ["core/tests/", "app/tests/"] {
        let count = tests.iter().filter(|t| t.0.starts_with(crate_tests));
        assert!(count.count() > 5, "{crate_tests} was not found");
    }
    let mut found = Vec::new();
    for (name, source) in &tests {
        for problem in test_file_problems(name, source) {
            found.push(format!("{name}: {problem}"));
        }
    }
    assert_eq!(found, Vec::<String>::new());
    for name in OPENER_SOURCES {
        let source = tests.iter().find(|t| t.0 == name);
        assert!(
            source.is_some_and(|(_, source)| names_an_opener(&code_only(source))),
            "{name} names no opener any more: take it out of OPENER_SOURCES"
        );
    }
}

/// An opener that hands its command to a runner in another file, which names no opener itself.
#[test]
fn a_new_test_source_that_names_an_opener_is_flagged_until_it_is_listed() {
    let split = "impl FolderOpener for Real { fn open(&self, c: &OpenCommand, _f: &Fleet) -> R { common::runner::run_it(&c.program, &c.args); Ok(()) } }";
    assert_eq!(test_problems(split), Vec::<String>::new());
    for name in ["core/tests/planted.rs", "app/tests/common/api_library.rs"] {
        for source in [split, "fn f(c: &OpenCommand) { common::runner::run_it(c) }"] {
            assert_eq!(
                test_file_problems(name, source).len(),
                1,
                "{name}: {source}"
            );
        }
        let unnamed = "// FolderOpener\nlet said = \"OpenCommand\";";
        assert_eq!(test_file_problems(name, unnamed), Vec::<String>::new());
    }
    assert_eq!(
        test_file_problems(OPENER_SOURCES[0], split),
        Vec::<String>::new()
    );
}

#[test]
fn the_test_scan_flags_each_way_to_ask_or_open_and_passes_a_harmless_test() {
    let bad = [
        // The system's classes and methods, called from a test through the crate's own
        // dependencies.
        "let s = objc2_speech::SFSpeechRecognizer::authorizationStatus();",
        "unsafe { SFSpeechRecognizer::requestAuthorization(&block) };",
        "AVCaptureDevice::requestAccessForMediaType_completionHandler(kind, &b);",
        "let started = unsafe { engine.startAndReturnError() };",
        // The crates that bind them, whatever is taken from them.
        "use objc2_speech as speech;",
        "use objc2_av_foundation::*;",
        "use objc2_avf_audio::*;",
        // A pane opened by the real `open`.
        "core.open_privacy_settings(\"speech\").unwrap();",
        "core.open_privacy_settings(\"dictation\")",
        "for pane in [\"microphone\", \"speech\", \"dictation\"] {\n    core.open_privacy_settings(pane).unwrap();\n}",
        "core.open_privacy_settings(&pane)",
        "core.open_privacy_settings(&format!(\"speech{}\", \"\"))",
        "let open = Core::open_privacy_settings;\nopen(&core, \"camera\")",
        "Core::open_privacy_settings(&core, \"camera\")",
        "open_privacy_settings(\"speech\", &log)",
        // The api's form, with a pane that opens, one that is not a literal, and a struct made
        // elsewhere.
        "open_privacy_settings(&core, OpenPrivacySettingsArgs { pane: \"speech\".into() })",
        "dictation::open_privacy_settings(&core, OpenPrivacySettingsArgs { pane: \"dictation\".into() })",
        "open_privacy_settings(&core, OpenPrivacySettingsArgs { pane: pane.into() })",
        "open_privacy_settings(&core, OpenPrivacySettingsArgs { pane: \"camera\".into(), other })",
        "open_privacy_settings(&core, OpenPrivacySettingsArgs { pane: \"camera\".to_string() })",
        "open_privacy_settings(&core, args)",
        // What `privacy_command` makes, run by the opener.
        "run_opener(privacy_command(\"speech\").unwrap(), &log).unwrap();",
        "let command = privacy_command(\"speech\").unwrap();\nrun_opener(command, &log).unwrap();",
        "let make = privacy_command;",
        "panes.iter().map(privacy_command)",
        // The real `open`, by other means.
        "run_opener(Command::new(OPENER).arg(\"x\"), &log)",
        "run_opener(Command::new(\"open\").arg(\"x\"), &log)",
        "let c = arbor_core::process::Command::new(\"/usr/bin/open\");",
        // A source that names an opener or its command and starts a program in any way: the
        // program it was handed is `/usr/bin/open` on a Mac. The opener itself, a helper, the test
        // body and a recorded command run again all count.
        PLANTED_OPENER,
        PLANTED_HELPER,
        PLANTED_RERUN,
        "use std::process::Command as C;\nimpl FolderOpener for Real { fn open(&self, c: &OpenCommand, _f: &Fleet) -> R { C::new(&c.program).spawn().unwrap(); Ok(()) } }",
        "impl arbor_core::api::library::FolderOpener for Real { fn open(&self, c: &OpenCommand, f: &Fleet) -> R { arbor_core::process::run(Command::new(&c.program), o); Ok(()) } }",
        "use std::{fs, process};\nlet o: Arc<dyn FolderOpener> = recorder;\nlet c = process::Command::new(x);",
        "impl<T> FolderOpener for Real<T> { fn open(&self, c: &OpenCommand, f: &Fleet) -> R { unsafe { libc::execv(p, a) }; Ok(()) } }",
        "let seen: Vec<OpenCommand> = recorder.0.lock().unwrap().clone();\nlet opened = Command::new(&seen[0].program).status();",
        "let seen: Vec<OpenCommand> = recorder.0.lock().unwrap().clone();\nrun_opener(seen[0].clone(), &log);",
        "let o: Arc<dyn FolderOpener> = r;\nunsafe { libc::posix_spawn(&mut pid, path, a, b, c, d) };",
        "let o: Arc<dyn FolderOpener> = r;\nstd::process::exit(1);",
    ];
    for sample in bad {
        assert!(!test_problems(sample).is_empty(), "missed: {sample}");
    }
    let fine = [
        "let error = run.core.open_privacy_settings(\"camera\").unwrap_err();",
        "assert_eq!(core.open_privacy_settings(\"nowhere\").unwrap_err().kind, ErrorKind::Invalid);",
        "open_privacy_settings(&run.core, OpenPrivacySettingsArgs { pane: \"camera\".into() }).unwrap_err()",
        "open_privacy_settings(\n    &run.core,\n    OpenPrivacySettingsArgs {\n        pane: \"camera\".into(),\n    },\n)",
        "assert_eq!(privacy_command(pane).unwrap().display(), format!(\"open {link}\"));",
        "let link = privacy_command(\"speech\").unwrap().display();",
        "let refused = privacy_command(\"camera\").unwrap_err();",
        "use arbor_core::dictation::{clear, privacy_command, run_opener, system_parts};",
        "run_opener(Command::new(&program).arg(&link), &log).unwrap();",
        "let shell = arbor_core::process::Command::new(\"sh\").arg(\"-c\");",
        "let opened = Command::new(&scratch.join(\"opener\"));",
        "// objc2_speech::SFSpeechRecognizer::authorizationStatus() asks the system.",
        "let names = [\"SFSpeechRecognizer\", \"AVCaptureDevice\", \"objc2_speech\"];",
        "let hidden = \"core.open_privacy_settings(\\\"speech\\\")\";",
        "fn open_privacy_settings_unavailable_off_macos() {}",
        "let authorization_status_text = \"unknown\";",
        "let request_authorization_count = 2;",
        // A test's own opener that records, and a test that reads what it recorded.
        "impl FolderOpener for Recorder { fn open(&self, command: &OpenCommand, _fleet: &Fleet) -> Result<(), ApiError> { self.0.lock().unwrap().push(command.clone()); Ok(()) } }",
        HARMLESS_RECORDER,
        "let seen = recorder.0.lock().unwrap().clone();\nassert!(seen[0].program.is_absolute());\nlet o: Arc<dyn FolderOpener> = recorder;\nstd::thread::spawn(move || ());",
        "// impl FolderOpener for Real { fn open() { Command::new(&c.program) } }",
        "use arbor_core::api::library::{FolderOpener, OpenCommand};\nlet o: Arc<dyn FolderOpener> = recorder;",
        // A source that names no opener may run what it likes (git, a stand-in).
        "let git = Command::new(GIT).arg(\"init\");",
    ];
    for sample in fine {
        assert_eq!(test_problems(sample), Vec::<String>::new(), "{sample}");
    }
}

/// Where a source of `src/dictation/` promises by `unsafe impl` that a type is safe to send to
/// another thread, or to share, when it isn't the real listener in `macos.rs`.
fn promise_problems(path: &str, source: &str) -> Vec<String> {
    let code = code_only(source);
    let mut problems = Vec::new();
    for at in word_positions(&code, "unsafe") {
        let Some(rest) = code[at + "unsafe".len()..]
            .trim_start()
            .strip_prefix("impl")
        else {
            continue;
        };
        let head: String = rest
            .chars()
            .take_while(|c| *c != '{' && *c != ';')
            .filter(|c| !c.is_whitespace())
            .collect();
        let is_real_listener =
            path == "src/dictation/macos.rs" && (head == "SendforLive" || head == "SyncforLive");
        if !is_real_listener {
            problems.push(format!("{path}: unsafe impl {head}"));
        }
    }
    problems
}

#[test]
fn no_promise_that_a_listener_is_safe_to_send_is_made_outside_macos_rs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    common::source::rust_files_under(&root.join("src/dictation"), &mut files);
    assert!(files.len() >= 6, "the sources of dictation were not found");
    let mut found = Vec::new();
    for file in files {
        let path = file.strip_prefix(root).unwrap().display().to_string();
        found.extend(promise_problems(&path, &fs::read_to_string(&file).unwrap()));
    }
    assert_eq!(found, Vec::<String>::new());
}

#[test]
fn the_promise_check_flags_a_promise_for_any_type_and_passes_the_real_listener() {
    let bad = [
        (
            "src/dictation/platform.rs",
            "unsafe impl<T> Send for MainOnly<T> {}",
        ),
        (
            "src/dictation/platform.rs",
            "unsafe impl<T> Sync for MainOnly<T> {}\n",
        ),
        ("src/dictation/session.rs", "unsafe impl Send for Live {}"),
        ("src/dictation/macos.rs", "unsafe impl Send for Objects {}"),
        (
            "src/dictation/macos.rs",
            "unsafe impl<T> Send for Wrapper<T> {}",
        ),
        (
            "src/dictation/macos.rs",
            "unsafe\nimpl Sync for LiveElsewhere {}",
        ),
    ];
    for (path, sample) in bad {
        assert!(
            !promise_problems(path, sample).is_empty(),
            "missed: {sample}"
        );
    }
    let fine = [
        ("src/dictation/macos.rs", "unsafe impl Send for Live {}"),
        (
            "src/dictation/macos.rs",
            "// SAFETY: the objects are used on the UI thread only.\nunsafe impl Sync for Live {}",
        ),
        (
            "src/dictation/platform.rs",
            "// unsafe impl<T> Send for MainOnly<T> {}",
        ),
        (
            "src/dictation/session.rs",
            "let text = \"unsafe impl Send for X {}\";",
        ),
        (
            "src/dictation/platform.rs",
            "pub trait Listening: Send + Sync {}",
        ),
    ];
    for (path, sample) in fine {
        assert_eq!(
            promise_problems(path, sample),
            Vec::<String>::new(),
            "{sample}"
        );
    }
}

#[test]
fn the_audio_tap_takes_no_lock_and_logs_nothing() {
    let session = code_only(&read("src/dictation/session.rs"));
    let audio = functions(&session)
        .into_iter()
        .find(|(name, text)| name == "audio" && text.contains("buffers"))
        .expect("the tap's call")
        .1;
    for word in [
        "lock", "Mutex", "log", "state", "sink", "send", "println", "eprintln",
    ] {
        assert!(
            word_positions(&audio, word).is_empty(),
            "the tap's call names {word}: {audio}"
        );
    }
}

// --- open_privacy_settings, up to the link -------------------------------------------------------

#[test]
fn each_pane_is_opened_by_the_open_program_with_its_link() {
    for (pane, link) in [
        (
            "microphone",
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
        ),
        (
            "speech",
            "x-apple.systempreferences:com.apple.preference.security?Privacy_SpeechRecognition",
        ),
        (
            "dictation",
            "x-apple.systempreferences:com.apple.Keyboard-Settings.extension?Dictation",
        ),
    ] {
        // The child is described, not started.
        assert_eq!(
            privacy_command(pane).unwrap().display(),
            format!("open {link}")
        );
    }
    let refused = privacy_command("camera").unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Invalid);
    assert_eq!(refused.message, "Unknown privacy pane: camera");
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "dictation is only on macOS")]
fn an_unknown_pane_is_refused_before_any_child_is_started() {
    let run = Setup::new().start();
    let refused = run.core.open_privacy_settings("camera").unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Invalid);
    assert_eq!(refused.message, "Unknown privacy pane: camera");
}

#[test]
fn the_opener_waits_for_its_child_and_leaves_no_zombie() {
    let scratch = Scratch::new();
    let program = sh(
        &scratch.root,
        "opener",
        &format!(
            "echo $$ > '{0}/pid'\nprintf '%s' \"$1\" > '{0}/arg'",
            scratch.root.display()
        ),
    );
    let link = privacy_command("speech").unwrap().display();
    let link = link.strip_prefix("open ").unwrap().to_string();
    let (log, lines) = capture_log();
    let command = arbor_core::process::Command::new(&program).arg(&link);
    run_opener(command, &log).unwrap();
    assert_eq!(fs::read_to_string(scratch.root.join("arg")).unwrap(), link);
    let pid: u32 = fs::read_to_string(scratch.root.join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // The child was waited for: not even a zombie is left.
    assert!(!pid_exists(pid));
    assert!(lines.lines().is_empty());
}

#[test]
fn an_opener_that_fails_is_logged_and_one_that_cannot_start_is_an_error() {
    let scratch = Scratch::new();
    let (log, lines) = capture_log();
    let failing = sh(&scratch.root, "failing", "exit 3");
    run_opener(arbor_core::process::Command::new(&failing).arg("x"), &log).unwrap();
    assert_eq!(lines.lines().len(), 1);
    assert!(lines.lines()[0].contains("opening System Settings ended with"));

    let missing = scratch.root.join("no-such-program");
    let error = run_opener(arbor_core::process::Command::new(&missing), &log).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn open_privacy_settings_unavailable_off_macos() {
    let run = Setup::new().start();
    // Off macOS the answer comes before the pane is looked at.
    let error = run.core.open_privacy_settings("camera").unwrap_err();
    assert_eq!(
        error.message,
        arbor_core::dictation::dictation_unavailable_message()
    );
}
