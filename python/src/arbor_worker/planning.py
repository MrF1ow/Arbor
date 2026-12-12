from __future__ import annotations

import hashlib
import json
import os
import subprocess
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Any

from arbor_worker.alignment import AlignmentResult, AlignmentStatus, PageRange, align_fingerprints
from arbor_worker.course_manifest import CourseManifest, SourceFingerprintState
from arbor_worker.courses import IGNORED_DIR_NAMES, CourseSource, discover_sources
from arbor_worker.digest_update import merge_ranges
from arbor_worker.errors import PlanError
from arbor_worker.gitstate import git_command
from arbor_worker.hashing import hash_file
from arbor_worker.import_check import MIN_LENGTH_RATIO, ContentCheck, _check_stored, check_content
from arbor_worker.page_fingerprints import (
    PageFingerprintResult,
    fingerprint_source,
    uninformative_fingerprints,
)
from arbor_worker.part_notes import PARTS_ROOT, PartError, part_file
from arbor_worker.probe import count_pages
from arbor_worker.settings import WorkerSettings
from arbor_worker.source_flags import SourceFlags, pending_moves, read_all, read_flags, still_owed
from arbor_worker.sources import classify


@dataclass(frozen=True)
class PendingSource:
    path: str
    course: str
    source_type: str
    page_count: int
    suggested_ranges: list[PageRange]
    alignment_status: AlignmentStatus
    previously_digested: bool
    # Pages already digested from this exact file (same hash): a queued job whose
    # selection lies wholly inside them skips it (plan Q22). Not in plan_to_dict.
    digested_pages: frozenset[int] = frozenset()
    # How the file compares with what was digested (RFC I3, D8, D9): `same`, `contains_old` or
    # `different`; None only for a source no record names (a new source). A manifest from before
    # page fingerprints has a record and nothing to compare page by page: such a source is `same`
    # with the record's own hash and `different` otherwise, as the import check says (C125).
    content_status: str | None = None
    # The old pages are all there but an insert or delete moved them: the whole file is digested
    # again into the same lecture (D12).
    shifted: bool = False
    # Flags kept on this machine (source_flags.py): `rebuild` digests the whole file again;
    # `replace_pending` holds the source back until the user finishes a Replace.
    rebuild: bool = False
    replace_pending: bool = False
    # The lectures this source has: its distinct digest files that are on disk, as `replace-lecture`
    # and the import check count them (I3, Q116, Q146, Q161). 0 for a source no lecture holds.
    lecture_count: int = 0
    # The file's hash when the plan was taken: a job leaves the source alone when the file at its
    # turn has another (C126). Not in plan_to_dict.
    source_hash: str = ""


@dataclass(frozen=True)
class UpdatePlan:
    pending: list[PendingSource]
    # Courses whose notebook a cancel left unbuilt: Update rebuilds each one
    # even when no source changed (see CourseManifest.synthesis_pending).
    synthesis_pending: list[str] = field(default_factory=list)
    # Courses whose saved work git does not hold yet: a job that was killed, or whose commit
    # failed, after it saved them (see owed_paths). Update commits it, with no provider call.
    commit_owed: list[str] = field(default_factory=list)
    # Sources found on disk whose digest is current: a queued job whose selection
    # an earlier job already digested drops them instead of failing (plan Q22).
    # Not part of plan_to_dict: only run_update reads it.
    current: list[str] = field(default_factory=list)


@dataclass(frozen=True)
class SelectedSource:
    path: str
    course: str
    source_type: str
    page_count: int
    ranges: list[PageRange]
    shifted: bool = False
    rebuild: bool = False
    replace_pending: bool = False
    # What `PendingSource.source_hash` was: the file the plan classified and chose ranges for.
    source_hash: str = ""
    # What `PendingSource.content_status` was: a job for an SSH worker digests a `different` file
    # with no `rebuild` flag, and the worker has to know it is another file (D23).
    content_status: str | None = None


@dataclass(frozen=True)
class _Assessment:
    ranges: list[PageRange]
    alignment: AlignmentStatus
    content_status: str | None = None
    shifted: bool = False


