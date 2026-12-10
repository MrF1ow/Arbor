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
"""

from __future__ import annotations

import fcntl
import json
import os
import time
import uuid
from collections.abc import Callable, Iterable, Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

from arbor_worker.course_manifest import CourseManifest
from arbor_worker.errors import ArborError
from arbor_worker.gitstate import git_user_dirname
from arbor_worker.sync import ensure_local_state_excluded

FLAGS_FILENAME = "source-flags.json"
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
    root: Path, old_path: str, new_path: str, *, lock_timeout: float = LOCK_TIMEOUT_SECONDS
) -> None:
    """A step that moves a source moves its flags with it. No entry, no change."""

    def change(data: dict) -> bool:
        if old_path not in data or old_path == new_path:
            return False
        data[new_path] = data.pop(old_path)
        return True

    _update(root, change, lock_timeout)


def drop_stale(root: Path, *, lock_timeout: float = LOCK_TIMEOUT_SECONDS) -> list[str]:
    """Drop entries whose file and source are both gone; returns the dropped paths.

    A source is "gone" when the file is not on disk and no manifest in a folder above it
    lists it, as a `sources` key or a digest record's `source_path`. A manifest that
    cannot be read counts as "might list it": the entry stays.
    """
    root = Path(root)
    if not flags_path(root).is_file():
        return []
    dropped: list[str] = []

    def change(data: dict) -> bool:
        for path in [p for p in data if not _file_or_source_exists(root, p)]:
            del data[path]
            dropped.append(path)
        return bool(dropped)

    _update(root, change, lock_timeout)
    return dropped


# --- internals -------------------------------------------------------------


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
            except (OSError, ValueError, KeyError, TypeError):
                return True  # can't tell whether it lists the source: keep the entry
        folder = folder.parent
    return False
