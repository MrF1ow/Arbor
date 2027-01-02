//! The Arbor Rune app: native Rust UI shell and screens drawn by Rune.

mod ask;
#[expect(
    dead_code,
    reason = "many backend endpoints are wired in P5–P11 screens"
)]
mod backend;
#[expect(dead_code, reason = "screen-level query caching lands in P5–P11")]
mod cache;
mod cli;
mod doc;
mod graph;
mod icons;
mod jobs_model;
mod keychain;
mod keymap;
mod lectures;
mod review;
mod route;
mod runtime;
mod scenes;
mod scenes_ask;
mod scenes_class_jobs;
mod scenes_map;
mod scenes_study;
mod state;
mod state_ask;
mod state_class;
mod state_jobs;
mod state_map;
mod state_read;
mod state_study;
mod state_today;
mod study;
#[cfg(test)]
mod tests_ask;
#[cfg(test)]
mod tests_class_jobs;
#[cfg(test)]
mod tests_graph;
#[cfg(test)]
mod tests_map;
#[cfg(test)]
mod tests_study;
mod theme;
mod today_model;
mod ui;
mod ui_state;
mod worker_lines;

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
    match ui::app_for_args(run, &args).args(args).try_run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("arbor-rune: {error}");
            ExitCode::from(1)
        }
    }
}
