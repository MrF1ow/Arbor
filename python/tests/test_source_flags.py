import fcntl
import json
import os
import subprocess
import sys
import threading
import time
from contextlib import contextmanager
from pathlib import Path

import pytest

from arbor_worker import source_flags
from arbor_worker.course_manifest import CourseManifest, DigestRecord, SourceFingerprintState
from arbor_worker.errors import ArborError
from arbor_worker.gitstate import git_user_dirname
from arbor_worker.source_flags import (
    LOCK_FAILED_MESSAGE,
    SourceFlags,
    clear_flag,
    drop_stale,
    flags_path,
    move_entry,
    read_all,
    read_flags,
    set_flag,
    update_flags,
)


@pytest.fixture
def root(git_repo: Path) -> Path:
    return git_repo


def _raw(root: Path) -> dict:
    return json.loads(flags_path(root).read_text())


def _lock_path(root: Path) -> Path:
    return flags_path(root).with_name("source-flags.lock")


@contextmanager
def held_lock(root: Path):
    """Hold the flags lock the way the documented protocol says (flock on the lock file)."""
    flags_path(root).parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(_lock_path(root), os.O_CREAT | os.O_RDWR, 0o644)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        yield
    finally:
        os.close(fd)


def lock_is_free(root: Path) -> bool:
    fd = os.open(_lock_path(root), os.O_CREAT | os.O_RDWR, 0o644)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        return False
    finally:
        os.close(fd)
    return True


def test_flags_live_under_the_users_local_dir(root: Path):
    set_flag(root, "Bio/notes.pdf", "rebuild")
    expected = root / ".arbor" / "users" / git_user_dirname(root) / "local" / "source-flags.json"
    assert flags_path(root) == expected
    assert _raw(root) == {
        "Bio/notes.pdf": {"auto_name": False, "rebuild": True, "replace_pending": False}
    }


def test_unknown_path_reads_all_false(root: Path):
    assert read_flags(root, "Bio/none.pdf") == SourceFlags(False, False, False)
    assert read_all(root) == {}


def test_set_and_clear(root: Path):
    set_flag(root, "Bio/notes.pdf", "auto_name")
    set_flag(root, "Bio/notes.pdf", "replace_pending")
    assert read_flags(root, "Bio/notes.pdf") == SourceFlags(
        auto_name=True, rebuild=False, replace_pending=True
    )
    clear_flag(root, "Bio/notes.pdf", "auto_name")
    assert read_flags(root, "Bio/notes.pdf") == SourceFlags(False, False, True)


def test_clearing_the_last_flag_removes_the_entry(root: Path):
    set_flag(root, "Bio/notes.pdf", "rebuild")
    clear_flag(root, "Bio/notes.pdf", "rebuild")
    assert _raw(root) == {}
    clear_flag(root, "Bio/never.pdf", "rebuild")
    assert _raw(root) == {}


def test_unknown_flag_name_is_refused(root: Path):
    with pytest.raises(ValueError):
        set_flag(root, "Bio/notes.pdf", "bogus")


def test_write_keeps_a_key_set_meanwhile(root: Path):
    set_flag(root, "Bio/a.pdf", "rebuild")
    other = {"auto_name": True, "rebuild": False, "replace_pending": False}

    # another writer (Rust) holds the lock; ours queues behind it and must re-read
    # the file once it gets the lock, so the key set meanwhile survives.
    with held_lock(root):
        writer = threading.Thread(target=set_flag, args=(root, "Bio/b.pdf", "auto_name"))
        writer.start()
        time.sleep(0.2)
        raw = _raw(root)
        raw["Bio/other.pdf"] = other
        flags_path(root).write_text(json.dumps(raw))
    writer.join(timeout=5)
    assert not writer.is_alive()
    assert set(read_all(root)) == {"Bio/a.pdf", "Bio/b.pdf", "Bio/other.pdf"}

    clear_flag(root, "Bio/a.pdf", "rebuild")
    assert set(read_all(root)) == {"Bio/b.pdf", "Bio/other.pdf"}


def test_entry_moves_to_a_new_path(root: Path):
    set_flag(root, "Bio/old.pdf", "auto_name")
    set_flag(root, "Bio/old.pdf", "rebuild")
    set_flag(root, "Bio/keep.pdf", "rebuild")
    move_entry(root, "Bio/old.pdf", "Bio/new.pdf")
    assert read_flags(root, "Bio/old.pdf") == SourceFlags(False, False, False)
    assert read_flags(root, "Bio/new.pdf") == SourceFlags(True, True, False)
    assert read_flags(root, "Bio/keep.pdf").rebuild is True
    move_entry(root, "Bio/absent.pdf", "Bio/x.pdf")
    assert "Bio/x.pdf" not in read_all(root)


