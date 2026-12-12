"""Per-source flags kept on this machine, outside the course manifest (RFC I1, Q57).

File: `<root>/.arbor/users/<user>/local/source-flags.json`, where `<user>` is
`git_user_dirname(root)`. The directory is git-ignored, so the flags never sync.
Plain JSON, keyed by the source path relative to the LIBRARY root (for example
`Biology/week3/notes.pdf`), the same string the manifest's `sources` map uses::

    { "Biology/week3/notes.pdf": { "auto_name": true, "rebuild": false, "replace_pending": false } }

- `auto_name`: rename this source after its lecture's title once the library is idle.
- `rebuild`: digest the whole file again into the lecture's existing digest file.
- `replace_pending`: the user confirmed Replace; the file was copied but the lecture
  is not reset yet.

A missing entry or a missing key reads as false. An entry with every flag false is
removed. The pipeline saves its in-memory manifest at the end of a job, which is why
these flags are not in the manifest.

Writers (this module and Rust's `import_sources` / `keep_progress`) follow one protocol:

1. Open `source-flags.lock` next to the file (`O_CREAT|O_RDWR`; never delete it) and take
   an exclusive advisory lock on it without blocking: `flock(fd, LOCK_EX | LOCK_NB)` in
   Python, `File::try_lock` in Rust (flock on Unix). Retry every ~20 ms for up to 5
   seconds; on timeout fail with "Couldn't update the library's flags. Try again." and
   change nothing. The lock belongs to the open file, so closing it, or the holder dying
   (a cancelled or killed worker), frees it; a stale lock file is never left behind to
   clean up. A lock that is held is never broken.
2. Re-read `source-flags.json` under the lock. A file that is missing reads as `{}`; one
   that is not a JSON object is refused (error naming the file, nothing written), because
   writing only our key would delete every other entry.
3. Change the keys, write a temp file in the same directory, rename it over the file.
4. Close the lock file.

Readers take no lock: the rename keeps the file whole. A reader treats an unparsable
file as empty.

A move in flight is journaled beside the flags (`source-moves.json`, same folder, same lock; RFC
D19, Q68). A flow that moves a source (Rename lecture, New lecture, the auto-name) is several steps
on several files: the file, the manifest, the title, the flags, the commit. It writes one record
before its first step (`begin_move`), marks it `applied` once every step is done
(`set_move_phase`), and removes it once the commit has landed (`end_move`). A worker killed
anywhere in between leaves the record, so whatever runs next finishes the move from the record
instead of guessing from the disk what a half-done move was; `lecture_rename.recover_moves` does it.
The record also keeps both flags entries as the move found them (`flags_before`), for an undo, and
the revision git was at when the move was applied (`applied_head`): a path of the move that a later
commit has taken is no longer owed by it (`landed`), so a change the user makes there afterwards is
theirs even if no reader has yet found the record's commit and ended it. That only holds while the
revision is still behind HEAD: after a rebase or an amend rewrote it, nothing counts as landed. What
a move still owes is `still_owed`.
"""

from __future__ import annotations

import fcntl
import json
import os
import subprocess
import time
import uuid
from collections.abc import Callable, Iterable, Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from arbor_worker.course_manifest import CourseManifest
from arbor_worker.errors import ArborError
from arbor_worker.gitstate import git_command, git_user_dirname
from arbor_worker.hashing import hash_file
from arbor_worker.sync import ensure_local_state_excluded

FLAGS_FILENAME = "source-flags.json"
MOVES_FILENAME = "source-moves.json"
LOCK_FILENAME = "source-flags.lock"
LOCK_TIMEOUT_SECONDS = 5.0
LOCK_POLL_SECONDS = 0.02
LOCK_FAILED_MESSAGE = "Couldn't update the library's flags. Try again."
FLAG_NAMES = ("auto_name", "rebuild", "replace_pending")


class FlagsLockError(ArborError):
    code = "FLAGS_LOCKED"

    def __init__(self) -> None:
        super().__init__(LOCK_FAILED_MESSAGE)


