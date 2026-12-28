//! Class settings (icon, colour, exam date, lecture units), `.arbor/courses.json`.
//!
//! The Python worker writes the file; Core only reads it, as v0.6.3 did, and builds the
//! `--fields` the worker's `course-meta set` takes. Both come with their keys in alphabetical order,
//! as v0.6.3's did. The file is
//! `{"version":1,"courses":{"<class>":{icon,color,exam_date,units}}}`. How it reads when it isn't
//! what it should be: a file that is missing, can't be read, doesn't parse, isn't an object or has
//! no `courses` object reads as no classes; it is never repaired.

use std::fs;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::ApiError;
use crate::json_keys::sorted_keys;
use crate::library_paths::resolve_in_root;

fn empty_courses_map() -> Value {
    json!({})
}

/// The `courses` object of the file in `root`: what is set for each class.
///
/// Errors: `Invalid` "Invalid path" when the file leads out of the library.
pub fn read_course_meta(root: &Path) -> Result<Value, ApiError> {
    let relative = Path::new(".arbor").join("courses.json");
    // Nothing to read, whatever the reason (no library folder, a link to nothing): no classes.
    if !root.join(&relative).is_file() {
        return Ok(empty_courses_map());
    }
    let path = resolve_in_root(root, relative)?;
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(empty_courses_map());
    };
    let Ok(doc) = serde_json::from_str::<Value>(&text) else {
        return Ok(empty_courses_map());
    };
    Ok(doc
        .get("courses")
        .filter(|courses| courses.is_object())
        .map(sorted_keys)
        .unwrap_or_else(empty_courses_map))
}

/// Builds `--fields` JSON for `course-meta set`.
///
/// When only icon/color are in play (`exam_date` and `units` are both `None`), icon and color
/// are always sent (null means clear) to match today's frontend.
///
/// When `exam_date` or `units` is `Some`, only keys that are `Some` are sent so partial updates
/// do not wipe other fields. `exam_date: Some("")` clears; `units: Some({})` clears.
pub fn course_meta_fields_for_command(
    icon: Option<&str>,
    color: Option<&str>,
    exam_date: Option<&str>,
    units: Option<&Map<String, Value>>,
) -> Result<String, ApiError> {
    let mut obj = Map::new();
    if exam_date.is_some() || units.is_some() {
        if let Some(v) = icon {
            obj.insert("icon".into(), json!(v));
        }
        if let Some(v) = color {
            obj.insert("color".into(), json!(v));
        }
        if let Some(v) = exam_date {
            obj.insert("exam_date".into(), json!(v));
        }
        if let Some(v) = units {
            obj.insert("units".into(), json!(v));
        }
    } else {
        obj.insert("icon".into(), json!(icon));
        obj.insert("color".into(), json!(color));
    }
    serde_json::to_string(&sorted_keys(&Value::Object(obj)))
        .map_err(|e| ApiError::io(e.to_string()))
}
