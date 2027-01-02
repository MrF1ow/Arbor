//! What an import decides before it copies anything: which picked file clashes with which stored
//! source, and so what happens to each pick.
//!
//! The class's manifest (`arbor-course.json`) is read for the sources it knows and the digest files
//! their records name, and nothing else of it. Its keys are data: the stored file an Update writes
//! over is always `<import folder>/<name>`, with a name that is one plain name, whatever the key
//! says.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::picked::{self, Hashed, ReadHooks, Stamp};
use super::{CopyKind, CopyStep, FlagChange, ImportChoice, ImportStep};
use crate::error::{ApiError, ErrorKind};
use crate::library_paths::{resolve_entry, resolve_in_root};

/// What the import reads from `arbor-course.json`: the sources, each with its latest stored hash,
/// and the digest files their records name. Everything else in the manifest, the added `lectures`
/// map included, is ignored. A manifest that can't be read counts as no manifest.
#[derive(Default)]
pub(super) struct ImportManifest {
    /// Every source the manifest knows, a `sources` key or a record's `source_path`, whether or not
    /// its file is still on disk. The value is the source's latest hash: its `sources` entry's,
    /// else, for a manifest from before those entries, its latest record's.
    sources: BTreeMap<String, Option<String>>,
    digests: HashMap<String, Vec<String>>,
}

impl ImportManifest {
    /// The manifest of the class `course`.
    ///
    /// Errors: `Invalid` "Invalid path" when the file leads out of the library.
    pub(super) fn read(root: &Path, course: &str) -> Result<ImportManifest, ApiError> {
        let mut manifest = ImportManifest::default();
        let path = match resolve_in_root(root, Path::new(course).join("arbor-course.json")) {
            Ok(path) => path,
            Err(error) if error.kind == ErrorKind::NotFound => return Ok(manifest),
            Err(error) => return Err(error),
        };
        let Ok(text) = fs::read_to_string(path) else {
            return Ok(manifest);
        };
        let Ok(doc) = serde_json::from_str::<Value>(&text) else {
            return Ok(manifest);
        };
        let mut record_hash: HashMap<String, String> = HashMap::new();
        for record in doc
            .get("records")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(source) = record.get("source_path").and_then(Value::as_str) else {
                continue;
            };
            manifest.sources.entry(source.to_string()).or_insert(None);
            if let Some(hash) = record.get("source_hash").and_then(Value::as_str) {
                record_hash.insert(source.to_string(), hash.to_string());
            }
            if let Some(digest) = record.get("digest_file").and_then(Value::as_str) {
                manifest
                    .digests
                    .entry(source.to_string())
                    .or_default()
                    .push(digest.to_string());
            }
        }
        for (key, entry) in doc
            .get("sources")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let hash = entry
                .get("source_hash")
                .and_then(Value::as_str)
                .map(str::to_string);
            manifest.sources.insert(key.clone(), hash);
        }
        for (source, hash) in manifest.sources.iter_mut() {
            if hash.is_none() {
                *hash = record_hash.get(source).cloned();
            }
        }
        Ok(manifest)
    }

    /// The digest files of the sources in `folder` whose name, lower-cased, is one of `names`: the
    /// lectures a content check of those picks reads the titles of.
    fn digest_files_of(&self, folder: &str, names: &HashSet<String>) -> Vec<String> {
        self.sources
            .keys()
            .filter(|key| {
                let (parent, name) = as_the_worker_splits(key);
                parent == folder && names.contains(&name.to_lowercase())
            })
            .flat_map(|key| self.digests.get(key).into_iter().flatten().cloned())
            .collect()
    }

    /// A source has a lecture while one of its records' digest files is still there. A digest
    /// file the record names that leads out of the class is data that can't be trusted, and is
    /// not a lecture.
    fn has_lecture(&self, root: &Path, course: &str, source: &str) -> bool {
        self.digests.get(source).is_some_and(|files| {
            files.iter().any(|file| {
                resolve_in_root(root, Path::new(course).join(file)).is_ok_and(|path| path.is_file())
            })
        })
    }
}

