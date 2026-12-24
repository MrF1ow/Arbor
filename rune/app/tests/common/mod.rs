//! How a test starts the real program. It is a normal build, so unlike a unit test it can open the
//! Keychain and finds the settings through `HOME`: every run gets a scratch home, which all runs share
//! and nothing empties, and none of the variables that lead to the owner's files or keys.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The variables the program keeps from the test run; `HOME` is set, every other one is removed. None
/// of Rune's is here: `RUNE_DIRS_ROOT` alone would lead the program to another settings folder.
pub const KEPT: [&str; 7] = ["PATH", "TMPDIR", "USER", "LOGNAME", "SHELL", "LANG", "CI"];

/// The home all runs share, in cargo's folder for test files.
pub fn scratch_home() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("arbor-rune-home")
}

/// `arbor-rune` with a scratch `HOME`. No other file may start the program (see `cli.rs`).
pub fn arbor_rune() -> Command {
    let home = scratch_home();
    std::fs::create_dir_all(&home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_arbor-rune"));
    for (name, _) in std::env::vars_os() {
        if !name.to_str().is_some_and(|name| KEPT.contains(&name)) {
            command.env_remove(name);
        }
    }
    command.env("HOME", home);
    command
}
