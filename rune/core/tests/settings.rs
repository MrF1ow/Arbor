//! How `settings.json` reads.

mod common;

use arbor_core::settings::{from_json, normalize_settings, provider_label, to_json};
use arbor_core::{Appearance, KnowledgeKind, KnowledgeRootEntry, ProviderOverride, Settings};
use serde_json::{json, Map, Value};

fn root(path: &str, kind: KnowledgeKind, name: &str) -> KnowledgeRootEntry {
    KnowledgeRootEntry {
        path: path.to_string(),
        kind,
        name: name.to_string(),
        worker_id: None,
        extra: Map::new(),
    }
}

fn read(value: Value) -> Settings {
    from_json(&value.to_string())
}

#[test]
fn json_roundtrip() {
    let s = Settings {
        knowledge_root: Some("/k/Knowledge".into()),
        knowledge_roots: vec![root("/k/Knowledge", KnowledgeKind::Personal, "Knowledge")],
        active_root: Some("/k/Knowledge".into()),
        model_id: Some("gpt-5.6-sol".into()),
        provider_id: "grok".into(),
        appearance: Appearance::Dark,
        ollama_base_url: Some("http://127.0.0.1:11434".into()),
        lmstudio_base_url: Some("http://127.0.0.1:1234/v1".into()),
        openai_base_url: Some("https://openai.example/v1".into()),
        anthropic_base_url: Some("https://anthropic.example".into()),
        provider_overrides: vec![ProviderOverride {
            path: "/k/Knowledge".into(),
            provider_id: "claude".into(),
            model_id: None,
            extra: Map::new(),
        }],
        max_running_jobs: 5,
        extra: Map::from_iter([("later".to_string(), json!({ "a": [1] }))]),
    };
    assert_eq!(from_json(&to_json(&s)), s);
}

#[test]
fn from_invalid_is_default() {
    for text in ["not json", "", "[]", "5", "null", "\u{feff}{}"] {
        assert_eq!(from_json(text), Settings::default(), "{text:?}");
    }
}

#[test]
fn max_running_jobs_defaults_to_three_when_missing() {
    assert_eq!(from_json("{}").max_running_jobs, 3);
    assert_eq!(Settings::default().max_running_jobs, 3);
}

