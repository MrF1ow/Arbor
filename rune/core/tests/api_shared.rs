//! The four shared-library functions of the sync group on a stand-in worker that writes down each
//! call and answers as the test says: the arguments the worker gets (each value in one argument
//! with its option), the typed answers, the arguments that are refused before the worker is asked,
//! what a viewer and a stranger are refused, the wait for the library's lock, the link a join may
//! be given and what a join that is stopped leaves in its folder.
//!
//! The stand-in is told what to do by files in the scratch folder: `say-<command>` is what it
//! prints, `err-<command>` what it says on standard error, `exit-<command>` its exit code, and
//! `made-<command>` a file name it makes in the folder given by `--dest` before it answers. With
//! `puts-<command>` it moves the folder that file names there, which a test made before: a real
//! repository, there at once, as a clone that is done. A `never` pipe nobody writes to is where it
//! waits when `hang-<command>` is there. A call is written down in one write, so the sign-in check
//! Core makes beside it can't be mixed into it.

mod api_support;
mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use api_support::{put, text};
use arbor_core::api::sync::*;
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{ApiError, Core, ErrorKind, MemorySecretStore, PythonBridge};
use common::files::test_git;
use common::real::CLIS;
use common::standin::{sh, Fifo};
use common::{library_in, test_config, Scratch};
use core_support::{make_repository, until, Events, FakeWatch, Running, Setup, NOTHING, WAIT};
use serde_json::json;

const WORKER: &str = r#"
echo "$*" >> "$here/calls"
record=$(for a in "$@"; do printf '%s\037' "$a"; done; printf '\036')
printf '%s' "$record" >> "$here/argv"
key="$1"
case "$1" in
  check-auth) echo '{"authenticated":true}'; exit 0 ;;
