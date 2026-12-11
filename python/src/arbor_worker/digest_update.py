from __future__ import annotations

import hashlib
from collections.abc import Callable
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Literal, Mapping, Sequence

from arbor_worker.alignment import PageRange
from arbor_worker.course_manifest import CourseManifest, DigestRecord
from arbor_worker.digest import (
    DigestError,
    build_prompt,
    strip_preamble_before_heading,
    validate_digest,
)
from arbor_worker.page_markers import (
    MarkerSpan,
    PageRange as MarkerPageRange,
    ParseResult,
    parse_page_markers,
    replace_page_marker,
)
from arbor_worker.part_notes import PartError, markerless_note, read_parts, seed_blocks
from arbor_worker.prepare import PrepareResult
from arbor_worker.provider.base import CliProvider, ProviderRequest
from arbor_worker.windowing import window_prep

DigestActionKind = Literal["create", "extend", "patch", "regenerate", "drop"]

# The order a lecture's actions run in (D13): parts that went are dropped first, then edited
# parts are patched, fully re-chosen ones regenerated, and new pages digested last.
_RUN_ORDER = {"drop": 0, "patch": 1, "regenerate": 2, "extend": 3, "create": 4}


@dataclass(frozen=True)
class DigestAction:
    kind: DigestActionKind
    page_range: PageRange  # the action's bounds: its first page to its last
    digest_file: str | None = None  # the lecture it changes; None for a `create`
    # Separate page runs (a selection of 1-3 and 8-10) keep them here; `page_range` is then
    # their bounds. Empty means the one run `page_range`. A `drop` lists the parts it removes.
    runs: tuple[PageRange, ...] = ()

    @property
    def page_runs(self) -> tuple[PageRange, ...]:
        """The page runs the action digests (or, for a drop, removes), in page order."""
        return self.runs or (self.page_range,)


def merge_ranges(ranges: Sequence[PageRange]) -> list[PageRange]:
    """The ranges in page order, with any that share a page joined into one run.

    Ranges that only touch (1-3 and 4-6) stay two runs: each is read on its own and stored as
    its own part, but a page can only be in one part.
    """
    merged: list[PageRange] = []
    for r in sorted(ranges, key=lambda r: (r.start, r.end)):
        if merged and r.start <= merged[-1].end:
            if r.end > merged[-1].end:
                merged[-1] = PageRange(merged[-1].start, r.end)
        else:
            merged.append(r)
    return merged


@dataclass(frozen=True)
class LectureCoverage:
    """What a lecture holds, as a job opening it would find (RFC I1, I3, D11, Q52).

    `state` is `stored` (its manifest entry lists sound parts that match the digest on disk),
    `seeded` (they are stored first, from the digest's own blocks: `seed` says whether the
    lecture had no entry or an entry that went stale), `unseedable` (the digest has blocks but
    nothing can be stored from them, D11, Q214: `parts` are its blocks, `runs` the pages its
    records name; a patch rewrites it in place, an extend or a cut regenerates it whole) or
    `markerless` (no usable markers, or no file: only the page `runs` it held are known).

    `gone` is a `markerless` lecture whose digest file isn't there (Q154): it is never seeded,
    and the pages a job adds to it join its one whole regenerate (Q193, Q202, Q213).
    A `markerless` lecture with its file is stored as one part over its records' pages when it
    is `seedable` (`markerless_note`); one that isn't (a text too short for a part, records with a
    gap between their runs) is regenerated whole by an extend, like any lecture that can't be
    stored (Q194, Q214, C97, C100). Its `seed` says whether storing it is a first seed or throws
    stored parts away (Q178, C98).
    """

    digest_file: str
    state: Literal["stored", "seeded", "unseedable", "markerless"]
    parts: tuple[PageRange, ...] = ()
    runs: tuple[PageRange, ...] = ()
    seed: Literal["seed", "reseed"] | None = None
    gone: bool = False
    seedable: bool = True

    @property
    def held(self) -> tuple[PageRange, ...]:
        """The page ranges the lecture holds, in page order."""
        return self.parts or self.runs

    @property
    def hull(self) -> PageRange | None:
        held = self.held
        if not held:
            return None
        return PageRange(min(r.start for r in held), max(r.end for r in held))


