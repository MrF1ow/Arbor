//! Chat threads, the files `.arbor/users/<email>/chat/<class>/index.json` and
//! `<thread>.jsonl` as v0.6.3 wrote them, and the Tauri app still does.
//!
//! * `index.json` is `{"version":1,"threads":[{id,title,mode,created_at,updated_at}]}`, compact,
//!   with no final newline. A thread file is one compact JSON line per message whose keys are
//!   **sorted**, nested ones too: v0.6.3's `serde_json` has no `preserve_order`, so a line it
//!   writes has its keys in alphabetical order; Core's has it on, so lines are sorted here
//!   before they are written. Anything else about the lines is kept: the values, the order of
//!   the lines, the text.
//! * A class's chats belong to one user and one class; the whole library's are in the class
//!   `.library`. Older versions kept one file per class (`chat/<class>.jsonl`, and before that
//!   `.arbor/chat/<class>.jsonl`): the first look at a class splits it into threads and sets it
//!   aside as `<class>.jsonl.migrated` (the oldest as `.bak`).
//! * Timestamps are `YYYY-MM-DDTHH:MM:SS.fffZ`. Threads saved by one build carry
//!   `YYYY-MM-DDTHH:MM:SSZ.fff`: that form is read as the first and written as the first the next
//!   time a thread is written.
//!
//! How each file reads when it isn't what it should be, as v0.6.3 reads it (nothing is repaired):
//! an index that doesn't parse, or whose fields have the wrong type, fails the call as `Io` with
//! where the fault is (never the text there), and a write is refused with it; fields an index holds
//! that this doesn't know are dropped the next time the index is written; a line of a thread file
//! that doesn't parse is skipped when the thread is read, and stays in the file; a thread file that
//! isn't in the index isn't listed.
//!
//! Writes: the index and every thread file made by a migration are put in place with a
//! temporary file and a rename ([`atomic_file`]); lines are added in one write in append mode.
//! A failed add is cut back and leaves no half line, and one whose index write fails leaves no
//! line without an index entry. One lock serialises the chat writes of this process; two Arbors
//! on one file is not solved: the last rename wins.

use std::collections::{hash_map::DefaultHasher, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic_file;
use crate::clock::Clock;
use crate::error::ApiError;
use crate::json_keys::sorted_keys;
use crate::library_paths::{
    resolve_entry, resolve_for_write, resolve_in_root, UserArea, UserNames,
};
use crate::names::{validate_chat_course, validate_chat_line_role, validate_chat_mode};

static THREAD_ID_COUNTER: AtomicU64 = AtomicU64::new(0);
static CHAT_INDEX_LOCK: Mutex<()> = Mutex::new(());
/// How many calls are waiting for [`CHAT_INDEX_LOCK`] right now.
static WAITING: AtomicUsize = AtomicUsize::new(0);

/// The lock of every chat write in this process. One that a panic poisoned is taken over: the
/// files it guards are only ever replaced whole, so there is nothing half done to fear.
///
/// It is one lock for every thread, class and library, and not one for each thread file: a class's
/// threads share its `index.json`, which each append, rename and mode change reads and replaces
/// whole, so a lock for each thread file alone would let one write's index undo another's. A
/// process-wide lock also covers every way of spelling one library (a link to it, another case on
/// a volume that ignores case), which a lock keyed by path would have to resolve first. Each write
/// holds it for one read, one append and one replace, so the wait is short.
fn index_lock() -> MutexGuard<'static, ()> {
    WAITING.fetch_add(1, Ordering::SeqCst);
    let guard = CHAT_INDEX_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    WAITING.fetch_sub(1, Ordering::SeqCst);
    guard
}

/// Holds the lock of the chat writes until the guard is dropped: for a test that decides when a
/// write may go on.
#[doc(hidden)]
pub fn hold_chat_writes() -> impl Drop {
    index_lock()
}

