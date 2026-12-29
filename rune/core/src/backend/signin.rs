//! The sign-in status of the active provider, kept fresh in the background.
//!
//! One thread looks at the provider the active library uses once at start, then every
//! [`Timings::auth_refresh`](crate::Timings), and at once after the provider or its key changes.
//! The provider is the one [`crate::provider_choice`] gives: the settings' override for the library,
//! the provider the shared library names, the settings' own. It does not do the check itself, and it
//! reads no file: each round, and each check, runs on a thread of its own, which reads the library's
//! file and then looks. So a check that hangs (a provider's tool waiting for a login), or a disk
//! that is slow, holds up neither the next look, nor a change to another provider, nor
//! [`SignIn::stop`]. A change of the library's own provider is seen at once when Core wrote it
//! ([`SignIn::nudge`]) or its watch saw the file change, and otherwise at the next look.
//!
//! [`SignIn::check`] is the one function that runs a check, for this refresh and for the callers
//! that need an answer before they go on:
//!
//! * [`SignInCheck::Forced`] always runs ([`AuthCache::check`]);
//! * [`SignInCheck::Background`] runs unless another check of the provider is running, or the
//!   Keychain refused the provider's key and neither the provider nor the key has changed since
//!   ([`AuthCache::refresh`]). A refused read is not asked again by the refresh, so macOS does not
//!   put its prompt up every minute.
//!
//! A check that could not run (the worker failed, or the app is quitting) is an error and no
//! answer: it is not kept and changes nothing the window knows.
//!
//! A check that is running when the provider or its key changes is overtaken: [`AuthCache`] says so
//! when it ends ([`Finish::Dropped`], for an answer that says something and for one that says
//! nothing), and its answer, which is of what was replaced, is given to the caller that asked and
//! to nobody else: the window is not told, the log does not say it, and it is not remembered. The
//! look the change asked for was turned away while that check ran, so it is made as soon as the
//! check has ended, and not at the next tick, whichever way it ended: an answer, an error or a
//! panic ([`Check::when_overtaken`](crate::auth_cache::Check::when_overtaken)). A check that fails
//! with nothing changed in between asks for no look: that would be one without an end.
//!
//! [`CoreEvent::AuthChanged`] goes out when an answer differs from the last one known for the
//! provider, the first answer included; the log gets one info line when signed in or out changes.
//! The line names the provider and the state, never a key or an account.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::Builder;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::auth_cache::{AuthCache, Finish};
use crate::error::ApiError;
use crate::events::{CoreEvent, EventSink};
use crate::guard;
use crate::log::{Level, LogWriter};
use crate::provider_choice;
use crate::python::rules::worker_deadline;
use crate::python::PythonBridge;
use crate::settings::{provider_label, Settings, SettingsStore};

/// Who is waiting for a sign-in check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInCheck {
    /// A job or chat is about to start and needs the answer now: the check always runs.
    Forced,
    /// The refresh in the background: the check is skipped while another runs, and after a refused
    /// Keychain read until the provider or its key changes.
    Background,
}

pub(crate) struct SignIn {
    auth: Arc<AuthCache>,
    bridge: PythonBridge,
    sink: Arc<dyn EventSink>,
    log: Arc<LogWriter>,
    /// The last answer of each provider, for telling a change from the same answer again.
    known: Mutex<HashMap<String, Value>>,
    wake: Mutex<Wake>,
    woken: Condvar,
    /// How many background checks run.
    checks: AtomicUsize,
    /// Gives the provider of a look: [`active_provider`], which reads the active library's file.
    choose: Box<Choose>,
    /// The libraries whose file a look is reading, each with the settings of the last look that was
    /// asked for meanwhile.
    reading: Mutex<HashMap<String, Option<Settings>>>,
}

type Choose = dyn Fn(&Settings) -> String + Send + Sync;

struct Wake {
    stopped: bool,
    /// Counts the changes of provider or key, so the thread can tell it was asked to look now.
    nudges: u64,
}

impl SignIn {
    pub(crate) fn new(
        auth: Arc<AuthCache>,
        bridge: PythonBridge,
        sink: Arc<dyn EventSink>,
        log: Arc<LogWriter>,
    ) -> SignIn {
        SignIn {
            auth,
            bridge,
            sink,
            log,
            known: Mutex::new(HashMap::new()),
            wake: Mutex::new(Wake {
                stopped: false,
                nudges: 0,
            }),
            woken: Condvar::new(),
            checks: AtomicUsize::new(0),
            choose: Box::new(active_provider),
            reading: Mutex::new(HashMap::new()),
        }
    }

