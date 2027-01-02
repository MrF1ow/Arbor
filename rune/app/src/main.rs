//! The Arbor Rune app: an empty window for now, drawn by Rune.

#[expect(
    dead_code,
    reason = "no screen calls the backend yet, and nothing starts Core"
)]
mod backend;
#[expect(dead_code, reason = "no screen holds a cache yet")]
mod cache;
mod cli;
#[expect(
    dead_code,
    reason = "nothing starts Core yet, so nothing builds the store"
)]
mod keychain;
mod ui;

// What a test starts a Core with: the same scratch set-up as the tests of `arbor-core`, stand-in
// worker and fake watcher included.
#[cfg(test)]
#[path = "../../core/tests/api_support/mod.rs"]
mod api_support;
#[cfg(test)]
#[path = "../../core/tests/common/mod.rs"]
mod common;
#[cfg(test)]
#[path = "../../core/tests/core_support/mod.rs"]
mod core_support;

use std::process::ExitCode;

fn main() -> ExitCode {
    let checked = cli::arguments(std::env::args_os().skip(1)).and_then(|args| {
        let run = cli::check(&args)?;
        Ok((args, run))
    });
    let (args, run) = match checked {
        Ok(checked) => checked,
        Err(problem) => {
            eprintln!("arbor-rune: {problem}\n\n{}", cli::usage());
            return ExitCode::from(2);
        }
    };
    match ui::app(run).args(args).try_run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("arbor-rune: {error}");
            ExitCode::from(1)
        }
    }
}
