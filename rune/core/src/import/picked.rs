//! A file the user picked to import, and how an import reads it.
//!
//! A pick is a path as the user gave it. It is followed through links and must lead to a regular
//! file, anything else (a folder, a pipe, a socket, a device, a link to nothing, a missing file)
//! is `Invalid` "Can't read <name>: not a file". The file may be anywhere, not only in the
//! library. Opening one never waits: a pipe's open would block until something wrote to it, so
//! the file is looked at first, opened without waiting for a writer and looked at again once it
//! is open, and it is the opened file that has to be a regular file.
//!
//! Nothing stops a file from changing while it is read. What an import does about it is to take
//! the file's identity, length and modification time from the open handle before the first byte and
//! compare them after the last one, and to ask that the path still names the same file. A file that
//! differs is `Io` "<name> changed while it was being read. Try again."

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::error::ApiError;

/// How much of a file is read at a time. A hook sees the file after each of these.
const CHUNK: usize = 64 * 1024;

/// Where a test steps in, to change a file at a point it picks. They do nothing in the app.
pub struct ReadHooks<'a> {
    /// Called with the path after it was looked at and before it is opened.
    pub before_open: &'a dyn Fn(&Path),
    /// Called with the path and the bytes read so far, after each chunk was read and handled.
    pub after_chunk: &'a dyn Fn(&Path, u64),
    /// Called with the path after its last byte was read and the file was found unchanged.
    pub after_read: &'a dyn Fn(&Path),
}

fn no_step(_: &Path) {}
fn no_chunk(_: &Path, _: u64) {}

impl ReadHooks<'static> {
    pub fn none() -> ReadHooks<'static> {
        ReadHooks {
            before_open: &no_step,
            after_chunk: &no_chunk,
            after_read: &no_step,
        }
    }
}

/// What a file looked like at a moment: which file it is, how long, and when it was last changed.
/// A file with the same stamp later has the same bytes, as far as an import can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
}

impl Stamp {
    fn of(meta: &fs::Metadata) -> Stamp {
        Stamp {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
        }
    }

    /// The stamp of what `path` leads to now, without opening it.
    pub(crate) fn of_path(path: &Path) -> Option<Stamp> {
        fs::metadata(path).ok().map(|meta| Stamp::of(&meta))
    }
}

/// The last part of a picked path, or the path as given when it has none.
pub fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// "Can't read <name>: not a file".
pub fn not_a_file(path: &Path) -> ApiError {
    ApiError::invalid(format!("Can't read {}: not a file", name_of(path)))
}

/// "<name> changed while it was being read. Try again."
pub fn changed_error(path: &Path) -> ApiError {
    ApiError::io(format!(
        "{} changed while it was being read. Try again.",
        name_of(path)
    ))
}

/// Why a read through a picked file ended early.
#[derive(Debug)]
pub enum ReadError {
    /// Reading the file, or handling what was read, failed.
    Io(io::Error),
    /// The file is not what it was when the read began.
    Changed(ApiError),
}

/// An open picked file, read once.
pub struct Picked<'a> {
    file: File,
    stamp: Stamp,
    path: &'a Path,
    hooks: &'a ReadHooks<'a>,
}

impl<'a> Picked<'a> {
    /// Opens the file `path` leads to.
    ///
    /// Errors: `Invalid` "Can't read <name>: not a file" for anything that is not a regular file,
    /// before and after it is opened; `Io` "Couldn't read <name>: <reason>" when a regular file
    /// can't be opened.
    pub fn open(path: &'a Path, hooks: &'a ReadHooks<'a>) -> Result<Picked<'a>, ApiError> {
        // Looked at first, so a device is never opened and a pipe is not opened at all.
        match fs::metadata(path) {
            Ok(meta) if meta.is_file() => {}
            _ => return Err(not_a_file(path)),
        }
        (hooks.before_open)(path);
        let file = OpenOptions::new()
            .read(true)
            // A pipe that something else made of the path since is opened without waiting for
            // the other end, and a terminal does not become ours.
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => not_a_file(path),
                _ => ApiError::io(format!("Couldn't read {}: {error}", name_of(path))),
            })?;
        let meta = file
            .metadata()
            .map_err(|error| ApiError::io(format!("Couldn't read {}: {error}", name_of(path))))?;
        // The opened file, not only the path: it may have been swapped for a pipe in between.
        if !meta.is_file() {
            return Err(not_a_file(path));
        }
        Ok(Picked {
            file,
            stamp: Stamp::of(&meta),
            path,
            hooks,
        })
    }

    /// What the file was when it was opened.
    pub fn stamp(&self) -> Stamp {
        self.stamp
    }

    pub fn name(&self) -> String {
        name_of(self.path)
    }

    /// The permissions the file has.
    pub fn permissions(&self) -> io::Result<fs::Permissions> {
        self.file.metadata().map(|meta| meta.permissions())
    }

    /// Hands every byte of the file to `sink`, in order, and then checks that the file is still
    /// what it was when it was opened.
    pub fn read_through(
        &mut self,
        mut sink: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), ReadError> {
        let mut buffer = vec![0u8; CHUNK];
        let mut total = 0u64;
        loop {
            let read = match self.file.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(ReadError::Io(error)),
            };
            sink(&buffer[..read]).map_err(ReadError::Io)?;
            total += read as u64;
            (self.hooks.after_chunk)(self.path, total);
        }
        self.check_unchanged(total)?;
        (self.hooks.after_read)(self.path);
        Ok(())
    }

    /// The file after the last byte: the same file, as long and as old as before, and read to its
    /// end.
    fn check_unchanged(&self, read: u64) -> Result<(), ReadError> {
        let same_handle = self
            .file
            .metadata()
            .is_ok_and(|meta| Stamp::of(&meta) == self.stamp);
        let same_path = fs::metadata(self.path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == (self.stamp.dev, self.stamp.ino));
        if same_handle && same_path && read == self.stamp.len {
            Ok(())
        } else {
            Err(ReadError::Changed(changed_error(self.path)))
        }
    }
}

