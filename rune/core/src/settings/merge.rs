//! `settings.json` as a document that keeps every value's own text, and the merge of an edit
//! into it.
//!
//! A value nobody edited is written back exactly as it was read: a number too large for a float,
//! `1.0` as distinct from `1`, an escape in a string. Objects are held key by key, in the file's
//! order, so that an edit can change one of their keys.
//!
//! Each value of the file is read on its own. One that is valid JSON and can't be held (a number
//! past what a float can say, half of a surrogate pair, nesting past `serde_json`'s limit) is
//! kept as it is written and costs no other value anything.

use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

/// What v0.6.3 writes for its default settings: the document a save starts from when there is
/// no file to merge into.
const DEFAULTS: &str = r#"{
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

enum Node {
    Object(Vec<(String, Node)>),
    /// A value as the file has it.
    Written(Box<RawValue>),
    /// A value an edit put here.
    Edited(Value),
}

pub(super) struct Document(Node);

impl Document {
    /// The document `bytes` hold and the values of it that can be held, or `None` if they
    /// aren't a JSON object.
    pub(super) fn parse(bytes: &[u8]) -> Option<(Document, Map<String, Value>)> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut values = Map::new();
        let mut entries = Vec::new();
        for (key, written) in object(text)? {
            let node = match serde_json::from_str(written.get()) {
                Ok(value) => {
                    values.insert(key.clone(), value);
                    // Reading the value bounded its nesting, so this can't run out of stack.
                    node(written)?
                }
                Err(_) => Node::Written(written),
            };
            entries.push((key, node));
        }
        Some((Document(Node::Object(entries)), values))
    }

    pub(super) fn defaults() -> Document {
        Document::parse(DEFAULTS.as_bytes())
            .expect("the defaults are a JSON object")
            .0
    }

    /// Changes here what `edited` changes from `loaded`, and nothing else. Objects merge key by
    /// key, anything else is replaced whole, and a key the edit removed is removed.
    ///
    /// The entries of an edited list are therefore written anew, and a number too large for a
    /// float inside one loses digits.
    pub(super) fn merge(&mut self, loaded: &Map<String, Value>, edited: &Map<String, Value>) {
        if let Node::Object(file) = &mut self.0 {
            merge_into(file, loaded, edited);
        }
    }

    /// The value of `key` as JSON text.
    pub(super) fn text_of(&self, key: &str) -> Option<String> {
        let Node::Object(entries) = &self.0 else {
            return None;
        };
        let (_, node) = entries.iter().find(|(k, _)| k == key)?;
        serde_json::to_string(node).ok()
    }

    /// The value of `key`, if there is one and it can be held.
    pub(super) fn value(&self, key: &str) -> Option<Value> {
        serde_json::from_str(&self.text_of(key)?).ok()
    }

    /// Every value that can be held.
    pub(super) fn values(&self) -> Map<String, Value> {
        let Node::Object(entries) = &self.0 else {
            return Map::new();
        };
        entries
            .iter()
            .filter_map(|(key, _)| Some((key.clone(), self.value(key)?)))
            .collect()
    }

    /// Gives `key` this value. A value that is already so keeps its own text.
    pub(super) fn set(&mut self, key: &str, value: Value) {
        if self.value(key).as_ref() == Some(&value) {
            return;
        }
        let Node::Object(entries) = &mut self.0 else {
            return;
        };
        match entries.iter_mut().find(|(k, _)| k == key) {
            Some(entry) => entry.1 = Node::Edited(value),
            None => entries.push((key.to_string(), Node::Edited(value))),
        }
    }

    pub(super) fn to_text(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(&self.0)
    }
}

fn merge_into(
    file: &mut Vec<(String, Node)>,
    loaded: &Map<String, Value>,
    edited: &Map<String, Value>,
) {
    for (key, new) in edited {
        let old = loaded.get(key);
        if old == Some(new) {
            continue;
        }
        let there = file
            .iter_mut()
            .find(|(k, _)| k == key)
            .map(|(_, node)| node);
        match (there, old, new) {
            (Some(Node::Object(inner)), Some(Value::Object(old)), Value::Object(new)) => {
                merge_into(inner, old, new)
            }
            (Some(there), _, _) => *there = Node::Edited(new.clone()),
            (None, _, _) => file.push((key.clone(), Node::Edited(new.clone()))),
        }
    }
    file.retain(|(key, _)| !loaded.contains_key(key) || edited.contains_key(key));
}

/// An object key by key, anything else as it is written.
fn node(written: Box<RawValue>) -> Option<Node> {
    if !written.get().starts_with('{') {
        return Some(Node::Written(written));
    }
    let entries = object(written.get())?
        .into_iter()
        .map(|(key, value)| Some((key, node(value)?)))
        .collect::<Option<_>>()?;
    Some(Node::Object(entries))
}

/// The keys of the object `text` holds with their values' text, in order, or `None` if it isn't
/// well-formed JSON with an object on top. A repeated key keeps its first place and its last
/// value, as `serde_json` reads it. However deep a value nests, this takes no more stack.
fn object(text: &str) -> Option<Vec<(String, Box<RawValue>)>> {
    let Written(written) = serde_json::from_str(text).ok()?;
    Some(written)
}

struct Written(Vec<(String, Box<RawValue>)>);

impl<'de> Deserialize<'de> for Written {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries;

        impl<'de> Visitor<'de> for Entries {
            type Value = Written;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Written, A::Error> {
                let mut entries: Vec<(String, Box<RawValue>)> = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, Box<RawValue>>()? {
                    match entries.iter_mut().find(|(k, _)| *k == key) {
                        Some(entry) => entry.1 = value,
                        None => entries.push((key, value)),
                    }
                }
                Ok(Written(entries))
            }
        }

        deserializer.deserialize_map(Entries)
    }
}

impl Serialize for Node {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Node::Object(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, node) in entries {
                    map.serialize_entry(key, node)?;
                }
                map.end()
            }
            Node::Written(value) => value.serialize(serializer),
            Node::Edited(value) => value.serialize(serializer),
        }
    }
}
