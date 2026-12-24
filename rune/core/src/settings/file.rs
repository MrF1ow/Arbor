//! The file operations of the settings: following links, reading what is there, and writing a
//! file so that it is either the old one or the new one, never part of one.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// How many links in a row are followed before the chain counts as a loop.
const MAX_LINKS: usize = 40;

/// Where `path` leads: the end of its chain of links, whether or not a file is there yet. A loop
/// leads nowhere, so it gives `path` itself.
pub(super) fn resolve(path: &Path) -> PathBuf {
    let mut at = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        let Ok(next) = fs::read_link(&at) else {
            return at;
        };
        // A relative link starts from the folder it is in.
        at = match at.parent() {
            Some(folder) => folder.join(next),
            None => next,
        };
    }
    path.to_path_buf()
}

pub(super) enum OnDisk {
    Missing,
    Read {
        bytes: Vec<u8>,
        mode: u32,
    },
    /// Something is there and can't be read. `mode` is its mode if it is a file.
    Unreadable {
        mode: Option<u32>,
    },
}

pub(super) fn read(path: &Path) -> OnDisk {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return OnDisk::Missing,
        Err(_) => return OnDisk::Unreadable { mode: None },
    };
    // Reading a pipe would wait for a writer that may never come.
    if !meta.is_file() {
        return OnDisk::Unreadable { mode: None };
    }
    let mode = meta.mode() & 0o7777;
    match fs::read(path) {
        Ok(bytes) => OnDisk::Read { bytes, mode },
        Err(e) if e.kind() == io::ErrorKind::NotFound => OnDisk::Missing,
        Err(_) => OnDisk::Unreadable { mode: Some(mode) },
    }
}

/// What tells one version of a file from the next without reading it: its size and modified
/// time, plus which file it is (a replacement is another one) and its mode (which decides
/// whether it can be read at all).
///
/// A rewrite in place that keeps the size and lands within the file system's timestamp tick
/// looks the same. A save reads the file whatever this says, so it never merges into old text.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp {
    file: (u64, u64),
    mode: u32,
    size: u64,
    modified: (i64, i64),
}

pub(super) fn stamp(path: &Path) -> io::Result<Stamp> {
    let meta = fs::metadata(path)?;
    Ok(Stamp {
        file: (meta.dev(), meta.ino()),
        mode: meta.mode(),
        size: meta.len(),
        modified: (meta.mtime(), meta.mtime_nsec()),
    })
}

/// A new version of a file, written and flushed beside it and not yet in its place. Dropped
/// without [`Staged::commit`], it removes itself.
pub(super) struct Staged {
    temp: PathBuf,
    target: PathBuf,
    committed: bool,
}

impl Staged {
    pub(super) fn new(target: &Path, bytes: &[u8], mode: u32) -> io::Result<Staged> {
        Staged::filled(target, mode, |file| file.write_all(bytes))
    }

    fn filled(
        target: &Path,
        mode: u32,
        fill: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<Staged> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut name = std::ffi::OsString::from(".");
        name.push(target.file_name().unwrap_or_default());
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        name.push(format!(".{}-{n}.tmp", std::process::id()));
        let temp = target.with_file_name(name);
        // Readable by the owner alone until it has its contents and its real mode.
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let staged = Staged {
            temp,
            target: target.to_path_buf(),
            committed: false,
        };
        fill(&mut file)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        Ok(staged)
    }

    /// Puts the new version in the target's place in one step.
    pub(super) fn commit(mut self) -> io::Result<()> {
        fs::rename(&self.temp, &self.target)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_write_that_fails_part_way_removes_the_temp_file_and_leaves_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        fs::write(&target, "old").unwrap();
        let failed = Staged::filled(&target, 0o600, |file| {
            file.write_all(b"half")?;
            Err(io::Error::other("no space left"))
        });
        assert_eq!(failed.err().unwrap().to_string(), "no space left");
        assert_eq!(names(dir.path()), ["settings.json"]);
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
    }

    #[test]
    fn a_rename_that_fails_removes_the_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        // A folder with something in it can't be renamed over.
        let target = dir.path().join("settings.json");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("inside"), "").unwrap();
        let staged = Staged::new(&target, b"new", 0o600).unwrap();
        assert_eq!(names(dir.path()).len(), 2);
        assert!(staged.commit().is_err());
        assert_eq!(names(dir.path()), ["settings.json"]);
    }

    #[test]
    fn the_temp_file_is_never_open_to_more_than_the_owner_before_it_has_its_contents() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        let mut seen = None;
        let staged = Staged::filled(&target, 0o644, |file| {
            seen = Some(file.metadata()?.mode() & 0o777);
            file.write_all(b"new")
        })
        .unwrap();
        assert_eq!(seen, Some(0o600));
        staged.commit().unwrap();
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o644);
    }
}
