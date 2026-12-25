//! What a job is started with: the worker calls of an Update and a study job, the checks a study
//! job's input passes, the files a job gets, the plan an Update reads, and the call that commits
//! what a job wrote. Pure but for the two functions that write a file, which write into the
//! scratch folder.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;

use arbor_core::job_args::{
    cancel_file_path, commit_written_args, effective_provider_id, generate_sub_args,
    normalize_study_model, owed_sync_args, plan_file_path, resolve_study_from_text,
    resolve_study_job_digests, root_arg, update_plan_json, update_sub_args, write_from_text_temp,
    GenerateArgs, FROM_TEXT_MAX_CHARS,
};
use arbor_core::job_scheduler::{Selection, SyncKind};
use arbor_core::names::{
    is_internal_folder_name, is_reserved_course_name, validate_digest_path, validate_path_component,
};
use arbor_core::ErrorKind;
use common::Scratch;

/// A study job's call with the fields a test is about; every other field is off.
fn generate(
    skill: &str,
    force: bool,
    thorough: bool,
    model: Option<&str>,
    provider: &str,
    digests: Option<&[String]>,
) -> Vec<String> {
    generate_sub_args(&GenerateArgs {
        root: "/knowledge",
        course: "Biology",
        skill,
        force,
        thorough,
        model: model.map(str::to_string),
        provider_id: provider,
        digests,
        from_text_file: None,
        cancel_file: None,
    })
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| part.to_string()).collect()
}

fn after<'a>(args: &'a [String], flag: &str) -> &'a str {
    let at = args
        .iter()
        .position(|arg| arg == flag)
        .unwrap_or_else(|| panic!("no {flag} in {args:?}"));
    &args[at + 1]
}

// --- the study job's call, ported from v0.6.3 -------------------------------------------------

#[test]
fn generate_args_use_fake_without_a_model() {
    let args = generate("flashcards", false, false, None, "grok", None);
    assert!(args.ends_with(&strings(&["--provider", "fake"])));
    assert!(!args.contains(&"--model".to_string()));
}

#[test]
fn generate_args_use_codex_and_model_when_selected() {
    let args = generate(
        "flashcards",
        true,
        false,
        Some("gpt-5.6-sol"),
        "codex",
        None,
    );
    assert!(args.contains(&"--force".to_string()));
    assert!(args.ends_with(&strings(&["--provider", "codex", "--model", "gpt-5.6-sol"])));
}

#[test]
fn generate_args_treat_an_empty_model_as_fake() {
    let args = generate("flashcards", false, false, Some("  "), "grok", None);
    assert!(args.ends_with(&strings(&["--provider", "fake"])));
}

#[test]
fn generate_args_use_grok_and_model_when_selected() {
    let args = generate("flashcards", false, false, Some("grok-4.7"), "grok", None);
    assert!(args.ends_with(&strings(&["--provider", "grok", "--model", "grok-4.7"])));
}

#[test]
fn generate_args_include_scoped_digests_local() {
    let digests = strings(&["Bio/digests/a.md", "Bio/digests/b.md"]);
    let args = generate("flashcards", false, false, None, "grok", Some(&digests));
    assert_eq!(
        after(&args, "--digests"),
        "Bio/digests/a.md,Bio/digests/b.md"
    );
    assert!(!args.contains(&"--full".to_string()));
}

#[test]
fn generate_args_carry_thorough_for_flashcards_and_quiz_only() {
    let args = |skill: &str, thorough: bool| generate(skill, true, thorough, None, "claude", None);
    assert!(args("flashcards", true).contains(&"--thorough".to_string()));
    assert!(args("quiz", true).contains(&"--thorough".to_string()));
    assert!(!args("concepts", true).contains(&"--thorough".to_string()));
    assert!(!args("quiz", false).contains(&"--thorough".to_string()));
}

#[test]
fn generate_args_include_from_text_file_local() {
    let digests = strings(&["Bio/digests/a.md"]);
    let args = generate_sub_args(&GenerateArgs {
        root: "/knowledge",
        course: "Bio",
        skill: "flashcards",
        force: false,
        thorough: false,
        model: None,
        provider_id: "fake",
        digests: Some(&digests),
        from_text_file: Some("/from-text-local.txt"),
        cancel_file: None,
    });
    assert_eq!(after(&args, "--from-text-file"), "/from-text-local.txt");
    assert!(!args.contains(&"--full".to_string()));
}