def lecture_coverage(
    digest_file: str,
    *,
    records: Sequence[DigestRecord | dict],
    lectures: Mapping[str, dict] | None = None,
    course_dir: Path | None = None,
    markdown: str | None = None,
) -> LectureCoverage:
    """The pages one lecture holds: from its stored parts, else from its digest's blocks.

    A lecture's stored parts count only while they are current: with a `course_dir` that is
    `read_parts`' own check (the digest still hashes to its entry's `digest_sha`, every part file
    reads and validates); without one the files can't be checked, so a sound entry is trusted.
    Otherwise the digest's markers say what it holds, the way `seed_from_digest` will store it,
    and a digest with no usable markers falls back to the page runs its entry or its records
    name. `records` are those of this lecture's source; the rest are ignored.
    """
    entry = (lectures or {}).get(digest_file)
    stored = _part_ranges(entry)
    own = [
        PageRange(int(data["start_page"]), int(data["end_page"]))
        for data in (asdict(r) if isinstance(r, DigestRecord) else dict(r) for r in records)
        if data.get("digest_file") == digest_file
    ]
    if markdown is None and course_dir is not None:
        markdown = _lookup_markdown(digest_file, course_dir, None)
    if markdown is None and course_dir is not None:
        # The digest file isn't there: part files it left behind can't make it a lecture we may
        # seed or build from, so it is read from the pages its parts, else its records, name (D11).
        return LectureCoverage(
            digest_file, "markerless", runs=tuple(merge_ranges(stored or own)), gone=True
        )
    if stored:
        current: list[PageRange] = []
        if course_dir is not None:
            manifest = CourseManifest(
                Path(course_dir), {"version": 2, "records": [], "lectures": {digest_file: entry}}
            )
            try:
                current = [
                    PageRange(p.start, p.end) for p in read_parts(Path(course_dir), digest_file, manifest)
                ]
            except PartError:
                current = []
        elif markdown is None or entry.get("digest_sha") == _sha256(markdown):  # type: ignore[union-attr]
            current = stored
        if current:
            return LectureCoverage(digest_file, "stored", parts=tuple(current))
    runs = tuple(merge_ranges(stored or own))
    if markdown is None:
        return LectureCoverage(digest_file, "markerless", runs=runs, gone=True)
    seed = "reseed" if entry is not None else "seed"
    parsed = parse_page_markers(markdown)
    if parsed.status != "ok" or not parsed.spans:
        try:
            markerless_note(digest_file, markdown, [(r.start, r.end) for r in own])
            seedable = True
        except PartError:
            seedable = False
        return LectureCoverage(digest_file, "markerless", runs=runs, seed=seed, seedable=seedable)
    try:
        blocks = seed_blocks(markdown)
    except PartError:
        ranges = sorted(
            (_from_marker_range(s.page_range) for s in parsed.spans), key=lambda r: (r.start, r.end)
        )
        return LectureCoverage(
            digest_file, "unseedable", parts=tuple(ranges), runs=tuple(merge_ranges(own))
        )
    assert blocks is not None
    return LectureCoverage(
        digest_file, "seeded", parts=tuple(_from_marker_range(r) for r, _ in blocks), seed=seed
    )


def source_lectures(
    records: Sequence[DigestRecord | dict],
    *,
    course_dir: Path | None = None,
    markdown_by_file: Mapping[str, str] | None = None,
    source_path: str | None = None,
    lectures: Mapping[str, dict] | None = None,
) -> list[LectureCoverage]:
    """What each lecture of one source holds, in the order their first records come in the manifest.

    A lecture whose pages aren't known (no usable record) is left out.
    """
    source_records = [
        r
        for r in records
        if source_path is None
        or (asdict(r) if isinstance(r, DigestRecord) else r).get("source_path") == source_path
    ]
    files: list[str] = []
    for rec in source_records:
        digest_file = (asdict(rec) if isinstance(rec, DigestRecord) else rec)["digest_file"]
        if digest_file not in files:
            files.append(digest_file)
    coverages = [
        lecture_coverage(
            digest_file,
            records=source_records,
            lectures=lectures,
            course_dir=course_dir,
            markdown=_lookup_markdown(digest_file, course_dir, markdown_by_file),
        )
        for digest_file in files
    ]
    return [c for c in coverages if c.hull is not None]