def build_plan(
    root: Path, settings: WorkerSettings, *, recover: bool = True, courses: list[str] | None = None
) -> UpdatePlan:
    """What an Update would do. First settles the moves a killed worker left half done (`recover`;
    RFC D19, Q68): a source file moved by Rename lecture, New lecture or the auto-name whose
    manifest or flags were not yet, read as it is, would be digested again as a second lecture.
    The steps are finished from the move's journal record, and the commit it owes is left to the job
    (`owed_paths`). A class whose move could not be finished is held out of the plan, none of its
    sources pending, until it can be. A caller that must not touch the library while a job runs in
    it passes `recover=False`: the class is held the same way. A job scoped to some classes
    (`courses`) recovers only theirs: another class's files are another job's to change."""
    root = Path(root)
    moves = pending_moves(root)
    if moves and recover:
        from arbor_worker.lecture_rename import recover_moves

        scoped = sorted({str(m.get("course")) for m in moves} & set(courses)) if courses else [None]
        for course in scoped:
            recover_moves(root, course=course, commit=False)
        moves = pending_moves(root)
    held = {move.get("course") for move in moves if move.get("phase") != "applied"}
    sources = discover_sources(
        root,
        cache_dir_name=settings.cache_dir_name,
        digests_dirname=settings.digests_dirname,
    )
    manifests: dict[str, CourseManifest] = {}
    pending: list[PendingSource] = []
    current: list[str] = []
    flags = read_all(root)

    for src in sources:
        course_rel = str(src.course_dir)
        if course_rel in held:
            continue
        manifest = manifests.get(course_rel)
        if manifest is None:
            manifest = CourseManifest.load(root / src.course_dir)
            manifests[course_rel] = manifest

        rel = str(src.path)
        item = _pending_source(root, settings, src, manifest, flags.get(rel, SourceFlags()))
        if item is None:
            current.append(rel)
        else:
            pending.append(item)

    notebook_owed, commit_owed = _classes_owing_work(root, settings)
    return UpdatePlan(
        pending=pending,
        synthesis_pending=notebook_owed,
        commit_owed=commit_owed,
        current=current,
    )


def _pending_source(
    root: Path,
    settings: WorkerSettings,
    src: CourseSource,
    manifest: CourseManifest,
    source_flags: SourceFlags,
) -> PendingSource | None:
    """What an Update would do with one source: its plan item, or None when it is current.

    The one place a source is classified, for `build_plan` and for `source_is_held_back`, so the
    two never disagree about what a file is."""
    rel = str(src.path)
    abs_path = root / src.path
    source_hash = hash_file(abs_path)
    # A source flagged `rebuild` is listed whatever its hash says: its whole file is digested
    # again (I1).
    if manifest.is_current(rel, source_hash) and not source_flags.rebuild:
        return None

    page_count = count_pages(abs_path, src.source_type)
    previous = manifest.latest_for(rel)
    assessed = _suggest_ranges(
        manifest,
        rel,
        abs_path,
        page_count,
        previous,
        settings,
        source_hash,
    )
    ranges = assessed.ranges
    digested_pages = _digested_pages(manifest, rel, source_hash, page_count)
    if source_flags.rebuild and page_count >= 1:
        ranges = [PageRange(1, page_count)]
        digested_pages = frozenset()  # a queued job must not skip it as already digested

    return PendingSource(
        path=rel,
        course=str(src.course_dir),
        source_type=src.source_type,
        page_count=page_count,
        suggested_ranges=ranges,
        alignment_status=assessed.alignment,
        previously_digested=previous is not None,
        digested_pages=digested_pages,
        content_status=assessed.content_status,
        shifted=assessed.shifted,
        rebuild=source_flags.rebuild,
        replace_pending=source_flags.replace_pending,
        lecture_count=len(_lectures_on_disk(manifest, rel)),
        source_hash=source_hash,
    )


def scope_plan(plan: UpdatePlan, courses: list[str]) -> UpdatePlan:
    """The part of a plan that belongs to the given classes.

    A job touches only its own classes: sources and owed notebooks of every other
    class drop out, so a running job never rebuilds a class another job is
    working on (plan Q14).
    """
    wanted = set(courses)
    return replace(
        plan,
        pending=[p for p in plan.pending if p.course in wanted],
        synthesis_pending=[c for c in plan.synthesis_pending if c in wanted],
        commit_owed=[c for c in plan.commit_owed if c in wanted],
        current=[c for c in plan.current if c.split("/", 1)[0] in wanted],
    )


