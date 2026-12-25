//! Which of this process's open descriptors lead to a library's database files, to prove a
//! connection really closed.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// The database file and the side files SQLite makes beside it.
const SUFFIXES: [&str; 4] = ["", "-wal", "-shm", "-journal"];

/// What a descriptor leads to: a file, whether or not it still has a name.
pub type FileId = (u64, u64);

/// Every open descriptor of this process and the path it leads to. A descriptor with no path
/// (a pipe, a file already deleted) is left out.
fn open_paths() -> Vec<(libc::c_int, PathBuf)> {
    // SAFETY: `getdtablesize` takes no arguments and only reads a limit.
    let limit = unsafe { libc::getdtablesize() }.clamp(0, 8192);
    (0..limit)
        .filter_map(|fd| path_of(fd).map(|path| (fd, path)))
        .collect()
}

/// Where the descriptors of `db`'s file and side files would be found: the database's folder
/// resolved, and the names beside it. `None` when that folder is gone.
fn names_of(db: &Path) -> Option<Vec<PathBuf>> {
    let folder = std::fs::canonicalize(db.parent()?).ok()?;
    let file = db.file_name()?.to_string_lossy().into_owned();
    Some(
        SUFFIXES
            .iter()
            .map(|suffix| folder.join(format!("{file}{suffix}")))
            .collect(),
    )
}

/// How many descriptors of this process are open on the database file `db` or its `-wal`, `-shm`
/// or `-journal` file right now.
pub fn open_descriptors_of(db: &Path) -> usize {
    let Some(names) = names_of(db) else {
        return 0;
    };
    open_paths()
        .iter()
        .filter(|(_, path)| names.contains(path))
        .count()
}

/// The identity of each file that a descriptor on `db` or its side files leads to now. Unlike a
/// path, it still says which file it was once the folder is deleted: see [`still_open`].
pub fn identities_of(db: &Path) -> Vec<FileId> {
    let Some(names) = names_of(db) else {
        return Vec::new();
    };
    open_paths()
        .iter()
        .filter(|(_, path)| names.contains(path))
        .filter_map(|(fd, _)| identity(*fd))
        .collect()
}

/// How many descriptors of this process lead to one of `files` right now, deleted or not.
pub fn still_open(files: &[FileId]) -> usize {
    // SAFETY: `getdtablesize` takes no arguments and only reads a limit.
    let limit = unsafe { libc::getdtablesize() }.clamp(0, 8192);
    (0..limit)
        .filter_map(identity)
        .filter(|id| files.contains(id))
        .count()
}

fn identity(fd: libc::c_int) -> Option<FileId> {
    // SAFETY: `fstat` fills a zeroed `stat`, which is plain data, for a descriptor that may be
    // closed (then it fails and nothing is read).
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return None;
    }
    Some((stat.st_dev as u64, stat.st_ino as u64))
}

#[cfg(target_os = "macos")]
fn path_of(fd: libc::c_int) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = [0 as libc::c_char; libc::PATH_MAX as usize];
    // SAFETY: `F_GETPATH` writes at most PATH_MAX bytes, which `buf` has room for.
    let got = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
    if got == -1 {
        return None;
    }
    // SAFETY: on success the buffer holds a NUL-terminated path.
    let bytes = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_bytes();
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(target_os = "linux")]
fn path_of(fd: libc::c_int) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()
}
