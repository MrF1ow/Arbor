//! What a job is started with: the names of its files, the checks a study job's input passes, the
//! command lines of the worker calls a job makes, and the plan an Update job reads. All of it is
//! pure but for the two functions that write a file; the runner is the one that runs anything.
//!
//! The worker is told where to look for its cancel file and plan with arguments, so every file
//! name here is built from the job's id and a folder the caller gives: nothing here knows where
//! the system's temporary files are.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::error::ApiError;
use crate::job_scheduler::{Selection, SyncKind};
use crate::json_keys::sorted_keys;
use crate::names::validate_digest_path;

/// The most characters of chat text a study job takes with `from-text`.
pub const FROM_TEXT_MAX_CHARS: usize = 20_000;

/// A job id as it appears in a file name: only letters, digits, `-` and `_`.
fn job_file_stem(job_id: &str) -> String {
    job_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The file whose presence tells one job's worker to stop. One per job, so cancelling a job never
/// stops another.
pub fn cancel_file_path(dir: &Path, job_id: &str) -> PathBuf {
    dir.join(format!("arbor-cancel-{}.flag", job_file_stem(job_id)))
}

/// The plan file one Update job's worker reads (`--plan`).
pub fn plan_file_path(dir: &Path, job_id: &str) -> PathBuf {
    dir.join(format!("arbor-plan-{}.json", job_file_stem(job_id)))
}

/// Writes the chat text a study job turns into cards, in a new file of `dir` that only its owner
/// can read: the name has the process id, a counter and the time, so no two files share one.
pub fn write_from_text_temp(dir: &Path, text: &str) -> Result<PathBuf, ApiError> {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let io = |error: std::io::Error| ApiError::io(error.to_string());
    std::fs::create_dir_all(dir).map_err(io)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| ApiError::io(e.to_string()))?
        .as_nanos();
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!(
        "arbor-from-text-{}-{counter}-{nanos}.txt",
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .map_err(io)?;
    if let Err(error) = file.write_all(text.as_bytes()) {
        let _ = std::fs::remove_file(&path);
        return Err(io(error));
    }
    Ok(path)
}

/// The model of a study job, or `None` for none (blank counts as none).
pub fn normalize_study_model(model: Option<String>) -> Option<String> {
    model
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn study_skill_accepts_digests(skill: &str) -> bool {
    matches!(skill, "flashcards" | "quiz")
}

/// The chat text a study job works from, checked: it is only for flashcards and quiz, needs at
/// least one digest, may not be blank, and may not be longer than [`FROM_TEXT_MAX_CHARS`]
/// characters counted as given, with its spaces.
pub fn resolve_study_from_text(
    skill: &str,
    digests: &Option<Vec<String>>,
    from_text: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let Some(text) = from_text else {
        return Ok(None);
    };
    if text.chars().all(char::is_whitespace) {
        return Err(ApiError::invalid("from-text is empty"));
    }
    if !study_skill_accepts_digests(skill) {
        return Err(ApiError::invalid(
            "from-text is only supported for flashcards and quiz",
        ));
    }
    if digests.as_ref().is_none_or(|forms| forms.is_empty()) {
        return Err(ApiError::invalid("from-text requires at least one digest"));
    }
    let char_count = text.chars().count();
    if char_count > FROM_TEXT_MAX_CHARS {
        return Err(ApiError::invalid(format!(
            "from-text exceeds {FROM_TEXT_MAX_CHARS} characters ({char_count} given)"
        )));
    }
    Ok(Some(text.to_string()))
}

/// The digests a study job is limited to: every one must be a well-formed digest path of
/// `course`. A skill that doesn't take digests, and an empty list, mean none (the whole class).
pub fn resolve_study_job_digests(
    course: &str,
    skill: &str,
    digests: Option<Vec<String>>,
) -> Result<Option<Vec<String>>, ApiError> {
    if !study_skill_accepts_digests(skill) {
        return Ok(None);
    }
    let Some(list) = digests.filter(|forms| !forms.is_empty()) else {
        return Ok(None);
    };
    let prefix = format!("{course}/");
    for form in &list {
        validate_digest_path(form)?;
        if !form.starts_with(&prefix) {
            return Err(ApiError::invalid(format!(
                "digest is not in course {course}: {form}"
            )));
        }
    }
    Ok(Some(list))
}

/// The provider a job runs with: the one named, or Codex when none is.
pub fn effective_provider_id(provider_id: &str) -> &str {
    if provider_id.is_empty() {
        "codex"
    } else {
        provider_id
    }
}

/// The worker call of an Update job. The worker never commits: the runner commits what it wrote.
pub fn update_sub_args(
    root: &str,
    model: &str,
    provider_id: &str,
    cancel_file: &str,
    plan_file: &str,
) -> Vec<String> {
    [
        "update",
        "--root",
        root,
        "--provider",
        effective_provider_id(provider_id),
        "--model",
        model,
        "--cancel-file",
        cancel_file,
        "--plan",
        plan_file,
        "--no-commit",
    ]
    .map(String::from)
    .to_vec()
}

/// What a study job is asked to make.
pub struct GenerateArgs<'a> {
    pub root: &'a str,
    pub course: &'a str,
    pub skill: &'a str,
    pub force: bool,
    /// The whole-class deck or quiz that covers every topic (`--thorough`).
    pub thorough: bool,
    pub model: Option<String>,
    pub provider_id: &'a str,
    pub digests: Option<&'a [String]>,
    pub from_text_file: Option<&'a str>,
    pub cancel_file: Option<&'a str>,
}

/// The worker call of a study job. Without a model the offline fake provider runs.
pub fn generate_sub_args(args: &GenerateArgs<'_>) -> Vec<String> {
    let mut sub_args: Vec<String> = [
        "generate",
        "--root",
        args.root,
        "--course",
        args.course,
        "--skill",
        args.skill,
        "--no-commit",
    ]
    .map(String::from)
    .to_vec();
    if let Some(path) = args.cancel_file {
        sub_args.extend(["--cancel-file".to_string(), path.to_string()]);
    }
    if args.force {
        sub_args.push("--force".to_string());
    }
    if study_skill_accepts_digests(args.skill) {
        if let Some(list) = args.digests.filter(|list| !list.is_empty()) {
            sub_args.extend(["--digests".to_string(), list.join(",")]);
        }
        if args.thorough {
            sub_args.push("--thorough".to_string());
        }
    }
    if let Some(path) = args.from_text_file {
        sub_args.extend(["--from-text-file".to_string(), path.to_string()]);
    }
    match normalize_study_model(args.model.clone()) {
        Some(model) => sub_args.extend([
            "--provider".to_string(),
            effective_provider_id(args.provider_id).to_string(),
            "--model".to_string(),
            model,
        ]),
        None => sub_args.extend(["--provider".to_string(), "fake".to_string()]),
    }
    sub_args
}

/// The plan an Update job's worker reads. A manual job keeps the files the user picked; a
/// folder-watch job plans its files when it starts, so it takes every pending source of its class
/// (empty selections with `courses`).
pub fn update_plan_json(
    selections: &[Selection],
    courses: &[String],
    plan_at_start: bool,
) -> String {
    let selections: &[Selection] = if plan_at_start { &[] } else { selections };
    sorted_keys(&serde_json::json!({ "selections": selections, "courses": courses })).to_string()
}

/// The worker call that commits a job's paths without syncing.
pub fn commit_written_args(
    root: &str,
    message: &str,
    index: bool,
    paths: &[String],
) -> Vec<String> {
    let mut sub_args: Vec<String> = [
        "commit-written",
        "--root",
        root,
        "--message",
        message,
        "--no-sync",
    ]
    .map(String::from)
    .to_vec();
    if index {
        sub_args.push("--index".to_string());
    }
    sub_args.push("--".to_string());
    sub_args.extend(paths.iter().cloned());
    sub_args
}

/// The worker call that runs a library's owed sync: `Manual` is the unconditional `sync` (the
/// user pressed Sync now), `Commit` is `sync --if-enabled` (the library's own setting decides).
pub fn owed_sync_args(root: &str, kind: SyncKind) -> Vec<String> {
    let mut args = vec!["sync".to_string(), "--root".to_string(), root.to_string()];
    if kind == SyncKind::Commit {
        args.push("--if-enabled".to_string());
    }
    args
}

/// The library root a worker call names with `--root`, if it names one.
pub fn root_arg<'a>(sub_args: &[&'a str]) -> Option<&'a str> {
    let at = sub_args.iter().position(|arg| *arg == "--root")?;
    sub_args.get(at + 1).copied()
}
