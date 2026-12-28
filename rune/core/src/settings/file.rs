//! The file operations of the settings: following links, reading what is there, and writing a
//! file so that it is either the old one or the new one, never part of one.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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
