//! What reading and saving do to the files: `settings.json` and the two copies beside it.

mod common;

use std::fs;
use std::io;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use arbor_core::log::LogOutput;
use arbor_core::{
    ErrorKind, KnowledgeKind, KnowledgeRootEntry, Level, LogWriter, SaveSettingsArgs, Settings,
    SettingsStore,
};
use serde_json::{json, Map, Value};

use common::{fixed_clock, Scratch};

/// v0.6.3's own shape, with keys no build knows yet at several depths.
const FIXTURE: &str = include_str!("fixtures/settings-v063.json");

/// What v0.6.3 writes for its default settings.
const V063_DEFAULTS: &str = r#"{
  "knowledge_root": null,
  "knowledge_roots": [],
  "active_root": null,
  "model_id": null,
  "provider_id": "codex",
  "appearance": "system",
  "ollama_base_url": null,
  "lmstudio_base_url": null,
  "openai_base_url": null,
  "anthropic_base_url": null,
  "skill_index_source": "",
  "skill_index_ref": "",
  "skill_grants": [],
  "provider_overrides": [],
  "workers": [],
  "max_running_jobs": 3
}"#;

type Set = fn(&mut Settings, String);

/// One app's settings folder in a scratch folder, and a store on it.
struct Home {
    scratch: Scratch,
    store: SettingsStore,
}

impl Home {
    fn new() -> Home {
        let scratch = Scratch::new();
        let log = LogWriter::open(&scratch.dirs(), Level::Info, fixed_clock());
        let store = SettingsStore::new(&scratch.dirs(), log);
        Home { scratch, store }
    }

    fn with(text: &str) -> Home {
        let home = Home::new();
        home.put(text);
        home
    }

    fn file(&self) -> PathBuf {
        self.scratch.dirs().config().join("settings.json")
    }

    fn beside(&self, name: &str) -> PathBuf {
        self.scratch.dirs().config().join(name)
    }

    fn before_rune(&self) -> PathBuf {
        self.beside("settings.json.before-rune")
    }

    fn bad(&self) -> PathBuf {
        self.beside("settings.json.bad")
    }

    fn put(&self, text: &str) {
        fs::create_dir_all(self.scratch.dirs().config()).unwrap();
        fs::write(self.file(), text).unwrap();
    }

    fn text(&self) -> String {
        common::read(&self.file())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.text()).unwrap()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.scratch.log_path()).unwrap_or_default()
    }

    /// Every name in the settings folder, so a temp file left behind shows.
    fn names(&self) -> Vec<String> {
        names(self.scratch.dirs().config())
    }

    /// Loads, changes and saves, as a screen does.
    fn save(&self, edit: impl FnOnce(&mut Settings)) -> Settings {
        let args = self.args(edit);
        self.store.save(&args, |_| {}).expect("the save").settings
    }

    fn args(&self, edit: impl FnOnce(&mut Settings)) -> SaveSettingsArgs {
        args(&self.store, edit)
    }
}

fn args(store: &SettingsStore, edit: impl FnOnce(&mut Settings)) -> SaveSettingsArgs {
    let loaded = store.current();
    let mut edited = loaded.clone();
    edit(&mut edited);
    SaveSettingsArgs { loaded, edited }
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn library(path: &str) -> KnowledgeRootEntry {
    KnowledgeRootEntry {
        path: path.to_string(),
        kind: KnowledgeKind::Personal,
        name: path.trim_start_matches('/').to_string(),
        worker_id: None,
        extra: Map::new(),
    }
}

fn model(name: &str) -> impl FnOnce(&mut Settings) + '_ {
    move |s| s.model_id = Some(name.to_string())
}

// ---- no file yet

#[test]
fn with_no_file_the_app_reads_the_defaults_and_the_first_save_makes_the_folder_and_the_file() {
    let home = Home::new();
    assert_eq!(home.store.get().unwrap(), Settings::default());
    assert!(
        !home.scratch.dirs().config().exists(),
        "reading made nothing"
    );

    home.save(|_| {});
    assert_eq!(home.text(), V063_DEFAULTS);
    assert_eq!(mode(&home.file()), 0o600);
    assert_eq!(home.names(), ["settings.json"], "no copy, no temp file");
}

