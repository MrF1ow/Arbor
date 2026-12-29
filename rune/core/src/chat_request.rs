//! What a question to the chat worker is: the passage the asker picked, the size limit on it, and
//! the JSON the worker reads from its standard input, as v0.6.3 made it.

use serde_json::{json, Value};

use crate::error::ApiError;
use crate::json_keys::sorted_keys;
use crate::names::LIBRARY_CHAT_SCOPE;

/// The longest passage ("Ask about this") a question may carry, in characters.
pub const CHAT_FOCUS_TEXT_REJECT_CHARS: usize = 100_000;

/// A passage of one lecture that a question is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatFocus {
    /// `<class>/digests/<file>.md`.
    pub digest: String,
    /// The heading the passage is under, when it has one.
    pub heading: Option<String>,
    pub text: String,
}

/// Refuses a passage of more than [`CHAT_FOCUS_TEXT_REJECT_CHARS`] characters.
pub fn validate_chat_focus_text(text: &str) -> Result<(), ApiError> {
    if text.chars().count() > CHAT_FOCUS_TEXT_REJECT_CHARS {
        return Err(ApiError::invalid(format!(
            "focus text exceeds maximum size ({CHAT_FOCUS_TEXT_REJECT_CHARS} characters)"
        )));
    }
    Ok(())
}

/// The request the worker reads: the library, the class (none for the whole library, so that
/// retrieval spans every class), the question, the mode, the provider and model, the history, and
/// the lectures and the passage when there are any. The passage is trimmed.
#[allow(clippy::too_many_arguments)]
pub fn chat_worker_stdin_payload(
    root: &str,
    course: &str,
    question: &str,
    mode: &str,
    provider: &str,
    model: &str,
    history: &[Value],
    digests: Option<&[String]>,
    focus: Option<&ChatFocus>,
) -> Value {
    let course_value = if course == LIBRARY_CHAT_SCOPE {
        Value::Null
    } else {
        json!(course)
    };
    let mut payload = json!({
        "root": root,
        "course": course_value,
        "question": question,
        "mode": mode,
        "provider": provider,
        "model": model,
        "history": history,
    });
    if let Some(list) = digests.filter(|forms| !forms.is_empty()) {
        payload["digests"] = json!(list);
    }
    if let Some(focus) = focus {
        let mut focus_object = json!({
            "digest": focus.digest,
            "text": focus.text.trim(),
        });
        if let Some(heading) = &focus.heading {
            focus_object["heading"] = json!(heading);
        }
        payload["focus"] = focus_object;
    }
    payload
}

/// `payload` as the text the worker's standard input gets: compact, the keys of every object in
/// alphabetical order, as v0.6.3's JSON had them.
pub fn chat_request_text(payload: &Value) -> Result<String, ApiError> {
    serde_json::to_string(&sorted_keys(payload)).map_err(|error| ApiError::io(error.to_string()))
}
