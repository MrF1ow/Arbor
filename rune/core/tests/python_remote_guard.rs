//! The remote guard in the bridge, against a stand-in worker and real git repositories in a
//! scratch folder: a library whose sync remote can reach a refused address never has a sync
//! started, and every other call for it runs with `GIT_ALLOW_PROTOCOL=none`.
//!
//! The stand-in worker writes one line to `calls` each time it is started, with the arguments and
//! the value `GIT_ALLOW_PROTOCOL` had for it, so "the worker was not started" is an empty file.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use arbor_core::process::CancelToken;
use arbor_core::python::PythonBridge;
use arbor_core::remote_address::NOT_ALLOWED;
use arbor_core::{ApiError, ErrorKind};
use common::standin::{sh, with_sh_worker, write_exec};
use common::{child_root, run_in_child, Scratch};

const PROMPT: Duration = Duration::from_secs(30);
const REFUSED: &str = "This library's remote isn't allowed: ";

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

/// A git repository in the scratch folder, run the way the bridge's own `git` runs: no system
/// configuration, and the scratch `HOME`.
fn git(dir: &Path, parts: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(parts)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {parts:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

struct World {
    scratch: Scratch,
    library: PathBuf,
    bridge: PythonBridge,
}

impl World {
    /// A git repository for the library and a bridge whose worker is the stand-in.
    fn new() -> World {
        let scratch = Scratch::new();
        let library = scratch.dir.path().join("library");
        fs::create_dir_all(&library).unwrap();
        git(&library, &["init", "-q"]);
        let program = sh(
            &scratch.root,
            "worker",
            r#"here=$(dirname "$0")
printf '%s|%s\n' "$*" "${GIT_ALLOW_PROTOCOL-unset}" >> "$here/calls"
echo '{"ok":true}'"#,
        );
        let bridge = with_sh_worker(
            PythonBridge::for_test(&scratch.root).with_env("GIT_CONFIG_NOSYSTEM", "1"),
            &program,
        )
        .without_serve();
        World {
            scratch,
            library,
            bridge,
        }
    }

    fn root(&self) -> String {
        self.library.display().to_string()
    }

    fn git(&self, parts: &[&str]) -> String {
        git(&self.library, parts)
    }

    /// What each start of the stand-in worker saw: its arguments, a `|`, and `GIT_ALLOW_PROTOCOL`
    /// (`unset` when it had none).
    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.scratch.root.join("calls"))
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn call(&self, parts: &[&str]) -> Result<serde_json::Value, ApiError> {
        self.bridge.run_json(&args(parts), PROMPT)
    }

    fn sync(&self, extra: &[&str]) -> Result<serde_json::Value, ApiError> {
        let root = self.root();
        let mut parts = vec!["sync", "--root", root.as_str()];
        parts.extend(extra);
        self.call(&parts)
    }

    fn grade(&self) -> Result<serde_json::Value, ApiError> {
        let root = self.root();
        self.call(&[
            "study-progress",
            "--root",
            &root,
            "--course",
            "c",
            "grade",
            "--id",
            "c1",
            "--result",
            "mastered",
        ])
    }
}

/// One way a library's sync remote can reach an address that is refused.
struct Refused {
    name: &'static str,
    set_up: fn(&World),
    /// The address as the refusal shows it.
    shown: &'static str,
}

const GOOD: &str = "https://example.com/team/library.git";

fn set_up_refused_url(w: &World) {
    w.git(&["config", "remote.arbor.url", "remotes/library.git"]);
}

fn set_up_second_refused_url(w: &World) {
    w.git(&["config", "remote.arbor.url", GOOD]);
    w.git(&["config", "--add", "remote.arbor.url", "ext::touch"]);
}

fn set_up_second_refused_url_with_a_good_pushurl(w: &World) {
    // A push goes to the pushurl and a fetch to the first url, so the second url is used by
    // neither; every address git lists for the remote is judged all the same.
    w.git(&["config", "remote.arbor.url", GOOD]);
    w.git(&["config", "--add", "remote.arbor.url", "ext::touch"]);
    w.git(&[
        "config",
        "remote.arbor.pushurl",
        "https://example.com/push.git",
    ]);
}

fn set_up_refused_pushurl(w: &World) {
    w.git(&["config", "remote.arbor.url", GOOD]);
    w.git(&["config", "remote.arbor.pushurl", "../elsewhere.git"]);
}

fn set_up_instead_of(w: &World) {
    w.git(&["config", "remote.arbor.url", GOOD]);
    w.git(&[
        "config",
        "url.../mirror/.insteadOf",
        "https://example.com/team/",
    ]);
}

fn set_up_push_instead_of(w: &World) {
    w.git(&["config", "remote.arbor.url", GOOD]);
    w.git(&[
        "config",
        "url.../push/.pushInsteadOf",
        "https://example.com/team/",
    ]);
}

fn set_up_origin_in_place_of_arbor(w: &World) {
    w.git(&["config", "remote.arbor.url", GOOD]);
    // The same address with the trailing `.git` left off: `origin` is the sync remote.
    w.git(&[
        "config",
        "remote.origin.url",
        "https://example.com/team/library",
    ]);
    w.git(&["config", "remote.origin.pushurl", "../elsewhere.git"]);
}

fn set_up_url_with_a_password(w: &World) {
    w.git(&[
        "config",
        "remote.arbor.url",
        "http://me:hunter2@example.com/team/library.git",
    ]);
}

fn set_up_line_feed_in_arbor(w: &World) {
    // Not the address `origin` has, whatever its first line is: `arbor` is the sync remote.
    w.git(&["config", "remote.origin.url", GOOD]);
    w.git(&["config", "remote.arbor.url", &format!("{GOOD}\n/srv/b.git")]);
    w.git(&["config", "remote.arbor.pushurl", "../elsewhere.git"]);
}

fn set_up_line_feed_in_origin(w: &World) {
    w.git(&[
        "config",
        "remote.origin.url",
        &format!("{GOOD}\n/srv/b.git"),
    ]);
    w.git(&["config", "remote.arbor.url", GOOD]);
    w.git(&["config", "remote.arbor.pushurl", "../elsewhere.git"]);
}

fn set_up_line_feed_between_good_addresses(w: &World) {
    w.git(&["config", "remote.arbor.url", &format!("{GOOD}\n/srv/b.git")]);
}

const REFUSED_SETUPS: [Refused; 11] = [
    Refused {
        name: "a url that is a relative path",
        set_up: set_up_refused_url,
        shown: "remotes/library.git",
    },
    Refused {
        name: "a second url that is refused",
        set_up: set_up_second_refused_url,
        shown: "ext::touch",
    },
    Refused {
        name: "a second url that is refused, beside a good pushurl",
        set_up: set_up_second_refused_url_with_a_good_pushurl,
        shown: "ext::touch",
    },
    Refused {
        name: "a pushurl that is refused",
        set_up: set_up_refused_pushurl,
        shown: "../elsewhere.git",
    },
    Refused {
        name: "an insteadOf that turns a good url into a refused one",
        set_up: set_up_instead_of,
        shown: "../mirror/library.git",
    },
    Refused {
        name: "a pushInsteadOf that turns a good push url into a refused one",
        set_up: set_up_push_instead_of,
        shown: "../push/library.git",
    },
    Refused {
        name: "origin in place of arbor",
        set_up: set_up_origin_in_place_of_arbor,
        shown: "../elsewhere.git",
    },
    Refused {
        name: "a url with a password, which is never shown",
        set_up: set_up_url_with_a_password,
        shown: "http://***@example.com/team/library.git",
    },
    Refused {
        name: "a line feed in arbor's url, whose first line is origin's url",
        set_up: set_up_line_feed_in_arbor,
        shown: "https://example.com/team/library.git\\n/srv/b.git",
    },
    Refused {
        name: "a line feed in origin's url, whose first line is arbor's url",
        set_up: set_up_line_feed_in_origin,
        shown: "../elsewhere.git",
    },
    Refused {
        name: "a line feed between two good addresses",
        set_up: set_up_line_feed_between_good_addresses,
        shown: "https://example.com/team/library.git\\n/srv/b.git",
    },
];

fn refusal(shown: &str) -> ApiError {
    ApiError::invalid(format!("{REFUSED}{shown}"))
}

#[test]
fn a_refused_address_stops_every_sync_before_a_worker_starts() {
    for case in REFUSED_SETUPS {
        let w = World::new();
        (case.set_up)(&w);
        let root = w.root();
        let wanted = Err(refusal(case.shown));
        assert_eq!(w.sync(&[]), wanted, "{}: a sync started by hand", case.name);
        assert_eq!(
            w.sync(&["--if-enabled"]),
            wanted,
            "{}: the owed sync",
            case.name
        );
        assert_eq!(
            w.call(&["sync-continue", "--root", &root]),
            wanted,
            "{}: a sync that goes on after a conflict",
            case.name
        );
        assert_eq!(
            w.calls(),
            Vec::<String>::new(),
            "{}: no worker was started",
            case.name
        );
    }
}

#[test]
fn any_other_call_for_a_refused_library_runs_with_every_protocol_closed() {
    for case in REFUSED_SETUPS {
        let w = World::new();
        (case.set_up)(&w);
        let root = w.root();
        w.grade().unwrap_or_else(|e| panic!("{}: {e}", case.name));
        // Not a sync: they read or set something and fetch and push nothing.
        w.sync(&["--show"]).unwrap();
        w.sync(&["--shared"]).unwrap();
        w.sync(&["--no-shared"]).unwrap();
        w.call(&["sync-abort", "--root", &root]).unwrap();
        w.call(&["commit-written", "--root", &root, "--no-sync"])
            .unwrap();
        let calls = w.calls();
        assert_eq!(calls.len(), 6, "{}: {calls:?}", case.name);
        for call in &calls {
            assert!(
                call.ends_with("|none"),
                "{}: started without the protocols closed: {call}",
                case.name
            );
        }
    }
}

#[test]
fn a_good_address_changes_nothing_about_a_call() {
    let w = World::new();
    w.git(&["config", "remote.arbor.url", GOOD]);
    w.git(&[
        "config",
        "--add",
        "remote.arbor.url",
        "git@example.com:team/a.git",
    ]);
    w.git(&["config", "remote.arbor.pushurl", "/srv/git/library.git"]);
    w.git(&["config", "remote.origin.url", "../not-the-sync-remote.git"]);
    w.grade().unwrap();
    w.sync(&[]).unwrap();
    w.sync(&["--if-enabled"]).unwrap();
    let root = w.root();
    w.call(&["sync-continue", "--root", &root]).unwrap();
    let calls = w.calls();
    assert_eq!(calls.len(), 4, "{calls:?}");
    for call in &calls {
        assert!(call.ends_with("|unset"), "{call}");
    }
}

#[test]
fn a_library_with_no_sync_remote_has_nothing_to_refuse() {
    // No git repository at all.
    let w = World::new();
    fs::remove_dir_all(w.library.join(".git")).unwrap();
    w.sync(&[]).unwrap();
    w.grade().unwrap();
    // A repository with no remote.
    let w = World::new();
    w.sync(&[]).unwrap();
    w.grade().unwrap();
    // Only `origin`, and a refused one: the worker syncs with `arbor` alone, so there is no remote
    // for it to send anything to.
    let w = World::new();
    w.git(&["config", "remote.origin.url", "../elsewhere.git"]);
    w.sync(&[]).unwrap();
    w.grade().unwrap();
    for call in w.calls() {
        assert!(call.ends_with("|unset"), "{call}");
    }
}

#[test]
fn origin_with_another_address_is_not_the_sync_remote() {
    let w = World::new();
    w.git(&["config", "remote.arbor.url", GOOD]);
    w.git(&[
        "config",
        "remote.origin.url",
        "https://example.com/other.git",
    ]);
    w.git(&["config", "remote.origin.pushurl", "../elsewhere.git"]);
    w.sync(&[]).unwrap();
    assert_eq!(w.calls().len(), 1);
    assert!(w.calls()[0].ends_with("|unset"));
}

#[test]
fn an_address_changed_between_two_syncs_is_seen_by_the_second() {
    let w = World::new();
    w.git(&["config", "remote.arbor.url", GOOD]);
    w.sync(&[]).unwrap();
    w.git(&["config", "remote.arbor.pushurl", "../elsewhere.git"]);
    assert_eq!(w.sync(&[]), Err(refusal("../elsewhere.git")));
    w.git(&["config", "--unset", "remote.arbor.pushurl"]);
    w.sync(&[]).unwrap();
    // A file the configuration includes counts as the configuration.
    let extra = w.scratch.dir.path().join("extra.gitconfig");
    fs::write(&extra, "[remote \"arbor\"]\n\tpushurl = ext::touch\n").unwrap();
    w.git(&["config", "include.path", extra.to_str().unwrap()]);
    assert_eq!(w.sync(&[]), Err(refusal("ext::touch")));
    fs::write(&extra, "").unwrap();
    w.sync(&[]).unwrap();
    assert_eq!(w.calls().len(), 3);
}

#[test]
fn a_good_address_can_be_set_on_a_library_whose_old_one_is_refused() {
    let w = World::new();
    set_up_refused_url(&w);
    let root = w.root();
    w.sync(&["--set-remote", "/srv/git/library.git"]).unwrap();
    assert_eq!(
        w.calls(),
        [format!(
            "sync --root {root} --set-remote /srv/git/library.git|none"
        )]
    );
}

#[test]
fn an_address_given_to_set_or_join_is_judged_before_the_worker_is_asked() {
    let w = World::new();
    let root = w.root();
    let dest = w.scratch.dir.path().join("joined").display().to_string();
    for address in [
        "../library.git",
        "ext::sh -c touch% /tmp/x",
        "-oProxyCommand=x",
        "http://example.com/library.git",
        "",
    ] {
        assert_eq!(
            w.sync(&["--set-remote", address]),
            Err(ApiError::invalid(NOT_ALLOWED)),
            "set {address:?}"
        );
        assert_eq!(
            w.call(&["library-join", "--url", address, "--dest", &dest]),
            Err(ApiError::invalid(NOT_ALLOWED)),
            "join {address:?}"
        );
        // The one-argument form of each option, which the api entry sends, is judged the same.
        assert_eq!(
            w.call(&[
                "library-join",
                &format!("--url={address}"),
                &format!("--dest={dest}")
            ]),
            Err(ApiError::invalid(NOT_ALLOWED)),
            "join {address:?} with --url="
        );
    }
    assert_eq!(w.calls(), Vec::<String>::new());
    // The same commands with a good address go through. A join names no library yet.
    w.sync(&["--set-remote", GOOD]).unwrap();
    w.call(&["library-join", "--url", GOOD, "--dest", &dest])
        .unwrap();
    assert_eq!(
        w.calls(),
        [
            format!("sync --root {root} --set-remote {GOOD}|unset"),
            format!("library-join --url {GOOD} --dest {dest}|unset"),
        ]
    );
}

#[test]
fn every_way_of_starting_a_worker_is_guarded() {
    let w = World::new();
    set_up_refused_url(&w);
    let root = w.root();
    let sync = args(&["sync", "--root", &root]);
    let wanted = refusal("remotes/library.git");
    assert_eq!(w.bridge.run_captured(&sync, PROMPT).unwrap_err(), wanted);
    let streamed = w
        .bridge
        .run_stream_lines(&sync, None, &CancelToken::new(), &mut |_, _| {});
    assert_eq!(streamed.result.unwrap_err(), wanted);
    let job = w.bridge.run_job_stream(&sync, &|| false, &mut |_| {});
    assert_eq!(job.unwrap_err(), wanted);
    assert_eq!(w.calls(), Vec::<String>::new());

    let grade = args(&["commit-written", "--root", &root, "--no-sync"]);
    w.bridge.run_captured(&grade, PROMPT).unwrap();
    w.bridge
        .run_stream_lines(&grade, None, &CancelToken::new(), &mut |_, _| {})
        .result
        .unwrap();
    w.bridge
        .run_job_stream(&grade, &|| false, &mut |_| {})
        .unwrap();
    let calls = w.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(
        calls.iter().all(|call| call.ends_with("|none")),
        "{calls:?}"
    );
}

#[test]
fn a_chat_names_its_library_in_its_request() {
    let w = World::new();
    set_up_refused_url(&w);
    let request = serde_json::json!({"root": w.root(), "question": "q"}).to_string();
    let call = w.bridge.run_stream_lines(
        &args(&["chat"]),
        Some(request.as_bytes()),
        &CancelToken::new(),
        &mut |_, _| {},
    );
    call.result.unwrap();
    assert_eq!(w.calls(), ["chat|none"]);
}

#[test]
fn a_remote_git_cannot_read_stops_a_sync_and_never_a_grade() {
    let w = World::new();
    w.git(&["config", "remote.arbor.url", GOOD]);
    // A folder git is not given as an absolute path can't be asked about.
    let relative = "library";
    let wanted = ErrorKind::Io;
    let error = w.call(&["sync", "--root", relative]).unwrap_err();
    assert_eq!(error.kind, wanted);
    assert!(
        error
            .message
            .starts_with("This library's remote can't be checked: "),
        "{}",
        error.message
    );
    assert_eq!(w.calls(), Vec::<String>::new());
    w.call(&[
        "study-progress",
        "--root",
        relative,
        "--course",
        "c",
        "grade",
        "--id",
        "c1",
        "--result",
        "mastered",
    ])
    .unwrap();
    let calls = w.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].ends_with("|none"), "{calls:?}");
}

