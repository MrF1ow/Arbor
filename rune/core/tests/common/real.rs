//! What a test that runs the real Python worker needs: a scratch home with stand-ins for the
//! provider CLIs in it, and a small library to run the worker on.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::standin::sh;
use super::Scratch;

/// The provider CLIs the worker looks for.
pub const CLIS: [&str; 3] = ["claude", "codex", "grok"];

/// The folder of the Python project, which the worker runs from (`uv run --project`).
pub fn worker_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../python")
        .canonicalize()
        .expect("the Python project is next to the Rust one")
}

pub struct Home {
    pub scratch: Scratch,
    /// The folder the worker gets as `HOME`; the stand-ins are in its `.local/bin`.
    pub home: PathBuf,
}

impl Home {
    pub fn new() -> Home {
        let scratch = Scratch::new();
        let home = scratch.dir.path().join("home");
        for name in CLIS {
            // Each call is written down with the home and folder it was made from, then fails
            // the way a CLI that is not signed in does.
            sh(
                &home.join(".local/bin"),
                name,
                &format!(
                    "echo \"{name} $* | HOME=$HOME PWD=$PWD\" >> \"$(dirname \"$0\")/../../cli-calls\"\nexit 1"
                ),
            );
        }
        Home { scratch, home }
    }

    /// Each call a stand-in CLI got.
    pub fn cli_calls(&self) -> Vec<String> {
        fs::read_to_string(self.home.join("cli-calls"))
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// A new library under the scratch folder.
    pub fn library(&self) -> Library {
        self.library_named("library")
    }

    /// A new library with its own folder name under the scratch folder, for a test that needs two.
    pub fn library_named(&self, name: &str) -> Library {
        Library::new(&self.scratch.dir.path().join(name))
    }
}

pub struct Library {
    pub root: PathBuf,
    /// Keeps a test from writing down a `Library` of its own at any path.
    _made_here: (),
}

pub const COURSE: &str = "course";
pub const DIGEST: &str = "digests/x.md";

impl Library {
    /// A git repository with one course: two flashcards from one lecture, whose source file is
    /// in the library. Nothing is committed: the worker commits what it writes. Private, so that
    /// [`Home::library`] is the one way to make one and it always lies in the scratch folder.
    fn new(root: &Path) -> Library {
        fs::create_dir_all(root).unwrap();
        let status = Command::new("git")
            .args(["init", "-q"])
            .arg(root)
            .status()
            .expect("git runs");
        assert!(status.success());
        super::stop_background_git(root);
        let course = root.join(COURSE);
        for dir in ["study", "digests", "sources"] {
            fs::create_dir_all(course.join(dir)).unwrap();
        }
        let source = serde_json::json!({"digest": DIGEST, "heading": "H"});
        fs::write(
            course.join("study/flashcards.json"),
            serde_json::json!({
                "schema_version": 1,
                "cards": [
                    {"id": "c1", "source": source},
                    {"id": "c2", "source": source},
                ],
            })
            .to_string(),
        )
        .unwrap();
        fs::write(course.join(DIGEST), "# Lecture\n\nBody.\n").unwrap();
        fs::write(course.join("sources/s.txt"), "the source\n").unwrap();
        fs::write(
            course.join("arbor-course.json"),
            serde_json::json!({
                "version": 1,
                "records": [{"digest_file": DIGEST, "source_path": "course/sources/s.txt"}],
            })
            .to_string(),
        )
        .unwrap();
        Library {
            root: root.to_path_buf(),
            _made_here: (),
        }
    }

    pub fn root(&self) -> String {
        self.root.display().to_string()
    }

    /// The lines of every history file of the course, as the worker wrote them.
    pub fn history(&self) -> Vec<serde_json::Value> {
        let mut rows = Vec::new();
        let users = self.root.join(".arbor/users");
        let Ok(users) = fs::read_dir(users) else {
            return rows;
        };
        for user in users.flatten() {
            let dir = user.path().join(COURSE).join("history");
            let Ok(files) = fs::read_dir(dir) else {
                continue;
            };
            for file in files.flatten() {
                for line in fs::read_to_string(file.path()).unwrap().lines() {
                    rows.push(serde_json::from_str(line).unwrap());
                }
            }
        }
        rows
    }
}