def _classes_owing_work(root: Path, settings: WorkerSettings) -> tuple[list[str], list[str]]:
    """The classes with work and no file to digest: (notebook owed, commit owed).

    A notebook is owed by a course flagged synthesis_pending that still has a digest to build
    from. A commit is owed by a class whose saved lectures git does not hold (see owed_paths);
    a class that owes its notebook is visited anyway and commits what it owes with it.

    Found by scanning the course folders, not the sources: a course whose sources were deleted
    after digesting has none left to discover.
    """
    skip = IGNORED_DIR_NAMES | {settings.cache_dir_name, settings.digests_dirname}
    notebook_owed: list[str] = []
    commit_owed: list[str] = []
    for course in sorted(p for p in root.iterdir() if p.is_dir()):
        if course.name in skip or not (course / CourseManifest.FILENAME).is_file():
            continue
        try:
            manifest = CourseManifest.load(course)
            pending = manifest.synthesis_pending() and bool(manifest.read_digests())
            owes_commit = not pending and bool(
                owed_paths(
                    root,
                    course.name,
                    manifest,
                    with_sources=not settings.delete_sources_after_digest,
                )
            )
        except (OSError, ValueError, AttributeError, TypeError):
            # An unreadable manifest (e.g. merge-conflict markers) in a class with no
            # sources left must not break planning for the whole library.
            continue
        if pending:
            notebook_owed.append(course.name)
        elif owes_commit:
            commit_owed.append(course.name)
    return notebook_owed, commit_owed


def git_stdout(root: Path, args: list[str]) -> str | None:
    """stdout of a read-only git call, or None when git could not answer (no git, or it failed).

    The argv is gitstate's own `git_command`, so the call never takes the index lock a committer
    needs. gitstate's `_git` does the same but is that module's private runner, and this one
    is shared by the planner and the pipeline.

    Output is decoded as the filesystem decodes names (`surrogateescape`), so a file whose name
    is not UTF-8 (an old zip's latin-1 name) round-trips into a path instead of failing the job.
    """
    try:
        proc = subprocess.run(
            git_command(root, args),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="surrogateescape",
        )
    except OSError:
        return None
    return proc.stdout if proc.returncode == 0 else None


