//! What an import does with the files it is given: a pick that is not a regular file is refused
//! before anything is copied, a file that changes while it is read is not copied, and every path
//! of the library an import writes goes through the library's resolver. Every library is a git
//! repository of the test's own scratch folder.

mod common;

use std::cell::Cell;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use arbor_core::import::picked::{sha256, Picked, ReadHooks};
use arbor_core::import::ImportChoice::{KeepBoth, Replace, Update};
use arbor_core::{ApiError, ErrorKind};
use common::api_values::{ABSOLUTE_PATHS, DEVICE, DOUBLE_SLASH, HOME, IDS, SLASH_DOT, UP, UP_X};
use common::files::tree;
use common::import_world::{no_flags, only, rewrite_later, temp_leftovers, World};
use common::standin::Fifo;
use common::{assert_library_is_scratch, awkward, spelled, tree_of};

fn not_a_file(name: &str) -> String {
    format!("Can't read {name}: not a file")
}

/// An `Invalid` error with this message.
fn assert_invalid(error: &ApiError, message: &str) {
    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Invalid, message)
    );
}

// ---- a pick that is not a regular file -----------------------------------------------------

/// Everything a path can lead to that is not a regular file, as a picked path: each is refused as
/// "Can't read <name>: not a file", before the class is changed, and none is opened in a way that
/// waits (the import has a time limit, and the pipe's other end is opened to end the test if it
/// blocks).
#[test]
fn a_pick_that_is_not_a_regular_file_is_refused_and_nothing_is_copied() {
    let world = World::digested("not-a-file");
    let inbox = world.root().join("inbox");
    fs::create_dir_all(&inbox).unwrap();
    let course = world.course();
    let fresh = world.inbox_file("fresh.pdf", b"%PDF-fresh");

    let folder = inbox.join("folder.pdf");
    fs::create_dir(&folder).unwrap();
    let pipe = Fifo::new(&inbox, "pipe.pdf");
    let socket_path = world.lib.scratch.dir.path().join("s.pdf");
    let socket = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    let dangling = inbox.join("dangling.pdf");
    symlink(inbox.join("nowhere.pdf"), &dangling).unwrap();
    let link_to_folder = inbox.join("linked-folder.pdf");
    symlink(&folder, &link_to_folder).unwrap();
    let link_to_pipe = inbox.join("linked-pipe.pdf");
    symlink(pipe.path(), &link_to_pipe).unwrap();
    let device = inbox.join("device.pdf");
    symlink(DEVICE, &device).unwrap();
    // The class is what must stay as it is; the inbox holds a pipe, which a read of the folder
    // would wait on.
    let before = tree_of(&course);

    let text = |path: &Path| path.to_string_lossy().into_owned();
    let kinds: Vec<(&str, String, &str)> = vec![
        ("a folder", text(&folder), "folder.pdf"),
        ("a pipe", text(pipe.path()), "pipe.pdf"),
        ("a socket", text(&socket_path), "s.pdf"),
        ("a device", DEVICE.to_string(), "null"),
        ("a link to a device", text(&device), "device.pdf"),
        ("a link to nothing", text(&dangling), "dangling.pdf"),
        (
            "a link to a folder",
            text(&link_to_folder),
            "linked-folder.pdf",
        ),
        ("a link to a pipe", text(&link_to_pipe), "linked-pipe.pdf"),
        (
            "a missing file",
            text(&inbox.join("missing.pdf")),
            "missing.pdf",
        ),
    ];
    for (kind, path, name) in kinds {
        let error = world
            .import_limited(&[&fresh, &path], |_| {}, Some(pipe.path().to_path_buf()))
            .unwrap_err();
        assert_invalid(&error, &not_a_file(name));
        // Refused before anything is copied: not even the file picked ahead of it.
        assert!(!course.join("fresh.pdf").exists(), "{kind}");
        assert_eq!(tree_of(&course), before, "{kind}");
    }
    drop(socket);
}

/// A path with no last part is named as it was given.
#[test]
fn a_pick_with_no_last_part_is_named_as_given() {
    let world = World::with_class("no-name");
    for (given, name) in [("/", "/"), ("", ""), (UP, UP), (".", ".")] {
        let error = world.import(&[given]).run().unwrap_err();
        assert_invalid(&error, &not_a_file(name));
    }
}

