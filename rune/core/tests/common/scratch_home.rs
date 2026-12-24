//! Every test binary of this crate starts with `HOME` pointing at an empty scratch folder of its
//! own, set before `main` runs and before any test thread exists, so every process a test starts
//! (`git` reading `~/.gitconfig`, a CLI, the Keychain search list) inherits it and none can
//! reach the owner's real files.
//!
//! This file is included twice: by `src/lib.rs` for the unit tests and by `tests/common/mod.rs`
//! for each integration test. `real_home.rs` fails if a test file doesn't include `common`.
#![allow(dead_code)]

/// The real home, kept for the one thing that needs it (a later test's `uv` cache folder). Set
/// by the initialiser; nothing else may read the real home.
pub const REAL_HOME_VAR: &str = "ARBOR_TEST_REAL_HOME";

/// Set by a test that starts a child process of its own binary with a decoy `HOME`: the child
/// keeps that `HOME` (it must not be the real one) so a write into the decoy is seen.
const CHILD_ROOT_VAR: &str = "ARBOR_CORE_TEST_CHILD_ROOT";
const HOME_PREFIX: &str = "arbor-core-test-home-";

/// The variables a test process keeps, besides the two above; the initialiser removes every
/// other one. `HOME` isn't the only way to the owner's files (`XDG_CONFIG_HOME`,
/// `CLAUDE_CONFIG_DIR`) or keys (`SSH_AUTH_SOCK`, `GITHUB_TOKEN`), and a list of what to remove
/// would always miss one. A test that needs another variable sets it on the process it starts.
const KEPT: [&str; 14] = [
    "HOME",
    "PATH",
    "TMPDIR",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "TZ",
    "CI",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    // macOS puts this one back by itself.
    "__CF_USER_TEXT_ENCODING",
];
/// Kept by how the name starts: the locale, and the test harness's own settings.
const KEPT_STARTS: [&str; 2] = ["LC_", "RUST_"];

fn is_kept(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    [REAL_HOME_VAR, CHILD_ROOT_VAR].contains(&&*name)
        || KEPT.contains(&&*name)
        || KEPT_STARTS.iter().any(|start| name.starts_with(start))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod init {
    use super::{is_kept, CHILD_ROOT_VAR, HOME_PREFIX, REAL_HOME_VAR};
    use std::ffi::{c_int, OsString};
    use std::path::PathBuf;
    use std::sync::OnceLock;

    extern "C" {
        fn atexit(callback: extern "C" fn()) -> c_int;
    }

    /// The scratch home this process made, for the exit hook to remove.
    static MADE: OnceLock<PathBuf> = OnceLock::new();

    // The loader runs this before `main`, so before the test harness starts a single thread.
    #[used]
    #[cfg_attr(target_os = "macos", link_section = "__DATA,__mod_init_func")]
    #[cfg_attr(target_os = "linux", link_section = ".init_array")]
    static INIT: extern "C" fn() = scratch_home;

    fn fail(why: &str) -> ! {
        eprintln!("arbor-core tests: {why}; refusing to run with the real home");
        std::process::exit(101)
    }

    extern "C" fn scratch_home() {
        let current = std::env::var_os("HOME");
        let real = match std::env::var_os(REAL_HOME_VAR) {
            Some(real) => real,
            None => current
                .clone()
                .unwrap_or_else(|| fail("HOME is not set, so there is no home to keep apart")),
        };
        if std::env::var_os(CHILD_ROOT_VAR).is_some() {
            // A child of a test binary: its parent chose a decoy HOME, which must not be the real one.
            if current.as_ref() == Some(&real) || current.is_none() {
                fail("a child process was given the real home");
            }
            return;
        }
        let dir = make_dir().unwrap_or_else(|e| fail(&format!("can't make a scratch home ({e})")));
        std::env::set_var(REAL_HOME_VAR, &real);
        std::env::set_var("HOME", &dir);
        for (name, _) in std::env::vars_os().filter(|(name, _)| !is_kept(name)) {
            std::env::remove_var(name);
        }
        let _ = MADE.set(dir);
        // SAFETY: `atexit` takes a plain function that touches nothing but the path above.
        if unsafe { atexit(remove_scratch_home) } != 0 {
            eprintln!("arbor-core tests: the scratch home will be left in the temp folder");
        }
    }

    fn make_dir() -> std::io::Result<PathBuf> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let mut name = OsString::from(HOME_PREFIX);
        name.push(format!("{}-{nanos}", std::process::id()));
        let temp = std::env::temp_dir();
        if !temp.is_absolute() {
            // A relative HOME would point somewhere else after any `cd`.
            return Err(std::io::Error::other(format!(
                "the temp folder {temp:?} is not an absolute path"
            )));
        }
        let dir = temp.join(name);
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir)?;
        Ok(dir)
    }

    /// Runs when the test binary exits by itself; a binary that is killed leaves its folder in
    /// the temp folder, named `arbor-core-test-home-<pid>-<time>`.
    extern "C" fn remove_scratch_home() {
        if let Some(dir) = MADE.get() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("the scratch HOME initialiser is written for macOS and Linux");

#[test]
fn this_test_binary_runs_with_a_scratch_home_and_keeps_the_real_one_under_its_own_name() {
    let home = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME is set"));
    let real = std::path::PathBuf::from(
        std::env::var_os(REAL_HOME_VAR).expect("the real home is kept under its own name"),
    );
    assert_ne!(home, real, "HOME is still the real home");
    assert!(
        home.starts_with(std::env::temp_dir()),
        "HOME {home:?} is not under the temp folder"
    );
    assert!(real.is_absolute(), "{real:?}");
}

/// `real_home.rs` also runs this one in a child that was started with many others set.
#[test]
fn only_harmless_variables_are_left() {
    let left: Vec<_> = std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| !is_kept(name))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    for (name, _) in std::env::vars_os() {
        println!("kept: {}", name.to_string_lossy());
    }
}
