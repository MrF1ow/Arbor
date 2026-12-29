//! The shared-library functions of the sync group against the real Python worker, under a scratch
//! `HOME` with stand-ins for the provider CLIs in it, on libraries of the scratch folder and bare
//! repositories of the scratch folder as their remotes: a library made shared, given members and a
//! provider that is then cleared, what `library_show` says after each, a join from a local bare
//! repository, each step a join can fail at and what is on disk then, and who may change what.
//! None starts a provider CLI, which the stand-ins would show, and none leaves the scratch folder
//! or reaches a network.

mod common;
mod core_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arbor_core::api::library::{library_show, LibraryInfo, LibraryShow, LibraryShowArgs, Member};
use arbor_core::api::sync::*;
use arbor_core::python::PythonBridge;
use arbor_core::role::VIEWER_WRITE_DENIED;
use arbor_core::{ApiError, Core, ErrorKind, MemorySecretStore};
use common::files::test_git;
use common::real::Home;
use common::{assert_library_is_scratch, test_config, tree_of};
use core_support::{Events, FakeWatch};
use serde_json::json;

const ME: &str = "me@x.org";

fn git(home: &Home, dir: &Path, args: &[&str]) -> String {
    let out = test_git(&home.scratch)
        .run(Some(dir), args, &[])
        .expect("git runs");
    assert!(out.success(), "git {args:?}: {}", out.stderr_lossy());
    out.stdout_lossy().trim().to_string()
}

fn put(root: &Path, relative: &str, body: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_string()
}

fn member(email: &str, role: &str) -> Member {
    Member {
        email: email.into(),
        role: role.into(),
    }
}

struct World {
    home: Home,
    root: PathBuf,
    remote: PathBuf,
    core: Arc<Core>,
}

/// A Core with the real worker, and a library whose user is `ME` with one commit, and a bare
/// repository next to it. With `file`, the library has that as its member list.
fn world(file: Option<serde_json::Value>) -> World {
    let home = Home::new();
    let library = home.library();
    assert_library_is_scratch(&home.scratch, &library.root);
    let root = library.root.clone();
    git(&home, &root, &["config", "user.email", ME]);
    git(&home, &root, &["config", "user.name", "T"]);
    if let Some(file) = file {
        put(&root, ".arbor/library.json", &file.to_string());
    }
    git(&home, &root, &["add", "-A"]);
    git(&home, &root, &["commit", "-q", "-m", "library"]);
    let remote = home.scratch.dir.path().join("remote.git");
    fs::create_dir_all(&remote).unwrap();
    git(&home, &remote, &["init", "--bare", "-q"]);
    let mut config = test_config(&home.scratch, Arc::new(Events::default()));
    config.python = PythonBridge::for_test(&home.home)
        .with_env("GIT_CONFIG_NOSYSTEM", "1")
        .without_serve();
    config.secrets = Arc::new(MemorySecretStore::new());
    let core = Core::start_with_watch(config, FakeWatch::new().setup(), Duration::from_secs(5))
        .expect("Core starts");
    World {
        home,
        root,
        remote,
        core,
    }
}

fn file_of(members: serde_json::Value) -> serde_json::Value {
    json!({"name": "S", "created_by": "o@x.org", "members": members})
}

impl World {
    fn r(&self) -> String {
        text(&self.root)
    }

    fn set_remote(&self) {
        sync_set_remote(
            &self.core,
            SyncSetRemoteArgs {
                root: self.r(),
                url: text(&self.remote),
            },
        )
        .expect("a remote");
    }

    fn create(&self, name: Option<&str>) -> Result<SharedLibrary, ApiError> {
        create_shared_library(
            &self.core,
            CreateSharedLibraryArgs {
                root: self.r(),
                name: name.map(str::to_string),
            },
        )
    }

    fn members(&self, members: Vec<Member>) -> Result<SharedLibrary, ApiError> {
        library_set_members(
            &self.core,
            LibrarySetMembersArgs {
                root: self.r(),
                members,
            },
        )
    }

    fn provider(&self, id: &str, model: &str) -> Result<SharedLibrary, ApiError> {
        library_set_provider(
            &self.core,
            LibrarySetProviderArgs {
                root: self.r(),
                id: Some(id.into()),
                model: Some(model.into()),
                clear: false,
            },
        )
    }