#[test]
fn generate_args_carry_the_cancel_file_and_leave_the_commit_to_rust() {
    let with = generate_sub_args(&GenerateArgs {
        root: "/k",
        course: "Bio",
        skill: "flashcards",
        force: false,
        thorough: false,
        model: Some("m".to_string()),
        provider_id: "claude",
        digests: None,
        from_text_file: None,
        cancel_file: Some("/cancel-job-9.flag"),
    });
    assert_eq!(after(&with, "--cancel-file"), "/cancel-job-9.flag");
    assert!(with.contains(&"--no-commit".to_string()));

    let without = generate("flashcards", false, false, None, "claude", None);
    assert!(!without.contains(&"--cancel-file".to_string()));
    assert!(without.contains(&"--no-commit".to_string()));
}

#[test]
fn a_study_job_with_no_model_and_the_whole_command_line_is_exactly_the_fake_call() {
    let args = generate("concepts", false, true, None, "grok", None);
    assert_eq!(
        args,
        strings(&[
            "generate",
            "--root",
            "/knowledge",
            "--course",
            "Biology",
            "--skill",
            "concepts",
            "--no-commit",
            "--provider",
            "fake",
        ])
    );
}

#[test]
fn resolve_study_job_digests_rejects_foreign_course_before_job() {
    let error =
        resolve_study_job_digests("Bio", "flashcards", Some(strings(&["Chem/digests/a.md"])))
            .unwrap_err();
    assert!(
        error.message.contains("Chem/digests/a.md"),
        "{}",
        error.message
    );
    assert_eq!(error.kind, ErrorKind::Invalid);
}

#[test]
fn resolve_study_job_digests_treats_empty_list_as_none() {
    assert_eq!(
        resolve_study_job_digests("Bio", "flashcards", Some(Vec::new())).unwrap(),
        None
    );
    assert_eq!(
        resolve_study_job_digests("Bio", "flashcards", None).unwrap(),
        None
    );
}

#[test]
fn resolve_study_job_digests_keeps_the_digests_of_its_course_for_flashcards_and_quiz_only() {
    let list = strings(&["Bio/digests/a.md", "Bio/digests/b.md"]);
    for skill in ["flashcards", "quiz"] {
        assert_eq!(
            resolve_study_job_digests("Bio", skill, Some(list.clone())).unwrap(),
            Some(list.clone())
        );
    }
    // A skill that takes no digests works on the whole class, whatever it was given.
    assert_eq!(
        resolve_study_job_digests("Bio", "concepts", Some(list)).unwrap(),
        None
    );
}

#[test]
fn resolve_study_job_digests_refuses_a_path_that_is_not_a_digest_of_a_class() {
    for bad in [
        "Bio/digests/../../etc.md",
        "/Bio/digests/a.md",
        "Bio/digests/a.txt",
        "Bio/notes/a.md",
        "digests/a.md",
        "Bio/digests/sub/a.md",
        "",
        "Bio\\digests\\a.md",
    ] {
        let error = resolve_study_job_digests("Bio", "quiz", Some(strings(&[bad]))).expect_err(bad);
        assert_eq!(error.kind, ErrorKind::Invalid, "{bad}");
    }
}

// --- the chat text, ported from v0.6.3 ---------------------------------------------------------

#[test]
fn resolve_study_from_text_rejects_blank_whitespace() {
    for blank in ["", "   ", "\n\t"] {
        let error = resolve_study_from_text(
            "flashcards",
            &Some(strings(&["Bio/digests/a.md"])),
            Some(blank),
        )
        .unwrap_err();
        assert!(
            error.message.contains("empty"),
            "blank={blank:?} {}",
            error.message
        );
    }
    assert_eq!(resolve_study_from_text("quiz", &None, None).unwrap(), None);
}

#[test]
fn resolve_study_from_text_counts_untrimmed_length() {
    let text = format!("{}x", " ".repeat(FROM_TEXT_MAX_CHARS));
    let error = resolve_study_from_text(
        "flashcards",
        &Some(strings(&["Bio/digests/a.md"])),
        Some(&text),
    )
    .unwrap_err();
    assert!(error.message.contains("20000"), "{}", error.message);
}

#[test]
fn resolve_study_from_text_rejects_empty_digests() {
    let error =
        resolve_study_from_text("flashcards", &Some(Vec::new()), Some("answer text")).unwrap_err();
    assert!(error.message.contains("digest"), "{}", error.message);
    let error = resolve_study_from_text("flashcards", &None, Some("answer text")).unwrap_err();
    assert!(error.message.contains("digest"), "{}", error.message);
}

#[test]
fn resolve_study_from_text_rejects_long_text_before_job() {
    let long = "x".repeat(FROM_TEXT_MAX_CHARS + 1);
    let error = resolve_study_from_text("quiz", &Some(strings(&["Bio/digests/a.md"])), Some(&long))
        .unwrap_err();
    assert!(error.message.contains("20000"), "{}", error.message);
    // The limit itself is allowed.
    let limit = "x".repeat(FROM_TEXT_MAX_CHARS);
    assert_eq!(
        resolve_study_from_text("quiz", &Some(strings(&["Bio/digests/a.md"])), Some(&limit))
            .unwrap(),
        Some(limit)
    );
}