/// How many calls are waiting for the lock of the chat writes. For a test that must know a write
/// has reached it.
#[doc(hidden)]
pub fn chat_writes_waiting() -> usize {
    WAITING.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThreadMeta {
    pub id: String,
    pub title: String,
    pub mode: String,
    pub created_at: String,
    pub updated_at: String,
}

/// A line a chat answer put in a thread's file: where its bytes end and what they are, which is
/// what [`ChatThreads::replace_answer`] finds it by.
#[derive(Debug, Clone)]
pub struct SavedLine {
    end: u64,
    bytes: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ChatIndex {
    version: u32,
    threads: Vec<ThreadMeta>,
}

impl ChatIndex {
    fn empty() -> ChatIndex {
        ChatIndex {
            version: 1,
            threads: Vec::new(),
        }
    }
}

pub fn title_from_user_message(content: &str) -> String {
    let collapsed = content.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 60 {
        return collapsed;
    }
    // The byte just after the 60th character.
    let cut_byte = collapsed
        .char_indices()
        .nth(59)
        .map_or(0, |(idx, ch)| idx + ch.len_utf8());
    let cut = &collapsed[..cut_byte];
    if let Some(last_space) = cut.rfind(' ') {
        if last_space > 0 {
            return format!("{}…", &cut[..last_space]);
        }
    }
    format!("{cut}…")
}

fn invalid_thread_id() -> ApiError {
    ApiError::invalid("Invalid thread id")
}

/// `t-YYYYMMDDTHHMMSSZ-xxxxxx`: 25 characters, the hex in lower case.
pub fn validate_thread_id(thread: &str) -> Result<(), ApiError> {
    let bytes = thread.as_bytes();
    let shaped = bytes.len() == 25
        && thread.starts_with("t-")
        && bytes[17] == b'Z'
        && bytes[18] == b'-'
        && bytes[2..10].iter().all(u8::is_ascii_digit)
        && bytes[10] == b'T'
        && bytes[11..17].iter().all(u8::is_ascii_digit)
        && bytes[19..]
            .iter()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
    if shaped {
        Ok(())
    } else {
        Err(invalid_thread_id())
    }
}

fn random_hex6() -> String {
    let mut hasher = DefaultHasher::new();
    std::time::SystemTime::now().hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    THREAD_ID_COUNTER
        .fetch_add(1, Ordering::Relaxed)
        .hash(&mut hasher);
    format!("{:06x}", (hasher.finish() as u32) & 0xffffff)
}

/// Threads saved since 2026-10-22 carry `YYYY-MM-DDTHH:MM:SSZ.fff`, which is not RFC 3339.
/// Rewrite that form to `YYYY-MM-DDTHH:MM:SS.fffZ`; anything else is returned unchanged.
pub fn normalize_stamp(ts: &str) -> String {
    const HEAD_LEN: usize = "YYYY-MM-DDTHH:MM:SS".len();
    if ts.is_ascii() && ts.len() > HEAD_LEN + 2 {
        let (head, rest) = ts.split_at(HEAD_LEN);
        if let Some(digits) = rest.strip_prefix("Z.") {
            let b = head.as_bytes();
            let shaped = b.iter().enumerate().all(|(i, c)| match i {
                4 | 7 => *c == b'-',
                10 => *c == b'T',
                13 | 16 => *c == b':',
                _ => c.is_ascii_digit(),
            });
            if shaped && digits.bytes().all(|c| c.is_ascii_digit()) {
                return format!("{head}.{digits}Z");
            }
        }
    }
    ts.to_string()
}

fn sort_threads(threads: &mut [ThreadMeta]) {
    threads.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| b.id.cmp(&a.id))
    });
}

