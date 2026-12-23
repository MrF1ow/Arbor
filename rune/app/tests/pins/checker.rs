//! The judge of `pins.rs`: the pinned Rune repo and rev, the approved-crate list, and the checks of one
//! `Cargo.toml` and of `Cargo.lock`.

pub const REPO: &str = "https://github.com/anomalyco/rune";
pub const REV: &str = "dd6fc49d";
/// The one registry a locked crate may come from, as Cargo writes it in `Cargo.lock`.
pub const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

pub struct Pins<'a> {
    pub approved: &'a [(String, String)],
}

const DEP_TABLES: [&str; 5] = [
    "dependencies",
    "dev-dependencies",
    "build-dependencies",
    "dev_dependencies",
    "build_dependencies",
];

/// The violations of one manifest. `dir` is the manifest's folder inside `rune/` ("" for the root).
pub fn check_manifest(pins: &Pins, dir: &str, manifest: &str) -> Vec<String> {
    let doc: toml::Table = match manifest.parse() {
        Ok(doc) => doc,
        Err(error) => return vec![format!("the manifest does not parse: {error}")],
    };
    let mut out = Vec::new();
    for section in ["patch", "replace"] {
        if doc.contains_key(section) {
            out.push(format!("a [{section}] section is not allowed"));
        }
    }
    if let Some(workspace) = doc.get("workspace") {
        out.extend(judge_workspace(dir, workspace));
    }
    let mut tables: Vec<(String, &toml::Table)> = Vec::new();
    for key in DEP_TABLES {
        if let Some(table) = doc.get(key).and_then(toml::Value::as_table) {
            tables.push((key.to_string(), table));
        }
    }
    if let Some(table) = doc
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table)
    {
        tables.push(("workspace.dependencies".to_string(), table));
    }
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for (cfg, target) in targets {
            for key in DEP_TABLES {
                if let Some(table) = target.get(key).and_then(toml::Value::as_table) {
                    tables.push((format!("target.{cfg}.{key}"), table));
                }
            }
        }
    }
    for (place, table) in tables {
        for (name, spec) in table {
            if let Some(why) = judge_dependency(pins, dir, name, spec) {
                out.push(format!("[{place}] {name}: {why}"));
            }
        }
    }
    out
}

/// The `[workspace]` of a manifest. Only the root may have one (a nested one has a `Cargo.lock` of its
/// own that no check reads). Every `members` and `default-members` entry has to stay inside `rune/` and
/// out of the folders the manifest walk skips, and no glob in one may be able to match such a folder:
/// a member in a skipped folder builds with Cargo but its manifest is never judged. (`exclude` takes a
/// folder out of the build, not out of the walk, so it can hide nothing and isn't judged.)
fn judge_workspace(dir: &str, workspace: &toml::Value) -> Vec<String> {
    if !dir.is_empty() {
        return vec![format!(
            "{dir}: a [workspace] outside the root manifest has a Cargo.lock of its own that no check reads"
        )];
    }
    let mut out = Vec::new();
    for key in ["members", "default-members"] {
        let Some(list) = workspace.get(key) else {
            continue;
        };
        let Some(list) = list.as_array() else {
            out.push(format!("[workspace] {key} is not a list"));
            continue;
        };
        for entry in list {
            let Some(entry) = entry.as_str() else {
                out.push(format!(
                    "[workspace] {key} has an entry that is not a string"
                ));
                continue;
            };
            if let Some(why) = judge_path("", entry) {
                out.push(format!("[workspace] {key} {entry:?}: {why}"));
            } else if let Some(part) = entry.split('/').find(|part| glob_can_match_skipped(part)) {
                out.push(format!(
                    "[workspace] {key} {entry:?}: the glob {part} can match a folder the manifest walk skips"
                ));
            }
        }
    }
    out
}

/// Whether a path part with a glob in it can match `target` or a dot folder: what it matches is
/// unknown past its literal start, so only a start that is none of those is safe.
fn glob_can_match_skipped(part: &str) -> bool {
    let Some(at) = part.find(['*', '?', '[']) else {
        return false;
    };
    let start = &part[..at];
    start.is_empty() || start.starts_with('.') || "target".starts_with(start)
}