#[test]
fn a_git_ended_by_a_signal_is_no_answer_so_a_sync_stops_and_a_grade_runs_with_protocols_closed() {
    let w = World::new();
    w.git(&["config", "remote.arbor.url", GOOD]);
    write_exec(
        &w.scratch.root.join(".local/bin"),
        "git",
        "#!/bin/sh\nkill -9 $$\n",
    );
    let error = w.sync(&[]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(
        error.message,
        "This library's remote can't be checked: git was ended by a signal"
    );
    assert_eq!(w.calls(), Vec::<String>::new());
    w.grade().unwrap();
    let calls = w.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].ends_with("|none"), "{calls:?}");
}

/// In a child whose own variables point git at another repository, as a shell inside a hook does.
#[test]
fn scenario_git_variables_that_point_elsewhere() {
    let Some(root) = child_root() else { return };
    for name in ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE"] {
        assert!(std::env::var_os(name).is_some(), "{name} is set here");
    }
    let bridge = with_sh_worker(
        PythonBridge::for_test(&root).with_env("GIT_CONFIG_NOSYSTEM", "1"),
        &root.join("worker"),
    )
    .without_serve();
    let library = root.join("library").display().to_string();
    bridge
        .run_json(&args(&["sync-abort", "--root", &library]), PROMPT)
        .unwrap();
}

