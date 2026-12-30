//! Reads JSON as the worker does, for the files a person can edit and both programs read.
//!
//! Python's `json.loads` takes what `serde_json` refuses: `NaN`, `Infinity` and `-Infinity`; a number
//! past the range of a double (`1e400`, which it reads as infinity); half of a surrogate pair
//! written as an escape (`"\ud800"`); and lists and objects nested more than 127 deep (it reads
//! 50,000 levels). Where Core looks at a file to tell what the worker will touch, a file only the
//! worker can read would pass unseen.

use serde_json::Value;

/// How many lists and objects inside each other are kept, the document being the first. What is
/// nested deeper is one stand-in, so the levels a check looks at (a handful) are read whatever
/// is below them.
const DEPTH_LIMIT: usize = 64;

/// `text` as Python reads it, or `None` when it is not JSON for Python either. What JSON has no
/// value for is a stand-in: `1` for a number that is none or is past the range (Python takes both
/// for true, as it does `1`), `1` for a list or object past [`DEPTH_LIMIT`] levels (whatever is in
/// it), and U+FFFD for half a pair. So the value is for looking at, and never to be written back.
/// What Python refuses may be read here (what is inside a stand-in is not looked at), but nothing
/// Python reads is refused.
pub(crate) fn read_like_python(text: &str) -> Option<Value> {
    serde_json::from_str(text)
        .or_else(|_| serde_json::from_str(&with_stand_ins(text)))
        .ok()
}

