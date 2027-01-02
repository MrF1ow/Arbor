//! The flags kept on this machine for each source file of a library: whether it is to be renamed
//! after its lecture's title, digested again whole, or had its replacement confirmed.
//!
//! The file, its format and its lock are the worker's `source_flags.py`, which writes it too:
//! `<library>/.arbor/users/<user>/local/source-flags.json`, a JSON object keyed by the source's
//! path relative to the library (`Biology/week3/notes.pdf`), each value
//! `{"auto_name", "rebuild", "replace_pending"}`. An entry whose three flags are all false is not
//! kept. A writer takes the exclusive `flock` of `source-flags.lock` beside the file (retried every
//! 20 ms for the wait it is given, 5 s by default), reads the file again under it, changes one
//! entry and puts the file back by renaming a new one over it; a reader takes no lock. The file is
//! written as Python's `json.dumps(data, indent=2, sort_keys=True)` writes it, with a closing
//! newline and every character outside printable ASCII as `\uXXXX`, so what either program wrote
//! the other reads and rewrites byte for byte.
//!
//! A file that is not a JSON object is never rewritten: writing only one entry would delete all
//! the others. A reader takes it for empty.
//!
//! Every path here goes through the library's resolvers, so a link that leaves the library is
//! "Invalid path". The folder of the file is made, and `.arbor/users/*/local/` added to the git
//! folder's `info/exclude` so the flags never sync, the first time something is written.

use std::cell::OnceCell;
use std::fs::{self, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::atomic_file;
use crate::error::ApiError;
use crate::git::Git;
use crate::library_paths::{resolve_for_write, resolve_in_root, UserArea, UserNames};
use crate::python_json::read_like_python;

const LOCK_POLL: Duration = Duration::from_millis(20);
const FLAGS_FILE: &str = "source-flags.json";
const LOCK_FILE: &str = "source-flags.lock";
/// What a writer says when the flags lock stays held.
pub const LOCK_FAILED: &str = "Couldn't update the library's flags. Try again.";
/// The line that keeps the user's local files out of git.
const LOCAL_STATE_GIT_EXCLUDE: &str = ".arbor/users/*/local/";

/// The flags of one source. A source without an entry has none set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceFlags {
    /// Rename this source after its lecture's title once the library is idle.
    pub auto_name: bool,
    /// Digest the whole file again into the lecture's existing digest file.
    pub rebuild: bool,
    /// Replace was confirmed and the file copied, but the lecture is not reset yet.
    pub replace_pending: bool,
}

/// Python's `bool(value)` of a JSON value, which is how the worker reads a flag: a hand-edited
/// file with `1` or `"yes"` in it sets the flag for the worker, so it does for Core.
fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(set)) => *set,
        Some(Value::Number(number)) => {
            number.as_i64() != Some(0) && number.as_u64() != Some(0) && number.as_f64() != Some(0.0)
        }
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
    }
}

impl SourceFlags {
    fn from_value(value: Option<&Value>) -> SourceFlags {
        let flag = |name: &str| is_truthy(value.and_then(|entry| entry.get(name)));
        SourceFlags {
            auto_name: flag("auto_name"),
            rebuild: flag("rebuild"),
            replace_pending: flag("replace_pending"),
        }
    }

    /// The entry as it is written, or `None` when every flag is false: such an entry is removed.
    fn to_value(self) -> Option<Value> {
        if !(self.auto_name || self.rebuild || self.replace_pending) {
            return None;
        }
        Some(serde_json::json!({
            "auto_name": self.auto_name,
            "rebuild": self.rebuild,
            "replace_pending": self.replace_pending,
        }))
    }
}

fn damaged(path: &Path) -> ApiError {
    ApiError::io(format!(
        "The library's flags file {} is damaged, so Arbor won't change it. \
         Fix or delete it, then try again.",
        path.display()
    ))
}

/// The flags file of one library and user.
pub struct FlagsFile<'a> {
    root: &'a Path,
    git: &'a Git,
    /// `.arbor/users/<user>/local`, relative to the library.
    local: PathBuf,
}

