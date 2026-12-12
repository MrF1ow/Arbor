"""Rename a lecture: its digest's `# title`, and its source file when the lecture owns it.

The digest file keeps its dated name, because reading state, card and quiz progress, chats,
citations and the concept map all key on `Course/digests/<stem>.md`. Only the title the app
shows and the source file a person sees in the class folder change.

Also the other two flows that move a source: the auto-name (`apply_auto_names`) and New lecture
(`split_source`). Each is a run of steps on several files (the source file, the digest's title, the
manifest, the title override, the flags, the commit), so none is left to a guess about what a
half-done run was. Each journals the move before its first step (`source_flags.begin_move`),
applies the steps, marks the move applied, commits, and forgets it. A worker killed anywhere in
between leaves the record, and `recover_moves` finishes the move from it: every step looks at the
disk and does only what is not done yet, so a run, a re-run and a recovery do the same thing. The
move then ends in one of two states: nothing was done, or the whole move is committed with its
flags beside its file.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import unicodedata
import uuid
from collections.abc import Callable
from itertools import chain, count
from pathlib import Path, PurePosixPath
from typing import Any

from arbor_worker import source_flags
from arbor_worker.course_manifest import CourseManifest
from arbor_worker.course_meta import (
    COURSES_REL,
    _COURSE_META_LOCK,
    CourseMetaError,
    _courses_path,
    _is_git_work_tree,
    _read_full_document,
    _validate_path_component,
    _write_courses_atomic,
)
from arbor_worker.errors import ArborError
from arbor_worker.gitstate import (
    GitStateError,
    commit_batch,
    git_command,
    jobs_running,
    path_has_pending_changes,
    repo_lock,
)
from arbor_worker.hashing import hash_file
from arbor_worker.library import LibraryError, assert_can_write

TITLE_MAX = 120

_DIGEST_KEY_RE = re.compile(r"^digests/[a-zA-Z0-9][a-zA-Z0-9._-]*\.md$")
# Characters macOS, Windows or git choke on in a file name.
_FILENAME_BAD = re.compile(r'[<>:"/\\|?*\x00-\x1f\x7f]')
_LEADING_NUMBER = re.compile(r"^(\d+)([\s._-]*)")


class LectureRenameError(Exception):
    pass


# What `rename-lecture`, `apply-auto-names` and `split-source` refuse with. Each is a one-line
# answer, never a traceback; `ArborError` covers the flags file's lock and damage.
LECTURE_COMMAND_ERRORS: tuple[type[Exception], ...] = (
    ArborError,
    LectureRenameError,
    CourseMetaError,
    LibraryError,
    GitStateError,
    OSError,
)


def normalize_title(title: str) -> str:
    """Trim and collapse whitespace; reject an empty, overlong or control-character title."""
    if not isinstance(title, str):
        raise LectureRenameError("Invalid title")
    cleaned = " ".join(title.split())
    if not cleaned:
        raise LectureRenameError("The title can't be empty.")
    if len(cleaned) > TITLE_MAX:
        raise LectureRenameError(f"Keep the title under {TITLE_MAX} characters.")
    if any(unicodedata.category(ch) == "Cc" for ch in cleaned):
        raise LectureRenameError("Invalid title")
    return cleaned


def digest_key(course: str, digest: str) -> str:
    """`digests/x.md` from `digests/x.md` or `Course/digests/x.md`."""
    rest = digest[len(course) + 1 :] if digest.startswith(f"{course}/") else digest
    if not _DIGEST_KEY_RE.match(rest):
        raise LectureRenameError("Invalid lecture")
    return rest


def set_markdown_title(markdown: str, title: str) -> str:
    """Replace the first `# ` heading (after leading page-marker comments), or add one there."""
    lines = markdown.split("\n")
    for i, line in enumerate(lines):
        stripped = line.strip()
        if not stripped or stripped.startswith("<!--"):
            continue
        if stripped.startswith("# ") or stripped == "#":
            lines[i] = f"# {title}"
        else:
            lines.insert(i, f"# {title}")
        return "\n".join(lines)
    body = markdown.rstrip("\n")
    return (body + "\n" if body else "") + f"# {title}\n"


# A file name is at most 255 bytes on the file systems libraries live on (ext4, APFS, NTFS), and
# a name that is characters only runs past that in Chinese, Japanese or Korean. The name keeps
# this many bytes free for the `-2` ... `-9999` a name counts up through when it is taken.
_NAME_BYTES_MAX = 255
_NAME_BYTES_SPARE = 8


def source_file_name(title: str, old_name: str) -> str | None:
    """The new source file name for `title`, or None when the title makes no usable name.

    Keeps the old extension, and keeps a leading number (`03 `, `03-`, `3_`) so lectures stay in
    the order their files sort in. The name is cut to 150 characters and to what a file system
    holds in bytes, between two characters; an extension that leaves no room for a name gives
    none (Q81).
    """
    old = Path(old_name)
    stem = _FILENAME_BAD.sub(" ", title)
    stem = " ".join(stem.split()).strip(" .")
    if not stem:
        return None
    match = _LEADING_NUMBER.match(old.stem)
    if match and not re.match(r"^\d", stem):
        number, sep = match.groups()
        stem = f"{number}{sep or ' '}{stem}"
    room = _NAME_BYTES_MAX - _NAME_BYTES_SPARE - len(os.fsencode(old.suffix))
    stem = stem[:150].encode("utf-8", "ignore")[: max(room, 0)].decode("utf-8", "ignore").rstrip(" .")
    return f"{stem}{old.suffix}" if stem else None


def _same_file(a: Path, b: Path) -> bool:
    try:
        return a.samefile(b)
    except OSError:
        return False


def _other_file_named(folder: Path, name: str, own: Path) -> bool:
    """True when `folder` holds a file called `name` other than `own`, compared without regard to
    case (D16): on a Mac or Windows `cell respiration.pdf` already is `Cell Respiration.pdf`."""
    wanted = name.casefold()
    try:
        names = os.listdir(folder)
    except OSError:
        return False
    return any(n.casefold() == wanted and not _same_file(folder / n, own) for n in names)


def is_inside_library(root: Path, rel: str) -> bool:
    """True when `rel`, a path from a manifest, names something under `root`: not an absolute
    path, not a `..` that climbs out. Reads the text of the path only (a link inside the
    library may point where it likes)."""
    base = os.path.abspath(root)
    try:
        return os.path.commonpath([base, os.path.abspath(Path(root) / rel)]) == base
    except ValueError:  # another drive
        return False


_NOT_INSIDE = "The lecture's source file isn't inside the library."


def _load_course_manifest(course_dir: Path, course: str) -> CourseManifest:
    """The class's manifest, or a one-line refusal: the manifest is a file anyone can edit, and
    valid JSON that isn't a manifest (`[]`, `{"records": 5}`) must not end in a traceback."""
    name = f"{course}/{CourseManifest.FILENAME}"
    not_a_manifest = LectureRenameError(f"Couldn't read {name}: it isn't a course manifest.")
    try:
        manifest = CourseManifest.load(course_dir)
    except (OSError, ValueError) as error:  # unreadable, or not JSON
        raise LectureRenameError(f"Couldn't read {name}: {' '.join(str(error).split())}") from None
    except (TypeError, AttributeError):  # valid JSON of another shape
        raise not_a_manifest from None
    data = manifest.data
    if not isinstance(data, dict):
        raise not_a_manifest
    records, sources = data.get("records", []), data.get("sources", {})
    if not isinstance(records, list) or not all(isinstance(r, dict) for r in records):
        raise not_a_manifest
    if not isinstance(sources, dict):
        raise not_a_manifest
    return manifest


