//! The four shared-library functions of the sync group on a stand-in worker that writes down each
//! call and answers as the test says: the arguments the worker gets (each value in one argument
//! with its option), the typed answers, the arguments that are refused before the worker is asked,
//! what a viewer and a stranger are refused, the wait for the library's lock, the link a join may
//! be given and what a join that is stopped leaves in its folder.
//!
//! The stand-in is told what to do by files in the scratch folder: `say-<command>` is what it
//! prints, `err-<command>` what it says on standard error, `exit-<command>` its exit code, and
//! `made-<command>` a file name it makes in the folder given by `--dest` before it answers (with
//! `clone-<command>` the folder is a clone of the address that file holds). A
//! `never` pipe nobody writes to is where it waits when `hang-<command>` is there. A call is
//! written down in one write, so the sign-in check Core makes beside it can't be mixed into it.

mod api_support;
mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use api_support::{put, text};
use arbor_core::api::sync::*;
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{ApiError, ErrorKind};
use common::library_in;
use common::standin::Fifo;
use core_support::{make_repository, until, Running, Setup, NOTHING, WAIT};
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
if [ -e "$here/clone-$key" ]; then printf '[remote "origin"]\n\turl = %s\n' "$(cat "$here/clone-$key")" > "$dest/.git/config"; fi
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

/// A join whose worker never answers ends at its deadline (capped to a second here), and what it
/// made is taken back: the folder when the join made it, what is in it when it was there empty.
/// What was in a folder that was not empty is never touched.
#[test]
fn a_join_that_never_answers_ends_at_its_deadline_and_leaves_nothing_it_made() {
    let setup = Setup::new()
        .with_worker(WORKER)
        .with_deadline_cap(Duration::from_secs(1));
    let run = setup.start();
    let _never = Fifo::new(&run.scratch.root, "never");
    fs::write(run.scratch.root.join("hang-library-join"), "").unwrap();
    fs::write(run.scratch.root.join("made-library-join"), "partial").unwrap();
    let dir = run.scratch.dir.path().join("joins");
    fs::create_dir_all(&dir).unwrap();

    // A folder that is not there: gone again; the folder it was made in stays.
    let fresh = dir.join("fresh/lib");
    let error = join(&run, &remote(), &text(&fresh)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io, "{error}");
    assert!(
        error.message.starts_with("worker timed out after 1s"),
        "{error}"
    );
    assert!(!fresh.exists(), "the half-made folder is left");
    assert!(dir.join("fresh").is_dir());

    // An empty folder: stays, empty.
    let empty = dir.join("empty");
    fs::create_dir_all(&empty).unwrap();
    join(&run, &remote(), &text(&empty)).unwrap_err();
    assert!(empty.is_dir());
    assert_eq!(
        fs::read_dir(&empty).unwrap().count(),
        0,
        "something is left"
    );

    // A folder with something in it: the stand-in puts its files beside the person's, and none of
    // them is removed. (The real worker refuses such a folder before it makes anything: that is
    // `a_join_that_fails_at_each_step_leaves_the_folder_as_it_was` of the real-worker tests.)
    let full = dir.join("full");
    put(&full, "mine.txt", "mine");
    put(&full, "sub/deep.txt", "deep");
    join(&run, &remote(), &text(&full)).unwrap_err();
    assert_eq!(fs::read_to_string(full.join("mine.txt")).unwrap(), "mine");
    assert_eq!(
        fs::read_to_string(full.join("sub/deep.txt")).unwrap(),
        "deep"
    );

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

/// A second join, of the same folder or another, does not begin while one is under way.
#[test]
fn a_join_waits_for_the_one_that_is_under_way() {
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
    let dest = dir.join("refused");
    fs::write(run.scratch.root.join("clone-library-join"), remote()).unwrap();
    join(&run, &remote(), &text(&dest)).unwrap_err();
    assert!(dest.join("theirs").exists());

    // The worker failed some other way: a clone of another address stays, one of the link's goes.
    fail(&run, "library-join", "OSError: something else\n", 1);
    for (address, stays) in [("https://example.org/other.git", true), (&remote(), false)] {
        let dest = dir.join(if stays { "another" } else { "same" });
        fs::write(run.scratch.root.join("clone-library-join"), address).unwrap();
        join(&run, &remote(), &text(&dest)).unwrap_err();
        assert_eq!(dest.join("theirs").exists(), stays, "{address}");
        assert_eq!(dest.exists(), stays, "{address}");
    }
    fs::remove_file(run.scratch.root.join("clone-library-join")).unwrap();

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
