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


def test_a_move_onto_an_existing_entry_merges_the_flags_of_both(root: Path):
    # P1 C1: the destination's flags used to be replaced, so `rebuild` was lost here. `b` is a
    # source that exists: its file is on disk.
    (root / "Bio").mkdir()
    (root / "Bio" / "b.pdf").write_bytes(b"x")
    set_flag(root, "Bio/a.pdf", "replace_pending")
    set_flag(root, "Bio/b.pdf", "rebuild")
    move_entry(root, "Bio/a.pdf", "Bio/b.pdf")
    assert read_flags(root, "Bio/b.pdf") == SourceFlags(False, True, True)
    assert "Bio/a.pdf" not in read_all(root)


def test_a_move_onto_a_source_only_the_manifest_names_merges_the_flags_of_both(root: Path):
    # A source whose file was deleted after its digest is still a source: its record holds the path.
    course = root / "Bio"
    course.mkdir()
    _manifest(course, recorded=["Bio/b.pdf"])
    set_flag(root, "Bio/a.pdf", "replace_pending")
    set_flag(root, "Bio/b.pdf", "rebuild")
    move_entry(root, "Bio/a.pdf", "Bio/b.pdf")
    assert read_flags(root, "Bio/b.pdf") == SourceFlags(False, True, True)


def test_a_move_onto_an_entry_nothing_holds_still_merges_it_a_flow_drops_it_when_it_journals_the_move(
    root: Path,
):
    # The leftover at a free name is `begin_move`'s to drop (see the journal tests below), so that an
    # undo can put it back; a plain move never decides what holds a path.
    (root / "Bio").mkdir()
    set_flag(root, "Bio/a.pdf", "auto_name")
    set_flag(root, "Bio/b.pdf", "replace_pending")
    move_entry(root, "Bio/a.pdf", "Bio/b.pdf")
    assert read_flags(root, "Bio/b.pdf") == SourceFlags(True, False, True)


def test_a_move_can_clear_a_flag_in_the_same_write(root: Path):
    set_flag(root, "Bio/old.pdf", "auto_name")
    set_flag(root, "Bio/old.pdf", "rebuild")
    move_entry(root, "Bio/old.pdf", "Bio/new.pdf", clear=["auto_name"])
    assert read_flags(root, "Bio/new.pdf") == SourceFlags(False, True, False)
    assert "Bio/old.pdf" not in read_all(root)
    # An entry left with no flag is dropped, not stored empty.
    set_flag(root, "Bio/only.pdf", "auto_name")
    move_entry(root, "Bio/only.pdf", "Bio/only-new.pdf", clear=["auto_name"])
    assert set(read_all(root)) == {"Bio/new.pdf"}
    assert set(_raw(root)) == {"Bio/new.pdf"}


def test_a_move_can_set_a_flag_whether_or_not_the_old_path_has_an_entry(root: Path):
    set_flag(root, "Bio/old.pdf", "rebuild")
    move_entry(root, "Bio/old.pdf", "Bio/new.pdf", set=["auto_name"])
    assert read_flags(root, "Bio/new.pdf") == SourceFlags(True, True, False)
    move_entry(root, "Bio/never-flagged.pdf", "Bio/fresh.pdf", set=["auto_name"])
    assert read_flags(root, "Bio/fresh.pdf") == SourceFlags(True, False, False)
    assert "Bio/never-flagged.pdf" not in read_all(root)


def test_a_move_that_sets_and_clears_one_flag_is_refused_and_changes_nothing(root: Path):
    set_flag(root, "Bio/old.pdf", "rebuild")
    before = flags_path(root).read_bytes()
    with pytest.raises(ValueError):
        move_entry(root, "Bio/old.pdf", "Bio/new.pdf", set=["auto_name"], clear=["auto_name"])
    with pytest.raises(ValueError):
        move_entry(root, "Bio/old.pdf", "Bio/new.pdf", clear=["nonsense"])
    assert flags_path(root).read_bytes() == before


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


@pytest.mark.parametrize(
    "text",
    ["[]", "5", '"x"', "null", '{"sources": 5}', '{"records": {"a": 1}}', '{"records": [5]}'],
)
def test_drop_stale_keeps_an_entry_when_the_course_manifest_is_json_of_another_shape(root: Path, text: str):
    # P1 F6/C2: `[]` used to crash drop_stale with an AttributeError.
    course = root / "Bio"
    course.mkdir()
    (course / "arbor-course.json").write_text(text)
    set_flag(root, "Bio/maybe.pdf", "replace_pending")

    assert drop_stale(root) == []

    assert read_flags(root, "Bio/maybe.pdf").replace_pending is True