/// A pick that is a regular file is read through a link to it, and may lie outside the library.
#[test]
fn a_pick_is_followed_through_links_and_may_lie_outside_the_library() {
    let world = World::with_class("link-pick");
    let outside = world.lib.scratch.dir.path().join("elsewhere");
    fs::create_dir_all(&outside).unwrap();
    let real = outside.join("real.bin");
    fs::write(&real, b"%PDF-through-a-link").unwrap();
    let link = world.root().join("inbox");
    fs::create_dir_all(&link).unwrap();
    let link = link.join("alias.pdf");
    symlink(&real, &link).unwrap();

    let imported = world.import(&[&link.to_string_lossy()]).run().unwrap();

    // The stored name is the picked name, not the target's.
    assert_eq!(imported, vec!["alias.pdf"]);
    assert_eq!(
        fs::read(world.course().join("alias.pdf")).unwrap(),
        b"%PDF-through-a-link"
    );
    // What was stored is a regular file, not a link.
    assert!(!fs::symlink_metadata(world.course().join("alias.pdf"))
        .unwrap()
        .is_symlink());
}

/// An unsupported type is told apart from one that is not a file, and the order is the same for
/// each pick: a pick is looked at first.
#[test]
fn a_pick_of_an_unsupported_type_is_refused_by_its_type() {
    let world = World::with_class("unsupported");
    let notes = world.inbox_file("notes.txt", b"text");
    let no_extension = world.inbox_file("notes", b"text");
    for pick in [&notes, &no_extension] {
        let error = world.import(&[pick]).run().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert_eq!(error.message, format!("Unsupported file type: {pick}"));
    }
}

// ---- a file that changes while it is read --------------------------------------------------

fn changed(name: &str) -> String {
    format!("{name} changed while it was being read. Try again.")
}

/// Runs `change` the first time a picked file has been read through a chunk of it.
fn change_after_first_chunk<'a>(
    change: &'a dyn Fn(&Path),
    seen: &'a Cell<bool>,
) -> impl Fn(&Path, u64) + 'a {
    move |path, _| {
        if !seen.replace(true) {
            change(path);
        }
    }
}

fn append(path: &Path) {
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    std::io::Write::write_all(&mut file, b"more").unwrap();
}

fn shorten(path: &Path) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_len(3).unwrap();
}

/// The same length, a different time: what saving a file again gives.
fn save_again(path: &Path) {
    rewrite_later(
        path,
        &vec![b'z'; fs::metadata(path).unwrap().len() as usize],
    );
}

/// Another file renamed over the path: not the file that was opened.
fn replace_with_another(path: &Path) {
    let other = path.with_file_name("another-file");
    fs::write(
        &other,
        vec![b'q'; fs::metadata(path).unwrap().len() as usize],
    )
    .unwrap();
    fs::rename(other, path).unwrap();
}

