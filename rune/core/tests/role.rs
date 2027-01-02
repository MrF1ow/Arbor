//! The user's role in a shared library: what `current_role` and `assert_can_write` say for each
//! `library.json` a library can have, and the same files through the Python worker's own
//! `library-show`, which is where v0.6.3 took the role from.
//!
//! The worker is the real one, under a scratch `HOME` with stand-ins for the provider CLIs; the
//! libraries are the scratch folder's, and git reads only the library's own config.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use arbor_core::casefold::casefold;
use arbor_core::python::PythonBridge;
use arbor_core::role::{assert_can_write, current_role, Role, VIEWER_WRITE_DENIED};
use arbor_core::{ApiError, ErrorKind};
use common::files::{test_git, Lib};
use common::real::Home;
use common::{library_in, Scratch};

const PROMPT: Duration = Duration::from_secs(120);

fn member(email: &str, role: &str) -> String {
    format!(r#"{{"email":"{email}","role":"{role}"}}"#)
}

fn file(members: &[String]) -> String {
    format!(
        r#"{{"name":"Shared","created_by":"o@x.org","members":[{}]}}"#,
        members.join(",")
    )
}

fn roles_file() -> String {
    file(&[
        member("o@x.org", "owner"),
        member("e@x.org", "editor"),
        member("v@x.org", "viewer"),
    ])
}

fn lib_with(text: Option<&str>, email: Option<&str>) -> Lib {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "lib");
    let lib = Lib::init_without_identity(scratch, root);
    if let Some(email) = email {
        lib.git(&["config", "user.email", email]);
    }
    if let Some(text) = text {
        fs::create_dir_all(lib.root.join(".arbor")).unwrap();
        fs::write(lib.root.join(".arbor/library.json"), text).unwrap();
    }
    lib
}

fn role_of(lib: &Lib) -> Result<Option<Role>, ApiError> {
    current_role(&lib.git, &lib.root)
}

#[test]
fn a_library_with_no_file_has_no_roles_and_every_member_has_their_own() {
    let none = lib_with(None, Some("anyone@x.org"));
    assert_eq!(role_of(&none).unwrap(), None);
    assert!(assert_can_write(&none.git, &none.root).is_ok());
    for (email, role) in [
        ("o@x.org", Role::Owner),
        ("e@x.org", Role::Editor),
        ("v@x.org", Role::Viewer),
        // Not a member: a viewer.
        ("stranger@x.org", Role::Viewer),
        // Compared with the case folded.
        ("E@X.ORG", Role::Editor),
    ] {
        let lib = lib_with(Some(&roles_file()), Some(email));
        assert_eq!(role_of(&lib).unwrap(), Some(role), "{email}");
        assert_eq!(
            assert_can_write(&lib.git, &lib.root).is_ok(),
            role != Role::Viewer,
            "{email}"
        );
    }
}

#[test]
fn a_viewer_is_refused_with_the_whole_text_as_invalid_and_the_role_is_asked_each_time() {
    let lib = lib_with(Some(&roles_file()), Some("v@x.org"));
    let error = assert_can_write(&lib.git, &lib.root).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(error.message, VIEWER_WRITE_DENIED);
    assert!(error.message.starts_with(
        "Viewers cannot run write jobs or push. Your role on this library is viewer. "
    ));
    // The owner makes the user an editor: the next ask says so.
    fs::write(
        lib.root.join(".arbor/library.json"),
        file(&[member("o@x.org", "owner"), member("v@x.org", "editor")]),
    )
    .unwrap();
    assert!(assert_can_write(&lib.git, &lib.root).is_ok());
    // And the other way round.
    fs::write(lib.root.join(".arbor/library.json"), roles_file()).unwrap();
    assert!(assert_can_write(&lib.git, &lib.root).is_err());
}

#[test]
fn no_email_is_arbor_at_localhost() {
    let text = file(&[
        member("o@x.org", "owner"),
        member("arbor@localhost", "editor"),
    ]);
    let lib = lib_with(Some(&text), None);
    assert_eq!(role_of(&lib).unwrap(), Some(Role::Editor));
}