def test_missing_flags_file_is_not_created_by_reads_or_drop(root: Path):
    read_flags(root, "Bio/a.pdf")
    drop_stale(root)
    assert not flags_path(root).exists()


# ---- P8 fix 2: the journal of a move in flight (RFC D19, Q68; I5) ----------------------------


def _move(root: Path, **fields) -> dict:
    """Journal a move of `Bio/a.pdf` to `Bio/b.pdf` (what a flow does before its first step)."""
    record = {
        "kind": "split",
        "course": "Bio",
        "old": "Bio/a.pdf",
        "new": "Bio/b.pdf",
        "paths": ["Bio/a.pdf", "Bio/b.pdf"],
        "message": "lecture: keep Bio/b.pdf as a new file",
    }
    record.update(fields)
    return source_flags.begin_move(root, record)


def test_a_move_in_flight_is_journaled_next_to_the_flags_file_with_the_flags_it_found(root: Path):
    update_flags(root, "Bio/a.pdf", set=["rebuild"])

    record = _move(root)

    assert record["phase"] == "planned" and record["id"]
    assert record["flags_before"] == {"Bio/a.pdf": {"auto_name": False, "rebuild": True, "replace_pending": False}, "Bio/b.pdf": None}
    assert source_flags.pending_moves(root) == [record]
    # Beside the flags file, in the folder git never sees, and a move of its own never rewrites the
    # flags: they move with the file, a step later.
    assert source_flags.moves_path(root).parent == flags_path(root).parent
    assert read_flags(root, "Bio/a.pdf").rebuild is True


def test_a_journal_that_has_nothing_in_flight_is_no_file(root: Path):
    assert source_flags.pending_moves(root) == []
    record = _move(root)
    source_flags.end_move(root, record["id"])

    assert source_flags.pending_moves(root) == []
    assert not source_flags.moves_path(root).exists()


def test_a_move_drops_a_leftover_entry_at_the_free_name_it_is_about_to_take(root: Path):
    set_flag(root, "Bio/b.pdf", "replace_pending")  # a past file's flags, nothing holds the name

    record = _move(root)

    assert read_all(root) == {}
    # ... and the entry is kept in the journal, so an undo puts it back exactly.
    assert record["flags_before"]["Bio/b.pdf"]["replace_pending"] is True
    source_flags.end_move(root, record["id"], restore_flags=True)
    assert read_flags(root, "Bio/b.pdf").replace_pending is True


def test_ending_a_move_with_restore_puts_both_entries_back_and_forgets_it(root: Path):
    update_flags(root, "Bio/a.pdf", set=["auto_name", "rebuild"])
    record = _move(root)
    move_entry(root, "Bio/a.pdf", "Bio/b.pdf", clear=["auto_name"])  # a step of the move

    source_flags.end_move(root, record["id"], restore_flags=True)

    assert read_all(root) == {"Bio/a.pdf": SourceFlags(auto_name=True, rebuild=True)}
    assert source_flags.pending_moves(root) == []


def test_a_kill_while_ending_an_undone_move_has_put_the_flags_back_already(root: Path, monkeypatch):
    # The flags are written first: a kill between the two writes leaves the record for a recovery
    # to finish, not a forgotten move whose flags are lost.
    update_flags(root, "Bio/a.pdf", set=["auto_name", "rebuild"])
    record = _move(root)
    move_entry(root, "Bio/a.pdf", "Bio/b.pdf", clear=["auto_name"])

    def killed(*args, **kwargs):
        raise KeyboardInterrupt  # a BaseException: no handler of the move runs

    monkeypatch.setattr(source_flags, "_write_moves", killed)
    with pytest.raises(KeyboardInterrupt):
        source_flags.end_move(root, record["id"], restore_flags=True)
    monkeypatch.undo()

    assert read_all(root) == {"Bio/a.pdf": SourceFlags(auto_name=True, rebuild=True)}
    assert [m["id"] for m in source_flags.pending_moves(root)] == [record["id"]]


def test_a_move_is_marked_applied_and_reads_so_in_the_journal(root: Path):
    record = _move(root)

    source_flags.set_move_phase(root, record["id"], "applied")

    assert [m["phase"] for m in source_flags.pending_moves(root)] == ["applied"]


def test_pending_moves_can_be_read_for_one_class(root: Path):
    _move(root)
    _move(root, course="Chem", old="Chem/x.pdf", new="Chem/y.pdf", paths=["Chem/x.pdf", "Chem/y.pdf"])

    assert [m["course"] for m in source_flags.pending_moves(root, "Chem")] == ["Chem"]
    assert len(source_flags.pending_moves(root)) == 2


