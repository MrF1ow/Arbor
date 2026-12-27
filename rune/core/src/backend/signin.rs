//! The sign-in status of the active provider, kept fresh in the background.
//!
//! One thread looks at the provider the active library uses once at start, then every
//! [`Timings::auth_refresh`](crate::Timings), and at once after the provider or its key changes.
//! It does not do the check itself: each check runs on a thread of its own, so one that hangs
//! (a provider's tool waiting for a login) holds up neither the next look, nor a change to
//! another provider, nor [`SignIn::stop`].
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
use crate::python::rules::worker_deadline;
use crate::python::PythonBridge;
use crate::settings::{provider_label, Settings, SettingsStore, DEFAULT_PROVIDER_ID};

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
}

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
        }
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
                let provider = effective_provider(&settings.current());
                self.spawn_check(provider);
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

    /// One background check, on a thread of its own.
    fn spawn_check(self: &Arc<Self>, provider: String) {
        self.checks.fetch_add(1, Ordering::SeqCst);
        let me = self.clone();
        let spawned = Builder::new()
            .name("arbor-signin-check".into())
            .spawn(move || {
                let _counted = Counted(&me.checks);
                guard::catch_event(&me.log, "checking a provider's sign-in", || {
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

/// Counts a check down when its thread ends, a panic included.
struct Counted<'a>(&'a AtomicUsize);

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The provider the active library uses, as a check wants it: the library's override of it in the
/// settings when it has one, else the settings' own provider; trimmed, and the default when empty.
/// v0.6.3 puts the library's own provider between the two; this does not read that one yet, and a
/// later change adds it.
pub(crate) fn effective_provider(settings: &Settings) -> String {
    let id = override_of(settings, settings.active_root.as_deref())
        .unwrap_or(settings.provider_id.as_str())
        .trim();
    if id.is_empty() {
        DEFAULT_PROVIDER_ID.to_string()
    } else {
        id.to_string()
    }
}

/// The provider the settings override for the library at `root`, if they do.
pub(crate) fn override_of<'a>(settings: &'a Settings, root: Option<&str>) -> Option<&'a str> {
    let root = root?;
    settings
        .provider_overrides
        .iter()
        .find(|entry| entry.path == root)
        .map(|entry| entry.provider_id.as_str())
}