class FlagsFileError(ArborError):
    code = "FLAGS_UNREADABLE"

    def __init__(self, path: Path) -> None:
        super().__init__(
            f"The library's flags file {path} is damaged, so Arbor won't change it. "
            "Fix or delete it, then try again."
        )


class MovesFileError(ArborError):
    code = "MOVES_UNREADABLE"

    def __init__(self, path: Path) -> None:
        super().__init__(
            f"The library's file of moves in flight {path} is damaged, so Arbor won't change it. "
            "Fix or delete it, then try again."
        )


@dataclass(frozen=True)
class SourceFlags:
    auto_name: bool = False
    rebuild: bool = False
    replace_pending: bool = False


def flags_path(root: Path) -> Path:
    return Path(root) / ".arbor" / "users" / git_user_dirname(Path(root)) / "local" / FLAGS_FILENAME


def read_all(root: Path) -> dict[str, SourceFlags]:
    """Every source with at least one flag set. An unparsable file reads as empty."""
    out: dict[str, SourceFlags] = {}
    for path, entry in _read_raw(flags_path(root)).items():
        flags = _to_flags(entry)
        if flags != SourceFlags():
            out[path] = flags
    return out


def read_flags(root: Path, source_path: str) -> SourceFlags:
    return _to_flags(_read_raw(flags_path(root)).get(source_path))


def update_flags(
    root: Path,
    source_path: str,
    *,
    set: Iterable[str] = (),
    clear: Iterable[str] = (),
    lock_timeout: float = LOCK_TIMEOUT_SECONDS,
) -> None:
    """Set and clear flags on one entry in one locked write, so a swap (for example
    `replace_pending` for `rebuild`) is never seen, or left by a crash, half done.

    A name in both `set` and `clear` is a ValueError, as is an unknown name; nothing is
    written then. An entry left with every flag false is removed.
    """
    to_set, to_clear = tuple(set), tuple(clear)
    for name in (*to_set, *to_clear):
        _check_name(name)
    if overlap := [n for n in to_set if n in to_clear]:
        raise ValueError(f"source flag(s) {overlap} are both set and cleared")

    def change(data: dict) -> bool:
        before = data.get(source_path)
        entry = _entry(before)
        entry.update({name: True for name in to_set})
        entry.update({name: False for name in to_clear})
        _store(data, source_path, entry)
        return data.get(source_path) != before

    _update(root, change, lock_timeout)


def set_flag(
    root: Path, source_path: str, name: str, *, lock_timeout: float = LOCK_TIMEOUT_SECONDS
) -> None:
    update_flags(root, source_path, set=[name], lock_timeout=lock_timeout)


def clear_flag(
    root: Path, source_path: str, name: str, *, lock_timeout: float = LOCK_TIMEOUT_SECONDS
) -> None:
    update_flags(root, source_path, clear=[name], lock_timeout=lock_timeout)


def move_entry(
    root: Path,
    old_path: str,
    new_path: str,
    *,
    set: Iterable[str] = (),
    clear: Iterable[str] = (),
    lock_timeout: float = LOCK_TIMEOUT_SECONDS,
) -> None:
    """A step that moves a source moves its flags with it, in one locked write.

    The entry at `old_path`, if any, moves onto `new_path`. An entry already at `new_path` is
    merged, not replaced: a flag set on either side is set after the move, so a pending
    `replace_pending` and a `rebuild` never cancel each other out (P1 C1). Then `set` and `clear`
    change flags on the entry now at `new_path`, whether or not there was one to move (the
    auto-name step moves a source and clears `auto_name`; New lecture moves it and sets it). An
    entry left with every flag false is removed. No entry, nothing to set: no change.

    An entry a past file left at a free `new_path` would be merged onto the file that takes the
    name. A flow that picks the free name drops it first, when it journals the move
    (`begin_move`), and puts it back if the move is undone.
    """
    to_set, to_clear = tuple(set), tuple(clear)
    for name in (*to_set, *to_clear):
        _check_name(name)
    if overlap := [n for n in to_set if n in to_clear]:
        raise ValueError(f"source flag(s) {overlap} are both set and cleared")

    def change(data: dict) -> bool:
        before = json.dumps(data, sort_keys=True)
        moved = _entry(None) if old_path == new_path else _entry(data.pop(old_path, None))
        there = _entry(data.get(new_path))
        merged = {name: moved[name] or there[name] for name in FLAG_NAMES}
        merged.update({name: True for name in to_set})
        merged.update({name: False for name in to_clear})
        _store(data, new_path, merged)
        return json.dumps(data, sort_keys=True) != before

    _update(root, change, lock_timeout)