def held_pages(records: Sequence[DigestRecord | dict], source_path: str) -> set[int]:
    """The pages the records of one source name, whichever lecture holds them.

    A record with no usable page range names none.
    """
    pages: set[int] = set()
    for rec in records:
        data = asdict(rec) if isinstance(rec, DigestRecord) else rec
        if data.get("source_path") != source_path:
            continue
        try:
            pages.update(range(int(data["start_page"]), int(data["end_page"]) + 1))
        except (KeyError, TypeError, ValueError):
            continue
    return pages


def live_lectures(coverages: Sequence[LectureCoverage], *, rebuilding: bool) -> list[LectureCoverage]:
    """The lectures a job acts on: those whose digest file is on disk (the count `lecture_count` uses).

    A lecture whose digest file is gone, beside one that has its file, counts as deleted: it is
    never an extend target or regenerated (D6, Q161, Q180). When none has its file, the lectures
    are all read from their records, and a rebuild gives the whole file to the first one only
    (Q130, Q175).
    """
    present = [c for c in coverages if not c.gone]
    if present:
        return present
    return list(coverages[:1]) if rebuilding else list(coverages)


def superseded_lectures(coverages: Sequence[LectureCoverage], *, rebuilding: bool) -> list[str]:
    """The lectures that go with the job's commit: their records, entry and part files (Q173, Q175)."""
    live = {c.digest_file for c in live_lectures(coverages, rebuilding=rebuilding)}
    return [c.digest_file for c in coverages if c.digest_file not in live]


def interrupted_lectures(
    coverages: Sequence[LectureCoverage],
    actions: Sequence[DigestAction],
    records: Sequence[DigestRecord | dict],
    *,
    page_count: int | None,
    rebuilding: bool,
) -> list[str]:
    """The lectures of a source that a killed job left half cut and no action of this job reaches (C99).

    A cut rewrites one lecture's digest after another and saves the manifest once, at the end. A
    kill in between leaves a lecture whose digest is already cut: read from its blocks, which all
    lie inside the file, it gets no action, while its entry still lists the old parts (a lecture
    from before part notes has no entry, and what the job seeded and committed was never saved)
    and its records still reach past the new end. Such a lecture, on disk, with a page left in
    the file, no action in this job, a digest no stored parts match (`seeded`, with or without an
    entry) and a record ending past the file, is stored from its digest and its records are cut
    to the file, in this job's commit. A kept lecture (no page left) never is: it stays as it is
    (D6, Q113). `records` are those of the coverages' source.
    """
    if page_count is None:
        return []
    acted = {a.digest_file for a in actions}
    return [
        cov.digest_file
        for cov in live_lectures(coverages, rebuilding=rebuilding)
        if cov.digest_file not in acted
        and cov.state == "seeded"
        and not _has_no_page_left(cov, page_count)
        and _ends_past(records, cov.digest_file, page_count)
    ]


def _ends_past(records: Sequence[DigestRecord | dict], digest_file: str, page_count: int) -> bool:
    """Whether a record of `digest_file` ends after page `page_count`; one with no usable range doesn't."""
    for rec in records:
        data = asdict(rec) if isinstance(rec, DigestRecord) else rec
        if data.get("digest_file") != digest_file:
            continue
        try:
            if int(data["end_page"]) > page_count:
                return True
        except (KeyError, TypeError, ValueError):
            continue
    return False