impl<'a> FlagsFile<'a> {
    /// The flags file of the library at `root`; `names` says what this user's folder is called.
    ///
    /// Errors: whatever `names` fails with (`Io` when git can't be run).
    pub fn open(
        root: &'a Path,
        names: &dyn UserNames,
        git: &'a Git,
    ) -> Result<FlagsFile<'a>, ApiError> {
        let area = UserArea::open(names, root)?;
        Ok(FlagsFile {
            root,
            git,
            local: area.relative("local"),
        })
    }

    fn file(&self) -> PathBuf {
        self.local.join(FLAGS_FILE)
    }

    /// The file's JSON object, read where it is. A missing file is `{}`; one that is not a JSON
    /// object, or can't be read, is `None`.
    fn read_object(&self) -> Result<Option<Map<String, Value>>, ApiError> {
        self.read_object_with(|text| serde_json::from_str(text).ok())
    }

    fn read_object_with(
        &self,
        parse: impl Fn(&str) -> Option<Value>,
    ) -> Result<Option<Map<String, Value>>, ApiError> {
        let path = match resolve_in_root(self.root, self.file()) {
            Ok(path) => path,
            Err(error) if error.kind == crate::ErrorKind::NotFound => return Ok(Some(Map::new())),
            Err(error) => return Err(error),
        };
        let Ok(text) = fs::read_to_string(path) else {
            return Ok(None);
        };
        Ok(match parse(&text) {
            Some(Value::Object(map)) => Some(map),
            _ => None,
        })
    }

    /// The flags of `source` (its path relative to the library). A reader takes no lock and takes
    /// a file it can't read for empty.
    pub fn read(&self, source: &str) -> SourceFlags {
        let data = self.read_object().ok().flatten().unwrap_or_default();
        SourceFlags::from_value(data.get(source))
    }

    /// The sources whose `auto_name` flag is set, in the order the worker walks them: by path, as
    /// Python sorts strings. A file that can't be read, or is not a JSON object, has none, as the
    /// worker reads it: one that only Python reads ([`read_like_python`]) has the worker's.
    pub fn auto_named(&self) -> Vec<String> {
        let data = self
            .read_object_with(read_like_python)
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut sources: Vec<String> = data
            .iter()
            .filter(|(_, entry)| SourceFlags::from_value(Some(entry)).auto_name)
            .map(|(path, _)| path.clone())
            .collect();
        sources.sort();
        sources
    }

    /// Whether a writer can change the file: one that is not there can, one that is not a JSON
    /// object can't. A writer finds that out at its first write, so an import asks first.
    ///
    /// Errors: `Invalid` "Invalid path" for a link that leaves the library; `Io` for a damaged
    /// file.
    pub fn ensure_changeable(&self) -> Result<(), ApiError> {
        match self.read_object()? {
            Some(_) => Ok(()),
            None => Err(damaged(&self.root.join(self.file()))),
        }
    }

    /// Changes the flags of `source` in one locked read-and-write and gives what they were before,
    /// so a caller can put them back. Nothing is written when nothing changes.
    ///
    /// Errors: `Invalid` "Invalid path" for a link that leaves the library; `Io`
    /// [`LOCK_FAILED`] when the lock stays held for `timeout`, and `Io` for a damaged file or a
    /// write that fails (the new file is removed and the old one is as it was).
    pub fn update(
        &self,
        source: &str,
        change: impl FnOnce(&mut SourceFlags),
        timeout: Duration,
    ) -> Result<SourceFlags, ApiError> {
        let path = resolve_for_write(self.root, self.file())?;
        let lock_path = resolve_for_write(self.root, self.local.join(LOCK_FILE))?;
        let dir = path
            .parent()
            .ok_or_else(|| ApiError::invalid("Invalid path"))?;
        if !dir.exists() {
            fs::create_dir_all(dir).map_err(|e| ApiError::io(e.to_string()))?;
            self.keep_local_state_out_of_git();
        }
        let _lock = lock_exclusive(&lock_path, timeout)?;
        let mut data = self
            .read_object()?
            .ok_or_else(|| damaged(&self.root.join(self.file())))?;
        let before = data.get(source).cloned();
        let before_flags = SourceFlags::from_value(before.as_ref());
        let mut flags = before_flags;
        change(&mut flags);
        match flags.to_value() {
            Some(entry) => {
                data.insert(source.to_string(), entry);
            }
            None => {
                data.remove(source);
            }
        }
        if data.get(source) != before.as_ref() {
            atomic_file::replace(&path, python_json(&Value::Object(data)).as_bytes())?;
        }
        Ok(before_flags)
    }

    /// Adds the line that keeps the local files out of git to the repository's `info/exclude`
    /// when it is not there (best effort). Git says where that file is. It is written through the
    /// library's resolver when it is in the library, so a link that leaves it is not followed; a
    /// file git places outside the library (a linked worktree's) is where git put it.
    fn keep_local_state_out_of_git(&self) {
        let Ok(output) = self.git.run(
            Some(self.root),
            &["rev-parse", "--git-path", "info/exclude"],
            &[],
        ) else {
            return;
        };
        if !output.success() {
            return;
        }
        let named = output.stdout_lossy().trim().to_string();
        if named.is_empty() {
            return;
        }
        let named = PathBuf::from(named);
        let target = match named.strip_prefix(self.root) {
            Ok(inside) => resolve_for_write(self.root, inside),
            Err(_) if named.is_relative() => resolve_for_write(self.root, &named),
            Err(_) => Ok(named),
        };
        let Ok(target) = target else {
            return;
        };
        let _ = add_exclude_line(&target);
    }
}