def moves_path(root: Path) -> Path:
    return flags_path(root).with_name(MOVES_FILENAME)


def pending_moves(root: Path, course: str | None = None) -> list[dict]:
    """The moves a flow began and did not finish, oldest first; those of one class when `course`
    is given. Each is the record `begin_move` returned (`phase` is `planned` or `applied`). An
    unparsable journal reads as empty, as the flags file does."""
    if not any(Path(root).glob(f".arbor/users/*/local/{MOVES_FILENAME}")):
        return []  # no worker left a record here: no need to ask git who the user is
    return [
        move
        for move in _read_moves(moves_path(Path(root)), strict=False)
        if course is None or move.get("course") == course
    ]


def begin_move(
    root: Path, move: dict, *, lock_timeout: float = LOCK_TIMEOUT_SECONDS
) -> dict:
    """Journal `move` before its first step, in the same locked section that reads the flags.

    `move` is the flow's own description of the move (it must carry `kind`, `course` and the
    source paths `old` and `new`, either of which is None for a move with no source file); it is
    stored as given, and the stored record is returned: `move` plus an `id`, the `phase`
    `planned`, and `flags_before`, the entries at `old` and `new` as they are now (None for none).

    An entry already at `new` is dropped, unless something holds that path: the caller picked a
    free name, so what is there is left over from some other file and must not land on the file
    that takes the name (it is in `flags_before`, so an undo puts it back, and `flags_dropped` says
    it was dropped). The journal is written first, so a kill between the two writes leaves the
    record and the flags as they were.
    """
    root = Path(root)
    old, new = move.get("old"), move.get("new")
    record = {**move, "id": uuid.uuid4().hex, "phase": "planned"}

    def change(data: dict, moves: list[dict]) -> tuple[bool, bool]:
        record["flags_before"] = {
            path: _copy(data.get(path)) for path in (old, new) if isinstance(path, str)
        }
        leftover = (
            isinstance(new, str)
            and new != old
            and new in data
            and not _file_or_source_exists(root, new)
        )
        if leftover:
            del data[new]
        record["flags_dropped"] = leftover
        moves.append(record)
        return leftover, True

    _update_moves(root, change, lock_timeout, journal_first=True)
    return record


_UNSET: Any = object()  # "not given", for an argument whose value None means something


def set_move_phase(
    root: Path,
    move_id: str,
    phase: str,
    *,
    applied_head: str | None = _UNSET,
    lock_timeout: float = LOCK_TIMEOUT_SECONDS,
) -> None:
    """Mark a journaled move `planned` (steps may be part done), `moved` (its source file has moved,
    the steps after it may be part done) or `applied` (every step is done
    and only its commit is owed).

    `applied_head` is the revision git is at as the move is applied (None for a repository with no
    commit yet); a move marked without it, or with git unable to say, never reads as landed."""

    def change(data: dict, moves: list[dict]) -> tuple[bool, bool]:
        record = next((m for m in moves if m.get("id") == move_id), None)
        if record is None or record.get("phase") == phase:
            return False, False
        record["phase"] = phase
        if applied_head is not _UNSET:
            record["applied_head"] = applied_head
        return False, True

    _update_moves(Path(root), change, lock_timeout, journal_first=True)