def classify_digest_actions(
    confirmed: PageRange | Sequence[PageRange],
    records: Sequence[DigestRecord | dict],
    *,
    course_dir: Path | None = None,
    markdown_by_file: Mapping[str, str] | None = None,
    source_path: str | None = None,
    lectures: Mapping[str, dict] | None = None,
    page_count: int | None = None,
    shifted: bool = False,
    rebuild: bool = False,
    replace_pending: bool = False,
) -> list[DigestAction]:
    """What digesting the confirmed page ranges of one source takes, in the order they run.

    One source is one lecture. Its parts, from `lecture_coverage`, decide each page range:
    - a part the new end (`page_count`) leaves behind is dropped; one it cuts through is
      regenerated for the pages it has left (D12);
    - a part the selection covers whole is regenerated, one it only touches is patched;
    - pages no part holds are an `extend` of the lecture covering the highest page among those
      with a page left in the file (D6, Q125; a tie goes to the first in the manifest), its
      separate page runs kept in `runs`;
    - a `create` only when the source has no lecture, or has more than one and every one of them
      is left with no page (D6, Q163: outside a rebuild, and never for a one-lecture source,
      Q198, Q220); at most one;
    - a lecture of a source with more than one, left with no page, is kept: no action (D6, Q97);
    - a `shifted` file, or one flagged `rebuild`, is the whole lecture regenerated, whatever the
      selection (I1); with more than one lecture each is regenerated over its own pages (Q15);
    - a lecture whose digest file is gone, or whose digest can't be stored as parts, is
      regenerated whole when an extend or a cut reaches it (D11, Q154, Q194, Q201);
    - a source flagged `replace_pending` gets no action (I1).
    A lecture's actions come in the order drop, patch, regenerate, extend (D13).
    """
    if replace_pending:
        return []
    runs = merge_ranges([confirmed] if isinstance(confirmed, PageRange) else list(confirmed))
    coverages = source_lectures(
        records,
        course_dir=course_dir,
        markdown_by_file=markdown_by_file,
        source_path=source_path,
        lectures=lectures,
    )
    rebuilding = rebuild or shifted
    live = live_lectures(coverages, rebuilding=rebuilding)

    per_lecture: dict[str, list[DigestAction]] = {c.digest_file: [] for c in live}
    if rebuilding and live:
        _whole_lecture_actions(live, runs, page_count, per_lecture)
        return _in_run_order(per_lecture, [])

    multi = len(live) > 1
    kept = {c.digest_file for c in live if multi and _has_no_page_left(c, page_count)}
    def held_by_others(cov: LectureCoverage) -> tuple[PageRange, ...]:
        return tuple(merge_ranges([r for o in live if o is not cov for r in _cut_to(o.held, page_count)]))

    covered: dict[str, list[PageRange]] = {
        c.digest_file: _lecture_actions(c, runs, page_count, per_lecture[c.digest_file], (), held_by_others(c))
        for c in live
        if c.digest_file not in kept
    }
    held = [r for ranges in covered.values() for r in ranges]
    gaps = [gap for run in runs for gap in _subtract(run, held)]
    created: list[DigestAction] = []
    if gaps:
        bounds = PageRange(gaps[0].start, gaps[-1].end)
        extend_runs = tuple(gaps) if len(gaps) > 1 else ()
        candidates = [c for c in live if c.digest_file not in kept]
        if candidates:
            # `max` keeps the first of equal ones: the lecture whose first record comes first.
            target = max(candidates, key=lambda c: c.hull.end)  # type: ignore[union-attr]
            per_lecture[target.digest_file] = []
            _lecture_actions(
                target, runs, page_count, per_lecture[target.digest_file], tuple(gaps), held_by_others(target)
            )
        else:
            created.append(DigestAction("create", bounds, None, extend_runs))
    return _in_run_order(per_lecture, created)


def _in_run_order(
    per_lecture: Mapping[str, list[DigestAction]], created: list[DigestAction]
) -> list[DigestAction]:
    ordered: list[DigestAction] = []
    for digest_file in per_lecture:
        ordered.extend(sorted(per_lecture[digest_file], key=lambda a: _RUN_ORDER[a.kind]))
    return ordered + created


def _has_no_page_left(cov: LectureCoverage, page_count: int | None) -> bool:
    """Whether every page the lecture holds lies past the end of the file (Q105, Q153, D6).

    Read from its parts, else its blocks as seeding would store them, else the pages its records
    name: whatever `lecture_coverage` found it holding.
    """
    held = cov.held
    return page_count is not None and bool(held) and all(r.start > page_count for r in held)