    fn clear(&self) -> Result<SharedLibrary, ApiError> {
        library_set_provider(
            &self.core,
            LibrarySetProviderArgs {
                root: self.r(),
                id: None,
                model: None,
                clear: true,
            },
        )
    }

    fn show(&self) -> LibraryShow {
        show_of(&self.core, &self.root)
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.home, &self.root, args)
    }

    fn last_message(&self) -> String {
        self.git(&["log", "-1", "--format=%s"])
    }

    fn no_provider_was_started(&self) {
        let calls = self.home.cli_calls();
        assert!(
            calls
                .iter()
                .all(|call| call.starts_with("codex login status |")),
            "a provider CLI was started: {calls:?}"
        );
    }
}

fn show_of(core: &Core, root: &Path) -> LibraryShow {
    library_show(core, LibraryShowArgs { root: text(root) }).expect("library_show")
}

fn present(show: LibraryShow) -> LibraryInfo {
    match show {
        LibraryShow::Present(info) => info,
        other => panic!("{other:?}"),
    }
}

// --- create, members, provider ------------------------------------------------------------------

#[test]
fn a_library_is_made_shared_given_members_and_a_provider_that_is_cleared_and_library_show_says_so()
{
    let world = world(None);
    assert_eq!(world.show(), LibraryShow::Absent);
    // A library with no remote can't be made shared, and nothing is written.
    let error = world.create(None).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error.message.ends_with(
            "Configure an Arbor remote for this folder before creating a shared library."
        ),
        "{error}"
    );
    assert!(!world.root.join(".arbor/library.json").exists());
    world.set_remote();

    // The name is trimmed; an empty one and one of more than 80 characters are the worker's text.
    for (name, said) in [
        ("  ", "Library name must not be empty."),
        (
            &"n".repeat(81)[..],
            "Library name must be at most 80 characters.",
        ),
    ] {
        let error = world.create(Some(name)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io);
        assert!(error.message.ends_with(said), "{error}");
        assert!(!world.root.join(".arbor/library.json").exists());
    }
    let made = world.create(Some(" Study group ")).unwrap();
    assert_eq!(
        made,
        SharedLibrary {
            name: "Study group".into(),
            created_by: ME.into(),
            members: vec![member(ME, "owner")],
            provider: None,
        }
    );
    assert_eq!(world.last_message(), "library: share Study group");
    assert_eq!(
        world.git(&["status", "--porcelain", ".arbor/library.json"]),
        ""
    );
    assert!(
        sync_show(&world.core, SyncShowArgs { root: world.r() })
            .unwrap()
            .shared
    );
    let info = present(world.show());
    assert_eq!(
        (info.name.as_str(), info.role.as_str(), info.provider),
        ("Study group", "owner", None)
    );

    // A second call keeps the file as it is.
    assert_eq!(world.create(Some("Other")).unwrap(), made);

    // The members: the whole list, a commit of its own.
    let listed = world
        .members(vec![member(ME, "owner"), member("b@x.org", "editor")])
        .unwrap();
    assert_eq!(
        listed.members,
        vec![member(ME, "owner"), member("b@x.org", "editor")]
    );
    assert_eq!(world.last_message(), "library: update members");
    assert_eq!(present(world.show()).members, listed.members);
    // The same list again changes nothing and makes no commit.
    let head = world.git(&["rev-parse", "HEAD"]);
    world
        .members(vec![member(ME, "owner"), member("b@x.org", "editor")])
        .unwrap();
    assert_eq!(world.git(&["rev-parse", "HEAD"]), head);

    // The provider: set, shown, changed, cleared.
    let set = world.provider("claude", "opus").unwrap();
    assert_eq!(
        set.provider,
        Some(arbor_core::api::library::LibraryProvider {
            id: "claude".into(),
            model: "opus".into()
        })
    );
    assert_eq!(world.last_message(), "library: update provider");
    assert_eq!(present(world.show()).provider, set.provider);
    world.provider("grok", "grok-4").unwrap();
    assert_eq!(present(world.show()).provider.unwrap().id, "grok");
    assert_eq!(world.clear().unwrap().provider, None);
    assert_eq!(present(world.show()).provider, None);
    assert_eq!(
        world.git(&["status", "--porcelain", ".arbor/library.json"]),
        ""
    );
    // A model of more than 128 characters is the worker's refusal, and the file is as it was.
    let error = world.provider("claude", &"m".repeat(129)).unwrap_err();
    assert_eq!(
        (error.kind, error.message.ends_with("Invalid library.json")),
        (ErrorKind::Io, true)
    );
    assert_eq!(
        world.git(&["status", "--porcelain", ".arbor/library.json"]),
        ""
    );
    world.no_provider_was_started();
}

