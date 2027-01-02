//! What the tests of the api share: a library of a scratch folder with classes, digests and study
//! files, a folder outside it that a link can lead to, and the table of functions the table tests
//! run over (one line for each function, so a later group adds its own).
//!
//! Nothing here names a folder that is not under the scratch folder: a library comes from
//! `library_in`, and what lies outside it is a sibling in the same scratch folder.
#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use arbor_core::api::chat::*;
use arbor_core::api::courses::*;
use arbor_core::api::dictation::*;
use arbor_core::api::digests::*;
use arbor_core::api::export::*;
use arbor_core::api::jobs::*;
use arbor_core::api::library::*;
use arbor_core::api::providers::*;
use arbor_core::api::search::*;
use arbor_core::api::study::*;
use arbor_core::api::sync::*;
use arbor_core::progress_files::ProgressFile;
use arbor_core::{ApiError, Core};

use crate::common::library_in;
use crate::core_support::Running;

/// The text of `root` as an api argument.
pub fn text(path: &Path) -> String {
    path.to_str().expect("a scratch path is UTF-8").to_string()
}

/// A thread id that is well formed, of no thread.
pub const THREAD: &str = "t-20261222T101112Z-abcdef";

/// Writes `text` to `root/relative`, making the folders on the way.
pub fn put(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A library with two classes, one digest in each, a study file and a manifest.
pub fn library(run: &Running, name: &str) -> PathBuf {
    let root = library_in(&run.scratch, name);
    put(
        &root,
        "Bio/digests/2026-01-02T0930.md",
        "# Cells\n\nBody.\n",
    );
    put(&root, "Bio/digests/2026-01-01.md", "No heading here\n");
    put(&root, "Chem/digests/a.md", "# Bonds\n");
    put(
        &root,
        "Bio/study/flashcards.json",
        r#"{"schema_version":1,"course":"Bio","cards":[{"id":"fc_1","front":"Q","back":"A","tags":["x"]}],"note":"kept"}"#,
    );
    root
}

/// A folder next to the libraries, with one file: what a link that leaves a library leads to.
pub fn outside(run: &Running) -> PathBuf {
    let outside = run.scratch.dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.md"), "# Secret\n").unwrap();
    fs::write(outside.join("secret.json"), r#"{"cards":[]}"#).unwrap();
    outside
}

/// Makes `at` (under `root`) a link to `target`, making its folder.
pub fn link(root: &Path, at: &str, target: &Path) {
    let path = root.join(at);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = fs::remove_dir_all(&path);
    let _ = fs::remove_file(&path);
    symlink(target, path).unwrap();
}

/// One api function that takes a class, for the tables: what it is called with, and whether it
/// works on a path below the library.
pub struct WithCourse {
    pub name: &'static str,
    /// A value of this argument that is valid.
    pub valid: &'static str,
    pub call: fn(&Core, &str, &str) -> Result<(), ApiError>,
}

fn done<T>(result: Result<T, ApiError>) -> Result<(), ApiError> {
    result.map(drop)
}

/// Every function that takes a class name, with the root and the name given.
pub fn with_course() -> Vec<WithCourse> {
    vec![
        WithCourse {
            name: "create_course",
            valid: "Bio2",
            call: |core, root, name| {
                done(create_course(
                    core,
                    CreateCourseArgs {
                        root: root.into(),
                        name: name.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "list_digests",
            valid: "Bio",
            call: |core, root, course| {
                done(list_digests(
                    core,
                    ListDigestsArgs {
                        root: root.into(),
                        course: course.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "read_study_json",
            valid: "Bio",
            call: |core, root, course| {
                done(read_study_json(
                    core,
                    ReadStudyJsonArgs {
                        root: root.into(),
                        course: course.into(),
                        file: "flashcards.json".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "study_artifact_stale",
            valid: "Bio",
            call: |core, root, course| {
                done(study_artifact_stale(
                    core,
                    StudyArtifactStaleArgs {
                        root: root.into(),
                        course: course.into(),
                        skill: "flashcards".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "read_flashcard_progress",
            valid: "Bio",
            call: |core, root, course| {
                done(read_flashcard_progress(
                    core,
                    ReadFlashcardProgressArgs {
                        root: root.into(),
                        course: course.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "write_flashcard_progress",
            valid: "Bio",
            call: |core, root, course| {
                done(write_flashcard_progress(
                    core,
                    WriteFlashcardProgressArgs {
                        root: root.into(),
                        course: course.into(),
                        data: ProgressFile::default(),
                    },
                ))
            },
        },
        WithCourse {
            name: "read_quiz_progress",
            valid: "Bio",
            call: |core, root, course| {
                done(read_quiz_progress(
                    core,
                    ReadQuizProgressArgs {
                        root: root.into(),
                        course: course.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "write_quiz_progress",
            valid: "Bio",
            call: |core, root, course| {
                done(write_quiz_progress(
                    core,
                    WriteQuizProgressArgs {
                        root: root.into(),
                        course: course.into(),
                        data: ProgressFile::default(),
                    },
                ))
            },
        },
        WithCourse {
            name: "append_card",
            valid: "Bio",
            call: |core, root, course| {
                done(append_card(
                    core,
                    AppendCardArgs {
                        root: root.into(),
                        course: course.into(),
                        front: "Q".into(),
                        back: "A".into(),
                        digest: "digests/2026-01-01.md".into(),
                        heading: None,
                        page: None,
                    },
                ))
            },
        },
        WithCourse {
            name: "study_plan_toggle",
            valid: "Bio",
            call: |core, root, course| {
                done(study_plan_toggle(
                    core,
                    StudyPlanToggleArgs {
                        root: root.into(),
                        course: course.into(),
                        task: "0123456789".into(),
                        done: true,
                    },
                ))
            },
        },
        WithCourse {
            name: "study_plan_status",
            valid: "Bio",
            call: |core, root, course| {
                done(study_plan_status(
                    core,
                    StudyPlanStatusArgs {
                        root: root.into(),
                        course: course.into(),
                    },
                ))
            },
        },
        // A read: a grade is queued whatever the disk says, so only a read finds a library missing.
        WithCourse {
            name: "study_progress",
            valid: "Bio",
            call: |core, root, course| {
                done(study_progress(
                    core,
                    StudyProgressArgs {
                        root: root.into(),
                        course: course.into(),
                        action: "due".into(),
                        id: None,
                        result: None,
                        digest: None,
                        heading: None,
                        write_id: None,
                    },
                ))
            },
        },
        WithCourse {
            name: "study_plan",
            valid: "Bio",
            call: |core, root, course| {
                done(study_plan(
                    core,
                    StudyPlanArgs {
                        root: root.into(),
                        course: course.into(),
                        provider: None,
                        model: "m".into(),
                        exam_date: None,
                    },
                ))
            },
        },
        WithCourse {
            name: "start_study_job",
            valid: "Bio",
            call: |core, root, course| {
                done(start_study_job(
                    core,
                    StartStudyJobArgs {
                        root: root.into(),
                        course: course.into(),
                        skill: "flashcards".into(),
                        force: None,
                        model: Some("m".into()),
                        provider: None,
                        digests: None,
                        from_text: None,
                        thorough: None,
                    },
                ))
            },
        },
        WithCourse {
            name: "set_course_meta",
            valid: "Bio",
            call: |core, root, course| {
                done(set_course_meta(
                    core,
                    SetCourseMetaArgs {
                        root: root.into(),
                        course: course.into(),
                        icon: None,
                        color: None,
                        exam_date: None,
                        units: None,
                    },
                ))
            },
        },
        WithCourse {
            name: "write_reading_state",
            valid: "Bio",
            call: |core, root, course| {
                done(write_reading_state(
                    core,
                    WriteReadingStateArgs {
                        root: root.into(),
                        digest: format!("{course}/digests/a.md"),
                        fraction: 0.5,
                    },
                ))
            },
        },
        WithCourse {
            name: "import_sources",
            valid: "Bio",
            call: |core, root, course| {
                done(import_sources(
                    core,
                    ImportSourcesArgs {
                        root: root.into(),
                        course: course.into(),
                        paths: Vec::new(),
                        subfolder: None,
                        choices: None,
                    },
                ))
            },
        },
        WithCourse {
            name: "classify_import",
            valid: "Bio",
            call: |core, root, course| {
                done(classify_import(
                    core,
                    ClassifyImportArgs {
                        root: root.into(),
                        course: course.into(),
                        paths: Vec::new(),
                        subfolder: None,
                    },
                ))
            },
        },
        WithCourse {
            name: "replace_lecture",
            valid: "Bio",
            call: |core, root, course| {
                done(replace_lecture(
                    core,
                    ReplaceLectureArgs {
                        root: root.into(),
                        course: course.into(),
                        digest: "digests/2026-01-01.md".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "split_source",
            valid: "Bio",
            call: |core, root, course| {
                done(split_source(
                    core,
                    SplitSourceArgs {
                        root: root.into(),
                        course: course.into(),
                        path: "Bio/a.pdf".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "keep_progress",
            valid: "Bio",
            call: |core, root, course| {
                done(keep_progress(
                    core,
                    KeepProgressArgs {
                        root: root.into(),
                        course: course.into(),
                        path: "Bio/a.pdf".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "rename_lecture",
            valid: "Bio",
            call: |core, root, course| {
                done(rename_lecture(
                    core,
                    RenameLectureArgs {
                        root: root.into(),
                        course: course.into(),
                        digest: "digests/2026-01-01.md".into(),
                        title: "New".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "start_chat",
            valid: "Bio",
            call: |core, root, course| {
                done(start_chat(
                    core,
                    StartChatArgs {
                        root: root.into(),
                        course: course.into(),
                        thread: THREAD.into(),
                        question: "Q".into(),
                        mode: "ask".into(),
                        provider: None,
                        model: "m".into(),
                        history: Vec::new(),
                        digests: None,
                        focus: None,
                    },
                ))
            },
        },
        WithCourse {
            name: "list_chat_threads",
            valid: "Bio",
            call: |core, root, course| {
                done(list_chat_threads(
                    core,
                    ListChatThreadsArgs {
                        root: root.into(),
                        course: course.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "create_chat_thread",
            valid: "Bio",
            call: |core, root, course| {
                done(create_chat_thread(
                    core,
                    CreateChatThreadArgs {
                        root: root.into(),
                        course: course.into(),
                        mode: "ask".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "read_chat_thread",
            valid: "Bio",
            call: |core, root, course| {
                done(read_chat_thread(
                    core,
                    ReadChatThreadArgs {
                        root: root.into(),
                        course: course.into(),
                        thread: THREAD.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "append_chat_thread_lines",
            valid: "Bio",
            call: |core, root, course| {
                done(append_chat_thread_lines(
                    core,
                    AppendChatThreadLinesArgs {
                        root: root.into(),
                        course: course.into(),
                        thread: THREAD.into(),
                        lines: vec![serde_json::json!({"role": "user", "content": "Q"})],
                    },
                ))
            },
        },
        WithCourse {
            name: "rename_chat_thread",
            valid: "Bio",
            call: |core, root, course| {
                done(rename_chat_thread(
                    core,
                    RenameChatThreadArgs {
                        root: root.into(),
                        course: course.into(),
                        thread: THREAD.into(),
                        title: "Title".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "set_chat_thread_mode",
            valid: "Bio",
            call: |core, root, course| {
                done(set_chat_thread_mode(
                    core,
                    SetChatThreadModeArgs {
                        root: root.into(),
                        course: course.into(),
                        thread: THREAD.into(),
                        mode: "explain".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "delete_chat_thread",
            valid: "Bio",
            call: |core, root, course| {
                done(delete_chat_thread(
                    core,
                    DeleteChatThreadArgs {
                        root: root.into(),
                        course: course.into(),
                        thread: THREAD.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "delete_all_chat_threads",
            valid: "Bio",
            call: |core, root, course| {
                done(delete_all_chat_threads(
                    core,
                    DeleteAllChatThreadsArgs {
                        root: root.into(),
                        course: course.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "anki",
            valid: "Bio",
            call: |core, root, course| {
                done(anki(
                    core,
                    AnkiArgs {
                        root: root.into(),
                        course: course.into(),
                        dir: root.into(),
                    },
                ))
            },
        },
    ]
}

/// Every function that takes another plain name besides the class: the name goes in the place
/// each takes it.
pub fn with_name() -> Vec<WithCourse> {
    vec![
        WithCourse {
            name: "get_job_events (job id)",
            valid: "job-1",
            call: |core, root, name| {
                done(get_job_events(
                    core,
                    GetJobEventsArgs {
                        root: root.into(),
                        job_id: name.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "read_study_json (file)",
            valid: "flashcards.json",
            call: |core, root, name| {
                done(read_study_json(
                    core,
                    ReadStudyJsonArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        file: name.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "study_artifact_stale (skill)",
            valid: "flashcards",
            call: |core, root, name| {
                done(study_artifact_stale(
                    core,
                    StudyArtifactStaleArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        skill: name.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "write_reading_state (digest)",
            valid: "Bio/digests/a.md",
            call: |core, root, name| {
                done(write_reading_state(
                    core,
                    WriteReadingStateArgs {
                        root: root.into(),
                        digest: name.into(),
                        fraction: 0.5,
                    },
                ))
            },
        },
        WithCourse {
            name: "import_sources (subfolder)",
            valid: "Unit 2",
            call: |core, root, name| {
                done(import_sources(
                    core,
                    ImportSourcesArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        paths: Vec::new(),
                        subfolder: Some(name.into()),
                        choices: None,
                    },
                ))
            },
        },
        WithCourse {
            name: "classify_import (subfolder)",
            valid: "Unit 2",
            call: |core, root, name| {
                done(classify_import(
                    core,
                    ClassifyImportArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        paths: Vec::new(),
                        subfolder: Some(name.into()),
                    },
                ))
            },
        },
        WithCourse {
            name: "replace_lecture (digest)",
            valid: "digests/2026-01-01.md",
            call: |core, root, name| {
                done(replace_lecture(
                    core,
                    ReplaceLectureArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        digest: name.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "split_source (path)",
            valid: "Bio/a.pdf",
            call: |core, root, name| {
                done(split_source(
                    core,
                    SplitSourceArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        path: name.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "keep_progress (path)",
            valid: "Bio/a.pdf",
            call: |core, root, name| {
                done(keep_progress(
                    core,
                    KeepProgressArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        path: name.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "rename_lecture (digest)",
            valid: "digests/2026-01-01.md",
            call: |core, root, name| {
                done(rename_lecture(
                    core,
                    RenameLectureArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        digest: name.into(),
                        title: "New".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "read_chat_thread (thread)",
            valid: THREAD,
            call: |core, root, name| {
                done(read_chat_thread(
                    core,
                    ReadChatThreadArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        thread: name.into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "append_chat_thread_lines (thread)",
            valid: THREAD,
            call: |core, root, name| {
                done(append_chat_thread_lines(
                    core,
                    AppendChatThreadLinesArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        thread: name.into(),
                        lines: vec![serde_json::json!({"role": "user", "content": "Q"})],
                    },
                ))
            },
        },
        WithCourse {
            name: "rename_chat_thread (thread)",
            valid: THREAD,
            call: |core, root, name| {
                done(rename_chat_thread(
                    core,
                    RenameChatThreadArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        thread: name.into(),
                        title: "Title".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "set_chat_thread_mode (thread)",
            valid: THREAD,
            call: |core, root, name| {
                done(set_chat_thread_mode(
                    core,
                    SetChatThreadModeArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        thread: name.into(),
                        mode: "ask".into(),
                    },
                ))
            },
        },
        WithCourse {
            name: "delete_chat_thread (thread)",
            valid: THREAD,
            call: |core, root, name| {
                done(delete_chat_thread(
                    core,
                    DeleteChatThreadArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        thread: name.into(),
                    },
                ))
            },
        },
    ]
}

/// Every function that reads or writes below a library, called on `root` with nothing else wrong:
/// for the table of links. The second field says what the function does when a folder or file it
/// reads is a link out of the library and it is not refused: nothing outside may be shown.
pub struct OnLibrary {
    pub name: &'static str,
    pub call: fn(&Core, &str) -> Result<String, ApiError>,
}

fn shown<T: std::fmt::Debug>(result: Result<T, ApiError>) -> Result<String, ApiError> {
    result.map(|value| format!("{value:?}"))
}

pub fn on_library() -> Vec<OnLibrary> {
    vec![
        OnLibrary {
            name: "list_digests",
            call: |core, root| {
                shown(list_digests(
                    core,
                    ListDigestsArgs {
                        root: root.into(),
                        course: "Bio".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "read_markdown",
            call: |core, root| {
                shown(read_markdown(
                    core,
                    ReadMarkdownArgs {
                        root: root.into(),
                        relative_path: "Bio/digests/2026-01-01.md".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "read_study_json",
            call: |core, root| {
                shown(read_study_json(
                    core,
                    ReadStudyJsonArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        file: "flashcards.json".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "study_artifact_stale",
            call: |core, root| {
                shown(study_artifact_stale(
                    core,
                    StudyArtifactStaleArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        skill: "flashcards".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "read_reading_state",
            call: |core, root| {
                shown(read_reading_state(
                    core,
                    ReadReadingStateArgs { root: root.into() },
                ))
            },
        },
        OnLibrary {
            name: "write_reading_state",
            call: |core, root| {
                shown(write_reading_state(
                    core,
                    WriteReadingStateArgs {
                        root: root.into(),
                        digest: "Bio/digests/2026-01-01.md".into(),
                        fraction: 0.5,
                    },
                ))
            },
        },
        OnLibrary {
            name: "get_knowledge_settings",
            call: |core, root| {
                shown(get_knowledge_settings(
                    core,
                    GetKnowledgeSettingsArgs { root: root.into() },
                ))
            },
        },
        OnLibrary {
            name: "save_knowledge_settings",
            call: |core, root| {
                shown(save_knowledge_settings(
                    core,
                    SaveKnowledgeSettingsArgs {
                        root: root.into(),
                        settings: KnowledgeSettings::default(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "init_arbor_db",
            call: |core, root| shown(init_arbor_db(core, InitArborDbArgs { root: root.into() })),
        },
        OnLibrary {
            name: "search_knowledge",
            call: |core, root| {
                shown(search_knowledge(
                    core,
                    SearchKnowledgeArgs {
                        root: root.into(),
                        query: "cells".into(),
                        limit: None,
                    },
                ))
            },
        },
        OnLibrary {
            name: "reindex_knowledge",
            call: |core, root| {
                shown(reindex_knowledge(
                    core,
                    ReindexKnowledgeArgs { root: root.into() },
                ))
            },
        },
        OnLibrary {
            name: "read_flashcard_progress",
            call: |core, root| {
                shown(read_flashcard_progress(
                    core,
                    ReadFlashcardProgressArgs {
                        root: root.into(),
                        course: "Bio".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "write_flashcard_progress",
            call: |core, root| {
                shown(write_flashcard_progress(
                    core,
                    WriteFlashcardProgressArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        data: ProgressFile::default(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "read_quiz_progress",
            call: |core, root| {
                shown(read_quiz_progress(
                    core,
                    ReadQuizProgressArgs {
                        root: root.into(),
                        course: "Bio".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "write_quiz_progress",
            call: |core, root| {
                shown(write_quiz_progress(
                    core,
                    WriteQuizProgressArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        data: ProgressFile::default(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "append_card",
            call: |core, root| {
                shown(append_card(
                    core,
                    AppendCardArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        front: "Q".into(),
                        back: "A".into(),
                        digest: "digests/2026-01-01.md".into(),
                        heading: None,
                        page: None,
                    },
                ))
            },
        },
        OnLibrary {
            name: "study_today",
            call: |core, root| {
                shown(study_today(
                    core,
                    StudyTodayArgs {
                        root: root.into(),
                        now: None,
                    },
                ))
            },
        },
        OnLibrary {
            name: "study_plan_toggle",
            call: |core, root| {
                shown(study_plan_toggle(
                    core,
                    StudyPlanToggleArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        task: "0123456789".into(),
                        done: true,
                    },
                ))
            },
        },
        OnLibrary {
            name: "study_plan_status",
            call: |core, root| {
                shown(study_plan_status(
                    core,
                    StudyPlanStatusArgs {
                        root: root.into(),
                        course: "Bio".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "read_course_meta",
            call: |core, root| {
                shown(read_course_meta(
                    core,
                    ReadCourseMetaArgs { root: root.into() },
                ))
            },
        },
        OnLibrary {
            name: "set_course_meta",
            call: |core, root| {
                shown(set_course_meta(
                    core,
                    SetCourseMetaArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        icon: None,
                        color: None,
                        exam_date: None,
                        units: None,
                    },
                ))
            },
        },
        OnLibrary {
            name: "usage_summary",
            call: |core, root| {
                shown(usage_summary(
                    core,
                    UsageSummaryArgs {
                        root: root.into(),
                        days: None,
                    },
                ))
            },
        },
        OnLibrary {
            name: "import_sources",
            call: |core, root| {
                shown(import_sources(
                    core,
                    ImportSourcesArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        paths: Vec::new(),
                        subfolder: None,
                        choices: None,
                    },
                ))
            },
        },
        OnLibrary {
            name: "classify_import",
            call: |core, root| {
                shown(classify_import(
                    core,
                    ClassifyImportArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        paths: Vec::new(),
                        subfolder: None,
                    },
                ))
            },
        },
        OnLibrary {
            name: "replace_lecture",
            call: |core, root| {
                shown(replace_lecture(
                    core,
                    ReplaceLectureArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        digest: "digests/2026-01-01.md".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "split_source",
            call: |core, root| {
                shown(split_source(
                    core,
                    SplitSourceArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        path: "Bio/a.pdf".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "keep_progress",
            call: |core, root| {
                shown(keep_progress(
                    core,
                    KeepProgressArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        path: "Bio/a.pdf".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "apply_auto_names",
            call: |core, root| {
                shown(apply_auto_names(
                    core,
                    ApplyAutoNamesArgs { root: root.into() },
                ))
            },
        },
        OnLibrary {
            name: "rename_lecture",
            call: |core, root| {
                shown(rename_lecture(
                    core,
                    RenameLectureArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        digest: "digests/2026-01-01.md".into(),
                        title: "New".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "list_chat_threads",
            call: |core, root| {
                shown(list_chat_threads(
                    core,
                    ListChatThreadsArgs {
                        root: root.into(),
                        course: "Bio".into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "read_chat_thread",
            call: |core, root| {
                shown(read_chat_thread(
                    core,
                    ReadChatThreadArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        thread: THREAD.into(),
                    },
                ))
            },
        },
        OnLibrary {
            name: "anki",
            call: |core, root| {
                shown(anki(
                    core,
                    AnkiArgs {
                        root: root.into(),
                        course: "Bio".into(),
                        dir: root.into(),
                    },
                ))
            },
        },
    ]
}

/// One call to each function of the api, with the library `root` and what is valid for the rest.
/// The tables over the whole api (the function table, the quit) walk this list, and the test of
/// the table fails for a function that is not in it, so a later function is added by one line here.
pub struct Every {
    pub name: &'static str,
    /// Whether the call is about the library it is given (the others ignore it).
    pub takes_root: bool,
    pub call: fn(&Core, &str) -> Result<(), ApiError>,
}

const ROOTLESS: [&str; 18] = [
    "start_dictation",
    "stop_dictation",
    "cancel_dictation",
    "open_privacy_settings",
    "join_library",
    "cancel_job",
    "sync_states",
    "cancel_all_jobs",
    "flush_grades",
    "get_settings",
    "save_settings",
    "set_provider_secret",
    "clear_provider_secret",
    "provider_secret_status",
    "check_auth",
    "read_provider_usage",
    "list_models",
    "list_providers",
];

pub fn every_function() -> Vec<Every> {
    use arbor_core::api::settings::*;
    macro_rules! row {
        ($name:literal, |$core:ident, $root:ident| $body:expr) => {
            Every {
                name: $name,
                takes_root: !ROOTLESS.contains(&$name),
                call: |$core, $root| done($body),
            }
        };
    }
    vec![
        row!("open_folder", |c, r| open_folder(
            c,
            OpenFolderArgs { path: r.into() }
        )),
        row!("init_knowledge_repo", |c, r| init_knowledge_repo(
            c,
            InitKnowledgeRepoArgs { path: r.into() }
        )),
        row!("init_arbor_db", |c, r| init_arbor_db(
            c,
            InitArborDbArgs { root: r.into() }
        )),
        row!("start_folder_watch", |c, r| start_folder_watch(
            c,
            StartFolderWatchArgs { root: r.into() }
        )),
        row!("list_courses", |c, r| list_courses(
            c,
            ListCoursesArgs { root: r.into() }
        )),
        row!("create_course", |c, r| create_course(
            c,
            CreateCourseArgs {
                root: r.into(),
                name: "New".into()
            }
        )),
        row!("library_show", |c, r| library_show(
            c,
            LibraryShowArgs { root: r.into() }
        )),
        row!("get_knowledge_settings", |c, r| get_knowledge_settings(
            c,
            GetKnowledgeSettingsArgs { root: r.into() }
        )),
        row!("save_knowledge_settings", |c, r| save_knowledge_settings(
            c,
            SaveKnowledgeSettingsArgs {
                root: r.into(),
                settings: KnowledgeSettings::default()
            }
        )),
        row!("list_digests", |c, r| list_digests(
            c,
            ListDigestsArgs {
                root: r.into(),
                course: "Bio".into()
            }
        )),
        row!("read_markdown", |c, r| read_markdown(
            c,
            ReadMarkdownArgs {
                root: r.into(),
                relative_path: "Bio/digests/2026-01-01.md".into()
            }
        )),
        row!("read_study_json", |c, r| read_study_json(
            c,
            ReadStudyJsonArgs {
                root: r.into(),
                course: "Bio".into(),
                file: "flashcards.json".into()
            }
        )),
        row!("study_artifact_stale", |c, r| study_artifact_stale(
            c,
            StudyArtifactStaleArgs {
                root: r.into(),
                course: "Bio".into(),
                skill: "flashcards".into()
            }
        )),
        row!("read_reading_state", |c, r| read_reading_state(
            c,
            ReadReadingStateArgs { root: r.into() }
        )),
        row!("write_reading_state", |c, r| write_reading_state(
            c,
            WriteReadingStateArgs {
                root: r.into(),
                digest: "Bio/digests/2026-01-01.md".into(),
                fraction: 0.5
            }
        )),
        row!("get_settings", |c, _r| get_settings(c)),
        row!("save_settings", |c, _r| {
            let loaded = get_settings(c)?;
            save_settings(
                c,
                arbor_core::SaveSettingsArgs {
                    loaded: loaded.clone(),
                    edited: loaded,
                },
            )
        }),
        row!("set_provider_secret", |c, _r| set_provider_secret(
            c,
            SetProviderSecretArgs {
                provider_id: "openai_api".into(),
                secret: "sk-test-arbor-not-a-real-key".into()
            }
        )),
        row!("clear_provider_secret", |c, _r| clear_provider_secret(
            c,
            ClearProviderSecretArgs {
                provider_id: "openai_api".into()
            }
        )),
        row!("provider_secret_status", |c, _r| provider_secret_status(
            c,
            ProviderSecretStatusArgs {
                provider_id: "openai_api".into()
            }
        )),
        row!("search_knowledge", |c, r| search_knowledge(
            c,
            SearchKnowledgeArgs {
                root: r.into(),
                query: "cells".into(),
                limit: None
            }
        )),
        row!("reindex_knowledge", |c, r| reindex_knowledge(
            c,
            ReindexKnowledgeArgs { root: r.into() }
        )),
        row!("check_auth", |c, _r| check_auth(
            c,
            CheckAuthArgs {
                provider: Some("claude".into()),
                force: None
            }
        )),
        row!("read_provider_usage", |c, _r| read_provider_usage(
            c,
            ReadProviderUsageArgs {
                provider: "claude".into(),
                force: None
            }
        )),
        row!("list_models", |c, _r| list_models(
            c,
            ListModelsArgs {
                root: None,
                provider: Some("claude".into())
            }
        )),
        row!("list_providers", |c, _r| list_providers(
            c,
            ListProvidersArgs { root: None }
        )),
        row!("read_flashcard_progress", |c, r| read_flashcard_progress(
            c,
            ReadFlashcardProgressArgs {
                root: r.into(),
                course: "Bio".into()
            }
        )),
        row!("write_flashcard_progress", |c, r| write_flashcard_progress(
            c,
            WriteFlashcardProgressArgs {
                root: r.into(),
                course: "Bio".into(),
                data: ProgressFile::default()
            }
        )),
        row!("read_quiz_progress", |c, r| read_quiz_progress(
            c,
            ReadQuizProgressArgs {
                root: r.into(),
                course: "Bio".into()
            }
        )),
        row!("write_quiz_progress", |c, r| write_quiz_progress(
            c,
            WriteQuizProgressArgs {
                root: r.into(),
                course: "Bio".into(),
                data: ProgressFile::default()
            }
        )),
        row!("append_card", |c, r| append_card(
            c,
            AppendCardArgs {
                root: r.into(),
                course: "Bio".into(),
                front: "Q".into(),
                back: "A".into(),
                digest: "digests/2026-01-01.md".into(),
                heading: None,
                page: None
            }
        )),
        row!("study_today", |c, r| study_today(
            c,
            StudyTodayArgs {
                root: r.into(),
                now: None
            }
        )),
        row!("study_plan_toggle", |c, r| study_plan_toggle(
            c,
            StudyPlanToggleArgs {
                root: r.into(),
                course: "Bio".into(),
                task: "0123456789".into(),
                done: true
            }
        )),
        row!("study_plan_status", |c, r| study_plan_status(
            c,
            StudyPlanStatusArgs {
                root: r.into(),
                course: "Bio".into()
            }
        )),
        row!("read_course_meta", |c, r| read_course_meta(
            c,
            ReadCourseMetaArgs { root: r.into() }
        )),
        row!("set_course_meta", |c, r| set_course_meta(
            c,
            SetCourseMetaArgs {
                root: r.into(),
                course: "Bio".into(),
                icon: None,
                color: None,
                exam_date: None,
                units: None
            }
        )),
        row!("usage_summary", |c, r| usage_summary(
            c,
            UsageSummaryArgs {
                root: r.into(),
                days: None
            }
        )),
        row!("import_sources", |c, r| import_sources(
            c,
            ImportSourcesArgs {
                root: r.into(),
                course: "Bio".into(),
                paths: Vec::new(),
                subfolder: None,
                choices: None
            }
        )),
        row!("classify_import", |c, r| classify_import(
            c,
            ClassifyImportArgs {
                root: r.into(),
                course: "Bio".into(),
                paths: Vec::new(),
                subfolder: None
            }
        )),
        row!("replace_lecture", |c, r| replace_lecture(
            c,
            ReplaceLectureArgs {
                root: r.into(),
                course: "Bio".into(),
                digest: "digests/2026-01-01.md".into()
            }
        )),
        row!("split_source", |c, r| split_source(
            c,
            SplitSourceArgs {
                root: r.into(),
                course: "Bio".into(),
                path: "Bio/a.pdf".into()
            }
        )),
        row!("keep_progress", |c, r| keep_progress(
            c,
            KeepProgressArgs {
                root: r.into(),
                course: "Bio".into(),
                path: "Bio/a.pdf".into()
            }
        )),
        row!("apply_auto_names", |c, r| apply_auto_names(
            c,
            ApplyAutoNamesArgs { root: r.into() }
        )),
        row!("plan_update", |c, r| plan_update(
            c,
            PlanUpdateArgs { root: r.into() }
        )),
        row!("start_update", |c, r| start_update(
            c,
            StartUpdateArgs {
                root: r.into(),
                model: "m".into(),
                selections: vec![arbor_core::job_scheduler::Selection {
                    path: "Bio/a.pdf".into(),
                    ranges: None
                }],
                trigger: None,
                provider: None
            }
        )),
        row!("start_study_job", |c, r| start_study_job(
            c,
            StartStudyJobArgs {
                root: r.into(),
                course: "Bio".into(),
                skill: "flashcards".into(),
                force: None,
                model: Some("m".into()),
                provider: None,
                digests: None,
                from_text: None,
                thorough: None
            }
        )),
        row!("list_jobs", |c, r| list_jobs(
            c,
            ListJobsArgs {
                root: r.into(),
                limit: None
            }
        )),
        row!("get_job_events", |c, r| get_job_events(
            c,
            GetJobEventsArgs {
                root: r.into(),
                job_id: "job-1".into()
            }
        )),
        row!("cancel_job", |c, _r| cancel_job(
            c,
            CancelJobArgs {
                job_id: "job-1".into()
            }
        )),
        row!("cancel_all_jobs", |c, _r| cancel_all_jobs(c)),
        row!("study_progress", |c, r| study_progress(
            c,
            StudyProgressArgs {
                root: r.into(),
                course: "Bio".into(),
                action: "due".into(),
                id: None,
                result: None,
                digest: None,
                heading: None,
                write_id: None
            }
        )),
        row!("flush_grades", |c, _r| {
            Ok::<_, ApiError>(flush_grades(c, std::time::Duration::ZERO))
        }),
        row!("study_plan", |c, r| study_plan(
            c,
            StudyPlanArgs {
                root: r.into(),
                course: "Bio".into(),
                provider: None,
                model: "m".into(),
                exam_date: None
            }
        )),
        row!("rename_lecture", |c, r| rename_lecture(
            c,
            RenameLectureArgs {
                root: r.into(),
                course: "Bio".into(),
                digest: "digests/2026-01-01.md".into(),
                title: "New".into()
            }
        )),
        row!("sync_show", |c, r| sync_show(
            c,
            SyncShowArgs { root: r.into() }
        )),
        row!("sync_set_remote", |c, r| sync_set_remote(
            c,
            SyncSetRemoteArgs {
                root: r.into(),
                url: "https://example.org/lib.git".into()
            }
        )),
        row!("sync_set_shared", |c, r| sync_set_shared(
            c,
            SyncSetSharedArgs {
                root: r.into(),
                shared: true
            }
        )),
        row!("sync_now", |c, r| sync_now(
            c,
            SyncNowArgs { root: r.into() }
        )),
        row!("sync_states", |c, _r| sync_states(c)),
        row!("sync_resolve", |c, r| sync_resolve(
            c,
            SyncResolveArgs {
                root: r.into(),
                path: "Bio/a.md".into(),
                side: "mine".into(),
                content: None
            }
        )),
        row!("sync_continue", |c, r| sync_continue(
            c,
            SyncContinueArgs { root: r.into() }
        )),
        row!("sync_abort", |c, r| sync_abort(
            c,
            SyncAbortArgs { root: r.into() }
        )),
        row!("read_sync_conflict", |c, r| read_sync_conflict(
            c,
            ReadSyncConflictArgs { root: r.into() }
        )),
        row!("create_shared_library", |c, r| create_shared_library(
            c,
            CreateSharedLibraryArgs {
                root: r.into(),
                name: None
            }
        )),
        row!("join_library", |c, r| join_library(
            c,
            JoinLibraryArgs {
                url: "https://example.org/lib.git".into(),
                dest: format!("{r}-joined")
            }
        )),
        row!("library_set_members", |c, r| library_set_members(
            c,
            LibrarySetMembersArgs {
                root: r.into(),
                members: vec![]
            }
        )),
        row!("library_set_provider", |c, r| library_set_provider(
            c,
            LibrarySetProviderArgs {
                root: r.into(),
                id: None,
                model: None,
                clear: true
            }
        )),
        row!("start_chat", |c, r| start_chat(
            c,
            StartChatArgs {
                root: r.into(),
                course: "Bio".into(),
                thread: THREAD.into(),
                question: "Q".into(),
                mode: "ask".into(),
                provider: None,
                model: "m".into(),
                history: Vec::new(),
                digests: None,
                focus: None
            }
        )),
        row!("list_chat_threads", |c, r| list_chat_threads(
            c,
            ListChatThreadsArgs {
                root: r.into(),
                course: "Bio".into()
            }
        )),
        row!("create_chat_thread", |c, r| create_chat_thread(
            c,
            CreateChatThreadArgs {
                root: r.into(),
                course: "Bio".into(),
                mode: "ask".into()
            }
        )),
        row!("read_chat_thread", |c, r| read_chat_thread(
            c,
            ReadChatThreadArgs {
                root: r.into(),
                course: "Bio".into(),
                thread: THREAD.into()
            }
        )),
        row!("append_chat_thread_lines", |c, r| append_chat_thread_lines(
            c,
            AppendChatThreadLinesArgs {
                root: r.into(),
                course: "Bio".into(),
                thread: THREAD.into(),
                lines: vec![serde_json::json!({"role": "user", "content": "Q"})]
            }
        )),
        row!("rename_chat_thread", |c, r| rename_chat_thread(
            c,
            RenameChatThreadArgs {
                root: r.into(),
                course: "Bio".into(),
                thread: THREAD.into(),
                title: "Title".into()
            }
        )),
        row!("set_chat_thread_mode", |c, r| set_chat_thread_mode(
            c,
            SetChatThreadModeArgs {
                root: r.into(),
                course: "Bio".into(),
                thread: THREAD.into(),
                mode: "explain".into()
            }
        )),
        row!("delete_chat_thread", |c, r| delete_chat_thread(
            c,
            DeleteChatThreadArgs {
                root: r.into(),
                course: "Bio".into(),
                thread: THREAD.into()
            }
        )),
        row!("delete_all_chat_threads", |c, r| delete_all_chat_threads(
            c,
            DeleteAllChatThreadsArgs {
                root: r.into(),
                course: "Bio".into()
            }
        )),
        row!("start_dictation", |c, _r| start_dictation(c)),
        row!("stop_dictation", |c, _r| stop_dictation(c)),
        row!("cancel_dictation", |c, _r| cancel_dictation(c)),
        row!("open_privacy_settings", |c, _r| open_privacy_settings(
            c,
            OpenPrivacySettingsArgs {
                pane: "nowhere".into()
            }
        )),
        row!("anki", |c, r| anki(
            c,
            AnkiArgs {
                root: r.into(),
                course: "Bio".into(),
                dir: r.into(),
            }
        )),
    ]
}