def _lecture_actions(
    cov: LectureCoverage,
    runs: list[PageRange],
    page_count: int | None,
    out: list[DigestAction],
    extra: tuple[PageRange, ...],
    others: Sequence[PageRange] = (),
) -> list[PageRange]:
    """One lecture's actions for the selection and the pages `extra` that are added to it.

    Returns the pages the lecture holds in the file. `extra` is only for the lecture the pages no
    lecture holds go to: an `extend` of its parts, or, where a lecture can't be extended (its
    digest file is gone, or it can't be stored as parts), pages joined to its whole regenerate.
    `others` are the pages the source's other lectures hold in the file (C103).
    """
    if cov.state == "unseedable":
        return _unseedable_actions(cov, runs, page_count, out, extra)
    if cov.state == "markerless":
        covered = _markerless_actions(cov, runs, page_count, out, extra, others)
        if extra and not cov.gone and cov.seedable:
            out.append(_extend(cov, extra))
        return covered
    covered: list[PageRange] = []
    dropped: list[PageRange] = []
    for part in cov.parts:
        if page_count is not None and part.start > page_count:
            dropped.append(part)
            continue
        if page_count is not None and part.end > page_count:
            # The new end cuts through it: it is digested again for the pages it has left.
            kept = PageRange(part.start, page_count)
            out.append(DigestAction("regenerate", kept, cov.digest_file))
            covered.append(kept)
            continue
        covered.append(part)
        overlaps = [i for run in runs if (i := _intersect(run, part)) is not None]
        if not overlaps:
            continue
        if any(_contains(run, part) for run in runs):
            out.append(DigestAction("regenerate", part, cov.digest_file))
        else:
            hull = PageRange(min(o.start for o in overlaps), max(o.end for o in overlaps))
            out.append(DigestAction("patch", hull, cov.digest_file))
    if dropped:
        bounds = PageRange(dropped[0].start, dropped[-1].end)
        out.append(DigestAction("drop", bounds, cov.digest_file, tuple(dropped)))
    if extra:
        out.append(_extend(cov, extra))
    return covered


def _extend(cov: LectureCoverage, pages: Sequence[PageRange]) -> DigestAction:
    return DigestAction(
        "extend", PageRange(pages[0].start, pages[-1].end), cov.digest_file,
        tuple(pages) if len(pages) > 1 else (),
    )


def _regenerate(
    cov: LectureCoverage, pages: Sequence[PageRange], out: list[DigestAction]
) -> None:
    out.append(
        DigestAction(
            "regenerate", PageRange(pages[0].start, pages[-1].end), cov.digest_file,
            tuple(pages) if len(pages) > 1 else (),
        )
    )


def _cut_to(ranges: Sequence[PageRange], page_count: int | None) -> list[PageRange]:
    """The ranges held to a file of `page_count` pages: one past its end goes, one across it ends there."""
    if page_count is None:
        return list(ranges)
    return [PageRange(r.start, min(r.end, page_count)) for r in ranges if r.start <= page_count]


def _markerless_actions(
    cov: LectureCoverage,
    runs: list[PageRange],
    page_count: int | None,
    out: list[DigestAction],
    extra: tuple[PageRange, ...],
    others: Sequence[PageRange] = (),
) -> list[PageRange]:
    """A digest whose markers are gone (a hand edit), or whose file is gone, is matched by the
    pages it held.

    A selection touching any of them, or a new end cutting them, regenerates the lecture whole
    over the page runs it held (never the hull between them, which holds pages nobody chose),
    plus any selected page between them that no other lecture holds (`others`: a page a second
    lecture holds in its gap is that lecture's, C103); it never starts a second lecture beside
    it. A selection that misses them all, or only reaches pages another lecture holds, leaves it
    alone. Where the file is gone, or the digest can't be stored
    as a part (a text too short, records with a gap between their runs: C97, C100), the pages
    `extra` (the pages no lecture holds, before, between or after its runs, Q193, Q202, Q213)
    join the regenerate too, since there is no digest to extend (D11, Q194, Q214).
    """
    hull = cov.hull
    assert hull is not None
    held = _cut_to(cov.runs, page_count)
    cut = page_count is not None and hull.end > page_count
    joined = _cut_to(extra, page_count) if cov.gone or not cov.seedable else []
    chosen = _cut_to(
        [g for run in runs if (i := _intersect(run, hull)) is not None for g in _subtract(i, others)],
        page_count,
    )
    if not joined and (not held or not (cut or chosen)):
        return [hull]
    regen = merge_ranges([*held, *chosen, *joined])
    _regenerate(cov, regen, out)
    return [hull]


def _unseedable_actions(
    cov: LectureCoverage,
    runs: list[PageRange],
    page_count: int | None,
    out: list[DigestAction],
    extra: tuple[PageRange, ...],
) -> list[PageRange]:
    """A digest with blocks that can't be stored as parts (D11, Q187, Q194, Q201, Q214, Q217, Q222).

    A job that only patches rewrites the blocks it touches where they are, and a block the
    selection covers whole too (Q222). One that extends it or cuts it regenerates the lecture
    whole instead, over the pages its records name plus every page the job patches or adds, cut
    to the new end, in one action, so a patch of the same job is folded in. The pages it holds
    are its blocks, which is what "no page left" reads.
    """
    blocks = list(cov.parts)
    covered = _cut_to(blocks, page_count)
    cut = page_count is not None and any(b.end > page_count for b in blocks)
    if cut or extra:
        patched = [i for run in runs for b in blocks if (i := _intersect(run, b)) is not None]
        regen = merge_ranges([*_cut_to(cov.runs, page_count), *_cut_to(patched, page_count), *_cut_to(extra, page_count)])
        if regen:
            _regenerate(cov, regen, out)
        return covered
    for block in blocks:
        overlaps = [i for run in runs if (i := _intersect(run, block)) is not None]
        if overlaps:
            hull = PageRange(min(o.start for o in overlaps), max(o.end for o in overlaps))
            out.append(DigestAction("patch", hull, cov.digest_file))
    return covered