def _write_bytes_atomic(path: Path, data: bytes | None) -> None:
    """Put `data` back at `path` (or remove the file when it did not exist), whole or not at all."""
    if data is None:
        path.unlink(missing_ok=True)
        return
    tmp = path.with_name(f".{path.name}.tmp-{os.getpid()}-{uuid.uuid4().hex[:8]}")
    try:
        tmp.write_bytes(data)
        os.replace(tmp, path)
    finally:
        tmp.unlink(missing_ok=True)


def _unwind(steps: list[Callable[[], None]]) -> None:
    """Run the undo steps, newest first. One that fails is skipped: the caller is already
    raising the error that made it necessary."""
    for step in reversed(steps):
        try:
            step()
        except Exception:  # noqa: BLE001 - best effort; the original error is what gets reported
            pass


def _unstage(root: Path, paths: list[Path], runner) -> str | None:
    """`git reset` of `paths`: None when it worked, else git's one-line reason."""
    try:
        proc = runner(
            ["git", "-C", str(root), "reset", "-q", "--", *[str(p) for p in paths]],
            capture_output=True,
            text=True,
        )
    except OSError as error:
        return " ".join(str(error).split()) or type(error).__name__
    if proc.returncode == 0:
        return None
    return " ".join((proc.stderr or "").split()) or f"git reset exited {proc.returncode}"


def _commit_or_undo(
    root: Path,
    candidates: list[Path],
    message: str,
    undo: list[Callable[[], None]],
    what: str,
    runner,
) -> str | None:
    """Commit what git sees changed among `candidates`, in one commit, and return its revision.

    A commit that fails undoes the whole change instead (unstaging first, since the commit helper
    stages before it commits): a half-done move would leave the new file owed to the next job's
    commit but the old path's deletion staged for good, and a dirty tree stops sync. The change
    then simply isn't made, and can be made again once git can commit.
    """
    try:
        # Only paths git sees a change in: an untracked old source or an ignored new one
        # would make `git add` fail.
        changed = [p for p in candidates if path_has_pending_changes(root, p, runner=runner)]
        if not changed:
            return None
        return commit_batch(root, changed, message, runner=runner).rev
    except GitStateError as error:
        unstaged = _unstage(root, candidates, runner)
        _unwind(undo)
        if unstaged is not None:
            raise LectureRenameError(
                f"Couldn't commit {what}. {error} The files are back where they were, but git "
                f"couldn't unstage them either ({unstaged}): run `git reset` in the library."
            ) from error
        raise LectureRenameError(f"Couldn't commit {what}, so nothing was changed. {error}") from error