#[test]
fn resolve_study_from_text_is_for_flashcards_and_quiz_only() {
    let error = resolve_study_from_text(
        "concepts",
        &Some(strings(&["Bio/digests/a.md"])),
        Some("text"),
    )
    .unwrap_err();
    assert!(
        error.message.contains("flashcards and quiz"),
        "{}",
        error.message
    );
}

#[test]
fn write_from_text_temp_uses_private_mode_and_unique_name() {
    let scratch = Scratch::new();
    let dir = scratch.dir.path().join("from-text");
    let path_a = write_from_text_temp(&dir, "alpha").expect("write a");
    let path_b = write_from_text_temp(&dir, "beta").expect("write b");
    assert_ne!(path_a, path_b);
    let name = path_a
        .file_name()
        .and_then(|s| s.to_str())
        .expect("file name");
    assert!(name.starts_with("arbor-from-text-"), "{name}");
    assert!(name.contains(&std::process::id().to_string()), "{name}");
    let mode = fs::metadata(&path_a).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(fs::read_to_string(&path_a).unwrap(), "alpha");
    assert_eq!(fs::read_to_string(&path_b).unwrap(), "beta");
    assert_eq!(path_a.parent(), Some(dir.as_path()));
}

// --- the Update call and the files of one job ---------------------------------------------------

#[test]
fn update_sub_args_includes_grok_provider() {
    let args = update_sub_args("/k", "grok-4.7", "grok", "/cancel", "/plan");
    assert_eq!(after(&args, "--provider"), "grok");
    assert!(!args.contains(&"codex".to_string()));
    assert_eq!(after(&args, "--model"), "grok-4.7");
}

#[test]
fn an_update_with_no_provider_runs_codex() {
    assert_eq!(effective_provider_id(""), "codex");
    assert_eq!(effective_provider_id("grok"), "grok");
    let args = update_sub_args("/k", "m", "", "/cancel", "/plan");
    assert_eq!(after(&args, "--provider"), "codex");
}

#[test]
fn cancel_and_plan_paths_are_per_job() {
    let scratch = Scratch::new();
    let folder = scratch.dir.path().join("job-files");
    let a_cancel = cancel_file_path(&folder, "job-a");
    assert_ne!(a_cancel, cancel_file_path(&folder, "job-b"));
    assert_eq!(
        a_cancel.file_name().and_then(|n| n.to_str()),
        Some("arbor-cancel-job-a.flag")
    );
    assert_eq!(a_cancel.parent(), Some(folder.as_path()));
    let a_plan = plan_file_path(&folder, "job-a");
    assert_ne!(a_plan, plan_file_path(&folder, "job-b"));
    assert_eq!(
        a_plan.file_name().and_then(|n| n.to_str()),
        Some("arbor-plan-job-a.json")
    );
    // A job id that is not a plain name stays inside the folder.
    let odd = cancel_file_path(&folder, "../x/y");
    assert_eq!(odd.parent(), Some(folder.as_path()), "{odd:?}");
}

#[test]
fn update_args_carry_the_per_job_paths_and_leave_the_commit_to_rust() {
    let scratch = Scratch::new();
    let folder = scratch.dir.path().join("job-files");
    let cancel = cancel_file_path(&folder, "job-7")
        .to_string_lossy()
        .into_owned();
    let plan = plan_file_path(&folder, "job-7")
        .to_string_lossy()
        .into_owned();
    let args = update_sub_args("/k", "m", "claude", &cancel, &plan);
    assert_eq!(after(&args, "--cancel-file"), cancel);
    assert_eq!(after(&args, "--plan"), plan);
    assert!(args.contains(&"--no-commit".to_string()));
}

#[test]
fn normalize_study_model_drops_a_blank_model_and_trims_the_rest() {
    assert_eq!(normalize_study_model(None), None);
    assert_eq!(normalize_study_model(Some("  ".to_string())), None);
    assert_eq!(
        normalize_study_model(Some(" m ".to_string())),
        Some("m".to_string())
    );
}

#[test]
fn update_plan_json_keeps_picked_files_and_empties_them_for_a_plan_at_start_job() {
    let picked = vec![Selection {
        path: "Bio/a.pdf".to_string(),
        ranges: None,
    }];
    let courses = strings(&["Bio"]);
    let manual: serde_json::Value =
        serde_json::from_str(&update_plan_json(&picked, &courses, false)).unwrap();
    assert_eq!(manual["selections"][0]["path"], "Bio/a.pdf");
    assert_eq!(manual["courses"], serde_json::json!(["Bio"]));
    let watch: serde_json::Value =
        serde_json::from_str(&update_plan_json(&picked, &courses, true)).unwrap();
    assert_eq!(watch["selections"], serde_json::json!([]));
    assert_eq!(watch["courses"], serde_json::json!(["Bio"]));
}

