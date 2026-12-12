from __future__ import annotations

from collections.abc import Collection
from dataclasses import dataclass
from typing import Literal, Sequence

AlignmentStatus = Literal["clean_append", "changed", "ambiguous", "identical"]

_MATCH_FRACTION_THRESHOLD = 0.8


@dataclass(frozen=True)
class PageRange:
    start: int
    end: int


@dataclass(frozen=True)
class AlignmentResult:
    status: AlignmentStatus
    suggested_ranges: list[PageRange]
    matched_fraction: float


def align_fingerprints(
    stored: Sequence[str],
    current: Sequence[str],
) -> AlignmentResult:
    stored_fps = list(stored)
    current_fps = list(current)
    n = len(stored_fps)
    m = len(current_fps)

    if stored_fps == current_fps:
        return AlignmentResult("identical", [], 1.0)

    if m > n and current_fps[:n] == stored_fps:
        return AlignmentResult("clean_append", [PageRange(n + 1, m)], 1.0)

    lcs_len, participating = _lcs_current_participation(stored_fps, current_fps)
    matched_fraction = (lcs_len / n) if n else 1.0
    unique = sum(1 for used in participating if used) == lcs_len

    if matched_fraction < _MATCH_FRACTION_THRESHOLD or not unique:
        return AlignmentResult("ambiguous", [], matched_fraction)

    dirty = [j + 1 for j, used in enumerate(participating) if not used]
    return AlignmentResult("changed", _merge_ranges(dirty), matched_fraction)


@dataclass(frozen=True)
class OldPageMatch:
    """Where the digested pages of an old file sit in a new file (RFC D9, D12).

    A stored fingerprint that is empty marks a page that was never digested, so it
    counts for nothing, for or against.
    """

    digested: int  # old pages that carry a fingerprint
    inside: int  # of those, how many have a page number within the new file
    in_place: int  # of those, how many equal the new file's page of the same number
    # The digested pages appear in the new file in the same order, at any page numbers,
    # and the alignment is unique: an insert or a delete moved them. True for alignment
    # status `changed` too, where at least 0.8 of them appear and the rest were edited.
    found_in_order: bool


def match_old_pages(
    stored: Sequence[str],
    current: Sequence[str],
    ignore: Collection[str] = (),
) -> OldPageMatch:
    """`ignore` holds fingerprints that say nothing about a page (the hash of no text, for
    a picture-only slide, or one that repeats among the stored pages, like a blank render;
    see `page_fingerprints.uninformative_fingerprints`): a stored page with one counts as
    never digested, and since no digested page has one, a new page with one never matches
    (C33, C40)."""
    stored_fps = list(stored)
    current_fps = list(current)
    digested_at = [i for i, fp in enumerate(stored_fps) if fp and fp not in ignore]
    inside = [i for i in digested_at if i < len(current_fps)]
    in_place = [i for i in inside if stored_fps[i] == current_fps[i]]

    found = False
    if digested_at:
        aligned = align_fingerprints([stored_fps[i] for i in digested_at], current_fps)
        found = aligned.status != "ambiguous"
    return OldPageMatch(len(digested_at), len(inside), len(in_place), found)


def _lcs_current_participation(
    stored: list[str],
    current: list[str],
) -> tuple[int, list[bool]]:
    n = len(stored)
    m = len(current)
    prefix = [[0] * (m + 1) for _ in range(n + 1)]
    for i in range(1, n + 1):
        si = stored[i - 1]
        row = prefix[i]
        prev = prefix[i - 1]
        for j in range(1, m + 1):
            if si == current[j - 1]:
                row[j] = prev[j - 1] + 1
            else:
                row[j] = prev[j] if prev[j] >= row[j - 1] else row[j - 1]

    suffix = [[0] * (m + 1) for _ in range(n + 1)]
    for i in range(n - 1, -1, -1):
        si = stored[i]
        row = suffix[i]
        nxt = suffix[i + 1]
        for j in range(m - 1, -1, -1):
            if si == current[j]:
                row[j] = nxt[j + 1] + 1
            else:
                row[j] = nxt[j] if nxt[j] >= row[j + 1] else row[j + 1]

    lcs_len = prefix[n][m]
    participating = [False] * m
    for j, cj in enumerate(current):
        for i, si in enumerate(stored):
            if si != cj:
                continue
            if prefix[i][j] + 1 + suffix[i + 1][j + 1] == lcs_len:
                participating[j] = True
                break
    return lcs_len, participating


def _merge_ranges(pages: list[int]) -> list[PageRange]:
    if not pages:
        return []
    ranges: list[PageRange] = []
    start = prev = pages[0]
    for page in pages[1:]:
        if page == prev + 1:
            prev = page
            continue
        ranges.append(PageRange(start, prev))
        start = prev = page
    ranges.append(PageRange(start, prev))
    return ranges