#[test]
fn max_running_jobs_is_clamped_to_one_through_six_on_load() {
    for (raw, want) in [
        ("0", 1),
        ("1", 1),
        ("4", 4),
        ("6", 6),
        ("7", 6),
        ("300", 6),
        ("-2", 1),
        ("4.0", 4),
        ("18446744073709551615", 6),
        ("100000000000000000000", 6),
        ("-100000000000000000000", 1),
        ("2.5", 3),
        ("\"5\"", 3),
        ("null", 3),
        ("true", 3),
        ("[5]", 3),
    ] {
        let s = from_json(&format!(r#"{{"max_running_jobs": {raw}}}"#));
        assert_eq!(s.max_running_jobs, want, "max_running_jobs {raw}");
    }
}

#[test]
fn out_of_range_max_running_jobs_keeps_the_other_settings() {
    let s = from_json(r#"{"provider_id":"claude","max_running_jobs":300}"#);
    assert_eq!(s.provider_id, "claude");
    assert_eq!(s.max_running_jobs, 6);
}

#[test]
fn max_running_jobs_roundtrips_and_normalize_clamps_a_constructed_value() {
    let s = Settings {
        max_running_jobs: 5,
        ..Settings::default()
    };
    assert_eq!(from_json(&to_json(&s)).max_running_jobs, 5);
    for (given, want) in [(0u8, 1u8), (9, 6), (2, 2)] {
        let n = normalize_settings(Settings {
            max_running_jobs: given,
            ..Settings::default()
        });
        assert_eq!(n.max_running_jobs, want, "constructed {given}");
    }
}

#[test]
fn missing_fields_default_to_none() {
    let s = from_json("{}");
    assert!(s.knowledge_root.is_none());
    assert!(s.active_root.is_none());
    assert!(s.knowledge_roots.is_empty());
    assert!(s.model_id.is_none());
    assert_eq!(s.provider_id, "codex");
    assert_eq!(s.appearance, Appearance::System);
    assert!(s.provider_overrides.is_empty());
    assert!(s.ollama_base_url.is_none());
    assert!(s.lmstudio_base_url.is_none());
    assert!(s.openai_base_url.is_none());
    assert!(s.anthropic_base_url.is_none());
    assert!(s.extra.is_empty());
}

#[test]
fn legacy_settings_json_deserializes_without_api_base_urls() {
    let s = from_json(r#"{"provider_id":"openai_api","model_id":"gpt-4"}"#);
    assert_eq!(s.provider_id, "openai_api");
    assert_eq!(s.model_id.as_deref(), Some("gpt-4"));
    assert!(s.openai_base_url.is_none());
    assert!(s.anthropic_base_url.is_none());
}

#[test]
fn a_field_of_the_wrong_type_reads_as_its_default_and_the_rest_still_read() {
    let good = json!({
        "knowledge_root": "/k",
        "active_root": "/k",
        "model_id": "m",
        "provider_id": "claude",
        "appearance": "dark",
        "ollama_base_url": "http://o",
        "lmstudio_base_url": "http://l",
        "openai_base_url": "http://p",
        "anthropic_base_url": "http://a",
        "max_running_jobs": 5,
    });
    let expected = read(good.clone());
    let defaults = Settings::default();
    // (field, what the settings then hold)
    let cases: Vec<(&str, Settings)> = vec![
        (
            "model_id",
            Settings {
                model_id: None,
                ..expected.clone()
            },
        ),
        (
            "provider_id",
            Settings {
                provider_id: defaults.provider_id.clone(),
                ..expected.clone()
            },
        ),
        (
            "appearance",
            Settings {
                appearance: Appearance::System,
                ..expected.clone()
            },
        ),
        (
            "ollama_base_url",
            Settings {
                ollama_base_url: None,
                ..expected.clone()
            },
        ),
        (
            "lmstudio_base_url",
            Settings {
                lmstudio_base_url: None,
                ..expected.clone()
            },
        ),
        (
            "openai_base_url",
            Settings {
                openai_base_url: None,
                ..expected.clone()
            },
        ),
        (
            "anthropic_base_url",
            Settings {
                anthropic_base_url: None,
                ..expected.clone()
            },
        ),
        (
            "max_running_jobs",
            Settings {
                max_running_jobs: 3,
                ..expected.clone()
            },
        ),
    ];
    for (field, want) in cases {
        let mut file = good.clone();
        file[field] = json!({ "not": "this" });
        assert_eq!(read(file), want, "{field}");
    }
    let mut file = good.clone();
    file["appearance"] = json!("sepia");
    assert_eq!(read(file).appearance, Appearance::System);
    let mut file = good.clone();
    file["appearance"] = json!("light");
    assert_eq!(read(file).appearance, Appearance::Light);
}

#[test]
fn an_unknown_provider_id_is_held_as_written() {
    let s = from_json(r#"{"provider_id":"some-later-provider"}"#);
    assert_eq!(s.provider_id, "some-later-provider");
}

#[test]
fn a_bad_library_entry_costs_only_that_entry_and_a_bad_part_only_that_part() {
    let s = read(json!({
        "knowledge_roots": [
            "not an entry",
            { "kind": "shared", "name": "no path" },
            { "path": 7, "name": "path is a number" },
            { "path": "/a/One", "kind": 4, "name": null, "worker_id": 9 },
            { "path": "/b/Two", "kind": "shared", "name": "Second", "worker_id": "dev", "note": 1 },
        ],
    }));
    let mut two = root("/b/Two", KnowledgeKind::Shared, "Second");
    two.worker_id = Some("dev".into());
    two.extra.insert("note".into(), json!(1));
    assert_eq!(
        s.knowledge_roots,
        vec![root("/a/One", KnowledgeKind::Personal, "One"), two]
    );
    let s = from_json(r#"{"knowledge_roots":{"path":"/a"},"model_id":"keep-me"}"#);
    assert!(s.knowledge_roots.is_empty());
    assert_eq!(s.model_id.as_deref(), Some("keep-me"));
}

#[test]
fn a_bad_provider_override_costs_only_that_override() {
    let s = read(json!({
        "provider_overrides": [
            5,
            { "path": "/a" },
            { "provider_id": "grok" },
            { "path": "  ", "provider_id": "grok" },
            { "path": "/b", "provider_id": " " },
            { "path": " /c ", "provider_id": " grok ", "model_id": 3, "note": true },
        ],
    }));
    assert_eq!(
        s.provider_overrides,
        vec![ProviderOverride {
            path: "/c".into(),
            provider_id: "grok".into(),
            model_id: None,
            extra: Map::from_iter([("note".to_string(), json!(true))]),
        }]
    );
    let s = from_json(r#"{"provider_overrides":"none","model_id":"keep-me"}"#);
    assert!(s.provider_overrides.is_empty());
    assert_eq!(s.model_id.as_deref(), Some("keep-me"));
}

#[test]
fn provider_override_roundtrip_and_duplicate_path() {
    let json = r#"{
        "provider_overrides": [
            {"path":"/a/root","provider_id":"grok","model_id":"old"},
            {"path":"/b/root","provider_id":"claude","model_id":null},
            {"path":"/a/root","provider_id":"codex","model_id":"new"}
        ]
    }"#;
    let s = from_json(json);
    assert_eq!(s.provider_overrides.len(), 2);
    assert_eq!(s.provider_overrides[0].path, "/a/root");
    assert_eq!(s.provider_overrides[0].provider_id, "codex");
    assert_eq!(s.provider_overrides[0].model_id.as_deref(), Some("new"));
    assert_eq!(s.provider_overrides[1].path, "/b/root");
    let back = from_json(&to_json(&s));
    assert_eq!(back.provider_overrides, s.provider_overrides);
}

#[test]
fn keys_this_app_has_no_field_for_are_kept_with_their_order() {
    let s = read(json!({
        "workers": [{ "id": " dev " }],
        "model_id": "m",
        "skill_grants": [{ "id": "demo-skill", "commit": "0123", "permissions": ["read_course"] }],
        "skill_index_source": "https://index.example",
        "skill_index_ref": "main",
        "later": 1,
    }));
    let keys: Vec<&str> = s.extra.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "workers",
            "skill_grants",
            "skill_index_source",
            "skill_index_ref",
            "later"
        ]
    );
    assert_eq!(s.extra["workers"], json!([{ "id": " dev " }]));
    assert_eq!(
        s.extra["skill_grants"][0]["permissions"],
        json!(["read_course"])
    );
}

#[test]
fn a_local_or_blank_worker_id_reads_as_none() {
    let s = read(json!({
        "knowledge_roots": [
            { "path": "/a", "name": "a", "worker_id": " local " },
            { "path": "/b", "name": "b", "worker_id": "  " },
            { "path": "/c", "name": "c", "worker_id": " dev " },
        ],
    }));
    let ids: Vec<Option<&str>> = s
        .knowledge_roots
        .iter()
        .map(|e| e.worker_id.as_deref())
        .collect();
    assert_eq!(ids, [None, None, Some("dev")]);
}

#[test]
fn legacy_knowledge_root_migrates() {
    let s = from_json(
        r#"{"knowledge_root":" /k/Knowledge ","provider_id":"grok","model_id":"gpt-5.6-sol"}"#,
    );
    assert_eq!(
        s.knowledge_roots,
        vec![root("/k/Knowledge", KnowledgeKind::Personal, "Knowledge")]
    );
    assert_eq!(s.active_root.as_deref(), Some("/k/Knowledge"));
    assert_eq!(s.knowledge_root.as_deref(), Some("/k/Knowledge"));
    assert_eq!(s.provider_id, "grok");
    assert_eq!(s.model_id.as_deref(), Some("gpt-5.6-sol"));
    assert!(from_json(r#"{"knowledge_root":"  "}"#)
        .knowledge_roots
        .is_empty());
}

#[test]
fn duplicate_and_blank_libraries_are_dropped() {
    let s = read(json!({
        "knowledge_roots": [
            { "path": "/a", "name": "first" },
            { "path": "  ", "name": "blank" },
            { "path": " /a ", "name": "again" },
            { "path": "/b", "name": "b" },
        ],
    }));
    let names: Vec<&str> = s.knowledge_roots.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["first", "b"]);
}

#[test]
fn multi_root_roundtrip() {
    let json = r#"{
        "knowledge_roots": [
            {"path":"/a/One","kind":"personal","name":"One"},
            {"path":"/b/Two","kind":"shared","name":"Two"}
        ],
        "active_root":"/b/Two",
        "provider_id":"codex"
    }"#;
    let s = from_json(json);
    assert_eq!(s.active_root.as_deref(), Some("/b/Two"));
    let back = from_json(&to_json(&s));
    assert_eq!(back.knowledge_roots, s.knowledge_roots);
    assert_eq!(back.active_root, s.active_root);
    assert_eq!(back.knowledge_root.as_deref(), Some("/b/Two"));
}

#[test]
fn knowledge_roots_win_over_legacy_root() {
    let json = r#"{
        "knowledge_root":"/legacy",
        "knowledge_roots":[{"path":"/listed","kind":"personal","name":"Listed"}],
        "active_root":"/listed"
    }"#;
    let s = from_json(json);
    assert_eq!(s.knowledge_roots.len(), 1);
    assert_eq!(s.knowledge_roots[0].path, "/listed");
    assert_eq!(s.active_root.as_deref(), Some("/listed"));
    assert_eq!(s.knowledge_root.as_deref(), Some("/listed"));
}

#[test]
fn active_root_invalid_falls_back_to_first() {
    let json = r#"{
        "knowledge_roots":[
            {"path":"/first","kind":"personal","name":"First"},
            {"path":"/second","kind":"personal","name":"Second"}
        ],
        "active_root":"/missing"
    }"#;
    let s = from_json(json);
    assert_eq!(s.active_root.as_deref(), Some("/first"));
    assert_eq!(s.knowledge_root.as_deref(), Some("/first"));
}

#[test]
fn unknown_kind_becomes_personal() {
    let json = r#"{
        "knowledge_roots":[{"path":"/k","kind":"team","name":"K"}],
        "model_id":"keep-me"
    }"#;
    let s = from_json(json);
    assert_eq!(s.knowledge_roots[0].kind, KnowledgeKind::Personal);
    assert_eq!(s.model_id.as_deref(), Some("keep-me"));
}

#[test]
fn provider_label_maps_known_ids() {
    assert_eq!(provider_label("codex"), "Codex");
    assert_eq!(provider_label("claude"), "Claude");
    assert_eq!(provider_label("grok"), "Grok");
    assert_eq!(provider_label("fake"), "Fake");
    assert_eq!(provider_label("ollama"), "Ollama");
    assert_eq!(provider_label("lmstudio"), "LM Studio");
    assert_eq!(provider_label("openai_api"), "OpenAI API");
    assert_eq!(provider_label("anthropic_api"), "Anthropic API");
    assert_eq!(provider_label("custom-cli"), "custom-cli");
}