class _NotMoved(LectureRenameError):
    """A move's file never moved, so none of its other steps was run and there is nothing to put
    back: a recovery drops the move."""


class _Blocked(_NotMoved):
    """A move's new name was taken by another file before the move reached it."""


class _SourceGone(_NotMoved):
    """A move's source file was deleted before the move reached it, with nothing at the new name
    either. The deletion is the user's own change: the move is dropped, not carried out on a file
    that is not there (its other steps would point the manifest and the flags at a file that never
    existed) and not committed under Arbor's message."""


def _oneline(error: BaseException) -> str:
    return " ".join(str(error).split()) or type(error).__name__


# --- The steps of a move. Each looks at the disk and does only what is not done yet, so a step
# run twice, or run again by a recovery after a kill, changes nothing the second time. `undo`
# collects what puts a step back, for a flow that fails while its worker is still alive. -------


def _step_file(root: Path, move: dict, undo: list[Callable[[], None]]) -> None:
    """The source file moves from `old` to `new`. This is the first step of a move that has a
    file, so a new name already taken, or a file that is not there, means nothing of it was done.
    No file at `old` is "moved already" when the file is at `new`, or when the journal says the file
    moved (phase `moved`, written right after the rename): then the user deleted the moved file
    since, and the rest of the move is finished around that deletion."""
    old, new = move.get("old"), move.get("new")
    if not old or not new:
        return
    source, target = root / old, root / new
    if not source.is_file():
        if target.is_file() or move.get("phase") == "moved":
            return  # moved already
        raise _SourceGone(f'The source file "{PurePosixPath(old).name}" is not there any more.')
    if os.path.lexists(target) and not _same_file(source, target):
        raise _Blocked(f'A file named "{PurePosixPath(new).name}" is already in that folder.')
    source.rename(target)
    undo.append(lambda: target.rename(source))
    if "id" in move:
        source_flags.set_move_phase(root, move["id"], "moved")


def _step_digest(root: Path, move: dict, undo: list[Callable[[], None]]) -> None:
    """The digest's `# title` becomes the new title (Rename lecture)."""
    key = move.get("digest")
    path = root / move["course"] / key if key else None
    if path is None or not path.is_file():
        return
    before = path.read_bytes()
    path.write_bytes(set_markdown_title(before.decode("utf-8"), move["title"]).encode("utf-8"))
    undo.append(lambda: path.write_bytes(before))


def _step_manifest(root: Path, move: dict, undo: list[Callable[[], None]]) -> None:
    """The manifest names the source at its new path, and the renamed digest's hash (Q63, D15).

    New lecture leaves the manifest alone. Rename lecture writes the digest, so the lecture's stored
    hash moves with it: without it the next growth would find a file changed outside Arbor and
    throw the parts away. A digest that was already out of step (a hand edit) stays out of step,
    so that edit is still read once.
    """
    if move["kind"] == "split":
        return
    course, key, old, new = move["course"], move.get("digest"), move.get("old"), move.get("new")
    course_dir = root / course
    manifest = _load_course_manifest(course_dir, course)
    changed = False
    if old and new and old in manifest.source_paths():
        manifest.move_source(old, new)
        changed = True
    before_sha = move.get("digest_sha")
    if key and isinstance(before_sha, str) and (course_dir / key).is_file():
        lecture = manifest.get_lecture(key)
        now = hash_file(course_dir / key)
        if isinstance(lecture, dict) and lecture.get("digest_sha") == before_sha and now != before_sha:
            lecture["digest_sha"] = now
            manifest.set_lecture(key, lecture)
            changed = True
    if changed:
        before = manifest.path.read_bytes() if manifest.path.is_file() else None
        manifest.save()
        undo.append(lambda: _write_bytes_atomic(manifest.path, before))


def _step_title(root: Path, move: dict, undo: list[Callable[[], None]]) -> None:
    """The title override Rename lecture pins, in the library's `.arbor/courses.json`."""
    key = move.get("digest")
    if not key:
        return
    courses_path = _courses_path(root)
    doc = _read_full_document(courses_path)
    entry = doc["courses"].get(move["course"])
    entry = dict(entry) if isinstance(entry, dict) else {}
    titles = entry.get("titles")
    titles = dict(titles) if isinstance(titles, dict) else {}
    titles[key] = move["title"]
    entry["titles"] = titles
    doc["courses"][move["course"]] = entry
    before = courses_path.read_bytes() if courses_path.is_file() else None
    _write_courses_atomic(courses_path, doc)
    undo.append(lambda: _write_bytes_atomic(courses_path, before))