def owed_paths(
    root: Path,
    course_rel: str,
    manifest: CourseManifest,
    *,
    with_sources: bool,
    course_file: str | None = None,
) -> list[Path]:
    """Files the class's manifest names that git does not hold yet: a commit the class still owes.

    The manifest is saved after each source and the job commits once, at its end, so a job
    killed in between, or whose commit failed, leaves the saved lectures untracked: their
    digest, their part notes and their source. The next job that visits the class takes them
    along (and the plan lists the class when it has nothing else to do), or the committed
    manifest would name lectures whose files nobody else has.

    Taken, when git has never seen the file: a digest or part file the manifest names. Taken,
    when git tracks it and it has changed: a part file a lecture's entry lists, and a lecture's
    digest only while its hash is still the entry's `digest_sha` (Arbor wrote it, nobody has
    edited it since): a hand edit of a digest, even one the manifest names, stays the user's own
    uncommitted change. Also a source the manifest digested as it is now (`with_sources`), and a
    part file git tracks that is gone from disk (a part the lecture dropped).

    With `with_sources` off (`delete_sources_after_digest`) a source is never taken, but its
    deletion is: a tracked source gone from disk whose committed bytes are exactly a file the
    manifest's records digested (the same file as `hash_file` saw). That is what the setting makes
    of every digested source, and git still holds the file in history; a deleted source the
    manifest never digested, or whose committed bytes it did not digest (a newer file under the
    same name), stays the user's own uncommitted change. So does any deletion while the manifest
    is as HEAD holds it: then no job of Arbor's left work behind, and a source digested before the
    setting was turned on is one only the user deletes.

    Part files are Arbor's own: a changed part a lecture lists is taken with the class's next
    commit, hand edits included (they carry no hash to tell them apart).

    A move Arbor made and did not commit (Rename lecture, the auto-name after a lecture's title,
    New lecture) is owed whole, with either setting: every path its journal record lists, the new
    file, the old path's deletion, the manifest, and for Rename lecture the digest and the
    library's `.arbor/courses.json`, once the move is applied and git still sees one of them
    changed (see `_moves_owed`). Only a move Arbor journaled counts: a source the user deleted or
    renamed by hand stays the user's own change, whatever file is beside it.

    A manifest whose `synthesis_pending` was cleared since HEAD but is not committed is owed too:
    the job that built the class's notebook was killed, or its commit failed, after it saved the
    manifest (a notebook-only job has no other file to name the work).

    Never taken: a `*.md.tmp` leftover, a part no entry lists, a file in a merge conflict, a part
    staged and then gone (`AD`: no commit can hold it, and `git commit -- <path>` fails on it), or
    anything else the manifest does not name.

    The class notebook (`course_file`), when it has changed, goes with real work but is never
    work of its own: a hand edit of it alone is no commit owed.

    So does the class's `study/origins.json`, when git sees it modified and a digest is owed: a job
    that grew, edited, cut or shifted a lecture in place moves the lecture's thorough markers there
    as soon as the source is saved, long before it commits, so a job killed in between leaves the
    file changed beside the digest that made it. The next commit takes both: the grown digest never
    sits in a commit beside markers that name the old one. With no digest owed it is the study
    runs' file, which they commit themselves, and no commit is owed for it.
    """
    prefix = f"{course_rel}/"
    manifest_path = prefix + CourseManifest.FILENAME
    moves_owed = _moves_owed(root, course_rel)
    named = {prefix + rel for rel in manifest.digest_files()}
    listed_parts: set[str] = set()
    written_digests: dict[str, object] = {}  # a lecture's digest -> the sha its entry holds
    for digest_rel, entry in manifest.lectures().items():
        named.add(prefix + digest_rel)
        written_digests[prefix + digest_rel] = entry.get("digest_sha") if isinstance(entry, dict) else None
        for part in entry.get("parts", []) if isinstance(entry, dict) else []:
            try:
                start, end = part["start"], part["end"]
                if type(start) is int and type(end) is int:
                    listed_parts.add(prefix + part_file(digest_rel, start, end))
            except (PartError, KeyError, TypeError):
                continue
    named |= listed_parts
    digested: dict[str, set[str]] = {}  # a source the records digested -> the hashes it had
    for rec in manifest.records():
        if rec.get("source_path") and rec.get("source_hash"):
            digested.setdefault(rec["source_path"], set()).add(rec["source_hash"])
    if not named and not digested:
        return moves_owed  # the manifest names nothing: no need to ask git

    status = git_stdout(
        root, ["status", "--porcelain", "-z", "--untracked-files=all", "--no-renames", "--", course_rel]
    )
    if status is None:
        return moves_owed

    def is_arbors_digest(path: str) -> bool:
        if path not in written_digests:
            return False
        try:
            return hash_file(root / path) == written_digests[path]
        except OSError:
            return False

    owed: list[Path] = []
    deleted_sources: list[Path] = []  # owed only with work of Arbor's on the manifest
    notebook_changed: Path | None = None
    origins_changed: Path | None = None
    origins_path = f"{prefix}study/origins.json"
    manifest_changed = False
    manifest_dirty = False
    for line in status.split("\0"):
        if len(line) < 4:
            continue
        flags, path = line[:2], line[3:]
        if path.endswith(".md.tmp") or "U" in flags or flags in ("AA", "DD", "AD"):
            continue  # a leftover, a file in a merge conflict, or a staged add that is gone
        if course_file is not None and path == prefix + course_file:
            if "D" not in flags:
                notebook_changed = Path(path)
        elif path == origins_path:
            if "M" in flags:
                origins_changed = Path(path)
        elif path == manifest_path:
            manifest_changed = "D" not in flags and flags != "??"
            manifest_dirty = "D" not in flags
        elif "D" in flags:
            if path.startswith(f"{prefix}{PARTS_ROOT}/"):
                owed.append(Path(path))
            elif (
                not with_sources
                and path in digested
                and not os.path.lexists(root / path)
                and _committed_hash(root, path) in digested[path]
            ):
                deleted_sources.append(Path(path))
        elif path in named and (flags == "??" or path in listed_parts or is_arbors_digest(path)):
            owed.append(Path(path))
        elif with_sources and path in digested:
            try:
                if hash_file(root / path) in digested[path]:
                    owed.append(Path(path))
            except OSError:
                continue
    if manifest_dirty:
        owed.extend(deleted_sources)
    owed = list(dict.fromkeys([*owed, *moves_owed]))
    if (
        not owed
        and manifest_changed
        and not manifest.synthesis_pending()
        and _committed_notebook_owed(root, manifest_path)
    ):
        owed.append(Path(manifest_path))
    if owed and notebook_changed is not None:
        owed.append(notebook_changed)
    if origins_changed is not None and any(path.as_posix() in written_digests for path in owed):
        owed.append(origins_changed)
    return owed


def _moves_owed(root: Path, course_rel: str) -> list[Path]:
    """The paths of this class's applied moves that git still sees changed: a worker was killed,
    or its commit failed, after it made the move and before it committed it. A move not yet
    applied is not owed (its files are half moved: `build_plan` holds the class out of the plan
    until the move is finished), and one whose paths are all committed is owed nothing."""
    from arbor_worker.lecture_rename import check_record

    manifest_path = f"{course_rel}/{CourseManifest.FILENAME}"  # every caller commits it with the owed paths
    # A record that names another class's file, or a file that is not its move's own (a hand-edited
    # journal), owes nothing: recovery refuses it, and a job must not commit what it names either.
    moves = [
        move
        for move in pending_moves(root, course_rel)
        if move.get("phase") == "applied" and check_record(root, move)
    ]
    paths = [
        path
        for move in moves
        for path in move.get("paths", [])
        if isinstance(path, str) and path != manifest_path
    ]
    if not paths:
        return []
    status = git_stdout(
        root, ["status", "--porcelain", "-z", "--untracked-files=all", "--no-renames", "--", *paths]
    )
    if status is None:
        return []
    changed = {line[3:] for line in status.split("\0") if len(line) >= 4}
    # A path a commit has taken since its move was applied is not owed by the move's record any
    # more, whatever git shows changed there now: that is the user's own change (a job commits the
    # paths of a move it recovered and nothing ends the record then). Nor is a digest the user
    # edited by hand since the move made it (`still_owed`).
    owed = {
        path
        for move in moves
        for path in move.get("paths", [])
        if isinstance(path, str)
        and path != manifest_path
        and path in changed
        and still_owed(root, move, path)
    }
    return [Path(path) for path in dict.fromkeys(paths) if path in owed]


