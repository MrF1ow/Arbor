//! The real [`Backend`]: each method hands its call to the function of the same name in
//! `arbor_core::api` and gives its answer back as it is, an error with its kind and message
//! untouched.

use std::sync::Arc;

use super::*;

pub struct CoreBackend {
    core: Arc<arbor_core::Core>,
}

impl CoreBackend {
    pub fn new(core: Arc<arbor_core::Core>) -> CoreBackend {
        CoreBackend { core }
    }
}

macro_rules! through_core {
    (
        args { $($module:ident::$name:ident($args:ty) -> $ret:ty;)* }
        no_args { $($none_module:ident::$none_name:ident() -> $none_ret:ty;)* }
    ) => {
        impl Backend for CoreBackend {
            $(fn $name(&self, args: $args) -> Result<$ret, ApiError> {
                arbor_core::api::$module::$name(&self.core, args)
            })*
            $(fn $none_name(&self) -> Result<$none_ret, ApiError> {
                arbor_core::api::$none_module::$none_name(&self.core)
            })*

            fn flush_grades(&self, timeout: Duration) -> usize {
                arbor_core::api::study::flush_grades(&self.core, timeout)
            }
        }
    };
}
every_function!(through_core);

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use arbor_core::api;
    use arbor_core::events::CoreEvent;
    use arbor_core::ErrorKind;

    use crate::api_support::{library, put, text};
    use crate::common::awkward;
    use crate::core_support::{make_repository, Running, Setup};

    use super::*;

    fn started() -> (Running, CoreBackend) {
        let run = Setup::new().start();
        let backend = CoreBackend::new(run.core.clone());
        (run, backend)
    }

    /// The text of a result, so two results of different types compare in one table.
    fn shown<T: Debug>(result: Result<T, ApiError>) -> String {
        format!("{result:?}")
    }

    #[test]
    fn a_call_reaches_core_and_gives_its_answer_as_the_api_does() {
        let (run, backend) = started();
        let root = library(&run, "lib");
        let args = || ListDigestsArgs {
            root: text(&root),
            course: "Bio".into(),
        };
        let through = backend.list_digests(args()).unwrap();
        let direct = api::digests::list_digests(&run.core, args()).unwrap();
        assert_eq!(through.len(), 2);
        assert_eq!(format!("{through:?}"), format!("{direct:?}"));
        assert_eq!(
            backend
                .list_courses(ListCoursesArgs { root: text(&root) })
                .unwrap(),
            ["Bio", "Chem"]
        );
        // a call with no arguments, and the one that has no error to give
        assert!(backend.get_settings().is_ok());
        assert_eq!(backend.flush_grades(Duration::ZERO), 0);
    }

    #[test]
    fn an_error_comes_back_with_its_kind_and_message_unchanged() {
        let (run, backend) = started();
        let root = library(&run, "lib");
        let refused = backend
            .read_markdown(ReadMarkdownArgs {
                root: text(&root),
                relative_path: "../x.md".into(),
            })
            .unwrap_err();
        let direct = api::digests::read_markdown(
            &run.core,
            ReadMarkdownArgs {
                root: text(&root),
                relative_path: "../x.md".into(),
            },
        )
        .unwrap_err();
        assert_eq!(refused.kind, ErrorKind::Invalid);
        assert_eq!(refused, direct);
        let missing = run.scratch.dir.path().join("no-such-library");
        let error = backend
            .list_courses(ListCoursesArgs {
                root: text(&missing),
            })
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound);
        assert_eq!(
            error,
            api::library::list_courses(
                &run.core,
                ListCoursesArgs {
                    root: text(&missing)
                }
            )
            .unwrap_err()
        );
    }

    /// Paths, ids and text of every awkward kind go through the backend as they go to the api: the
    /// same answer or the same error, from a read each of them can reach.
    #[test]
    fn awkward_paths_ids_and_text_get_the_answer_the_api_gives() {
        let (run, backend) = started();
        let root = library(&run, "lib");
        let ids = [
            "",
            "0",
            "-1",
            "not-a-uuid",
            "00000000-0000-0000-0000-000000000000",
            "3F2504E0-4F89-11D3-9A0C-0305E82C3301",
            "id with space",
            "../x",
        ];
        let long_id = "a".repeat(200);
        let mut compared = 0;
        let mut check = |what: &str, through: String, direct: String| {
            assert_eq!(through, direct, "{what}");
            compared += 1;
        };
        for path in awkward::paths() {
            let args = || ReadMarkdownArgs {
                root: text(&root),
                relative_path: path.clone(),
            };
            check(
                &format!("read_markdown of path {path:.40?}"),
                shown(backend.read_markdown(args())),
                shown(api::digests::read_markdown(&run.core, args())),
            );
            let args = || ListDigestsArgs {
                root: text(&root),
                course: path.clone(),
            };
            check(
                &format!("list_digests of class {path:.40?}"),
                shown(backend.list_digests(args())),
                shown(api::digests::list_digests(&run.core, args())),
            );
        }
        for id in ids.iter().map(|id| id.to_string()).chain([long_id]) {
            let args = || GetJobEventsArgs {
                root: text(&root),
                job_id: id.clone(),
            };
            check(
                &format!("get_job_events of id {id:.40?}"),
                shown(backend.get_job_events(args())),
                shown(api::jobs::get_job_events(&run.core, args())),
            );
            let args = || ReadChatThreadArgs {
                root: text(&root),
                course: "Bio".into(),
                thread: id.clone(),
            };
            check(
                &format!("read_chat_thread of id {id:.40?}"),
                shown(backend.read_chat_thread(args())),
                shown(api::chat::read_chat_thread(&run.core, args())),
            );
        }
        for words in awkward::texts() {
            let args = || StudyArtifactStaleArgs {
                root: text(&root),
                course: "Bio".into(),
                skill: words.clone(),
            };
            check(
                &format!("study_artifact_stale of skill {words:.40?}"),
                shown(backend.study_artifact_stale(args())),
                shown(api::digests::study_artifact_stale(&run.core, args())),
            );
        }
        assert!(compared >= 12 * 2 + 9 * 2 + 10, "{compared} comparisons");
    }
    /// An import asks for a plan, and a plan that can't be read says so in the activity log under
    /// the import's own wording, not the watch's.
    #[test]
    fn a_plan_that_fails_after_an_import_says_plan_failed_in_the_activity_log() {
        let (setup, root) = Setup::new().with_library("lib", true);
        let run = setup.start();
        let backend = CoreBackend::new(run.core.clone());
        make_repository(&root, Some("me@x.org"));
        put(&root, "Bio/digests/a.md", "# Cells\n");
        // Not JSON: the worker's answer can't be read.
        std::fs::write(run.scratch.root.join("plan.json"), "not json").unwrap();
        let picked = run.scratch.dir.path().join("picked");
        std::fs::create_dir_all(&picked).unwrap();
        let file = picked.join("new.pdf");
        std::fs::write(&file, b"%PDF-1.4 new").unwrap();
        backend
            .import_sources(ImportSourcesArgs {
                root: text(&root),
                course: "Bio".into(),
                paths: vec![text(&file)],
                subfolder: None,
                choices: None,
            })
            .unwrap();
        run.events.wait_until("the line", |events| {
            events
                .iter()
                .any(|event| matches!(event, CoreEvent::FollowUpLog { .. }))
        });
        let lines: Vec<String> = run
            .events
            .all()
            .iter()
            .filter_map(|event| match event {
                CoreEvent::FollowUpLog { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("Plan failed: "), "{lines:?}");
    }

    /// A chat checks the provider's sign-in before anything starts: a signed-out provider fails
    /// `start_chat` as `Auth` with the signed-out text, the worker is asked nothing, and the same
    /// text is in the log.
    #[test]
    fn a_chat_for_a_signed_out_provider_fails_as_auth_and_the_log_says_the_signed_out_text() {
        let (run, backend) = started();
        let root = library(&run, "lib");
        make_repository(&root, Some("me@x.org"));
        let made = backend
            .create_chat_thread(CreateChatThreadArgs {
                root: text(&root),
                course: "Bio".into(),
                mode: "ask".into(),
            })
            .unwrap();
        let chat = || StartChatArgs {
            root: text(&root),
            course: "Bio".into(),
            thread: made.id.clone(),
            question: "What is it?".into(),
            mode: "ask".into(),
            provider: Some("claude".into()),
            model: "m".into(),
            history: Vec::new(),
            digests: None,
            focus: None,
        };
        run.answer_auth(r#"{"authenticated":false,"reason":"Not logged in"}"#);
        let error = backend.start_chat(chat()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Auth);
        assert_eq!(error.message, "Claude is not authenticated: Not logged in");
        assert!(run.calls_to("chat").is_empty(), "{:?}", run.calls());
        assert!(run.log().contains(&error.message), "{}", run.log());
    }

    /// `study_plan` checks the provider's sign-in first, as a job and a chat do: no other test
    /// holds that for the plan.
    #[test]
    fn a_study_plan_for_a_signed_out_provider_fails_as_auth_and_asks_the_worker_nothing() {
        let (run, backend) = started();
        let root = library(&run, "lib");
        make_repository(&root, Some("me@x.org"));
        let plan = || StudyPlanArgs {
            root: text(&root),
            course: "Bio".into(),
            provider: None,
            model: "m".into(),
            exam_date: None,
        };
        run.answer_auth(r#"{"authenticated":false,"reason":"not logged in","docs_url":""}"#);
        let error = backend.study_plan(plan()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Auth);
        assert_eq!(error.message, "Codex is not authenticated: not logged in");
        assert!(run.calls_to("study-plan").is_empty(), "{:?}", run.calls());
        assert!(run.log().contains(&error.message), "{}", run.log());
        // a check that could not be made is Auth too, and still asks nothing
        run.fail_auth(true);
        let error = backend.study_plan(plan()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Auth);
        assert!(run.calls_to("study-plan").is_empty(), "{:?}", run.calls());
        // signed in again, the plan is asked for
        run.fail_auth(false);
        run.answer_auth(r#"{"authenticated":true,"reason":""}"#);
        let _ = backend.study_plan(plan());
        assert_eq!(run.calls_to("study-plan").len(), 1, "{:?}", run.calls());
    }
}
