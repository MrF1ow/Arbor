//! The lookups that answer while Arbor quits, asked of a library nothing has been asked of before
//! the quit: no user folder name kept, so the first of them has to ask `git`.
//!
//! While the grace lasts every child can still start, so every one of them answers. When the grace
//! is over no child starts, so a lookup that needs one is refused as `Busy`: the lookups that need
//! the worker always, and those that need the user's folder name when the library's was not read
//! before. The second test holds that list down, so a lookup that starts to need a child (or stops
//! needing one) is seen.

mod api_support;
mod common;
mod core_support;

use std::collections::BTreeSet;
use std::time::Duration;

use api_support::{every_function, put, text};
use arbor_core::api::search::{reindex_knowledge, ReindexKnowledgeArgs, Reindexed};
use arbor_core::api::{self};
use arbor_core::{ApiError, ErrorKind};
use common::assert_library_is_scratch;
use common::standin::Fifo;
use core_support::{make_repository, until, Running, Setup, WAIT};

/// A worker that answers each lookup and holds a reindex until it is let go, which keeps the quit
/// in its grace.
const WORKER: &str = r#"echo "$*" >> "$here/calls"
case "$1" in
  reindex) printf x > 'PIPES/started'; read -r _ < 'PIPES/go'; echo '{"indexed_courses":{},"documents":0}' ;;
  library-show) echo '{"present":false}' ;;
  check-auth) echo '{"authenticated":true,"reason":"","docs_url":""}' ;;
  usage) cat > /dev/null; echo '{"checked_at":"t","windows":[]}' ;;
  list-providers) echo '[]' ;;
  study-progress) echo '{"due_ids":[],"count":0,"deck_count":0}' ;;
  study-today) echo '{"courses":[],"weak_topics":[],"quiz_accuracy":{"this_week":{"correct":0,"total":0},"last_week":{"correct":0,"total":0}},"next_exam":null}' ;;
  study-plan) echo '{"done":0,"total":0,"tasks":[]}' ;;
  sync) echo '{"remote":null,"shared":false,"sync_remote":null,"remote_note":null,"last_synced_at":null}' ;;
  course-meta) echo '{}' ;;
esac"#;

/// A Core with an active library `warm` (named at the start, so its user's folder name is kept) and
/// a listed one, `cold`, that nothing has asked about; a reindex of `warm` is held, so the quit is
/// in its grace once it has begun. The sign-in and the usage have been asked for.
struct Quitting {
    run: Running,
    warm: String,
    cold: String,
    go: Fifo,
    reindex: Option<std::thread::JoinHandle<Result<Reindexed, ApiError>>>,
}

fn quitting() -> Quitting {
    let (setup, warm) = Setup::new().with_library("warm", true);
    let (setup, cold) = setup.with_library("cold", false);
    for root in [&warm, &cold] {
        assert_library_is_scratch(&setup.scratch, root);
        make_repository(root, Some("me@x.org"));
        put(root, "Bio/digests/2026-01-01.md", "# A lecture");
        put(root, "Bio/study/flashcards.json", "{}");
        put(
            root,
            ".arbor/sync-conflict.json",
            r#"{"strategy":"merge","upstream":"arbor/main","branch":"main","files":[]}"#,
        );
    }
    let pipes = setup.scratch.dir.path().join("pipes");
    let (started, go) = (Fifo::new(&pipes, "started"), Fifo::new(&pipes, "go"));
    let run = Setup {
        quit_grace: Some(Duration::from_secs(3600)),
        ..setup.with_worker(&WORKER.replace("PIPES", &text(&pipes)))
    }
    .start();
    let (warm, cold) = (text(&warm), text(&cold));
    // What `check_auth` and `read_provider_usage` answer from is kept before the quit.
    for call in every_function() {
        if ["check_auth", "read_provider_usage"].contains(&call.name) {
            (call.call)(&run.core, &warm).unwrap();
        }
    }
    let reindex = {
        let (core, root) = (run.core.clone(), warm.clone());
        std::thread::spawn(move || reindex_knowledge(&core, ReindexKnowledgeArgs { root }))
    };
    started.wait(WAIT);
    run.core.begin_quit();
    Quitting {
        run,
        warm,
        cold,
        go,
        reindex: Some(reindex),
    }
}

impl Quitting {
    /// The lookups that answer while Arbor quits, called on `root`: the names of those refused,
    /// every one of them as `Busy`.
    fn refused(&self, root: &str) -> BTreeSet<&'static str> {
        every_function()
            .into_iter()
            .filter(|call| api::function(call.name).unwrap().answers_while_quitting)
            .filter_map(|call| {
                (call.call)(&self.run.core, root).err().map(|error| {
                    assert_eq!(error.kind, ErrorKind::Busy, "{}: {error:?}", call.name);
                    call.name
                })
            })
            .collect()
    }

    /// Lets the held reindex go and waits until the quit has ended the children.
    fn end_the_grace(&mut self) {
        self.go.signal(WAIT);
        self.reindex.take().unwrap().join().unwrap().unwrap();
        assert!(
            until(WAIT, || self.run.core.fleet().is_closed()),
            "the quit never ended the children"
        );
    }
}

#[test]
fn during_the_grace_every_lookup_that_answers_while_quitting_answers_on_a_library_nothing_was_asked_of(
) {
    let mut quit = quitting();
    for root in [&quit.warm, &quit.cold] {
        assert_eq!(quit.refused(root), BTreeSet::new(), "on {root}");
    }
    quit.end_the_grace();
}

#[test]
fn after_the_grace_a_lookup_answers_unless_it_needs_the_worker_or_a_user_folder_name_nobody_read() {
    let mut quit = quitting();
    quit.end_the_grace();
    // What needs a worker is refused on any library: no child starts once the quit has ended them.
    let needs_the_worker = [
        "library_show",
        "list_providers",
        "study_plan_status",
        "study_progress",
        "study_today",
        "sync_show",
    ];
    assert_eq!(
        quit.refused(&quit.warm),
        BTreeSet::from(needs_the_worker),
        "on the library whose user folder name was read at the start"
    );
    // On a library that nobody has asked about, what also needs the user's folder name is refused:
    // `git` is the child that would have said who the user is.
    let needs_the_user_folder_name = [
        "list_chat_threads",
        "read_chat_thread",
        "read_flashcard_progress",
        "read_quiz_progress",
        "read_reading_state",
        "usage_summary",
    ];
    assert_eq!(
        quit.refused(&quit.cold),
        BTreeSet::from(needs_the_worker)
            .into_iter()
            .chain(needs_the_user_folder_name)
            .collect::<BTreeSet<_>>(),
        "on a library nothing was asked of"
    );
    // The two that answer from what is kept still do, and so does a stop.
    for name in ["check_auth", "read_provider_usage", "cancel_all_jobs"] {
        let every = every_function();
        let call = every.iter().find(|call| call.name == name).unwrap();
        (call.call)(&quit.run.core, &quit.cold).unwrap_or_else(|error| panic!("{name}: {error:?}"));
    }
}