def test_beginning_a_move_with_the_flags_locked_fails_and_journals_nothing(root: Path):
    with held_lock(root):
        with pytest.raises(ArborError, match=LOCK_FAILED_MESSAGE):
            source_flags.begin_move(
                root, {"kind": "split", "course": "Bio", "old": "Bio/a.pdf", "new": "Bio/b.pdf"}, lock_timeout=0.1
            )

    assert source_flags.pending_moves(root) == []


def test_an_unparsable_journal_refuses_a_new_move_and_reads_as_empty(root: Path):
    _move(root)
    source_flags.moves_path(root).write_text("{ torn")

    assert source_flags.pending_moves(root) == []
    with pytest.raises(ArborError, match="source-moves.json"):
        _move(root)
    assert source_flags.moves_path(root).read_text() == "{ torn"


def test_drop_stale_keeps_the_entries_of_a_move_in_flight_whichever_path_has_the_file(root: Path):
    # A kill between the file move and the flags move leaves the entry at a path no file has.
    # The move's recovery finishes it, so nothing may drop it first.
    (root / "Bio").mkdir()
    update_flags(root, "Bio/a.pdf", set=["rebuild"])
    _move(root)

    assert drop_stale(root) == []

    assert read_flags(root, "Bio/a.pdf").rebuild is True


def test_drop_stale_drops_the_entry_again_once_the_move_is_over(root: Path):
    (root / "Bio").mkdir()
    update_flags(root, "Bio/a.pdf", set=["rebuild"])
    record = _move(root)
    source_flags.end_move(root, record["id"])

    assert drop_stale(root) == ["Bio/a.pdf"]


# ---- P8 council fix 2 (C111, C118) --------------------------------------------------------------


def _commit_file(root: Path, name: str, text: str, message: str) -> str:
    """Commit `name` with `text`; returns the revision."""
    (root / name).write_text(text)
    for args in (["add", name], ["commit", "-q", "-m", message]):
        subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True)
    return subprocess.run(
        ["git", "-C", str(root), "rev-parse", "HEAD"], check=True, capture_output=True, text=True
    ).stdout.strip()


def test_a_path_has_landed_only_when_a_commit_after_the_revision_the_move_was_applied_at_took_it(root: Path):
    """C111: `landed` reads the commits since `applied_head`. When that revision is no longer
    behind HEAD (an amend, or a rebase that rewrote it) the commits since it include the rewrite
    of the very commit it was taken at, which says nothing of whether a later commit took the
    path: it reads as not landed, so the path stays owed."""
    applied = _commit_file(root, "f.txt", "one\n", "the move was applied at this commit")
    record = {"applied_head": applied}
    assert not source_flags.landed(root, record, "f.txt")  # nothing since

    _commit_file(root, "f.txt", "two\n", "a job's commit")
    assert source_flags.landed(root, record, "f.txt")  # a commit since took it
    assert not source_flags.landed(root, record, "g.txt")  # ... not this path

    # The revision the move was applied at is rewritten (an amend; a rebase does the same).
    subprocess.run(["git", "-C", str(root), "reset", "-q", "--hard", applied], check=True, capture_output=True)
    subprocess.run(
        ["git", "-C", str(root), "commit", "-q", "--amend", "--only", "--allow-empty", "-m", "rewritten"],
        check=True,
        capture_output=True,
    )
    assert not source_flags.landed(root, record, "f.txt")  # `applied` is gone from HEAD's history
    assert not source_flags.landed(root, {"applied_head": "0" * 40}, "f.txt")  # a revision git does not know
    assert not source_flags.landed(root, {}, "f.txt")  # none remembered
    # A move applied before the repository had a commit remembers `None`: every commit is since.
    assert source_flags.landed(root, {"applied_head": None}, "f.txt")
    assert not source_flags.landed(root, {"applied_head": None}, "g.txt")


def test_drop_move_gives_a_leftover_entry_back_only_where_no_file_is(root: Path):
    """C118: the entry `begin_move` dropped at the free name goes back when nothing is at that
    name any more, and stays out when a file has taken it."""
    (root / "Bio").mkdir()
    (root / "Bio" / "a.pdf").write_bytes(b"a")
    for file_there in (False, True):
        set_flag(root, "Bio/b.pdf", "rebuild")  # left over by a file that was there once
        record = _move(root)
        assert read_all(root) == {}  # dropped when the move began
        if file_there:
            (root / "Bio" / "b.pdf").write_bytes(b"another file took the name")

        source_flags.drop_move(root, record["id"])

        assert read_all(root) == ({} if file_there else {"Bio/b.pdf": SourceFlags(rebuild=True)})
        assert source_flags.pending_moves(root) == []
        clear_flag(root, "Bio/b.pdf", "rebuild")