#[test]
fn the_first_save_writes_the_defaults_plus_the_edit() {
    let home = Home::new();
    home.save(model("m"));
    assert_eq!(
        home.text(),
        V063_DEFAULTS.replace(r#""model_id": null"#, r#""model_id": "m""#)
    );
}

// ---- what a save keeps

#[test]
fn a_save_that_changes_nothing_leaves_the_fixture_byte_for_byte() {
    let home = Home::with(FIXTURE);
    home.save(|_| {});
    assert_eq!(home.text(), FIXTURE);
}

#[test]
fn a_save_changes_the_edited_field_and_not_a_byte_else() {
    let home = Home::with(FIXTURE);
    home.save(model("another-model"));
    assert_eq!(
        home.text(),
        FIXTURE.replace(r#""example-model""#, r#""another-model""#)
    );
}

#[test]
fn editing_the_libraries_keeps_every_unknown_value_and_its_place() {
    let home = Home::with(FIXTURE);
    let saved = home.save(|s| s.knowledge_roots.push(library("/srv/example/New")));
    assert_eq!(saved.knowledge_roots.len(), 3);

    let mut want: Value = serde_json::from_str(FIXTURE).unwrap();
    want["knowledge_roots"].as_array_mut().unwrap().push(json!({
        "path": "/srv/example/New",
        "kind": "personal",
        "name": "srv/example/New",
        "worker_id": null,
    }));
    assert_eq!(home.json(), want);
    let keys = |v: &Value| -> Vec<String> { v.as_object().unwrap().keys().cloned().collect() };
    let got = home.json();
    assert_eq!(keys(&got), keys(&want));
    assert_eq!(
        keys(&got["knowledge_roots"][1]),
        keys(&want["knowledge_roots"][1])
    );
    // Everything outside the edited list is the file's own text, numbers included.
    let text = home.text();
    let after_the_list = |t: &str| t[t.find(r#""active_root""#).unwrap()..].to_string();
    assert_eq!(after_the_list(&text), after_the_list(FIXTURE));
}

#[test]
fn a_change_the_other_app_made_since_the_load_survives() {
    let home = Home::with(r#"{"model_id":"old","appearance":"light","later":1}"#);
    let args = home.args(model("mine"));
    home.put(r#"{"model_id":"old","appearance":"dark","later":2,"workers":[1]}"#);
    let saved = home.store.save(&args, |_| {}).unwrap().settings;
    assert_eq!(
        home.json(),
        json!({"model_id":"mine","appearance":"dark","later":2,"workers":[1]})
    );
    assert_eq!(saved.appearance, arbor_core::Appearance::Dark);
    assert_eq!(home.store.get().unwrap(), saved, "the cache has the merge");
}

#[test]
fn on_the_same_field_the_edit_wins() {
    let home = Home::with(r#"{"model_id":"old"}"#);
    let args = home.args(model("mine"));
    home.put(r#"{"model_id":"theirs"}"#);
    home.store.save(&args, |_| {}).unwrap();
    assert_eq!(home.json(), json!({"model_id":"mine"}));
}

#[test]
fn clearing_a_field_writes_null() {
    let home = Home::with(r#"{"model_id":"old"}"#);
    home.save(|s| s.model_id = None);
    assert_eq!(home.json(), json!({"model_id":null}));
}

#[test]
fn what_normalising_changes_is_not_written_unless_it_was_edited() {
    let file = r#"{
  "knowledge_roots": [
    { "path": "/a", "name": "a", "worker_id": "local" },
    { "path": "/a", "name": "again" }
  ],
  "active_root": "/gone",
  "provider_overrides": [ { "path": " /a ", "provider_id": " grok " } ],
  "max_running_jobs": 9,
  "model_id": "old"
}"#;
    let home = Home::with(file);
    assert_eq!(home.store.get().unwrap().max_running_jobs, 6);
    home.save(model("new"));
    assert_eq!(home.text(), pretty_with(file, "model_id", json!("new")));
}

/// `file` as a save writes it, with one key changed: top-level values keep their own text.
fn pretty_with(file: &str, key: &str, value: Value) -> String {
    let entries: Vec<(String, Box<serde_json::value::RawValue>)> = entries(file);
    let lines: Vec<String> = entries
        .iter()
        .map(|(k, v)| {
            let v = if k == key {
                value.to_string()
            } else {
                v.get().to_string()
            };
            format!("  \"{k}\": {v}")
        })
        .collect();
    format!("{{\n{}\n}}", lines.join(",\n"))
}

fn entries(file: &str) -> Vec<(String, Box<serde_json::value::RawValue>)> {
    let map: std::collections::HashMap<String, Box<serde_json::value::RawValue>> =
        serde_json::from_str(file).unwrap();
    let mut entries: Vec<_> = map.into_iter().collect();
    entries.sort_by_key(|(k, _)| file.find(&format!("\"{k}\":")));
    entries
}

#[test]
fn a_legacy_file_with_one_root_keeps_its_shape_until_the_libraries_are_edited() {
    let home = Home::with(r#"{"knowledge_root":"/k"}"#);
    home.save(model("m"));
    assert_eq!(home.json(), json!({"knowledge_root":"/k","model_id":"m"}));
    home.save(|s| s.knowledge_roots.push(library("/two")));
    let got = home.store.get().unwrap();
    let paths: Vec<&str> = got
        .knowledge_roots
        .iter()
        .map(|e| e.path.as_str())
        .collect();
    assert_eq!(paths, ["/k", "/two"]);
    assert_eq!(got.active_root.as_deref(), Some("/k"));
}

#[test]
fn an_edit_is_normalised_as_the_tauri_app_saves_it() {
    let home = Home::with(
        r#"{"knowledge_roots":[{"path":"/a","name":"a"},{"path":"/b","name":"b"}],"active_root":"/a","knowledge_root":"/a"}"#,
    );
    home.save(|s| s.knowledge_roots.retain(|e| e.path != "/a"));
    let file = home.json();
    assert_eq!(file["active_root"], "/b");
    assert_eq!(file["knowledge_root"], "/b");
    assert_eq!(file["knowledge_roots"].as_array().unwrap().len(), 1);
}

#[test]
fn a_bad_value_stays_as_written_until_that_field_is_edited() {
    let file = r#"{"provider_id":5,"appearance":"sepia","max_running_jobs":"many","model_id":[1],"knowledge_roots":7}"#;
    let home = Home::with(file);
    home.save(|s| s.ollama_base_url = Some("http://o".into()));
    let got = home.json();
    assert_eq!(got["provider_id"], json!(5));
    assert_eq!(got["appearance"], json!("sepia"));
    assert_eq!(got["max_running_jobs"], json!("many"));
    assert_eq!(got["model_id"], json!([1]));
    assert_eq!(got["knowledge_roots"], json!(7));
    assert!(!home.bad().exists(), "a bad field is no corrupt file");

    home.save(|s| {
        s.appearance = arbor_core::Appearance::Light;
        s.max_running_jobs = 2;
    });
    let got = home.json();
    assert_eq!(got["appearance"], json!("light"));
    assert_eq!(got["max_running_jobs"], json!(2));
    assert_eq!(got["provider_id"], json!(5));
}

#[test]
fn objects_merge_key_by_key_arrays_are_replaced_and_removed_keys_go() {
    let home = Home::with(
        r#"{"first":0,"nested":{"keep":1,"change":1,"drop":1,"deep":{"a":1,"b":1}},"list":[1,2],"gone":true,"last":0}"#,
    );
    let args = home.args(|s| {
        s.extra["nested"] = json!({"keep":1,"change":2,"deep":{"a":2,"b":1},"added":3});
        s.extra["list"] = json!([3]);
        s.extra.shift_remove("gone");
        s.extra.insert("new".into(), json!({"x":1}));
    });
    // Changed under us, in keys the edit leaves alone.
    home.put(
        r#"{"first":0,"nested":{"keep":7,"change":1,"drop":1,"deep":{"a":1,"b":7},"theirs":7},"list":[1,2],"gone":true,"last":0}"#,
    );
    home.store.save(&args, |_| {}).unwrap();
    assert_eq!(
        serde_json::to_string(&home.json()).unwrap(),
        r#"{"first":0,"nested":{"keep":7,"change":2,"deep":{"a":2,"b":7},"theirs":7,"added":3},"list":[3],"last":0,"new":{"x":1}}"#
    );
}

#[test]
fn a_repeated_key_is_written_once_with_its_last_value_in_its_first_place() {
    let home = Home::with(r#"{"later":1,"model_id":"a","later":2,"nested":{"k":1,"k":2}}"#);
    home.save(model("b"));
    assert_eq!(
        serde_json::to_string(&home.json()).unwrap(),
        r#"{"later":2,"model_id":"b","nested":{"k":2}}"#
    );
    assert_eq!(home.text().matches(r#""later""#).count(), 1);
    assert_eq!(home.text().matches(r#""k""#).count(), 1);
}

#[test]
fn settings_a_caller_did_not_normalise_are_compared_as_normalised() {
    let file = r#"{"max_running_jobs":9,"model_id":"a"}"#;
    let home = Home::with(file);
    let loaded = Settings {
        max_running_jobs: 9,
        model_id: Some("a".into()),
        ..Settings::default()
    };
    let edited = Settings {
        model_id: Some("b".into()),
        ..loaded.clone()
    };
    home.store
        .save(&SaveSettingsArgs { loaded, edited }, |_| {})
        .unwrap();
    assert_eq!(home.json(), json!({"max_running_jobs":9,"model_id":"b"}));
}

#[test]
fn an_object_edit_where_the_file_no_longer_has_an_object_writes_the_edited_one() {
    let home = Home::with(r#"{"nested":{"a":1,"b":1}}"#);
    let args = home.args(|s| s.extra["nested"] = json!({"a":2,"b":1}));
    home.put(r#"{"nested":"text now"}"#);
    home.store.save(&args, |_| {}).unwrap();
    assert_eq!(home.json(), json!({"nested":{"a":2,"b":1}}));
}

// ---- the cache

#[test]
fn a_changed_file_is_read_again() {
    let home = Home::with(r#"{"model_id":"a"}"#);
    assert_eq!(home.store.get().unwrap().model_id.as_deref(), Some("a"));
    home.put(r#"{"model_id":"longer"}"#);
    assert_eq!(
        home.store.get().unwrap().model_id.as_deref(),
        Some("longer")
    );
    fs::remove_file(home.file()).unwrap();
    assert_eq!(home.store.get().unwrap(), Settings::default());
}

#[test]
fn a_same_size_replacement_with_the_same_modified_time_is_still_seen() {
    let home = Home::with(r#"{"model_id":"a"}"#);
    let when = fs::metadata(home.file()).unwrap().modified().unwrap();
    assert_eq!(home.store.get().unwrap().model_id.as_deref(), Some("a"));
    let next = home.beside("next");
    fs::write(&next, r#"{"model_id":"b"}"#).unwrap();
    fs::File::options()
        .write(true)
        .open(&next)
        .unwrap()
        .set_modified(when)
        .unwrap();
    fs::rename(&next, home.file()).unwrap();
    assert_eq!(fs::metadata(home.file()).unwrap().modified().unwrap(), when);
    assert_eq!(home.store.get().unwrap().model_id.as_deref(), Some("b"));
}

#[test]
fn a_file_made_unreadable_is_no_longer_served_from_the_cache() {
    let home = Home::with(r#"{"model_id":"a"}"#);
    assert!(home.store.get().is_ok());
    set_mode(&home.file(), 0o000);
    assert_eq!(home.store.get().unwrap_err().kind, ErrorKind::Io);
    set_mode(&home.file(), 0o600);
    assert_eq!(home.store.get().unwrap().model_id.as_deref(), Some("a"));
}

#[test]
fn a_rewrite_in_place_is_seen_by_its_size_or_by_its_modified_time() {
    let home = Home::with(r#"{"model_id":"a"}"#);
    let file = || fs::File::options().write(true).open(home.file()).unwrap();
    let when = fs::metadata(home.file()).unwrap().modified().unwrap();
    let model = || home.store.get().unwrap().model_id.unwrap();
    assert_eq!(model(), "a");

    home.put(r#"{"model_id":"longer"}"#);
    file().set_modified(when).unwrap();
    assert_eq!(model(), "longer", "another size");

    home.put(r#"{"model_id":"LONGER"}"#);
    file().set_modified(when + Duration::from_secs(10)).unwrap();
    assert_eq!(model(), "LONGER", "another time");
}

// ---- a file that can't be read

/// Every way a file can be there and not be settings. Each makes its own.
fn unreadable() -> Vec<(&'static str, Home)> {
    let write = |bytes: &[u8]| {
        let home = Home::new();
        home.put("");
        fs::write(home.file(), bytes).unwrap();
        home
    };
    let folder = Home::new();
    fs::create_dir_all(folder.file()).unwrap();
    fs::write(folder.file().join("inside"), "kept").unwrap();
    let no_permission = write(br#"{"model_id":"secret"}"#);
    set_mode(&no_permission.file(), 0o000);
    let pipe = Home::new();
    fs::create_dir_all(pipe.scratch.dirs().config()).unwrap();
    // Opening it would wait for a writer that never comes.
    assert!(std::process::Command::new("mkfifo")
        .arg(pipe.file())
        .status()
        .unwrap()
        .success());
    let loop_link = Home::new();
    fs::create_dir_all(loop_link.scratch.dirs().config()).unwrap();
    symlink("settings.json", loop_link.file()).unwrap();
    vec![
        ("empty", write(b"")),
        ("not JSON", write(b"{ \"model_id\": ")),
        ("a byte order mark", write("\u{feff}{}".as_bytes())),
        ("not UTF-8", write(b"{\"model_id\":\"\xff\"}")),
        ("a list", write(b"[1,2]")),
        ("a number", write(b"5")),
        ("a folder", folder),
        ("no read permission", no_permission),
        ("a link to itself", loop_link),
        ("a pipe", pipe),
    ]
}

#[test]
fn an_unreadable_file_fails_the_read_and_is_not_touched() {
    for (case, home) in unreadable() {
        let before = fs::symlink_metadata(home.file()).unwrap();
        let error = home.store.get().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Io, "{case}");
        assert_eq!(
            error.message,
            format!(
                "Arbor could not read its settings: {}",
                home.file().display()
            ),
            "{case}"
        );
        assert_eq!(home.store.current(), Settings::default(), "{case}");
        let after = fs::symlink_metadata(home.file()).unwrap();
        assert_eq!(
            (after.ino(), after.len()),
            (before.ino(), before.len()),
            "{case}"
        );
        assert_eq!(home.names(), ["settings.json"], "{case}");
    }
}

#[test]
fn a_file_that_reads_again_is_used_without_a_restart() {
    let home = Home::with("{");
    assert!(home.store.get().is_err());
    home.put(r#"{"model_id":"back"}"#);
    assert_eq!(home.store.get().unwrap().model_id.as_deref(), Some("back"));
}

#[test]
fn a_save_over_an_unreadable_file_keeps_it_as_bad_and_writes_the_defaults_plus_the_edit() {
    for (case, home) in unreadable() {
        let ino = fs::symlink_metadata(home.file()).unwrap().ino();
        home.save(model("m"));
        assert_eq!(
            home.text(),
            V063_DEFAULTS.replace(r#""model_id": null"#, r#""model_id": "m""#),
            "{case}"
        );
        assert_eq!(
            fs::symlink_metadata(home.bad()).unwrap().ino(),
            ino,
            "{case}: the very file moved"
        );
        assert_eq!(
            home.names(),
            ["settings.json", "settings.json.bad"],
            "{case}"
        );
        let old = fs::symlink_metadata(home.bad()).unwrap();
        let readable_file = old.is_file() && old.mode() & 0o400 != 0;
        let want = if readable_file {
            old.mode() & 0o7777
        } else {
            0o600
        };
        assert_eq!(mode(&home.file()), want, "{case}");
        let log = home.log();
        assert!(
            log.contains(" WARN ") && log.contains("settings.json.bad"),
            "{case}: {log}"
        );
    }
}

#[test]
fn a_newer_bad_file_replaces_the_older_one() {
    let home = Home::with("{ newer");
    fs::write(home.bad(), "older").unwrap();
    home.save(|_| {});
    assert_eq!(common::read(&home.bad()), "{ newer");
}

#[test]
fn a_bad_file_that_cannot_be_renamed_fails_the_save_and_nothing_is_written() {
    let home = Home::with("{ broken");
    fs::create_dir(home.bad()).unwrap();
    fs::write(home.bad().join("inside"), "").unwrap();
    let error = home.store.save(&home.args(model("m")), |_| {}).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("os error"), "{}", error.message);
    assert_eq!(home.text(), "{ broken");
    assert_eq!(home.names(), ["settings.json", "settings.json.bad"]);
}

#[test]
fn a_temp_file_that_cannot_be_made_leaves_an_unreadable_file_where_it_is() {
    // The longest name a file can have leaves no room for the temp file's longer one, while
    // moving the file aside would still work.
    let home = Home::new();
    let elsewhere = home.scratch.dir.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::create_dir_all(home.scratch.dirs().config()).unwrap();
    let target = elsewhere.join("x".repeat(255));
    fs::write(&target, "{ broken").unwrap();
    symlink(&target, home.file()).unwrap();
    let error = home.store.save(&home.args(model("m")), |_| {}).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(common::read(&target), "{ broken");
    assert_eq!(home.names(), ["settings.json"]);
}

// ---- before the first save

#[test]
fn the_first_save_copies_the_file_once_with_its_mode_and_bytes() {
    let home = Home::with(FIXTURE);
    set_mode(&home.file(), 0o640);
    home.save(model("one"));
    assert_eq!(common::read(&home.before_rune()), FIXTURE);
    assert_eq!(mode(&home.before_rune()), 0o640);
    let ino = fs::metadata(home.before_rune()).unwrap().ino();
    home.save(model("two"));
    assert_eq!(common::read(&home.before_rune()), FIXTURE);
    assert_eq!(fs::metadata(home.before_rune()).unwrap().ino(), ino);
    assert_eq!(home.names(), ["settings.json", "settings.json.before-rune"]);
}

#[test]
fn a_copy_that_is_already_there_is_left_alone_even_as_a_dangling_link() {
    let home = Home::with("{}");
    fs::write(home.before_rune(), "from long ago").unwrap();
    home.save(model("m"));
    assert_eq!(common::read(&home.before_rune()), "from long ago");

    fs::remove_file(home.before_rune()).unwrap();
    symlink("nowhere", home.before_rune()).unwrap();
    home.save(model("n"));
    assert_eq!(
        fs::read_link(home.before_rune()).unwrap(),
        PathBuf::from("nowhere")
    );
}

#[test]
fn there_is_no_copy_of_a_file_that_is_not_there_or_cannot_be_read() {
    let none = Home::new();
    none.save(model("m"));
    assert!(!none.before_rune().exists());
    let broken = Home::with("{ broken");
    broken.save(model("m"));
    assert!(!broken.before_rune().exists());
}

#[test]
fn a_copy_that_fails_stops_the_save_with_its_error() {
    // The settings live in another folder, so only the copy, made beside the link, can't be
    // written. The save itself could go through and must not.
    let (home, target) = linked(r#"{"model_id":"a"}"#);
    let folder = home.scratch.dirs().config().to_path_buf();
    set_mode(&folder, 0o500);
    let error = home.store.save(&home.args(model("m")), |_| {});
    set_mode(&folder, 0o700);
    let error = error.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("os error"), "{}", error.message);
    assert_eq!(common::read(&target), r#"{"model_id":"a"}"#);
    assert_eq!(home.names(), ["settings.json"]);
    assert_eq!(names(target.parent().unwrap()), ["arbor.json"]);
}

#[test]
fn a_failed_write_leaves_the_file_and_the_settings_as_they_were() {
    let home = Home::with(r#"{"model_id":"a"}"#);
    fs::write(home.before_rune(), "kept").unwrap();
    assert_eq!(home.store.get().unwrap().model_id.as_deref(), Some("a"));
    let folder = home.scratch.dirs().config().to_path_buf();
    set_mode(&folder, 0o500);
    let mut ran = false;
    let error = home.store.save(&home.args(model("m")), |_| ran = true);
    let settings = home.store.get().unwrap();
    set_mode(&folder, 0o700);
    let error = error.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("os error"), "{}", error.message);
    assert!(!ran, "nothing follows a save that failed");
    assert_eq!(settings.model_id.as_deref(), Some("a"));
    assert_eq!(home.text(), r#"{"model_id":"a"}"#);
    assert_eq!(home.names(), ["settings.json", "settings.json.before-rune"]);
}

/// An immutable file lets a temp file be made beside it and refuses to be renamed over, so only
/// the last step of a save fails. The flag is a macOS one.
#[cfg(target_os = "macos")]
#[test]
fn a_rename_that_fails_in_a_save_leaves_the_file_and_the_settings_as_they_were() {
    let home = Home::with(r#"{"model_id":"a"}"#);
    fs::write(home.before_rune(), "kept").unwrap();
    assert_eq!(home.store.get().unwrap().model_id.as_deref(), Some("a"));
    let flag = |flag: &str| {
        let status = std::process::Command::new("/usr/bin/chflags")
            .arg(flag)
            .arg(home.file())
            .status()
            .unwrap();
        assert!(status.success(), "chflags {flag}");
    };
    flag("uchg");
    let mut ran = false;
    let error = home.store.save(&home.args(model("m")), |_| ran = true);
    let settings = home.store.get().unwrap();
    flag("nouchg");
    let error = error.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("os error"), "{}", error.message);
    assert!(!ran, "nothing follows a save that failed");
    assert_eq!(settings.model_id.as_deref(), Some("a"));
    assert_eq!(home.text(), r#"{"model_id":"a"}"#);
    assert_eq!(home.names(), ["settings.json", "settings.json.before-rune"]);
}

// ---- modes and links

#[test]
fn a_save_keeps_the_mode_of_the_file() {
    for wanted in [0o600, 0o644, 0o640] {
        let home = Home::with("{}");
        set_mode(&home.file(), wanted);
        home.save(model("m"));
        assert_eq!(mode(&home.file()), wanted, "{wanted:o}");
    }
}

#[test]
fn a_bad_file_keeps_its_mode_and_the_new_file_takes_it_when_the_owner_could_read_it() {
    let home = Home::with("{ broken");
    set_mode(&home.file(), 0o640);
    home.save(model("m"));
    assert_eq!(mode(&home.bad()), 0o640);
    assert_eq!(mode(&home.file()), 0o640);

    let home = Home::with("{ broken");
    set_mode(&home.file(), 0o000);
    home.save(model("m"));
    assert_eq!(mode(&home.bad()), 0o000);
    assert_eq!(mode(&home.file()), 0o600);
}

/// Set aside, it would hand its mode to the new file, and every save after this one would be refused.
#[test]
fn a_bad_file_the_owner_made_read_only_is_refused_and_stays() {
    for read_only in [0o444, 0o400] {
        let home = Home::with("{ broken");
        set_mode(&home.file(), read_only);
        let error = home
            .store
            .save(&home.args(model("m")), |_| panic!("nothing was saved"))
            .unwrap_err();
        assert!(error.to_string().contains("read-only"), "{error}");
        assert_eq!(common::read(&home.file()), "{ broken");
        assert_eq!(mode(&home.file()), read_only);
        assert!(!home.bad().exists());
        // Writable again, it is set aside, and the app can go on saving.
        set_mode(&home.file(), 0o600);
        home.save(model("m"));
        home.save(model("n"));
        assert_eq!(common::read(&home.bad()), "{ broken");
    }
}

/// A settings folder whose `settings.json` is a link into another folder, as a dotfiles
/// checkout makes it.
fn linked(text: &str) -> (Home, PathBuf) {
    let home = Home::new();
    let elsewhere = home.scratch.dir.path().join("dotfiles");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::create_dir_all(home.scratch.dirs().config()).unwrap();
    let target = elsewhere.join("arbor.json");
    fs::write(&target, text).unwrap();
    symlink(&target, home.file()).unwrap();
    (home, target)
}

#[test]
fn a_linked_file_stays_a_link_and_its_target_is_replaced_from_beside_it() {
    let (home, target) = linked(r#"{"model_id":"a"}"#);
    set_mode(&target, 0o644);
    fs::write(home.before_rune(), "kept").unwrap();
    let folder = home.scratch.dirs().config().to_path_buf();
    // With the settings folder read-only, a temp file made anywhere but beside the target fails.
    set_mode(&folder, 0o500);
    let saved = home.store.save(&home.args(model("m")), |_| {});
    set_mode(&folder, 0o700);
    saved.unwrap();
    assert_eq!(fs::read_link(home.file()).unwrap(), target);
    assert_eq!(
        common::read(&target),
        r#"{
  "model_id": "m"
}"#
    );
    assert_eq!(mode(&target), 0o644);
    assert_eq!(names(target.parent().unwrap()), ["arbor.json"]);
}

#[test]
fn a_chain_of_relative_links_is_followed_to_its_end() {
    let home = Home::new();
    let elsewhere = home.scratch.dir.path().join("dotfiles/deep");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::create_dir_all(home.scratch.dirs().config()).unwrap();
    let target = elsewhere.join("real.json");
    fs::write(&target, "{}").unwrap();
    symlink("real.json", elsewhere.join("middle.json")).unwrap();
    // Relative to the folder the link is in, not to where the program runs.
    symlink("../../../dotfiles/deep/middle.json", home.file()).unwrap();
    home.save(model("m"));
    assert_eq!(
        serde_json::from_str::<Value>(&common::read(&target)).unwrap(),
        json!({"model_id":"m"})
    );
    assert!(fs::symlink_metadata(home.file()).unwrap().is_symlink());
    assert!(fs::symlink_metadata(elsewhere.join("middle.json"))
        .unwrap()
        .is_symlink());
}

#[test]
fn a_dangling_link_reads_as_no_file_and_the_first_save_makes_its_target() {
    let (home, target) = linked("{}");
    fs::remove_file(&target).unwrap();
    assert_eq!(home.store.get().unwrap(), Settings::default());
    home.save(model("m"));
    assert_eq!(fs::read_link(home.file()).unwrap(), target);
    assert_eq!(mode(&target), 0o600);
    assert!(common::read(&target).contains(r#""model_id": "m""#));
    assert!(!home.before_rune().exists());
}

#[test]
fn a_dangling_link_into_a_missing_folder_fails_the_save_and_makes_no_folder() {
    let (home, target) = linked("{}");
    fs::remove_file(&target).unwrap();
    fs::remove_dir(target.parent().unwrap()).unwrap();
    let error = home.store.save(&home.args(model("m")), |_| {}).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(!target.parent().unwrap().exists());
}

#[test]
fn a_linked_bad_file_is_moved_to_bad_and_the_link_stays() {
    let (home, target) = linked("{ broken");
    let ino = fs::metadata(&target).unwrap().ino();
    home.save(model("m"));
    assert_eq!(common::read(&home.bad()), "{ broken");
    assert_eq!(fs::symlink_metadata(home.bad()).unwrap().ino(), ino);
    assert_eq!(fs::read_link(home.file()).unwrap(), target);
    assert!(common::read(&target).contains(r#""model_id": "m""#));
}

#[test]
fn a_link_to_the_bad_name_is_refused_so_its_bytes_are_not_written_over() {
    let home = Home::new();
    fs::create_dir_all(home.scratch.dirs().config()).unwrap();
    fs::write(home.bad(), "{ broken").unwrap();
    symlink("settings.json.bad", home.file()).unwrap();
    let error = home.store.save(&home.args(model("m")), |_| {}).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert_eq!(common::read(&home.bad()), "{ broken");
    assert_eq!(home.names(), ["settings.json", "settings.json.bad"]);
}

// ---- what a save reports, and the one lock

#[test]
fn a_save_reports_the_settings_it_replaced_and_the_libraries_that_are_gone() {
    let three = r#"{"provider_id":"claude","knowledge_roots":[{"path":"/a","name":"a"},{"path":"/b","name":"b"},{"path":"/c","name":"c"}]}"#;
    let home = Home::with(three);
    let args = home.args(|s| {
        s.provider_id = "grok".into();
        s.knowledge_roots.retain(|e| e.path != "/b");
    });
    let mut followed = None;
    let saved = home
        .store
        .save(&args, |saved| followed = Some(saved.clone()))
        .unwrap();
    assert_eq!(followed.as_ref(), Some(&saved));
    assert_eq!(saved.previous.provider_id, "claude");
    assert_eq!(saved.settings.provider_id, "grok");
    assert_eq!(saved.removed_roots, ["/b"]);
    assert_eq!(
        home.store
            .save(&home.args(|_| {}), |_| {})
            .unwrap()
            .removed_roots,
        Vec::<String>::new()
    );
}

#[test]
fn a_library_the_other_app_added_and_the_edited_list_replaces_is_reported_gone() {
    let home = Home::with(r#"{"knowledge_roots":[{"path":"/a","name":"a"}]}"#);
    let args = home.args(|s| s.knowledge_roots.push(library("/mine")));
    home.put(r#"{"knowledge_roots":[{"path":"/a","name":"a"},{"path":"/theirs","name":"t"}]}"#);
    let saved = home.store.save(&args, |_| {}).unwrap();
    assert_eq!(saved.removed_roots, ["/theirs"]);
}

#[test]
fn a_library_the_other_app_removed_is_reported_once() {
    let home =
        Home::with(r#"{"knowledge_roots":[{"path":"/a","name":"a"},{"path":"/b","name":"b"}]}"#);
    let args = home.args(model("m"));
    home.put(r#"{"knowledge_roots":[{"path":"/a","name":"a"}]}"#);
    let saved = home.store.save(&args, |_| {}).unwrap();
    assert_eq!(saved.removed_roots, ["/b"]);
    // The same screen saves again with no read in between, so only the save can have forgotten /b.
    let again = home.store.save(&args, |_| {}).unwrap();
    assert!(again.removed_roots.is_empty());
}

#[test]
fn libraries_are_reported_gone_when_the_save_finds_a_broken_file() {
    let home = Home::with(r#"{"knowledge_roots":[{"path":"/a","name":"a"}]}"#);
    let args = home.args(model("m"));
    home.put("{ broken now");
    let saved = home.store.save(&args, |_| {}).unwrap();
    assert_eq!(saved.removed_roots, ["/a"]);
}

#[test]
fn two_screens_saving_at_once_keep_both_edits() {
    let home = Home::with("{}");
    let store = &home.store;
    let mine: [(&str, Set); 2] = [
        ("model_id", |s, v| s.model_id = Some(v)),
        ("ollama_base_url", |s, v| s.ollama_base_url = Some(v)),
    ];
    for round in 0..200 {
        let together = Barrier::new(2);
        let value = |key: &str| format!("{key}-{round}");
        // Both screens are loaded before either thread starts, so nothing that can fail stands
        // between a thread and the barrier the other one waits at.
        let screens = mine.map(|(key, set)| args(store, |s| set(s, value(key))));
        std::thread::scope(|scope| {
            let saves = screens.each_ref().map(|args| {
                let together = &together;
                scope.spawn(move || {
                    together.wait();
                    store.save(args, |_| {})
                })
            });
            for save in saves {
                save.join().expect("no panic").expect("the save");
            }
        });
        // Both saves are done: one that merged into a file read before the other's was written
        // has undone the other's edit.
        let file = home.json();
        for (key, _) in mine {
            assert_eq!(file[key], value(key), "round {round}: {file}");
        }
    }
}

#[test]
fn what_follows_a_save_runs_before_another_save_can_start() {
    let home = Home::with("{}");
    let store = &home.store;
    let (done, second_done) = mpsc::channel();
    std::thread::scope(|scope| {
        let mut early = None;
        store
            .save(&args(store, model("first")), |_| {
                let done = done.clone();
                scope.spawn(move || {
                    store.save(&args(store, model("second")), |_| {}).unwrap();
                    done.send(()).unwrap();
                });
                // A wait for something that must not happen; the second save takes well under it.
                early = Some(second_done.recv_timeout(Duration::from_millis(500)).is_ok());
            })
            .unwrap();
        assert_eq!(early, Some(false), "the second save got in");
        second_done
            .recv_timeout(Duration::from_secs(20))
            .expect("the second save goes on");
    });
    assert_eq!(home.json()["model_id"], "second");
}

/// What a read in another thread gives, or `None` if it is still waiting after five seconds.
fn read_elsewhere<'s>(
    scope: &'s std::thread::Scope<'s, '_>,
    store: &'s SettingsStore,
) -> Option<Settings> {
    let (done, answer) = mpsc::channel();
    scope.spawn(move || {
        let _ = done.send(store.current());
    });
    answer.recv_timeout(Duration::from_secs(5)).ok()
}

#[test]
fn a_read_does_not_wait_for_what_follows_a_save() {
    let home = Home::with(r#"{"model_id":"old"}"#);
    let store = &home.store;
    let mut seen = None;
    std::thread::scope(|scope| {
        store
            .save(&args(store, model("new")), |_| {
                seen = read_elsewhere(scope, store);
            })
            .unwrap();
    });
    let seen = seen.expect("the read waited for the save");
    assert_eq!(seen.model_id.as_deref(), Some("new"));
}

#[test]
fn a_read_does_not_wait_while_a_save_waits_for_a_half_written_file() {
    let home = Home::with(r#"{"model_id":"old"}"#);
    let (at_wait, waiting_now) = mpsc::channel();
    let (go_on, may_go_on) = mpsc::channel::<()>();
    let may_go_on = std::sync::Mutex::new(may_go_on);
    let (store, _) = waiting(&home, move |n| {
        if n == 1 {
            at_wait.send(()).unwrap();
            let _ = may_go_on
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20));
        }
    });
    let args = args(&store, model("new"));
    home.put("");
    std::thread::scope(|scope| {
        let saving = scope.spawn(|| store.save(&args, |_| {}));
        waiting_now.recv_timeout(Duration::from_secs(20)).unwrap();
        let (done, answer) = mpsc::channel();
        let reader = &store;
        scope.spawn(move || {
            let _ = done.send(reader.get().is_err());
        });
        let answer = answer.recv_timeout(Duration::from_secs(5));
        go_on.send(()).unwrap();
        saving.join().unwrap().unwrap();
        assert_eq!(answer, Ok(true), "the read waited for the save");
    });
}

#[test]
fn a_file_its_owner_made_read_only_is_not_replaced() {
    const LOCKED: &str = r#"{"model_id":"keep"}"#;
    let home = Home::with(LOCKED);
    set_mode(&home.file(), 0o444);
    let error = home
        .store
        .save(&home.args(model("new")), |_| panic!("nothing was saved"))
        .unwrap_err();
    assert!(error.to_string().contains("read-only"), "{error}");
    assert_eq!(home.text(), LOCKED);
    assert_eq!(home.names(), ["settings.json"]);
}

#[test]
fn a_lock_left_by_a_panic_is_taken_back_and_logged() {
    let home = Home::with("{}");
    let store = Arc::new(home.store);
    let panicking = Arc::clone(&store);
    let ended = std::thread::spawn(move || {
        let args = args(&panicking, model("first"));
        let _ = panicking.save(&args, |_| panic!("boom"));
    })
    .join();
    assert!(ended.is_err());
    store.save(&args(&store, model("second")), |_| {}).unwrap();
    assert_eq!(store.get().unwrap().model_id.as_deref(), Some("second"));
    let log = common::read(&home.scratch.log_path());
    assert_eq!(log.matches("the settings lock").count(), 1, "{log}");
}

// ---- which library is active after an edit

/// Libraries `/a` and `/b` with `active` the active one, as the Tauri app writes it.
fn two_libraries(active: &str) -> String {
    format!(
        r#"{{"knowledge_roots":[{{"path":"/a","name":"a"}},{{"path":"/b","name":"b"}}],"active_root":"{active}","knowledge_root":"{active}"}}"#
    )
}

/// Both of the file's keys for the active library.
fn active_in(home: &Home) -> (Value, Value) {
    let file = home.json();
    (file["active_root"].clone(), file["knowledge_root"].clone())
}

#[test]
fn a_library_removed_and_added_back_is_not_made_active_by_what_the_file_still_said() {
    let home = Home::with(&two_libraries("/a"));
    let remove = home.args(|s| s.knowledge_roots.retain(|e| e.path != "/b"));
    // The Tauri app switches to /b before the user, who sees /a active, removes /b.
    home.put(&two_libraries("/b"));
    let removed = home.store.save(&remove, |_| {}).unwrap();
    assert_eq!(removed.settings.active_root.as_deref(), Some("/a"));
    assert_eq!(active_in(&home), (json!("/a"), json!("/a")));

    let back = home.save(|s| s.knowledge_roots.push(library("/b")));
    assert_eq!(back.active_root.as_deref(), Some("/a"));
    assert_eq!(active_in(&home), (json!("/a"), json!("/a")));
}

#[test]
fn a_stale_active_library_does_not_come_back_with_the_edit_that_lists_it_again() {
    let home = Home::with(
        r#"{"knowledge_roots":[{"path":"/a","name":"a"}],"active_root":"/gone","knowledge_root":"/gone"}"#,
    );
    let saved = home.save(|s| s.knowledge_roots.push(library("/gone")));
    assert_eq!(saved.active_root.as_deref(), Some("/a"));
    assert_eq!(active_in(&home), (json!("/a"), json!("/a")));
}

#[test]
fn a_library_listed_before_the_only_root_of_an_old_file_does_not_take_over() {
    let home = Home::with(r#"{"knowledge_root":"/a"}"#);
    let saved = home.save(|s| s.knowledge_roots.insert(0, library("/b")));
    assert_eq!(saved.active_root.as_deref(), Some("/a"));
    assert_eq!(active_in(&home), (json!("/a"), json!("/a")));
}

#[test]
fn a_list_edit_keeps_the_switch_the_other_app_made() {
    let home = Home::with(&two_libraries("/a"));
    let add = home.args(|s| s.knowledge_roots.push(library("/c")));
    home.put(&two_libraries("/b"));
    home.store.save(&add, |_| {}).unwrap();
    assert_eq!(active_in(&home), (json!("/b"), json!("/b")));
}

#[test]
fn switching_library_writes_both_keys_as_the_merged_list_allows() {
    let home = Home::with(
        r#"{"knowledge_roots":[{"path":"/a","name":"a"},{"path":"/b","name":"b"}],"active_root":"/a","knowledge_root":"/old"}"#,
    );
    home.save(|s| s.active_root = Some("/b".into()));
    assert_eq!(active_in(&home), (json!("/b"), json!("/b")));

    // The Tauri app removes /b before the user's switch to it is saved.
    home.put(&two_libraries("/a"));
    let switch = home.args(|s| s.active_root = Some("/b".into()));
    home.put(
        r#"{"knowledge_roots":[{"path":"/a","name":"a"}],"active_root":"/a","knowledge_root":"/a"}"#,
    );
    home.store.save(&switch, |_| {}).unwrap();
    assert_eq!(active_in(&home), (json!("/a"), json!("/a")));
}

#[test]
fn an_active_library_that_stays_keeps_its_own_text() {
    let home = Home::with(
        r#"{"knowledge_roots":[{"path":"/a","name":"a"}],"active_root":"\/a","knowledge_root":"\u002fa"}"#,
    );
    home.save(|s| s.knowledge_roots.push(library("/b")));
    for kept in [r#""active_root": "\/a""#, r#""knowledge_root": "\u002fa""#] {
        assert!(home.text().contains(kept), "{kept}: {}", home.text());
    }
}

// ---- removing the last library

#[test]
fn removing_the_last_library_needs_no_other_field_cleared() {
    let one = r#"{"knowledge_roots":[{"path":"/a","name":"My notes","kind":"shared","k":1}],"active_root":"/a","knowledge_root":"/a"}"#;
    // The list the screen clears can also normalise back to exactly what it loaded.
    let plain = r#"{"knowledge_roots":[{"path":"/a","name":"a"}],"active_root":"/a","knowledge_root":"/a"}"#;
    let old = r#"{"knowledge_root":"/a"}"#;
    for file in [one, plain, old] {
        let home = Home::with(file);
        let args = home.args(|s| s.knowledge_roots.clear());
        let saved = home.store.save(&args, |_| {}).unwrap();
        assert_eq!(saved.removed_roots, ["/a"], "{file}");
        assert!(saved.settings.knowledge_roots.is_empty(), "{file}");
        assert_eq!(home.json()["knowledge_roots"], json!([]), "{file}");
        assert_eq!(active_in(&home), (Value::Null, Value::Null), "{file}");
        assert!(home.store.get().unwrap().knowledge_roots.is_empty());
    }
}

// ---- workers the list names

fn worker_of(home: &Home, path: &str) -> Value {
    let file = home.json();
    let list = file["knowledge_roots"].as_array().unwrap();
    list.iter().find(|e| e["path"] == path).unwrap()["worker_id"].clone()
}

#[test]
fn an_edited_list_names_no_worker_the_file_does_not_have() {
    let home = Home::with(
        r#"{"knowledge_roots":[{"path":"/a","name":"a","worker_id":"dev"},{"path":"/b","name":"b","worker_id":"spare"}],"workers":[{"id":"dev"},{"id":" spare "}]}"#,
    );
    let add = home.args(|s| s.knowledge_roots.push(library("/c")));
    // The Tauri app removes the worker `dev` and takes it off /a.
    home.put(
        r#"{"knowledge_roots":[{"path":"/a","name":"a","worker_id":null},{"path":"/b","name":"b","worker_id":"spare"}],"workers":[{"id":" spare "}]}"#,
    );
    let saved = home.store.save(&add, |_| {}).unwrap().settings;
    assert_eq!(worker_of(&home, "/a"), Value::Null);
    assert_eq!(worker_of(&home, "/b"), "spare", "the Tauri app trims ids");
    assert_eq!(saved.knowledge_roots[0].worker_id, None);
}

#[test]
fn a_list_written_over_a_broken_file_names_no_worker() {
    let home = Home::with(
        r#"{"knowledge_roots":[{"path":"/a","name":"a","worker_id":"dev"}],"workers":[{"id":"dev"}]}"#,
    );
    let add = home.args(|s| s.knowledge_roots.push(library("/c")));
    home.put("{ broken now");
    home.store.save(&add, |_| {}).unwrap();
    assert_eq!(worker_of(&home, "/a"), Value::Null);
}

#[test]
fn a_worker_is_found_in_a_list_that_holds_a_value_no_float_can() {
    let home = Home::with(
        r#"{"knowledge_roots":[{"path":"/a","name":"a","worker_id":"dev"}],"workers":[{"id":"dev","later":1e400}]}"#,
    );
    home.save(|s| s.knowledge_roots.push(library("/c")));
    // Read as text: the file as a whole has a number no float holds.
    assert!(
        home.text().contains(r#""worker_id": "dev""#),
        "{}",
        home.text()
    );
}

#[test]
fn a_list_nobody_edited_keeps_a_worker_the_file_does_not_have() {
    let home = Home::with(
        r#"{"knowledge_roots":[{"path":"/a","name":"a","worker_id":"gone"}],"workers":[]}"#,
    );
    home.save(model("m"));
    assert_eq!(worker_of(&home, "/a"), "gone");
}

// ---- a file caught while it is being written

/// A store on `home`'s folder whose waits run `during` instead of sleeping, and the waits it
/// asked for.
fn waiting(
    home: &Home,
    during: impl Fn(usize) + Send + Sync + 'static,
) -> (SettingsStore, Arc<Mutex<Vec<Duration>>>) {
    let log = LogWriter::open(&home.scratch.dirs(), Level::Info, fixed_clock());
    let waits = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&waits);
    let store = SettingsStore::new(&home.scratch.dirs(), log).with_wait(move |wait| {
        let n = {
            let mut waits = seen.lock().unwrap();
            waits.push(wait);
            waits.len()
        };
        during(n);
    });
    (store, waits)
}

#[test]
fn a_save_that_finds_the_file_half_written_waits_for_the_rest() {
    const WHOLE: &str = r#"{"model_id":"keep","knowledge_roots":[{"path":"/a","name":"a"}]}"#;
    // The writer finishes during the first wait, or only during the third.
    for finishes in [1, 3] {
        let home = Home::with(WHOLE);
        let file = home.file();
        let (store, waits) = waiting(&home, move |n| {
            if n == finishes {
                fs::write(&file, WHOLE).unwrap();
            }
        });
        let args = args(&store, |s| s.appearance = arbor_core::Appearance::Dark);
        // The Tauri app has emptied the file and not yet written it again.
        home.put("");
        let saved = store.save(&args, |_| {}).unwrap();
        assert_eq!(saved.settings.model_id.as_deref(), Some("keep"));
        assert!(saved.removed_roots.is_empty(), "{finishes}");
        assert_eq!(waits.lock().unwrap().len(), finishes);
        assert_eq!(common::read(&home.before_rune()), WHOLE);
        assert_eq!(
            home.names(),
            ["settings.json", "settings.json.before-rune"],
            "{finishes}"
        );
    }
}

#[test]
fn a_file_that_stays_broken_is_set_aside_after_a_fifth_of_a_second() {
    let home = Home::with("{ broken");
    let (store, waits) = waiting(&home, |_| {});
    store.save(&args(&store, model("m")), |_| {}).unwrap();
    assert_eq!(common::read(&home.bad()), "{ broken");
    let waits = waits.lock().unwrap();
    assert!(waits.len() > 1, "{waits:?}");
    assert_eq!(waits.iter().sum::<Duration>(), Duration::from_millis(200));
}

#[test]
fn nothing_is_waited_for_when_waiting_cannot_help() {
    let folder = Home::new();
    fs::create_dir_all(folder.file()).unwrap();
    let no_permission = Home::with("{}");
    set_mode(&no_permission.file(), 0o000);
    let fine = Home::with("{}");
    let none = Home::new();
    for home in [folder, no_permission, fine, none] {
        let (store, waits) = waiting(&home, |_| {});
        store.save(&args(&store, model("m")), |_| {}).unwrap();
        assert!(waits.lock().unwrap().is_empty());
    }
}

#[test]
fn a_store_left_to_itself_really_waits() {
    let home = Home::with("{ broken");
    let started = Instant::now();
    home.save(model("m"));
    // A sleep lasts at least as long as asked, so this can't fail on a busy machine.
    assert!(started.elapsed() >= Duration::from_millis(200));
}

// ---- values no float or string can hold

/// Valid JSON that a value can't be made of.
const UNHOLDABLE: [&str; 4] = [
    "1e400",
    r#""\ud800""#,
    r#"[{"deep":-1e400}]"#,
    r#"{"a":"\udc00 alone"}"#,
];

#[test]
fn an_unknown_value_that_cannot_be_held_stays_in_the_file_and_costs_nothing_else() {
    for later in UNHOLDABLE {
        let file = format!(
            r#"{{"model_id":"keep","knowledge_roots":[{{"path":"/a","name":"a"}}],"later":{later}}}"#
        );
        let home = Home::with(&file);
        let loaded = home.store.get().unwrap();
        assert_eq!(loaded.model_id.as_deref(), Some("keep"), "{later}");
        assert_eq!(loaded.knowledge_roots.len(), 1, "{later}");
        assert!(loaded.extra.is_empty(), "{later}: {:?}", loaded.extra);

        let saved = home.save(|s| s.appearance = arbor_core::Appearance::Dark);
        assert_eq!(saved.model_id.as_deref(), Some("keep"), "{later}");
        assert_eq!(saved.appearance, arbor_core::Appearance::Dark, "{later}");
        assert!(
            home.text().contains(&format!(r#""later": {later}"#)),
            "{later}: {}",
            home.text()
        );
        assert_eq!(
            home.names(),
            ["settings.json", "settings.json.before-rune"],
            "{later}"
        );
    }
}

#[test]
fn a_known_field_that_cannot_be_held_reads_as_its_default_and_stays_as_written() {
    let home = Home::with(r#"{"model_id":1e400,"provider_id":"\ud800","appearance":"dark"}"#);
    let loaded = home.store.get().unwrap();
    assert_eq!(loaded.model_id, None);
    assert_eq!(loaded.provider_id, "codex");
    assert_eq!(loaded.appearance, arbor_core::Appearance::Dark);
    home.save(|s| s.ollama_base_url = Some("http://o".into()));
    for kept in [r#""model_id": 1e400"#, r#""provider_id": "\ud800""#] {
        assert!(home.text().contains(kept), "{kept}: {}", home.text());
    }
}

#[test]
fn a_library_entry_with_a_value_that_cannot_be_held_keeps_the_rest_of_the_file() {
    for later in UNHOLDABLE {
        let list = format!(r#"[{{"path":"/a","name":"a","later":{later}}}]"#);
        let home = Home::with(&format!(
            r#"{{"model_id":"keep","knowledge_roots":{list}}}"#
        ));
        let loaded = home.store.get().unwrap();
        assert_eq!(loaded.model_id.as_deref(), Some("keep"), "{later}");
        // The list is one value of the file, so it reads as its default.
        assert!(loaded.knowledge_roots.is_empty(), "{later}");
        home.save(|s| s.appearance = arbor_core::Appearance::Dark);
        assert!(
            home.text()
                .contains(&format!(r#""knowledge_roots": {list}"#)),
            "{later}: {}",
            home.text()
        );
        assert!(!home.bad().exists(), "{later}");
    }
}

#[test]
fn a_very_deep_unknown_value_is_kept_without_running_out_of_stack() {
    for (open, close) in [("[", "]"), (r#"{"a":"#, "}")] {
        let deep = format!("{}1{}", open.repeat(200_000), close.repeat(200_000));
        let home = Home::with(&format!(r#"{{"model_id":"keep","later":{deep}}}"#));
        assert_eq!(home.store.get().unwrap().model_id.as_deref(), Some("keep"));
        home.save(|s| s.appearance = arbor_core::Appearance::Dark);
        assert!(home.text().contains(&deep));
        assert!(!home.bad().exists());
    }
}

#[test]
fn a_file_that_is_not_well_formed_is_still_unreadable() {
    for file in [
        r#"{"model_id":"keep","later":[1,]}"#,
        r#"{"model_id":"keep","later":01}"#,
        r#"{"model_id":"keep","later":"\x"}"#,
        r#"{"model_id":"keep","later":1e400} x"#,
        r#"{"model_id":"keep","later":1e400"#,
        "{\"model_id\":\"keep\",\"later\":\"a\tb\"}",
        "[1e400]",
    ] {
        let home = Home::with(file);
        assert_eq!(home.store.get().unwrap_err().kind, ErrorKind::Io, "{file}");
    }
}

/// A log that says when a line reaches it, and then holds the writer until it is let go.
struct HeldLog {
    reached: mpsc::Sender<()>,
    let_go: Mutex<mpsc::Receiver<()>>,
}

impl LogOutput for HeldLog {
    fn write_line(&mut self, _line: &str) -> io::Result<()> {
        let _ = self.reached.send(());
        // Also over when the test has failed and dropped its end.
        let _ = self.let_go.lock().unwrap().recv();
        Ok(())
    }
}

/// An unreadable file is moved away before the new one takes its place. A read in between would find no
/// file and answer with the defaults, so it has to wait.
#[test]
fn a_read_waits_while_the_unreadable_file_is_away_and_the_new_one_is_not_there_yet() {
    let scratch = Scratch::new();
    let (reached, is_reached) = mpsc::channel();
    let (go, let_go) = mpsc::channel();
    let held = HeldLog {
        reached,
        let_go: Mutex::new(let_go),
    };
    let log = LogWriter::with_output(
        Ok(Box::new(held)),
        "held",
        Level::Info,
        fixed_clock(),
        Box::new(|_| {}),
    );
    let store = SettingsStore::new(&scratch.dirs(), log);
    fs::create_dir_all(scratch.dirs().config()).unwrap();
    fs::write(store.path(), "{ broken").unwrap();
    let edited = Settings {
        model_id: Some("saved".into()),
        ..Settings::default()
    };
    let args = SaveSettingsArgs {
        loaded: Settings::default(),
        edited,
    };
    let (answer, answered) = mpsc::channel();
    std::thread::scope(|scope| {
        // Moved in, so that a failed check below lets the save go and the test ends.
        let go = go;
        let store = &store;
        let saving = scope.spawn(|| store.save(&args, |_| {}));
        is_reached.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(
            !store.path().exists(),
            "the save is between its two renames"
        );
        scope.spawn(move || {
            let _ = answer.send(store.get().map(|settings| settings.model_id));
        });
        let early = answered.recv_timeout(Duration::from_millis(500));
        assert!(early.is_err(), "a read got in between: {early:?}");
        go.send(()).unwrap();
        saving.join().unwrap().unwrap();
    });
    let after = answered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(after.unwrap(), Some("saved".into()));
}