/// What a hash of a picked file was taken of.
pub struct Hashed {
    pub stamp: Stamp,
    pub sha256: String,
}

/// The SHA-256 of the file `path` leads to, in lower-case hex, with the stamp it was taken at.
///
/// Errors: as [`Picked::open`]; `Io` "<name> changed while it was being read. Try again." when the
/// file changed during the read; `Io` "Couldn't read <name>: <reason>".
pub fn sha256(path: &Path, hooks: &ReadHooks) -> Result<Hashed, ApiError> {
    let mut picked = Picked::open(path, hooks)?;
    let mut hasher = Sha256::new();
    picked
        .read_through(|chunk| {
            hasher.update(chunk);
            Ok(())
        })
        .map_err(|error| match error {
            ReadError::Changed(error) => error,
            ReadError::Io(error) => {
                ApiError::io(format!("Couldn't read {}: {error}", picked.name()))
            }
        })?;
    Ok(Hashed {
        stamp: picked.stamp,
        sha256: hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    })
}

/// Which file a path names, whatever it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    dev: u64,
    ino: u64,
}

impl FileId {
    pub(crate) fn of(meta: &fs::Metadata) -> FileId {
        FileId {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
}

/// Removes the file at `path` while that is still `file`, which the caller made. False when another
/// file has the name by now: that one is someone else's and stays.
pub(crate) fn remove_own(path: &Path, file: FileId) -> bool {
    if fs::symlink_metadata(path).is_ok_and(|now| FileId::of(&now) != file) {
        return false;
    }
    let _ = fs::remove_file(path);
    true
}

/// How a copy to a name ended when it did not.
#[derive(Debug)]
pub enum CopyError {
    /// Something already has the name.
    Taken,
    Failed(ApiError),
}

/// Copies the picked file to `dest`, which must not exist: it is made exclusively, so a file
/// already there, or one a sync or a cloud client puts there meanwhile, is never written over and
/// a link is never followed. What was made and not finished is removed, unless another file has its
/// name by then. The copy has the permissions the file has, as `std::fs::copy` gives. `name`
/// is the file an error names: the picked one, or the stored one that the copy is to replace.
/// Returns which file was made.
///
/// Errors: `Taken` when the name is; `Failed` with `Io` "Couldn't copy <name>: <reason>" when
/// anything else fails, and with the error of [`Picked::read_through`] when the file changed.
pub fn copy_new(picked: &mut Picked, dest: &Path, name: &str) -> Result<FileId, CopyError> {
    let failed = |error: io::Error| {
        CopyError::Failed(ApiError::io(format!("Couldn't copy {name}: {error}")))
    };
    let mut output = match OpenOptions::new().write(true).create_new(true).open(dest) {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Err(CopyError::Taken),
        Err(error) => return Err(failed(error)),
    };
    let file = output
        .metadata()
        .map(|meta| FileId::of(&meta))
        .map_err(failed)?;
    let copied = picked
        .read_through(|chunk| output.write_all(chunk))
        .map_err(|error| match error {
            ReadError::Io(error) => failed(error),
            ReadError::Changed(error) => CopyError::Failed(error),
        })
        .and_then(|()| {
            let permissions = picked.permissions().map_err(failed)?;
            output.set_permissions(permissions).map_err(failed)
        });
    if copied.is_err() {
        // While `output` is open, no other file can have its identity.
        remove_own(dest, file);
    }
    copied.map(|()| file)
}
