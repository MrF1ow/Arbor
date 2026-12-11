"""Part notes: the stored notes a lecture's digest is built from (RFC one-file-one-lecture, I2).

A *part* is one digested page range of a lecture: kind `digest` (a full digest from one
provider call, one block) or `chunk` (one chunk note; one that holds several blocks is the digest
of an older lecture with a block too short to be a part, kept as it is: a patch rewrites only the
block it touches). Parts live in the class folder at
`digests/parts/<digest stem>/p<start>-<end>.md`, listed in the manifest's `lectures` entry,
and the digest is always built from them, never from the previous digest (D2).

How a job uses this (P4/P6 call it inside a job, under the library's git lock):

    manifest = CourseManifest.load(course_dir)           # the pipeline's own manifest object
    staged = StagedParts(course_dir, digest_file, manifest)  # removes leftover *.md.tmp files
    staged.seed_from_digest()                            # a lecture with no usable parts (D11, Q52)
    staged.drop_parts(ranges); staged.write_part(...)    # in the order drop, patch, regenerate, extend
    markdown = build_digest(staged.parts(), provider=..., ...)   # then validate it
    write the digest file, title override included       # BEFORE commit (see below)
    changed = staged.commit(manifest, hash_file(digest)) # swap the new part files in, set the entry
    manifest.save()                                      # the pipeline saves its one manifest
    staged.finish()                                      # only now delete the dropped part files
    ...                                                  # commit `changed` (written + deleted paths;
                                                         # see commit() for a deleted path git never saw)

    # A later step of the same source fails or is cancelled, and the manifest is not saved yet
    # (the pipeline saves once, at the end): the per-source undo runs in THIS order:
    for staged in reversed(steps): staged.rollback()     # 1. the part files and the entry, last step first
    write the old digest bytes back                      # 2. only then the old digest
    manifest.restore(snapshot)                           # 3. the pipeline's own manifest undo

`StagedParts` reads the lecture's entry and records from the `manifest` it is given, never from
the file, and `commit` writes that same object. A job that changes one lecture in several steps
(a second selected range, say) makes one `StagedParts` per step, each given the job's manifest,
and finishes one before it opens the next: the second then sees what the first committed even
though the manifest is saved only once, at the end. Only one `StagedParts` per lecture at a
time: a new one removes the temp files of any other on the same lecture (the job's git lock
already keeps two jobs off one library). A job undoing several steps of one lecture calls
`rollback()` on them in reverse order, last step first.

`commit` replaces listed part files in place, so it keeps their old bytes: if a later step of
the same source fails or is cancelled, the per-source undo must call `rollback()`, which puts back
every part file `commit` swapped in or `finish` deleted, the lecture's manifest entry and the
manifest's `version` (`discard()` after `commit` is the same call). The ORDER matters while the
manifest is unsaved, so the saved entry is still the old one: `rollback()` first, the old digest
bytes back last. Until the old digest is back the digest on disk is the new one, which the old
saved entry's `digest_sha` doesn't match: stale at every crash point, however many part files
are already old, so the next run reseeds from the new digest, whole. With the old digest back
first, that old entry matches again over whatever part files are still new: a mix. When the
manifest was saved after `commit` (a job that saves per source) the saved entry names the new
digest, so it is the other way round: old digest first (stale), then `rollback()`, then
`manifest.save()`; `rollback()` first would leave the new entry current over old part files.

Nothing reaches the part folder's real files, or the manifest, before `commit`: writes go to
`p<s>-<e>.md.tmp`, drops are only remembered. A cancel or a failed build calls `discard()` or
simply stops; the next `StagedParts` on the lecture removes the leftover temp files. If `commit`
itself raises (a disk error part way through the swap), call it again: it swaps in only the files
still waiting. Or undo it like a commit that succeeded: `rollback()` puts back every file it
swapped and the manifest entry, and then the old digest goes back (the order above).

The manifest entry and the digest file must agree. The entry's `digest_sha` is the hash of the
digest the parts were built into, and `read_parts` (and so every `StagedParts`) treats a lecture
whose digest file hashes differently as *stale*: no usable parts, so `seed_from_digest` stores
the digest on disk as the first part again (RFC I1, Q52). That is also what makes a crash safe,
because the part path is fixed (`p<start>-<end>.md`), so a rewrite of a listed range replaces the
listed file in place at `commit`, before the manifest is saved. `commit` therefore refuses a
`digest_sha` that is not the hash of the digest file on disk, which forces the digest to be
written first. Crash points, in order, and what the next run opens:
- before the digest file is written (staging, cancel): the old manifest, old parts and old digest;
  only temp files are new, and the next `StagedParts` removes them: the whole old lecture;
- after the digest is written, before `commit` ends or before `manifest.save()`: the saved entry
  still has the old `digest_sha`, which no longer matches the digest file, so the lecture is stale
  however many part files were swapped in place, and it reseeds from the new digest: the whole
  new lecture's digest, in one `digest` part (the old parts' files are removed by that run);
- after `manifest.save()`, before `finish()`: the entry has the new parts and the new sha, every
  part is on disk, the dropped files are unlisted leftovers: the whole new lecture.
Unlisted files are ignored by `read_parts` and overwritten by a later write of the same range;
a `p<start>-<end>.md` that the next commit's listing doesn't name at all (a range new to the run
that crashed) is deleted by that commit's `finish`, so none is left for good.
One case a hash can't tell apart: a rebuild whose digest is byte-identical to the old one.

A manifest entry that Arbor could not have written (a `file` other than the path built from its
range, an unknown kind, a bad range), that lists a file which is gone or not text, that lists a
part whose notes fail `validate_part` (no markers, markers for another range, too short: a hand
edit or a resolved sync conflict), or whose digest hash differs is *stale*: `read_parts` returns
no parts, and the next `seed_from_digest` stores the digest again. So is every lecture whose part folder, or
`digests/parts` above it, is a symlink or outside the class folder: nothing is read, deleted or
written through it, and `write_part` raises. A part path is only ever built here, never taken
from the manifest (Q37). A part file that exists but can't be read (EACCES, EIO) is an error
(PartError), not a stale entry, so readable siblings are never deleted over it.
"""