def _step_flags(root: Path, move: dict, undo: list[Callable[[], None]]) -> None:
    """The source's flags entry follows its file (Q68), with the move's own flag changes made in
    the same locked write. A source with no entry and no flag to change leaves the flags file
    alone. The entry at the new path, if any, is the one `begin_move` found there and left (it
    dropped a leftover one), so it is merged. An undo is `end_move`'s."""
    old, new = move.get("old"), move.get("new")
    if old and new:
        source_flags.move_entry(
            root, old, new, set=move.get("flags_set") or [], clear=move.get("flags_clear") or []
        )


def _apply_move(root: Path, move: dict, undo: list[Callable[[], None]]) -> None:
    """Every step of a journaled move. The file goes first: a new name taken since, or a file
    deleted since, means the file never moved, so none of the other steps was run, and the move is
    dropped with nothing to put back but the leftover flags entry (`drop_move`). Each step does
    only what is not yet done, so a kill between any two of them is finished by running them all
    again."""
    _step_file(root, move, undo)
    _step_digest(root, move, undo)
    _step_manifest(root, move, undo)
    _step_title(root, move, undo)
    _step_flags(root, move, undo)


def _applied_head(root: Path, runner, in_work_tree: bool) -> dict[str, str | None]:
    """What `set_move_phase` is told of git as a move is applied: the revision HEAD is at (None for
    a repository with no commit yet), so a later commit of the move's paths can be told from a
    later change of the user's (`source_flags.landed`, which also asks that this revision is still
    behind HEAD). Nothing when git cannot say."""
    if not in_work_tree:
        return {}
    try:
        proc = runner(
            git_command(root, ["rev-parse", "--verify", "-q", "HEAD"]), capture_output=True, text=True
        )
    except OSError:
        return {}
    rev = (proc.stdout or "").strip()
    if proc.returncode == 0 and rev:
        return {"applied_head": rev}
    return {"applied_head": None} if proc.returncode == 1 else {}  # 1: no HEAD yet; else git failed


def _run_move(root: Path, move: dict, runner) -> str | None:
    """Journal `move`, apply it, commit it and forget it; returns the commit's revision (None when
    nothing was committed: nothing was owed, or there is no work tree to commit to yet).

    The caller holds the repo lock and has checked everything that can be refused: a refusal
    changes nothing, so it comes before this. A step or the commit that fails while the worker is
    alive undoes the whole move, flags and journal included. A worker that is killed instead
    leaves the journal record, and `recover_moves` finishes the move.
    """
    record = source_flags.begin_move(root, move)
    # Undone newest first, so the flags entries come back last, after the files they follow.
    undo: list[Callable[[], None]] = [lambda: source_flags.end_move(root, record["id"], restore_flags=True)]
    in_work_tree = _is_git_work_tree(root, runner)
    try:
        _apply_move(root, record, undo)
        source_flags.set_move_phase(root, record["id"], "applied", **_applied_head(root, runner, in_work_tree))
    except Exception:
        _unwind(undo)
        raise
    if not in_work_tree:
        # Nothing to commit to now (git could not say, or this is no repo): the record stays, and
        # whatever runs next in a work tree commits the move, or forgets it when nothing is owed.
        return None
    commit = _commit_or_undo(
        root, [Path(p) for p in record["paths"]], record["message"], undo, record["what"], runner
    )
    try:
        source_flags.end_move(root, record["id"])
    except ArborError:
        pass  # committed: the record only waits to be cleared, by the next thing that reads it
    return commit


def recover_moves(
    root: Path, *, course: str | None = None, commit: bool = True, runner=subprocess.run
) -> list[tuple[str, str]]:
    """Finish each move a killed worker left in the journal, those of one class when `course` is
    given; returns `[(path, one-line reason)]` for the moves it could not finish.

    A move that was not yet applied has its remaining steps done from its record: the file moves,
    the manifest, the title and the flags follow. Its new name taken since by another file means
    the file never moved, so the move is dropped and nothing is done; the flags are left as they
    are now, but for the leftover entry `begin_move` dropped at the new name, which goes back where
    nothing holds the name now (`source_flags.drop_move`). So is a source file deleted since,
    with nothing at the new name: the deletion stays the user's own change. A move whose class is
    gone is dropped the same way. Then each applied move is committed (`commit`; a plan leaves the
    commit to the job that owes it, `planning.owed_paths`) and forgotten once nothing of it is
    left uncommitted: a path a commit has taken since the move was applied (`source_flags.landed`),
    and a digest the user has edited by hand since (`source_flags.still_owed`), are no longer owed,
    so a change the user makes there afterwards is theirs, and ends the record unowed. A record that
    names a file outside its own class is refused, in one line, and left for a fix.

    The caller says when it is safe to rewrite a class's files: no job runs in it. Takes the repo
    lock, so the flows that call it from under that lock are unaffected.
    """
    root = Path(root)
    failures: list[tuple[str, str]] = []
    with repo_lock(root):
        for record in source_flags.pending_moves(root, course):
            label = record.get("old") or record.get("digest") or str(record.get("course"))
            try:
                _recover_one(root, record, commit, runner)
            except (*LECTURE_COMMAND_ERRORS, KeyError, TypeError, ValueError) as error:
                # Also a record that is not one of this version's (a missing field) or a file that
                # is not what it was (not UTF-8): reported in a line, the move left for a fix.
                failures.append((label, f"Couldn't finish an earlier change to {label}: {_oneline(error)}"))
    return failures