def _committed_hash(root: Path, rel: str) -> str | None:
    """The sha256 of the file as HEAD holds it (the digest `hash_file` gives the same bytes); None
    when HEAD holds no such file or git could not answer. Streamed: a source can be large."""
    try:
        with subprocess.Popen(
            git_command(root, ["show", f"HEAD:{rel}"]), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL
        ) as proc:
            digest = hashlib.sha256()
            for chunk in iter(lambda: proc.stdout.read(1 << 20), b""):
                digest.update(chunk)
            if proc.wait() != 0:
                return None
    except OSError:
        return None
    return digest.hexdigest()


def _committed_notebook_owed(root: Path, manifest_rel: str) -> bool:
    """Whether the manifest HEAD holds still flagged its class's notebook as owed."""
    text = git_stdout(root, ["show", f"HEAD:{manifest_rel}"])
    if text is None:
        return False
    try:
        data = json.loads(text)
    except ValueError:
        return False
    return isinstance(data, dict) and bool(data.get("synthesis_pending"))


def plan_to_dict(plan: UpdatePlan) -> dict:
    """Serialize a plan for CLI/desktop JSON.

    Each pending item includes ``suggested_ranges`` as ``[start, end]`` pairs
    (1-based, inclusive) and ``alignment_status`` (``clean_append``,
    ``changed``, ``ambiguous``, or ``identical``). Empty ``suggested_ranges``
    with ``changed`` is truncation/delete-only — not a full-file ingest hint; with
    ``identical`` it is a re-saved file whose pages all match (nothing to digest).
    Blank/empty selection ranges still mean ingest-all except for that case.
    ``synthesis_pending`` names the courses with work and no file to review: a notebook a
    cancel left unbuilt, or a commit a killed job left owed (those are only committed, with no
    provider call). Update runs them even when ``pending`` is empty. The app starts an update
    for exactly the classes this key lists, so the one key carries both.
    """
    return {
        "synthesis_pending": sorted({*plan.synthesis_pending, *plan.commit_owed}),
        "pending": [
            {
                "path": p.path,
                "course": p.course,
                "source_type": p.source_type,
                "page_count": p.page_count,
                "suggested_ranges": [[r.start, r.end] for r in p.suggested_ranges],
                "alignment_status": p.alignment_status,
                "previously_digested": p.previously_digested,
                "content_status": p.content_status,
                "shifted": p.shifted,
                "rebuild": p.rebuild,
                "replace_pending": p.replace_pending,
                "lecture_count": p.lecture_count,
            }
            for p in plan.pending
        ]
    }


def drop_already_digested(
    plan: UpdatePlan,
    selections: dict[str, list[PageRange] | None],
) -> tuple[dict[str, list[PageRange] | None], list[str]]:
    """Split off the selections an earlier job already finished.

    A job that queued behind another may find its work done by the time it runs.
    A selected file whose digest is current is dropped, and so is a pending file
    whose every selected range lies in pages already digested from this exact
    file. Those paths are returned (sorted) beside the selections that remain; a
    file that is neither pending nor current stays in the selections so
    apply_selections still rejects it as unknown (plan Q22).
    """
    pending = {p.path: p for p in plan.pending}
    digested: list[str] = []
    remaining: dict[str, list[PageRange] | None] = {}
    for path, ranges in selections.items():
        source = pending.get(path)
        if source is None:
            finished = path in plan.current
        else:
            finished = bool(ranges) and all(
                _in_pages(r, source.digested_pages) for r in ranges
            )
        if finished:
            digested.append(path)
        else:
            remaining[path] = ranges
    return remaining, sorted(digested)


def is_held_back(item: PendingSource) -> bool:
    """Whether a job never digests this pending source on its own: a `different` file with no
    `rebuild` flag. The one rule `held_back_paths` and `source_is_held_back` share."""
    return item.content_status == "different" and not item.rebuild