/// The source a picked name clashes with.
struct Clash {
    /// Its path relative to the library root, spelled as stored: where Update, Rebuild and
    /// Replace write, and the key of its flags.
    stored_rel: String,
    /// Its latest stored hash, when the manifest has the source.
    hash: Option<String>,
    has_lecture: bool,
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The folder and the name the worker takes from a manifest key. Its `PurePosixPath` leaves out
/// empty and `.` parts, so `Biology//x.pdf` and `Biology/./x.pdf` are in `Biology` for it. A key
/// that starts with `/` is in no class folder for the worker and is taken as if it did not here:
/// that only checks a file more.
fn as_the_worker_splits(key: &str) -> (String, &str) {
    let mut parts: Vec<&str> = key
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let name = parts.pop().unwrap_or_default();
    (parts.join("/"), name)
}

/// Whether a manifest key's last part can be the name of a stored file.
pub(crate) fn is_plain_name(name: &str) -> bool {
    // One ordinary file name: not empty, not the folder itself or its parent, no separator.
    let mut parts = Path::new(name).components();
    let one_name = matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(only)), None) if only == name
    );
    one_name && !name.contains('\0')
}

/// What the import knows about the import folder before it copies anything.
pub(super) struct ImportScan {
    /// The folder as the manifest spells it: `Biology` or `Biology/Unit 2`.
    folder: String,
    root: PathBuf,
    course: String,
    manifest: ImportManifest,
    /// The names of the regular files in the folder, a link to one included. Only these can clash
    /// on disk, as in the worker's `_on_disk`: a folder named `x.pdf` is not a source.
    disk_files: Vec<String>,
    /// Lower-cased names a new file can't take: anything on disk (a folder too, which a file can't
    /// be written over), in the manifest, or given to an earlier file of this batch.
    pub(super) taken: HashSet<String>,
    /// Lower-cased names this batch writes to, or leaves where they are (a picked file that is
    /// already in the folder).
    written: HashSet<String>,
}