from __future__ import annotations

import os
import re
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Iterable, Literal, NamedTuple

from arbor_worker.course_manifest import CourseManifest
from arbor_worker.digest import (
    DigestError,
    build_synthesis_prompt,
    strip_preamble_before_heading,
    validate_chunk_digest,
    validate_digest,
)
from arbor_worker.hashing import hash_file
from arbor_worker.page_markers import (
    PageRange,
    covered_range,
    parse_page_markers,
    strip_page_markers,
)
from arbor_worker.provider.base import CliProvider, ProviderRequest

PartKind = Literal["digest", "chunk"]
_KINDS = ("digest", "chunk")

PARTS_ROOT = "digests/parts"
_TMP_SUFFIX = ".md.tmp"

# The same key shape lecture_rename and course_meta accept: no folder separator after
# `digests/`, so a key can never climb out of the class folder. Matched with `fullmatch`: a
# `$` would also accept a trailing newline.
_DIGEST_KEY_RE = re.compile(r"digests/[a-zA-Z0-9][a-zA-Z0-9._-]*\.md")
_PART_NAME_RE = re.compile(r"p\d+-\d+\.md")


class PartError(DigestError):
    pass


@dataclass(frozen=True)
class Part:
    start: int
    end: int
    file: str  # relative to the class folder
    kind: PartKind
    markdown: str


def _check_key(digest_file: str) -> str:
    if not isinstance(digest_file, str) or not _DIGEST_KEY_RE.fullmatch(digest_file):
        raise PartError(f"Invalid lecture: {digest_file!r}")
    return digest_file


def part_folder(digest_file: str) -> str:
    """`digests/parts/<stem>`, relative to the class folder."""
    _check_key(digest_file)
    return f"{PARTS_ROOT}/{Path(digest_file).stem}"


def part_file(digest_file: str, start: int, end: int) -> str:
    return f"{part_folder(digest_file)}/p{start}-{end}.md"


def _sound_item(digest_file: str, item: object) -> tuple[int, int, PartKind] | None:
    """(start, end, kind) of a manifest part item Arbor could have written, else None.

    Its `file` must be exactly the path `part_file` builds for the range, so a synced manifest
    can never point a read or a delete anywhere else (Q37).
    """
    if not isinstance(item, dict):
        return None
    start, end, kind = item.get("start"), item.get("end"), item.get("kind")
    if type(start) is not int or type(end) is not int or kind not in _KINDS:
        return None
    if start < 1 or end < start:
        return None
    if item.get("file") != part_file(digest_file, start, end):
        return None
    return start, end, kind