/// What each broken file is refused as: the worker's texts.
const BROKEN: [(&str, &str); 22] = [
    ("not json", "{"),
    ("empty", ""),
    ("an array", "[]"),
    (
        "extra top key",
        r#"{"name":"S","created_by":"o@x.org","members":[{"email":"o@x.org","role":"owner"}],"x":1}"#,
    ),
    (
        "no name",
        r#"{"created_by":"o@x.org","members":[{"email":"o@x.org","role":"owner"}]}"#,
    ),
    (
        "blank name",
        r#"{"name":"  ","created_by":"o@x.org","members":[{"email":"o@x.org","role":"owner"}]}"#,
    ),
    (
        "created_by is a number",
        r#"{"name":"S","created_by":5,"members":[{"email":"o@x.org","role":"owner"}]}"#,
    ),
    ("members is not a list", r#"{"name":"S","created_by":"o","members":{}}"#),
    ("no members", r#"{"name":"S","created_by":"o","members":[]}"#),
    (
        "no owner",
        r#"{"name":"S","created_by":"o","members":[{"email":"o@x.org","role":"editor"}]}"#,
    ),
    (
        "unknown role",
        r#"{"name":"S","created_by":"o","members":[{"email":"o@x.org","role":"boss"}]}"#,
    ),
    (
        "twice, by case",
        r#"{"name":"S","created_by":"o","members":[{"email":"o@x.org","role":"owner"},{"email":"O@X.ORG","role":"editor"}]}"#,
    ),
    (
        "twice, by ß",
        r#"{"name":"S","created_by":"o","members":[{"email":"o@x.org","role":"owner"},{"email":"Straße@x.org","role":"editor"},{"email":"STRASSE@x.org","role":"editor"}]}"#,
    ),
    (
        "a credential key",
        r#"{"name":"S","created_by":"o","members":[{"email":"o@x.org","role":"owner"}],"api_key":"k"}"#,
    ),
    (
        "a credential key in a member",
        r#"{"name":"S","created_by":"o","members":[{"email":"o@x.org","role":"owner","Token":"k"}]}"#,
    ),
    (
        "provider with an extra key",
        r#"{"name":"S","created_by":"o","members":[{"email":"o@x.org","role":"owner"}],"provider":{"id":"codex","model":"m","x":1}}"#,
    ),
    (
        "provider id in capitals",
        r#"{"name":"S","created_by":"o","members":[{"email":"o@x.org","role":"owner"}],"provider":{"id":"Codex","model":"m"}}"#,
    ),
    (
        "provider model with a line break",
        "{\"name\":\"S\",\"created_by\":\"o\",\"members\":[{\"email\":\"o@x.org\",\"role\":\"owner\"}],\"provider\":{\"id\":\"codex\",\"model\":\"a\\nb\"}}",
    ),
    (
        "provider not an object",
        r#"{"name":"S","created_by":"o","members":[{"email":"o@x.org","role":"owner"}],"provider":"codex"}"#,
    ),
    (
        "string members, one not a string",
        r#"{"name":"S","created_by":"o@x.org","members":["a@x.org",5]}"#,
    ),
    (
        "string members, a blank one",
        r#"{"name":"S","created_by":"o@x.org","members":["a@x.org"," "]}"#,
    ),
    (
        "string members, the same twice",
        r#"{"name":"S","created_by":"o@x.org","members":["a@x.org","A@x.org"]}"#,
    ),
];

#[test]
fn a_file_the_worker_refuses_is_refused_here_as_io_with_its_text_and_never_lets_a_write_through() {
    for (what, text) in BROKEN {
        let lib = lib_with(Some(text), Some("o@x.org"));
        let error = current_role(&lib.git, &lib.root).unwrap_err();
        let want = if what.contains("credential") {
            "library.json must not contain credentials"
        } else {
            "Invalid library.json"
        };
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Io, want),
            "{what}"
        );
        assert!(assert_can_write(&lib.git, &lib.root).is_err(), "{what}");
    }
}

#[test]
fn the_older_form_with_members_as_plain_strings_is_read_and_nothing_is_written() {
    let text = r#"{"name":"S","created_by":"o@x.org","members":["a@x.org","b@x.org"]}"#;
    for (email, role) in [
        ("o@x.org", Role::Owner),
        ("a@x.org", Role::Editor),
        ("B@x.org", Role::Editor),
        ("c@x.org", Role::Viewer),
    ] {
        let lib = lib_with(Some(text), Some(email));
        assert_eq!(role_of(&lib).unwrap(), Some(role), "{email}");
        assert_eq!(
            fs::read_to_string(lib.root.join(".arbor/library.json")).unwrap(),
            text
        );
    }
}

#[test]
fn a_library_file_that_leads_out_of_the_library_is_invalid_path_and_is_not_read() {
    let lib = lib_with(None, Some("o@x.org"));
    let outside = lib.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("library.json"), roles_file()).unwrap();
    fs::create_dir_all(lib.root.join(".arbor")).unwrap();
    symlink(
        outside.join("library.json"),
        lib.root.join(".arbor/library.json"),
    )
    .unwrap();
    let error = role_of(&lib).unwrap_err();
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, "Invalid path")
    );
    assert!(assert_can_write(&lib.git, &lib.root).is_err());
    fs::remove_file(lib.root.join(".arbor/library.json")).unwrap();
    fs::remove_dir(lib.root.join(".arbor")).unwrap();
    symlink(&outside, lib.root.join(".arbor")).unwrap();
    // Nothing is there in the folder it leads to: nothing to read, no roles.
    fs::remove_file(outside.join("library.json")).unwrap();
    assert_eq!(role_of(&lib).unwrap(), None);
}

