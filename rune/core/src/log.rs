//! The log file, `arbor-rune.log`.
//!
//! One line per entry: `<UTC time, RFC 3339 with ms> <LEVEL> <module path> <message>`, a newline
//! inside a message written as `\n`. Core and the app share one [`LogWriter`], so one lock
//! orders every write and decides when the file rolls over to `arbor-rune.log.1`.
//!
//! The writer is the one place text is cleaned, so no caller can forget to: every API key
//! registered with [`LogWriter::register_secret`] and the user name and password of any URL
//! become `***`. If the file can't be opened, written or rolled, the writer says so once on
//! stderr and the app goes on without it. Saying so never fails the caller: a stderr that can't
//! be written is ignored, the report runs after the writer's lock is released, and the panic hook
//! writes the line to stderr itself instead of running the report.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use chrono::SecondsFormat;
use rune_core::dirs::AppDirs;

use crate::clock::Clock;
use crate::redact::redact;

pub const LOG_FILE: &str = "arbor-rune.log";
/// The size at which the file rolls over.
pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
/// How much of a failed tool's output is logged.
pub const TAIL_CHARS: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    /// The lowest level written for a value of `ARBOR_LOG`: `debug` writes debug lines, and
    /// anything else (or nothing) writes from info up. Warnings and errors are always written.
    pub fn from_setting(value: Option<&str>) -> Level {
        match value {
            Some("debug") => Level::Debug,
            _ => Level::Info,
        }
    }

    /// [`Level::from_setting`] of the `ARBOR_LOG` variable.
    pub fn from_environment() -> Level {
        Level::from_setting(std::env::var("ARBOR_LOG").ok().as_deref())
    }

    fn label(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }
}

/// Where finished lines go.
pub trait LogOutput: Send {
    fn write_line(&mut self, line: &str) -> io::Result<()>;
}

/// A log file that rolls over to `<name>.1` before a line would take it past `limit`.
pub struct RollingFile {
    path: PathBuf,
    limit: u64,
    file: File,
    size: u64,
}

impl RollingFile {
    /// Opens `path` for appending, making its folder if needed. The file is readable by its
    /// owner only.
    pub fn open(path: &Path, limit: u64) -> io::Result<RollingFile> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = open_private(path)?;
        let mut size = file.metadata()?.len();
        if size > 0 && !ends_a_line(path)? {
            // The last write was cut short; the next entry gets a line of its own.
            file.write_all(b"\n")?;
            size += 1;
        }
        Ok(RollingFile {
            path: path.to_path_buf(),
            limit,
            file,
            size,
        })
    }

    fn rolled_path(&self) -> PathBuf {
        let mut name = self.path.as_os_str().to_os_string();
        name.push(".1");
        PathBuf::from(name)
    }

    fn roll(&mut self) -> io::Result<()> {
        fs::rename(&self.path, self.rolled_path())?;
        self.file = open_private(&self.path)?;
        self.size = 0;
        Ok(())
    }
}

impl LogOutput for RollingFile {
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let bytes = line.len() as u64 + 1;
        if self.size > 0 && self.size + bytes > self.limit {
            self.roll()?;
        }
        self.file.write_all(format!("{line}\n").as_bytes())?;
        self.size += bytes;
        Ok(())
    }
}

fn ends_a_line(path: &Path) -> io::Result<bool> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last == *b"\n")
}

fn open_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        let file = options.open(path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(not(unix))]
    options.open(path)
}

/// Where a writer says, once, that it lost its file.
pub type Report = Box<dyn Fn(&str) + Send + Sync>;

pub struct LogWriter {
    min: Level,
    clock: Arc<dyn Clock>,
    keys: Mutex<Vec<String>>,
    /// `None` once the file is gone.
    output: Mutex<Option<Box<dyn LogOutput>>>,
    /// The thread inside `output`'s lock, so a panic on that thread can't wait on itself.
    holder: AtomicU64,
    what: String,
    report: Report,
}

impl LogWriter {
    /// The writer for `arbor-rune.log` in `dirs`' log folder. It always returns one: a file that
    /// can't be opened leaves a single line on stderr and a writer that drops what it is given.
    pub fn open(dirs: &AppDirs, min: Level, clock: Arc<dyn Clock>) -> Arc<LogWriter> {
        let path = dirs.logs().join(LOG_FILE);
        let output =
            RollingFile::open(&path, MAX_LOG_BYTES).map(|f| Box::new(f) as Box<dyn LogOutput>);
        let what = format!("the log file {}", path.display());
        Self::with_output(
            output,
            &what,
            min,
            clock,
            Box::new(|line| {
                // A stderr that can't be written (a closed pipe, a full disk) is not an error here.
                let _ = writeln!(io::stderr(), "{line}");
            }),
        )
    }

    /// A writer over any output. `what` names it in the one line `report` gets if it fails.
    pub fn with_output(
        output: io::Result<Box<dyn LogOutput>>,
        what: &str,
        min: Level,
        clock: Arc<dyn Clock>,
        report: Report,
    ) -> Arc<LogWriter> {
        let output = match output {
            Ok(output) => Some(output),
            Err(e) => {
                report(&unavailable(what, &e));
                None
            }
        };
        Arc::new(LogWriter {
            min,
            clock,
            keys: Mutex::new(Vec::new()),
            output: Mutex::new(output),
            holder: AtomicU64::new(0),
            what: what.to_string(),
            report,
        })
    }