def held_back_paths(plan: UpdatePlan) -> frozenset[str]:
    """The pending sources a job never digests on its own: a `different` file with no `rebuild` flag.

    A file overwritten in place whose content no longer matches its lecture waits in the update
    review for the user's choice (D8, Outcome 8): New lecture, or Replace (which sets `rebuild`).
    The hold-back is the worker's, whatever a job's selections say, so a review's Confirm that
    sends every pending item, a selection made while the file still read `contains_old`, and a
    folder-watch job with no selections all leave it alone (Q162, Q179, Q185). The source stays
    pending, with no event and no error (Q190). A pure cut that keeps at least half the old pages
    is never `different` here (`_checked_content`, Q195, Q200), and a source flagged `rebuild` is
    the user's choice already. A job for an SSH worker holds nothing back (Q188): `run_update`
    doesn't ask this then.
    """
    return frozenset(p.path for p in plan.pending if is_held_back(p))


def source_is_held_back(root: Path, source_rel: str, settings: WorkerSettings) -> bool:
    """Whether a job would hold this one source back, as `held_back_paths` says for a plan.

    For the flows that act on a single source outside a job (the idle auto-name): planning just
    this source, not the library, so a class whose other files or manifest are unreadable doesn't
    matter. A source that is current, flagged for a rebuild, or not one a job reads is not held
    back. Raises what reading the file or the class's manifest raises."""
    rel_path = Path(source_rel)
    source_type = classify(rel_path)
    if source_type is None or len(rel_path.parts) < 2:
        return False
    course_dir = Path(rel_path.parts[0])
    item = _pending_source(
        Path(root),
        settings,
        CourseSource(path=rel_path, course_dir=course_dir, source_type=source_type),
        CourseManifest.load(Path(root) / course_dir),
        read_flags(Path(root), source_rel),
    )
    return item is not None and is_held_back(item)


def _in_pages(page_range: PageRange, pages: frozenset[int]) -> bool:
    # A reversed range is no range: leave it for apply_selections to reject.
    return page_range.start <= page_range.end and all(
        page in pages for page in range(page_range.start, page_range.end + 1)
    )


def _digested_pages(
    manifest: CourseManifest,
    rel: str,
    source_hash: str,
    page_count: int,
) -> frozenset[int]:
    """The pages digested from this exact file; none when the file has changed since."""
    stored = manifest.get_source(rel)
    if stored is None or stored.source_hash != source_hash:
        return frozenset()
    return frozenset(
        page
        for page, fingerprint in enumerate(stored.page_fingerprints[:page_count], start=1)
        if fingerprint
    )


def apply_selections(
    plan: UpdatePlan,
    selections: dict[str, list[PageRange] | None],
) -> list[SelectedSource]:
    by_path = {p.path: p for p in plan.pending}
    unknown = sorted(set(selections) - set(by_path))
    if unknown:
        raise PlanError(f"Unknown source(s) in selection: {', '.join(unknown)}")

    chosen = [p for p in plan.pending if not selections or p.path in selections]
    out: list[SelectedSource] = []
    for p in chosen:
        requested = selections.get(p.path)
        ranges = _effective_ranges(p, requested)
        _validate_ranges(p.path, ranges, p.page_count)
        # One source is one lecture, and a page can be in one part only: ranges that share a
        # page are one run, and the runs are in page order.
        ranges = merge_ranges(ranges)
        out.append(
            SelectedSource(
                path=p.path,
                course=p.course,
                source_type=p.source_type,
                page_count=p.page_count,
                ranges=ranges,
                shifted=p.shifted,
                rebuild=p.rebuild,
                replace_pending=p.replace_pending,
                source_hash=p.source_hash,
                content_status=p.content_status,
            )
        )
    return out