/// A file that changes between its first byte and its last is not copied: the copy fails as `Io`
/// "<name> changed while it was being read. Try again.", nothing it made is left, and no flag is
/// set. Each way a file can change: it grows, it is cut short, it is saved again at the same
/// length, it is replaced by another file.
#[test]
fn a_file_that_changes_while_it_is_copied_is_not_stored_and_leaves_nothing() {
    type Change = (&'static str, fn(&Path));
    let changes: [Change; 4] = [
        ("grows", append),
        ("is cut short", shorten),
        ("is saved again at the same length", save_again),
        ("is replaced by another file", replace_with_another),
    ];
    for (what, change) in changes {
        // A new file, a file kept beside a stored one (with its flag), and one written over a
        // stored one (with its flag).
        let world = World::digested("changes-while-copied");
        let course = world.course();
        let pick = world.inbox_file("lecture.pdf", &vec![b'a'; 150_000]);
        let before = tree_of(world.root());
        let kinds = [
            ("new", None),
            ("kept", Some(KeepBoth)),
            ("replaced", Some(Replace)),
        ];
        for (kind, choice) in kinds {
            let target = match kind {
                "new" => world.inbox_file("fresh.pdf", &vec![b'a'; 150_000]),
                _ => pick.clone(),
            };
            let seen = Cell::new(false);
            let hook = change_after_first_chunk(&change, &seen);
            let mut import = world.import(&[&target]);
            if let Some(choice) = choice {
                import = import.choice(&target, choice);
            }
            let error = import
                .run_with(&ReadHooks {
                    before_open: &|_| {},
                    after_chunk: &hook,
                    ..ReadHooks::none()
                })
                .unwrap_err();

            let name = if kind == "new" {
                "fresh.pdf"
            } else {
                "lecture.pdf"
            };
            assert_eq!(
                (error.kind, error.message.as_str()),
                (ErrorKind::Io, changed(name).as_str()),
                "{what}, {kind}"
            );
            assert_eq!(
                fs::read(course.join("lecture.pdf")).unwrap(),
                b"%PDF-v1",
                "{what}, {kind}"
            );
            assert_eq!(
                world.names_in(&course),
                vec!["arbor-course.json", "digests", "lecture.pdf"],
                "{what}, {kind}"
            );
            assert_eq!(
                world.flags_of("Biology/lecture.pdf"),
                no_flags(),
                "{what}, {kind}"
            );
            assert_eq!(
                world.flags_of("Biology/lecture-2.pdf"),
                no_flags(),
                "{what}, {kind}"
            );
            assert_eq!(temp_leftovers(&course), Vec::<String>::new());
            // Nothing is left to find at all but the picked files, which are the user's.
            let after = tree_of(world.root());
            let new: Vec<_> = after.iter().filter(|e| !before.contains(e)).collect();
            assert!(
                new.iter()
                    .all(|(name, _)| name.starts_with("inbox") || name.starts_with(".arbor")),
                "{what}, {kind}: {new:?}"
            );
            // Put the picked file back for the next kind.
            fs::write(&pick, vec![b'a'; 150_000]).unwrap();
            let _ = fs::remove_file(world.inbox_path("another-file"));
        }
    }
}

/// The same for the read that makes the hash the clash is compared with: a file that changes
/// while it is hashed is `Io` "changed while it was being read", and the stored file stays.
#[test]
fn a_file_that_changes_while_it_is_hashed_is_not_compared_or_copied() {
    for change in [
        append as fn(&Path),
        shorten,
        save_again,
        replace_with_another,
    ] {
        let world = World::digested("changes-while-hashed");
        let pick = world.inbox_file("lecture.pdf", &vec![b'a'; 150_000]);
        let seen = Cell::new(false);
        let hook = change_after_first_chunk(&change, &seen);

        let error = world
            .import(&[&pick])
            .choice(&pick, Update)
            .run_with(&ReadHooks {
                before_open: &|_| {},
                after_chunk: &hook,
                ..ReadHooks::none()
            })
            .unwrap_err();

        assert_eq!(
            (error.kind, error.message.as_str()),
            (ErrorKind::Io, changed("lecture.pdf").as_str())
        );
        assert_eq!(
            fs::read(world.course().join("lecture.pdf")).unwrap(),
            b"%PDF-v1"
        );
        assert_eq!(temp_leftovers(&world.course()), Vec::<String>::new());
        assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    }
}

/// A hash taken for the plan of a file that is not the file at the copy gives the same error: the
/// file is saved again between the plan and the copy (the point the race hook is), so the copy
/// would store bytes the plan never looked at.
#[test]
fn a_file_saved_again_between_its_hash_and_its_copy_is_not_copied() {
    let world = World::digested("changes-between");
    let course = world.course();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let picked = world.inbox_path("lecture.pdf");
    let save = || rewrite_later(&picked, b"%PDF-v3");

    let error = world
        .import(&[&pick])
        .choice(&pick, Replace)
        .race(&save)
        .run()
        .unwrap_err();

    assert_eq!(
        (error.kind, error.message.as_str()),
        (ErrorKind::Io, changed("lecture.pdf").as_str())
    );
    assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v1");
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    assert_eq!(temp_leftovers(&course), Vec::<String>::new());
}

/// The check is on the open file, not on the path: a path that names a pipe by the time it is
/// opened is not opened for reading in a way that waits. The path is a regular file when it is
/// looked at and a pipe when it is opened.
#[test]
fn a_path_that_becomes_a_pipe_between_the_look_and_the_open_is_refused_without_waiting() {
    let world = World::with_class("becomes-a-pipe");
    let pick = world.inbox_file("swap.pdf", b"%PDF-before");
    // The pipe takes the name in the picked file's place, as the import is about to open it.
    fn swap(path: &Path) {
        if fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
            fs::remove_file(path).unwrap();
            let name = path.file_name().unwrap().to_str().unwrap();
            let _ = Fifo::new(path.parent().unwrap(), name);
        }
    }

    let error = world
        .import_limited(&[&pick], swap, Some(world.inbox_path("swap.pdf")))
        .unwrap_err();

    assert_invalid(&error, &not_a_file("swap.pdf"));
    assert_eq!(world.names_in(&world.course()), Vec::<String>::new());
    // An import opens a pick more than once: one open alone refuses it too.
    world.inbox_file("once.pdf", b"%PDF-before");
    let hooks = ReadHooks {
        before_open: &swap,
        ..ReadHooks::none()
    };
    let path = world.inbox_path("once.pdf");
    let error = Picked::open(&path, &hooks).map(drop).unwrap_err();
    assert_invalid(&error, &not_a_file("once.pdf"));
}