class _Before(NamedTuple):
    """What `rollback` puts back besides the part files: the lecture before its first commit."""

    entry: dict | None  # the manifest entry (None: the lecture had none)
    parts: list["Part"]
    listed: set[tuple[int, int]]
    version: object  # the manifest's `version` then (`_NO_VERSION`: the key was absent)


_NO_VERSION = object()


class _Entry(NamedTuple):
    parts: list["Part"]  # the whole lecture, or [] when it is stale
    listed: set[tuple[int, int]]  # every range the manifest entry names soundly
    problem: str | None  # why the part folder can't be used (a symlink, outside the class folder)


def _folder_problem(course_dir: Path, digest_file: str) -> str | None:
    """Why the lecture's part folder must not be used, else None.

    Every existing step of `digests/parts/<stem>` must be a real folder inside the class folder:
    a synced symlink would make reads, deletes and writes land outside it (Q37; the same guards
    as `_validate_commit_written_path` and `_dest_is_usable`).
    """
    root = course_dir.resolve()
    here = course_dir
    for name in part_folder(digest_file).split("/"):
        here = here / name
        shown = here.relative_to(course_dir).as_posix()
        if here.is_symlink():
            return f"{shown} is a symlink"
        if not here.exists():
            return None  # nothing below it exists either
        if root not in here.resolve().parents:
            return f"{shown} is outside the class folder"
        if not here.is_dir():
            return f"{shown} is not a folder"
    return None


def _digest_hash(course_dir: Path, digest_file: str) -> str | None:
    """Hash of the digest file as it is on disk; None when there is no such file.

    A digest file that is a symlink counts as no file: nothing is read through it.
    """
    if (course_dir / digest_file).is_symlink():
        return None
    try:
        return hash_file(course_dir / digest_file)
    except FileNotFoundError:
        return None
    except OSError as exc:
        raise PartError(f"Could not read {digest_file}: {exc}") from exc


def _overlaps(ranges: list[tuple[int, int]]) -> bool:
    """True when two of the ranges share a page (a repeated range counts)."""
    last_end = 0
    for start, end in sorted(ranges):
        if start <= last_end:
            return True
        last_end = end
    return False


def _read_entry(course_dir: Path, digest_file: str, manifest: CourseManifest) -> _Entry:
    """The lecture's parts and the ranges its manifest entry names, as `_Entry`.

    The entry comes from `manifest` as it is in memory (never from the file), so a job that has
    committed part notes but not yet saved its manifest still reads what it just committed.

    `parts` is the whole lecture or [] when the entry is stale (see the module docstring).
    `listed` still names the sound items of a stale entry, so replacing it removes their files,
    except when the part folder can't be used: then nothing in it is ours to remove.
    """
    problem = _folder_problem(course_dir, digest_file)
    entry = manifest.get_lecture(digest_file)
    items = entry.get("parts") if isinstance(entry, dict) else None
    if problem is not None or not isinstance(items, list):
        return _Entry([], set(), problem)
    sound = [_sound_item(digest_file, item) for item in items]
    listed = {(key[0], key[1]) for key in sound if key is not None}
    if any(key is None for key in sound):
        return _Entry([], listed, None)
    if _overlaps([(key[0], key[1]) for key in sound if key is not None]):
        return _Entry([], listed, None)  # `write_part` never lets two ranges share a page
    on_disk = _digest_hash(course_dir, digest_file)
    if on_disk is not None and entry.get("digest_sha") != on_disk:  # type: ignore[union-attr]
        return _Entry([], listed, None)  # the digest changed since these parts were built (Q52)
    parts: list[Part] = []
    for start, end, kind in sound:  # type: ignore[misc]  # no None left
        rel = part_file(digest_file, start, end)
        path = course_dir / rel
        if path.is_symlink():
            return _Entry([], listed, None)
        try:
            markdown = path.read_text()
        except (FileNotFoundError, UnicodeDecodeError):  # gone, or not text
            return _Entry([], listed, None)
        except OSError as exc:  # unreadable for now: never treat it as gone (F26)
            raise PartError(f"Could not read part note {rel}: {exc}") from exc
        try:
            validate_part(markdown, start, end, kind)
        except DigestError:  # edited by hand or a resolved sync conflict: reseed, don't fail every run
            return _Entry([], listed, None)
        parts.append(Part(start=start, end=end, file=rel, kind=kind, markdown=markdown))
    return _Entry(sorted(parts, key=lambda p: (p.start, p.end)), listed, None)


