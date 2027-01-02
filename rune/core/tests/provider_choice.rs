//! Which provider a library's work runs with: the settings' override for the library, then the
//! provider the shared library names, then the settings' own; and the sign-in refresh, which looks
//! at the same one.

mod common;
mod core_support;

use std::fs;
use std::path::Path;
use std::time::Duration;

use arbor_core::provider_choice::{choose, choose_with, ProviderSource};
use arbor_core::role::{library_provider, LibraryProvider};
use arbor_core::{ProviderOverride, Settings};
use common::library_in;
use common::Scratch;
use core_support::{until, Setup, WAIT};
use serde_json::{json, Map};

fn settings(provider: &str, model: Option<&str>, overrides: Vec<ProviderOverride>) -> Settings {
    Settings {
        provider_id: provider.to_string(),
        model_id: model.map(str::to_string),
        provider_overrides: overrides,
        ..Settings::default()
    }
}

fn over(path: &Path, provider: &str, model: Option<&str>) -> ProviderOverride {
    ProviderOverride {
        path: path.to_string_lossy().into_owned(),
        provider_id: provider.to_string(),
        model_id: model.map(str::to_string),
        extra: Map::new(),
    }
}

/// The text of a library file that names `provider`, or none.
fn library_file(provider: Option<(&str, &str)>) -> String {
    let mut doc = json!({
        "name": "S",
        "created_by": "o@x.org",
        "members": [{"email": "o@x.org", "role": "owner"}],
    });
    if let Some((id, model)) = provider {
        doc["provider"] = json!({"id": id, "model": model});
    }
    doc.to_string()
}

fn put(root: &Path, text: Option<&str>) {
    let file = root.join(".arbor/library.json");
    match text {
        Some(text) => {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        None => {
            let _ = fs::remove_file(file);
        }
    }
}

#[test]
fn the_choice_is_the_override_then_the_librarys_provider_then_the_settings_each_missing_empty_or_unreadable(
) {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "lib");
    let elsewhere = library_in(&scratch, "other");
    let named = library_file(Some(("ollama", "llama")));
    // What the library file says, as each row of the table puts it there.
    let libraries: [(&str, Option<String>); 6] = [
        ("named", Some(named.clone())),
        ("no file", None),
        ("names none", Some(library_file(None))),
        ("unreadable", Some("{".to_string())),
        (
            "refused by the worker",
            Some(library_file(Some(("Bad Id", "m")))),
        ),
        (
            "not a provider Arbor has",
            Some(library_file(Some(("mystery", "m")))),
        ),
    ];
    // (override, the library's file, the settings' provider) and what they choose.
    type Row = (
        Option<(&'static str, Option<&'static str>)>,
        usize,
        &'static str,
        &'static str,
        Option<&'static str>,
        ProviderSource,
    );
    let rows: [Row; 12] = [
        // The override wins over everything.
        (
            Some(("fake", Some("t"))),
            0,
            "grok",
            "fake",
            Some("t"),
            ProviderSource::Override,
        ),
        (
            Some(("fake", None)),
            0,
            "grok",
            "fake",
            None,
            ProviderSource::Override,
        ),
        // An override with no provider is passed over.
        (
            Some(("  ", Some("t"))),
            0,
            "grok",
            "ollama",
            Some("llama"),
            ProviderSource::Library,
        ),
        // No override: the library's provider, with its model.
        (
            None,
            0,
            "grok",
            "ollama",
            Some("llama"),
            ProviderSource::Library,
        ),
        (
            None,
            5,
            "grok",
            "mystery",
            Some("m"),
            ProviderSource::Library,
        ),
        // Nothing in the library that can be used: the settings.
        (
            None,
            1,
            "grok",
            "grok",
            Some("sm"),
            ProviderSource::Settings,
        ),
        (
            None,
            2,
            "grok",
            "grok",
            Some("sm"),
            ProviderSource::Settings,
        ),
        (
            None,
            3,
            "grok",
            "grok",
            Some("sm"),
            ProviderSource::Settings,
        ),
        (
            None,
            4,
            "grok",
            "grok",
            Some("sm"),
            ProviderSource::Settings,
        ),
        // The settings' own provider empty: the default.
        (None, 1, "", "codex", Some("sm"), ProviderSource::Settings),
        (
            None,
            1,
            "  claude ",
            "claude",
            Some("sm"),
            ProviderSource::Settings,
        ),
        // An override of another library does not count.
        (
            Some(("@other", Some("t"))),
            0,
            "grok",
            "ollama",
            Some("llama"),
            ProviderSource::Library,
        ),
    ];
    for (given, library, provider, id, model, source) in rows {
        put(&root, libraries[library].1.as_deref());
        let overrides = match given {
            Some(("@other", model)) => vec![over(&elsewhere, "fake", model)],
            Some((id, model)) => vec![over(&root, id, model)],
            None => Vec::new(),
        };
        let chosen = choose(&settings(provider, Some("sm"), overrides), &root);
        let label = format!("{given:?} / {} / {provider:?}", libraries[library].0);
        assert_eq!(chosen.provider_id, id, "{label}");
        assert_eq!(chosen.model_id.as_deref(), model, "{label}");
        assert_eq!(chosen.source, source, "{label}");
    }
}