#[test]
fn a_hash_of_a_file_that_is_not_a_file_is_refused_the_same() {
    let world = World::with_class("hash-not-a-file");
    let folder = world.inbox_path("folder.pdf");
    fs::create_dir_all(&folder).unwrap();
    let hooks = ReadHooks::none();

    let error = sha256(&folder, &hooks).map(|h| h.sha256).unwrap_err();
    assert_invalid(&error, &not_a_file("folder.pdf"));
    let error = Picked::open(&folder, &hooks).map(drop).unwrap_err();
    assert_invalid(&error, &not_a_file("folder.pdf"));
    // A file's hash is what `sha256sum` says of it.
    let file = world.inbox_file("lecture.pdf", b"%PDF-v1");
    let hashed = sha256(&world.inbox_path("lecture.pdf"), &hooks).unwrap();
    assert_eq!(hashed.sha256, common::import_world::HASH_V1);
    drop(file);
}

// ---- awkward values ------------------------------------------------------------------------

/// Every awkward path as a pick, every awkward id as a class and a subfolder, and numbers, dates
/// and text in the places a person can type them: each is refused with a message and changes
/// nothing, and nothing panics or blocks. The class that is real keeps its files.
#[test]
fn awkward_values_are_refused_with_a_message_and_change_nothing() {
    let world = World::digested("awkward");
    let fresh = world.inbox_file("fresh.pdf", b"%PDF-fresh");
    let before = tree_of(world.root());

    // Paths, as picks: none of them is a file, and each is named by its last part (or as it was
    // given when it has none).
    let expected_names = [
        "",
        " ",
        "c d.txt",
        "x",
        "path",
        HOME,
        "x",
        ".hidden",
        "-rf",
        "a'b\"c",
        "a\nb",
        "名前.txt",
    ];
    let paths = awkward::paths();
    for (given, name) in paths
        .iter()
        .zip(expected_names.iter().chain(std::iter::once(&"")))
    {
        let name = if given.len() == 256 {
            given.as_str()
        } else {
            name
        };
        let error = world.import(&[&fresh, given]).run().unwrap_err();
        assert_invalid(&error, &not_a_file(name));
    }
    for given in ABSOLUTE_PATHS {
        let error = world.import(&[&fresh, given]).run().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{given:?}");
        assert!(
            error.message.starts_with("Can't read "),
            "{}",
            error.message
        );
        assert!(error.message.ends_with(": not a file"), "{}", error.message);
    }

    // Ids, numbers, dates and text as the class: one plain name that is not one is `Invalid`; one
    // that is plain and has no class is `NotFound`; none makes a folder.
    let mut classes: Vec<String> = IDS.iter().map(|id| id.to_string()).collect();
    classes.extend(awkward::NUMBERS.iter().map(|n| n.to_string()));
    classes.extend(["2026-12-28", "2026-02-30", "0000-00-00", "Dec 28"].map(String::from));
    classes.extend(awkward::texts());
    for class in &classes {
        let result = world.import(&[&fresh]).course(class).run();
        let error = result.expect_err(&format!("{class:?} was taken for a class"));
        assert!(
            matches!(error.kind, ErrorKind::Invalid | ErrorKind::NotFound),
            "{class:?}: {error:?}"
        );
        assert!(!error.message.is_empty());
    }
    // The same values as the subfolder of the real class. One that is not one plain name (empty, a
    // separator, `..`, a NUL) or has a dot in front is "Invalid subfolder"; one of the names Arbor
    // keeps for itself says it is reserved; one that is too long for the disk is "Invalid path"; every
    // other value is a folder that is made, used and then removed here.
    let mut subfolders = classes.clone();
    subfolders.extend(
        [
            "a/b",
            UP_X,
            ".hidden",
            "Local",
            "CHAT",
            "Study",
            "digests",
            "_ARBOR_CACHE",
        ]
        .map(String::from),
    );
    for sub in &subfolders {
        let result = world.import(&[&fresh]).sub(sub).run();
        let not_plain = sub.is_empty()
            || sub.contains(['/', '\\', '\0'])
            || sub.contains(UP)
            || sub.starts_with('.');
        let reserved = ["local", "chat", "study", "digests", "_arbor_cache"]
            .contains(&sub.to_ascii_lowercase().as_str());
        if not_plain {
            assert_invalid(&result.unwrap_err(), "Invalid subfolder");
        } else if reserved {
            let said = format!("\"{sub}\" is reserved. Choose a different folder name.");
            assert_invalid(&result.unwrap_err(), &said);
        } else if sub.len() > 255 {
            assert_invalid(&result.unwrap_err(), "Invalid path");
        } else {
            result.unwrap_or_else(|error| panic!("{sub:?} is a fine folder: {error:?}"));
            assert!(
                world.course().join(sub).join("fresh.pdf").is_file(),
                "{sub:?}"
            );
            fs::remove_dir_all(world.course().join(sub)).unwrap();
        }
    }
    assert_eq!(world.flags_of("Biology/lecture.pdf"), no_flags());
    assert_eq!(
        fs::read(world.course().join("lecture.pdf")).unwrap(),
        b"%PDF-v1"
    );
    assert_eq!(
        tree_of(world.root())
            .into_iter()
            .filter(|(name, _)| !name.starts_with("Biology") || name.starts_with("Biology/lecture"))
            .collect::<Vec<_>>(),
        before
            .into_iter()
            .filter(|(name, _)| !name.starts_with("Biology") || name.starts_with("Biology/lecture"))
            .collect::<Vec<_>>()
    );
}