    /// Hides `secret` from every line written from now on, whenever the text was built.
    pub fn register_secret(&self, secret: &str) {
        let secret = secret.trim();
        if secret.is_empty() {
            return;
        }
        // A key with a newline in it is also hidden as the line shows it, with the newline escaped.
        let escaped = escape_newlines(secret);
        let mut keys = lock(&self.keys);
        for key in [secret, escaped.as_str()] {
            if !keys.iter().any(|k| k == key) {
                keys.push(key.to_string());
            }
        }
    }

    pub fn log(&self, level: Level, module: &str, message: &str) {
        self.emit(level, module, message, true);
    }

    /// `report` is false for the panic hook, which must not run code that can panic.
    fn emit(&self, level: Level, module: &str, message: &str, report: bool) {
        if level < self.min {
            return;
        }
        let text = self.redact(&format!("{module} {message}"));
        let time = self
            .clock
            .now()
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let line = format!("{time} {} {}", level.label(), escape_newlines(&text));
        self.write(&line, report);
    }

    /// Logs the end of a failed tool's output (a provider's stderr, `uv sync`): cleaned first,
    /// then cut to its last [`TAIL_CHARS`] characters, so a key can't be cut in half and slip
    /// past. `label` comes first on the line.
    pub fn log_tail(&self, level: Level, module: &str, label: &str, output: &str) {
        let cleaned = self.redact(output);
        let cleaned = cleaned.trim_end();
        let skip = cleaned.chars().count().saturating_sub(TAIL_CHARS);
        let tail: String = cleaned.chars().skip(skip).collect();
        self.log(level, module, &format!("{label}{tail}"));
    }

    /// Runs the hook that was there, then logs the panic at error level, for every panic of the
    /// process. In that order, so a log write that waits can't hold back the message on stderr.
    pub fn install_panic_hook(self: &Arc<Self>) {
        let writer = Arc::clone(self);
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            previous(info);
            let payload = info.payload();
            let message = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "a panic with no message".to_string());
            let place = info
                .location()
                .map(|l| format!(" at {}:{}", l.file(), l.line()))
                .unwrap_or_default();
            let thread = std::thread::current();
            let thread = thread.name().unwrap_or("unnamed");
            writer.emit(
                Level::Error,
                "panic",
                &format!("thread '{thread}' panicked: {message}{place}"),
                false,
            );
        }));
    }

    /// `text` as the log would write it: every registered key and the user information of every
    /// URL replaced by `***`. For text that is shown to the user and must hide what the log hides
    /// (a panic's message).
    pub fn cleaned(&self, text: &str) -> String {
        self.redact(text)
    }

    fn redact(&self, text: &str) -> String {
        // The keys are copied so no lock is held while the text is searched.
        let keys = lock(&self.keys).clone();
        redact(text, &keys)
    }

    /// Logs a line if the writer is free at this moment, and drops it if another thread is inside
    /// the file. For a path that must return in bounded time whatever the log is waiting for
    /// (a quit at a logout). Returns whether the line was written.
    pub fn log_if_free(&self, level: Level, module: &str, message: &str) -> bool {
        if level < self.min {
            return false;
        }
        let text = self.redact(&format!("{module} {message}"));
        let time = self
            .clock
            .now()
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let line = format!("{time} {} {}", level.label(), escape_newlines(&text));
        let mut output = match self.output.try_lock() {
            Ok(output) => output,
            // A panic inside the output left it so; it is taken back, as `log` takes it.
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        let Some(sink) = output.as_mut() else {
            return false;
        };
        let me = thread_token();
        self.holder.store(me, Ordering::Release);
        let held = Holder(&self.holder);
        let result = sink.write_line(&line);
        drop(held);
        if result.is_err() {
            *output = None;
            return false;
        }
        true
    }

    fn write(&self, line: &str, report: bool) {
        let me = thread_token();
        if self.holder.load(Ordering::Acquire) == me {
            // This thread is already inside the output (a panic in a write): the lock would
            // never come free, so the line goes to the report instead. The panic hook has no
            // report to run (a panic inside a hook aborts the process), so it writes to stderr
            // itself and ignores a failure.
            if report {
                (self.report)(line);
            } else {
                let _ = writeln!(io::stderr(), "{line}");
            }
            return;
        }
        let lost = {
            let mut output = lock(&self.output);
            let Some(sink) = output.as_mut() else { return };
            self.holder.store(me, Ordering::Release);
            let held = Holder(&self.holder);
            let result = sink.write_line(line);
            drop(held);
            match result {
                Ok(()) => return,
                Err(e) => {
                    *output = None;
                    unavailable(&self.what, &e)
                }
            }
        };
        // The lock is free again: a report that panics can't leave the other loggers waiting.
        // The panic hook has no report to run, so it says the same on stderr itself.
        if report {
            (self.report)(&lost);
        } else {
            let _ = writeln!(io::stderr(), "{lost}");
        }
    }
}

/// Clears `holder` when the write ends, a panic included.
struct Holder<'a>(&'a AtomicU64);

impl Drop for Holder<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Release);
    }
}

fn escape_newlines(text: &str) -> String {
    text.replace('\n', "\\n").replace('\r', "\\r")
}

fn unavailable(what: &str, e: &io::Error) -> String {
    format!("arbor: can't use {what} ({e}); going on without a log file")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn thread_token() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static TOKEN: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    TOKEN.with(|t| *t)
}

/// Writes one line to the log at the given level, with the calling module's path.
#[macro_export]
macro_rules! log_at {
    ($writer:expr, $level:expr, $($arg:tt)*) => {
        $writer.log($level, module_path!(), &format!($($arg)*))
    };
}
