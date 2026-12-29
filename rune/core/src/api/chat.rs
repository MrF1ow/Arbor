//! The chat group: a class's chat threads (or the whole library's, in the class `.library`), as
//! the files v0.6.3 wrote. See [`crate::chat_threads`] for the files and how each reads.
//!
//! Each function checks its arguments before it looks at the library: a class that is not one
//! plain name (or `.library`), a thread id that is not `t-<time>-<hex>`, a mode that is not `ask`
//! or `explain` and a title of the wrong length are `Invalid`, so a refused call has touched no
//! file. A library that is not there is then `NotFound`. A viewer of a shared library is never
//! refused: the threads are the viewer's own files.
//!
//! Every function starts at most one `git config` (the library's user names the folder the threads
//! are in), so each is on a thread of its own, and only the two reads answer while Arbor quits.
//! The writes of one process take one lock (see [`crate::chat_threads`]), so two calls on one
//! thread, or on two threads of one class, lose nothing.
//!
//! [`start_chat`] asks the question of a thread the caller has made and added the question's line
//! to. It answers once the worker is about to start; Core then runs the answer and saves it in the
//! thread's file itself, with or without a window (see [`crate::backend`]'s `chat` module), and the
//! rest is events: `ChatRetrieved`, `ChatDelta`, and one of `ChatDone` and `ChatFailed`.

use serde_json::Value;

use crate::api::paths;
use crate::api::{
    call, provider_for, worker_files, APPEND_CHAT_THREAD_LINES, CREATE_CHAT_THREAD,
    DELETE_ALL_CHAT_THREADS, DELETE_CHAT_THREAD, LIST_CHAT_THREADS, READ_CHAT_THREAD,
    RENAME_CHAT_THREAD, SET_CHAT_THREAD_MODE, START_CHAT,
};
pub use crate::chat_request::ChatFocus;
use crate::chat_request::{chat_request_text, chat_worker_stdin_payload, validate_chat_focus_text};
pub use crate::chat_threads::ThreadMeta;
use crate::chat_threads::{validate_thread_id, ChatThreads};
use crate::error::ApiError;
use crate::names::{
    validate_chat_course, validate_chat_line_role, validate_chat_mode, validate_digest_path,
    validate_library_chat_scope, LIBRARY_CHAT_SCOPE,
};
use crate::Core;

/// The class as every chat function checks it: `.library` or one plain class name that is not
/// reserved. A NUL byte can be in no file name, so it is a refused name too.
fn chat_course(course: &str) -> Result<(), ApiError> {
    if course.contains('\0') {
        return Err(ApiError::invalid("Invalid course name"));
    }
    validate_chat_course(course)
}

/// The threads of the class at `root`, made for one call.
fn with_threads<T>(
    core: &Core,
    root: &str,
    course: &str,
    body: impl FnOnce(&ChatThreads, &std::path::Path) -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    chat_course(course)?;
    let root = paths::existing_library(root)?;
    let names = core.user_names();
    let threads = ChatThreads {
        names: &names,
        clock: core.clock(),
    };
    body(&threads, &root)
}

/// What a delete first does about an answer that Core is writing into the thread: the answer is
/// ended and waited for, so nothing is written to a thread that is gone. `thread` is `None` for a
/// whole class.
fn end_answers(core: &Core, root: &std::path::Path, course: &str, thread: Option<&str>) {
    core.end_chat_answers(root, course, thread);
}

#[derive(Debug, Clone, PartialEq)]
pub struct StartChatArgs {
    pub root: String,
    /// The class, or `.library` for the whole library.
    pub course: String,
    /// The thread the answer is saved in; the caller has made it and added the question's line.
    pub thread: String,
    pub question: String,
    /// `ask` or `explain`.
    pub mode: String,
    /// The provider to run with; `None` (or blank) follows [`crate::provider_choice`].
    pub provider: Option<String>,
    pub model: String,
    /// What was said before, each `{role, content}`.
    pub history: Vec<Value>,
    /// The lectures the question is about, each `<class>/digests/<file>.md` of the class.
    pub digests: Option<Vec<String>>,
    /// A passage of one lecture the question is about.
    pub focus: Option<ChatFocus>,
}