/// `YYYYMMDDTHHMMSSZ` of an RFC 3339 time, or `None` when the text isn't one in that shape.
fn compact_timestamp_for_id(ts: &str) -> Option<String> {
    let ts = ts.trim();
    if ts.len() < 19 || !ts.is_ascii() {
        return None;
    }
    if ts.as_bytes().get(10) != Some(&b'T') {
        return None;
    }
    let (y, m, d) = (&ts[0..4], &ts[5..7], &ts[8..10]);
    let (h, min, sec) = (&ts[11..13], &ts[14..16], &ts[17..19]);
    if ![y, m, d, h, min, sec]
        .iter()
        .all(|part| part.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    Some(format!("{y}{m}{d}T{h}{min}{sec}Z"))
}

/// One thread line as it is written: compact, keys sorted, a newline.
fn line_bytes(line: &Value) -> Result<Vec<u8>, ApiError> {
    let mut bytes =
        serde_json::to_vec(&sorted_keys(line)).map_err(|error| ApiError::io(error.to_string()))?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn has_role(line: &Value, role: &str) -> bool {
    line.get("role").and_then(Value::as_str) == Some(role)
}

fn segment_has_dialogue(segment: &[Value]) -> bool {
    segment
        .iter()
        .any(|line| has_role(line, "user") || has_role(line, "assistant"))
}

fn mode_from_segment(segment: &[Value]) -> String {
    for line in segment.iter().rev() {
        if has_role(line, "user") {
            if let Some(mode) = line.get("mode").and_then(Value::as_str) {
                if mode == "ask" || mode == "explain" {
                    return mode.to_string();
                }
            }
        }
    }
    "ask".to_string()
}

fn title_from_segment(segment: &[Value]) -> String {
    for line in segment {
        if has_role(line, "user") {
            if let Some(content) = line.get("content").and_then(Value::as_str) {
                return title_from_user_message(content);
            }
        }
    }
    "New chat".to_string()
}

fn ts_from_line(line: &Value) -> Option<String> {
    line.get("ts").and_then(Value::as_str).map(str::to_string)
}

/// The lines of `text` that parse; blank and broken ones are skipped.
fn parse_lines(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The error of an index that doesn't parse. serde's own text quotes the value it stopped at, and
/// the index holds titles, which are what a person typed: only the kind of fault and where it is
/// are given.
fn corrupt_index(error: serde_json::Error) -> ApiError {
    let kind = match error.classify() {
        serde_json::error::Category::Io => "unreadable",
        serde_json::error::Category::Syntax => "not valid JSON",
        serde_json::error::Category::Data => "has a field of the wrong type",
        serde_json::error::Category::Eof => "ends too soon",
    };
    ApiError::io(format!(
        "chat index {kind} at line {} column {}",
        error.line(),
        error.column()
    ))
}

fn io_text(error: std::io::Error) -> ApiError {
    ApiError::io(error.to_string())
}

fn thread_not_found() -> ApiError {
    ApiError::not_found("Thread not found")
}

/// The chat threads of a library, read and written through `names` (which says what the user's
/// folder is called: git's `user.email`) and `clock`.
pub struct ChatThreads<'a> {
    pub names: &'a dyn UserNames,
    pub clock: &'a dyn Clock,
}

/// One class's chat folder: where it is, and what it is called, for one operation.
struct Chat<'c> {
    area: UserArea,
    course: &'c str,
    /// `.arbor/users/<email>/chat/<class>`, relative to the library.
    relative: PathBuf,
}

impl Chat<'_> {
    fn dir(&self) -> Result<PathBuf, ApiError> {
        resolve_for_write(self.area.root(), &self.relative)
    }

    fn index_file(&self) -> Result<PathBuf, ApiError> {
        resolve_for_write(self.area.root(), self.relative.join("index.json"))
    }

    fn thread_file(&self, thread: &str) -> Result<PathBuf, ApiError> {
        validate_thread_id(thread)?;
        resolve_for_write(
            self.area.root(),
            self.relative.join(format!("{thread}.jsonl")),
        )
    }
}