#[test]
fn update_plan_json_leaves_the_remote_key_out_for_a_local_job() {
    let picked = vec![Selection {
        path: "Bio/a.pdf".to_string(),
        ranges: None,
    }];
    let plan: serde_json::Value =
        serde_json::from_str(&update_plan_json(&picked, &strings(&["Bio"]), false)).unwrap();
    let mut keys: Vec<&String> = plan.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["courses", "selections"]);
}

// --- the worker calls a job makes besides its own -----------------------------------------------

#[test]
fn owed_sync_args_manual_sync_has_no_if_enabled_and_a_commit_sync_has() {
    assert_eq!(
        owed_sync_args("/k", SyncKind::Manual),
        strings(&["sync", "--root", "/k"])
    );
    assert_eq!(
        owed_sync_args("/k", SyncKind::Commit),
        strings(&["sync", "--root", "/k", "--if-enabled"])
    );
}

#[test]
fn root_arg_names_the_library_a_worker_call_runs_in() {
    assert_eq!(
        root_arg(&["append-card", "--root", "/k", "--course", "A"]),
        Some("/k")
    );
    assert_eq!(root_arg(&["sync", "--root", "/k"]), Some("/k"));
    assert_eq!(root_arg(&["list-courses"]), None);
    assert_eq!(
        root_arg(&["sync", "--root"]),
        None,
        "a flag with no value names nothing"
    );
}

#[test]
fn commit_written_args_always_pass_no_sync_and_list_the_paths_after_the_separator() {
    let paths = strings(&["Bio/digests/a.md", "Bio/course.md"]);
    assert_eq!(
        commit_written_args("/k", "Update Bio", false, &paths),
        strings(&[
            "commit-written",
            "--root",
            "/k",
            "--message",
            "Update Bio",
            "--no-sync",
            "--",
            "Bio/digests/a.md",
            "Bio/course.md",
        ])
    );
    let indexed = commit_written_args("/k", "m", true, &paths);
    assert!(indexed.contains(&"--no-sync".to_string()));
    let index_at = indexed.iter().position(|a| a == "--index").unwrap();
    let separator_at = indexed.iter().position(|a| a == "--").unwrap();
    assert!(index_at < separator_at, "--index is a flag, not a path");
}

// --- the names a job's input passes --------------------------------------------------------------

#[test]
fn a_digest_path_is_a_class_a_digests_folder_and_a_markdown_file() {
    for good in ["Bio/digests/a.md", "Bio 101/digests/week 1.md"] {
        validate_digest_path(good).expect(good);
    }
    for bad in [
        "",
        "Bio",
        "Bio/digests",
        "Bio/digests/a",
        "/Bio/digests/a.md",
        "./Bio/digests/a.md",
        "Bio/digests/../a.md",
        "Bio/study/a.md",
        "Bio/digests/a/b.md",
    ] {
        let error = validate_digest_path(bad).expect_err(bad);
        assert_eq!(error.kind, ErrorKind::Invalid, "{bad}");
        assert_eq!(error.message, "Invalid digest path", "{bad}");
    }
}

#[test]
fn a_digest_of_a_reserved_class_is_refused_with_its_own_reason() {
    for reserved in [
        "study",
        "Digests",
        ".hidden",
        "_arbor_cache",
        "Local",
        "chat",
    ] {
        let error = validate_digest_path(&format!("{reserved}/digests/a.md")).expect_err(reserved);
        assert_eq!(
            error.message,
            format!("\"{reserved}\" is reserved. Choose a different class name.")
        );
    }
}

#[test]
fn internal_and_reserved_names_are_told_apart() {
    for internal in ["_arbor_cache", "Study", "DIGESTS", ".git"] {
        assert!(is_internal_folder_name(internal), "{internal}");
        assert!(is_reserved_course_name(internal), "{internal}");
    }
    // Local and Chat are reserved for new classes only; an existing folder of that name still shows.
    for scope in ["local", "Chat"] {
        assert!(!is_internal_folder_name(scope), "{scope}");
        assert!(is_reserved_course_name(scope), "{scope}");
    }
    assert!(!is_reserved_course_name("Biology"));
}

#[test]
fn a_path_component_has_no_separator_and_no_dots_up() {
    validate_path_component("Biology", "course name").unwrap();
    for bad in ["", "a/b", "a\\b", "..", "a..b"] {
        let error = validate_path_component(bad, "course name").expect_err(bad);
        assert_eq!(error.message, "Invalid course name");
        assert_eq!(error.kind, ErrorKind::Invalid);
    }
}
