//! The waits of `quit_now` all at their limits at once: the queue's lock, the queue's file, the
//! save of the chat answers and the fleet's lock. Each is bounded, and the bounds add up: the
//! quit must still be back within two seconds, and not before the waits could have been met, or the
//! test would hold nothing.
//!
//! This is a program of its own because the lock of the chat writes is the process's: holding it
//! would stop the chat writes of every other test that runs beside it.

mod common;
mod core_support;

use std::fs;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use arbor_core::api::chat::*;
use arbor_core::backend::{CLOSE_WAIT, SAVE_WAIT};
use arbor_core::chat_threads::hold_chat_writes;
use arbor_core::pending_writes::Lane;
use common::standin::{Fifo, KillFleetOnDrop};
use common::{assert_library_is_scratch, Scratch};
use core_support::{make_repository, Setup, WAIT};
use serde_json::json;

/// A chat answer that says "Hello " and then waits for ever, as far as the test is concerned.
const WORKER: &str = r#"
echo "$*" >> "$here/calls"
case "$1" in
  check-auth) echo '{"authenticated":true,"reason":""}' ;;
  chat)
    cat > "$here/request"
    echo '{"type":"chat_delta","delta":"Hello "}'
    printf x > 'PIPES/chat-delta'
    read -r _ < 'PIPES/chat-go' ;;
  *) echo '{}' ;;
esac
"#;

/// How long the change that holds the queue's lock keeps it. Held to the end of its wait the save
/// would give up before it came to the file: it is let go in the middle of it, so that the file's
/// wait follows it, as the longest path has it.
const QUEUE_LOCK_HELD: Duration = Duration::from_millis(200);

#[test]
fn quit_now_with_every_bounded_wait_at_its_limit_returns_within_two_seconds_and_not_before_they_are_met(
) {
    let setup = Setup::new();
    let pipes = setup.scratch.dir.path().join("pipes");
    let chat_delta = Fifo::new(&pipes, "chat-delta");
    let _chat_go = Fifo::new(&pipes, "chat-go");
    let (mut setup, root) = setup.with_library("lib", true);
    assert_library_is_scratch(&setup.scratch, &root);
    make_repository(&root, Some("me@x.org"));
    fs::create_dir_all(root.join("Bio/digests")).unwrap();
    fs::write(root.join("Bio/digests/a.md"), "# A\n").unwrap();
    {
        let settings = setup.settings.as_mut().unwrap();
        settings.provider_id = "claude".into();
        settings.model_id = Some("m1".into());
    }
    setup.worker = WORKER.replace("PIPES", &pipes.to_string_lossy());
    setup.quit_grace = Some(Duration::from_secs(3600));
    setup.auth_refresh = Some(Duration::from_secs(3600));
    let run = setup.start();
    let core = run.core.clone();
    let _ends_children = KillFleetOnDrop(core.fleet().clone());

    // A chat answer that is going.
    let root_text = root.to_string_lossy().into_owned();
    let created = create_chat_thread(
        &core,
        CreateChatThreadArgs {
            root: root_text.clone(),
            course: "Bio".into(),
            mode: "ask".into(),
        },
    )
    .unwrap();
    append_chat_thread_lines(
        &core,
        AppendChatThreadLinesArgs {
            root: root_text.clone(),
            course: "Bio".into(),
            thread: created.id.clone(),
            lines: vec![
                json!({"ts": "2026-12-01T10:00:00.000Z", "role": "user", "mode": "ask", "content": "What is it?"}),
            ],
        },
    )
    .unwrap();
    start_chat(
        &core,
        StartChatArgs {
            root: root_text,
            course: "Bio".into(),
            thread: created.id,
            question: "What is it?".into(),
            mode: "ask".into(),
            provider: None,
            model: "m".into(),
            history: Vec::new(),
            digests: None,
            focus: None,
        },
    )
    .unwrap();
    chat_delta.wait(WAIT);

    // The queue's file: its lock is held by a thread of its own.
    let store = core.pending_writes().clone();
    let scratch: &Scratch = &run.scratch;
    assert!(
        store.path().starts_with(scratch.dirs().config()),
        "the queue's file is outside the scratch folder"
    );
    let (file_in, file_inside) = channel::<()>();
    let (file_go, file_released) = channel::<()>();
    let file_holder = {
        let store = store.clone();
        std::thread::spawn(move || {
            store.holding_the_file_lock(|| {
                file_in.send(()).unwrap();
                let _ = file_released.recv_timeout(WAIT);
            })
        })
    };
    file_inside.recv_timeout(WAIT).unwrap();
    // The fleet's lock.
    let fleet = core.fleet().clone();
    let (fleet_in, fleet_inside) = channel::<()>();
    let (fleet_go, fleet_released) = channel::<()>();
    let fleet_holder = std::thread::spawn(move || {
        fleet.holding_the_lock(|| {
            fleet_in.send(()).unwrap();
            let _ = fleet_released.recv_timeout(WAIT);
        })
    });
    fleet_inside.recv_timeout(WAIT).unwrap();
    // The chat writes.
    let chat_writes = hold_chat_writes();
    // The queue's lock, from a change that is not saved yet when it ends: its own write waits for
    // the file's lock, so the quit's save has something to write.
    let held_from = Instant::now();
    let (change_in, change_inside) = channel::<()>();
    let changing = std::thread::spawn(move || {
        store.change(|queue| {
            change_in.send(()).unwrap();
            std::thread::sleep(QUEUE_LOCK_HELD);
            queue.lanes.push(Lane {
                root: "r".into(),
                course: "c".into(),
                writes: Vec::new(),
            });
        })
    });
    change_inside.recv_timeout(WAIT).unwrap();

    let called = Instant::now();
    core.quit_now();
    let took = called.elapsed();
    let since_held = held_from.elapsed();

    // Everything is let go before the checks, so that a failure leaves nothing waiting.
    drop(chat_writes);
    fleet_go.send(()).unwrap();
    fleet_holder.join().unwrap();
    file_go.send(()).unwrap();
    file_holder.join().unwrap();
    changing.join().unwrap();
    core.quit_now();

    assert!(took < Duration::from_secs(2), "quit_now took {took:?}");
    // The queue's lock was held for QUEUE_LOCK_HELD, and the file's, the chat answers' and the
    // fleet's waits each ran to their end.
    let met = QUEUE_LOCK_HELD + SAVE_WAIT + SAVE_WAIT + CLOSE_WAIT;
    assert!(
        since_held >= met,
        "quit_now was back after {since_held:?}, before the waits could have been met ({met:?})"
    );
}