// ---- the library's own paths go through the resolver ---------------------------------------

/// A pick that is deleted after it was looked at and before it is opened is the same to the user as
/// one that was never there.
#[test]
fn a_pick_deleted_just_before_it_is_opened_is_not_a_file() {
    let world = World::digested("deleted-before-open");
    let pick = world.inbox_file("fresh.pdf", b"%PDF-fresh");
    let before = tree_of(&world.course());

    let error = world
        .import(&[&pick])
        .run_with(&ReadHooks {
            before_open: &|path| {
                let _ = fs::remove_file(path);
            },
            ..ReadHooks::none()
        })
        .unwrap_err();

    assert_invalid(&error, &not_a_file("fresh.pdf"));
    assert_eq!(tree_of(&world.course()), before);
}

/// A name that is a link to nothing is taken when the names are planned, so the file gets the next
/// one, and no flag: it clashed with no source.
#[test]
fn a_second_file_of_a_batch_passes_over_a_name_that_is_a_link_to_nothing() {
    let world = World::with_class("link-to-nothing");
    symlink("nowhere", world.course().join("fresh-2.pdf")).unwrap();
    let one = world.file_in("a", "fresh.pdf", b"%PDF-a");
    let two = world.file_in("b", "fresh.pdf", b"%PDF-b");

    let imported = world.import(&[&one, &two]).run().unwrap();

    assert_eq!(imported, vec!["fresh.pdf", "fresh-3.pdf"]);
    assert_eq!(world.flags_of("Biology/fresh-3.pdf"), no_flags());
}