#[test]
fn a_member_list_the_worker_refuses_is_its_text_and_leaves_the_file_as_it_was() {
    let world = world(Some(file_of(json!([{"email": ME, "role": "owner"}]))));
    let before = fs::read_to_string(world.root.join(".arbor/library.json")).unwrap();
    for list in [
        vec![],
        vec![member(ME, "editor")],
        vec![member(ME, "owner"), member("ME@X.ORG", "viewer")],
        vec![member(ME, "boss")],
        vec![member("  ", "owner")],
    ] {
        let error = world.members(list.clone()).unwrap_err();
        assert_eq!(
            (error.kind, error.message.ends_with("Invalid library.json")),
            (ErrorKind::Io, true),
            "{list:?}: {error}"
        );
    }
    assert_eq!(
        fs::read_to_string(world.root.join(".arbor/library.json")).unwrap(),
        before
    );
}

// --- who may ------------------------------------------------------------------------------------

#[test]
fn a_viewer_and_a_stranger_may_not_set_the_provider_and_only_an_owner_changes_the_members() {
    for (role, entry) in [("viewer", true), ("stranger", false), ("editor", true)] {
        let mut members = vec![json!({"email": "o@x.org", "role": "owner"})];
        if entry {
            members.push(json!({"email": ME, "role": role}));
        }
        let world = world(Some(file_of(json!(members))));
        let before = fs::read_to_string(world.root.join(".arbor/library.json")).unwrap();
        let provider = world.provider("claude", "m");
        if role == "editor" {
            // An editor may set the provider and still may not change the members.
            provider.expect("an editor sets the provider");
        } else {
            let error = provider.unwrap_err();
            assert_eq!(
                (error.kind, error.message.as_str()),
                (ErrorKind::Invalid, VIEWER_WRITE_DENIED),
                "{role}"
            );
            assert!(world.clear().is_err());
        }
        let error = world.members(vec![member(ME, "owner")]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{role}");
        assert!(
            error
                .message
                .contains("Only an owner can edit library members and roles."),
            "{role}: {error}"
        );
        let after = fs::read_to_string(world.root.join(".arbor/library.json")).unwrap();
        if role != "editor" {
            assert_eq!(after, before, "{role}: the file changed");
        }
        assert_eq!(
            world.git(&["status", "--porcelain", ".arbor/library.json"]),
            ""
        );
    }
}

/// The worker writes the list and then commits it as the user it now names: an owner who lists
/// themselves as a viewer is refused by the commit, with the file already written and not
/// committed, as v0.6.3 left it. The role is read again by the next call, so the user is a viewer
/// from then on.
#[test]
fn an_owner_who_lists_themselves_as_a_viewer_is_refused_at_the_commit_and_is_a_viewer_from_the_next_call(
) {
    let world = world(Some(file_of(json!([{"email": ME, "role": "owner"}]))));
    world.provider("claude", "m").unwrap();
    world
        .members(vec![member(ME, "owner"), member("o@x.org", "owner")])
        .unwrap();
    let error = world
        .members(vec![member("o@x.org", "owner"), member(ME, "viewer")])
        .unwrap_err();
    assert_eq!(
        (error.kind, error.message.ends_with(VIEWER_WRITE_DENIED)),
        (ErrorKind::Invalid, true),
        "{error}"
    );
    assert_eq!(
        world.git(&["status", "--porcelain", ".arbor/library.json"]),
        "M .arbor/library.json"
    );
    let error = world.provider("claude", "m").unwrap_err();
    assert_eq!(error.message, VIEWER_WRITE_DENIED);
    let error = world.members(vec![member(ME, "owner")]).unwrap_err();
    assert!(error.message.contains("Only an owner"), "{error}");
    assert_eq!(present(world.show()).role, "viewer");
}

#[test]
fn a_member_file_that_cannot_be_read_is_invalid_library_json_for_each_of_the_three() {
    for file in ["{not json", r#"{"name":"S"}"#, "[]", ""] {
        let world = world(None);
        world.set_remote();
        put(&world.root, ".arbor/library.json", file);
        for error in [
            world.provider("claude", "m").unwrap_err(),
            world.clear().unwrap_err(),
            world.members(vec![member(ME, "owner")]).unwrap_err(),
        ] {
            assert_eq!(error.kind, ErrorKind::Io, "{file:?}");
            assert!(
                error.message.ends_with("Invalid library.json"),
                "{file:?}: {error}"
            );
        }
        assert_eq!(
            fs::read_to_string(world.root.join(".arbor/library.json")).unwrap(),
            file
        );
    }
}

// --- join ---------------------------------------------------------------------------------------

/// A shared library that has pushed its first commit to its bare repository, which a join clones.
fn shared_remote() -> World {
    let world = world(None);
    world.set_remote();
    world.create(Some("Study group")).unwrap();
    world
        .members(vec![member(ME, "owner"), member("b@x.org", "editor")])
        .unwrap();
    let report = sync_now(&world.core, SyncNowArgs { root: world.r() }).unwrap();
    assert!(
        matches!(report, SyncNow::Report(ref r) if r.action == "pushed"),
        "{report:?}"
    );
    world
}

fn join(world: &World, url: &str, dest: &Path) -> Result<JoinedLibrary, ApiError> {
    join_library(
        &world.core,
        JoinLibraryArgs {
            url: url.into(),
            dest: text(dest),
        },
    )
}

#[test]
fn a_shared_library_is_joined_from_a_local_bare_repository_and_shown() {
    let world = shared_remote();
    let scratch = world.home.scratch.dir.path();
    for (at, url) in [
        text(&world.remote),
        format!("file://{}", world.remote.display()),
    ]
    .into_iter()
    .enumerate()
    {
        // The folder is not there (and so is its parent), or is there and empty.
        let dest = if at == 0 {
            scratch.join("made/on/the/way/joined")
        } else {
            let dest = scratch.join("joined-empty");
            fs::create_dir_all(&dest).unwrap();
            dest
        };
        let joined = join(&world, &url, &dest).unwrap();
        assert_eq!(joined.path, text(&dest));
        assert_eq!(
            (
                joined.name.as_str(),
                joined.kind.as_str(),
                joined.created_by.as_str()
            ),
            ("Study group", "shared", ME)
        );
        assert_eq!(
            joined.members,
            vec![member(ME, "owner"), member("b@x.org", "editor")]
        );
        assert!(dest.join(".arbor/library.json").is_file());
        assert_eq!(
            git(&world.home, &dest, &["remote", "get-url", "arbor"]),
            url
        );
        let shown = sync_show(&world.core, SyncShowArgs { root: text(&dest) }).unwrap();
        assert!(shown.shared);
        assert_eq!(shown.remote.as_deref(), Some(url.as_str()));
        // The user of the new copy is nobody the list names: a viewer.
        let info = present(show_of(&world.core, &dest));
        assert_eq!(
            (info.name.as_str(), info.role.as_str()),
            ("Study group", "viewer")
        );
        let error = library_set_provider(
            &world.core,
            LibrarySetProviderArgs {
                root: text(&dest),
                id: Some("claude".into()),
                model: Some("m".into()),
                clear: false,
            },
        )
        .unwrap_err();
        assert_eq!(error.message, VIEWER_WRITE_DENIED);
    }
    world.no_provider_was_started();
}

/// Each way a join can fail, and what is in the folder afterwards: a folder that was there with
/// something in it is exactly as it was, one that was empty is empty and one that was not there is
/// not there.
#[test]
fn a_join_that_fails_at_each_step_leaves_the_folder_as_it_was() {
    let world = shared_remote();
    let scratch = world.home.scratch.dir.path();
    let url = text(&world.remote);
    let failed = |dest: &Path, url: &str, said: &str| {
        let error = join(&world, url, dest).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{said}: {error}");
        assert!(error.message.contains(said), "{said}: {error}");
    };

    // The folder has something in it: refused, and untouched.
    let full = scratch.join("full");
    put(&full, "mine.txt", "mine");
    put(&full, "sub/.hidden", "h");
    let before = tree_of(&full);
    failed(&full, &url, "Destination is not empty.");
    assert_eq!(tree_of(&full), before);
    // A file, and a link to an empty folder.
    let file = scratch.join("a-file");
    fs::write(&file, "x").unwrap();
    failed(&file, &url, "Destination must be a directory.");
    assert_eq!(fs::read_to_string(&file).unwrap(), "x");
    let target = scratch.join("empty-target");
    fs::create_dir_all(&target).unwrap();
    let link = scratch.join("a-link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    failed(&link, &url, "Destination must not be a symlink.");
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);

    // A remote that is not there: the clone fails. Nothing is left where the folder was not, and
    // an empty folder is empty again.
    let gone = text(&scratch.join("no-such.git"));
    let fresh = scratch.join("fresh");
    failed(&fresh, &gone, "no-such.git");
    assert!(!fresh.exists());
    let empty = scratch.join("empty");
    fs::create_dir_all(&empty).unwrap();
    failed(&empty, &gone, "no-such.git");
    assert!(empty.is_dir());
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);

    // A repository that is no library, and one whose member file is not valid.
    let plain = scratch.join("plain.git");
    for (name, body, said) in [
        ("plain", None, "Missing or invalid library.json"),
        ("broken", Some("{broken"), "Invalid library.json"),
    ] {
        let source = scratch.join(format!("{name}-work"));
        fs::create_dir_all(&source).unwrap();
        git(&world.home, &source, &["init", "-q"]);
        git(&world.home, &source, &["config", "user.email", ME]);
        git(&world.home, &source, &["config", "user.name", "T"]);
        put(&source, "readme.md", "# no library\n");
        if let Some(body) = body {
            put(&source, ".arbor/library.json", body);
        }
        git(&world.home, &source, &["add", "-A"]);
        git(&world.home, &source, &["commit", "-q", "-m", "x"]);
        let _ = &plain;
        let url = text(&source);
        let fresh = scratch.join(format!("{name}-fresh"));
        failed(&fresh, &url, said);
        assert!(!fresh.exists(), "{name}: the clone is left");
        let empty = scratch.join(format!("{name}-empty"));
        fs::create_dir_all(&empty).unwrap();
        failed(&empty, &url, said);
        assert_eq!(fs::read_dir(&empty).unwrap().count(), 0, "{name}");
    }

    // A library whose shared mark can't be written, a folder in its place: the worker fails after
    // the clone in a way it does not expect, and the clone goes all the same.
    let source = world.home.scratch.dir.path().join("marked");
    git(&world.home, scratch, &["clone", "-q", &url, &text(&source)]);
    git(&world.home, &source, &["config", "user.email", ME]);
    git(&world.home, &source, &["config", "user.name", "T"]);
    put(&source, ".arbor/sync.json/x", "x");
    git(&world.home, &source, &["add", "-f", "-A"]);
    git(&world.home, &source, &["commit", "-q", "-m", "a folder"]);
    let source = text(&source);
    let fresh = scratch.join("marked-fresh");
    failed(&fresh, &source, "sync.json");
    assert!(!fresh.exists(), "the clone is left");
    let empty = scratch.join("marked-empty");
    fs::create_dir_all(&empty).unwrap();
    failed(&empty, &source, "sync.json");
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);

    // A password in the link is the worker's refusal, with the password not shown.
    let error = join(
        &world,
        "https://user:hunter2@example.invalid/lib.git",
        &scratch.join("pw"),
    )
    .unwrap_err();
    assert!(!error.message.contains("hunter2"), "{error}");
    assert!(!scratch.join("pw").exists());
    let log = fs::read_to_string(world.home.scratch.log_path()).unwrap_or_default();
    assert!(!log.contains("hunter2"));
    world.no_provider_was_started();
}
