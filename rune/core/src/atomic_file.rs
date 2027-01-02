//! Writing a file so that it is either the old one or the new one, never a part of one, and
//! adding lines to a file so that a failed add leaves no half line.
//!
//! A new version is written and flushed beside the file under a name of its own, then renamed
//! into place. The name is unique to this process and call, and the file is made with
//! `create_new`, so it is never one another program left, and never a link. Every failure
//! (create, write, flush, rename) removes the new version and leaves the old file as it was.
//!
//! Two programs writing the same file at once is not solved here: the last rename wins.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::ApiError;

/// A new version of a file, written and flushed beside it and not yet in its place. Dropped
/// without [`Staged::commit`], it removes itself.
pub struct Staged {
    temp: PathBuf,
    target: PathBuf,
    committed: bool,
}

impl Staged {
    /// `bytes` with exactly `mode` (set after the contents are in, so the file is the owner's
    /// alone until then).
    pub fn new(target: &Path, bytes: &[u8], mode: u32) -> io::Result<Staged> {
        Staged::filled(target, mode, |file| file.write_all(bytes))
    }

    /// `bytes` with the mode a new file gets from the process's umask, as `fs::write` would give.
    pub fn with_default_mode(target: &Path, bytes: &[u8]) -> io::Result<Staged> {
        Staged::stage(target, 0o666, None, |file| file.write_all(bytes))
    }

    fn filled(
        target: &Path,
        mode: u32,
        fill: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<Staged> {
        Staged::stage(target, 0o600, Some(mode), fill)
    }

    /// Made with `create_mode` (less the umask); given `final_mode` once it has its contents.
    fn stage(
        target: &Path,
        create_mode: u32,
        final_mode: Option<u32>,
        fill: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<Staged> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut name = std::ffi::OsString::from(".");
        name.push(target.file_name().unwrap_or_default());
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        name.push(format!(".{}-{n}.tmp", std::process::id()));
        let temp = target.with_file_name(name);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(create_mode)
            .open(&temp)?;
        let staged = Staged {
            temp,
            target: target.to_path_buf(),
            committed: false,
        };
        fill(&mut file)?;
        if let Some(mode) = final_mode {
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        file.sync_all()?;
        Ok(staged)
    }

    /// Puts the new version in the target's place in one step.
    pub fn commit(mut self) -> io::Result<()> {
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

fn io_error(error: io::Error) -> ApiError {
    ApiError::io(error.to_string())
}

/// Replaces `target` with `bytes` in one step. `target`'s folder must exist. On any failure the
/// old file is as it was and no temporary file is left; the error is `Io` with the system's text.
pub fn replace(target: &Path, bytes: &[u8]) -> Result<(), ApiError> {
    Staged::with_default_mode(target, bytes)
        .and_then(Staged::commit)
        .map_err(io_error)
}

/// What [`append`] added, so that [`Appended::undo`] can take it back.
#[derive(Debug)]
pub struct Appended {
    path: PathBuf,
    before: u64,
    after: u64,
}

impl Appended {
    /// Where the file ended after the add: the end of the last line added.
    pub fn end(&self) -> u64 {
        self.after
    }

    /// Cuts the file back to what it was before the add, unless something else was added since:
    /// then nothing is cut, as the other program's lines are not ours to remove. A failure to cut
    /// is returned; the caller reports the error that led here, not this one.
    pub fn undo(self) -> io::Result<()> {
        let file = OpenOptions::new().write(true).open(&self.path)?;
        if file.metadata()?.len() == self.after {
            file.set_len(self.before)?;
        }
        Ok(())
    }
}

/// Adds `lines` (each already ending in a newline) to `path` in one write in append mode, making
/// the file if it is not there. A file that ends without a newline (a program stopped in the
/// middle of a line) gets one first, so the first new line is not joined to the old one. With no
/// lines a file that is there stays as it is, and one that is not is made empty.
///
/// When the write fails part-way, the file is cut back to its old length (when nobody else has
/// added to it meanwhile) and the error is `Io` with the system's text: no half line stays.
pub fn append(path: &Path, lines: &[u8]) -> Result<Appended, ApiError> {
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)
        .map_err(io_error)?;
    let before = file.metadata().map_err(io_error)?.len();
    let mut buffer = Vec::with_capacity(lines.len() + 1);
    if !lines.is_empty() && before > 0 && !ends_with_newline(&mut file, before).map_err(io_error)? {
        buffer.push(b'\n');
    }
    buffer.extend_from_slice(lines);
    let mut written = 0usize;
    let failure = loop {
        if written == buffer.len() {
            break None;
        }
        match file.write(&buffer[written..]) {
            Ok(0) => break Some(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => break Some(e),
        }
    };
    let after = before + written as u64;
    let added = Appended {
        path: path.to_path_buf(),
        before,
        after,
    };
    match failure {
        None => Ok(added),
        Some(error) => {
            let _ = added.undo();
            Err(io_error(error))
        }
    }
}

fn ends_with_newline(file: &mut File, len: u64) -> io::Result<bool> {
    let mut last = [0u8; 1];
    file.seek(SeekFrom::Start(len - 1))?;
    file.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn taking_an_add_back_cuts_only_what_nobody_added_to_since() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lines.jsonl");
        fs::write(&file, "old\n").unwrap();
        append(&file, b"mine\n").unwrap().undo().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "old\n");

        let mine = append(&file, b"mine\n").unwrap();
        append(&file, b"another program's\n").unwrap();
        mine.undo().unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "old\nmine\nanother program's\n"
        );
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