#[test]
fn an_override_is_found_whatever_way_its_path_is_written_and_the_file_is_not_read_when_it_decides()
{
    let scratch = Scratch::new();
    let root = library_in(&scratch, "lib");
    for written in [
        format!("{}/", root.display()),
        format!("{}/.", root.display()),
        root.display().to_string(),
    ] {
        let one = ProviderOverride {
            path: written.clone(),
            provider_id: "fake".into(),
            model_id: None,
            extra: Map::new(),
        };
        let chosen = choose_with(&settings("grok", None, vec![one]), &root, None);
        assert_eq!(chosen.source, ProviderSource::Override, "{written}");
    }
    // A library file that would be refused is never opened when the override decides: it gives
    // the same answer as no file.
    put(&root, Some("{"));
    let chosen = choose(
        &settings("grok", None, vec![over(&root, "fake", None)]),
        &root,
    );
    assert_eq!(chosen.provider_id, "fake");
}

#[test]
fn the_librarys_provider_is_what_the_worker_accepts_stripped_and_nothing_else() {
    let scratch = Scratch::new();
    let root = library_in(&scratch, "lib");
    put(&root, Some(&library_file(Some(("  claude ", " sonnet ")))));
    assert_eq!(
        library_provider(&root),
        Some(LibraryProvider {
            id: "claude".into(),
            model: "sonnet".into()
        })
    );
    // Extra keys on the provider, a model with a line break, a credential: all refused.
    for text in [
        r#"{"name":"S","created_by":"o","members":[{"email":"o","role":"owner"}],"provider":{"id":"claude","model":"m","x":1}}"#,
        r#"{"name":"S","created_by":"o","members":[{"email":"o","role":"owner"}],"provider":{"id":"claude","model":"a\nb"}}"#,
        r#"{"name":"S","created_by":"o","members":[{"email":"o","role":"owner"}],"provider":{"id":"claude","model":"m","apikey":"k"}}"#,
        r#"{"name":"S","created_by":"o","members":[],"provider":{"id":"claude","model":"m"}}"#,
    ] {
        put(&root, Some(text));
        assert_eq!(library_provider(&root), None, "{text}");
    }
}

fn library_run(provider: &str, every: Duration) -> (core_support::Running, std::path::PathBuf) {
    let (setup, root) = Setup::new().with_library("bio", true);
    put(&root, Some(&library_file(Some((provider, "m")))));
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "codex".to_string();
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(every);
    (setup.start(), root)
}

fn asked(run: &core_support::Running, provider: &str) -> usize {
    run.calls_to("check-auth")
        .iter()
        .filter(|call| call.contains(&format!("--provider {provider}")))
        .count()
}

#[test]
fn the_refresh_looks_at_the_librarys_provider_and_not_the_settings_when_the_library_names_one() {
    let (run, _root) = library_run("claude", Duration::from_millis(40));
    assert!(until(WAIT, || asked(&run, "claude") >= 2));
    assert_eq!(asked(&run, "codex"), 0, "{:?}", run.calls());
}

#[test]
fn a_change_of_the_librarys_provider_is_looked_at_at_once_when_core_is_told_and_otherwise_at_the_next_tick(
) {
    // The refresh would look again in an hour: only the call can make it look sooner.
    let (run, root) = library_run("claude", Duration::from_secs(3600));
    assert!(until(WAIT, || asked(&run, "claude") == 1));
    put(&root, Some(&library_file(Some(("grok", "m")))));
    assert_eq!(asked(&run, "grok"), 0);
    run.core.library_provider_changed();
    assert!(
        until(WAIT, || asked(&run, "grok") == 1),
        "{:?}",
        run.calls()
    );

    // Next tick: the same change with no call, looked at by a refresh that comes round.
    let (run, root) = library_run("claude", Duration::from_millis(60));
    assert!(until(WAIT, || asked(&run, "claude") >= 1));
    put(&root, Some(&library_file(Some(("grok", "m")))));
    assert!(
        until(WAIT, || asked(&run, "grok") >= 1),
        "{:?}",
        run.calls()
    );
}

#[test]
fn switching_to_a_library_that_names_a_provider_is_looked_at_at_once() {
    let (setup, first) = Setup::new().with_library("one", true);
    let second = library_in(&setup.scratch, "two");
    put(&second, Some(&library_file(Some(("grok", "m")))));
    let mut settings = setup.settings.clone().unwrap();
    settings.provider_id = "codex".to_string();
    core_support::list(&mut settings, &second, false);
    let mut setup = setup.with_settings(settings);
    setup.auth_refresh = Some(Duration::from_secs(3600));
    let run = setup.start();
    assert!(until(WAIT, || asked(&run, "codex") == 1));
    let _ = first;
    core_support::switch_to(&run.core, &second).unwrap();
    assert!(
        until(WAIT, || asked(&run, "grok") == 1),
        "{:?}",
        run.calls()
    );
}

#[test]
fn an_override_that_hides_the_librarys_provider_or_no_longer_does_is_looked_at_at_once() {
    // The settings' own provider is codex, and so is the override's: only the library's file says
    // that the choice moves.
    let (run, root) = library_run("claude", Duration::from_secs(3600));
    assert!(until(WAIT, || asked(&run, "claude") == 1));
    assert_eq!(asked(&run, "codex"), 0);
    core_support::edit(&run.core, |settings| {
        settings
            .provider_overrides
            .push(over(&root, "codex", Some("m")))
    })
    .unwrap();
    assert!(
        until(WAIT, || asked(&run, "codex") == 1),
        "{:?}",
        run.calls()
    );
    core_support::edit(&run.core, |settings| settings.provider_overrides.clear()).unwrap();
    assert!(
        until(WAIT, || asked(&run, "claude") == 2),
        "{:?}",
        run.calls()
    );
}