/// The first flag of a library keeps the user's local files out of git, once and after what the
/// file already says. An `info/exclude` that is a link out of the library is left alone, and the
/// import goes on without it.
#[test]
fn the_first_flag_keeps_the_local_files_out_of_git_but_never_through_a_link() {
    const LINE: &str = ".arbor/users/*/local/";
    for linked in [false, true] {
        let world = World::digested("exclude");
        let exclude = world.root().join(".git/info/exclude");
        fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        let _ = fs::remove_file(&exclude);
        let theirs = world.lib.scratch.dir.path().join("theirs");
        fs::write(&theirs, "*.log\n").unwrap();
        if linked {
            symlink(&theirs, &exclude).unwrap();
        } else {
            fs::write(&exclude, "*.log\n").unwrap();
        }
        let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

        assert_eq!(world.choose(&pick, KeepBoth).unwrap(), ["lecture-2.pdf"]);

        assert!(world.flags_of("Biology/lecture-2.pdf").auto_name);
        assert_eq!(fs::read_to_string(&theirs).unwrap(), "*.log\n");
        if !linked {
            assert_eq!(
                fs::read_to_string(&exclude).unwrap(),
                format!("*.log\n{LINE}\n")
            );
            // The folder is made anew: the line is not added a second time.
            fs::remove_dir_all(world.lib.local_dir()).unwrap();
            world.choose(&pick, KeepBoth).unwrap();
            assert_eq!(
                fs::read_to_string(&exclude).unwrap(),
                format!("*.log\n{LINE}\n")
            );
        }
    }
}

/// Where a link that leaves the library is put, and the choice that makes an import use it.
struct Escape {
    what: &'static str,
    /// A path under the library to make a link to the outside folder (its own folder first).
    at: &'static str,
    /// Whether the link is to a folder (`true`) or a file.
    to_folder: bool,
    choice: Option<arbor_core::import::ImportChoice>,
}

/// A link at each path of the library an import reads or writes, which leads out of it: the class
/// folder, the course manifest, the stored file an update writes over, the user's folder for flags
/// (`.arbor`), the flags file, its lock, and the folder of the repo lock. Each is "Invalid path",
/// refused before a pick is copied, and nothing outside is touched.
#[test]
fn a_link_that_leaves_the_library_is_refused_before_anything_is_copied() {
    let escapes = [
        Escape {
            what: "class folder",
            at: "Biology",
            to_folder: true,
            choice: None,
        },
        Escape {
            what: "course manifest",
            at: "Biology/arbor-course.json",
            to_folder: false,
            choice: None,
        },
        Escape {
            what: "arbor folder",
            at: ".arbor",
            to_folder: true,
            choice: Some(KeepBoth),
        },
        Escape {
            what: "flags file",
            at: ".arbor/users/member@example.com/local/source-flags.json",
            to_folder: false,
            choice: Some(KeepBoth),
        },
        Escape {
            what: "flags lock",
            at: ".arbor/users/member@example.com/local/source-flags.lock",
            to_folder: false,
            choice: Some(KeepBoth),
        },
        Escape {
            what: "folder of the repo lock",
            at: ".git/arbor-locks",
            to_folder: true,
            choice: Some(KeepBoth),
        },
        Escape {
            what: "repo lock",
            at: ".git/arbor-locks/git.lock",
            to_folder: false,
            choice: Some(Update),
        },
        Escape {
            what: "subfolder",
            at: "Biology/Unit",
            to_folder: true,
            choice: None,
        },
    ];
    for escape in escapes {
        let world = World::digested("escape");
        let outside = world.lib.scratch.dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("victim"), "").unwrap();
        let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
        let fresh = world.inbox_file("fresh.pdf", b"%PDF-fresh");
        let target = if escape.to_folder {
            outside.clone()
        } else {
            outside.join("victim")
        };
        let place = world.root().join(escape.at);
        if place.is_dir() && !place.is_symlink() {
            fs::remove_dir_all(&place).unwrap();
        } else {
            let _ = fs::remove_file(&place);
        }
        fs::create_dir_all(place.parent().unwrap()).unwrap();
        symlink(&target, &place).unwrap();
        let outside_before = tree_of(&outside);

        let mut import = world.import(&[&fresh, &pick]);
        if let Some(choice) = escape.choice {
            import = import.choice(&pick, choice);
        }
        if escape.what == "subfolder" {
            import = import.sub("Unit");
        }
        let error = import.run().expect_err(escape.what);

        assert_invalid(&error, "Invalid path");
        assert_eq!(tree_of(&outside), outside_before, "{}", escape.what);
        assert!(
            !world.course().join("fresh.pdf").exists(),
            "{}",
            escape.what
        );
        assert!(!outside.join("fresh.pdf").exists(), "{}", escape.what);
    }
}

