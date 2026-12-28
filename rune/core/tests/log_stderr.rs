//! The writer must go on when stderr itself can't be written (a closed pipe, a full disk): a
//! report that fails can't panic the caller or leave every later logger waiting. Each scenario
//! runs in a child process whose stderr has no reader.

mod common;

use std::fs;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use arbor_core::log::{LogOutput, LOG_FILE};
use arbor_core::{Level, LogWriter};

use common::{child_root, run_in_child_with_stderr_closed, wait_for_go, Scratch};

/// An output that always fails, as a full disk does.
struct Full;

impl LogOutput for Full {
    fn write_line(&mut self, _: &str) -> io::Result<()> {
        Err(io::Error::other("No space left on device"))
    }
}

fn alive_after(scenario: &str) {
    let scratch = Scratch::new();
    let end = run_in_child_with_stderr_closed(scenario, &scratch, Duration::from_secs(20));
    let status = end.status.unwrap_or_else(|| {
        panic!(
            "{scenario} hung and was killed; it printed {:?}",
            end.stdout
        )
    });
    assert!(status.success(), "{scenario}: {status:?}: {}", end.stdout);
    assert!(end.stdout.contains("scenario alive"), "{}", end.stdout);
}

/// A report that panics, as `eprintln!` does on a closed stderr, with the panic hook installed:
/// the hook logs through the same writer, which must not wait on a lock its own thread holds.
#[test]
fn scenario_a_report_that_panics() {
    let Some(root) = child_root() else { return };
    wait_for_go(&root);
    let log = LogWriter::with_output(
        Ok(Box::new(Full)),
        "the log file",
        Level::Info,
        common::fixed_clock(),
        Box::new(|_| panic!("stderr can't be written")),
    );
    log.install_panic_hook();
    let other = Arc::clone(&log);
    let failed = std::thread::spawn(move || other.log(Level::Error, "m", "first"))
        .join()
        .is_err();
    assert!(
        failed,
        "the report's panic comes out of the call that hit it"
    );
    log.log(
        Level::Info,
        "m",
        "a later line, from another thread than the first",
    );
    println!("scenario alive");
}

#[test]
fn a_report_that_panics_leaves_the_writer_usable_for_every_thread() {
    alive_after("scenario_a_report_that_panics");
}

/// The log folder can't be made and stderr can't be written.
#[test]
fn scenario_open_blocked() {
    let Some(root) = child_root() else { return };
    wait_for_go(&root);
    fs::write(root.join("logs"), "a file, not a folder").unwrap();
    let dirs = rune_core::dirs::AppDirs::rooted(&root, common::APP_ID);
    let log = LogWriter::open(&dirs, Level::Info, common::fixed_clock());
    log.install_panic_hook();
    log.log(Level::Error, "m", "dropped");
    println!("scenario alive");
}

#[test]
fn an_unopenable_log_with_an_unwritable_stderr_runs_on() {
    alive_after("scenario_open_blocked");
}

/// The roll fails (a folder stands where the rolled file goes) and stderr can't be written.
#[test]
fn scenario_roll_blocked() {
    let Some(root) = child_root() else { return };
    wait_for_go(&root);
    let dirs = rune_core::dirs::AppDirs::rooted(&root, common::APP_ID);
    let path = dirs.logs().join(LOG_FILE);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, vec![b'x'; arbor_core::log::MAX_LOG_BYTES as usize]).unwrap();
    fs::create_dir_all(path.with_file_name(format!("{LOG_FILE}.1")).join("inside")).unwrap();
    let log = LogWriter::open(&dirs, Level::Info, common::fixed_clock());
    log.install_panic_hook();
    log.log(Level::Error, "m", "this one needs a roll, which fails");
    log.log(Level::Error, "m", "and this one is dropped");
    println!("scenario alive");
}

#[test]
fn a_failed_roll_with_an_unwritable_stderr_runs_on() {
    alive_after("scenario_roll_blocked");
}

/// A write that fails while the panic hook is logging: the hook can't run the writer's report
/// (a panic inside a hook aborts the process), so it says so on stderr itself, once.
#[test]
fn scenario_a_write_that_fails_in_the_panic_hook() {
    let Some(_) = child_root() else { return };
    let reported = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&reported);
    let log = LogWriter::with_output(
        Ok(Box::new(Full)),
        "the log file",
        Level::Info,
        common::fixed_clock(),
        Box::new(move |line| sink.lock().unwrap().push(line.to_string())),
    );
    log.install_panic_hook();
    std::thread::spawn(|| panic!("a panic whose line can't be written"))
        .join()
        .unwrap_err();
    // The file is given up now: later lines are dropped without another word.
    log.log(Level::Error, "m", "dropped");
    println!("reported {}", reported.lock().unwrap().len());
    println!("scenario alive");
}

#[test]
fn a_panic_line_that_cannot_be_written_leaves_one_stderr_line_and_no_report() {
    let scratch = Scratch::new();
    let out = common::run_in_child(
        "scenario_a_write_that_fails_in_the_panic_hook",
        &scratch,
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(stdout.contains("scenario alive"), "{stdout}");
    assert!(
        stdout.contains("reported 0"),
        "the hook ran no report: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let found: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("arbor: can't use "))
        .collect();
    assert_eq!(found.len(), 1, "exactly one line on stderr: {stderr}");
    assert!(
        found[0].contains("the log file") && found[0].contains("No space left on device"),
        "{}",
        found[0]
    );
}
