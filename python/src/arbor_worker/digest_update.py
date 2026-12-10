from __future__ import annotations

from collections.abc import Callable
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Literal, Mapping, Sequence

from arbor_worker.alignment import PageRange
from arbor_worker.course_manifest import DigestRecord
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
from arbor_worker.prepare import PrepareResult
from arbor_worker.provider.base import CliProvider, ProviderRequest
from arbor_worker.windowing import window_prep

DigestActionKind = Literal["create", "patch", "regenerate"]


@dataclass(frozen=True)
class DigestAction:
    kind: DigestActionKind
    page_range: PageRange  # the action's bounds: its first page to its last
    digest_file: str | None = None
    # A create over several separate page runs (a selection of 1-3 and 8-10) keeps them here;
    # `page_range` is then their bounds. Empty means the one run `page_range`.
    runs: tuple[PageRange, ...] = ()

    @property
    def page_runs(self) -> tuple[PageRange, ...]:
        """The page runs the action digests, in page order."""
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


def classify_digest_actions(
    confirmed: PageRange | Sequence[PageRange],
    records: Sequence[DigestRecord | dict],
    *,
    course_dir: Path | None = None,
    markdown_by_file: Mapping[str, str] | None = None,
    source_path: str | None = None,
    lectures: Mapping[str, dict] | None = None,
) -> list[DigestAction]:
    """What digesting the confirmed page ranges of one source takes.

    One source is one lecture, so every page not covered by an existing digest becomes part of
    one `create` (its separate runs kept in `runs`), never one create per range or gap.

    A digest whose markers are gone (a hand edit, or no file) is matched by every page its
    lecture holds, first stored page to last, like a digest of one block over those pages: the
    lecture's own part ranges when `lectures` (the manifest's entries) lists them, else all the
    digest's records. A selection touching any of those pages regenerates the lecture whole, so a
    rebuild never leaves a stored part out and never starts a second lecture beside it.
    """
    runs = merge_ranges([confirmed] if isinstance(confirmed, PageRange) else list(confirmed))
    actions: list[DigestAction] = []
    covered: list[PageRange] = []

    for digest_file, held in _held_pages(records, source_path, lectures).items():
        markdown = _lookup_markdown(digest_file, course_dir, markdown_by_file)
        status, coverage = _record_coverage(markdown, held)

        if status in ("missing", "malformed"):
            if not any(_intersect(run, held) for run in runs):
                continue
            actions.append(DigestAction("regenerate", held, digest_file))
            covered.append(held)
            continue

        # Per block of the digest: what the confirmed runs share with it.
        overlaps_by_block = [
            [inter for run in runs if (inter := _intersect(run, block)) is not None]
            for block in coverage
        ]
        if not any(overlaps_by_block):
            continue

        if all(any(_contains(run, block) for run in runs) for block in coverage):
            bounds = PageRange(
                min(r.start for r in coverage),
                max(r.end for r in coverage),
            )
            actions.append(DigestAction("regenerate", bounds, digest_file))
            covered.extend(coverage)
            continue

        for overlaps in overlaps_by_block:
            if not overlaps:
                continue
            # One patch per block: it prompts with the whole block once, however many runs hit it.
            hull = PageRange(min(o.start for o in overlaps), max(o.end for o in overlaps))
            actions.append(DigestAction("patch", hull, digest_file))
            covered.extend(overlaps)

    gaps = [gap for run in runs for gap in _subtract(run, covered)]
    if gaps:
        bounds = PageRange(gaps[0].start, gaps[-1].end)
        actions.append(
            DigestAction("create", bounds, None, tuple(gaps) if len(gaps) > 1 else ())
        )
    actions.sort(key=lambda a: (a.page_range.start, a.page_range.end, a.kind))
    return actions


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
    if action.kind in ("create", "regenerate"):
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

    A regenerate prompts with its own range, a create once per page run; a patch prompts once
    per arbor-pages block it overlaps, with the whole block, which can be wider than the
    patched range. A patch with no usable markdown prompts nothing (apply_digest_action
    reports why).
    """
    if action.kind == "create":
        return list(action.page_runs)
    if action.kind != "patch":
        return [action.page_range]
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


def _held_pages(
    records: Sequence[DigestRecord | dict],
    source_path: str | None,
    lectures: Mapping[str, dict] | None,
) -> dict[str, PageRange]:
    """Each digest file of the source and the pages its lecture holds: first stored page to last.

    The ranges come from the lecture's part entry when it lists sound parts, else from every
    record of the digest (a create over several runs stores one record per run); never from
    the last record alone. Digest files keep the order of their first record.
    """
    from_records: dict[str, list[PageRange]] = {}
    for rec in records:
        data = asdict(rec) if isinstance(rec, DigestRecord) else dict(rec)
        if source_path is not None and data.get("source_path") != source_path:
            continue
        from_records.setdefault(data["digest_file"], []).append(
            PageRange(int(data["start_page"]), int(data["end_page"]))
        )
    held: dict[str, PageRange] = {}
    for digest_file, ranges in from_records.items():
        stored = _part_ranges((lectures or {}).get(digest_file)) or ranges
        held[digest_file] = PageRange(
            min(r.start for r in stored), max(r.end for r in stored)
        )
    return held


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
            return path.read_text()
    return None


def _record_coverage(
    markdown: str | None,
    held: PageRange,
) -> tuple[str, list[PageRange]]:
    if markdown is None:
        return "missing", [held]
    parsed = parse_page_markers(markdown)
    if parsed.status == "malformed":
        return "malformed", [held]
    if not parsed.spans:
        return "missing", [held]
    return "ok", [_from_marker_range(span.page_range) for span in parsed.spans]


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