def _is_inside_class(root: Path, course: str, rel: str) -> bool:
    """True when `rel` (a path from the library root) is a file or folder under the class `course`:
    not the class folder itself, not a `..` that climbs out of it."""
    base = os.path.abspath(root / course)
    target = os.path.abspath(root / rel)
    try:
        return target != base and os.path.commonpath([base, target]) == base
    except ValueError:  # another drive
        return False


def _check_record_paths(root: Path, record: dict) -> None:
    """Refuse, in one line, a record that names anything but its own class's files.

    The journal is a file on disk like any other, and anyone can edit it: a path in it that leaves
    the library, or that is another class's, is refused, never moved, written or committed. A class
    is one plain folder of the library; its record's source files, its digest and the paths it
    commits are inside that folder. The one exception is the library's `.arbor/courses.json`, which
    only Rename lecture writes (the title it pins), among its `paths`."""
    course = record["course"]
    if not (isinstance(course, str) and _is_plain_relative(course) and "/" not in course):
        raise ValueError(f"a class that is not a folder of the library: {course!r}")
    shared = {COURSES_REL.as_posix()} if record.get("kind") == "rename" else set()
    named = (record.get("old"), record.get("new"), *(rel for rel in record.get("paths", []) if str(rel) not in shared))
    for rel in named:
        if rel is None:
            continue
        if not is_inside_library(root, str(rel)):
            raise ValueError(f"a path outside the library: {rel}")
        if not _is_inside_class(root, course, str(rel)):
            raise ValueError(f"a path outside its class: {rel}")
    digest = record.get("digest")
    if digest is not None and not is_inside_library(root / course, str(digest)):
        # The digest is the one file a record rewrites in place; it is the class's own, never
        # another class's or one outside the library.
        raise ValueError(f"a digest outside its class: {digest}")
    if digest is not None and not (isinstance(digest, str) and _DIGEST_KEY_RE.match(digest)):
        raise ValueError(f"a digest that is not a lecture's: {digest}")
    # A record commits only what its own move changes: never a user's file it happens to name.
    owned = record_owned_paths(record)
    for rel in record.get("paths", []):
        if str(rel) not in owned:
            raise ValueError(f"a path that is not the move's own: {rel}")


def record_owned_paths(record: dict) -> set[str]:
    """The paths a journaled move can change: its source's old and new names, its class's
    manifest, its digest and, for Rename lecture, the library's `.arbor/courses.json`."""
    course = record["course"]
    owned = {f"{course}/{CourseManifest.FILENAME}"}
    owned.update(str(rel) for rel in (record.get("old"), record.get("new")) if rel is not None)
    if record.get("digest") is not None:
        owned.add(f"{course}/{record['digest']}")
    if record.get("kind") == "rename":
        owned.add(COURSES_REL.as_posix())
    return owned


def check_record(root: Path, record: dict) -> bool:
    """Whether a journal record names only its own class's files and its move's own paths (the
    check every reader of a record makes before acting on it)."""
    try:
        _check_record_paths(root, record)
    except (KeyError, TypeError, ValueError, AttributeError):
        return False
    return True


def _recover_one(root: Path, record: dict, commit: bool, runner) -> None:
    move_id = record["id"]
    _check_record_paths(root, record)
    in_work_tree = _is_git_work_tree(root, runner)
    if record.get("phase") != "applied":
        if not (root / record["course"]).is_dir():
            source_flags.drop_move(root, move_id)  # its class is gone
            return
        try:
            _apply_move(root, record, [])
        except _NotMoved:
            source_flags.drop_move(root, move_id)  # the file never moved: nothing was done
            return
        source_flags.set_move_phase(root, move_id, "applied", **_applied_head(root, runner, in_work_tree))
    paths = [Path(p) for p in record.get("paths", [])]
    owed: list[Path] = []
    if in_work_tree:
        if commit:
            # A worker killed between `git add` and `git commit` left the move staged, and `git add`
            # refuses the path of a deletion that is already staged: back to plain working-tree
            # changes. A plan that leaves the commit to a job leaves the index alone too.
            _unstage(root, paths, runner)
        # A path a commit has taken since the move was applied (the job's, which owes it without
        # ending the record), and a digest the user has edited by hand since, are not the move's:
        # a change there is the user's own.
        owed = [
            p
            for p in paths
            if path_has_pending_changes(root, p, runner=runner)
            and source_flags.still_owed(root, record, p.as_posix(), runner)
        ]
    if not owed:
        source_flags.end_move(root, move_id)
        return
    if not commit:
        return
    try:
        commit_batch(root, owed, record["message"], runner=runner)
    except GitStateError as error:
        _unstage(root, paths, runner)
        raise LectureRenameError(
            f"Couldn't commit {record.get('what', 'the move')} an earlier run left uncommitted. {error}"
        ) from error
    source_flags.end_move(root, move_id)
    _reindex(root, record["course"])