def _whole_lecture_actions(
    coverages: list[LectureCoverage],
    runs: list[PageRange],
    page_count: int | None,
    per_lecture: dict[str, list[DigestAction]],
) -> None:
    """A shifted or rebuilt source: its lecture again from the whole file (I1, D12, Q15).

    With more than one lecture none gets the whole file: each is regenerated over its own page
    runs, cut to the new page count, and a lecture left with no page is kept as it is (Q97). The
    pages beyond all of them extend the one covering the highest page, and the pages between
    them are left for the next review (Q114, Q120).
    """
    end = page_count or max([c.hull.end for c in coverages] + [r.end for r in runs])  # type: ignore[union-attr]
    if len(coverages) == 1:
        cov = coverages[0]
        per_lecture[cov.digest_file].append(
            DigestAction("regenerate", PageRange(1, end), cov.digest_file)
        )
        return
    for cov in coverages:
        own = _cut_to(merge_ranges(list(cov.held)), end)
        if own:
            _regenerate(cov, own, per_lecture[cov.digest_file])
    top = max(coverages, key=lambda c: c.hull.end)  # type: ignore[union-attr]
    if end > top.hull.end:  # type: ignore[union-attr]
        beyond = PageRange(top.hull.end + 1, end)  # type: ignore[union-attr]
        per_lecture[top.digest_file].append(DigestAction("extend", beyond, top.digest_file))


def supersede_records(
    records: Sequence[dict], digest_file: str, page_range: PageRange
) -> list[dict]:
    """The records minus those a rebuild of `digest_file` over `page_range` replaces.

    A whole re-digest of a lecture used to leave its old records next to the new one; every
    record of that digest lying inside the rebuilt pages goes. The input is not changed.
    """
    return [
        r
        for r in records
        if not (
            r.get("digest_file") == digest_file
            and page_range.start <= int(r["start_page"])
            and int(r["end_page"]) <= page_range.end
        )
    ]


def trim_records(records: Sequence[dict], digest_file: str, page_count: int | None) -> list[dict]:
    """The records with those of `digest_file` held to a file of `page_count` pages.

    A shorter file leaves records for pages it no longer has: one wholly past the end goes (Q87)
    and one the end cuts through ends on the last page. The input is not changed.
    """
    if page_count is None:
        return list(records)
    out: list[dict] = []
    for rec in records:
        if rec.get("digest_file") == digest_file:
            try:
                start, end = int(rec["start_page"]), int(rec["end_page"])
            except (KeyError, TypeError, ValueError):
                out.append(rec)
                continue
            if start > page_count:
                continue
            if end > page_count:
                rec = {**rec, "end_page": page_count}
        out.append(rec)
    return out


def merge_lecture_records(records: Sequence[dict], digest_file: str) -> list[dict]:
    """The records with each source's overlapping records of `digest_file` joined into one.

    A patch adds a record for the pages it rewrote beside the record that already holds them, so
    records piled up with every patch. A lecture keeps one record per source and run of pages:
    records of one source and this digest that share a page become one, with all their pages
    and the newest record's other fields (the file as it is now). `digested_at` stays the
    earliest, because it orders the class's lectures. Records that only touch, and the records
    of other digests and other sources, are left as they are. The input is not changed.
    """
    groups: dict[str, list[tuple[int, int, int]]] = {}
    for index, rec in enumerate(records):
        if rec.get("digest_file") != digest_file:
            continue
        try:
            start, end = int(rec["start_page"]), int(rec["end_page"])
        except (KeyError, TypeError, ValueError):
            continue
        groups.setdefault(str(rec.get("source_path")), []).append((start, end, index))

    replaced: dict[int, dict] = {}
    dropped: set[int] = set()
    for members in groups.values():
        cluster: list[tuple[int, int, int]] = []
        reach = 0
        for member in sorted(members) + [(0, 0, -1)]:  # the sentinel closes the last cluster
            if cluster and (member[2] < 0 or member[0] > reach):
                if len(cluster) > 1:
                    newest = max(index for _, _, index in cluster)
                    merged = dict(records[newest])
                    merged["start_page"] = min(start for start, _, _ in cluster)
                    merged["end_page"] = max(end for _, end, _ in cluster)
                    merged["digested_at"] = min(
                        str(records[index].get("digested_at", "")) for _, _, index in cluster
                    )
                    replaced[newest] = merged
                    dropped.update(index for _, _, index in cluster if index != newest)
                cluster = []
            if member[2] >= 0:
                reach = member[1] if not cluster else max(reach, member[1])
                cluster.append(member)
    return [replaced.get(i, rec) for i, rec in enumerate(records) if i not in dropped]


