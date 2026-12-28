//! The Arbor Rune app: an empty window for now, drawn by Rune.

mod cli;
#[expect(
    dead_code,
    reason = "nothing starts Core yet, so nothing builds the store"
)]
mod keychain;
mod ui;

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
