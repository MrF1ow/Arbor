//! Runs a started child to its end with `poll`, in the calling thread.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::ExitStatus;
use std::time::{Duration, Instant};

use super::{CancelToken, Group, SpawnError, Started, TICK};

/// How long a call keeps reading after the child itself has ended, when something it started
/// still holds a pipe open. After it the call returns what it has and closes its end. It starts
/// once the call has read what the pipes held when the child's end was seen (those bytes are the
/// child's own and are all read and passed, however slow the callback is, unless the call is
/// cancelled), and bounds only what comes after them.
pub const DRAIN_GRACE: Duration = Duration::from_secs(1);

/// How long a gentle stop gives the leader to end after the first signal, before the whole group
/// is killed.
pub const GENTLE_GRACE: Duration = Duration::from_millis(500);

/// What a pipe is taken to hold when the system can't say how much it does: a pipe holds a
/// bounded amount, and this is more than any holds (the default is 64 KiB).
const PIPE_WORTH: usize = 1024 * 1024;

/// How much of the child's standard error is kept: the last of it, since the end is what error
/// texts use.
pub const STDERR_KEEP: usize = 1024 * 1024;

const READ_CHUNK: usize = 64 * 1024;

/// How much standard output a call keeps, or how long one line without an end may grow, before
/// the child's group is killed and the call ends as [`End::OutputLimit`]. A call has a deadline
/// at most; a child that prints as fast as it can for that long would fill the memory.
pub const OUTPUT_LIMIT: usize = 64 * 1024 * 1024;

/// How a call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// The child ended by itself.
    Exited(ExitStatus),
    /// The deadline passed and the child's group was killed (or, for a call that asked for
    /// [`RunOptions::stop_gently`], asked to stop and then killed).
    Deadline,
    /// The cancel token was set. If the child was running its group was killed (or stopped
    /// gently, as for the deadline); if the token was set before the call began, nothing was
    /// started; if the child had ended, nothing is signalled and the call just ends.
    Cancelled,
    /// The child printed more than the output limit allows and its group was killed. What it had
    /// printed is not given: it is cut off, and must not be taken for the whole.
    OutputLimit,
}

/// What a child wrote. `stdout` is empty when the call was given an `on_line` callback, which
/// got every line instead. Its `Debug` gives the sizes of what was written, not the text.
pub struct Finished {
    /// The child's process id, or `None` when no child was started because a cancel token was
    /// already set. The child has been waited for, so the number is no longer its.
    pub pid: Option<u32>,
    pub end: End,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl std::fmt::Debug for Finished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Finished")
            .field("pid", &self.pid)
            .field("end", &self.end)
            .field("stdout_bytes", &self.stdout.len())
            .field("stderr_bytes", &self.stderr.len())
            .finish()
    }
}

/// What gets each line of a child's standard output.
pub type LineSink<'a> = &'a mut dyn FnMut(&[u8]);

/// Limits and hooks of one call.
#[derive(Default)]
pub struct RunOptions<'a> {
    deadline: Option<Duration>,
    drain_grace: Option<Duration>,
    cancel: Vec<&'a CancelToken>,
    on_line: Option<LineSink<'a>>,
    output_limit: Option<usize>,
    gentle: bool,
}