#[test]
fn the_worker_and_the_check_read_the_same_repository_whatever_the_app_was_started_with() {
    let scratch = Scratch::new();
    let (library, other) = (scratch.root.join("library"), scratch.root.join("other"));
    for (dir, address) in [(&library, "../refused.git"), (&other, GOOD)] {
        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]);
        git(dir, &["config", "remote.arbor.url", address]);
    }
    sh(
        &scratch.root,
        "worker",
        r#"here=$(dirname "$0")
printf '%s|%s|%s|%s\n' "${GIT_DIR-unset}" "${GIT_INDEX_FILE-unset}" "${GIT_WORK_TREE-unset}" "${GIT_ALLOW_PROTOCOL-unset}" >> "$here/calls"
echo '{"ok":true}'"#,
    );
    let elsewhere = other.join(".git");
    let out = run_in_child(
        "scenario_git_variables_that_point_elsewhere",
        &scratch,
        &[
            ("GIT_DIR", elsewhere.to_str().unwrap()),
            ("GIT_INDEX_FILE", elsewhere.join("index").to_str().unwrap()),
            ("GIT_WORK_TREE", other.to_str().unwrap()),
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The library's own refused address was read, and the worker's `git` will read the library too.
    assert_eq!(
        fs::read_to_string(scratch.root.join("calls")).unwrap(),
        "unset|unset|unset|none\n"
    );
}

/// A `git` that writes down each call it gets and runs the real one, put first on the path of
/// every child of a bridge made for a test.
fn counting_git(w: &World) -> PathBuf {
    let real = std::env::var_os("PATH")
        .unwrap()
        .to_string_lossy()
        .split(':')
        .map(|dir| Path::new(dir).join("git"))
        .find(|path| path.is_file())
        .expect("git is on the path");
    let log = w.scratch.root.join("git-calls");
    write_exec(
        &w.scratch.root.join(".local/bin"),
        "git",
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        ),
    );
    log
}

#[test]
fn the_check_runs_four_git_processes_for_a_library_with_a_remote_and_one_without() {
    let w = World::new();
    let log = counting_git(&w);
    let git_calls = || -> Vec<String> {
        fs::read_to_string(&log)
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default()
    };
    // No `arbor` remote: one question settles it.
    w.grade().unwrap();
    assert_eq!(
        git_calls(),
        [format!("-C {} remote get-url arbor", w.root())]
    );
    fs::remove_file(&log).unwrap();
    // A remote: its address and `origin`'s, then every address of the one that is used.
    w.git(&["config", "remote.arbor.url", GOOD]);
    w.grade().unwrap();
    let root = w.root();
    assert_eq!(
        git_calls(),
        [
            format!("-C {root} remote get-url arbor"),
            format!("-C {root} remote get-url origin"),
            format!("-C {root} remote get-url --all arbor"),
            format!("-C {root} remote get-url --push --all arbor"),
        ]
    );
    // A call that names no library asks git nothing.
    fs::remove_file(&log).unwrap();
    w.call(&["list-providers"]).unwrap();
    assert_eq!(git_calls(), Vec::<String>::new());
}