def read_parts(
    course_dir: Path, digest_file: str, manifest: CourseManifest | None = None
) -> list[Part]:
    """The lecture's parts in page order, as the manifest lists them; [] for a stale entry.

    The manifest alone decides: a part file it doesn't list (left by a crash) is ignored.
    Pass the job's in-memory `manifest` to read what it holds; without one the saved file is read.
    """
    _check_key(digest_file)
    course_dir = Path(course_dir)
    if manifest is None:
        manifest = CourseManifest.load(course_dir)
    return _read_entry(course_dir, digest_file, manifest).parts


def validate_part(markdown: str, start: int, end: int, kind: PartKind | None = None) -> None:
    """Raise DigestError unless the note's markers cover exactly pages start-end, with notes inside.

    A `digest` part is the whole digest when it is the lecture's only part, so it must be exactly
    one block (`validate_digest` wants one block from the first page to the last).
    """
    parsed = parse_page_markers(markdown)
    if parsed.status == "malformed":
        raise PartError(f"Part note has invalid arbor-pages markers: {parsed.reason}")
    if not parsed.spans:
        raise PartError(f"Part note for {start}-{end} is missing its arbor-pages markers")
    if kind == "digest" and len(parsed.spans) != 1:
        raise PartError(
            f"A digest part must be exactly one block for {start}-{end}, not {len(parsed.spans)}"
        )
    covered = covered_range(parsed.spans)
    if covered != PageRange(start, end):
        found = "with a gap" if covered is None else f"{covered.start}-{covered.end}"
        raise PartError(f"Part note arbor-pages markers cover {found}, not {start}-{end}")
    try:
        validate_chunk_digest("\n".join(span.body for span in parsed.spans))
    except DigestError as exc:
        raise PartError(f"Part note {start}-{end} is empty or too short") from exc


def _recorded_spans(digest_file: str, manifest: CourseManifest) -> list[tuple[int, int]]:
    """The page runs the manifest's records name for a digest that has no usable markers."""
    records = [r for r in manifest.records() if r.get("digest_file") == digest_file]
    if records:
        try:
            return [(int(r["start_page"]), int(r["end_page"])) for r in records]
        except (KeyError, TypeError, ValueError) as exc:  # a malformed record from a synced manifest
            raise PartError(f"{digest_file} has a malformed manifest record: {exc!r}") from exc
    raise PartError(f"Cannot tell which pages {digest_file} covers: no markers and no record")


def _one_block(pages: PageRange, body: str) -> str:
    return (
        f"<!-- arbor-pages:{pages.start}-{pages.end} -->\n{body}\n"
        f"<!-- /arbor-pages:{pages.start}-{pages.end} -->\n"
    )


def markerless_note(
    digest_file: str, markdown: str, spans: Iterable[tuple[int, int]]
) -> tuple[PageRange, str]:
    """The part note a digest with no usable markers is stored as, and the pages it holds.

    Its text goes in one block over the pages the records `spans` cover, the hull of runs that
    touch (D11). Raises PartError when it can't be stored: there is no record, the runs leave a
    gap (one block would hold pages nobody digested, C100), or the text is too short or empty to
    be a part note (Q214). The one place that says so: `seed_from_digest` stores exactly this,
    and the planner reads it before a job has opened the lecture.
    """
    runs = sorted(spans)
    if not runs:
        raise PartError(f"Cannot tell which pages {digest_file} covers: no markers and no record")
    reach = runs[0][1]
    for start, end in runs[1:]:
        if start > reach + 1:
            raise PartError(
                f"{digest_file} has no markers and its records leave pages {reach + 1}-{start - 1} "
                "out: one part over them all would hold pages nobody digested"
            )
        reach = max(reach, end)
    try:
        pages = PageRange(runs[0][0], reach)
    except ValueError as exc:  # a zero or reversed page from a synced manifest
        raise PartError(f"{digest_file} has a malformed manifest record: {exc!r}") from exc
    note = _one_block(pages, strip_page_markers(markdown).strip("\n"))
    validate_part(note, pages.start, pages.end, "digest")
    return pages, note


