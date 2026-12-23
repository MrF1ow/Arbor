//! B2: the Rune rev, the crate allowlist and the dependency sources of `rune/`.
//!
//! `check_manifest` judges one `Cargo.toml`, `check_lock` the `Cargo.lock`; the table tests feed them
//! synthetic text and `the_real_workspace_passes` feeds them the files of this workspace.

#[path = "pins/checker.rs"]
mod checker;

use checker::{approved, check_lock, check_manifest, walk_skips, Pins, REPO, REV};

#[test]
fn manifest_forms_table() {
    let approved = vec![
        ("serde".to_string(), "1".to_string()),
        ("toml".to_string(), "0.8".to_string()),
    ];
    let pins = Pins {
        approved: &approved,
    };
    let rune = format!("{{ git = \"{REPO}\", rev = \"{REV}\" }}");
    // (case, manifest, a text the single violation must contain; None means it passes)
    let cases: Vec<(&str, String, Option<&str>)> = vec![
        ("listed crate, plain version", "[dependencies]\nserde = \"1\"".into(), None),
        ("listed crate, caret and patch level", "[dependencies]\nserde = \"^1.0.200\"".into(), None),
        ("listed crate, table form", "[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }".into(), None),
        ("listed crate, dotted table", "[dependencies.serde]\nversion = \"1\"".into(), None),
        ("listed 0.x crate", "[dependencies]\ntoml = \"0.8.2\"".into(), None),
        ("renamed listed crate", "[dependencies]\nser = { package = \"serde\", version = \"1\" }".into(), None),
        ("rune crates at the pinned rev", format!("[dependencies]\nrune = {rune}\nrune-core = {rune}"), None),
        ("path dependency inside rune/", "[dependencies]\narbor-core = { path = \"../core\" }".into(), None),
        ("inherited from the workspace", "[dependencies]\nserde.workspace = true".into(), None),
        ("dev, build and target tables listed", "[dev-dependencies]\nserde = \"1\"\n[build-dependencies]\nserde = \"1\"\n[target.'cfg(unix)'.dependencies]\nserde = \"1\"\n[target.'cfg(unix)'.dev-dependencies]\nserde = \"1\"".into(), None),
        ("a second rune rev", format!("[dependencies]\nrune = {{ git = \"{REPO}\", rev = \"0123abcd\" }}"), Some("rev")),
        ("rune with no rev", format!("[dependencies]\nrune = {{ git = \"{REPO}\" }}"), Some("rev")),
        ("rune on a branch", format!("[dependencies]\nrune = {{ git = \"{REPO}\", rev = \"{REV}\", branch = \"main\" }}"), Some("branch")),
        ("rune on a tag", format!("[dependencies]\nrune = {{ git = \"{REPO}\", tag = \"v1\" }}"), Some("tag")),
        ("rune from another URL", format!("[dependencies]\nrune = {{ git = \"https://github.com/other/rune\", rev = \"{REV}\" }}"), Some("git")),
        ("the pinned URL spelt with .git", format!("[dependencies]\nrune = {{ git = \"{REPO}.git\", rev = \"{REV}\" }}"), Some("git")),
        ("the pinned URL with a trailing slash", format!("[dependencies]\nrune = {{ git = \"{REPO}/\", rev = \"{REV}\" }}"), Some("git")),
        ("the pinned URL in capitals", format!("[dependencies]\nrune = {{ git = \"{}\", rev = \"{REV}\" }}", REPO.to_uppercase()), Some("git")),
        ("the pinned URL over http", format!("[dependencies]\nrune = {{ git = \"{}\", rev = \"{REV}\" }}", REPO.replace("https", "http")), Some("git")),
        ("an ssh URL", format!("[dependencies]\nrune = {{ git = \"git@github.com:anomalyco/rune.git\", rev = \"{REV}\" }}"), Some("git")),
        ("exact requirement", "[dependencies]\nserde = \"=1.0.200\"".into(), None),
        ("tilde requirement", "[dependencies]\nserde = \"~1.0\"".into(), None),
        ("caret requirement on a 0.x crate", "[dependencies]\ntoml = \"^0.8\"".into(), None),
        // a requirement that can admit a major outside the list is refused, not judged by its first comparator
        ("open-ended on a listed major", "[dependencies]\nserde = \">=1\"".into(), Some("open-ended")),
        ("open-ended, spaced", "[dependencies]\nserde = \">= 1.0\"".into(), Some("open-ended")),
        ("open-ended in a table", "[dependencies]\nserde = { version = \">=1\", features = [\"derive\"] }".into(), Some("open-ended")),
        ("strictly greater", "[dependencies]\ntoml = \">0.8\"".into(), Some("open-ended")),
        ("upper bound only", "[dependencies]\nserde = \"<1\"".into(), Some("open-ended")),
        ("upper bound only, inclusive", "[dependencies]\nserde = \"<=1\"".into(), Some("open-ended")),
        ("upper bound above the list", "[dependencies]\nserde = \"<3\"".into(), Some("open-ended")),
        ("two comparators across majors", "[dependencies]\nserde = \">=1, <3\"".into(), Some("comparator")),
        ("two comparators inside one 0.x minor", "[dependencies]\ntoml = \">=0.8, <0.9\"".into(), Some("comparator")),
        ("a caret and a bound", "[dependencies]\nserde = \"^1, <2\"".into(), Some("comparator")),
        ("a wildcard minor", "[dependencies]\nserde = \"1.*\"".into(), Some("wildcard")),
        ("a wildcard with x", "[dependencies]\nserde = \"1.x\"".into(), Some("wildcard")),
        ("a bare 0 admits every 0.x", "[dependencies]\ntoml = \"0\"".into(), Some("no major")),
        ("an unlisted crate", "[dependencies]\nevil = \"1\"".into(), Some("evil")),
        ("a listed crate at another major", "[dependencies]\nserde = \"2\"".into(), Some("major")),
        ("a listed 0.x crate at another minor", "[dependencies]\ntoml = \"0.9\"".into(), Some("major")),
        ("a requirement with no major", "[dependencies]\nserde = \"*\"".into(), Some("wildcard")),
        ("no version at all", "[dependencies]\nserde = { features = [\"derive\"] }".into(), Some("version")),
        ("an unlisted crate under a listed name", "[dependencies]\nserde = { package = \"evil\", version = \"1\" }".into(), Some("evil")),
        ("an unlisted dev dependency", "[dev-dependencies]\nevil = \"1\"".into(), Some("evil")),
        ("an unlisted build dependency", "[build-dependencies]\nevil = \"1\"".into(), Some("evil")),
        ("an unlisted target dependency", "[target.'cfg(unix)'.dependencies]\nevil = \"1\"".into(), Some("evil")),
        ("an unlisted target dev dependency", "[target.x86_64-apple-darwin.dev-dependencies]\nevil = \"1\"".into(), Some("evil")),
        ("an unlisted dependency in dotted table form", "[dependencies.evil]\nversion = \"1\"".into(), Some("evil")),
        ("a path leaving rune/", "[dependencies]\nevil = { path = \"../../desktop\" }".into(), Some("path")),
        // a path into a folder the manifest walk skips would hide its manifest from every check
        ("a path into a dot folder", "[dependencies]\nevil = { path = \"../.vendor/evil\" }".into(), Some("walk skips")),
        ("a path into a nested dot folder", "[dependencies]\nevil = { path = \"../core/.hidden/evil\" }".into(), Some("walk skips")),
        ("a path into a folder named target", "[dependencies]\nevil = { path = \"../target/debug/evil\" }".into(), Some("walk skips")),
        ("a path through target and back out", "[dependencies]\nevil = { path = \"../target/../core\" }".into(), Some("walk skips")),
        ("a path with dots and .. only", "[dependencies]\narbor-core = { path = \"./../core/.\" }".into(), None),
        ("a path with an absolute root", "[dependencies]\nevil = { path = \"/tmp/evil\" }".into(), Some("path")),
        ("a patch section", "[patch.crates-io]\nserde = { path = \"../x\" }".into(), Some("patch")),
        ("a patch of the rune repo", format!("[patch.'{REPO}']\nrune = {{ path = \"../x\" }}"), Some("patch")),
        ("a replace section", "[replace]\n\"serde:1.0.0\" = { path = \"../x\" }".into(), Some("replace")),
        ("another registry", "[dependencies]\nserde = { version = \"1\", registry = \"mine\" }".into(), Some("registry")),
        ("another git URL on a listed name", format!("[dependencies]\nserde = {{ git = \"https://example.com/serde\", rev = \"{REV}\" }}"), Some("git")),
    ];
    let mut wrong = Vec::new();
    for (case, manifest, expect) in &cases {
        let got = check_manifest(&pins, "app", manifest);
        match expect {
            None if !got.is_empty() => wrong.push(format!("{case}: refused: {got:?}")),
            Some(text) if got.len() != 1 || !got[0].contains(text) => wrong.push(format!(
                "{case}: wanted one violation about {text:?}, got {got:?}"
            )),
            _ => {}
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A workspace member in a folder the manifest walk skips, or outside `rune/`, builds with Cargo but
/// its manifest is never judged, so the root manifest's `members` and `default-members` are judged.
#[test]
fn workspace_forms_table() {
    let approved = vec![("serde".to_string(), "1".to_string())];
    let pins = Pins {
        approved: &approved,
    };
    // (case, folder of the manifest, manifest, a text the single violation must contain)
    let cases: Vec<(&str, &str, String, Option<&str>)> = vec![
        ("members that are plain folders", "", "[workspace]\nmembers = [\"core\", \"app\", \"tools/golden\"]\ndefault-members = [\"app\"]".into(), None),
        ("a member glob that cannot match a skipped folder", "", "[workspace]\nmembers = [\"crates/a*\", \"tools/a*-tool\", \"targets*\"]".into(), None),
        ("an exclude takes nothing out of the walk", "", "[workspace]\nmembers = [\"app\"]\nexclude = [\"old\", \".vendor\"]".into(), None),
        ("a member in a dot folder", "", "[workspace]\nmembers = [\"app\", \".vendor/evil\"]".into(), Some("walk skips")),
        ("a member in a nested dot folder", "", "[workspace]\nmembers = [\"tools/.hidden/evil\"]".into(), Some("walk skips")),
        ("a member in a folder named target", "", "[workspace]\nmembers = [\"target/evil\"]".into(), Some("walk skips")),
        ("a default member in a dot folder", "", "[workspace]\nmembers = [\"app\"]\ndefault-members = [\".vendor/evil\"]".into(), Some("walk skips")),
        ("a member that leaves rune/", "", "[workspace]\nmembers = [\"../desktop\"]".into(), Some("leaves rune/")),
        ("a member that leaves rune/ and comes back", "", "[workspace]\nmembers = [\"app/../../x\"]".into(), Some("leaves rune/")),
        ("a default member that leaves rune/", "", "[workspace]\nmembers = [\"app\"]\ndefault-members = [\"../x\"]".into(), Some("leaves rune/")),
        ("an absolute member", "", "[workspace]\nmembers = [\"/tmp/evil\"]".into(), Some("not inside")),
        ("a bare star glob", "", "[workspace]\nmembers = [\"*\"]".into(), Some("glob")),
        ("a glob under a folder", "", "[workspace]\nmembers = [\"crates/*\"]".into(), Some("glob")),
        ("a recursive glob", "", "[workspace]\nmembers = [\"**/evil\"]".into(), Some("glob")),
        ("a glob in the middle", "", "[workspace]\nmembers = [\"tools/*/evil\"]".into(), Some("glob")),
        ("a glob that can match target", "", "[workspace]\nmembers = [\"t*\"]".into(), Some("glob")),
        ("a glob that starts as target", "", "[workspace]\nmembers = [\"target*\"]".into(), Some("glob")),
        ("a glob with a single-character wildcard", "", "[workspace]\nmembers = [\"?vendor\"]".into(), Some("glob")),
        ("a glob with a class that can be a dot", "", "[workspace]\nmembers = [\"[.]vendor\"]".into(), Some("glob")),
        ("a glob that starts with a dot", "", "[workspace]\nmembers = [\".v*\"]".into(), Some("walk skips")),
        ("a default member glob", "", "[workspace]\nmembers = [\"app\"]\ndefault-members = [\"*\"]".into(), Some("glob")),
        ("members that is not a list", "", "[workspace]\nmembers = \"app\"".into(), Some("not a list")),
        ("a member entry that is not a string", "", "[workspace]\nmembers = [1]".into(), Some("not a string")),
        ("workspace.dependencies listed", "", "[workspace.dependencies]\nserde = \"1\"".into(), None),
        ("an unlisted workspace dependency", "", "[workspace.dependencies]\nevil = \"1\"".into(), Some("evil")),
        ("a workspace outside the root manifest", "app", "[workspace]\nmembers = []".into(), Some("outside the root")),
        ("a workspace in a deeper folder", "tools/golden", "[workspace]".into(), Some("outside the root")),
    ];
    let mut wrong = Vec::new();
    for (case, dir, manifest, expect) in &cases {
        let got = check_manifest(&pins, dir, manifest);
        match expect {
            None if !got.is_empty() => wrong.push(format!("{case}: refused: {got:?}")),
            Some(text) if got.len() != 1 || !got[0].contains(text) => wrong.push(format!(
                "{case}: wanted one violation about {text:?}, got {got:?}"
            )),
            _ => {}
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn lock_forms_table() {
    let approved = vec![
        ("serde".to_string(), "1".to_string()),
        ("toml".to_string(), "0.8".to_string()),
    ];
    let pins = Pins {
        approved: &approved,
    };
    let pkg = |name: &str, source: &str| {
        format!("[[package]]\nname = \"{name}\"\nversion = \"0.0.1\"\nsource = \"{source}\"\n\n")
    };
    let registry = "registry+https://github.com/rust-lang/crates.io-index";
    // a workspace member (no source) that depends on `deps`
    let member = |deps: &[&str]| {
        let list: Vec<String> = deps.iter().map(|dep| format!("\"{dep}\"")).collect();
        format!(
            "[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [{}]\n\n",
            list.join(", ")
        )
    };
    let versioned = |name: &str, version: &str| {
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"{registry}\"\n\n"
        )
    };
    let ok_src = format!("git+{REPO}?rev={REV}#dd6fc49dd0562c10a1b0091bdb699df726138e36");
    let cases: Vec<(&str, String, Option<&str>)> = vec![
        ("rune crates at the pinned rev", format!("version = 4\n\n{}{}", pkg("rune", &ok_src), pkg("rune-core", &ok_src)), None),
        ("a registry crate", format!("version = 4\n\n{}", pkg("serde", "registry+https://github.com/rust-lang/crates.io-index")), None),
        ("a second rev", format!("version = 4\n\n{}", pkg("rune", &format!("git+{REPO}?rev=0123abcd#0123abcdeadbeef"))), Some("rev")),
        ("a locked commit that is not the pinned rev", format!("version = 4\n\n{}", pkg("rune", &format!("git+{REPO}?rev={REV}#0123abcdeadbeef"))), Some("rev")),
        ("another git URL", format!("version = 4\n\n{}", pkg("evil", "git+https://example.com/evil?rev=dd6fc49d#dd6fc49dd0562c10a1b0091bdb699df726138e36")), Some("git")),
        ("a branch source", format!("version = 4\n\n{}", pkg("rune", &format!("git+{REPO}?branch=main#dd6fc49dd0562c10a1b0091bdb699df726138e36"))), Some("rev")),
        // the locked version of a member's direct registry dependency has to be a listed major
        ("a member's dependency locked at a listed major", format!("version = 4\n\n{}{}", member(&["serde"]), versioned("serde", "1.0.200")), None),
        ("a member's 0.x dependency at the listed minor", format!("version = 4\n\n{}{}", member(&["toml"]), versioned("toml", "0.8.19")), None),
        ("a member's dependency locked at another major", format!("version = 4\n\n{}{}", member(&["serde"]), versioned("serde", "2.0.0")), Some("serde locked at 2.0.0")),
        ("a member's 0.x dependency at another minor", format!("version = 4\n\n{}{}", member(&["toml"]), versioned("toml", "0.9.1")), Some("toml locked at 0.9.1")),
        ("a member's unlisted dependency", format!("version = 4\n\n{}{}", member(&["evil"]), versioned("evil", "1.0.0")), Some("evil locked at 1.0.0")),
        ("a dependency named with its version", format!("version = 4\n\n{}{}{}", member(&["serde 2.0.0"]), versioned("serde", "1.0.200"), versioned("serde", "2.0.0")), Some("serde locked at 2.0.0")),
        ("a dependency named with its source", format!("version = 4\n\n{}{}{}", member(&["serde 1.0.200 (registry+https://github.com/rust-lang/crates.io-index)"]), versioned("serde", "1.0.200"), versioned("serde", "2.0.0")), None),
        ("only what a member depends on is judged", format!("version = 4\n\n{}{}{}", member(&["serde"]), versioned("serde", "1.0.200"), versioned("evil", "9.9.9")), None),
        ("a member's path dependency", format!("version = 4\n\n{}[[package]]\nname = \"core\"\nversion = \"0.1.0\"\n\n", member(&["core"])), None),
        // a package a member depends on has to come from crates.io or the pinned Rune repo
        ("a member's dependency from a sparse index", format!("version = 4\n\n{}{}", member(&["serde"]), pkg("serde", "sparse+https://index.example.com/")), Some("sparse+https://index.example.com/")),
        ("a member's unlisted dependency from a sparse index", format!("version = 4\n\n{}{}", member(&["evil"]), pkg("evil", "sparse+https://index.example.com/")), Some("neither crates.io")),
        ("a member's listed name from another registry index", format!("version = 4\n\n{}{}", member(&["serde"]), pkg("serde", "registry+https://index.example.com/crates")), Some("registry+https://index.example.com/crates")),
        ("a member's listed name from crates.io spelt as a sparse index", format!("version = 4\n\n{}{}", member(&["serde"]), pkg("serde", "sparse+https://index.crates.io/")), Some("neither crates.io")),
        ("a member's dependency named with another source", format!("version = 4\n\n{}{}{}", member(&["serde 0.0.1 (sparse+https://index.example.com/)"]), versioned("serde", "0.0.1"), pkg("serde", "sparse+https://index.example.com/")), Some("neither crates.io")),
        ("a source the member does not depend on is not judged", format!("version = 4\n\n{}{}{}", member(&["serde"]), versioned("serde", "1.0.200"), pkg("evil", "sparse+https://index.example.com/")), None),
        ("a member's dependency on the pinned Rune repo", format!("version = 4\n\n{}{}", member(&["rune"]), pkg("rune", &ok_src)), None),
        ("a member's dependency on another git URL", format!("version = 4\n\n{}{}", member(&["evil"]), pkg("evil", "git+https://example.com/evil?rev=dd6fc49d#dd6fc49dd0562c10a1b0091bdb699df726138e36")), Some("git source")),
        ("an unused patch", "version = 4\n\n[[patch.unused]]\nname = \"serde\"\nversion = \"1.0.0\"\n".to_string(), Some("patch")),
    ];
    let mut wrong = Vec::new();
    for (case, lock, expect) in &cases {
        let got = check_lock(&pins, lock);
        match expect {
            None if !got.is_empty() => wrong.push(format!("{case}: refused: {got:?}")),
            Some(text) if got.len() != 1 || !got[0].contains(text) => wrong.push(format!(
                "{case}: wanted one violation about {text:?}, got {got:?}"
            )),
            _ => {}
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn approved_list_is_well_formed() {
    let list = approved();
    let mut sorted = list.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(
        list, sorted,
        "approved-crates.txt is sorted with no repeats"
    );
    for (name, _) in &list {
        assert!(
            !name.starts_with("tauri") && name != "wry" && name != "tao",
            "{name} is a Tauri crate"
        );
        // `desktop` is the Tauri app's own package in desktop/src-tauri/Cargo.lock, with no `source`:
        // only packages that have a source belong on the list, and listing it would approve a crates.io
        // crate of that name
        assert!(
            name != "desktop",
            "{name} is the app's own lock package, not a crate"
        );
    }
    for stack in [
        ("ureq", "3"),
        ("rustls", "0.23"),
        ("ring", "0.17"),
        ("rustls-native-certs", "0.8"),
        ("webpki-roots", "1"),
        ("webpki-root-certs", "1"),
    ] {
        assert!(
            list.contains(&(stack.0.to_string(), stack.1.to_string())),
            "the HTTPS stack lacks {stack:?}"
        );
    }
}

fn manifests(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() && !walk_skips(&name) {
            manifests(&path, out);
        } else if name == "Cargo.toml" {
            out.push(path);
        }
    }
}

#[test]
fn the_real_workspace_passes() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let approved = approved();
    let pins = Pins {
        approved: &approved,
    };
    let mut found = Vec::new();
    manifests(&root, &mut found);
    assert!(
        found.len() >= 4,
        "the workspace and its three members: {found:?}"
    );
    let mut violations = Vec::new();
    for path in &found {
        let dir = path
            .parent()
            .unwrap()
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for violation in check_manifest(&pins, &dir, &std::fs::read_to_string(path).unwrap()) {
            violations.push(format!("{}: {violation}", path.display()));
        }
    }
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    violations.extend(check_lock(&pins, &lock));
    for config in [".cargo/config.toml", ".cargo/config"] {
        if let Ok(text) = std::fs::read_to_string(root.join(config)) {
            let doc: toml::Table = text.parse().unwrap();
            for section in ["patch", "source", "paths"] {
                if doc.contains_key(section) {
                    violations.push(format!("{config} has a [{section}] section"));
                }
            }
        }
    }
    assert!(violations.is_empty(), "{}", violations.join("\n"));
    assert!(
        lock.contains(&format!("git+{REPO}?rev={REV}#{REV}")),
        "Cargo.lock holds Rune at the pinned rev"
    );
}