def test_held_lock_fails_and_changes_nothing(root: Path):
    set_flag(root, "Bio/a.pdf", "rebuild")
    before = flags_path(root).read_text()

    with held_lock(root):
        with pytest.raises(ArborError) as exc:
            set_flag(root, "Bio/b.pdf", "auto_name", lock_timeout=0.2)
        assert exc.value.message == "Couldn't update the library's flags. Try again."
        assert LOCK_FAILED_MESSAGE == exc.value.message
        with pytest.raises(ArborError):
            clear_flag(root, "Bio/a.pdf", "rebuild", lock_timeout=0.2)
        with pytest.raises(ArborError):
            update_flags(root, "Bio/a.pdf", set=["auto_name"], lock_timeout=0.2)
        with pytest.raises(ArborError):
            move_entry(root, "Bio/a.pdf", "Bio/c.pdf", lock_timeout=0.2)
        with pytest.raises(ArborError):
            drop_stale(root, lock_timeout=0.2)

    assert flags_path(root).read_text() == before


def test_lock_is_released_after_a_write_and_after_a_failure(root: Path, monkeypatch):
    set_flag(root, "Bio/a.pdf", "rebuild")
    assert lock_is_free(root)

    def boom(src, dst):
        raise OSError("disk")

    monkeypatch.setattr(source_flags.os, "replace", boom)
    with pytest.raises(OSError):
        set_flag(root, "Bio/b.pdf", "rebuild")
    monkeypatch.undo()
    assert lock_is_free(root)
    assert set(read_all(root)) == {"Bio/a.pdf"}


def test_lock_released_while_waiting_lets_the_write_through(root: Path):
    set_flag(root, "Bio/a.pdf", "rebuild")
    started = threading.Event()

    def hold_briefly():
        with held_lock(root):
            started.set()
            time.sleep(0.15)

    holder = threading.Thread(target=hold_briefly)
    holder.start()
    started.wait(5)
    set_flag(root, "Bio/b.pdf", "auto_name", lock_timeout=3)
    holder.join()
    assert read_flags(root, "Bio/b.pdf").auto_name is True


_HOLDER = """
import os, sys, time
from arbor_worker import source_flags

def stall(src, dst):
    print("holding", flush=True)
    time.sleep(60)

source_flags.os.replace = stall
source_flags.set_flag(sys.argv[1], "Bio/held.pdf", "rebuild")
"""


def test_a_killed_lock_holder_does_not_wedge_later_writes(root: Path):
    # A worker is SIGKILLed on cancel and on app quit, mid-write, holding the lock.
    set_flag(root, "Bio/a.pdf", "rebuild")
    child = subprocess.Popen(
        [sys.executable, "-c", _HOLDER, str(root)], stdout=subprocess.PIPE, text=True
    )
    try:
        assert child.stdout.readline().strip() == "holding"
        # a live holder in another process still blocks us
        with pytest.raises(ArborError) as exc:
            set_flag(root, "Bio/b.pdf", "auto_name", lock_timeout=0.2)
        assert exc.value.message == LOCK_FAILED_MESSAGE
        child.kill()
        child.wait(timeout=10)
    finally:
        if child.poll() is None:
            child.kill()
            child.wait(timeout=10)
        child.stdout.close()

    set_flag(root, "Bio/b.pdf", "auto_name", lock_timeout=2)
    assert set(read_all(root)) == {"Bio/a.pdf", "Bio/b.pdf"}  # the killed write changed nothing


def test_an_unparsable_flags_file_refuses_writes_and_reads_as_empty(root: Path):
    set_flag(root, "Bio/a.pdf", "replace_pending")
    path = flags_path(root)
    path.write_text('{"Bio/a.pdf": {"replace_pending": tr')  # torn by something else
    broken = path.read_text()

    assert read_all(root) == {}
    assert read_flags(root, "Bio/a.pdf") == SourceFlags()

    for write in (
        lambda: set_flag(root, "Bio/b.pdf", "auto_name"),
        lambda: clear_flag(root, "Bio/a.pdf", "replace_pending"),
        lambda: update_flags(root, "Bio/a.pdf", set=["rebuild"]),
        lambda: move_entry(root, "Bio/a.pdf", "Bio/c.pdf"),
        lambda: drop_stale(root),
    ):
        with pytest.raises(ArborError) as exc:
            write()
        assert "source-flags.json" in exc.value.message
    assert path.read_text() == broken
    assert lock_is_free(root)

    path.write_text("[1, 2]")  # valid JSON, wrong shape
    with pytest.raises(ArborError):
        set_flag(root, "Bio/b.pdf", "auto_name")
    assert path.read_text() == "[1, 2]"