def end_move(
    root: Path,
    move_id: str,
    *,
    restore_flags: bool = False,
    lock_timeout: float = LOCK_TIMEOUT_SECONDS,
) -> None:
    """Take a move out of the journal: its commit landed, or it was undone.

    `restore_flags` puts the two entries it found back first (in the same locked section): a move
    undone by the worker that made it, which holds the repo lock, leaves the flags exactly as they
    were. A move that never started and is dropped later is `drop_move`'s, which puts back only
    what `begin_move` changed. A move that is not in the journal changes nothing. The journal file
    goes when its last move does.
    """

    def change(data: dict, moves: list[dict]) -> tuple[bool, bool]:
        record = next((m for m in moves if m.get("id") == move_id), None)
        if record is None:
            return False, False
        flags_changed = False
        if restore_flags:
            before = json.dumps(data, sort_keys=True)
            for path, entry in (record.get("flags_before") or {}).items():
                if entry is None:
                    data.pop(path, None)
                else:
                    data[path] = _copy(entry)
            flags_changed = json.dumps(data, sort_keys=True) != before
        moves.remove(record)
        return flags_changed, True

    # Flags first when they are put back: a kill between the two writes then leaves a move that is
    # finished from its record, not one whose flags are lost.
    _update_moves(Path(root), change, lock_timeout, journal_first=not restore_flags)


def drop_move(root: Path, move_id: str, *, lock_timeout: float = LOCK_TIMEOUT_SECONDS) -> None:
    """Take out of the journal a move that never did anything: its new name was taken before its
    file moved, or its class is gone.

    Such a move changed one thing in the flags: `begin_move` dropped a leftover entry at the new
    path. That goes back, and only where nothing holds the path now: no entry written since (a
    keep-both import flags the name a killed New lecture had picked) and no file or source at the
    name (another file that took it must not inherit what a past file left, an `auto_name` in it
    would rename the user's upload). The old path's flags were never touched, so what the user
    set there since the kill stays. Flags first, so a kill between the two writes leaves a move
    that is dropped again, not one whose flags are lost."""
    root = Path(root)

    def change(data: dict, moves: list[dict]) -> tuple[bool, bool]:
        record = next((m for m in moves if m.get("id") == move_id), None)
        if record is None:
            return False, False
        new = record.get("new")
        entry = (record.get("flags_before") or {}).get(new) if record.get("flags_dropped") else None
        flags_changed = (
            isinstance(new, str)
            and isinstance(entry, dict)
            and new not in data
            and not _file_or_source_exists(root, new)
        )
        if flags_changed:
            data[new] = _copy(entry)
        moves.remove(record)
        return flags_changed, True

    _update_moves(Path(root), change, lock_timeout, journal_first=False)