// --- the same files through Python -------------------------------------------------------------

fn git_in(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
}

/// What the worker's `library-show` says of the library: its role, or its refusal's text.
fn python_says(bridge: &PythonBridge, root: &Path) -> Result<Option<String>, String> {
    let args = [
        "library-show".to_string(),
        "--root".into(),
        root.display().to_string(),
    ];
    match bridge.run_json(&args, PROMPT) {
        Ok(value) if value["present"] == false => Ok(None),
        Ok(value) => Ok(Some(value["role"].as_str().unwrap().to_string())),
        // The bridge puts v0.6.3's words about the process in front of the worker's own text.
        Err(error) => Err(error
            .message
            .strip_prefix("worker failed to start (exit 1): ")
            .unwrap_or(&error.message)
            .to_string()),
    }
}

fn name(role: Role) -> &'static str {
    match role {
        Role::Owner => "owner",
        Role::Editor => "editor",
        Role::Viewer => "viewer",
    }
}

/// Every `library.json` of this file, with the user's email: the roles it gives, and the files the
/// worker refuses.
fn files_for_python() -> Vec<(String, String, String)> {
    let mut all: Vec<(String, String, String)> = Vec::new();
    for email in [
        "o@x.org",
        "e@x.org",
        "v@x.org",
        "stranger@x.org",
        "E@X.org",
        "O@X.ORG",
    ] {
        all.push((format!("roles for {email}"), roles_file(), email.into()));
    }
    for email in ["o@x.org", "a@x.org", "B@X.ORG", "c@x.org"] {
        all.push((
            format!("string members for {email}"),
            r#"{"name":"S","created_by":"o@x.org","members":["a@x.org","b@x.org"]}"#.into(),
            email.into(),
        ));
    }
    // Letters whose folds agree.
    for (member_email, git_email) in [
        ("Straße@x.org", "STRASSE@x.org"),
        ("STRASSE@x.org", "Straße@x.org"),
        ("ẞ@x.org", "ss@x.org"),
        ("ſ@x.org", "S@x.org"),
        ("İ@x.org", "i̇@x.org"),
        ("ÄÖÜ@x.org", "äöü@x.org"),
        ("ΣΑΣ@x.org", "σασ@x.org"),
        // Letters that fold to another letter than their lower case.
        ("σ@x.org", "ς@x.org"),
        ("μ@x.org", "µ@x.org"),
        ("fi@x.org", "ﬁ@x.org"),
        ("ǰ@x.org", "J̌@x.org"),
        ("ᾳ@x.org", "ΑΙ@x.org"),
        ("Ꭰ@x.org", "ꭰ@x.org"),
    ] {
        all.push((
            format!("{member_email} against {git_email}"),
            file(&[member("o@x.org", "owner"), member(member_email, "editor")]),
            git_email.into(),
        ));
    }
    for (what, text) in BROKEN {
        all.push((what.to_string(), text.to_string(), "o@x.org".into()));
    }
    all
}

#[test]
fn the_role_and_the_refusals_are_those_the_workers_own_library_show_gives() {
    let home = Home::new();
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    let library = home.library();
    git_in(&library.root, &["config", "user.name", "T"]);
    let scratch_git = test_git(&home.scratch);
    for (what, text, email) in files_for_python() {
        fs::create_dir_all(library.root.join(".arbor")).unwrap();
        fs::write(library.root.join(".arbor/library.json"), &text).unwrap();
        git_in(&library.root, &["config", "user.email", &email]);
        let rust = current_role(&scratch_git, &library.root)
            .map(|role| role.map(|r| name(r).to_string()))
            .map_err(|e| e.message);
        let python = python_says(&bridge, &library.root);
        assert_eq!(rust, python, "{what}");
    }
    // The refusal a viewer gets from the worker itself is the text this module gives.
    fs::write(library.root.join(".arbor/library.json"), roles_file()).unwrap();
    git_in(&library.root, &["config", "user.email", "v@x.org"]);
    let refused = bridge
        .run_json(
            &[
                "append-card".to_string(),
                "--root".into(),
                library.root(),
                "--course".into(),
                "course".into(),
                "--front".into(),
                "f".into(),
                "--back".into(),
                "b".into(),
                "--digest".into(),
                "digests/x.md".into(),
            ],
            PROMPT,
        )
        .unwrap_err();
    assert!(
        refused.message.ends_with(VIEWER_WRITE_DENIED),
        "{}",
        refused.message
    );
    assert!(home.cli_calls().is_empty());
}

