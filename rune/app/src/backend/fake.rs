//! The [`Backend`] of tests and scenes: each function answers what a test gave it, and every call
//! is written down.
//!
//! A function nobody gave an answer fails as `Io` "FakeBackend: no answer was given for <name>",
//! where a screen under test shows an error and the test can read it, rather than a panic that a
//! spawned task would swallow. `flush_grades` has no error to give, so with no answer it says
//! that nothing was left unsaved.
//!
//! This file names neither Core, nor a worker, nor a process: a fake cannot start any of them.

use std::sync::{Arc, Mutex, MutexGuard};

use arbor_core::redact::redact;

use super::*;

/// A closure from the arguments of a function to its result.
type Answer<A, R> = Arc<dyn Fn(A) -> Result<R, ApiError> + Send + Sync>;

/// What one function answers.
pub struct Slot<A, R>(Option<Answer<A, R>>);

impl<A, R> Default for Slot<A, R> {
    fn default() -> Self {
        Slot(None)
    }
}

impl<A, R> Slot<A, R> {
    /// Answers with what `answer` makes of the arguments, from now on.
    pub fn answers(&mut self, answer: impl Fn(A) -> Result<R, ApiError> + Send + Sync + 'static) {
        self.0 = Some(Arc::new(answer));
    }

    /// Answers with `result` every time.
    pub fn returns(&mut self, result: Result<R, ApiError>)
    where
        R: Clone + Send + Sync + 'static,
    {
        self.answers(move |_| result.clone());
    }

    fn get(&self) -> Option<Answer<A, R>> {
        self.0.clone()
    }
}

/// One call the fake was given: the function, and its arguments as `Debug` shows them (a secret
/// is hidden there, and the user and password of an address are hidden as in Core's log).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedCall {
    pub function: &'static str,
    pub args: String,
}

macro_rules! the_answers {
    (
        args { $($module:ident::$name:ident($args:ty) -> $ret:ty;)* }
        no_args { $($none_module:ident::$none_name:ident() -> $none_ret:ty;)* }
    ) => {
        /// A slot for each function, named as the function is.
        #[derive(Default)]
        pub struct Answers {
            $(pub $name: Slot<$args, $ret>,)*
            $(pub $none_name: Slot<(), $none_ret>,)*
            pub flush_grades: Option<Arc<dyn Fn(Duration) -> usize + Send + Sync>>,
        }

        impl Backend for FakeBackend {
            $(fn $name(&self, args: $args) -> Result<$ret, ApiError> {
                let answer = {
                    self.record(stringify!($name), shown(&args));
                    self.answers.lock().unwrap().$name.get()
                };
                match answer {
                    Some(answer) => answer(args),
                    None => Err(no_answer(stringify!($name))),
                }
            })*
            $(fn $none_name(&self) -> Result<$none_ret, ApiError> {
                let answer = {
                    self.record(stringify!($none_name), String::new());
                    self.answers.lock().unwrap().$none_name.get()
                };
                match answer {
                    Some(answer) => answer(()),
                    None => Err(no_answer(stringify!($none_name))),
                }
            })*

            fn flush_grades(&self, timeout: Duration) -> usize {
                self.record("flush_grades", format!("{timeout:?}"));
                let answer = self.answers.lock().unwrap().flush_grades.clone();
                answer.map_or(0, |answer| answer(timeout))
            }
        }
    };
}
every_function!(the_answers);

/// The arguments of a call as `Debug` shows them, with the user and password of an address hidden
/// as Core's log hides them.
fn shown(args: &impl std::fmt::Debug) -> String {
    redact(&format!("{args:?}"), &[])
}

fn no_answer(function: &str) -> ApiError {
    ApiError::io(format!("FakeBackend: no answer was given for {function}"))
}

/// A [`Backend`] that answers what it was given.
#[derive(Default)]
pub struct FakeBackend {
    answers: Mutex<Answers>,
    calls: Mutex<Vec<RecordedCall>>,
}

impl FakeBackend {
    pub fn new() -> FakeBackend {
        FakeBackend::default()
    }

    /// Gives answers: `set` is handed the slots, and fills those it wants.
    pub fn given(&self, set: impl FnOnce(&mut Answers)) {
        set(&mut self.answers());
    }

    /// Every call so far, in order.
    pub fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }

    /// The calls of one function, in order.
    pub fn calls_to(&self, function: &str) -> Vec<RecordedCall> {
        self.calls()
            .into_iter()
            .filter(|call| call.function == function)
            .collect()
    }

    fn answers(&self) -> MutexGuard<'_, Answers> {
        self.answers.lock().unwrap()
    }

    fn record(&self, function: &'static str, args: String) {
        self.calls
            .lock()
            .unwrap()
            .push(RecordedCall { function, args });
    }
}

#[cfg(test)]
mod tests {
    use arbor_core::ErrorKind;

    use super::*;

    fn read(root: &str) -> ReadMarkdownArgs {
        ReadMarkdownArgs {
            root: root.into(),
            relative_path: "Bio/digests/a.md".into(),
        }
    }

