//! The class settings of the courses group: icon, colour, exam date and the unit each lecture is
//! filed under, in `.arbor/courses.json`. The worker writes the file; Core reads it.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::api::paths;
use crate::api::{call, typed, worker_files, worker_json, READ_COURSE_META, SET_COURSE_META};
use crate::course_meta::{course_meta_fields_for_command, read_course_meta as read_courses_file};
use crate::error::ApiError;
use crate::role::assert_can_write;
use crate::Core;

/// What is set for one class. What a file holds beyond these fields is in `extra`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CourseMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exam_date: Option<String>,
    /// The unit of each digest (`digests/<file>.md`) that was filed by hand.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<BTreeMap<String, String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl CourseMeta {
    /// One class's entry of the file. A field of the wrong type reads as not set, and so does
    /// everything of an entry that is no object: it hides nothing else of the class or the file.
    fn of(entry: Value) -> CourseMeta {
        let Value::Object(mut fields) = entry else {
            return CourseMeta::default();
        };
        let mut text = |name: &str| match fields.remove(name) {
            Some(Value::String(text)) => Some(text),
            _ => None,
        };
        let (icon, color, exam_date) = (text("icon"), text("color"), text("exam_date"));
        let units = match fields.remove("units") {
            Some(Value::Object(units)) => Some(
                units
                    .into_iter()
                    .filter_map(|(digest, unit)| match unit {
                        Value::String(unit) => Some((digest, unit)),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        };
        CourseMeta {
            icon,
            color,
            exam_date,
            units,
            extra: fields,
        }
    }
}

/// What is set for each class, by class name.
pub type CourseMetas = BTreeMap<String, CourseMeta>;

/// The settings in a `courses` object, from the file or as the worker prints it.
fn course_metas(courses: BTreeMap<String, Value>) -> CourseMetas {
    courses
        .into_iter()
        .map(|(course, entry)| (course, CourseMeta::of(entry)))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadCourseMetaArgs {
    pub root: String,
}

/// The settings of every class that has any. A file that is missing or is not what it should be
/// reads as no settings, a field of the wrong type as not set, and neither is ever repaired.
///
/// Errors: `Invalid` "Invalid path" when the file leads out of the library.
pub fn read_course_meta(core: &Core, args: ReadCourseMetaArgs) -> Result<CourseMetas, ApiError> {
    call(core, &READ_COURSE_META, args, |_core, args| {
        let root = paths::existing_library(&args.root)?;
        let value = read_courses_file(&root)?;
        Ok(course_metas(typed(value)?))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetCourseMetaArgs {
    pub root: String,
    pub course: String,
    pub icon: Option<String>,
    pub color: Option<String>,
    pub exam_date: Option<String>,
    pub units: Option<BTreeMap<String, String>>,
}

/// Changes the settings of one class and returns the settings of every class. With only `icon`
/// and `color` both are set (`None` clears); once `exam_date` or `units` is given, only what is
/// given changes, and `exam_date: Some("")` or empty `units` clears.
///
/// Errors: `Invalid` for a class that is not one plain name and, for a viewer of a shared library,
/// v0.6.3's refusal (before anything is read or made); "Invalid path" for a link that leaves the
/// library; the worker's text for a value it refuses.
pub fn set_course_meta(core: &Core, args: SetCourseMetaArgs) -> Result<CourseMetas, ApiError> {
    call(core, &SET_COURSE_META, args, |core, args| {
        paths::course(&args.course)?;
        let root = paths::existing_library(&args.root)?;
        let units: Option<Map<String, Value>> = args.units.as_ref().map(|units| {
            units
                .iter()
                .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                .collect()
        });
        let fields = course_meta_fields_for_command(
            args.icon.as_deref(),
            args.color.as_deref(),
            args.exam_date.as_deref(),
            units.as_ref(),
        )?;
        assert_can_write(core.git(), &root)?;
        worker_files::course_meta(&root)?;
        let sub = vec![
            "course-meta".to_string(),
            "set".to_string(),
            "--root".to_string(),
            root.to_string_lossy().into_owned(),
            "--course".to_string(),
            args.course.clone(),
            "--fields".to_string(),
            fields,
        ];
        Ok(course_metas(typed(worker_json(core, &sub)?)?))
    })
}