def test_update_flags_swaps_two_flags_in_one_write(root: Path, monkeypatch):
    set_flag(root, "Bio/a.pdf", "replace_pending")
    set_flag(root, "Bio/a.pdf", "auto_name")

    renames = []
    real_replace = os.replace
    monkeypatch.setattr(
        source_flags.os, "replace", lambda s, d: (renames.append(d), real_replace(s, d))[1]
    )
    update_flags(root, "Bio/a.pdf", set=["rebuild"], clear=["replace_pending"])
    monkeypatch.undo()

    assert len(renames) == 1
    assert read_flags(root, "Bio/a.pdf") == SourceFlags(
        auto_name=True, rebuild=True, replace_pending=False
    )


def test_update_flags_that_fails_leaves_the_old_entry_whole(root: Path, monkeypatch):
    set_flag(root, "Bio/a.pdf", "replace_pending")

    def boom(src, dst):
        raise OSError("disk")

    monkeypatch.setattr(source_flags.os, "replace", boom)
    with pytest.raises(OSError):
        update_flags(root, "Bio/a.pdf", set=["rebuild"], clear=["replace_pending"])
    monkeypatch.undo()
    assert read_flags(root, "Bio/a.pdf") == SourceFlags(replace_pending=True)


def test_update_flags_rules(root: Path):
    update_flags(root, "Bio/a.pdf", set=["rebuild", "auto_name"])
    assert read_flags(root, "Bio/a.pdf") == SourceFlags(auto_name=True, rebuild=True)
    update_flags(root, "Bio/a.pdf", clear=("rebuild", "auto_name"))
    assert _raw(root) == {}  # all false: the entry is removed
    update_flags(root, "Bio/none.pdf", clear=["rebuild"])  # nothing to clear, nothing written
    assert _raw(root) == {}

    with pytest.raises(ValueError):
        update_flags(root, "Bio/a.pdf", set=["bogus"])
    with pytest.raises(ValueError):
        update_flags(root, "Bio/a.pdf", clear=["bogus"])
    with pytest.raises(ValueError):
        update_flags(root, "Bio/a.pdf", set=["rebuild"], clear=["rebuild"])  # ambiguous
    assert _raw(root) == {}


def _manifest(course: Path, *, sources=(), recorded=()) -> None:
    manifest = CourseManifest.load(course)
    for path in sources:
        manifest.set_source(
            path,
            SourceFingerprintState(
                source_hash="h",
                page_count=1,
                fingerprint_kind="pdf_image",
                page_fingerprints=["f"],
                updated_at="2026-01-01T00:00:00Z",
            ),
        )
    for path in recorded:
        manifest.record(
            DigestRecord(
                source_path=path,
                source_hash="h",
                page_count=1,
                start_page=1,
                end_page=1,
                digest_file=f"{Path(path).stem}.md",
                model_id="m",
                processing_path="text",
                generate_mode="full",
                chunk_count=None,
                digested_at="2026-01-01T00:00:00Z",
            )
        )
    manifest.save()


def test_drop_stale_removes_entries_with_no_file_and_no_source(root: Path):
    course = root / "Bio"
    course.mkdir()
    (course / "on-disk.pdf").write_bytes(b"x")
    _manifest(course, sources=["Bio/deleted-but-known.pdf"])
    for p in ("Bio/on-disk.pdf", "Bio/deleted-but-known.pdf", "Bio/gone.pdf", "Gone/x.pdf"):
        set_flag(root, p, "rebuild")

    dropped = drop_stale(root)

    assert sorted(dropped) == ["Bio/gone.pdf", "Gone/x.pdf"]
    assert set(read_all(root)) == {"Bio/on-disk.pdf", "Bio/deleted-but-known.pdf"}


def test_drop_stale_counts_a_digest_record_as_a_source(root: Path):
    course = root / "Bio"
    course.mkdir()
    _manifest(course, recorded=["Bio/old.pdf"])
    set_flag(root, "Bio/old.pdf", "auto_name")
    assert drop_stale(root) == []


def test_drop_stale_keeps_an_entry_when_the_course_manifest_cannot_be_read(root: Path):
    course = root / "Bio"
    course.mkdir()
    (course / "arbor-course.json").write_text("{ torn")
    set_flag(root, "Bio/maybe.pdf", "replace_pending")
    assert drop_stale(root) == []
    assert read_flags(root, "Bio/maybe.pdf").replace_pending is True


def test_missing_flags_file_is_not_created_by_reads_or_drop(root: Path):
    read_flags(root, "Bio/a.pdf")
    drop_stale(root)
    assert not flags_path(root).exists()
