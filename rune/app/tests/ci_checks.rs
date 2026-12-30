//! The three `rune/` checks in the profile and in CI, and `rune/scripts/ci-test.sh`, the CI test
//! step. The profile and the workflow are read as text (no YAML crate). The script runs against a
//! stub `cargo` that comes first on PATH: no test here starts the real cargo.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const REPO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/ci-test.sh");
const TOOLCHAIN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../rust-toolchain.toml");

const FMT: &str = "cargo fmt --check";
const CLIPPY: &str = "cargo clippy --workspace --all-targets -- -D warnings";

fn repo_file(path: &str) -> String {
    fs::read_to_string(Path::new(REPO).join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// The three checks `rune/` owns, in the order the profile runs them.
const RUNE_CHECKS: [&str; 3] = [
    "cd rune && timeout 600 cargo fmt --check",
    "cd rune && timeout 1800 cargo clippy --workspace --all-targets -- -D warnings",
    "cd rune && timeout 2400 cargo test --workspace",
];

/// The two rules `rune/` owns.
const RUNE_RULES: [&str; 2] = [
    "Rune app live runs (rune/) are headless on the Mac: arbor-rune --script and --snap under a scratch HOME, with no Xvfb and no window unless the owner asks.",
    "A PR from a rune/ phase merges only when the owner says so, whatever gates.merge says.",
];

/// The `  - "…"` entries of the top-level list `key:` in `profile`, without their quotes. Comments,
/// after an entry or on a line of their own, don't count, and neither does an entry written another
/// way. Empty when the profile has no such list.
fn profile_list(profile: &str, key: &str) -> Vec<String> {
    profile
        .lines()
        .skip_while(|l| *l != format!("{key}:") && !l.starts_with(&format!("{key}: ")))
        .skip(1)
        .take_while(|l| l.starts_with([' ', '#']) || l.is_empty())
        .filter_map(|l| {
            let entry = l.trim().strip_prefix("- \"")?;
            // the entry ends at the first quote that isn't escaped
            let end = entry
                .match_indices('"')
                .map(|(i, _)| i)
                .find(|i| !entry[..*i].ends_with('\\'))?;
            Some(entry[..end].to_string())
        })
        .collect()
}

/// What is wrong with `profile` as far as `rune/` is concerned, if anything: its three checks must be
/// there word for word, in that order, after at least one other check, and its two rules word for
/// word, anywhere in the rules. Other checks, other rules, the gates and the timeouts of the desktop
/// checks are not its business.
fn rune_profile_problem(profile: &str) -> Option<String> {
    let checks = profile_list(profile, "checks");
    let mut from = 0;
    for (n, want) in RUNE_CHECKS.iter().enumerate() {
        match checks[from..].iter().position(|c| c == want) {
            None => {
                return Some(format!(
                    "the check `{want}` is missing or out of order: {checks:#?}"
                ))
            }
            Some(0) if n == 0 && from == 0 => {
                return Some(format!(
                    "`{want}` is the first check, so it runs before the others: {checks:#?}"
                ))
            }
            Some(i) => from += i + 1,
        }
    }
    let rules = profile_list(profile, "rules");
    RUNE_RULES
        .iter()
        .find(|want| !rules.iter().any(|r| r == *want))
        .map(|want| format!("the rule `{want}` is missing or reworded: {rules:#?}"))
}

/// The lines of the job `name` in `test.yml`, up to the next job.
fn job(name: &str) -> String {
    let text = repo_file(".github/workflows/test.yml");
    let head = format!("  {name}:");
    let lines: Vec<&str> = text.lines().skip_while(|l| *l != head).collect();
    assert!(!lines.is_empty(), "test.yml has no `{name}` job");
    let body = lines[1..].iter().take_while(|l| {
        !(l.starts_with("  ") && !l.starts_with("   ") && l.trim_end().ends_with(':'))
    });
    std::iter::once(lines[0])
        .chain(body.copied())
        .collect::<Vec<_>>()
        .join("\n")
}

fn position(haystack: &str, needle: &str) -> usize {
    haystack
        .find(needle)
        .unwrap_or_else(|| panic!("missing `{needle}` in:\n{haystack}"))
}

// The profile runs the three checks, after another one, and has the two rules.
#[test]
fn the_profile_has_the_three_rune_checks_in_order_after_another_check_and_the_two_rune_rules() {
    assert_eq!(rune_profile_problem(&repo_file(".flow/profile.yaml")), None);
}

/// A profile made up for the tests: two desktop checks, then the three of `rune/`; four rules, the
/// last two the ones of `rune/`.
fn made_up_profile() -> String {
    let checks = RUNE_CHECKS.map(|c| format!("  - \"{c}\"\n")).concat();
    let rules = RUNE_RULES.map(|r| format!("  - \"{r}\"\n")).concat();
    format!(
        "profile: hands-off\ngates:\n  merge: auto\nchecks:\n  - \"cd desktop && TZ=UTC timeout 600 npm test\"\n  - \"cd desktop && timeout 600 npm run lint\"\n{checks}rules:                     # repo rules\n  - \"A desktop rule.\"\n  - \"Another desktop rule.\"\n{rules}test_setup: null\n"
    )
}

// Edits that belong to `desktop/` leave the `rune/` check alone, whatever they do to the numbers.
#[test]
fn the_profile_check_ignores_what_desktop_changes() {
    let base = made_up_profile();
    assert_eq!(
        rune_profile_problem(&base),
        None,
        "the made-up profile is the ground"
    );
    let first = RUNE_CHECKS[0];
    for (what, edited) in [
        (
            "a longer npm test timeout",
            base.replace("timeout 600 npm test", "timeout 900 npm test"),
        ),
        (
            "a desktop rule added",
            base.replace(
                "rules:                     # repo rules\n",
                "rules:                     # repo rules\n  - \"Desktop rule three.\"\n",
            ),
        ),
        (
            "a desktop rule added at the end",
            base.replace("test_setup:", "  - \"A last desktop rule.\"\ntest_setup:"),
        ),
        (
            "a desktop check added at the front",
            base.replace(
                "checks:\n",
                "checks:\n  - \"cd desktop && timeout 60 npm run first\"\n",
            ),
        ),
        (
            "a desktop check added at the end",
            base.replace("rules:", "  - \"cd python && uv run pytest\"\nrules:"),
        ),
        (
            "a check added between the rune ones",
            base.replace(
                &format!("  - \"{first}\"\n"),
                &format!("  - \"{first}\"\n  - \"echo between\"\n"),
            ),
        ),
        (
            "a comment with a quote after a desktop check",
            base.replace(
                "timeout 600 npm test\"",
                "timeout 600 npm test\"   # \"flaky\" outside UTC",
            ),
        ),
        (
            "a comment after a desktop rule",
            base.replace("\"A desktop rule.\"", "\"A desktop rule.\"  # owner"),
        ),
        (
            "a comment at the start of a line inside the checks",
            base.replace(
                "  - \"cd desktop && timeout 600 npm run lint\"\n",
                "# lint\n  - \"cd desktop && timeout 600 npm run lint\"\n",
            ),
        ),
        (
            "a desktop check with escaped quotes, and one with none",
            base.replace(
                "checks:\n",
                "checks:\n  - \"echo \\\"hi\\\"\"\n  - npm run plain\n",
            ),
        ),
        ("merge changed", base.replace("merge: auto", "merge: ask")),
        (
            "no gates at all",
            base.replace("gates:\n  merge: auto\n", ""),
        ),
    ] {
        assert_eq!(rune_profile_problem(&edited), None, "{what}");
    }
}

// What `rune/` owns is pinned word for word.
#[test]
fn the_profile_check_catches_what_changes_the_rune_checks_or_rules() {
    let base = made_up_profile();
    let lines = |drop: &str| {
        base.lines()
            .filter(|l| !l.contains(drop))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    };
    let mut cases = vec![
        ("the fmt check deleted", lines("cargo fmt")),
        (
            "the fmt check commented out",
            base.replace(
                "  - \"cd rune && timeout 600",
                "  # - \"cd rune && timeout 600",
            ),
        ),
        ("the clippy check deleted", lines("cargo clippy")),
        ("the test check deleted", lines("cargo test")),
        ("no checks list", lines("checks:")),
        (
            "a check reworded",
            base.replace("timeout 1800 cargo clippy", "timeout 1700 cargo clippy"),
        ),
        (
            "a check without -D warnings",
            base.replace(" -- -D warnings", ""),
        ),
        (
            "the fmt and test checks swapped",
            base.replace(RUNE_CHECKS[0], "TMP")
                .replace(RUNE_CHECKS[2], RUNE_CHECKS[0])
                .replace("TMP", RUNE_CHECKS[2]),
        ),
        (
            "a rune check before all the desktop ones",
            lines(RUNE_CHECKS[0]).replace(
                "checks:\n",
                &format!("checks:\n  - \"{}\"\n", RUNE_CHECKS[0]),
            ),
        ),
        ("the first rule deleted", lines("Rune app live runs")),
        ("the second rule deleted", lines("A PR from a rune/ phase")),
        (
            "a rule reworded",
            base.replace("whatever gates.merge says", "whatever the gates say"),
        ),
        (
            "a rule with its last word cut",
            base.replace("unless the owner asks.", "unless the owner asks"),
        ),
    ];
    // the two shapes that once passed by accident: the rune checks as the only checks, and no rules list
    cases.push((
        "the rune checks are the only checks",
        base.replace("  - \"cd desktop && TZ=UTC timeout 600 npm test\"\n  - \"cd desktop && timeout 600 npm run lint\"\n", ""),
    ));
    cases.push(("no rules", base.replace("rules:", "notrules:")));
    for (what, edited) in cases {
        assert!(
            rune_profile_problem(&edited).is_some(),
            "{what} was not caught in:\n{edited}"
        );
    }
}

// The CI job runs the same three checks on macos-latest, with the allow switch, uv first.
#[test]
fn the_ci_rune_job_runs_the_same_three_checks_on_macos_with_the_allow_switch() {
    let job = job("rune");
    // it runs on every PR: the workflow has that trigger, and the job adds no condition of its own
    let workflow = repo_file(".github/workflows/test.yml");
    assert!(workflow.contains("\n  pull_request:"), "{workflow}");
    assert!(!job.contains("\n    if:"), "{job}");
    assert!(job.contains("runs-on: macos-latest"), "{job}");
    assert!(job.contains("timeout-minutes:"), "{job}");
    assert!(job.contains("astral-sh/setup-uv@v5"), "{job}");
    assert!(
        job.contains("Swatinem/rust-cache@v2") && job.contains("workspaces: rune"),
        "{job}"
    );
    assert!(
        job.contains("save-if: ${{ github.ref == 'refs/heads/main' }}"),
        "only main saves Rune's big build cache: {job}"
    );
    assert!(
        job.contains("RUNE_ALLOW_NO_GPU: \"1\""),
        "the switch is set for every step: {job}"
    );
    let sync = position(&job, "uv sync --project python");
    let fmt = position(&job, FMT);
    let clippy = position(&job, CLIPPY);
    let test = position(&job, "rune/scripts/ci-test.sh");
    assert!(
        sync < fmt && fmt < clippy && clippy < test,
        "uv sync, fmt, clippy, tests in that order: {job}"
    );
    // the three checks run in rune/, and the test step is the script that runs `cargo test --workspace` there
    assert_eq!(job.matches("working-directory: rune").count(), 2, "{job}");
    assert!(fs::read_to_string(SCRIPT)
        .unwrap()
        .contains("cargo test --workspace --no-fail-fast "));
    // the toolchain is the one rune/rust-toolchain.toml names
    let toolchain = fs::read_to_string(TOOLCHAIN).unwrap();
    let channel = toolchain
        .lines()
        .find_map(|l| l.strip_prefix("channel = \""))
        .unwrap()
        .trim_end_matches('"');
    assert!(
        job.contains(&format!("toolchain: \"{channel}\"")),
        "toolchain {channel}: {job}"
    );
}

struct Run {
    out: Output,
    summary: String,
    stub_log: String,
}

static CALLS: AtomicUsize = AtomicUsize::new(0);

/// `ci-test.sh` with a stub `cargo` whose body is `stub` (bash). The stub notes its folder, arguments
/// and `CARGO_TERM_COLOR` in `stub.log`; the real cargo is never on the PATH. The script runs with
/// `CARGO_TERM_COLOR=always`, as CI does.
fn run_script(stub: &str) -> Run {
    let call = CALLS.fetch_add(1, Ordering::SeqCst);
    let dir: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ci-checks-{}-{call}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("bin")).unwrap();
    let cargo = dir.join("bin/cargo");
    fs::write(
        &cargo,
        format!(
            "#!/bin/bash\necho \"$PWD $* [color=${{CARGO_TERM_COLOR:-}}]\" >> '{}/stub.log'\n{STUB_HELPERS}{stub}\n",
            dir.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let summary = dir.join("summary.md");
    let out = Command::new("/bin/bash")
        .arg(SCRIPT)
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", dir.join("bin").display()),
        )
        .env("TMPDIR", &dir)
        .env("CARGO_TERM_COLOR", "always")
        .env("GITHUB_STEP_SUMMARY", &summary)
        .output()
        .unwrap();
    let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap_or_default();
    Run {
        out,
        summary: read("summary.md"),
        stub_log: read("stub.log"),
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// What the real cargo prints, copied from a run: the "Running" line goes to stderr, with colour
/// codes when `CARGO_TERM_COLOR` says `always`; libtest prints `test <name> ... ` and, under
/// `--nocapture`, the test's own output follows on the same line.
const STUB_HELPERS: &str = r#"
running_line() {
  if [ "${CARGO_TERM_COLOR:-}" = always ]; then
    printf '\033[1m\033[92m     Running\033[0m %s\n' "$1" >&2
  else
    printf '     Running %s\n' "$1" >&2
  fi
}
scene() { printf 'test %s ... ' "$1"; echo "skipped: no GPU adapter: none found (RUNE_ALLOW_NO_GPU=1)" >&2; echo ok; }
"#;

const SKIPS: &str = r#"
running_line "unittests src/main.rs (target/debug/deps/arbor_rune-1)"
printf 'running 1 test\ntest it_adds ... ok\n\ntest result: ok. 1 passed\n\n'
running_line "tests/snap.rs (target/debug/deps/snap-2)"
printf 'running 3 tests\n'
scene snap_draws_the_empty_window
printf 'test a_plain_test ... ok\n'
scene snap_draws_the_second_window
printf '\ntest result: ok. 3 passed\n\n'
printf '   Doc-tests arbor_core\n\nrunning 0 tests\n\ntest result: ok. 0 passed\n'
"#;

// No Metal adapter on the runner → the scenes skip and the job lists each by test program and test name.
#[test]
fn ci_test_lists_the_gpu_scenes_that_skipped_and_exits_0() {
    let run = run_script(&format!("{SKIPS}exit 0"));
    assert_eq!(run.out.status.code(), Some(0), "{}", text(&run.out));
    let said = text(&run.out);
    assert!(
        said.contains("test result: ok. 3 passed"),
        "cargo's own output is shown: {said}"
    );
    let list = "GPU scenes skipped (RUNE_ALLOW_NO_GPU=1):\n  1 x tests/snap.rs (target/debug/deps/snap-2): snap_draws_the_empty_window: skipped: no GPU adapter: none found (RUNE_ALLOW_NO_GPU=1)\n  1 x tests/snap.rs (target/debug/deps/snap-2): snap_draws_the_second_window: skipped: no GPU adapter: none found (RUNE_ALLOW_NO_GPU=1)";
    assert!(said.contains(list), "the log lists the skips: {said}");
    assert!(
        run.summary.contains(list),
        "so does the step summary: {}",
        run.summary
    );
}

// The script gives cargo one test at a time and no colour, whatever the environment asks for, so a
// skip line can't be split by another test and the "Running" line has no colour codes before it. A
// test program that fails doesn't stop the ones after it.
#[test]
fn ci_test_runs_every_program_one_test_at_a_time_with_cargo_s_colours_off() {
    let run = run_script("exit 0");
    assert!(
        run.stub_log.ends_with(
            "/rune test --workspace --no-fail-fast -- --nocapture --test-threads=1 [color=never]\n"
        ),
        "run in rune/: {}",
        run.stub_log
    );
}

#[test]
fn ci_test_says_so_when_no_scene_skipped() {
    let run = run_script("echo 'test result: ok. 9 passed'\nexit 0");
    assert_eq!(run.out.status.code(), Some(0), "{}", text(&run.out));
    assert!(
        text(&run.out).contains("No GPU scene was skipped."),
        "{}",
        text(&run.out)
    );
    assert!(
        run.summary.contains("No GPU scene was skipped."),
        "{}",
        run.summary
    );
}

// A failing, timed-out or killed cargo never turns green through the pipe.
#[test]
fn ci_test_passes_cargo_s_failure_through_with_its_exit_code() {
    for (stub, code) in [
        (
            format!("{SKIPS}echo 'test result: FAILED. 1 failed' >&2\nexit 101"),
            101,
        ),
        ("exit 124".to_string(), 124),
        ("kill -TERM $$".to_string(), 143),
    ] {
        let run = run_script(&stub);
        assert_eq!(
            run.out.status.code(),
            Some(code),
            "stub `{stub}`: {}",
            text(&run.out)
        );
        assert!(
            !run.summary.is_empty(),
            "the summary is written on failure too (stub `{stub}`)"
        );
    }
    let run = run_script("echo 'boom' >&2\nexit 101");
    assert!(
        text(&run.out).contains("boom"),
        "a failing cargo's output is shown: {}",
        text(&run.out)
    );
}