def _suggest_ranges(
    manifest: CourseManifest,
    rel: str,
    abs_path: Path,
    page_count: int,
    previous: dict | None,
    settings: WorkerSettings,
    source_hash: str,
) -> _Assessment:
    stored = manifest.get_source(rel)
    if stored is not None and stored.page_fingerprints:
        if stored.source_hash == source_hash:
            uncovered = _uncovered_ranges(stored.page_fingerprints, page_count)
            if uncovered:
                return _Assessment(uncovered, "changed", "same")
        current = fingerprint_source(abs_path, settings)
        result = _align_digested(stored.page_fingerprints, current.fingerprints)
        # The content check runs for each source whose hash differs (D8): an insert or a delete
        # that moved the digested pages makes the digest a whole-file rebuild (D12). It reads the
        # digested pages of the lectures whose digest file is on disk (`_only_live_pages`).
        counted = _only_live_pages(stored, _live_pages(manifest, rel))
        check = _checked_content(
            counted,
            check_content(counted, source_hash, lambda: current, lambda: page_count),
            current,
        )
        ranges = result.suggested_ranges
        if check.shifted and page_count >= 1:
            ranges = [PageRange(1, page_count)]
        return _Assessment(ranges, result.status, check.status, check.shifted)

    # A `sources` entry with nothing fingerprinted has nothing to compare, so the file is
    # `different`; only a source no record names has no status (I3, Q131).
    status = None
    if stored is not None:
        nothing = PageFingerprintResult(stored.fingerprint_kind, [])
        status = check_content(stored, source_hash, lambda: nothing, lambda: page_count).status
    elif previous is not None:
        # Records and no `sources` entry: a manifest from before page fingerprints. The import
        # check compares such a source by its latest record's hash and page count (C35), and the
        # plan asks that same check, so the two never disagree about an overwrite in place: the
        # record's own hash is `same`, any other file `different` (C125).
        checked: dict[str, Any] = {}
        _check_stored(checked, manifest, rel, abs_path, settings)
        status = checked["status"]
    if previous is not None and page_count > int(previous["page_count"]):
        return _Assessment(
            [PageRange(int(previous["page_count"]) + 1, page_count)], "clean_append", status
        )
    return _Assessment([], "ambiguous", status)


def _lectures_on_disk(manifest: CourseManifest, rel: str) -> list[str]:
    """The source's lectures: each distinct digest file its records name, once, when it is on disk.

    The one count of lectures: `lecture_count`, the content check (`_live_pages`) and the worker
    (`digest_update.live_lectures`) all take a lecture whose digest file is gone as no lecture
    (Q146, Q161, Q180). In the order their first records come in the manifest.
    """
    files: list[str] = []
    for rec in manifest.records():
        digest_file = rec.get("digest_file")
        if rec.get("source_path") == rel and digest_file and str(digest_file) not in files:
            files.append(str(digest_file))
    return [f for f in files if (manifest.course_dir / f).is_file()]


def _live_pages(manifest: CourseManifest, rel: str) -> set[int] | None:
    """The pages held by the source's lectures whose digest file is on disk, as its records name them.

    `None` when every lecture of the source has its file, or none has: then every digested page
    counts. A lecture whose digest file is gone beside one that has its file counts as deleted
    (Q161, Q180), as the worker counts it (`digest_update.live_lectures`), so its pages are no
    "digested page left" for the content check (Q198).
    """
    by_file: dict[str, set[int]] = {}
    for rec in manifest.records():
        if rec.get("source_path") != rel or not rec.get("digest_file"):
            continue
        try:
            pages = range(int(rec["start_page"]), int(rec["end_page"]) + 1)
        except (KeyError, TypeError, ValueError):
            continue
        by_file.setdefault(str(rec["digest_file"]), set()).update(pages)
    on_disk = set(_lectures_on_disk(manifest, rel))
    present = {f for f in by_file if f in on_disk}
    if not present or len(present) == len(by_file):
        return None
    return {page for f in present for page in by_file[f]}


def _only_live_pages(
    stored: SourceFingerprintState, live_pages: set[int] | None
) -> SourceFingerprintState:
    """The stored entry with the pages of a lecture whose digest file is gone counted as never digested.

    A page nobody digested counts for or against nothing in the content check (Q61), so the
    status of a source whose lecture was deleted is read from the lectures that are left, on
    every path of the check, not only for a pure cut (Q161, Q180, Q198). `live_pages` is
    `_live_pages`: `None` leaves the entry as it is.
    """
    if live_pages is None:
        return stored
    return replace(
        stored,
        page_fingerprints=[
            fp if page in live_pages else ""
            for page, fp in enumerate(stored.page_fingerprints, start=1)
        ],
    )


def _checked_content(
    stored: SourceFingerprintState,
    check: ContentCheck,
    current: PageFingerprintResult,
) -> ContentCheck:
    """The content check of a plan item (I3): D9's, except that a pure cut reads `contains_old`.

    A cut that only lost pages from its end holds every digested page it still has, as it was
    (`_is_a_pure_cut`), so it reads `contains_old` when it passes D9's floors: at least half the old
    page count and one digested page left whose fingerprint says something (Q195, Q200). The file
    is judged as a whole, not lecture by lecture: a lecture with no page left doesn't make the
    cut something else. This is the plan item's rule only; the import dialog keeps the 0.8
    match test of `check_content`, so a 14-page file cut to 10 is `different` when it is
    uploaded again and an ordinary update row when it was cut in place (Q208). `stored` is read
    as `_only_live_pages` leaves it, so the page left is a page of a lecture that has its digest file.
    """
    if check.status != "different" or check.shifted:
        return check
    old = list(stored.page_fingerprints)[: stored.page_count]
    new = current.fingerprints
    if current.kind != stored.fingerprint_kind or not _is_a_pure_cut(old, new):
        return check
    if len(new) < stored.page_count * MIN_LENGTH_RATIO:
        return check
    say_nothing = uninformative_fingerprints(stored.fingerprint_kind, old)
    if not any(fp and fp not in say_nothing for fp in old[: len(new)]):
        return check
    return replace(check, status="contains_old")