impl ChatThreads<'_> {
    fn now(&self) -> String {
        self.clock
            .now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    }

    fn open<'c>(&self, root: &Path, course: &'c str) -> Result<Chat<'c>, ApiError> {
        validate_chat_course(course)?;
        let area = UserArea::open(self.names, root)?;
        let relative = area.relative("chat").join(course);
        Ok(Chat {
            area,
            course,
            relative,
        })
    }

    fn new_thread_id(&self, ts: Option<&str>) -> String {
        let compact = ts
            .and_then(compact_timestamp_for_id)
            .unwrap_or_else(|| self.clock.now().format("%Y%m%dT%H%M%SZ").to_string());
        format!("t-{compact}-{}", random_hex6())
    }

    fn allocate_thread_id(
        &self,
        index: &ChatIndex,
        course_dir: &Path,
        ts: Option<&str>,
        reserved: &HashSet<String>,
    ) -> Result<String, ApiError> {
        for _ in 0..128 {
            let id = self.new_thread_id(ts);
            if reserved.contains(&id) || index.threads.iter().any(|entry| entry.id == id) {
                continue;
            }
            if course_dir.join(format!("{id}.jsonl")).is_file() {
                continue;
            }
            return Ok(id);
        }
        Err(ApiError::io("Could not allocate a unique thread id"))
    }

    fn read_index(path: &Path) -> Result<ChatIndex, ApiError> {
        if !path.is_file() {
            return Ok(ChatIndex::empty());
        }
        let bytes = fs::read(path).map_err(io_text)?;
        let mut index: ChatIndex = serde_json::from_slice(&bytes).map_err(corrupt_index)?;
        for thread in &mut index.threads {
            thread.created_at = normalize_stamp(&thread.created_at);
            thread.updated_at = normalize_stamp(&thread.updated_at);
        }
        Ok(index)
    }

    fn write_index(dir: &Path, index: &ChatIndex) -> Result<(), ApiError> {
        fs::create_dir_all(dir).map_err(io_text)?;
        let bytes = serde_json::to_vec(index).map_err(|error| ApiError::io(error.to_string()))?;
        atomic_file::replace(&dir.join("index.json"), &bytes)
    }

    /// The file the class's chats were kept in before threads, moved to where this user's
    /// folder keeps it first (from `.arbor/chat/`, keeping the old one as `.bak`). Whether
    /// there is one.
    fn move_legacy(&self, chat: &Chat) -> Result<bool, ApiError> {
        let root = chat.area.root();
        let name = format!("{}.jsonl", chat.course);
        let new = resolve_entry(root, chat.area.relative("chat").join(&name))?;
        let old_dir = Path::new(".arbor").join("chat");
        let old = resolve_entry(root, old_dir.join(&name))?;
        if !new.is_file() && old.is_file() {
            // What is copied must be the library's own.
            resolve_in_root(root, old_dir.join(&name))?;
            let bak = resolve_entry(root, old_dir.join(format!("{name}.bak")))?;
            migrate_derived_file(&old, &new, &bak)?;
        }
        Ok(new.is_file())
    }

    /// Sets the legacy file aside as `<class>.jsonl.migrated`.
    fn rename_legacy(&self, chat: &Chat) -> Result<(), ApiError> {
        let folder = chat.area.relative("chat");
        let from = resolve_entry(
            chat.area.root(),
            folder.join(format!("{}.jsonl", chat.course)),
        )?;
        let to = resolve_entry(
            chat.area.root(),
            folder.join(format!("{}.jsonl.migrated", chat.course)),
        )?;
        fs::rename(&from, &to).map_err(io_text)
    }

    /// Splits a class's single legacy file into threads the first time it is looked at.
    fn ensure_migrated(&self, chat: &Chat) -> Result<(), ApiError> {
        let _guard = index_lock();
        let course_dir = chat.dir()?;
        let index_file = course_dir.join("index.json");
        if !self.move_legacy(chat)? {
            return Ok(());
        }
        if index_file.is_file() {
            return self.rename_legacy(chat);
        }
        // The thread files this attempt makes, taken away again when it fails before an index lists
        // them: the legacy file stays and the next look starts over.
        let mut made: Vec<PathBuf> = Vec::new();
        let migrated = self.split_legacy(chat, &course_dir, &mut made);
        if migrated.is_err() {
            for path in made {
                let _ = fs::remove_file(path);
            }
        }
        migrated
    }

    fn split_legacy(
        &self,
        chat: &Chat,
        course_dir: &Path,
        made: &mut Vec<PathBuf>,
    ) -> Result<(), ApiError> {
        let folder = chat.area.relative("chat");
        let legacy = resolve_in_root(
            chat.area.root(),
            folder.join(format!("{}.jsonl", chat.course)),
        )?;
        remove_orphan_thread_files(course_dir)?;
        let text = fs::read_to_string(legacy).map_err(io_text)?;
        let mut segments: Vec<Vec<Value>> = Vec::new();
        let mut current = Vec::new();
        for line in parse_lines(&text) {
            if has_role(&line, "session") {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
            } else {
                current.push(line);
            }
        }
        if !current.is_empty() {
            segments.push(current);
        }

        let mut threads: Vec<ThreadMeta> = Vec::new();
        let mut reserved_ids = HashSet::new();
        for segment in segments {
            if !segment_has_dialogue(&segment) {
                continue;
            }
            let created_at = segment
                .first()
                .and_then(ts_from_line)
                .unwrap_or_else(|| self.now());
            let updated_at = segment
                .last()
                .and_then(ts_from_line)
                .unwrap_or_else(|| created_at.clone());
            let so_far = ChatIndex {
                version: 1,
                threads: threads.clone(),
            };
            let id =
                self.allocate_thread_id(&so_far, course_dir, Some(&created_at), &reserved_ids)?;
            reserved_ids.insert(id.clone());
            let mut bytes = Vec::new();
            for line in &segment {
                if has_role(line, "user") || has_role(line, "assistant") {
                    bytes.extend(line_bytes(line)?);
                }
            }
            fs::create_dir_all(course_dir).map_err(io_text)?;
            let path = course_dir.join(format!("{id}.jsonl"));
            atomic_file::replace(&path, &bytes)?;
            made.push(path);
            threads.push(ThreadMeta {
                id,
                title: title_from_segment(&segment),
                mode: mode_from_segment(&segment),
                created_at,
                updated_at,
            });
        }
        Self::write_index(
            course_dir,
            &ChatIndex {
                version: 1,
                threads,
            },
        )?;
        // The index lists the threads now, so they stay whatever happens next: a legacy file that
        // can't be set aside here is set aside by a later look.
        made.clear();
        self.rename_legacy(chat)
    }

    /// The class's threads, newest change first. The first look at a class migrates its legacy
    /// file. Stamps in the old form are read as the new one and stay as they are on disk until
    /// the next write.
    pub fn list(&self, root: &Path, course: &str) -> Result<Vec<ThreadMeta>, ApiError> {
        let chat = self.open(root, course)?;
        self.ensure_migrated(&chat)?;
        let _guard = index_lock();
        let mut threads = Self::read_index(&chat.index_file()?)?.threads;
        sort_threads(&mut threads);
        Ok(threads)
    }

    pub fn create(&self, root: &Path, course: &str, mode: &str) -> Result<ThreadMeta, ApiError> {
        validate_chat_mode(mode)?;
        let chat = self.open(root, course)?;
        self.ensure_migrated(&chat)?;
        let _guard = index_lock();
        let course_dir = chat.dir()?;
        let mut index = Self::read_index(&chat.index_file()?)?;
        let now = self.now();
        let id = self.allocate_thread_id(&index, &course_dir, None, &HashSet::new())?;
        let meta = ThreadMeta {
            id,
            title: "New chat".to_string(),
            mode: mode.to_string(),
            created_at: now.clone(),
            updated_at: now,
        };
        index.threads.push(meta.clone());
        Self::write_index(&course_dir, &index)?;
        Ok(meta)
    }

    /// The lines of a thread that parse, in the order they were written; none for a thread whose
    /// file isn't there.
    pub fn read(&self, root: &Path, course: &str, thread: &str) -> Result<Vec<Value>, ApiError> {
        validate_thread_id(thread)?;
        let chat = self.open(root, course)?;
        self.ensure_migrated(&chat)?;
        let path = chat.thread_file(thread)?;
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let text = fs::read_to_string(&path).map_err(io_text)?;
        Ok(parse_lines(&text))
    }

    /// Adds `lines` to the thread and bumps its change time; the first user line names a thread
    /// that is still "New chat".
    pub fn append(
        &self,
        root: &Path,
        course: &str,
        thread: &str,
        lines: &[Value],
    ) -> Result<ThreadMeta, ApiError> {
        self.append_lines(root, course, thread, lines)
            .map(|(entry, _)| entry)
    }

    /// The thread's entry in the class's index, for an answer that will be added to its file.
    ///
    /// Errors: `NotFound` "Thread not found" for a thread the index does not list; `Invalid`
    /// "Invalid path" when its file is a link that leaves the library, where no answer could be
    /// saved.
    pub fn find(&self, root: &Path, course: &str, thread: &str) -> Result<ThreadMeta, ApiError> {
        validate_thread_id(thread)?;
        let chat = self.open(root, course)?;
        self.ensure_migrated(&chat)?;
        let _guard = index_lock();
        let entry = Self::read_index(&chat.index_file()?)?
            .threads
            .into_iter()
            .find(|entry| entry.id == thread)
            .ok_or_else(thread_not_found)?;
        chat.thread_file(thread)?;
        Ok(entry)
    }

    /// Adds the one line of a chat answer, as [`ChatThreads::append`] does, and says where it went
    /// so that [`ChatThreads::replace_answer`] can put another in its place.
    pub fn append_answer(
        &self,
        root: &Path,
        course: &str,
        thread: &str,
        line: &Value,
    ) -> Result<(ThreadMeta, SavedLine), ApiError> {
        let bytes = line_bytes(line)?;
        let (entry, end) = self.append_lines(root, course, thread, std::slice::from_ref(line))?;
        Ok((entry, SavedLine { end, bytes }))
    }

    /// Puts `line` where `saved` is in the thread's file, under the same lock as every other write,
    /// and leaves the lines before and after it, and the index, as they are. When `saved` is no
    /// longer where it was (the file changed since) the same bytes are looked for from the end of
    /// the file, and when they are not there `line` is added as a new last line. The file is
    /// replaced whole, so a failure leaves it as it was.
    ///
    /// Errors: `NotFound` "Thread not found" for a thread the index no longer lists, `Io` for the
    /// system's failure.
    pub fn replace_answer(
        &self,
        root: &Path,
        course: &str,
        thread: &str,
        saved: &SavedLine,
        line: &Value,
    ) -> Result<SavedLine, ApiError> {
        validate_thread_id(thread)?;
        validate_chat_line_role(line)?;
        let chat = self.open(root, course)?;
        self.ensure_migrated(&chat)?;
        let _guard = index_lock();
        if !Self::read_index(&chat.index_file()?)?
            .threads
            .iter()
            .any(|entry| entry.id == thread)
        {
            return Err(thread_not_found());
        }
        let path = chat.thread_file(thread)?;
        let current = fs::read(&path).map_err(io_text)?;
        let new_bytes = line_bytes(line)?;
        let old = saved.bytes.as_slice();
        let start = usize::try_from(saved.end)
            .ok()
            .and_then(|end| end.checked_sub(old.len()))
            .filter(|start| current.get(*start..*start + old.len()) == Some(old))
            .or_else(|| current.windows(old.len()).rposition(|window| window == old));
        let mut next = Vec::with_capacity(current.len() + new_bytes.len() + 1);
        let end = match start {
            Some(start) => {
                next.extend_from_slice(&current[..start]);
                next.extend_from_slice(&new_bytes);
                let end = next.len();
                next.extend_from_slice(&current[start + old.len()..]);
                end
            }
            None => {
                next.extend_from_slice(&current);
                if !current.is_empty() && !current.ends_with(b"\n") {
                    next.push(b'\n');
                }
                next.extend_from_slice(&new_bytes);
                next.len()
            }
        };
        atomic_file::replace(&path, &next)?;
        Ok(SavedLine {
            end: end as u64,
            bytes: new_bytes,
        })
    }

    fn append_lines(
        &self,
        root: &Path,
        course: &str,
        thread: &str,
        lines: &[Value],
    ) -> Result<(ThreadMeta, u64), ApiError> {
        validate_thread_id(thread)?;
        for line in lines {
            validate_chat_line_role(line)?;
        }
        let chat = self.open(root, course)?;
        self.ensure_migrated(&chat)?;
        let _guard = index_lock();
        let course_dir = chat.dir()?;
        let mut index = Self::read_index(&chat.index_file()?)?;
        let position = index
            .threads
            .iter()
            .position(|entry| entry.id == thread)
            .ok_or_else(thread_not_found)?;
        let mut entry = index.threads[position].clone();
        let mut bytes = Vec::new();
        for line in lines {
            bytes.extend(line_bytes(line)?);
            if entry.title == "New chat" && has_role(line, "user") {
                if let Some(content) = line.get("content").and_then(Value::as_str) {
                    entry.title = title_from_user_message(content);
                }
            }
        }
        entry.updated_at = self.now();
        fs::create_dir_all(&course_dir).map_err(io_text)?;
        let added = atomic_file::append(&chat.thread_file(thread)?, &bytes)?;
        let end = added.end();
        index.threads[position] = entry.clone();
        if let Err(error) = Self::write_index(&course_dir, &index) {
            // A line with no index entry would show up nowhere and then be written again.
            let _ = added.undo();
            return Err(error);
        }
        Ok((entry, end))
    }

    fn change(
        &self,
        root: &Path,
        course: &str,
        thread: &str,
        edit: impl FnOnce(&mut ThreadMeta),
    ) -> Result<ThreadMeta, ApiError> {
        let chat = self.open(root, course)?;
        self.ensure_migrated(&chat)?;
        let _guard = index_lock();
        let course_dir = chat.dir()?;
        let mut index = Self::read_index(&chat.index_file()?)?;
        let entry = index
            .threads
            .iter_mut()
            .find(|entry| entry.id == thread)
            .ok_or_else(thread_not_found)?;
        edit(entry);
        entry.updated_at = self.now();
        let updated = entry.clone();
        Self::write_index(&course_dir, &index)?;
        Ok(updated)
    }

    /// A title of 1 to 120 characters, as typed (spaces around it are dropped).
    pub fn rename(
        &self,
        root: &Path,
        course: &str,
        thread: &str,
        title: &str,
    ) -> Result<ThreadMeta, ApiError> {
        validate_thread_id(thread)?;
        let trimmed = title.trim();
        let char_count = trimmed.chars().count();
        if !(1..=120).contains(&char_count) {
            return Err(ApiError::invalid("Title must be 1–120 characters"));
        }
        self.change(root, course, thread, |entry| {
            entry.title = trimmed.to_string();
        })
    }

    pub fn set_mode(
        &self,
        root: &Path,
        course: &str,
        thread: &str,
        mode: &str,
    ) -> Result<ThreadMeta, ApiError> {
        validate_thread_id(thread)?;
        validate_chat_mode(mode)?;
        self.change(root, course, thread, |entry| {
            entry.mode = mode.to_string();
        })
    }

    /// Takes the thread out of the index, then removes its file: a failure between the two leaves
    /// a file nothing lists, never an entry with no file.
    pub fn delete(&self, root: &Path, course: &str, thread: &str) -> Result<(), ApiError> {
        validate_thread_id(thread)?;
        let chat = self.open(root, course)?;
        self.ensure_migrated(&chat)?;
        let _guard = index_lock();
        let course_dir = chat.dir()?;
        let mut index = Self::read_index(&chat.index_file()?)?;
        let before = index.threads.len();
        index.threads.retain(|entry| entry.id != thread);
        if index.threads.len() == before {
            return Err(thread_not_found());
        }
        let file = resolve_entry(
            chat.area.root(),
            chat.relative.join(format!("{thread}.jsonl")),
        )?;
        Self::write_index(&course_dir, &index)?;
        // A link goes too, whatever it leads to.
        if fs::symlink_metadata(&file).is_ok_and(|meta| !meta.is_dir()) {
            fs::remove_file(&file).map_err(io_text)?;
        }
        Ok(())
    }

    pub fn delete_all(&self, root: &Path, course: &str) -> Result<(), ApiError> {
        let chat = self.open(root, course)?;
        self.ensure_migrated(&chat)?;
        let _guard = index_lock();
        let dir = resolve_entry(chat.area.root(), &chat.relative)?;
        if dir.is_dir() {
            fs::remove_dir_all(&dir).map_err(io_text)?;
        }
        Ok(())
    }
}

fn remove_orphan_thread_files(course_dir: &Path) -> Result<(), ApiError> {
    if !course_dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(course_dir).map_err(io_text)? {
        let entry = entry.map_err(io_text)?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("t-") && name.ends_with(".jsonl") {
            fs::remove_file(entry.path()).map_err(io_text)?;
        }
    }
    Ok(())
}

/// Copies a file kept where an older version put it to where this one keeps it, and sets the old
/// one aside as `bak` (or removes it when a `bak` is there already). Nothing happens when the new
/// file is there or the old one isn't. The new file is made whole or not at all; a failure after
/// it leaves both files, and the new one is then taken as the file.
pub fn migrate_derived_file(old: &Path, new: &Path, bak: &Path) -> Result<(), ApiError> {
    if new.is_file() || !old.is_file() {
        return Ok(());
    }
    if let Some(parent) = new.parent() {
        fs::create_dir_all(parent).map_err(io_text)?;
    }
    let bytes = fs::read(old).map_err(io_text)?;
    atomic_file::replace(new, &bytes)?;
    if !bak.is_file() {
        fs::rename(old, bak).map_err(io_text)
    } else {
        fs::remove_file(old).map_err(io_text)
    }
}