def seed_blocks(markdown: str) -> list[tuple[PageRange, str]] | None:
    """The part notes a digest with usable markers is stored as, `[(pages, notes)]` in page order.

    A digest of one block is one part, whole (a note above it stays). A digest of several blocks
    whose markers parse (touching ones from an older app's extend, or with a gap) is one part
    per block, each with its own range, so a later patch owns only its own block's pages.
    None when the markers are no use (none, unclosed, nested, overlapping): the digest is then
    wrapped as one block over its recorded range (`StagedParts.seed_from_digest`). A block too
    short to be a part note (a hand edit) can't stand alone: when the blocks touch, the digest as
    it is, title, notes and every block, is one part over all their pages (`seed_kind` calls it a
    `chunk`, for it holds several blocks), so a patch of one block rewrites that block only and
    the short notes stay as they are. Raises PartError when the blocks don't touch (joining them
    would claim pages nobody digested) or the whole digest is too short: nothing is stored then.

    The one place that says what seeding stores: `seed_from_digest` stores exactly this, and
    the planner reads the ranges from it before a job has opened the lecture.
    """
    parsed = parse_page_markers(markdown)
    if parsed.status != "ok" or not parsed.spans:
        return None
    if len(parsed.spans) == 1:
        pages = parsed.spans[0].page_range
        validate_part(markdown, pages.start, pages.end, "digest")
        return [(pages, markdown)]
    blocks = [
        (span.page_range, _one_block(span.page_range, span.body))
        for span in sorted(parsed.spans, key=lambda s: s.page_range.start)
    ]
    try:
        for pages, block in blocks:  # all valid before the first is staged
            validate_part(block, pages.start, pages.end, "digest")
    except PartError as short:
        ranges = [pages for pages, _ in blocks]
        if any(later.start != earlier.end + 1 for earlier, later in zip(ranges, ranges[1:])):
            raise short
        whole = PageRange(ranges[0].start, ranges[-1].end)
        validate_part(markdown, whole.start, whole.end, "chunk")
        return [(whole, markdown)]
    return blocks


def seed_kind(notes: str) -> PartKind:
    """The kind a seeded part is stored as: `digest` for one block, `chunk` for several."""
    return "digest" if len(parse_page_markers(notes).spans) == 1 else "chunk"