def _align_digested(stored: list[str], current: list[str]) -> AlignmentResult:
    """The new file's pages against the stored ones, comparing only pages that were digested (D9).

    A stored `""` is a page nobody digested, which counts for or against nothing. `align_fingerprints`
    counts it as a page that is gone, so a file digested on under 0.8 of its pages came out
    `ambiguous` whatever changed, and the job digested the whole file again. Here:
    - a pure cut is a delete-only plan: only the parts past the new end go (Q87);
    - the digested pages are aligned with the new file on their own; what is offered is a digested
      page that no longer matches (a patch) and a page past the old end (an extend, D12). A page
      the old file had and nobody digested is not offered because the file changed: it is
      offered the way it always is (`_uncovered_ranges`), once the file is current;
    - a file whose pages all match, only its bytes changed (new metadata, a re-export), has nothing
      to digest.
    """
    if _is_a_pure_cut(stored, current):
        # Every page left is one the lecture holds, in place. The alignment calls a cut to
        # under 0.8 of the pages "ambiguous", which would offer the whole file again.
        return AlignmentResult("changed", [], 1.0)
    digested = [fp for fp in stored if fp]
    if not digested or len(digested) == len(stored):
        return align_fingerprints(stored, current)
    result = align_fingerprints(digested, current)
    if result.status == "ambiguous":
        return result
    old_end = len(stored)
    pages = [
        page
        for r in result.suggested_ranges
        for page in range(r.start, r.end + 1)
        if page > old_end or stored[page - 1]
    ]
    ranges = _page_runs(pages)
    # An append is clean only when what is left to digest begins past the old end.
    status = result.status
    if status == "clean_append" and (not ranges or ranges[0].start <= old_end):
        status = "changed"
    return AlignmentResult(status, ranges, result.matched_fraction)


def _is_a_pure_cut(stored: list[str], current: list[str]) -> bool:
    """Whether the file only lost pages from its end: every digested page left is as it was.

    Only digested pages are compared, as the content check does (D9): a stored `""` is a page
    nobody digested, which counts for or against nothing, so a cut of a partly digested file is
    a pure cut too. At least one digested page must be left, or nothing of the lecture stays.
    """
    if not 0 < len(current) < len(stored):
        return False
    kept = [(old, new) for old, new in zip(stored, current) if old]
    return bool(kept) and all(old == new for old, new in kept)


def _uncovered_ranges(fingerprints: list[str], page_count: int) -> list[PageRange]:
    fps = list(fingerprints) + [""] * max(0, page_count - len(fingerprints))
    return _page_runs([i + 1 for i, fp in enumerate(fps[:page_count]) if not fp])


def _page_runs(pages: list[int]) -> list[PageRange]:
    """Pages in ascending order as the runs of consecutive pages they make."""
    ranges: list[PageRange] = []
    for page in pages:
        if ranges and page == ranges[-1].end + 1:
            ranges[-1] = PageRange(ranges[-1].start, page)
        else:
            ranges.append(PageRange(page, page))
    return ranges


def _delete_only_changed(pending: PendingSource) -> bool:
    """Whether nothing is to be digested: a cut, or a file whose pages all match, only re-saved.

    Only a source with a lecture can be settled this way: a file no lecture holds is digested
    whole (D8).
    """
    return (
        pending.previously_digested
        and pending.alignment_status in ("changed", "identical")
        and not pending.suggested_ranges
    )


def _effective_ranges(
    pending: PendingSource,
    requested: list[PageRange] | None,
) -> list[PageRange]:
    if requested:
        return list(requested)
    if _delete_only_changed(pending):
        return []
    if pending.suggested_ranges:
        return list(pending.suggested_ranges)
    if pending.page_count < 1:
        return []
    return [PageRange(1, pending.page_count)]


def _validate_ranges(path: str, ranges: list[PageRange], page_count: int) -> None:
    for r in ranges:
        if r.start < 1 or r.end > page_count or r.start > r.end:
            raise PlanError(
                f"{path}: range {r.start}-{r.end} out of range 1-{page_count}"
            )
