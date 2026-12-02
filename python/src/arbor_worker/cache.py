from __future__ import annotations

import fcntl
import json
import os
import time
from collections.abc import Callable, Iterable, Iterator
from contextlib import contextmanager
from pathlib import Path

# How often a waiter with a cancel check looks at the lock and at its cancel.
LOCK_POLL_SECONDS = 0.1


class LockCancelled(Exception):
    """A job gave up waiting for a cache lock because the user cancelled it."""


@contextmanager
def lock_dir(path: Path, cancel_check: Callable[[], bool] | None = None) -> Iterator[None]:
    """Hold an exclusive flock on <path>/.lock, across threads and processes.

    Not re-entrant: take it once around a whole run (a prepare, a chunk run).
    With a cancel_check the wait polls instead of blocking, so a job queued
    behind another job on the same file still honours its own Cancel: when
    cancel_check turns true the wait ends with LockCancelled and nothing is held
    (plan Q16).
    """
    path = Path(path)
    path.mkdir(parents=True, exist_ok=True)
    fd = os.open(path / ".lock", os.O_CREAT | os.O_RDWR, 0o644)
    try:
        if cancel_check is None:
            fcntl.flock(fd, fcntl.LOCK_EX)
        else:
            while True:
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    if cancel_check():
                        raise LockCancelled() from None
                    time.sleep(LOCK_POLL_SECONDS)
        yield
    finally:
        os.close(fd)  # closing the descriptor releases the lock


class CacheDir:
    def __init__(self, root: Path, cache_dir_name: str):
        self.root = Path(root)
        self.cache_dir_name = cache_dir_name

    @property
    def base(self) -> Path:
        return self.root / self.cache_dir_name

    def for_hash(self, source_hash: str) -> Path:
        d = self.base / source_hash
        d.mkdir(parents=True, exist_ok=True)
        return d

    def lock(self, source_hash: str, cancel_check: Callable[[], bool] | None = None):
        """Context manager: one prepare or chunk run per hash at a time.

        Two jobs on the same file in two classes share _arbor_cache/<hash>/.
        for_hash, marker_path and write_marker never lock, so code running under
        this lock can call them freely (plan Q31). A waiting job that passes its
        cancel_check stops waiting with LockCancelled once it is cancelled.
        """
        return lock_dir(self.base / source_hash, cancel_check)

    def marker_path(self, source_hash: str) -> Path:
        return self.for_hash(source_hash) / "prepare.json"

    def read_marker(self, source_hash: str) -> dict | None:
        p = self.base / source_hash / "prepare.json"
        if not p.is_file():
            return None
        return json.loads(p.read_text())

    def write_marker(self, source_hash: str, data: dict) -> None:
        # Atomic: a reader never sees a half-written marker.
        path = self.marker_path(source_hash)
        tmp = path.with_name(path.name + ".tmp")
        tmp.write_text(json.dumps(data))
        os.replace(tmp, path)


def ensure_gitignored(
    root: Path,
    cache_dir_name: str,
    extra_entries: Iterable[str] = (),
) -> None:
    gi = Path(root) / ".gitignore"
    existing = gi.read_text().splitlines() if gi.is_file() else []
    requested = dict.fromkeys([f"{cache_dir_name}/", *extra_entries])
    missing = [entry for entry in requested if entry not in existing]
    if not missing:
        return
    with open(gi, "a") as fh:
        if existing and existing[-1].strip() != "":
            fh.write("\n")
        fh.write("\n".join(missing) + "\n")