impl<'a> RunOptions<'a> {
    pub fn new() -> RunOptions<'a> {
        RunOptions::default()
    }

    /// Kills the child's group once this long has passed. Without one the call waits as long as
    /// the child runs.
    pub fn deadline(mut self, deadline: Duration) -> RunOptions<'a> {
        self.deadline = Some(deadline);
        self
    }

    /// How long to keep reading after the child has ended, instead of [`DRAIN_GRACE`].
    pub fn drain_grace(mut self, grace: Duration) -> RunOptions<'a> {
        self.drain_grace = Some(grace);
        self
    }

    /// Kills the child's group once `token` is cancelled. May be given more than once: any of
    /// the tokens stops the call. A token that is set before the call starts means no child is
    /// started at all.
    pub fn cancel(mut self, token: &'a CancelToken) -> RunOptions<'a> {
        self.cancel.push(token);
        self
    }

    /// Stops the child gently when a deadline, a cancel or the output limit ends the call: the
    /// group is asked to stop and given [`GENTLE_GRACE`] before it is killed (see
    /// [`Group::stop_gently`]). For `git`, which needs it to remove its lock files. Without this
    /// the group is killed at once.
    pub fn stop_gently(mut self) -> RunOptions<'a> {
        self.gentle = true;
        self
    }

    /// Whether any of the cancel tokens is set.
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel.iter().any(|token| token.is_cancelled())
    }

    /// Allows this much standard output (or, with [`RunOptions::on_line`], this long a line)
    /// instead of [`OUTPUT_LIMIT`].
    pub fn output_limit(mut self, bytes: usize) -> RunOptions<'a> {
        self.output_limit = Some(bytes);
        self
    }

    /// Calls `f` with each line the child writes to standard output, as it arrives, without the
    /// line end. A last line with no line end is passed too.
    pub fn on_line(mut self, f: LineSink<'a>) -> RunOptions<'a> {
        self.on_line = Some(f);
        self
    }
}

/// How feeding bytes to [`Lines`] ended.
#[derive(Debug, PartialEq, Eq)]
enum Fed {
    /// All the bytes were taken.
    Done,
    /// The callback said to stop; the rest of the bytes were dropped.
    Stopped,
    /// A line is longer than the limit.
    TooLong,
}

/// Splits bytes into lines, keeping only the line that has no end yet.
#[derive(Default)]
struct Lines {
    kept: Vec<u8>,
    /// How many bytes were searched for a line end, to show each is searched once.
    #[cfg(test)]
    searched: usize,
}

impl Lines {
    /// Looks for a line end in `bytes`, which are the new ones: what is kept was searched before.
    fn find_end(&mut self, bytes: &[u8]) -> Option<usize> {
        let found = bytes.iter().position(|b| *b == b'\n');
        #[cfg(test)]
        {
            self.searched += found.map_or(bytes.len(), |at| at + 1);
        }
        found
    }

    /// Gives `each` every line that ends in `bytes`, without its end, and keeps the rest. `each`
    /// answers whether to go on. A line, which is all that comes before its `\n`, may hold at
    /// most `limit` bytes.
    fn feed(&mut self, bytes: &[u8], limit: usize, mut each: impl FnMut(&[u8]) -> bool) -> Fed {
        let mut rest = bytes;
        while let Some(at) = self.find_end(rest) {
            let (head, tail) = (&rest[..at], &rest[at + 1..]);
            if self.kept.len() + head.len() > limit {
                return Fed::TooLong;
            }
            let go = if self.kept.is_empty() {
                each(head.strip_suffix(b"\r").unwrap_or(head))
            } else {
                self.kept.extend_from_slice(head);
                let line = std::mem::take(&mut self.kept);
                each(line.strip_suffix(b"\r").unwrap_or(&line))
            };
            if !go {
                return Fed::Stopped;
            }
            rest = tail;
        }
        if self.kept.len() + rest.len() > limit {
            return Fed::TooLong;
        }
        self.kept.extend_from_slice(rest);
        Fed::Done
    }

    fn finish(&mut self, mut each: impl FnMut(&[u8])) {
        if !self.kept.is_empty() {
            let line = std::mem::take(&mut self.kept);
            each(line.strip_suffix(b"\r").unwrap_or(&line));
        }
    }
}

/// The last `keep` bytes written.
struct Tail {
    bytes: Vec<u8>,
    keep: usize,
}

impl Tail {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > self.keep * 2 {
            let cut = self.bytes.len() - self.keep;
            self.bytes.drain(..cut);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bytes.len() > self.keep {
            let cut = self.bytes.len() - self.keep;
            self.bytes.drain(..cut);
        }
        self.bytes
    }
}

