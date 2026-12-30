//! After `quit_now` alone, a naming retry that falls due is not made, and the follow-up thread
//! must wait for its next event rather than come round again at once: the process uses almost no
//! CPU over a window after it.
//!
//! This is a program of its own with one test, because the figure is the whole process's CPU time:
//! another test running beside it would be counted in it.

mod common;
mod core_support;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use arbor_core::events::CoreEvent;
use arbor_core::repo_locks::hold_repo_lock_within;
use arbor_core::Timings;
use common::assert_library_is_scratch;
use core_support::{make_repository, Setup};
use serde_json::json;

const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{"authenticated":true,"reason":""}' ;;
  apply-auto-names) echo '[]' ;;
esac
"#;

/// How long the process is observed after the quit. The retry falls due 300 ms after its
/// refusal, so a thread that came round at once on it would be busy for most of this.
const WINDOW: Duration = Duration::from_secs(1);

/// What the process has used of the CPU so far, in seconds (user and system, all threads).
fn cpu_seconds() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` is a valid, writable `rusage`, and `RUSAGE_SELF` is a valid target.
    let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    assert_eq!(status, 0, "getrusage failed");
    // SAFETY: `getrusage` returned 0, so it filled `usage` in.
    let usage = unsafe { usage.assume_init() };
    let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1_000_000.0;
    seconds(usage.ru_utime) + seconds(usage.ru_stime)
}

fn library(root: &Path) {
    make_repository(root, Some("me@x.org"));
    fs::create_dir_all(root.join("Bio/digests")).unwrap();
    fs::write(root.join("Bio/digests/a.md"), "# Cells\n").unwrap();
    fs::write(root.join("Bio/a.pdf"), "pdf").unwrap();
    fs::write(
        root.join("Bio/arbor-course.json"),
        json!({"version": 1, "records": [{"digest_file": "digests/a.md", "source_path": "Bio/a.pdf"}]})
            .to_string(),
    )
    .unwrap();
}

#[test]
fn a_naming_retry_that_falls_due_after_quit_now_does_not_keep_the_follow_up_thread_busy() {
    let (setup, root) = Setup::new().with_worker(WORKER).with_library("lib", true);
    assert_library_is_scratch(&setup.scratch, &root);
    library(&root);
    // The library is busy, so the first naming call is refused and a retry is set.
    let held = hold_repo_lock_within(&root, Duration::from_secs(5))
        .unwrap()
        .unwrap();
    let setup = setup.with_timings(Timings {
        import_repo_lock: Duration::from_millis(100),
        auto_name_retry: Duration::from_millis(300),
        ..Timings::fast()
    });
    let run = setup.start();
    run.events.wait_until("the first refusal", |events| {
        events
            .iter()
            .any(|event| matches!(event, CoreEvent::AutoNamed { .. }))
    });

    run.core.quit_now();
    let before = cpu_seconds();
    let started = Instant::now();
    // The window is the measurement itself: the retry falls due inside it.
    std::thread::sleep(WINDOW);
    let used = cpu_seconds() - before;
    let window = started.elapsed();

    drop(held);
    // Ends the follow-up thread, so a failure here can't leave it spinning.
    run.core.shutdown();
    assert!(
        used < window.as_secs_f64() / 10.0,
        "the process used {used:.2} CPU seconds in {window:?} after quit_now"
    );
}