def apply_digest_action(
    action: DigestAction,
    *,
    provider: CliProvider,
    model_id: str,
    source_name: str,
    prep: PrepareResult,
    existing_markdown: str | None = None,
    cwd: Path | None = None,
    cancel_check: Callable[[], bool] | None = None,
) -> str:
    cwd = Path(".") if cwd is None else Path(cwd)
    if action.kind in ("create", "extend", "regenerate"):
        return _generate_marked_digest(
            action.page_range,
            provider=provider,
            model_id=model_id,
            source_name=source_name,
            prep=prep,
            cwd=cwd,
            cancel_check=cancel_check,
        )
    if existing_markdown is None:
        raise DigestError("patch requires existing digest markdown")
    return _apply_patch(
        action.page_range,
        existing_markdown,
        provider=provider,
        model_id=model_id,
        source_name=source_name,
        prep=prep,
        cwd=cwd,
        cancel_check=cancel_check,
    )


def _generate_marked_digest(
    page_range: PageRange,
    *,
    provider: CliProvider,
    model_id: str,
    source_name: str,
    prep: PrepareResult,
    cwd: Path,
    cancel_check: Callable[[], bool] | None = None,
) -> str:
    result = _run_provider(
        page_range,
        provider=provider,
        model_id=model_id,
        source_name=source_name,
        prep=prep,
        cwd=cwd,
        cancel_check=cancel_check,
    )
    markdown = strip_preamble_before_heading(result.markdown)
    validate_digest(markdown, page_range=_to_marker_range(page_range))
    return markdown if markdown.endswith("\n") else markdown + "\n"


def _apply_patch(
    page_range: PageRange,
    existing_markdown: str,
    *,
    provider: CliProvider,
    model_id: str,
    source_name: str,
    prep: PrepareResult,
    cwd: Path,
    cancel_check: Callable[[], bool] | None = None,
) -> str:
    parsed = parse_page_markers(existing_markdown)
    if parsed.status != "ok" or not parsed.spans:
        raise DigestError("digest is unpatchable: missing or malformed arbor-pages markers")

    targets = _overlapping_spans(parsed, page_range)
    if not targets:
        raise DigestError("no arbor-pages block overlaps the patch range")

    markdown = existing_markdown
    for span in targets:
        block = _from_marker_range(span.page_range)
        generated = _run_provider(
            block,
            provider=provider,
            model_id=model_id,
            source_name=source_name,
            prep=prep,
            cwd=cwd,
            cancel_check=cancel_check,
        ).markdown
        generated = strip_preamble_before_heading(generated)
        validate_digest(generated, page_range=_to_marker_range(block))
        inner = _extract_inner(generated, block)
        patched = replace_page_marker(markdown, span.page_range, inner)
        if patched.status != "ok" or patched.markdown is None:
            raise DigestError(
                f"failed to replace arbor-pages {span.page_range.start}-{span.page_range.end}"
            )
        markdown = patched.markdown
    return markdown


def _run_provider(
    page_range: PageRange,
    *,
    provider: CliProvider,
    model_id: str,
    source_name: str,
    prep: PrepareResult,
    cwd: Path,
    cancel_check: Callable[[], bool] | None = None,
):
    # The one place a window's pages are cut, for every action kind: its images or its text.
    windowed = window_prep(prep, page_range.start, page_range.end)
    prompt = build_prompt(
        source_name,
        windowed,
        page_start=page_range.start,
        page_end=page_range.end,
    )
    return provider.run(
        ProviderRequest(
            prompt=prompt,
            model_id=model_id,
            image_paths=[p.resolve() for p in windowed.image_paths],
            cwd=cwd,
            cancel_check=cancel_check,
        )
    )