fn nonblocking(fd: OwnedFd) -> Result<OwnedFd, SpawnError> {
    let raw = fd.as_raw_fd();
    // SAFETY: `raw` is an open descriptor owned by `fd`; `fcntl` with these commands reads and
    // sets its flags and touches no memory.
    let result = unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFL);
        if flags == -1 {
            -1
        } else {
            libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK)
        }
    };
    if result == -1 {
        return Err(SpawnError::Io(io::Error::last_os_error()));
    }
    Ok(fd)
}

enum Read {
    Data(usize),
    Empty,
    Eof,
}

fn read_some(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<Read> {
    loop {
        // SAFETY: `buf` is a valid writable slice of the length given, and `fd` is open.
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            return Ok(Read::Data(n as usize));
        }
        if n == 0 {
            return Ok(Read::Eof);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(Read::Empty),
            _ => return Err(error),
        }
    }
}

enum Wrote {
    Some(usize),
    Full,
    Closed,
}

fn write_some(fd: &OwnedFd, bytes: &[u8]) -> Wrote {
    loop {
        // SAFETY: `bytes` is a valid readable slice of the length given, and `fd` is open.
        let n = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
        if n >= 0 {
            return Wrote::Some(n as usize);
        }
        match io::Error::last_os_error().kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Wrote::Full,
            // The child ended or closed its input without reading it all. That is its business:
            // what it printed about it is still read.
            _ => return Wrote::Closed,
        }
    }
}

/// How many bytes `fd` holds now, which is what a read of it gets before it would block.
fn pending(fd: &OwnedFd) -> usize {
    let mut count: libc::c_int = 0;
    // SAFETY: `FIONREAD` stores one `c_int` at the pointer given, which is valid for it, and
    // `fd` is open.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), libc::FIONREAD as _, &mut count) };
    if result == -1 || count < 0 {
        return PIPE_WORTH;
    }
    count as usize
}

fn poll(fds: &mut [libc::pollfd], timeout: Duration) -> io::Result<()> {
    let millis = timeout.as_millis().clamp(0, i32::MAX as u128) as libc::c_int;
    // A timeout of a fraction of a millisecond must not turn into a spin.
    let millis = if millis == 0 && !timeout.is_zero() {
        1
    } else {
        millis
    };
    // SAFETY: `fds` is a valid slice of `pollfd` of the length given.
    let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
    if n >= 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::Interrupted {
        return Ok(());
    }
    Err(error)
}

#[derive(Clone, Copy, PartialEq)]
enum Pipe {
    Out,
    Err,
    In,
}

/// Whether lines may still be passed, asked between one line and the next. Once it says no, no
/// line is passed again.
///
/// A cancel always says no, at every moment: while the child runs, between the lines it left, and
/// during the grace. The deadline is for a child that runs, and the grace for what is left behind.
struct Limits<'a, 'b> {
    cancel: &'a [&'b CancelToken],
    deadline_at: Option<Instant>,
    /// Set once the child has ended and what its pipes held has been read: then only the drain
    /// grace is left to run out, as the deadline no longer has a child to stop.
    drain_until: Option<Instant>,
    /// The child has ended and what is being read is what its pipes held then. Those lines are
    /// the child's own and are all passed, whatever the deadline says.
    owed: bool,
}

impl Limits<'_, '_> {
    fn reached(&self) -> bool {
        if self.cancel.iter().any(|c| c.is_cancelled()) {
            return true;
        }
        if self.owed {
            return false;
        }
        match self.drain_until {
            Some(at) => Instant::now() >= at,
            None => self.deadline_at.is_some_and(|at| Instant::now() >= at),
        }
    }
}

/// Ends the child's group: killed at once, or, for a call that asked for it, asked to stop first.
/// Does nothing but wait for a leader that was waited for already.
fn stop(group: &mut Group, gentle: bool) -> Result<(), SpawnError> {
    if gentle {
        group.stop_gently(GENTLE_GRACE)
    } else {
        group.kill_and_wait()
    }
    .map(|_| ())
    .map_err(SpawnError::Io)
}