    #[test]
    fn a_function_gives_what_the_test_gave_it_and_the_call_is_written_down() {
        let fake = FakeBackend::new();
        fake.given(|answers| {
            answers
                .read_markdown
                .answers(|args| Ok(format!("# {}", args.root)));
            answers.list_courses.returns(Ok(vec!["Bio".to_string()]));
            answers.flush_grades = Some(Arc::new(|_| 3));
        });
        let backend: &dyn Backend = &fake;
        assert_eq!(backend.read_markdown(read("/lib")).unwrap(), "# /lib");
        assert_eq!(
            backend
                .list_courses(ListCoursesArgs {
                    root: "/lib".into()
                })
                .unwrap(),
            ["Bio"]
        );
        assert_eq!(backend.flush_grades(Duration::from_secs(3)), 3);
        let calls = fake.calls();
        assert_eq!(
            calls.iter().map(|c| c.function).collect::<Vec<_>>(),
            ["read_markdown", "list_courses", "flush_grades"]
        );
        assert!(
            calls[0].args.contains("/lib") && calls[0].args.contains("a.md"),
            "{calls:?}"
        );
        assert_eq!(fake.calls_to("read_markdown").len(), 1);
        assert!(fake.calls_to("get_settings").is_empty());
    }

    #[test]
    fn a_function_nobody_gave_an_answer_fails_and_says_which() {
        let fake = FakeBackend::new();
        let error = fake.read_markdown(read("/lib")).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io);
        assert_eq!(
            error.message,
            "FakeBackend: no answer was given for read_markdown"
        );
        let error = fake.get_settings().unwrap_err();
        assert_eq!(
            error.message,
            "FakeBackend: no answer was given for get_settings"
        );
        // the call is still written down, and nothing is left unsaved when no answer says so
        assert_eq!(fake.calls_to("read_markdown").len(), 1);
        assert_eq!(fake.flush_grades(Duration::ZERO), 0);
    }

    #[test]
    fn an_error_comes_back_with_its_kind_and_message_unchanged() {
        let fake = FakeBackend::new();
        let given = ApiError::auth("Sign in to Claude Code first.");
        let sent = given.clone();
        fake.given(|answers| answers.start_chat.answers(move |_| Err(sent.clone())));
        let error = fake
            .start_chat(StartChatArgs {
                root: "/lib".into(),
                course: "Bio".into(),
                thread: "t".into(),
                question: "q".into(),
                mode: "ask".into(),
                provider: None,
                model: "m".into(),
                history: vec![],
                digests: None,
                focus: None,
            })
            .unwrap_err();
        assert_eq!(error, given);
    }

    #[test]
    fn a_secret_is_not_in_the_recorded_call() {
        let fake = FakeBackend::new();
        fake.given(|answers| answers.set_provider_secret.returns(Ok(())));
        fake.set_provider_secret(SetProviderSecretArgs {
            provider_id: "claude".into(),
            secret: "sk-very-secret".into(),
        })
        .unwrap();
        let calls = fake.calls_to("set_provider_secret");
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].args.contains("sk-very-secret"), "{calls:?}");
    }

    /// The password of an address is hidden in the recorded call as it is in Core's log: the
    /// address keeps its host and path and loses its user and password.
    #[test]
    fn a_password_in_an_address_is_not_in_the_recorded_call() {
        let fake = FakeBackend::new();
        fake.given(|answers| {
            answers
                .sync_set_remote
                .returns(Ok(SyncRemote { remote: None }));
            answers.join_library.returns(Err(ApiError::io("no")));
        });
        let address = "https://me:hunter2-secret@example.org/x.git";
        fake.sync_set_remote(SyncSetRemoteArgs {
            root: "/lib".into(),
            url: address.into(),
        })
        .unwrap();
        let _ = fake.join_library(JoinLibraryArgs {
            url: address.into(),
            dest: "/dest".into(),
        });
        for function in ["sync_set_remote", "join_library"] {
            let calls = fake.calls_to(function);
            assert_eq!(calls.len(), 1, "{function}");
            let args = &calls[0].args;
            assert!(!args.contains("hunter2-secret"), "{function}: {args}");
            assert!(!args.contains("me:"), "{function}: {args}");
            assert!(
                args.contains("https://***@example.org/x.git"),
                "{function}: {args}"
            );
        }
    }

    /// The part of this file that is code, as text: no test, and no line that is only a comment.
    fn code() -> String {
        include_str!("fake.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap()
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_fake_names_nothing_that_starts_core_a_worker_or_a_process() {
        let code = code();
        for word in [
            "Core",
            "CoreBackend",
            "PythonBridge",
            "process",
            "Command",
            "std::thread",
            "git",
        ] {
            assert!(!code.contains(word), "the fake's code names {word}");
        }
        // the scan sees what it should: the code is there
        assert!(code.contains("impl Backend for FakeBackend"));
    }
}