def provider_windows(action: DigestAction, existing_markdown: str | None) -> list[PageRange]:
    """The page windows apply_digest_action prompts the provider with.

    A create, extend or regenerate prompts once per page run (a regenerate of a cut part, one
    run); a patch prompts once per arbor-pages block it overlaps, with the whole block, which can be wider than the
    patched range. A patch with no usable markdown prompts nothing (apply_digest_action
    reports why).
    """
    if action.kind == "drop":
        return []
    if action.kind != "patch":
        return list(action.page_runs)
    if existing_markdown is None:
        return []
    parsed = parse_page_markers(existing_markdown)
    if parsed.status != "ok":
        return []
    return [
        _from_marker_range(span.page_range)
        for span in _overlapping_spans(parsed, action.page_range)
    ]


def _overlapping_spans(parsed: ParseResult, page_range: PageRange) -> list[MarkerSpan]:
    return [
        span
        for span in parsed.spans
        if _ranges_overlap(_from_marker_range(span.page_range), page_range)
    ]


def _extract_inner(markdown: str, block: PageRange) -> str:
    parsed = parse_page_markers(markdown)
    if parsed.status != "ok":
        raise DigestError("patch output has malformed arbor-pages markers")
    if parsed.spans:
        wanted = _to_marker_range(block)
        for span in parsed.spans:
            if span.page_range == wanted:
                return span.body
        raise DigestError(
            f"patch output markers do not match owning block {block.start}-{block.end}"
        )
    return markdown.strip("\n")


def _part_ranges(entry: object) -> list[PageRange]:
    """The page ranges a manifest lecture entry lists, or [] unless every item is a sound range."""
    items = entry.get("parts") if isinstance(entry, dict) else None
    if not isinstance(items, list) or not items:
        return []
    ranges: list[PageRange] = []
    for item in items:
        start = item.get("start") if isinstance(item, dict) else None
        end = item.get("end") if isinstance(item, dict) else None
        if type(start) is not int or type(end) is not int or start < 1 or end < start:
            return []
        ranges.append(PageRange(start, end))
    return ranges


def _sha256(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def _lookup_markdown(
    digest_file: str,
    course_dir: Path | None,
    markdown_by_file: Mapping[str, str] | None,
) -> str | None:
    if markdown_by_file is not None and digest_file in markdown_by_file:
        return markdown_by_file[digest_file]
    if course_dir is not None:
        path = Path(course_dir) / digest_file
        if path.is_file():
            try:
                return path.read_text()
            except UnicodeDecodeError as exc:
                # Never read as gone or as without markers: either would remove or rewrite a
                # lecture someone saved in another encoding. The job stops and says which file.
                raise DigestError(
                    f"{digest_file} is not UTF-8 text, so it can't be updated: "
                    "save it as UTF-8 and run the update again"
                ) from exc
    return None


def _to_marker_range(page_range: PageRange) -> MarkerPageRange:
    return MarkerPageRange(page_range.start, page_range.end)


def _from_marker_range(page_range: MarkerPageRange) -> PageRange:
    return PageRange(page_range.start, page_range.end)


def _intersect(left: PageRange, right: PageRange) -> PageRange | None:
    start = max(left.start, right.start)
    end = min(left.end, right.end)
    if start > end:
        return None
    return PageRange(start, end)


def _contains(outer: PageRange, inner: PageRange) -> bool:
    return outer.start <= inner.start and inner.end <= outer.end


def _ranges_overlap(left: PageRange, right: PageRange) -> bool:
    return not (left.end < right.start or right.end < left.start)


def _subtract(whole: PageRange, parts: Sequence[PageRange]) -> list[PageRange]:
    taken = set()
    for part in parts:
        taken.update(range(part.start, part.end + 1))
    gaps: list[PageRange] = []
    gap_start: int | None = None
    for page in range(whole.start, whole.end + 1):
        if page in taken:
            if gap_start is not None:
                gaps.append(PageRange(gap_start, page - 1))
                gap_start = None
            continue
        if gap_start is None:
            gap_start = page
    if gap_start is not None:
        gaps.append(PageRange(gap_start, whole.end))
    return gaps