def _finish_earlier_moves(root: Path, course: str, runner) -> None:
    """Before a flow starts its own move in `course`: finish what a killed worker left there, or
    refuse in one line and change nothing."""
    failures = recover_moves(root, course=course, runner=runner)
    if failures:
        raise LectureRenameError(" ".join(line for _, line in failures))


def rename_lecture(
    root: Path,
    course: str,
    digest: str,
    title: str,
    *,
    rename_source: bool = True,
    runner=subprocess.run,
) -> dict[str, Any]:
    root = Path(root)
    _validate_path_component(course, "course name")
    key = digest_key(course, digest)
    new_title = normalize_title(title)
    assert_can_write(root, runner)

    course_dir = root / course
    digest_abs = course_dir / key
    # The library's git lock is held from the job check to the end of the move (I5, as for
    # `apply_auto_names` and `split_source`): a job starts under it, so none can start between
    # the check and the commit, and no other committer sees the move half done. The meta lock
    # comes first, the order every other holder of both takes them in.
    with _COURSE_META_LOCK, repo_lock(root):
        if jobs_running(root):
            # A running Update saves its in-memory manifest when it ends, which would put the
            # old source name back and make the renamed file look new.
            raise LectureRenameError("A job is running in this library. Rename the lecture when it finishes.")
        _finish_earlier_moves(root, course, runner)
        if not digest_abs.is_file():
            raise LectureRenameError(f"Lecture not found: {course}/{key}")

        manifest = _load_course_manifest(course_dir, course)
        records = [r for r in manifest.records() if r.get("digest_file") == key]
        source_rel = records[-1].get("source_path") if records else None
        if isinstance(source_rel, str) and source_rel and not is_inside_library(root, source_rel):
            raise LectureRenameError(_NOT_INSIDE)

        # Plan the source move. Skip it, keeping the title change, when the file is gone
        # (deleted after digest), when other lectures came from the same file, or when the
        # name would not change.
        source_new_rel: str | None = None
        if rename_source and isinstance(source_rel, str) and source_rel:
            source_abs = root / source_rel
            sharing = {
                r.get("digest_file")
                for r in manifest.records()
                if r.get("source_path") == source_rel
            }
            new_name = source_file_name(new_title, source_abs.name)
            if source_abs.is_file() and sharing == {key} and new_name and new_name != source_abs.name:
                candidate_rel = Path(source_rel).with_name(new_name).as_posix()
                # A deleted source's path is as taken as a file on disk: two sources must never
                # share a path (D10, Q50), compared without regard to case (D16).
                others = {p.casefold() for p in manifest.source_paths() if p != source_rel}
                if _other_file_named(source_abs.parent, new_name, source_abs) or (
                    candidate_rel.casefold() in others
                ):
                    raise LectureRenameError(
                        f'A file named "{new_name}" is already in that folder. Pick another title.'
                    )
                source_new_rel = candidate_rel

        # What can fail for reasons of the files as they are (a damaged courses file, a digest that
        # isn't UTF-8) fails here, before the first step.
        _read_full_document(_courses_path(root))
        set_markdown_title(digest_abs.read_bytes().decode("utf-8"), new_title)

        course_path = Path(course)
        paths = [course_path / key, COURSES_REL, course_path / CourseManifest.FILENAME]
        if source_new_rel is not None:
            paths += [Path(source_rel), Path(source_new_rel)]
        commit = _run_move(
            root,
            {
                "kind": "rename",
                "course": course,
                "old": source_rel if source_new_rel is not None else None,
                "new": source_new_rel,
                "digest": key,
                "title": new_title,
                "digest_sha": hash_file(digest_abs),
                "paths": [p.as_posix() for p in paths],
                "message": f"lecture: rename {course}/{key} to {new_title}",
                "what": "the rename",
            },
            runner,
        )

    _reindex(root, course)

    return {
        "digest": f"{course}/{key}",
        "title": new_title,
        "source_path": source_new_rel or source_rel,
        "source_renamed": source_new_rel is not None,
        "commit": commit,
        "warning": None,
    }


def title_override(root: Path, course: str, key: str) -> str | None:
    """The title a person gave `digests/x.md`, so a regenerated digest keeps it."""
    path = _courses_path(Path(root))
    if not path.is_file():
        return None
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    entry = doc.get("courses", {}).get(course) if isinstance(doc, dict) else None
    titles = entry.get("titles") if isinstance(entry, dict) else None
    value = titles.get(key) if isinstance(titles, dict) else None
    return value if isinstance(value, str) and value.strip() else None


# --- New names for a source: the auto-name after its title, and New lecture ------------------