def landed(root: Path, record: dict, rel: str, runner=subprocess.run) -> bool:
    """True when a commit made since `record` was applied has taken the path `rel`.

    A move's paths are owed while its change in them is uncommitted. Once a commit has taken a
    path (a job's commit takes the paths a recovered move owes, and nothing ends the record then),
    what git shows changed there is somebody's later change, and the user's own.

    "Since" is only meaningful while the revision the move was applied at is still behind HEAD.
    A `git pull --rebase` (with `rebase.autoStash`, or Arbor's own sync of an unpushed commit) or
    an amend rewrites that revision, and the rewritten commits are not a commit made since: they
    hold the old file the move owes the deletion of. Such a record reads as not landed.

    Unknown reads as not landed too, so the path stays owed: a record without `applied_head`, a
    revision git does not know, or git unable to answer."""
    if "applied_head" not in record:
        return False
    head = record["applied_head"]
    has_head = isinstance(head, str) and bool(head)
    span = f"{head}..HEAD" if has_head else "HEAD"
    try:
        proc = runner(
            git_command(Path(root), ["log", "-1", "--format=%H", span, "--", f":(literal){rel}"]),
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0 or not (proc.stdout or "").strip():
            return False
        if not has_head:
            return True  # the repository had no commit when the move was applied: every commit is since
        behind_head = runner(
            git_command(Path(root), ["merge-base", "--is-ancestor", head, "HEAD"]),
            capture_output=True,
            text=True,
        )
    except OSError:
        return False
    return behind_head.returncode == 0


def still_owed(root: Path, record: dict, rel: str, runner=subprocess.run) -> bool:
    """True when the change git shows at `rel`, a path of `record`'s move, is still the move's to
    commit: no commit has taken the path since the move was applied (`landed`), and, for the
    digest Rename lecture rewrites, the file is still what the move made it.

    The digest is Arbor's while its hash is the one the manifest holds for the lecture, as
    `planning.owed_paths` decides for any digest: the move writes the title and then the hash. A
    digest the user edited by hand after the move holds another hash, so it is left their own
    uncommitted change (and the next job reads it once, as it reads any hand edit). A manifest or a
    digest git cannot read here leaves the path owed, as before."""
    if landed(root, record, rel, runner):
        return False
    course, digest = record.get("course"), record.get("digest")
    if not (isinstance(course, str) and isinstance(digest, str) and rel == f"{course}/{digest}"):
        return True
    try:
        lecture = CourseManifest.load(Path(root) / course).get_lecture(digest)
        recorded = lecture.get("digest_sha") if isinstance(lecture, dict) else None
        return not isinstance(recorded, str) or hash_file(Path(root) / rel) == recorded
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        return True


def drop_stale(root: Path, *, lock_timeout: float = LOCK_TIMEOUT_SECONDS) -> list[str]:
    """Drop entries whose file and source are both gone; returns the dropped paths.

    A source is "gone" when the file is not on disk and no manifest in a folder above it
    lists it, as a `sources` key or a digest record's `source_path`. A manifest that
    cannot be read counts as "might list it": the entry stays. So do both paths of a move in
    flight: a worker killed between the file move and the flags move leaves the entry at a path
    no file has, and the move's recovery finishes it.
    """
    root = Path(root)
    if not flags_path(root).is_file():
        return []
    dropped: list[str] = []
    in_flight = {
        path
        for move in _read_moves(moves_path(root), strict=False)
        for path in (move.get("old"), move.get("new"))
        if isinstance(path, str)
    }

    def change(data: dict) -> bool:
        for path in [p for p in data if p not in in_flight and not _file_or_source_exists(root, p)]:
            del data[path]
            dropped.append(path)
        return bool(dropped)

    _update(root, change, lock_timeout)
    return dropped


# --- internals -------------------------------------------------------------


def _copy(entry: object) -> dict | None:
    """A detached copy of a raw entry, so a later write cannot change what was remembered."""
    return json.loads(json.dumps(entry)) if isinstance(entry, dict) else None


def _check_name(name: str) -> None:
    if name not in FLAG_NAMES:
        raise ValueError(f"unknown source flag {name!r}; expected one of {FLAG_NAMES}")


def _entry(raw: object) -> dict[str, bool]:
    raw = raw if isinstance(raw, dict) else {}
    return {name: bool(raw.get(name, False)) for name in FLAG_NAMES}


def _to_flags(raw: object) -> SourceFlags:
    return SourceFlags(**_entry(raw))


def _store(data: dict, source_path: str, entry: dict[str, bool]) -> None:
    if any(entry.values()):
        data[source_path] = entry
    else:
        data.pop(source_path, None)


def _read_raw(path: Path, *, strict: bool = False) -> dict:
    """The file's JSON object. Missing reads as {}; unparsable reads as {} unless `strict`,
    which refuses so a writer never rewrites the file from nothing."""
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {}
    except ValueError:
        if strict:
            raise FlagsFileError(path) from None
        return {}
    if isinstance(data, dict):
        return data
    if strict:
        raise FlagsFileError(path)
    return {}


def _read_moves(path: Path, *, strict: bool = False) -> list[dict]:
    """The journal's records. Missing reads as none; one that is not `{"moves": [...]}` reads as
    none unless `strict`, which refuses so a writer never rewrites the file from nothing."""
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return []
    except ValueError:
        if strict:
            raise MovesFileError(path) from None
        return []
    moves = data.get("moves") if isinstance(data, dict) else None
    if not isinstance(moves, list):
        if strict:
            raise MovesFileError(path)
        return []
    return [move for move in moves if isinstance(move, dict)]


def _write_moves(path: Path, moves: list[dict]) -> None:
    if moves:
        _write_atomic(path, json.dumps({"moves": moves}, indent=2, sort_keys=True) + "\n")
    else:
        path.unlink(missing_ok=True)


def _write_atomic(path: Path, content: str) -> None:
    tmp = path.with_name(f".{path.name}.tmp-{os.getpid()}-{uuid.uuid4().hex[:8]}")
    try:
        tmp.write_text(content, encoding="utf-8")
        os.replace(tmp, path)
    finally:
        tmp.unlink(missing_ok=True)


@contextmanager
def _flags_lock(lock_path: Path, timeout: float) -> Iterator[None]:
    """An advisory flock on the lock file, retried until `timeout`, then FlagsLockError.

    The kernel drops the lock when the descriptor closes or the process dies, so a worker
    killed mid-write cannot leave it held. The file stays on disk, as `repo_lock` does.
    """
    fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o644)
    try:
        deadline = time.monotonic() + timeout
        while True:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.monotonic() >= deadline:
                    raise FlagsLockError() from None
                time.sleep(LOCK_POLL_SECONDS)
        yield
    finally:
        os.close(fd)