/// Runs the child to its end. Each time round the loop, the pipes that have something are read
/// once, a chunk each, and then the cancel token, the child, the deadline and the drain grace are
/// looked at, so a child that never stops printing, or something it left behind that never
/// stops, holds the call no longer than its limits. When the child's end is seen, the bytes each
/// pipe holds then are the child's own: they are read and their lines passed whatever the
/// callback takes (the deadline does not cut them), and only after them does the drain grace run,
/// for what a process the child left behind goes on printing. A cancel is honoured at every
/// moment, the child's end, the lines it left and the grace included: the call then ends as
/// cancelled at once, and sends no signal once the leader was waited for. The lines of one chunk
/// can be many, and a slow `on_line` makes them long, so the limits are looked at between the
/// lines too, and no line is passed once one is reached. What stays unbounded is one `on_line`
/// call: a callback that does not return is the caller's own.
pub(super) fn drive(started: Started, options: RunOptions<'_>) -> Result<Finished, SpawnError> {
    let Started {
        mut group,
        stdin,
        stdout,
        stderr,
        input,
    } = started;
    let RunOptions {
        deadline,
        drain_grace,
        cancel,
        mut on_line,
        output_limit,
        gentle,
    } = options;
    let limit = output_limit.unwrap_or(OUTPUT_LIMIT);
    let pid = group.pid();
    // A failure below drops `group`, which kills the child and waits for it.
    let mut out = Some(nonblocking(OwnedFd::from(stdout))?);
    let mut err = Some(nonblocking(OwnedFd::from(stderr))?);
    let mut inp = match stdin {
        Some(stdin) if !input.is_empty() => Some(nonblocking(OwnedFd::from(stdin))?),
        // Nothing to write: closing it is the end of file the child waits for.
        _ => None,
    };
    let mut written = 0usize;

    let start = Instant::now();
    let deadline_at = deadline.map(|d| start + d);
    let mut lines = Lines::default();
    let mut stdout_bytes: Vec<u8> = Vec::new();
    let mut stderr_tail = Tail {
        bytes: Vec::new(),
        keep: STDERR_KEEP,
    };
    let mut buf = vec![0u8; READ_CHUNK];
    let mut ended: Option<End> = None;
    let mut drain_until: Option<Instant> = None;
    // What each pipe (standard output, standard error) held when the child's end was seen and has
    // not been read yet. Nothing is owed while the child runs, or once the grace has started.
    let mut owed = [0usize; 2];

    loop {
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(3);
        let mut roles: Vec<Pipe> = Vec::with_capacity(3);
        for (fd, role, events) in [
            (out.as_ref(), Pipe::Out, libc::POLLIN),
            (err.as_ref(), Pipe::Err, libc::POLLIN),
            (inp.as_ref(), Pipe::In, libc::POLLOUT),
        ] {
            if let Some(fd) = fd {
                fds.push(libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events,
                    revents: 0,
                });
                roles.push(role);
            }
        }
        let now = Instant::now();
        let mut wait = TICK;
        // The deadline is for a child that runs: one that passed before the child ended must not
        // turn the wait for what it left behind into a spin.
        let deadline_ahead = deadline_at.filter(|_| ended.is_none());
        for limit in [deadline_ahead, drain_until].into_iter().flatten() {
            wait = wait.min(limit.saturating_duration_since(now));
        }
        poll(&mut fds, wait).map_err(SpawnError::Io)?;

        // How this round's reading came to cut the call short, if it did.
        let mut over_limit = false;
        let mut lines_cut = false;
        for (pfd, role) in fds.iter().zip(&roles) {
            let which = usize::from(*role == Pipe::Err);
            if pfd.revents == 0 {
                // Nothing to read now, so nothing of what was owed is left (the count may have
                // been a guess).
                if *role != Pipe::In {
                    owed[which] = 0;
                }
                continue;
            }
            match role {
                Pipe::Out | Pipe::Err => {
                    let slot = if *role == Pipe::Out {
                        &mut out
                    } else {
                        &mut err
                    };
                    let Some(fd) = slot.as_ref() else { continue };
                    // After the child's end, what a pipe holds beyond what it held then is read
                    // under the grace, so the read of what it held takes no more than that.
                    let owing = ended.is_some() && drain_until.is_none();
                    if owing && owed[which] == 0 {
                        continue;
                    }
                    let take = if owing {
                        owed[which].min(READ_CHUNK)
                    } else {
                        READ_CHUNK
                    };
                    match read_some(fd, &mut buf[..take]) {
                        Ok(Read::Data(n)) => {
                            if owing {
                                owed[which] = owed[which].saturating_sub(n);
                            }
                            if *role == Pipe::Err {
                                stderr_tail.push(&buf[..n]);
                            } else if let Some(on_line) = on_line.as_mut() {
                                let limits = Limits {
                                    cancel: &cancel[..],
                                    deadline_at,
                                    drain_until,
                                    owed: owing,
                                };
                                let fed = lines.feed(&buf[..n], limit, |line| {
                                    if limits.reached() {
                                        return false;
                                    }
                                    on_line(line);
                                    true
                                });
                                over_limit |= fed == Fed::TooLong;
                                lines_cut |= fed == Fed::Stopped;
                            } else if stdout_bytes.len() + n > limit {
                                over_limit = true;
                            } else {
                                stdout_bytes.extend_from_slice(&buf[..n]);
                            }
                        }
                        Ok(Read::Empty) => owed[which] = 0,
                        Ok(Read::Eof) | Err(_) => {
                            *slot = None;
                            owed[which] = 0;
                        }
                    }
                }
                Pipe::In => {
                    if let Some(fd) = inp.as_ref() {
                        loop {
                            match write_some(fd, &input[written..]) {
                                Wrote::Some(n) => {
                                    written += n;
                                    if written >= input.len() {
                                        inp = None;
                                        break;
                                    }
                                }
                                Wrote::Full => break,
                                Wrote::Closed => {
                                    inp = None;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        if cancel.iter().any(|c| c.is_cancelled()) {
            // While the child runs its group is killed. Once it has ended it was waited for, its
            // number is no longer ours, and `kill` sends nothing: the call just ends.
            stop(&mut group, gentle)?;
            ended = Some(End::Cancelled);
            break;
        }
        if over_limit {
            // What was kept is cut off wherever the limit fell. The group is killed while its
            // leader has not been waited for, which is every time the limit is reached before the
            // child's end is seen; once it has been, the group's number is no longer ours to
            // signal (see [`Group::kill`]) and what the child left behind is not stopped here:
            // closing our end of the pipes is what ends it (it fails its next write).
            stop(&mut group, gentle)?;
            ended = Some(End::OutputLimit);
            break;
        }
        if ended.is_none() {
            if lines_cut {
                // Lines were held back because the deadline passed; a cancel was seen above.
                stop(&mut group, gentle)?;
                ended = Some(End::Deadline);
                break;
            }
            if let Some(status) = group.try_wait().map_err(SpawnError::Io)? {
                ended = Some(End::Exited(status));
                owed = [
                    out.as_ref().map_or(0, pending),
                    err.as_ref().map_or(0, pending),
                ];
            } else if deadline_at.is_some_and(|at| Instant::now() >= at) {
                stop(&mut group, gentle)?;
                ended = Some(End::Deadline);
                break;
            }
        }
        if ended.is_some() && drain_until.is_none() && owed == [0, 0] {
            // What the child itself left in the pipes has been read; the grace is for the rest.
            drain_until = Some(Instant::now() + drain_grace.unwrap_or(DRAIN_GRACE));
        }
        if ended.is_some() {
            let both_closed = out.is_none() && err.is_none();
            if both_closed || lines_cut || drain_until.is_some_and(|at| Instant::now() >= at) {
                break;
            }
        }
    }

    if matches!(ended, Some(End::Exited(_))) {
        // A feed that was stopped dropped the rest of its chunk, partial last line included, and
        // left nothing kept, so this passes only a last line that had no end.
        if let Some(on_line) = on_line.as_mut() {
            lines.finish(|line| on_line(line));
        }
    }
    let end = ended.expect("the loop only ends once the child's end is known");
    if end == End::OutputLimit {
        stdout_bytes = Vec::new();
    }
    Ok(Finished {
        pid: Some(pid),
        end,
        stdout: stdout_bytes,
        stderr: stderr_tail.finish(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything `lines` gives for `chunks`, then what `finish` gives, and how each feed ended.
    fn split(chunks: &[&[u8]], limit: usize) -> (Vec<Vec<u8>>, Vec<Fed>, Lines) {
        let mut lines = Lines::default();
        let mut got = Vec::new();
        let mut fed = Vec::new();
        for chunk in chunks {
            fed.push(lines.feed(chunk, limit, |line| {
                got.push(line.to_vec());
                true
            }));
        }
        lines.finish(|line| got.push(line.to_vec()));
        (got, fed, lines)
    }

    const TEXT: &[u8] = b"one\r\ntwo\n\nthree\xff\xfe\r\n\nlast";

    fn expected() -> Vec<Vec<u8>> {
        vec![
            b"one".to_vec(),
            b"two".to_vec(),
            b"".to_vec(),
            b"three\xff\xfe".to_vec(),
            b"".to_vec(),
            b"last".to_vec(),
        ]
    }

    #[test]
    fn the_same_lines_come_out_however_the_bytes_are_cut_into_chunks() {
        for size in 1..=TEXT.len() {
            let chunks: Vec<&[u8]> = TEXT.chunks(size).collect();
            let (got, fed, _) = split(&chunks, usize::MAX);
            assert_eq!(got, expected(), "chunks of {size}");
            assert!(fed.iter().all(|f| *f == Fed::Done));
        }
        // The line end and its carriage return in different chunks.
        let (got, _, _) = split(&[b"ab\r", b"\ncd"], usize::MAX);
        assert_eq!(got, [b"ab".to_vec(), b"cd".to_vec()]);
    }

    /// A line that has no end yet is not searched again when more of it comes.
    #[test]
    fn each_byte_is_searched_for_a_line_end_once() {
        let mut lines = Lines::default();
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..1000 {
            assert_eq!(lines.feed(&chunk, usize::MAX, |_| true), Fed::Done);
        }
        assert_eq!(lines.searched, 1000 * chunk.len());
        assert_eq!(lines.feed(b"\n", usize::MAX, |_| true), Fed::Done);
        assert_eq!(lines.searched, 1000 * chunk.len() + 1);
        for size in 1..=TEXT.len() {
            let chunks: Vec<&[u8]> = TEXT.chunks(size).collect();
            let (_, _, lines) = split(&chunks, usize::MAX);
            assert_eq!(lines.searched, TEXT.len(), "chunks of {size}");
        }
    }

    #[test]
    fn a_line_may_hold_the_limit_and_no_more_whatever_the_chunks() {
        // (line length, chunk size, whether it is too long)
        let table = [
            (10, 1, false),
            (10, 3, false),
            (10, 11, false),
            (10, 64, false),
            (11, 1, true),
            (11, 3, true),
            (11, 12, true),
            (11, 64, true),
            (0, 1, false),
        ];
        for (length, size, too_long) in table {
            for end in [&b"\n"[..], &b""[..]] {
                let mut text = vec![b'x'; length];
                text.extend_from_slice(end);
                let chunks: Vec<&[u8]> = text.chunks(size).collect();
                let (got, fed, _) = split(&chunks, 10);
                assert_eq!(
                    fed.contains(&Fed::TooLong),
                    too_long,
                    "{length} bytes in chunks of {size}, ended by {end:?}"
                );
                if !too_long && length > 0 {
                    assert_eq!(got, [vec![b'x'; length]]);
                }
            }
        }
    }

    #[test]
    fn a_callback_that_says_stop_ends_the_feed_and_the_rest_is_dropped() {
        let mut lines = Lines::default();
        let mut got = Vec::new();
        let fed = lines.feed(b"a\nb\nc\nd", usize::MAX, |line| {
            got.push(line.to_vec());
            got.len() < 2
        });
        assert_eq!(fed, Fed::Stopped);
        assert_eq!(got, [b"a".to_vec(), b"b".to_vec()]);
    }
}