    fn reading(&self) -> MutexGuard<'_, HashMap<String, Option<Settings>>> {
        self.reading.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) -> MutexGuard<'_, Wake> {
        self.wake.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn known(&self) -> MutexGuard<'_, HashMap<String, Value>> {
        self.known.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs one check of `provider`. `None` when a background check was skipped; otherwise the
    /// worker's answer (`{"authenticated": …, "reason": …}`), or the error that kept it from
    /// giving one.
    pub(crate) fn check(
        &self,
        provider: &str,
        how: SignInCheck,
    ) -> Option<Result<Value, ApiError>> {
        let check = match how {
            SignInCheck::Forced => self.auth.check(provider),
            SignInCheck::Background => {
                if self.wake().stopped {
                    return None;
                }
                self.auth.refresh(provider)?
            }
        };
        // A change that came while the check ran asked for a look the check turned away: it is
        // made when the check ends, whichever way it ends.
        let check = check.when_overtaken(|| self.nudge());
        let args = [
            "check-auth".to_string(),
            "--provider".to_string(),
            provider.to_string(),
        ];
        let call = self.bridge.call_json(&args, worker_deadline(&args));
        if call.denied.iter().any(|denied| denied.eq(&provider)) {
            check.keychain_denied();
        }
        match call.result {
            Ok(answer) => {
                // The check has ended when `finish` returns, so a look the refresh makes now is
                // not turned away for a check that is running.
                match check.finish(Instant::now(), answer.clone()) {
                    Finish::Kept | Finish::Unusable => self.note(provider, &answer),
                    // A later check has answered: this answer is the older news. Or something
                    // changed while this check ran: what it saw is not how things are, so nobody
                    // is told of it, and it is not logged or remembered.
                    Finish::Newer | Finish::Dropped => {}
                }
                Some(Ok(answer))
            }
            Err(error) => {
                self.log.log(
                    Level::Debug,
                    "auth",
                    &format!(
                        "the sign-in check of {} could not run: {error}",
                        provider_label(provider)
                    ),
                );
                Some(Err(error))
            }
        }
    }

    /// The forced check a job, a chat or a study plan needs before it starts anything: `Ok` when
    /// `provider` is signed in.
    ///
    /// Errors: `Auth` with v0.6.3's text ([`signed_out_job_message`]) for a provider that is not
    /// signed in, which is any answer that does not say it is, and, as "Arbor worker unavailable:
    /// <why>", for a check that gave no answer (the worker failed, or ran out of time); the text is
    /// logged once. `Busy` when the check was turned away because Arbor is quitting.
    pub(crate) fn require(&self, provider: &str) -> Result<(), ApiError> {
        let message = match self.check(provider, SignInCheck::Forced) {
            Some(Ok(answer)) => {
                let signed_in = answer.get("authenticated").and_then(Value::as_bool) == Some(true);
                if signed_in {
                    return Ok(());
                }
                let reason = answer.get("reason").and_then(Value::as_str).unwrap_or("");
                signed_out_job_message(&provider_label(provider), reason)
            }
            Some(Err(error)) if error.kind == crate::error::ErrorKind::Busy => return Err(error),
            Some(Err(error)) => worker_unavailable_reason(&error.message),
            None => worker_unavailable_reason("The sign-in check gave no answer."),
        };
        // A text that holds no key: the reason is the provider's own words, and the log writer
        // hides any key it knows.
        self.log.log(Level::Warn, "auth", &message);
        Err(ApiError::auth(message))
    }

    /// Tells the window when `answer` is not the one it last had.
    fn note(&self, provider: &str, answer: &Value) {
        let before = {
            let mut known = self.known();
            if known.get(provider) == Some(answer) {
                return;
            }
            known.insert(provider.to_string(), answer.clone())
        };
        let signed_in = |value: &Value| value.get("authenticated").and_then(Value::as_bool);
        if before.as_ref().and_then(signed_in) != signed_in(answer) {
            let state = if signed_in(answer) == Some(true) {
                "signed in"
            } else {
                "not signed in"
            };
            self.log.log(
                Level::Info,
                "auth",
                &format!("{} is {state}", provider_label(provider)),
            );
        }
        self.sink.send(CoreEvent::AuthChanged {
            provider: provider.to_string(),
        });
    }

    /// The provider or its key changed: what was known of the provider's answer is gone, and the
    /// refresh looks again now.
    pub(crate) fn changed(&self, providers: &[&str]) {
        {
            let mut known = self.known();
            for provider in providers {
                known.remove(*provider);
            }
        }
        self.nudge();
    }

    /// Has the refresh look now.
    pub(crate) fn nudge(&self) {
        self.wake().nudges += 1;
        self.woken.notify_all();
    }

    /// Ends the refresh, and every check it starts from now on.
    pub(crate) fn stop(&self) {
        self.wake().stopped = true;
        self.woken.notify_all();
    }

    /// How many background checks have not ended.
    pub(crate) fn checks_running(&self) -> usize {
        self.checks.load(Ordering::SeqCst)
    }

    /// The refresh thread's body: until stopped, look at the active library's provider now, then
    /// wait for `every`, or for a change to look sooner.
    pub(crate) fn refresh_loop(self: &Arc<Self>, settings: &SettingsStore, every: Duration) {
        let mut seen = 0;
        loop {
            if self.wake().stopped {
                return;
            }
            // One round's panic is logged and the next round goes on.
            guard::catch_event(&self.log, "starting a sign-in check", || {
                self.spawn_look(settings.current());
            });
            let end = Instant::now() + every;
            let mut wake = self.wake();
            loop {
                if wake.stopped {
                    return;
                }
                if wake.nudges != seen {
                    seen = wake.nudges;
                    break;
                }
                let Some(left) = end.checked_duration_since(Instant::now()) else {
                    break;
                };
                wake = self
                    .woken
                    .wait_timeout(wake, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
    }

    /// One look at the active library's provider, on a thread of its own: it reads the library's
    /// file for the provider the library names, which the refresh thread must not wait for, and
    /// then checks the provider the choice gives.
    ///
    /// One look at a time reads the file of a library, so a file whose read hangs (a disk that is
    /// gone) keeps one thread and not one more for every round. A look asked for meanwhile is made
    /// by that thread when its read has ended, with the newest settings.
    fn spawn_look(self: &Arc<Self>, settings: Settings) {
        let Some(mut reading) = Reading::begin(self, &settings) else {
            return;
        };
        self.checks.fetch_add(1, Ordering::SeqCst);
        let me = self.clone();
        let spawned = Builder::new()
            .name("arbor-signin-check".into())
            .spawn(move || {
                let _counted = Counted(&me.checks);
                guard::catch_event(&me.log, "checking a provider's sign-in", || {
                    let mut provider = (me.choose)(&settings);
                    while let Some(newer) = reading.end() {
                        provider = (me.choose)(&newer);
                    }
                    me.check(&provider, SignInCheck::Background);
                });
            });
        if let Err(error) = spawned {
            // The closure was dropped with its count.
            self.checks.fetch_sub(1, Ordering::SeqCst);
            self.log.log(
                Level::Warn,
                "auth",
                &format!("could not start a sign-in check: {error}"),
            );
        }
    }
}

/// A look that reads the file of a library. Another may begin when this one has [ended](Self::end)
/// or is dropped, a panic included.
struct Reading {
    signin: Arc<SignIn>,
    root: String,
    ended: bool,
}

impl Reading {
    /// `None` when a look is reading the file of the settings' active library: it is told to look
    /// again with `settings`.
    fn begin(signin: &Arc<SignIn>, settings: &Settings) -> Option<Reading> {
        let root = settings.active_root.clone().unwrap_or_default();
        let mut reading = signin.reading();
        if let Some(asked) = reading.get_mut(&root) {
            *asked = Some(settings.clone());
            return None;
        }
        reading.insert(root.clone(), None);
        drop(reading);
        Some(Reading {
            signin: signin.clone(),
            root,
            ended: false,
        })
    }

    /// The read has ended. The settings to look with again when a look was asked for meanwhile;
    /// `None` when none was, and then this look reads no more.
    fn end(&mut self) -> Option<Settings> {
        let mut reading = self.signin.reading();
        let newer = reading.get_mut(&self.root).and_then(Option::take);
        if newer.is_none() {
            reading.remove(&self.root);
            self.ended = true;
        }
        newer
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        if !self.ended {
            self.signin.reading().remove(&self.root);
        }
    }
}

/// Counts a check down when its thread ends, a panic included.
struct Counted<'a>(&'a AtomicUsize);

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What JavaScript's `String.prototype.trim` strips: the white space of Unicode but U+0085, and
/// the byte order mark.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// v0.6.3's `authCheckWorkerFailureReason`: what the window says of a check that could not be made.
pub(crate) fn worker_unavailable_reason(message: &str) -> String {
    match js_trim(message) {
        "" => "Arbor worker unavailable".to_string(),
        message => format!("Arbor worker unavailable: {message}"),
    }
}

/// v0.6.3's `signedOutJobMessage`: why a job or a chat was not started because `label`'s provider
/// is not signed in.
pub fn signed_out_job_message(label: &str, reason: &str) -> String {
    let reason = js_trim(reason);
    if reason.starts_with("Arbor worker unavailable") {
        reason.to_string()
    } else if reason.is_empty() {
        format!("{label} is not authenticated")
    } else {
        format!("{label} is not authenticated: {reason}")
    }
}

/// The provider of the active library, with the one its own file names: see [`provider_choice`].
fn active_provider(settings: &Settings) -> String {
    match settings.active_root.as_deref() {
        Some(root) => provider_choice::choose(settings, Path::new(root)).provider_id,
        None => effective_provider(settings),
    }
}

/// The provider the settings alone choose for the active library, as a change of settings is told
/// from another. The library's own provider, which sits between the override and the settings' own,
/// is left out: finding it reads the library's file.
pub(crate) fn effective_provider(settings: &Settings) -> String {
    let root = settings.active_root.as_deref().unwrap_or_default();
    provider_choice::choose_with(settings, Path::new(root), None).provider_id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_that_is_not_started_for_a_provider_that_is_signed_out_says_what_v063_said() {
        assert_eq!(
            signed_out_job_message("Grok", "not logged in"),
            "Grok is not authenticated: not logged in"
        );
        assert_eq!(
            signed_out_job_message("Grok", ""),
            "Grok is not authenticated"
        );
        assert_eq!(
            signed_out_job_message("Grok", "   "),
            "Grok is not authenticated"
        );
        // The reason is trimmed as JavaScript trims it: the byte order mark goes, U+0085 stays.
        assert_eq!(
            signed_out_job_message("Grok", "\u{feff} no \t"),
            "Grok is not authenticated: no"
        );
        assert_eq!(
            signed_out_job_message("Grok", "\u{85}"),
            "Grok is not authenticated: \u{85}"
        );
        assert_eq!(
            signed_out_job_message("Codex", "Arbor worker unavailable: worker failed to start"),
            "Arbor worker unavailable: worker failed to start"
        );
    }

    #[test]
    fn a_check_that_could_not_be_made_is_the_worker_unavailable_with_its_message() {
        assert_eq!(
            worker_unavailable_reason("worker failed to start (exit 255): Python"),
            "Arbor worker unavailable: worker failed to start (exit 255): Python"
        );
        assert_eq!(worker_unavailable_reason(""), "Arbor worker unavailable");
        assert_eq!(worker_unavailable_reason(" \n"), "Arbor worker unavailable");
        assert_eq!(
            worker_unavailable_reason("  gone \n"),
            "Arbor worker unavailable: gone"
        );
        // A failed check says the same whatever provider the job was for.
        assert_eq!(
            signed_out_job_message("Codex", &worker_unavailable_reason("gone")),
            "Arbor worker unavailable: gone"
        );
    }

    /// A sign-in whose looks wait in `choose` until the test sends the provider to go on with.
    #[test]
    fn a_read_of_a_librarys_file_that_hangs_keeps_one_thread_and_the_looks_asked_for_become_one() {
        use std::sync::mpsc::channel;
        struct Nobody;
        impl EventSink for Nobody {
            fn send(&self, _: CoreEvent) {}
        }
        const LIMIT: Duration = Duration::from_secs(30);
        let scratch = tempfile::tempdir().unwrap();
        let bridge = PythonBridge::for_test(scratch.path())
            .with_worker_command(scratch.path().join("no-such-program"), Vec::new())
            .without_serve();
        let log = LogWriter::with_output(
            Err(std::io::ErrorKind::Unsupported.into()),
            "none",
            Level::Error,
            Arc::new(crate::clock::SystemClock),
            Box::new(|_: &str| {}),
        );
        let mut signin = SignIn::new(Arc::new(AuthCache::new()), bridge, Arc::new(Nobody), log);
        let (read, reads) = channel();
        let (go, goes) = channel::<()>();
        let goes = Mutex::new(goes);
        signin.choose = Box::new(move |settings| {
            let root = settings.active_root.clone().unwrap();
            let _ = read.send((root.clone(), settings.provider_id.clone()));
            if root == "slow" {
                let _ = goes.lock().unwrap().recv_timeout(LIMIT);
            }
            settings.provider_id.clone()
        });
        let signin = Arc::new(signin);
        let look = |root: &str, provider: &str| {
            signin.spawn_look(Settings {
                active_root: Some(root.into()),
                provider_id: provider.into(),
                ..Settings::default()
            })
        };
        let next = || reads.recv_timeout(LIMIT).unwrap();
        let ended = || {
            let end = Instant::now() + LIMIT;
            while signin.checks_running() > 0 {
                assert!(Instant::now() < end, "a look did not end");
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        look("slow", "codex");
        assert_eq!(next(), ("slow".into(), "codex".into()));
        for provider in ["grok", "ollama", "claude"] {
            look("slow", provider);
            assert_eq!(signin.checks_running(), 1);
        }
        // Another library is looked at meanwhile.
        look("other", "codex");
        assert_eq!(next(), ("other".into(), "codex".into()));
        // The read ends: one more is made, with the settings asked for last.
        go.send(()).unwrap();
        assert_eq!(next(), ("slow".into(), "claude".into()));
        go.send(()).unwrap();
        ended();
        assert!(reads.try_recv().is_err());
        // And the library can be looked at again.
        go.send(()).unwrap();
        look("slow", "grok");
        assert_eq!(next(), ("slow".into(), "grok".into()));
        ended();
    }
}