fn judge_dependency(pins: &Pins, dir: &str, name: &str, spec: &toml::Value) -> Option<String> {
    let table = match spec {
        toml::Value::String(req) => return judge_crate(pins, name, req),
        toml::Value::Table(table) => table,
        _ => return Some("is not a version or a table".to_string()),
    };
    if table.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
        return None;
    }
    let text = |key: &str| table.get(key).and_then(toml::Value::as_str);
    if let Some(url) = text("git") {
        if url != REPO {
            return Some(format!(
                "git source {url} is not the pinned Rune repo {REPO}, spelt exactly so"
            ));
        }
        if table.contains_key("branch") {
            return Some("is on a git branch, not the pinned rev".to_string());
        }
        if table.contains_key("tag") {
            return Some("is on a git tag, not the pinned rev".to_string());
        }
        return match text("rev") {
            Some(REV) => None,
            Some(other) => Some(format!("rev {other} is not the pinned rev {REV}")),
            None => Some(format!("has no rev, the pinned rev is {REV}")),
        };
    }
    if let Some(path) = text("path") {
        return judge_path(dir, path);
    }
    if table.contains_key("registry") || table.contains_key("registry-index") {
        return Some("comes from another registry".to_string());
    }
    let package = text("package").unwrap_or(name);
    match text("version") {
        Some(req) => judge_crate(pins, package, req),
        None => Some(format!("{package} has no version")),
    }
}

fn judge_crate(pins: &Pins, package: &str, req: &str) -> Option<String> {
    if !pins.approved.iter().any(|(name, _)| name == package) {
        return Some(format!("{package} is not on the approved list"));
    }
    let major = match single_major(req) {
        Ok(major) => major,
        Err(why) => return Some(format!("{package} {req:?} {why}")),
    };
    if pins
        .approved
        .iter()
        .any(|(name, listed)| name == package && *listed == major)
    {
        return None;
    }
    Some(format!("{package} {major} is not an approved major"))
}

/// The one major a requirement allows. Only a bare, caret, tilde or `=` requirement with a full major
/// (and for 0.x a minor) can say that: `>=4`, `<1`, `>=1, <3` and `1.*` admit more than one major, so
/// they are refused, not judged by their first comparator.
fn single_major(req: &str) -> Result<String, &'static str> {
    let req = req.trim();
    if req.contains(',') {
        return Err(
            "has more than one comparator, which can admit a version outside the listed major",
        );
    }
    let version = req.trim_start_matches(['^', '~', '=', '<', '>']);
    let op = &req[..req.len() - version.len()];
    if !["", "^", "~", "="].contains(&op) {
        return Err("is open-ended or bounded above only, so it can admit a version outside the listed major");
    }
    let version = version.trim();
    if version.contains(['*', 'x', 'X']) {
        return Err("is a wildcard, which admits more than one major");
    }
    major_of(version).ok_or("names no major to judge")
}

/// The major as Cargo reads it for the version `version`: `1` for `1.2`, `0.8` for `0.8.2`.
fn major_of(version: &str) -> Option<String> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?;
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if major != "0" {
        return Some(major.to_string());
    }
    let minor = parts
        .next()
        .filter(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_digit()))?;
    if minor != "0" {
        return Some(format!("0.{minor}"));
    }
    let patch = parts
        .next()
        .filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))?;
    Some(format!("0.0.{patch}"))
}

/// What the manifest walk of `pins.rs` skips: `target` and every dot folder.
pub fn walk_skips(folder: &str) -> bool {
    folder == "target" || (folder.starts_with('.') && folder != "." && folder != "..")
}

/// A path dependency passes while it stays inside `rune/` and out of the folders the manifest walk
/// skips, where a manifest would go unjudged.
fn judge_path(dir: &str, path: &str) -> Option<String> {
    if path.starts_with('/') || path.contains('\\') {
        return Some(format!("path {path} is not inside rune/"));
    }
    if let Some(folder) = path.split('/').find(|part| walk_skips(part)) {
        return Some(format!(
            "path {path} goes into {folder}, a folder the manifest walk skips, so its manifest would go unjudged"
        ));
    }
    let mut depth = dir.split('/').filter(|part| !part.is_empty()).count() as i64;
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => depth -= 1,
            _ => depth += 1,
        }
        if depth < 0 {
            return Some(format!("path {path} leaves rune/"));
        }
    }
    None
}