class StagedParts:
    """One lecture's part notes, edited in memory and on temp files, and swapped in by `commit`.

    `manifest` is the caller's own manifest object, the one `commit` writes and the pipeline
    saves: the lecture's entry and records are read from it, never from the file on disk.
    """

    def __init__(self, course_dir: Path, digest_file: str, manifest: CourseManifest):
        self.course_dir = Path(course_dir)
        self.digest_file = _check_key(digest_file)
        self._manifest = manifest
        self._folder = self.course_dir / part_folder(digest_file)
        entry = _read_entry(self.course_dir, digest_file, manifest)
        self._old, self._listed, self._problem = entry.parts, entry.listed, entry.problem
        self._parts: dict[tuple[int, int], Part] = {(p.start, p.end): p for p in self._old}
        self._staged: set[tuple[int, int]] = set()  # ranges with a temp file waiting
        self._swapped: list[str] = []  # part files `commit` has swapped in, until it completes
        self._to_delete: list[str] = []  # dropped part files `finish` deletes
        # What `commit` replaced, for `rollback`: each touched part file's bytes before the
        # first commit (None: it did not exist), and the lecture's entry and manifest then.
        self._backup: dict[str, bytes | None] = {}
        self._entry_before: _Before | None = None
        self.remove_leftovers()

    def remove_leftovers(self) -> None:
        """Delete `*.md.tmp` files an earlier, cancelled or crashed run left in the folder."""
        if self._problem is None and self._folder.is_dir():
            for tmp in self._folder.glob(f"*{_TMP_SUFFIX}"):
                if tmp.is_symlink() or tmp.is_file():  # a folder of that name is not ours
                    tmp.unlink(missing_ok=True)

    def parts(self) -> list[Part]:
        """The lecture as it will be after `commit`, in page order."""
        return sorted(self._parts.values(), key=lambda p: (p.start, p.end))

    def write_part(self, start: int, end: int, kind: PartKind, markdown: str) -> Part:
        if kind not in _KINDS:
            raise PartError(f"Unknown part kind: {kind!r}")
        try:
            PageRange(start, end)  # rejects a reversed or zero range
        except ValueError as exc:
            raise PartError(f"Invalid part range {start}-{end}: {exc}") from exc
        validate_part(markdown, start, end, kind)
        if self._problem is not None:
            raise PartError(f"Cannot store part notes for {self.digest_file}: {self._problem}")
        for other in self._parts.values():
            if (other.start, other.end) != (start, end) and not (
                other.end < start or end < other.start
            ):
                raise PartError(
                    f"Part {start}-{end} would overlap part {other.start}-{other.end}"
                )
        markdown = markdown if markdown.endswith("\n") else markdown + "\n"
        tmp = self._tmp_path(start, end)
        try:
            tmp.parent.mkdir(parents=True, exist_ok=True)
            tmp.write_text(markdown)
        except OSError as exc:
            raise PartError(f"Could not stage part note {start}-{end}: {exc}") from exc
        part = Part(
            start=start, end=end, file=part_file(self.digest_file, start, end), kind=kind,
            markdown=markdown,
        )
        self._parts[(start, end)] = part
        self._staged.add((start, end))
        return part

    def drop_parts(self, ranges: Iterable[PageRange]) -> None:
        """Forget every part that lies wholly inside one of `ranges`.

        A part a range only cuts through stays: the caller drops it by its own range and
        writes a new, shorter part for the pages it has left.
        """
        wanted = list(ranges)
        for key, part in list(self._parts.items()):
            if any(r.start <= part.start and part.end <= r.end for r in wanted):
                del self._parts[key]
                if key in self._staged:
                    self._staged.discard(key)
                    self._tmp_path(*key).unlink(missing_ok=True)

    def seed_from_digest(self, *, reseed: bool = False) -> Part | None:
        """Store the lecture's digest on disk as its first part(s), kind `digest` (D11).

        A digest of one block becomes one part. A digest of several blocks whose markers parse
        (touching ones from an older app's extend, or with a gap) becomes one part per block,
        each with its own range and notes, or, when a block is too short to be a part and they
        touch, one `chunk` part holding the digest as it is (see `seed_blocks`); only a digest
        with no usable markers (unclosed, nested, overlapping, none) is wrapped as one block over
        its recorded range (see `markerless_note`: records with a gap, or a text too short, store
        nothing and raise PartError). Returns the first part stored (the whole set is `parts()`).

        Does nothing, and returns None, when the lecture already has parts; with
        `reseed=True` it first throws the old parts away (a digest changed outside Arbor, Q52).
        """
        if reseed:
            self.drop_parts([PageRange(1, 10**9)])
        if self._parts:
            return None
        path = self.course_dir / self.digest_file
        if path.is_symlink():
            raise PartError(f"Cannot seed part notes from {self.digest_file}: it is a symlink")
        try:
            markdown = path.read_text()
        except UnicodeDecodeError as exc:
            raise PartError(f"Cannot seed part notes from {self.digest_file}: not text") from exc
        except OSError as exc:
            raise PartError(f"No digest to seed parts from: {self.digest_file}") from exc
        blocks = seed_blocks(markdown)
        if blocks is not None:
            seeded = [self.write_part(r.start, r.end, seed_kind(block), block) for r, block in blocks]
            return seeded[0]
        # Unclosed, nested, overlapping or missing markers: keep the notes, and wrap them in
        # exactly one block for the range, so the part is the whole digest.
        pages, note = markerless_note(
            self.digest_file, markdown, _recorded_spans(self.digest_file, self._manifest)
        )
        return self.write_part(pages.start, pages.end, "digest", note)

    def commit(self, manifest: CourseManifest, digest_sha: str) -> list[str]:
        """Swap the staged part files in and set the manifest entry; delete nothing yet.

        Call it only after the build passed `validate_digest` and the digest file is written:
        `digest_sha` must be that file's hash, and the file must exist, or this raises PartError
        and changes nothing (the crash points in the module docstring depend on it); a commit
        that leaves the lecture with no parts has no digest to check. Then the caller saves
        `manifest` and calls `finish()`: a dropped part file stays on disk until the saved
        manifest no longer lists it, so no crash leaves a manifest naming a missing file.

        `manifest` must be the object the constructor was given (PartError otherwise).

        Returns the changed paths, relative to the class folder, for the pipeline's commit
        paths (Q28): the part files this commit wrote, then the files `finish` will delete. A
        file counts as deleted only when it is on disk now: a listed file that is already gone
        is not reported. So `git add -- <path>` accepts every returned path that was written
        (it exists) and every returned path whose file is tracked (it stages the deletion);
        it still rejects a returned path whose file was never committed and is deleted by
        `finish`, so the pipeline must leave a path out of its `git add` when the file is
        neither on disk nor tracked. The deleted files are the ones the lecture no longer lists:
        parts dropped by this commit and every other `p<start>-<end>.md` in the part folder that
        the new listing doesn't name (left by a crash before a manifest save). If a swap fails
        part way it raises PartError and can be called again: the files already swapped in are
        not swapped twice.
        """
        if manifest is not self._manifest:
            raise PartError("commit() needs the manifest this StagedParts was created with")
        final = set(self._parts)
        if final and _digest_hash(self.course_dir, self.digest_file) != digest_sha:
            raise PartError(
                f"{self.digest_file} is missing or does not hash to digest_sha: write the "
                "digest before committing its part notes"
            )
        dropped = sorted(
            rel
            for rel in {part_file(self.digest_file, s, e) for s, e in self._listed - final}
            | self._unlisted_part_files(final)
            if os.path.lexists(self.course_dir / rel)  # a file that is gone has nothing to delete
        )
        for rel in [part_file(self.digest_file, s, e) for s, e in sorted(self._staged)] + dropped:
            if rel not in self._backup:
                self._backup[rel] = self._read_bytes(rel)
        if self._entry_before is None:
            self._entry_before = _Before(
                manifest.get_lecture(self.digest_file), list(self._old), set(self._listed),
                manifest.data.get("version", _NO_VERSION),
            )
        for start, end in sorted(self._staged):
            rel = part_file(self.digest_file, start, end)
            try:
                os.replace(self._tmp_path(start, end), self.course_dir / rel)
            except OSError as exc:
                raise PartError(f"Could not store part notes: {exc}") from exc
            self._staged.discard((start, end))
            self._swapped.append(rel)
        changed, self._swapped = self._swapped + dropped, []
        # A range dropped by an earlier commit of this StagedParts and written again is listed
        # now: it must not be deleted by `finish`.
        listed_files = {part_file(self.digest_file, s, e) for s, e in final}
        self._to_delete = [f for f in self._to_delete if f not in listed_files] + dropped
        self._old = self.parts()
        self._listed = final

        if final:
            manifest.set_lecture(
                self.digest_file,
                {
                    "digest_sha": digest_sha,
                    "parts": [
                        {"start": p.start, "end": p.end, "file": p.file, "kind": p.kind}
                        for p in self._old
                    ],
                },
            )
        else:
            manifest.drop_lecture(self.digest_file)
        return changed

    def _unlisted_part_files(self, final: set[tuple[int, int]]) -> set[str]:
        """`p<start>-<end>.md` files in the part folder that the final listing doesn't name.

        What a crash between the swap and the manifest save leaves behind for a range no later
        run lists again. Symlinks are not ours and are left alone; so is a folder that can't be
        used. A file `commit` already dropped and `finish` hasn't deleted yet is not found twice.
        """
        if self._problem is not None or not self._folder.is_dir():
            return set()
        named = {f"p{start}-{end}.md" for start, end in final}
        found: set[str] = set()
        for path in self._folder.iterdir():
            if (
                _PART_NAME_RE.fullmatch(path.name)
                and path.name not in named
                and not path.is_symlink()
                and path.is_file()
            ):
                rel = f"{part_folder(self.digest_file)}/{path.name}"
                if rel not in self._to_delete:
                    found.add(rel)
        return found

    def finish(self) -> None:
        """Delete the part files `commit` dropped. Call it after `manifest.save()`; safe to repeat.

        A failure leaves the files still to delete, so calling again retries them.
        """
        while self._to_delete:
            try:
                (self.course_dir / self._to_delete[-1]).unlink(missing_ok=True)
            except OSError as exc:
                raise PartError(f"Could not delete part note {self._to_delete[-1]}: {exc}") from exc
            self._to_delete.pop()
        if not self._parts and self._problem is None:
            try:
                self._folder.rmdir()
            except OSError:
                pass

    def discard(self) -> None:
        """Give up: remove the temp files; after a `commit`, also `rollback()` it (see its order)."""
        if self._entry_before is not None:
            self.rollback()
            return
        self.remove_leftovers()
        self._staged.clear()
        self._parts = {(p.start, p.end): p for p in self._old}

    def rollback(self) -> None:
        """Undo `commit` (and `finish`): the part files and the manifest entry as they were.

        For the pipeline's per-source undo after a later step fails or is cancelled. Call it
        BEFORE putting the old digest back while the manifest is unsaved (the module docstring
        has why: a crash between leaves the new digest over the old parts and old entry, which
        is stale and reseeds from the new digest, whole; the other order leaves the old entry
        current over new part files). When the manifest was saved after `commit`, put the old
        digest back first, then call this, then save the manifest.

        Puts back the part files, the lecture's entry and the manifest's `version` (a manifest
        with no lecture before reads as it did, not as version 2). Several steps of one lecture
        are rolled back in reverse order. Does nothing when nothing was committed; safe to
        repeat. A file that can't be put back raises PartError, and calling again retries what
        is left.
        """
        self.remove_leftovers()
        self._staged.clear()
        for rel, data in list(self._backup.items()):
            path = self.course_dir / rel
            try:
                if data is None:
                    path.unlink(missing_ok=True)
                else:
                    tmp = path.with_suffix(_TMP_SUFFIX)
                    path.parent.mkdir(parents=True, exist_ok=True)
                    tmp.write_bytes(data)
                    os.replace(tmp, path)
            except OSError as exc:
                raise PartError(f"Could not put part note {rel} back: {exc}") from exc
            del self._backup[rel]
        self._to_delete = []
        self._swapped = []
        if self._entry_before is not None:
            before = self._entry_before
            if before.entry is None:
                self._manifest.drop_lecture(self.digest_file)
            else:
                self._manifest.set_lecture(self.digest_file, before.entry)
            if before.version is _NO_VERSION:  # `set_lecture` raised it to 2: put it back too
                self._manifest.data.pop("version", None)
            else:
                self._manifest.data["version"] = before.version
            self._old, self._listed = before.parts, before.listed
            self._entry_before = None
        self._parts = {(p.start, p.end): p for p in self._old}

    def _read_bytes(self, rel: str) -> bytes | None:
        """A part file's bytes for `rollback`; None when it is missing or a symlink (never read)."""
        path = self.course_dir / rel
        if path.is_symlink():
            return None
        try:
            return path.read_bytes()
        except FileNotFoundError:
            return None
        except OSError as exc:
            raise PartError(f"Could not read part note {rel}: {exc}") from exc

    def _tmp_path(self, start: int, end: int) -> Path:
        return self._folder / f"p{start}-{end}{_TMP_SUFFIX}"