fn add_exclude_line(exclude: &Path) -> Result<(), ApiError> {
    if let Some(dir) = exclude.parent() {
        fs::create_dir_all(dir).map_err(|e| ApiError::io(e.to_string()))?;
    }
    let existing = match fs::read_to_string(exclude) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => return Err(ApiError::io(error.to_string())),
    };
    if existing.lines().any(|line| line == LOCAL_STATE_GIT_EXCLUDE) {
        return Ok(());
    }
    atomic_file::append(exclude, format!("{LOCAL_STATE_GIT_EXCLUDE}\n").as_bytes()).map(drop)
}

/// An exclusive `flock` on the lock file, retried until `timeout`. The kernel drops it when the
/// file closes or the process dies, so no stale lock is left to clean up.
fn lock_exclusive(lock_path: &Path, timeout: Duration) -> Result<fs::File, ApiError> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|e| ApiError::io(format!("Couldn't open {}: {e}", lock_path.display())))?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(ApiError::io(LOCK_FAILED));
                }
                std::thread::sleep(LOCK_POLL);
            }
            Err(TryLockError::Error(error)) => {
                return Err(ApiError::io(format!(
                    "Couldn't lock {}: {error}",
                    lock_path.display()
                )));
            }
        }
    }
}

/// `value` as Python's `json.dumps(value, indent=2, sort_keys=True) + "\n"` writes it.
fn python_json(value: &Value) -> String {
    let text = serde_json::to_string_pretty(&sorted(value)).unwrap_or_default();
    escape_non_ascii(&text) + "\n"
}

/// `value` with the keys of every object in code point order.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), sorted(&map[key])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// The text as Python's `json.dumps` (`ensure_ascii`) writes it: every character outside printable
/// ASCII becomes `\uXXXX`, lowercase, and one above U+FFFF a surrogate pair (`\ud83d\ude00`). The
/// JSON text has such characters only inside strings (`serde_json` escapes the quote, the
/// backslash and the control characters already), where the escape means the same character.
fn escape_non_ascii(json: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        // Up to `~` is printable ASCII, the pretty printer's line breaks included (a control
        // character inside a string is already escaped); DEL and above are not.
        if c <= '~' {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// A [`FlagsFile`] that is opened (and so asks git who the user is) the first time something
/// needs it. An import that copies nothing never does.
pub struct LazyFlags<'a> {
    root: &'a Path,
    names: &'a dyn UserNames,
    git: &'a Git,
    opened: OnceCell<Result<FlagsFile<'a>, ApiError>>,
}

impl<'a> LazyFlags<'a> {
    pub fn new(root: &'a Path, names: &'a dyn UserNames, git: &'a Git) -> LazyFlags<'a> {
        LazyFlags {
            root,
            names,
            git,
            opened: OnceCell::new(),
        }
    }

    fn file(&self) -> Result<&FlagsFile<'a>, ApiError> {
        self.opened
            .get_or_init(|| FlagsFile::open(self.root, self.names, self.git))
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The flags of `source`; none when the user's folder can't be named.
    pub fn read(&self, source: &str) -> SourceFlags {
        self.file()
            .map_or_else(|_| SourceFlags::default(), |f| f.read(source))
    }

    pub fn ensure_changeable(&self) -> Result<(), ApiError> {
        self.file()?.ensure_changeable()
    }

    pub fn update(
        &self,
        source: &str,
        change: impl FnOnce(&mut SourceFlags),
        timeout: Duration,
    ) -> Result<SourceFlags, ApiError> {
        self.file()?.update(source, change, timeout)
    }
}
