//! Reads JSON as the worker does, for the files a person can edit and both programs read.
//!
//! Python's `json.loads` takes three things `serde_json` refuses: `NaN`, `Infinity` and
//! `-Infinity`; a number past the range of a double (`1e400`, which it reads as infinity); and half
//! of a surrogate pair written as an escape (`"\ud800"`). Where Core looks at a file to tell what
//! the worker will touch, a file only the worker can read would pass unseen.

use serde_json::Value;

/// `text` as Python reads it, or `None` when it is not JSON for Python either. What JSON has no
/// value for is a stand-in: `1` for a number that is none or is past the range (Python takes both
/// for true, as it does `1`), and U+FFFD for half a pair. So the value is for looking at, and never
/// to be written back. Lists and objects more than 127 deep are not read.
pub(crate) fn read_like_python(text: &str) -> Option<Value> {
    serde_json::from_str(text)
        .or_else(|_| serde_json::from_str(&with_stand_ins(text)))
        .ok()
}

fn with_stand_ins(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut in_string = false;
    while let Some(first) = rest.chars().next() {
        let taken = if in_string {
            match first {
                '\\' => {
                    let (escape, half_a_pair) = escape_at(rest);
                    out.push_str(if half_a_pair { "\\ufffd" } else { escape });
                    escape.len()
                }
                _ => {
                    in_string = first != '"';
                    out.push(first);
                    first.len_utf8()
                }
            }
        } else if let Some(name) = ["NaN", "Infinity", "-Infinity"]
            .into_iter()
            .find(|name| rest.starts_with(name))
        {
            out.push_str(" 1 ");
            name.len()
        } else if first == '-' || first.is_ascii_digit() {
            let end = rest
                .find(|c: char| !matches!(c, '0'..='9' | '+' | '-' | '.' | 'e' | 'E'))
                .unwrap_or(rest.len());
            let number = &rest[..end];
            let too_big = number.parse::<f64>().is_ok_and(f64::is_infinite);
            out.push_str(if too_big { " 1 " } else { number });
            end
        } else {
            in_string = first == '"';
            out.push(first);
            first.len_utf8()
        };
        rest = &rest[taken..];
    }
    out
}

/// The escape `rest` starts with (both halves of a surrogate pair), and whether it is half a pair.
fn escape_at(rest: &str) -> (&str, bool) {
    let unit = |at: usize| {
        let digits = rest.get(at..)?.strip_prefix("\\u")?.get(..4)?;
        u16::from_str_radix(digits, 16).ok()
    };
    match unit(0) {
        Some(0xD800..=0xDBFF) if matches!(unit(6), Some(0xDC00..=0xDFFF)) => (&rest[..12], false),
        Some(0xD800..=0xDFFF) => (&rest[..6], true),
        Some(_) => (&rest[..6], false),
        None => {
            let next = rest[1..].chars().next().map_or(0, char::len_utf8);
            (&rest[..1 + next], false)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::read_like_python;

    #[test]
    fn what_only_python_reads_is_read_with_stand_ins() {
        for (text, value) in [
            (r#"{"a": NaN, "b": 2}"#, json!({"a": 1, "b": 2})),
            ("[Infinity,-Infinity]", json!([1, 1])),
            ("[1e400, -1E+400, 1.5, -2]", json!([1, 1, 1.5, -2])),
            (
                r#"{"\ud800": "x\udc00y"}"#,
                json!({"\u{fffd}": "x\u{fffd}y"}),
            ),
            // The rest of the text stays as it is, next to one of them.
            (
                r#"[NaN, "NaN 1e400", "\"NaN", "\\", "\ud83d\ude00", "é\n\u00e9"]"#,
                json!([1, "NaN 1e400", "\"NaN", "\\", "😀", "é\né"]),
            ),
            (r#"["\ud800\ud83d\ude00", NaN]"#, json!(["\u{fffd}😀", 1])),
        ] {
            assert_eq!(read_like_python(text), Some(value), "{text}");
        }
    }

    #[test]
    fn what_python_refuses_is_not_read() {
        for text in [
            "",
            "not json",
            "{",
            "nan",
            "[5NaN]",
            "[NaN",
            "[NaN,]",
            "\"\\",
            "[\"\\u12",
            "[NaN, \"\\ud8é\"]",
        ] {
            assert_eq!(read_like_python(text), None, "{text}");
        }
    }
}
