//! The judge of `parity_list.rs`: the ids the inventory lists, the rows of `PARITY.md`, and the
//! functions a Rust source defines.

use std::collections::HashSet;

const HEADER: &str = "| id | item | phase | proof |";

/// The inventory item that lists several keys in one line, `;` apart. Each key gets its own sub-row.
const KEYS_ITEM: &str = "U3.6";

/// The ids of the inventory's numbered items, `U<section>.<number>`, split into those a row is owed
/// for and those the inventory marks "Not ported", and how many keys the `KEYS_ITEM` line lists.
fn inventory_ids(inventory: &str) -> (Vec<String>, Vec<String>, usize) {
    let (mut ported, mut not_ported, mut keys) = (Vec::new(), Vec::new(), 0);
    let mut section = None;
    for line in inventory.lines() {
        if let Some(rest) = line.strip_prefix("## U") {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            section = (!digits.is_empty()).then_some(digits);
        } else if line.starts_with('#') {
            section = None;
        }
        let Some(section) = &section else { continue };
        let digits: String = line.chars().take_while(char::is_ascii_digit).collect();
        let text = line[digits.len()..].strip_prefix(". ");
        let (false, Some(text)) = (digits.is_empty(), text) else {
            continue;
        };
        let id = format!("U{section}.{digits}");
        if text.starts_with("Not ported") {
            not_ported.push(id);
        } else {
            if id == KEYS_ITEM {
                keys = text.split(';').filter(|key| !key.trim().is_empty()).count();
            }
            ported.push(id);
        }
    }
    (ported, not_ported, keys)
}

/// The inventory item (`U2.19`) a row id (`U2.19`, `U2.19.3`) belongs to, or `None` when the id is not
/// `U` and at least two numbers joined by dots.
fn item_of(id: &str) -> Option<String> {
    let numbers: Vec<&str> = id.strip_prefix('U')?.split('.').collect();
    let all_digits = numbers
        .iter()
        .all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
    (numbers.len() >= 2 && all_digits).then(|| format!("U{}.{}", numbers[0], numbers[1]))
}

/// The cells of a table line.
fn cells(line: &str) -> Vec<&str> {
    line.trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .map(str::trim)
        .collect()
}

/// Whether a line is a table rule line: four cells of dashes, with optional alignment colons.
fn is_rule_line(line: &str) -> bool {
    let cells = cells(line);
    line.starts_with('|')
        && cells.len() == 4
        && cells.iter().all(|cell| {
            let dashes = cell.trim_start_matches(':').trim_end_matches(':');
            !dashes.is_empty() && dashes.chars().all(|c| c == '-')
        })
}

/// What a table line outside the one table is, if it is a row or a header of a parity table.
fn stray_kind(line: &str) -> Option<&'static str> {
    if !line.starts_with('|') {
        return None;
    }
    let first = cells(line)[0];
    let is_row = first
        .strip_prefix('U')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    if is_row {
        Some("a row")
    } else if first == "id" {
        Some("a second table header")
    } else {
        None
    }
}

fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The violations of `PARITY.md` (`parity`) against the inventory (`inventory`), given the `fn` names
/// found under `rune/` (`fns`) and the scene names (`scenes`).
pub fn judge(inventory: &str, parity: &str, fns: &HashSet<String>, scenes: &[&str]) -> Vec<String> {
    let (ported, not_ported, keys) = inventory_ids(inventory);
    if ported.is_empty() {
        return vec!["the inventory lists no numbered items".to_string()];
    }
    let lines: Vec<&str> = parity.lines().map(str::trim).collect();
    let Some(header) = lines.iter().position(|line| *line == HEADER) else {
        return vec![format!("no table header `{HEADER}`")];
    };
    if !lines.get(header + 1).is_some_and(|line| is_rule_line(line)) {
        return vec![
            "the line after the table header must be the rule line `|---|---|---|---|`".to_string(),
        ];
    }
    // the header, its rule line, then the rows up to the first line that is not a table line
    let table: Vec<&str> = lines
        .iter()
        .skip(header + 2)
        .take_while(|line| line.starts_with('|'))
        .copied()
        .collect();
    if table.is_empty() {
        return vec!["the table has no rows".to_string()];
    }
    let mut out = Vec::new();
    // a row or a header the table's end leaves out would never be read
    let table_end = header + 2 + table.len();
    for (index, line) in lines.iter().enumerate() {
        if (header..table_end).contains(&index) {
            continue;
        }
        if let Some(kind) = stray_kind(line) {
            out.push(format!(
                "line {}: {kind} outside the table (`{line}`): every row goes in the one table, right under the header",
                index + 1
            ));
        }
    }
    let mut seen = HashSet::new();
    let mut covered = HashSet::new();
    for line in table {
        let cells = cells(line);
        if cells.len() != 4 {
            out.push(format!("`{line}`: {} cells, wanted 4", cells.len()));
            continue;
        }
        let (id, phase, proof) = (cells[0], cells[2], cells[3]);
        match item_of(id) {
            None => {
                out.push(format!("{id}: malformed id"));
                continue;
            }
            Some(item) if not_ported.contains(&item) => out.push(format!("{id}: not ported")),
            Some(item) if !ported.contains(&item) => {
                out.push(format!("{id}: not in the inventory"))
            }
            Some(item) => {
                covered.insert(item);
            }
        }
        if !seen.insert(id.to_string()) {
            out.push(format!("{id}: duplicate id"));
        }
        let phase_digits = phase.strip_prefix('P').unwrap_or("");
        if phase_digits.is_empty() || !phase_digits.chars().all(|c| c.is_ascii_digit()) {
            out.push(format!("{id}: malformed phase {phase:?}, wanted P<number>"));
        }
        if proof != "pending" {
            for name in proof.split(',').map(str::trim) {
                if !is_name(name) || name == "pending" {
                    out.push(format!("{id}: malformed proof {proof:?}"));
                    break;
                }
                if !fns.contains(name) && !scenes.contains(&name) {
                    out.push(format!("{id}: proof {name} matches no fn or scene"));
                }
            }
        }
    }
    for id in &ported {
        // the keys item is owed a sub-row per key, whatever else is in the table
        if id == KEYS_ITEM {
            for key in 1..=keys {
                let key_id = format!("{id}.{key}");
                if !seen.contains(&key_id) {
                    out.push(format!("{key_id}: no row"));
                }
            }
        } else if !covered.contains(id) {
            out.push(format!("{id}: no row"));
        }
    }
    out
}

enum Token {
    Ident(String),
    Other,
}

/// The identifiers and the other tokens of a Rust source, with comments dropped and a string or a
/// char literal taken as one other token.
fn tokens(source: &str) -> Vec<Token> {
    let chars: Vec<char> = source.chars().collect();
    let at = |i: usize| chars.get(i).copied().unwrap_or('\0');
    let (mut out, mut i) = (Vec::new(), 0);
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '/' && at(i + 1) == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && at(i + 1) == '*' {
            let mut depth = 0;
            while i < chars.len() {
                if chars[i] == '/' && at(i + 1) == '*' {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && at(i + 1) == '/' {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if c == '"' {
            i = after_string(&chars, i);
            out.push(Token::Other);
        } else if c == '\'' {
            // a char literal ('x' or '\n'), else a lifetime
            let end = if at(i + 1) == '\\' {
                (i + 3..chars.len())
                    .find(|&j| chars[j] == '\'')
                    .map(|j| j + 1)
            } else {
                (at(i + 2) == '\'').then_some(i + 3)
            };
            i = end.unwrap_or(i + 1);
            out.push(Token::Other);
        } else if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let hashes = (i..chars.len()).take_while(|&j| chars[j] == '#').count();
            if matches!(word.as_str(), "r" | "br" | "cr") && at(i + hashes) == '"' {
                i = after_raw_string(&chars, i + hashes + 1, hashes);
                out.push(Token::Other);
            } else if c.is_ascii_digit() {
                out.push(Token::Other);
            } else {
                out.push(Token::Ident(word));
            }
        } else {
            i += 1;
            out.push(Token::Other);
        }
    }
    out
}

/// The index after the string whose opening quote is at `start`.
fn after_string(chars: &[char], start: usize) -> usize {
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '"' => return i + 1,
            _ => i += 1,
        }
    }
    chars.len()
}

/// The index after a raw string with `hashes` hashes whose body starts at `body`.
fn after_raw_string(chars: &[char], body: usize, hashes: usize) -> usize {
    let closing: Vec<char> = std::iter::once('"')
        .chain(std::iter::repeat_n('#', hashes))
        .collect();
    (body..chars.len())
        .find(|&i| chars[i..].starts_with(&closing))
        .map_or(chars.len(), |i| i + closing.len())
}

/// The names of the functions a Rust source defines: an identifier after the word `fn`, outside a
/// comment, a string and a char literal.
pub fn fn_names(source: &str) -> Vec<String> {
    tokens(source)
        .windows(2)
        .filter_map(|pair| match pair {
            [Token::Ident(keyword), Token::Ident(name)] if keyword == "fn" => Some(name.clone()),
            _ => None,
        })
        .collect()
}