/// The violations of `Cargo.lock`: every git source is the pinned Rune repo at the pinned rev, no
/// patch was left unused, and every package a workspace member depends on directly comes from crates.io
/// or the pinned Rune repo, a crates.io one at a listed major (a requirement the manifest check judges
/// can still resolve elsewhere).
pub fn check_lock(pins: &Pins, lock: &str) -> Vec<String> {
    let doc: toml::Table = match lock.parse() {
        Ok(doc) => doc,
        Err(error) => return vec![format!("Cargo.lock does not parse: {error}")],
    };
    let mut out = Vec::new();
    if doc.contains_key("patch") {
        out.push("Cargo.lock records a [patch]".to_string());
    }
    let packages = doc
        .get("package")
        .and_then(toml::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let text = |package: &toml::Value, key: &str| {
        package
            .get(key)
            .and_then(toml::Value::as_str)
            .map(str::to_string)
    };
    for package in &packages {
        let name = text(package, "name").unwrap_or_else(|| "?".to_string());
        let Some(source) = text(package, "source") else {
            out.extend(check_member(pins, &packages, package));
            continue;
        };
        let Some(source) = source.strip_prefix("git+") else {
            continue;
        };
        let (location, commit) = source.split_once('#').unwrap_or((source, ""));
        let (url, query) = location.split_once('?').unwrap_or((location, ""));
        if url != REPO {
            out.push(format!(
                "{name}: git source {url} is not the pinned Rune repo"
            ));
        } else if query != format!("rev={REV}") || !commit.starts_with(REV) {
            out.push(format!(
                "{name}: locked at {query} {commit}, not the pinned rev {REV}"
            ));
        }
    }
    out
}

/// A workspace member is a lock package with no source. Each entry of its `dependencies` is `name`,
/// `name version` or `name version (source)`. What it names has to be a package of this workspace (no
/// source), a git package (judged above for the repo and the rev), or a crates.io package that is a
/// listed name at a listed major. A package from any other source, a `sparse+` index or another
/// registry included, is refused.
fn check_member(pins: &Pins, packages: &[toml::Value], member: &toml::Value) -> Vec<String> {
    let member_name = member
        .get("name")
        .and_then(toml::Value::as_str)
        .unwrap_or("?");
    let entries = member
        .get("dependencies")
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut out = Vec::new();
    for entry in entries.iter().filter_map(toml::Value::as_str) {
        let mut words = entry.split(' ');
        let name = words.next().unwrap_or_default();
        let version = words.next();
        let source = words
            .next()
            .map(|source| source.trim_matches(['(', ')']).to_string());
        let named = packages.iter().filter(|package| {
            let field = |key| package.get(key).and_then(toml::Value::as_str);
            field("name") == Some(name)
                && version.is_none_or(|version| field("version") == Some(version))
                && source
                    .as_deref()
                    .is_none_or(|source| field("source") == Some(source))
        });
        for package in named {
            let field = |key| package.get(key).and_then(toml::Value::as_str);
            let version = field("version").unwrap_or_default();
            match field("source") {
                None => {}
                Some(source) if source.starts_with("git+") => {}
                Some(CRATES_IO) => {
                    let major = major_of(version).unwrap_or_default();
                    let listed = pins
                        .approved
                        .iter()
                        .any(|(listed, at)| listed == name && *at == major);
                    if !listed {
                        out.push(format!(
                            "{member_name}: depends on {name} locked at {version}, which is not on the approved list at major {major}"
                        ));
                    }
                }
                Some(other) => out.push(format!(
                    "{member_name}: depends on {name} {version} from {other}, which is neither crates.io nor the pinned Rune repo"
                )),
            }
        }
    }
    out
}

pub fn approved() -> Vec<(String, String)> {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/approved-crates.txt"
    ))
    .unwrap();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some(name), Some(major), None) => (name.to_string(), major.to_string()),
                _ => panic!("approved-crates.txt: {line:?} is not `<name> <major>`"),
            }
        })
        .collect()
}
