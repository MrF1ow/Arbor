//! A second process (Python's `sqlite3`) that works on a library's database file, for tests that
//! look at what two processes see of the same file.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use arbor_core::process::{run, Command, RunOptions};

use super::standin::python;
use super::Scratch;

/// The second process. It prints `ok`, the text of an answer, or `error: <SQLite's text>`.
const SCRIPT: &str = r#"
import shutil, sqlite3, sys
db, op = sys.argv[1], sys.argv[2]
try:
    if op == "copy":
        shutil.copyfile(db, sys.argv[3])
        print("ok")
    else:
        conn = sqlite3.connect(db, timeout=3, isolation_level=None)
        if op == "insert":
            conn.execute("INSERT INTO jobs (id, knowledge_root, status, trigger_kind, started_at) VALUES (?, 'k', 'queued', 'manual', '1')", (sys.argv[3],))
            print("ok")
        elif op == "ids":
            print(",".join(r[0] for r in conn.execute("SELECT id FROM jobs ORDER BY id")))
        elif op == "check":
            print(conn.execute("PRAGMA integrity_check").fetchone()[0])
        conn.close()
except Exception as error:
    print("error: " + str(error))
"#;

pub struct Other {
    script: PathBuf,
}

impl Other {
    pub fn new(scratch: &Scratch) -> Other {
        Other {
            script: python(&scratch.dir.path().join("bin"), "other.py", SCRIPT),
        }
    }

    /// What the second process printed for `op` on the database file `db`.
    pub fn call(&self, db: &Path, op: &[&str]) -> String {
        let mut command = Command::new(&self.script).arg(db);
        for word in op {
            command = command.arg(word);
        }
        let done = run(command, RunOptions::new().deadline(Duration::from_secs(60)))
            .expect("the second process runs");
        String::from_utf8_lossy(&done.stdout).trim().to_string()
    }

    pub fn insert(&self, db: &Path, id: &str) -> String {
        self.call(db, &["insert", id])
    }

    pub fn ids(&self, db: &Path) -> BTreeSet<String> {
        let text = self.call(db, &["ids"]);
        assert!(!text.starts_with("error"), "{}: {text}", db.display());
        text.split(',')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    }

    /// The database's own check of itself: `ok`, or what it found.
    pub fn check(&self, db: &Path) -> String {
        self.call(db, &["check"])
    }
}