#[test]
fn the_fold_is_ascii_and_lower_case_with_the_three_letters_python_folds_to_s() {
    assert_eq!(casefold("Straße ẞ ſ ABC xyz"), "strasse ss s abc xyz");
    assert_eq!(casefold("ÄÖÜ Ж"), "äöü ж");
}

/// Python's `str.casefold` of every code point whose fold is not itself, as written by Python
/// (see the header of the file for its version).
const PYTHON_FOLDS: &str = include_str!("fixtures/casefold-python.tsv");

fn python_folds() -> (String, BTreeMap<char, String>) {
    let mut version = String::new();
    let mut folds = BTreeMap::new();
    for line in PYTHON_FOLDS.lines() {
        if let Some(found) = line.strip_prefix("# unicode-version: ") {
            version = found.to_string();
        }
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let (code, fold) = line.split_once('\t').unwrap();
        let char_of = |hex: &str| char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap();
        folds.insert(
            char_of(code),
            fold.split(' ').map(char_of).collect::<String>(),
        );
    }
    (version, folds)
}

#[test]
fn every_character_folds_as_pythons_casefold_does() {
    let (version, folds) = python_folds();
    assert!(folds.len() > 1500, "{}", folds.len());
    let (major, minor, update) = std::char::UNICODE_VERSION;
    let mut wrong = Vec::new();
    for code in 0..=0x10FFFFu32 {
        let Some(c) = char::from_u32(code) else {
            continue;
        };
        let expected = folds.get(&c).cloned().unwrap_or_else(|| c.to_string());
        let got = casefold(&c.to_string());
        if got != expected {
            wrong.push(format!("U+{code:04X}: python {expected:?}, here {got:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} code points fold differently (the file is Unicode {version}, this build's \
         standard library is {major}.{minor}.{update}): {:?}",
        wrong.len(),
        &wrong[..wrong.len().min(10)]
    );
}

#[test]
fn a_whole_text_folds_as_each_of_its_letters_do() {
    assert_eq!(casefold("ΣΑΣ ﬁ ŉ ᾀ µ ς Ꭰ ꭰ"), "σασ fi ʼn ἀι μ σ Ꭰ Ꭰ");
}

// --- a library file that can't be looked at -----------------------------------------------------

/// Puts the permissions of a folder back when the test ends, also when it fails.
struct Restore(std::path::PathBuf);

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn a_library_file_that_cannot_be_looked_at_refuses_the_write() {
    let lib = lib_with(Some(&roles_file()), Some("e@x.org"));
    let folder = lib.root.join(".arbor");
    let _restore = Restore(folder.clone());
    assert!(assert_can_write(&lib.git, &lib.root).is_ok());
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o0)).unwrap();
    if fs::metadata(folder.join("library.json")).is_ok() {
        // A user who may look anyway (the superuser) has nothing to test here.
        return;
    }
    for answer in [
        role_of(&lib).map(drop),
        assert_can_write(&lib.git, &lib.root),
    ] {
        let error = answer.unwrap_err();
        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Io, "Invalid library.json")
        );
    }
    // Searchable but with the file itself unreadable is refused too.
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    let file = folder.join("library.json");
    let _restore_file = Restore(file.clone());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o0)).unwrap();
    if fs::read(&file).is_err() {
        assert_eq!(
            assert_can_write(&lib.git, &lib.root).unwrap_err().message,
            "Invalid library.json"
        );
    }
}

#[test]
fn only_a_file_that_is_not_there_or_is_no_file_means_no_library_file() {
    // Nothing there, a part of the way that is no folder, a link to nothing, a link that loops
    // and a folder where the file should be: the worker's `is_file` says no to each.
    for what in [
        "nothing",
        "arbor is a file",
        "dangling link",
        "loop",
        "folder",
    ] {
        let lib = lib_with(None, Some("v@x.org"));
        let arbor = lib.root.join(".arbor");
        match what {
            "arbor is a file" => fs::write(&arbor, "x").unwrap(),
            "dangling link" => {
                fs::create_dir_all(&arbor).unwrap();
                symlink(lib.root.join("missing.json"), arbor.join("library.json")).unwrap();
            }
            "loop" => {
                fs::create_dir_all(&arbor).unwrap();
                symlink("library.json", arbor.join("library.json")).unwrap();
            }
            "folder" => fs::create_dir_all(arbor.join("library.json")).unwrap(),
            _ => {}
        }
        assert_eq!(role_of(&lib).unwrap(), None, "{what}");
        assert!(assert_can_write(&lib.git, &lib.root).is_ok(), "{what}");
    }
}
