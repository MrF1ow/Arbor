//! W2, W4: `arbor-rune --snap` draws the empty window headless, or skips visibly without a GPU.
//! The B56 risk: CI without Metal skips only under `RUNE_ALLOW_NO_GPU=1`, with Rune's own skip line.

#[path = "snap/settle.rs"]
mod settle;

use settle::{judge, Settled, CPU_FALLBACK};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn command(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_arbor-rune"));
    command
        .args(args)
        // RUNE_CPU_FIRST overrides the app's CpuFirst::Off: a value inherited from the shell would bring
        // the CPU fallback back
        .env_remove("RUNE_CPU_FIRST");
    command
}

fn run(args: &[&str]) -> Output {
    command(args).output().unwrap()
}

fn out_png(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_file(&path);
    path
}

fn exited(code: i32, stderr: &str) -> Output {
    use std::os::unix::process::ExitStatusExt;
    Output {
        status: std::process::ExitStatus::from_raw(code << 8),
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
    }
}

fn failed(stderr: &str) -> Output {
    exited(1, stderr)
}

#[test]
fn snap_draws_the_empty_window_or_skips_with_rune_s_line() {
    let png = out_png("snap-smoke.png");
    let allow = rune::gpu::allow_no_gpu_tests();
    let run = run(&["--snap", png.to_str().unwrap()]);
    if let Settled::NoAdapter(error) = judge(&run, &png, allow) {
        // Rune's own skip line, the one the CI job lists; only this test prints it
        rune::gpu::skip_test_without_gpu_with(allow, &error);
    }
}

#[test]
fn a_missing_adapter_skips_only_under_the_allow_switch() {
    let png = out_png("snap-no-adapter.png");
    let no_adapter = failed("arbor-rune: no GPU adapter: No suitable graphics adapter found\n");
    assert_eq!(
        judge(&no_adapter, &png, true),
        Settled::NoAdapter("no GPU adapter: No suitable graphics adapter found".to_string())
    );
    let without_switch = std::panic::catch_unwind(|| judge(&no_adapter, &png, false));
    assert!(
        without_switch.is_err(),
        "without RUNE_ALLOW_NO_GPU=1 a missing adapter fails the test"
    );
    let other = failed("arbor-rune: Read-only file system (os error 30)\n");
    assert!(
        std::panic::catch_unwind(|| judge(&other, &png, true)).is_err(),
        "any other failure fails even with the switch"
    );
}

/// The CI job lists the skip lines it finds in the test output, so a test that only judges a made-up
/// failure must print none: on a Mac with a GPU the list would show a skip that never happened.
#[test]
fn judging_a_made_up_failure_prints_no_skip_line() {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "a_missing_adapter_skips_only_under_the_allow_switch",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        said.contains("test a_missing_adapter_skips_only_under_the_allow_switch ... ok"),
        "the fake test ran and passed: {said}"
    );
    assert!(!said.contains("skipped: "), "{said}");
}

/// Every run here starts with `RUNE_CPU_FIRST` cleared, whatever the shell exports.
#[test]
fn the_snap_runs_clear_rune_cpu_first() {
    let command = command(&["--snap", "x.png"]);
    let cleared = command
        .get_envs()
        .any(|(name, value)| name == "RUNE_CPU_FIRST" && value.is_none());
    assert!(cleared, "{:?}", command.get_envs().collect::<Vec<_>>());
}

/// A run that fell back to Rune's CPU painter exits 0 with a PNG, and must not count as drawn.
#[test]
fn a_run_that_fell_back_to_the_cpu_painter_is_not_a_drawn_snap() {
    let png = out_png("snap-cpu-fallback.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nnot a real image").unwrap();
    let line = format!(
        "rune: headless GPU unavailable (No suitable graphics adapter found); {CPU_FALLBACK}\n"
    );
    let fell_back = exited(0, &line);
    for allow in [false, true] {
        assert!(
            std::panic::catch_unwind(|| judge(&fell_back, &png, allow)).is_err(),
            "a CPU fallback fails the smoke test (allow = {allow})"
        );
    }
    assert_eq!(
        judge(&exited(0, "rune: 1 frames at 60 fps\n"), &png, false),
        Settled::Drawn,
        "a run with no fallback line that left a PNG drew"
    );
    let _ = std::fs::remove_file(&png);
}

#[test]
fn a_snap_that_cannot_write_exits_1_and_leaves_no_png() {
    let dir = out_png("not-a-folder");
    std::fs::write(&dir, b"a file where a folder would be needed").unwrap();
    let target = dir.join("out.png");
    let run = run(&["--snap", target.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("arbor-rune: "),
        "Rune's error follows the program name: {stderr}"
    );
    assert!(!target.exists());
}
