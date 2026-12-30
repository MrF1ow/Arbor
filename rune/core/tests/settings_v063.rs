//! Every `settings.json` a save of this crate writes still parses under v0.6.3's own settings
//! types (`tests/fixtures/settings_v063_types.rs`). v0.6.3 reads the file with strict types and
//! falls back to its defaults when it can't, and its next save then writes the defaults over every
//! library, so a file that only this crate can read would lose a user's libraries the day they
//! open the older build again.

mod common;

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;

use arbor_core::settings::ProviderOverride;
use arbor_core::{
    Appearance, KnowledgeKind, KnowledgeRootEntry, Level, LogWriter, SaveSettingsArgs, Settings,
    SettingsStore,
};
use serde_json::Map;

use common::{fixed_clock, Scratch};

#[path = "fixtures/settings_v063_types.rs"]
mod v063;

/// v0.6.3's own shape, with keys no build knows yet at several depths.
const FIXTURE: &str = include_str!("fixtures/settings-v063.json");

/// One app's settings folder in a scratch folder, and a store on it.
struct Home {
    scratch: Scratch,
    store: SettingsStore,
}

impl Home {
    fn new(text: Option<&str>) -> Home {
        let scratch = Scratch::new();
        let log = LogWriter::open(&scratch.dirs(), Level::Info, fixed_clock());
        let store = SettingsStore::new(&scratch.dirs(), log);
        let home = Home { scratch, store };
        if let Some(text) = text {
            fs::create_dir_all(home.scratch.dirs().config()).unwrap();
            fs::write(home.file(), text).unwrap();
        }
        home
    }

    fn file(&self) -> PathBuf {
        self.scratch.dirs().config().join("settings.json")
    }

    /// Loads, changes and saves, as a screen does.
    fn save(&self, edit: impl FnOnce(&mut Settings)) {
        let loaded = self.store.current();
        let mut edited = loaded.clone();
        edit(&mut edited);
        self.store
            .save(&SaveSettingsArgs { loaded, edited }, |_| {})
            .expect("the save");
    }

    /// What v0.6.3 makes of the file now. A file it can't parse is a reset to its defaults there.
    fn v063(&self, what: &str) -> v063::Settings {
        let text = fs::read_to_string(self.file()).unwrap();
        serde_json::from_str(&text).unwrap_or_else(|error| {
            panic!("{what}: v0.6.3 can't parse the file ({error}); it would run on its defaults:\n{text}")
        })
    }

    /// Saves one edit and checks the file it leaves.
    fn saves(&self, what: &str, edit: impl FnOnce(&mut Settings)) {
        self.save(edit);
        self.v063(what);
    }
}

fn library(path: &str) -> KnowledgeRootEntry {
    KnowledgeRootEntry {
        path: path.into(),
        kind: KnowledgeKind::Shared,
        name: "Notes".into(),
        worker_id: None,
        extra: Map::new(),
    }
}

fn provider_for(path: &str, provider_id: &str) -> ProviderOverride {
    ProviderOverride {
        path: path.into(),
        provider_id: provider_id.into(),
        model_id: None,
        extra: Map::new(),
    }
}

#[test]
fn every_edit_a_screen_can_save_leaves_a_file_v063_reads() {
    let home = Home::new(Some(FIXTURE));
    home.v063("the file as v0.6.3 wrote it");
    home.saves("a model", |s| s.model_id = Some("model-2".into()));
    home.saves("no model", |s| s.model_id = None);
    home.saves("a provider", |s| s.provider_id = "claude".into());
    home.saves("the appearance", |s| s.appearance = Appearance::Light);
    home.saves("an address", |s| {
        s.ollama_base_url = Some("http://example.test".into())
    });
    home.saves("no address", |s| s.ollama_base_url = None);
    home.saves("the number of jobs", |s| s.max_running_jobs = 6);
    home.saves("a library added", |s| {
        s.knowledge_roots.push(library("/srv/example/New"))
    });
    home.saves("the active library", |s| {
        s.active_root = Some("/srv/example/New".into())
    });
    home.saves("a provider for a library", |s| {
        s.provider_overrides
            .push(provider_for("/srv/example/New", "grok"))
    });
    home.saves("a library removed", |s| {
        s.knowledge_roots
            .retain(|e| e.path != "/srv/example/Knowledge")
    });
    home.saves("every library removed", |s| {
        s.knowledge_roots.clear();
        s.active_root = None;
    });
    home.saves("a library added again", |s| {
        s.knowledge_roots.push(library("/srv/example/Again"))
    });

    let kept = home.v063("the end");
    assert_eq!(kept.knowledge_roots.len(), 1);
    assert_eq!(kept.knowledge_roots[0].path, "/srv/example/Again");
    assert_eq!(kept.provider_id, "claude");
    assert_eq!(kept.max_running_jobs, 6);
}

#[test]
fn a_first_save_and_a_save_over_an_old_or_a_broken_file_leave_a_file_v063_reads() {
    let first = Home::new(None);
    first.saves("a first save", |s| {
        s.knowledge_roots.push(library("/srv/a"))
    });

    let old = Home::new(Some(r#"{"knowledge_root":"/srv/old","model_id":"x"}"#));
    old.saves("an old file, a model", |s| s.model_id = Some("y".into()));
    old.saves("an old file, a library", |s| {
        s.knowledge_roots.push(library("/srv/other"))
    });

    let broken = Home::new(Some("{not json"));
    broken.saves("over a file that is not JSON", |s| {
        s.model_id = Some("y".into())
    });
}

#[test]
fn values_v063_reads_in_its_own_way_stay_a_file_it_reads_after_a_save() {
    let files = [
        (
            "a number of jobs out of range",
            r#"{"max_running_jobs":300,"knowledge_roots":[{"path":"/p","name":"p","kind":"weird"}]}"#,
        ),
        (
            "a negative number of jobs",
            r#"{"max_running_jobs":-4,"knowledge_roots":[{"path":"/p","name":"p","kind":null}]}"#,
        ),
        (
            "no kind and no model",
            r#"{"knowledge_roots":[{"path":"/p","name":"p"}],"provider_overrides":[{"path":"/p","provider_id":"x"}]}"#,
        ),
    ];
    for (what, text) in files {
        let home = Home::new(Some(text));
        home.v063(what);
        home.saves(&format!("{what}: a model"), |s| {
            s.model_id = Some("y".into())
        });
        home.saves(&format!("{what}: a library"), |s| {
            s.knowledge_roots.push(library("/q"))
        });
        home.saves(&format!("{what}: the number of jobs"), |s| {
            s.max_running_jobs = 2
        });
        home.saves(&format!("{what}: no provider for a library"), |s| {
            s.provider_overrides.clear()
        });
    }
}

/// The check can fail: v0.6.3's types refuse files that break its strict reading, and `v063`
/// panics on one, so a save that wrote such a file would fail the tests above.
#[test]
fn the_check_fails_on_a_file_v063_would_not_read() {
    let broken = [
        r#"{"provider_id":null}"#,
        r#"{"appearance":"sepia"}"#,
        r#"{"knowledge_roots":[{"path":"/p"}]}"#,
    ];
    for text in broken {
        assert!(
            serde_json::from_str::<v063::Settings>(text).is_err(),
            "{text} should not parse under v0.6.3's types"
        );
        let home = Home::new(Some(text));
        let caught = catch_unwind(AssertUnwindSafe(|| home.v063("a planted file")));
        assert!(caught.is_err(), "{text}");
    }
    let readable = Home::new(Some(FIXTURE));
    assert!(catch_unwind(AssertUnwindSafe(|| readable.v063("a good file"))).is_ok());
}
