//! A library with a git identity, for the tests of the files a library keeps for its members.
//!
//! The identity is the library's own (`member@example.com`, in its git config), and git reads no
//! other: the scratch `HOME` hides the user's global config, `GIT_CONFIG_GLOBAL` names an empty
//! file of the scratch folder, and the runner reads no system config. A test that sees any
//! other address has found a way to the real one.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use arbor_core::{Clock, Git};
use chrono::{DateTime, Utc};

use super::{fixed_time, Scratch};

pub const EMAIL: &str = "member@example.com";

/// A clock that moves on a millisecond every time it is read, so work done one step after another
/// has times that order the way the steps did, with no waiting.
pub struct StepClock(AtomicI64);

impl StepClock {
    pub fn new() -> StepClock {
        StepClock(AtomicI64::new(0))
    }
}

impl Clock for StepClock {
    fn now(&self) -> DateTime<Utc> {
        fixed_time() + chrono::Duration::milliseconds(self.0.fetch_add(1, Ordering::Relaxed))
    }
}

/// The git runner of a test: nothing but the library's own config can say who the user is.
pub fn test_git(scratch: &Scratch) -> Git {
    let global = scratch.decoy_home.join("gitconfig");
    fs::write(&global, "").unwrap();
    Git::for_test(&scratch.decoy_home, Duration::from_secs(60))
        .with_env("GIT_CONFIG_GLOBAL", &global)
}

pub struct Lib {
    pub scratch: Scratch,
    pub root: PathBuf,
    pub git: Git,
    pub clock: StepClock,
}

impl Lib {
    /// `root`, made by `library_in` for `scratch`, as a git library whose user is [`EMAIL`].
    pub fn init(scratch: Scratch, root: PathBuf) -> Lib {
        let lib = Lib::init_without_identity(scratch, root);
        lib.git(&["config", "user.email", EMAIL]);
        lib
    }

    /// A git library that has no `user.email` anywhere.
    pub fn init_without_identity(scratch: Scratch, root: PathBuf) -> Lib {
        let git = test_git(&scratch);
        let lib = Lib {
            scratch,
            root,
            git,
            clock: StepClock::new(),
        };
        lib.git(&["init", "-q"]);
        super::stop_background_git(&lib.root);
        lib
    }

    /// Runs git in the library; fails the test when it fails.
    pub fn git(&self, args: &[&str]) -> String {
        let out = self.git.run(Some(&self.root), args, &[]).unwrap();
        assert!(out.success(), "git {args:?}: {}", out.stderr_lossy());
        out.stdout_lossy()
    }

    pub fn user_dir(&self) -> PathBuf {
        self.root.join(".arbor").join("users").join(EMAIL)
    }

    pub fn chat_dir(&self, course: &str) -> PathBuf {
        self.user_dir().join("chat").join(course)
    }

    pub fn local_dir(&self) -> PathBuf {
        self.user_dir().join("local")
    }
}

/// The names in `folder`, sorted.
pub fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Every file under `folder`, as paths relative to it, sorted.
pub fn tree(folder: &Path) -> Vec<String> {
    fn walk(base: &Path, at: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                out.push(
                    path.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    let mut out = Vec::new();
    walk(folder, folder, &mut out);
    out.sort();
    out
}

/// The temporary files a write left in `folder` or below it.
pub fn leftovers(folder: &Path) -> Vec<String> {
    tree(folder)
        .into_iter()
        .filter(|name| name.ends_with(".tmp"))
        .collect()
}

/// A file or folder of the files v0.6.3 made (`tests/fixtures/tauri`), as `relative` says. The
/// fixtures are read from where they are in the source tree and are never written to.
pub fn tauri_fixture(relative: &str) -> PathBuf {
    let base: &Path = env!("CARGO_MANIFEST_DIR").as_ref();
    base.join("tests/fixtures/tauri").join(relative)
}

/// A name given where one plain relative name is wanted, though it is not one. They are written
/// here so that a test of how they are refused has no `..` or `/…` in its own text: that is how
/// a test that makes a folder of its own would look.
pub const ABSOLUTE: &str = "/abs";
pub const ABSOLUTE_FILE: &str = "/etc/passwd";
pub const ABSOLUTE_MD: &str = "/abs.md";
pub const UP: &str = "..";
pub const UP_FILE: &str = "../x";
pub const UP_MD: &str = "../x.md";
pub const UP_ESCAPE: &str = "../escape";
pub const UP_INSIDE: &str = "a/../b";
pub const UP_AT_END: &str = "a/..";
pub const UP_IN_DIGEST: &str = "Bio/digests/../a.md";
pub const UP_DEEP: &str = "Biology/../../etc/passwd";
pub const UP_TWO: &str = "../../etc";

/// `text` as a path (for the relative names a test compares with).
pub fn as_path(text: &str) -> &Path {
    Path::new(text)
}

/// The sources of the modules that keep a library's files for its members, with their names.
pub fn member_file_sources() -> [(&'static str, &'static str); 6] {
    [
        ("chat_threads", include_str!("../../src/chat_threads.rs")),
        ("reading_state", include_str!("../../src/reading_state.rs")),
        ("course_meta", include_str!("../../src/course_meta.rs")),
        ("usage_log", include_str!("../../src/usage_log.rs")),
        ("library_paths", include_str!("../../src/library_paths.rs")),
        ("atomic_file", include_str!("../../src/atomic_file.rs")),
    ]
}