/// The stored file an update writes over is a link that leaves the library: the update takes the
/// name (a new file is renamed over the link, as for any entry) and never writes to what the link
/// leads to.
#[test]
fn an_update_never_writes_through_a_link_at_the_stored_name() {
    let world = World::digested("update-over-link");
    let outside = world.lib.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let victim = outside.join("victim");
    fs::write(&victim, "").unwrap();
    let stored = world.course().join("lecture.pdf");
    fs::remove_file(&stored).unwrap();
    symlink(&victim, &stored).unwrap();
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");

    let imported = world.choose(&pick, Update).unwrap();

    assert_eq!(imported, vec!["lecture.pdf"]);
    assert_eq!(fs::read(&victim).unwrap(), b"");
    assert!(!fs::symlink_metadata(&stored).unwrap().is_symlink());
    assert_eq!(fs::read(&stored).unwrap(), b"%PDF-v2");
    assert_eq!(tree_of(&outside).len(), 1);
}

/// The same library, spelled in each way that names it (a trailing slash, a doubled one, a dot
/// part, a link to it): an import into it does what it does for the plain spelling.
#[test]
fn equivalent_spellings_of_the_library_import_the_same_way() {
    let world = World::digested("spellings");
    let pick = world.inbox_file("lecture.pdf", b"%PDF-v2");
    let alias = world.lib.scratch.dir.path().join("alias");
    symlink(world.root(), &alias).unwrap();
    let spellings: Vec<PathBuf> = vec![
        world.root().to_path_buf(),
        spelled(world.root(), "/"),
        spelled(world.root(), DOUBLE_SLASH),
        spelled(world.root(), SLASH_DOT),
        alias,
    ];
    for (i, root) in spellings.iter().enumerate() {
        // Put the stored file back before each, then update it through this spelling.
        fs::write(world.course().join("lecture.pdf"), b"%PDF-v1").unwrap();
        let (hooks, busy) = (ReadHooks::none(), || false);
        let setup = arbor_core::import::ImportEnv {
            git: &world.lib.git,
            names: &world.lib.git,
            class_busy: &busy,
            repo_lock_wait: Duration::from_secs(2),
            flags_lock_wait: Duration::from_millis(200),
            hooks: &hooks,
        };
        let paths = vec![pick.clone()];
        let choices = [(pick.clone(), Update)].into_iter().collect();
        let imported = arbor_core::import::import_sources(
            &arbor_core::import::ImportRequest {
                root,
                course: "Biology",
                paths: &paths,
                subfolder: None,
                choices: &choices,
            },
            &setup,
        )
        .unwrap_or_else(|e| panic!("{}: {e:?}", root.display()));
        assert_eq!(imported, vec!["lecture.pdf"], "spelling {i}");
        assert_eq!(
            fs::read(world.course().join("lecture.pdf")).unwrap(),
            b"%PDF-v2",
            "spelling {i}"
        );
        assert_eq!(tree(&world.course()).len(), 3, "spelling {i}");
    }
    let _ = only(|f| f.rebuild = true);
}

/// Every library of these tests is made by `library_in`, in the test's own scratch folder.
#[test]
fn the_library_of_a_world_lies_in_its_scratch_folder() {
    let world = World::with_class("scratch");
    assert_library_is_scratch(&world.lib.scratch, world.root());
}