esac
dest=""
for a in "$@"; do case "$a" in --dest=*) dest="${a#--dest=}" ;; esac; done
if [ -e "$here/made-$key" ] && [ -n "$dest" ]; then mkdir -p "$dest/.git"; printf x > "$dest/$(cat "$here/made-$key")"; fi
if [ -e "$here/puts-$key" ]; then
  from="$(cat "$here/puts-$key")"
  if [ -d "$dest" ]; then mv "$from/.git" "$from"/* "$dest/"; else mkdir -p "$(dirname "$dest")"; mv "$from" "$dest"; fi
  echo put >> "$here/put"
fi
if [ -e "$here/hang-$key" ]; then read x < "$here/never"; fi
if [ -e "$here/err-$key" ]; then cat "$here/err-$key" >&2; fi
if [ -e "$here/say-$key" ]; then cat "$here/say-$key"; else
  case "$key" in
    library-create) echo '{"name":"S","created_by":"me@x.org","members":[{"email":"me@x.org","role":"owner"}]}' ;;
    library-join) echo '{"path":"joined-here","name":"S","kind":"shared","created_by":"o@x.org","members":[{"email":"o@x.org","role":"owner"}]}' ;;
    library-members) echo '{"name":"S","created_by":"me@x.org","members":[{"email":"me@x.org","role":"owner"}]}' ;;
    library-provider) echo '{"name":"S","created_by":"me@x.org","members":[{"email":"me@x.org","role":"owner"}]}' ;;
  esac
fi
if [ -e "$here/exit-$key" ]; then exit "$(cat "$here/exit-$key")"; fi
"#;

const ME: &str = "me@x.org";

fn start() -> Running {
    Setup::new().with_worker(WORKER).start()
}

fn members_file(members: serde_json::Value) -> String {
    json!({"name": "S", "created_by": "o@x.org", "members": members}).to_string()
}

/// A library of the run's scratch folder that git takes for one, whose user is `ME`, with `file`
/// as its member list when given.
fn lib(run: &Running, file: Option<&str>) -> PathBuf {
    let root = library_in(&run.scratch, "lib");
    make_repository(&root, Some(ME));
    if let Some(file) = file {
        put(&root, ".arbor/library.json", file);
    }
    root
}

/// A member list with the user as its owner.
fn owner_file() -> String {
    members_file(json!([{"email": ME, "role": "owner"}]))
}

const SEP: &str = std::path::MAIN_SEPARATOR_STR;

/// A local path of a remote that is never opened, written from its parts.
fn remote() -> String {
    format!("{SEP}{}", ["srv", "git", "lib.git"].join(SEP))
}

fn say(run: &Running, key: &str, out: &str) {
    fs::write(run.scratch.root.join(format!("say-{key}")), out).unwrap();
}

fn fail(run: &Running, key: &str, err: &str, code: i32) {
    let dir = &run.scratch.root;
    fs::write(dir.join(format!("say-{key}")), "").unwrap();
    fs::write(dir.join(format!("err-{key}")), err).unwrap();
    fs::write(dir.join(format!("exit-{key}")), code.to_string()).unwrap();
}

/// Every call of the stand-in but a sign-in check, as its arguments.
fn argv(run: &Running) -> Vec<Vec<String>> {
    fs::read_to_string(run.scratch.root.join("argv"))
        .unwrap_or_default()
        .split('\u{1e}')
        .filter(|call| !call.is_empty())
        .map(|call| call.split('\u{1f}').map(str::to_string).collect::<Vec<_>>())
        .map(|mut call| {
            call.pop();
            call
        })
        .filter(|call| call.first().map(String::as_str) != Some("check-auth"))
        .collect()
}

fn words(call: &[&str]) -> Vec<String> {
    call.iter().map(|word| word.to_string()).collect()
}

fn kind_and_text(error: &ApiError) -> (ErrorKind, &str) {
    (error.kind, error.message.as_str())
}

fn create(run: &Running, root: &Path, name: Option<&str>) -> Result<SharedLibrary, ApiError> {
    create_shared_library(
        &run.core,
        CreateSharedLibraryArgs {
            root: text(root),
            name: name.map(str::to_string),
        },
    )
}

fn join(run: &Running, url: &str, dest: &str) -> Result<JoinedLibrary, ApiError> {
    join_library(
        &run.core,
        JoinLibraryArgs {
            url: url.into(),
            dest: dest.into(),
        },
    )
}

fn member(email: &str, role: &str) -> arbor_core::api::library::Member {
    arbor_core::api::library::Member {
        email: email.into(),
        role: role.into(),
    }
}

fn set_members(
    run: &Running,
    root: &Path,
    members: Vec<arbor_core::api::library::Member>,
) -> Result<SharedLibrary, ApiError> {
    library_set_members(
        &run.core,
        LibrarySetMembersArgs {
            root: text(root),
            members,
        },
    )
}

fn set_provider(
    run: &Running,
    root: &Path,
    id: Option<&str>,
    model: Option<&str>,
    clear: bool,
) -> Result<SharedLibrary, ApiError> {
    library_set_provider(
        &run.core,
        LibrarySetProviderArgs {
            root: text(root),
            id: id.map(str::to_string),
            model: model.map(str::to_string),
            clear,
        },
    )
}

// --- the arguments and the typed answers -------------------------------------------------------

#[test]
fn each_function_asks_the_worker_as_v063_did_and_gives_the_typed_answer() {
    let _turn = my_turn();
    let run = start();
    let root = lib(&run, Some(&owner_file()));
    let r = text(&root);
    let dest = text(&run.scratch.dir.path().join("joined"));

    // A name goes with its option; no name sends none.
    say(
        &run,
        "library-create",
        r#"{"name":"Mine","created_by":"me@x.org","members":[{"email":"me@x.org","role":"owner"}],"provider":{"id":"claude","model":"m"},"later":1}"#,
    );
    let made = create(&run, &root, Some("Mine")).unwrap();
    assert_eq!(
        made,
        SharedLibrary {
            name: "Mine".into(),
            created_by: ME.into(),
            members: vec![member(ME, "owner")],
            provider: Some(arbor_core::api::library::LibraryProvider {
                id: "claude".into(),
                model: "m".into()
            }),
        }
    );
    create(&run, &root, None).unwrap();

    let joined = join(&run, "https://example.org/lib.git", &dest).unwrap();
    assert_eq!(
        (joined.path.as_str(), joined.kind.as_str()),
        ("joined-here", "shared")
    );
    assert_eq!(joined.members, vec![member("o@x.org", "owner")]);

    // The members are one JSON text of one argument, each object's keys in alphabetical order.
    let listed = set_members(
        &run,
        &root,
        vec![member(ME, "owner"), member("-b@x.org", "viewer")],
    )
    .unwrap();
    assert_eq!(listed.members, vec![member(ME, "owner")]);

    set_provider(&run, &root, Some("claude"), Some(" opus "), false).unwrap();
    set_provider(&run, &root, None, None, true).unwrap();

    assert_eq!(
        argv(&run),
        [
            words(&["library-create", "--root", &r, "--name=Mine"]),
            words(&["library-create", "--root", &r]),
            words(&[
                "library-join",
                "--url=https://example.org/lib.git",
                &format!("--dest={dest}")
            ]),
            words(&[
                "library-members",
                "--root",
                &r,
                r#"--members=[{"email":"me@x.org","role":"owner"},{"email":"-b@x.org","role":"viewer"}]"#
            ]),
            words(&[
                "library-provider",
                "--root",
                &r,
                "--id=claude",
                "--model=opus"
            ]),
            words(&["library-provider", "--root", &r, "--clear"]),
        ]
    );
}

#[test]
fn a_value_a_person_types_that_starts_with_a_dash_is_one_argument_with_its_option() {
    let run = start();
    let root = lib(&run, Some(&owner_file()));
    create(&run, &root, Some("--root=/x")).unwrap();
    create(&run, &root, Some("")).unwrap();
    set_members(&run, &root, vec![member("--members=x", "owner")]).unwrap();
    let r = text(&root);
    assert_eq!(
        argv(&run),
        [
            words(&["library-create", "--root", &r, "--name=--root=/x"]),
            words(&["library-create", "--root", &r, "--name="]),
            words(&[
                "library-members",
                "--root",
                &r,
                r#"--members=[{"email":"--members=x","role":"owner"}]"#
            ]),
        ]
    );
}

#[test]
fn a_worker_answer_that_lacks_a_field_or_mistypes_one_is_invalid_worker_json_and_an_extra_is_ignored(
) {
    let _turn = my_turn();
    let run = start();
    let root = lib(&run, Some(&owner_file()));
    for (command, answer) in [
        ("library-create", r#"{"created_by":"x","members":[]}"#),
        (
            "library-create",
            r#"{"name":"S","created_by":"x","members":"all"}"#,
        ),
        ("library-members", r#"{"name":"S","created_by":"x"}"#),
        ("library-provider", r#"[]"#),
    ] {
        say(&run, command, answer);
        let error = match command {
            "library-create" => create(&run, &root, None).unwrap_err(),
            "library-members" => set_members(&run, &root, vec![member(ME, "owner")]).unwrap_err(),
            _ => set_provider(&run, &root, Some("claude"), Some("m"), false).unwrap_err(),
        };
        assert_eq!(error.kind, ErrorKind::Io, "{command}: {error}");
        assert!(
            error.message.starts_with("invalid worker json: "),
            "{command}: {error}"
        );
    }
    say(
        &run,
        "library-join",
        r#"{"path":"p","name":"S","kind":"shared","created_by":"o","members":[]}"#,
    );
    assert!(join(&run, &remote(), &text(&run.scratch.dir.path().join("d"))).is_ok());
    say(
        &run,
        "library-join",
        r#"{"name":"S","kind":"shared","created_by":"o","members":[]}"#,
    );
    let error = join(&run, &remote(), &text(&run.scratch.dir.path().join("d2"))).unwrap_err();
    assert!(
        error.message.starts_with("invalid worker json: "),
        "{error}"
    );
}

// --- refused arguments -------------------------------------------------------------------------

#[test]
fn a_provider_that_is_missing_or_not_one_of_the_set_and_a_model_that_is_no_model_id_are_invalid_and_clear_wins(
) {
    let run = start();
    let root = lib(&run, Some(&owner_file()));
    let refused = |id: Option<&str>, model: Option<&str>| {
        let error = set_provider(&run, &root, id, model, false).unwrap_err();
        (error.kind, error.message)
    };
    let invalid = ErrorKind::Invalid;
    assert_eq!(
        refused(None, Some("m")),
        (invalid, "provider id is required".into())
    );
    assert_eq!(
        refused(Some("  "), Some("m")),
        (invalid, "provider id is required".into())
    );
    assert_eq!(
        refused(Some("claude"), None),
        (invalid, "provider model is required".into())
    );
    assert_eq!(
        refused(Some("claude"), Some(" \t")),
        (invalid, "provider model is required".into())
    );
    // The id is judged after the model is there, so both missing says the id is.
    assert_eq!(
        refused(None, None),
        (invalid, "provider id is required".into())
    );
    assert_eq!(
        refused(Some("gpt"), Some("m")),
        (invalid, "Unknown provider: gpt".into())
    );
    assert_eq!(
        refused(Some("Claude"), Some("m")),
        (invalid, "Unknown provider: Claude".into())
    );
    for model in ["-x", "  --model=x", "a\nb", "a\u{7}b", "a\u{0}b"] {
        let (kind, _) = refused(Some("claude"), Some(model));
        assert_eq!(kind, invalid, "{model:?}");
    }
    assert!(
        argv(&run).is_empty(),
        "the worker was asked: {:?}",
        argv(&run)
    );

    // `clear` wins: an id that isn't one and a model that isn't one are not looked at.
    set_provider(&run, &root, Some("gpt"), Some("-x"), true).unwrap();
    set_provider(&run, &root, None, None, true).unwrap();
    let r = text(&root);
    assert_eq!(
        argv(&run),
        [
            words(&["library-provider", "--root", &r, "--clear"]),
            words(&["library-provider", "--root", &r, "--clear"]),
        ]
    );
    // Every id of the set is taken.
    for id in arbor_core::api::providers::PROVIDER_IDS {
        set_provider(&run, &root, Some(id), Some("m"), false).unwrap();
    }
}

#[test]
fn a_nul_byte_and_a_folder_that_is_not_there_or_not_absolute_are_refused_before_the_worker_is_asked(
) {
    let _turn = my_turn();
    let run = start();
    let root = lib(&run, Some(&owner_file()));
    let error = create(&run, &root, Some("a\0b")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
    // Judged before the library is looked for: a NUL byte in the name of a library that is not
    // there is the refusal, not the missing folder.
    let error = create(
        &run,
        &run.scratch.dir.path().join("not-there"),
        Some("a\0b"),
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
    let error = set_members(&run, &root, vec![member("a\0b", "owner")]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
    let error = set_members(&run, &root, vec![member(ME, "own\0er")]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
    for dest in ["relative/dir", "", "./x", "a\0b"] {
        let error = join(&run, &remote(), dest).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{dest:?}: {error}");
    }
    let gone = &run.scratch.dir.path().join("not-there");
    for error in [
        create(&run, gone, None).unwrap_err(),
        set_members(&run, gone, vec![member(ME, "owner")]).unwrap_err(),
        set_provider(&run, gone, None, None, true).unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::NotFound, "{error}");
    }
    assert!(argv(&run).is_empty(), "{:?}", argv(&run));
}

/// One table of the forms of a link: each must come out as the judge says, whichever way it is
/// written, and a refused one never reaches the worker and is never in the answer or the log.
#[test]
fn a_join_link_is_judged_as_one_table_of_forms_and_a_refused_one_never_reaches_the_worker() {
    let _turn = my_turn();
    let local_path = remote();
    let file_url = format!("file://{local_path}");
    let up = format!("{}{}lib.git", ".".repeat(2), SEP);
    let home_relative = format!("~{SEP}lib.git");
    let allowed: [&str; 7] = [
        "https://example.org/lib.git",
        "https://user:pw@example.org/lib.git",
        "ssh://git@example.org/srv/lib.git",
        "git@example.org:team/lib.git",
        &local_path,
        &file_url,
        "user@host:path/with.dots",
    ];
    let refused: [&str; 24] = [
        "",
        " ",
        "lib.git",
        "./lib.git",
        &up,
        &home_relative,
        "-oProxyCommand=x",
        "--upload-pack=x",
        "-b@host:path",
        "user@-host:path",
        "-user@host:path",
        "ext::sh -c x",
        "fd::7",
        "http://example.org/lib.git",
        "git://example.org/lib.git",
        "ftp://example.org/lib.git",
        "HTTPS://example.org/lib.git",
        "file://relative/lib.git",
        "https://example.org/lib.git ",
        " https://example.org/lib.git",
        "https://example.org/a b.git",
        "https://example.org/a\nb.git",
        "https://example.org/a\u{7}b.git",
        "http://user:hunter2@example.org/lib.git",
    ];
    let run = start();
    let dir = run.scratch.dir.path().join("joins");
    for (at, address) in allowed.into_iter().enumerate() {
        let dest = text(&dir.join(format!("ok-{at}")));
        join(&run, address, &dest).unwrap_or_else(|error| panic!("{address:?}: {error}"));
    }
    assert_eq!(argv(&run).len(), allowed.len(), "{:?}", argv(&run));
    for (at, address) in refused.into_iter().enumerate() {
        let dest = text(&dir.join(format!("no-{at}")));
        let error = join(&run, address, &dest).unwrap_err();
        assert_eq!(
            kind_and_text(&error),
            (
                ErrorKind::Invalid,
                "Only https, ssh and local paths can be a library remote."
            ),
            "{address:?}"
        );
        assert!(!dir.join(format!("no-{at}")).exists(), "{address:?}");
    }
    // The link is judged before the folder: a refused link and a folder that is no path give the
    // link's text.
    let error = join(&run, "ext::sh -c x", "relative/dest").unwrap_err();
    assert_eq!(
        error.message,
        "Only https, ssh and local paths can be a library remote."
    );
    assert_eq!(argv(&run).len(), allowed.len(), "the worker was asked");
    let log = fs::read_to_string(run.scratch.log_path()).unwrap_or_default();
    assert!(!log.contains("hunter2"), "a password is in the log");
}

// --- who may ------------------------------------------------------------------------------------

#[test]
fn a_viewer_and_a_stranger_are_refused_the_provider_before_the_worker_is_asked_and_members_go_to_the_workers_own_check(
) {
    for list in [
        json!([{"email": "o@x.org", "role": "owner"}, {"email": ME, "role": "viewer"}]),
        // Not a member at all: a viewer.
        json!([{"email": "o@x.org", "role": "owner"}]),
        // The email is compared case-folded: a different email is still a stranger.
        json!([{"email": "o@x.org", "role": "owner"}, {"email": "me@x.org.uk", "role": "owner"}]),
    ] {
        let run = start();
        let root = lib(&run, Some(&members_file(list.clone())));
        for (id, model, clear) in [(Some("claude"), Some("m"), false), (None, None, true)] {
            let error = set_provider(&run, &root, id, model, clear).unwrap_err();
            assert_eq!(
                kind_and_text(&error),
                (ErrorKind::Invalid, VIEWER_WRITE_DENIED),
                "{list}"
            );
        }
        assert!(argv(&run).is_empty(), "{list}: {:?}", argv(&run));
        // The worker's own check says who may change the members (an owner), so it is asked, and
        // its refusal comes back with its text and no more kind than any other worker text.
        fail(
            &run,
            "library-members",
            "Only an owner can edit library members and roles. Arbor's check is advisory; the git host's permissions are what actually enforce access.\n",
            1,
        );
        let error = set_members(&run, &root, vec![member(ME, "owner")]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{list}");
        assert!(
            error
                .message
                .contains("Only an owner can edit library members"),
            "{error}"
        );
        assert_eq!(argv(&run).len(), 1);
    }
}

#[test]
fn the_role_is_read_again_by_each_call_so_a_change_of_the_list_holds_from_the_next_call() {
    let run = start();
    let root = lib(
        &run,
        Some(&members_file(
            json!([{"email": ME, "role": "editor"}, {"email": "o@x.org", "role": "owner"}]),
        )),
    );
    set_provider(&run, &root, Some("claude"), Some("m"), false).unwrap();
    put(
        &root,
        ".arbor/library.json",
        &members_file(
            json!([{"email": ME, "role": "viewer"}, {"email": "o@x.org", "role": "owner"}]),
        ),
    );
    let error = set_provider(&run, &root, Some("claude"), Some("m"), false).unwrap_err();
    assert_eq!(error.message, VIEWER_WRITE_DENIED);
    put(
        &root,
        ".arbor/library.json",
        &members_file(json!([{"email": "ME@X.ORG", "role": "owner"}])),
    );
    set_provider(&run, &root, None, None, true).unwrap();
    assert_eq!(argv(&run).len(), 2);
}

#[test]
fn a_member_list_that_cannot_be_read_is_io_before_a_provider_is_set_and_the_workers_text_for_members(
) {
    for (file, said) in [
        ("{not json", "Invalid library.json"),
        (r#"{"name":"S"}"#, "Invalid library.json"),
        (
            r#"{"name":"S","created_by":"o","members":[{"email":"a","role":"owner"}],"api_key":"x"}"#,
            "library.json must not contain credentials",
        ),
    ] {
        let run = start();
        let root = lib(&run, Some(file));
        let error = set_provider(&run, &root, Some("claude"), Some("m"), false).unwrap_err();
        assert_eq!(kind_and_text(&error), (ErrorKind::Io, said), "{file}");
        assert!(argv(&run).is_empty());
        fail(&run, "library-members", &format!("{said}\n"), 1);
        let error = set_members(&run, &root, vec![member(ME, "owner")]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io);
        assert!(error.message.ends_with(said), "{error}");
    }
}

#[test]
fn a_shared_library_that_is_not_one_is_the_workers_text_for_a_provider_and_for_members() {
    let run = start();
    let root = lib(&run, None);
    for (command, said) in [
        ("library-provider", "No shared library at this folder."),
        ("library-members", "No shared library at this folder."),
        (
            "library-create",
            "Configure an Arbor remote for this folder before creating a shared library.",
        ),
    ] {
        fail(&run, command, &format!("{said}\n"), 1);
    }
    let errors = [
        set_provider(&run, &root, Some("claude"), Some("m"), false).unwrap_err(),
        set_members(&run, &root, vec![member(ME, "owner")]).unwrap_err(),
        create(&run, &root, None).unwrap_err(),
    ];
    for error in errors {
        assert_eq!(error.kind, ErrorKind::Io, "{error}");
    }
    assert_eq!(argv(&run).len(), 3, "each is asked of the worker");
}

// --- the sign-in refresh ------------------------------------------------------------------------

#[test]
fn a_provider_that_is_set_or_cleared_has_the_sign_in_refresh_look_at_once() {
    let (setup, root) = Setup::new().with_library("bio", true);
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "codex".to_string();
    let mut setup = setup.with_settings(settings).with_worker(WORKER);
    // The refresh would look again in an hour: only the call can make it look sooner.
    setup.auth_refresh = Some(Duration::from_secs(3600));
    let run = setup.start();
    make_repository(&root, Some(ME));
    let file = |provider: &str| {
        json!({"name": "S", "created_by": ME, "members": [{"email": ME, "role": "owner"}],
            "provider": {"id": provider, "model": "m"}})
        .to_string()
    };
    let asked = |provider: &str| {
        run.calls_to("check-auth")
            .iter()
            .filter(|call| call.contains(&format!("--provider {provider}")))
            .count()
    };
    // The refresh's first look is over before there is a file: it asks for the settings' provider.
    assert!(until(WAIT, || asked("codex") == 1));
    // What the worker would have written is there when the call returns.
    put(&root, ".arbor/library.json", &file("grok"));
    assert_eq!(asked("grok"), 0);
    set_provider(&run, &root, Some("grok"), Some("m"), false).unwrap();
    assert!(until(WAIT, || asked("grok") == 1), "{:?}", run.calls());

    // A call that fails changes nothing, so the refresh is not woken.
    fail(
        &run,
        "library-provider",
        "No shared library at this folder.\n",
        1,
    );
    put(&root, ".arbor/library.json", &file("claude"));
    assert!(set_provider(&run, &root, Some("claude"), Some("m"), false).is_err());
    // A look that was woken asks within milliseconds; the time is what a wrong one gets to show.
    assert!(!until(Duration::from_millis(500), || asked("claude") > 0));
}

// --- the library's lock -------------------------------------------------------------------------

#[test]
fn a_library_whose_lock_stays_held_is_busy_and_nothing_is_written_or_asked() {
    let run = start();
    let root = lib(&run, Some(&owner_file()));
    let before = fs::read_to_string(root.join(".arbor/library.json")).unwrap();
    let lock = root.join(".git/arbor-locks/git.lock");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let held = fs::File::create(&lock).unwrap();
    held.lock().unwrap();
    for error in [
        create(&run, &root, None).unwrap_err(),
        set_members(&run, &root, vec![member(ME, "owner")]).unwrap_err(),
        set_provider(&run, &root, Some("claude"), Some("m"), false).unwrap_err(),
        set_provider(&run, &root, None, None, true).unwrap_err(),
    ] {
        assert_eq!(
            kind_and_text(&error),
            (
                ErrorKind::Busy,
                "The library is busy. Try again in a moment."
            )
        );
    }
    assert!(argv(&run).is_empty());
    assert_eq!(
        fs::read_to_string(root.join(".arbor/library.json")).unwrap(),
        before
    );
    // Let go of the lock: the same calls go through.
    drop(held);
    create(&run, &root, None).unwrap();
    assert_eq!(argv(&run).len(), 1);
}

// --- a join that does not finish ------------------------------------------------------------------

/// A repository as `git clone` of `address` leaves it, in a new folder of the scratch folder: two
/// files, one of them in a folder, and a link to `outside`.
fn made_clone(scratch: &Scratch, address: &str, outside: &Path) -> PathBuf {
    static MADE: AtomicUsize = AtomicUsize::new(0);
    let name = format!("clone-{}", MADE.fetch_add(1, Ordering::Relaxed));
    let root = scratch.dir.path().join("made").join(name);
    put(&root, "a.md", "a");
    put(&root, "sub/b.md", "b");
    std::os::unix::fs::symlink(outside, root.join("out")).unwrap();
    let git = |args: &[&str]| {
        let out = test_git(scratch).run(Some(&root), args, &[]).unwrap();
        assert!(out.success(), "git {args:?}: {}", out.stderr_lossy());
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.name=T",
        "-c",
        "user.email=me@x.org",
        "commit",
        "-q",
        "-m",
        "x",
    ]);
    git(&["remote", "add", "origin", address]);
    root
}

/// Has the stand-in put `clone` at the folder of the next join.
fn puts(run: &Running, clone: &Path) {
    fs::write(run.scratch.root.join("puts-library-join"), text(clone)).unwrap();
}

/// How often the stand-in has put a clone at the folder it was given.
fn times_put(run: &Running) -> usize {
    fs::read_to_string(run.scratch.root.join("put")).map_or(0, |text| text.lines().count())
}

/// A join whose worker never answers ends at its deadline (capped to two seconds here), and the
/// clone it made is taken back: the folder too when the join made it, and what is in it when it was
/// there empty. A file that is not the clone's stays, in a folder of the clone's too.
#[test]
fn a_join_that_never_answers_ends_at_its_deadline_and_its_clone_is_taken_back() {
    let _turn = my_turn();
    let setup = Setup::new()
        .with_worker(WORKER)
        .with_deadline_cap(Duration::from_secs(2));
    let run = setup.start();
    let _never = Fifo::new(&run.scratch.root, "never");
    fs::write(run.scratch.root.join("hang-library-join"), "").unwrap();
    let dir = run.scratch.dir.path().join("joins");
    let outside = run.scratch.dir.path().join("outside");
    put(&outside, "keep.txt", "keep");
    let stopped = |dest: &Path, clone: &Path| {
        let before = times_put(&run);
        puts(&run, clone);
        let error = join(&run, &remote(), &text(dest)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{error}");
        assert!(
            error.message.starts_with("worker timed out after 2s"),
            "{error}"
        );
        assert_eq!(times_put(&run), before + 1, "the clone was never there");
    };

    // A folder that is not there: gone again; the folder it was made in stays.
    // The mark of a shared library, which the worker adds, is the clone's too.
    let fresh = dir.join("fresh/lib");
    let clone = made_clone(&run.scratch, &remote(), &outside);
    put(&clone, ".arbor/sync.json", "{}");
    stopped(&fresh, &clone);
    assert!(!fresh.exists(), "the clone is left");
    assert!(dir.join("fresh").is_dir());

    // An empty folder: stays, empty.
    let empty = dir.join("empty");
    fs::create_dir_all(&empty).unwrap();
    stopped(&empty, &made_clone(&run.scratch, &remote(), &outside));
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);

    // A clone that has no commit yet is its `.git` and nothing else.
    let early = dir.join("early");
    let clone = run.scratch.dir.path().join("made/early");
    put(&clone, ".git/config", &clone_config(&remote()));
    stopped(&early, &clone);
    assert!(!early.exists());

    // Files somebody put in the clone meanwhile stay, and what is the clone's goes.
    for name in ["shared-new", "shared-empty"] {
        let dest = dir.join(name);
        if name == "shared-empty" {
            fs::create_dir_all(&dest).unwrap();
        }
        let clone = made_clone(&run.scratch, &remote(), &outside);
        put(&clone, "mine.txt", "mine");
        put(&clone, "sub/mine.txt", "mine");
        put(&clone, "other/mine.txt", "mine");
        stopped(&dest, &clone);
        for kept in ["mine.txt", "sub/mine.txt", "other/mine.txt"] {
            assert_eq!(fs::read_to_string(dest.join(kept)).unwrap(), "mine");
        }
        for gone in [".git", "a.md", "sub/b.md", "out"] {
            assert!(
                fs::symlink_metadata(dest.join(gone)).is_err(),
                "{gone} is left"
            );
        }
    }
    assert_eq!(
        fs::read_to_string(outside.join("keep.txt")).unwrap(),
        "keep",
        "a link of the clone was followed"
    );
}

/// What is there after the deadline is left alone when it is not shown to be a clone of the link:
/// files with no repository, a clone of another address, and one git can't read that has files.
#[test]
fn a_join_that_ends_at_its_deadline_leaves_what_is_not_shown_to_be_its_clone() {
    let _turn = my_turn();
    let setup = Setup::new()
        .with_worker(WORKER)
        .with_deadline_cap(Duration::from_secs(2));
    let run = setup.start();
    let _never = Fifo::new(&run.scratch.root, "never");
    fs::write(run.scratch.root.join("hang-library-join"), "").unwrap();
    let dir = run.scratch.dir.path().join("joins");

    let other = made_clone(&run.scratch, "https://example.org/other.git", &dir);
    let plain = run.scratch.dir.path().join("made/plain");
    fs::create_dir_all(plain.join(".git")).unwrap();
    put(&plain, "a.md", "a");
    let unread = run.scratch.dir.path().join("made/unread");
    put(&unread, ".git/config", &clone_config(&remote()));
    put(&unread, "a.md", "a");
    for (name, made) in [("other", other), ("plain", plain), ("unread", unread)] {
        let dest = dir.join(name);
        puts(&run, &made);
        join(&run, &remote(), &text(&dest)).unwrap_err();
        assert_eq!(
            fs::read_to_string(dest.join("a.md")).unwrap(),
            "a",
            "{name}"
        );
        assert!(dest.join(".git").is_dir(), "{name}");
    }
    assert_eq!(times_put(&run), 3);
    fs::remove_file(run.scratch.root.join("puts-library-join")).unwrap();
    fs::write(run.scratch.root.join("made-library-join"), "partial").unwrap();

    // A folder with something in it: the stand-in puts its files beside the person's, and none of
    // them is removed, even when the folder is a clone of the link. (The real worker refuses such a
    // folder before it makes anything: that is
    // `a_join_that_fails_at_each_step_leaves_the_folder_as_it_was` of the real-worker tests.)
    let full = dir.join("full");
    fs::rename(made_clone(&run.scratch, &remote(), &dir), &full).unwrap();
    put(&full, "mine.txt", "mine");
    join(&run, &remote(), &text(&full)).unwrap_err();
    is_still_there(&full);
    assert_eq!(fs::read_to_string(full.join("sub/b.md")).unwrap(), "b");

    // A link as the folder: never followed or removed.
    let target = dir.join("target");
    fs::create_dir_all(&target).unwrap();
    put(&target, "keep.txt", "keep");
    let link = dir.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    join(&run, &remote(), &text(&link)).unwrap_err();
    assert_eq!(fs::read_to_string(target.join("keep.txt")).unwrap(), "keep");
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
}

/// Arbor quits while the worker is at it: nobody can ask git any more what the clone is, so it is
/// left as it is.
#[test]
fn a_join_a_quit_ends_under_way_leaves_its_clone() {
    let _turn = my_turn();
    let run = start();
    let _never = Fifo::new(&run.scratch.root, "never");
    fs::write(run.scratch.root.join("hang-library-join"), "").unwrap();
    let dest = run.scratch.dir.path().join("joined");
    let outside = run.scratch.dir.path().to_path_buf();
    puts(&run, &made_clone(&run.scratch, &remote(), &outside));
    let error = std::thread::scope(|scope| {
        let join = scope.spawn(|| join(&run, &remote(), &text(&dest)));
        assert!(until(WAIT, || times_put(&run) == 1));
        run.core.shutdown();
        join.join().unwrap().unwrap_err()
    });
    assert_eq!(error.kind, ErrorKind::Busy, "{error}");
    assert_eq!(fs::read_to_string(dest.join("sub/b.md")).unwrap(), "b");
    assert!(dest.join(".git/config").is_file());
}

/// Held by each test here whose join is made to wait or to fail. One join runs at a time in a
/// process, so without it a join of one test would wait behind one another test holds up, and what
/// that test takes for its own join's step would be something else.
static TURN: Mutex<()> = Mutex::new(());

fn my_turn() -> MutexGuard<'static, ()> {
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a person may put at the folder of a join while the join still waits: a clone of the link
/// they made themselves, with a file of theirs. Nothing in the folder tells it from the join's.
fn put_meanwhile(scratch: &Scratch, dest: &Path) {
    let clone = made_clone(scratch, &remote(), scratch.dir.path());
    put(&clone, "mine.txt", "mine");
    if dest.is_dir() {
        fs::remove_dir(dest).unwrap();
    }
    fs::rename(clone, dest).unwrap();
}

fn clone_config(address: &str) -> String {
    format!("[remote \"origin\"]\n\turl = {address}\n")
}

fn is_still_there(dest: &Path) {
    assert_eq!(fs::read_to_string(dest.join("mine.txt")).unwrap(), "mine");
    assert_eq!(fs::read_to_string(dest.join("sub/b.md")).unwrap(), "b");
    assert!(dest.join(".git/config").is_file());
}

/// `uv sync` fails after a person put something at the folder: no worker ran, so nothing there is
/// the join's, whether the folder was not there or was empty when the call began.
#[test]
fn a_join_whose_set_up_fails_removes_nothing_that_was_put_there_meanwhile() {
    let _turn = my_turn();
    let scratch = Scratch::new();
    let home = scratch.dir.path().join("home");
    let repo = scratch.dir.path().join("repo");
    put(&repo, "python/pyproject.toml", "[project]\nname = \"w\"\n");
    let started = Fifo::new(&scratch.root, "started");
    let go_on = Fifo::new(&scratch.root, "go-on");
    let (hold, calls) = (scratch.root.join("hold"), scratch.root.join("uv-calls"));
    let bin = home.join(".local/bin");
    for name in CLIS {
        sh(&bin, name, "exit 1");
    }
    sh(
        &bin,
        "uv",
        &format!(
            "held=no\n[ -e '{}' ] && held=yes\necho \"$1\" >> '{}'\n\
             if [ $held = yes ]; then printf x > '{}'; read go < '{}'; fi\nexit 2",
            hold.display(),
            calls.display(),
            started.path().display(),
            go_on.path().display()
        ),
    );
    let mut config = test_config(&scratch, Arc::new(Events::default()));
    config.python = PythonBridge::for_test(&home)
        .with_repo_dir(&repo)
        .with_sync_deadline(Duration::from_secs(20))
        .without_serve();
    config.secrets = Arc::new(MemorySecretStore::new());
    config.timings.auth_refresh = Duration::from_secs(3600);
    let bridge = config.python.clone();
    let core = Core::start_with_watch(config, FakeWatch::new().setup(), WAIT).unwrap();
    // The look at the sign-in that Core makes as it starts asks for a worker too. It is over
    // before the first join, which would otherwise share its `uv sync`.
    let seen = || fs::read_to_string(&calls).unwrap_or_default();
    assert!(until(WAIT, || seen() == "sync\n"
        && bridge.slot_counts().active == 0));
    fs::write(&hold, "").unwrap();
    let dir = scratch.dir.path().join("joins");
    fs::create_dir_all(dir.join("empty")).unwrap();
    for name in ["missing", "empty"] {
        let dest = dir.join(name);
        let args = JoinLibraryArgs {
            url: remote(),
            dest: text(&dest),
        };
        let error = std::thread::scope(|scope| {
            let join = scope.spawn(|| join_library(&core, args));
            started.wait(WAIT);
            put_meanwhile(&scratch, &dest);
            go_on.signal(WAIT);
            join.join().unwrap().unwrap_err()
        });
        assert!(
            error.message.contains("uv sync failed (exit 2)"),
            "{name}: {error} {:?}",
            seen()
        );
        is_still_there(&dest);
    }
    assert_eq!(seen(), "sync\n".repeat(3), "a worker was started");
    core.shutdown();
}

/// Arbor quits while a join waits for one of the three workers that may run at once.
#[test]
fn a_join_that_a_quit_ends_before_its_worker_starts_removes_nothing_that_was_put_there_meanwhile() {
    let _turn = my_turn();
    for name in ["missing", "empty"] {
        let mut setup = Setup::new().with_worker(WORKER);
        setup.auth_refresh = Some(Duration::from_secs(3600));
        let run = setup.start();
        // The look at the sign-in that Core makes as it starts takes one of the three for a moment.
        assert!(until(WAIT, || run.calls_to("check-auth").len() == 1
            && run.bridge.slot_counts().active == 0));
        let _never = Fifo::new(&run.scratch.root, "never");
        fs::write(run.scratch.root.join("hang-library-create"), "").unwrap();
        let dir = run.scratch.dir.path().join("joins");
        fs::create_dir_all(dir.join("empty")).unwrap();
        let dest = dir.join(name);
        let roots: Vec<PathBuf> = (0..3)
            .map(|n| {
                let root = library_in(&run.scratch, &format!("busy-{n}"));
                make_repository(&root, Some(ME));
                root
            })
            .collect();
        let error = std::thread::scope(|scope| {
            for root in &roots {
                scope.spawn(|| create(&run, root, None));
            }
            assert!(until(WAIT, || run.calls_to("library-create").len() == 3));
            let join = scope.spawn(|| join(&run, &remote(), &text(&dest)));
            assert!(until(WAIT, || run.bridge.slot_counts().waiting == 1));
            put_meanwhile(&run.scratch, &dest);
            run.core.shutdown();
            join.join().unwrap().unwrap_err()
        });
        assert_eq!(error.kind, ErrorKind::Busy, "{error}");
        assert!(run.calls_to("library-join").is_empty());
        is_still_there(&dest);
    }
}

/// A second join, of the same folder or another, does not begin while one is under way.
#[test]
fn a_join_waits_for_the_one_that_is_under_way() {
    let _turn = my_turn();
    let run = start();
    let never = Fifo::new(&run.scratch.root, "never");
    let hang = run.scratch.root.join("hang-library-join");
    fs::write(&hang, "").unwrap();
    let dest = text(&run.scratch.dir.path().join("joined"));
    let asked = || run.calls_to("library-join").len();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| join(&run, &remote(), &dest));
        assert!(until(WAIT, || asked() == 1));
        let second = scope.spawn(|| join(&run, &remote(), &dest));
        assert!(!until(NOTHING, || asked() > 1));
        fs::remove_file(&hang).unwrap();
        never.signal(WAIT);
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
    });
    assert_eq!(asked(), 2);
}

/// What is in the folder after a worker that exited by itself is removed only when it is a clone
/// of the link. Anything else, a clone of another library too, is somebody else's.
#[test]
fn a_join_the_worker_ends_by_itself_is_not_tidied_and_credentials_refused_are_auth() {
    let _turn = my_turn();
    let run = start();
    fs::write(run.scratch.root.join("made-library-join"), "theirs").unwrap();
    let dir = run.scratch.dir.path().join("joins");
    fs::create_dir_all(&dir).unwrap();
    let empty = dir.join("empty");
    fs::create_dir_all(&empty).unwrap();
    fail(&run, "library-join", "Destination is not empty.\n", 1);
    let error = join(&run, &remote(), &text(&empty)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.ends_with("Destination is not empty."),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(empty.join("theirs")).unwrap(),
        "x",
        "something the worker left is not the call's to remove"
    );

    // A clone of the link is somebody else's too when the worker refused the folder.
    fs::remove_file(run.scratch.root.join("made-library-join")).unwrap();
    let dest = dir.join("refused");
    puts(&run, &made_clone(&run.scratch, &remote(), &dir));
    join(&run, &remote(), &text(&dest)).unwrap_err();
    assert_eq!(fs::read_to_string(dest.join("sub/b.md")).unwrap(), "b");
    assert!(dest.join(".git/config").is_file());

    // The worker failed some other way: a clone of another address stays, one of the link's goes.
    fail(&run, "library-join", "OSError: something else\n", 1);
    for (address, stays) in [("https://example.org/other.git", true), (&remote(), false)] {
        let dest = dir.join(if stays { "another" } else { "same" });
        puts(&run, &made_clone(&run.scratch, address, &dir));
        join(&run, &remote(), &text(&dest)).unwrap_err();
        assert_eq!(dest.join("a.md").exists(), stays, "{address}");
        assert_eq!(dest.exists(), stays, "{address}");
    }
    assert_eq!(times_put(&run), 3);
    fs::remove_file(run.scratch.root.join("puts-library-join")).unwrap();

    fail(
        &run,
        "library-join",
        "fatal: Authentication failed for 'https://example.org/lib.git/'\n",
        1,
    );
    let error = join(
        &run,
        "https://example.org/lib.git",
        &text(&dir.join("auth")),
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth, "{error}");
}