def _update(root: Path, change: Callable[[dict], bool], lock_timeout: float) -> None:
    """Lock, re-read, apply `change(data) -> changed?`, write atomically, unlock."""
    path = flags_path(root)
    if not path.parent.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        ensure_local_state_excluded(Path(root))
    with _flags_lock(path.with_name(LOCK_FILENAME), lock_timeout):
        data = _read_raw(path, strict=True)
        if change(data):
            _write_atomic(path, json.dumps(data, indent=2, sort_keys=True) + "\n")


def _update_moves(
    root: Path,
    change: Callable[[dict, list[dict]], tuple[bool, bool]],
    lock_timeout: float,
    *,
    journal_first: bool,
) -> None:
    """`_update` for the flags and the journal together: lock, re-read both, apply
    `change(flags, moves) -> (flags changed?, moves changed?)`, write what changed (the journal
    first or the flags first, as the caller says), unlock."""
    path = flags_path(root)
    if not path.parent.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        ensure_local_state_excluded(Path(root))
    journal = moves_path(root)
    with _flags_lock(path.with_name(LOCK_FILENAME), lock_timeout):
        data = _read_raw(path, strict=True)
        moves = _read_moves(journal, strict=True)
        flags_changed, moves_changed = change(data, moves)
        writes = [
            (moves_changed, lambda: _write_moves(journal, moves)),
            (flags_changed, lambda: _write_atomic(path, json.dumps(data, indent=2, sort_keys=True) + "\n")),
        ]
        for changed, write in writes if journal_first else reversed(writes):
            if changed:
                write()


def _file_or_source_exists(root: Path, source_path: str) -> bool:
    file = root / source_path
    if file.exists():
        return True
    folder = file.parent
    while folder != root and root in folder.parents:
        if (folder / CourseManifest.FILENAME).is_file():
            try:
                manifest = CourseManifest.load(folder)
                if (
                    manifest.get_source(source_path) is not None
                    or manifest.latest_for(source_path) is not None
                ):
                    return True
            except (OSError, ValueError, KeyError, TypeError, AttributeError):
                # Not readable, or valid JSON of another shape (`[]`, `{"sources": 5}`): it
                # can't be told whether it lists the source, so the entry stays.
                return True
        folder = folder.parent
    return False