fn with_stand_ins(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut in_string = false;
    // How many lists and objects the scan is in. A count, not a call per level, so a text of any
    // depth is read with the same stack.
    let mut depth = 0usize;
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
        } else if matches!(first, '[' | '{') && depth >= DEPTH_LIMIT {
            out.push_str(" 1 ");
            end_of_value(rest)
        } else if matches!(first, '[' | '{') {
            depth += 1;
            out.push(first);
            1
        } else if matches!(first, ']' | '}') {
            depth = depth.saturating_sub(1);
            out.push(first);
            1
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

/// How long the list or object `rest` starts with is: up to its closing bracket, or all of `rest`
/// when it has none. Brackets in strings are not looked at, and nothing in it is read.
fn end_of_value(rest: &str) -> usize {
    let mut open = 0usize;
    let mut in_string = false;
    let mut bytes = rest.bytes().enumerate();
    while let Some((at, byte)) = bytes.next() {
        match byte {
            b'\\' if in_string => {
                bytes.next();
            }
            b'"' => in_string = !in_string,
            b'[' | b'{' if !in_string => open += 1,
            b']' | b'}' if !in_string => {
                open -= 1;
                if open == 0 {
                    return at + 1;
                }
            }
            _ => {}
        }
    }
    rest.len()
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
    use serde_json::{json, Value};

    use super::read_like_python;

    /// `inner` inside `depth` lists.
    fn in_lists(depth: usize, inner: &str) -> String {
        format!("{}{inner}{}", "[".repeat(depth), "]".repeat(depth))
    }

    /// `inner` as the value of a key `a`, `depth` objects deep.
    fn in_objects(depth: usize, inner: &str) -> String {
        format!("{}{inner}{}", r#"{"a":"#.repeat(depth), "}".repeat(depth))
    }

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

    /// How many lists and objects `value` has inside each other along its first entries.
    fn depth_of(value: &Value) -> usize {
        let mut depth = 0;
        let mut at = value;
        loop {
            at = match at {
                Value::Array(items) if !items.is_empty() => &items[0],
                Value::Object(fields) if !fields.is_empty() => fields.values().next().unwrap(),
                _ => return depth,
            };
            depth += 1;
        }
    }

    /// How many steps into a value that is a key of the document lead to the stand-in: the document
    /// is the first level, so the last list kept is at level `DEPTH_LIMIT`.
    const KEPT: usize = super::DEPTH_LIMIT - 1;

    #[test]
    fn a_value_nested_past_the_limit_is_a_stand_in_and_the_names_beside_it_are_read() {
        for depth in [1, 63, 64, 65, 126, 127, 128, 129, 300] {
            for deep in [in_lists(depth, "1"), in_objects(depth, "1")] {
                let text = format!(r#"{{"deep": {deep}, "n": 7, "name": "x"}}"#);

                let value = read_like_python(&text).unwrap_or_else(|| panic!("depth {depth}"));

                assert_eq!(value["n"], 7, "depth {depth}");
                assert_eq!(value["name"], "x", "depth {depth}");
                // What is as deep as the limit is as written, and what is deeper may be too (a
                // text that serde_json reads is not changed): the levels a check looks at are
                // there whichever it is.
                let kept = depth_of(&value["deep"]);
                assert!(
                    kept >= depth.min(KEPT) && kept <= depth,
                    "depth {depth}: {kept}"
                );
            }
        }
    }

    #[test]
    fn what_is_past_the_limit_is_one_stand_in_for_true_wherever_the_value_is() {
        let deep = in_lists(300, "[]");
        let text = format!(r#"{{"a": {deep}, "b": [{deep}, 2], "c": {{"d": {deep}}}}}"#);

        let value = read_like_python(&text).unwrap();

        let mut inner = &value["a"];
        for _ in 0..KEPT {
            inner = &inner[0];
        }
        assert_eq!(inner, &json!(1));
        assert_eq!(value["b"][1], 2);
        assert_eq!(depth_of(&value["b"][0]), KEPT - 1);
        assert_eq!(depth_of(&value["a"]), KEPT);
        assert_eq!(depth_of(&value["c"]), KEPT);
    }

    #[test]
    fn a_deep_value_beside_what_only_python_reads_is_read_with_both_stand_ins() {
        let deep = in_objects(300, r#"[NaN, 1e400, "\ud800"]"#);
        let text = format!(
            r#"{{"x": {deep}, "y": NaN, "z": [Infinity, {deep}, -Infinity], "w": "\ud800"}}"#
        );

        let value = read_like_python(&text).unwrap();

        assert_eq!(value["y"], 1);
        assert_eq!(value["z"][0], 1);
        assert_eq!(value["z"][2], 1);
        assert_eq!(value["w"], "\u{fffd}");
        assert_eq!(depth_of(&value["x"]), KEPT);
        // What Python refuses is still refused where it is read.
        for after in [r#""y": nan"#, r#""y": [NaN,]"#, r#""y": "\u12""#] {
            let refused = format!(r#"{{"x": {deep}, {after}}}"#);
            assert_eq!(read_like_python(&refused), None, "{after}");
        }
    }

    #[test]
    fn brackets_in_strings_do_not_count_where_the_value_is_deep_or_beside_it() {
        // The text of a JSON string of brackets and a quote, which ends in a backslash.
        let brackets = r#""]]]]}}}} [[[[{{{{ \" ] \\""#;
        let entries = [
            brackets,
            r#"{"k]": "}"}"#,
            r#""\\""#,
            r#""[""#,
            r#""\u005d""#,
        ]
        .join(", ");
        let deep = in_lists(200, &format!("[{entries}]"));
        let text = format!(
            r#"{{"s": {brackets}, "deep": {deep}, "t": "[", "u": "]", "n": 3, "after": {deep}}}"#
        );

        let value = read_like_python(&text).unwrap();

        assert_eq!(value["s"], r#"]]]]}}}} [[[[{{{{ " ] \"#);
        assert_eq!(value["t"], "[");
        assert_eq!(value["u"], "]");
        assert_eq!(value["n"], 3);
        assert_eq!(depth_of(&value["deep"]), KEPT);
        assert_eq!(depth_of(&value["after"]), KEPT);
        // Brackets that are only in strings never make a value deep.
        let shallow = format!(r#"{{"s": "{}", "n": NaN}}"#, "[".repeat(1000));
        let read = read_like_python(&shallow).unwrap();
        assert_eq!(read["n"], 1);
        assert_eq!(read["s"].as_str().map(str::len), Some(1000));
    }

    #[test]
    fn a_text_that_ends_inside_a_deep_value_is_refused() {
        for text in [
            format!(r#"{{"a": {}"#, "[".repeat(300)),
            format!(r#"{{"a": {}]"#, "[".repeat(300)),
            format!(r#"{{"a": {}1{}"#, "[".repeat(300), "]".repeat(299)),
            format!(r#"{{"a": {}"\"#, "[".repeat(300)),
        ] {
            assert_eq!(read_like_python(&text), None, "{}", &text[..20]);
        }
    }

    #[test]
    fn fifty_thousand_levels_are_read_without_the_stack_of_a_thread_running_out() {
        // A small stack: a scan that goes into each level would not fit in it.
        let read = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| {
                let lists = format!(r#"{{"a": {}, "n": 5}}"#, in_lists(50_000, "NaN"));
                let objects = format!(r#"{{"a": {}, "n": 6}}"#, in_objects(50_000, "1e400"));
                let mixed = format!(
                    r#"{{"n": 7, "a": {}}}"#,
                    r#"[{"a":"#.repeat(25_000) + "0" + &"}]".repeat(25_000)
                );
                [lists, objects, mixed].map(|text| read_like_python(&text))
            })
            .unwrap()
            .join()
            .unwrap();

        for (value, n) in read.into_iter().zip([5, 6, 7]) {
            assert_eq!(value.unwrap()["n"], n);
        }
    }
}