def _digest_title(markdown: str) -> str | None:
    """The `# title` of a digest: its first heading, after leading page-marker comments."""
    for line in markdown.split("\n"):
        stripped = line.strip()
        if not stripped or stripped.startswith("<!--"):
            continue
        return stripped[2:].strip() or None if stripped.startswith("# ") else None
    return None


def _is_plain_relative(path: object) -> bool:
    """A path inside the library written plainly: `Bio/week 3/notes.pdf`, with no leading slash,
    no empty, `.` or `..` part."""
    return (
        isinstance(path, str)
        and bool(path)
        and "\0" not in path
        and not path.startswith("/")
        and all(part not in ("", ".", "..") for part in path.split("/"))
    )


def _free_source_path(
    root: Path,
    own_rel: str,
    wanted_name: str,
    taken: set[str],
    *,
    plain_first: bool,
) -> str | None:
    """The path, beside `own_rel`, where a source can take the name `wanted_name`: that name
    (`plain_first`) or the first of `<name>-2.<ext>`, `<name>-3.<ext>`... that is free.

    A name is in use when a file by that name is on disk or the manifest names it as a source
    (`taken`), a source whose file was deleted after its digest included (RFC D10, Q50, Q65),
    compared without regard to case (D16). None when the source already has the name.
    """
    folder = PurePosixPath(own_rel).parent
    stem, suffix = Path(wanted_name).stem, Path(wanted_name).suffix
    try:
        on_disk = {name.casefold() for name in os.listdir(root / folder)}
    except OSError:
        on_disk = set()
    taken_folded = {path.casefold() for path in taken}
    names = (f"{stem}-{n}{suffix}" for n in count(2))  # endless: only ever iterated, never listed
    for name in chain([wanted_name], names) if plain_first else names:
        rel = (folder / name).as_posix()
        if rel.casefold() == own_rel.casefold():
            return None
        if name.casefold() not in on_disk and rel.casefold() not in taken_folded:
            return rel
    raise AssertionError("unreachable")  # pragma: no cover - `names` never runs out


def _reindex(root: Path, course: str) -> None:
    try:
        from arbor_worker.indexer import index_courses

        index_courses(root, [course])
    except Exception:  # noqa: BLE001 - the search index is a cache; the next update rebuilds it
        pass


class AutoNameIncomplete(LectureRenameError):
    """`apply_auto_names` could not name some flagged sources; it named the others.

    `moved` is what it renamed, `[{from, to}]`. `failures` is `[(source path, one-line reason)]`,
    each reason a whole sentence: those sources are exactly as they were, flag included, and the
    next idle tries them again.
    """

    def __init__(self, moved: list[dict[str, str]], failures: list[tuple[str, str]]) -> None:
        self.moved = moved
        self.failures = failures
        super().__init__("; ".join(line for _, line in failures))


def apply_auto_names(root: Path, *, runner=subprocess.run) -> list[dict[str, str]]:
    """Rename every `auto_name` source after its lecture's title (RFC D19, D22, I9).

    First finishes any move a killed worker left (`recover_moves`). Then, for each flagged source
    that has a lecture: the file moves to the name `source_file_name` gives the title, `-2`, `-3`
    and on when that name is on disk or in the manifest; its path in the manifest and its flags
    entry follow, and its `auto_name` flag is cleared in the same write; the move is committed as
    `lecture: name <path> after its title`. A commit that fails undoes the move, flag included,
    so the next idle retries. No title override is written, so the title stays the provider's and
    is still rewritten when the file grows (Q54), and the digest keeps its dated name (D7).

    The flag is cleared without a move when the file is gone (deleted after its digest), when
    the title makes no usable name (Q81), or when the source already has that name. It stays
    while the source has no lecture yet, and while the source is held back: a `different` file
    nobody chose to rebuild is the user's overwrite, left as it is, uncommitted (C134). A source with more than one lecture is named after the
    lecture whose first record comes first in the manifest (Q142; pinned by a test). Returns
    `[{from, to}]`, paths relative to the library root, for the sources moved. Does nothing while
    a job runs.

    Each flagged source is handled on its own: one that fails (an unreadable class manifest, the
    commit, the flags lock, the file system) is left exactly as it was, flag included, and the
    pass goes on. Once the pass is through, the sources that failed are reported by raising
    `AutoNameIncomplete`, which also carries what was renamed. A move of an earlier run that
    could not be finished is reported there too.
    """
    root = Path(root)
    assert_can_write(root, runner)
    moved: list[dict[str, str]] = []
    failures: list[tuple[str, str]] = []
    with repo_lock(root):
        if jobs_running(root):
            return moved
        failures.extend(recover_moves(root, runner=runner))
        flagged = sorted(path for path, flags in source_flags.read_all(root).items() if flags.auto_name)
        for source_rel in flagged:
            try:
                result = _auto_name_source(root, source_rel, runner)
            except LECTURE_COMMAND_ERRORS as error:
                failures.append((source_rel, f"Couldn't name {source_rel} after its title: {_oneline(error)}"))
                continue
            if result is not None:
                moved.append(result)
    if failures:
        raise AutoNameIncomplete(moved, failures)
    return moved