impl ImportScan {
    /// Reads the import folder `dest_dir` (of the class `course`, in the subfolder, if any).
    ///
    /// Errors: `Invalid` "Invalid path" when the manifest leads out of the library.
    pub(super) fn new(
        root: &Path,
        course: &str,
        subfolder: Option<&str>,
        dest_dir: &Path,
    ) -> Result<ImportScan, ApiError> {
        let folder = match subfolder {
            Some(sub) => format!("{course}/{sub}"),
            None => course.to_string(),
        };
        let manifest = ImportManifest::read(root, course)?;
        let mut on_disk: Vec<(String, PathBuf)> = fs::read_dir(dest_dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| {
                        (
                            entry.file_name().to_string_lossy().into_owned(),
                            entry.path(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut taken: HashSet<String> = on_disk.iter().map(|(n, _)| n.to_lowercase()).collect();
        // `metadata` follows links, as the worker's `is_file()` does.
        on_disk.retain(|(_, path)| fs::metadata(path).is_ok_and(|m| m.is_file()));
        let disk_files = on_disk.into_iter().map(|(name, _)| name).collect();
        taken.extend(
            manifest
                .sources
                .keys()
                .filter(|key| parent_of(key) == folder)
                .map(|key| name_of(key).to_lowercase()),
        );
        Ok(ImportScan {
            folder,
            root: root.to_path_buf(),
            course: course.to_string(),
            manifest,
            disk_files,
            taken,
            written: HashSet::new(),
        })
    }

    /// The folder as the manifest spells it, the first part of the key of every source in it.
    pub(super) fn folder(&self) -> &str {
        &self.folder
    }

    /// The source in this folder with this name, compared lower-cased: one in the manifest, else a
    /// file on disk that has no manifest entry. Where several match, the one spelled as the
    /// picked name, else the first.
    fn find_clash(&self, name: &str) -> Option<Clash> {
        let key = name.to_lowercase();
        let exact = format!("{}/{name}", self.folder);
        let stored: Vec<&String> = self
            .manifest
            .sources
            .keys()
            .filter(|path| {
                parent_of(path) == self.folder
                    && is_plain_name(name_of(path))
                    && name_of(path).to_lowercase() == key
            })
            .collect();
        if !stored.is_empty() {
            let source = stored
                .iter()
                .find(|path| ***path == exact)
                .unwrap_or(&stored[0]);
            return Some(Clash {
                // Built from the folder and the key's last part, never taken whole from the key.
                stored_rel: format!("{}/{}", self.folder, name_of(source)),
                hash: self.manifest.sources[*source].clone(),
                has_lecture: self.manifest.has_lecture(&self.root, &self.course, source),
            });
        }
        let mut on_disk: Vec<&String> = self
            .disk_files
            .iter()
            .filter(|disk| disk.to_lowercase() == key)
            .collect();
        on_disk.sort();
        let found = on_disk
            .iter()
            .find(|disk| ***disk == name)
            .or_else(|| on_disk.first())?;
        Some(Clash {
            stored_rel: format!("{}/{found}", self.folder),
            hash: None,
            has_lecture: false,
        })
    }
}

/// `<stem>-2.<ext>`, `-3`, ... the first name that is free on disk and not in `taken` (lower-cased
/// names, so a clash is judged as the manifest judges it).
pub(super) fn unique_dest(dir: &Path, file_name: &OsStr, taken: &HashSet<String>) -> PathBuf {
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let ext = path.extension().map(|s| s.to_string_lossy().into_owned());
    let mut n = 2u32;
    loop {
        let name = match &ext {
            Some(ext) => format!("{stem}-{n}.{ext}"),
            None => format!("{stem}-{n}"),
        };
        let candidate = dir.join(&name);
        // A name that is a link to nothing is taken too: `exists` follows it.
        if !taken.contains(&name.to_lowercase()) && fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
        n += 1;
    }
}

/// Whether `path` is in `dir`, both resolved with links followed. A path or folder that can't be
/// resolved is not.
fn path_is_under(path: &Path, dir: &Path) -> bool {
    match (path.canonicalize(), dir.canonicalize()) {
        (Ok(path), Ok(dir)) => path.starts_with(dir),
        _ => false,
    }
}

pub(super) fn dest_file_name(path: &Path) -> Result<String, ApiError> {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| ApiError::invalid(format!("Invalid path: {}", path.display())))
}

/// The SHA-256 of each picked file an import has read. The first plan runs before the repo lock
/// and the plan under it runs again from the library as it is then; the lock holds up syncs and job
/// launches, so the second plan must not read a big file a second time. A file that changed since
/// it was read (another stamp) is read again.
pub(super) struct PickedHashes<'a> {
    hooks: &'a ReadHooks<'a>,
    known: HashMap<PathBuf, Hashed>,
}

impl<'a> PickedHashes<'a> {
    pub(super) fn new(hooks: &'a ReadHooks<'a>) -> Self {
        PickedHashes {
            hooks,
            known: HashMap::new(),
        }
    }

    /// The hash of the file `path` leads to.
    ///
    /// Errors: as [`picked::sha256`].
    fn of(&mut self, path: &Path) -> Result<String, ApiError> {
        if let (Some(now), Some(known)) = (Stamp::of_path(path), self.known.get(path)) {
            if known.stamp == now {
                return Ok(known.sha256.clone());
            }
        }
        let hashed = picked::sha256(path, self.hooks)?;
        let sha256 = hashed.sha256.clone();
        self.known.insert(path.to_path_buf(), hashed);
        Ok(sha256)
    }

    /// What the file was when its hash was taken, when one was.
    pub(super) fn stamp_of(&self, path: &Path) -> Option<Stamp> {
        self.known.get(path).map(|hashed| hashed.stamp)
    }
}

/// Decides, before anything is copied, what happens to each picked file.
pub(super) fn plan_import(
    root: &Path,
    scan: &mut ImportScan,
    dest_dir: &Path,
    paths: &[String],
    choices: &HashMap<String, ImportChoice>,
    hashes: &mut PickedHashes,
) -> Result<Vec<ImportStep>, ApiError> {
    let mut steps = Vec::new();
    for src in paths {
        let src_path = Path::new(src);
        let file_name = src_path
            .file_name()
            .ok_or_else(|| ApiError::invalid(format!("Invalid path: {src}")))?;
        let name = file_name.to_string_lossy().into_owned();
        let key = name.to_lowercase();
        // A file already inside the import folder is not a clash: it stays where it is.
        if path_is_under(src_path, dest_dir) {
            scan.written.insert(key);
            steps.push(ImportStep::InPlace(name));
            continue;
        }
        let Some(clash) = scan.find_clash(&name) else {
            // Nothing stored has this name. Two new files that share one still get `-2`.
            let dest = if scan.taken.contains(&key) {
                unique_dest(dest_dir, file_name, &scan.taken)
            } else {
                dest_dir.join(file_name)
            };
            let out_name = dest_file_name(&dest)?;
            scan.taken.insert(out_name.to_lowercase());
            scan.written.insert(out_name.to_lowercase());
            steps.push(ImportStep::Copy(CopyStep {
                src: src_path.to_path_buf(),
                dest,
                kind: CopyKind::Create { auto_name: false },
                hashed_at: None,
            }));
            continue;
        };
        let mut choice = choices.get(src).copied().unwrap_or(ImportChoice::KeepBoth);
        if choice == ImportChoice::Skip {
            steps.push(ImportStep::Skip);
            continue;
        }
        // The same bytes as the source's latest version: nothing to import.
        let mut hashed_at = None;
        if let Some(stored_hash) = &clash.hash {
            let picked = hashes.of(src_path)?;
            hashed_at = hashes.stamp_of(src_path);
            if picked == *stored_hash {
                steps.push(ImportStep::Skip);
                continue;
            }
        }
        if !clash.has_lecture && matches!(choice, ImportChoice::Rebuild | ImportChoice::Replace) {
            choice = ImportChoice::Update; // no lecture to rebuild or reset
        }
        if choice != ImportChoice::KeepBoth && scan.written.contains(&key) {
            // An earlier file of this batch already took the stored file's name.
            choice = ImportChoice::KeepBoth;
        }
        if choice == ImportChoice::KeepBoth {
            let dest = unique_dest(dest_dir, file_name, &scan.taken);
            let out_name = dest_file_name(&dest)?;
            scan.taken.insert(out_name.to_lowercase());
            scan.written.insert(out_name.to_lowercase());
            steps.push(ImportStep::Copy(CopyStep {
                src: src_path.to_path_buf(),
                dest,
                kind: CopyKind::Create { auto_name: true },
                hashed_at,
            }));
            continue;
        }
        scan.written.insert(key);
        let flag = match choice {
            ImportChoice::Rebuild => Some((clash.stored_rel.clone(), FlagChange::Rebuild)),
            ImportChoice::Replace => Some((clash.stored_rel.clone(), FlagChange::ReplacePending)),
            _ => None,
        };
        let dest = resolve_entry(root, &clash.stored_rel)?;
        let missing = fs::symlink_metadata(&dest).is_err();
        steps.push(ImportStep::Copy(CopyStep {
            src: src_path.to_path_buf(),
            dest,
            kind: CopyKind::Overwrite { flag, missing },
            hashed_at,
        }));
    }
    Ok(steps)
}

/// The digest files a content check of `picks` in the class reads, relative to the class folder:
/// those of the sources a pick's name clashes with. Empty for a manifest that can't be read.
///
/// Errors: `Invalid` "Invalid path" when the manifest leads out of the library.
pub(crate) fn digest_files_a_check_reads(
    root: &Path,
    course: &str,
    subfolder: Option<&str>,
    picks: &[String],
) -> Result<Vec<String>, ApiError> {
    let folder = match subfolder {
        Some(sub) => format!("{course}/{sub}"),
        None => course.to_string(),
    };
    let names: HashSet<String> = picks
        .iter()
        .filter_map(|pick| Path::new(pick).file_name())
        .map(|name| name.to_string_lossy().to_lowercase())
        .collect();
    Ok(ImportManifest::read(root, course)?.digest_files_of(&folder, &names))
}