def build_digest(
    parts: list[Part],
    *,
    provider: CliProvider,
    model_id: str,
    source_name: str,
    cwd: Path,
    cancel_check: Callable[[], bool] | None = None,
) -> str:
    """The lecture's digest markdown, from its parts (D13). The caller writes the file.

    A lecture whose only part is a full `digest` part is that part, with no provider call.
    Anything else gets one synthesis call over all parts in page order, with the unchanged
    prompt. Either way the result carries one block from the first page to the last,
    checked by `validate_digest` (Q39). A cancelled call raises ProviderCancelled.
    """
    if not parts:
        raise PartError("A lecture needs at least one part note to build its digest")
    ordered = sorted(parts, key=lambda p: (p.start, p.end))
    window = PageRange(ordered[0].start, max(p.end for p in ordered))

    if len(ordered) == 1 and ordered[0].kind == "digest":
        markdown = ordered[0].markdown
    else:
        prompt = build_synthesis_prompt(
            source_name,
            [p.markdown for p in ordered],
            page_start=window.start,
            page_end=window.end,
        )
        result = provider.run(
            ProviderRequest(
                prompt=prompt, model_id=model_id, cwd=cwd, cancel_check=cancel_check
            )
        )
        markdown = strip_preamble_before_heading(result.markdown)
    validate_digest(markdown, page_range=window)
    spans = parse_page_markers(markdown).spans
    if len(spans) != 1:  # validate_digest allows more blocks; a built lecture has exactly one (Q39)
        raise DigestError(
            f"A built digest must be one arbor-pages block for {window.start}-{window.end}, "
            f"not {len(spans)}"
        )
    return markdown