def _held_back_by_jobs(root: Path, source_rel: str) -> bool:
    """Whether every job leaves this source alone: its file no longer matches its lecture and the
    user has not chosen to rebuild it (`planning.is_held_back`, D8, Q185).

    Such a file is the user's own uncommitted overwrite, waiting for their choice in the update
    review. Moving it would commit it as Arbor's `lecture: name ... after its title`, so it is
    left where it is, flag kept. A source that cannot be checked (an unreadable file or settings
    file) is reported as that source's failure, never moved."""
    from arbor_worker.planning import source_is_held_back
    from arbor_worker.settings import load_settings

    try:
        return source_is_held_back(root, source_rel, load_settings(root))
    except LECTURE_COMMAND_ERRORS:
        raise
    except Exception as error:  # a file PyMuPDF or python-pptx cannot open, a damaged settings file
        raise LectureRenameError(f"its file could not be checked ({_oneline(error)})") from error


def _auto_name_source(root: Path, source_rel: str, runner) -> dict[str, str] | None:
    parts = source_rel.split("/")
    if not _is_plain_relative(source_rel) or len(parts) < 2:
        return None
    course = parts[0]
    course_dir = root / course
    manifest = _load_course_manifest(course_dir, course)  # an unreadable class is reported (F101)
    digests: list[str] = []
    for rec in manifest.records():
        key = rec.get("digest_file")
        if (
            rec.get("source_path") == source_rel
            and isinstance(key, str)
            and _DIGEST_KEY_RE.match(key)
            and key not in digests
            and (course_dir / key).is_file()
        ):
            digests.append(key)
    if not digests:
        return None  # no lecture yet: the flag stays until there is a title to name it by
    file = root / source_rel
    if not file.is_file():
        source_flags.clear_flag(root, source_rel, "auto_name")  # deleted after its digest
        return None
    if _held_back_by_jobs(root, source_rel):
        return None  # the file is not the one the lecture was made from: nothing here is Arbor's
    try:
        title = _digest_title((course_dir / digests[0]).read_text(encoding="utf-8", errors="replace"))
    except OSError:
        return None
    new_name = source_file_name(title, file.name) if title else None
    new_rel = (
        _free_source_path(root, source_rel, new_name, manifest.source_paths(), plain_first=True)
        if new_name
        else None
    )
    if new_rel is None:
        source_flags.clear_flag(root, source_rel, "auto_name")
        return None

    _run_move(
        root,
        {
            "kind": "auto_name",
            "course": course,
            "old": source_rel,
            "new": new_rel,
            "flags_clear": ["auto_name"],
            "paths": [f"{course}/{CourseManifest.FILENAME}", source_rel, new_rel],
            "message": f"lecture: name {new_rel} after its title",
            "what": "the new name",
        },
        runner,
    )
    _reindex(root, course)
    return {"from": source_rel, "to": new_rel}


def split_source(root: Path, course: str, path: str, *, runner=subprocess.run) -> dict[str, str]:
    """New lecture: move a source to `<name>-2.<ext>` so the next update digests it as a new
    file, and flag it `auto_name` (RFC D8, I8, Q65, Q66).

    The manifest is not touched: the old lecture stays as a lecture whose source is gone. The
    new name counts up (`-3`, ...) past names on disk and source paths in the manifest. The
    source's flags entry moves with it. Commits the move as
    `lecture: keep <new path> as a new file`. Returns `{from, to}`, paths relative to the
    library root.

    `path` must be a source in that class's manifest with its file on disk, written plainly and
    inside the class folder; anything else is "Invalid path" and changes nothing. A commit that
    fails undoes the move, flags included, exactly. A worker killed before the commit leaves the
    move in the journal, and the next thing to run in the class finishes it (`recover_moves`).

    Whether a job runs is the caller's check (the desktop registers this command as a
    library-wide job), so it is not looked at here, as for `replace-lecture`.
    """
    root = Path(root)
    _validate_path_component(course, "course name")
    assert_can_write(root, runner)
    invalid = LectureRenameError("Invalid path")
    if not _is_plain_relative(path) or not path.startswith(f"{course}/") or not is_inside_library(root, path):
        raise invalid
    course_dir = root / course
    with repo_lock(root):
        _finish_earlier_moves(root, course, runner)
        manifest = _load_course_manifest(course_dir, course)
        named = manifest.source_paths()
        file = root / path
        if path not in named or not file.is_file():
            raise invalid
        new_rel = _free_source_path(root, path, Path(path).name, named, plain_first=False)
        _run_move(
            root,
            {
                "kind": "split",
                "course": course,
                "old": path,
                "new": new_rel,
                "flags_set": ["auto_name"],
                "paths": [path, new_rel],
                "message": f"lecture: keep {new_rel} as a new file",
                "what": "the move",
            },
            runner,
        )
    return {"from": path, "to": new_rel}