/// Asks a question of a thread that is there, and has Core run the answer and save it. Returns
/// once the worker is about to start.
///
/// The checks are v0.6.3's, in its order: the class, the mode, a whole-library question that
/// carries lectures or a passage, the lectures, the passage, the model. Then the thread (it must
/// be listed in the class's index), the library's files the worker reads (a link out of the
/// library is "Invalid path"), the provider, and the forced sign-in check of that provider. The
/// place of the thread's answer is taken before that check, so a second send is refused at once.
///
/// Errors: `Invalid` for a refused argument, "Model is required" and a link that leaves the
/// library; `NotFound` for a library or thread that is not there; `Busy` "This chat is still
/// answering." and "Arbor is quitting."; `Auth` with v0.6.3's text for a provider that is signed
/// out or whose check failed; `Cancelled` when a delete ended the answer before its worker started.
pub fn start_chat(core: &Core, args: StartChatArgs) -> Result<(), ApiError> {
    call(core, &START_CHAT, args, |core, args| {
        chat_course(&args.course)?;
        validate_chat_mode(&args.mode)?;
        validate_library_chat_scope(&args.course, args.digests.as_deref(), args.focus.is_some())?;
        let in_class = |digest: &str| {
            if digest.starts_with(&format!("{}/", args.course)) {
                Ok(())
            } else {
                Err(ApiError::invalid(format!(
                    "digest is not in course {}: {digest}",
                    args.course
                )))
            }
        };
        for form in args.digests.iter().flatten() {
            validate_digest_path(form)?;
            in_class(form)?;
        }
        if let Some(focus) = &args.focus {
            validate_digest_path(&focus.digest)?;
            in_class(&focus.digest)?;
            validate_chat_focus_text(&focus.text)?;
        }
        if args.model.trim().is_empty() {
            return Err(ApiError::invalid("Model is required"));
        }
        validate_thread_id(&args.thread)?;
        let root = paths::existing_library(&args.root)?;
        let names = core.user_names();
        let threads = ChatThreads {
            names: &names,
            clock: core.clock(),
        };
        threads.find(&root, &args.course, &args.thread)?;
        let provider = provider_for(core, &root, args.provider.as_deref())?;
        let place = core.take_chat_place(&root, &args.course, &args.thread, &args.mode)?;
        let scope = (args.course != LIBRARY_CHAT_SCOPE).then_some(args.course.as_str());
        worker_files::chat(&root, scope)?;
        core.require_sign_in(&provider)?;
        let payload = chat_worker_stdin_payload(
            &args.root,
            &args.course,
            &args.question,
            &args.mode,
            &provider,
            args.model.trim(),
            &args.history,
            args.digests.as_deref(),
            args.focus.as_ref(),
        );
        place.start(&provider, chat_request_text(&payload)?)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListChatThreadsArgs {
    pub root: String,
    pub course: String,
}

/// The class's threads, newest change first. The first look at a class sets its older single chat
/// file aside as threads.
pub fn list_chat_threads(
    core: &Core,
    args: ListChatThreadsArgs,
) -> Result<Vec<ThreadMeta>, ApiError> {
    call(core, &LIST_CHAT_THREADS, args, |core, args| {
        with_threads(core, &args.root, &args.course, |threads, root| {
            threads.list(root, &args.course)
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateChatThreadArgs {
    pub root: String,
    pub course: String,
    /// `ask` or `explain`.
    pub mode: String,
}

/// A new thread titled "New chat".
///
/// Errors: `Invalid` for a mode that is neither `ask` nor `explain`.
pub fn create_chat_thread(core: &Core, args: CreateChatThreadArgs) -> Result<ThreadMeta, ApiError> {
    call(core, &CREATE_CHAT_THREAD, args, |core, args| {
        validate_chat_mode(&args.mode)?;
        with_threads(core, &args.root, &args.course, |threads, root| {
            threads.create(root, &args.course, &args.mode)
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadChatThreadArgs {
    pub root: String,
    pub course: String,
    pub thread: String,
}

/// The lines of the thread that parse, in the order they were written, with every field each
/// carries. A thread whose file is not there has none.
pub fn read_chat_thread(core: &Core, args: ReadChatThreadArgs) -> Result<Vec<Value>, ApiError> {
    call(core, &READ_CHAT_THREAD, args, |core, args| {
        validate_thread_id(&args.thread)?;
        with_threads(core, &args.root, &args.course, |threads, root| {
            threads.read(root, &args.course, &args.thread)
        })
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppendChatThreadLinesArgs {
    pub root: String,
    pub course: String,
    pub thread: String,
    /// Each an object whose `role` is `user` or `assistant`; any other field is kept as it is.
    pub lines: Vec<Value>,
}

/// Adds `lines` to the thread, in one write, and bumps its change time; the first user line names
/// a thread that is still "New chat". No lines is allowed and bumps the time only.
///
/// Errors: `Invalid` for a line that has no `role` ("Chat line must have a role", a line that is
/// not an object included) or a role that is neither `user` nor `assistant` ("Invalid chat line
/// role: <role>"), with nothing written; `NotFound` "Thread not found" for a thread the class's
/// index does not list.
pub fn append_chat_thread_lines(
    core: &Core,
    args: AppendChatThreadLinesArgs,
) -> Result<ThreadMeta, ApiError> {
    call(core, &APPEND_CHAT_THREAD_LINES, args, |core, args| {
        validate_thread_id(&args.thread)?;
        for line in &args.lines {
            validate_chat_line_role(line)?;
        }
        with_threads(core, &args.root, &args.course, |threads, root| {
            threads.append(root, &args.course, &args.thread, &args.lines)
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameChatThreadArgs {
    pub root: String,
    pub course: String,
    pub thread: String,
    pub title: String,
}

/// Gives the thread a title of 1 to 120 characters, as typed (spaces around it are dropped).
///
/// Errors: `Invalid` "Title must be 1–120 characters".
pub fn rename_chat_thread(core: &Core, args: RenameChatThreadArgs) -> Result<ThreadMeta, ApiError> {
    call(core, &RENAME_CHAT_THREAD, args, |core, args| {
        validate_thread_id(&args.thread)?;
        let characters = args.title.trim().chars().count();
        if !(1..=120).contains(&characters) {
            return Err(ApiError::invalid("Title must be 1–120 characters"));
        }
        with_threads(core, &args.root, &args.course, |threads, root| {
            threads.rename(root, &args.course, &args.thread, &args.title)
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetChatThreadModeArgs {
    pub root: String,
    pub course: String,
    pub thread: String,
    /// `ask` or `explain`.
    pub mode: String,
}

/// Sets the thread's mode.
///
/// Errors: `Invalid` for a mode that is neither `ask` nor `explain`.
pub fn set_chat_thread_mode(
    core: &Core,
    args: SetChatThreadModeArgs,
) -> Result<ThreadMeta, ApiError> {
    call(core, &SET_CHAT_THREAD_MODE, args, |core, args| {
        validate_thread_id(&args.thread)?;
        validate_chat_mode(&args.mode)?;
        with_threads(core, &args.root, &args.course, |threads, root| {
            threads.set_mode(root, &args.course, &args.thread, &args.mode)
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteChatThreadArgs {
    pub root: String,
    pub course: String,
    pub thread: String,
}

/// Removes the thread: its index entry first, then its file. An answer being written into it is
/// ended first.
///
/// Errors: `NotFound` "Thread not found".
pub fn delete_chat_thread(core: &Core, args: DeleteChatThreadArgs) -> Result<(), ApiError> {
    call(core, &DELETE_CHAT_THREAD, args, |core, args| {
        validate_thread_id(&args.thread)?;
        with_threads(core, &args.root, &args.course, |threads, root| {
            end_answers(core, root, &args.course, Some(&args.thread));
            threads.delete(root, &args.course, &args.thread)
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteAllChatThreadsArgs {
    pub root: String,
    pub course: String,
}

/// Removes every thread of the class, its folder with them. Answers being written into any of them
/// are ended first. A class with no threads is no error.
pub fn delete_all_chat_threads(
    core: &Core,
    args: DeleteAllChatThreadsArgs,
) -> Result<(), ApiError> {
    call(core, &DELETE_ALL_CHAT_THREADS, args, |core, args| {
        with_threads(core, &args.root, &args.course, |threads, root| {
            end_answers(core, root, &args.course, None);
            threads.delete_all(root, &args.course)
        })
    })
}
