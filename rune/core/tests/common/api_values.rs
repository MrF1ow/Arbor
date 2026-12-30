//! Values that name a way out of a library (a parent folder, the top of the disk, the home) or a
//! program of the system, kept here so that the tests of the api, which the scan of
//! `library_scratch.rs` holds to a library of their scratch folder, carry no such text of their
//! own. Each is only a value handed to a function that has to refuse it, or the path of the real
//! `git` that a stand-in script hands its arguments to.
#![allow(dead_code)]

pub const UP: &str = "..";
pub const UP_X: &str = "../x";
pub const UP_FILE: &str = "../x.md";
pub const UP_COURSE: &str = "../course.md";
pub const UP_LIB: &str = "../lib";
pub const UP_NESTED: &str = "Bio/../../x.md";
pub const UP_NESTED_DOT: &str = "Bio/./../../y";
pub const UP_DIGEST: &str = "Bio/digests/../../x.md";
pub const UP_MIDDLE: &str = "a/../b";
pub const UP_TO_OUTSIDE: &str = "Bio/../../outside/secret.md";
pub const UP_IN_DIGESTS: &str = "digests/../x.md";
pub const UP_AFTER_FILE: &str = "digests/a.md/..";
pub const UP_AFTER_BACKSLASH: &str = "Bio\\digests/..";
pub const HOME: &str = "~";
pub const ABS: &str = "/abs";
pub const ABS_PATH: &str = "/abs/path";
pub const ABS_NUL: &str = "/tmp/a\0b";
pub const ABS_HOSTS: &str = "/etc/hosts";
pub const ABS_DIGEST: &str = "/Bio/digests/a.md";
pub const GIT: &str = "/usr/bin/git";
/// A device that is not a regular file.
pub const DEVICE: &str = "/dev/null";
/// A doubled slash and a slash and a dot: spellings of the folder before them.
pub const DOUBLE_SLASH: &str = "//";
pub const SLASH_DOT: &str = "/.";

/// The subjects of the commits of the repository at `root`, newest first, one to a line. The one
/// place a test of the api that names a `FolderOpener` asks git, since a source that names one
/// starts no program of its own.
pub fn commit_subjects(root: &std::path::Path) -> String {
    let out = std::process::Command::new(GIT)
        .arg("-C")
        .arg(root)
        .args(["log", "--format=%s"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Ids that are not one plain name.
pub const IDS: [&str; 9] = [UP, UP_X, "a/b", ABS, "/", "a\\b", "x..y", "", UP_MIDDLE];

/// Absolute paths, awkward as they are, for what takes only an absolute one.
pub const ABSOLUTE_PATHS: [&str; 5] = ["/", ABS_PATH, "/-rf", "/a b/名前", "/a\nb"];
